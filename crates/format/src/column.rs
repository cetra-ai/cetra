//! Decoupled neutral columnar buffers, encodings, and batches for `cetra-format`.

use std::borrow::Cow;
use std::cmp::Ordering;
use std::fmt;
use std::sync::Arc;

use crate::bitmap::Bitmap;
use crate::error::FormatError;
use crate::format::MAX_BATCH_DECODED_BYTES;
use crate::hooks::MemoryBudget;
use crate::types::{
    FormatField, FormatSchema, Interval, MAX_FIXED_BINARY_WIDTH, MAX_FIXED_LIST_LEN,
    MAX_NESTING_DEPTH, PhysicalType, ScalarMap, ScalarValue, TimeUnit, f16_total_cmp,
};

enum FlatPiece<'a> {
    Borrowed(&'a DecodedFlatColumn),
    Owned(DecodedFlatColumn),
}

impl FlatPiece<'_> {
    fn as_flat(&self) -> &DecodedFlatColumn {
        match self {
            Self::Borrowed(f) => f,
            Self::Owned(f) => f,
        }
    }
}

fn checked_mul_bytes(a: usize, b: usize, reason: &'static str) -> Result<usize, FormatError> {
    a.checked_mul(b).ok_or(FormatError::Overflow { reason })
}

fn checked_add_bytes(a: usize, b: usize, reason: &'static str) -> Result<usize, FormatError> {
    a.checked_add(b).ok_or(FormatError::Overflow { reason })
}

fn checked_u32(val: usize, reason: &'static str) -> Result<u32, FormatError> {
    u32::try_from(val).map_err(|_| FormatError::Overflow { reason })
}

fn bounds_mul(a: usize, b: usize) -> Result<usize, FormatError> {
    a.checked_mul(b).ok_or(FormatError::BoundsExceeded {
        reason: "decoded column byte size overflow",
    })
}

fn bounds_add(a: usize, b: usize) -> Result<usize, FormatError> {
    a.checked_add(b).ok_or(FormatError::BoundsExceeded {
        reason: "decoded column byte size overflow",
    })
}

pub(crate) fn check_max_batch_decoded_bytes(bytes: usize) -> Result<(), FormatError> {
    if bytes > MAX_BATCH_DECODED_BYTES {
        return Err(FormatError::BoundsExceeded {
            reason: "decoded column exceeds MAX_BATCH_DECODED_BYTES",
        });
    }
    Ok(())
}

pub(crate) fn logical_flat_data_bytes(dt: &PhysicalType, len: usize) -> Result<usize, FormatError> {
    if len == 0 {
        return Ok(0);
    }
    match dt {
        PhysicalType::Null => Ok(0),
        PhysicalType::Bool => Ok(len.div_ceil(64) * 8),
        PhysicalType::Int8 | PhysicalType::UInt8 => Ok(len),
        PhysicalType::Int16 | PhysicalType::UInt16 | PhysicalType::Float16 => bounds_mul(len, 2),
        PhysicalType::Int32
        | PhysicalType::UInt32
        | PhysicalType::Float32
        | PhysicalType::Date32
        | PhysicalType::Time32(_) => bounds_mul(len, 4),
        PhysicalType::Int64
        | PhysicalType::UInt64
        | PhysicalType::Float64
        | PhysicalType::Date64
        | PhysicalType::Time64(_)
        | PhysicalType::Timestamp { .. }
        | PhysicalType::Duration(_) => bounds_mul(len, 8),
        PhysicalType::Decimal128 { .. } => bounds_mul(len, 16),
        PhysicalType::Interval => bounds_mul(len, size_of::<Interval>()),
        PhysicalType::Decimal256 { .. } => bounds_mul(len, 32),
        PhysicalType::FixedSizeBinary(w) => bounds_mul(len, *w as usize),
        PhysicalType::FixedSizeList {
            item_type,
            len: list_len,
        } => {
            let child_len = bounds_mul(len, *list_len as usize)?;
            logical_flat_data_bytes(item_type, child_len)
        }
        PhysicalType::Struct(fields) => {
            let mut total = 0usize;
            for f in fields {
                total = bounds_add(total, logical_flat_data_bytes(&f.data_type, len)?)?;
                if f.nullable && !matches!(f.data_type, PhysicalType::Null) {
                    total = bounds_add(total, len.div_ceil(64) * 8)?;
                }
            }
            Ok(total)
        }
        PhysicalType::Utf8
        | PhysicalType::Binary
        | PhysicalType::List(_)
        | PhysicalType::Map { .. } => bounds_mul(bounds_add(len, 1)?, 4),
    }
}

fn check_fixed_size_list_null_bounds(dt: &PhysicalType, len: usize) -> Result<(), FormatError> {
    match dt {
        PhysicalType::FixedSizeList {
            item_type,
            len: list_len,
        } => {
            let child_len = bounds_mul(len, *list_len as usize)?;
            if child_len > u32::MAX as usize {
                return Err(FormatError::BoundsExceeded {
                    reason: "FixedSizeList child length exceeds u32::MAX",
                });
            }
            check_fixed_size_list_null_bounds(item_type, child_len)
        }
        PhysicalType::Struct(fields) => {
            for f in fields {
                check_fixed_size_list_null_bounds(&f.data_type, len)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

pub(crate) fn logical_const_materialized_bytes(
    value: &ScalarValue,
    len: usize,
) -> Result<usize, FormatError> {
    if len == 0 {
        return Ok(0);
    }
    let dt = value.data_type();
    if value.is_null() {
        let data = logical_flat_data_bytes(&dt, len)?;
        let nulls = if matches!(dt, PhysicalType::Null) {
            0
        } else {
            len.div_ceil(64) * 8
        };
        return bounds_add(data, nulls);
    }
    match value {
        ScalarValue::Utf8(s) => {
            let offsets = bounds_mul(bounds_add(len, 1)?, 4)?;
            let data = bounds_mul(len, s.len())?;
            bounds_add(offsets, data)
        }
        ScalarValue::Binary(b) => {
            let offsets = bounds_mul(bounds_add(len, 1)?, 4)?;
            let data = bounds_mul(len, b.len())?;
            bounds_add(offsets, data)
        }
        ScalarValue::FixedSizeBinary(b) => bounds_mul(len, b.len()),
        ScalarValue::List { values, .. } => {
            let mut total = bounds_mul(bounds_add(len, 1)?, 4)?;
            for v in values {
                total = bounds_add(total, logical_const_materialized_bytes(v, len)?)?;
            }
            Ok(total)
        }
        ScalarValue::FixedSizeList { values, .. } => {
            let mut total = 0usize;
            for v in values {
                total = bounds_add(total, logical_const_materialized_bytes(v, len)?)?;
            }
            Ok(total)
        }
        ScalarValue::Map(m) => {
            let mut total = bounds_mul(bounds_add(len, 1)?, 4)?;
            for (k, v) in &m.entries {
                total = bounds_add(total, logical_const_materialized_bytes(k, len)?)?;
                total = bounds_add(total, logical_const_materialized_bytes(v, len)?)?;
            }
            Ok(total)
        }
        ScalarValue::Struct { values, .. } => {
            let mut total = 0usize;
            for v in values {
                total = bounds_add(total, logical_const_materialized_bytes(v, len)?)?;
            }
            Ok(total)
        }
        _ => logical_flat_data_bytes(&dt, len),
    }
}

fn varlen_offsets_slice(data: &DecodedFlat) -> Option<&[u32]> {
    match data {
        DecodedFlat::Utf8(u) => Some(u.offsets()),
        DecodedFlat::Utf8Raw(u) => Some(u.offsets()),
        DecodedFlat::Binary(b) => Some(b.offsets()),
        _ => None,
    }
}

fn varlen_len_at(offsets: &[u32], idx: usize) -> usize {
    offsets
        .get(idx)
        .zip(offsets.get(idx + 1))
        .map_or(0, |(&s, &e)| e.saturating_sub(s) as usize)
}

fn varlen_rle_data_bytes(
    offsets: &[u32],
    run_ends: &[u32],
    run_nulls: Option<&Bitmap>,
) -> Result<usize, FormatError> {
    let mut sum = 4usize;
    let mut prev = 0u32;
    for (i, &end) in run_ends.iter().enumerate() {
        let run_len = end.saturating_sub(prev) as usize;
        let val_len = if run_nulls.is_some_and(|bm| !bm.get(i)) {
            0usize
        } else {
            varlen_len_at(offsets, i)
        };
        let per_row = bounds_add(val_len, 4)?;
        sum = bounds_add(sum, bounds_mul(run_len, per_row)?)?;
        prev = end;
    }
    Ok(sum)
}

pub(crate) fn logical_rle_parts_bytes(
    values: &DecodedFlatColumn,
    run_ends: &[u32],
) -> Result<usize, FormatError> {
    let total_len = run_ends.last().copied().unwrap_or(0) as usize;
    if total_len == 0 {
        return Ok(0);
    }
    let dt = values.data_type();
    if matches!(dt, PhysicalType::Null) {
        return Ok(0);
    }
    let nulls_bytes = if values.has_nulls() {
        total_len.div_ceil(64) * 8
    } else {
        0
    };
    let data_bytes = if let Some(offsets) = varlen_offsets_slice(values.data()) {
        varlen_rle_data_bytes(offsets, run_ends, values.nulls())?
    } else {
        logical_flat_data_bytes(&dt, total_len)?
    };
    bounds_add(data_bytes, nulls_bytes)
}

pub(crate) fn logical_column_materialized_bytes(
    col: &DecodedColumn,
    active_rows: usize,
) -> Result<usize, FormatError> {
    if active_rows == 0 {
        return Ok(0);
    }
    match col {
        DecodedColumn::Flat(fc) => {
            if let DecodedFlat::List(l) = fc.data() {
                let child_bytes = logical_column_materialized_bytes(&l.values, l.values.len())?;
                let base = bounds_add(
                    bounds_mul(l.offsets.len(), 4)?,
                    fc.nulls().map_or(0, Bitmap::memory_bytes),
                )?;
                return bounds_add(base, child_bytes);
            }
            if let DecodedFlat::FixedSizeList {
                len: list_len,
                values,
                ..
            } = fc.data()
            {
                let child_rows = if active_rows == fc.len() {
                    values.len()
                } else {
                    bounds_mul(active_rows, *list_len as usize)?
                };
                let child_bytes = logical_column_materialized_bytes(values, child_rows)?;
                let nulls = if fc.has_nulls() {
                    active_rows.div_ceil(64) * 8
                } else {
                    0
                };
                return bounds_add(child_bytes, nulls);
            }
            if let DecodedFlat::Map(m) = fc.data() {
                let key_bytes = logical_column_materialized_bytes(&m.keys, m.keys.len())?;
                let val_bytes = logical_column_materialized_bytes(&m.values, m.values.len())?;
                let base = bounds_add(
                    bounds_mul(m.offsets.len(), 4)?,
                    fc.nulls().map_or(0, Bitmap::memory_bytes),
                )?;
                return bounds_add(base, bounds_add(key_bytes, val_bytes)?);
            }
            if let DecodedFlat::Struct(s) = fc.data() {
                let mut total = if fc.has_nulls() {
                    active_rows.div_ceil(64) * 8
                } else {
                    0
                };
                for c in &s.columns {
                    total = bounds_add(total, logical_column_materialized_bytes(c, active_rows)?)?;
                }
                return Ok(total);
            }
            if active_rows == fc.len() {
                Ok(fc.memory_bytes())
            } else {
                let data = logical_flat_data_bytes(&fc.data_type(), active_rows)?;
                let nulls = if fc.has_nulls() {
                    active_rows.div_ceil(64) * 8
                } else {
                    0
                };
                bounds_add(data, nulls)
            }
        }
        DecodedColumn::Const { value, .. } => logical_const_materialized_bytes(value, active_rows),
        DecodedColumn::Dict(d) => {
            let dt = d.data_type();
            if matches!(dt, PhysicalType::Null) {
                return Ok(0);
            }
            let nulls = if d.has_nulls() {
                active_rows.div_ceil(64) * 8
            } else {
                0
            };
            let data = if let Some(offsets) = varlen_offsets_slice(d.values().data()) {
                let code_nulls = d.nulls();
                let val_nulls = d.values().nulls();
                if active_rows == d.len() {
                    let mut sum = bounds_mul(bounds_add(active_rows, 1)?, 4)?;
                    for (row, &code) in d.codes().iter().enumerate() {
                        let is_null = code_nulls.is_some_and(|bm| !bm.get(row))
                            || val_nulls.is_some_and(|bm| !bm.get(code as usize));
                        if !is_null {
                            sum = bounds_add(sum, varlen_len_at(offsets, code as usize))?;
                        }
                    }
                    sum
                } else {
                    let mut max_len = 0usize;
                    for (row, &code) in d.codes().iter().enumerate() {
                        let is_null = code_nulls.is_some_and(|bm| !bm.get(row))
                            || val_nulls.is_some_and(|bm| !bm.get(code as usize));
                        if !is_null {
                            max_len = max_len.max(varlen_len_at(offsets, code as usize));
                        }
                    }
                    let per_row = bounds_add(max_len, 4)?;
                    bounds_add(4, bounds_mul(active_rows, per_row)?)?
                }
            } else {
                logical_flat_data_bytes(&dt, active_rows)?
            };
            bounds_add(data, nulls)
        }
        DecodedColumn::Rle(r) => {
            if active_rows == r.len() {
                return r.logical_materialized_bytes();
            }
            let dt = r.data_type();
            if matches!(dt, PhysicalType::Null) {
                return Ok(0);
            }
            let nulls = if r.has_nulls() {
                active_rows.div_ceil(64) * 8
            } else {
                0
            };
            let data = if let Some(offsets) = varlen_offsets_slice(r.values().data()) {
                let run_nulls = r.values().nulls();
                let mut max_len = 0usize;
                for i in 0..r.values().len() {
                    if run_nulls.is_none_or(|bm| bm.get(i)) {
                        max_len = max_len.max(varlen_len_at(offsets, i));
                    }
                }
                let per_row = bounds_add(max_len, 4)?;
                bounds_add(4, bounds_mul(active_rows, per_row)?)?
            } else {
                logical_flat_data_bytes(&dt, active_rows)?
            };
            bounds_add(data, nulls)
        }
    }
}

fn fixed_take_bytes(
    row_count: usize,
    elem_bytes: usize,
    nulls_bytes: usize,
) -> Result<usize, FormatError> {
    let data_bytes = checked_mul_bytes(row_count, elem_bytes, "take byte size overflow")?;
    checked_add_bytes(data_bytes, nulls_bytes, "take byte size overflow")
}

fn varlen_take_bytes(
    offsets: &[u32],
    indices: &[u32],
    out_nulls: Option<&Bitmap>,
    nulls_bytes: usize,
    overflow_reason: &'static str,
    u32_reason: &'static str,
) -> Result<(usize, usize), FormatError> {
    let mut total_bytes: usize = 0;
    match out_nulls {
        None => {
            for &idx in indices {
                let row = idx as usize;
                let item_len = (offsets[row + 1] - offsets[row]) as usize;
                total_bytes = checked_add_bytes(total_bytes, item_len, overflow_reason)?;
            }
        }
        Some(mask) => {
            for (out_pos, &idx) in indices.iter().enumerate() {
                if mask.get(out_pos) {
                    let row = idx as usize;
                    let item_len = (offsets[row + 1] - offsets[row]) as usize;
                    total_bytes = checked_add_bytes(total_bytes, item_len, overflow_reason)?;
                }
            }
        }
    }
    let _ = checked_u32(total_bytes, u32_reason)?;
    let offsets_bytes = checked_mul_bytes(
        checked_add_bytes(indices.len(), 1, overflow_reason)?,
        4,
        overflow_reason,
    )?;
    let data_bytes = checked_add_bytes(offsets_bytes, total_bytes, overflow_reason)?;
    let out_bytes = checked_add_bytes(data_bytes, nulls_bytes, overflow_reason)?;
    Ok((out_bytes, total_bytes))
}

fn rollback_budget<B: MemoryBudget + ?Sized>(budget: Option<&mut B>, before: usize) {
    let Some(b) = budget else {
        return;
    };
    let cur = b.size();
    if cur > before {
        b.shrink(cur - before);
    }
}

fn reconcile_budget<B: MemoryBudget + ?Sized>(
    budget: Option<&mut B>,
    before: usize,
    target_bytes: usize,
) -> Result<(), FormatError> {
    let Some(b) = budget else {
        return Ok(());
    };
    let Some(target) = before.checked_add(target_bytes) else {
        rollback_budget(Some(b), before);
        return Err(FormatError::Overflow {
            reason: "budget byte total overflow",
        });
    };
    match target.cmp(&b.size()) {
        Ordering::Greater => {
            if let Err(err) = b.try_grow(target - b.size()) {
                rollback_budget(Some(b), before);
                return Err(err);
            }
        }
        Ordering::Less => {
            b.shrink(b.size() - target);
        }
        Ordering::Equal => {}
    }
    Ok(())
}

fn validate_offsets(offsets: &[u32], expected_end: usize) -> Result<(), FormatError> {
    if offsets.is_empty() {
        return Err(FormatError::InvalidBatch {
            reason: "offsets cannot be empty",
        });
    }
    if offsets[0] != 0 {
        return Err(FormatError::InvalidBatch {
            reason: "first offset must be 0",
        });
    }
    for w in offsets.windows(2) {
        if w[0] > w[1] {
            return Err(FormatError::InvalidBatch {
                reason: "offsets must be monotonic",
            });
        }
    }
    let Some(&last) = offsets.last() else {
        return Err(FormatError::InvalidBatch {
            reason: "offsets cannot be empty",
        });
    };
    if last as usize != expected_end {
        return Err(FormatError::InvalidBatch {
            reason: "last offset does not match buffer length",
        });
    }
    Ok(())
}

fn normalize_nulls(
    nulls: Option<Bitmap>,
    expected_len: usize,
) -> Result<Option<Bitmap>, FormatError> {
    match nulls {
        Some(bm) => {
            if bm.len() != expected_len {
                return Err(FormatError::InvalidBatch {
                    reason: "nulls bitmap length mismatch",
                });
            }
            if bm.all_ones() {
                Ok(None)
            } else {
                Ok(Some(bm))
            }
        }
        None => Ok(None),
    }
}

fn slice_optional_bitmap(
    bm: Option<&Bitmap>,
    offset: usize,
    len: usize,
) -> Result<Option<Bitmap>, FormatError> {
    match bm {
        Some(b) => {
            let s = b.slice(offset, len)?;
            if s.all_ones() { Ok(None) } else { Ok(Some(s)) }
        }
        None => Ok(None),
    }
}

fn concat_bitmaps(parts: &[(usize, Option<&Bitmap>)], total_len: usize) -> Option<Bitmap> {
    let any_some = parts.iter().any(|(_, bm)| bm.is_some());
    if !any_some {
        return None;
    }
    let mut out = Bitmap::new_ones(total_len);
    let mut pos = 0usize;
    for &(len, bm) in parts {
        if let Some(b) = bm {
            for i in 0..len {
                if !b.get(i) {
                    let _ = out.set(pos + i, false);
                }
            }
        }
        pos += len;
    }
    if out.all_ones() { None } else { Some(out) }
}

/// Contiguous unvalidated UTF-8 byte buffer (`offsets.len() == len + 1`, `offsets[0] == 0`,
/// monotonic, `*offsets.last() as usize == bytes.len()`).
///
/// Privacy-safe `Debug` prints only row count and byte length.
#[derive(Clone, PartialEq, Eq)]
pub struct RawUtf8Buffer {
    offsets: Vec<u32>,
    bytes: Vec<u8>,
}

impl fmt::Debug for RawUtf8Buffer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RawUtf8Buffer")
            .field("len", &self.len())
            .field("bytes_len", &self.bytes.len())
            .finish()
    }
}

impl RawUtf8Buffer {
    /// Validates offset monotonicity and exact end byte length (without scanning UTF-8).
    pub fn try_new(offsets: Vec<u32>, bytes: Vec<u8>) -> Result<Self, FormatError> {
        validate_offsets(&offsets, bytes.len())?;
        Ok(Self { offsets, bytes })
    }

    pub(crate) fn from_monotonic_parts(offsets: Vec<u32>, bytes: Vec<u8>) -> Self {
        debug_assert_eq!(offsets.first().copied(), Some(0));
        debug_assert_eq!(
            offsets.last().copied().map(|o| o as usize),
            Some(bytes.len())
        );
        Self { offsets, bytes }
    }

    /// Builds from an iterator of string slices (fails with `Overflow` if total bytes `> u32::MAX`).
    pub fn try_from_slices<'a>(
        values: impl IntoIterator<Item = &'a str>,
    ) -> Result<Self, FormatError> {
        let mut offsets = vec![0u32];
        let mut bytes = Vec::new();
        for s in values {
            let next_len = bytes
                .len()
                .checked_add(s.len())
                .ok_or(FormatError::Overflow {
                    reason: "utf8 byte length overflow",
                })?;
            let next_u32 = checked_u32(next_len, "utf8 byte length exceeds u32::MAX")?;
            bytes.extend_from_slice(s.as_bytes());
            offsets.push(next_u32);
        }
        Ok(Self { offsets, bytes })
    }

    /// Empty raw UTF-8 buffer (0 rows).
    pub fn empty() -> Self {
        Self {
            offsets: vec![0],
            bytes: Vec::new(),
        }
    }

    /// Number of rows (`offsets.len() - 1`).
    #[inline(always)]
    pub fn len(&self) -> usize {
        self.offsets.len().saturating_sub(1)
    }

    /// True when `len() == 0`.
    #[inline(always)]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Row offsets (`len + 1` elements).
    #[inline(always)]
    pub fn offsets(&self) -> &[u32] {
        &self.offsets
    }

    /// Contiguous raw bytes.
    #[inline(always)]
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Raw bytes at `row`, or `None` if out of bounds.
    #[inline]
    pub fn get_bytes(&self, row: usize) -> Option<&[u8]> {
        let start = *self.offsets.get(row)? as usize;
        let end = *self.offsets.get(row + 1)? as usize;
        self.bytes.get(start..end)
    }

    /// Slices `offset..offset + len`, rebasing offsets to start at 0.
    pub fn slice(&self, offset: usize, len: usize) -> Result<Self, FormatError> {
        if offset.checked_add(len).is_none_or(|end| end > self.len()) {
            return Err(FormatError::InvalidBatch {
                reason: "utf8 slice out of bounds",
            });
        }
        let base = self.offsets[offset];
        let byte_start = base as usize;
        let byte_end = self.offsets[offset + len] as usize;
        let offsets = self.offsets[offset..=offset + len]
            .iter()
            .map(|&o| o - base)
            .collect();
        let bytes = self.bytes[byte_start..byte_end].to_vec();
        Ok(Self { offsets, bytes })
    }

    /// Gathers rows by `indices`. `null_mask`, if `Some`, is output-indexed
    /// (`null_mask.len() == indices.len()`): when bit `out_pos == 0`, skips indexing `self`
    /// and emits an empty entry.
    pub fn take(&self, indices: &[u32], null_mask: Option<&Bitmap>) -> Result<Self, FormatError> {
        if let Some(mask) = null_mask
            && mask.len() != indices.len()
        {
            return Err(FormatError::InvalidBatch {
                reason: "take null_mask length mismatch",
            });
        }
        let mut total_bytes: usize = 0;
        for (out_pos, &idx) in indices.iter().enumerate() {
            if null_mask.is_none_or(|m| m.get(out_pos)) {
                let row = idx as usize;
                if row >= self.len() {
                    return Err(FormatError::InvalidBatch {
                        reason: "take index out of bounds",
                    });
                }
                let item_len = (self.offsets[row + 1] - self.offsets[row]) as usize;
                total_bytes = total_bytes
                    .checked_add(item_len)
                    .ok_or(FormatError::Overflow {
                        reason: "utf8 take byte length overflow",
                    })?;
            }
        }
        let _ = checked_u32(total_bytes, "utf8 take byte length exceeds u32::MAX")?;
        self.take_checked(indices, null_mask, total_bytes)
    }

    fn take_checked(
        &self,
        indices: &[u32],
        null_mask: Option<&Bitmap>,
        total_bytes: usize,
    ) -> Result<Self, FormatError> {
        let mut offsets = Vec::with_capacity(indices.len() + 1);
        offsets.push(0);
        let mut bytes = Vec::with_capacity(total_bytes);
        match null_mask {
            None => {
                for &idx in indices {
                    let row = idx as usize;
                    let start = self.offsets[row] as usize;
                    let end = self.offsets[row + 1] as usize;
                    bytes.extend_from_slice(&self.bytes[start..end]);
                    offsets.push(bytes.len() as u32);
                }
            }
            Some(mask) => {
                for (out_pos, &idx) in indices.iter().enumerate() {
                    if mask.get(out_pos) {
                        let row = idx as usize;
                        let start = self.offsets[row] as usize;
                        let end = self.offsets[row + 1] as usize;
                        bytes.extend_from_slice(&self.bytes[start..end]);
                    }
                    offsets.push(bytes.len() as u32);
                }
            }
        }
        Ok(Self { offsets, bytes })
    }

    /// Deterministic logical bytes (`offsets.len() * 4 + bytes.len()`).
    pub fn memory_bytes(&self) -> usize {
        self.offsets.len() * 4 + self.bytes.len()
    }

    /// Consumes `RawUtf8Buffer` into `(offsets, bytes)` zero-copy.
    pub fn into_parts(self) -> (Vec<u32>, Vec<u8>) {
        (self.offsets, self.bytes)
    }

    /// Validates UTF-8 and offset char boundaries in a single pass, converting zero-copy to [`Utf8Buffer`].
    pub fn validate_utf8(self) -> Result<Utf8Buffer, FormatError> {
        Utf8Buffer::try_new(self.offsets, self.bytes)
    }

    pub(crate) fn check_utf8(&self) -> Result<(), FormatError> {
        if self.bytes.is_ascii() {
            return Ok(());
        }
        let s = std::str::from_utf8(&self.bytes).map_err(|_| FormatError::InvalidUtf8)?;
        for &o in &self.offsets {
            if !s.is_char_boundary(o as usize) {
                return Err(FormatError::InvalidUtf8);
            }
        }
        Ok(())
    }

    fn concat_raw_parts(parts: &[(&[u32], &[u8])]) -> Result<Self, FormatError> {
        let total_rows: usize = parts.iter().map(|(o, _)| o.len().saturating_sub(1)).sum();
        let total_bytes = parts.iter().try_fold(0usize, |acc, (_, b)| {
            acc.checked_add(b.len()).ok_or(FormatError::Overflow {
                reason: "utf8 concat byte length overflow",
            })
        })?;
        let _ = checked_u32(total_bytes, "utf8 concat byte length exceeds u32::MAX")?;

        let mut offsets = Vec::with_capacity(total_rows + 1);
        offsets.push(0);
        let mut bytes = Vec::with_capacity(total_bytes);
        for &(part_off, part_bytes) in parts {
            let base = bytes.len() as u32;
            bytes.extend_from_slice(part_bytes);
            for &o in &part_off[1..] {
                offsets.push(base + o);
            }
        }
        Ok(Self { offsets, bytes })
    }

    fn concat(parts: &[&Self]) -> Result<Self, FormatError> {
        let raw_parts: Vec<(&[u32], &[u8])> =
            parts.iter().map(|p| (p.offsets(), p.bytes())).collect();
        Self::concat_raw_parts(&raw_parts)
    }
}

/// Contiguous validated UTF-8 string buffer (`offsets.len() == len + 1`, `offsets[0] == 0`,
/// monotonic, `*offsets.last() as usize == bytes.len()`, valid UTF-8 and every offset is a char boundary).
///
/// Privacy-safe `Debug` prints only row count and total byte length.
#[derive(Clone, PartialEq, Eq)]
pub struct Utf8Buffer {
    offsets: Vec<u32>,
    bytes: String,
}

impl fmt::Debug for Utf8Buffer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Utf8Buffer")
            .field("len", &self.len())
            .field("bytes_len", &self.bytes.len())
            .finish()
    }
}

impl Utf8Buffer {
    /// Validates UTF-8, offset monotonicity, exact end byte length, and UTF-8 char boundaries on every offset.
    pub fn try_new(offsets: Vec<u32>, bytes: Vec<u8>) -> Result<Self, FormatError> {
        validate_offsets(&offsets, bytes.len())?;
        let is_ascii = bytes.is_ascii();
        let s = String::from_utf8(bytes).map_err(|_| FormatError::InvalidUtf8)?;
        if !is_ascii {
            for &o in &offsets {
                if !s.is_char_boundary(o as usize) {
                    return Err(FormatError::InvalidUtf8);
                }
            }
        }
        Ok(Self { offsets, bytes: s })
    }

    /// Builds from an iterator of string slices (fails with `Overflow` if total bytes `> u32::MAX`).
    pub fn try_from_slices<'a>(
        values: impl IntoIterator<Item = &'a str>,
    ) -> Result<Self, FormatError> {
        let mut offsets = vec![0u32];
        let mut bytes = String::new();
        for s in values {
            let next_len = bytes
                .len()
                .checked_add(s.len())
                .ok_or(FormatError::Overflow {
                    reason: "utf8 byte length overflow",
                })?;
            let next_u32 = checked_u32(next_len, "utf8 byte length exceeds u32::MAX")?;
            bytes.push_str(s);
            offsets.push(next_u32);
        }
        Ok(Self { offsets, bytes })
    }

    /// Wraps already-valid UTF-8 `String` zero-copy, validating monotonic `offsets`,
    /// `offsets[0] == 0`, `offsets.last() == bytes.len()`, and `bytes.is_char_boundary(off)`
    /// at every offset (no full UTF-8 rescan).
    pub fn try_from_string(offsets: Vec<u32>, bytes: String) -> Result<Self, FormatError> {
        validate_offsets(&offsets, bytes.len())?;
        if !bytes.is_ascii() {
            for &o in &offsets {
                if !bytes.is_char_boundary(o as usize) {
                    return Err(FormatError::InvalidUtf8);
                }
            }
        }
        Ok(Self { offsets, bytes })
    }

    pub(crate) fn from_monotonic_parts(offsets: Vec<u32>, bytes: String) -> Self {
        debug_assert_eq!(offsets.first().copied(), Some(0));
        debug_assert_eq!(
            offsets.last().copied().map(|o| o as usize),
            Some(bytes.len())
        );
        Self { offsets, bytes }
    }

    /// Empty string buffer (0 rows).
    pub fn empty() -> Self {
        Self {
            offsets: vec![0],
            bytes: String::new(),
        }
    }

    /// Number of rows (`offsets.len() - 1`).
    #[inline(always)]
    pub fn len(&self) -> usize {
        self.offsets.len().saturating_sub(1)
    }

    /// True when `len() == 0`.
    #[inline(always)]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Row offsets (`len + 1` elements).
    #[inline(always)]
    pub fn offsets(&self) -> &[u32] {
        &self.offsets
    }

    /// Contiguous UTF-8 bytes as `&str`.
    #[inline(always)]
    pub fn bytes(&self) -> &str {
        &self.bytes
    }

    /// String slice at `row`, or `None` if out of bounds.
    #[inline]
    pub fn get(&self, row: usize) -> Option<&str> {
        let start = *self.offsets.get(row)? as usize;
        let end = *self.offsets.get(row + 1)? as usize;
        self.bytes.get(start..end)
    }

    /// Raw UTF-8 bytes at `row`, or `None` if out of bounds.
    #[inline]
    pub fn get_bytes(&self, row: usize) -> Option<&[u8]> {
        let start = *self.offsets.get(row)? as usize;
        let end = *self.offsets.get(row + 1)? as usize;
        self.bytes.as_bytes().get(start..end)
    }

    /// Slices `offset..offset + len`, rebasing offsets to start at 0.
    pub fn slice(&self, offset: usize, len: usize) -> Result<Self, FormatError> {
        if offset.checked_add(len).is_none_or(|end| end > self.len()) {
            return Err(FormatError::InvalidBatch {
                reason: "utf8 slice out of bounds",
            });
        }
        let base = self.offsets[offset];
        let byte_start = base as usize;
        let byte_end = self.offsets[offset + len] as usize;
        let slice_str = self
            .bytes
            .get(byte_start..byte_end)
            .ok_or(FormatError::InvalidUtf8)?;
        let offsets = self.offsets[offset..=offset + len]
            .iter()
            .map(|&o| o - base)
            .collect();
        let mut bytes = String::with_capacity(slice_str.len());
        bytes.push_str(slice_str);
        Ok(Self { offsets, bytes })
    }

    /// Gathers rows by `indices`. `null_mask`, if `Some`, is output-indexed
    /// (`null_mask.len() == indices.len()`): when bit `out_pos == 0`, skips indexing `self`
    /// and emits `""`.
    pub fn take(&self, indices: &[u32], null_mask: Option<&Bitmap>) -> Result<Self, FormatError> {
        if let Some(mask) = null_mask
            && mask.len() != indices.len()
        {
            return Err(FormatError::InvalidBatch {
                reason: "take null_mask length mismatch",
            });
        }
        let mut total_bytes: usize = 0;
        for (out_pos, &idx) in indices.iter().enumerate() {
            if null_mask.is_none_or(|m| m.get(out_pos)) {
                let row = idx as usize;
                if row >= self.len() {
                    return Err(FormatError::InvalidBatch {
                        reason: "take index out of bounds",
                    });
                }
                let item_len = (self.offsets[row + 1] - self.offsets[row]) as usize;
                total_bytes = total_bytes
                    .checked_add(item_len)
                    .ok_or(FormatError::Overflow {
                        reason: "utf8 take byte length overflow",
                    })?;
            }
        }
        let _ = checked_u32(total_bytes, "utf8 take byte length exceeds u32::MAX")?;
        self.take_checked(indices, null_mask, total_bytes)
    }

    fn take_checked(
        &self,
        indices: &[u32],
        null_mask: Option<&Bitmap>,
        total_bytes: usize,
    ) -> Result<Self, FormatError> {
        let mut offsets = Vec::with_capacity(indices.len() + 1);
        offsets.push(0);
        let mut bytes = String::with_capacity(total_bytes);
        match null_mask {
            None => {
                for &idx in indices {
                    let row = idx as usize;
                    let start = self.offsets[row] as usize;
                    let end = self.offsets[row + 1] as usize;
                    let s = self.bytes.get(start..end).ok_or(FormatError::InvalidUtf8)?;
                    bytes.push_str(s);
                    offsets.push(bytes.len() as u32);
                }
            }
            Some(mask) => {
                for (out_pos, &idx) in indices.iter().enumerate() {
                    if mask.get(out_pos) {
                        let row = idx as usize;
                        let start = self.offsets[row] as usize;
                        let end = self.offsets[row + 1] as usize;
                        let s = self.bytes.get(start..end).ok_or(FormatError::InvalidUtf8)?;
                        bytes.push_str(s);
                    }
                    offsets.push(bytes.len() as u32);
                }
            }
        }
        Ok(Self { offsets, bytes })
    }

    /// Deterministic logical bytes (`offsets.len() * 4 + bytes.len()`).
    pub fn memory_bytes(&self) -> usize {
        self.offsets.len() * 4 + self.bytes.len()
    }

    /// Consumes `Utf8Buffer` into raw `(offsets, utf8_bytes)` zero-copy.
    pub fn into_parts(self) -> (Vec<u32>, Vec<u8>) {
        (self.offsets, self.bytes.into_bytes())
    }

    /// Consumes `Utf8Buffer` into validated `(offsets, String)` zero-copy.
    pub fn into_string_parts(self) -> (Vec<u32>, String) {
        (self.offsets, self.bytes)
    }

    /// Zero-copy downgrade to [`RawUtf8Buffer`] (no offset re-validation).
    pub fn into_raw(self) -> RawUtf8Buffer {
        RawUtf8Buffer {
            offsets: self.offsets,
            bytes: self.bytes.into_bytes(),
        }
    }

    fn concat(parts: &[&Self]) -> Result<Self, FormatError> {
        let total_rows: usize = parts.iter().map(|p| p.len()).sum();
        let total_bytes = parts.iter().try_fold(0usize, |acc, p| {
            acc.checked_add(p.bytes.len()).ok_or(FormatError::Overflow {
                reason: "utf8 concat byte length overflow",
            })
        })?;
        let _ = checked_u32(total_bytes, "utf8 concat byte length exceeds u32::MAX")?;

        let mut offsets = Vec::with_capacity(total_rows + 1);
        offsets.push(0);
        let mut bytes = String::with_capacity(total_bytes);
        for part in parts {
            let base = bytes.len() as u32;
            bytes.push_str(&part.bytes);
            for &o in &part.offsets[1..] {
                offsets.push(base + o);
            }
        }
        Ok(Self { offsets, bytes })
    }
}

/// Contiguous binary buffer (`offsets.len() == len + 1`, `offsets[0] == 0`, monotonic,
/// `*offsets.last() as usize == bytes.len()`).
///
/// Privacy-safe `Debug` prints only row count and byte length.
#[derive(Clone, PartialEq, Eq)]
pub struct BinaryBuffer {
    offsets: Vec<u32>,
    bytes: Vec<u8>,
}

