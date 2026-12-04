//! Zero-copy [`DecodedBatch`] to Arrow [`RecordBatch`] conversion (the `arrow` feature).
//!
//! Owned column buffers move into Arrow without copying: `Vec`s become `Buffer`s, validity
//! bitmaps become `NullBuffer`s, and `u32` offsets are reinterpreted as `i32` when they fit.
//! Only the cases that cannot be moved are rebuilt: a non-`All` selection is compacted first,
//! dictionary keys are always rebuilt into the target key type (remapped, or deduplicated when the
//! values do not fit it), and `Utf8View`/`BinaryView` rebuild their views.
//!
//! Three things are copied even though the data is owned:
//! - a column or dictionary values `Arc` that is still shared (for example a projection that
//!   repeats a column) is cloned by `Arc::unwrap_or_clone`, so its buffers are copied;
//! - validity and boolean bitmaps are copied on big-endian targets, where the `u64` words of a
//!   bitmap cannot be reused as Arrow's byte buffer as they are;
//! - dictionary keys are copied into the target key type, as above.
//!
//! No path panics on bad input; every Arrow constructor that can fail is called through its
//! `try_new` form or after checks that make the panicking form infallible.

use std::collections::HashMap;
use std::sync::Arc;

use arrow_array::builder::{BinaryViewBuilder, StringViewBuilder};
use arrow_array::types::{
    ArrowDictionaryKeyType, ArrowPrimitiveType, ArrowTimestampType, Date32Type, Date64Type,
    Decimal32Type, Decimal64Type, Decimal128Type, Decimal256Type, DecimalType,
    DurationMicrosecondType, DurationMillisecondType, DurationNanosecondType, DurationSecondType,
    Float16Type, Float32Type, Float64Type, Int8Type, Int16Type, Int32Type, Int64Type,
    IntervalDayTimeType, IntervalMonthDayNanoType, IntervalYearMonthType, RunEndIndexType,
    Time32MillisecondType, Time32SecondType, Time64MicrosecondType, Time64NanosecondType,
    TimestampMicrosecondType, TimestampMillisecondType, TimestampNanosecondType,
    TimestampSecondType, UInt8Type, UInt16Type, UInt32Type, UInt64Type,
};
use arrow_array::{
    Array, ArrayRef, BinaryArray, BooleanArray, DictionaryArray, FixedSizeBinaryArray,
    FixedSizeListArray, LargeBinaryArray, LargeListArray, LargeStringArray, ListArray, MapArray,
    NullArray, PrimitiveArray, RecordBatch, RecordBatchOptions, StringArray, StructArray,
    make_array,
};
use arrow_buffer::{
    BooleanBuffer, Buffer, IntervalDayTime, IntervalMonthDayNano, NullBuffer, NullBufferBuilder,
    OffsetBuffer, ScalarBuffer, i256,
};
use arrow_data::ArrayData;
use arrow_schema::{DataType, FieldRef, IntervalUnit, SchemaRef, TimeUnit};

use super::schema::arrow_schema_to_format_inner;
use crate::bitmap::Bitmap;
use crate::column::{
    DecodedBatch, DecodedColumn, DecodedDictColumn, DecodedFlat, DecodedFlatColumn,
};
use crate::error::FormatError;
use crate::types::{Interval, ScalarValue};

/// Converts a [`DecodedBatch`] into an Arrow [`RecordBatch`] conforming to `target_schema`.
///
/// - Accepts any selection: a `Mask` or `Indices` selection is compacted first.
/// - Moves owned column buffers zero-copy (`Vec` into `Buffer`, bitmaps into `NullBuffer`).
/// - Keeps `Dictionary` and `RunEndEncoded` columns encoded. Dictionary keys that cannot hold a
///   code are remapped onto the distinct values actually referenced, or deduplicated, instead of
///   overflowing.
/// - Validates UTF-8 once for `Utf8`, `LargeUtf8` and `Utf8View` targets.
/// - Restores the Arrow logical types named by `target_schema` (decimals, timestamps, intervals,
///   `Utf8View`, `BinaryView`, `LargeList`, map and struct field names and metadata).
///
/// `target_schema` must describe the same columns as the batch's `FormatSchema`, and may repeat a
/// top-level name (a projection with a repeated index).
pub fn decoded_batch_to_record_batch(
    batch: DecodedBatch,
    target_schema: &SchemaRef,
) -> Result<RecordBatch, FormatError> {
    if arrow_schema_to_format_inner(target_schema.as_ref(), true)? != **batch.schema() {
        return Err(FormatError::SchemaMismatch {
            reason: "target Arrow schema does not match DecodedBatch schema",
        });
    }
    let mut batch = batch;
    if !batch.selection().is_all(batch.raw_len()) {
        batch = batch.compact()?;
    }
    let (_schema, columns, row_count, _selection) = batch.into_parts();
    if columns.is_empty() {
        return RecordBatch::try_new_with_options(
            Arc::clone(target_schema),
            Vec::new(),
            &RecordBatchOptions::new().with_row_count(Some(row_count)),
        )
        .map_err(|_| FormatError::InvalidBatch {
            reason: "failed to construct empty-column RecordBatch",
        });
    }
    let arrays = columns
        .into_iter()
        .zip(target_schema.fields())
        .map(|(column, field)| {
            decoded_column_to_arrow(Arc::unwrap_or_clone(column), field.data_type())
        })
        .collect::<Result<Vec<_>, _>>()?;
    RecordBatch::try_new(Arc::clone(target_schema), arrays).map_err(|_| FormatError::InvalidBatch {
        reason: "failed to construct Arrow RecordBatch",
    })
}

/// Error for a decoded column whose shape does not match the target Arrow type.
fn arrow_mismatch() -> FormatError {
    FormatError::SchemaMismatch {
        reason: "decoded column does not match the target Arrow type",
    }
}

/// Packs a [`Bitmap`] into a [`BooleanBuffer`] without copying on little-endian targets.
///
/// Bit `i` of the bitmap is bit `i % 8` of byte `i / 8`, which is the layout of the `u64` words
/// on little-endian targets, so the word vector is moved as is.
fn bitmap_to_boolean_buffer(bm: Bitmap) -> BooleanBuffer {
    let len = bm.len();
    #[cfg(target_endian = "little")]
    let buffer = Buffer::from_vec(bm.into_words());
    #[cfg(not(target_endian = "little"))]
    let buffer = Buffer::from_vec(bm.to_bytes());
    BooleanBuffer::new(buffer, 0, len)
}

/// Converts validity bits (set = valid) into an Arrow [`NullBuffer`].
///
/// Returns `None` when no row is null. `DictionaryArray::is_nullable` reports `true` whenever a
/// null buffer is attached, even one with zero nulls, which would make a non-nullable
/// `List<Dictionary>` item field fail `ListArray::try_new`.
fn bitmap_to_null_buffer(nulls: Option<Bitmap>) -> Option<NullBuffer> {
    nulls
        .filter(|bm| !bm.all_ones())
        .map(|bm| NullBuffer::new(bitmap_to_boolean_buffer(bm)))
}

/// Validity of a column of `len` rows as an Arrow [`NullBuffer`].
fn null_buffer(nulls: Option<Bitmap>, len: usize) -> Result<Option<NullBuffer>, FormatError> {
    if nulls.as_ref().is_some_and(|bm| bm.len() != len) {
        return Err(FormatError::InvalidBatch {
            reason: "null bitmap length mismatch",
        });
    }
    Ok(bitmap_to_null_buffer(nulls))
}

/// Whether `row` is null according to `nulls`.
fn is_row_null(nulls: Option<&NullBuffer>, row: usize) -> bool {
    nulls.is_some_and(|n| n.is_null(row))
}

/// Checks that `offsets` is non-empty and non-decreasing.
fn check_offsets(offsets: &[u32]) -> Result<(), FormatError> {
    if offsets.is_empty() || !offsets.windows(2).all(|w| matches!(w, [a, b] if a <= b)) {
        return Err(FormatError::InvalidBatch {
            reason: "invalid monotonic offsets",
        });
    }
    Ok(())
}

/// Reinterprets `u32` offsets as Arrow `i32` offsets without copying.
fn u32_offsets_to_i32(offsets: Vec<u32>) -> Result<OffsetBuffer<i32>, FormatError> {
    check_offsets(&offsets)?;
    if offsets.last().copied().unwrap_or(0) > i32::MAX as u32 {
        return Err(FormatError::Overflow {
            reason: "offset exceeds i32::MAX for 32-bit Arrow offsets",
        });
    }
    let len = offsets.len();
    // `check_offsets` guarantees `len >= 1`, so `OffsetBuffer::new` cannot panic: the values are
    // non-negative (they are at most `i32::MAX`) and non-decreasing. `ScalarBuffer::new` cannot
    // panic either: `u32` and `i32` share size and alignment, and `len` elements fit in the Vec.
    let scalar = ScalarBuffer::<i32>::new(Buffer::from_vec(offsets), 0, len);
    Ok(OffsetBuffer::new(scalar))
}

/// Widens `u32` offsets to Arrow `i64` offsets.
fn u32_offsets_to_i64(offsets: Vec<u32>) -> Result<OffsetBuffer<i64>, FormatError> {
    check_offsets(&offsets)?;
    let wide: Vec<i64> = offsets.into_iter().map(i64::from).collect();
    // `check_offsets` guarantees `wide` is non-empty and non-decreasing, and all values are >= 0.
    Ok(OffsetBuffer::new(ScalarBuffer::from(wide)))
}

/// Start and end of row `row` in a `u32` offsets array.
fn offset_range(offsets: &[u32], row: usize) -> Result<(usize, usize), FormatError> {
    let start = *offsets.get(row).ok_or(FormatError::InvalidBatch {
        reason: "offset index out of bounds",
    })?;
    let next = row.checked_add(1).ok_or(FormatError::InvalidBatch {
        reason: "offset index out of bounds",
    })?;
    let end = *offsets.get(next).ok_or(FormatError::InvalidBatch {
        reason: "offset index out of bounds",
    })?;
    Ok((start as usize, end as usize))
}

/// Builds a primitive array from owned values.
fn prim<T: ArrowPrimitiveType>(
    values: Vec<T::Native>,
    nulls: Option<NullBuffer>,
) -> Result<ArrayRef, FormatError> {
    let array = PrimitiveArray::<T>::try_new(ScalarBuffer::from(values), nulls).map_err(|_| {
        FormatError::InvalidBatch {
            reason: "failed to construct Arrow primitive array",
        }
    })?;
    Ok(Arc::new(array))
}

/// Builds a timestamp array carrying the target time zone.
fn timestamp<T>(
    values: Vec<i64>,
    nulls: Option<NullBuffer>,
    tz: Option<Arc<str>>,
) -> Result<ArrayRef, FormatError>
where
    T: ArrowTimestampType<Native = i64>,
{
    let array = PrimitiveArray::<T>::try_new(ScalarBuffer::from(values), nulls)
        .map_err(|_| FormatError::InvalidBatch {
            reason: "failed to construct Arrow timestamp array",
        })?
        .with_timezone_opt(tz);
    Ok(Arc::new(array))
}

/// Builds a decimal array with the target precision and scale.
fn decimal<T: DecimalType>(
    values: Vec<T::Native>,
    nulls: Option<NullBuffer>,
    precision: u8,
    scale: i8,
) -> Result<ArrayRef, FormatError> {
    let array = PrimitiveArray::<T>::try_new(ScalarBuffer::from(values), nulls)
        .map_err(|_| FormatError::InvalidBatch {
            reason: "failed to construct Arrow decimal array",
        })?
        .with_precision_and_scale(precision, scale)
        .map_err(|_| FormatError::InvalidBatch {
            reason: "invalid decimal precision or scale",
        })?;
    Ok(Arc::new(array))
}

/// Narrows the active values of a decimal column, writing `T::default()` into null slots.
fn narrow<S: Copy, T: Default>(
    values: &[S],
    nulls: Option<&NullBuffer>,
    reason: &'static str,
    convert: impl Fn(S) -> Option<T>,
) -> Result<Vec<T>, FormatError> {
    values
        .iter()
        .enumerate()
        .map(|(row, &value)| {
            if is_row_null(nulls, row) {
                return Ok(T::default());
            }
            convert(value).ok_or(FormatError::Overflow { reason })
        })
        .collect()
}

/// Builds a string view array by appending each row to a [`StringViewBuilder`], which rebuilds
/// the views and copies the value bytes into its own buffers.
fn string_view(
    offsets: &[u32],
    text: &str,
    nulls: Option<&NullBuffer>,
) -> Result<ArrayRef, FormatError> {
    if text.len() >= u32::MAX as usize {
        return Err(FormatError::Overflow {
            reason: "utf8 buffer exceeds the view builder limit",
        });
    }
    // Every offset, including those of null rows, must lie on a character boundary, as Arrow's
    // `StringArray` requires; `is_char_boundary` is also false past the end of the text.
    if offsets
        .iter()
        .any(|&offset| !text.is_char_boundary(offset as usize))
    {
        return Err(FormatError::InvalidUtf8);
    }
    let rows = offsets.len().saturating_sub(1);
    let mut builder = StringViewBuilder::new();
    for row in 0..rows {
        if is_row_null(nulls, row) {
            builder.append_null();
            continue;
        }
        let (start, end) = offset_range(offsets, row)?;
        let value = text.get(start..end).ok_or(FormatError::InvalidUtf8)?;
        builder
            .try_append_value(value)
            .map_err(|_| FormatError::Overflow {
                reason: "utf8 view value overflows builder",
            })?;
    }
    Ok(Arc::new(builder.finish()))
}

/// Builds a binary view array, rebuilding the views.
fn binary_view(
    offsets: &[u32],
    bytes: &[u8],
    nulls: Option<&NullBuffer>,
) -> Result<ArrayRef, FormatError> {
    if bytes.len() >= u32::MAX as usize {
        return Err(FormatError::Overflow {
            reason: "binary buffer exceeds the view builder limit",
        });
    }
    let rows = offsets.len().saturating_sub(1);
    let mut builder = BinaryViewBuilder::new();
    for row in 0..rows {
        if is_row_null(nulls, row) {
            builder.append_null();
            continue;
        }
        let (start, end) = offset_range(offsets, row)?;
        let value = bytes.get(start..end).ok_or(FormatError::InvalidBatch {
            reason: "binary offsets exceed the value buffer",
        })?;
        builder
            .try_append_value(value)
            .map_err(|_| FormatError::Overflow {
                reason: "binary view value overflows builder",
            })?;
    }
    Ok(Arc::new(builder.finish()))
}

