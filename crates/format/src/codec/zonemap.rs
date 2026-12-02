//! Sound mini-block zone-map construction and predicate pruning.
//!
//! Enforces every soundness invariant of `spec-v0.md` §3.4.4:
//! - `NaN` is excluded from `min_inline`/`max_inline` and sets `BLOCK_FLAG_HAS_NAN`;
//!   if all non-null values are `NaN`, `BLOCK_FLAG_MIN_MAX_VALID` is cleared.
//! - When `HAS_NAN == 1`, `>`, `>=`, `!=`, `= NaN`, and `IS NOT NULL` are NEVER pruned.
//! - `-0.0` is canonicalized to `+0.0`.
//! - `Utf8` / `Binary` bounds are raw-byte prefixes up to 16 B, with carry-increment
//!   on `max_inline` when true max length `> 16` (clearing `MIN_MAX_VALID` on
//!   all-`0xFF` overflow).
//! - `Decimal128` stores full 16 B `i128` LE bounds.
//! - `Interval`, `List`, `FixedSizeList`, `Map`, `Struct` always clear `MIN_MAX_VALID`.
//! - `Dict` range/prefix pruning requires `COL_FLAG_DICT_SORTED`.

use std::fmt;

use crate::bitmap::Bitmap;
use crate::codec::dict::FileDict;
use crate::column::{DecodedColumn, DecodedFlat, DecodedFlatColumn};
use crate::format::{
    BLOCK_FLAG_ALL_NULL, BLOCK_FLAG_HAS_NAN, BLOCK_FLAG_HAS_NULLS, BLOCK_FLAG_MIN_MAX_VALID,
    BlockEntry, COL_FLAG_DICT_SORTED, Encoding,
};
use crate::types::{
    PhysicalType, ScalarValue, f16_canonical_zero, f16_is_nan, f16_to_f32, f16_total_cmp,
};

/// Zone-map metadata computed for one mini-block.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct ZoneMapSummary {
    /// `BLOCK_FLAG_*` bitmask (`HAS_NULLS`, `ALL_NULL`, `MIN_MAX_VALID`, `HAS_NAN`).
    pub block_flags: u8,
    /// Number of null rows in the mini-block.
    pub null_count: u16,
    /// Active prefix length of `min_inline` (`0..=16`).
    pub min_inline_len: u8,
    /// Active prefix length of `max_inline` (`0..=16`).
    pub max_inline_len: u8,
    /// Lower bound (or constant value when `Encoding::Const`).
    pub min_inline: [u8; 16],
    /// Upper bound.
    pub max_inline: [u8; 16],
}

impl fmt::Debug for ZoneMapSummary {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ZoneMapSummary")
            .field("block_flags", &self.block_flags)
            .field("null_count", &self.null_count)
            .field("min_inline_len", &self.min_inline_len)
            .field("max_inline_len", &self.max_inline_len)
            .finish()
    }
}

impl ZoneMapSummary {
    fn empty() -> Self {
        Self {
            block_flags: 0,
            null_count: 0,
            min_inline_len: 0,
            max_inline_len: 0,
            min_inline: [0u8; 16],
            max_inline: [0u8; 16],
        }
    }
}

/// Typed scalar literal for zone-map predicate pruning.
#[derive(Clone, PartialEq)]
pub enum ZoneValue {
    /// Boolean literal.
    Bool(bool),
    /// Signed 64-bit integer literal (`Int8..Int64`, `Date64`, `Time32`, `Time64`, `Duration`).
    I64(i64),
    /// Unsigned 64-bit integer literal (`UInt8..UInt64`).
    U64(u64),
    /// IEEE-754 64-bit float literal (`Float16`, `Float32`, `Float64`).
    F64(f64),
    /// 128-bit decimal unscaled literal.
    Decimal128(i128),
    /// Nanosecond timestamp literal.
    TimestampNs(i64),
    /// Days-since-epoch date literal.
    Date(i32),
    /// Raw byte literal (`Utf8`, `Binary`, `FixedSizeBinary`).
    Bytes(Vec<u8>),
}

impl fmt::Debug for ZoneValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Bool(v) => f.debug_tuple("Bool").field(v).finish(),
            Self::I64(v) => f.debug_tuple("I64").field(v).finish(),
            Self::U64(v) => f.debug_tuple("U64").field(v).finish(),
            Self::F64(v) => f.debug_tuple("F64").field(v).finish(),
            Self::Decimal128(_) => f.write_str("Decimal128"),
            Self::TimestampNs(_) => f.write_str("TimestampNs"),
            Self::Date(v) => f.debug_tuple("Date").field(v).finish(),
            Self::Bytes(b) => f.debug_struct("Bytes").field("len", &b.len()).finish(),
        }
    }
}

/// Predicate evaluated against a mini-block's [`BlockEntry`] zone map.
#[derive(Clone, PartialEq)]
pub enum ZonePred {
    /// `col = v`
    Eq(ZoneValue),
    /// `col != v`
    Ne(ZoneValue),
    /// `col < v`
    Lt(ZoneValue),
    /// `col <= v`
    Le(ZoneValue),
    /// `col > v`
    Gt(ZoneValue),
    /// `col >= v`
    Ge(ZoneValue),
    /// `lo <= col && col <= hi`
    Between(ZoneValue, ZoneValue),
    /// `col IN (...)`
    In(Vec<ZoneValue>),
    /// `col IS NULL`
    IsNull,
    /// `col IS NOT NULL`
    IsNotNull,
    /// `col LIKE 'prefix%'` (raw byte prefix).
    Prefix(Vec<u8>),
}

impl fmt::Debug for ZonePred {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Eq(v) => f.debug_tuple("Eq").field(v).finish(),
            Self::Ne(v) => f.debug_tuple("Ne").field(v).finish(),
            Self::Lt(v) => f.debug_tuple("Lt").field(v).finish(),
            Self::Le(v) => f.debug_tuple("Le").field(v).finish(),
            Self::Gt(v) => f.debug_tuple("Gt").field(v).finish(),
            Self::Ge(v) => f.debug_tuple("Ge").field(v).finish(),
            Self::Between(lo, hi) => f.debug_tuple("Between").field(lo).field(hi).finish(),
            Self::In(vs) => f.debug_struct("In").field("count", &vs.len()).finish(),
            Self::IsNull => f.write_str("IsNull"),
            Self::IsNotNull => f.write_str("IsNotNull"),
            Self::Prefix(p) => f.debug_struct("Prefix").field("len", &p.len()).finish(),
        }
    }
}

#[inline]
fn canonicalize_f32(v: f32) -> f32 {
    if v == 0.0 { 0.0 } else { v }
}

#[inline]
fn canonicalize_f64(v: f64) -> f64 {
    if v == 0.0 { 0.0 } else { v }
}

/// Increments a 16-byte big-endian prefix by 1 with left-carry.
/// Returns `None` if all 16 bytes are `0xFF`.
pub(crate) fn carry_increment_16(prefix: &[u8; 16]) -> Option<[u8; 16]> {
    let mut out = *prefix;
    for b in out.iter_mut().rev() {
        if *b == 0xFF {
            *b = 0x00;
        } else {
            *b += 1;
            return Some(out);
        }
    }
    None
}

fn next_prefix(prefix: &[u8]) -> Option<Vec<u8>> {
    if prefix.is_empty() {
        return None;
    }
    let mut out = prefix.to_vec();
    for b in out.iter_mut().rev() {
        if *b == 0xFF {
            *b = 0x00;
        } else {
            *b += 1;
            return Some(out);
        }
    }
    None
}

pub(crate) fn count_col_nulls(col: &DecodedColumn) -> usize {
    match col {
        DecodedColumn::Flat(f) => f.nulls().map_or_else(
            || usize::from(matches!(f.data(), DecodedFlat::Null(_))) * f.len(),
            |bm| bm.count_zeros(),
        ),
        DecodedColumn::Const { value, len } => {
            if value.is_null() {
                *len
            } else {
                0
            }
        }
        DecodedColumn::Dict(d) => {
            let mut n = 0usize;
            for i in 0..d.len() {
                if d.is_null(i) {
                    n += 1;
                }
            }
            n
        }
        DecodedColumn::Rle(r) => {
            if !r.has_nulls() {
                return 0;
            }
            let mut n = 0usize;
            let mut prev = 0u32;
            for (run_idx, &end) in r.run_ends().iter().enumerate() {
                if r.values().is_null(run_idx) {
                    n += (end - prev) as usize;
                }
                prev = end;
            }
            n
        }
    }
}

/// Computes a sound value-space [`ZoneMapSummary`] for `col` (at most `u16::MAX` rows per mini-block).
pub fn compute_zone_map(col: &DecodedColumn) -> ZoneMapSummary {
    let len = col.len();
    if len == 0 {
        return ZoneMapSummary::empty();
    }

    let null_count_usize = count_col_nulls(col);
    let null_count = u16::try_from(null_count_usize).unwrap_or(u16::MAX);
    let mut flags = if null_count_usize > 0 {
        BLOCK_FLAG_HAS_NULLS
    } else {
        0
    };
    if null_count_usize == len {
        flags |= BLOCK_FLAG_ALL_NULL;
        let mut s = ZoneMapSummary::empty();
        s.block_flags = flags;
        s.null_count = null_count;
        return s;
    }

    if let DecodedColumn::Dict(d) = col {
        let dict_len = d.values().len();
        let mut present = Bitmap::new_zeroed(dict_len);
        let mut any = false;
        for (i, &code) in d.codes().iter().enumerate() {
            if !d.is_null(i) && (code as usize) < dict_len {
                let _ = present.set(code as usize, true);
                any = true;
            }
        }
        if !any {
            let mut s = ZoneMapSummary::empty();
            s.null_count = null_count;
            s.block_flags = flags | BLOCK_FLAG_ALL_NULL;
            return s;
        }
        return zone_map_from_flat_masked(d.values(), null_count, flags, Some(&present));
    }

    if let DecodedColumn::Const { value, .. } = col {
        return zone_map_from_scalar(value, null_count, flags);
    }

    if let DecodedColumn::Rle(r) = col {
        return zone_map_from_flat_masked(r.values(), null_count, flags, None);
    }

    if let DecodedColumn::Flat(f) = col {
        return zone_map_from_flat_masked(f, null_count, flags, None);
    }

    ZoneMapSummary::empty()
}