impl fmt::Debug for BinaryBuffer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BinaryBuffer")
            .field("len", &self.len())
            .field("bytes_len", &self.bytes.len())
            .finish()
    }
}

impl BinaryBuffer {
    /// Validates offset monotonicity and exact end byte length.
    pub fn try_new(offsets: Vec<u32>, bytes: Vec<u8>) -> Result<Self, FormatError> {
        validate_offsets(&offsets, bytes.len())?;
        Ok(Self { offsets, bytes })
    }

    pub(crate) fn from_monotonic_parts(offsets: Vec<u32>, bytes: Vec<u8>) -> Self {
        debug_assert_eq!(offsets.first().copied(), Some(0));
        debug_assert_eq!(
            offsets.last().copied().map(|o| o as usize),
            Some(bytes.len())
        );
        Self { offsets, bytes }
    }

    /// Builds from an iterator of byte slices.
    pub fn try_from_slices<'a>(
        values: impl IntoIterator<Item = &'a [u8]>,
    ) -> Result<Self, FormatError> {
        let mut offsets = vec![0u32];
        let mut bytes = Vec::new();
        for b in values {
            let next_len = bytes
                .len()
                .checked_add(b.len())
                .ok_or(FormatError::Overflow {
                    reason: "binary byte length overflow",
                })?;
            let next_u32 = checked_u32(next_len, "binary byte length exceeds u32::MAX")?;
            bytes.extend_from_slice(b);
            offsets.push(next_u32);
        }
        Ok(Self { offsets, bytes })
    }

    /// Empty binary buffer (0 rows).
    pub fn empty() -> Self {
        Self {
            offsets: vec![0],
            bytes: Vec::new(),
        }
    }

    /// Number of rows.
    #[inline(always)]
    pub fn len(&self) -> usize {
        self.offsets.len().saturating_sub(1)
    }

    /// True when `len() == 0`.
    #[inline(always)]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Row offsets (`len + 1` elements).
    #[inline(always)]
    pub fn offsets(&self) -> &[u32] {
        &self.offsets
    }

    /// Contiguous raw bytes.
    #[inline(always)]
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Byte slice at `row`, or `None` if out of bounds.
    pub fn get(&self, row: usize) -> Option<&[u8]> {
        if row >= self.len() {
            return None;
        }
        let start = self.offsets[row] as usize;
        let end = self.offsets[row + 1] as usize;
        Some(&self.bytes[start..end])
    }

    /// Slices `offset..offset + len`, rebasing offsets to 0.
    pub fn slice(&self, offset: usize, len: usize) -> Result<Self, FormatError> {
        if offset.checked_add(len).is_none_or(|end| end > self.len()) {
            return Err(FormatError::InvalidBatch {
                reason: "binary slice out of bounds",
            });
        }
        let base = self.offsets[offset];
        let byte_start = base as usize;
        let byte_end = self.offsets[offset + len] as usize;
        let offsets = self.offsets[offset..=offset + len]
            .iter()
            .map(|&o| o - base)
            .collect();
        let bytes = self.bytes[byte_start..byte_end].to_vec();
        Ok(Self { offsets, bytes })
    }

    /// Gathers rows by `indices`. `null_mask`, if `Some`, is output-indexed
    /// (`null_mask.len() == indices.len()`): when bit `out_pos == 0`, skips indexing `self`
    /// and emits empty bytes.
    pub fn take(&self, indices: &[u32], null_mask: Option<&Bitmap>) -> Result<Self, FormatError> {
        if let Some(mask) = null_mask
            && mask.len() != indices.len()
        {
            return Err(FormatError::InvalidBatch {
                reason: "take null_mask length mismatch",
            });
        }
        let mut total_bytes: usize = 0;
        for (out_pos, &idx) in indices.iter().enumerate() {
            if null_mask.is_none_or(|m| m.get(out_pos)) {
                let row = idx as usize;
                if row >= self.len() {
                    return Err(FormatError::InvalidBatch {
                        reason: "take index out of bounds",
                    });
                }
                let item_len = (self.offsets[row + 1] - self.offsets[row]) as usize;
                total_bytes = total_bytes
                    .checked_add(item_len)
                    .ok_or(FormatError::Overflow {
                        reason: "binary take byte length overflow",
                    })?;
            }
        }
        let _ = checked_u32(total_bytes, "binary take byte length exceeds u32::MAX")?;
        self.take_checked(indices, null_mask, total_bytes)
    }

    fn take_checked(
        &self,
        indices: &[u32],
        null_mask: Option<&Bitmap>,
        total_bytes: usize,
    ) -> Result<Self, FormatError> {
        let mut offsets = Vec::with_capacity(indices.len() + 1);
        offsets.push(0);
        let mut bytes = Vec::with_capacity(total_bytes);
        match null_mask {
            None => {
                for &idx in indices {
                    let row = idx as usize;
                    let start = self.offsets[row] as usize;
                    let end = self.offsets[row + 1] as usize;
                    let slice = self
                        .bytes
                        .get(start..end)
                        .ok_or(FormatError::InvalidBatch {
                            reason: "binary offset out of bounds",
                        })?;
                    bytes.extend_from_slice(slice);
                    offsets.push(bytes.len() as u32);
                }
            }
            Some(mask) => {
                for (out_pos, &idx) in indices.iter().enumerate() {
                    if mask.get(out_pos) {
                        let row = idx as usize;
                        let start = self.offsets[row] as usize;
                        let end = self.offsets[row + 1] as usize;
                        let slice =
                            self.bytes
                                .get(start..end)
                                .ok_or(FormatError::InvalidBatch {
                                    reason: "binary offset out of bounds",
                                })?;
                        bytes.extend_from_slice(slice);
                    }
                    offsets.push(bytes.len() as u32);
                }
            }
        }
        Ok(Self { offsets, bytes })
    }

    /// Deterministic logical bytes (`offsets.len() * 4 + bytes.len()`).
    pub fn memory_bytes(&self) -> usize {
        self.offsets.len() * 4 + self.bytes.len()
    }

    /// Consumes `BinaryBuffer` into `(offsets, bytes)` zero-copy.
    pub fn into_parts(self) -> (Vec<u32>, Vec<u8>) {
        (self.offsets, self.bytes)
    }

    fn concat(parts: &[&Self]) -> Result<Self, FormatError> {
        let total_rows: usize = parts.iter().map(|p| p.len()).sum();
        let total_bytes = parts.iter().try_fold(0usize, |acc, p| {
            acc.checked_add(p.bytes.len()).ok_or(FormatError::Overflow {
                reason: "binary concat byte length overflow",
            })
        })?;
        let _ = checked_u32(total_bytes, "binary concat byte length exceeds u32::MAX")?;

        let mut offsets = Vec::with_capacity(total_rows + 1);
        offsets.push(0);
        let mut bytes = Vec::with_capacity(total_bytes);
        for part in parts {
            let base = bytes.len() as u32;
            bytes.extend_from_slice(&part.bytes);
            for &o in &part.offsets[1..] {
                offsets.push(base + o);
            }
        }
        Ok(Self { offsets, bytes })
    }
}

/// Contiguous fixed-width binary buffer (`width in 1..=65_536`, `bytes.len() % width == 0`).
///
/// Privacy-safe `Debug` prints only width and row count.
#[derive(Clone, PartialEq, Eq)]
pub struct FixedBinaryBuffer {
    width: u32,
    bytes: Vec<u8>,
}

impl fmt::Debug for FixedBinaryBuffer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FixedBinaryBuffer")
            .field("width", &self.width)
            .field("len", &self.len())
            .finish()
    }
}

impl FixedBinaryBuffer {
    /// Wraps raw flat bytes zero-copy; rejects `width == 0 || width > 65_536` or
    /// `!bytes.len().is_multiple_of(width as usize)` with `FormatError::InvalidBatch`.
    pub fn try_new(width: u32, bytes: Vec<u8>) -> Result<Self, FormatError> {
        if width == 0 || width > MAX_FIXED_BINARY_WIDTH {
            return Err(FormatError::InvalidBatch {
                reason: "fixed binary width out of range (1..=65536)",
            });
        }
        if !bytes.len().is_multiple_of(width as usize) {
            return Err(FormatError::InvalidBatch {
                reason: "fixed binary length is not a multiple of width",
            });
        }
        Ok(Self { width, bytes })
    }

    /// Empty fixed binary buffer; rejects `width == 0 || width > 65_536` with `FormatError::InvalidBatch`.
    pub fn try_empty(width: u32) -> Result<Self, FormatError> {
        Self::try_new(width, Vec::new())
    }

    /// Element width in bytes.
    #[inline(always)]
    pub fn width(&self) -> u32 {
        self.width
    }

    /// Number of rows.
    #[inline(always)]
    pub fn len(&self) -> usize {
        if self.width == 0 {
            return 0;
        }
        self.bytes.len() / self.width as usize
    }

    /// True when `len() == 0`.
    #[inline(always)]
    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }

    /// Underlying flat byte slice.
    #[inline(always)]
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Element slice at `row`, or `None` if out of bounds.
    #[inline]
    pub fn get(&self, row: usize) -> Option<&[u8]> {
        if row >= self.len() {
            return None;
        }
        let w = self.width as usize;
        let start = row * w;
        Some(&self.bytes[start..start + w])
    }

    /// Consumes the buffer and returns the flat `Vec<u8>` zero-copy.
    pub fn into_bytes(self) -> Vec<u8> {
        self.bytes
    }

    /// Slices `offset..offset + len`.
    pub fn slice(&self, offset: usize, len: usize) -> Result<Self, FormatError> {
        if offset.checked_add(len).is_none_or(|end| end > self.len()) {
            return Err(FormatError::InvalidBatch {
                reason: "fixed binary slice out of bounds",
            });
        }
        let w = self.width as usize;
        let bytes = self.bytes[offset * w..(offset + len) * w].to_vec();
        Ok(Self {
            width: self.width,
            bytes,
        })
    }

    /// Gathers rows by `indices`. `null_mask`, if `Some`, is output-indexed
    /// (`null_mask.len() == indices.len()`): when bit `out_pos == 0`, skips indexing `self`
    /// and emits zeroed bytes.
    pub fn take(&self, indices: &[u32], null_mask: Option<&Bitmap>) -> Result<Self, FormatError> {
        if let Some(mask) = null_mask
            && mask.len() != indices.len()
        {
            return Err(FormatError::InvalidBatch {
                reason: "take null_mask length mismatch",
            });
        }
        let src_len = self.len();
        for (out_pos, &idx) in indices.iter().enumerate() {
            if null_mask.is_none_or(|m| m.get(out_pos)) && (idx as usize) >= src_len {
                return Err(FormatError::InvalidBatch {
                    reason: "take index out of bounds",
                });
            }
        }
        let total_bytes = checked_mul_bytes(
            indices.len(),
            self.width as usize,
            "fixed binary take byte length overflow",
        )?;
        Ok(self.take_checked_with_capacity(indices, null_mask, total_bytes))
    }

    fn take_checked(
        &self,
        indices: &[u32],
        null_mask: Option<&Bitmap>,
    ) -> Result<Self, FormatError> {
        let total_bytes = checked_mul_bytes(
            indices.len(),
            self.width as usize,
            "fixed binary take byte length overflow",
        )?;
        Ok(self.take_checked_with_capacity(indices, null_mask, total_bytes))
    }

    fn take_checked_with_capacity(
        &self,
        indices: &[u32],
        null_mask: Option<&Bitmap>,
        total_bytes: usize,
    ) -> Self {
        let w = self.width as usize;
        let mut bytes = Vec::with_capacity(total_bytes);
        match null_mask {
            None => {
                for &idx in indices {
                    let start = idx as usize * w;
                    bytes.extend_from_slice(&self.bytes[start..start + w]);
                }
            }
            Some(mask) => {
                for (out_pos, &idx) in indices.iter().enumerate() {
                    if mask.get(out_pos) {
                        let start = idx as usize * w;
                        bytes.extend_from_slice(&self.bytes[start..start + w]);
                    } else {
                        bytes.resize(bytes.len() + w, 0);
                    }
                }
            }
        }
        Self {
            width: self.width,
            bytes,
        }
    }

    /// Deterministic logical heap bytes (`bytes.len()`).
    pub fn memory_bytes(&self) -> usize {
        self.bytes.len()
    }
}

/// Contiguous string-to-nullable-string map column (`offsets.len() == len + 1`,
/// `*offsets.last() as usize == keys.len() == values.len()`).
///
/// Privacy-safe `Debug` prints only counts and byte sizes.
#[derive(Clone, PartialEq, Eq)]
pub struct MapUtf8Buffer {
    offsets: Vec<u32>,
    keys: RawUtf8Buffer,
    values: RawUtf8Buffer,
    value_nulls: Option<Bitmap>,
}

impl fmt::Debug for MapUtf8Buffer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MapUtf8Buffer")
            .field("len", &self.len())
            .field("entry_count", &self.entry_count())
            .field("keys_bytes", &self.keys.bytes().len())
            .field("values_bytes", &self.values.bytes().len())
            .field("has_value_nulls", &self.value_nulls.is_some())
            .finish()
    }
}

impl MapUtf8Buffer {
    /// Validates offsets, equal key/value entry counts, and optional `value_nulls` length
    /// (normalizing all-ones to `None`).
    pub fn try_new(
        offsets: Vec<u32>,
        keys: RawUtf8Buffer,
        values: RawUtf8Buffer,
        value_nulls: Option<Bitmap>,
    ) -> Result<Self, FormatError> {
        if keys.len() != values.len() {
            return Err(FormatError::InvalidBatch {
                reason: "map keys and values length mismatch",
            });
        }
        validate_offsets(&offsets, keys.len())?;
        let value_nulls = normalize_nulls(value_nulls, keys.len())?;
        Ok(Self {
            offsets,
            keys,
            values,
            value_nulls,
        })
    }

    /// Empty map column (0 rows).
    pub fn empty() -> Self {
        Self {
            offsets: vec![0],
            keys: RawUtf8Buffer::empty(),
            values: RawUtf8Buffer::empty(),
            value_nulls: None,
        }
    }

    /// Number of map rows.
    pub fn len(&self) -> usize {
        self.offsets.len().saturating_sub(1)
    }

    /// True when `len() == 0`.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Total entries across all rows.
    pub fn entry_count(&self) -> usize {
        self.keys.len()
    }

    /// Row offsets into `keys` and `values`.
    pub fn offsets(&self) -> &[u32] {
        &self.offsets
    }

    /// Non-null map keys.
    pub fn keys(&self) -> &RawUtf8Buffer {
        &self.keys
    }

    /// Map values (empty slice at null positions).
    pub fn values(&self) -> &RawUtf8Buffer {
        &self.values
    }

    /// Validity bitmap for `values` (`1` = valid, `0` = null).
    pub fn value_nulls(&self) -> Option<&Bitmap> {
        self.value_nulls.as_ref()
    }

    /// Slices `offset..offset + len`.
    pub fn slice(&self, offset: usize, len: usize) -> Result<Self, FormatError> {
        if offset.checked_add(len).is_none_or(|end| end > self.len()) {
            return Err(FormatError::InvalidBatch {
                reason: "map slice out of bounds",
            });
        }
        let base = self.offsets[offset];
        let entry_start = base as usize;
        let entry_end = self.offsets[offset + len] as usize;
        let entry_len = entry_end - entry_start;
        let offsets = self.offsets[offset..=offset + len]
            .iter()
            .map(|&o| o - base)
            .collect();
        let keys = self.keys.slice(entry_start, entry_len)?;
        let values = self.values.slice(entry_start, entry_len)?;
        let value_nulls = slice_optional_bitmap(self.value_nulls.as_ref(), entry_start, entry_len)?;
        Ok(Self {
            offsets,
            keys,
            values,
            value_nulls,
        })
    }

    /// Gathers rows by `indices`. `null_mask`, if `Some`, is output-indexed
    /// (`null_mask.len() == indices.len()`): when bit `out_pos == 0`, skips indexing `self`
    /// and emits an empty map.
    pub fn take(&self, indices: &[u32], null_mask: Option<&Bitmap>) -> Result<Self, FormatError> {
        if let Some(mask) = null_mask
            && mask.len() != indices.len()
        {
            return Err(FormatError::InvalidBatch {
                reason: "take null_mask length mismatch",
            });
        }
        let mut total_entries: usize = 0;
        for (out_pos, &idx) in indices.iter().enumerate() {
            if null_mask.is_none_or(|m| m.get(out_pos)) {
                let row = idx as usize;
                if row >= self.len() {
                    return Err(FormatError::InvalidBatch {
                        reason: "take index out of bounds",
                    });
                }
                let count = (self.offsets[row + 1] - self.offsets[row]) as usize;
                total_entries = total_entries
                    .checked_add(count)
                    .ok_or(FormatError::Overflow {
                        reason: "map take entry count overflow",
                    })?;
            }
        }
        let _ = checked_u32(total_entries, "map take entry count exceeds u32::MAX")?;

        let mut offsets = Vec::with_capacity(indices.len() + 1);
        offsets.push(0);
        let mut entry_indices = Vec::with_capacity(total_entries);
        let mut val_nulls = self
            .value_nulls
            .as_ref()
            .map(|_| Bitmap::new_ones(total_entries));
        let mut out_entry = 0usize;

        for (out_pos, &idx) in indices.iter().enumerate() {
            if null_mask.is_some_and(|m| !m.get(out_pos)) {
                offsets.push(entry_indices.len() as u32);
            } else {
                let row = idx as usize;
                let start = self.offsets[row] as usize;
                let end = self.offsets[row + 1] as usize;
                for src in start..end {
                    entry_indices.push(src as u32);
                    if let (Some(src_bm), Some(dst_bm)) = (&self.value_nulls, &mut val_nulls)
                        && !src_bm.get(src)
                    {
                        let _ = dst_bm.set(out_entry, false);
                    }
                    out_entry += 1;
                }
                offsets.push(entry_indices.len() as u32);
            }
        }

        let value_nulls = val_nulls.filter(|bm| !bm.all_ones());
        let keys = self.keys.take(&entry_indices, None)?;
        let values = self.values.take(&entry_indices, value_nulls.as_ref())?;
        Ok(Self {
            offsets,
            keys,
            values,
            value_nulls,
        })
    }

    /// Deterministic logical bytes.
    pub fn memory_bytes(&self) -> usize {
        self.offsets.len() * 4
            + self.keys.memory_bytes()
            + self.values.memory_bytes()
            + self.value_nulls.as_ref().map_or(0, Bitmap::memory_bytes)
    }

    /// Consumes `MapUtf8Buffer` into `(offsets, keys, values, value_nulls)` zero-copy.
    pub fn into_parts(self) -> (Vec<u32>, RawUtf8Buffer, RawUtf8Buffer, Option<Bitmap>) {
        (self.offsets, self.keys, self.values, self.value_nulls)
    }

    fn get_validated(&self, row: usize) -> Result<Vec<(String, Option<String>)>, FormatError> {
        let start = self.offsets[row] as usize;
        let end = self.offsets[row + 1] as usize;
        let mut out = Vec::with_capacity(end - start);
        for idx in start..end {
            let k_bytes = self.keys.get_bytes(idx).ok_or(FormatError::InvalidBatch {
                reason: "map key index out of bounds",
            })?;
            let k = std::str::from_utf8(k_bytes)
                .map_err(|_| FormatError::InvalidUtf8)?
                .to_owned();
            let v = if self.value_nulls.as_ref().is_some_and(|bm| !bm.get(idx)) {
                None
            } else {
                let v_bytes = self
                    .values
                    .get_bytes(idx)
                    .ok_or(FormatError::InvalidBatch {
                        reason: "map value index out of bounds",
                    })?;
                Some(
                    std::str::from_utf8(v_bytes)
                        .map_err(|_| FormatError::InvalidUtf8)?
                        .to_owned(),
                )
            };
            out.push((k, v));
        }
        Ok(out)
    }

    fn row_eq(&self, row_a: usize, other: &Self, row_b: usize) -> bool {
        let sa = self.offsets[row_a] as usize;
        let ea = self.offsets[row_a + 1] as usize;
        let sb = other.offsets[row_b] as usize;
        let eb = other.offsets[row_b + 1] as usize;
        if ea - sa != eb - sb {
            return false;
        }
        for k in 0..(ea - sa) {
            let ia = sa + k;
            let ib = sb + k;
            if self.keys.get_bytes(ia) != other.keys.get_bytes(ib) {
                return false;
            }
            let na = self.value_nulls.as_ref().is_some_and(|bm| !bm.get(ia));
            let nb = other.value_nulls.as_ref().is_some_and(|bm| !bm.get(ib));
            if na != nb {
                return false;
            }
            if !na && self.values.get_bytes(ia) != other.values.get_bytes(ib) {
                return false;
            }
        }
        true
    }

    fn concat(parts: &[&Self]) -> Result<Self, FormatError> {
        let total_rows: usize = parts.iter().map(|p| p.len()).sum();
        let total_entries = parts.iter().try_fold(0usize, |acc, p| {
            acc.checked_add(p.entry_count())
                .ok_or(FormatError::Overflow {
                    reason: "map concat entry count overflow",
                })
        })?;
        let _ = checked_u32(total_entries, "map concat entry count exceeds u32::MAX")?;

        let mut offsets = Vec::with_capacity(total_rows + 1);
        offsets.push(0);
        let mut running = 0u32;
        for part in parts {
            for &o in &part.offsets[1..] {
                offsets.push(running + o);
            }
            running += part.entry_count() as u32;
        }
        let keys_parts: Vec<&RawUtf8Buffer> = parts.iter().map(|p| &p.keys).collect();
        let val_parts: Vec<&RawUtf8Buffer> = parts.iter().map(|p| &p.values).collect();
        let null_parts: Vec<(usize, Option<&Bitmap>)> = parts
            .iter()
            .map(|p| (p.entry_count(), p.value_nulls.as_ref()))
            .collect();
        let keys = RawUtf8Buffer::concat(&keys_parts)?;
        let values = RawUtf8Buffer::concat(&val_parts)?;
        let value_nulls = concat_bitmaps(&null_parts, total_entries);
        Ok(Self {
            offsets,
            keys,
            values,
            value_nulls,
        })
    }
}

/// Boxed payload for [`DecodedFlat::List`].
///
/// Privacy-safe `Debug` prints only `item_type` and row count.
#[derive(Clone, PartialEq)]
pub struct DecodedList {
    /// Element type.
    pub item_type: PhysicalType,
    /// Row boundaries into `values` (`offsets.len() == len + 1`).
    pub offsets: Vec<u32>,
    /// Child values column (may itself be `Flat`, `Const`, `Dict` or `Rle`).
    pub values: Box<DecodedColumn>,
}

impl fmt::Debug for DecodedList {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DecodedList")
            .field("item_type", &self.item_type)
            .field("len", &self.offsets.len().saturating_sub(1))
            .finish()
    }
}

/// Boxed payload for [`DecodedFlat::Map`].
///
/// Privacy-safe `Debug` prints only types, nullability, and row count.
#[derive(Clone, PartialEq)]
pub struct DecodedMap {
    /// Key type (keys are non-null).
    pub key_type: PhysicalType,
    /// Value type.
    pub value_type: PhysicalType,
    /// Whether entry values may be null.
    pub value_nullable: bool,
    /// Row boundaries into `keys` and `values`.
    pub offsets: Vec<u32>,
    /// Child keys column (must not have nulls).
    pub keys: Box<DecodedColumn>,
    /// Child values column (must not have nulls when `!value_nullable`).
    pub values: Box<DecodedColumn>,
}

impl fmt::Debug for DecodedMap {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DecodedMap")
            .field("key_type", &self.key_type)
            .field("value_type", &self.value_type)
            .field("value_nullable", &self.value_nullable)
            .field("len", &self.offsets.len().saturating_sub(1))
            .finish()
    }
}

/// Boxed payload for [`DecodedFlat::Struct`].
///
/// Privacy-safe `Debug` prints only field count and row count.
#[derive(Clone, PartialEq)]
pub struct DecodedStruct {
    /// Field definitions.
    pub fields: Vec<FormatField>,
    /// Child columns (`columns.len() == fields.len()`).
    pub columns: Vec<DecodedColumn>,
    /// Explicit row count (preserves exact length for 0-field structs).
    pub row_count: usize,
}

impl fmt::Debug for DecodedStruct {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DecodedStruct")
            .field("fields_len", &self.fields.len())
            .field("row_count", &self.row_count)
            .finish()
    }
}

/// Typed flat values buffer (one variant per [`PhysicalType`], plus [`Self::Utf8Raw`] for single-pass
/// mini-block UTF-8 decoding).
#[derive(Clone, PartialEq)]
pub enum DecodedFlat {
    /// All-null column of `len` rows.
    Null(usize),
    /// Packed boolean values.
    Bool(Bitmap),
    /// 8-bit signed integers.
    Int8(Vec<i8>),
    /// 16-bit signed integers.
    Int16(Vec<i16>),
    /// 32-bit signed integers.
    Int32(Vec<i32>),
    /// 64-bit signed integers.
    Int64(Vec<i64>),
    /// 8-bit unsigned integers.
    UInt8(Vec<u8>),
    /// 16-bit unsigned integers.
    UInt16(Vec<u16>),
    /// 32-bit unsigned integers.
    UInt32(Vec<u32>),
    /// 64-bit unsigned integers.
    UInt64(Vec<u64>),
    /// IEEE-754 16-bit floats stored as raw `u16` bit patterns.
    Float16(Vec<u16>),
    /// IEEE-754 32-bit floats.
    Float32(Vec<f32>),
    /// IEEE-754 64-bit floats.
    Float64(Vec<f64>),
    /// Fixed-precision 128-bit decimals.
    Decimal128 {
        /// Unscaled 128-bit values.
        values: Vec<i128>,
        /// Precision (`1..=38`).
        precision: u8,
        /// Scale.
        scale: i8,
    },
    /// Fixed-precision 256-bit decimals (little-endian two's complement).
    Decimal256 {
        /// Unscaled 256-bit values.
        values: Vec<[u8; 32]>,
        /// Precision (`1..=76`).
        precision: u8,
        /// Scale.
        scale: i8,
    },
    /// Days since Unix epoch.
    Date32(Vec<i32>),
    /// Milliseconds since Unix epoch.
    Date64(Vec<i64>),
    /// Time of day (`Second` or `Millisecond`).
    Time32 {
        /// Values in `unit`.
        values: Vec<i32>,
        /// Time unit.
        unit: TimeUnit,
    },
    /// Time of day (`Microsecond` or `Nanosecond`).
    Time64 {
        /// Values in `unit`.
        values: Vec<i64>,
        /// Time unit.
        unit: TimeUnit,
    },
    /// Timestamps since Unix epoch.
    Timestamp {
        /// Values in `unit`.
        values: Vec<i64>,
        /// Time unit.
        unit: TimeUnit,
        /// Optional timezone string.
        tz: Option<String>,
    },
    /// Elapsed durations.
    Duration {
        /// Values in `unit`.
        values: Vec<i64>,
        /// Time unit.
        unit: TimeUnit,
    },
    /// Calendar intervals.
    Interval(Vec<Interval>),
    /// Raw unvalidated UTF-8 bytes emitted by mini-block decoders for single-pass validation at the consumer.
    Utf8Raw(RawUtf8Buffer),
    /// Validated UTF-8 (used by `FileDict` and public neutral callers after `validate_utf8`).
    Utf8(Utf8Buffer),
    /// Variable-width binary.
    Binary(BinaryBuffer),
    /// Fixed-width binary (`1..=MAX_FIXED_BINARY_WIDTH` bytes).
    FixedSizeBinary(FixedBinaryBuffer),
    /// Homogeneous list (`offsets.len() == len + 1`, `values.len() == *offsets.last() as usize`).
    List(Box<DecodedList>),
    /// Fixed-length homogeneous list (`values.len() == row_count * (len as usize)`).
    FixedSizeList {
        /// Element type.
        item_type: PhysicalType,
        /// Fixed number of elements per non-null row (`1..=MAX_FIXED_LIST_LEN`).
        len: u32,
        /// Child values column (`row_count * len` elements; may be `Flat`, `Const`, `Dict`, or `Rle`).
        values: Box<DecodedColumn>,
    },
    /// General typed map (`offsets.len() == row_count + 1`, `keys.len() == values.len() == *offsets.last() as usize`).
    ///
    /// For `Map<Utf8, Utf8, value_nullable = true>`, [`Self::MapUtf8`] is the single canonical variant.
    Map(Box<DecodedMap>),
    /// String-to-nullable-string maps (canonical representation for `Map<Utf8, Utf8, nullable = true>`).
    MapUtf8(Box<MapUtf8Buffer>),
    /// Struct column (`columns.len() == fields.len()`, every `col.len() == row_count`).
    Struct(Box<DecodedStruct>),
}

const _: () = assert!(size_of::<DecodedFlat>() <= 56);
const _: () = assert!(size_of::<DecodedColumn>() <= 96);

impl fmt::Debug for DecodedFlat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Null(len) => f.debug_struct("Null").field("len", len).finish(),
            Self::Bool(bm) => f.debug_struct("Bool").field("len", &bm.len()).finish(),
            Self::Int8(v) => f.debug_struct("Int8").field("len", &v.len()).finish(),
            Self::Int16(v) => f.debug_struct("Int16").field("len", &v.len()).finish(),
            Self::Int32(v) => f.debug_struct("Int32").field("len", &v.len()).finish(),
            Self::Int64(v) => f.debug_struct("Int64").field("len", &v.len()).finish(),
            Self::UInt8(v) => f.debug_struct("UInt8").field("len", &v.len()).finish(),
            Self::UInt16(v) => f.debug_struct("UInt16").field("len", &v.len()).finish(),
            Self::UInt32(v) => f.debug_struct("UInt32").field("len", &v.len()).finish(),
            Self::UInt64(v) => f.debug_struct("UInt64").field("len", &v.len()).finish(),
            Self::Float16(v) => f.debug_struct("Float16").field("len", &v.len()).finish(),
            Self::Float32(v) => f.debug_struct("Float32").field("len", &v.len()).finish(),
            Self::Float64(v) => f.debug_struct("Float64").field("len", &v.len()).finish(),
            Self::Decimal128 {
                values,
                precision,
                scale,
            } => f
                .debug_struct("Decimal128")
                .field("len", &values.len())
                .field("precision", precision)
                .field("scale", scale)
                .finish(),
            Self::Decimal256 {
                values,
                precision,
                scale,
            } => f
                .debug_struct("Decimal256")
                .field("len", &values.len())
                .field("precision", precision)
                .field("scale", scale)
                .finish(),
            Self::Date32(v) => f.debug_struct("Date32").field("len", &v.len()).finish(),
            Self::Date64(v) => f.debug_struct("Date64").field("len", &v.len()).finish(),
            Self::Time32 { values, unit } => f
                .debug_struct("Time32")
                .field("len", &values.len())
                .field("unit", unit)
                .finish(),
            Self::Time64 { values, unit } => f
                .debug_struct("Time64")
                .field("len", &values.len())
                .field("unit", unit)
                .finish(),
            Self::Timestamp { values, unit, tz } => f
                .debug_struct("Timestamp")
                .field("len", &values.len())
                .field("unit", unit)
                .field("tz", tz)
                .finish(),
            Self::Duration { values, unit } => f
                .debug_struct("Duration")
                .field("len", &values.len())
                .field("unit", unit)
                .finish(),
            Self::Interval(v) => f.debug_struct("Interval").field("len", &v.len()).finish(),
            Self::Utf8Raw(u) => f.debug_tuple("Utf8Raw").field(u).finish(),
            Self::Utf8(u) => f.debug_tuple("Utf8").field(u).finish(),
            Self::Binary(b) => f.debug_tuple("Binary").field(b).finish(),
            Self::FixedSizeBinary(v) => f.debug_tuple("FixedSizeBinary").field(v).finish(),
            Self::List(l) => f.debug_tuple("List").field(l).finish(),
            Self::FixedSizeList {
                item_type,
                len,
                values,
            } => f
                .debug_struct("FixedSizeList")
                .field("item_type", item_type)
                .field("list_len", len)
                .field("len", &self.len())
                .field("values", values)
                .finish(),
            Self::Map(m) => f.debug_tuple("Map").field(m).finish(),
            Self::MapUtf8(m) => f.debug_tuple("MapUtf8").field(m).finish(),
            Self::Struct(s) => f.debug_tuple("Struct").field(s).finish(),
        }
    }
}

impl DecodedFlat {
    /// Logical row count.
    #[inline(always)]
    pub fn len(&self) -> usize {
        match self {
            Self::Null(n) => *n,
            Self::Bool(bm) => bm.len(),
            Self::Int8(v) => v.len(),
            Self::Int16(v) => v.len(),
            Self::Int32(v) => v.len(),
            Self::Int64(v) => v.len(),
            Self::UInt8(v) => v.len(),
            Self::UInt16(v) => v.len(),
            Self::UInt32(v) => v.len(),
            Self::UInt64(v) => v.len(),
            Self::Float16(v) => v.len(),
            Self::Float32(v) => v.len(),
            Self::Float64(v) => v.len(),
            Self::Decimal128 { values, .. } => values.len(),
            Self::Decimal256 { values, .. } => values.len(),
            Self::Date32(v) => v.len(),
            Self::Date64(v) => v.len(),
            Self::Time32 { values, .. } => values.len(),
            Self::Time64 { values, .. } => values.len(),
            Self::Timestamp { values, .. } => values.len(),
            Self::Duration { values, .. } => values.len(),
            Self::Interval(v) => v.len(),
            Self::Utf8Raw(u) => u.len(),
            Self::Utf8(u) => u.len(),
            Self::Binary(b) => b.len(),
            Self::FixedSizeBinary(v) => v.len(),
            Self::List(l) => l.offsets.len().saturating_sub(1),
            Self::FixedSizeList { len, values, .. } => {
                if *len == 0 {
                    0
                } else {
                    values.len() / (*len as usize)
                }
            }
            Self::Map(m) => m.offsets.len().saturating_sub(1),
            Self::MapUtf8(m) => m.len(),
            Self::Struct(s) => s.row_count,
        }
    }

    /// True when `len() == 0`.
    #[inline(always)]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Zero-scan `(offsets, raw_bytes)` view for both [`Self::Utf8`] and [`Self::Utf8Raw`].
    pub fn as_utf8_raw_parts(&self) -> Option<(&[u32], &[u8])> {
        match self {
            Self::Utf8(u) => Some((u.offsets(), u.bytes().as_bytes())),
            Self::Utf8Raw(u) => Some((u.offsets(), u.bytes())),
            _ => None,
        }
    }

    fn data_type(&self) -> PhysicalType {
        match self {
            Self::Null(_) => PhysicalType::Null,
            Self::Bool(_) => PhysicalType::Bool,
            Self::Int8(_) => PhysicalType::Int8,
            Self::Int16(_) => PhysicalType::Int16,
            Self::Int32(_) => PhysicalType::Int32,
            Self::Int64(_) => PhysicalType::Int64,
            Self::UInt8(_) => PhysicalType::UInt8,
            Self::UInt16(_) => PhysicalType::UInt16,
            Self::UInt32(_) => PhysicalType::UInt32,
            Self::UInt64(_) => PhysicalType::UInt64,
            Self::Float16(_) => PhysicalType::Float16,
            Self::Float32(_) => PhysicalType::Float32,
            Self::Float64(_) => PhysicalType::Float64,
            Self::Decimal128 {
                precision, scale, ..
            } => PhysicalType::Decimal128 {
                precision: *precision,
                scale: *scale,
            },
            Self::Decimal256 {
                precision, scale, ..
            } => PhysicalType::Decimal256 {
                precision: *precision,
                scale: *scale,
            },
            Self::Date32(_) => PhysicalType::Date32,
            Self::Date64(_) => PhysicalType::Date64,
            Self::Time32 { unit, .. } => PhysicalType::Time32(*unit),
            Self::Time64 { unit, .. } => PhysicalType::Time64(*unit),
            Self::Timestamp { unit, tz, .. } => PhysicalType::Timestamp {
                unit: *unit,
                tz: tz.clone(),
            },
            Self::Duration { unit, .. } => PhysicalType::Duration(*unit),
            Self::Interval(_) => PhysicalType::Interval,
            Self::Utf8Raw(_) | Self::Utf8(_) => PhysicalType::Utf8,
            Self::Binary(_) => PhysicalType::Binary,
            Self::FixedSizeBinary(v) => PhysicalType::FixedSizeBinary(v.width()),
            Self::List(l) => PhysicalType::List(Box::new(l.item_type.clone())),
            Self::FixedSizeList { item_type, len, .. } => PhysicalType::FixedSizeList {
                item_type: Box::new(item_type.clone()),
                len: *len,
            },
            Self::Map(m) => PhysicalType::Map {
                key_type: Box::new(m.key_type.clone()),
                value_type: Box::new(m.value_type.clone()),
                value_nullable: m.value_nullable,
            },
            Self::MapUtf8(_) => PhysicalType::map_utf8(),
            Self::Struct(s) => PhysicalType::Struct(s.fields.clone()),
        }
    }

