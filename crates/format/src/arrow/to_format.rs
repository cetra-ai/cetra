//! Arrow [`RecordBatch`] to [`DecodedBatch`] conversion (the `arrow` feature).
//!
//! Each Arrow column becomes its `cetra-column` counterpart: value buffers are copied into
//! `Vec`s, validity buffers become [`Bitmap`]s, string and binary offsets are rebased to `u32`
//! from 0 so a sliced array never needs its offset buffer shifted, and `Dictionary` and
//! `RunEndEncoded` columns keep their encoding. Every array is read only after its type has
//! matched the expected [`PhysicalType`], and no path panics on bad input.

use std::any::Any;
use std::sync::Arc;

use arrow_array::types::{
    ArrowDictionaryKeyType, ArrowPrimitiveType, Date32Type, Date64Type, Decimal32Type,
    Decimal64Type, Decimal128Type, Decimal256Type, DurationMicrosecondType,
    DurationMillisecondType, DurationNanosecondType, DurationSecondType, Float16Type, Float32Type,
    Float64Type, Int8Type, Int16Type, Int32Type, Int64Type, IntervalDayTimeType,
    IntervalMonthDayNanoType, IntervalYearMonthType, RunEndIndexType, Time32MillisecondType,
    Time32SecondType, Time64MicrosecondType, Time64NanosecondType, TimestampMicrosecondType,
    TimestampMillisecondType, TimestampNanosecondType, TimestampSecondType, UInt8Type, UInt16Type,
    UInt32Type, UInt64Type,
};
use arrow_array::{
    Array, ArrayRef, BinaryArray, BinaryViewArray, BooleanArray, DictionaryArray,
    FixedSizeBinaryArray, FixedSizeListArray, LargeBinaryArray, LargeListArray, LargeStringArray,
    ListArray, MapArray, PrimitiveArray, RecordBatch, RunArray, StringArray, StringViewArray,
    StructArray,
};
use arrow_buffer::{BooleanBuffer, NullBuffer, ScalarBuffer};
use arrow_schema::{DataType, IntervalUnit, TimeUnit as ArrowTimeUnit};

use super::schema::arrow_schema_to_format;
use crate::bitmap::Bitmap;
use crate::column::{
    BinaryBuffer, DecodedBatch, DecodedColumn, DecodedDictColumn, DecodedFlat, DecodedFlatColumn,
    DecodedRleColumn, FixedBinaryBuffer, MapUtf8Buffer, RawUtf8Buffer,
};
use crate::error::FormatError;
use crate::types::{FormatSchema, Interval, PhysicalType};

/// Converts an Arrow [`RecordBatch`] into a validated [`DecodedBatch`] matching `format_schema`.
///
/// - Validates `arrow_schema_to_format(batch.schema()) == *format_schema`; an unsupported Arrow
///   type is reported as [`FormatError::UnsupportedType`] before the comparison.
/// - Handles non-zero Arrow array offsets (slices) for every type.
/// - Preserves Arrow `Dictionary` as `DecodedColumn::Dict` and `RunEndEncoded` as `DecodedColumn::Rle`.
/// - Emits `DecodedFlat::Utf8Raw` for strings (already valid UTF-8 in Arrow) and the canonical
///   `DecodedFlat::MapUtf8` when the expected type is `Map<Utf8, Utf8, value_nullable = true>`.
pub fn record_batch_to_decoded_batch(
    batch: &RecordBatch,
    format_schema: &Arc<FormatSchema>,
) -> Result<DecodedBatch, FormatError> {
    if arrow_schema_to_format(batch.schema_ref().as_ref())? != **format_schema {
        return Err(FormatError::SchemaMismatch {
            reason: "record batch schema does not match FormatSchema",
        });
    }
    let columns = batch
        .columns()
        .iter()
        .zip(format_schema.fields())
        .map(|(array, field)| arrow_array_to_decoded_column(array.as_ref(), &field.data_type))
        .collect::<Result<Vec<_>, _>>()?;
    DecodedBatch::try_new_all(Arc::clone(format_schema), columns, batch.num_rows())
}

/// Error for an Arrow array whose type does not match the already-validated expected type.
fn mismatch() -> FormatError {
    FormatError::InvalidBatch {
        reason: "arrow array does not match the expected physical type",
    }
}

/// Downcasts `array` to its concrete Arrow array type.
fn downcast<T: Any>(array: &dyn Array) -> Result<&T, FormatError> {
    array.as_any().downcast_ref::<T>().ok_or_else(mismatch)
}

/// Primitive values of `array`, already sliced to the array's offset and length.
fn primitive<T: ArrowPrimitiveType>(
    array: &dyn Array,
) -> Result<&ScalarBuffer<T::Native>, FormatError> {
    Ok(downcast::<PrimitiveArray<T>>(array)?.values())
}

/// Packs a [`BooleanBuffer`] into a [`Bitmap`] with one bit per row (bit set = `true`).
fn boolean_buffer_to_bitmap(buf: &BooleanBuffer) -> Result<Bitmap, FormatError> {
    let chunks = buf.bit_chunks();
    let mut words: Vec<u64> = chunks.iter().collect();
    let rem = chunks.remainder_len();
    if rem > 0 {
        // `rem` is below 64, so the shift cannot overflow; the mask clears bits past `buf.len()`.
        let mask = (1u64 << rem) - 1;
        words.push(chunks.remainder_bits() & mask);
    }
    Bitmap::from_words(words, buf.len())
}

/// Converts an Arrow validity buffer into a [`Bitmap`] where a set bit is a valid row.
///
/// Returns `None` when there are no nulls, so a fully valid column stays non-nullable in `cetra`.
fn null_buffer_to_bitmap(
    nulls: Option<&NullBuffer>,
    len: usize,
) -> Result<Option<Bitmap>, FormatError> {
    match nulls {
        None => Ok(None),
        Some(n) if n.len() != len => Err(FormatError::InvalidBatch {
            reason: "null buffer length mismatch",
        }),
        Some(n) if n.null_count() == 0 => Ok(None),
        Some(n) => Ok(Some(boolean_buffer_to_bitmap(n.inner())?)),
    }
}

/// Rebases `n + 1` Arrow offsets to `u32` offsets starting at 0.
///
/// Returns the absolute `(start, end)` range the offsets cover in the child buffer, so the caller
/// can slice the child values or the byte buffer, and the rebased offsets.
fn rebase_offsets<O: Copy + Into<i64>>(
    offsets: &[O],
) -> Result<(usize, usize, Vec<u32>), FormatError> {
    let (Some(&first), Some(&last)) = (offsets.first(), offsets.last()) else {
        return Err(FormatError::InvalidBatch {
            reason: "arrow offsets cannot be empty",
        });
    };
    let first: i64 = first.into();
    let last: i64 = last.into();
    if first < 0 || last < first {
        return Err(FormatError::InvalidBatch {
            reason: "arrow offsets do not form a valid range",
        });
    }
    let start = usize::try_from(first).map_err(|_| FormatError::Overflow {
        reason: "arrow offset exceeds usize::MAX",
    })?;
    let end = usize::try_from(last).map_err(|_| FormatError::Overflow {
        reason: "arrow offset exceeds usize::MAX",
    })?;
    let mut rebased = Vec::with_capacity(offsets.len());
    for &offset in offsets {
        let offset: i64 = offset.into();
        if offset < first {
            return Err(FormatError::InvalidBatch {
                reason: "non-monotonic arrow offset",
            });
        }
        rebased.push(
            u32::try_from(offset - first).map_err(|_| FormatError::Overflow {
                reason: "arrow offset exceeds u32::MAX",
            })?,
        );
    }
    Ok((start, end, rebased))
}

/// Rebased offsets and the copied bytes they index, for `Utf8`/`LargeUtf8`/`Binary`/`LargeBinary`.
fn varlen_parts<O: Copy + Into<i64>>(
    offsets: &[O],
    data: &[u8],
) -> Result<(Vec<u32>, Vec<u8>), FormatError> {
    let (start, end, rebased) = rebase_offsets(offsets)?;
    let bytes = data.get(start..end).ok_or(FormatError::InvalidBatch {
        reason: "arrow byte offsets exceed the value buffer",
    })?;
    Ok((rebased, bytes.to_vec()))
}

/// Offsets and bytes for a view array; `value` returns `None` for a null row.
fn view_parts<'a>(
    len: usize,
    value: impl Fn(usize) -> Option<&'a [u8]>,
) -> Result<(Vec<u32>, Vec<u8>), FormatError> {
    let mut offsets = Vec::with_capacity(len + 1);
    let mut bytes = Vec::new();
    offsets.push(0);
    for row in 0..len {
        if let Some(v) = value(row) {
            bytes.extend_from_slice(v);
        }
        offsets.push(
            u32::try_from(bytes.len()).map_err(|_| FormatError::Overflow {
                reason: "view array bytes exceed u32::MAX",
            })?,
        );
    }
    Ok((offsets, bytes))
}

/// Rebased list offsets and the child slice they cover.
fn list_child<O: Copy + Into<i64>>(
    offsets: &[O],
    values: &dyn Array,
) -> Result<(Vec<u32>, ArrayRef), FormatError> {
    let (start, end, rebased) = rebase_offsets(offsets)?;
    if end > values.len() {
        return Err(FormatError::InvalidBatch {
            reason: "list offsets exceed the child array length",
        });
    }
    Ok((rebased, values.slice(start, end - start)))
}

fn decimal128_flat(values: Vec<i128>, expected: &PhysicalType) -> Result<DecodedFlat, FormatError> {
    let PhysicalType::Decimal128 { precision, scale } = expected else {
        return Err(mismatch());
    };
    Ok(DecodedFlat::Decimal128 {
        values,
        precision: *precision,
        scale: *scale,
    })
}