fn zone_map_from_scalar(value: &ScalarValue, null_count: u16, base_flags: u8) -> ZoneMapSummary {
    let mut s = ZoneMapSummary::empty();
    s.null_count = null_count;
    s.block_flags = base_flags;
    match value {
        ScalarValue::Null(_) => {
            s.block_flags |= BLOCK_FLAG_ALL_NULL;
        }
        ScalarValue::Bool(b) => {
            s.block_flags |= BLOCK_FLAG_MIN_MAX_VALID;
            s.min_inline_len = 1;
            s.max_inline_len = 1;
            s.min_inline[0] = u8::from(*b);
            s.max_inline[0] = u8::from(*b);
        }
        ScalarValue::Int8(v) => {
            s.block_flags |= BLOCK_FLAG_MIN_MAX_VALID;
            s.min_inline_len = 1;
            s.max_inline_len = 1;
            s.min_inline[0] = *v as u8;
            s.max_inline[0] = *v as u8;
        }
        ScalarValue::UInt8(v) => {
            s.block_flags |= BLOCK_FLAG_MIN_MAX_VALID;
            s.min_inline_len = 1;
            s.max_inline_len = 1;
            s.min_inline[0] = *v;
            s.max_inline[0] = *v;
        }
        ScalarValue::Int16(v) => {
            s.block_flags |= BLOCK_FLAG_MIN_MAX_VALID;
            s.min_inline_len = 2;
            s.max_inline_len = 2;
            s.min_inline[0..2].copy_from_slice(&v.to_le_bytes());
            s.max_inline[0..2].copy_from_slice(&v.to_le_bytes());
        }
        ScalarValue::UInt16(v) => {
            s.block_flags |= BLOCK_FLAG_MIN_MAX_VALID;
            s.min_inline_len = 2;
            s.max_inline_len = 2;
            s.min_inline[0..2].copy_from_slice(&v.to_le_bytes());
            s.max_inline[0..2].copy_from_slice(&v.to_le_bytes());
        }
        ScalarValue::Int32(v) | ScalarValue::Date32(v) | ScalarValue::Time32 { value: v, .. } => {
            s.block_flags |= BLOCK_FLAG_MIN_MAX_VALID;
            s.min_inline_len = 4;
            s.max_inline_len = 4;
            s.min_inline[0..4].copy_from_slice(&v.to_le_bytes());
            s.max_inline[0..4].copy_from_slice(&v.to_le_bytes());
        }
        ScalarValue::UInt32(v) => {
            s.block_flags |= BLOCK_FLAG_MIN_MAX_VALID;
            s.min_inline_len = 4;
            s.max_inline_len = 4;
            s.min_inline[0..4].copy_from_slice(&v.to_le_bytes());
            s.max_inline[0..4].copy_from_slice(&v.to_le_bytes());
        }
        ScalarValue::Int64(v)
        | ScalarValue::Date64(v)
        | ScalarValue::Time64 { value: v, .. }
        | ScalarValue::Timestamp { value: v, .. }
        | ScalarValue::Duration { value: v, .. } => {
            s.block_flags |= BLOCK_FLAG_MIN_MAX_VALID;
            s.min_inline_len = 8;
            s.max_inline_len = 8;
            s.min_inline[0..8].copy_from_slice(&v.to_le_bytes());
            s.max_inline[0..8].copy_from_slice(&v.to_le_bytes());
        }
        ScalarValue::UInt64(v) => {
            s.block_flags |= BLOCK_FLAG_MIN_MAX_VALID;
            s.min_inline_len = 8;
            s.max_inline_len = 8;
            s.min_inline[0..8].copy_from_slice(&v.to_le_bytes());
            s.max_inline[0..8].copy_from_slice(&v.to_le_bytes());
        }
        ScalarValue::Float16(v) => {
            if f16_is_nan(*v) {
                s.block_flags |= BLOCK_FLAG_HAS_NAN;
                s.min_inline_len = 2;
                s.min_inline[0..2].copy_from_slice(&v.to_le_bytes());
            } else {
                let c = f16_canonical_zero(*v);
                s.block_flags |= BLOCK_FLAG_MIN_MAX_VALID;
                s.min_inline_len = 2;
                s.max_inline_len = 2;
                s.min_inline[0..2].copy_from_slice(&v.to_le_bytes());
                s.max_inline[0..2].copy_from_slice(&c.to_le_bytes());
            }
        }
        ScalarValue::Float32(v) => {
            if v.is_nan() {
                s.block_flags |= BLOCK_FLAG_HAS_NAN;
                s.min_inline_len = 4;
                s.min_inline[0..4].copy_from_slice(&v.to_bits().to_le_bytes());
            } else {
                let c = canonicalize_f32(*v);
                s.block_flags |= BLOCK_FLAG_MIN_MAX_VALID;
                s.min_inline_len = 4;
                s.max_inline_len = 4;
                s.min_inline[0..4].copy_from_slice(&v.to_bits().to_le_bytes());
                s.max_inline[0..4].copy_from_slice(&c.to_bits().to_le_bytes());
            }
        }
        ScalarValue::Float64(v) => {
            if v.is_nan() {
                s.block_flags |= BLOCK_FLAG_HAS_NAN;
                // Keep exact NaN bits in min_inline for Const decode, but MIN_MAX_VALID = 0.
                s.min_inline_len = 8;
                s.min_inline[0..8].copy_from_slice(&v.to_bits().to_le_bytes());
            } else {
                let c = canonicalize_f64(*v);
                s.block_flags |= BLOCK_FLAG_MIN_MAX_VALID;
                s.min_inline_len = 8;
                s.max_inline_len = 8;
                // Preserve exact bits in min_inline for Const decode (-0.0 vs +0.0);
                // zonemap reader canonicalizes -0.0 -> +0.0.
                s.min_inline[0..8].copy_from_slice(&v.to_bits().to_le_bytes());
                s.max_inline[0..8].copy_from_slice(&c.to_bits().to_le_bytes());
            }
        }
        ScalarValue::Decimal128 { value: v, .. } => {
            s.block_flags |= BLOCK_FLAG_MIN_MAX_VALID;
            s.min_inline_len = 16;
            s.max_inline_len = 16;
            s.min_inline.copy_from_slice(&v.to_le_bytes());
            s.max_inline.copy_from_slice(&v.to_le_bytes());
        }
        ScalarValue::FixedSizeBinary(b) => {
            if b.len() <= 16 {
                s.block_flags |= BLOCK_FLAG_MIN_MAX_VALID;
                s.min_inline_len = b.len() as u8;
                s.max_inline_len = b.len() as u8;
                s.min_inline[..b.len()].copy_from_slice(b);
                s.max_inline[..b.len()].copy_from_slice(b);
            } else {
                set_varbytes_bounds(b, b, &mut s);
            }
        }
        ScalarValue::Utf8(str_val) => {
            set_varbytes_bounds(str_val.as_bytes(), str_val.as_bytes(), &mut s);
        }
        ScalarValue::Binary(bytes) => {
            set_varbytes_bounds(bytes, bytes, &mut s);
        }
        ScalarValue::Decimal256 { .. }
        | ScalarValue::Interval(_)
        | ScalarValue::List { .. }
        | ScalarValue::FixedSizeList { .. }
        | ScalarValue::Map { .. }
        | ScalarValue::Struct { .. } => {
            // MIN_MAX_VALID stays 0.
        }
    }
    s
}

#[inline]
fn for_each_included_row(
    n: usize,
    null_count: u16,
    nulls: Option<&Bitmap>,
    active: Option<&Bitmap>,
    mut f: impl FnMut(usize),
) {
    match (active, nulls) {
        (None, None) => {
            for i in 0..n {
                f(i);
            }
        }
        (None, Some(nbm)) if usize::from(null_count).saturating_mul(2) >= n => {
            for i in nbm.iter_ones() {
                if i < n {
                    f(i);
                }
            }
        }
        (None, Some(nbm)) => {
            for i in 0..n {
                if nbm.get(i) {
                    f(i);
                }
            }
        }
        (Some(abm), None) => {
            for i in abm.iter_ones() {
                if i < n {
                    f(i);
                }
            }
        }
        (Some(abm), Some(nbm)) => {
            for i in abm.iter_ones() {
                if i < n && nbm.get(i) {
                    f(i);
                }
            }
        }
    }
}

fn min_max_ord_masked<T: Ord + Copy>(
    vals: &[T],
    null_count: u16,
    nulls: Option<&Bitmap>,
    active: Option<&Bitmap>,
) -> Option<(T, T)> {
    let mut bounds: Option<(T, T)> = None;
    if active.is_none() && nulls.is_none() {
        if let Some((&first, rest)) = vals.split_first() {
            let mut mn = first;
            let mut mx = first;
            for &v in rest {
                if v < mn {
                    mn = v;
                }
                if v > mx {
                    mx = v;
                }
            }
            bounds = Some((mn, mx));
        }
    } else {
        for_each_included_row(vals.len(), null_count, nulls, active, |i| {
            let v = vals[i];
            bounds = Some(match bounds {
                Some((mn, mx)) => (mn.min(v), mx.max(v)),
                None => (v, v),
            });
        });
    }
    bounds
}