    /// Returns `true` if `self` has physical type `expected`, without heap allocations.
    pub(crate) fn matches_type(&self, expected: &PhysicalType) -> bool {
        match (self, expected) {
            (Self::Null(_), PhysicalType::Null)
            | (Self::Bool(_), PhysicalType::Bool)
            | (Self::Int8(_), PhysicalType::Int8)
            | (Self::Int16(_), PhysicalType::Int16)
            | (Self::Int32(_), PhysicalType::Int32)
            | (Self::Int64(_), PhysicalType::Int64)
            | (Self::UInt8(_), PhysicalType::UInt8)
            | (Self::UInt16(_), PhysicalType::UInt16)
            | (Self::UInt32(_), PhysicalType::UInt32)
            | (Self::UInt64(_), PhysicalType::UInt64)
            | (Self::Float16(_), PhysicalType::Float16)
            | (Self::Float32(_), PhysicalType::Float32)
            | (Self::Float64(_), PhysicalType::Float64)
            | (Self::Date32(_), PhysicalType::Date32)
            | (Self::Date64(_), PhysicalType::Date64)
            | (Self::Interval(_), PhysicalType::Interval)
            | (Self::Utf8Raw(_) | Self::Utf8(_), PhysicalType::Utf8)
            | (Self::Binary(_), PhysicalType::Binary) => true,
            (
                Self::Decimal128 {
                    precision: p1,
                    scale: s1,
                    ..
                },
                PhysicalType::Decimal128 {
                    precision: p2,
                    scale: s2,
                },
            )
            | (
                Self::Decimal256 {
                    precision: p1,
                    scale: s1,
                    ..
                },
                PhysicalType::Decimal256 {
                    precision: p2,
                    scale: s2,
                },
            ) => p1 == p2 && s1 == s2,
            (Self::Time32 { unit: u1, .. }, PhysicalType::Time32(u2))
            | (Self::Time64 { unit: u1, .. }, PhysicalType::Time64(u2))
            | (Self::Duration { unit: u1, .. }, PhysicalType::Duration(u2)) => u1 == u2,
            (
                Self::Timestamp {
                    unit: u1, tz: tz1, ..
                },
                PhysicalType::Timestamp { unit: u2, tz: tz2 },
            ) => u1 == u2 && tz1 == tz2,
            (Self::FixedSizeBinary(v), PhysicalType::FixedSizeBinary(w)) => v.width() == *w,
            (Self::List(l), PhysicalType::List(exp_item)) => l.item_type == *exp_item.as_ref(),
            (
                Self::FixedSizeList { item_type, len, .. },
                PhysicalType::FixedSizeList {
                    item_type: exp_item,
                    len: exp_len,
                },
            ) => len == exp_len && item_type == exp_item.as_ref(),
            (
                Self::Map(m),
                PhysicalType::Map {
                    key_type: exp_k,
                    value_type: exp_v,
                    value_nullable: exp_n,
                },
            ) => {
                m.value_nullable == *exp_n
                    && m.key_type == *exp_k.as_ref()
                    && m.value_type == *exp_v.as_ref()
            }
            (Self::MapUtf8(_), dt) => dt.is_map_utf8(),
            (Self::Struct(s), PhysicalType::Struct(exp_fields)) => &s.fields == exp_fields,
            _ => false,
        }
    }

    /// Validates this buffer's `PhysicalType` metadata in place without constructing a cloned `PhysicalType`.
    pub(crate) fn validate_type_in_place(&self, max_depth: usize) -> Result<(), FormatError> {
        let mut remaining_nodes = crate::format::MAX_PHYSICAL_COLUMNS;
        if remaining_nodes == 0 {
            return Err(FormatError::BoundsExceeded {
                reason: "schema type node count exceeds MAX_PHYSICAL_COLUMNS",
            });
        }
        remaining_nodes -= 1;
        match self {
            Self::Null(_)
            | Self::Bool(_)
            | Self::Int8(_)
            | Self::Int16(_)
            | Self::Int32(_)
            | Self::Int64(_)
            | Self::UInt8(_)
            | Self::UInt16(_)
            | Self::UInt32(_)
            | Self::UInt64(_)
            | Self::Float16(_)
            | Self::Float32(_)
            | Self::Float64(_)
            | Self::Date32(_)
            | Self::Date64(_)
            | Self::Duration { .. }
            | Self::Interval(_)
            | Self::Utf8Raw(_)
            | Self::Utf8(_)
            | Self::Binary(_) => Ok(()),
            Self::Decimal128 {
                precision, scale, ..
            } => {
                if *precision == 0 || *precision > crate::types::MAX_DECIMAL128_PRECISION {
                    return Err(FormatError::InvalidBatch {
                        reason: "decimal128 precision out of range (1..=38)",
                    });
                }
                if *scale < -(*precision as i8) || *scale > *precision as i8 {
                    return Err(FormatError::InvalidBatch {
                        reason: "decimal128 scale out of valid range for precision",
                    });
                }
                Ok(())
            }
            Self::Decimal256 {
                precision, scale, ..
            } => {
                if *precision == 0 || *precision > crate::types::MAX_DECIMAL256_PRECISION {
                    return Err(FormatError::InvalidBatch {
                        reason: "decimal256 precision out of range (1..=76)",
                    });
                }
                if *scale < -(*precision as i8) || *scale > *precision as i8 {
                    return Err(FormatError::InvalidBatch {
                        reason: "decimal256 scale out of valid range for precision",
                    });
                }
                Ok(())
            }
            Self::Time32 { unit, .. } => {
                if !matches!(unit, TimeUnit::Second | TimeUnit::Millisecond) {
                    return Err(FormatError::InvalidBatch {
                        reason: "Time32 unit must be Second or Millisecond",
                    });
                }
                Ok(())
            }
            Self::Time64 { unit, .. } => {
                if !matches!(unit, TimeUnit::Microsecond | TimeUnit::Nanosecond) {
                    return Err(FormatError::InvalidBatch {
                        reason: "Time64 unit must be Microsecond or Nanosecond",
                    });
                }
                Ok(())
            }
            Self::Timestamp { tz: Some(tz), .. } => {
                if tz.is_empty() || tz.len() > crate::types::MAX_TZ_BYTES {
                    return Err(FormatError::InvalidBatch {
                        reason: "timestamp timezone must be 1..=256 UTF-8 bytes",
                    });
                }
                Ok(())
            }
            Self::Timestamp { tz: None, .. } => Ok(()),
            Self::FixedSizeBinary(v) => {
                let width = v.width();
                if width == 0 || width > MAX_FIXED_BINARY_WIDTH {
                    return Err(FormatError::InvalidBatch {
                        reason: "FixedSizeBinary width out of range (1..=65536)",
                    });
                }
                Ok(())
            }
            Self::MapUtf8(_) => {
                if max_depth == 0 {
                    return Err(FormatError::InvalidBatch {
                        reason: "exceeded maximum nesting depth",
                    });
                }
                Ok(())
            }
            Self::List(l) => {
                if max_depth == 0 {
                    return Err(FormatError::InvalidBatch {
                        reason: "exceeded maximum nesting depth",
                    });
                }
                l.item_type
                    .validate_with_budget(max_depth - 1, &mut remaining_nodes)
            }
            Self::FixedSizeList { item_type, len, .. } => {
                if *len == 0 || *len > MAX_FIXED_LIST_LEN {
                    return Err(FormatError::InvalidBatch {
                        reason: "FixedSizeList length out of range (1..=65536)",
                    });
                }
                if max_depth == 0 {
                    return Err(FormatError::InvalidBatch {
                        reason: "exceeded maximum nesting depth",
                    });
                }
                item_type.validate_with_budget(max_depth - 1, &mut remaining_nodes)
            }
            Self::Map(m) => {
                if max_depth == 0 {
                    return Err(FormatError::InvalidBatch {
                        reason: "exceeded maximum nesting depth",
                    });
                }
                m.key_type
                    .validate_with_budget(max_depth - 1, &mut remaining_nodes)?;
                m.value_type
                    .validate_with_budget(max_depth - 1, &mut remaining_nodes)
            }
            Self::Struct(s) => {
                if max_depth == 0 {
                    return Err(FormatError::InvalidBatch {
                        reason: "exceeded maximum nesting depth",
                    });
                }
                let mut seen_names = std::collections::HashSet::with_capacity(s.fields.len());
                for f in &s.fields {
                    if f.name.is_empty() {
                        return Err(FormatError::InvalidBatch {
                            reason: "struct field name cannot be empty",
                        });
                    }
                    if !seen_names.insert(f.name.as_str()) {
                        return Err(FormatError::InvalidBatch {
                            reason: "duplicate struct field name",
                        });
                    }
                    f.data_type
                        .validate_with_budget(max_depth - 1, &mut remaining_nodes)?;
                }
                Ok(())
            }
        }
    }

    fn empty(dt: &PhysicalType) -> Self {
        match dt {
            PhysicalType::Null => Self::Null(0),
            PhysicalType::Bool => Self::Bool(Bitmap::new_zeroed(0)),
            PhysicalType::Int8 => Self::Int8(Vec::new()),
            PhysicalType::Int16 => Self::Int16(Vec::new()),
            PhysicalType::Int32 => Self::Int32(Vec::new()),
            PhysicalType::Int64 => Self::Int64(Vec::new()),
            PhysicalType::UInt8 => Self::UInt8(Vec::new()),
            PhysicalType::UInt16 => Self::UInt16(Vec::new()),
            PhysicalType::UInt32 => Self::UInt32(Vec::new()),
            PhysicalType::UInt64 => Self::UInt64(Vec::new()),
            PhysicalType::Float16 => Self::Float16(Vec::new()),
            PhysicalType::Float32 => Self::Float32(Vec::new()),
            PhysicalType::Float64 => Self::Float64(Vec::new()),
            PhysicalType::Decimal128 { precision, scale } => Self::Decimal128 {
                values: Vec::new(),
                precision: *precision,
                scale: *scale,
            },
            PhysicalType::Decimal256 { precision, scale } => Self::Decimal256 {
                values: Vec::new(),
                precision: *precision,
                scale: *scale,
            },
            PhysicalType::Date32 => Self::Date32(Vec::new()),
            PhysicalType::Date64 => Self::Date64(Vec::new()),
            PhysicalType::Time32(unit) => Self::Time32 {
                values: Vec::new(),
                unit: *unit,
            },
            PhysicalType::Time64(unit) => Self::Time64 {
                values: Vec::new(),
                unit: *unit,
            },
            PhysicalType::Timestamp { unit, tz } => Self::Timestamp {
                values: Vec::new(),
                unit: *unit,
                tz: tz.clone(),
            },
            PhysicalType::Duration(unit) => Self::Duration {
                values: Vec::new(),
                unit: *unit,
            },
            PhysicalType::Interval => Self::Interval(Vec::new()),
            PhysicalType::Utf8 => Self::Utf8(Utf8Buffer::empty()),
            PhysicalType::Binary => Self::Binary(BinaryBuffer::empty()),
            PhysicalType::FixedSizeBinary(width) => Self::FixedSizeBinary(FixedBinaryBuffer {
                width: *width,
                bytes: Vec::new(),
            }),
            PhysicalType::List(inner) => Self::List(Box::new(DecodedList {
                item_type: (**inner).clone(),
                offsets: vec![0],
                values: Box::new(DecodedColumn::Flat(DecodedFlatColumn::empty(inner))),
            })),
            PhysicalType::FixedSizeList { item_type, len } => Self::FixedSizeList {
                item_type: (**item_type).clone(),
                len: *len,
                values: Box::new(DecodedColumn::Flat(DecodedFlatColumn::empty(item_type))),
            },
            PhysicalType::Map {
                key_type,
                value_type,
                value_nullable,
            } => {
                if dt.is_map_utf8() {
                    Self::MapUtf8(Box::new(MapUtf8Buffer::empty()))
                } else {
                    Self::Map(Box::new(DecodedMap {
                        key_type: (**key_type).clone(),
                        value_type: (**value_type).clone(),
                        value_nullable: *value_nullable,
                        offsets: vec![0],
                        keys: Box::new(DecodedColumn::Flat(DecodedFlatColumn::empty(key_type))),
                        values: Box::new(DecodedColumn::Flat(DecodedFlatColumn::empty(value_type))),
                    }))
                }
            }
            PhysicalType::Struct(fields) => Self::Struct(Box::new(DecodedStruct {
                fields: fields.clone(),
                columns: fields
                    .iter()
                    .map(|f| DecodedColumn::Flat(DecodedFlatColumn::empty(&f.data_type)))
                    .collect(),
                row_count: 0,
            })),
        }
    }

    fn memory_bytes(&self) -> usize {
        match self {
            Self::Null(_) => 0,
            Self::Bool(bm) => bm.memory_bytes(),
            Self::Int8(v) => v.len(),
            Self::Int16(v) => v.len() * 2,
            Self::Int32(v) => v.len() * 4,
            Self::Int64(v) => v.len() * 8,
            Self::UInt8(v) => v.len(),
            Self::UInt16(v) => v.len() * 2,
            Self::UInt32(v) => v.len() * 4,
            Self::UInt64(v) => v.len() * 8,
            Self::Float16(v) => v.len() * 2,
            Self::Float32(v) => v.len() * 4,
            Self::Float64(v) => v.len() * 8,
            Self::Decimal128 { values, .. } => values.len() * 16,
            Self::Decimal256 { values, .. } => values.len() * 32,
            Self::Date32(v) => v.len() * 4,
            Self::Date64(v) => v.len() * 8,
            Self::Time32 { values, .. } => values.len() * 4,
            Self::Time64 { values, .. } => values.len() * 8,
            Self::Timestamp { values, tz, .. } => {
                values.len() * 8 + tz.as_ref().map_or(0, String::len)
            }
            Self::Duration { values, .. } => values.len() * 8,
            Self::Interval(v) => v.len() * size_of::<Interval>(),
            Self::Utf8Raw(u) => u.memory_bytes(),
            Self::Utf8(u) => u.memory_bytes(),
            Self::Binary(b) => b.memory_bytes(),
            Self::FixedSizeBinary(v) => v.memory_bytes(),
            Self::List(l) => l.offsets.len() * 4 + l.values.memory_bytes(),
            Self::FixedSizeList { values, .. } => values.memory_bytes(),
            Self::Map(m) => m.offsets.len() * 4 + m.keys.memory_bytes() + m.values.memory_bytes(),
            Self::MapUtf8(m) => m.memory_bytes(),
            Self::Struct(s) => s.columns.iter().map(DecodedColumn::memory_bytes).sum(),
        }
    }
}

/// Uncompressed column with an optional validity bitmap (`1` = valid, `0` = null).
#[derive(Clone, PartialEq)]
pub struct DecodedFlatColumn {
    data: DecodedFlat,
    nulls: Option<Bitmap>,
}

impl fmt::Debug for DecodedFlatColumn {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DecodedFlatColumn")
            .field("data", &self.data)
            .field("has_nulls", &self.has_nulls())
            .finish()
    }
}

impl DecodedFlatColumn {
    /// Validates all container invariants (`Decimal128`/`256` precision/scale, `FixedSizeBinary`
    /// widths, `Time32`/`Time64` units, `Timestamp` tz, `List` offsets/child type/nesting depth,
    /// `nulls` length) and normalizes all-ones `nulls` and `DecodedFlat::Null` to `nulls: None`.
    pub fn try_new(data: DecodedFlat, nulls: Option<Bitmap>) -> Result<Self, FormatError> {
        data.validate_type_in_place(MAX_NESTING_DEPTH)?;
        match &data {
            DecodedFlat::List(l) => {
                validate_offsets(&l.offsets, l.values.len())?;
                if !l.values.matches_type(&l.item_type) {
                    return Err(FormatError::InvalidBatch {
                        reason: "list child column type does not match item_type",
                    });
                }
                l.values.validate_with_depth(MAX_NESTING_DEPTH - 1)?;
            }
            DecodedFlat::FixedSizeList {
                item_type,
                len,
                values,
            } => {
                if *len == 0 || *len > MAX_FIXED_LIST_LEN {
                    return Err(FormatError::InvalidBatch {
                        reason: "FixedSizeList length out of range (1..=65536)",
                    });
                }
                if !values.matches_type(item_type) {
                    return Err(FormatError::InvalidBatch {
                        reason: "fixed size list child column type does not match item_type",
                    });
                }
                if !values.len().is_multiple_of(*len as usize) {
                    return Err(FormatError::InvalidBatch {
                        reason: "fixed size list child column length is not a multiple of len",
                    });
                }
                checked_u32(
                    values.len(),
                    "fixed size list child length exceeds u32::MAX",
                )?;
                values.validate_with_depth(MAX_NESTING_DEPTH - 1)?;
            }
            DecodedFlat::Map(m) => {
                if m.value_nullable
                    && m.key_type == PhysicalType::Utf8
                    && m.value_type == PhysicalType::Utf8
                {
                    return Err(FormatError::InvalidBatch {
                        reason: "use DecodedFlat::MapUtf8 for Map<Utf8, Utf8, nullable>",
                    });
                }
                validate_offsets(&m.offsets, m.keys.len())?;
                if m.keys.len() != m.values.len() {
                    return Err(FormatError::InvalidBatch {
                        reason: "map keys and values length mismatch",
                    });
                }
                if !m.keys.matches_type(&m.key_type) {
                    return Err(FormatError::InvalidBatch {
                        reason: "map keys column type does not match key_type",
                    });
                }
                if !m.values.matches_type(&m.value_type) {
                    return Err(FormatError::InvalidBatch {
                        reason: "map values column type does not match value_type",
                    });
                }
                if m.keys.has_nulls() {
                    return Err(FormatError::InvalidBatch {
                        reason: "map keys cannot contain nulls",
                    });
                }
                if !m.value_nullable && m.values.has_nulls() {
                    return Err(FormatError::InvalidBatch {
                        reason: "non-nullable map values cannot contain nulls",
                    });
                }
                m.keys.validate_with_depth(MAX_NESTING_DEPTH - 1)?;
                m.values.validate_with_depth(MAX_NESTING_DEPTH - 1)?;
            }
            DecodedFlat::Struct(s) => {
                if s.columns.len() != s.fields.len() {
                    return Err(FormatError::InvalidBatch {
                        reason: "struct columns length does not match fields length",
                    });
                }
                if let Some(bm) = &nulls
                    && bm.len() != s.row_count
                {
                    return Err(FormatError::InvalidBatch {
                        reason: "nulls bitmap length mismatch",
                    });
                }
                for (f, col) in s.fields.iter().zip(&s.columns) {
                    if col.len() != s.row_count {
                        return Err(FormatError::InvalidBatch {
                            reason: "struct child column length does not match row_count",
                        });
                    }
                    if !col.matches_type(&f.data_type) {
                        return Err(FormatError::InvalidBatch {
                            reason: "struct child column type does not match field data_type",
                        });
                    }
                    col.validate_with_depth(MAX_NESTING_DEPTH - 1)?;
                    if !f.nullable && col.has_nulls() {
                        let active_null = match nulls.as_ref() {
                            None => true,
                            Some(bm) => bm.iter_ones().any(|r| col.is_null(r)),
                        };
                        if active_null {
                            return Err(FormatError::InvalidBatch {
                                reason: "non-nullable struct child field has null on active row",
                            });
                        }
                    }
                }
            }
            _ => {}
        }
        let len = data.len();
        let normalized_nulls = if matches!(data, DecodedFlat::Null(_)) {
            if let Some(bm) = nulls
                && bm.len() != len
            {
                return Err(FormatError::InvalidBatch {
                    reason: "nulls bitmap length mismatch",
                });
            }
            None
        } else {
            normalize_nulls(nulls, len)?
        };
        Ok(Self {
            data,
            nulls: normalized_nulls,
        })
    }

    /// Empty flat column (0 rows) for `dt`.
    pub fn empty(dt: &PhysicalType) -> Self {
        Self {
            data: DecodedFlat::empty(dt),
            nulls: None,
        }
    }

    /// All-null flat column of `len` rows; normalizes `len == 0` and `PhysicalType::Null` to
    /// `nulls: None` so `try_all_nulls(dt, 0)? == empty(dt)`.
    ///
    /// Returns `FormatError::BoundsExceeded` if the logical materialized byte size overflows or
    /// exceeds `MAX_BATCH_DECODED_BYTES`.
    pub fn try_all_nulls(dt: &PhysicalType, len: usize) -> Result<Self, FormatError> {
        if len == 0 {
            return Ok(Self::empty(dt));
        }
        dt.validate(MAX_NESTING_DEPTH)?;
        if matches!(dt, PhysicalType::Null) {
            return Ok(Self {
                data: DecodedFlat::Null(len),
                nulls: None,
            });
        }
        check_fixed_size_list_null_bounds(dt, len)?;
        let data_bytes = logical_flat_data_bytes(dt, len)?;
        let nulls_bytes = len.div_ceil(64) * 8;
        check_max_batch_decoded_bytes(bounds_add(data_bytes, nulls_bytes)?)?;
        let data = match dt {
            PhysicalType::Null => DecodedFlat::Null(len),
            PhysicalType::Bool => DecodedFlat::Bool(Bitmap::new_zeroed(len)),
            PhysicalType::Int8 => DecodedFlat::Int8(vec![0; len]),
            PhysicalType::Int16 => DecodedFlat::Int16(vec![0; len]),
            PhysicalType::Int32 => DecodedFlat::Int32(vec![0; len]),
            PhysicalType::Int64 => DecodedFlat::Int64(vec![0; len]),
            PhysicalType::UInt8 => DecodedFlat::UInt8(vec![0; len]),
            PhysicalType::UInt16 => DecodedFlat::UInt16(vec![0; len]),
            PhysicalType::UInt32 => DecodedFlat::UInt32(vec![0; len]),
            PhysicalType::UInt64 => DecodedFlat::UInt64(vec![0; len]),
            PhysicalType::Float16 => DecodedFlat::Float16(vec![0; len]),
            PhysicalType::Float32 => DecodedFlat::Float32(vec![0.0; len]),
            PhysicalType::Float64 => DecodedFlat::Float64(vec![0.0; len]),
            PhysicalType::Decimal128 { precision, scale } => DecodedFlat::Decimal128 {
                values: vec![0; len],
                precision: *precision,
                scale: *scale,
            },
            PhysicalType::Decimal256 { precision, scale } => DecodedFlat::Decimal256 {
                values: vec![[0u8; 32]; len],
                precision: *precision,
                scale: *scale,
            },
            PhysicalType::Date32 => DecodedFlat::Date32(vec![0; len]),
            PhysicalType::Date64 => DecodedFlat::Date64(vec![0; len]),
            PhysicalType::Time32(unit) => DecodedFlat::Time32 {
                values: vec![0; len],
                unit: *unit,
            },
            PhysicalType::Time64(unit) => DecodedFlat::Time64 {
                values: vec![0; len],
                unit: *unit,
            },
            PhysicalType::Timestamp { unit, tz } => DecodedFlat::Timestamp {
                values: vec![0; len],
                unit: *unit,
                tz: tz.clone(),
            },
            PhysicalType::Duration(unit) => DecodedFlat::Duration {
                values: vec![0; len],
                unit: *unit,
            },
            PhysicalType::Interval => DecodedFlat::Interval(vec![Interval::default(); len]),
            PhysicalType::Utf8 => DecodedFlat::Utf8(Utf8Buffer {
                offsets: vec![0; len + 1],
                bytes: String::new(),
            }),
            PhysicalType::Binary => DecodedFlat::Binary(BinaryBuffer {
                offsets: vec![0; len + 1],
                bytes: Vec::new(),
            }),
            PhysicalType::FixedSizeBinary(width) => {
                DecodedFlat::FixedSizeBinary(FixedBinaryBuffer {
                    width: *width,
                    bytes: vec![0; data_bytes],
                })
            }
            PhysicalType::List(inner) => DecodedFlat::List(Box::new(DecodedList {
                item_type: (**inner).clone(),
                offsets: vec![0; len + 1],
                values: Box::new(DecodedColumn::Flat(Self::empty(inner))),
            })),
            PhysicalType::FixedSizeList {
                item_type,
                len: list_len,
            } => {
                let child_len = bounds_mul(len, *list_len as usize)?;
                DecodedFlat::FixedSizeList {
                    item_type: (**item_type).clone(),
                    len: *list_len,
                    values: Box::new(DecodedColumn::Const {
                        value: ScalarValue::Null((**item_type).clone()),
                        len: child_len,
                    }),
                }
            }
            PhysicalType::Map {
                key_type,
                value_type,
                value_nullable,
            } => {
                if dt.is_map_utf8() {
                    DecodedFlat::MapUtf8(Box::new(MapUtf8Buffer {
                        offsets: vec![0; len + 1],
                        keys: RawUtf8Buffer::empty(),
                        values: RawUtf8Buffer::empty(),
                        value_nulls: None,
                    }))
                } else {
                    DecodedFlat::Map(Box::new(DecodedMap {
                        key_type: (**key_type).clone(),
                        value_type: (**value_type).clone(),
                        value_nullable: *value_nullable,
                        offsets: vec![0; len + 1],
                        keys: Box::new(DecodedColumn::Flat(Self::empty(key_type))),
                        values: Box::new(DecodedColumn::Flat(Self::empty(value_type))),
                    }))
                }
            }
            PhysicalType::Struct(fields) => DecodedFlat::Struct(Box::new(DecodedStruct {
                fields: fields.clone(),
                columns: fields
                    .iter()
                    .map(|f| DecodedColumn::Const {
                        value: ScalarValue::Null(f.data_type.clone()),
                        len,
                    })
                    .collect(),
                row_count: len,
            })),
        };
        Ok(Self {
            data,
            nulls: Some(Bitmap::new_zeroed(len)),
        })
    }

