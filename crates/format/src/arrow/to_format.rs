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
    DecodedList, DecodedMap, DecodedRleColumn, DecodedStruct, FixedBinaryBuffer, MapUtf8Buffer,
    RawUtf8Buffer,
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
    let mut previous = first;
    for &offset in offsets {
        let offset: i64 = offset.into();
        if offset < previous {
            return Err(FormatError::InvalidBatch {
                reason: "non-monotonic arrow offset",
            });
        }
        previous = offset;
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
            // Check the new total before extending, so `bytes` never grows past `u32::MAX`.
            bytes
                .len()
                .checked_add(v.len())
                .and_then(|n| u32::try_from(n).ok())
                .ok_or(FormatError::Overflow {
                    reason: "view array bytes exceed u32::MAX",
                })?;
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
    if start
        .checked_add(count)
        .is_none_or(|end| end > run.values().len())
    {
        return Err(FormatError::InvalidBatch {
            reason: "run-end physical range exceeds the values array",
        });
    }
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
            DecodedFlat::List(Box::new(DecodedList {
                item_type: item.as_ref().clone(),
                offsets,
                values: Box::new(arrow_array_to_decoded_column(child.as_ref(), item)?),
            }))
        }
        DataType::LargeList(_) => {
            let a = downcast::<LargeListArray>(array)?;
            let PhysicalType::List(item) = expected else {
                return Err(mismatch());
            };
            let (offsets, child) = list_child(a.value_offsets(), a.values().as_ref())?;
            DecodedFlat::List(Box::new(DecodedList {
                item_type: item.as_ref().clone(),
                offsets,
                values: Box::new(arrow_array_to_decoded_column(child.as_ref(), item)?),
            }))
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
                DecodedFlat::Map(Box::new(DecodedMap {
                    key_type: key_type.as_ref().clone(),
                    value_type: value_type.as_ref().clone(),
                    value_nullable: *value_nullable,
                    offsets,
                    keys: Box::new(arrow_array_to_decoded_column(keys.as_ref(), key_type)?),
                    values: Box::new(arrow_array_to_decoded_column(values.as_ref(), value_type)?),
                }))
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
            DecodedFlat::Struct(Box::new(DecodedStruct {
                fields: fields.clone(),
                columns,
                row_count: a.len(),
            }))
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
        DecodedFlat::Utf8(utf8) => Ok((utf8.into_raw(), nulls)),
        _ => Err(FormatError::InvalidBatch {
            reason: "map key and value columns must be UTF-8",
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arrow::test_fixtures::all_types_batch;
    use crate::types::{FormatField, ScalarValue};
    use arrow_array::{Int32Array, RecordBatchOptions, make_array};
    use arrow_data::ArrayData;
    use arrow_schema::{Field, Fields, Schema, UnionFields};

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
            matches!(decoded.column(column_index(&schema, "map_non_null")).expect("c"), DecodedColumn::Flat(f) if matches!(f.data(), DecodedFlat::Map(_)))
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

    #[test]
    fn empty_map_with_ree_utf8_values_converts() {
        // Regression: a `Map<Utf8, RunEndEncoded<_, Utf8>>` column with zero entries
        // materializes to `DecodedFlat::Utf8`, which `utf8_column` used to reject.
        let (schema, _batch, _expected) = all_types_batch();
        let format = Arc::new(arrow_schema_to_format(schema.as_ref()).expect("format"));
        let idx = schema.index_of("map_utf8_dict_rle").expect("column");

        let empty = RecordBatch::new_empty(schema);
        let decoded = record_batch_to_decoded_batch(&empty, &format).expect("empty convert");
        assert_eq!(decoded.num_rows(), 0);
        assert!(matches!(
            decoded.column(idx).expect("column"),
            DecodedColumn::Flat(f) if matches!(f.data(), DecodedFlat::MapUtf8(_))
        ));

        // Rows 3..7 of the fixture hold no map entries.
        let sliced = all_types_batch().1.slice(3, 4);
        let decoded = record_batch_to_decoded_batch(&sliced, &format).expect("slice convert");
        assert_eq!(decoded.num_rows(), 4);
        assert!(matches!(
            decoded.column(idx).expect("column"),
            DecodedColumn::Flat(f) if matches!(f.data(), DecodedFlat::MapUtf8(_))
        ));
    }

    #[test]
    fn rebase_offsets_rejects_any_decrease() {
        assert!(matches!(
            rebase_offsets(&[0_i32, 5, 2, 5]),
            Err(FormatError::InvalidBatch {
                reason: "non-monotonic arrow offset"
            })
        ));
        let (start, end, rebased) = rebase_offsets(&[3_i32, 3, 7]).expect("monotonic");
        assert_eq!((start, end), (3, 7));
        assert_eq!(rebased, vec![0, 0, 4]);
    }
}