fn decimal256_flat(
    values: Vec<[u8; 32]>,
    expected: &PhysicalType,
) -> Result<DecodedFlat, FormatError> {
    let PhysicalType::Decimal256 { precision, scale } = expected else {
        return Err(mismatch());
    };
    Ok(DecodedFlat::Decimal256 {
        values,
        precision: *precision,
        scale: *scale,
    })
}

/// Converts one Arrow array, keeping `Dictionary` and `RunEndEncoded` encodings.
fn arrow_array_to_decoded_column(
    array: &dyn Array,
    expected: &PhysicalType,
) -> Result<DecodedColumn, FormatError> {
    match array.data_type() {
        DataType::Dictionary(key, _) => match key.as_ref() {
            DataType::Int8 => dict_to_decoded::<Int8Type>(array, expected),
            DataType::Int16 => dict_to_decoded::<Int16Type>(array, expected),
            DataType::Int32 => dict_to_decoded::<Int32Type>(array, expected),
            DataType::Int64 => dict_to_decoded::<Int64Type>(array, expected),
            DataType::UInt8 => dict_to_decoded::<UInt8Type>(array, expected),
            DataType::UInt16 => dict_to_decoded::<UInt16Type>(array, expected),
            DataType::UInt32 => dict_to_decoded::<UInt32Type>(array, expected),
            DataType::UInt64 => dict_to_decoded::<UInt64Type>(array, expected),
            _ => Err(FormatError::InvalidBatch {
                reason: "dictionary key type must be an integer type",
            }),
        },
        DataType::RunEndEncoded(run_ends, _) => match run_ends.data_type() {
            DataType::Int16 => run_to_decoded::<Int16Type>(array, expected),
            DataType::Int32 => run_to_decoded::<Int32Type>(array, expected),
            DataType::Int64 => run_to_decoded::<Int64Type>(array, expected),
            _ => Err(FormatError::InvalidBatch {
                reason: "run-end index must be Int16, Int32 or Int64",
            }),
        },
        _ => Ok(DecodedColumn::Flat(arrow_array_to_flat_column(
            array, expected,
        )?)),
    }
}

fn dict_to_decoded<K>(
    array: &dyn Array,
    expected: &PhysicalType,
) -> Result<DecodedColumn, FormatError>
where
    K: ArrowDictionaryKeyType,
    K::Native: Into<i128>,
{
    let dict = downcast::<DictionaryArray<K>>(array)?;
    let values = arrow_array_to_flat_column(dict.values().as_ref(), expected)?;
    let value_count = values.len();
    let mut codes = Vec::with_capacity(dict.len());
    for row in 0..dict.len() {
        if dict.is_null(row) {
            codes.push(0);
            continue;
        }
        let key: i128 = dict.keys().value(row).into();
        if key < 0 {
            return Err(FormatError::InvalidBatch {
                reason: "negative dictionary key",
            });
        }
        let code = u32::try_from(key).map_err(|_| FormatError::Overflow {
            reason: "dictionary key exceeds u32::MAX",
        })?;
        if !usize::try_from(code).is_ok_and(|c| c < value_count) {
            return Err(FormatError::InvalidBatch {
                reason: "dictionary key out of bounds",
            });
        }
        codes.push(code);
    }
    let nulls = null_buffer_to_bitmap(dict.nulls(), dict.len())?;
    Ok(DecodedColumn::Dict(DecodedDictColumn::try_new(
        Arc::new(values),
        codes,
        nulls,
    )?))
}

fn run_to_decoded<R>(
    array: &dyn Array,
    expected: &PhysicalType,
) -> Result<DecodedColumn, FormatError>
where
    R: RunEndIndexType,
    R::Native: Into<i64>,
{
    let run = downcast::<RunArray<R>>(array)?;
    if run.is_empty() {
        return Ok(DecodedColumn::Rle(DecodedRleColumn::try_new(
            Arc::new(DecodedFlatColumn::empty(expected)),
            Vec::new(),
        )?));
    }
    let start = run.get_start_physical_index();
    let end = run.get_end_physical_index();
    let count = end
        .checked_sub(start)
        .and_then(|d| d.checked_add(1))
        .ok_or(FormatError::InvalidBatch {
            reason: "run-end physical range is invalid",
        })?;
    let physical_values = run.values().slice(start, count);
    let values = arrow_array_to_flat_column(physical_values.as_ref(), expected)?;

    let offset = i64::try_from(run.offset()).map_err(|_| FormatError::Overflow {
        reason: "run-end array offset exceeds i64::MAX",
    })?;
    let len = i64::try_from(run.len()).map_err(|_| FormatError::Overflow {
        reason: "run-end array length exceeds i64::MAX",
    })?;
    let mut run_ends = Vec::with_capacity(count);
    for physical in start..=end {
        let raw: i64 =
            (*run
                .run_ends()
                .values()
                .get(physical)
                .ok_or(FormatError::InvalidBatch {
                    reason: "run-end physical index out of bounds",
                })?)
            .into();
        let logical_end = raw.checked_sub(offset).ok_or(FormatError::Overflow {
            reason: "run-end offset subtraction overflows",
        })?;
        if logical_end <= 0 {
            return Err(FormatError::InvalidBatch {
                reason: "run-end must be greater than the array offset",
            });
        }
        let logical_end =
            u32::try_from(logical_end.min(len)).map_err(|_| FormatError::Overflow {
                reason: "rle run_end exceeds u32::MAX",
            })?;
        run_ends.push(logical_end);
    }
    Ok(DecodedColumn::Rle(DecodedRleColumn::try_new(
        Arc::new(values),
        run_ends,
    )?))
}