    fn validate_with_depth(&self, max_depth: usize) -> Result<(), FormatError> {
        self.data.validate_type_in_place(max_depth)?;
        match &self.data {
            DecodedFlat::List(l) => {
                if max_depth == 0 {
                    return Err(FormatError::InvalidBatch {
                        reason: "exceeded maximum nesting depth",
                    });
                }
                l.values.validate_with_depth(max_depth - 1)?;
            }
            DecodedFlat::FixedSizeList { values, .. } => {
                if max_depth == 0 {
                    return Err(FormatError::InvalidBatch {
                        reason: "exceeded maximum nesting depth",
                    });
                }
                values.validate_with_depth(max_depth - 1)?;
            }
            DecodedFlat::Map(m) => {
                if max_depth == 0 {
                    return Err(FormatError::InvalidBatch {
                        reason: "exceeded maximum nesting depth",
                    });
                }
                m.keys.validate_with_depth(max_depth - 1)?;
                m.values.validate_with_depth(max_depth - 1)?;
            }
            DecodedFlat::Struct(s) => {
                if max_depth == 0 {
                    return Err(FormatError::InvalidBatch {
                        reason: "exceeded maximum nesting depth",
                    });
                }
                for col in &s.columns {
                    col.validate_with_depth(max_depth - 1)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Underlying flat values buffer.
    #[inline(always)]
    pub fn data(&self) -> &DecodedFlat {
        &self.data
    }

    /// Optional validity bitmap (`1` = valid, `0` = null).
    #[inline(always)]
    pub fn nulls(&self) -> Option<&Bitmap> {
        self.nulls.as_ref()
    }

    /// Row count.
    #[inline(always)]
    pub fn len(&self) -> usize {
        self.data.len()
    }

    /// True when `len() == 0`.
    #[inline(always)]
    pub fn is_empty(&self) -> bool {
        self.data.is_empty()
    }

    /// True if at least one row in `0..len` is null.
    #[inline(always)]
    pub fn has_nulls(&self) -> bool {
        if matches!(self.data, DecodedFlat::Null(n) if n > 0) {
            return true;
        }
        self.nulls.as_ref().is_some_and(|bm| !bm.all_ones())
    }

    /// True iff `row < self.len()` and that row is null.
    #[inline(always)]
    pub fn is_null(&self, row: usize) -> bool {
        if row >= self.len() {
            return false;
        }
        if matches!(self.data, DecodedFlat::Null(_)) {
            return true;
        }
        self.nulls.as_ref().is_some_and(|bm| !bm.get(row))
    }

    /// Concrete [`PhysicalType`].
    pub fn data_type(&self) -> PhysicalType {
        self.data.data_type()
    }

    /// Returns `true` if this column has physical type `expected`, without heap allocations.
    pub(crate) fn matches_type(&self, expected: &PhysicalType) -> bool {
        self.data.matches_type(expected)
    }

    /// Deterministic logical heap bytes.
    pub fn memory_bytes(&self) -> usize {
        self.data.memory_bytes() + self.nulls.as_ref().map_or(0, Bitmap::memory_bytes)
    }

    /// Slices `offset..offset + len`.
    pub fn slice(&self, offset: usize, len: usize) -> Result<Self, FormatError> {
        if offset.checked_add(len).is_none_or(|end| end > self.len()) {
            return Err(FormatError::InvalidBatch {
                reason: "flat column slice out of bounds",
            });
        }
        let data = match &self.data {
            DecodedFlat::Null(_) => DecodedFlat::Null(len),
            DecodedFlat::Bool(bm) => DecodedFlat::Bool(bm.slice(offset, len)?),
            DecodedFlat::Int8(v) => DecodedFlat::Int8(v[offset..offset + len].to_vec()),
            DecodedFlat::Int16(v) => DecodedFlat::Int16(v[offset..offset + len].to_vec()),
            DecodedFlat::Int32(v) => DecodedFlat::Int32(v[offset..offset + len].to_vec()),
            DecodedFlat::Int64(v) => DecodedFlat::Int64(v[offset..offset + len].to_vec()),
            DecodedFlat::UInt8(v) => DecodedFlat::UInt8(v[offset..offset + len].to_vec()),
            DecodedFlat::UInt16(v) => DecodedFlat::UInt16(v[offset..offset + len].to_vec()),
            DecodedFlat::UInt32(v) => DecodedFlat::UInt32(v[offset..offset + len].to_vec()),
            DecodedFlat::UInt64(v) => DecodedFlat::UInt64(v[offset..offset + len].to_vec()),
            DecodedFlat::Float16(v) => DecodedFlat::Float16(v[offset..offset + len].to_vec()),
            DecodedFlat::Float32(v) => DecodedFlat::Float32(v[offset..offset + len].to_vec()),
            DecodedFlat::Float64(v) => DecodedFlat::Float64(v[offset..offset + len].to_vec()),
            DecodedFlat::Decimal128 {
                values,
                precision,
                scale,
            } => DecodedFlat::Decimal128 {
                values: values[offset..offset + len].to_vec(),
                precision: *precision,
                scale: *scale,
            },
            DecodedFlat::Decimal256 {
                values,
                precision,
                scale,
            } => DecodedFlat::Decimal256 {
                values: values[offset..offset + len].to_vec(),
                precision: *precision,
                scale: *scale,
            },
            DecodedFlat::Date32(v) => DecodedFlat::Date32(v[offset..offset + len].to_vec()),
            DecodedFlat::Date64(v) => DecodedFlat::Date64(v[offset..offset + len].to_vec()),
            DecodedFlat::Time32 { values, unit } => DecodedFlat::Time32 {
                values: values[offset..offset + len].to_vec(),
                unit: *unit,
            },
            DecodedFlat::Time64 { values, unit } => DecodedFlat::Time64 {
                values: values[offset..offset + len].to_vec(),
                unit: *unit,
            },
            DecodedFlat::Timestamp { values, unit, tz } => DecodedFlat::Timestamp {
                values: values[offset..offset + len].to_vec(),
                unit: *unit,
                tz: tz.clone(),
            },
            DecodedFlat::Duration { values, unit } => DecodedFlat::Duration {
                values: values[offset..offset + len].to_vec(),
                unit: *unit,
            },
            DecodedFlat::Interval(v) => DecodedFlat::Interval(v[offset..offset + len].to_vec()),
            DecodedFlat::Utf8Raw(u) => DecodedFlat::Utf8Raw(u.slice(offset, len)?),
            DecodedFlat::Utf8(u) => DecodedFlat::Utf8(u.slice(offset, len)?),
            DecodedFlat::Binary(b) => DecodedFlat::Binary(b.slice(offset, len)?),
            DecodedFlat::FixedSizeBinary(v) => DecodedFlat::FixedSizeBinary(v.slice(offset, len)?),
            DecodedFlat::List(l) => {
                let base = l.offsets[offset];
                let child_start = base as usize;
                let child_end = l.offsets[offset + len] as usize;
                let new_values = l.values.slice(child_start, child_end - child_start)?;
                let new_offsets = l.offsets[offset..=offset + len]
                    .iter()
                    .map(|&o| o - base)
                    .collect();
                DecodedFlat::List(Box::new(DecodedList {
                    item_type: l.item_type.clone(),
                    offsets: new_offsets,
                    values: Box::new(new_values),
                }))
            }
            DecodedFlat::FixedSizeList {
                item_type,
                len: list_len,
                values,
            } => {
                let stride = *list_len as usize;
                let child_start = offset * stride;
                let child_len = len * stride;
                let new_values = values.slice(child_start, child_len)?;
                DecodedFlat::FixedSizeList {
                    item_type: item_type.clone(),
                    len: *list_len,
                    values: Box::new(new_values),
                }
            }
            DecodedFlat::Map(m) => {
                let base = m.offsets[offset];
                let child_start = base as usize;
                let child_end = m.offsets[offset + len] as usize;
                let new_keys = m.keys.slice(child_start, child_end - child_start)?;
                let new_values = m.values.slice(child_start, child_end - child_start)?;
                let new_offsets = m.offsets[offset..=offset + len]
                    .iter()
                    .map(|&o| o - base)
                    .collect();
                DecodedFlat::Map(Box::new(DecodedMap {
                    key_type: m.key_type.clone(),
                    value_type: m.value_type.clone(),
                    value_nullable: m.value_nullable,
                    offsets: new_offsets,
                    keys: Box::new(new_keys),
                    values: Box::new(new_values),
                }))
            }
            DecodedFlat::MapUtf8(m) => DecodedFlat::MapUtf8(Box::new(m.slice(offset, len)?)),
            DecodedFlat::Struct(s) => {
                let new_cols = s
                    .columns
                    .iter()
                    .map(|c| c.slice(offset, len))
                    .collect::<Result<Vec<_>, _>>()?;
                DecodedFlat::Struct(Box::new(DecodedStruct {
                    fields: s.fields.clone(),
                    columns: new_cols,
                    row_count: len,
                }))
            }
        };
        let nulls = slice_optional_bitmap(self.nulls.as_ref(), offset, len)?;
        Ok(Self { data, nulls })
    }

    /// Snapshots `budget.size()`, pre-checks estimated output bytes BEFORE allocating,
    /// rolls back via `shrink` on any error, and reconciles to exact `out.memory_bytes()` on `Ok`.
    pub fn take(
        &self,
        indices: &[u32],
        budget: Option<&mut dyn MemoryBudget>,
    ) -> Result<Self, FormatError> {
        self.take_with_mask(indices, None, budget)
    }

    pub(crate) fn take_with_mask<B: MemoryBudget + ?Sized>(
        &self,
        indices: &[u32],
        valid_mask: Option<&Bitmap>,
        mut budget: Option<&mut B>,
    ) -> Result<Self, FormatError> {
        let before = budget.as_ref().map_or(0, |b| b.size());
        match self.take_with_mask_inner(indices, valid_mask, budget.as_deref_mut(), before) {
            Ok(out) => {
                reconcile_budget(budget, before, out.memory_bytes())?;
                Ok(out)
            }
            Err(err) => {
                rollback_budget(budget, before);
                Err(err)
            }
        }
    }

    fn take_with_mask_inner<B: MemoryBudget + ?Sized>(
        &self,
        indices: &[u32],
        valid_mask: Option<&Bitmap>,
        mut budget: Option<&mut B>,
        before: usize,
    ) -> Result<Self, FormatError> {
        if let Some(mask) = valid_mask
            && mask.len() != indices.len()
        {
            return Err(FormatError::InvalidBatch {
                reason: "take null_mask length mismatch",
            });
        }

        let src_len = self.len();
        let src_nulls = self.nulls.as_ref();

        let any_null = match (valid_mask, src_nulls) {
            (None, None) => {
                if indices.iter().any(|&idx| (idx as usize) >= src_len) {
                    return Err(FormatError::InvalidBatch {
                        reason: "take index out of bounds",
                    });
                }
                if matches!(self.data, DecodedFlat::Null(_)) {
                    return Ok(Self {
                        data: DecodedFlat::Null(indices.len()),
                        nulls: None,
                    });
                }
                false
            }
            _ => {
                let mut any_null = false;
                for (out_pos, &idx) in indices.iter().enumerate() {
                    if valid_mask.is_some_and(|m| !m.get(out_pos)) {
                        any_null = true;
                    } else {
                        let row = idx as usize;
                        if row >= src_len {
                            return Err(FormatError::InvalidBatch {
                                reason: "take index out of bounds",
                            });
                        }
                        if src_nulls.is_some_and(|bm| !bm.get(row)) {
                            any_null = true;
                        }
                    }
                }
                if matches!(self.data, DecodedFlat::Null(_)) {
                    return Ok(Self {
                        data: DecodedFlat::Null(indices.len()),
                        nulls: None,
                    });
                }
                any_null
            }
        };

        let nulls_bytes = if any_null {
            indices.len().div_ceil(64) * 8
        } else {
            0
        };
        let out_nulls = if any_null {
            reconcile_budget(budget.as_deref_mut(), before, nulls_bytes)?;
            let mut out_valid = Bitmap::new_ones(indices.len());
            for (out_pos, &idx) in indices.iter().enumerate() {
                if valid_mask.is_some_and(|m| !m.get(out_pos))
                    || src_nulls.is_some_and(|bm| !bm.get(idx as usize))
                {
                    let _ = out_valid.set(out_pos, false);
                }
            }
            Some(out_valid)
        } else {
            None
        };

        let data = match &self.data {
            DecodedFlat::Null(_) => {
                return Ok(Self {
                    data: DecodedFlat::Null(indices.len()),
                    nulls: None,
                });
            }
            DecodedFlat::Bool(src) => {
                let out_bytes = checked_add_bytes(
                    indices.len().div_ceil(64) * 8,
                    nulls_bytes,
                    "bool take byte size overflow",
                )?;
                reconcile_budget(budget.as_deref_mut(), before, out_bytes)?;
                let mut bm = Bitmap::new_zeroed(indices.len());
                match out_nulls.as_ref() {
                    None => {
                        for (out_pos, &idx) in indices.iter().enumerate() {
                            if src.get(idx as usize) {
                                let _ = bm.set(out_pos, true);
                            }
                        }
                    }
                    Some(mask) => {
                        for (out_pos, &idx) in indices.iter().enumerate() {
                            if mask.get(out_pos) && src.get(idx as usize) {
                                let _ = bm.set(out_pos, true);
                            }
                        }
                    }
                }
                DecodedFlat::Bool(bm)
            }
            DecodedFlat::Int8(src) => {
                let out_bytes = fixed_take_bytes(indices.len(), 1, nulls_bytes)?;
                reconcile_budget(budget.as_deref_mut(), before, out_bytes)?;
                DecodedFlat::Int8(gather_fixed(src, indices, out_nulls.as_ref(), 0))
            }
            DecodedFlat::Int16(src) => {
                let out_bytes = fixed_take_bytes(indices.len(), 2, nulls_bytes)?;
                reconcile_budget(budget.as_deref_mut(), before, out_bytes)?;
                DecodedFlat::Int16(gather_fixed(src, indices, out_nulls.as_ref(), 0))
            }
            DecodedFlat::Int32(src) => {
                let out_bytes = fixed_take_bytes(indices.len(), 4, nulls_bytes)?;
                reconcile_budget(budget.as_deref_mut(), before, out_bytes)?;
                DecodedFlat::Int32(gather_fixed(src, indices, out_nulls.as_ref(), 0))
            }
            DecodedFlat::Int64(src) => {
                let out_bytes = fixed_take_bytes(indices.len(), 8, nulls_bytes)?;
                reconcile_budget(budget.as_deref_mut(), before, out_bytes)?;
                DecodedFlat::Int64(gather_fixed(src, indices, out_nulls.as_ref(), 0))
            }
            DecodedFlat::UInt8(src) => {
                let out_bytes = fixed_take_bytes(indices.len(), 1, nulls_bytes)?;
                reconcile_budget(budget.as_deref_mut(), before, out_bytes)?;
                DecodedFlat::UInt8(gather_fixed(src, indices, out_nulls.as_ref(), 0))
            }
            DecodedFlat::UInt16(src) => {
                let out_bytes = fixed_take_bytes(indices.len(), 2, nulls_bytes)?;
                reconcile_budget(budget.as_deref_mut(), before, out_bytes)?;
                DecodedFlat::UInt16(gather_fixed(src, indices, out_nulls.as_ref(), 0))
            }
            DecodedFlat::UInt32(src) => {
                let out_bytes = fixed_take_bytes(indices.len(), 4, nulls_bytes)?;
                reconcile_budget(budget.as_deref_mut(), before, out_bytes)?;
                DecodedFlat::UInt32(gather_fixed(src, indices, out_nulls.as_ref(), 0))
            }
            DecodedFlat::UInt64(src) => {
                let out_bytes = fixed_take_bytes(indices.len(), 8, nulls_bytes)?;
                reconcile_budget(budget.as_deref_mut(), before, out_bytes)?;
                DecodedFlat::UInt64(gather_fixed(src, indices, out_nulls.as_ref(), 0))
            }
            DecodedFlat::Float16(src) => {
                let out_bytes = fixed_take_bytes(indices.len(), 2, nulls_bytes)?;
                reconcile_budget(budget.as_deref_mut(), before, out_bytes)?;
                DecodedFlat::Float16(gather_fixed(src, indices, out_nulls.as_ref(), 0))
            }
            DecodedFlat::Float32(src) => {
                let out_bytes = fixed_take_bytes(indices.len(), 4, nulls_bytes)?;
                reconcile_budget(budget.as_deref_mut(), before, out_bytes)?;
                DecodedFlat::Float32(gather_fixed(src, indices, out_nulls.as_ref(), 0.0))
            }
            DecodedFlat::Float64(src) => {
                let out_bytes = fixed_take_bytes(indices.len(), 8, nulls_bytes)?;
                reconcile_budget(budget.as_deref_mut(), before, out_bytes)?;
                DecodedFlat::Float64(gather_fixed(src, indices, out_nulls.as_ref(), 0.0))
            }
            DecodedFlat::Decimal128 {
                values,
                precision,
                scale,
            } => {
                let out_bytes = fixed_take_bytes(indices.len(), 16, nulls_bytes)?;
                reconcile_budget(budget.as_deref_mut(), before, out_bytes)?;
                DecodedFlat::Decimal128 {
                    values: gather_fixed(values, indices, out_nulls.as_ref(), 0),
                    precision: *precision,
                    scale: *scale,
                }
            }
            DecodedFlat::Decimal256 {
                values,
                precision,
                scale,
            } => {
                let out_bytes = fixed_take_bytes(indices.len(), 32, nulls_bytes)?;
                reconcile_budget(budget.as_deref_mut(), before, out_bytes)?;
                DecodedFlat::Decimal256 {
                    values: gather_fixed(values, indices, out_nulls.as_ref(), [0u8; 32]),
                    precision: *precision,
                    scale: *scale,
                }
            }
            DecodedFlat::Date32(src) => {
                let out_bytes = fixed_take_bytes(indices.len(), 4, nulls_bytes)?;
                reconcile_budget(budget.as_deref_mut(), before, out_bytes)?;
                DecodedFlat::Date32(gather_fixed(src, indices, out_nulls.as_ref(), 0))
            }
            DecodedFlat::Date64(src) => {
                let out_bytes = fixed_take_bytes(indices.len(), 8, nulls_bytes)?;
                reconcile_budget(budget.as_deref_mut(), before, out_bytes)?;
                DecodedFlat::Date64(gather_fixed(src, indices, out_nulls.as_ref(), 0))
            }
            DecodedFlat::Time32 { values, unit } => {
                let out_bytes = fixed_take_bytes(indices.len(), 4, nulls_bytes)?;
                reconcile_budget(budget.as_deref_mut(), before, out_bytes)?;
                DecodedFlat::Time32 {
                    values: gather_fixed(values, indices, out_nulls.as_ref(), 0),
                    unit: *unit,
                }
            }
            DecodedFlat::Time64 { values, unit } => {
                let out_bytes = fixed_take_bytes(indices.len(), 8, nulls_bytes)?;
                reconcile_budget(budget.as_deref_mut(), before, out_bytes)?;
                DecodedFlat::Time64 {
                    values: gather_fixed(values, indices, out_nulls.as_ref(), 0),
                    unit: *unit,
                }
            }
            DecodedFlat::Timestamp { values, unit, tz } => {
                let out_bytes = fixed_take_bytes(indices.len(), 8, nulls_bytes)?;
                reconcile_budget(budget.as_deref_mut(), before, out_bytes)?;
                DecodedFlat::Timestamp {
                    values: gather_fixed(values, indices, out_nulls.as_ref(), 0),
                    unit: *unit,
                    tz: tz.clone(),
                }
            }
            DecodedFlat::Duration { values, unit } => {
                let out_bytes = fixed_take_bytes(indices.len(), 8, nulls_bytes)?;
                reconcile_budget(budget.as_deref_mut(), before, out_bytes)?;
                DecodedFlat::Duration {
                    values: gather_fixed(values, indices, out_nulls.as_ref(), 0),
                    unit: *unit,
                }
            }
            DecodedFlat::Interval(src) => {
                let out_bytes =
                    fixed_take_bytes(indices.len(), size_of::<Interval>(), nulls_bytes)?;
                reconcile_budget(budget.as_deref_mut(), before, out_bytes)?;
                DecodedFlat::Interval(gather_fixed(
                    src,
                    indices,
                    out_nulls.as_ref(),
                    Interval::default(),
                ))
            }
            DecodedFlat::FixedSizeBinary(src) => {
                let out_bytes = fixed_take_bytes(indices.len(), src.width() as usize, nulls_bytes)?;
                reconcile_budget(budget.as_deref_mut(), before, out_bytes)?;
                DecodedFlat::FixedSizeBinary(src.take_checked(indices, out_nulls.as_ref())?)
            }
            DecodedFlat::Utf8Raw(u) => {
                let (out_bytes, total_bytes) = varlen_take_bytes(
                    &u.offsets,
                    indices,
                    out_nulls.as_ref(),
                    nulls_bytes,
                    "utf8 take byte length overflow",
                    "utf8 take byte length exceeds u32::MAX",
                )?;
                reconcile_budget(budget.as_deref_mut(), before, out_bytes)?;
                let gathered = u.take_checked(indices, out_nulls.as_ref(), total_bytes)?;
                DecodedFlat::Utf8Raw(gathered)
            }
            DecodedFlat::Utf8(u) => {
                let (out_bytes, total_bytes) = varlen_take_bytes(
                    &u.offsets,
                    indices,
                    out_nulls.as_ref(),
                    nulls_bytes,
                    "utf8 take byte length overflow",
                    "utf8 take byte length exceeds u32::MAX",
                )?;
                reconcile_budget(budget.as_deref_mut(), before, out_bytes)?;
                let gathered = u.take_checked(indices, out_nulls.as_ref(), total_bytes)?;
                DecodedFlat::Utf8(gathered)
            }
            DecodedFlat::Binary(b) => {
                let (out_bytes, total_bytes) = varlen_take_bytes(
                    &b.offsets,
                    indices,
                    out_nulls.as_ref(),
                    nulls_bytes,
                    "binary take byte length overflow",
                    "binary take byte length exceeds u32::MAX",
                )?;
                reconcile_budget(budget.as_deref_mut(), before, out_bytes)?;
                let gathered = b.take_checked(indices, out_nulls.as_ref(), total_bytes)?;
                DecodedFlat::Binary(gathered)
            }
            DecodedFlat::List(l) => {
                let mut total_child = 0usize;
                for (out_pos, &idx) in indices.iter().enumerate() {
                    if out_nulls.as_ref().is_none_or(|m| m.get(out_pos)) {
                        let row = idx as usize;
                        let count = (l.offsets[row + 1] - l.offsets[row]) as usize;
                        total_child = checked_add_bytes(
                            total_child,
                            count,
                            "list take child count overflow",
                        )?;
                    }
                }
                let _ = checked_u32(total_child, "list take child count exceeds u32::MAX")?;
                let offsets_bytes = checked_mul_bytes(
                    checked_add_bytes(indices.len(), 1, "list take offsets overflow")?,
                    4,
                    "list take offsets overflow",
                )?;
                let child_indices_bytes =
                    checked_mul_bytes(total_child, 4, "list take child indices overflow")?;
                let pre_bytes = checked_add_bytes(
                    checked_add_bytes(offsets_bytes, nulls_bytes, "list take bytes overflow")?,
                    child_indices_bytes,
                    "list take bytes overflow",
                )?;
                reconcile_budget(budget.as_deref_mut(), before, pre_bytes)?;

                let mut out_offsets = Vec::with_capacity(indices.len() + 1);
                out_offsets.push(0);
                let mut child_indices = Vec::with_capacity(total_child);
                for (out_pos, &idx) in indices.iter().enumerate() {
                    if out_nulls.as_ref().is_some_and(|m| !m.get(out_pos)) {
                        out_offsets.push(child_indices.len() as u32);
                    } else {
                        let row = idx as usize;
                        let start = l.offsets[row];
                        let end = l.offsets[row + 1];
                        for c in start..end {
                            child_indices.push(c);
                        }
                        out_offsets.push(child_indices.len() as u32);
                    }
                }
                let out_values = l.values.take_inner(&child_indices, budget)?;
                DecodedFlat::List(Box::new(DecodedList {
                    item_type: l.item_type.clone(),
                    offsets: out_offsets,
                    values: Box::new(out_values),
                }))
            }
            DecodedFlat::FixedSizeList {
                item_type,
                len: list_len,
                values,
            } => {
                let total_child = checked_mul_bytes(
                    indices.len(),
                    *list_len as usize,
                    "fixed size list take child count overflow",
                )?;
                let _ = checked_u32(
                    total_child,
                    "fixed size list take child count exceeds u32::MAX",
                )?;
                if indices.is_empty() || out_nulls.as_ref().is_some_and(Bitmap::all_zeros) {
                    reconcile_budget(budget.as_deref_mut(), before, nulls_bytes)?;
                    let out_values = if total_child == 0 {
                        DecodedColumn::empty(item_type)
                    } else {
                        DecodedColumn::Const {
                            value: ScalarValue::Null(item_type.clone()),
                            len: total_child,
                        }
                    };
                    DecodedFlat::FixedSizeList {
                        item_type: item_type.clone(),
                        len: *list_len,
                        values: Box::new(out_values),
                    }
                } else if let DecodedColumn::Const { value, .. } = values.as_ref() {
                    reconcile_budget(
                        budget.as_deref_mut(),
                        before,
                        checked_add_bytes(
                            nulls_bytes,
                            value.heap_bytes(),
                            "fixed size list take bytes overflow",
                        )?,
                    )?;
                    DecodedFlat::FixedSizeList {
                        item_type: item_type.clone(),
                        len: *list_len,
                        values: Box::new(DecodedColumn::Const {
                            value: value.clone(),
                            len: total_child,
                        }),
                    }
                } else {
                    let child_indices_bytes = checked_mul_bytes(
                        total_child,
                        4,
                        "fixed size list take child indices overflow",
                    )?;
                    let child_valid_mask_bytes = if out_nulls.is_some() {
                        total_child.div_ceil(64) * 8
                    } else {
                        0
                    };
                    let pre_bytes = checked_add_bytes(
                        nulls_bytes,
                        checked_add_bytes(
                            child_indices_bytes,
                            child_valid_mask_bytes,
                            "fixed size list take bytes overflow",
                        )?,
                        "fixed size list take bytes overflow",
                    )?;
                    reconcile_budget(budget.as_deref_mut(), before, pre_bytes)?;

                    let stride = *list_len as usize;
                    let mut child_indices = Vec::with_capacity(total_child);
                    let child_valid_mask = if let Some(mask) = out_nulls.as_ref() {
                        let mut child_mask = Bitmap::new_ones(total_child);
                        for (out_pos, &idx) in indices.iter().enumerate() {
                            if !mask.get(out_pos) {
                                let base = out_pos * stride;
                                for k in 0..stride {
                                    child_indices.push(0);
                                    let _ = child_mask.set(base + k, false);
                                }
                            } else {
                                let start =
                                    idx.checked_mul(*list_len).ok_or(FormatError::Overflow {
                                        reason: "fixed size list take child index overflow",
                                    })?;
                                for k in 0..*list_len {
                                    child_indices.push(start.checked_add(k).ok_or(
                                        FormatError::Overflow {
                                            reason: "fixed size list take child index overflow",
                                        },
                                    )?);
                                }
                            }
                        }
                        Some(child_mask)
                    } else {
                        for &idx in indices {
                            let start =
                                idx.checked_mul(*list_len).ok_or(FormatError::Overflow {
                                    reason: "fixed size list take child index overflow",
                                })?;
                            for k in 0..*list_len {
                                child_indices.push(start.checked_add(k).ok_or(
                                    FormatError::Overflow {
                                        reason: "fixed size list take child index overflow",
                                    },
                                )?);
                            }
                        }
                        None
                    };
                    let out_values = values.take_with_mask_inner(
                        &child_indices,
                        child_valid_mask.as_ref(),
                        budget,
                    )?;
                    DecodedFlat::FixedSizeList {
                        item_type: item_type.clone(),
                        len: *list_len,
                        values: Box::new(out_values),
                    }
                }
            }
            DecodedFlat::Map(m) => {
                let mut total_child = 0usize;
                for (out_pos, &idx) in indices.iter().enumerate() {
                    if out_nulls.as_ref().is_none_or(|mask| mask.get(out_pos)) {
                        let row = idx as usize;
                        let count = (m.offsets[row + 1] - m.offsets[row]) as usize;
                        total_child =
                            checked_add_bytes(total_child, count, "map take entry count overflow")?;
                    }
                }
                let _ = checked_u32(total_child, "map take entry count exceeds u32::MAX")?;
                let offsets_bytes = checked_mul_bytes(
                    checked_add_bytes(indices.len(), 1, "map take offsets overflow")?,
                    4,
                    "map take offsets overflow",
                )?;
                let child_indices_bytes =
                    checked_mul_bytes(total_child, 4, "map take entry indices overflow")?;
                let pre_bytes = checked_add_bytes(
                    checked_add_bytes(offsets_bytes, nulls_bytes, "map take bytes overflow")?,
                    child_indices_bytes,
                    "map take bytes overflow",
                )?;
                reconcile_budget(budget.as_deref_mut(), before, pre_bytes)?;

                let mut out_offsets = Vec::with_capacity(indices.len() + 1);
                out_offsets.push(0);
                let mut child_indices = Vec::with_capacity(total_child);
                for (out_pos, &idx) in indices.iter().enumerate() {
                    if out_nulls.as_ref().is_some_and(|mask| !mask.get(out_pos)) {
                        out_offsets.push(child_indices.len() as u32);
                    } else {
                        let row = idx as usize;
                        let start = m.offsets[row];
                        let end = m.offsets[row + 1];
                        for c in start..end {
                            child_indices.push(c);
                        }
                        out_offsets.push(child_indices.len() as u32);
                    }
                }
                let out_keys = m.keys.take_inner(&child_indices, budget.as_deref_mut())?;
                let out_values = m.values.take_inner(&child_indices, budget)?;
                DecodedFlat::Map(Box::new(DecodedMap {
                    key_type: m.key_type.clone(),
                    value_type: m.value_type.clone(),
                    value_nullable: m.value_nullable,
                    offsets: out_offsets,
                    keys: Box::new(out_keys),
                    values: Box::new(out_values),
                }))
            }
            DecodedFlat::MapUtf8(m) => {
                let mut total_entries = 0usize;
                let mut keys_bytes = 0usize;
                let mut values_bytes = 0usize;
                for (out_pos, &idx) in indices.iter().enumerate() {
                    if out_nulls.as_ref().is_none_or(|bm| bm.get(out_pos)) {
                        let row = idx as usize;
                        let start = m.offsets[row] as usize;
                        let end = m.offsets[row + 1] as usize;
                        total_entries = checked_add_bytes(
                            total_entries,
                            end - start,
                            "map take entry count overflow",
                        )?;
                        keys_bytes = checked_add_bytes(
                            keys_bytes,
                            (m.keys.offsets[end] - m.keys.offsets[start]) as usize,
                            "utf8 take byte length overflow",
                        )?;
                        if let Some(vn) = &m.value_nulls {
                            for src in start..end {
                                if vn.get(src) {
                                    values_bytes = checked_add_bytes(
                                        values_bytes,
                                        (m.values.offsets[src + 1] - m.values.offsets[src])
                                            as usize,
                                        "utf8 take byte length overflow",
                                    )?;
                                }
                            }
                        } else {
                            values_bytes = checked_add_bytes(
                                values_bytes,
                                (m.values.offsets[end] - m.values.offsets[start]) as usize,
                                "utf8 take byte length overflow",
                            )?;
                        }
                    }
                }
                let _ = checked_u32(total_entries, "map take entry count exceeds u32::MAX")?;
                let _ = checked_u32(keys_bytes, "utf8 take byte length exceeds u32::MAX")?;
                let _ = checked_u32(values_bytes, "utf8 take byte length exceeds u32::MAX")?;

                let row_offsets_bytes = checked_mul_bytes(
                    checked_add_bytes(indices.len(), 1, "map take offsets overflow")?,
                    4,
                    "map take offsets overflow",
                )?;
                let entry_offsets_bytes = checked_mul_bytes(
                    checked_add_bytes(total_entries, 1, "map take entry offsets overflow")?,
                    4,
                    "map take entry offsets overflow",
                )?;
                let val_nulls_bytes = if m.value_nulls.is_some() {
                    total_entries.div_ceil(64) * 8
                } else {
                    0
                };
                let scratch_bytes =
                    checked_mul_bytes(total_entries, 4, "map take entry indices overflow")?;
                let mut reserve_bytes =
                    checked_add_bytes(row_offsets_bytes, nulls_bytes, "map take bytes overflow")?;
                reserve_bytes = checked_add_bytes(
                    reserve_bytes,
                    entry_offsets_bytes,
                    "map take bytes overflow",
                )?;
                reserve_bytes =
                    checked_add_bytes(reserve_bytes, keys_bytes, "map take bytes overflow")?;
                reserve_bytes = checked_add_bytes(
                    reserve_bytes,
                    entry_offsets_bytes,
                    "map take bytes overflow",
                )?;
                reserve_bytes =
                    checked_add_bytes(reserve_bytes, values_bytes, "map take bytes overflow")?;
                reserve_bytes =
                    checked_add_bytes(reserve_bytes, val_nulls_bytes, "map take bytes overflow")?;
                reserve_bytes =
                    checked_add_bytes(reserve_bytes, scratch_bytes, "map take bytes overflow")?;
                reconcile_budget(budget.as_deref_mut(), before, reserve_bytes)?;

                let gathered = m.take(indices, out_nulls.as_ref())?;
                DecodedFlat::MapUtf8(Box::new(gathered))
            }
            DecodedFlat::Struct(s) => {
                reconcile_budget(budget.as_deref_mut(), before, nulls_bytes)?;
                let mut out_cols = Vec::with_capacity(s.columns.len());
                for col in &s.columns {
                    out_cols.push(col.take_with_mask_inner(
                        indices,
                        out_nulls.as_ref(),
                        budget.as_deref_mut(),
                    )?);
                }
                DecodedFlat::Struct(Box::new(DecodedStruct {
                    fields: s.fields.clone(),
                    columns: out_cols,
                    row_count: indices.len(),
                }))
            }
        };

        Ok(Self {
            data,
            nulls: out_nulls,
        })
    }

    /// Extracts row `row` as a [`ScalarValue`], validating single-row UTF-8 for
    /// `Utf8Raw` and `MapUtf8`.
    pub fn get_scalar(&self, row: usize) -> Result<ScalarValue, FormatError> {
        if row >= self.len() {
            return Err(FormatError::InvalidBatch {
                reason: "row index out of bounds",
            });
        }
        if self.is_null(row) {
            return Ok(ScalarValue::Null(self.data_type()));
        }
        match &self.data {
            DecodedFlat::Null(_) => Ok(ScalarValue::Null(PhysicalType::Null)),
            DecodedFlat::Bool(bm) => Ok(ScalarValue::Bool(bm.get(row))),
            DecodedFlat::Int8(v) => Ok(ScalarValue::Int8(v[row])),
            DecodedFlat::Int16(v) => Ok(ScalarValue::Int16(v[row])),
            DecodedFlat::Int32(v) => Ok(ScalarValue::Int32(v[row])),
            DecodedFlat::Int64(v) => Ok(ScalarValue::Int64(v[row])),
            DecodedFlat::UInt8(v) => Ok(ScalarValue::UInt8(v[row])),
            DecodedFlat::UInt16(v) => Ok(ScalarValue::UInt16(v[row])),
            DecodedFlat::UInt32(v) => Ok(ScalarValue::UInt32(v[row])),
            DecodedFlat::UInt64(v) => Ok(ScalarValue::UInt64(v[row])),
            DecodedFlat::Float16(v) => Ok(ScalarValue::Float16(v[row])),
            DecodedFlat::Float32(v) => Ok(ScalarValue::Float32(v[row])),
            DecodedFlat::Float64(v) => Ok(ScalarValue::Float64(v[row])),
            DecodedFlat::Decimal128 {
                values,
                precision,
                scale,
            } => Ok(ScalarValue::Decimal128 {
                value: values[row],
                precision: *precision,
                scale: *scale,
            }),
            DecodedFlat::Decimal256 {
                values,
                precision,
                scale,
            } => Ok(ScalarValue::Decimal256 {
                value: values[row],
                precision: *precision,
                scale: *scale,
            }),
            DecodedFlat::Date32(v) => Ok(ScalarValue::Date32(v[row])),
            DecodedFlat::Date64(v) => Ok(ScalarValue::Date64(v[row])),
            DecodedFlat::Time32 { values, unit } => Ok(ScalarValue::Time32 {
                value: values[row],
                unit: *unit,
            }),
            DecodedFlat::Time64 { values, unit } => Ok(ScalarValue::Time64 {
                value: values[row],
                unit: *unit,
            }),
            DecodedFlat::Timestamp { values, unit, tz } => Ok(ScalarValue::Timestamp {
                value: values[row],
                unit: *unit,
                tz: tz.clone(),
            }),
            DecodedFlat::Duration { values, unit } => Ok(ScalarValue::Duration {
                value: values[row],
                unit: *unit,
            }),
            DecodedFlat::Interval(v) => Ok(ScalarValue::Interval(v[row])),
            DecodedFlat::Utf8Raw(u) => {
                let bytes = u.get_bytes(row).ok_or(FormatError::InvalidBatch {
                    reason: "utf8 row out of bounds",
                })?;
                let s = std::str::from_utf8(bytes).map_err(|_| FormatError::InvalidUtf8)?;
                Ok(ScalarValue::Utf8(s.to_owned()))
            }
            DecodedFlat::Utf8(u) => {
                let s = u.get(row).ok_or(FormatError::InvalidBatch {
                    reason: "utf8 row out of bounds",
                })?;
                Ok(ScalarValue::Utf8(s.to_owned()))
            }
            DecodedFlat::Binary(b) => {
                let bytes = b.get(row).ok_or(FormatError::InvalidBatch {
                    reason: "binary row out of bounds",
                })?;
                Ok(ScalarValue::Binary(bytes.to_vec()))
            }
            DecodedFlat::FixedSizeBinary(v) => {
                let slice = v.get(row).ok_or(FormatError::InvalidBatch {
                    reason: "fixed binary row out of bounds",
                })?;
                Ok(ScalarValue::FixedSizeBinary(slice.to_vec()))
            }
            DecodedFlat::List(l) => {
                let start = l.offsets[row] as usize;
                let end = l.offsets[row + 1] as usize;
                let mut items = Vec::with_capacity(end - start);
                for idx in start..end {
                    items.push(l.values.get_scalar(idx)?);
                }
                Ok(ScalarValue::List {
                    item_type: l.item_type.clone(),
                    values: items,
                })
            }
            DecodedFlat::FixedSizeList {
                item_type,
                len,
                values,
            } => {
                let stride = *len as usize;
                let start = row * stride;
                let end = start + stride;
                let mut items = Vec::with_capacity(stride);
                for idx in start..end {
                    items.push(values.get_scalar(idx)?);
                }
                Ok(ScalarValue::FixedSizeList {
                    item_type: item_type.clone(),
                    len: *len,
                    values: items,
                })
            }
            DecodedFlat::Map(m) => {
                let start = m.offsets[row] as usize;
                let end = m.offsets[row + 1] as usize;
                let mut entries = Vec::with_capacity(end - start);
                for idx in start..end {
                    entries.push((m.keys.get_scalar(idx)?, m.values.get_scalar(idx)?));
                }
                Ok(ScalarValue::Map(Box::new(ScalarMap {
                    key_type: m.key_type.clone(),
                    value_type: m.value_type.clone(),
                    value_nullable: m.value_nullable,
                    entries,
                })))
            }
            DecodedFlat::MapUtf8(m) => {
                let entries = m
                    .get_validated(row)?
                    .into_iter()
                    .map(|(k, v)| {
                        (
                            ScalarValue::Utf8(k),
                            match v {
                                Some(s) => ScalarValue::Utf8(s),
                                None => ScalarValue::Null(PhysicalType::Utf8),
                            },
                        )
                    })
                    .collect();
                Ok(ScalarValue::Map(Box::new(ScalarMap {
                    key_type: PhysicalType::Utf8,
                    value_type: PhysicalType::Utf8,
                    value_nullable: true,
                    entries,
                })))
            }
            DecodedFlat::Struct(s) => {
                let mut values = Vec::with_capacity(s.columns.len());
                for col in &s.columns {
                    values.push(col.get_scalar(row)?);
                }
                Ok(ScalarValue::Struct {
                    fields: s.fields.clone(),
                    values,
                })
            }
        }
    }

    /// NaN-aware, null-slot-ignoring semantic equality (treats `Utf8` and `Utf8Raw` as equal
    /// whenever their offsets and raw byte slices match).
    ///
    /// Cross-encoding and nested `List` comparison assumes valid UTF-8 on active rows
    /// (invalid UTF-8 returns `false`).
    pub fn semantic_eq(&self, other: &Self) -> bool {
        if self.data_type() != other.data_type() || self.len() != other.len() {
            return false;
        }
        for row in 0..self.len() {
            let null_a = self.is_null(row);
            let null_b = other.is_null(row);
            if null_a != null_b {
                return false;
            }
            if null_a {
                continue;
            }
            let eq = match (&self.data, &other.data) {
                (DecodedFlat::Null(_), DecodedFlat::Null(_)) => true,
                (DecodedFlat::Bool(a), DecodedFlat::Bool(b)) => a.get(row) == b.get(row),
                (DecodedFlat::Int8(a), DecodedFlat::Int8(b)) => a[row] == b[row],
                (DecodedFlat::Int16(a), DecodedFlat::Int16(b)) => a[row] == b[row],
                (DecodedFlat::Int32(a), DecodedFlat::Int32(b)) => a[row] == b[row],
                (DecodedFlat::Int64(a), DecodedFlat::Int64(b)) => a[row] == b[row],
                (DecodedFlat::UInt8(a), DecodedFlat::UInt8(b)) => a[row] == b[row],
                (DecodedFlat::UInt16(a), DecodedFlat::UInt16(b)) => a[row] == b[row],
                (DecodedFlat::UInt32(a), DecodedFlat::UInt32(b)) => a[row] == b[row],
                (DecodedFlat::UInt64(a), DecodedFlat::UInt64(b)) => a[row] == b[row],
                (DecodedFlat::Float16(a), DecodedFlat::Float16(b)) => {
                    f16_total_cmp(a[row], b[row]) == Ordering::Equal
                }
                (DecodedFlat::Float32(a), DecodedFlat::Float32(b)) => {
                    let x = a[row];
                    let y = b[row];
                    (x.is_nan() && y.is_nan()) || x == y
                }
                (DecodedFlat::Float64(a), DecodedFlat::Float64(b)) => {
                    let x = a[row];
                    let y = b[row];
                    (x.is_nan() && y.is_nan()) || x == y
                }
                (
                    DecodedFlat::Decimal128 { values: a, .. },
                    DecodedFlat::Decimal128 { values: b, .. },
                ) => a[row] == b[row],
                (
                    DecodedFlat::Decimal256 { values: a, .. },
                    DecodedFlat::Decimal256 { values: b, .. },
                ) => a[row] == b[row],
                (DecodedFlat::Date32(a), DecodedFlat::Date32(b)) => a[row] == b[row],
                (DecodedFlat::Date64(a), DecodedFlat::Date64(b)) => a[row] == b[row],
                (DecodedFlat::Time32 { values: a, .. }, DecodedFlat::Time32 { values: b, .. }) => {
                    a[row] == b[row]
                }
                (DecodedFlat::Time64 { values: a, .. }, DecodedFlat::Time64 { values: b, .. }) => {
                    a[row] == b[row]
                }
                (
                    DecodedFlat::Timestamp { values: a, .. },
                    DecodedFlat::Timestamp { values: b, .. },
                ) => a[row] == b[row],
                (
                    DecodedFlat::Duration { values: a, .. },
                    DecodedFlat::Duration { values: b, .. },
                ) => a[row] == b[row],
                (DecodedFlat::Interval(a), DecodedFlat::Interval(b)) => a[row] == b[row],
                (a, b) if a.as_utf8_raw_parts().is_some() && b.as_utf8_raw_parts().is_some() => {
                    let Some((oa, ba)) = a.as_utf8_raw_parts() else {
                        return false;
                    };
                    let Some((ob, bb)) = b.as_utf8_raw_parts() else {
                        return false;
                    };
                    let slice_a = &ba[oa[row] as usize..oa[row + 1] as usize];
                    let slice_b = &bb[ob[row] as usize..ob[row + 1] as usize];
                    slice_a == slice_b
                }
                (DecodedFlat::Binary(a), DecodedFlat::Binary(b)) => a.get(row) == b.get(row),
                (DecodedFlat::FixedSizeBinary(a), DecodedFlat::FixedSizeBinary(b)) => {
                    a.get(row) == b.get(row)
                }
                (DecodedFlat::List(la), DecodedFlat::List(lb)) => {
                    let sa = la.offsets[row] as usize;
                    let ea = la.offsets[row + 1] as usize;
                    let sb = lb.offsets[row] as usize;
                    let eb = lb.offsets[row + 1] as usize;
                    if ea - sa != eb - sb {
                        false
                    } else {
                        (0..(ea - sa)).all(|k| {
                            matches!(
                                (la.values.get_scalar(sa + k), lb.values.get_scalar(sb + k)),
                                (Ok(xa), Ok(xb)) if xa.semantic_eq(&xb)
                            )
                        })
                    }
                }
                (
                    DecodedFlat::FixedSizeList {
                        len: la,
                        values: va,
                        ..
                    },
                    DecodedFlat::FixedSizeList {
                        len: lb,
                        values: vb,
                        ..
                    },
                ) => {
                    if la != lb {
                        false
                    } else {
                        let stride = *la as usize;
                        let sa = row * stride;
                        let sb = row * stride;
                        (0..stride).all(|k| {
                            matches!(
                                (va.get_scalar(sa + k), vb.get_scalar(sb + k)),
                                (Ok(xa), Ok(xb)) if xa.semantic_eq(&xb)
                            )
                        })
                    }
                }
                (DecodedFlat::Map(ma), DecodedFlat::Map(mb)) => {
                    let sa = ma.offsets[row] as usize;
                    let ea = ma.offsets[row + 1] as usize;
                    let sb = mb.offsets[row] as usize;
                    let eb = mb.offsets[row + 1] as usize;
                    if ea - sa != eb - sb {
                        false
                    } else {
                        (0..(ea - sa)).all(|k| {
                            matches!(
                                (
                                    ma.keys.get_scalar(sa + k),
                                    mb.keys.get_scalar(sb + k),
                                    ma.values.get_scalar(sa + k),
                                    mb.values.get_scalar(sb + k),
                                ),
                                (Ok(k1), Ok(k2), Ok(v1), Ok(v2))
                                    if k1.semantic_eq(&k2) && v1.semantic_eq(&v2)
                            )
                        })
                    }
                }
                (DecodedFlat::MapUtf8(a), DecodedFlat::MapUtf8(b)) => a.row_eq(row, b, row),
                (DecodedFlat::Struct(sa), DecodedFlat::Struct(sb)) => {
                    sa.fields == sb.fields
                        && sa.columns.len() == sb.columns.len()
                        && sa.columns.iter().zip(&sb.columns).all(|(a, b)| {
                            matches!(
                                (a.get_scalar(row), b.get_scalar(row)),
                                (Ok(va), Ok(vb)) if va.semantic_eq(&vb)
                            )
                        })
                }
                _ => false,
            };
            if !eq {
                return false;
            }
        }
        true
    }

    /// Consumes `DecodedFlatColumn` into `(data, nulls)` zero-copy.
    pub fn into_parts(self) -> (DecodedFlat, Option<Bitmap>) {
        (self.data, self.nulls)
    }

    fn validate_utf8(self) -> Result<Self, FormatError> {
        let data = match self.data {
            DecodedFlat::Utf8Raw(raw) => DecodedFlat::Utf8(raw.validate_utf8()?),
            DecodedFlat::List(mut l) => {
                l.values = Box::new(l.values.validate_utf8()?);
                DecodedFlat::List(l)
            }
            DecodedFlat::FixedSizeList {
                item_type,
                len,
                values,
            } => DecodedFlat::FixedSizeList {
                item_type,
                len,
                values: Box::new(values.validate_utf8()?),
            },
            DecodedFlat::Map(mut m) => {
                m.keys = Box::new(m.keys.validate_utf8()?);
                m.values = Box::new(m.values.validate_utf8()?);
                DecodedFlat::Map(m)
            }
            DecodedFlat::MapUtf8(m) => {
                m.keys().check_utf8()?;
                m.values().check_utf8()?;
                DecodedFlat::MapUtf8(m)
            }
            DecodedFlat::Struct(mut s) => {
                let mut validated = Vec::with_capacity(s.columns.len());
                for col in s.columns {
                    validated.push(col.validate_utf8()?);
                }
                s.columns = validated;
                DecodedFlat::Struct(s)
            }
            other => other,
        };
        Ok(Self {
            data,
            nulls: self.nulls,
        })
    }

    fn concat(
        data_type: &PhysicalType,
        parts: &[&Self],
        total_rows: usize,
    ) -> Result<Self, FormatError> {
        let sum_rows: usize = parts.iter().try_fold(0usize, |acc, p| {
            checked_add_bytes(acc, p.len(), "concat row count overflow")
        })?;
        if sum_rows != total_rows {
            return Err(FormatError::InvalidBatch {
                reason: "concat total_rows mismatch",
            });
        }

        if matches!(data_type, PhysicalType::Null) {
            for p in parts {
                if !matches!(p.data(), DecodedFlat::Null(_)) {
                    return Err(FormatError::InvalidBatch {
                        reason: "concat column data type mismatch",
                    });
                }
            }
            return Ok(Self {
                data: DecodedFlat::Null(total_rows),
                nulls: None,
            });
        }

        let has_nulls = parts
            .iter()
            .any(|p| p.nulls().is_some_and(|bm| !bm.all_ones()));
        let nulls = if has_nulls {
            let null_parts: Vec<(usize, Option<&Bitmap>)> =
                parts.iter().map(|p| (p.len(), p.nulls())).collect();
            concat_bitmaps(&null_parts, total_rows)
        } else {
            None
        };

        let mut total_bytes = nulls.as_ref().map_or(0, Bitmap::memory_bytes);
        for p in parts {
            total_bytes = bounds_add(total_bytes, p.data().memory_bytes())?;
        }
        check_max_batch_decoded_bytes(total_bytes)?;

        let data = match data_type {
            PhysicalType::Null => DecodedFlat::Null(total_rows),
            PhysicalType::Bool => {
                let mut bm = Bitmap::new_zeroed(total_rows);
                let mut pos = 0usize;
                for p in parts {
                    let DecodedFlat::Bool(src) = p.data() else {
                        return Err(FormatError::InvalidBatch {
                            reason: "concat column data type mismatch",
                        });
                    };
                    for i in 0..p.len() {
                        if src.get(i) {
                            let _ = bm.set(pos + i, true);
                        }
                    }
                    pos += p.len();
                }
                DecodedFlat::Bool(bm)
            }
            PhysicalType::Int8 => {
                let mut out = Vec::with_capacity(total_rows);
                for p in parts {
                    let DecodedFlat::Int8(v) = p.data() else {
                        return Err(FormatError::InvalidBatch {
                            reason: "concat column data type mismatch",
                        });
                    };
                    out.extend_from_slice(v);
                }
                DecodedFlat::Int8(out)
            }
            PhysicalType::Int16 => {
                let mut out = Vec::with_capacity(total_rows);
                for p in parts {
                    let DecodedFlat::Int16(v) = p.data() else {
                        return Err(FormatError::InvalidBatch {
                            reason: "concat column data type mismatch",
                        });
                    };
                    out.extend_from_slice(v);
                }
                DecodedFlat::Int16(out)
            }
            PhysicalType::Int32 => {
                let mut out = Vec::with_capacity(total_rows);
                for p in parts {
                    let DecodedFlat::Int32(v) = p.data() else {
                        return Err(FormatError::InvalidBatch {
                            reason: "concat column data type mismatch",
                        });
                    };
                    out.extend_from_slice(v);
                }
                DecodedFlat::Int32(out)
            }
            PhysicalType::Int64 => {
                let mut out = Vec::with_capacity(total_rows);
                for p in parts {
                    let DecodedFlat::Int64(v) = p.data() else {
                        return Err(FormatError::InvalidBatch {
                            reason: "concat column data type mismatch",
                        });
                    };
                    out.extend_from_slice(v);
                }
                DecodedFlat::Int64(out)
            }
            PhysicalType::UInt8 => {
                let mut out = Vec::with_capacity(total_rows);
                for p in parts {
                    let DecodedFlat::UInt8(v) = p.data() else {
                        return Err(FormatError::InvalidBatch {
                            reason: "concat column data type mismatch",
                        });
                    };
                    out.extend_from_slice(v);
                }
                DecodedFlat::UInt8(out)
            }
            PhysicalType::UInt16 => {
                let mut out = Vec::with_capacity(total_rows);
                for p in parts {
                    let DecodedFlat::UInt16(v) = p.data() else {
                        return Err(FormatError::InvalidBatch {
                            reason: "concat column data type mismatch",
                        });
                    };
                    out.extend_from_slice(v);
                }
                DecodedFlat::UInt16(out)
            }
            PhysicalType::UInt32 => {
                let mut out = Vec::with_capacity(total_rows);
                for p in parts {
                    let DecodedFlat::UInt32(v) = p.data() else {
                        return Err(FormatError::InvalidBatch {
                            reason: "concat column data type mismatch",
                        });
                    };
                    out.extend_from_slice(v);
                }
                DecodedFlat::UInt32(out)
            }
            PhysicalType::UInt64 => {
                let mut out = Vec::with_capacity(total_rows);
                for p in parts {
                    let DecodedFlat::UInt64(v) = p.data() else {
                        return Err(FormatError::InvalidBatch {
                            reason: "concat column data type mismatch",
                        });
                    };
                    out.extend_from_slice(v);
                }
                DecodedFlat::UInt64(out)
            }
            PhysicalType::Float16 => {
                let mut out = Vec::with_capacity(total_rows);
                for p in parts {
                    let DecodedFlat::Float16(v) = p.data() else {
                        return Err(FormatError::InvalidBatch {
                            reason: "concat column data type mismatch",
                        });
                    };
                    out.extend_from_slice(v);
                }
                DecodedFlat::Float16(out)
            }
            PhysicalType::Float32 => {
                let mut out = Vec::with_capacity(total_rows);
                for p in parts {
                    let DecodedFlat::Float32(v) = p.data() else {
                        return Err(FormatError::InvalidBatch {
                            reason: "concat column data type mismatch",
                        });
                    };
                    out.extend_from_slice(v);
                }
                DecodedFlat::Float32(out)
            }
            PhysicalType::Float64 => {
                let mut out = Vec::with_capacity(total_rows);
                for p in parts {
                    let DecodedFlat::Float64(v) = p.data() else {
                        return Err(FormatError::InvalidBatch {
                            reason: "concat column data type mismatch",
                        });
                    };
                    out.extend_from_slice(v);
                }
                DecodedFlat::Float64(out)
            }
            PhysicalType::Decimal128 { precision, scale } => {
                let mut out = Vec::with_capacity(total_rows);
                for p in parts {
                    match p.data() {
                        DecodedFlat::Decimal128 {
                            values,
                            precision: pp,
                            scale: ps,
                        } if pp == precision && ps == scale => out.extend_from_slice(values),
                        _ => {
                            return Err(FormatError::InvalidBatch {
                                reason: "concat column data type mismatch",
                            });
                        }
                    }
                }
                DecodedFlat::Decimal128 {
                    values: out,
                    precision: *precision,
                    scale: *scale,
                }
            }
            PhysicalType::Decimal256 { precision, scale } => {
                let mut out = Vec::with_capacity(total_rows);
                for p in parts {
                    match p.data() {
                        DecodedFlat::Decimal256 {
                            values,
                            precision: pp,
                            scale: ps,
                        } if pp == precision && ps == scale => out.extend_from_slice(values),
                        _ => {
                            return Err(FormatError::InvalidBatch {
                                reason: "concat column data type mismatch",
                            });
                        }
                    }
                }
                DecodedFlat::Decimal256 {
                    values: out,
                    precision: *precision,
                    scale: *scale,
                }
            }
            PhysicalType::Date32 => {
                let mut out = Vec::with_capacity(total_rows);
                for p in parts {
                    let DecodedFlat::Date32(v) = p.data() else {
                        return Err(FormatError::InvalidBatch {
                            reason: "concat column data type mismatch",
                        });
                    };
                    out.extend_from_slice(v);
                }
                DecodedFlat::Date32(out)
            }
            PhysicalType::Date64 => {
                let mut out = Vec::with_capacity(total_rows);
                for p in parts {
                    let DecodedFlat::Date64(v) = p.data() else {
                        return Err(FormatError::InvalidBatch {
                            reason: "concat column data type mismatch",
                        });
                    };
                    out.extend_from_slice(v);
                }
                DecodedFlat::Date64(out)
            }
            PhysicalType::Time32(unit) => {
                let mut out = Vec::with_capacity(total_rows);
                for p in parts {
                    match p.data() {
                        DecodedFlat::Time32 { values, unit: pu } if pu == unit => {
                            out.extend_from_slice(values);
                        }
                        _ => {
                            return Err(FormatError::InvalidBatch {
                                reason: "concat column data type mismatch",
                            });
                        }
                    }
                }
                DecodedFlat::Time32 {
                    values: out,
                    unit: *unit,
                }
            }
            PhysicalType::Time64(unit) => {
                let mut out = Vec::with_capacity(total_rows);
                for p in parts {
                    match p.data() {
                        DecodedFlat::Time64 { values, unit: pu } if pu == unit => {
                            out.extend_from_slice(values);
                        }
                        _ => {
                            return Err(FormatError::InvalidBatch {
                                reason: "concat column data type mismatch",
                            });
                        }
                    }
                }
                DecodedFlat::Time64 {
                    values: out,
                    unit: *unit,
                }
            }
            PhysicalType::Timestamp { unit, tz } => {
                let mut out = Vec::with_capacity(total_rows);
                for p in parts {
                    match p.data() {
                        DecodedFlat::Timestamp {
                            values,
                            unit: pu,
                            tz: ptz,
                        } if pu == unit && ptz == tz => {
                            out.extend_from_slice(values);
                        }
                        _ => {
                            return Err(FormatError::InvalidBatch {
                                reason: "concat column data type mismatch",
                            });
                        }
                    }
                }
                DecodedFlat::Timestamp {
                    values: out,
                    unit: *unit,
                    tz: tz.clone(),
                }
            }
            PhysicalType::Duration(unit) => {
                let mut out = Vec::with_capacity(total_rows);
                for p in parts {
                    match p.data() {
                        DecodedFlat::Duration { values, unit: pu } if pu == unit => {
                            out.extend_from_slice(values);
                        }
                        _ => {
                            return Err(FormatError::InvalidBatch {
                                reason: "concat column data type mismatch",
                            });
                        }
                    }
                }
                DecodedFlat::Duration {
                    values: out,
                    unit: *unit,
                }
            }
            PhysicalType::Interval => {
                let mut out = Vec::with_capacity(total_rows);
                for p in parts {
                    let DecodedFlat::Interval(v) = p.data() else {
                        return Err(FormatError::InvalidBatch {
                            reason: "concat column data type mismatch",
                        });
                    };
                    out.extend_from_slice(v);
                }
                DecodedFlat::Interval(out)
            }
            PhysicalType::Utf8 => {
                let mut any_raw = false;
                for p in parts {
                    match p.data() {
                        DecodedFlat::Utf8(_) => {}
                        DecodedFlat::Utf8Raw(_) => any_raw = true,
                        _ => {
                            return Err(FormatError::InvalidBatch {
                                reason: "concat column data type mismatch",
                            });
                        }
                    }
                }
                if any_raw {
                    let raw_parts: Vec<(&[u32], &[u8])> = parts
                        .iter()
                        .filter_map(|p| p.data().as_utf8_raw_parts())
                        .collect();
                    DecodedFlat::Utf8Raw(RawUtf8Buffer::concat_raw_parts(&raw_parts)?)
                } else {
                    let mut u_parts = Vec::with_capacity(parts.len());
                    for p in parts {
                        let DecodedFlat::Utf8(u) = p.data() else {
                            return Err(FormatError::InvalidBatch {
                                reason: "concat column data type mismatch",
                            });
                        };
                        u_parts.push(u);
                    }
                    DecodedFlat::Utf8(Utf8Buffer::concat(&u_parts)?)
                }
            }
            PhysicalType::Binary => {
                let mut b_parts = Vec::with_capacity(parts.len());
                for p in parts {
                    let DecodedFlat::Binary(b) = p.data() else {
                        return Err(FormatError::InvalidBatch {
                            reason: "concat column data type mismatch",
                        });
                    };
                    b_parts.push(b);
                }
                DecodedFlat::Binary(BinaryBuffer::concat(&b_parts)?)
            }
            PhysicalType::FixedSizeBinary(width) => {
                let byte_len = bounds_mul(total_rows, *width as usize)?;
                check_max_batch_decoded_bytes(bounds_add(
                    byte_len,
                    nulls.as_ref().map_or(0, Bitmap::memory_bytes),
                )?)?;
                let mut bytes = Vec::with_capacity(byte_len);
                for p in parts {
                    match p.data() {
                        DecodedFlat::FixedSizeBinary(v) if v.width() == *width => {
                            bytes.extend_from_slice(v.bytes());
                        }
                        _ => {
                            return Err(FormatError::InvalidBatch {
                                reason: "concat column data type mismatch",
                            });
                        }
                    }
                }
                DecodedFlat::FixedSizeBinary(FixedBinaryBuffer {
                    width: *width,
                    bytes,
                })
            }
            PhysicalType::List(inner) => {
                let mut total_child = 0usize;
                let mut total_child_bytes = 0usize;
                let mut child_cols = Vec::with_capacity(parts.len());
                for p in parts {
                    let DecodedFlat::List(l) = p.data() else {
                        return Err(FormatError::InvalidBatch {
                            reason: "concat column data type mismatch",
                        });
                    };
                    if l.item_type != *inner.as_ref() {
                        return Err(FormatError::InvalidBatch {
                            reason: "concat column data type mismatch",
                        });
                    }
                    total_child = checked_add_bytes(
                        total_child,
                        l.values.len(),
                        "list concat child length overflow",
                    )?;
                    total_child_bytes = bounds_add(
                        total_child_bytes,
                        logical_column_materialized_bytes(&l.values, l.values.len())?,
                    )?;
                    child_cols.push(l.values.as_ref());
                }
                check_max_batch_decoded_bytes(total_child_bytes)?;
                let _ = checked_u32(total_child, "list concat child length exceeds u32::MAX")?;
                let mut offsets = Vec::with_capacity(total_rows + 1);
                offsets.push(0);
                let mut running = 0u32;
                for p in parts {
                    if let DecodedFlat::List(l) = p.data() {
                        for &o in &l.offsets[1..] {
                            offsets.push(running + o);
                        }
                        running += l.values.len() as u32;
                    }
                }
                let mut flat_children: Vec<FlatPiece<'_>> = Vec::with_capacity(child_cols.len());
                for col in &child_cols {
                    let piece = match col {
                        DecodedColumn::Flat(fc) => FlatPiece::Borrowed(fc),
                        other => FlatPiece::Owned(other.materialize()?),
                    };
                    flat_children.push(piece);
                }
                let child_refs: Vec<&Self> = flat_children.iter().map(FlatPiece::as_flat).collect();
                let merged_child = Self::concat(inner, &child_refs, total_child)?;
                DecodedFlat::List(Box::new(DecodedList {
                    item_type: (**inner).clone(),
                    offsets,
                    values: Box::new(DecodedColumn::Flat(merged_child)),
                }))
            }
            PhysicalType::FixedSizeList {
                item_type,
                len: list_len,
            } => {
                let mut total_child = 0usize;
                let mut child_cols = Vec::with_capacity(parts.len());
                for p in parts {
                    let DecodedFlat::FixedSizeList {
                        item_type: p_item,
                        len: p_len,
                        values,
                    } = p.data()
                    else {
                        return Err(FormatError::InvalidBatch {
                            reason: "concat column data type mismatch",
                        });
                    };
                    if p_item != item_type.as_ref() || p_len != list_len {
                        return Err(FormatError::InvalidBatch {
                            reason: "concat column data type mismatch",
                        });
                    }
                    total_child = checked_add_bytes(
                        total_child,
                        values.len(),
                        "fixed size list concat child length overflow",
                    )?;
                    child_cols.push(values.as_ref());
                }
                let _ = checked_u32(
                    total_child,
                    "fixed size list concat child length exceeds u32::MAX",
                )?;
                let merged_values = if let Some(DecodedColumn::Const {
                    value: first_val, ..
                }) = child_cols.first().copied()
                    && child_cols.iter().all(|c| {
                        matches!(
                            c,
                            DecodedColumn::Const { value, .. } if value.semantic_eq(first_val)
                        )
                    }) {
                    DecodedColumn::try_new_const(first_val.clone(), total_child)?
                } else {
                    let mut total_child_bytes = nulls.as_ref().map_or(0, Bitmap::memory_bytes);
                    for c in &child_cols {
                        total_child_bytes = bounds_add(
                            total_child_bytes,
                            logical_column_materialized_bytes(c, c.len())?,
                        )?;
                    }
                    check_max_batch_decoded_bytes(total_child_bytes)?;
                    let mut flat_children: Vec<FlatPiece<'_>> =
                        Vec::with_capacity(child_cols.len());
                    for col in &child_cols {
                        let piece = match col {
                            DecodedColumn::Flat(fc) => FlatPiece::Borrowed(fc),
                            other => FlatPiece::Owned(other.materialize()?),
                        };
                        flat_children.push(piece);
                    }
                    let child_refs: Vec<&Self> =
                        flat_children.iter().map(FlatPiece::as_flat).collect();
                    DecodedColumn::Flat(Self::concat(item_type, &child_refs, total_child)?)
                };
                DecodedFlat::FixedSizeList {
                    item_type: (**item_type).clone(),
                    len: *list_len,
                    values: Box::new(merged_values),
                }
            }
            PhysicalType::Map {
                key_type,
                value_type,
                value_nullable,
            } => {
                if data_type.is_map_utf8() {
                    let mut m_parts = Vec::with_capacity(parts.len());
                    for p in parts {
                        let DecodedFlat::MapUtf8(m) = p.data() else {
                            return Err(FormatError::InvalidBatch {
                                reason: "concat column data type mismatch",
                            });
                        };
                        m_parts.push(m.as_ref());
                    }
                    DecodedFlat::MapUtf8(Box::new(MapUtf8Buffer::concat(&m_parts)?))
                } else {
                    let mut total_child = 0usize;
                    let mut total_child_bytes = nulls.as_ref().map_or(0, Bitmap::memory_bytes);
                    total_child_bytes = bounds_add(
                        total_child_bytes,
                        bounds_mul(bounds_add(total_rows, 1)?, 4)?,
                    )?;
                    let mut key_cols = Vec::with_capacity(parts.len());
                    let mut val_cols = Vec::with_capacity(parts.len());
                    for p in parts {
                        let DecodedFlat::Map(m) = p.data() else {
                            return Err(FormatError::InvalidBatch {
                                reason: "concat column data type mismatch",
                            });
                        };
                        if m.key_type != *key_type.as_ref()
                            || m.value_type != *value_type.as_ref()
                            || m.value_nullable != *value_nullable
                        {
                            return Err(FormatError::InvalidBatch {
                                reason: "concat column data type mismatch",
                            });
                        }
                        total_child = checked_add_bytes(
                            total_child,
                            m.keys.len(),
                            "map concat entry count overflow",
                        )?;
                        total_child_bytes = bounds_add(
                            total_child_bytes,
                            logical_column_materialized_bytes(&m.keys, m.keys.len())?,
                        )?;
                        total_child_bytes = bounds_add(
                            total_child_bytes,
                            logical_column_materialized_bytes(&m.values, m.values.len())?,
                        )?;
                        key_cols.push(m.keys.as_ref());
                        val_cols.push(m.values.as_ref());
                    }
                    check_max_batch_decoded_bytes(total_child_bytes)?;
                    let _ = checked_u32(total_child, "map concat entry count exceeds u32::MAX")?;
                    let mut offsets = Vec::with_capacity(total_rows + 1);
                    offsets.push(0);
                    let mut running = 0u32;
                    for p in parts {
                        if let DecodedFlat::Map(m) = p.data() {
                            for &o in &m.offsets[1..] {
                                offsets.push(running + o);
                            }
                            running += m.keys.len() as u32;
                        }
                    }
                    let mut flat_keys: Vec<FlatPiece<'_>> = Vec::with_capacity(key_cols.len());
                    for col in &key_cols {
                        flat_keys.push(match col {
                            DecodedColumn::Flat(fc) => FlatPiece::Borrowed(fc),
                            other => FlatPiece::Owned(other.materialize()?),
                        });
                    }
                    let key_refs: Vec<&Self> = flat_keys.iter().map(FlatPiece::as_flat).collect();
                    let merged_keys = Self::concat(key_type, &key_refs, total_child)?;

                    let mut flat_vals: Vec<FlatPiece<'_>> = Vec::with_capacity(val_cols.len());
                    for col in &val_cols {
                        flat_vals.push(match col {
                            DecodedColumn::Flat(fc) => FlatPiece::Borrowed(fc),
                            other => FlatPiece::Owned(other.materialize()?),
                        });
                    }
                    let val_refs: Vec<&Self> = flat_vals.iter().map(FlatPiece::as_flat).collect();
                    let merged_vals = Self::concat(value_type, &val_refs, total_child)?;

                    DecodedFlat::Map(Box::new(DecodedMap {
                        key_type: (**key_type).clone(),
                        value_type: (**value_type).clone(),
                        value_nullable: *value_nullable,
                        offsets,
                        keys: Box::new(DecodedColumn::Flat(merged_keys)),
                        values: Box::new(DecodedColumn::Flat(merged_vals)),
                    }))
                }
            }
            PhysicalType::Struct(fields) => {
                let mut col_parts: Vec<Vec<&DecodedColumn>> =
                    vec![Vec::with_capacity(parts.len()); fields.len()];
                let mut total_child_bytes = nulls.as_ref().map_or(0, Bitmap::memory_bytes);
                for p in parts {
                    let DecodedFlat::Struct(s) = p.data() else {
                        return Err(FormatError::InvalidBatch {
                            reason: "concat column data type mismatch",
                        });
                    };
                    if &s.fields != fields || s.columns.len() != fields.len() {
                        return Err(FormatError::InvalidBatch {
                            reason: "concat column data type mismatch",
                        });
                    }
                    for (idx, col) in s.columns.iter().enumerate() {
                        total_child_bytes = bounds_add(
                            total_child_bytes,
                            logical_column_materialized_bytes(col, col.len())?,
                        )?;
                        col_parts[idx].push(col);
                    }
                }
                check_max_batch_decoded_bytes(total_child_bytes)?;
                let mut merged_cols = Vec::with_capacity(fields.len());
                for (idx, f) in fields.iter().enumerate() {
                    let mut flat_pieces: Vec<FlatPiece<'_>> = Vec::with_capacity(parts.len());
                    for col in &col_parts[idx] {
                        flat_pieces.push(match col {
                            DecodedColumn::Flat(fc) => FlatPiece::Borrowed(fc),
                            other => FlatPiece::Owned(other.materialize()?),
                        });
                    }
                    let refs: Vec<&Self> = flat_pieces.iter().map(FlatPiece::as_flat).collect();
                    let merged = Self::concat(&f.data_type, &refs, total_rows)?;
                    merged_cols.push(DecodedColumn::Flat(merged));
                }
                DecodedFlat::Struct(Box::new(DecodedStruct {
                    fields: fields.clone(),
                    columns: merged_cols,
                    row_count: total_rows,
                }))
            }
        };

        Ok(Self { data, nulls })
    }
}

fn gather_fixed<T: Copy>(
    src: &[T],
    indices: &[u32],
    out_nulls: Option<&Bitmap>,
    zero: T,
) -> Vec<T> {
    let mut out = Vec::with_capacity(indices.len());
    match out_nulls {
        None => {
            for &idx in indices {
                out.push(src[idx as usize]);
            }
        }
        Some(mask) => {
            for (out_pos, &idx) in indices.iter().enumerate() {
                if mask.get(out_pos) {
                    out.push(src[idx as usize]);
                } else {
                    out.push(zero);
                }
            }
        }
    }
    out
}

/// Dictionary-encoded column (`values` holds distinct entries; every non-null `codes[i] < values.len()`).
#[derive(Clone, PartialEq)]
pub struct DecodedDictColumn {
    values: Arc<DecodedFlatColumn>,
    codes: Vec<u32>,
    nulls: Option<Bitmap>,
}

impl fmt::Debug for DecodedDictColumn {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DecodedDictColumn")
            .field("len", &self.len())
            .field("dict_len", &self.values.len())
            .field("has_code_nulls", &self.nulls.is_some())
            .field("values", &self.values)
            .finish()
    }
}

impl DecodedDictColumn {
    /// Normalizes all-ones `nulls` to `None`, rejects `nulls.len() != codes.len()`,
    /// and rejects any non-null `code as usize >= values.len()`.
    pub fn try_new(
        values: Arc<DecodedFlatColumn>,
        codes: Vec<u32>,
        nulls: Option<Bitmap>,
    ) -> Result<Self, FormatError> {
        let nulls = normalize_nulls(nulls, codes.len())?;
        let dict_len = values.len();
        for (row, &code) in codes.iter().enumerate() {
            if nulls.as_ref().is_none_or(|bm| bm.get(row)) && (code as usize) >= dict_len {
                return Err(FormatError::InvalidBatch {
                    reason: "dictionary code out of bounds",
                });
            }
        }
        Ok(Self {
            values,
            codes,
            nulls,
        })
    }

    /// Dictionary values table.
    #[inline(always)]
    pub fn values(&self) -> &Arc<DecodedFlatColumn> {
        &self.values
    }

    /// Dictionary codes (one per row).
    #[inline(always)]
    pub fn codes(&self) -> &[u32] {
        &self.codes
    }

    /// Optional code-level validity bitmap (`1` = valid, `0` = null).
    #[inline(always)]
    pub fn nulls(&self) -> Option<&Bitmap> {
        self.nulls.as_ref()
    }

    /// True iff `self.nulls.is_some()` or any referenced dictionary entry is null.
    #[inline(always)]
    pub fn has_nulls(&self) -> bool {
        self.nulls.is_some()
            || (self.values.has_nulls()
                && self.codes.iter().any(|&c| self.values.is_null(c as usize)))
    }

    /// True iff `row < self.len()` and either code is null or `values.is_null(codes[row])`.
    #[inline(always)]
    pub fn is_null(&self, row: usize) -> bool {
        if row >= self.codes.len() {
            return false;
        }
        if self.nulls.as_ref().is_some_and(|bm| !bm.get(row)) {
            return true;
        }
        self.values.is_null(self.codes[row] as usize)
    }

    /// Row count (`codes.len()`).
    #[inline(always)]
    pub fn len(&self) -> usize {
        self.codes.len()
    }

    /// True when `len() == 0`.
    #[inline(always)]
    pub fn is_empty(&self) -> bool {
        self.codes.is_empty()
    }

    /// Consumes `DecodedDictColumn` into `(values, codes, nulls)` zero-copy.
    pub fn into_parts(self) -> (Arc<DecodedFlatColumn>, Vec<u32>, Option<Bitmap>) {
        (self.values, self.codes, self.nulls)
    }

    fn data_type(&self) -> PhysicalType {
        self.values.data_type()
    }

    fn get_scalar(&self, row: usize) -> Result<ScalarValue, FormatError> {
        if row >= self.codes.len() {
            return Err(FormatError::InvalidBatch {
                reason: "row index out of bounds",
            });
        }
        if self.nulls.as_ref().is_some_and(|bm| !bm.get(row)) {
            return Ok(ScalarValue::Null(self.data_type()));
        }
        self.values.get_scalar(self.codes[row] as usize)
    }

    fn slice(&self, offset: usize, len: usize) -> Result<Self, FormatError> {
        if offset.checked_add(len).is_none_or(|end| end > self.len()) {
            return Err(FormatError::InvalidBatch {
                reason: "dict column slice out of bounds",
            });
        }
        let codes = self.codes[offset..offset + len].to_vec();
        let nulls = slice_optional_bitmap(self.nulls.as_ref(), offset, len)?;
        Ok(Self {
            values: Arc::clone(&self.values),
            codes,
            nulls,
        })
    }

    fn memory_bytes(&self) -> usize {
        self.values.memory_bytes()
            + self.codes.len() * 4
            + self.nulls.as_ref().map_or(0, Bitmap::memory_bytes)
    }
}

/// Run-length encoded column (`run_ends.len() == values.len()`; when non-empty,
/// `run_ends[0] > 0` and `run_ends` is strictly increasing).
#[derive(Clone, PartialEq)]
pub struct DecodedRleColumn {
    values: Arc<DecodedFlatColumn>,
    run_ends: Vec<u32>,
}

impl fmt::Debug for DecodedRleColumn {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DecodedRleColumn")
            .field("len", &self.len())
            .field("run_count", &self.run_ends.len())
            .field("values", &self.values)
            .finish()
    }
}

impl DecodedRleColumn {
    /// Validates `run_ends.len() == values.len()`, `run_ends[0] > 0` when non-empty,
    /// and strictly increasing `run_ends`.
    pub fn try_new(
        values: Arc<DecodedFlatColumn>,
        run_ends: Vec<u32>,
    ) -> Result<Self, FormatError> {
        if run_ends.len() != values.len() {
            return Err(FormatError::InvalidBatch {
                reason: "rle run_ends length must match values length",
            });
        }
        if let Some(&first) = run_ends.first() {
            if first == 0 {
                return Err(FormatError::InvalidBatch {
                    reason: "rle first run_end must be greater than 0",
                });
            }
            for w in run_ends.windows(2) {
                if w[0] >= w[1] {
                    return Err(FormatError::InvalidBatch {
                        reason: "rle run_ends must be strictly increasing",
                    });
                }
            }
        }
        Ok(Self { values, run_ends })
    }

    /// One value per run (null runs encoded via `values.nulls()`).
    #[inline(always)]
    pub fn values(&self) -> &Arc<DecodedFlatColumn> {
        &self.values
    }

    /// Exclusive end row index of each run.
    pub fn run_ends(&self) -> &[u32] {
        &self.run_ends
    }

    /// True if any run is null.
    #[inline(always)]
    pub fn has_nulls(&self) -> bool {
        self.values.has_nulls()
    }

    /// Logical materialized byte size of this RLE column (exact for `Utf8`/`Binary`).
    pub(crate) fn logical_materialized_bytes(&self) -> Result<usize, FormatError> {
        logical_rle_parts_bytes(&self.values, &self.run_ends)
    }

    /// Materializes the RLE column into a flat column.
    pub fn materialize(&self) -> Result<DecodedFlatColumn, FormatError> {
        let len = self.len();
        if len == 0 {
            return Ok(DecodedFlatColumn::empty(&self.data_type()));
        }
        let dt = self.data_type();
        if matches!(dt, PhysicalType::Null) {
            return DecodedFlatColumn::try_all_nulls(&dt, len);
        }
        check_max_batch_decoded_bytes(self.logical_materialized_bytes()?)?;
        let mut indices = Vec::with_capacity(len);
        let mut prev = 0u32;
        for (run_idx, &end) in self.run_ends.iter().enumerate() {
            let count = (end - prev) as usize;
            indices.resize(indices.len() + count, run_idx as u32);
            prev = end;
        }
        self.values.take(&indices, None)
    }

    /// Logical row count.
    #[inline(always)]
    pub fn len(&self) -> usize {
        self.run_ends.last().copied().unwrap_or(0) as usize
    }

    /// True when `len() == 0`.
    #[inline(always)]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Consumes `DecodedRleColumn` into `(values, run_ends)` zero-copy.
    pub fn into_parts(self) -> (Arc<DecodedFlatColumn>, Vec<u32>) {
        (self.values, self.run_ends)
    }

    fn data_type(&self) -> PhysicalType {
        self.values.data_type()
    }

    fn is_null(&self, row: usize) -> bool {
        if row >= self.len() {
            return false;
        }
        let run_idx = self.run_ends.partition_point(|&end| (end as usize) <= row);
        self.values.is_null(run_idx)
    }

    fn get_scalar(&self, row: usize) -> Result<ScalarValue, FormatError> {
        if row >= self.len() {
            return Err(FormatError::InvalidBatch {
                reason: "row index out of bounds",
            });
        }
        let run_idx = self.run_ends.partition_point(|&end| (end as usize) <= row);
        self.values.get_scalar(run_idx)
    }

    fn slice(&self, offset: usize, len: usize) -> Result<Self, FormatError> {
        if offset.checked_add(len).is_none_or(|end| end > self.len()) {
            return Err(FormatError::InvalidBatch {
                reason: "rle column slice out of bounds",
            });
        }
        if len == 0 {
            return Ok(Self {
                values: Arc::new(DecodedFlatColumn::empty(&self.data_type())),
                run_ends: Vec::new(),
            });
        }
        let end_row = offset + len;
        let first_run = self
            .run_ends
            .partition_point(|&end| (end as usize) <= offset);
        let last_run = self
            .run_ends
            .partition_point(|&end| (end as usize) < end_row);
        let run_count = last_run - first_run + 1;
        let new_values = self.values.slice(first_run, run_count)?;
        let new_run_ends = self.run_ends[first_run..=last_run]
            .iter()
            .map(|&re| ((re as usize).min(end_row) - offset) as u32)
            .collect();
        Ok(Self {
            values: Arc::new(new_values),
            run_ends: new_run_ends,
        })
    }

    fn memory_bytes(&self) -> usize {
        self.values.memory_bytes() + self.run_ends.len() * 4
    }
}

/// One column in a [`DecodedBatch`].
#[derive(Clone, PartialEq)]
pub enum DecodedColumn {
    /// Flat uncompressed buffers.
    Flat(DecodedFlatColumn),
    /// Single value repeated `len` times.
    Const {
        /// Repeated scalar value.
        value: ScalarValue,
        /// Logical row count.
        len: usize,
    },
    /// Dictionary-encoded values.
    Dict(DecodedDictColumn),
    /// Run-length encoded values.
    Rle(DecodedRleColumn),
}

impl fmt::Debug for DecodedColumn {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Flat(c) => f.debug_tuple("Flat").field(c).finish(),
            Self::Const { value, len } => f
                .debug_struct("Const")
                .field("value", value)
                .field("len", len)
                .finish(),
            Self::Dict(d) => f.debug_tuple("Dict").field(d).finish(),
            Self::Rle(r) => f.debug_tuple("Rle").field(r).finish(),
        }
    }
}