fn zone_map_from_flat_masked(
    flat: &DecodedFlatColumn,
    null_count: u16,
    base_flags: u8,
    active: Option<&Bitmap>,
) -> ZoneMapSummary {
    let mut s = ZoneMapSummary::empty();
    s.null_count = null_count;
    s.block_flags = base_flags;
    let nulls = flat.nulls();
    let n = flat.len();
    let unmasked = active.is_none() && nulls.is_none();

    match flat.data() {
        DecodedFlat::Null(_) => {
            s.block_flags |= BLOCK_FLAG_ALL_NULL;
        }
        DecodedFlat::Bool(bm) => {
            let mut min_v = true;
            let mut max_v = false;
            let mut any = false;
            if unmasked {
                if n > 0 {
                    any = true;
                    min_v = bm.all_ones();
                    max_v = !bm.all_zeros();
                }
            } else {
                for_each_included_row(n, null_count, nulls, active, |i| {
                    let b = bm.get(i);
                    any = true;
                    min_v &= b;
                    max_v |= b;
                });
            }
            if any {
                s.block_flags |= BLOCK_FLAG_MIN_MAX_VALID;
                s.min_inline_len = 1;
                s.max_inline_len = 1;
                s.min_inline[0] = u8::from(min_v);
                s.max_inline[0] = u8::from(max_v);
            }
        }
        DecodedFlat::Int8(vals) => {
            if let Some((min_v, max_v)) = min_max_ord_masked(vals, null_count, nulls, active) {
                s.block_flags |= BLOCK_FLAG_MIN_MAX_VALID;
                s.min_inline_len = 1;
                s.max_inline_len = 1;
                s.min_inline[0] = min_v as u8;
                s.max_inline[0] = max_v as u8;
            }
        }
        DecodedFlat::UInt8(vals) => {
            if let Some((min_v, max_v)) = min_max_ord_masked(vals, null_count, nulls, active) {
                s.block_flags |= BLOCK_FLAG_MIN_MAX_VALID;
                s.min_inline_len = 1;
                s.max_inline_len = 1;
                s.min_inline[0] = min_v;
                s.max_inline[0] = max_v;
            }
        }
        DecodedFlat::Int16(vals) => {
            if let Some((min_v, max_v)) = min_max_ord_masked(vals, null_count, nulls, active) {
                s.block_flags |= BLOCK_FLAG_MIN_MAX_VALID;
                s.min_inline_len = 2;
                s.max_inline_len = 2;
                s.min_inline[0..2].copy_from_slice(&min_v.to_le_bytes());
                s.max_inline[0..2].copy_from_slice(&max_v.to_le_bytes());
            }
        }
        DecodedFlat::UInt16(vals) => {
            if let Some((min_v, max_v)) = min_max_ord_masked(vals, null_count, nulls, active) {
                s.block_flags |= BLOCK_FLAG_MIN_MAX_VALID;
                s.min_inline_len = 2;
                s.max_inline_len = 2;
                s.min_inline[0..2].copy_from_slice(&min_v.to_le_bytes());
                s.max_inline[0..2].copy_from_slice(&max_v.to_le_bytes());
            }
        }
        DecodedFlat::Int32(vals)
        | DecodedFlat::Date32(vals)
        | DecodedFlat::Time32 { values: vals, .. } => {
            if let Some((min_v, max_v)) = min_max_ord_masked(vals, null_count, nulls, active) {
                s.block_flags |= BLOCK_FLAG_MIN_MAX_VALID;
                s.min_inline_len = 4;
                s.max_inline_len = 4;
                s.min_inline[0..4].copy_from_slice(&min_v.to_le_bytes());
                s.max_inline[0..4].copy_from_slice(&max_v.to_le_bytes());
            }
        }
        DecodedFlat::UInt32(vals) => {
            if let Some((min_v, max_v)) = min_max_ord_masked(vals, null_count, nulls, active) {
                s.block_flags |= BLOCK_FLAG_MIN_MAX_VALID;
                s.min_inline_len = 4;
                s.max_inline_len = 4;
                s.min_inline[0..4].copy_from_slice(&min_v.to_le_bytes());
                s.max_inline[0..4].copy_from_slice(&max_v.to_le_bytes());
            }
        }
        DecodedFlat::Int64(vals)
        | DecodedFlat::Date64(vals)
        | DecodedFlat::Time64 { values: vals, .. }
        | DecodedFlat::Timestamp { values: vals, .. }
        | DecodedFlat::Duration { values: vals, .. } => {
            if let Some((min_v, max_v)) = min_max_ord_masked(vals, null_count, nulls, active) {
                s.block_flags |= BLOCK_FLAG_MIN_MAX_VALID;
                s.min_inline_len = 8;
                s.max_inline_len = 8;
                s.min_inline[0..8].copy_from_slice(&min_v.to_le_bytes());
                s.max_inline[0..8].copy_from_slice(&max_v.to_le_bytes());
            }
        }
        DecodedFlat::UInt64(vals) => {
            if let Some((min_v, max_v)) = min_max_ord_masked(vals, null_count, nulls, active) {
                s.block_flags |= BLOCK_FLAG_MIN_MAX_VALID;
                s.min_inline_len = 8;
                s.max_inline_len = 8;
                s.min_inline[0..8].copy_from_slice(&min_v.to_le_bytes());
                s.max_inline[0..8].copy_from_slice(&max_v.to_le_bytes());
            }
        }
        DecodedFlat::Float16(vals) => {
            let mut has_nan = false;
            let mut min_v = 0u16;
            let mut max_v = 0u16;
            let mut any_non_nan = false;
            let mut visit = |v: u16| {
                if f16_is_nan(v) {
                    has_nan = true;
                } else {
                    let c = f16_canonical_zero(v);
                    if !any_non_nan {
                        min_v = c;
                        max_v = c;
                        any_non_nan = true;
                    } else {
                        if f16_total_cmp(c, min_v) == std::cmp::Ordering::Less {
                            min_v = c;
                        }
                        if f16_total_cmp(c, max_v) == std::cmp::Ordering::Greater {
                            max_v = c;
                        }
                    }
                }
            };
            if unmasked {
                for &v in vals {
                    visit(v);
                }
            } else {
                for_each_included_row(vals.len(), null_count, nulls, active, |i| {
                    visit(vals[i]);
                });
            }
            if has_nan {
                s.block_flags |= BLOCK_FLAG_HAS_NAN;
            }
            if any_non_nan {
                s.block_flags |= BLOCK_FLAG_MIN_MAX_VALID;
                s.min_inline_len = 2;
                s.max_inline_len = 2;
                s.min_inline[0..2].copy_from_slice(&min_v.to_le_bytes());
                s.max_inline[0..2].copy_from_slice(&max_v.to_le_bytes());
            }
        }
        DecodedFlat::Float32(vals) => {
            let mut has_nan = false;
            let mut min_v = f32::INFINITY;
            let mut max_v = f32::NEG_INFINITY;
            let mut any_non_nan = false;
            let mut visit = |v: f32| {
                if v.is_nan() {
                    has_nan = true;
                } else {
                    let c = canonicalize_f32(v);
                    if !any_non_nan {
                        min_v = c;
                        max_v = c;
                        any_non_nan = true;
                    } else {
                        if c < min_v {
                            min_v = c;
                        }
                        if c > max_v {
                            max_v = c;
                        }
                    }
                }
            };
            if unmasked {
                for &v in vals {
                    visit(v);
                }
            } else {
                for_each_included_row(vals.len(), null_count, nulls, active, |i| {
                    visit(vals[i]);
                });
            }
            if has_nan {
                s.block_flags |= BLOCK_FLAG_HAS_NAN;
            }
            if any_non_nan {
                s.block_flags |= BLOCK_FLAG_MIN_MAX_VALID;
                s.min_inline_len = 4;
                s.max_inline_len = 4;
                s.min_inline[0..4].copy_from_slice(&min_v.to_bits().to_le_bytes());
                s.max_inline[0..4].copy_from_slice(&max_v.to_bits().to_le_bytes());
            }
        }
        DecodedFlat::Float64(vals) => {
            let mut has_nan = false;
            let mut min_v = f64::INFINITY;
            let mut max_v = f64::NEG_INFINITY;
            let mut any_non_nan = false;
            let mut visit = |v: f64| {
                if v.is_nan() {
                    has_nan = true;
                } else {
                    let c = canonicalize_f64(v);
                    if !any_non_nan {
                        min_v = c;
                        max_v = c;
                        any_non_nan = true;
                    } else {
                        if c < min_v {
                            min_v = c;
                        }
                        if c > max_v {
                            max_v = c;
                        }
                    }
                }
            };
            if unmasked {
                for &v in vals {
                    visit(v);
                }
            } else {
                for_each_included_row(vals.len(), null_count, nulls, active, |i| {
                    visit(vals[i]);
                });
            }
            if has_nan {
                s.block_flags |= BLOCK_FLAG_HAS_NAN;
            }
            if any_non_nan {
                s.block_flags |= BLOCK_FLAG_MIN_MAX_VALID;
                s.min_inline_len = 8;
                s.max_inline_len = 8;
                s.min_inline[0..8].copy_from_slice(&min_v.to_bits().to_le_bytes());
                s.max_inline[0..8].copy_from_slice(&max_v.to_bits().to_le_bytes());
            }
        }
        DecodedFlat::Decimal128 { values, .. } => {
            if let Some((min_v, max_v)) = min_max_ord_masked(values, null_count, nulls, active) {
                s.block_flags |= BLOCK_FLAG_MIN_MAX_VALID;
                s.min_inline_len = 16;
                s.max_inline_len = 16;
                s.min_inline.copy_from_slice(&min_v.to_le_bytes());
                s.max_inline.copy_from_slice(&max_v.to_le_bytes());
            }
        }
        DecodedFlat::FixedSizeBinary(fb) => {
            let w = fb.width() as usize;
            let mut min_s: Option<&[u8]> = None;
            let mut max_s: Option<&[u8]> = None;
            for_each_included_row(fb.len(), null_count, nulls, active, |i| {
                if let Some(b) = fb.get(i) {
                    min_s = Some(match min_s {
                        Some(m) if m <= b => m,
                        _ => b,
                    });
                    max_s = Some(match max_s {
                        Some(m) if m >= b => m,
                        _ => b,
                    });
                }
            });
            if let (Some(mn), Some(mx)) = (min_s, max_s) {
                if w <= 16 {
                    s.block_flags |= BLOCK_FLAG_MIN_MAX_VALID;
                    s.min_inline_len = w as u8;
                    s.max_inline_len = w as u8;
                    s.min_inline[..w].copy_from_slice(mn);
                    s.max_inline[..w].copy_from_slice(mx);
                } else {
                    set_varbytes_bounds(mn, mx, &mut s);
                }
            }
        }
        DecodedFlat::Utf8(_) | DecodedFlat::Utf8Raw(_) => {
            if let Some((offs, bytes)) = flat.data().as_utf8_raw_parts() {
                let mut min_s: Option<&[u8]> = None;
                let mut max_s: Option<&[u8]> = None;
                for_each_included_row(n, null_count, nulls, active, |i| {
                    if let Some(b) = crate::codec::utf8_bytes_at(offs, bytes, i) {
                        min_s = Some(match min_s {
                            Some(m) if m <= b => m,
                            _ => b,
                        });
                        max_s = Some(match max_s {
                            Some(m) if m >= b => m,
                            _ => b,
                        });
                    }
                });
                if let (Some(mn), Some(mx)) = (min_s, max_s) {
                    set_varbytes_bounds(mn, mx, &mut s);
                }
            }
        }
        DecodedFlat::Binary(bdata) => {
            let mut min_s: Option<&[u8]> = None;
            let mut max_s: Option<&[u8]> = None;
            for_each_included_row(n, null_count, nulls, active, |i| {
                if let Some(b) = bdata.get(i) {
                    min_s = Some(match min_s {
                        Some(m) if m <= b => m,
                        _ => b,
                    });
                    max_s = Some(match max_s {
                        Some(m) if m >= b => m,
                        _ => b,
                    });
                }
            });
            if let (Some(mn), Some(mx)) = (min_s, max_s) {
                set_varbytes_bounds(mn, mx, &mut s);
            }
        }
        DecodedFlat::Decimal256 { .. }
        | DecodedFlat::Interval(_)
        | DecodedFlat::List { .. }
        | DecodedFlat::FixedSizeList { .. }
        | DecodedFlat::Map { .. }
        | DecodedFlat::MapUtf8(_)
        | DecodedFlat::Struct { .. } => {
            // MIN_MAX_VALID stays 0.
        }
    }

    s
}

fn set_varbytes_bounds(min_bytes: &[u8], max_bytes: &[u8], s: &mut ZoneMapSummary) {
    let min_len = min_bytes.len().min(16);
    s.min_inline_len = min_len as u8;
    s.min_inline[..min_len].copy_from_slice(&min_bytes[..min_len]);

    if max_bytes.len() <= 16 {
        let max_len = max_bytes.len();
        s.max_inline_len = max_len as u8;
        s.max_inline[..max_len].copy_from_slice(max_bytes);
        s.block_flags |= BLOCK_FLAG_MIN_MAX_VALID;
    } else {
        let mut prefix = [0u8; 16];
        prefix.copy_from_slice(&max_bytes[..16]);
        if let Some(upper) = carry_increment_16(&prefix) {
            s.max_inline_len = 16;
            s.max_inline.copy_from_slice(&upper);
            s.block_flags |= BLOCK_FLAG_MIN_MAX_VALID;
        } else {
            // All 16 prefix bytes are 0xFF: upper bound overflows -> clear MIN_MAX_VALID.
            s.block_flags &= !BLOCK_FLAG_MIN_MAX_VALID;
            s.max_inline_len = 0;
        }
    }
}