/// Converts a whole decoded column to the Arrow array of `target`.
fn decoded_column_to_arrow(col: DecodedColumn, target: &DataType) -> Result<ArrayRef, FormatError> {
    match target {
        DataType::Dictionary(key_type, value_type) => {
            dictionary_to_arrow(col, key_type, value_type)
        }
        DataType::RunEndEncoded(run_field, value_field) => {
            run_end_to_arrow(col, run_field, value_field)
        }
        _ => decoded_flat_to_arrow(flat_of(col)?, target),
    }
}

/// The flat form of a column: owned `Flat` columns move, the other encodings materialize.
fn flat_of(col: DecodedColumn) -> Result<DecodedFlatColumn, FormatError> {
    match col {
        DecodedColumn::Flat(flat) => Ok(flat),
        other => other.materialize(),
    }
}

/// Dispatches a `Dictionary` target on its key type.
fn dictionary_to_arrow(
    col: DecodedColumn,
    key_type: &DataType,
    value_type: &DataType,
) -> Result<ArrayRef, FormatError> {
    match key_type {
        DataType::Int8 => dictionary_array::<Int8Type>(col, value_type),
        DataType::Int16 => dictionary_array::<Int16Type>(col, value_type),
        DataType::Int32 => dictionary_array::<Int32Type>(col, value_type),
        DataType::Int64 => dictionary_array::<Int64Type>(col, value_type),
        DataType::UInt8 => dictionary_array::<UInt8Type>(col, value_type),
        DataType::UInt16 => dictionary_array::<UInt16Type>(col, value_type),
        DataType::UInt32 => dictionary_array::<UInt32Type>(col, value_type),
        DataType::UInt64 => dictionary_array::<UInt64Type>(col, value_type),
        _ => Err(FormatError::UnsupportedType {
            reason: "dictionary key type must be an integer type",
        }),
    }
}

/// Builds a dictionary array with key type `K` from any column encoding.
fn dictionary_array<K>(col: DecodedColumn, value_type: &DataType) -> Result<ArrayRef, FormatError>
where
    K: ArrowDictionaryKeyType,
    K::Native: TryFrom<usize>,
{
    match col {
        DecodedColumn::Dict(dict) => dict_codes_to_arrow::<K>(dict, value_type),
        DecodedColumn::Const { value, len } => const_to_dictionary::<K>(value, len, value_type),
        other => flat_to_dictionary::<K>(flat_of(other)?, value_type),
    }
}

/// Assembles a [`DictionaryArray`] from its keys (with optional key nulls) and values.
fn dictionary_from_parts<K>(
    keys: Vec<K::Native>,
    key_nulls: Option<NullBuffer>,
    values: ArrayRef,
) -> Result<ArrayRef, FormatError>
where
    K: ArrowDictionaryKeyType,
{
    let keys = PrimitiveArray::<K>::try_new(ScalarBuffer::from(keys), key_nulls).map_err(|_| {
        FormatError::InvalidBatch {
            reason: "dictionary keys do not match the batch length",
        }
    })?;
    let dictionary =
        DictionaryArray::<K>::try_new(keys, values).map_err(|_| FormatError::InvalidBatch {
            reason: "failed to construct Arrow dictionary array",
        })?;
    Ok(Arc::new(dictionary))
}