impl DecodedColumn {
    /// Validates `len <= u32::MAX` and `value.data_type().validate(MAX_NESTING_DEPTH)`
    /// (plus nested scalar/decimal bounds).
    pub fn try_new_const(value: ScalarValue, len: usize) -> Result<Self, FormatError> {
        if len > u32::MAX as usize {
            return Err(FormatError::Overflow {
                reason: "const column length exceeds u32::MAX",
            });
        }
        value.validate(MAX_NESTING_DEPTH)?;
        Ok(Self::Const { value, len })
    }

    /// Empty flat column (0 rows) for `dt`.
    pub fn empty(dt: &PhysicalType) -> Self {
        Self::Flat(DecodedFlatColumn::empty(dt))
    }

    /// All-null flat column of `len` rows (`try_all_nulls(dt, 0)? == empty(dt)`).
    pub fn try_all_nulls(dt: &PhysicalType, len: usize) -> Result<Self, FormatError> {
        Ok(Self::Flat(DecodedFlatColumn::try_all_nulls(dt, len)?))
    }

    fn validate_with_depth(&self, max_depth: usize) -> Result<(), FormatError> {
        match self {
            Self::Flat(f) => f.validate_with_depth(max_depth),
            Self::Const { value, .. } => value.validate(max_depth),
            Self::Dict(d) => d.values.validate_with_depth(max_depth),
            Self::Rle(r) => r.values.validate_with_depth(max_depth),
        }
    }

    /// Logical row count.
    #[inline(always)]
    pub fn len(&self) -> usize {
        match self {
            Self::Flat(f) => f.len(),
            Self::Const { len, .. } => *len,
            Self::Dict(d) => d.len(),
            Self::Rle(r) => r.len(),
        }
    }

    /// True when `len() == 0`.
    #[inline(always)]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// True if at least one row in `0..len` is null.
    #[inline(always)]
    pub fn has_nulls(&self) -> bool {
        match self {
            Self::Flat(f) => f.has_nulls(),
            Self::Const { value, len } => *len > 0 && value.is_null(),
            Self::Dict(d) => d.has_nulls(),
            Self::Rle(r) => r.has_nulls(),
        }
    }