/// Evaluates whether a mini-block described by `entry` may contain any row matching `pred`.
///
/// Returning `true` is always safe; returning `false` means the mini-block is
/// guaranteed to have zero matching rows and may be skipped.
pub fn zone_map_may_match(
    entry: &BlockEntry,
    dt: &PhysicalType,
    col_flags: u8,
    pred: &ZonePred,
    dict: Option<&FileDict>,
) -> bool {
    if entry.row_count == 0 {
        return false;
    }

    let has_nan = (entry.block_flags & BLOCK_FLAG_HAS_NAN) != 0;

    match pred {
        ZonePred::IsNull => {
            return entry.null_count > 0 || (entry.block_flags & BLOCK_FLAG_HAS_NULLS) != 0;
        }
        ZonePred::IsNotNull => {
            if (entry.block_flags & BLOCK_FLAG_ALL_NULL) != 0 {
                return false;
            }
            if matches!(
                dt,
                PhysicalType::Float16 | PhysicalType::Float32 | PhysicalType::Float64
            ) && has_nan
            {
                return true;
            }
            return entry.null_count < entry.row_count;
        }
        _ => {}
    }

    if entry.null_count == entry.row_count || (entry.block_flags & BLOCK_FLAG_ALL_NULL) != 0 {
        return false;
    }

    if entry.encoding == Encoding::Dict {
        return dict_zone_map_may_match(entry, col_flags, pred, dict);
    }

    let min_max_valid = (entry.block_flags & BLOCK_FLAG_MIN_MAX_VALID) != 0;
    if !min_max_valid {
        return true;
    }

    match dt {
        PhysicalType::Null
        | PhysicalType::Decimal256 { .. }
        | PhysicalType::Interval
        | PhysicalType::List(_)
        | PhysicalType::FixedSizeList { .. }
        | PhysicalType::Map { .. }
        | PhysicalType::Struct(_) => true,
        PhysicalType::Bool => {
            if entry.min_inline_len < 1 || entry.max_inline_len < 1 {
                return true;
            }
            let min_b = entry.min_inline[0] != 0;
            let max_b = entry.max_inline[0] != 0;
            eval_ord_pred(min_b, max_b, pred, |v| match v {
                ZoneValue::Bool(b) => Some(*b),
                _ => None,
            })
        }
        PhysicalType::Int8 => {
            if entry.min_inline_len < 1 || entry.max_inline_len < 1 {
                return true;
            }
            let min_v = i64::from(entry.min_inline[0] as i8);
            let max_v = i64::from(entry.max_inline[0] as i8);
            eval_ord_pred(min_v, max_v, pred, |v| match v {
                ZoneValue::I64(x) => Some(*x),
                _ => None,
            })
        }
        PhysicalType::Int16 => {
            if entry.min_inline_len < 2 || entry.max_inline_len < 2 {
                return true;
            }
            let min_v = i64::from(read_i16_le(&entry.min_inline));
            let max_v = i64::from(read_i16_le(&entry.max_inline));
            eval_ord_pred(min_v, max_v, pred, |v| match v {
                ZoneValue::I64(x) => Some(*x),
                _ => None,
            })
        }
        PhysicalType::Int32 | PhysicalType::Time32(_) => {
            if entry.min_inline_len < 4 || entry.max_inline_len < 4 {
                return true;
            }
            let min_v = i64::from(read_i32_le(&entry.min_inline));
            let max_v = i64::from(read_i32_le(&entry.max_inline));
            eval_ord_pred(min_v, max_v, pred, |v| match v {
                ZoneValue::I64(x) => Some(*x),
                _ => None,
            })
        }
        PhysicalType::Int64
        | PhysicalType::Date64
        | PhysicalType::Time64(_)
        | PhysicalType::Duration(_) => {
            if entry.min_inline_len < 8 || entry.max_inline_len < 8 {
                return true;
            }
            let min_v = read_i64_le(&entry.min_inline);
            let max_v = read_i64_le(&entry.max_inline);
            eval_ord_pred(min_v, max_v, pred, |v| match v {
                ZoneValue::I64(x) => Some(*x),
                _ => None,
            })
        }
        PhysicalType::Timestamp { .. } => {
            if entry.min_inline_len < 8 || entry.max_inline_len < 8 {
                return true;
            }
            let min_v = read_i64_le(&entry.min_inline);
            let max_v = read_i64_le(&entry.max_inline);
            eval_ord_pred(min_v, max_v, pred, |v| match v {
                ZoneValue::I64(x) | ZoneValue::TimestampNs(x) => Some(*x),
                _ => None,
            })
        }
        PhysicalType::Date32 => {
            if entry.min_inline_len < 4 || entry.max_inline_len < 4 {
                return true;
            }
            let min_v = read_i32_le(&entry.min_inline);
            let max_v = read_i32_le(&entry.max_inline);
            eval_ord_pred(min_v, max_v, pred, |v| match v {
                ZoneValue::Date(x) => Some(*x),
                _ => None,
            })
        }
        PhysicalType::UInt8 => {
            if entry.min_inline_len < 1 || entry.max_inline_len < 1 {
                return true;
            }
            let min_v = u64::from(entry.min_inline[0]);
            let max_v = u64::from(entry.max_inline[0]);
            eval_ord_pred(min_v, max_v, pred, |v| match v {
                ZoneValue::U64(x) => Some(*x),
                _ => None,
            })
        }
        PhysicalType::UInt16 => {
            if entry.min_inline_len < 2 || entry.max_inline_len < 2 {
                return true;
            }
            let min_v = u64::from(read_u16_le(&entry.min_inline));
            let max_v = u64::from(read_u16_le(&entry.max_inline));
            eval_ord_pred(min_v, max_v, pred, |v| match v {
                ZoneValue::U64(x) => Some(*x),
                _ => None,
            })
        }
        PhysicalType::UInt32 => {
            if entry.min_inline_len < 4 || entry.max_inline_len < 4 {
                return true;
            }
            let min_v = u64::from(read_u32_le(&entry.min_inline));
            let max_v = u64::from(read_u32_le(&entry.max_inline));
            eval_ord_pred(min_v, max_v, pred, |v| match v {
                ZoneValue::U64(x) => Some(*x),
                _ => None,
            })
        }
        PhysicalType::UInt64 => {
            if entry.min_inline_len < 8 || entry.max_inline_len < 8 {
                return true;
            }
            let min_v = read_u64_le(&entry.min_inline);
            let max_v = read_u64_le(&entry.max_inline);
            eval_ord_pred(min_v, max_v, pred, |v| match v {
                ZoneValue::U64(x) => Some(*x),
                _ => None,
            })
        }
        PhysicalType::Decimal128 { .. } => {
            if entry.min_inline_len < 16 || entry.max_inline_len < 16 {
                return true;
            }
            let min_v = i128::from_le_bytes(entry.min_inline);
            let max_v = i128::from_le_bytes(entry.max_inline);
            eval_ord_pred(min_v, max_v, pred, |v| match v {
                ZoneValue::Decimal128(x) => Some(*x),
                _ => None,
            })
        }
        PhysicalType::Float16 => {
            if entry.min_inline_len < 2 || entry.max_inline_len < 2 {
                return true;
            }
            let min_f = canonicalize_f64(f64::from(f16_to_f32(read_u16_le(&entry.min_inline))));
            let max_f = canonicalize_f64(f64::from(f16_to_f32(read_u16_le(&entry.max_inline))));
            if min_f.is_nan() || max_f.is_nan() || min_f > max_f {
                return true;
            }
            eval_f64_pred(min_f, max_f, has_nan, pred)
        }
        PhysicalType::Float32 => {
            if entry.min_inline_len < 4 || entry.max_inline_len < 4 {
                return true;
            }
            let min_f = canonicalize_f64(f64::from(f32::from_bits(read_u32_le(&entry.min_inline))));
            let max_f = canonicalize_f64(f64::from(f32::from_bits(read_u32_le(&entry.max_inline))));
            if min_f.is_nan() || max_f.is_nan() || min_f > max_f {
                return true;
            }
            eval_f64_pred(min_f, max_f, has_nan, pred)
        }
        PhysicalType::Float64 => {
            if entry.min_inline_len < 8 || entry.max_inline_len < 8 {
                return true;
            }
            let min_f = canonicalize_f64(f64::from_bits(read_u64_le(&entry.min_inline)));
            let max_f = canonicalize_f64(f64::from_bits(read_u64_le(&entry.max_inline)));
            if min_f.is_nan() || max_f.is_nan() || min_f > max_f {
                return true;
            }
            eval_f64_pred(min_f, max_f, has_nan, pred)
        }
        PhysicalType::Utf8 | PhysicalType::Binary | PhysicalType::FixedSizeBinary(_) => {
            if entry.min_inline_len > 16 || entry.max_inline_len > 16 {
                return true;
            }
            let min_b = &entry.min_inline[..usize::from(entry.min_inline_len)];
            let max_b = &entry.max_inline[..usize::from(entry.max_inline_len)];
            eval_bytes_pred(min_b, max_b, pred)
        }
    }
}

fn dict_zone_map_may_match(
    entry: &BlockEntry,
    col_flags: u8,
    pred: &ZonePred,
    dict: Option<&FileDict>,
) -> bool {
    let Some(dict) = dict else {
        return true;
    };
    let has_min_max = (entry.block_flags & BLOCK_FLAG_MIN_MAX_VALID) != 0
        && entry.min_inline_len >= 4
        && entry.max_inline_len >= 4;
    let min_code = u32::from_le_bytes([
        entry.min_inline[0],
        entry.min_inline[1],
        entry.min_inline[2],
        entry.min_inline[3],
    ]);
    let max_code = u32::from_le_bytes([
        entry.max_inline[0],
        entry.max_inline[1],
        entry.max_inline[2],
        entry.max_inline[3],
    ]);

    let dict_sorted = (col_flags & COL_FLAG_DICT_SORTED) != 0 && dict.is_sorted();

    match pred {
        ZonePred::Eq(ZoneValue::Bytes(target)) => {
            let Some(code) = dict.lookup_code(target) else {
                return false;
            };
            if has_min_max && (code < min_code || code > max_code) {
                return false;
            }
            true
        }
        ZonePred::In(vals) => vals.iter().any(|v| match v {
            ZoneValue::Bytes(target) => match dict.lookup_code(target) {
                None => false,
                Some(code) => !has_min_max || (code >= min_code && code <= max_code),
            },
            _ => true,
        }),
        ZonePred::Ne(ZoneValue::Bytes(target)) => {
            if has_min_max && min_code == max_code && dict.lookup_code(target) == Some(min_code) {
                return false;
            }
            true
        }
        ZonePred::Lt(_)
        | ZonePred::Le(_)
        | ZonePred::Gt(_)
        | ZonePred::Ge(_)
        | ZonePred::Between(_, _)
        | ZonePred::Prefix(_) => {
            if !dict_sorted || !has_min_max {
                return true;
            }
            let (Some(min_b), Some(max_b)) =
                (dict.entry_bytes(min_code), dict.entry_bytes(max_code))
            else {
                return true;
            };
            eval_bytes_pred(min_b, max_b, pred)
        }
        _ => true,
    }
}

fn eval_ord_pred<T: Ord + Copy>(
    min_v: T,
    max_v: T,
    pred: &ZonePred,
    extract: impl Fn(&ZoneValue) -> Option<T>,
) -> bool {
    match pred {
        ZonePred::Eq(v) => extract(v).is_none_or(|x| x >= min_v && x <= max_v),
        ZonePred::Ne(v) => extract(v).is_none_or(|x| !(min_v == max_v && min_v == x)),
        ZonePred::Lt(v) => extract(v).is_none_or(|x| min_v < x),
        ZonePred::Le(v) => extract(v).is_none_or(|x| min_v <= x),
        ZonePred::Gt(v) => extract(v).is_none_or(|x| max_v > x),
        ZonePred::Ge(v) => extract(v).is_none_or(|x| max_v >= x),
        ZonePred::Between(lo, hi) => match (extract(lo), extract(hi)) {
            (Some(l), Some(h)) => l <= h && h >= min_v && l <= max_v,
            _ => true,
        },
        ZonePred::In(vs) => vs
            .iter()
            .any(|v| extract(v).is_none_or(|x| x >= min_v && x <= max_v)),
        ZonePred::IsNull | ZonePred::IsNotNull | ZonePred::Prefix(_) => true,
    }
}