/// Converts a `Dict` column: its codes become keys, its values become the dictionary.
///
/// The codes are moved when every active code fits the key type and the values have no nulls.
/// Otherwise only the referenced values are kept, numbered in first-seen order.
fn dict_codes_to_arrow<K>(
    dict: DecodedDictColumn,
    value_type: &DataType,
) -> Result<ArrayRef, FormatError>
where
    K: ArrowDictionaryKeyType,
    K::Native: TryFrom<usize>,
{
    let (values, codes, nulls) = dict.into_parts();
    let values = Arc::unwrap_or_clone(values);
    let len = codes.len();
    let nulls = null_buffer(nulls, len)?;

    let fits = !values.has_nulls()
        && codes.iter().enumerate().all(|(row, &code)| {
            is_row_null(nulls.as_ref(), row) || K::Native::try_from(code as usize).is_ok()
        });
    if fits {
        // Null rows may carry any code (`DecodedDictColumn` does not constrain them), so they
        // are replaced by the default key; every active code was just checked to fit.
        let keys = codes
            .iter()
            .enumerate()
            .map(|(row, &code)| {
                if is_row_null(nulls.as_ref(), row) {
                    return Ok(K::Native::default());
                }
                K::Native::try_from(code as usize).map_err(|_| FormatError::Overflow {
                    reason: "dictionary code exceeds key type capacity",
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        let values = decoded_flat_to_arrow(values, value_type)?;
        return dictionary_from_parts::<K>(keys, nulls, values);
    }

    let mut keys = Vec::with_capacity(len);
    let mut key_nulls = NullBufferBuilder::new(len);
    let mut used: Vec<u32> = Vec::new();
    let mut assigned: HashMap<u32, K::Native> = HashMap::new();
    for (row, &code) in codes.iter().enumerate() {
        // `code` is in bounds for every valid row: `DecodedDictColumn::try_new` checked it.
        if is_row_null(nulls.as_ref(), row) || values.is_null(code as usize) {
            keys.push(K::Native::default());
            key_nulls.append_null();
            continue;
        }
        let key = match assigned.get(&code) {
            Some(&key) => key,
            None => {
                let key = K::Native::try_from(used.len()).map_err(|_| FormatError::Overflow {
                    reason: "distinct dictionary values exceed key type capacity",
                })?;
                used.push(code);
                assigned.insert(code, key);
                key
            }
        };
        keys.push(key);
        key_nulls.append_non_null();
    }
    let remapped = values.take(&used, None)?;
    let values = decoded_flat_to_arrow(remapped, value_type)?;
    dictionary_from_parts::<K>(keys, key_nulls.finish(), values)
}

/// Converts a `Const` column to a dictionary without expanding the value.
fn const_to_dictionary<K>(
    value: ScalarValue,
    len: usize,
    value_type: &DataType,
) -> Result<ArrayRef, FormatError>
where
    K: ArrowDictionaryKeyType,
    K::Native: TryFrom<usize>,
{
    let physical = value.data_type();
    if len == 0 {
        let values = decoded_flat_to_arrow(DecodedFlatColumn::empty(&physical), value_type)?;
        return dictionary_from_parts::<K>(Vec::new(), None, values);
    }
    if matches!(value, ScalarValue::Null(_)) {
        // Every row is null: no dictionary entry is needed.
        let values = decoded_flat_to_arrow(DecodedFlatColumn::empty(&physical), value_type)?;
        let keys = vec![K::Native::default(); len];
        return dictionary_from_parts::<K>(keys, Some(NullBuffer::new_null(len)), values);
    }
    let one = DecodedColumn::try_new_const(value, 1)?.materialize()?;
    let values = decoded_flat_to_arrow(one, value_type)?;
    let keys = vec![K::Native::default(); len];
    dictionary_from_parts::<K>(keys, None, values)
}

/// Converts a flat column to a dictionary: row `i` becomes key `i` when that fits, otherwise
/// equal values share one dictionary entry.
fn flat_to_dictionary<K>(
    flat: DecodedFlatColumn,
    value_type: &DataType,
) -> Result<ArrayRef, FormatError>
where
    K: ArrowDictionaryKeyType,
    K::Native: TryFrom<usize>,
{
    let len = flat.len();
    // Whether `count` entries fit the key type: keys are `0..count`.
    let fits = |count: usize| count == 0 || K::Native::try_from(count - 1).is_ok();
    if !flat.has_nulls() {
        if fits(len) {
            let keys = (0..len)
                .map(|row| {
                    K::Native::try_from(row).map_err(|_| FormatError::Overflow {
                        reason: "distinct dictionary values exceed key type capacity",
                    })
                })
                .collect::<Result<Vec<_>, _>>()?;
            let values = decoded_flat_to_arrow(flat, value_type)?;
            return dictionary_from_parts::<K>(keys, None, values);
        }
        return dedupe_to_dictionary::<K>(&flat, value_type);
    }
    let active = (0..len).filter(|&row| !flat.is_null(row)).count();
    if fits(active) {
        return positional_to_dictionary::<K>(&flat, value_type);
    }
    dedupe_to_dictionary::<K>(&flat, value_type)
}

/// Dictionary of a column with nulls whose non-null rows fit the key type: the k-th non-null row
/// gets key `k` and its own value, so nothing is compared. Null rows get a null key.
fn positional_to_dictionary<K>(
    flat: &DecodedFlatColumn,
    value_type: &DataType,
) -> Result<ArrayRef, FormatError>
where
    K: ArrowDictionaryKeyType,
    K::Native: TryFrom<usize>,
{
    let len = flat.len();
    let mut keys: Vec<K::Native> = Vec::with_capacity(len);
    let mut key_nulls = NullBufferBuilder::new(len);
    let mut active_rows: Vec<u32> = Vec::new();
    for row in 0..len {
        if flat.is_null(row) {
            keys.push(K::Native::default());
            key_nulls.append_null();
            continue;
        }
        let key = K::Native::try_from(active_rows.len()).map_err(|_| FormatError::Overflow {
            reason: "distinct dictionary values exceed key type capacity",
        })?;
        active_rows.push(u32::try_from(row).map_err(|_| FormatError::Overflow {
            reason: "row index exceeds u32::MAX",
        })?);
        keys.push(key);
        key_nulls.append_non_null();
    }
    let values = decoded_flat_to_arrow(flat.take(&active_rows, None)?, value_type)?;
    dictionary_from_parts::<K>(keys, key_nulls.finish(), values)
}

/// Identity of a row's value for hashing. Only the fixed-width and byte-string variants have one.
#[derive(Hash, PartialEq, Eq)]
enum RowKey<'a> {
    /// Bit pattern of a fixed-width value (distinct values have distinct patterns).
    Bits(u128),
    /// Bytes of a variable-width or fixed-width byte value.
    Bytes(&'a [u8]),
}

/// Value at `row` of a slice, or a typed error when the row is out of range.
fn at<T: Copy>(values: &[T], row: usize) -> Result<T, FormatError> {
    values.get(row).copied().ok_or(FormatError::InvalidBatch {
        reason: "row index out of bounds",
    })
}

/// A [`RowKey`] holding fixed-width bits.
fn bits<'a>(value: u128) -> Result<Option<RowKey<'a>>, FormatError> {
    Ok(Some(RowKey::Bits(value)))
}

/// The [`RowKey`] of `row`, or `None` for composite variants compared with `semantic_eq`.
fn row_key(flat: &DecodedFlat, row: usize) -> Result<Option<RowKey<'_>>, FormatError> {
    match flat {
        DecodedFlat::Null(_) => bits(0),
        DecodedFlat::Bool(bm) => bits(u128::from(bm.get(row))),
        DecodedFlat::Int8(v) => bits(at(v, row)? as u128),
        DecodedFlat::Int16(v) => bits(at(v, row)? as u128),
        DecodedFlat::Int32(v) => bits(at(v, row)? as u128),
        DecodedFlat::Int64(v) => bits(at(v, row)? as u128),
        DecodedFlat::UInt8(v) => bits(u128::from(at(v, row)?)),
        DecodedFlat::UInt16(v) => bits(u128::from(at(v, row)?)),
        DecodedFlat::UInt32(v) => bits(u128::from(at(v, row)?)),
        DecodedFlat::UInt64(v) => bits(u128::from(at(v, row)?)),
        DecodedFlat::Float16(v) => bits(u128::from(at(v, row)?)),
        DecodedFlat::Float32(v) => bits(u128::from(at(v, row)?.to_bits())),
        DecodedFlat::Float64(v) => bits(u128::from(at(v, row)?.to_bits())),
        DecodedFlat::Decimal128 { values, .. } => bits(at(values, row)? as u128),
        DecodedFlat::Decimal256 { values, .. } => Ok(Some(RowKey::Bytes(
            values
                .get(row)
                .ok_or(FormatError::InvalidBatch {
                    reason: "row index out of bounds",
                })?
                .as_slice(),
        ))),
        DecodedFlat::Date32(v) => bits(at(v, row)? as u128),
        DecodedFlat::Date64(v) => bits(at(v, row)? as u128),
        DecodedFlat::Time32 { values, .. } => bits(at(values, row)? as u128),
        DecodedFlat::Time64 { values, .. } => bits(at(values, row)? as u128),
        DecodedFlat::Timestamp { values, .. } => bits(at(values, row)? as u128),
        DecodedFlat::Duration { values, .. } => bits(at(values, row)? as u128),
        DecodedFlat::Interval(v) => {
            let iv: Interval = at(v, row)?;
            bits(
                (iv.months as u32 as u128) << 96
                    | (iv.days as u32 as u128) << 64
                    | (iv.nanos as u64 as u128),
            )
        }
        DecodedFlat::Utf8Raw(raw) => {
            let (start, end) = offset_range(raw.offsets(), row)?;
            let bytes = raw
                .bytes()
                .get(start..end)
                .ok_or(FormatError::InvalidBatch {
                    reason: "utf8 offsets exceed the value buffer",
                })?;
            Ok(Some(RowKey::Bytes(bytes)))
        }
        DecodedFlat::Utf8(utf8) => Ok(Some(RowKey::Bytes(
            utf8.get(row)
                .ok_or(FormatError::InvalidBatch {
                    reason: "row index out of bounds",
                })?
                .as_bytes(),
        ))),
        DecodedFlat::Binary(bin) => Ok(Some(RowKey::Bytes(bin.get(row).ok_or(
            FormatError::InvalidBatch {
                reason: "row index out of bounds",
            },
        )?))),
        DecodedFlat::FixedSizeBinary(fsb) => Ok(Some(RowKey::Bytes(fsb.get(row).ok_or(
            FormatError::InvalidBatch {
                reason: "row index out of bounds",
            },
        )?))),
        DecodedFlat::List { .. }
        | DecodedFlat::FixedSizeList { .. }
        | DecodedFlat::Map { .. }
        | DecodedFlat::MapUtf8(_)
        | DecodedFlat::Struct { .. } => Ok(None),
    }
}

/// Dictionary of the distinct non-null values of `flat`, numbered in first-seen order.
///
/// Fixed-width and byte-string values are matched by hashing their bit pattern or bytes. Other
/// values are compared with [`ScalarValue::semantic_eq`]. Null rows get a null key and no entry.
fn dedupe_to_dictionary<K>(
    flat: &DecodedFlatColumn,
    value_type: &DataType,
) -> Result<ArrayRef, FormatError>
where
    K: ArrowDictionaryKeyType,
    K::Native: TryFrom<usize>,
{
    let len = flat.len();
    let mut keys: Vec<K::Native> = Vec::with_capacity(len);
    let mut key_nulls = NullBufferBuilder::new(len);
    let mut first_rows: Vec<u32> = Vec::new();
    let mut hashed: HashMap<RowKey<'_>, K::Native> = HashMap::new();
    let mut composite: Vec<(ScalarValue, K::Native)> = Vec::new();
    let capacity_error = || FormatError::Overflow {
        reason: "distinct dictionary values exceed key type capacity",
    };
    for row in 0..len {
        if flat.is_null(row) {
            keys.push(K::Native::default());
            key_nulls.append_null();
            continue;
        }
        let row32 = u32::try_from(row).map_err(|_| FormatError::Overflow {
            reason: "row index exceeds u32::MAX",
        })?;
        let key = match row_key(flat.data(), row)? {
            Some(rk) => match hashed.get(&rk) {
                Some(&key) => key,
                None => {
                    let key =
                        K::Native::try_from(first_rows.len()).map_err(|_| capacity_error())?;
                    first_rows.push(row32);
                    hashed.insert(rk, key);
                    key
                }
            },
            None => {
                let scalar = flat.get_scalar(row)?;
                match composite.iter().find(|(seen, _)| seen.semantic_eq(&scalar)) {
                    Some(&(_, key)) => key,
                    None => {
                        let key =
                            K::Native::try_from(first_rows.len()).map_err(|_| capacity_error())?;
                        first_rows.push(row32);
                        composite.push((scalar, key));
                        key
                    }
                }
            }
        };
        keys.push(key);
        key_nulls.append_non_null();
    }
    let unique = flat.take(&first_rows, None)?;
    let values = decoded_flat_to_arrow(unique, value_type)?;
    dictionary_from_parts::<K>(keys, key_nulls.finish(), values)
}

/// Dispatches a `RunEndEncoded` target on its run-end type.
fn run_end_to_arrow(
    col: DecodedColumn,
    run_field: &FieldRef,
    value_field: &FieldRef,
) -> Result<ArrayRef, FormatError> {
    match run_field.data_type() {
        DataType::Int16 => run_end_array::<Int16Type>(col, run_field, value_field),
        DataType::Int32 => run_end_array::<Int32Type>(col, run_field, value_field),
        DataType::Int64 => run_end_array::<Int64Type>(col, run_field, value_field),
        _ => Err(FormatError::UnsupportedType {
            reason: "run-end field must be Int16, Int32 or Int64",
        }),
    }
}

/// A run end as the run-end type `R`, or an overflow error.
fn to_run_end<R>(end: usize) -> Result<R::Native, FormatError>
where
    R: RunEndIndexType,
    R::Native: TryFrom<usize>,
{
    R::Native::try_from(end).map_err(|_| FormatError::Overflow {
        reason: "run end exceeds the run-end field capacity",
    })
}

/// Converts a column to a `RunEndEncoded` array. `Rle` values move zero-copy and its run ends
/// are converted to `R`, `Const` is one run, and any other column gets one run per row.
fn run_end_array<R>(
    col: DecodedColumn,
    run_field: &FieldRef,
    value_field: &FieldRef,
) -> Result<ArrayRef, FormatError>
where
    R: RunEndIndexType,
    R::Native: TryFrom<usize>,
{
    let value_type = value_field.data_type();
    let (values, ends, logical_len) = match col {
        DecodedColumn::Rle(rle) => {
            let (values, run_ends) = rle.into_parts();
            let logical_len = run_ends.last().map_or(0, |&end| end as usize);
            let ends = run_ends
                .iter()
                .map(|&end| to_run_end::<R>(end as usize))
                .collect::<Result<Vec<_>, _>>()?;
            let values = decoded_flat_to_arrow(Arc::unwrap_or_clone(values), value_type)?;
            (values, ends, logical_len)
        }
        DecodedColumn::Const { value, len } => {
            if len == 0 {
                let values = decoded_flat_to_arrow(
                    DecodedFlatColumn::empty(&value.data_type()),
                    value_type,
                )?;
                (values, Vec::new(), 0)
            } else {
                let one = DecodedColumn::try_new_const(value, 1)?.materialize()?;
                let values = decoded_flat_to_arrow(one, value_type)?;
                (values, vec![to_run_end::<R>(len)?], len)
            }
        }
        other => {
            let flat = flat_of(other)?;
            let len = flat.len();
            if len == 0 {
                (decoded_flat_to_arrow(flat, value_type)?, Vec::new(), 0)
            } else {
                let ends = (1..=len)
                    .map(to_run_end::<R>)
                    .collect::<Result<Vec<_>, _>>()?;
                (decoded_flat_to_arrow(flat, value_type)?, ends, len)
            }
        }
    };
    build_run_end_array::<R>(run_field, value_field, ends, values, logical_len)
}

/// Assembles a `RunEndEncoded` array from its run ends and values with `ArrayData`, which keeps
/// the exact child field names, nullability and metadata of the target.
fn build_run_end_array<R: RunEndIndexType>(
    run_field: &FieldRef,
    value_field: &FieldRef,
    ends: Vec<R::Native>,
    values: ArrayRef,
    logical_len: usize,
) -> Result<ArrayRef, FormatError> {
    if !value_field.is_nullable() && values.logical_null_count() > 0 {
        return Err(FormatError::InvalidBatch {
            reason: "null value in non-nullable RunEndEncoded values field",
        });
    }
    let run_ends = PrimitiveArray::<R>::try_new(ScalarBuffer::from(ends), None).map_err(|_| {
        FormatError::InvalidBatch {
            reason: "run ends do not match the run-end type",
        }
    })?;
    let data = ArrayData::builder(DataType::RunEndEncoded(
        Arc::clone(run_field),
        Arc::clone(value_field),
    ))
    .len(logical_len)
    .add_child_data(run_ends.into_data())
    .add_child_data(values.into_data())
    .build()
    .map_err(|_| FormatError::InvalidBatch {
        reason: "failed to construct Arrow RunEndEncoded array",
    })?;
    Ok(make_array(data))
}

/// Builds the entries struct and map array of a `Map` target.
fn build_map(
    target: &DataType,
    offsets: Vec<u32>,
    keys: ArrayRef,
    values: ArrayRef,
    entry_count: usize,
    nulls: Option<NullBuffer>,
) -> Result<ArrayRef, FormatError> {
    let DataType::Map(entries_field, keys_sorted) = target else {
        return Err(arrow_mismatch());
    };
    let DataType::Struct(entry_fields) = entries_field.data_type() else {
        return Err(arrow_mismatch());
    };
    let entries = StructArray::try_new_with_length(
        entry_fields.clone(),
        vec![keys, values],
        None,
        entry_count,
    )
    .map_err(|_| FormatError::InvalidBatch {
        reason: "failed to construct map entries",
    })?;
    let map = MapArray::try_new(
        Arc::clone(entries_field),
        u32_offsets_to_i32(offsets)?,
        entries,
        nulls,
        *keys_sorted,
    )
    .map_err(|_| FormatError::InvalidBatch {
        reason: "failed to construct Arrow map array",
    })?;
    Ok(Arc::new(map))
}

/// The key and value fields of a `Map` target.
fn map_entry_fields(target: &DataType) -> Result<(&FieldRef, &FieldRef), FormatError> {
    let DataType::Map(entries_field, _) = target else {
        return Err(arrow_mismatch());
    };
    let DataType::Struct(fields) = entries_field.data_type() else {
        return Err(arrow_mismatch());
    };
    match (fields.first(), fields.get(1), fields.len()) {
        (Some(key), Some(value), 2) => Ok((key, value)),
        _ => Err(arrow_mismatch()),
    }
}

/// Converts a flat column to the Arrow array of `target_dt`.
fn decoded_flat_to_arrow(
    col: DecodedFlatColumn,
    target: &DataType,
) -> Result<ArrayRef, FormatError> {
    let (flat, nulls) = col.into_parts();
    let len = flat.len();
    let nulls = null_buffer(nulls, len)?;
    match flat {
        DecodedFlat::Null(_) => match target {
            DataType::Null => Ok(Arc::new(NullArray::new(len))),
            _ => Err(arrow_mismatch()),
        },
        DecodedFlat::Bool(bits) => match target {
            // The bitmap and the null buffer both have `len` rows (checked above).
            DataType::Boolean => Ok(Arc::new(BooleanArray::new(
                bitmap_to_boolean_buffer(bits),
                nulls,
            ))),
            _ => Err(arrow_mismatch()),
        },
        DecodedFlat::Int8(v) => match target {
            DataType::Int8 => prim::<Int8Type>(v, nulls),
            _ => Err(arrow_mismatch()),
        },
        DecodedFlat::Int16(v) => match target {
            DataType::Int16 => prim::<Int16Type>(v, nulls),
            _ => Err(arrow_mismatch()),
        },
        DecodedFlat::Int32(v) => match target {
            DataType::Int32 => prim::<Int32Type>(v, nulls),
            _ => Err(arrow_mismatch()),
        },
        DecodedFlat::Int64(v) => match target {
            DataType::Int64 => prim::<Int64Type>(v, nulls),
            _ => Err(arrow_mismatch()),
        },
        DecodedFlat::UInt8(v) => match target {
            DataType::UInt8 => prim::<UInt8Type>(v, nulls),
            _ => Err(arrow_mismatch()),
        },
        DecodedFlat::UInt16(v) => match target {
            DataType::UInt16 => prim::<UInt16Type>(v, nulls),
            _ => Err(arrow_mismatch()),
        },
        DecodedFlat::UInt32(v) => match target {
            DataType::UInt32 => prim::<UInt32Type>(v, nulls),
            _ => Err(arrow_mismatch()),
        },
        DecodedFlat::UInt64(v) => match target {
            DataType::UInt64 => prim::<UInt64Type>(v, nulls),
            _ => Err(arrow_mismatch()),
        },
        DecodedFlat::Float16(v) => match target {
            DataType::Float16 => {
                // `u16` and `f16` share size and alignment; `ScalarBuffer::new` views the moved
                // Vec with offset 0 and exactly `len` elements, so its checks always pass.
                let values = ScalarBuffer::new(Buffer::from_vec(v), 0, len);
                let array =
                    PrimitiveArray::<Float16Type>::try_new(values, nulls).map_err(|_| {
                        FormatError::InvalidBatch {
                            reason: "failed to construct Float16 array",
                        }
                    })?;
                Ok(Arc::new(array))
            }
            _ => Err(arrow_mismatch()),
        },
        DecodedFlat::Float32(v) => match target {
            DataType::Float32 => prim::<Float32Type>(v, nulls),
            _ => Err(arrow_mismatch()),
        },
        DecodedFlat::Float64(v) => match target {
            DataType::Float64 => prim::<Float64Type>(v, nulls),
            _ => Err(arrow_mismatch()),
        },
        DecodedFlat::Decimal128 { values, .. } => match target {
            DataType::Decimal128(p, s) => decimal::<Decimal128Type>(values, nulls, *p, *s),
            DataType::Decimal32(p, s) => {
                let narrowed = narrow(
                    &values,
                    nulls.as_ref(),
                    "decimal128 value overflows Decimal32",
                    |v| i32::try_from(v).ok(),
                )?;
                decimal::<Decimal32Type>(narrowed, nulls, *p, *s)
            }
            DataType::Decimal64(p, s) => {
                let narrowed = narrow(
                    &values,
                    nulls.as_ref(),
                    "decimal128 value overflows Decimal64",
                    |v| i64::try_from(v).ok(),
                )?;
                decimal::<Decimal64Type>(narrowed, nulls, *p, *s)
            }
            _ => Err(arrow_mismatch()),
        },
        DecodedFlat::Decimal256 { values, .. } => match target {
            DataType::Decimal256(p, s) => {
                let wide: Vec<i256> = values.into_iter().map(i256::from_le_bytes).collect();
                decimal::<Decimal256Type>(wide, nulls, *p, *s)
            }
            _ => Err(arrow_mismatch()),
        },
        DecodedFlat::Date32(v) => match target {
            DataType::Date32 => prim::<Date32Type>(v, nulls),
            _ => Err(arrow_mismatch()),
        },
        DecodedFlat::Date64(v) => match target {
            DataType::Date64 => prim::<Date64Type>(v, nulls),
            _ => Err(arrow_mismatch()),
        },
        DecodedFlat::Time32 { values, .. } => match target {
            DataType::Time32(TimeUnit::Second) => prim::<Time32SecondType>(values, nulls),
            DataType::Time32(TimeUnit::Millisecond) => prim::<Time32MillisecondType>(values, nulls),
            _ => Err(arrow_mismatch()),
        },
        DecodedFlat::Time64 { values, .. } => match target {
            DataType::Time64(TimeUnit::Microsecond) => prim::<Time64MicrosecondType>(values, nulls),
            DataType::Time64(TimeUnit::Nanosecond) => prim::<Time64NanosecondType>(values, nulls),
            _ => Err(arrow_mismatch()),
        },
        DecodedFlat::Timestamp { values, .. } => match target {
            DataType::Timestamp(unit, tz) => match unit {
                TimeUnit::Second => timestamp::<TimestampSecondType>(values, nulls, tz.clone()),
                TimeUnit::Millisecond => {
                    timestamp::<TimestampMillisecondType>(values, nulls, tz.clone())
                }
                TimeUnit::Microsecond => {
                    timestamp::<TimestampMicrosecondType>(values, nulls, tz.clone())
                }
                TimeUnit::Nanosecond => {
                    timestamp::<TimestampNanosecondType>(values, nulls, tz.clone())
                }
            },
            _ => Err(arrow_mismatch()),
        },
        DecodedFlat::Duration { values, .. } => match target {
            DataType::Duration(TimeUnit::Second) => prim::<DurationSecondType>(values, nulls),
            DataType::Duration(TimeUnit::Millisecond) => {
                prim::<DurationMillisecondType>(values, nulls)
            }
            DataType::Duration(TimeUnit::Microsecond) => {
                prim::<DurationMicrosecondType>(values, nulls)
            }
            DataType::Duration(TimeUnit::Nanosecond) => {
                prim::<DurationNanosecondType>(values, nulls)
            }
            _ => Err(arrow_mismatch()),
        },
        DecodedFlat::Interval(values) => interval_to_arrow(values, nulls, target),
        DecodedFlat::Utf8Raw(raw) => {
            let (offsets, bytes) = raw.into_parts();
            match target {
                DataType::Utf8 => {
                    let offsets = u32_offsets_to_i32(offsets)?;
                    let array = StringArray::try_new(offsets, Buffer::from_vec(bytes), nulls)
                        .map_err(|_| FormatError::InvalidUtf8)?;
                    Ok(Arc::new(array))
                }
                DataType::LargeUtf8 => {
                    let offsets = u32_offsets_to_i64(offsets)?;
                    let array = LargeStringArray::try_new(offsets, Buffer::from_vec(bytes), nulls)
                        .map_err(|_| FormatError::InvalidUtf8)?;
                    Ok(Arc::new(array))
                }
                DataType::Utf8View => {
                    // One validation pass over the bytes; `String::from_utf8` moves them.
                    let text = String::from_utf8(bytes).map_err(|_| FormatError::InvalidUtf8)?;
                    string_view(&offsets, &text, nulls.as_ref())
                }
                _ => Err(arrow_mismatch()),
            }
        }
        DecodedFlat::Utf8(utf8) => {
            let (offsets, text) = utf8.into_string_parts();
            match target {
                DataType::Utf8 => {
                    let offsets = u32_offsets_to_i32(offsets)?;
                    let array =
                        StringArray::try_new(offsets, Buffer::from_vec(text.into_bytes()), nulls)
                            .map_err(|_| FormatError::InvalidUtf8)?;
                    Ok(Arc::new(array))
                }
                DataType::LargeUtf8 => {
                    let offsets = u32_offsets_to_i64(offsets)?;
                    let array = LargeStringArray::try_new(
                        offsets,
                        Buffer::from_vec(text.into_bytes()),
                        nulls,
                    )
                    .map_err(|_| FormatError::InvalidUtf8)?;
                    Ok(Arc::new(array))
                }
                DataType::Utf8View => string_view(&offsets, &text, nulls.as_ref()),
                _ => Err(arrow_mismatch()),
            }
        }
        DecodedFlat::Binary(bin) => {
            let (offsets, bytes) = bin.into_parts();
            match target {
                DataType::Binary => {
                    let offsets = u32_offsets_to_i32(offsets)?;
                    let array = BinaryArray::try_new(offsets, Buffer::from_vec(bytes), nulls)
                        .map_err(|_| FormatError::InvalidBatch {
                            reason: "failed to construct Arrow binary array",
                        })?;
                    Ok(Arc::new(array))
                }
                DataType::LargeBinary => {
                    let offsets = u32_offsets_to_i64(offsets)?;
                    let array = LargeBinaryArray::try_new(offsets, Buffer::from_vec(bytes), nulls)
                        .map_err(|_| FormatError::InvalidBatch {
                            reason: "failed to construct Arrow large binary array",
                        })?;
                    Ok(Arc::new(array))
                }
                DataType::BinaryView => binary_view(&offsets, &bytes, nulls.as_ref()),
                _ => Err(arrow_mismatch()),
            }
        }
        DecodedFlat::FixedSizeBinary(fsb) => match target {
            DataType::FixedSizeBinary(width) => {
                let declared = fsb.width();
                if i32::try_from(declared).ok() != Some(*width) {
                    return Err(arrow_mismatch());
                }
                let array = FixedSizeBinaryArray::try_new(
                    *width,
                    Buffer::from_vec(fsb.into_bytes()),
                    nulls,
                )
                .map_err(|_| FormatError::InvalidBatch {
                    reason: "failed to construct Arrow fixed-size binary array",
                })?;
                Ok(Arc::new(array))
            }
            _ => Err(arrow_mismatch()),
        },
        DecodedFlat::List {
            offsets, values, ..
        } => match target {
            DataType::List(item) => {
                let values = decoded_column_to_arrow(*values, item.data_type())?;
                let array = ListArray::try_new(
                    Arc::clone(item),
                    u32_offsets_to_i32(offsets)?,
                    values,
                    nulls,
                )
                .map_err(|_| FormatError::InvalidBatch {
                    reason: "failed to construct Arrow list array",
                })?;
                Ok(Arc::new(array))
            }
            DataType::LargeList(item) => {
                let values = decoded_column_to_arrow(*values, item.data_type())?;
                let array = LargeListArray::try_new(
                    Arc::clone(item),
                    u32_offsets_to_i64(offsets)?,
                    values,
                    nulls,
                )
                .map_err(|_| FormatError::InvalidBatch {
                    reason: "failed to construct Arrow large list array",
                })?;
                Ok(Arc::new(array))
            }
            _ => Err(arrow_mismatch()),
        },
        DecodedFlat::FixedSizeList { len, values, .. } => match target {
            DataType::FixedSizeList(item, size) => {
                if i32::try_from(len).ok() != Some(*size) {
                    return Err(FormatError::InvalidBatch {
                        reason: "fixed-size list length does not match the target type",
                    });
                }
                let values = decoded_column_to_arrow(*values, item.data_type())?;
                let array = FixedSizeListArray::try_new(Arc::clone(item), *size, values, nulls)
                    .map_err(|_| FormatError::InvalidBatch {
                        reason: "failed to construct Arrow fixed-size list array",
                    })?;
                Ok(Arc::new(array))
            }
            _ => Err(arrow_mismatch()),
        },
        DecodedFlat::MapUtf8(buf) => {
            let (offsets, keys, values, value_nulls) = (*buf).into_parts();
            let (key_field, value_field) = map_entry_fields(target)?;
            let entry_count = keys.len();
            let keys = decoded_column_to_arrow(
                DecodedColumn::Flat(DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8Raw(keys),
                    None,
                )?),
                key_field.data_type(),
            )?;
            let values = decoded_column_to_arrow(
                DecodedColumn::Flat(DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8Raw(values),
                    value_nulls,
                )?),
                value_field.data_type(),
            )?;
            build_map(target, offsets, keys, values, entry_count, nulls)
        }
        DecodedFlat::Map {
            offsets,
            keys,
            values,
            ..
        } => {
            let (key_field, value_field) = map_entry_fields(target)?;
            let entry_count = keys.len();
            let keys = decoded_column_to_arrow(*keys, key_field.data_type())?;
            let values = decoded_column_to_arrow(*values, value_field.data_type())?;
            build_map(target, offsets, keys, values, entry_count, nulls)
        }
        DecodedFlat::Struct {
            columns, row_count, ..
        } => match target {
            DataType::Struct(fields) => {
                if columns.len() != fields.len() {
                    return Err(FormatError::InvalidBatch {
                        reason: "struct column count does not match the target type",
                    });
                }
                let arrays = columns
                    .into_iter()
                    .zip(fields.iter())
                    .map(|(column, field)| decoded_column_to_arrow(column, field.data_type()))
                    .collect::<Result<Vec<_>, _>>()?;
                let array =
                    StructArray::try_new_with_length(fields.clone(), arrays, nulls, row_count)
                        .map_err(|_| FormatError::InvalidBatch {
                            reason: "failed to construct Arrow struct array",
                        })?;
                Ok(Arc::new(array))
            }
            _ => Err(arrow_mismatch()),
        },
    }
}

/// Converts an `Interval` column to the interval unit of `target`.
///
/// Null slots carry the zero interval. A `YearMonth` or `DayTime` target can hold only one kind
/// of interval, so an active row that needs the other fields is an overflow error.
fn interval_to_arrow(
    values: Vec<Interval>,
    nulls: Option<NullBuffer>,
    target: &DataType,
) -> Result<ArrayRef, FormatError> {
    let not_representable = "interval has fields that the target interval unit cannot hold";
    match target {
        DataType::Interval(IntervalUnit::MonthDayNano) => {
            let values = values
                .into_iter()
                .map(|iv| IntervalMonthDayNano::new(iv.months, iv.days, iv.nanos))
                .collect::<Vec<_>>();
            prim::<IntervalMonthDayNanoType>(values, nulls)
        }
        DataType::Interval(IntervalUnit::YearMonth) => {
            let months = values
                .iter()
                .enumerate()
                .map(|(row, iv)| {
                    if is_row_null(nulls.as_ref(), row) {
                        return Ok(0);
                    }
                    if iv.days != 0 || iv.nanos != 0 {
                        return Err(FormatError::Overflow {
                            reason: not_representable,
                        });
                    }
                    Ok(iv.months)
                })
                .collect::<Result<Vec<i32>, _>>()?;
            prim::<IntervalYearMonthType>(months, nulls)
        }
        DataType::Interval(IntervalUnit::DayTime) => {
            let day_time = values
                .iter()
                .enumerate()
                .map(|(row, iv)| {
                    if is_row_null(nulls.as_ref(), row) {
                        return Ok(IntervalDayTime::ZERO);
                    }
                    let millis = i32::try_from(iv.nanos / 1_000_000).ok();
                    match millis {
                        Some(ms) if iv.months == 0 && iv.nanos % 1_000_000 == 0 => {
                            Ok(IntervalDayTime::new(iv.days, ms))
                        }
                        _ => Err(FormatError::Overflow {
                            reason: not_representable,
                        }),
                    }
                })
                .collect::<Result<Vec<IntervalDayTime>, _>>()?;
            prim::<IntervalDayTimeType>(day_time, nulls)
        }
        _ => Err(arrow_mismatch()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arrow::test_fixtures::{
        all_types_batch, all_types_extended_batch, dictionary_column, rle_rows, run_array,
    };
    use crate::arrow::{
        arrow_schema_to_format, project_arrow_schema, record_batch_to_decoded_batch,
    };
    use crate::column::{
        DecodedDictColumn, DecodedRleColumn, MapUtf8Buffer, RawUtf8Buffer, Selection,
    };
    use crate::types::{FormatField, FormatSchema, PhysicalType, ScalarValue};
    use arrow_array::cast::AsArray;
    use arrow_array::types::{
        Int8Type, Int16Type, Int32Type, Int64Type, UInt8Type, UInt16Type, UInt32Type, UInt64Type,
    };
    use arrow_array::{
        DictionaryArray, FixedSizeBinaryArray as FsbArray, Float16Array, Int8Array, Int16Array,
        Int32Array, Int64Array, ListArray, RunArray, StringArray,
    };
    use arrow_buffer::Buffer;
    use arrow_schema::{Field, Fields, Schema};

    /// Int64 column of `values` with `nulls` (`false` = null) as a flat decoded column.
    fn int64_flat(values: &[i64], nulls: Option<&[bool]>) -> DecodedColumn {
        let nulls = nulls.map(Bitmap::from_bools);
        DecodedColumn::Flat(
            DecodedFlatColumn::try_new(DecodedFlat::Int64(values.to_vec()), nulls)
                .expect("int64 column"),
        )
    }

    /// Utf8 column of `values` (no nulls) as a flat decoded column.
    fn utf8_flat(values: &[&str]) -> DecodedColumn {
        let options: Vec<Option<&str>> = values.iter().map(|v| Some(*v)).collect();
        utf8_flat_nulls(&options)
    }

    /// Utf8 column with `None` rows as nulls.
    fn utf8_flat_nulls(values: &[Option<&str>]) -> DecodedColumn {
        let mut offsets = vec![0u32];
        let mut bytes = Vec::new();
        let mut valid = Vec::with_capacity(values.len());
        for value in values {
            bytes.extend_from_slice(value.unwrap_or("").as_bytes());
            offsets.push(bytes.len() as u32);
            valid.push(value.is_some());
        }
        let raw = RawUtf8Buffer::try_new(offsets, bytes).expect("utf8 buffer");
        let nulls = valid.iter().any(|v| !v).then(|| Bitmap::from_bools(&valid));
        DecodedColumn::Flat(
            DecodedFlatColumn::try_new(DecodedFlat::Utf8Raw(raw), nulls).expect("utf8 column"),
        )
    }

    /// Utf8 values with `None` as nulls, as the values of a dictionary.
    fn utf8_dict(values: &[Option<&str>]) -> Arc<DecodedFlatColumn> {
        match utf8_flat_nulls(values) {
            DecodedColumn::Flat(f) => Arc::new(f),
            other => panic!("unexpected column {other:?}"),
        }
    }

    /// Converts `column` into a one-column batch of `target`.
    fn convert_one(
        target: Schema,
        column: DecodedColumn,
        raw_len: usize,
    ) -> Result<RecordBatch, FormatError> {
        let target = Arc::new(target);
        let format = Arc::new(arrow_schema_to_format(target.as_ref())?);
        let batch = DecodedBatch::try_new(format, vec![column], raw_len, Selection::All)?;
        decoded_batch_to_record_batch(batch, &target)
    }

    fn one_field(name: &str, data_type: DataType, nullable: bool) -> Schema {
        Schema::new(vec![Field::new(name, data_type, nullable)])
    }

    fn dict_type(key: DataType, value: DataType) -> DataType {
        DataType::Dictionary(Box::new(key), Box::new(value))
    }

    fn ree_type(run: DataType, value: DataType, value_nullable: bool) -> DataType {
        DataType::RunEndEncoded(
            Arc::new(Field::new("run_ends", run, false)),
            Arc::new(Field::new("values", value, value_nullable)),
        )
    }
    #[test]
    fn full_v1_round_trip_record_batch_to_decoded_and_back() {
        let (schema, batch, _expected) = all_types_batch();
        let format = Arc::new(arrow_schema_to_format(schema.as_ref()).expect("format"));
        let decoded = record_batch_to_decoded_batch(&batch, &format).expect("decode");
        let back = decoded_batch_to_record_batch(decoded, &schema).expect("encode");
        assert_eq!(back.schema(), batch.schema());
        assert_eq!(back, batch);

        // A sliced input converts back to the same sliced rows.
        let sliced = batch.slice(2, 5);
        let decoded = record_batch_to_decoded_batch(&sliced, &format).expect("decode slice");
        let back = decoded_batch_to_record_batch(decoded, &schema).expect("encode slice");
        assert_eq!(back, sliced);

        // The target schema's `dict_is_ordered` flag reaches the output schema.
        let dict_idx = schema
            .fields()
            .iter()
            .position(|f| matches!(f.data_type(), DataType::Dictionary(_, _)))
            .expect("all_types_batch has a dictionary field");
        let ordered = Arc::new(Schema::new(
            schema
                .fields()
                .iter()
                .enumerate()
                .map(|(idx, f)| {
                    let f = f.as_ref().clone();
                    if idx == dict_idx {
                        f.with_dict_is_ordered(true)
                    } else {
                        f
                    }
                })
                .collect::<Vec<Field>>(),
        ));
        let decoded = record_batch_to_decoded_batch(&batch, &format).expect("decode");
        let back = decoded_batch_to_record_batch(decoded, &ordered).expect("encode ordered");
        assert_eq!(back.schema().field(dict_idx).dict_is_ordered(), Some(true));
        assert_eq!(back.columns(), batch.columns());
    }

    #[test]
    fn interval_day_time_rejects_overflow_but_tolerates_null_slots() {
        let target = one_field("i", DataType::Interval(IntervalUnit::DayTime), true);
        let interval = |months, days, nanos| Interval {
            months,
            days,
            nanos,
        };
        // An active row with calendar months cannot be a DayTime value.
        let months =
            DecodedFlatColumn::try_new(DecodedFlat::Interval(vec![interval(1, 0, 0)]), None)
                .expect("interval column");
        assert!(convert_one(target.clone(), DecodedColumn::Flat(months), 1).is_err());
        // Milliseconds beyond i32::MAX overflow, even when the rest of the value fits.
        let too_long = DecodedFlatColumn::try_new(
            DecodedFlat::Interval(vec![interval(0, 0, 3_000_000_000_000_000)]),
            None,
        )
        .expect("interval column");
        assert!(convert_one(target.clone(), DecodedColumn::Flat(too_long), 1).is_err());
        // The same values in a null slot are not read, so they convert to the zero interval.
        let nulls = Bitmap::from_bools(&[false]);
        let masked = DecodedFlatColumn::try_new(
            DecodedFlat::Interval(vec![interval(1, 0, 3_000_000_000_000_000)]),
            Some(nulls),
        )
        .expect("interval column");
        let batch = convert_one(target, DecodedColumn::Flat(masked), 1).expect("null slot");
        assert!(batch.column(0).is_null(0));
    }

    #[test]
    fn fixed_size_list_and_struct_child_counts_must_match_the_target() {
        // FixedSizeList: the decoded `len` must equal the target's list size.
        let values = int64_flat(&[1, 2], None);
        let fsl = DecodedFlatColumn::try_new(
            DecodedFlat::FixedSizeList {
                item_type: PhysicalType::Int64,
                len: 2,
                values: Box::new(values),
            },
            None,
        )
        .expect("fixed-size list column");
        // Called on the column directly: `convert_one` would reject the mismatch earlier, in
        // `DecodedBatch::try_new`, and never reach this check.
        let target =
            DataType::FixedSizeList(Arc::new(Field::new("item", DataType::Int64, true)), 3);
        let got = decoded_column_to_arrow(DecodedColumn::Flat(fsl), &target).map(|_| ());
        assert!(
            matches!(
                got,
                Err(FormatError::InvalidBatch {
                    reason: "fixed-size list length does not match the target type"
                })
            ),
            "{got:?}"
        );

        // Struct: the decoded column count must equal the target's field count.
        let st = DecodedFlatColumn::try_new(
            DecodedFlat::Struct {
                fields: Vec::new(),
                columns: Vec::new(),
                row_count: 1,
            },
            None,
        )
        .expect("struct column");
        let target = DataType::Struct(Fields::from(vec![Field::new("a", DataType::Int64, true)]));
        let got = decoded_column_to_arrow(DecodedColumn::Flat(st), &target).map(|_| ());
        assert!(
            matches!(
                got,
                Err(FormatError::InvalidBatch {
                    reason: "struct column count does not match the target type"
                })
            ),
            "{got:?}"
        );
    }

    /// Arrow -> `DecodedBatch` -> Arrow must give back the same batch and schema.
    fn assert_round_trips(schema: &Arc<Schema>, batch: &RecordBatch) {
        let format = Arc::new(arrow_schema_to_format(schema.as_ref()).expect("format"));
        let decoded = record_batch_to_decoded_batch(batch, &format).expect("decode");
        let back = decoded_batch_to_record_batch(decoded, schema).expect("encode");
        assert_eq!(back.schema(), batch.schema());
        assert_eq!(back, *batch);
    }

    #[test]
    fn all_types_extended_batch_round_trips() {
        let (schema, batch) = all_types_extended_batch();
        assert_round_trips(&schema, &batch);
        // A slice that starts inside the view and REE columns keeps the same rows.
        let sliced = batch.slice(1, 2);
        assert_round_trips(&schema, &sliced);
    }

    #[test]
    fn dictionary_key_widths_round_trip() {
        let keys = [Some(0), None, Some(1), Some(0)];
        let columns: Vec<(&str, ArrayRef)> = vec![
            ("i8", dictionary_column::<Int8Type>(&keys)),
            ("i16", dictionary_column::<Int16Type>(&keys)),
            ("i32", dictionary_column::<Int32Type>(&keys)),
            ("i64", dictionary_column::<Int64Type>(&keys)),
            ("u8", dictionary_column::<UInt8Type>(&keys)),
            ("u16", dictionary_column::<UInt16Type>(&keys)),
            ("u32", dictionary_column::<UInt32Type>(&keys)),
            ("u64", dictionary_column::<UInt64Type>(&keys)),
        ];
        let schema = Arc::new(Schema::new(
            columns
                .iter()
                .map(|(name, array)| Field::new(*name, array.data_type().clone(), true))
                .collect::<Vec<_>>(),
        ));
        let arrays: Vec<ArrayRef> = columns.into_iter().map(|(_, a)| a).collect();
        let batch = RecordBatch::try_new(schema.clone(), arrays).expect("batch");
        assert_round_trips(&schema, &batch);
    }

    /// Converts `array` (one column `c`) through the decoded form to a column of type `target`.
    fn through_decoded(array: ArrayRef, target: DataType) -> Result<RecordBatch, FormatError> {
        let source = Arc::new(Schema::new(vec![Field::new(
            "c",
            array.data_type().clone(),
            true,
        )]));
        let batch = RecordBatch::try_new(source.clone(), vec![array]).expect("source batch");
        let format = Arc::new(arrow_schema_to_format(source.as_ref())?);
        let decoded = record_batch_to_decoded_batch(&batch, &format)?;
        let target = Arc::new(one_field("c", target, true));
        decoded_batch_to_record_batch(decoded, &target)
    }

    /// Dictionary target with an `Int8` key over `value`.
    fn int8_dict(value: DataType) -> DataType {
        dict_type(DataType::Int8, value)
    }

    /// Strings of a `Dictionary<Int8, Utf8>` column; `None` for null rows.
    fn dict_strings(array: &ArrayRef) -> Vec<Option<String>> {
        let dict = array.as_dictionary::<Int8Type>();
        let values = dict.values().as_string::<i32>();
        (0..dict.len())
            .map(|row| {
                if dict.is_null(row) {
                    None
                } else {
                    let key = dict.keys().value(row) as usize;
                    Some(values.value(key).to_owned())
                }
            })
            .collect()
    }

    /// Rows of a `RunEndEncoded<Int32, Utf8>` column, expanded; `None` for null values.
    fn ree_strings(array: &ArrayRef) -> Vec<Option<String>> {
        let run = array
            .as_any()
            .downcast_ref::<RunArray<Int32Type>>()
            .expect("run-end array");
        let values = run.values().as_string::<i32>();
        let mut out = Vec::new();
        let mut start = 0_usize;
        for (physical, &end) in run.run_ends().values().iter().enumerate() {
            let end = end as usize;
            for _ in start..end {
                out.push(if values.is_null(physical) {
                    None
                } else {
                    Some(values.value(physical).to_owned())
                });
            }
            start = end;
        }
        out
    }

    #[test]
    fn composite_dictionary_dedupes_past_128_rows_and_overflows_on_distinct_values() {
        // Lists: 200 rows, every tenth row null, three distinct non-null values. The active
        // rows do not fit in Int8 keys, so the values are deduplicated.
        let rows: Vec<Option<Vec<Option<i32>>>> = (0..200_usize)
            .map(|i| {
                if i % 10 == 9 {
                    None
                } else {
                    Some(vec![Some((i % 3) as i32)])
                }
            })
            .collect();
        let lists = ListArray::from_iter_primitive::<Int32Type, _, _>(rows.clone());
        let batch = through_decoded(
            Arc::new(lists.clone()),
            int8_dict(lists.data_type().clone()),
        )
        .expect("list dictionary");
        let dict = batch.column(0).as_dictionary::<Int8Type>();
        assert_eq!(dict.values().len(), 3);
        for (row, value) in rows.iter().enumerate() {
            assert_eq!(dict.is_null(row), value.is_none(), "row {row} null");
            if let Some(key) = (!dict.is_null(row)).then(|| dict.keys().value(row) as usize) {
                assert_eq!(
                    dict.values().as_list::<i32>().value(key).to_data(),
                    lists.value(row).to_data(),
                    "row {row} value"
                );
            }
        }

        // Structs: the same shape with a non-null Int32 child.
        let fields = Fields::from(vec![Field::new("a", DataType::Int32, true)]);
        let items: Vec<Option<i32>> = (0..200_usize)
            .map(|i| {
                if i % 10 == 9 {
                    None
                } else {
                    Some((i % 3) as i32)
                }
            })
            .collect();
        let structs = StructArray::try_new(
            fields.clone(),
            vec![Arc::new(Int32Array::from(items.clone())) as ArrayRef],
            Some(NullBuffer::from(
                items.iter().map(Option::is_some).collect::<Vec<_>>(),
            )),
        )
        .expect("struct array");
        let batch = through_decoded(Arc::new(structs), int8_dict(DataType::Struct(fields)))
            .expect("struct dictionary");
        assert_eq!(
            batch.column(0).as_dictionary::<Int8Type>().values().len(),
            3
        );

        // 130 distinct lists (no nulls): keys 0..=127 hold 128 values, so the 129th overflows.
        let distinct: Vec<Option<Vec<Option<i32>>>> =
            (0..130).map(|i| Some(vec![Some(i)])).collect();
        let distinct = ListArray::from_iter_primitive::<Int32Type, _, _>(distinct);
        let target = int8_dict(distinct.data_type().clone());
        assert!(matches!(
            through_decoded(Arc::new(distinct), target),
            Err(FormatError::Overflow { .. })
        ));
    }

    #[test]
    fn primitive_dictionary_dedupe_compares_bit_patterns() {
        // 300 rows with no nulls, so the keys are deduplicated, not positional.
        let rows = 300;
        let ty = |value: DataType| int8_dict(value);
        let convert = |flat: DecodedFlat, target: DataType| {
            let column = DecodedColumn::Flat(DecodedFlatColumn::try_new(flat, None).expect("flat"));
            convert_one(one_field("c", target, true), column, rows)
        };
        let dict_len =
            |batch: &RecordBatch| batch.column(0).as_dictionary::<Int8Type>().values().len();

        // Float64: 0.0 and -0.0 have different bits, the NaN bits are equal.
        let floats = [0.0_f64, -0.0, f64::NAN, 1.5];
        let batch = convert(
            DecodedFlat::Float64((0..rows).map(|i| floats[i % 4]).collect()),
            ty(DataType::Float64),
        )
        .expect("float dictionary");
        assert_eq!(dict_len(&batch), 4);

        // Interval: three distinct intervals.
        let intervals = [
            Interval {
                months: 1,
                days: 0,
                nanos: 0,
            },
            Interval {
                months: 0,
                days: 2,
                nanos: 0,
            },
            Interval {
                months: 0,
                days: 0,
                nanos: 5,
            },
        ];
        let batch = convert(
            DecodedFlat::Interval((0..rows).map(|i| intervals[i % 3]).collect()),
            ty(DataType::Interval(IntervalUnit::MonthDayNano)),
        )
        .expect("interval dictionary");
        assert_eq!(dict_len(&batch), 3);

        // Decimal128: two distinct values.
        let batch = convert(
            DecodedFlat::Decimal128 {
                values: (0..rows).map(|i| if i % 3 == 2 { 2 } else { 1 }).collect(),
                precision: 38,
                scale: 0,
            },
            ty(DataType::Decimal128(38, 0)),
        )
        .expect("decimal dictionary");
        assert_eq!(dict_len(&batch), 2);
    }

    #[test]
    fn decimal_null_slot_with_overflowing_value_is_tolerated() {
        // Null slots are not validated: `i128::MAX` does not fit precision 5 but is masked.
        let flat = DecodedFlatColumn::try_new(
            DecodedFlat::Decimal128 {
                values: vec![i128::MAX, 7],
                precision: 5,
                scale: 0,
            },
            Some(Bitmap::from_bools(&[false, true])),
        )
        .expect("decimal column");
        let batch = convert_one(
            one_field("d", DataType::Decimal128(5, 0), true),
            DecodedColumn::Flat(flat),
            2,
        )
        .expect("masked overflow");
        let values = batch
            .column(0)
            .as_any()
            .downcast_ref::<arrow_array::Decimal128Array>()
            .expect("decimal array");
        assert!(values.is_null(0));
        assert_eq!(values.value(1), 7);
    }

    #[test]
    fn run_end_and_dictionary_columns_convert_to_each_other() {
        // Rle -> Dictionary: the expanded rows are the run values.
        let runs = run_array::<Int32Type>(&[2, 3, 7]);
        let batch =
            through_decoded(Arc::new(runs), int8_dict(DataType::Utf8)).expect("rle to dict");
        let expected: Vec<Option<String>> = rle_rows()
            .into_iter()
            .map(|v| match v {
                Some(ScalarValue::Utf8(s)) => Some(s),
                _ => None,
            })
            .collect();
        assert_eq!(dict_strings(batch.column(0)), expected);

        // Dictionary -> Rle: one run per row, expanded back to the dictionary rows.
        let dict = dictionary_column::<Int8Type>(&[Some(0), None, Some(1), Some(0), Some(1)]);
        let batch = through_decoded(dict, ree_type(DataType::Int32, DataType::Utf8, true))
            .expect("dict to rle");
        assert_eq!(
            ree_strings(batch.column(0)),
            vec![
                Some("low".to_owned()),
                None,
                Some("high".to_owned()),
                Some("low".to_owned()),
                Some("high".to_owned()),
            ]
        );
    }

    #[test]
    fn const_null_and_empty_convert_to_run_end_encoded() {
        let target = one_field("c", ree_type(DataType::Int32, DataType::Utf8, true), true);
        let nulls = DecodedColumn::try_new_const(ScalarValue::Null(PhysicalType::Utf8), 3)
            .expect("null const");
        let batch = convert_one(target.clone(), nulls, 3).expect("null const to rle");
        assert_eq!(ree_strings(batch.column(0)), vec![None, None, None]);

        let empty = DecodedColumn::try_new_const(ScalarValue::Utf8("x".to_owned()), 0)
            .expect("empty const");
        let batch = convert_one(target, empty, 0).expect("empty const to rle");
        assert_eq!(batch.num_rows(), 0);
    }

    #[test]
    fn const_and_rle_run_ends_past_int16_are_rejected() {
        let target = one_field("c", ree_type(DataType::Int16, DataType::Int32, true), true);
        let constant = DecodedColumn::try_new_const(ScalarValue::Int32(1), 40_000).expect("const");
        assert!(matches!(
            convert_one(target.clone(), constant, 40_000),
            Err(FormatError::Overflow { .. })
        ));

        let values = Arc::new(
            DecodedFlatColumn::try_new(DecodedFlat::Int32(vec![1]), None).expect("values"),
        );
        let rle = DecodedColumn::Rle(DecodedRleColumn::try_new(values, vec![40_000]).expect("rle"));
        assert!(matches!(
            convert_one(target, rle, 40_000),
            Err(FormatError::Overflow { .. })
        ));
    }

    #[test]
    fn shared_columns_and_zero_column_selections_convert() {
        let schema = Arc::new(Schema::new(vec![Field::new("a", DataType::Int64, true)]));
        let format = Arc::new(arrow_schema_to_format(schema.as_ref()).expect("format"));
        let shared = Arc::new(int64_flat(&[1, 2, 3], None));
        let decoded = DecodedBatch::try_new_shared(format, vec![shared], 3, Selection::All)
            .expect("shared batch");
        let batch = decoded_batch_to_record_batch(decoded, &schema).expect("convert shared");
        let ints = batch
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("int64");
        assert_eq!(ints.values().to_vec(), vec![1, 2, 3]);

        // A zero-column batch keeps only the selected rows.
        let empty = Arc::new(Schema::empty());
        let no_format = Arc::new(arrow_schema_to_format(empty.as_ref()).expect("format"));
        let by_indices =
            DecodedBatch::try_new(no_format.clone(), vec![], 7, Selection::Indices(vec![1, 4]))
                .expect("indices");
        let batch = decoded_batch_to_record_batch(by_indices, &empty).expect("convert indices");
        assert_eq!(batch.num_rows(), 2);
        let by_mask = DecodedBatch::try_new(
            no_format,
            vec![],
            7,
            Selection::Mask(Bitmap::from_bools(&[
                false, true, false, true, false, false, false,
            ])),
        )
        .expect("mask");
        let batch = decoded_batch_to_record_batch(by_mask, &empty).expect("convert mask");
        assert_eq!(batch.num_rows(), 2);
    }

    #[test]
    fn non_nullable_children_with_nulls_are_rejected_cleanly() {
        // A list child, a fixed-size list child and a struct field, each with a null, converted
        // to a target that declares the child non-nullable.
        let list =
            ListArray::from_iter_primitive::<Int32Type, _, _>(vec![Some(vec![Some(1), None])]);
        let list_target = DataType::List(Arc::new(Field::new("item", DataType::Int32, false)));
        assert!(matches!(
            through_decoded(Arc::new(list), list_target),
            Err(FormatError::InvalidBatch {
                reason: "failed to construct Arrow list array"
            })
        ));

        let fsl = FixedSizeListArray::try_new(
            Arc::new(Field::new("item", DataType::Int32, true)),
            2,
            Arc::new(Int32Array::from(vec![Some(1), None])),
            None,
        )
        .expect("fixed-size list");
        let fsl_target =
            DataType::FixedSizeList(Arc::new(Field::new("item", DataType::Int32, false)), 2);
        assert!(matches!(
            through_decoded(Arc::new(fsl), fsl_target),
            Err(FormatError::InvalidBatch {
                reason: "failed to construct Arrow fixed-size list array"
            })
        ));

        let st = StructArray::try_new(
            Fields::from(vec![Field::new("a", DataType::Int32, true)]),
            vec![Arc::new(Int32Array::from(vec![Some(1), None])) as ArrayRef],
            None,
        )
        .expect("struct");
        let st_target =
            DataType::Struct(Fields::from(vec![Field::new("a", DataType::Int32, false)]));
        // `decoded_batch_to_record_batch` compares the target schema with the decoded one first,
        // and the non-nullable struct field differs from the source, so that check fires.
        let got = through_decoded(Arc::new(st), st_target);
        assert!(
            matches!(
                got,
                Err(FormatError::SchemaMismatch {
                    reason: "target Arrow schema does not match DecodedBatch schema"
                })
            ),
            "{got:?}"
        );
    }

    #[test]
    fn owned_buffers_move_into_arrow_without_copy() {
        // Int64 with a null, Float16, FixedSizeBinary(2) with a null, and Utf8 with a null.
        let ints = Int64Array::from(vec![Some(1), None, Some(3)]);
        let halves = PrimitiveArray::<Float16Type>::new(
            ScalarBuffer::new(Buffer::from_vec(vec![0x3C00u16, 0x4000, 0x4200]), 0, 3),
            None,
        );
        let fsb = FsbArray::try_new(
            2,
            Buffer::from_vec(vec![1u8, 2, 3, 4, 5, 6]),
            Some(NullBuffer::from(vec![true, false, true])),
        )
        .expect("fixed size binary");
        let texts = StringArray::from(vec![Some("ab"), None, Some("cde")]);
        let schema = Arc::new(Schema::new(vec![
            Field::new("i", DataType::Int64, true),
            Field::new("h", DataType::Float16, false),
            Field::new("f", DataType::FixedSizeBinary(2), true),
            Field::new("s", DataType::Utf8, true),
        ]));
        let columns: Vec<ArrayRef> = vec![
            Arc::new(ints),
            Arc::new(halves),
            Arc::new(fsb),
            Arc::new(texts),
        ];
        let batch = RecordBatch::try_new(schema.clone(), columns).expect("batch");
        let format = Arc::new(arrow_schema_to_format(schema.as_ref()).expect("format"));
        let decoded = record_batch_to_decoded_batch(&batch, &format).expect("decode");

        let flat = |idx: usize| match decoded.column(idx).expect("column") {
            DecodedColumn::Flat(f) => f,
            other => panic!("expected a flat column, got {other:?}"),
        };
        let int_values = match flat(0).data() {
            DecodedFlat::Int64(v) => v.as_ptr() as usize,
            other => panic!("{other:?}"),
        };
        // Bitmap words are reused only on little-endian targets; big-endian copies them.
        let int_nulls = flat(0).nulls().expect("int nulls").words().as_ptr() as usize;
        let half_values = match flat(1).data() {
            DecodedFlat::Float16(v) => v.as_ptr() as usize,
            other => panic!("{other:?}"),
        };
        let fsb_bytes = match flat(2).data() {
            DecodedFlat::FixedSizeBinary(f) => f.bytes().as_ptr() as usize,
            other => panic!("{other:?}"),
        };
        let (text_offsets, text_bytes) = match flat(3).data() {
            DecodedFlat::Utf8Raw(raw) => (
                raw.offsets().as_ptr() as usize,
                raw.bytes().as_ptr() as usize,
            ),
            other => panic!("{other:?}"),
        };

        let back = decoded_batch_to_record_batch(decoded, &schema).expect("encode");
        let int_out = back
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("int");
        assert_eq!(int_out.values().as_ptr() as usize, int_values);
        if cfg!(target_endian = "little") {
            assert_eq!(
                int_out.nulls().expect("nulls").inner().values().as_ptr() as usize,
                int_nulls
            );
        }
        let half_out = back
            .column(1)
            .as_any()
            .downcast_ref::<Float16Array>()
            .expect("f16");
        assert_eq!(half_out.values().as_ptr() as usize, half_values);
        let fsb_out = back
            .column(2)
            .as_any()
            .downcast_ref::<FsbArray>()
            .expect("fsb");
        assert_eq!(fsb_out.value_data().as_ptr() as usize, fsb_bytes);
        let text_out = back
            .column(3)
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("text");
        assert_eq!(text_out.values().as_ptr() as usize, text_bytes);
        assert_eq!(text_out.offsets().as_ptr() as usize, text_offsets);
        assert_eq!(back, batch);
    }

    #[test]
    fn selection_mask_and_indices_compact_to_exact_rows() {
        let schema = Arc::new(Schema::new(vec![
            Field::new("a", DataType::Int64, true),
            Field::new("s", DataType::Utf8, true),
        ]));
        let format = Arc::new(arrow_schema_to_format(schema.as_ref()).expect("format"));
        let ints = int64_flat(
            &[10, 20, 30, 40, 50],
            Some(&[true, false, true, true, true]),
        );
        let texts = utf8_flat(&["a", "b", "c", "d", "e"]);

        let mask = Selection::Mask(Bitmap::from_bools(&[true, false, true, false, true]));
        let batch =
            DecodedBatch::try_new(format.clone(), vec![ints.clone(), texts.clone()], 5, mask)
                .expect("masked batch");
        let out = decoded_batch_to_record_batch(batch, &schema).expect("mask");
        let expected = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(Int64Array::from(vec![Some(10), Some(30), Some(50)])),
                Arc::new(StringArray::from(vec!["a", "c", "e"])),
            ],
        )
        .expect("expected");
        assert_eq!(out, expected);

        let indices = Selection::Indices(vec![4, 1]);
        let batch = DecodedBatch::try_new(format, vec![ints, texts], 5, indices).expect("indexed");
        let out = decoded_batch_to_record_batch(batch, &schema).expect("indices");
        let expected = RecordBatch::try_new(
            schema,
            vec![
                Arc::new(Int64Array::from(vec![Some(50), None])),
                Arc::new(StringArray::from(vec!["e", "b"])),
            ],
        )
        .expect("expected");
        assert_eq!(out, expected);
    }

    #[test]
    fn const_columns_keep_one_entry_or_one_run() {
        // Const to Dictionary(Int8, Utf8): one value, all keys zero.
        let dict = dict_type(DataType::Int8, DataType::Utf8);
        let out = convert_one(
            one_field("d", dict.clone(), true),
            DecodedColumn::Const {
                value: ScalarValue::Utf8("x".to_owned()),
                len: 3,
            },
            3,
        )
        .expect("const dict");
        let expected = DictionaryArray::<Int8Type>::try_new(
            Int8Array::from(vec![0i8, 0, 0]),
            Arc::new(StringArray::from(vec!["x"])),
        )
        .expect("expected dict");
        assert_eq!(out.column(0).as_ref(), &expected as &dyn Array);

        // Const null to Dictionary(Int8, Utf8): every row is null, no entry.
        let out = convert_one(
            one_field("d", dict, true),
            DecodedColumn::Const {
                value: ScalarValue::Null(PhysicalType::Utf8),
                len: 3,
            },
            3,
        )
        .expect("null const dict");
        let dict_out = out
            .column(0)
            .as_any()
            .downcast_ref::<DictionaryArray<Int8Type>>()
            .expect("dictionary");
        assert_eq!(dict_out.null_count(), 3);
        assert_eq!(dict_out.values().len(), 0);

        // Zero-length Const is an empty dictionary.
        let out = convert_one(
            one_field("d", dict_type(DataType::Int8, DataType::Utf8), true),
            DecodedColumn::Const {
                value: ScalarValue::Utf8("x".to_owned()),
                len: 0,
            },
            0,
        )
        .expect("empty const");
        assert_eq!(out.num_rows(), 0);

        // Const to RunEndEncoded(Int32, Utf8): one run covering the whole column.
        let ree = ree_type(DataType::Int32, DataType::Utf8, true);
        let out = convert_one(
            one_field("r", ree, true),
            DecodedColumn::Const {
                value: ScalarValue::Utf8("x".to_owned()),
                len: 2,
            },
            2,
        )
        .expect("const ree");
        let expected = RunArray::<Int32Type>::try_new(
            &Int32Array::from(vec![2]),
            &StringArray::from(vec!["x"]),
        )
        .expect("expected run array");
        assert_eq!(out.column(0).as_ref(), &expected as &dyn Array);
    }

    #[test]
    fn dictionary_remaps_and_dedupes_without_key_overflow() {
        let dict = dict_type(DataType::Int8, DataType::Utf8);

        // A flat column with nulls whose 3 non-null rows fit Int8 keys: each non-null row keeps
        // its own key (no dedupe), and the null row gets a null key and no entry.
        let out = convert_one(
            one_field("d", dict.clone(), true),
            utf8_flat_nulls(&[Some("a"), Some("b"), None, Some("a")]),
            4,
        )
        .expect("flat with nulls");
        let expected = DictionaryArray::<Int8Type>::try_new(
            Int8Array::from(vec![Some(0), Some(1), None, Some(2)]),
            Arc::new(StringArray::from(vec!["a", "b", "a"])),
        )
        .expect("expected");
        assert_eq!(out.column(0).as_ref(), &expected as &dyn Array);

        // Flat DecodedFlat::Null(200): 200 null keys, no dictionary entry.
        let nulls_flat = DecodedColumn::Flat(
            DecodedFlatColumn::try_new(DecodedFlat::Null(200), None).expect("null flat"),
        );
        let out = convert_one(
            one_field("d", dict_type(DataType::Int8, DataType::Null), true),
            nulls_flat,
            200,
        )
        .expect("null flat dict");
        let dict_out = out
            .column(0)
            .as_any()
            .downcast_ref::<DictionaryArray<Int8Type>>()
            .expect("dictionary");
        assert_eq!(dict_out.len(), 200);
        assert_eq!(dict_out.null_count(), 200);
        assert_eq!(dict_out.values().len(), 0);

        // 200 rows over 4 distinct values: keys are the first-seen order of the values.
        let values: Vec<&str> = (0..200).map(|i| ["a", "b", "c", "d"][i % 4]).collect();
        let out = convert_one(one_field("d", dict.clone(), true), utf8_flat(&values), 200)
            .expect("deduplicated");
        let keys: Vec<i8> = (0..200).map(|i| (i % 4) as i8).collect();
        let expected = DictionaryArray::<Int8Type>::try_new(
            Int8Array::from(keys),
            Arc::new(StringArray::from(vec!["a", "b", "c", "d"])),
        )
        .expect("expected");
        assert_eq!(out.column(0).as_ref(), &expected as &dyn Array);

        // Dict with 200 values, codes 130..140: the active codes are remapped onto 0..10.
        let entries: Vec<Option<String>> = (0..200).map(|i| Some(format!("v{i}"))).collect();
        let entries_ref: Vec<Option<&str>> = entries.iter().map(|e| e.as_deref()).collect();
        let codes: Vec<u32> = (130..140).collect();
        let dict_col = DecodedColumn::Dict(
            DecodedDictColumn::try_new(utf8_dict(&entries_ref), codes, None).expect("dict"),
        );
        let out = convert_one(one_field("d", dict.clone(), false), dict_col, 10).expect("remap");
        let remapped: Vec<i8> = (0..10).collect();
        let names: Vec<String> = (130..140).map(|i| format!("v{i}")).collect();
        let expected = DictionaryArray::<Int8Type>::try_new(
            Int8Array::from(remapped),
            Arc::new(StringArray::from(names)),
        )
        .expect("expected");
        assert_eq!(out.column(0).as_ref(), &expected as &dyn Array);

        // Dict with dummy codes in null rows: the null rows are skipped, not looked up.
        let dict_col = DecodedColumn::Dict(
            DecodedDictColumn::try_new(
                utf8_dict(&[Some("a"), Some("b")]),
                vec![0, u32::MAX, 1],
                Some(Bitmap::from_bools(&[true, false, true])),
            )
            .expect("dict"),
        );
        let out = convert_one(one_field("d", dict, true), dict_col, 3).expect("dummy codes");
        let expected = DictionaryArray::<Int8Type>::try_new(
            Int8Array::from(vec![Some(0), None, Some(1)]),
            Arc::new(StringArray::from(vec!["a", "b"])),
        )
        .expect("expected");
        assert_eq!(out.column(0).as_ref(), &expected as &dyn Array);

        // Dict backed by all-null values: every row is null, no key overflow.
        let null_values = Arc::new(
            DecodedFlatColumn::try_new(DecodedFlat::Null(200), None).expect("null values"),
        );
        let codes: Vec<u32> = (0..200).collect();
        let dict_col = DecodedColumn::Dict(
            DecodedDictColumn::try_new(null_values, codes, None).expect("dict"),
        );
        let out = convert_one(
            one_field("d", dict_type(DataType::Int8, DataType::Null), true),
            dict_col,
            200,
        )
        .expect("null dict");
        let dict_out = out
            .column(0)
            .as_any()
            .downcast_ref::<DictionaryArray<Int8Type>>()
            .expect("dictionary");
        assert_eq!(dict_out.null_count(), 200);
        assert_eq!(dict_out.values().len(), 0);
    }

    #[test]
    fn nullable_list_dictionary_keeps_every_active_row_positionally() {
        // 130 rows with one null: 129 non-null rows fit Int32 keys, so no value is compared.
        let rows = 130_usize;
        let null_row = 57_usize;
        let items: Vec<String> = (0..rows)
            .filter(|&row| row != null_row)
            .map(|row| format!("r{row}"))
            .collect();
        let item_refs: Vec<&str> = items.iter().map(String::as_str).collect();
        let mut offsets = vec![0_u32];
        let mut validity = Vec::with_capacity(rows);
        let mut end = 0_u32;
        for row in 0..rows {
            let valid = row != null_row;
            if valid {
                end += 1;
            }
            offsets.push(end);
            validity.push(valid);
        }
        let list = DecodedColumn::Flat(
            DecodedFlatColumn::try_new(
                DecodedFlat::List {
                    item_type: PhysicalType::Utf8,
                    offsets,
                    values: Box::new(utf8_flat(&item_refs)),
                },
                Some(Bitmap::from_bools(&validity)),
            )
            .expect("list column"),
        );
        let list_utf8 = DataType::List(Arc::new(Field::new("item", DataType::Utf8, true)));
        let out = convert_one(
            one_field("l", dict_type(DataType::Int32, list_utf8), true),
            list,
            rows,
        )
        .expect("nullable list dictionary");
        let dict_out = out
            .column(0)
            .as_any()
            .downcast_ref::<DictionaryArray<Int32Type>>()
            .expect("dictionary");
        assert_eq!(dict_out.len(), rows);
        assert_eq!(dict_out.null_count(), 1);
        assert!(dict_out.is_null(null_row));
        let keys = dict_out.keys();
        // The k-th non-null row (in row order) has key k.
        let row_of_key = |key: usize| if key < null_row { key } else { key + 1 };
        for row in (0..rows).filter(|&row| row != null_row) {
            let key = if row < null_row { row } else { row - 1 };
            assert_eq!(keys.value(row), key as i32, "key of row {row}");
        }
        let values = dict_out
            .values()
            .as_any()
            .downcast_ref::<ListArray>()
            .expect("list values");
        assert_eq!(values.len(), rows - 1);
        assert_eq!(values.null_count(), 0);
        for key in 0..values.len() {
            let inner = values.value(key);
            let strings = inner
                .as_any()
                .downcast_ref::<StringArray>()
                .expect("strings");
            assert_eq!(strings.len(), 1);
            assert_eq!(strings.value(0), format!("r{}", row_of_key(key)));
        }
    }

    #[test]
    fn dictionary_in_list_respects_item_nullability() {
        let item_dict = dict_type(DataType::Int8, DataType::Utf8);
        let list_type = |nullable: bool| {
            DataType::List(Arc::new(Field::new("item", item_dict.clone(), nullable)))
        };
        let list_column = |values: DecodedColumn, rows: usize| {
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::List {
                        item_type: PhysicalType::Utf8,
                        offsets: vec![0, rows as u32],
                        values: Box::new(values),
                    },
                    None,
                )
                .expect("list column"),
            )
        };

        // Unreferenced null entry, codes [0, 0], non-nullable item: must convert.
        let values = DecodedColumn::Dict(
            DecodedDictColumn::try_new(utf8_dict(&[Some("a"), None]), vec![0, 0], None)
                .expect("dict"),
        );
        let out = convert_one(
            one_field("l", list_type(false), true),
            list_column(values, 2),
            1,
        )
        .expect("non-nullable item");
        let list = out
            .column(0)
            .as_any()
            .downcast_ref::<ListArray>()
            .expect("list");
        let items = list
            .values()
            .as_any()
            .downcast_ref::<DictionaryArray<Int8Type>>()
            .expect("items");
        assert_eq!(items.null_count(), 0);

        // Referenced null entry with nulls None: item 1 is null, one null in total.
        let values = DecodedColumn::Dict(
            DecodedDictColumn::try_new(utf8_dict(&[Some("a"), None]), vec![0, 1], None)
                .expect("dict"),
        );
        let out = convert_one(
            one_field("l", list_type(true), true),
            list_column(values, 2),
            1,
        )
        .expect("nullable item");
        let list = out
            .column(0)
            .as_any()
            .downcast_ref::<ListArray>()
            .expect("list");
        let items = list
            .values()
            .as_any()
            .downcast_ref::<DictionaryArray<Int8Type>>()
            .expect("items");
        assert!(items.is_null(1));
        assert_eq!(items.null_count(), 1);

        // More than 128 items over 4 values, and codes 130..140 in a non-nullable item:
        // neither produces key nulls, so the non-nullable item field converts.
        let values: Vec<&str> = (0..200).map(|i| ["a", "b", "c", "d"][i % 4]).collect();
        let out = convert_one(
            one_field("l", list_type(false), true),
            list_column(utf8_flat(&values), 200),
            1,
        )
        .expect("many items");
        assert_eq!(out.num_rows(), 1);
        let list = out
            .column(0)
            .as_any()
            .downcast_ref::<ListArray>()
            .expect("list");
        let items = list
            .values()
            .as_any()
            .downcast_ref::<DictionaryArray<Int8Type>>()
            .expect("items");
        assert_eq!(items.null_count(), 0);
        let keys: Vec<i8> = items.keys().iter().map(|k| k.expect("key")).collect();
        assert_eq!(keys, (0..200).map(|i| (i % 4) as i8).collect::<Vec<i8>>());
        let strings = items
            .values()
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("values");
        let got: Vec<Option<&str>> = strings.iter().collect();
        assert_eq!(got, vec![Some("a"), Some("b"), Some("c"), Some("d")]);
        let entries: Vec<Option<String>> = (0..200).map(|i| Some(format!("v{i}"))).collect();
        let entries_ref: Vec<Option<&str>> = entries.iter().map(|e| e.as_deref()).collect();
        let codes: Vec<u32> = (130..140).collect();
        let values = DecodedColumn::Dict(
            DecodedDictColumn::try_new(utf8_dict(&entries_ref), codes, None).expect("dict"),
        );
        let out = convert_one(
            one_field("l", list_type(false), true),
            list_column(values, 10),
            1,
        )
        .expect("remapped items");
        assert_eq!(out.num_rows(), 1);
        let list = out
            .column(0)
            .as_any()
            .downcast_ref::<ListArray>()
            .expect("list");
        let items = list
            .values()
            .as_any()
            .downcast_ref::<DictionaryArray<Int8Type>>()
            .expect("items");
        assert_eq!(items.null_count(), 0);
        let keys: Vec<i8> = items.keys().iter().map(|k| k.expect("key")).collect();
        assert_eq!(keys, (0..10).collect::<Vec<i8>>());
        let strings = items
            .values()
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("values");
        let names: Vec<String> = (130..140).map(|i| format!("v{i}")).collect();
        let got: Vec<Option<&str>> = strings.iter().collect();
        assert_eq!(
            got,
            names.iter().map(|n| Some(n.as_str())).collect::<Vec<_>>()
        );
    }

    #[test]
    fn duplicate_projection_round_trips() {
        let schema = Arc::new(Schema::new(vec![Field::new("a", DataType::Int64, true)]));
        let projected =
            project_arrow_schema(&schema, Some(&[0, 0]), &HashMap::new()).expect("projection");
        assert_eq!(projected.fields().len(), 2);
        let format = Arc::new(
            FormatSchema::try_new(vec![
                FormatField::new("a", PhysicalType::Int64, true),
                FormatField::new("a", PhysicalType::Int64, true),
            ])
            .expect("format"),
        );
        let column = int64_flat(&[1, 2, 3], Some(&[true, true, false]));
        let batch = DecodedBatch::try_new(format, vec![column.clone(), column], 3, Selection::All)
            .expect("batch");
        let out = decoded_batch_to_record_batch(batch, &projected).expect("duplicate columns");
        assert_eq!(out.num_columns(), 2);
        assert_eq!(out.column(0), out.column(1));
        assert!(matches!(
            arrow_schema_to_format(&projected),
            Err(FormatError::InvalidBatch { .. })
        ));
    }

    fn map_utf8_type() -> DataType {
        DataType::Map(
            Arc::new(Field::new(
                "entries",
                DataType::Struct(Fields::from(vec![
                    Field::new("keys", DataType::Utf8, false),
                    Field::new("values", DataType::Utf8, true),
                ])),
                false,
            )),
            false,
        )
    }

    /// One map row holding one entry, with the given raw key and value bytes.
    fn map_utf8_column(keys: Vec<u8>, values: Vec<u8>) -> DecodedColumn {
        let buffer = MapUtf8Buffer::try_new(
            vec![0, 1],
            RawUtf8Buffer::try_new(vec![0, keys.len() as u32], keys).expect("keys"),
            RawUtf8Buffer::try_new(vec![0, values.len() as u32], values).expect("values"),
            None,
        )
        .expect("map buffer");
        DecodedColumn::Flat(
            DecodedFlatColumn::try_new(DecodedFlat::MapUtf8(Box::new(buffer)), None).expect("flat"),
        )
    }

    #[test]
    fn invalid_utf8_in_dictionary_run_end_and_map_values_is_rejected() {
        let invalid = || {
            DecodedFlatColumn::try_new(
                DecodedFlat::Utf8Raw(RawUtf8Buffer::try_new(vec![0, 1], vec![0xFF]).expect("raw")),
                None,
            )
            .expect("flat")
        };
        let dict_target = dict_type(DataType::Int32, DataType::Utf8);
        let dict = DecodedColumn::Dict(
            DecodedDictColumn::try_new(Arc::new(invalid()), vec![0], None).expect("dict"),
        );
        let err = convert_one(one_field("d", dict_target, true), dict, 1)
            .expect_err("invalid dictionary values");
        assert!(matches!(err, FormatError::InvalidUtf8), "{err:?}");

        let ree_target = ree_type(DataType::Int32, DataType::Utf8, true);
        let flat = DecodedColumn::Flat(invalid());
        let err = convert_one(one_field("r", ree_target.clone(), true), flat, 1)
            .expect_err("invalid run-end values");
        assert!(matches!(err, FormatError::InvalidUtf8), "{err:?}");
        let rle = DecodedColumn::Rle(
            DecodedRleColumn::try_new(Arc::new(invalid()), vec![1]).expect("rle"),
        );
        let err =
            convert_one(one_field("r", ree_target, true), rle, 1).expect_err("invalid rle values");
        assert!(matches!(err, FormatError::InvalidUtf8), "{err:?}");

        // Map keys, then map values.
        for (keys, values) in [(vec![0xFF], b"v".to_vec()), (b"k".to_vec(), vec![0xFF])] {
            let column = map_utf8_column(keys, values);
            let err = convert_one(one_field("m", map_utf8_type(), true), column, 1)
                .expect_err("invalid map utf8");
            assert!(matches!(err, FormatError::InvalidUtf8), "{err:?}");
        }
    }

    #[test]
    fn selection_over_const_dict_and_rle_columns_keeps_exact_rows() {
        let schema = Arc::new(Schema::new(vec![
            Field::new("c", DataType::Int64, false),
            Field::new("d", dict_type(DataType::Int32, DataType::Utf8), false),
            Field::new("r", DataType::Utf8, false),
        ]));
        let format = Arc::new(arrow_schema_to_format(schema.as_ref()).expect("format"));
        let make_columns = || {
            let constant = DecodedColumn::try_new_const(ScalarValue::Int64(7), 6).expect("const");
            let dict = DecodedColumn::Dict(
                DecodedDictColumn::try_new(
                    utf8_dict(&[Some("x"), Some("y")]),
                    vec![0, 1, 0, 1, 0, 1],
                    None,
                )
                .expect("dict"),
            );
            let rle = DecodedColumn::Rle(
                DecodedRleColumn::try_new(utf8_dict(&[Some("p"), Some("q")]), vec![2, 6])
                    .expect("rle"),
            );
            vec![constant, dict, rle]
        };
        // Expected rows of the dictionary column are read through its values.
        let check = |out: &RecordBatch,
                     expected_ints: Vec<i64>,
                     expected_dict: Vec<&str>,
                     expected_rle: Vec<&str>| {
            assert_eq!(
                out.column(0).as_ref(),
                &Int64Array::from(expected_ints) as &dyn Array
            );
            let dict = out
                .column(1)
                .as_any()
                .downcast_ref::<DictionaryArray<Int32Type>>()
                .expect("dictionary");
            let values = dict
                .values()
                .as_any()
                .downcast_ref::<StringArray>()
                .expect("values");
            let got: Vec<&str> = dict
                .keys()
                .iter()
                .map(|k| values.value(k.expect("key") as usize))
                .collect();
            assert_eq!(got, expected_dict);
            assert_eq!(
                out.column(2).as_ref(),
                &StringArray::from(expected_rle) as &dyn Array
            );
        };

        // Mask: rows 0, 2 and 5.
        let mask = Selection::Mask(Bitmap::from_bools(&[true, false, true, false, false, true]));
        let batch = DecodedBatch::try_new(format.clone(), make_columns(), 6, mask).expect("mask");
        let out = decoded_batch_to_record_batch(batch, &schema).expect("mask rows");
        check(
            &out,
            vec![7, 7, 7],
            vec!["x", "x", "y"],
            vec!["p", "q", "q"],
        );

        // Indices: rows 5 then 0.
        let batch =
            DecodedBatch::try_new(format, make_columns(), 6, Selection::Indices(vec![5, 0]))
                .expect("indices");
        let out = decoded_batch_to_record_batch(batch, &schema).expect("index rows");
        check(&out, vec![7, 7], vec!["y", "x"], vec!["q", "p"]);
    }

    #[test]
    fn zero_row_dictionary_run_end_and_map_columns_convert() {
        let empty_utf8 = || DecodedColumn::Flat(DecodedFlatColumn::empty(&PhysicalType::Utf8));

        let dict = DecodedColumn::Dict(
            DecodedDictColumn::try_new(utf8_dict(&[]), vec![], None).expect("dict"),
        );
        let out = convert_one(
            one_field("d", dict_type(DataType::Int32, DataType::Utf8), true),
            dict,
            0,
        )
        .expect("zero-row dictionary");
        assert_eq!(out.num_rows(), 0);

        let out = convert_one(
            one_field("d", dict_type(DataType::Int8, DataType::Utf8), true),
            empty_utf8(),
            0,
        )
        .expect("zero-row flat dictionary");
        assert_eq!(out.num_rows(), 0);

        let out = convert_one(
            one_field("r", ree_type(DataType::Int32, DataType::Utf8, true), true),
            empty_utf8(),
            0,
        )
        .expect("zero-row run-end");
        assert_eq!(out.num_rows(), 0);

        let map = DecodedColumn::Flat(DecodedFlatColumn::empty(&PhysicalType::map_utf8()));
        let out = convert_one(one_field("m", map_utf8_type(), true), map, 0).expect("zero-row map");
        assert_eq!(out.num_rows(), 0);
    }

    #[test]
    fn flat_run_end_with_more_rows_than_int16_overflows() {
        // One run per row: 32,768 rows need run end 32,768, which does not fit Int16.
        let rows = 32_768;
        let values = vec!["x"; rows];
        let err = convert_one(
            one_field("r", ree_type(DataType::Int16, DataType::Utf8, true), true),
            utf8_flat(&values),
            rows,
        )
        .expect_err("run ends exceed Int16");
        assert!(matches!(err, FormatError::Overflow { .. }), "{err:?}");
    }

    #[test]
    fn run_end_encoded_targets_keep_runs() {
        // Rle with two runs, run ends [2, 5].
        let rle = DecodedColumn::Rle(
            DecodedRleColumn::try_new(
                match utf8_flat_nulls(&[Some("p"), None]) {
                    DecodedColumn::Flat(f) => Arc::new(f),
                    other => panic!("{other:?}"),
                },
                vec![2, 5],
            )
            .expect("rle"),
        );
        let target = ree_type(DataType::Int32, DataType::Utf8, true);
        let out = convert_one(one_field("r", target, true), rle, 5).expect("rle to ree");
        let expected = RunArray::<Int32Type>::try_new(
            &Int32Array::from(vec![2, 5]),
            &StringArray::from(vec![Some("p"), None]),
        )
        .expect("expected");
        assert_eq!(out.column(0).as_ref(), &expected as &dyn Array);

        // A flat column gets one run per row.
        let out = convert_one(
            one_field("r", ree_type(DataType::Int16, DataType::Utf8, true), true),
            utf8_flat(&["a", "b", "c"]),
            3,
        )
        .expect("flat to ree");
        let expected = RunArray::<Int16Type>::try_new(
            &Int16Array::from(vec![1, 2, 3]),
            &StringArray::from(vec!["a", "b", "c"]),
        )
        .expect("expected");
        assert_eq!(out.column(0).as_ref(), &expected as &dyn Array);
    }

    #[test]
    fn zero_row_and_zero_column_batches_convert() {
        let out = convert_one(
            one_field("a", DataType::Int64, true),
            int64_flat(&[], None),
            0,
        )
        .expect("zero rows");
        assert_eq!(out.num_rows(), 0);

        let schema = Arc::new(Schema::empty());
        let format = Arc::new(FormatSchema::try_new(vec![]).expect("empty format"));
        let batch = DecodedBatch::try_new(format, vec![], 5, Selection::All).expect("no columns");
        let out = decoded_batch_to_record_batch(batch, &schema).expect("zero columns");
        assert_eq!(out.num_rows(), 5);
        assert_eq!(out.num_columns(), 0);
    }

    #[test]
    fn selection_const_dict_rle_and_error_paths() {
        // Invalid UTF-8 bytes, for each Utf8 target.
        for target in [DataType::Utf8, DataType::LargeUtf8, DataType::Utf8View] {
            let raw = RawUtf8Buffer::try_new(vec![0, 1], vec![0xFF]).expect("raw");
            let column = DecodedColumn::Flat(
                DecodedFlatColumn::try_new(DecodedFlat::Utf8Raw(raw), None).expect("flat"),
            );
            let err = convert_one(one_field("s", target.clone(), true), column, 1)
                .expect_err("invalid utf8");
            assert!(
                matches!(err, FormatError::InvalidUtf8),
                "{target:?}: {err:?}"
            );
        }

        // A non-character-boundary offset inside "é" (two bytes), for each Utf8 target.
        for target in [DataType::Utf8, DataType::LargeUtf8, DataType::Utf8View] {
            let raw = RawUtf8Buffer::try_new(vec![0, 1, 2], "é".as_bytes().to_vec()).expect("raw");
            let column = DecodedColumn::Flat(
                DecodedFlatColumn::try_new(DecodedFlat::Utf8Raw(raw), None).expect("flat"),
            );
            let err = convert_one(one_field("s", target.clone(), true), column, 2)
                .expect_err("split character");
            assert!(
                matches!(err, FormatError::InvalidUtf8),
                "{target:?}: {err:?}"
            );
        }

        // The split offset 2 (inside "é") is shared only by null rows 1 and 2, and every target
        // must still reject it: "a" "é" "b" with offsets [0, 1, 2, 3, 4].
        for target in [DataType::Utf8, DataType::LargeUtf8, DataType::Utf8View] {
            let raw = RawUtf8Buffer::try_new(vec![0, 1, 2, 3, 4], "aéb".as_bytes().to_vec())
                .expect("raw");
            let column = DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8Raw(raw),
                    Some(Bitmap::from_bools(&[true, false, false, true])),
                )
                .expect("flat"),
            );
            let err = convert_one(one_field("s", target.clone(), true), column, 4)
                .expect_err("split character on a null row");
            assert!(
                matches!(err, FormatError::InvalidUtf8),
                "{target:?}: {err:?}"
            );
        }

        // Decimal128 values that do not fit Decimal32 or Decimal64.
        let wide = DecodedColumn::Flat(
            DecodedFlatColumn::try_new(
                DecodedFlat::Decimal128 {
                    values: vec![1i128 << 40],
                    precision: 9,
                    scale: 0,
                },
                None,
            )
            .expect("decimal"),
        );
        let err = convert_one(one_field("d", DataType::Decimal32(9, 0), true), wide, 1)
            .expect_err("decimal32 overflow");
        assert!(matches!(err, FormatError::Overflow { .. }), "{err:?}");
        let huge = DecodedColumn::Flat(
            DecodedFlatColumn::try_new(
                DecodedFlat::Decimal128 {
                    values: vec![i128::MAX],
                    precision: 18,
                    scale: 0,
                },
                None,
            )
            .expect("decimal"),
        );
        let err = convert_one(one_field("d", DataType::Decimal64(18, 0), true), huge, 1)
            .expect_err("decimal64 overflow");
        assert!(matches!(err, FormatError::Overflow { .. }), "{err:?}");

        // Intervals with fields that YearMonth or DayTime cannot hold.
        let days = DecodedColumn::Flat(
            DecodedFlatColumn::try_new(
                DecodedFlat::Interval(vec![Interval {
                    months: 0,
                    days: 1,
                    nanos: 0,
                }]),
                None,
            )
            .expect("interval"),
        );
        let err = convert_one(
            one_field("i", DataType::Interval(IntervalUnit::YearMonth), true),
            days,
            1,
        )
        .expect_err("year-month with days");
        assert!(matches!(err, FormatError::Overflow { .. }), "{err:?}");
        let sub_ms = DecodedColumn::Flat(
            DecodedFlatColumn::try_new(
                DecodedFlat::Interval(vec![Interval {
                    months: 0,
                    days: 0,
                    nanos: 1,
                }]),
                None,
            )
            .expect("interval"),
        );
        let err = convert_one(
            one_field("i", DataType::Interval(IntervalUnit::DayTime), true),
            sub_ms,
            1,
        )
        .expect_err("day-time with nanos");
        assert!(matches!(err, FormatError::Overflow { .. }), "{err:?}");

        // More than 128 distinct values for Int8 keys.
        let names: Vec<String> = (0..129).map(|i| format!("n{i}")).collect();
        let refs: Vec<&str> = names.iter().map(String::as_str).collect();
        let err = convert_one(
            one_field("d", dict_type(DataType::Int8, DataType::Utf8), true),
            utf8_flat(&refs),
            129,
        )
        .expect_err("129 distinct values");
        assert!(matches!(err, FormatError::Overflow { .. }), "{err:?}");
        let codes: Vec<u32> = (0..129).collect();
        let column = DecodedColumn::Dict(
            DecodedDictColumn::try_new(
                utf8_dict(&refs.iter().map(|r| Some(*r)).collect::<Vec<_>>()),
                codes,
                None,
            )
            .expect("dict"),
        );
        let err = convert_one(
            one_field("d", dict_type(DataType::Int8, DataType::Utf8), true),
            column,
            129,
        )
        .expect_err("129 referenced values");
        assert!(matches!(err, FormatError::Overflow { .. }), "{err:?}");

        // A null run in a non-nullable RunEndEncoded values field.
        let null_run = DecodedColumn::Rle(
            DecodedRleColumn::try_new(
                match utf8_flat_nulls(&[Some("p"), None]) {
                    DecodedColumn::Flat(f) => Arc::new(f),
                    other => panic!("{other:?}"),
                },
                vec![1, 2],
            )
            .expect("rle"),
        );
        let err = convert_one(
            one_field("r", ree_type(DataType::Int32, DataType::Utf8, false), true),
            null_run,
            2,
        )
        .expect_err("null run");
        assert!(matches!(err, FormatError::InvalidBatch { .. }), "{err:?}");
        let null_type_run = DecodedColumn::Rle(
            DecodedRleColumn::try_new(
                Arc::new(DecodedFlatColumn::try_new(DecodedFlat::Null(2), None).expect("null")),
                vec![1, 2],
            )
            .expect("rle"),
        );
        let err = convert_one(
            one_field("r", ree_type(DataType::Int32, DataType::Null, false), true),
            null_type_run,
            2,
        )
        .expect_err("null-typed run");
        assert!(matches!(err, FormatError::InvalidBatch { .. }), "{err:?}");

        // A target schema that does not match the batch.
        let format = Arc::new(
            FormatSchema::try_new(vec![FormatField::new("a", PhysicalType::Int64, true)])
                .expect("format"),
        );
        let batch = DecodedBatch::try_new(format, vec![int64_flat(&[1], None)], 1, Selection::All)
            .expect("batch");
        let err =
            decoded_batch_to_record_batch(batch, &Arc::new(one_field("a", DataType::Int32, true)))
                .expect_err("schema mismatch");
        assert!(matches!(err, FormatError::SchemaMismatch { .. }), "{err:?}");
    }

    #[test]
    fn dict_rle_and_const_convert_to_flat_targets() {
        // Dict to Utf8: the values are gathered per row.
        let dict = DecodedColumn::Dict(
            DecodedDictColumn::try_new(utf8_dict(&[Some("a"), Some("b")]), vec![1, 0, 1], None)
                .expect("dict"),
        );
        let out = convert_one(one_field("s", DataType::Utf8, true), dict, 3).expect("dict to utf8");
        let expected = StringArray::from(vec!["b", "a", "b"]);
        assert_eq!(out.column(0).as_ref(), &expected as &dyn Array);

        // Rle to Int64: each run is expanded.
        let rle = DecodedColumn::Rle(
            DecodedRleColumn::try_new(
                Arc::new(
                    DecodedFlatColumn::try_new(DecodedFlat::Int64(vec![7, 8]), None)
                        .expect("values"),
                ),
                vec![2, 3],
            )
            .expect("rle"),
        );
        let out = convert_one(one_field("n", DataType::Int64, true), rle, 3).expect("rle to int64");
        let expected = Int64Array::from(vec![7, 7, 8]);
        assert_eq!(out.column(0).as_ref(), &expected as &dyn Array);

        // Const to Utf8: the value repeats for every row.
        let out = convert_one(
            one_field("s", DataType::Utf8, true),
            DecodedColumn::Const {
                value: ScalarValue::Utf8("q".to_owned()),
                len: 2,
            },
            2,
        )
        .expect("const to utf8");
        let expected = StringArray::from(vec!["q", "q"]);
        assert_eq!(out.column(0).as_ref(), &expected as &dyn Array);
    }
}