    /// True iff `row < self.len()` and that row is null.
    #[inline(always)]
    pub fn is_null(&self, row: usize) -> bool {
        match self {
            Self::Flat(f) => f.is_null(row),
            Self::Const { value, len } => row < *len && value.is_null(),
            Self::Dict(d) => d.is_null(row),
            Self::Rle(r) => r.is_null(row),
        }
    }

    /// Concrete [`PhysicalType`].
    pub fn data_type(&self) -> PhysicalType {
        match self {
            Self::Flat(f) => f.data_type(),
            Self::Const { value, .. } => value.data_type(),
            Self::Dict(d) => d.data_type(),
            Self::Rle(r) => r.data_type(),
        }
    }

    /// Returns `true` if this column has physical type `expected`, without heap allocations.
    pub(crate) fn matches_type(&self, expected: &PhysicalType) -> bool {
        match self {
            Self::Flat(f) => f.matches_type(expected),
            Self::Const { value, .. } => value.matches_type(expected),
            Self::Dict(d) => d.values.matches_type(expected),
            Self::Rle(r) => r.values.matches_type(expected),
        }
    }

    /// Slices `offset..offset + len` (`Const` is `O(1)`).
    pub fn slice(&self, offset: usize, len: usize) -> Result<Self, FormatError> {
        match self {
            Self::Flat(f) => Ok(Self::Flat(f.slice(offset, len)?)),
            Self::Const {
                value,
                len: cur_len,
            } => {
                if offset.checked_add(len).is_none_or(|end| end > *cur_len) {
                    return Err(FormatError::InvalidBatch {
                        reason: "const column slice out of bounds",
                    });
                }
                Ok(Self::Const {
                    value: value.clone(),
                    len,
                })
            }
            Self::Dict(d) => Ok(Self::Dict(d.slice(offset, len)?)),
            Self::Rle(r) => Ok(Self::Rle(r.slice(offset, len)?)),
        }
    }

    /// Materializes `self` into a [`DecodedFlatColumn`].
    pub fn materialize(&self) -> Result<DecodedFlatColumn, FormatError> {
        match self {
            Self::Flat(f) => Ok(f.clone()),
            Self::Const { value, len } => {
                value.validate(MAX_NESTING_DEPTH)?;
                if value.is_null() {
                    return DecodedFlatColumn::try_all_nulls(&value.data_type(), *len);
                }
                check_max_batch_decoded_bytes(logical_const_materialized_bytes(value, *len)?)?;
                let one = flat_from_scalar_one(value)?;
                let indices = vec![0u32; *len];
                one.take(&indices, None)
            }
            Self::Dict(d) => {
                if let Some(code_nulls) = d.nulls() {
                    d.values()
                        .take_with_mask::<dyn MemoryBudget>(d.codes(), Some(code_nulls), None)
                } else {
                    d.values().take(d.codes(), None)
                }
            }
            Self::Rle(r) => r.materialize(),
        }
    }

    /// Preserves `Const` (`O(1)` length change, checking `indices` in bounds);
    /// materializes `Flat`/`Dict`/`Rle` into `DecodedColumn::Flat(...)` using the same
    /// snapshot/pre-check/rollback/reconcile `budget` contract as [`DecodedFlatColumn::take`].
    pub fn take(
        &self,
        indices: &[u32],
        budget: Option<&mut dyn MemoryBudget>,
    ) -> Result<Self, FormatError> {
        self.take_inner(indices, budget)
    }

    fn take_inner<B: MemoryBudget + ?Sized>(
        &self,
        indices: &[u32],
        budget: Option<&mut B>,
    ) -> Result<Self, FormatError> {
        self.take_with_mask_inner(indices, None, budget)
    }

    fn take_with_mask_inner<B: MemoryBudget + ?Sized>(
        &self,
        indices: &[u32],
        valid_mask: Option<&Bitmap>,
        mut budget: Option<&mut B>,
    ) -> Result<Self, FormatError> {
        if let Some(mask) = valid_mask
            && mask.len() != indices.len()
        {
            return Err(FormatError::InvalidBatch {
                reason: "take null_mask length mismatch",
            });
        }
        let before = budget.as_ref().map_or(0, |b| b.size());
        match self {
            Self::Flat(f) => Ok(Self::Flat(f.take_with_mask(indices, valid_mask, budget)?)),
            Self::Const { value, len } => {
                if let Err(err) = value.validate(MAX_NESTING_DEPTH) {
                    rollback_budget(budget, before);
                    return Err(err);
                }
                for (out_pos, &idx) in indices.iter().enumerate() {
                    if valid_mask.is_none_or(|m| m.get(out_pos)) && (idx as usize) >= *len {
                        rollback_budget(budget, before);
                        return Err(FormatError::InvalidBatch {
                            reason: "take index out of bounds",
                        });
                    }
                }
                if let Some(mask) = valid_mask
                    && !mask.all_ones()
                    && !value.is_null()
                {
                    if mask.all_zeros() {
                        reconcile_budget(budget, before, 0)?;
                        return Ok(Self::Const {
                            value: ScalarValue::Null(value.data_type()),
                            len: indices.len(),
                        });
                    }
                    let one = match flat_from_scalar_one(value) {
                        Ok(c) => c,
                        Err(err) => {
                            rollback_budget(budget, before);
                            return Err(err);
                        }
                    };
                    let zero_indices = vec![0u32; indices.len()];
                    let out = match one.take_with_mask(
                        &zero_indices,
                        Some(mask),
                        budget.as_deref_mut(),
                    ) {
                        Ok(c) => c,
                        Err(err) => {
                            rollback_budget(budget, before);
                            return Err(err);
                        }
                    };
                    reconcile_budget(budget, before, out.memory_bytes())?;
                    return Ok(Self::Flat(out));
                }
                reconcile_budget(budget, before, value.heap_bytes())?;
                Ok(Self::Const {
                    value: value.clone(),
                    len: indices.len(),
                })
            }
            Self::Dict(d) => {
                for (out_pos, &idx) in indices.iter().enumerate() {
                    if valid_mask.is_none_or(|m| m.get(out_pos)) && (idx as usize) >= d.len() {
                        rollback_budget(budget, before);
                        return Err(FormatError::InvalidBatch {
                            reason: "take index out of bounds",
                        });
                    }
                }
                let idx_bytes =
                    match checked_mul_bytes(indices.len(), 4, "dict take scratch overflow") {
                        Ok(b) => b,
                        Err(err) => {
                            rollback_budget(budget, before);
                            return Err(err);
                        }
                    };
                let has_out_mask = valid_mask.is_some() || d.nulls().is_some();
                let mask_bytes = if has_out_mask {
                    indices.len().div_ceil(64) * 8
                } else {
                    0
                };
                let scratch_bytes =
                    match checked_add_bytes(idx_bytes, mask_bytes, "dict take scratch overflow") {
                        Ok(b) => b,
                        Err(err) => {
                            rollback_budget(budget, before);
                            return Err(err);
                        }
                    };
                if let Err(err) = reconcile_budget(budget.as_deref_mut(), before, scratch_bytes) {
                    rollback_budget(budget, before);
                    return Err(err);
                }

                let mut dict_indices = Vec::with_capacity(indices.len());
                let out = if has_out_mask {
                    let mut mask = Bitmap::new_ones(indices.len());
                    for (out_pos, &idx) in indices.iter().enumerate() {
                        let row = idx as usize;
                        let masked_out = valid_mask.is_some_and(|m| !m.get(out_pos));
                        if masked_out || d.nulls().is_some_and(|dn| !dn.get(row)) {
                            let _ = mask.set(out_pos, false);
                            dict_indices.push(0);
                        } else {
                            dict_indices.push(d.codes()[row]);
                        }
                    }
                    let res = d.values().take_with_mask(
                        &dict_indices,
                        Some(&mask),
                        budget.as_deref_mut(),
                    );
                    drop(mask);
                    res
                } else {
                    for &idx in indices {
                        dict_indices.push(d.codes()[idx as usize]);
                    }
                    d.values()
                        .take_with_mask(&dict_indices, None, budget.as_deref_mut())
                };
                drop(dict_indices);
                let out = match out {
                    Ok(c) => c,
                    Err(err) => {
                        rollback_budget(budget, before);
                        return Err(err);
                    }
                };
                reconcile_budget(budget, before, out.memory_bytes())?;
                Ok(Self::Flat(out))
            }
            Self::Rle(r) => {
                for (out_pos, &idx) in indices.iter().enumerate() {
                    if valid_mask.is_none_or(|m| m.get(out_pos)) && (idx as usize) >= r.len() {
                        rollback_budget(budget, before);
                        return Err(FormatError::InvalidBatch {
                            reason: "take index out of bounds",
                        });
                    }
                }
                if valid_mask.is_some_and(Bitmap::all_zeros) {
                    reconcile_budget(budget, before, 0)?;
                    return Ok(Self::Const {
                        value: ScalarValue::Null(r.data_type()),
                        len: indices.len(),
                    });
                }
                let scratch_bytes =
                    match checked_mul_bytes(indices.len(), 4, "rle take scratch overflow") {
                        Ok(b) => b,
                        Err(err) => {
                            rollback_budget(budget, before);
                            return Err(err);
                        }
                    };
                if let Err(err) = reconcile_budget(budget.as_deref_mut(), before, scratch_bytes) {
                    rollback_budget(budget, before);
                    return Err(err);
                }

                let mut run_indices = Vec::with_capacity(indices.len());
                for (out_pos, &idx) in indices.iter().enumerate() {
                    if valid_mask.is_some_and(|m| !m.get(out_pos)) {
                        run_indices.push(0);
                    } else {
                        let row = idx as usize;
                        let run_idx = r.run_ends().partition_point(|&end| (end as usize) <= row);
                        run_indices.push(run_idx as u32);
                    }
                }
                let out =
                    match r
                        .values()
                        .take_with_mask(&run_indices, valid_mask, budget.as_deref_mut())
                    {
                        Ok(c) => c,
                        Err(err) => {
                            rollback_budget(budget, before);
                            return Err(err);
                        }
                    };
                drop(run_indices);
                reconcile_budget(budget, before, out.memory_bytes())?;
                Ok(Self::Flat(out))
            }
        }
    }

    /// Extracts row `row` as a [`ScalarValue`].
    pub fn get_scalar(&self, row: usize) -> Result<ScalarValue, FormatError> {
        match self {
            Self::Flat(f) => f.get_scalar(row),
            Self::Const { value, len } => {
                if row >= *len {
                    return Err(FormatError::InvalidBatch {
                        reason: "row index out of bounds",
                    });
                }
                Ok(value.clone())
            }
            Self::Dict(d) => d.get_scalar(row),
            Self::Rle(r) => r.get_scalar(row),
        }
    }

    /// NaN-aware, encoding-independent semantic equality across `0..len`
    /// (treating `Utf8` and `Utf8Raw` as equal whenever their byte slices match).
    ///
    /// Cross-encoding and nested `List` comparison assumes valid UTF-8 on active rows
    /// (invalid UTF-8 returns `false`).
    pub fn semantic_eq(&self, other: &Self) -> bool {
        if self.data_type() != other.data_type() || self.len() != other.len() {
            return false;
        }
        match (self, other) {
            (Self::Flat(a), Self::Flat(b)) => a.semantic_eq(b),
            (Self::Const { value: a, len: la }, Self::Const { value: b, .. }) => {
                *la == 0 || a.semantic_eq(b)
            }
            _ => (0..self.len()).all(|row| {
                matches!(
                    (self.get_scalar(row), other.get_scalar(row)),
                    (Ok(a), Ok(b)) if a.semantic_eq(&b)
                )
            }),
        }
    }

    /// Deterministic logical heap bytes.
    pub fn memory_bytes(&self) -> usize {
        match self {
            Self::Flat(f) => f.memory_bytes(),
            Self::Const { value, .. } => value.heap_bytes(),
            Self::Dict(d) => d.memory_bytes(),
            Self::Rle(r) => r.memory_bytes(),
        }
    }

    fn validate_utf8(self) -> Result<Self, FormatError> {
        match self {
            Self::Flat(f) => Ok(Self::Flat(f.validate_utf8()?)),
            Self::Const { value, len } => Ok(Self::Const { value, len }),
            Self::Dict(d) => {
                let (values, codes, nulls) = d.into_parts();
                let values = validate_flat_arc(values)?;
                Ok(Self::Dict(DecodedDictColumn {
                    values,
                    codes,
                    nulls,
                }))
            }
            Self::Rle(r) => {
                let (values, run_ends) = r.into_parts();
                let values = validate_flat_arc(values)?;
                Ok(Self::Rle(DecodedRleColumn { values, run_ends }))
            }
        }
    }
}

fn validate_flat_arc(arc: Arc<DecodedFlatColumn>) -> Result<Arc<DecodedFlatColumn>, FormatError> {
    match Arc::try_unwrap(arc) {
        Ok(fc) => Ok(Arc::new(fc.validate_utf8()?)),
        Err(shared) => Ok(Arc::new(shared.as_ref().clone().validate_utf8()?)),
    }
}

fn flat_from_scalar_one(value: &ScalarValue) -> Result<DecodedFlatColumn, FormatError> {
    flat_from_scalar_slice(&value.data_type(), std::slice::from_ref(value))
}

fn flat_from_scalar_slice(
    data_type: &PhysicalType,
    values: &[ScalarValue],
) -> Result<DecodedFlatColumn, FormatError> {
    data_type.validate(MAX_NESTING_DEPTH)?;
    let len = values.len();
    let mut nulls = Bitmap::new_ones(len);
    for (i, v) in values.iter().enumerate() {
        if v.is_null() {
            if v.data_type() != *data_type {
                return Err(FormatError::InvalidBatch {
                    reason: "null scalar data type mismatch",
                });
            }
            let _ = nulls.set(i, false);
        } else if v.data_type() != *data_type {
            return Err(FormatError::InvalidBatch {
                reason: "scalar data type mismatch",
            });
        }
    }
    let nulls_opt = if matches!(data_type, PhysicalType::Null) || nulls.all_ones() {
        None
    } else {
        Some(nulls)
    };

    let data = match data_type {
        PhysicalType::Null => DecodedFlat::Null(len),
        PhysicalType::Bool => {
            let mut bm = Bitmap::new_zeroed(len);
            for (i, v) in values.iter().enumerate() {
                if let ScalarValue::Bool(b) = v
                    && *b
                {
                    let _ = bm.set(i, true);
                }
            }
            DecodedFlat::Bool(bm)
        }
        PhysicalType::Int8 => DecodedFlat::Int8(
            values
                .iter()
                .map(|v| match v {
                    ScalarValue::Int8(x) => *x,
                    _ => 0,
                })
                .collect(),
        ),
        PhysicalType::Int16 => DecodedFlat::Int16(
            values
                .iter()
                .map(|v| match v {
                    ScalarValue::Int16(x) => *x,
                    _ => 0,
                })
                .collect(),
        ),
        PhysicalType::Int32 => DecodedFlat::Int32(
            values
                .iter()
                .map(|v| match v {
                    ScalarValue::Int32(x) => *x,
                    _ => 0,
                })
                .collect(),
        ),
        PhysicalType::Int64 => DecodedFlat::Int64(
            values
                .iter()
                .map(|v| match v {
                    ScalarValue::Int64(x) => *x,
                    _ => 0,
                })
                .collect(),
        ),
        PhysicalType::UInt8 => DecodedFlat::UInt8(
            values
                .iter()
                .map(|v| match v {
                    ScalarValue::UInt8(x) => *x,
                    _ => 0,
                })
                .collect(),
        ),
        PhysicalType::UInt16 => DecodedFlat::UInt16(
            values
                .iter()
                .map(|v| match v {
                    ScalarValue::UInt16(x) => *x,
                    _ => 0,
                })
                .collect(),
        ),
        PhysicalType::UInt32 => DecodedFlat::UInt32(
            values
                .iter()
                .map(|v| match v {
                    ScalarValue::UInt32(x) => *x,
                    _ => 0,
                })
                .collect(),
        ),
        PhysicalType::UInt64 => DecodedFlat::UInt64(
            values
                .iter()
                .map(|v| match v {
                    ScalarValue::UInt64(x) => *x,
                    _ => 0,
                })
                .collect(),
        ),
        PhysicalType::Float16 => DecodedFlat::Float16(
            values
                .iter()
                .map(|v| match v {
                    ScalarValue::Float16(x) => *x,
                    _ => 0,
                })
                .collect(),
        ),
        PhysicalType::Float32 => DecodedFlat::Float32(
            values
                .iter()
                .map(|v| match v {
                    ScalarValue::Float32(x) => *x,
                    _ => 0.0,
                })
                .collect(),
        ),
        PhysicalType::Float64 => DecodedFlat::Float64(
            values
                .iter()
                .map(|v| match v {
                    ScalarValue::Float64(x) => *x,
                    _ => 0.0,
                })
                .collect(),
        ),
        PhysicalType::Decimal128 { precision, scale } => DecodedFlat::Decimal128 {
            values: values
                .iter()
                .map(|v| match v {
                    ScalarValue::Decimal128 { value, .. } => *value,
                    _ => 0,
                })
                .collect(),
            precision: *precision,
            scale: *scale,
        },
        PhysicalType::Decimal256 { precision, scale } => DecodedFlat::Decimal256 {
            values: values
                .iter()
                .map(|v| match v {
                    ScalarValue::Decimal256 { value, .. } => *value,
                    _ => [0u8; 32],
                })
                .collect(),
            precision: *precision,
            scale: *scale,
        },
        PhysicalType::Date32 => DecodedFlat::Date32(
            values
                .iter()
                .map(|v| match v {
                    ScalarValue::Date32(x) => *x,
                    _ => 0,
                })
                .collect(),
        ),
        PhysicalType::Date64 => DecodedFlat::Date64(
            values
                .iter()
                .map(|v| match v {
                    ScalarValue::Date64(x) => *x,
                    _ => 0,
                })
                .collect(),
        ),
        PhysicalType::Time32(unit) => DecodedFlat::Time32 {
            values: values
                .iter()
                .map(|v| match v {
                    ScalarValue::Time32 { value, .. } => *value,
                    _ => 0,
                })
                .collect(),
            unit: *unit,
        },
        PhysicalType::Time64(unit) => DecodedFlat::Time64 {
            values: values
                .iter()
                .map(|v| match v {
                    ScalarValue::Time64 { value, .. } => *value,
                    _ => 0,
                })
                .collect(),
            unit: *unit,
        },
        PhysicalType::Timestamp { unit, tz } => DecodedFlat::Timestamp {
            values: values
                .iter()
                .map(|v| match v {
                    ScalarValue::Timestamp { value, .. } => *value,
                    _ => 0,
                })
                .collect(),
            unit: *unit,
            tz: tz.clone(),
        },
        PhysicalType::Duration(unit) => DecodedFlat::Duration {
            values: values
                .iter()
                .map(|v| match v {
                    ScalarValue::Duration { value, .. } => *value,
                    _ => 0,
                })
                .collect(),
            unit: *unit,
        },
        PhysicalType::Interval => DecodedFlat::Interval(
            values
                .iter()
                .map(|v| match v {
                    ScalarValue::Interval(x) => *x,
                    _ => Interval::default(),
                })
                .collect(),
        ),
        PhysicalType::Utf8 => DecodedFlat::Utf8(Utf8Buffer::try_from_slices(values.iter().map(
            |v| match v {
                ScalarValue::Utf8(s) => s.as_str(),
                _ => "",
            },
        ))?),
        PhysicalType::Binary => DecodedFlat::Binary(BinaryBuffer::try_from_slices(
            values.iter().map(|v| match v {
                ScalarValue::Binary(b) => b.as_slice(),
                _ => &[],
            }),
        )?),
        PhysicalType::FixedSizeBinary(width) => {
            let w = *width as usize;
            let byte_len = checked_mul_bytes(len, w, "fixed binary scalar byte length overflow")?;
            let mut bytes = Vec::with_capacity(byte_len);
            for v in values {
                match v {
                    ScalarValue::FixedSizeBinary(b) if b.len() == w => bytes.extend_from_slice(b),
                    ScalarValue::FixedSizeBinary(_) => {
                        return Err(FormatError::InvalidBatch {
                            reason: "FixedSizeBinary scalar width mismatch",
                        });
                    }
                    _ => bytes.resize(bytes.len() + w, 0),
                }
            }
            DecodedFlat::FixedSizeBinary(FixedBinaryBuffer {
                width: *width,
                bytes,
            })
        }
        PhysicalType::List(inner) => {
            let mut offsets = Vec::with_capacity(len + 1);
            offsets.push(0);
            let mut child_scalars = Vec::new();
            for v in values {
                if let ScalarValue::List { values: items, .. } = v {
                    child_scalars.extend(items.iter().cloned());
                }
                let end = checked_u32(child_scalars.len(), "list scalar length exceeds u32::MAX")?;
                offsets.push(end);
            }
            let child_col = flat_from_scalar_slice(inner, &child_scalars)?;
            DecodedFlat::List(Box::new(DecodedList {
                item_type: (**inner).clone(),
                offsets,
                values: Box::new(DecodedColumn::Flat(child_col)),
            }))
        }
        PhysicalType::FixedSizeList {
            item_type,
            len: list_len,
        } => {
            let stride = *list_len as usize;
            let total_child =
                checked_mul_bytes(len, stride, "fixed size list scalar child count overflow")?;
            let _ = checked_u32(
                total_child,
                "fixed size list scalar child count exceeds u32::MAX",
            )?;
            let mut child_scalars = Vec::with_capacity(total_child);
            for v in values {
                match v {
                    ScalarValue::Null(_) => {
                        for _ in 0..stride {
                            child_scalars.push(ScalarValue::Null((**item_type).clone()));
                        }
                    }
                    ScalarValue::FixedSizeList {
                        values: items,
                        len: v_len,
                        ..
                    } => {
                        if v_len != list_len || items.len() != stride {
                            return Err(FormatError::InvalidBatch {
                                reason: "FixedSizeList scalar length mismatch",
                            });
                        }
                        child_scalars.extend(items.iter().cloned());
                    }
                    _ => {
                        return Err(FormatError::InvalidBatch {
                            reason: "scalar data type mismatch",
                        });
                    }
                }
            }
            let child_col = flat_from_scalar_slice(item_type, &child_scalars)?;
            DecodedFlat::FixedSizeList {
                item_type: (**item_type).clone(),
                len: *list_len,
                values: Box::new(DecodedColumn::Flat(child_col)),
            }
        }
        PhysicalType::Map {
            key_type,
            value_type,
            value_nullable,
        } => {
            if data_type.is_map_utf8() {
                let mut offsets = Vec::with_capacity(len + 1);
                offsets.push(0);
                let mut keys: Vec<&str> = Vec::new();
                let mut vals: Vec<&str> = Vec::new();
                let mut val_valid = Vec::new();
                for v in values {
                    if let ScalarValue::Map(m) = v {
                        for (k, mv) in &m.entries {
                            let ScalarValue::Utf8(ks) = k else {
                                return Err(FormatError::InvalidBatch {
                                    reason: "map scalar key type does not match key_type",
                                });
                            };
                            keys.push(ks.as_str());
                            match mv {
                                ScalarValue::Utf8(vs) => {
                                    vals.push(vs.as_str());
                                    val_valid.push(true);
                                }
                                ScalarValue::Null(dt) if *dt == PhysicalType::Utf8 => {
                                    vals.push("");
                                    val_valid.push(false);
                                }
                                _ => {
                                    return Err(FormatError::InvalidBatch {
                                        reason: "map scalar value type does not match value_type",
                                    });
                                }
                            }
                        }
                    }
                    let end = checked_u32(keys.len(), "map scalar entries exceed u32::MAX")?;
                    offsets.push(end);
                }
                let keys_data = RawUtf8Buffer::try_from_slices(keys)?;
                let vals_data = RawUtf8Buffer::try_from_slices(vals)?;
                let val_nulls = Bitmap::from_bools(&val_valid);
                let map = MapUtf8Buffer::try_new(offsets, keys_data, vals_data, Some(val_nulls))?;
                DecodedFlat::MapUtf8(Box::new(map))
            } else {
                let mut offsets = Vec::with_capacity(len + 1);
                offsets.push(0);
                let mut key_scalars = Vec::new();
                let mut val_scalars = Vec::new();
                for v in values {
                    if let ScalarValue::Map(m) = v {
                        for (k, mv) in &m.entries {
                            if k.is_null() {
                                return Err(FormatError::InvalidBatch {
                                    reason: "map scalar key cannot be null",
                                });
                            }
                            if !*value_nullable && mv.is_null() {
                                return Err(FormatError::InvalidBatch {
                                    reason: "non-nullable map scalar has null value",
                                });
                            }
                            key_scalars.push(k.clone());
                            val_scalars.push(mv.clone());
                        }
                    }
                    let end = checked_u32(key_scalars.len(), "map scalar entries exceed u32::MAX")?;
                    offsets.push(end);
                }
                let keys_col = flat_from_scalar_slice(key_type, &key_scalars)?;
                let vals_col = flat_from_scalar_slice(value_type, &val_scalars)?;
                DecodedFlat::Map(Box::new(DecodedMap {
                    key_type: (**key_type).clone(),
                    value_type: (**value_type).clone(),
                    value_nullable: *value_nullable,
                    offsets,
                    keys: Box::new(DecodedColumn::Flat(keys_col)),
                    values: Box::new(DecodedColumn::Flat(vals_col)),
                }))
            }
        }
        PhysicalType::Struct(fields) => {
            let mut field_scalars: Vec<Vec<ScalarValue>> =
                vec![Vec::with_capacity(len); fields.len()];
            for v in values {
                match v {
                    ScalarValue::Null(_) => {
                        for (idx, f) in fields.iter().enumerate() {
                            field_scalars[idx].push(ScalarValue::Null(f.data_type.clone()));
                        }
                    }
                    ScalarValue::Struct {
                        fields: vf,
                        values: vv,
                    } => {
                        if vf != fields || vv.len() != fields.len() {
                            return Err(FormatError::InvalidBatch {
                                reason: "struct scalar fields mismatch",
                            });
                        }
                        for (idx, sv) in vv.iter().enumerate() {
                            field_scalars[idx].push(sv.clone());
                        }
                    }
                    _ => {
                        return Err(FormatError::InvalidBatch {
                            reason: "scalar data type mismatch",
                        });
                    }
                }
            }
            let mut columns = Vec::with_capacity(fields.len());
            for (idx, f) in fields.iter().enumerate() {
                let col = flat_from_scalar_slice(&f.data_type, &field_scalars[idx])?;
                columns.push(DecodedColumn::Flat(col));
            }
            DecodedFlat::Struct(Box::new(DecodedStruct {
                fields: fields.clone(),
                columns,
                row_count: len,
            }))
        }
    };

    DecodedFlatColumn::try_new(data, nulls_opt)
}

/// Active row filter attached to a [`DecodedBatch`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Selection {
    /// Every row `0..raw_len` is active in natural order.
    All,
    /// Bit `i == 1` means row `i` is active.
    Mask(Bitmap),
    /// Active row indices.
    Indices(Vec<u32>),
}

impl Selection {
    /// True when every row `0..raw_len` is active in natural order.
    pub fn is_all(&self, raw_len: usize) -> bool {
        match self {
            Self::All => true,
            Self::Mask(m) => m.len() == raw_len && m.all_ones(),
            Self::Indices(idx) => {
                if idx.len() != raw_len {
                    return false;
                }
                idx.iter().enumerate().all(|(i, &v)| v as usize == i)
            }
        }
    }

    pub(crate) fn validate(&self, raw_len: usize) -> Result<(), FormatError> {
        if raw_len > u32::MAX as usize {
            return Err(FormatError::Overflow {
                reason: "raw length exceeds u32::MAX",
            });
        }
        match self {
            Self::All => Ok(()),
            Self::Mask(m) => {
                if m.len() != raw_len {
                    return Err(FormatError::InvalidBatch {
                        reason: "selection mask length does not match raw length",
                    });
                }
                Ok(())
            }
            Self::Indices(idx) => {
                for &i in idx {
                    if (i as usize) >= raw_len {
                        return Err(FormatError::InvalidBatch {
                            reason: "selection index out of bounds",
                        });
                    }
                }
                Ok(())
            }
        }
    }

    fn active_len(&self, raw_len: usize) -> usize {
        match self {
            Self::All => raw_len,
            Self::Mask(m) => m.count_ones(),
            Self::Indices(idx) => idx.len(),
        }
    }

    fn to_indices(&self, raw_len: usize) -> Result<Vec<u32>, FormatError> {
        self.validate(raw_len)?;
        match self {
            Self::All => Ok((0..raw_len as u32).collect()),
            Self::Mask(m) => Ok(m.iter_ones().map(|i| i as u32).collect()),
            Self::Indices(idx) => Ok(idx.clone()),
        }
    }

    fn slice(&self, raw_len: usize, offset: usize, len: usize) -> Result<Self, FormatError> {
        self.validate(raw_len)?;
        if offset.checked_add(len).is_none_or(|end| end > raw_len) {
            return Err(FormatError::InvalidBatch {
                reason: "selection slice out of bounds",
            });
        }
        match self {
            Self::All => Ok(Self::All),
            Self::Mask(m) => Ok(Self::Mask(m.slice(offset, len)?)),
            Self::Indices(idx) => {
                let end = offset + len;
                let sliced: Vec<u32> = idx
                    .iter()
                    .copied()
                    .filter_map(|i| {
                        let iu = i as usize;
                        if iu >= offset && iu < end {
                            Some((iu - offset) as u32)
                        } else {
                            None
                        }
                    })
                    .collect();
                Ok(Self::Indices(sliced))
            }
        }
    }

    fn memory_bytes(&self) -> usize {
        match self {
            Self::All => 0,
            Self::Mask(m) => m.memory_bytes(),
            Self::Indices(v) => v.len() * 4,
        }
    }
}

struct SeenPtrs<T: Copy + PartialEq> {
    inline: [T; 64],
    inline_len: usize,
    overflow: Vec<T>,
}

impl<T: Copy + PartialEq> SeenPtrs<T> {
    fn new(zero: T) -> Self {
        Self {
            inline: [zero; 64],
            inline_len: 0,
            overflow: Vec::new(),
        }
    }

    fn insert(&mut self, ptr: T) -> bool {
        if self.inline[..self.inline_len].contains(&ptr) || self.overflow.contains(&ptr) {
            return false;
        }
        if self.inline_len < self.inline.len() {
            self.inline[self.inline_len] = ptr;
            self.inline_len += 1;
        } else {
            self.overflow.push(ptr);
        }
        true
    }
}

fn dedup_flat_column_bytes(
    fc: &DecodedFlatColumn,
    seen_flats: &mut SeenPtrs<*const DecodedFlatColumn>,
) -> Result<usize, FormatError> {
    match fc.data() {
        DecodedFlat::List(l) => {
            let offsets_bytes = l
                .offsets
                .len()
                .checked_mul(4)
                .ok_or(FormatError::Overflow {
                    reason: "list column byte total overflow",
                })?;
            let nulls_bytes = fc.nulls().map_or(0, Bitmap::memory_bytes);
            let child_bytes = dedup_column_bytes(&l.values, seen_flats)?;
            offsets_bytes
                .checked_add(nulls_bytes)
                .and_then(|s| s.checked_add(child_bytes))
                .ok_or(FormatError::Overflow {
                    reason: "batch column byte total overflow",
                })
        }
        DecodedFlat::FixedSizeList { values, .. } => {
            let nulls_bytes = fc.nulls().map_or(0, Bitmap::memory_bytes);
            let child_bytes = dedup_column_bytes(values, seen_flats)?;
            nulls_bytes
                .checked_add(child_bytes)
                .ok_or(FormatError::Overflow {
                    reason: "batch column byte total overflow",
                })
        }
        DecodedFlat::Map(m) => {
            let offsets_bytes = m
                .offsets
                .len()
                .checked_mul(4)
                .ok_or(FormatError::Overflow {
                    reason: "map column byte total overflow",
                })?;
            let nulls_bytes = fc.nulls().map_or(0, Bitmap::memory_bytes);
            let key_bytes = dedup_column_bytes(&m.keys, seen_flats)?;
            let val_bytes = dedup_column_bytes(&m.values, seen_flats)?;
            offsets_bytes
                .checked_add(nulls_bytes)
                .and_then(|s| s.checked_add(key_bytes))
                .and_then(|s| s.checked_add(val_bytes))
                .ok_or(FormatError::Overflow {
                    reason: "batch column byte total overflow",
                })
        }
        DecodedFlat::Struct(s) => {
            let mut total = fc.nulls().map_or(0, Bitmap::memory_bytes);
            for col in &s.columns {
                let cb = dedup_column_bytes(col, seen_flats)?;
                total = total.checked_add(cb).ok_or(FormatError::Overflow {
                    reason: "batch column byte total overflow",
                })?;
            }
            Ok(total)
        }
        _ => Ok(fc.memory_bytes()),
    }
}

fn dedup_column_bytes(
    col: &DecodedColumn,
    seen_flats: &mut SeenPtrs<*const DecodedFlatColumn>,
) -> Result<usize, FormatError> {
    match col {
        DecodedColumn::Flat(fc) => dedup_flat_column_bytes(fc, seen_flats),
        DecodedColumn::Const { value, .. } => Ok(value.heap_bytes()),
        DecodedColumn::Dict(d) => {
            let codes_bytes = d
                .codes()
                .len()
                .checked_mul(4)
                .ok_or(FormatError::Overflow {
                    reason: "dict column byte total overflow",
                })?;
            let base = codes_bytes
                .checked_add(d.nulls().map_or(0, Bitmap::memory_bytes))
                .ok_or(FormatError::Overflow {
                    reason: "dict column byte total overflow",
                })?;
            if seen_flats.insert(Arc::as_ptr(d.values())) {
                base.checked_add(dedup_flat_column_bytes(d.values(), seen_flats)?)
                    .ok_or(FormatError::Overflow {
                        reason: "batch column byte total overflow",
                    })
            } else {
                Ok(base)
            }
        }
        DecodedColumn::Rle(r) => {
            let base = r
                .run_ends()
                .len()
                .checked_mul(4)
                .ok_or(FormatError::Overflow {
                    reason: "rle column byte total overflow",
                })?;
            if seen_flats.insert(Arc::as_ptr(r.values())) {
                base.checked_add(dedup_flat_column_bytes(r.values(), seen_flats)?)
                    .ok_or(FormatError::Overflow {
                        reason: "batch column byte total overflow",
                    })
            } else {
                Ok(base)
            }
        }
    }
}

fn validate_non_null_fields(
    schema: &FormatSchema,
    columns: &[Arc<DecodedColumn>],
    selection: &Selection,
) -> Result<(), FormatError> {
    for (field, col) in schema.fields().iter().zip(columns) {
        if !field.nullable && col.has_nulls() {
            let has_active_null = match selection {
                Selection::All => true,
                Selection::Mask(m) => m.iter_ones().any(|r| col.is_null(r)),
                Selection::Indices(idx) => idx.iter().any(|&r| col.is_null(r as usize)),
            };
            if has_active_null {
                return Err(FormatError::InvalidBatch {
                    reason: "null value in non-nullable column",
                });
            }
        }
    }
    Ok(())
}

/// Decoded columnar batch of rows with an attached [`Selection`] filter.
#[derive(Clone, PartialEq)]
pub struct DecodedBatch {
    schema: Arc<FormatSchema>,
    columns: Vec<Arc<DecodedColumn>>,
    raw_len: usize,
    selection: Selection,
}

impl fmt::Debug for DecodedBatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DecodedBatch")
            .field("schema", &self.schema)
            .field("columns", &self.columns)
            .field("raw_len", &self.raw_len)
            .field("selection", &self.selection)
            .finish()
    }
}

impl DecodedBatch {
    /// Wraps each [`DecodedColumn`] in `Arc::new` and validates all batch invariants.
    pub fn try_new(
        schema: Arc<FormatSchema>,
        columns: Vec<DecodedColumn>,
        raw_len: usize,
        selection: Selection,
    ) -> Result<Self, FormatError> {
        let shared = columns.into_iter().map(Arc::new).collect();
        Self::try_new_shared(schema, shared, raw_len, selection)
    }

    /// Zero-copy shared-column variant taking `Vec<Arc<DecodedColumn>>`.
    ///
    /// Validates `raw_len <= u32::MAX`, `columns.len() == schema.len()`, each `col.len() == raw_len`,
    /// `col.data_type() == field.data_type`, `selection` bounds, and checks `!field.nullable`
    /// only on active rows per `selection`.
    pub fn try_new_shared(
        schema: Arc<FormatSchema>,
        columns: Vec<Arc<DecodedColumn>>,
        raw_len: usize,
        selection: Selection,
    ) -> Result<Self, FormatError> {
        if raw_len > u32::MAX as usize {
            return Err(FormatError::Overflow {
                reason: "batch raw_len exceeds u32::MAX",
            });
        }
        if columns.len() != schema.len() {
            return Err(FormatError::InvalidBatch {
                reason: "column count does not match schema",
            });
        }
        selection.validate(raw_len)?;
        for (field, col) in schema.fields().iter().zip(&columns) {
            if col.len() != raw_len {
                return Err(FormatError::InvalidBatch {
                    reason: "column length does not match batch raw_len",
                });
            }
            if !col.matches_type(&field.data_type) {
                return Err(FormatError::InvalidBatch {
                    reason: "column data type does not match schema field",
                });
            }
            col.validate_with_depth(MAX_NESTING_DEPTH)?;
        }
        validate_non_null_fields(&schema, &columns, &selection)?;
        Ok(Self {
            schema,
            columns,
            raw_len,
            selection,
        })
    }