/// Converts one Arrow array that is not a `Dictionary` or `RunEndEncoded` wrapper.
fn arrow_array_to_flat_column(
    array: &dyn Array,
    expected: &PhysicalType,
) -> Result<DecodedFlatColumn, FormatError> {
    let nulls = match array.data_type() {
        DataType::Null => None,
        _ => null_buffer_to_bitmap(array.nulls(), array.len())?,
    };
    let data = match array.data_type() {
        DataType::Null => DecodedFlat::Null(array.len()),
        DataType::Boolean => {
            let values = downcast::<BooleanArray>(array)?.values();
            DecodedFlat::Bool(boolean_buffer_to_bitmap(values)?)
        }
        DataType::Int8 => DecodedFlat::Int8(primitive::<Int8Type>(array)?.to_vec()),
        DataType::Int16 => DecodedFlat::Int16(primitive::<Int16Type>(array)?.to_vec()),
        DataType::Int32 => DecodedFlat::Int32(primitive::<Int32Type>(array)?.to_vec()),
        DataType::Int64 => DecodedFlat::Int64(primitive::<Int64Type>(array)?.to_vec()),
        DataType::UInt8 => DecodedFlat::UInt8(primitive::<UInt8Type>(array)?.to_vec()),
        DataType::UInt16 => DecodedFlat::UInt16(primitive::<UInt16Type>(array)?.to_vec()),
        DataType::UInt32 => DecodedFlat::UInt32(primitive::<UInt32Type>(array)?.to_vec()),
        DataType::UInt64 => DecodedFlat::UInt64(primitive::<UInt64Type>(array)?.to_vec()),
        DataType::Float16 => DecodedFlat::Float16(
            primitive::<Float16Type>(array)?
                .iter()
                .map(|v| v.to_bits())
                .collect(),
        ),
        DataType::Float32 => DecodedFlat::Float32(primitive::<Float32Type>(array)?.to_vec()),
        DataType::Float64 => DecodedFlat::Float64(primitive::<Float64Type>(array)?.to_vec()),
        DataType::Decimal32(_, _) => decimal128_flat(
            primitive::<Decimal32Type>(array)?
                .iter()
                .map(|&v| i128::from(v))
                .collect(),
            expected,
        )?,
        DataType::Decimal64(_, _) => decimal128_flat(
            primitive::<Decimal64Type>(array)?
                .iter()
                .map(|&v| i128::from(v))
                .collect(),
            expected,
        )?,
        DataType::Decimal128(_, _) => {
            decimal128_flat(primitive::<Decimal128Type>(array)?.to_vec(), expected)?
        }
        DataType::Decimal256(_, _) => decimal256_flat(
            primitive::<Decimal256Type>(array)?
                .iter()
                .map(|v| v.to_le_bytes())
                .collect(),
            expected,
        )?,
        DataType::Date32 => DecodedFlat::Date32(primitive::<Date32Type>(array)?.to_vec()),
        DataType::Date64 => DecodedFlat::Date64(primitive::<Date64Type>(array)?.to_vec()),
        DataType::Time32(unit) => {
            let PhysicalType::Time32(expected_unit) = expected else {
                return Err(mismatch());
            };
            let values: Vec<i32> = match unit {
                ArrowTimeUnit::Second => primitive::<Time32SecondType>(array)?.to_vec(),
                ArrowTimeUnit::Millisecond => primitive::<Time32MillisecondType>(array)?.to_vec(),
                _ => return Err(mismatch()),
            };
            DecodedFlat::Time32 {
                values,
                unit: *expected_unit,
            }
        }
        DataType::Time64(unit) => {
            let PhysicalType::Time64(expected_unit) = expected else {
                return Err(mismatch());
            };
            let values: Vec<i64> = match unit {
                ArrowTimeUnit::Microsecond => primitive::<Time64MicrosecondType>(array)?.to_vec(),
                ArrowTimeUnit::Nanosecond => primitive::<Time64NanosecondType>(array)?.to_vec(),
                _ => return Err(mismatch()),
            };
            DecodedFlat::Time64 {
                values,
                unit: *expected_unit,
            }
        }
        DataType::Timestamp(unit, _) => {
            let PhysicalType::Timestamp {
                unit: expected_unit,
                tz,
            } = expected
            else {
                return Err(mismatch());
            };
            let values: Vec<i64> = match unit {
                ArrowTimeUnit::Second => primitive::<TimestampSecondType>(array)?.to_vec(),
                ArrowTimeUnit::Millisecond => {
                    primitive::<TimestampMillisecondType>(array)?.to_vec()
                }
                ArrowTimeUnit::Microsecond => {
                    primitive::<TimestampMicrosecondType>(array)?.to_vec()
                }
                ArrowTimeUnit::Nanosecond => primitive::<TimestampNanosecondType>(array)?.to_vec(),
            };
            DecodedFlat::Timestamp {
                values,
                unit: *expected_unit,
                tz: tz.clone(),
            }
        }
        DataType::Duration(unit) => {
            let PhysicalType::Duration(expected_unit) = expected else {
                return Err(mismatch());
            };
            let values: Vec<i64> = match unit {
                ArrowTimeUnit::Second => primitive::<DurationSecondType>(array)?.to_vec(),
                ArrowTimeUnit::Millisecond => primitive::<DurationMillisecondType>(array)?.to_vec(),
                ArrowTimeUnit::Microsecond => primitive::<DurationMicrosecondType>(array)?.to_vec(),
                ArrowTimeUnit::Nanosecond => primitive::<DurationNanosecondType>(array)?.to_vec(),
            };
            DecodedFlat::Duration {
                values,
                unit: *expected_unit,
            }
        }
        DataType::Interval(IntervalUnit::YearMonth) => DecodedFlat::Interval(
            primitive::<IntervalYearMonthType>(array)?
                .iter()
                .map(|&months| Interval {
                    months,
                    days: 0,
                    nanos: 0,
                })
                .collect(),
        ),
        DataType::Interval(IntervalUnit::DayTime) => DecodedFlat::Interval(
            primitive::<IntervalDayTimeType>(array)?
                .iter()
                .map(|v| Interval {
                    months: 0,
                    days: v.days,
                    nanos: i64::from(v.milliseconds) * 1_000_000,
                })
                .collect(),
        ),
        DataType::Interval(IntervalUnit::MonthDayNano) => DecodedFlat::Interval(
            primitive::<IntervalMonthDayNanoType>(array)?
                .iter()
                .map(|v| Interval {
                    months: v.months,
                    days: v.days,
                    nanos: v.nanoseconds,
                })
                .collect(),
        ),
        DataType::Utf8 => {
            let a = downcast::<StringArray>(array)?;
            let (offsets, bytes) = varlen_parts(a.value_offsets(), a.value_data())?;
            DecodedFlat::Utf8Raw(RawUtf8Buffer::try_new(offsets, bytes)?)
        }
        DataType::LargeUtf8 => {
            let a = downcast::<LargeStringArray>(array)?;
            let (offsets, bytes) = varlen_parts(a.value_offsets(), a.value_data())?;
            DecodedFlat::Utf8Raw(RawUtf8Buffer::try_new(offsets, bytes)?)
        }
        DataType::Utf8View => {
            let a = downcast::<StringViewArray>(array)?;
            let (offsets, bytes) = view_parts(a.len(), |row| {
                (!a.is_null(row)).then(|| a.value(row).as_bytes())
            })?;
            DecodedFlat::Utf8Raw(RawUtf8Buffer::try_new(offsets, bytes)?)
        }
        DataType::Binary => {
            let a = downcast::<BinaryArray>(array)?;
            let (offsets, bytes) = varlen_parts(a.value_offsets(), a.value_data())?;
            DecodedFlat::Binary(BinaryBuffer::try_new(offsets, bytes)?)
        }
        DataType::LargeBinary => {
            let a = downcast::<LargeBinaryArray>(array)?;
            let (offsets, bytes) = varlen_parts(a.value_offsets(), a.value_data())?;
            DecodedFlat::Binary(BinaryBuffer::try_new(offsets, bytes)?)
        }
        DataType::BinaryView => {
            let a = downcast::<BinaryViewArray>(array)?;
            let (offsets, bytes) =
                view_parts(a.len(), |row| (!a.is_null(row)).then(|| a.value(row)))?;
            DecodedFlat::Binary(BinaryBuffer::try_new(offsets, bytes)?)
        }
        DataType::FixedSizeBinary(width) => {
            // `FixedSizeBinaryArray::slice` pre-slices `value_data`, so the data starts at 0.
            let a = downcast::<FixedSizeBinaryArray>(array)?;
            let width_usize = usize::try_from(*width).map_err(|_| FormatError::InvalidBatch {
                reason: "fixed size binary width is negative",
            })?;
            let total = a
                .len()
                .checked_mul(width_usize)
                .ok_or(FormatError::Overflow {
                    reason: "fixed size binary length overflows",
                })?;
            let bytes = a
                .value_data()
                .get(..total)
                .ok_or(FormatError::InvalidBatch {
                    reason: "fixed size binary data shorter than its length",
                })?
                .to_vec();
            let width_u32 = u32::try_from(*width).map_err(|_| FormatError::Overflow {
                reason: "fixed size binary width exceeds u32::MAX",
            })?;
            DecodedFlat::FixedSizeBinary(FixedBinaryBuffer::try_new(width_u32, bytes)?)
        }
        DataType::List(_) => {
            let a = downcast::<ListArray>(array)?;
            let PhysicalType::List(item) = expected else {
                return Err(mismatch());
            };
            let (offsets, child) = list_child(a.value_offsets(), a.values().as_ref())?;
            DecodedFlat::List {
                item_type: item.as_ref().clone(),
                offsets,
                values: Box::new(arrow_array_to_decoded_column(child.as_ref(), item)?),
            }
        }
        DataType::LargeList(_) => {
            let a = downcast::<LargeListArray>(array)?;
            let PhysicalType::List(item) = expected else {
                return Err(mismatch());
            };
            let (offsets, child) = list_child(a.value_offsets(), a.values().as_ref())?;
            DecodedFlat::List {
                item_type: item.as_ref().clone(),
                offsets,
                values: Box::new(arrow_array_to_decoded_column(child.as_ref(), item)?),
            }
        }
        DataType::FixedSizeList(_, size) => {
            // `FixedSizeListArray::slice` pre-slices `values`, so the child data starts at 0.
            let a = downcast::<FixedSizeListArray>(array)?;
            let PhysicalType::FixedSizeList { item_type, len } = expected else {
                return Err(mismatch());
            };
            let width = usize::try_from(*size).map_err(|_| FormatError::InvalidBatch {
                reason: "fixed size list width is negative",
            })?;
            let child_len = a.len().checked_mul(width).ok_or(FormatError::Overflow {
                reason: "fixed size list child length overflows",
            })?;
            if child_len > a.values().len() {
                return Err(FormatError::InvalidBatch {
                    reason: "fixed size list child shorter than its length",
                });
            }
            let child = a.values().slice(0, child_len);
            DecodedFlat::FixedSizeList {
                item_type: item_type.as_ref().clone(),
                len: *len,
                values: Box::new(arrow_array_to_decoded_column(child.as_ref(), item_type)?),
            }
        }
        DataType::Map(_, _) => {
            let a = downcast::<MapArray>(array)?;
            if a.entries().null_count() != 0 {
                return Err(FormatError::InvalidBatch {
                    reason: "map entries struct cannot contain nulls",
                });
            }
            let (start, end, offsets) = rebase_offsets(a.value_offsets())?;
            if end > a.keys().len() || end > a.values().len() {
                return Err(FormatError::InvalidBatch {
                    reason: "map offsets exceed the entries length",
                });
            }
            let keys = a.keys().slice(start, end - start);
            let values = a.values().slice(start, end - start);
            if expected.is_map_utf8() {
                let (key_raw, key_nulls) = utf8_column(arrow_array_to_decoded_column(
                    keys.as_ref(),
                    &PhysicalType::Utf8,
                )?)?;
                if key_nulls.is_some() {
                    return Err(FormatError::InvalidBatch {
                        reason: "map keys cannot contain nulls",
                    });
                }
                let (value_raw, value_nulls) = utf8_column(arrow_array_to_decoded_column(
                    values.as_ref(),
                    &PhysicalType::Utf8,
                )?)?;
                DecodedFlat::MapUtf8(Box::new(MapUtf8Buffer::try_new(
                    offsets,
                    key_raw,
                    value_raw,
                    value_nulls,
                )?))
            } else {
                let PhysicalType::Map {
                    key_type,
                    value_type,
                    value_nullable,
                } = expected
                else {
                    return Err(mismatch());
                };
                DecodedFlat::Map {
                    key_type: key_type.as_ref().clone(),
                    value_type: value_type.as_ref().clone(),
                    value_nullable: *value_nullable,
                    offsets,
                    keys: Box::new(arrow_array_to_decoded_column(keys.as_ref(), key_type)?),
                    values: Box::new(arrow_array_to_decoded_column(values.as_ref(), value_type)?),
                }
            }
        }
        DataType::Struct(_) => {
            let a = downcast::<StructArray>(array)?;
            let PhysicalType::Struct(fields) = expected else {
                return Err(mismatch());
            };
            if a.columns().len() != fields.len() {
                return Err(mismatch());
            }
            let columns = a
                .columns()
                .iter()
                .zip(fields)
                .map(|(column, field)| {
                    arrow_array_to_decoded_column(column.as_ref(), &field.data_type)
                })
                .collect::<Result<Vec<_>, _>>()?;
            DecodedFlat::Struct {
                fields: fields.clone(),
                columns,
                row_count: a.len(),
            }
        }
        _ => {
            return Err(FormatError::UnsupportedType {
                reason: "arrow data type is unsupported in wire format v1",
            });
        }
    };
    DecodedFlatColumn::try_new(data, nulls)
}