fn eval_f64_pred(min_f: f64, max_f: f64, has_nan: bool, pred: &ZonePred) -> bool {
    match pred {
        ZonePred::Eq(ZoneValue::F64(x)) => {
            if x.is_nan() {
                has_nan
            } else {
                let c = canonicalize_f64(*x);
                c >= min_f && c <= max_f
            }
        }
        ZonePred::Ne(ZoneValue::F64(x)) => {
            if has_nan {
                // Spec §3.4.4: NEVER prune `!=` when HAS_NAN == 1.
                true
            } else if x.is_nan() {
                true
            } else {
                let c = canonicalize_f64(*x);
                !(min_f == max_f && min_f == c)
            }
        }
        ZonePred::Lt(ZoneValue::F64(x)) => {
            if x.is_nan() {
                true
            } else {
                let c = canonicalize_f64(*x);
                min_f < c
            }
        }
        ZonePred::Le(ZoneValue::F64(x)) => {
            if x.is_nan() {
                true
            } else {
                let c = canonicalize_f64(*x);
                min_f <= c
            }
        }
        ZonePred::Gt(ZoneValue::F64(x)) => {
            if has_nan || x.is_nan() {
                // Spec §3.4.4: NEVER prune `>` when HAS_NAN == 1 (total order NaN > +inf).
                has_nan
            } else {
                let c = canonicalize_f64(*x);
                max_f > c
            }
        }
        ZonePred::Ge(ZoneValue::F64(x)) => {
            if has_nan || x.is_nan() {
                // Spec §3.4.4: NEVER prune `>=` when HAS_NAN == 1.
                has_nan
            } else {
                let c = canonicalize_f64(*x);
                max_f >= c
            }
        }
        ZonePred::Between(ZoneValue::F64(lo), ZoneValue::F64(hi)) => {
            if lo.is_nan() || hi.is_nan() {
                return true;
            }
            let l = canonicalize_f64(*lo);
            let h = canonicalize_f64(*hi);
            l <= h && h >= min_f && l <= max_f
        }
        ZonePred::In(vs) => vs.iter().any(|v| match v {
            ZoneValue::F64(x) => {
                if x.is_nan() {
                    has_nan
                } else {
                    let c = canonicalize_f64(*x);
                    c >= min_f && c <= max_f
                }
            }
            _ => true,
        }),
        _ => true,
    }
}

fn eval_bytes_pred(min_b: &[u8], max_b: &[u8], pred: &ZonePred) -> bool {
    match pred {
        ZonePred::Eq(ZoneValue::Bytes(t)) => {
            let t = t.as_slice();
            t >= min_b && t <= max_b
        }
        ZonePred::Ne(ZoneValue::Bytes(t)) => {
            let t = t.as_slice();
            !(min_b == max_b && min_b == t)
        }
        ZonePred::Lt(ZoneValue::Bytes(t)) => min_b < t.as_slice(),
        ZonePred::Le(ZoneValue::Bytes(t)) => min_b <= t.as_slice(),
        ZonePred::Gt(ZoneValue::Bytes(t)) => max_b > t.as_slice(),
        ZonePred::Ge(ZoneValue::Bytes(t)) => max_b >= t.as_slice(),
        ZonePred::Between(ZoneValue::Bytes(lo), ZoneValue::Bytes(hi)) => {
            let (l, h) = (lo.as_slice(), hi.as_slice());
            l <= h && h >= min_b && l <= max_b
        }
        ZonePred::In(vs) => vs.iter().any(|v| match v {
            ZoneValue::Bytes(t) => {
                let t = t.as_slice();
                t >= min_b && t <= max_b
            }
            _ => true,
        }),
        ZonePred::Prefix(p) => {
            if p.is_empty() {
                return true;
            }
            if max_b < p.as_slice() {
                return false;
            }
            if let Some(upper) = next_prefix(p)
                && min_b >= upper.as_slice()
            {
                return false;
            }
            true
        }
        _ => true,
    }
}

#[inline]
fn read_i16_le(buf: &[u8; 16]) -> i16 {
    i16::from_le_bytes([buf[0], buf[1]])
}

#[inline]
fn read_u16_le(buf: &[u8; 16]) -> u16 {
    u16::from_le_bytes([buf[0], buf[1]])
}

#[inline]
fn read_i32_le(buf: &[u8; 16]) -> i32 {
    i32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]])
}

#[inline]
fn read_u32_le(buf: &[u8; 16]) -> u32 {
    u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]])
}

#[inline]
fn read_i64_le(buf: &[u8; 16]) -> i64 {
    i64::from_le_bytes([
        buf[0], buf[1], buf[2], buf[3], buf[4], buf[5], buf[6], buf[7],
    ])
}

#[inline]
fn read_u64_le(buf: &[u8; 16]) -> u64 {
    u64::from_le_bytes([
        buf[0], buf[1], buf[2], buf[3], buf[4], buf[5], buf[6], buf[7],
    ])
}

/// Returns `true` ONLY when every single row in `entry` is mathematically guaranteed
/// to satisfy `pred` (zero false positives).
///
/// Returning `false` is always safe; returning `true` allows callers to skip
/// reading, decoding, and evaluating `entry` for `pred`.
pub fn zone_map_always_matches(entry: &BlockEntry, dt: &PhysicalType, pred: &ZonePred) -> bool {
    if entry.row_count == 0
        || entry.null_count > 0
        || (entry.block_flags & (BLOCK_FLAG_HAS_NULLS | BLOCK_FLAG_ALL_NULL)) != 0
        || (entry.block_flags & BLOCK_FLAG_MIN_MAX_VALID) == 0
        || matches!(entry.encoding, Encoding::Dict | Encoding::PayloadRefs)
    {
        return false;
    }

    let has_nan = (entry.block_flags & BLOCK_FLAG_HAS_NAN) != 0;
    if matches!(
        dt,
        PhysicalType::Float16 | PhysicalType::Float32 | PhysicalType::Float64
    ) && has_nan
    {
        return false;
    }

    match dt {
        PhysicalType::Null
        | PhysicalType::Decimal256 { .. }
        | PhysicalType::Interval
        | PhysicalType::List(_)
        | PhysicalType::FixedSizeList { .. }
        | PhysicalType::Map { .. }
        | PhysicalType::Struct(_) => false,
        PhysicalType::Bool => {
            if entry.min_inline_len < 1 || entry.max_inline_len < 1 {
                return false;
            }
            let min_b = entry.min_inline[0] != 0;
            let max_b = entry.max_inline[0] != 0;
            eval_ord_always_matches(min_b, max_b, pred, |v| match v {
                ZoneValue::Bool(b) => Some(*b),
                _ => None,
            })
        }
        PhysicalType::Int8 => {
            if entry.min_inline_len < 1 || entry.max_inline_len < 1 {
                return false;
            }
            let min_v = i64::from(entry.min_inline[0] as i8);
            let max_v = i64::from(entry.max_inline[0] as i8);
            eval_ord_always_matches(min_v, max_v, pred, |v| match v {
                ZoneValue::I64(x) => Some(*x),
                _ => None,
            })
        }
        PhysicalType::Int16 => {
            if entry.min_inline_len < 2 || entry.max_inline_len < 2 {
                return false;
            }
            let min_v = i64::from(read_i16_le(&entry.min_inline));
            let max_v = i64::from(read_i16_le(&entry.max_inline));
            eval_ord_always_matches(min_v, max_v, pred, |v| match v {
                ZoneValue::I64(x) => Some(*x),
                _ => None,
            })
        }
        PhysicalType::Int32 | PhysicalType::Time32(_) => {
            if entry.min_inline_len < 4 || entry.max_inline_len < 4 {
                return false;
            }
            let min_v = i64::from(read_i32_le(&entry.min_inline));
            let max_v = i64::from(read_i32_le(&entry.max_inline));
            eval_ord_always_matches(min_v, max_v, pred, |v| match v {
                ZoneValue::I64(x) => Some(*x),
                _ => None,
            })
        }
        PhysicalType::Int64
        | PhysicalType::Date64
        | PhysicalType::Time64(_)
        | PhysicalType::Duration(_) => {
            if entry.min_inline_len < 8 || entry.max_inline_len < 8 {
                return false;
            }
            let min_v = read_i64_le(&entry.min_inline);
            let max_v = read_i64_le(&entry.max_inline);
            eval_ord_always_matches(min_v, max_v, pred, |v| match v {
                ZoneValue::I64(x) => Some(*x),
                _ => None,
            })
        }
        PhysicalType::Timestamp { .. } => {
            if entry.min_inline_len < 8 || entry.max_inline_len < 8 {
                return false;
            }
            let min_v = read_i64_le(&entry.min_inline);
            let max_v = read_i64_le(&entry.max_inline);
            eval_ord_always_matches(min_v, max_v, pred, |v| match v {
                ZoneValue::I64(x) | ZoneValue::TimestampNs(x) => Some(*x),
                _ => None,
            })
        }
        PhysicalType::Date32 => {
            if entry.min_inline_len < 4 || entry.max_inline_len < 4 {
                return false;
            }
            let min_v = read_i32_le(&entry.min_inline);
            let max_v = read_i32_le(&entry.max_inline);
            eval_ord_always_matches(min_v, max_v, pred, |v| match v {
                ZoneValue::Date(x) => Some(*x),
                _ => None,
            })
        }
        PhysicalType::UInt8 => {
            if entry.min_inline_len < 1 || entry.max_inline_len < 1 {
                return false;
            }
            let min_v = u64::from(entry.min_inline[0]);
            let max_v = u64::from(entry.max_inline[0]);
            eval_ord_always_matches(min_v, max_v, pred, |v| match v {
                ZoneValue::U64(x) => Some(*x),
                _ => None,
            })
        }
        PhysicalType::UInt16 => {
            if entry.min_inline_len < 2 || entry.max_inline_len < 2 {
                return false;
            }
            let min_v = u64::from(read_u16_le(&entry.min_inline));
            let max_v = u64::from(read_u16_le(&entry.max_inline));
            eval_ord_always_matches(min_v, max_v, pred, |v| match v {
                ZoneValue::U64(x) => Some(*x),
                _ => None,
            })
        }
        PhysicalType::UInt32 => {
            if entry.min_inline_len < 4 || entry.max_inline_len < 4 {
                return false;
            }
            let min_v = u64::from(read_u32_le(&entry.min_inline));
            let max_v = u64::from(read_u32_le(&entry.max_inline));
            eval_ord_always_matches(min_v, max_v, pred, |v| match v {
                ZoneValue::U64(x) => Some(*x),
                _ => None,
            })
        }
        PhysicalType::UInt64 => {
            if entry.min_inline_len < 8 || entry.max_inline_len < 8 {
                return false;
            }
            let min_v = read_u64_le(&entry.min_inline);
            let max_v = read_u64_le(&entry.max_inline);
            eval_ord_always_matches(min_v, max_v, pred, |v| match v {
                ZoneValue::U64(x) => Some(*x),
                _ => None,
            })
        }
        PhysicalType::Decimal128 { .. } => {
            if entry.min_inline_len < 16 || entry.max_inline_len < 16 {
                return false;
            }
            let min_v = i128::from_le_bytes(entry.min_inline);
            let max_v = i128::from_le_bytes(entry.max_inline);
            eval_ord_always_matches(min_v, max_v, pred, |v| match v {
                ZoneValue::Decimal128(x) => Some(*x),
                _ => None,
            })
        }
        PhysicalType::Float16 => {
            if entry.min_inline_len < 2 || entry.max_inline_len < 2 {
                return false;
            }
            let min_f = canonicalize_f64(f64::from(f16_to_f32(read_u16_le(&entry.min_inline))));
            let max_f = canonicalize_f64(f64::from(f16_to_f32(read_u16_le(&entry.max_inline))));
            if min_f.is_nan() || max_f.is_nan() || min_f > max_f {
                return false;
            }
            eval_f64_always_matches(min_f, max_f, pred)
        }
        PhysicalType::Float32 => {
            if entry.min_inline_len < 4 || entry.max_inline_len < 4 {
                return false;
            }
            let min_f = canonicalize_f64(f64::from(f32::from_bits(read_u32_le(&entry.min_inline))));
            let max_f = canonicalize_f64(f64::from(f32::from_bits(read_u32_le(&entry.max_inline))));
            if min_f.is_nan() || max_f.is_nan() || min_f > max_f {
                return false;
            }
            eval_f64_always_matches(min_f, max_f, pred)
        }
        PhysicalType::Float64 => {
            if entry.min_inline_len < 8 || entry.max_inline_len < 8 {
                return false;
            }
            let min_f = canonicalize_f64(f64::from_bits(read_u64_le(&entry.min_inline)));
            let max_f = canonicalize_f64(f64::from_bits(read_u64_le(&entry.max_inline)));
            if min_f.is_nan() || max_f.is_nan() || min_f > max_f {
                return false;
            }
            eval_f64_always_matches(min_f, max_f, pred)
        }
        PhysicalType::FixedSizeBinary(w) => {
            if *w > 16 {
                return matches!(pred, ZonePred::IsNotNull);
            }
            let w_u8 = *w as u8;
            if entry.min_inline_len != w_u8 || entry.max_inline_len != w_u8 {
                return false;
            }
            let min_b = &entry.min_inline[..usize::from(w_u8)];
            let max_b = &entry.max_inline[..usize::from(w_u8)];
            eval_exact_bytes_always_matches(min_b, max_b, pred)
        }
        PhysicalType::Utf8 | PhysicalType::Binary => {
            if entry.min_inline_len > 16 || entry.max_inline_len > 16 {
                return false;
            }
            match pred {
                ZonePred::IsNotNull => true,
                ZonePred::Ne(ZoneValue::Bytes(t)) if t.is_empty() => entry.min_inline_len > 0,
                _ => {
                    if entry.min_inline_len < 16 && entry.max_inline_len < 16 {
                        let min_b = &entry.min_inline[..usize::from(entry.min_inline_len)];
                        let max_b = &entry.max_inline[..usize::from(entry.max_inline_len)];
                        eval_exact_bytes_always_matches(min_b, max_b, pred)
                    } else {
                        false
                    }
                }
            }
        }
    }
}