    /// Convenience constructor with `Selection::All`.
    ///
    /// Explicit `raw_len` is required so 0-column (`COUNT(*)`) batches with `raw_len > 0` work.
    pub fn try_new_all(
        schema: Arc<FormatSchema>,
        columns: Vec<DecodedColumn>,
        raw_len: usize,
    ) -> Result<Self, FormatError> {
        Self::try_new(schema, columns, raw_len, Selection::All)
    }

    /// Creates an empty batch (0 rows, empty flat column per field, `Selection::All`).
    pub fn empty(schema: Arc<FormatSchema>) -> Self {
        let columns = schema
            .fields()
            .iter()
            .map(|f| Arc::new(DecodedColumn::empty(&f.data_type)))
            .collect();
        Self {
            schema,
            columns,
            raw_len: 0,
            selection: Selection::All,
        }
    }

    /// Concatenates batches with identical schemas into one compacted `Selection::All` batch.
    ///
    /// Supports mixed `Utf8` + `Utf8Raw` (and `Const(Utf8)` + `Utf8Raw`), emitting `Utf8` only
    /// when all inputs are validated `Utf8`/`Const(Utf8)` and `Utf8Raw` whenever any input is
    /// `Utf8Raw`.
    pub fn concat(
        schema: Arc<FormatSchema>,
        batches: &[&DecodedBatch],
    ) -> Result<Self, FormatError> {
        for b in batches {
            if b.schema().as_ref() != schema.as_ref() {
                return Err(FormatError::InvalidBatch {
                    reason: "schema mismatch in DecodedBatch::concat",
                });
            }
        }

        let mut total_rows = 0usize;
        for b in batches {
            total_rows = total_rows
                .checked_add(b.num_rows())
                .ok_or(FormatError::Overflow {
                    reason: "concat row count overflow",
                })?;
        }
        if total_rows > u32::MAX as usize {
            return Err(FormatError::Overflow {
                reason: "concat row count exceeds u32::MAX",
            });
        }

        if total_rows == 0 {
            return Ok(Self::empty(schema));
        }

        let mut batch_indices: Vec<Option<Vec<u32>>> = Vec::with_capacity(batches.len());
        let mut active_batches: Vec<&DecodedBatch> = Vec::with_capacity(batches.len());
        for b in batches {
            if b.num_rows() == 0 {
                continue;
            }
            if b.selection.is_all(b.raw_len) {
                batch_indices.push(None);
            } else {
                batch_indices.push(Some(b.selection.to_indices(b.raw_len)?));
            }
            active_batches.push(b);
        }

        let mut new_cols = Vec::with_capacity(schema.len());
        for (col_idx, field) in schema.fields().iter().enumerate() {
            if let Some(DecodedColumn::Const {
                value: first_val, ..
            }) = active_batches.first().map(|b| b.columns[col_idx].as_ref())
                && active_batches.iter().all(|b| {
                    matches!(
                        b.columns[col_idx].as_ref(),
                        DecodedColumn::Const { value, .. } if value.semantic_eq(first_val)
                    )
                })
            {
                new_cols.push(DecodedColumn::try_new_const(first_val.clone(), total_rows)?);
                continue;
            }
            let mut est_bytes = 0usize;
            for (b, maybe_idx) in active_batches.iter().zip(&batch_indices) {
                let active_rows = maybe_idx.as_ref().map_or(b.raw_len, Vec::len);
                est_bytes = bounds_add(
                    est_bytes,
                    logical_column_materialized_bytes(b.columns[col_idx].as_ref(), active_rows)?,
                )?;
            }
            check_max_batch_decoded_bytes(est_bytes)?;

            let mut pieces: Vec<FlatPiece<'_>> = Vec::with_capacity(active_batches.len());
            for (b, maybe_idx) in active_batches.iter().zip(&batch_indices) {
                let col = b.columns[col_idx].as_ref();
                let piece = match (maybe_idx, col) {
                    (None, DecodedColumn::Flat(fc)) => FlatPiece::Borrowed(fc),
                    (None, other) => FlatPiece::Owned(other.materialize()?),
                    (Some(idx), other) => match other.take(idx, None)? {
                        DecodedColumn::Flat(fc) => FlatPiece::Owned(fc),
                        other_taken => FlatPiece::Owned(other_taken.materialize()?),
                    },
                };
                pieces.push(piece);
            }
            let flat_refs: Vec<&DecodedFlatColumn> =
                pieces.iter().map(FlatPiece::as_flat).collect();
            let merged = DecodedFlatColumn::concat(&field.data_type, &flat_refs, total_rows)?;
            new_cols.push(DecodedColumn::Flat(merged));
        }

        Self::try_new_all(schema, new_cols, total_rows)
    }

    /// Slices physical rows `offset..offset + len`, slicing `selection` accordingly and
    /// deduplicating shared `Arc<DecodedColumn>` handles.
    pub fn slice(&self, offset: usize, len: usize) -> Result<Self, FormatError> {
        self.selection.validate(self.raw_len)?;
        if offset.checked_add(len).is_none_or(|end| end > self.raw_len) {
            return Err(FormatError::InvalidBatch {
                reason: "selection slice out of bounds",
            });
        }
        let new_sel = self.selection.slice(self.raw_len, offset, len)?;
        let mut seen_inline: [(*const DecodedColumn, usize); 64] = [(std::ptr::null(), 0); 64];
        let mut seen_inline_len = 0usize;
        let mut seen_overflow: Vec<(*const DecodedColumn, usize)> = Vec::new();
        let mut new_cols: Vec<Arc<DecodedColumn>> = Vec::with_capacity(self.columns.len());

        for col in &self.columns {
            let ptr = Arc::as_ptr(col);
            let existing_idx = seen_inline[..seen_inline_len]
                .iter()
                .find_map(|&(p, idx)| (p == ptr).then_some(idx))
                .or_else(|| {
                    seen_overflow
                        .iter()
                        .find_map(|&(p, idx)| (p == ptr).then_some(idx))
                });
            if let Some(idx) = existing_idx {
                new_cols.push(Arc::clone(&new_cols[idx]));
                continue;
            }
            let sliced = Arc::new(col.slice(offset, len)?);
            let out_idx = new_cols.len();
            if seen_inline_len < seen_inline.len() {
                seen_inline[seen_inline_len] = (ptr, out_idx);
                seen_inline_len += 1;
            } else {
                seen_overflow.push((ptr, out_idx));
            }
            new_cols.push(sliced);
        }

        Self::try_new_shared(Arc::clone(&self.schema), new_cols, len, new_sel)
    }

    /// Active row count after applying `selection`.
    pub fn num_rows(&self) -> usize {
        self.selection.active_len(self.raw_len)
    }

    /// True when `num_rows() == 0`.
    pub fn is_empty(&self) -> bool {
        self.num_rows() == 0
    }

    /// Physical row count before applying `selection`.
    pub fn raw_len(&self) -> usize {
        self.raw_len
    }

    /// Batch schema.
    pub fn schema(&self) -> &Arc<FormatSchema> {
        &self.schema
    }

    /// Column at index `idx`.
    pub fn column(&self, idx: usize) -> Option<&DecodedColumn> {
        self.columns.get(idx).map(Arc::as_ref)
    }

    /// Shared `Arc<DecodedColumn>` handle at index `idx`.
    pub fn column_arc(&self, idx: usize) -> Option<&Arc<DecodedColumn>> {
        self.columns.get(idx)
    }

    /// Column by exact field name.
    pub fn column_by_name(&self, name: &str) -> Option<&DecodedColumn> {
        self.schema.index_of(name).and_then(|idx| self.column(idx))
    }

    /// All columns in schema order.
    pub fn columns(&self) -> &[Arc<DecodedColumn>] {
        &self.columns
    }

    /// Active selection vector.
    pub fn selection(&self) -> &Selection {
        &self.selection
    }

    /// Replaces `selection` after validating against `raw_len` and non-null field constraints,
    /// sharing underlying `Arc<DecodedColumn>` handles with zero buffer copying.
    pub fn with_selection(&self, selection: Selection) -> Result<Self, FormatError> {
        selection.validate(self.raw_len)?;
        validate_non_null_fields(&self.schema, &self.columns, &selection)?;
        Ok(Self {
            schema: Arc::clone(&self.schema),
            columns: self.columns.clone(),
            raw_len: self.raw_len,
            selection,
        })
    }

    /// Materializes active rows (`Selection::All`, `raw_len == num_rows()`).
    pub fn compact(&self) -> Result<Self, FormatError> {
        if self.selection.is_all(self.raw_len) {
            return Ok(Self {
                schema: Arc::clone(&self.schema),
                columns: self.columns.clone(),
                raw_len: self.raw_len,
                selection: Selection::All,
            });
        }
        let indices = self.selection.to_indices(self.raw_len)?;
        let mut new_cols = Vec::with_capacity(self.columns.len());
        for col in &self.columns {
            new_cols.push(col.take(&indices, None)?);
        }
        Self::try_new_all(Arc::clone(&self.schema), new_cols, indices.len())
    }

    /// Deduplicates shared `Arc<DecodedColumn>` and `Arc<DecodedFlatColumn>` pointers across
    /// `Dict`/`Rle` and includes `Selection` bytes.
    pub fn memory_bytes(&self) -> usize {
        let mut total = 0usize;
        let mut seen_cols: SeenPtrs<*const DecodedColumn> = SeenPtrs::new(std::ptr::null());
        let mut seen_flats: SeenPtrs<*const DecodedFlatColumn> = SeenPtrs::new(std::ptr::null());
        for col in &self.columns {
            if seen_cols.insert(Arc::as_ptr(col)) {
                let col_bytes = dedup_column_bytes(col, &mut seen_flats).unwrap_or(usize::MAX);
                total = total.saturating_add(col_bytes);
            }
        }
        self.selection.memory_bytes().saturating_add(total)
    }

    /// Consumes this batch and returns `(schema, columns, raw_len, selection)` zero-copy.
    pub fn into_parts(self) -> (Arc<FormatSchema>, Vec<Arc<DecodedColumn>>, usize, Selection) {
        (self.schema, self.columns, self.raw_len, self.selection)
    }

    /// Recursively converts `DecodedFlat::Utf8Raw` → `DecodedFlat::Utf8` (through `List`,
    /// `Dict::values`, `Rle::values`) and validates UTF-8 in place on `RawUtf8Buffer` fields
    /// inside `MapUtf8Buffer`.
    pub fn validate_utf8(self) -> Result<Self, FormatError> {
        let mut validated = Vec::with_capacity(self.columns.len());
        for col_arc in self.columns {
            let col = match Arc::try_unwrap(col_arc) {
                Ok(c) => c,
                Err(shared) => shared.as_ref().clone(),
            };
            validated.push(Arc::new(col.validate_utf8()?));
        }
        Ok(Self {
            schema: self.schema,
            columns: validated,
            raw_len: self.raw_len,
            selection: self.selection,
        })
    }
}

pub(crate) fn null_type_byte_len(dt: &PhysicalType) -> usize {
    match dt {
        PhysicalType::FixedSizeBinary(w) => *w as usize,
        PhysicalType::Decimal256 { .. } => 32,
        PhysicalType::FixedSizeList { item_type, len } => {
            null_type_byte_len(item_type).saturating_mul(*len as usize)
        }
        PhysicalType::Struct(fields) => fields
            .iter()
            .map(|f| null_type_byte_len(&f.data_type))
            .fold(0usize, usize::saturating_add),
        _ => 1,
    }
}

pub(crate) fn scalar_byte_len(v: &ScalarValue) -> usize {
    match v {
        ScalarValue::Null(dt) => null_type_byte_len(dt),
        ScalarValue::Bool(_) | ScalarValue::Int8(_) | ScalarValue::UInt8(_) => 1,
        ScalarValue::Int16(_) | ScalarValue::UInt16(_) | ScalarValue::Float16(_) => 2,
        ScalarValue::Int32(_)
        | ScalarValue::UInt32(_)
        | ScalarValue::Float32(_)
        | ScalarValue::Date32(_)
        | ScalarValue::Time32 { .. } => 4,
        ScalarValue::Int64(_)
        | ScalarValue::UInt64(_)
        | ScalarValue::Float64(_)
        | ScalarValue::Date64(_)
        | ScalarValue::Time64 { .. }
        | ScalarValue::Timestamp { .. }
        | ScalarValue::Duration { .. } => 8,
        ScalarValue::Decimal128 { .. } | ScalarValue::Interval(_) => 16,
        ScalarValue::Decimal256 { .. } => 32,
        ScalarValue::FixedSizeBinary(b) => b.len(),
        ScalarValue::Utf8(s) => s.len().saturating_add(4),
        ScalarValue::Binary(b) => b.len().saturating_add(4),
        ScalarValue::List { values, .. } => values
            .iter()
            .map(scalar_byte_len)
            .fold(4usize, usize::saturating_add),
        ScalarValue::FixedSizeList { values, .. } => values
            .iter()
            .map(scalar_byte_len)
            .fold(0usize, usize::saturating_add),
        ScalarValue::Map(m) => m.entries.iter().fold(4usize, |acc, (k, val)| {
            acc.saturating_add(scalar_byte_len(k))
                .saturating_add(scalar_byte_len(val))
        }),
        ScalarValue::Struct { values, .. } => values
            .iter()
            .map(scalar_byte_len)
            .fold(0usize, usize::saturating_add),
    }
}

pub(crate) fn flat_fixed_data_bytes(data: &DecodedFlat, len: usize) -> Option<usize> {
    if matches!(data, DecodedFlat::Null(_)) {
        return Some(0);
    }
    if matches!(data, DecodedFlat::Bool(_)) {
        return Some(len.div_ceil(8));
    }
    let w = match data {
        DecodedFlat::Int8(_) | DecodedFlat::UInt8(_) => 1,
        DecodedFlat::Int16(_) | DecodedFlat::UInt16(_) | DecodedFlat::Float16(_) => 2,
        DecodedFlat::Int32(_)
        | DecodedFlat::UInt32(_)
        | DecodedFlat::Float32(_)
        | DecodedFlat::Date32(_)
        | DecodedFlat::Time32 { .. } => 4,
        DecodedFlat::Int64(_)
        | DecodedFlat::UInt64(_)
        | DecodedFlat::Float64(_)
        | DecodedFlat::Date64(_)
        | DecodedFlat::Time64 { .. }
        | DecodedFlat::Timestamp { .. }
        | DecodedFlat::Duration { .. } => 8,
        DecodedFlat::Decimal128 { .. } | DecodedFlat::Interval(_) => 16,
        DecodedFlat::Decimal256 { .. } => 32,
        DecodedFlat::FixedSizeBinary(v) => v.width() as usize,
        _ => return None,
    };
    Some(len.saturating_mul(w))
}

pub(crate) fn estimate_flat_column_bytes(f: &DecodedFlatColumn) -> usize {
    let null_bytes = f.nulls().map_or(0, |bm| bm.len().div_ceil(8));
    let data_bytes = if let Some(fixed) = flat_fixed_data_bytes(f.data(), f.len()) {
        fixed
    } else {
        match f.data() {
            DecodedFlat::Utf8(u) => u.bytes().len().saturating_add(u.len().saturating_mul(4)),
            DecodedFlat::Utf8Raw(u) => u.bytes().len().saturating_add(u.len().saturating_mul(4)),
            DecodedFlat::Binary(b) => b.bytes().len().saturating_add(b.len().saturating_mul(4)),
            DecodedFlat::List(l) => l
                .offsets
                .len()
                .saturating_mul(4)
                .saturating_add(estimate_column_bytes(&l.values)),
            DecodedFlat::FixedSizeList { values, .. } => estimate_column_bytes(values),
            DecodedFlat::Map(m) => m
                .offsets
                .len()
                .saturating_mul(4)
                .saturating_add(estimate_column_bytes(&m.keys))
                .saturating_add(estimate_column_bytes(&m.values)),
            DecodedFlat::MapUtf8(m) => m
                .offsets()
                .len()
                .saturating_mul(4)
                .saturating_add(m.keys().bytes().len())
                .saturating_add(m.values().bytes().len())
                .saturating_add(m.entry_count().saturating_mul(8)),
            DecodedFlat::Struct(s) => s
                .columns
                .iter()
                .map(estimate_column_bytes)
                .fold(0usize, usize::saturating_add),
            _ => 0,
        }
    };
    data_bytes.saturating_add(null_bytes)
}

pub(crate) fn estimate_flat_slice_bytes(f: &DecodedFlatColumn, offset: usize, len: usize) -> usize {
    estimate_flat_slice_bytes_inner(f, offset, len, false)
}

pub(crate) fn estimate_flat_slice_bytes_inner(
    f: &DecodedFlatColumn,
    offset: usize,
    len: usize,
    materialized: bool,
) -> usize {
    let col_len = f.len();
    let offset = offset.min(col_len);
    let len = len.min(col_len - offset);
    if len == 0 {
        return 0;
    }
    let null_bytes = if f.has_nulls() { len.div_ceil(8) } else { 0 };
    let end = offset.saturating_add(len);
    let data_bytes = if let Some(fixed) = flat_fixed_data_bytes(f.data(), len) {
        fixed
    } else {
        match f.data() {
            DecodedFlat::Utf8(_) | DecodedFlat::Utf8Raw(_) => {
                let Some((offs, _)) = f.data().as_utf8_raw_parts() else {
                    unreachable!("Utf8 | Utf8Raw always yields raw parts");
                };
                let s = offs.get(offset).copied().unwrap_or(0) as usize;
                let e = offs.get(end).copied().unwrap_or(0) as usize;
                e.saturating_sub(s).saturating_add(len.saturating_mul(4))
            }
            DecodedFlat::Binary(b) => {
                let offs = b.offsets();
                let s = offs.get(offset).copied().unwrap_or(0) as usize;
                let e = offs.get(end).copied().unwrap_or(0) as usize;
                e.saturating_sub(s).saturating_add(len.saturating_mul(4))
            }
            DecodedFlat::List(l) => {
                let s = l.offsets.get(offset).copied().unwrap_or(0) as usize;
                let e = l.offsets.get(end).copied().unwrap_or(0) as usize;
                let child_len = e.saturating_sub(s);
                let child_bytes = if materialized {
                    estimate_column_slice_materialized_bytes(&l.values, s, child_len)
                } else {
                    estimate_column_slice_bytes(&l.values, s, child_len)
                };
                len.saturating_mul(4).saturating_add(child_bytes)
            }
            DecodedFlat::FixedSizeList {
                len: list_len,
                values,
                ..
            } => {
                let stride = *list_len as usize;
                let s = offset.saturating_mul(stride);
                let child_len = len.saturating_mul(stride);
                if materialized {
                    estimate_column_slice_materialized_bytes(values, s, child_len)
                } else {
                    estimate_column_slice_bytes(values, s, child_len)
                }
            }
            DecodedFlat::Map(m) => {
                let s = m.offsets.get(offset).copied().unwrap_or(0) as usize;
                let e = m.offsets.get(end).copied().unwrap_or(0) as usize;
                let child_len = e.saturating_sub(s);
                let (key_bytes, val_bytes) = if materialized {
                    (
                        estimate_column_slice_materialized_bytes(&m.keys, s, child_len),
                        estimate_column_slice_materialized_bytes(&m.values, s, child_len),
                    )
                } else {
                    (
                        estimate_column_slice_bytes(&m.keys, s, child_len),
                        estimate_column_slice_bytes(&m.values, s, child_len),
                    )
                };
                len.saturating_mul(4)
                    .saturating_add(key_bytes)
                    .saturating_add(val_bytes)
            }
            DecodedFlat::MapUtf8(m) => {
                let offs = m.offsets();
                let es = offs.get(offset).copied().unwrap_or(0) as usize;
                let ee = offs.get(end).copied().unwrap_or(0) as usize;
                let k_offs = m.keys().offsets();
                let v_offs = m.values().offsets();
                let ks = k_offs.get(es).copied().unwrap_or(0) as usize;
                let ke = k_offs.get(ee).copied().unwrap_or(0) as usize;
                let vs = v_offs.get(es).copied().unwrap_or(0) as usize;
                let ve = v_offs.get(ee).copied().unwrap_or(0) as usize;
                len.saturating_mul(4)
                    .saturating_add(ke.saturating_sub(ks))
                    .saturating_add(ve.saturating_sub(vs))
                    .saturating_add(ee.saturating_sub(es).saturating_mul(8))
            }
            DecodedFlat::Struct(s) => s
                .columns
                .iter()
                .map(|c| {
                    if materialized {
                        estimate_column_slice_materialized_bytes(c, offset, len)
                    } else {
                        estimate_column_slice_bytes(c, offset, len)
                    }
                })
                .fold(0usize, usize::saturating_add),
            _ => 0,
        }
    };
    data_bytes.saturating_add(null_bytes)
}

pub(crate) fn estimate_column_bytes(col: &DecodedColumn) -> usize {
    match col {
        DecodedColumn::Const { value, len } => scalar_byte_len(value).saturating_mul(*len),
        DecodedColumn::Dict(d) => {
            let codes = d.codes();
            let vals = d.values();
            let mat_bytes = if let Some(fixed) = flat_fixed_data_bytes(vals.data(), codes.len()) {
                fixed
            } else {
                match vals.data() {
                    DecodedFlat::Utf8(_) | DecodedFlat::Utf8Raw(_) => {
                        let Some((offs, _)) = vals.data().as_utf8_raw_parts() else {
                            unreachable!("Utf8 | Utf8Raw always yields raw parts");
                        };
                        let bytes: usize = codes
                            .iter()
                            .map(|&c| {
                                let i = c as usize;
                                offs.get(i + 1)
                                    .copied()
                                    .unwrap_or(0)
                                    .saturating_sub(offs.get(i).copied().unwrap_or(0))
                                    as usize
                            })
                            .fold(0usize, usize::saturating_add);
                        bytes.saturating_add(codes.len().saturating_mul(4))
                    }
                    DecodedFlat::Binary(b) => {
                        let offs = b.offsets();
                        let bytes: usize = codes
                            .iter()
                            .map(|&c| {
                                let i = c as usize;
                                offs.get(i + 1)
                                    .copied()
                                    .unwrap_or(0)
                                    .saturating_sub(offs.get(i).copied().unwrap_or(0))
                                    as usize
                            })
                            .fold(0usize, usize::saturating_add);
                        bytes.saturating_add(codes.len().saturating_mul(4))
                    }
                    _ => codes
                        .iter()
                        .map(|&c| estimate_flat_slice_bytes(vals, c as usize, 1))
                        .fold(0usize, usize::saturating_add),
                }
            };
            let null_bytes = if d.nulls().is_some() || vals.has_nulls() {
                codes.len().div_ceil(8)
            } else {
                0
            };
            codes
                .len()
                .saturating_mul(4)
                .saturating_add(mat_bytes)
                .saturating_add(null_bytes)
        }
        DecodedColumn::Rle(r) => {
            let vals = r.values();
            let run_ends = r.run_ends();
            let total_rows = r.len();
            let mat_bytes = if let Some(fixed) = flat_fixed_data_bytes(vals.data(), total_rows) {
                fixed
            } else {
                let mut prev = 0usize;
                let mut sum = 0usize;
                for (run_idx, &end) in run_ends.iter().enumerate() {
                    let end_usize = end as usize;
                    let run_len = end_usize.saturating_sub(prev);
                    prev = end_usize;
                    sum = sum.saturating_add(
                        estimate_flat_slice_bytes(vals, run_idx, 1).saturating_mul(run_len),
                    );
                }
                sum
            };
            let null_bytes = if vals.has_nulls() {
                total_rows.div_ceil(8)
            } else {
                0
            };
            run_ends
                .len()
                .saturating_mul(12)
                .saturating_add(mat_bytes)
                .saturating_add(null_bytes)
        }
        DecodedColumn::Flat(f) => estimate_flat_column_bytes(f),
    }
}

pub(crate) fn estimate_column_slice_bytes(col: &DecodedColumn, offset: usize, len: usize) -> usize {
    let col_len = col.len();
    let offset = offset.min(col_len);
    let len = len.min(col_len - offset);
    if len == 0 {
        return 0;
    }
    match col {
        DecodedColumn::Const { .. } => 64,
        DecodedColumn::Dict(_) => len.saturating_mul(4),
        DecodedColumn::Rle(r) => {
            let total = col_len.max(1);
            r.run_ends()
                .len()
                .saturating_mul(12)
                .saturating_mul(len)
                .div_ceil(total)
        }
        DecodedColumn::Flat(f) => estimate_flat_slice_bytes(f, offset, len),
    }
}

pub(crate) fn count_intersecting_runs(run_ends: &[u32], offset: usize, slice_end: usize) -> usize {
    if offset >= slice_end || run_ends.is_empty() {
        return 0;
    }
    let first = run_ends.partition_point(|&e| (e as usize) <= offset);
    if first >= run_ends.len() {
        return 0;
    }
    let last = run_ends
        .partition_point(|&e| (e as usize) < slice_end)
        .min(run_ends.len() - 1);
    last.saturating_sub(first).saturating_add(1)
}

/// Conservative materialized byte estimate for a slice `offset..offset + len` of `col`,
/// mirroring [`estimate_column_bytes`] for `Const`/`Dict`/`Rle`/`Flat` (including `List<Dict>`).
pub(crate) fn estimate_column_slice_materialized_bytes(
    col: &DecodedColumn,
    offset: usize,
    len: usize,
) -> usize {
    let col_len = col.len();
    let offset = offset.min(col_len);
    let len = len.min(col_len - offset);
    if len == 0 {
        return 0;
    }
    match col {
        DecodedColumn::Flat(f) => estimate_flat_slice_bytes_inner(f, offset, len, true),
        DecodedColumn::Const { value, .. } => scalar_byte_len(value).saturating_mul(len),
        DecodedColumn::Dict(d) => {
            let codes = d.codes();
            let slice_end = offset.saturating_add(len).min(codes.len());
            let slice_start = offset.min(slice_end);
            let sub_codes = &codes[slice_start..slice_end];
            let sub_len = sub_codes.len();
            let vals = d.values();
            let mat_bytes = if let Some(fixed) = flat_fixed_data_bytes(vals.data(), sub_len) {
                fixed
            } else {
                match vals.data() {
                    DecodedFlat::Utf8(_) | DecodedFlat::Utf8Raw(_) => {
                        let Some((offs, _)) = vals.data().as_utf8_raw_parts() else {
                            unreachable!("Utf8 | Utf8Raw always yields raw parts");
                        };
                        let bytes: usize = sub_codes
                            .iter()
                            .map(|&c| {
                                let i = c as usize;
                                offs.get(i + 1)
                                    .copied()
                                    .unwrap_or(0)
                                    .saturating_sub(offs.get(i).copied().unwrap_or(0))
                                    as usize
                            })
                            .fold(0usize, usize::saturating_add);
                        bytes.saturating_add(sub_len.saturating_mul(4))
                    }
                    DecodedFlat::Binary(b) => {
                        let offs = b.offsets();
                        let bytes: usize = sub_codes
                            .iter()
                            .map(|&c| {
                                let i = c as usize;
                                offs.get(i + 1)
                                    .copied()
                                    .unwrap_or(0)
                                    .saturating_sub(offs.get(i).copied().unwrap_or(0))
                                    as usize
                            })
                            .fold(0usize, usize::saturating_add);
                        bytes.saturating_add(sub_len.saturating_mul(4))
                    }
                    _ => sub_codes
                        .iter()
                        .map(|&c| estimate_flat_slice_bytes_inner(vals, c as usize, 1, true))
                        .fold(0usize, usize::saturating_add),
                }
            };
            let null_bytes = if d.nulls().is_some() || vals.has_nulls() {
                sub_len.div_ceil(8)
            } else {
                0
            };
            sub_len
                .saturating_mul(4)
                .saturating_add(mat_bytes)
                .saturating_add(null_bytes)
        }
        DecodedColumn::Rle(r) => {
            let vals = r.values();
            let run_ends = r.run_ends();
            let slice_end = offset.saturating_add(len);
            let (intersecting_runs, mat_bytes) =
                if let Some(fixed) = flat_fixed_data_bytes(vals.data(), len) {
                    (count_intersecting_runs(run_ends, offset, slice_end), fixed)
                } else {
                    let first_idx = run_ends.partition_point(|&e| (e as usize) <= offset);
                    let mut prev = if first_idx == 0 {
                        0usize
                    } else {
                        run_ends[first_idx - 1] as usize
                    };
                    let mut runs = 0usize;
                    let mut sum = 0usize;
                    for (rel_idx, &end) in run_ends[first_idx..].iter().enumerate() {
                        let run_idx = first_idx + rel_idx;
                        let end_usize = end as usize;
                        let lo = prev.max(offset);
                        let hi = end_usize.min(slice_end);
                        if hi > lo {
                            runs = runs.saturating_add(1);
                            sum = sum.saturating_add(
                                estimate_flat_slice_bytes_inner(vals, run_idx, 1, true)
                                    .saturating_mul(hi - lo),
                            );
                        }
                        prev = end_usize;
                        if prev >= slice_end {
                            break;
                        }
                    }
                    (runs, sum)
                };
            let null_bytes = if vals.has_nulls() { len.div_ceil(8) } else { 0 };
            intersecting_runs
                .saturating_mul(12)
                .saturating_add(mat_bytes)
                .saturating_add(null_bytes)
        }
    }
}

pub(crate) fn concat_column_refs(
    dt: &PhysicalType,
    pieces: &[&DecodedColumn],
    total_rows: usize,
) -> Result<DecodedColumn, FormatError> {
    if pieces.len() == 1 {
        return Ok(pieces[0].clone());
    }
    // Preserve DecodedColumn::Const if every piece is an identical Const.
    if let Some(DecodedColumn::Const {
        value: first_val, ..
    }) = pieces.first().copied()
        && pieces.iter().all(
            |p| matches!(p, DecodedColumn::Const { value, .. } if value.semantic_eq(first_val)),
        )
    {
        return DecodedColumn::try_new_const(first_val.clone(), total_rows);
    }

    let mut total_mat_bytes = 0usize;
    for &p in pieces {
        total_mat_bytes = total_mat_bytes
            .checked_add(logical_column_materialized_bytes(p, p.len())?)
            .ok_or(FormatError::BoundsExceeded {
                reason: "concat column size overflow",
            })?;
    }
    check_max_batch_decoded_bytes(total_mat_bytes)?;

    let mut flats = Vec::with_capacity(pieces.len());
    for &p in pieces {
        flats.push(as_flat_cow(p)?);
    }
    let flat_refs: Vec<&DecodedFlatColumn> = flats.iter().map(Cow::as_ref).collect();
    let merged = concat_flat_columns(dt, &flat_refs, total_rows)?;
    Ok(DecodedColumn::Flat(merged))
}

pub(crate) fn concat_copy_vec<T: Copy>(
    parts: &[&DecodedFlatColumn],
    total_rows: usize,
    extract: impl Fn(&DecodedFlat) -> Option<&[T]>,
) -> Vec<T> {
    let mut out = Vec::with_capacity(total_rows);
    for p in parts {
        if let Some(slice) = extract(p.data()) {
            out.extend_from_slice(slice);
        }
    }
    out
}