/// Materializes a map key or value column and returns its raw UTF-8 buffer and nulls.
fn utf8_column(column: DecodedColumn) -> Result<(RawUtf8Buffer, Option<Bitmap>), FormatError> {
    let flat = match column {
        DecodedColumn::Flat(flat) => flat,
        other => other.materialize()?,
    };
    let (data, nulls) = flat.into_parts();
    match data {
        DecodedFlat::Utf8Raw(raw) => Ok((raw, nulls)),
        _ => Err(FormatError::InvalidBatch {
            reason: "map key and value columns must be UTF-8",
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{FormatField, ScalarValue, TimeUnit};
    use arrow_array::builder::{Int32Builder, ListBuilder, MapBuilder, StringBuilder};
    use arrow_array::types::{IntervalDayTime, IntervalMonthDayNano};
    use arrow_array::{
        Date32Array, Date64Array, Decimal32Array, Decimal64Array, Decimal128Array, Decimal256Array,
        DurationMillisecondArray, FixedSizeBinaryArray as FsbArray, Float32Array, Float64Array,
        Int8Array, Int16Array, Int32Array, Int64Array, IntervalDayTimeArray,
        IntervalMonthDayNanoArray, IntervalYearMonthArray, NullArray, Time32MillisecondArray,
        Time32SecondArray, Time64MicrosecondArray, Time64NanosecondArray,
        TimestampMicrosecondArray, UInt8Array, UInt16Array, UInt32Array, UInt64Array,
    };
    use arrow_array::{RecordBatchOptions, make_array};
    use arrow_buffer::{Buffer, OffsetBuffer, i256};
    use arrow_data::ArrayData;
    use arrow_schema::{Field, Fields, Schema, UnionFields};

    fn s(v: &str) -> Option<ScalarValue> {
        Some(ScalarValue::Utf8(v.to_owned()))
    }

    fn check_column(col: &DecodedColumn, expected: &[Option<ScalarValue>]) {
        assert_eq!(col.len(), expected.len(), "column length");
        for (row, want) in expected.iter().enumerate() {
            match want {
                None => assert!(col.is_null(row), "row {row} should be null"),
                Some(v) => {
                    assert!(!col.is_null(row), "row {row} should not be null");
                    assert_eq!(col.get_scalar(row).expect("scalar"), *v, "row {row}");
                }
            }
        }
    }

    fn one_column_batch(
        name: &str,
        array: ArrayRef,
        nullable: bool,
    ) -> (Arc<FormatSchema>, RecordBatch) {
        let field = Field::new(name, array.data_type().clone(), nullable);
        let schema = Arc::new(Schema::new(vec![field]));
        let batch = RecordBatch::try_new(schema.clone(), vec![array]).expect("batch");
        let format = Arc::new(arrow_schema_to_format(schema.as_ref()).expect("format"));
        (format, batch)
    }

    #[test]
    fn record_batch_to_decoded_batch_all_v1_types_and_slices() {
        let (schema, batch, expected) = all_types_batch();
        let format = Arc::new(arrow_schema_to_format(schema.as_ref()).expect("format"));
        let decoded = record_batch_to_decoded_batch(&batch, &format).expect("convert");
        assert_eq!(decoded.num_rows(), 7);
        for (idx, rows) in expected.iter().enumerate() {
            check_column(decoded.column(idx).expect("column"), rows);
        }
        assert!(matches!(
            decoded.column(column_index(&schema, "dict_i8")).expect("c"),
            DecodedColumn::Dict(_)
        ));
        assert!(matches!(
            decoded
                .column(column_index(&schema, "dict_i32_large"))
                .expect("c"),
            DecodedColumn::Dict(_)
        ));
        assert!(matches!(
            decoded.column(column_index(&schema, "rle_i16")).expect("c"),
            DecodedColumn::Rle(_)
        ));
        assert!(matches!(
            decoded.column(column_index(&schema, "rle_i32")).expect("c"),
            DecodedColumn::Rle(_)
        ));
        assert!(matches!(
            decoded.column(column_index(&schema, "rle_i64")).expect("c"),
            DecodedColumn::Rle(_)
        ));
        assert!(
            matches!(decoded.column(column_index(&schema, "map_utf8")).expect("c"), DecodedColumn::Flat(f) if matches!(f.data(), DecodedFlat::MapUtf8(_)))
        );
        assert!(
            matches!(decoded.column(column_index(&schema, "map_utf8_dict_rle")).expect("c"), DecodedColumn::Flat(f) if matches!(f.data(), DecodedFlat::MapUtf8(_)))
        );
        assert!(
            matches!(decoded.column(column_index(&schema, "map_non_null")).expect("c"), DecodedColumn::Flat(f) if matches!(f.data(), DecodedFlat::Map { .. }))
        );

        // Slice [2, 7): every column must equal the same rows of the full conversion.
        let sliced_batch = batch.slice(2, 5);
        let sliced = record_batch_to_decoded_batch(&sliced_batch, &format).expect("convert slice");
        assert_eq!(sliced.num_rows(), 5);
        for (idx, rows) in expected.iter().enumerate() {
            check_column(sliced.column(idx).expect("column"), &rows[2..7]);
        }
    }

    /// Column name -> index in the schema.
    fn column_index(schema: &Schema, name: &str) -> usize {
        schema.index_of(name).expect("column name")
    }

    /// Expected rows per column (`None` = null), in schema order.
    type Expected = Vec<Vec<Option<ScalarValue>>>;

    fn all_types_batch() -> (Arc<Schema>, RecordBatch, Expected) {
        let mut fields: Vec<Field> = Vec::new();
        let mut columns: Vec<ArrayRef> = Vec::new();
        let mut expected: Expected = Vec::new();
        let mut push = |name: &str, array: ArrayRef, rows: Vec<Option<ScalarValue>>| {
            fields.push(Field::new(name, array.data_type().clone(), true));
            columns.push(array);
            expected.push(rows);
        };
        use ScalarValue as V;

        push("null", Arc::new(NullArray::new(7)), vec![None; 7]);
        push(
            "bool",
            Arc::new(BooleanArray::from(vec![
                Some(true),
                None,
                Some(false),
                Some(true),
                Some(false),
                None,
                Some(true),
            ])),
            vec![
                Some(V::Bool(true)),
                None,
                Some(V::Bool(false)),
                Some(V::Bool(true)),
                Some(V::Bool(false)),
                None,
                Some(V::Bool(true)),
            ],
        );
        push(
            "i8",
            Arc::new(Int8Array::from(vec![
                Some(-1),
                None,
                Some(2),
                Some(3),
                Some(-4),
                Some(5),
                Some(6),
            ])),
            vec![
                Some(V::Int8(-1)),
                None,
                Some(V::Int8(2)),
                Some(V::Int8(3)),
                Some(V::Int8(-4)),
                Some(V::Int8(5)),
                Some(V::Int8(6)),
            ],
        );
        push(
            "i16",
            Arc::new(Int16Array::from(vec![
                Some(-1),
                None,
                Some(2),
                Some(3),
                Some(-4),
                Some(5),
                Some(6),
            ])),
            vec![
                Some(V::Int16(-1)),
                None,
                Some(V::Int16(2)),
                Some(V::Int16(3)),
                Some(V::Int16(-4)),
                Some(V::Int16(5)),
                Some(V::Int16(6)),
            ],
        );
        push(
            "i32",
            Arc::new(Int32Array::from(vec![
                Some(-1),
                None,
                Some(2),
                Some(3),
                Some(-4),
                Some(5),
                Some(6),
            ])),
            vec![
                Some(V::Int32(-1)),
                None,
                Some(V::Int32(2)),
                Some(V::Int32(3)),
                Some(V::Int32(-4)),
                Some(V::Int32(5)),
                Some(V::Int32(6)),
            ],
        );
        push(
            "i64",
            Arc::new(Int64Array::from(vec![
                Some(-1),
                None,
                Some(2),
                Some(3),
                Some(-4),
                Some(5),
                Some(6),
            ])),
            vec![
                Some(V::Int64(-1)),
                None,
                Some(V::Int64(2)),
                Some(V::Int64(3)),
                Some(V::Int64(-4)),
                Some(V::Int64(5)),
                Some(V::Int64(6)),
            ],
        );
        push(
            "u8",
            Arc::new(UInt8Array::from(vec![
                Some(1),
                None,
                Some(2),
                Some(3),
                Some(4),
                Some(5),
                Some(6),
            ])),
            vec![
                Some(V::UInt8(1)),
                None,
                Some(V::UInt8(2)),
                Some(V::UInt8(3)),
                Some(V::UInt8(4)),
                Some(V::UInt8(5)),
                Some(V::UInt8(6)),
            ],
        );
        push(
            "u16",
            Arc::new(UInt16Array::from(vec![
                Some(1),
                None,
                Some(2),
                Some(3),
                Some(4),
                Some(5),
                Some(6),
            ])),
            vec![
                Some(V::UInt16(1)),
                None,
                Some(V::UInt16(2)),
                Some(V::UInt16(3)),
                Some(V::UInt16(4)),
                Some(V::UInt16(5)),
                Some(V::UInt16(6)),
            ],
        );
        push(
            "u32",
            Arc::new(UInt32Array::from(vec![
                Some(1),
                None,
                Some(2),
                Some(3),
                Some(4),
                Some(5),
                Some(6),
            ])),
            vec![
                Some(V::UInt32(1)),
                None,
                Some(V::UInt32(2)),
                Some(V::UInt32(3)),
                Some(V::UInt32(4)),
                Some(V::UInt32(5)),
                Some(V::UInt32(6)),
            ],
        );
        push(
            "u64",
            Arc::new(UInt64Array::from(vec![
                Some(1),
                None,
                Some(2),
                Some(3),
                Some(4),
                Some(5),
                Some(6),
            ])),
            vec![
                Some(V::UInt64(1)),
                None,
                Some(V::UInt64(2)),
                Some(V::UInt64(3)),
                Some(V::UInt64(4)),
                Some(V::UInt64(5)),
                Some(V::UInt64(6)),
            ],
        );
        // 1.5 = 0x3E00, 2.0 = 0x4000, -1.0 = 0xBC00 in IEEE-754 binary16.
        let f16_data = ArrayData::builder(DataType::Float16)
            .len(7)
            .add_buffer(Buffer::from_vec(vec![
                0x3E00u16, 0, 0x4000, 0xBC00, 0, 0, 0,
            ]))
            .nulls(Some(NullBuffer::from(vec![
                true, false, true, true, false, true, true,
            ])))
            .build()
            .expect("float16 data");
        push(
            "f16",
            Arc::new(arrow_array::Float16Array::from(f16_data)),
            vec![
                Some(V::Float16(0x3E00)),
                None,
                Some(V::Float16(0x4000)),
                Some(V::Float16(0xBC00)),
                None,
                Some(V::Float16(0)),
                Some(V::Float16(0)),
            ],
        );
        push(
            "f32",
            Arc::new(Float32Array::from(vec![
                Some(1.5f32),
                None,
                Some(2.0),
                Some(-1.0),
                Some(0.0),
                Some(3.25),
                Some(4.0),
            ])),
            vec![
                Some(V::Float32(1.5)),
                None,
                Some(V::Float32(2.0)),
                Some(V::Float32(-1.0)),
                Some(V::Float32(0.0)),
                Some(V::Float32(3.25)),
                Some(V::Float32(4.0)),
            ],
        );
        push(
            "f64",
            Arc::new(Float64Array::from(vec![
                Some(1.5f64),
                None,
                Some(2.0),
                Some(-1.0),
                Some(0.0),
                Some(3.25),
                Some(4.0),
            ])),
            vec![
                Some(V::Float64(1.5)),
                None,
                Some(V::Float64(2.0)),
                Some(V::Float64(-1.0)),
                Some(V::Float64(0.0)),
                Some(V::Float64(3.25)),
                Some(V::Float64(4.0)),
            ],
        );
        let d32 = Decimal32Array::from(vec![
            Some(12345),
            None,
            Some(-1),
            Some(0),
            Some(7),
            Some(8),
            Some(9),
        ])
        .with_precision_and_scale(9, 2)
        .expect("d32");
        push(
            "dec32",
            Arc::new(d32),
            vec![
                Some(V::Decimal128 {
                    value: 12345,
                    precision: 9,
                    scale: 2,
                }),
                None,
                Some(V::Decimal128 {
                    value: -1,
                    precision: 9,
                    scale: 2,
                }),
                Some(V::Decimal128 {
                    value: 0,
                    precision: 9,
                    scale: 2,
                }),
                Some(V::Decimal128 {
                    value: 7,
                    precision: 9,
                    scale: 2,
                }),
                Some(V::Decimal128 {
                    value: 8,
                    precision: 9,
                    scale: 2,
                }),
                Some(V::Decimal128 {
                    value: 9,
                    precision: 9,
                    scale: 2,
                }),
            ],
        );
        let d64 = Decimal64Array::from(vec![
            Some(-5),
            None,
            Some(6),
            Some(0),
            Some(7),
            Some(8),
            Some(9),
        ])
        .with_precision_and_scale(18, 3)
        .expect("d64");
        push(
            "dec64",
            Arc::new(d64),
            vec![
                Some(V::Decimal128 {
                    value: -5,
                    precision: 18,
                    scale: 3,
                }),
                None,
                Some(V::Decimal128 {
                    value: 6,
                    precision: 18,
                    scale: 3,
                }),
                Some(V::Decimal128 {
                    value: 0,
                    precision: 18,
                    scale: 3,
                }),
                Some(V::Decimal128 {
                    value: 7,
                    precision: 18,
                    scale: 3,
                }),
                Some(V::Decimal128 {
                    value: 8,
                    precision: 18,
                    scale: 3,
                }),
                Some(V::Decimal128 {
                    value: 9,
                    precision: 18,
                    scale: 3,
                }),
            ],
        );
        let d128 = Decimal128Array::from(vec![
            Some(10i128),
            None,
            Some(-20),
            Some(0),
            Some(30),
            Some(40),
            Some(50),
        ])
        .with_precision_and_scale(38, 4)
        .expect("d128");
        push(
            "dec128",
            Arc::new(d128),
            vec![
                Some(V::Decimal128 {
                    value: 10,
                    precision: 38,
                    scale: 4,
                }),
                None,
                Some(V::Decimal128 {
                    value: -20,
                    precision: 38,
                    scale: 4,
                }),
                Some(V::Decimal128 {
                    value: 0,
                    precision: 38,
                    scale: 4,
                }),
                Some(V::Decimal128 {
                    value: 30,
                    precision: 38,
                    scale: 4,
                }),
                Some(V::Decimal128 {
                    value: 40,
                    precision: 38,
                    scale: 4,
                }),
                Some(V::Decimal128 {
                    value: 50,
                    precision: 38,
                    scale: 4,
                }),
            ],
        );
        let d256 = Decimal256Array::from(vec![
            Some(i256::from_i128(-7)),
            None,
            Some(i256::from_i128(8)),
            Some(i256::from_i128(0)),
            Some(i256::from_i128(9)),
            Some(i256::from_i128(10)),
            Some(i256::from_i128(11)),
        ])
        .with_precision_and_scale(76, 5)
        .expect("d256");
        let le = |v: i128| i256::from_i128(v).to_le_bytes();
        push(
            "dec256",
            Arc::new(d256),
            vec![
                Some(V::Decimal256 {
                    value: le(-7),
                    precision: 76,
                    scale: 5,
                }),
                None,
                Some(V::Decimal256 {
                    value: le(8),
                    precision: 76,
                    scale: 5,
                }),
                Some(V::Decimal256 {
                    value: le(0),
                    precision: 76,
                    scale: 5,
                }),
                Some(V::Decimal256 {
                    value: le(9),
                    precision: 76,
                    scale: 5,
                }),
                Some(V::Decimal256 {
                    value: le(10),
                    precision: 76,
                    scale: 5,
                }),
                Some(V::Decimal256 {
                    value: le(11),
                    precision: 76,
                    scale: 5,
                }),
            ],
        );
        push(
            "date32",
            Arc::new(Date32Array::from(vec![
                Some(1),
                None,
                Some(-1),
                Some(0),
                Some(2),
                Some(3),
                Some(4),
            ])),
            vec![
                Some(V::Date32(1)),
                None,
                Some(V::Date32(-1)),
                Some(V::Date32(0)),
                Some(V::Date32(2)),
                Some(V::Date32(3)),
                Some(V::Date32(4)),
            ],
        );
        push(
            "date64",
            Arc::new(Date64Array::from(vec![
                Some(1),
                None,
                Some(-1),
                Some(0),
                Some(2),
                Some(3),
                Some(4),
            ])),
            vec![
                Some(V::Date64(1)),
                None,
                Some(V::Date64(-1)),
                Some(V::Date64(0)),
                Some(V::Date64(2)),
                Some(V::Date64(3)),
                Some(V::Date64(4)),
            ],
        );
        push(
            "time32_s",
            Arc::new(Time32SecondArray::from(vec![
                Some(1),
                None,
                Some(2),
                Some(3),
                Some(4),
                Some(5),
                Some(6),
            ])),
            vec![
                Some(V::Time32 {
                    value: 1,
                    unit: TimeUnit::Second,
                }),
                None,
                Some(V::Time32 {
                    value: 2,
                    unit: TimeUnit::Second,
                }),
                Some(V::Time32 {
                    value: 3,
                    unit: TimeUnit::Second,
                }),
                Some(V::Time32 {
                    value: 4,
                    unit: TimeUnit::Second,
                }),
                Some(V::Time32 {
                    value: 5,
                    unit: TimeUnit::Second,
                }),
                Some(V::Time32 {
                    value: 6,
                    unit: TimeUnit::Second,
                }),
            ],
        );
        push(
            "time32_ms",
            Arc::new(Time32MillisecondArray::from(vec![
                Some(1),
                None,
                Some(2),
                Some(3),
                Some(4),
                Some(5),
                Some(6),
            ])),
            vec![
                Some(V::Time32 {
                    value: 1,
                    unit: TimeUnit::Millisecond,
                }),
                None,
                Some(V::Time32 {
                    value: 2,
                    unit: TimeUnit::Millisecond,
                }),
                Some(V::Time32 {
                    value: 3,
                    unit: TimeUnit::Millisecond,
                }),
                Some(V::Time32 {
                    value: 4,
                    unit: TimeUnit::Millisecond,
                }),
                Some(V::Time32 {
                    value: 5,
                    unit: TimeUnit::Millisecond,
                }),
                Some(V::Time32 {
                    value: 6,
                    unit: TimeUnit::Millisecond,
                }),
            ],
        );
        push(
            "time64_us",
            Arc::new(Time64MicrosecondArray::from(vec![
                Some(1),
                None,
                Some(2),
                Some(3),
                Some(4),
                Some(5),
                Some(6),
            ])),
            vec![
                Some(V::Time64 {
                    value: 1,
                    unit: TimeUnit::Microsecond,
                }),
                None,
                Some(V::Time64 {
                    value: 2,
                    unit: TimeUnit::Microsecond,
                }),
                Some(V::Time64 {
                    value: 3,
                    unit: TimeUnit::Microsecond,
                }),
                Some(V::Time64 {
                    value: 4,
                    unit: TimeUnit::Microsecond,
                }),
                Some(V::Time64 {
                    value: 5,
                    unit: TimeUnit::Microsecond,
                }),
                Some(V::Time64 {
                    value: 6,
                    unit: TimeUnit::Microsecond,
                }),
            ],
        );
        push(
            "time64_ns",
            Arc::new(Time64NanosecondArray::from(vec![
                Some(1),
                None,
                Some(2),
                Some(3),
                Some(4),
                Some(5),
                Some(6),
            ])),
            vec![
                Some(V::Time64 {
                    value: 1,
                    unit: TimeUnit::Nanosecond,
                }),
                None,
                Some(V::Time64 {
                    value: 2,
                    unit: TimeUnit::Nanosecond,
                }),
                Some(V::Time64 {
                    value: 3,
                    unit: TimeUnit::Nanosecond,
                }),
                Some(V::Time64 {
                    value: 4,
                    unit: TimeUnit::Nanosecond,
                }),
                Some(V::Time64 {
                    value: 5,
                    unit: TimeUnit::Nanosecond,
                }),
                Some(V::Time64 {
                    value: 6,
                    unit: TimeUnit::Nanosecond,
                }),
            ],
        );
        // `Some("")` canonicalizes to a naive timestamp on the way in.
        let ts = TimestampMicrosecondArray::from(vec![
            Some(10),
            None,
            Some(20),
            Some(30),
            Some(40),
            Some(50),
            Some(60),
        ])
        .with_timezone("");
        push(
            "ts_us",
            Arc::new(ts),
            vec![
                Some(V::Timestamp {
                    value: 10,
                    unit: TimeUnit::Microsecond,
                    tz: None,
                }),
                None,
                Some(V::Timestamp {
                    value: 20,
                    unit: TimeUnit::Microsecond,
                    tz: None,
                }),
                Some(V::Timestamp {
                    value: 30,
                    unit: TimeUnit::Microsecond,
                    tz: None,
                }),
                Some(V::Timestamp {
                    value: 40,
                    unit: TimeUnit::Microsecond,
                    tz: None,
                }),
                Some(V::Timestamp {
                    value: 50,
                    unit: TimeUnit::Microsecond,
                    tz: None,
                }),
                Some(V::Timestamp {
                    value: 60,
                    unit: TimeUnit::Microsecond,
                    tz: None,
                }),
            ],
        );
        push(
            "duration_ms",
            Arc::new(DurationMillisecondArray::from(vec![
                Some(1),
                None,
                Some(2),
                Some(3),
                Some(4),
                Some(5),
                Some(6),
            ])),
            vec![
                Some(V::Duration {
                    value: 1,
                    unit: TimeUnit::Millisecond,
                }),
                None,
                Some(V::Duration {
                    value: 2,
                    unit: TimeUnit::Millisecond,
                }),
                Some(V::Duration {
                    value: 3,
                    unit: TimeUnit::Millisecond,
                }),
                Some(V::Duration {
                    value: 4,
                    unit: TimeUnit::Millisecond,
                }),
                Some(V::Duration {
                    value: 5,
                    unit: TimeUnit::Millisecond,
                }),
                Some(V::Duration {
                    value: 6,
                    unit: TimeUnit::Millisecond,
                }),
            ],
        );
        push(
            "interval_ym",
            Arc::new(IntervalYearMonthArray::from(vec![
                Some(14),
                None,
                Some(-1),
                Some(0),
                Some(1),
                Some(2),
                Some(3),
            ])),
            vec![
                Some(V::Interval(Interval {
                    months: 14,
                    days: 0,
                    nanos: 0,
                })),
                None,
                Some(V::Interval(Interval {
                    months: -1,
                    days: 0,
                    nanos: 0,
                })),
                Some(V::Interval(Interval {
                    months: 0,
                    days: 0,
                    nanos: 0,
                })),
                Some(V::Interval(Interval {
                    months: 1,
                    days: 0,
                    nanos: 0,
                })),
                Some(V::Interval(Interval {
                    months: 2,
                    days: 0,
                    nanos: 0,
                })),
                Some(V::Interval(Interval {
                    months: 3,
                    days: 0,
                    nanos: 0,
                })),
            ],
        );
        push(
            "interval_dt",
            Arc::new(IntervalDayTimeArray::from(vec![
                Some(IntervalDayTime::new(1, 500)),
                None,
                Some(IntervalDayTime::new(-2, 0)),
                Some(IntervalDayTime::new(0, 0)),
                Some(IntervalDayTime::new(3, 0)),
                Some(IntervalDayTime::new(4, 0)),
                Some(IntervalDayTime::new(5, 0)),
            ])),
            vec![
                Some(V::Interval(Interval {
                    months: 0,
                    days: 1,
                    nanos: 500_000_000,
                })),
                None,
                Some(V::Interval(Interval {
                    months: 0,
                    days: -2,
                    nanos: 0,
                })),
                Some(V::Interval(Interval {
                    months: 0,
                    days: 0,
                    nanos: 0,
                })),
                Some(V::Interval(Interval {
                    months: 0,
                    days: 3,
                    nanos: 0,
                })),
                Some(V::Interval(Interval {
                    months: 0,
                    days: 4,
                    nanos: 0,
                })),
                Some(V::Interval(Interval {
                    months: 0,
                    days: 5,
                    nanos: 0,
                })),
            ],
        );
        push(
            "interval_mdn",
            Arc::new(IntervalMonthDayNanoArray::from(vec![
                Some(IntervalMonthDayNano::new(1, 2, 3)),
                None,
                Some(IntervalMonthDayNano::new(0, 0, 0)),
                Some(IntervalMonthDayNano::new(0, 0, 0)),
                Some(IntervalMonthDayNano::new(0, 0, 0)),
                Some(IntervalMonthDayNano::new(0, 0, 0)),
                Some(IntervalMonthDayNano::new(0, 0, 0)),
            ])),
            vec![
                Some(V::Interval(Interval {
                    months: 1,
                    days: 2,
                    nanos: 3,
                })),
                None,
                Some(V::Interval(Interval {
                    months: 0,
                    days: 0,
                    nanos: 0,
                })),
                Some(V::Interval(Interval {
                    months: 0,
                    days: 0,
                    nanos: 0,
                })),
                Some(V::Interval(Interval {
                    months: 0,
                    days: 0,
                    nanos: 0,
                })),
                Some(V::Interval(Interval {
                    months: 0,
                    days: 0,
                    nanos: 0,
                })),
                Some(V::Interval(Interval {
                    months: 0,
                    days: 0,
                    nanos: 0,
                })),
            ],
        );

        let strings = vec![
            Some("a"),
            Some(""),
            None,
            Some("é"),
            Some("bc"),
            Some(""),
            None,
        ];
        let string_rows = vec![s("a"), s(""), None, s("é"), s("bc"), s(""), None];
        push(
            "utf8",
            Arc::new(StringArray::from(strings.clone())),
            string_rows.clone(),
        );
        push(
            "large_utf8",
            Arc::new(LargeStringArray::from(strings.clone())),
            string_rows.clone(),
        );
        push(
            "utf8_view",
            Arc::new(StringViewArray::from(strings.clone())),
            string_rows,
        );
        let bins: Vec<Option<&[u8]>> = vec![
            Some(b"a"),
            Some(b""),
            None,
            Some(b"\x00\xff"),
            Some(b"bc"),
            Some(b""),
            None,
        ];
        let bin_rows = vec![
            Some(V::Binary(b"a".to_vec())),
            Some(V::Binary(Vec::new())),
            None,
            Some(V::Binary(vec![0, 255])),
            Some(V::Binary(b"bc".to_vec())),
            Some(V::Binary(Vec::new())),
            None,
        ];
        push(
            "binary",
            Arc::new(BinaryArray::from(bins.clone())),
            bin_rows.clone(),
        );
        push(
            "large_binary",
            Arc::new(LargeBinaryArray::from(bins.clone())),
            bin_rows.clone(),
        );
        push(
            "binary_view",
            Arc::new(BinaryViewArray::from(bins.clone())),
            bin_rows,
        );
        let fsb = FsbArray::try_from_sparse_iter_with_size(
            vec![
                Some(vec![1u8, 2]),
                None,
                Some(vec![3, 4]),
                Some(vec![5, 6]),
                Some(vec![7, 8]),
                Some(vec![9, 10]),
                Some(vec![11, 12]),
            ]
            .into_iter(),
            2,
        )
        .expect("fsb");
        push(
            "fixed_binary",
            Arc::new(fsb),
            vec![
                Some(V::FixedSizeBinary(vec![1, 2])),
                None,
                Some(V::FixedSizeBinary(vec![3, 4])),
                Some(V::FixedSizeBinary(vec![5, 6])),
                Some(V::FixedSizeBinary(vec![7, 8])),
                Some(V::FixedSizeBinary(vec![9, 10])),
                Some(V::FixedSizeBinary(vec![11, 12])),
            ],
        );

        let list = ListArray::from_iter_primitive::<Int32Type, _, _>(vec![
            Some(vec![Some(1), Some(2)]),
            None,
            Some(vec![]),
            Some(vec![Some(3)]),
            Some(vec![Some(4), Some(5)]),
            Some(vec![]),
            Some(vec![Some(6)]),
        ]);
        push(
            "list_i32",
            Arc::new(list),
            vec![
                Some(V::List {
                    item_type: PhysicalType::Int32,
                    values: vec![V::Int32(1), V::Int32(2)],
                }),
                None,
                Some(V::List {
                    item_type: PhysicalType::Int32,
                    values: vec![],
                }),
                Some(V::List {
                    item_type: PhysicalType::Int32,
                    values: vec![V::Int32(3)],
                }),
                Some(V::List {
                    item_type: PhysicalType::Int32,
                    values: vec![V::Int32(4), V::Int32(5)],
                }),
                Some(V::List {
                    item_type: PhysicalType::Int32,
                    values: vec![],
                }),
                Some(V::List {
                    item_type: PhysicalType::Int32,
                    values: vec![V::Int32(6)],
                }),
            ],
        );
        let large_child = LargeStringArray::from(vec![Some("x"), None, Some("z")]);
        let large_list = LargeListArray::try_new(
            Arc::new(Field::new("item", DataType::LargeUtf8, true)),
            OffsetBuffer::from_lengths([2usize, 0, 1, 0, 0, 0, 0]),
            Arc::new(large_child),
            Some(NullBuffer::from(vec![
                true, false, true, true, true, true, true,
            ])),
        )
        .expect("large list");
        push(
            "large_list_utf8",
            Arc::new(large_list),
            vec![
                Some(V::List {
                    item_type: PhysicalType::Utf8,
                    values: vec![V::Utf8("x".into()), V::Null(PhysicalType::Utf8)],
                }),
                None,
                Some(V::List {
                    item_type: PhysicalType::Utf8,
                    values: vec![V::Utf8("z".into())],
                }),
                Some(V::List {
                    item_type: PhysicalType::Utf8,
                    values: vec![],
                }),
                Some(V::List {
                    item_type: PhysicalType::Utf8,
                    values: vec![],
                }),
                Some(V::List {
                    item_type: PhysicalType::Utf8,
                    values: vec![],
                }),
                Some(V::List {
                    item_type: PhysicalType::Utf8,
                    values: vec![],
                }),
            ],
        );
        let fsl = FixedSizeListArray::from_iter_primitive::<Int32Type, _, _>(
            vec![
                Some(vec![Some(1), Some(2)]),
                None,
                Some(vec![Some(5), None]),
                Some(vec![Some(7), Some(8)]),
                Some(vec![Some(9), Some(10)]),
                Some(vec![Some(11), Some(12)]),
                Some(vec![Some(13), Some(14)]),
            ],
            2,
        );
        push(
            "fixed_list_i32",
            Arc::new(fsl),
            vec![
                Some(V::FixedSizeList {
                    item_type: PhysicalType::Int32,
                    len: 2,
                    values: vec![V::Int32(1), V::Int32(2)],
                }),
                None,
                Some(V::FixedSizeList {
                    item_type: PhysicalType::Int32,
                    len: 2,
                    values: vec![V::Int32(5), V::Null(PhysicalType::Int32)],
                }),
                Some(V::FixedSizeList {
                    item_type: PhysicalType::Int32,
                    len: 2,
                    values: vec![V::Int32(7), V::Int32(8)],
                }),
                Some(V::FixedSizeList {
                    item_type: PhysicalType::Int32,
                    len: 2,
                    values: vec![V::Int32(9), V::Int32(10)],
                }),
                Some(V::FixedSizeList {
                    item_type: PhysicalType::Int32,
                    len: 2,
                    values: vec![V::Int32(11), V::Int32(12)],
                }),
                Some(V::FixedSizeList {
                    item_type: PhysicalType::Int32,
                    len: 2,
                    values: vec![V::Int32(13), V::Int32(14)],
                }),
            ],
        );

        // Map<Utf8, Utf8, value_nullable = true> (canonical MapUtf8).
        let mut mb = MapBuilder::new(None, StringBuilder::new(), StringBuilder::new());
        mb.keys().append_value("k1");
        mb.values().append_value("v1");
        mb.append(true).expect("map");
        mb.append(false).expect("map null");
        mb.keys().append_value("k2");
        mb.values().append_null();
        mb.keys().append_value("k3");
        mb.values().append_value("");
        mb.append(true).expect("map");
        mb.append(true).expect("map empty");
        mb.append(true).expect("map empty");
        mb.append(true).expect("map empty");
        mb.append(true).expect("map empty");
        let map_utf8 = mb.finish();
        let entry = |k: &str, v: Option<&str>| {
            (
                V::Utf8(k.into()),
                v.map_or(V::Null(PhysicalType::Utf8), |v| V::Utf8(v.into())),
            )
        };
        push(
            "map_utf8",
            Arc::new(map_utf8),
            vec![
                Some(map_value(
                    vec![entry("k1", Some("v1"))],
                    PhysicalType::Utf8,
                    PhysicalType::Utf8,
                    true,
                )),
                None,
                Some(map_value(
                    vec![entry("k2", None), entry("k3", Some(""))],
                    PhysicalType::Utf8,
                    PhysicalType::Utf8,
                    true,
                )),
                Some(map_value(
                    vec![],
                    PhysicalType::Utf8,
                    PhysicalType::Utf8,
                    true,
                )),
                Some(map_value(
                    vec![],
                    PhysicalType::Utf8,
                    PhysicalType::Utf8,
                    true,
                )),
                Some(map_value(
                    vec![],
                    PhysicalType::Utf8,
                    PhysicalType::Utf8,
                    true,
                )),
                Some(map_value(
                    vec![],
                    PhysicalType::Utf8,
                    PhysicalType::Utf8,
                    true,
                )),
            ],
        );

        // Map<Dictionary(Int8, Utf8), RunEndEncoded(Int32, Utf8), nullable>: canonical MapUtf8 too.
        let keys_dict = DictionaryArray::<Int8Type>::try_new(
            Int8Array::from(vec![0i8, 1, 0, 1]),
            Arc::new(StringArray::from(vec!["a", "b"])),
        )
        .expect("dict keys");
        let values_ree = RunArray::<Int32Type>::try_new(
            &Int32Array::from(vec![2, 3, 4]),
            &StringArray::from(vec![Some("x"), None, Some("z")]),
        )
        .expect("ree values");
        let dict_field = Field::new("keys", keys_dict.data_type().clone(), false);
        let ree_field = Field::new("values", values_ree.data_type().clone(), true);
        let entries = StructArray::try_new(
            Fields::from(vec![dict_field, ree_field]),
            vec![Arc::new(keys_dict), Arc::new(values_ree)],
            None,
        )
        .expect("entries");
        let map_dict_ree = MapArray::try_new(
            Arc::new(Field::new("entries", entries.data_type().clone(), false)),
            OffsetBuffer::new(vec![0i32, 2, 2, 4, 4, 4, 4, 4].into()),
            entries,
            Some(NullBuffer::from(vec![
                true, false, true, true, true, true, true,
            ])),
            false,
        )
        .expect("map dict ree");
        push(
            "map_utf8_dict_rle",
            Arc::new(map_dict_ree),
            vec![
                Some(map_value(
                    vec![entry("a", Some("x")), entry("b", Some("x"))],
                    PhysicalType::Utf8,
                    PhysicalType::Utf8,
                    true,
                )),
                None,
                Some(map_value(
                    vec![entry("a", None), entry("b", Some("z"))],
                    PhysicalType::Utf8,
                    PhysicalType::Utf8,
                    true,
                )),
                Some(map_value(
                    vec![],
                    PhysicalType::Utf8,
                    PhysicalType::Utf8,
                    true,
                )),
                Some(map_value(
                    vec![],
                    PhysicalType::Utf8,
                    PhysicalType::Utf8,
                    true,
                )),
                Some(map_value(
                    vec![],
                    PhysicalType::Utf8,
                    PhysicalType::Utf8,
                    true,
                )),
                Some(map_value(
                    vec![],
                    PhysicalType::Utf8,
                    PhysicalType::Utf8,
                    true,
                )),
            ],
        );

        // Map<Utf8, Utf8, value_nullable = false>: plain Map.
        let mut mn = MapBuilder::new(None, StringBuilder::new(), StringBuilder::new())
            .with_values_field(Field::new("values", DataType::Utf8, false));
        for (k, v) in [("p", "q"), ("r", "s")] {
            mn.keys().append_value(k);
            mn.values().append_value(v);
            mn.append(true).expect("map non-null");
        }
        for _ in 0..5 {
            mn.append(true).expect("map non-null empty");
        }
        push(
            "map_non_null",
            Arc::new(mn.finish()),
            vec![
                Some(map_value(
                    vec![entry("p", Some("q"))],
                    PhysicalType::Utf8,
                    PhysicalType::Utf8,
                    false,
                )),
                Some(map_value(
                    vec![entry("r", Some("s"))],
                    PhysicalType::Utf8,
                    PhysicalType::Utf8,
                    false,
                )),
                Some(map_value(
                    vec![],
                    PhysicalType::Utf8,
                    PhysicalType::Utf8,
                    false,
                )),
                Some(map_value(
                    vec![],
                    PhysicalType::Utf8,
                    PhysicalType::Utf8,
                    false,
                )),
                Some(map_value(
                    vec![],
                    PhysicalType::Utf8,
                    PhysicalType::Utf8,
                    false,
                )),
                Some(map_value(
                    vec![],
                    PhysicalType::Utf8,
                    PhysicalType::Utf8,
                    false,
                )),
                Some(map_value(
                    vec![],
                    PhysicalType::Utf8,
                    PhysicalType::Utf8,
                    false,
                )),
            ],
        );

        // Map<Int32, List<Utf8>>.
        let mut mi = MapBuilder::new(
            None,
            Int32Builder::new(),
            ListBuilder::new(StringBuilder::new()),
        );
        mi.keys().append_value(1);
        mi.values().values().append_value("a");
        mi.values().append(true);
        mi.append(true).expect("map list");
        for key in 2..8 {
            mi.keys().append_value(key);
            mi.values().append(true);
            mi.append(true).expect("map list row");
        }
        let map_list = mi.finish();
        let list_of_utf8 = |vals: Vec<&str>| V::List {
            item_type: PhysicalType::Utf8,
            values: vals.into_iter().map(|v| V::Utf8(v.into())).collect(),
        };
        let mut rows = vec![Some(map_value(
            vec![(V::Int32(1), list_of_utf8(vec!["a"]))],
            PhysicalType::Int32,
            PhysicalType::List(Box::new(PhysicalType::Utf8)),
            true,
        ))];
        for key in 2..8 {
            rows.push(Some(map_value(
                vec![(V::Int32(key), list_of_utf8(vec![]))],
                PhysicalType::Int32,
                PhysicalType::List(Box::new(PhysicalType::Utf8)),
                true,
            )));
        }
        push("map_int_list", Arc::new(map_list), rows);

        // Dictionary with null key slots.
        let dict_utf8 = DictionaryArray::<Int8Type>::from_iter(vec![
            Some("a"),
            None,
            Some("b"),
            Some("a"),
            None,
            Some("b"),
            Some("a"),
        ]);
        push(
            "dict_i8",
            Arc::new(dict_utf8),
            vec![s("a"), None, s("b"), s("a"), None, s("b"), s("a")],
        );
        let dict_large = DictionaryArray::<Int32Type>::try_new(
            Int32Array::from(vec![
                Some(0),
                None,
                Some(1),
                Some(0),
                None,
                Some(1),
                Some(0),
            ]),
            Arc::new(LargeStringArray::from(vec!["x", "y"])),
        )
        .expect("dict large");
        push(
            "dict_i32_large",
            Arc::new(dict_large),
            vec![s("x"), None, s("y"), s("x"), None, s("y"), s("x")],
        );

        // RunEndEncoded with null runs, for each run-end width.
        push(
            "rle_i16",
            Arc::new(run_array::<Int16Type>(&[2, 3, 7])),
            rle_rows(),
        );
        push(
            "rle_i32",
            Arc::new(run_array::<Int32Type>(&[2, 3, 7])),
            rle_rows(),
        );
        push(
            "rle_i64",
            Arc::new(run_array::<Int64Type>(&[2, 3, 7])),
            rle_rows(),
        );

        // Struct with a nullable parent and a non-nullable child.
        let child = Int32Array::from(vec![1, 2, 3, 4, 5, 6, 7]);
        let struct_fields = Fields::from(vec![Field::new("n", DataType::Int32, false)]);
        let st = StructArray::try_new(
            struct_fields,
            vec![Arc::new(child)],
            Some(NullBuffer::from(vec![
                true, false, true, true, true, true, true,
            ])),
        )
        .expect("struct");
        let format_fields = vec![FormatField::new("n", PhysicalType::Int32, false)];
        push(
            "struct",
            Arc::new(st),
            (1..=7)
                .map(|n| {
                    if n == 2 {
                        None
                    } else {
                        Some(V::Struct {
                            fields: format_fields.clone(),
                            values: vec![V::Int32(n)],
                        })
                    }
                })
                .collect(),
        );

        // Zero-field struct keeps its row count.
        let st0 = StructArray::new_empty_fields(7, None);
        push(
            "struct_empty",
            Arc::new(st0),
            vec![
                Some(V::Struct {
                    fields: vec![],
                    values: vec![]
                });
                7
            ],
        );

        let schema = Arc::new(Schema::new(fields));
        let batch = RecordBatch::try_new(schema.clone(), columns).expect("record batch");
        (schema, batch, expected)
    }

    /// A `Map` scalar value for the expected-row table.
    fn map_value(
        entries: Vec<(ScalarValue, ScalarValue)>,
        key_type: PhysicalType,
        value_type: PhysicalType,
        value_nullable: bool,
    ) -> ScalarValue {
        ScalarValue::Map {
            key_type,
            value_type,
            value_nullable,
            entries,
        }
    }

    fn run_array<R: RunEndIndexType>(ends: &[i64]) -> RunArray<R>
    where
        R::Native: TryFrom<i64>,
    {
        let run_ends: PrimitiveArray<R> =
            ends.iter().map(|&e| R::Native::try_from(e).ok()).collect();
        let values = StringArray::from(vec![Some("p"), None, Some("q")]);
        RunArray::<R>::try_new(&run_ends, &values).expect("run array")
    }

    fn rle_rows() -> Vec<Option<ScalarValue>> {
        vec![s("p"), s("p"), None, s("q"), s("q"), s("q"), s("q")]
    }

    #[test]
    fn boolean_slices_follow_bit_offsets() {
        const LEN: usize = 200;
        let value = |i: usize| i.is_multiple_of(3) || i % 7 == 1;
        let values: Vec<Option<bool>> = (0..LEN).map(|i| (i % 5 != 2).then(|| value(i))).collect();
        let (format, batch) =
            one_column_batch("b", Arc::new(BooleanArray::from(values.clone())), true);
        // Offsets hit every bit alignment; lengths include exact multiples of 64.
        for (offset, slice_len) in [
            (0usize, 64usize),
            (3, 64),
            (64, 64),
            (1, 128),
            (63, 1),
            (5, 0),
            (70, 130),
            (0, LEN),
        ] {
            let sliced = batch.slice(offset, slice_len);
            let decoded = record_batch_to_decoded_batch(&sliced, &format).expect("convert");
            let col = decoded.column(0).expect("column");
            assert_eq!(col.len(), slice_len);
            for row in 0..slice_len {
                match values[offset + row] {
                    None => assert!(col.is_null(row), "offset {offset} row {row} must be null"),
                    Some(v) => {
                        assert!(!col.is_null(row), "offset {offset} row {row} must be valid");
                        assert_eq!(col.get_scalar(row).expect("scalar"), ScalarValue::Bool(v));
                    }
                }
            }
        }
    }

    #[test]
    fn record_batch_conversion_rejects_bad_input() {
        let (_format, batch) = one_column_batch("c", Arc::new(Int32Array::from(vec![1, 2])), false);
        let other =
            FormatSchema::try_new_arc(vec![FormatField::new("c", PhysicalType::Int64, false)])
                .expect("format");
        assert!(matches!(
            record_batch_to_decoded_batch(&batch, &other),
            Err(FormatError::SchemaMismatch { .. })
        ));

        // Unsupported Arrow types are rejected before the schema comparison.
        let union = DataType::Union(
            UnionFields::try_new(vec![0i8], vec![Field::new("a", DataType::Int32, true)])
                .expect("union fields"),
            arrow_schema::UnionMode::Sparse,
        );
        let item = Arc::new(Field::new("item", DataType::Int32, true));
        for dt in [
            union,
            DataType::ListView(item.clone()),
            DataType::LargeListView(item),
        ] {
            let schema = Arc::new(Schema::new(vec![Field::new("c", dt, true)]));
            let empty = RecordBatch::new_empty(schema);
            assert!(matches!(
                record_batch_to_decoded_batch(&empty, &other),
                Err(FormatError::UnsupportedType { .. })
            ));
        }

        // An active dictionary key pointing at a null value under a non-nullable field.
        let dict = DictionaryArray::<Int32Type>::try_new(
            Int32Array::from(vec![0, 1]),
            Arc::new(StringArray::from(vec![Some("a"), None])),
        )
        .expect("dictionary");
        let (format, batch) = one_column_batch("d", Arc::new(dict), false);
        assert!(matches!(
            record_batch_to_decoded_batch(&batch, &format),
            Err(FormatError::InvalidBatch { .. })
        ));

        // A run with a null value under a non-nullable field (built with ArrayData, since
        // RunArray::try_new always marks its values nullable).
        let ree_type = DataType::RunEndEncoded(
            Arc::new(Field::new("run_ends", DataType::Int32, false)),
            Arc::new(Field::new("values", DataType::Utf8, false)),
        );
        let data = ArrayData::builder(ree_type)
            .len(2)
            .child_data(vec![
                Int32Array::from(vec![2]).into_data(),
                StringArray::from(vec![None::<&str>]).into_data(),
            ])
            .build()
            .expect("run-end data");
        let (format, batch) = one_column_batch("r", make_array(data), false);
        assert!(matches!(
            record_batch_to_decoded_batch(&batch, &format),
            Err(FormatError::InvalidBatch { .. })
        ));

        // A map whose key field is nullable is not a valid v1 map.
        let entries = Field::new(
            "entries",
            DataType::Struct(Fields::from(vec![
                Field::new("keys", DataType::Utf8, true),
                Field::new("values", DataType::Utf8, true),
            ])),
            false,
        );
        let map_schema = Arc::new(Schema::new(vec![Field::new(
            "m",
            DataType::Map(Arc::new(entries), false),
            true,
        )]));
        let map_batch = RecordBatch::new_empty(map_schema);
        let map_format =
            FormatSchema::try_new_arc(vec![FormatField::new("m", PhysicalType::map_utf8(), true)])
                .expect("format");
        assert!(matches!(
            record_batch_to_decoded_batch(&map_batch, &map_format),
            Err(FormatError::InvalidBatch { .. })
        ));
    }

    #[test]
    fn zero_row_and_zero_column_batches_convert() {
        let schema = Arc::new(Schema::new(vec![Field::new("c", DataType::Int32, true)]));
        let format = Arc::new(arrow_schema_to_format(schema.as_ref()).expect("format"));
        let empty = RecordBatch::new_empty(schema);
        let decoded = record_batch_to_decoded_batch(&empty, &format).expect("convert");
        assert_eq!(decoded.num_rows(), 0);

        let no_columns = Arc::new(Schema::empty());
        let no_format = Arc::new(arrow_schema_to_format(no_columns.as_ref()).expect("format"));
        let batch = RecordBatch::try_new_with_options(
            no_columns,
            vec![],
            &RecordBatchOptions::new().with_row_count(Some(7)),
        )
        .expect("zero-column batch");
        let decoded = record_batch_to_decoded_batch(&batch, &no_format).expect("convert");
        assert_eq!(decoded.num_rows(), 7);
        assert!(decoded.columns().is_empty());
    }
}