fn eval_ord_always_matches<T: Ord + Copy>(
    min_v: T,
    max_v: T,
    pred: &ZonePred,
    extract: impl Fn(&ZoneValue) -> Option<T>,
) -> bool {
    if min_v > max_v {
        return false;
    }
    match pred {
        ZonePred::IsNotNull => true,
        ZonePred::Eq(v) => extract(v).is_some_and(|x| min_v == max_v && min_v == x),
        ZonePred::Ne(v) => extract(v).is_some_and(|x| max_v < x || min_v > x),
        ZonePred::Lt(v) => extract(v).is_some_and(|x| max_v < x),
        ZonePred::Le(v) => extract(v).is_some_and(|x| max_v <= x),
        ZonePred::Gt(v) => extract(v).is_some_and(|x| min_v > x),
        ZonePred::Ge(v) => extract(v).is_some_and(|x| min_v >= x),
        ZonePred::Between(lo, hi) => match (extract(lo), extract(hi)) {
            (Some(l), Some(h)) => l <= h && min_v >= l && max_v <= h,
            _ => false,
        },
        ZonePred::In(vs) => {
            min_v == max_v && vs.iter().any(|v| extract(v).is_some_and(|x| x == min_v))
        }
        ZonePred::IsNull | ZonePred::Prefix(_) => false,
    }
}

fn eval_f64_always_matches(min_f: f64, max_f: f64, pred: &ZonePred) -> bool {
    match pred {
        ZonePred::IsNotNull => true,
        ZonePred::Eq(ZoneValue::F64(x)) => {
            !x.is_nan() && {
                let c = canonicalize_f64(*x);
                min_f == max_f && min_f == c
            }
        }
        ZonePred::Ne(ZoneValue::F64(x)) => {
            !x.is_nan() && {
                let c = canonicalize_f64(*x);
                max_f < c || min_f > c
            }
        }
        ZonePred::Lt(ZoneValue::F64(x)) => !x.is_nan() && max_f < canonicalize_f64(*x),
        ZonePred::Le(ZoneValue::F64(x)) => !x.is_nan() && max_f <= canonicalize_f64(*x),
        ZonePred::Gt(ZoneValue::F64(x)) => !x.is_nan() && min_f > canonicalize_f64(*x),
        ZonePred::Ge(ZoneValue::F64(x)) => !x.is_nan() && min_f >= canonicalize_f64(*x),
        ZonePred::Between(ZoneValue::F64(lo), ZoneValue::F64(hi)) => {
            if lo.is_nan() || hi.is_nan() {
                return false;
            }
            let l = canonicalize_f64(*lo);
            let h = canonicalize_f64(*hi);
            l <= h && min_f >= l && max_f <= h
        }
        ZonePred::In(vs) => {
            min_f == max_f
                && vs.iter().any(|v| match v {
                    ZoneValue::F64(x) if !x.is_nan() => canonicalize_f64(*x) == min_f,
                    _ => false,
                })
        }
        _ => false,
    }
}