/// Concatenates flat columns of identical `PhysicalType` into one `DecodedFlatColumn`.
pub(crate) fn concat_flat_columns(
    dt: &PhysicalType,
    parts: &[&DecodedFlatColumn],
    total_rows: usize,
) -> Result<DecodedFlatColumn, FormatError> {
    if parts.len() == 1 {
        return Ok(parts[0].clone());
    }
    if matches!(dt, PhysicalType::Null) {
        return DecodedFlatColumn::try_new(DecodedFlat::Null(total_rows), None);
    }

    let has_nulls = parts.iter().any(|p| p.has_nulls());
    let nulls_bytes = if has_nulls {
        total_rows.div_ceil(64) * 8
    } else {
        0
    };
    let precheck_bytes = if matches!(dt, PhysicalType::FixedSizeList { .. }) {
        nulls_bytes
    } else {
        let data_bytes = logical_flat_data_bytes(dt, total_rows)?;
        data_bytes
            .checked_add(nulls_bytes)
            .ok_or(FormatError::BoundsExceeded {
                reason: "concat column size overflow",
            })?
    };
    check_max_batch_decoded_bytes(precheck_bytes)?;

    let nulls = if has_nulls {
        let mut bm = Bitmap::new_ones(total_rows);
        let mut pos = 0usize;
        for p in parts {
            if let Some(p_nulls) = p.nulls() {
                for i in 0..p.len() {
                    if !p_nulls.get(i) {
                        let _ = bm.set(pos + i, false);
                    }
                }
            }
            pos += p.len();
        }
        if bm.all_ones() { None } else { Some(bm) }
    } else {
        None
    };

    let data = match dt {
        PhysicalType::Null => DecodedFlat::Null(total_rows),
        PhysicalType::Bool => {
            let mut bm = Bitmap::new_zeroed(total_rows);
            let mut pos = 0usize;
            for p in parts {
                if let DecodedFlat::Bool(src) = p.data() {
                    for i in 0..p.len() {
                        if src.get(i) {
                            let _ = bm.set(pos + i, true);
                        }
                    }
                }
                pos += p.len();
            }
            DecodedFlat::Bool(bm)
        }
        PhysicalType::Int8 => DecodedFlat::Int8(concat_copy_vec(parts, total_rows, |d| match d {
            DecodedFlat::Int8(v) => Some(v.as_slice()),
            _ => None,
        })),
        PhysicalType::Int16 => {
            DecodedFlat::Int16(concat_copy_vec(parts, total_rows, |d| match d {
                DecodedFlat::Int16(v) => Some(v.as_slice()),
                _ => None,
            }))
        }
        PhysicalType::Int32 => {
            DecodedFlat::Int32(concat_copy_vec(parts, total_rows, |d| match d {
                DecodedFlat::Int32(v) => Some(v.as_slice()),
                _ => None,
            }))
        }
        PhysicalType::Int64 => {
            DecodedFlat::Int64(concat_copy_vec(parts, total_rows, |d| match d {
                DecodedFlat::Int64(v) => Some(v.as_slice()),
                _ => None,
            }))
        }
        PhysicalType::UInt8 => {
            DecodedFlat::UInt8(concat_copy_vec(parts, total_rows, |d| match d {
                DecodedFlat::UInt8(v) => Some(v.as_slice()),
                _ => None,
            }))
        }
        PhysicalType::UInt16 => {
            DecodedFlat::UInt16(concat_copy_vec(parts, total_rows, |d| match d {
                DecodedFlat::UInt16(v) => Some(v.as_slice()),
                _ => None,
            }))
        }
        PhysicalType::UInt32 => {
            DecodedFlat::UInt32(concat_copy_vec(parts, total_rows, |d| match d {
                DecodedFlat::UInt32(v) => Some(v.as_slice()),
                _ => None,
            }))
        }
        PhysicalType::UInt64 => {
            DecodedFlat::UInt64(concat_copy_vec(parts, total_rows, |d| match d {
                DecodedFlat::UInt64(v) => Some(v.as_slice()),
                _ => None,
            }))
        }
        PhysicalType::Float16 => {
            DecodedFlat::Float16(concat_copy_vec(parts, total_rows, |d| match d {
                DecodedFlat::Float16(v) => Some(v.as_slice()),
                _ => None,
            }))
        }
        PhysicalType::Float32 => {
            DecodedFlat::Float32(concat_copy_vec(parts, total_rows, |d| match d {
                DecodedFlat::Float32(v) => Some(v.as_slice()),
                _ => None,
            }))
        }
        PhysicalType::Float64 => {
            DecodedFlat::Float64(concat_copy_vec(parts, total_rows, |d| match d {
                DecodedFlat::Float64(v) => Some(v.as_slice()),
                _ => None,
            }))
        }
        PhysicalType::Decimal128 { precision, scale } => DecodedFlat::Decimal128 {
            values: concat_copy_vec(parts, total_rows, |d| match d {
                DecodedFlat::Decimal128 { values, .. } => Some(values.as_slice()),
                _ => None,
            }),
            precision: *precision,
            scale: *scale,
        },
        PhysicalType::Decimal256 { precision, scale } => DecodedFlat::Decimal256 {
            values: concat_copy_vec(parts, total_rows, |d| match d {
                DecodedFlat::Decimal256 { values, .. } => Some(values.as_slice()),
                _ => None,
            }),
            precision: *precision,
            scale: *scale,
        },
        PhysicalType::Date32 => {
            DecodedFlat::Date32(concat_copy_vec(parts, total_rows, |d| match d {
                DecodedFlat::Date32(v) => Some(v.as_slice()),
                _ => None,
            }))
        }
        PhysicalType::Date64 => {
            DecodedFlat::Date64(concat_copy_vec(parts, total_rows, |d| match d {
                DecodedFlat::Date64(v) => Some(v.as_slice()),
                _ => None,
            }))
        }
        PhysicalType::Time32(unit) => DecodedFlat::Time32 {
            values: concat_copy_vec(parts, total_rows, |d| match d {
                DecodedFlat::Time32 { values, .. } => Some(values.as_slice()),
                _ => None,
            }),
            unit: *unit,
        },
        PhysicalType::Time64(unit) => DecodedFlat::Time64 {
            values: concat_copy_vec(parts, total_rows, |d| match d {
                DecodedFlat::Time64 { values, .. } => Some(values.as_slice()),
                _ => None,
            }),
            unit: *unit,
        },
        PhysicalType::Timestamp { unit, tz } => DecodedFlat::Timestamp {
            values: concat_copy_vec(parts, total_rows, |d| match d {
                DecodedFlat::Timestamp { values, .. } => Some(values.as_slice()),
                _ => None,
            }),
            unit: *unit,
            tz: tz.clone(),
        },
        PhysicalType::Duration(unit) => DecodedFlat::Duration {
            values: concat_copy_vec(parts, total_rows, |d| match d {
                DecodedFlat::Duration { values, .. } => Some(values.as_slice()),
                _ => None,
            }),
            unit: *unit,
        },
        PhysicalType::Interval => {
            DecodedFlat::Interval(concat_copy_vec(parts, total_rows, |d| match d {
                DecodedFlat::Interval(v) => Some(v.as_slice()),
                _ => None,
            }))
        }
        PhysicalType::Utf8 => {
            let all_validated = parts
                .iter()
                .all(|p| matches!(p.data(), DecodedFlat::Utf8(_)));
            let mut offsets = Vec::with_capacity(total_rows + 1);
            offsets.push(0u32);
            let mut total_bytes = 0usize;
            for p in parts {
                if let Some((_, b)) = p.data().as_utf8_raw_parts() {
                    total_bytes =
                        total_bytes
                            .checked_add(b.len())
                            .ok_or(FormatError::BoundsExceeded {
                                reason: "utf8 concat byte length overflow",
                            })?;
                }
            }
            let _ = u32::try_from(total_bytes).map_err(|_| FormatError::BoundsExceeded {
                reason: "utf8 concat exceeds u32::MAX",
            })?;
            let mut bytes = Vec::with_capacity(total_bytes);
            for p in parts {
                if let Some((u_offs, u_bytes)) = p.data().as_utf8_raw_parts() {
                    let base =
                        u32::try_from(bytes.len()).map_err(|_| FormatError::BoundsExceeded {
                            reason: "utf8 concat base offset exceeds u32::MAX",
                        })?;
                    bytes.extend_from_slice(u_bytes);
                    for &o in &u_offs[1..] {
                        offsets.push(base.checked_add(o).ok_or(FormatError::BoundsExceeded {
                            reason: "utf8 concat offset overflows u32",
                        })?);
                    }
                }
            }
            if all_validated {
                DecodedFlat::Utf8(Utf8Buffer::try_new(offsets, bytes)?)
            } else {
                DecodedFlat::Utf8Raw(RawUtf8Buffer::try_new(offsets, bytes)?)
            }
        }
        PhysicalType::Binary => {
            let mut offsets = Vec::with_capacity(total_rows + 1);
            offsets.push(0u32);
            let mut total_bytes = 0usize;
            for p in parts {
                if let DecodedFlat::Binary(b) = p.data() {
                    total_bytes = total_bytes.checked_add(b.bytes().len()).ok_or(
                        FormatError::BoundsExceeded {
                            reason: "binary concat byte length overflow",
                        },
                    )?;
                }
            }
            let _ = u32::try_from(total_bytes).map_err(|_| FormatError::BoundsExceeded {
                reason: "binary concat exceeds u32::MAX",
            })?;
            let mut bytes = Vec::with_capacity(total_bytes);
            for p in parts {
                if let DecodedFlat::Binary(b) = p.data() {
                    let base =
                        u32::try_from(bytes.len()).map_err(|_| FormatError::BoundsExceeded {
                            reason: "binary concat base offset exceeds u32::MAX",
                        })?;
                    bytes.extend_from_slice(b.bytes());
                    for &o in &b.offsets()[1..] {
                        offsets.push(base.checked_add(o).ok_or(FormatError::BoundsExceeded {
                            reason: "binary concat offset overflows u32",
                        })?);
                    }
                }
            }
            DecodedFlat::Binary(BinaryBuffer::try_new(offsets, bytes)?)
        }
        PhysicalType::FixedSizeBinary(width) => {
            let expected_bytes =
                total_rows
                    .checked_mul(*width as usize)
                    .ok_or(FormatError::BoundsExceeded {
                        reason: "FixedSizeBinary concat byte length overflow",
                    })?;
            let mut out = Vec::with_capacity(expected_bytes);
            for p in parts {
                if let DecodedFlat::FixedSizeBinary(v) = p.data() {
                    out.extend_from_slice(v.bytes());
                }
            }
            DecodedFlat::FixedSizeBinary(FixedBinaryBuffer::try_new(*width, out)?)
        }
        PhysicalType::List(inner) => {
            let mut offsets = Vec::with_capacity(total_rows + 1);
            offsets.push(0u32);
            let mut total_child = 0usize;
            let mut child_cols = Vec::with_capacity(parts.len());
            for p in parts {
                if let DecodedFlat::List(l) = p.data() {
                    if l.item_type != *inner.as_ref() {
                        return Err(FormatError::InvalidBatch {
                            reason: "concat column data type mismatch",
                        });
                    }
                    let base =
                        u32::try_from(total_child).map_err(|_| FormatError::BoundsExceeded {
                            reason: "list concat child offset exceeds u32::MAX",
                        })?;
                    for &o in &l.offsets[1..] {
                        offsets.push(base.checked_add(o).ok_or(FormatError::BoundsExceeded {
                            reason: "list concat offset overflows u32",
                        })?);
                    }
                    total_child = total_child.checked_add(l.values.len()).ok_or(
                        FormatError::BoundsExceeded {
                            reason: "list concat child length overflow",
                        },
                    )?;
                    child_cols.push(l.values.as_ref());
                } else {
                    return Err(FormatError::InvalidBatch {
                        reason: "concat column data type mismatch",
                    });
                }
            }
            let merged_child = concat_column_refs(inner, &child_cols, total_child)?;
            DecodedFlat::List(Box::new(DecodedList {
                item_type: (**inner).clone(),
                offsets,
                values: Box::new(merged_child),
            }))
        }
        PhysicalType::FixedSizeList {
            item_type,
            len: list_len,
        } => {
            let total_child =
                total_rows
                    .checked_mul(*list_len as usize)
                    .ok_or(FormatError::BoundsExceeded {
                        reason: "FixedSizeList concat child length overflow",
                    })?;
            let _ = u32::try_from(total_child).map_err(|_| FormatError::BoundsExceeded {
                reason: "FixedSizeList concat child length exceeds u32::MAX",
            })?;
            let mut child_cols = Vec::with_capacity(parts.len());
            for p in parts {
                if let DecodedFlat::FixedSizeList {
                    item_type: pi,
                    len: pl,
                    values,
                } = p.data()
                {
                    if pi != item_type.as_ref() || pl != list_len {
                        return Err(FormatError::InvalidBatch {
                            reason: "concat column data type mismatch",
                        });
                    }
                    child_cols.push(values.as_ref());
                } else {
                    return Err(FormatError::InvalidBatch {
                        reason: "concat column data type mismatch",
                    });
                }
            }
            let merged_values = concat_column_refs(item_type, &child_cols, total_child)?;
            DecodedFlat::FixedSizeList {
                item_type: (**item_type).clone(),
                len: *list_len,
                values: Box::new(merged_values),
            }
        }
        PhysicalType::Map {
            key_type,
            value_type,
            value_nullable,
        } => {
            if dt.is_map_utf8() {
                let mut offsets = Vec::with_capacity(total_rows + 1);
                offsets.push(0u32);
                let mut total_entries = 0usize;
                let mut key_parts = Vec::with_capacity(parts.len());
                let mut val_parts = Vec::with_capacity(parts.len());
                for p in parts {
                    if let DecodedFlat::MapUtf8(m) = p.data() {
                        let base = u32::try_from(total_entries).map_err(|_| {
                            FormatError::BoundsExceeded {
                                reason: "map concat entry offset exceeds u32::MAX",
                            }
                        })?;
                        for &o in &m.offsets()[1..] {
                            offsets.push(base.checked_add(o).ok_or(
                                FormatError::BoundsExceeded {
                                    reason: "map concat offset overflows u32",
                                },
                            )?);
                        }
                        total_entries = total_entries.checked_add(m.entry_count()).ok_or(
                            FormatError::BoundsExceeded {
                                reason: "map concat entry count overflow",
                            },
                        )?;
                        key_parts.push(m.keys());
                        val_parts.push(m.values());
                    }
                }
                let keys = concat_raw_utf8_data(&key_parts)?;
                let values = concat_raw_utf8_data(&val_parts)?;
                let val_nulls = concat_entry_bitmaps(
                    parts.iter().filter_map(|p| match p.data() {
                        DecodedFlat::MapUtf8(m) => Some((m.entry_count(), m.value_nulls())),
                        _ => None,
                    }),
                    total_entries,
                );
                DecodedFlat::MapUtf8(Box::new(MapUtf8Buffer::try_new(
                    offsets, keys, values, val_nulls,
                )?))
            } else {
                let mut offsets = Vec::with_capacity(total_rows + 1);
                offsets.push(0u32);
                let mut total_entries = 0usize;
                let mut key_cols = Vec::with_capacity(parts.len());
                let mut val_cols = Vec::with_capacity(parts.len());
                for p in parts {
                    if let DecodedFlat::Map(m) = p.data() {
                        if m.key_type != *key_type.as_ref()
                            || m.value_type != *value_type.as_ref()
                            || m.value_nullable != *value_nullable
                        {
                            return Err(FormatError::InvalidBatch {
                                reason: "concat column data type mismatch",
                            });
                        }
                        let base = u32::try_from(total_entries).map_err(|_| {
                            FormatError::BoundsExceeded {
                                reason: "map concat entry offset exceeds u32::MAX",
                            }
                        })?;
                        for &o in &m.offsets[1..] {
                            offsets.push(base.checked_add(o).ok_or(
                                FormatError::BoundsExceeded {
                                    reason: "map concat offset overflows u32",
                                },
                            )?);
                        }
                        total_entries = total_entries.checked_add(m.keys.len()).ok_or(
                            FormatError::BoundsExceeded {
                                reason: "map concat entry count overflow",
                            },
                        )?;
                        key_cols.push(m.keys.as_ref());
                        val_cols.push(m.values.as_ref());
                    } else {
                        return Err(FormatError::InvalidBatch {
                            reason: "concat column data type mismatch",
                        });
                    }
                }
                let merged_keys = concat_column_refs(key_type, &key_cols, total_entries)?;
                let merged_vals = concat_column_refs(value_type, &val_cols, total_entries)?;
                DecodedFlat::Map(Box::new(DecodedMap {
                    key_type: (**key_type).clone(),
                    value_type: (**value_type).clone(),
                    value_nullable: *value_nullable,
                    offsets,
                    keys: Box::new(merged_keys),
                    values: Box::new(merged_vals),
                }))
            }
        }
        PhysicalType::Struct(fields) => {
            let mut col_parts: Vec<Vec<&DecodedColumn>> =
                vec![Vec::with_capacity(parts.len()); fields.len()];
            for p in parts {
                if let DecodedFlat::Struct(s) = p.data() {
                    if &s.fields != fields || s.columns.len() != fields.len() {
                        return Err(FormatError::InvalidBatch {
                            reason: "concat column data type mismatch",
                        });
                    }
                    for (idx, c) in s.columns.iter().enumerate() {
                        col_parts[idx].push(c);
                    }
                } else {
                    return Err(FormatError::InvalidBatch {
                        reason: "concat column data type mismatch",
                    });
                }
            }
            let mut merged_cols = Vec::with_capacity(fields.len());
            for (idx, f) in fields.iter().enumerate() {
                merged_cols.push(concat_column_refs(
                    &f.data_type,
                    &col_parts[idx],
                    total_rows,
                )?);
            }
            DecodedFlat::Struct(Box::new(DecodedStruct {
                fields: fields.clone(),
                columns: merged_cols,
                row_count: total_rows,
            }))
        }
    };

    DecodedFlatColumn::try_new(data, nulls)
}

pub(crate) fn concat_raw_utf8_data(parts: &[&RawUtf8Buffer]) -> Result<RawUtf8Buffer, FormatError> {
    let total_rows: usize = parts.iter().map(|p| p.len()).sum();
    let total_bytes = parts.iter().try_fold(0usize, |acc, p| {
        acc.checked_add(p.bytes().len())
            .ok_or(FormatError::BoundsExceeded {
                reason: "utf8 concat byte length overflow",
            })
    })?;
    let _ = u32::try_from(total_bytes).map_err(|_| FormatError::BoundsExceeded {
        reason: "utf8 concat exceeds u32::MAX",
    })?;
    let mut offsets = Vec::with_capacity(total_rows + 1);
    offsets.push(0u32);
    let mut bytes = Vec::with_capacity(total_bytes);
    for p in parts {
        let base = u32::try_from(bytes.len()).map_err(|_| FormatError::BoundsExceeded {
            reason: "utf8 concat base offset exceeds u32::MAX",
        })?;
        bytes.extend_from_slice(p.bytes());
        for &o in &p.offsets()[1..] {
            offsets.push(base.checked_add(o).ok_or(FormatError::BoundsExceeded {
                reason: "utf8 concat offset overflows u32",
            })?);
        }
    }
    RawUtf8Buffer::try_new(offsets, bytes)
}

pub(crate) fn concat_entry_bitmaps<'a>(
    parts: impl Iterator<Item = (usize, Option<&'a Bitmap>)> + Clone,
    total_len: usize,
) -> Option<Bitmap> {
    let any_nulls = parts.clone().any(|(_, bm)| bm.is_some());
    if !any_nulls {
        return None;
    }
    let mut out = Bitmap::new_ones(total_len);
    let mut pos = 0usize;
    for (len, bm) in parts {
        if let Some(b) = bm {
            for i in 0..len {
                if !b.get(i) {
                    let _ = out.set(pos + i, false);
                }
            }
        }
        pos += len;
    }
    if out.all_ones() { None } else { Some(out) }
}

pub(crate) fn as_flat_cow(col: &DecodedColumn) -> Result<Cow<'_, DecodedFlatColumn>, FormatError> {
    match col {
        DecodedColumn::Flat(fc) => Ok(Cow::Borrowed(fc)),
        other => Ok(Cow::Owned(other.materialize()?)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hooks::FixedMemoryBudget;
    use crate::types::FormatField;

    #[test]
    fn raw_utf8_and_scalar_debug_hide_payload_bytes() {
        let raw = RawUtf8Buffer::try_from_slices(["secret_prompt_1", "secret_prompt_2"]).unwrap();
        let utf8 = Utf8Buffer::try_from_slices(["secret_answer_1"]).unwrap();
        let bin = BinaryBuffer::try_from_slices([b"secret_blob".as_slice()]).unwrap();
        let fb = FixedBinaryBuffer::try_new(8, b"secret8!".to_vec()).unwrap();
        let map = MapUtf8Buffer::try_new(
            vec![0, 1],
            RawUtf8Buffer::try_from_slices(["secret_key"]).unwrap(),
            RawUtf8Buffer::try_from_slices(["secret_val"]).unwrap(),
            None,
        )
        .unwrap();

        let flat_col = DecodedFlatColumn::try_new(DecodedFlat::Utf8Raw(raw.clone()), None).unwrap();
        let scalar = flat_col.get_scalar(0).unwrap();

        for dbg in [
            format!("{raw:?}"),
            format!("{utf8:?}"),
            format!("{bin:?}"),
            format!("{fb:?}"),
            format!("{map:?}"),
            format!("{flat_col:?}"),
            format!("{scalar:?}"),
        ] {
            assert!(!dbg.contains("secret"), "payload leaked in debug: {dbg}");
        }
    }

    #[test]
    fn mixed_utf8_and_utf8_raw_semantic_eq_and_concat() {
        let schema =
            FormatSchema::try_new_arc(vec![FormatField::new("text", PhysicalType::Utf8, true)])
                .unwrap();

        let utf8_buf = Utf8Buffer::try_from_slices(["alpha", "beta"]).unwrap();
        let raw_buf = RawUtf8Buffer::try_from_slices(["alpha", "beta"]).unwrap();

        let col_utf8 = DecodedFlatColumn::try_new(DecodedFlat::Utf8(utf8_buf), None).unwrap();
        let col_raw = DecodedFlatColumn::try_new(DecodedFlat::Utf8Raw(raw_buf), None).unwrap();
        assert!(col_utf8.semantic_eq(&col_raw));
        assert!(col_raw.semantic_eq(&col_utf8));

        let b_utf8 =
            DecodedBatch::try_new_all(Arc::clone(&schema), vec![DecodedColumn::Flat(col_utf8)], 2)
                .unwrap();
        let b_raw =
            DecodedBatch::try_new_all(Arc::clone(&schema), vec![DecodedColumn::Flat(col_raw)], 2)
                .unwrap();
        let b_const = DecodedBatch::try_new_all(
            Arc::clone(&schema),
            vec![DecodedColumn::try_new_const(ScalarValue::Utf8("gamma".into()), 1).unwrap()],
            1,
        )
        .unwrap();

        // Pure validated inputs stay DecodedFlat::Utf8
        let merged_clean = DecodedBatch::concat(Arc::clone(&schema), &[&b_utf8, &b_const]).unwrap();
        assert!(matches!(
            merged_clean.column(0).unwrap(),
            DecodedColumn::Flat(fc) if matches!(fc.data(), DecodedFlat::Utf8(_))
        ));

        // Mixed Utf8 + Utf8Raw + Const(Utf8) emits DecodedFlat::Utf8Raw
        let merged_mixed =
            DecodedBatch::concat(Arc::clone(&schema), &[&b_const, &b_raw, &b_utf8]).unwrap();
        assert_eq!(merged_mixed.num_rows(), 5);
        assert!(matches!(
            merged_mixed.column(0).unwrap(),
            DecodedColumn::Flat(fc) if matches!(fc.data(), DecodedFlat::Utf8Raw(_))
        ));

        let validated = merged_mixed.validate_utf8().unwrap();
        assert!(matches!(
            validated.column(0).unwrap(),
            DecodedColumn::Flat(fc) if matches!(fc.data(), DecodedFlat::Utf8(_))
        ));

        // Invalid UTF-8 in Utf8Raw fails on single-row get_scalar and validate_utf8
        let bad_raw = RawUtf8Buffer::try_new(vec![0, 2], vec![0xFF, 0xFE]).unwrap();
        let bad_col = DecodedFlatColumn::try_new(DecodedFlat::Utf8Raw(bad_raw), None).unwrap();
        assert!(matches!(
            bad_col.get_scalar(0),
            Err(FormatError::InvalidUtf8)
        ));
        let bad_batch =
            DecodedBatch::try_new_all(Arc::clone(&schema), vec![DecodedColumn::Flat(bad_col)], 1)
                .unwrap();
        assert!(matches!(
            bad_batch.validate_utf8(),
            Err(FormatError::InvalidUtf8)
        ));
    }

    #[test]
    fn decoded_column_all_encodings_slice_take_concat_roundtrip() {
        // 0-column (COUNT(*)) batch with raw_len > 0
        let empty_schema = FormatSchema::try_new_arc(vec![]).unwrap();
        let count_batch = DecodedBatch::try_new_all(Arc::clone(&empty_schema), vec![], 5).unwrap();
        assert_eq!(count_batch.raw_len(), 5);
        assert_eq!(count_batch.num_rows(), 5);
        assert_eq!(count_batch.slice(1, 3).unwrap().num_rows(), 3);
        let count_concat =
            DecodedBatch::concat(Arc::clone(&empty_schema), &[&count_batch, &count_batch]).unwrap();
        assert_eq!(count_concat.num_rows(), 10);

        let schema = FormatSchema::try_new_arc(vec![
            FormatField::new("flat_i64", PhysicalType::Int64, true),
            FormatField::new("const_str", PhysicalType::Utf8, false),
            FormatField::new("dict_str", PhysicalType::Utf8, true),
            FormatField::new("rle_f64", PhysicalType::Float64, false),
            FormatField::new(
                "list_i64",
                PhysicalType::List(Box::new(PhysicalType::Int64)),
                true,
            ),
        ])
        .unwrap();

        let c0 = DecodedColumn::Flat(
            DecodedFlatColumn::try_new(
                DecodedFlat::Int64(vec![10, 20, 30, 40]),
                Some(Bitmap::from_bools(&[true, false, true, true])),
            )
            .unwrap(),
        );
        let c1 = DecodedColumn::try_new_const(ScalarValue::Utf8("ok".into()), 4).unwrap();
        let dict_vals = Arc::new(
            DecodedFlatColumn::try_new(
                DecodedFlat::Utf8(Utf8Buffer::try_from_slices(["x", "y"]).unwrap()),
                None,
            )
            .unwrap(),
        );
        let c2 = DecodedColumn::Dict(
            DecodedDictColumn::try_new(
                dict_vals,
                vec![0, 1, 0, 1],
                Some(Bitmap::from_bools(&[true, false, true, true])),
            )
            .unwrap(),
        );
        let rle_vals = Arc::new(
            DecodedFlatColumn::try_new(DecodedFlat::Float64(vec![1.5, f64::NAN]), None).unwrap(),
        );
        let c3 = DecodedColumn::Rle(DecodedRleColumn::try_new(rle_vals, vec![2, 4]).unwrap());
        let list_child =
            DecodedFlatColumn::try_new(DecodedFlat::Int64(vec![1, 2, 3]), None).unwrap();
        let c4 = DecodedColumn::Flat(
            DecodedFlatColumn::try_new(
                DecodedFlat::List(Box::new(DecodedList {
                    item_type: PhysicalType::Int64,
                    offsets: vec![0, 2, 2, 3, 3],
                    values: Box::new(DecodedColumn::Flat(list_child)),
                })),
                Some(Bitmap::from_bools(&[true, false, true, true])),
            )
            .unwrap(),
        );

        let batch =
            DecodedBatch::try_new_all(Arc::clone(&schema), vec![c0, c1, c2, c3, c4], 4).unwrap();

        // Take preserves Const and materializes Flat/Dict/Rle
        let mut budget = FixedMemoryBudget::new(1024 * 1024);
        let taken_const = batch
            .column(1)
            .unwrap()
            .take(&[3, 0], Some(&mut budget))
            .unwrap();
        assert!(matches!(taken_const, DecodedColumn::Const { len: 2, .. }));
        assert_eq!(budget.size(), 2);

        // Tight budget rolls back cleanly on MemoryExceeded
        let mut tight_budget = FixedMemoryBudget::new(8);
        let err = batch
            .column(0)
            .unwrap()
            .take(&[0, 1, 2, 3], Some(&mut tight_budget))
            .unwrap_err();
        assert!(matches!(err, FormatError::MemoryExceeded));
        assert_eq!(tight_budget.size(), 0);

        // Slice + Selection + Compact + Concat
        let filtered = batch
            .with_selection(Selection::Mask(Bitmap::from_bools(&[
                true, false, false, true,
            ])))
            .unwrap();
        assert_eq!(filtered.num_rows(), 2);
        let compacted = filtered.compact().unwrap();
        assert_eq!(compacted.num_rows(), 2);
        assert!(matches!(
            compacted.column(1).unwrap(),
            DecodedColumn::Const { len: 2, .. }
        ));
        let sliced = batch.slice(1, 2).unwrap();
        assert_eq!(sliced.num_rows(), 2);
        let merged = DecodedBatch::concat(Arc::clone(&schema), &[&compacted, &sliced]).unwrap();
        assert_eq!(merged.num_rows(), 4);
        assert_eq!(merged.selection(), &Selection::All);

        // try_all_nulls(dt, 0)? == empty(dt)
        assert_eq!(
            DecodedFlatColumn::try_all_nulls(&PhysicalType::Utf8, 0).unwrap(),
            DecodedFlatColumn::empty(&PhysicalType::Utf8)
        );
        assert_eq!(
            DecodedFlatColumn::try_all_nulls(&PhysicalType::Null, 3)
                .unwrap()
                .nulls(),
            None
        );
        // empty(&FixedSizeBinary(0)) does not divide by zero on len()
        assert_eq!(
            DecodedFlatColumn::empty(&PhysicalType::FixedSizeBinary(0)).len(),
            0
        );
        // Wide FixedSizeBinary try_all_nulls rejects OOM
        assert!(matches!(
            DecodedFlatColumn::try_all_nulls(&PhysicalType::FixedSizeBinary(65_536), 5_000),
            Err(FormatError::BoundsExceeded { .. })
        ));
    }

    #[test]
    fn decoded_batch_memory_bytes_deduplicates_shared_columns_and_dict_rle_values() {
        let shared_dict_vals = Arc::new(
            DecodedFlatColumn::try_new(
                DecodedFlat::Utf8(Utf8Buffer::try_from_slices(["alpha", "beta"]).unwrap()),
                None,
            )
            .unwrap(),
        );
        let shared_col = Arc::new(DecodedColumn::Dict(
            DecodedDictColumn::try_new(Arc::clone(&shared_dict_vals), vec![0, 1, 0], None).unwrap(),
        ));
        let rle_sharing_vals = Arc::new(DecodedColumn::Rle(
            DecodedRleColumn::try_new(Arc::clone(&shared_dict_vals), vec![2, 3]).unwrap(),
        ));

        let schema = FormatSchema::try_new_arc(vec![
            FormatField::new("c0", PhysicalType::Utf8, false),
            FormatField::new("c1", PhysicalType::Utf8, false),
            FormatField::new("c2", PhysicalType::Utf8, false),
        ])
        .unwrap();
        let batch = DecodedBatch::try_new_shared(
            schema,
            vec![Arc::clone(&shared_col), shared_col, rle_sharing_vals],
            3,
            Selection::All,
        )
        .unwrap();

        // c0 + c1 share the same Arc<DecodedColumn> (counted once: values + 3*4 codes).
        // c2 shares Arc<DecodedFlatColumn> values with c0 (only 2*4 run_ends counted).
        let expected = shared_dict_vals.memory_bytes() + 3 * 4 + 2 * 4;
        assert_eq!(batch.memory_bytes(), expected);
    }

    #[test]
    fn decoded_column_take_budget_rollback_on_dict_rle_and_list() {
        let dict_vals = Arc::new(
            DecodedFlatColumn::try_new(
                DecodedFlat::Utf8(Utf8Buffer::try_from_slices(["aaaa", "bbbb"]).unwrap()),
                None,
            )
            .unwrap(),
        );
        let dict_col = DecodedColumn::Dict(
            DecodedDictColumn::try_new(dict_vals, vec![0, 1, 0, 1], None).unwrap(),
        );
        let rle_vals =
            Arc::new(DecodedFlatColumn::try_new(DecodedFlat::Int64(vec![10, 20]), None).unwrap());
        let rle_col = DecodedColumn::Rle(DecodedRleColumn::try_new(rle_vals, vec![2, 4]).unwrap());
        let list_child =
            DecodedFlatColumn::try_new(DecodedFlat::Int64(vec![1, 2, 3, 4]), None).unwrap();
        let list_col = DecodedColumn::Flat(
            DecodedFlatColumn::try_new(
                DecodedFlat::List(Box::new(DecodedList {
                    item_type: PhysicalType::Int64,
                    offsets: vec![0, 2, 4],
                    values: Box::new(DecodedColumn::Flat(list_child)),
                })),
                None,
            )
            .unwrap(),
        );

        for col in [&dict_col, &rle_col, &list_col] {
            let mut budget = FixedMemoryBudget::new(64);
            budget.try_grow(48).unwrap();
            let err = col.take(&[0, 1, 0, 1], Some(&mut budget)).unwrap_err();
            assert!(matches!(err, FormatError::MemoryExceeded));
            assert_eq!(budget.size(), 48);
        }
    }

    #[test]
    fn decoded_flat_column_try_new_rejects_invalid_invariants() {
        assert!(matches!(
            DecodedFlatColumn::try_new(
                DecodedFlat::Decimal128 {
                    values: vec![1],
                    precision: 0,
                    scale: 0,
                },
                None,
            ),
            Err(FormatError::InvalidBatch { .. })
        ));
        assert!(matches!(
            DecodedFlatColumn::try_new(
                DecodedFlat::Decimal128 {
                    values: vec![1],
                    precision: 10,
                    scale: 11,
                },
                None,
            ),
            Err(FormatError::InvalidBatch { .. })
        ));

        let wrong_width_8 = FixedBinaryBuffer::try_new(16, vec![0u8; 16]).unwrap();
        assert_eq!(wrong_width_8.width(), 16);
        let wrong_width_16 = FixedBinaryBuffer::try_new(8, vec![0u8; 8]).unwrap();
        assert_eq!(wrong_width_16.width(), 8);

        let child = DecodedFlatColumn::try_new(DecodedFlat::Int64(vec![1, 2]), None).unwrap();
        assert!(matches!(
            DecodedFlatColumn::try_new(
                DecodedFlat::List(Box::new(DecodedList {
                    item_type: PhysicalType::Int64,
                    offsets: vec![0, 2, 1],
                    values: Box::new(DecodedColumn::Flat(child)),
                })),
                None,
            ),
            Err(FormatError::InvalidBatch { .. })
        ));

        let mut col = DecodedColumn::Flat(
            DecodedFlatColumn::try_new(DecodedFlat::Int64(vec![1]), None).unwrap(),
        );
        let mut dt = PhysicalType::Int64;
        for _ in 0..MAX_NESTING_DEPTH {
            col = DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::List(Box::new(DecodedList {
                        item_type: dt.clone(),
                        offsets: vec![0, 1],
                        values: Box::new(col),
                    })),
                    None,
                )
                .unwrap(),
            );
            dt = PhysicalType::List(Box::new(dt));
        }
        // Depth MAX_NESTING_DEPTH + 1 must fail.
        assert!(matches!(
            DecodedFlatColumn::try_new(
                DecodedFlat::List(Box::new(DecodedList {
                    item_type: dt,
                    offsets: vec![0, 1],
                    values: Box::new(col),
                })),
                None,
            ),
            Err(FormatError::InvalidBatch { .. })
        ));
    }

    #[test]
    fn decoded_column_semantic_eq_across_encodings_with_nan_and_signed_zero() {
        let flat_vals = vec![f64::NAN, f64::NAN, -0.0, -0.0];
        let flat = DecodedColumn::Flat(
            DecodedFlatColumn::try_new(DecodedFlat::Float64(flat_vals), None).unwrap(),
        );
        let rle = DecodedColumn::Rle(
            DecodedRleColumn::try_new(
                Arc::new(
                    DecodedFlatColumn::try_new(DecodedFlat::Float64(vec![f64::NAN, 0.0]), None)
                        .unwrap(),
                ),
                vec![2, 4],
            )
            .unwrap(),
        );
        let dict = DecodedColumn::Dict(
            DecodedDictColumn::try_new(
                Arc::new(
                    DecodedFlatColumn::try_new(DecodedFlat::Float64(vec![0.0, f64::NAN]), None)
                        .unwrap(),
                ),
                vec![1, 1, 0, 0],
                None,
            )
            .unwrap(),
        );

        assert!(flat.semantic_eq(&rle));
        assert!(rle.semantic_eq(&dict));
        assert!(dict.semantic_eq(&flat));

        let const_nan = DecodedColumn::try_new_const(ScalarValue::Float64(f64::NAN), 2).unwrap();
        let flat_nan = DecodedColumn::Flat(
            DecodedFlatColumn::try_new(DecodedFlat::Float64(vec![f64::NAN, f64::NAN]), None)
                .unwrap(),
        );
        assert!(const_nan.semantic_eq(&flat_nan));

        let const_neg_zero = DecodedColumn::try_new_const(ScalarValue::Float64(-0.0), 2).unwrap();
        let const_pos_zero = DecodedColumn::try_new_const(ScalarValue::Float64(0.0), 2).unwrap();
        assert!(const_neg_zero.semantic_eq(&const_pos_zero));

        let f16_a =
            DecodedFlatColumn::try_new(DecodedFlat::Float16(vec![0x7E00, 0x8000]), None).unwrap();
        let f16_b =
            DecodedFlatColumn::try_new(DecodedFlat::Float16(vec![0xFE01, 0x0000]), None).unwrap();
        assert!(f16_a.semantic_eq(&f16_b));

        let f32_a =
            DecodedFlatColumn::try_new(DecodedFlat::Float32(vec![f32::NAN, -0.0]), None).unwrap();
        let f32_b =
            DecodedFlatColumn::try_new(DecodedFlat::Float32(vec![f32::NAN, 0.0]), None).unwrap();
        assert!(f32_a.semantic_eq(&f32_b));
    }

    #[test]
    fn wide_const_null_concat_and_materialize_enforce_max_batch_bytes() {
        let dt = PhysicalType::FixedSizeBinary(65_536);
        let schema =
            FormatSchema::try_new_arc(vec![FormatField::new("w", dt.clone(), true)]).unwrap();
        let const_null_big =
            DecodedColumn::try_new_const(ScalarValue::Null(dt.clone()), 5_000).unwrap();
        assert!(matches!(
            const_null_big.materialize(),
            Err(FormatError::BoundsExceeded { .. })
        ));

        // Identical ConstNull across batches stays O(1) in DecodedBatch::concat.
        let b1 = DecodedBatch::try_new_all(
            Arc::clone(&schema),
            vec![DecodedColumn::try_new_const(ScalarValue::Null(dt.clone()), 3_000).unwrap()],
            3_000,
        )
        .unwrap();
        let b2 = DecodedBatch::try_new_all(
            Arc::clone(&schema),
            vec![DecodedColumn::try_new_const(ScalarValue::Null(dt), 3_000).unwrap()],
            3_000,
        )
        .unwrap();
        let merged_const = DecodedBatch::concat(Arc::clone(&schema), &[&b1, &b2]).unwrap();
        assert!(matches!(
            merged_const.column(0).unwrap(),
            DecodedColumn::Const { len: 6_000, .. }
        ));

        // Mixed ConstNull + Flat exceeding MAX_BATCH_DECODED_BYTES fails without OOM.
        let flat_small = DecodedColumn::Flat(
            DecodedFlatColumn::try_new(
                DecodedFlat::FixedSizeBinary(
                    FixedBinaryBuffer::try_new(65_536, vec![1u8; 65_536]).unwrap(),
                ),
                None,
            )
            .unwrap(),
        );
        let b_flat = DecodedBatch::try_new_all(Arc::clone(&schema), vec![flat_small], 1).unwrap();
        assert!(matches!(
            DecodedBatch::concat(schema, &[&b1, &b2, &b_flat]),
            Err(FormatError::BoundsExceeded { .. })
        ));
    }

    #[cfg(target_pointer_width = "64")]
    #[test]
    fn fixed_size_list_try_new_rejects_child_len_over_u32_max() {
        let huge_nulls =
            DecodedFlatColumn::try_new(DecodedFlat::Null(65_536usize * 70_000usize), None).unwrap();
        let err = DecodedFlatColumn::try_new(
            DecodedFlat::FixedSizeList {
                item_type: PhysicalType::Null,
                len: 65_536,
                values: Box::new(DecodedColumn::Flat(huge_nulls)),
            },
            None,
        )
        .unwrap_err();
        assert!(matches!(err, FormatError::Overflow { .. }));
    }

    #[test]
    fn logical_column_materialized_bytes_counts_varlen_dict_and_rle() {
        const STR_LEN: usize = 50 * 1024;
        const ROWS: usize = 65_535;
        let big_str = vec![b'a'; STR_LEN];
        let dict_vals = Arc::new(
            DecodedFlatColumn::try_new(
                DecodedFlat::Utf8Raw(
                    RawUtf8Buffer::try_new(vec![0u32, STR_LEN as u32], big_str).unwrap(),
                ),
                None,
            )
            .unwrap(),
        );
        let dict_col = DecodedColumn::Dict(
            DecodedDictColumn::try_new(Arc::clone(&dict_vals), vec![0u32; ROWS], None).unwrap(),
        );
        let rle_col = DecodedColumn::Rle(
            DecodedRleColumn::try_new(Arc::clone(&dict_vals), vec![ROWS as u32]).unwrap(),
        );
        let expected = (ROWS + 1) * 4 + ROWS * STR_LEN;
        assert_eq!(
            logical_column_materialized_bytes(&dict_col, ROWS).unwrap(),
            expected
        );
        assert_eq!(
            logical_column_materialized_bytes(&rle_col, ROWS).unwrap(),
            expected
        );
        assert!(matches!(
            check_max_batch_decoded_bytes(
                logical_column_materialized_bytes(&dict_col, ROWS).unwrap()
            ),
            Err(FormatError::BoundsExceeded { .. })
        ));
    }
}