fn eval_exact_bytes_always_matches(min_b: &[u8], max_b: &[u8], pred: &ZonePred) -> bool {
    if min_b > max_b {
        return false;
    }
    match pred {
        ZonePred::IsNotNull => true,
        ZonePred::Eq(ZoneValue::Bytes(t)) => {
            let t = t.as_slice();
            min_b == max_b && min_b == t
        }
        ZonePred::Ne(ZoneValue::Bytes(t)) => {
            let t = t.as_slice();
            max_b < t || min_b > t
        }
        ZonePred::Lt(ZoneValue::Bytes(t)) => max_b < t.as_slice(),
        ZonePred::Le(ZoneValue::Bytes(t)) => max_b <= t.as_slice(),
        ZonePred::Gt(ZoneValue::Bytes(t)) => min_b > t.as_slice(),
        ZonePred::Ge(ZoneValue::Bytes(t)) => min_b >= t.as_slice(),
        ZonePred::Between(ZoneValue::Bytes(lo), ZoneValue::Bytes(hi)) => {
            let (l, h) = (lo.as_slice(), hi.as_slice());
            l <= h && min_b >= l && max_b <= h
        }
        ZonePred::In(vs) => {
            min_b == max_b
                && vs
                    .iter()
                    .any(|v| matches!(v, ZoneValue::Bytes(t) if t.as_slice() == min_b))
        }
        ZonePred::Prefix(p) => min_b.starts_with(p) && max_b.starts_with(p),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bitmap::Bitmap;
    use crate::column::{BinaryBuffer, FixedBinaryBuffer, Utf8Buffer};
    use crate::format::{Codec, Encoding};

    fn make_entry(encoding: Encoding, zm: ZoneMapSummary, row_count: u16) -> BlockEntry {
        BlockEntry {
            first_row: 0,
            row_count,
            null_count: zm.null_count,
            offset: 0,
            stored_len: 0,
            raw_len: 0,
            encoding,
            codec: Codec::None,
            block_flags: zm.block_flags,
            min_inline_len: zm.min_inline_len,
            max_inline_len: zm.max_inline_len,
            ext_flags: 0,
            reserved: [0; 2],
            min_inline: zm.min_inline,
            max_inline: zm.max_inline,
        }
    }

    #[test]
    fn zone_map_always_matches_soundness_numeric_f64_nan_and_utf8_non_empty() {
        // 1. Utf8 non-empty (`col <> ''`)
        let non_empty_col = DecodedColumn::Flat(
            DecodedFlatColumn::try_new(
                DecodedFlat::Utf8(
                    Utf8Buffer::try_from_slices([
                        "https://a.com",
                        "https://example.com/very/long/url/exceeding/16/bytes",
                    ])
                    .unwrap(),
                ),
                None,
            )
            .unwrap(),
        );
        let zm_non_empty = compute_zone_map(&non_empty_col);
        let blk_non_empty = make_entry(Encoding::Fsst, zm_non_empty, 2);
        assert!(zone_map_always_matches(
            &blk_non_empty,
            &PhysicalType::Utf8,
            &ZonePred::Ne(ZoneValue::Bytes(Vec::new())),
        ));
        assert!(zone_map_always_matches(
            &blk_non_empty,
            &PhysicalType::Utf8,
            &ZonePred::IsNotNull,
        ));

        // Dict encoding must NEVER report always_matches for Ne("") because min_inline holds code, not bytes.
        let blk_dict = make_entry(Encoding::Dict, zm_non_empty, 2);
        assert!(!zone_map_always_matches(
            &blk_dict,
            &PhysicalType::Utf8,
            &ZonePred::Ne(ZoneValue::Bytes(Vec::new())),
        ));

        // With null_count > 0: returns false.
        let mut null_bm = Bitmap::new_zeroed(2);
        let _ = null_bm.set(0, true);
        let with_null = DecodedColumn::Flat(
            DecodedFlatColumn::try_new(
                DecodedFlat::Utf8(
                    Utf8Buffer::try_from_slices(["https://a.com", "https://b.com"]).unwrap(),
                ),
                Some(null_bm),
            )
            .unwrap(),
        );
        let blk_with_null = make_entry(Encoding::Plain, compute_zone_map(&with_null), 2);
        assert!(!zone_map_always_matches(
            &blk_with_null,
            &PhysicalType::Utf8,
            &ZonePred::Ne(ZoneValue::Bytes(Vec::new())),
        ));

        // With empty string present: min_inline_len == 0 -> returns false.
        let with_empty = DecodedColumn::Flat(
            DecodedFlatColumn::try_new(
                DecodedFlat::Utf8(Utf8Buffer::try_from_slices(["", "https://a.com"]).unwrap()),
                None,
            )
            .unwrap(),
        );
        let blk_with_empty = make_entry(Encoding::Plain, compute_zone_map(&with_empty), 2);
        assert!(!zone_map_always_matches(
            &blk_with_empty,
            &PhysicalType::Utf8,
            &ZonePred::Ne(ZoneValue::Bytes(Vec::new())),
        ));

        // Short (< 16 B) constant Utf8 supports Eq; >= 16 B prefix-truncated Utf8 does NOT.
        let short_const =
            DecodedColumn::try_new_const(ScalarValue::Utf8("ok".to_string()), 4).unwrap();
        let blk_short_const = make_entry(Encoding::Const, compute_zone_map(&short_const), 4);
        assert!(zone_map_always_matches(
            &blk_short_const,
            &PhysicalType::Utf8,
            &ZonePred::Eq(ZoneValue::Bytes(b"ok".to_vec())),
        ));
        let long_const =
            DecodedColumn::try_new_const(ScalarValue::Utf8("0123456789abcdef_long".to_string()), 4)
                .unwrap();
        let blk_long_const = make_entry(Encoding::Const, compute_zone_map(&long_const), 4);
        assert!(!zone_map_always_matches(
            &blk_long_const,
            &PhysicalType::Utf8,
            &ZonePred::Eq(ZoneValue::Bytes(b"0123456789abcdef_long".to_vec())),
        ));

        // 2. Numeric I64 / Timestamp bounds
        let ts_col = DecodedColumn::Flat(
            DecodedFlatColumn::try_new(
                DecodedFlat::Timestamp {
                    values: vec![100, 150, 200],
                    unit: crate::types::TimeUnit::Nanosecond,
                    tz: Some("UTC".into()),
                },
                None,
            )
            .unwrap(),
        );
        let ts_dt = PhysicalType::timestamp_utc();
        let blk_ts = make_entry(Encoding::DeltaBitpack, compute_zone_map(&ts_col), 3);
        assert!(zone_map_always_matches(
            &blk_ts,
            &ts_dt,
            &ZonePred::Between(ZoneValue::TimestampNs(100), ZoneValue::TimestampNs(200)),
        ));
        assert!(!zone_map_always_matches(
            &blk_ts,
            &ts_dt,
            &ZonePred::Between(ZoneValue::TimestampNs(101), ZoneValue::TimestampNs(200)),
        ));
        assert!(zone_map_always_matches(
            &blk_ts,
            &ts_dt,
            &ZonePred::Gt(ZoneValue::TimestampNs(99)),
        ));
        assert!(!zone_map_always_matches(
            &blk_ts,
            &ts_dt,
            &ZonePred::Gt(ZoneValue::TimestampNs(100)),
        ));
        assert!(zone_map_always_matches(
            &blk_ts,
            &ts_dt,
            &ZonePred::Ge(ZoneValue::TimestampNs(100)),
        ));
        assert!(zone_map_always_matches(
            &blk_ts,
            &ts_dt,
            &ZonePred::Lt(ZoneValue::TimestampNs(201)),
        ));
        assert!(zone_map_always_matches(
            &blk_ts,
            &ts_dt,
            &ZonePred::Le(ZoneValue::TimestampNs(200)),
        ));
        assert!(zone_map_always_matches(
            &blk_ts,
            &ts_dt,
            &ZonePred::Ne(ZoneValue::TimestampNs(99)),
        ));
        assert!(!zone_map_always_matches(
            &blk_ts,
            &ts_dt,
            &ZonePred::Ne(ZoneValue::TimestampNs(150)),
        ));

        // 3. F64 without NaN vs with NaN
        let f64_clean = DecodedColumn::Flat(
            DecodedFlatColumn::try_new(DecodedFlat::Float64(vec![1.5, 2.5, 3.5]), None).unwrap(),
        );
        let blk_f64_clean = make_entry(Encoding::Alp, compute_zone_map(&f64_clean), 3);
        assert!(zone_map_always_matches(
            &blk_f64_clean,
            &PhysicalType::Float64,
            &ZonePred::Between(ZoneValue::F64(1.0), ZoneValue::F64(4.0)),
        ));
        assert!(zone_map_always_matches(
            &blk_f64_clean,
            &PhysicalType::Float64,
            &ZonePred::Ne(ZoneValue::F64(5.0)),
        ));
        assert!(!zone_map_always_matches(
            &blk_f64_clean,
            &PhysicalType::Float64,
            &ZonePred::Ne(ZoneValue::F64(f64::NAN)),
        ));

        let f64_nan = DecodedColumn::Flat(
            DecodedFlatColumn::try_new(DecodedFlat::Float64(vec![1.5, f64::NAN, 3.5]), None)
                .unwrap(),
        );
        let blk_f64_nan = make_entry(Encoding::Plain, compute_zone_map(&f64_nan), 3);
        assert!(!zone_map_always_matches(
            &blk_f64_nan,
            &PhysicalType::Float64,
            &ZonePred::Between(ZoneValue::F64(0.0), ZoneValue::F64(10.0)),
        ));
        assert!(!zone_map_always_matches(
            &blk_f64_nan,
            &PhysicalType::Float64,
            &ZonePred::Ne(ZoneValue::F64(5.0)),
        ));
        assert!(!zone_map_always_matches(
            &blk_f64_nan,
            &PhysicalType::Float64,
            &ZonePred::IsNotNull,
        ));
    }

    #[test]
    fn zone_map_may_match_handles_oversized_inline_len_without_panicking() {
        let mut entry = make_entry(Encoding::Plain, ZoneMapSummary::empty(), 4);
        entry.block_flags = BLOCK_FLAG_MIN_MAX_VALID;
        entry.min_inline_len = 25;
        entry.max_inline_len = 25;
        for dt in [
            PhysicalType::Utf8,
            PhysicalType::Binary,
            PhysicalType::fixed_bytes8(),
            PhysicalType::fixed_bytes16(),
        ] {
            assert!(zone_map_may_match(
                &entry,
                &dt,
                0,
                &ZonePred::Eq(ZoneValue::Bytes(b"abc".to_vec())),
                None,
            ));
            assert!(!zone_map_always_matches(
                &entry,
                &dt,
                &ZonePred::Eq(ZoneValue::Bytes(b"abc".to_vec())),
            ));
        }
    }

    #[test]
    fn pass17d_zone_map_from_flat_masked_dense_sparse_mixed_and_active_parity() {
        // Simple scalar reference matching pre-Pass-17 behavior line-for-line.
        let ref_zone_map = |flat: &DecodedFlatColumn,
                            null_count: u16,
                            base_flags: u8,
                            active: Option<&Bitmap>|
         -> ZoneMapSummary {
            let mut s = ZoneMapSummary::empty();
            s.null_count = null_count;
            s.block_flags = base_flags;
            let nulls = flat.nulls();
            let n = flat.len();
            let is_inc =
                |i: usize| active.is_none_or(|a| a.get(i)) && nulls.is_none_or(|nbm| nbm.get(i));
            match flat.data() {
                DecodedFlat::Null(_) => s.block_flags |= BLOCK_FLAG_ALL_NULL,
                DecodedFlat::Bool(bm) => {
                    let (mut mn, mut mx, mut any) = (true, false, false);
                    for i in 0..n {
                        if is_inc(i) {
                            let b = bm.get(i);
                            any = true;
                            mn &= b;
                            mx |= b;
                        }
                    }
                    if any {
                        s.block_flags |= BLOCK_FLAG_MIN_MAX_VALID;
                        s.min_inline_len = 1;
                        s.max_inline_len = 1;
                        s.min_inline[0] = u8::from(mn);
                        s.max_inline[0] = u8::from(mx);
                    }
                }
                DecodedFlat::Int64(vals) | DecodedFlat::Timestamp { values: vals, .. } => {
                    let (mut mn, mut mx, mut any) = (i64::MAX, i64::MIN, false);
                    for (i, &v) in vals.iter().enumerate() {
                        if is_inc(i) {
                            any = true;
                            mn = mn.min(v);
                            mx = mx.max(v);
                        }
                    }
                    if any {
                        s.block_flags |= BLOCK_FLAG_MIN_MAX_VALID;
                        s.min_inline_len = 8;
                        s.max_inline_len = 8;
                        s.min_inline[0..8].copy_from_slice(&mn.to_le_bytes());
                        s.max_inline[0..8].copy_from_slice(&mx.to_le_bytes());
                    }
                }
                DecodedFlat::Float64(vals) => {
                    let (mut has_nan, mut mn, mut mx, mut any) =
                        (false, f64::INFINITY, f64::NEG_INFINITY, false);
                    for (i, &v) in vals.iter().enumerate() {
                        if !is_inc(i) {
                            continue;
                        }
                        if v.is_nan() {
                            has_nan = true;
                        } else {
                            let c = canonicalize_f64(v);
                            if !any {
                                mn = c;
                                mx = c;
                                any = true;
                            } else {
                                if c < mn {
                                    mn = c;
                                }
                                if c > mx {
                                    mx = c;
                                }
                            }
                        }
                    }
                    if has_nan {
                        s.block_flags |= BLOCK_FLAG_HAS_NAN;
                    }
                    if any {
                        s.block_flags |= BLOCK_FLAG_MIN_MAX_VALID;
                        s.min_inline_len = 8;
                        s.max_inline_len = 8;
                        s.min_inline[0..8].copy_from_slice(&mn.to_bits().to_le_bytes());
                        s.max_inline[0..8].copy_from_slice(&mx.to_bits().to_le_bytes());
                    }
                }
                DecodedFlat::Decimal128 { values, .. } => {
                    let (mut mn, mut mx, mut any) = (i128::MAX, i128::MIN, false);
                    for (i, &v) in values.iter().enumerate() {
                        if is_inc(i) {
                            any = true;
                            mn = mn.min(v);
                            mx = mx.max(v);
                        }
                    }
                    if any {
                        s.block_flags |= BLOCK_FLAG_MIN_MAX_VALID;
                        s.min_inline_len = 16;
                        s.max_inline_len = 16;
                        s.min_inline.copy_from_slice(&mn.to_le_bytes());
                        s.max_inline.copy_from_slice(&mx.to_le_bytes());
                    }
                }
                DecodedFlat::Date32(vals) => {
                    let (mut mn, mut mx, mut any) = (i32::MAX, i32::MIN, false);
                    for (i, &v) in vals.iter().enumerate() {
                        if is_inc(i) {
                            any = true;
                            mn = mn.min(v);
                            mx = mx.max(v);
                        }
                    }
                    if any {
                        s.block_flags |= BLOCK_FLAG_MIN_MAX_VALID;
                        s.min_inline_len = 4;
                        s.max_inline_len = 4;
                        s.min_inline[0..4].copy_from_slice(&mn.to_le_bytes());
                        s.max_inline[0..4].copy_from_slice(&mx.to_le_bytes());
                    }
                }
                DecodedFlat::FixedSizeBinary(fb) if fb.width() == 8 => {
                    let vals = fb.bytes().as_chunks::<8>().0;
                    let (mut mn, mut mx, mut any) = ([0xFFu8; 8], [0x00u8; 8], false);
                    for (i, v) in vals.iter().enumerate() {
                        if is_inc(i) {
                            if !any {
                                mn = *v;
                                mx = *v;
                                any = true;
                            } else {
                                if *v < mn {
                                    mn = *v;
                                }
                                if *v > mx {
                                    mx = *v;
                                }
                            }
                        }
                    }
                    if any {
                        s.block_flags |= BLOCK_FLAG_MIN_MAX_VALID;
                        s.min_inline_len = 8;
                        s.max_inline_len = 8;
                        s.min_inline[0..8].copy_from_slice(&mn);
                        s.max_inline[0..8].copy_from_slice(&mx);
                    }
                }
                DecodedFlat::FixedSizeBinary(fb) if fb.width() == 16 => {
                    let vals = fb.bytes().as_chunks::<16>().0;
                    let (mut mn, mut mx, mut any) = ([0xFFu8; 16], [0x00u8; 16], false);
                    for (i, v) in vals.iter().enumerate() {
                        if is_inc(i) {
                            if !any {
                                mn = *v;
                                mx = *v;
                                any = true;
                            } else {
                                if *v < mn {
                                    mn = *v;
                                }
                                if *v > mx {
                                    mx = *v;
                                }
                            }
                        }
                    }
                    if any {
                        s.block_flags |= BLOCK_FLAG_MIN_MAX_VALID;
                        s.min_inline_len = 16;
                        s.max_inline_len = 16;
                        s.min_inline.copy_from_slice(&mn);
                        s.max_inline.copy_from_slice(&mx);
                    }
                }
                DecodedFlat::Utf8(_) | DecodedFlat::Utf8Raw(_) => {
                    if let Some((offs, bytes)) = flat.data().as_utf8_raw_parts() {
                        let (mut mn, mut mx): (Option<&[u8]>, Option<&[u8]>) = (None, None);
                        for i in 0..n {
                            if is_inc(i)
                                && let Some(b) = crate::codec::utf8_bytes_at(offs, bytes, i)
                            {
                                mn = Some(match mn {
                                    Some(m) if m <= b => m,
                                    _ => b,
                                });
                                mx = Some(match mx {
                                    Some(m) if m >= b => m,
                                    _ => b,
                                });
                            }
                        }
                        if let (Some(a), Some(b)) = (mn, mx) {
                            set_varbytes_bounds(a, b, &mut s);
                        }
                    }
                }
                DecodedFlat::Binary(bd) => {
                    let (mut mn, mut mx): (Option<&[u8]>, Option<&[u8]>) = (None, None);
                    for i in 0..n {
                        if is_inc(i)
                            && let Some(b) = bd.get(i)
                        {
                            mn = Some(match mn {
                                Some(m) if m <= b => m,
                                _ => b,
                            });
                            mx = Some(match mx {
                                Some(m) if m >= b => m,
                                _ => b,
                            });
                        }
                    }
                    if let (Some(a), Some(b)) = (mn, mx) {
                        set_varbytes_bounds(a, b, &mut s);
                    }
                }
                _ => {}
            }
            s
        };

        let n = 135usize; // > 2 u64 bitmap words (non-multiple of 64)
        // Build 4 mask regimes:
        // 0: dense (nulls=None, active=None)
        // 1: sparse >= 50% null (95% NULL -> iter_ones path)
        // 2: mixed < 50% null (20% NULL -> dense nbm.get path)
        // 3: active=Some + nulls=None
        // 4: active=Some + nulls=Some
        let mut sparse_nulls = Bitmap::new_zeroed(n);
        for idx in [0usize, 13, 64, 65, 134] {
            let _ = sparse_nulls.set(idx, true);
        }
        let mut mixed_nulls = Bitmap::new_ones(n);
        for idx in (0..n).step_by(5) {
            let _ = mixed_nulls.set(idx, false);
        }
        let mut active_bm = Bitmap::new_zeroed(n);
        for idx in [1usize, 13, 42, 64, 100, 134] {
            let _ = active_bm.set(idx, true);
        }

        let check_all_modes = |name: &str, data: DecodedFlat| {
            let configs: [(&str, Option<Bitmap>, Option<&Bitmap>); 5] = [
                ("dense", None, None),
                ("sparse_nulls", Some(sparse_nulls.clone()), None),
                ("mixed_nulls", Some(mixed_nulls.clone()), None),
                ("active_only", None, Some(&active_bm)),
                (
                    "active_and_nulls",
                    Some(mixed_nulls.clone()),
                    Some(&active_bm),
                ),
            ];
            for (mode, nulls, active) in configs {
                let nc = nulls.as_ref().map_or(0u16, |bm| bm.count_zeros() as u16);
                let flags = if nc > 0 { BLOCK_FLAG_HAS_NULLS } else { 0 };
                let flat = DecodedFlatColumn::try_new(data.clone(), nulls).unwrap();
                let got = zone_map_from_flat_masked(&flat, nc, flags, active);
                let exp = ref_zone_map(&flat, nc, flags, active);
                assert_eq!(got, exp, "zonemap mismatch for {name} in mode {mode}");
            }
        };

        // Bool: all-true, all-false, mixed
        check_all_modes("bool_all_true", DecodedFlat::Bool(Bitmap::new_ones(n)));
        check_all_modes("bool_all_false", DecodedFlat::Bool(Bitmap::new_zeroed(n)));
        check_all_modes(
            "bool_mixed",
            DecodedFlat::Bool(Bitmap::from_bools(
                &(0..n).map(|i| i % 7 == 0).collect::<Vec<_>>(),
            )),
        );

        // I64 & TimestampNs
        let i64_vals: Vec<i64> = (0..n)
            .map(|i| ((i as i64) * 37 - 2000) * if i % 3 == 0 { -1 } else { 1 })
            .collect();
        check_all_modes("i64", DecodedFlat::Int64(i64_vals.clone()));
        check_all_modes(
            "timestamp",
            DecodedFlat::Timestamp {
                values: i64_vals,
                unit: crate::types::TimeUnit::Nanosecond,
                tz: Some("UTC".into()),
            },
        );

        // F64: normal + -0.0/+0.0, with NaN, all-NaN, and -inf/+inf
        let mut f64_mix: Vec<f64> = (0..n).map(|i| (i as f64) * 0.5 - 20.0).collect();
        f64_mix[0] = -0.0;
        f64_mix[13] = 0.0;
        f64_mix[64] = f64::NAN;
        f64_mix[134] = f64::INFINITY;
        check_all_modes("f64_mixed_nan_negzero", DecodedFlat::Float64(f64_mix));
        check_all_modes("f64_only_negzero", DecodedFlat::Float64(vec![-0.0; n]));
        check_all_modes("f64_all_nan", DecodedFlat::Float64(vec![f64::NAN; n]));

        // Decimal128 & Date
        let dec_vals: Vec<i128> = (0..n)
            .map(|i| (i as i128 - 50) * 1_000_000_000_000_000_000i128)
            .collect();
        check_all_modes(
            "decimal128",
            DecodedFlat::Decimal128 {
                values: dec_vals,
                precision: 38,
                scale: 6,
            },
        );
        let date_vals: Vec<i32> = (0..n).map(|i| (i as i32) * 11 - 500).collect();
        check_all_modes("date", DecodedFlat::Date32(date_vals));

        // FixedSizeBinary(8) & FixedSizeBinary(16)
        let fb8_bytes: Vec<u8> = (0..n)
            .flat_map(|i| [((i * 19) & 0xFF) as u8, (i & 0xFF) as u8, 1, 2, 3, 4, 5, 6])
            .collect();
        check_all_modes(
            "fixed_bytes8",
            DecodedFlat::FixedSizeBinary(FixedBinaryBuffer::try_new(8, fb8_bytes).unwrap()),
        );
        let fb16_bytes: Vec<u8> = (0..n).flat_map(|i| [((i * 23) & 0xFF) as u8; 16]).collect();
        check_all_modes(
            "fixed_bytes16",
            DecodedFlat::FixedSizeBinary(FixedBinaryBuffer::try_new(16, fb16_bytes).unwrap()),
        );

        // Utf8 (short <= 16B and long > 16B)
        let utf8_strs: Vec<String> = (0..n)
            .map(|i| {
                if i % 13 == 0 {
                    format!("https://long.example.com/path/segment_{i:04}/trailing")
                } else {
                    format!("k_{i:03}")
                }
            })
            .collect();
        check_all_modes(
            "utf8",
            DecodedFlat::Utf8(
                Utf8Buffer::try_from_slices(utf8_strs.iter().map(String::as_str)).unwrap(),
            ),
        );

        // Binary (including > 16B all-0xFF prefix overflow case)
        let bin_rows: Vec<Vec<u8>> = (0..n)
            .map(|i| {
                if i == 134 {
                    vec![0xFFu8; 20]
                } else {
                    vec![
                        (i & 0xFF) as u8,
                        0x10,
                        0x20,
                        (i.wrapping_mul(7) & 0xFF) as u8,
                    ]
                }
            })
            .collect();
        check_all_modes(
            "binary",
            DecodedFlat::Binary(
                BinaryBuffer::try_from_slices(bin_rows.iter().map(Vec::as_slice)).unwrap(),
            ),
        );
    }

    #[test]
    fn unsigned_u64_and_float16_float32_and_fixed_binary_gt16_zone_maps() {
        // 1. UInt64 above i64::MAX (including u64::MAX)
        let u64_col = DecodedColumn::Flat(
            DecodedFlatColumn::try_new(
                DecodedFlat::UInt64(vec![i64::MAX as u64 + 1, u64::MAX - 10, u64::MAX]),
                None,
            )
            .unwrap(),
        );
        let blk_u64 = make_entry(Encoding::ForBitpack, compute_zone_map(&u64_col), 3);
        assert!(!zone_map_may_match(
            &blk_u64,
            &PhysicalType::UInt64,
            0,
            &ZonePred::Lt(ZoneValue::U64(i64::MAX as u64 + 1)),
            None,
        ));
        assert!(zone_map_may_match(
            &blk_u64,
            &PhysicalType::UInt64,
            0,
            &ZonePred::Eq(ZoneValue::U64(u64::MAX)),
            None,
        ));
        assert!(zone_map_always_matches(
            &blk_u64,
            &PhysicalType::UInt64,
            &ZonePred::Gt(ZoneValue::U64(i64::MAX as u64)),
        ));

        // 2. Float16 & Float32 NaN 3VL
        let f16_nan = DecodedColumn::Flat(
            DecodedFlatColumn::try_new(
                DecodedFlat::Float16(vec![0x8000, 0x7E00, 0x3C00]), // -0.0, NaN, 1.0
                None,
            )
            .unwrap(),
        );
        let blk_f16_nan = make_entry(Encoding::Plain, compute_zone_map(&f16_nan), 3);
        assert_ne!(blk_f16_nan.block_flags & BLOCK_FLAG_HAS_NAN, 0);
        assert!(zone_map_may_match(
            &blk_f16_nan,
            &PhysicalType::Float16,
            0,
            &ZonePred::Gt(ZoneValue::F64(10.0)),
            None,
        ));
        assert!(zone_map_may_match(
            &blk_f16_nan,
            &PhysicalType::Float16,
            0,
            &ZonePred::IsNotNull,
            None,
        ));
        assert!(!zone_map_always_matches(
            &blk_f16_nan,
            &PhysicalType::Float16,
            &ZonePred::IsNotNull,
        ));

        let f32_nan = DecodedColumn::Flat(
            DecodedFlatColumn::try_new(DecodedFlat::Float32(vec![-0.0_f32, f32::NAN, 2.5]), None)
                .unwrap(),
        );
        let blk_f32_nan = make_entry(Encoding::Plain, compute_zone_map(&f32_nan), 3);
        assert_ne!(blk_f32_nan.block_flags & BLOCK_FLAG_HAS_NAN, 0);
        assert!(zone_map_may_match(
            &blk_f32_nan,
            &PhysicalType::Float32,
            0,
            &ZonePred::Ne(ZoneValue::F64(99.0)),
            None,
        ));
        assert!(!zone_map_always_matches(
            &blk_f32_nan,
            &PhysicalType::Float32,
            &ZonePred::Between(ZoneValue::F64(-1.0), ZoneValue::F64(5.0)),
        ));

        // 3. FixedSizeBinary(32): prefix-only zone map never claims always_matches for Eq.
        let mut val32 = [0x11u8; 32];
        val32[31] = 0x22;
        let fsb32 =
            DecodedColumn::try_new_const(ScalarValue::FixedSizeBinary(val32.to_vec()), 4).unwrap();
        let blk_fsb32 = make_entry(Encoding::Const, compute_zone_map(&fsb32), 4);
        assert!(zone_map_may_match(
            &blk_fsb32,
            &PhysicalType::FixedSizeBinary(32),
            0,
            &ZonePred::Eq(ZoneValue::Bytes(val32.to_vec())),
            None,
        ));
        assert!(!zone_map_always_matches(
            &blk_fsb32,
            &PhysicalType::FixedSizeBinary(32),
            &ZonePred::Eq(ZoneValue::Bytes(val32.to_vec())),
        ));
        assert!(zone_map_always_matches(
            &blk_fsb32,
            &PhysicalType::FixedSizeBinary(32),
            &ZonePred::IsNotNull,
        ));
    }
}
