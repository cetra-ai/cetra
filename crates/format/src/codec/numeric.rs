//! Narrow scalar column encoders and decoders (`ConstNull`, `Const`, `Rle`,
//! `ForBitpack`, `DeltaBitpack`, `Alp`, `BitpackBool`, `Plain`).

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};

use bytes::Bytes;

use crate::bitmap::Bitmap;
#[cfg(feature = "write")]
use crate::codec::EncodedMiniBlock;
#[cfg(feature = "write")]
use crate::codec::WriteProfile;
#[cfg(feature = "write")]
use crate::codec::alp::encode_alp_body;
use crate::codec::alp::{decode_alp_body, decode_alp_selected, decode_alp_take, validate_alp_body};
#[cfg(feature = "write")]
use crate::codec::fsst::FSST_SUBCHUNK_MIN_ROWS;
#[cfg(feature = "write")]
use crate::codec::fsst::encode_fsst_body;
#[cfg(feature = "write")]
use crate::codec::fsst::encode_fsst_body_adaptive;
#[cfg(feature = "write")]
use crate::codec::fsst::encode_fsst_subchunked_only;
use crate::codec::fsst::{
    FsstBlockView, FsstSubchunkedView, decode_fsst_binary, decode_fsst_binary_selected_with_flag,
    decode_fsst_binary_subchunked, decode_fsst_binary_take, decode_fsst_utf8,
    decode_fsst_utf8_selected_with_flag, decode_fsst_utf8_subchunked, decode_fsst_utf8_take,
};
#[cfg(feature = "write")]
use crate::codec::preferred_block_codec;
#[cfg(feature = "write")]
use crate::codec::zonemap::ZoneMapSummary;
#[cfg(feature = "write")]
use crate::codec::zonemap::compute_zone_map;
#[cfg(feature = "write")]
use crate::column::logical_rle_parts_bytes;
use crate::column::{
    BinaryBuffer, DecodedColumn, DecodedFlat, DecodedFlatColumn, DecodedRleColumn,
    FixedBinaryBuffer, MapUtf8Buffer, RawUtf8Buffer,
};
#[cfg(feature = "write")]
use crate::format::MAX_DECOMPRESS_RATIO;
#[cfg(feature = "write")]
use crate::format::MAX_DECOMPRESS_SLACK;
use crate::format::{
    BLOCK_FLAG_ALL_NULL, BLOCK_FLAG_CONST_EMPTY_COLLECTION, BLOCK_FLAG_FSST_SUBCHUNKED,
    BLOCK_FLAG_HAS_NULLS, BLOCK_FLAG_PLAIN_SUBCHUNKED, BlockEntry, Codec, Encoding,
    check_decompress_bounds, decompress_checked_into,
};
use crate::parallel::{in_parallel_scope, parallel_map_in_order_static_with_ctx};
#[cfg(feature = "write")]
use crate::simd::bitpack::delta_encode_i64;
#[cfg(feature = "write")]
use crate::simd::bitpack::min_bits_u32;
#[cfg(feature = "write")]
use crate::simd::bitpack::min_bits_u64;
#[cfg(feature = "write")]
use crate::simd::bitpack::pack_u32;
#[cfg(feature = "write")]
use crate::simd::bitpack::pack_u64;
#[cfg(feature = "write")]
use crate::simd::bitpack::zigzag_encode_i64;
use crate::simd::bitpack::{
    delta_bases_len, delta_decode_i64, delta_decode_i64_indices, packed_bytes_len, unpack_u32,
    unpack_u32_at, unpack_u64, unpack_u64_at, zigzag_decode_i64,
};
use crate::types::{Interval, MAX_FIXED_BINARY_WIDTH, PhysicalType, ScalarMap, ScalarValue};
use crate::{FormatError, MAX_BLOCK_RAW_BYTES};

#[inline]
pub(crate) fn block_take_row_bytes(dt: &PhysicalType) -> usize {
    match dt {
        PhysicalType::Decimal256 { .. } => 32,
        PhysicalType::FixedSizeBinary(w) => (*w as usize).max(1),
        _ => 16,
    }
}

#[inline]
pub(crate) fn check_block_row_bytes(
    count: usize,
    dt: &PhysicalType,
    reason: &'static str,
) -> Result<(), FormatError> {
    let row_bytes = block_take_row_bytes(dt);
    if count
        .checked_mul(row_bytes)
        .is_none_or(|b| b > MAX_BLOCK_RAW_BYTES)
    {
        return Err(FormatError::BoundsExceeded { reason });
    }
    Ok(())
}

/// Target row count per adaptive `LZ4`/`Zstd-1`/`None` sub-chunk inside `Encoding::Plain`
/// (`Utf8` / `Binary`) when `BLOCK_FLAG_PLAIN_SUBCHUNKED` is set.
#[cfg(feature = "write")]
pub(crate) const PLAIN_SUBCHUNK_ROWS: u16 = 64;
/// Byte length of one plain sub-chunk directory entry (`codec: u8` + `raw_len: u32` + `stored_len: u32`).
const PLAIN_SUBCHUNK_ENTRY_LEN: usize = 9;

/// Appends `nulls` bitmap bytes (`len.div_ceil(8)`) when `nulls` is `Some`.
#[cfg(feature = "write")]
pub(crate) fn write_optional_nulls(nulls: Option<&Bitmap>, out: &mut Vec<u8>) {
    if let Some(bm) = nulls {
        out.extend_from_slice(&bm.to_bytes());
    }
}

/// Splits the optional leading row null bitmap bytes without allocating a [`Bitmap`].
pub(crate) fn split_optional_null_bytes(
    src: &[u8],
    row_count: usize,
    block_flags: u8,
) -> Result<(Option<&[u8]>, &[u8]), FormatError> {
    if block_flags & BLOCK_FLAG_HAS_NULLS == 0 {
        return Ok((None, src));
    }
    let byte_len = row_count.div_ceil(8);
    if src.len() < byte_len {
        return Err(FormatError::Corrupt {
            reason: "truncated mini-block null bitmap",
        });
    }
    Ok((Some(&src[..byte_len]), &src[byte_len..]))
}

#[inline]
fn null_bytes_is_valid(null_bytes: Option<&[u8]>, row: usize) -> bool {
    null_bytes.is_none_or(|nb| ((nb[row / 8] >> (row % 8)) & 1) != 0)
}

/// Reads the optional leading row null bitmap if `BLOCK_FLAG_HAS_NULLS` is set.
pub(crate) fn read_optional_nulls(
    src: &[u8],
    row_count: usize,
    block_flags: u8,
) -> Result<(Option<Bitmap>, &[u8]), FormatError> {
    let (null_bytes, rest) = split_optional_null_bytes(src, row_count, block_flags)?;
    let Some(bytes) = null_bytes else {
        return Ok((None, rest));
    };
    let bm = Bitmap::from_bytes(bytes, row_count)?;
    Ok((Some(bm), rest))
}

/// Attempts to encode `col` as `ConstNull` or `Const` (0 data bytes).
#[cfg(feature = "write")]
pub(crate) fn try_encode_const_or_null(
    col: &DecodedColumn,
    dt: &PhysicalType,
    zm: &ZoneMapSummary,
) -> Option<EncodedMiniBlock> {
    let row_count = col.len();
    if row_count == 0 {
        return None;
    }

    if zm.block_flags & BLOCK_FLAG_ALL_NULL != 0 || matches!(dt, PhysicalType::Null) {
        return Some(EncodedMiniBlock {
            encoding: Encoding::ConstNull,
            block_flags: zm.block_flags | BLOCK_FLAG_ALL_NULL | BLOCK_FLAG_HAS_NULLS,
            null_count: zm.null_count,
            min_inline_len: 0,
            max_inline_len: 0,
            min_inline: [0u8; 16],
            max_inline: [0u8; 16],
            raw_body: Vec::new(),
            preferred_codec: Codec::None,
        });
    }

    if zm.null_count != 0 || (zm.block_flags & BLOCK_FLAG_HAS_NULLS) != 0 {
        return None;
    }

    // Check if the entire column is a constant scalar (<= 16 B) or empty collection.
    let const_scalar: Option<ScalarValue> = match col {
        DecodedColumn::Const { value, .. } => Some(value.clone()),
        DecodedColumn::Rle(r) if r.run_ends().len() == 1 => r.values().get_scalar(0).ok(),
        DecodedColumn::Rle(_) => None,
        DecodedColumn::Flat(f) => flat_all_equal_scalar(f),
        DecodedColumn::Dict(d) => {
            let first = d.codes()[0];
            if d.codes().iter().all(|&c| c == first) {
                d.values().get_scalar(first as usize).ok()
            } else {
                None
            }
        }
    };

    let scalar = const_scalar?;
    let mut min_inline = [0u8; 16];
    let min_inline_len: u8;
    let mut max_inline = zm.max_inline;
    let mut max_inline_len = zm.max_inline_len;
    let mut block_flags = zm.block_flags;

    match &scalar {
        ScalarValue::Bool(b) => {
            min_inline[0] = u8::from(*b);
            min_inline_len = 1;
        }
        ScalarValue::Int8(v) => {
            min_inline[0] = *v as u8;
            min_inline_len = 1;
        }
        ScalarValue::UInt8(v) => {
            min_inline[0] = *v;
            min_inline_len = 1;
        }
        ScalarValue::Int16(v) => {
            min_inline[0..2].copy_from_slice(&v.to_le_bytes());
            min_inline_len = 2;
        }
        ScalarValue::UInt16(v) => {
            min_inline[0..2].copy_from_slice(&v.to_le_bytes());
            min_inline_len = 2;
        }
        ScalarValue::Int32(v) | ScalarValue::Date32(v) | ScalarValue::Time32 { value: v, .. } => {
            min_inline[0..4].copy_from_slice(&v.to_le_bytes());
            min_inline_len = 4;
        }
        ScalarValue::UInt32(v) => {
            min_inline[0..4].copy_from_slice(&v.to_le_bytes());
            min_inline_len = 4;
        }
        ScalarValue::Int64(v)
        | ScalarValue::Date64(v)
        | ScalarValue::Time64 { value: v, .. }
        | ScalarValue::Timestamp { value: v, .. }
        | ScalarValue::Duration { value: v, .. } => {
            min_inline[0..8].copy_from_slice(&v.to_le_bytes());
            min_inline_len = 8;
        }
        ScalarValue::UInt64(v) => {
            min_inline[0..8].copy_from_slice(&v.to_le_bytes());
            min_inline_len = 8;
        }
        ScalarValue::Float16(v) => {
            min_inline[0..2].copy_from_slice(&v.to_le_bytes());
            min_inline_len = 2;
        }
        ScalarValue::Float32(v) => {
            min_inline[0..4].copy_from_slice(&v.to_bits().to_le_bytes());
            min_inline_len = 4;
        }
        ScalarValue::Float64(v) => {
            min_inline[0..8].copy_from_slice(&v.to_bits().to_le_bytes());
            min_inline_len = 8;
        }
        ScalarValue::Decimal128 { value: v, .. } => {
            min_inline.copy_from_slice(&v.to_le_bytes());
            min_inline_len = 16;
        }
        ScalarValue::FixedSizeBinary(b) if b.len() <= 16 => {
            min_inline[..b.len()].copy_from_slice(b);
            min_inline_len = b.len() as u8;
        }
        ScalarValue::Interval(iv) => {
            min_inline[0..4].copy_from_slice(&iv.months.to_le_bytes());
            min_inline[4..8].copy_from_slice(&iv.days.to_le_bytes());
            min_inline[8..16].copy_from_slice(&iv.nanos.to_le_bytes());
            min_inline_len = 16;
            max_inline = [0u8; 16];
            max_inline_len = 0;
        }
        ScalarValue::Utf8(s) if s.len() <= 16 => {
            min_inline[..s.len()].copy_from_slice(s.as_bytes());
            min_inline_len = s.len() as u8;
        }
        ScalarValue::Binary(b) if b.len() <= 16 => {
            min_inline[..b.len()].copy_from_slice(b);
            min_inline_len = b.len() as u8;
        }
        ScalarValue::List { values, .. } if values.is_empty() => {
            block_flags |= BLOCK_FLAG_CONST_EMPTY_COLLECTION;
            min_inline_len = 0;
            max_inline_len = 0;
            max_inline = [0u8; 16];
        }
        ScalarValue::Map(m) if m.entries.is_empty() => {
            block_flags |= BLOCK_FLAG_CONST_EMPTY_COLLECTION;
            min_inline_len = 0;
            max_inline_len = 0;
            max_inline = [0u8; 16];
        }
        _ => return None,
    }

    Some(EncodedMiniBlock {
        encoding: Encoding::Const,
        block_flags,
        null_count: 0,
        min_inline_len,
        max_inline_len,
        min_inline,
        max_inline,
        raw_body: Vec::new(),
        preferred_codec: Codec::None,
    })
}

#[cfg(feature = "write")]
fn flat_all_equal_scalar(flat: &DecodedFlatColumn) -> Option<ScalarValue> {
    let n = flat.len();
    if n == 0 || flat.has_nulls() {
        return None;
    }
    match flat.data() {
        DecodedFlat::Bool(bm) => {
            let first = bm.get(0);
            if (1..n).all(|i| bm.get(i) == first) {
                Some(ScalarValue::Bool(first))
            } else {
                None
            }
        }
        DecodedFlat::Int8(v) => {
            let first = v[0];
            v[1..]
                .iter()
                .all(|&x| x == first)
                .then_some(ScalarValue::Int8(first))
        }
        DecodedFlat::Int16(v) => {
            let first = v[0];
            v[1..]
                .iter()
                .all(|&x| x == first)
                .then_some(ScalarValue::Int16(first))
        }
        DecodedFlat::Int32(v) => {
            let first = v[0];
            v[1..]
                .iter()
                .all(|&x| x == first)
                .then_some(ScalarValue::Int32(first))
        }
        DecodedFlat::Int64(v) => {
            let first = v[0];
            v[1..]
                .iter()
                .all(|&x| x == first)
                .then_some(ScalarValue::Int64(first))
        }
        DecodedFlat::UInt8(v) => {
            let first = v[0];
            v[1..]
                .iter()
                .all(|&x| x == first)
                .then_some(ScalarValue::UInt8(first))
        }
        DecodedFlat::UInt16(v) => {
            let first = v[0];
            v[1..]
                .iter()
                .all(|&x| x == first)
                .then_some(ScalarValue::UInt16(first))
        }
        DecodedFlat::UInt32(v) => {
            let first = v[0];
            v[1..]
                .iter()
                .all(|&x| x == first)
                .then_some(ScalarValue::UInt32(first))
        }
        DecodedFlat::UInt64(v) => {
            let first = v[0];
            v[1..]
                .iter()
                .all(|&x| x == first)
                .then_some(ScalarValue::UInt64(first))
        }
        DecodedFlat::Float16(v) => {
            let first = v[0];
            v[1..]
                .iter()
                .all(|&x| x == first)
                .then_some(ScalarValue::Float16(first))
        }
        DecodedFlat::Float32(v) => {
            let first_bits = v[0].to_bits();
            v[1..]
                .iter()
                .all(|x| x.to_bits() == first_bits)
                .then_some(ScalarValue::Float32(v[0]))
        }
        DecodedFlat::Float64(v) => {
            let first_bits = v[0].to_bits();
            v[1..]
                .iter()
                .all(|x| x.to_bits() == first_bits)
                .then_some(ScalarValue::Float64(v[0]))
        }
        DecodedFlat::Decimal128 {
            values,
            precision,
            scale,
        } => {
            let first = values[0];
            values[1..]
                .iter()
                .all(|&x| x == first)
                .then_some(ScalarValue::Decimal128 {
                    value: first,
                    precision: *precision,
                    scale: *scale,
                })
        }
        DecodedFlat::Decimal256 { .. } => None,
        DecodedFlat::Date32(v) => {
            let first = v[0];
            v[1..]
                .iter()
                .all(|&x| x == first)
                .then_some(ScalarValue::Date32(first))
        }
        DecodedFlat::Date64(v) => {
            let first = v[0];
            v[1..]
                .iter()
                .all(|&x| x == first)
                .then_some(ScalarValue::Date64(first))
        }
        DecodedFlat::Time32 { values, unit } => {
            let first = values[0];
            values[1..]
                .iter()
                .all(|&x| x == first)
                .then_some(ScalarValue::Time32 {
                    value: first,
                    unit: *unit,
                })
        }
        DecodedFlat::Time64 { values, unit } => {
            let first = values[0];
            values[1..]
                .iter()
                .all(|&x| x == first)
                .then_some(ScalarValue::Time64 {
                    value: first,
                    unit: *unit,
                })
        }
        DecodedFlat::Timestamp { values, unit, tz } => {
            let first = values[0];
            values[1..]
                .iter()
                .all(|&x| x == first)
                .then_some(ScalarValue::Timestamp {
                    value: first,
                    unit: *unit,
                    tz: tz.clone(),
                })
        }
        DecodedFlat::Duration { values, unit } => {
            let first = values[0];
            values[1..]
                .iter()
                .all(|&x| x == first)
                .then_some(ScalarValue::Duration {
                    value: first,
                    unit: *unit,
                })
        }
        DecodedFlat::Interval(v) => {
            let first = v[0];
            v[1..]
                .iter()
                .all(|&x| x == first)
                .then_some(ScalarValue::Interval(first))
        }
        DecodedFlat::FixedSizeBinary(v) => {
            if v.width() > 16 {
                return None;
            }
            let first = v.get(0)?;
            (1..n)
                .all(|i| v.get(i) == Some(first))
                .then(|| ScalarValue::FixedSizeBinary(first.to_vec()))
        }
        DecodedFlat::Utf8(_) | DecodedFlat::Utf8Raw(_) => {
            let (offs, bytes) = flat.data().as_utf8_raw_parts()?;
            let first = crate::codec::utf8_bytes_at(offs, bytes, 0)?;
            if first.len() <= 16
                && (1..n).all(|i| crate::codec::utf8_bytes_at(offs, bytes, i) == Some(first))
            {
                let s = std::str::from_utf8(first).ok()?;
                Some(ScalarValue::Utf8(s.to_owned()))
            } else {
                None
            }
        }
        DecodedFlat::Binary(b) => {
            let first = b.get(0)?;
            if first.len() <= 16 && (1..n).all(|i| b.get(i) == Some(first)) {
                Some(ScalarValue::Binary(first.to_vec()))
            } else {
                None
            }
        }
        DecodedFlat::List(l) => (l.offsets.last() == Some(&0)).then(|| ScalarValue::List {
            item_type: match flat.data_type() {
                PhysicalType::List(inner) => *inner,
                _ => unreachable!(),
            },
            values: Vec::new(),
        }),
        DecodedFlat::FixedSizeList { .. } => None,
        DecodedFlat::Map(m) => (m.offsets.last() == Some(&0)).then(|| {
            ScalarValue::Map(Box::new(ScalarMap {
                key_type: m.key_type.clone(),
                value_type: m.value_type.clone(),
                value_nullable: m.value_nullable,
                entries: Vec::new(),
            }))
        }),
        DecodedFlat::MapUtf8(m) => (m.entry_count() == 0).then(|| {
            ScalarValue::Map(Box::new(ScalarMap {
                key_type: PhysicalType::Utf8,
                value_type: PhysicalType::Utf8,
                value_nullable: true,
                entries: Vec::new(),
            }))
        }),
        DecodedFlat::Struct(_) | DecodedFlat::Null(_) => None,
    }
}

fn check_fixed_size_list_const_null_bounds(
    dt: &PhysicalType,
    row_count: usize,
) -> Result<bool, FormatError> {
    match dt {
        PhysicalType::FixedSizeList {
            item_type,
            len: list_len,
        } => {
            let child_len =
                row_count
                    .checked_mul(*list_len as usize)
                    .ok_or(FormatError::BoundsExceeded {
                        reason: "FixedSizeList ConstNull child count overflow",
                    })?;
            if child_len > u32::MAX as usize {
                return Err(FormatError::BoundsExceeded {
                    reason: "FixedSizeList ConstNull child count exceeds u32::MAX",
                });
            }
            let _ = check_fixed_size_list_const_null_bounds(item_type, child_len)?;
            Ok(true)
        }
        PhysicalType::Struct(fields) => {
            let mut has_fsl = false;
            for f in fields {
                has_fsl |= check_fixed_size_list_const_null_bounds(&f.data_type, row_count)?;
            }
            Ok(has_fsl)
        }
        _ => Ok(false),
    }
}

fn check_const_null_bounds(dt: &PhysicalType, row_count: usize) -> Result<(), FormatError> {
    let has_fsl = check_fixed_size_list_const_null_bounds(dt, row_count)?;
    if !has_fsl && !matches!(dt, PhysicalType::Struct(_)) {
        return Ok(());
    }
    let data_bytes = crate::column::logical_flat_data_bytes(dt, row_count)?;
    let nulls_bytes = row_count.div_ceil(64) * 8;
    let total = data_bytes
        .checked_add(nulls_bytes)
        .ok_or(FormatError::BoundsExceeded {
            reason: "FixedSizeList ConstNull byte size overflow",
        })?;
    crate::column::check_max_batch_decoded_bytes(total)
}

/// Decodes a `ConstNull` or `Const` mini-block purely from its [`BlockEntry`].
pub(crate) fn decode_const_block(
    entry: &BlockEntry,
    dt: &PhysicalType,
) -> Result<DecodedColumn, FormatError> {
    decode_const_block_with_len(entry, dt, entry.row_count as usize)
}

/// Decodes a `ConstNull` or `Const` mini-block with an explicit `row_count: usize`
/// (used for `COL_FLAG_IS_VARLEN_CHILD` blocks whose item count may exceed `u16::MAX`).
pub(crate) fn decode_const_block_with_len(
    entry: &BlockEntry,
    dt: &PhysicalType,
    row_count: usize,
) -> Result<DecodedColumn, FormatError> {
    if entry.encoding == Encoding::ConstNull {
        check_const_null_bounds(dt, row_count)?;
        return Ok(DecodedColumn::Const {
            value: ScalarValue::Null(dt.clone()),
            len: row_count,
        });
    }
    if entry.null_count != 0 || (entry.block_flags & BLOCK_FLAG_HAS_NULLS) != 0 {
        return Err(FormatError::Corrupt {
            reason: "Const block cannot have non-zero null_count",
        });
    }

    if entry.block_flags & BLOCK_FLAG_CONST_EMPTY_COLLECTION != 0 {
        let val = match dt {
            PhysicalType::List(inner) => ScalarValue::List {
                item_type: (**inner).clone(),
                values: Vec::new(),
            },
            PhysicalType::Map {
                key_type,
                value_type,
                value_nullable,
            } => ScalarValue::Map(Box::new(ScalarMap {
                key_type: (**key_type).clone(),
                value_type: (**value_type).clone(),
                value_nullable: *value_nullable,
                entries: Vec::new(),
            })),
            _ => {
                return Err(FormatError::Corrupt {
                    reason: "CONST_EMPTY_COLLECTION set on non-collection PhysicalType",
                });
            }
        };
        return Ok(DecodedColumn::Const {
            value: val,
            len: row_count,
        });
    }

    let inline_len = usize::from(entry.min_inline_len);
    if inline_len > 16 {
        return Err(FormatError::Corrupt {
            reason: "Const inline length exceeds 16",
        });
    }
    let bytes = &entry.min_inline[..inline_len];
    let bad_len = |reason| FormatError::Corrupt { reason };
    let val = match dt {
        PhysicalType::Bool => {
            if inline_len != 1 {
                return Err(bad_len("invalid Const Bool inline length"));
            }
            ScalarValue::Bool(bytes[0] != 0)
        }
        PhysicalType::Int8 => {
            if inline_len != 1 {
                return Err(bad_len("invalid Const Int8 inline length"));
            }
            ScalarValue::Int8(bytes[0] as i8)
        }
        PhysicalType::UInt8 => {
            if inline_len != 1 {
                return Err(bad_len("invalid Const UInt8 inline length"));
            }
            ScalarValue::UInt8(bytes[0])
        }
        PhysicalType::Int16 => {
            if inline_len != 2 {
                return Err(bad_len("invalid Const Int16 inline length"));
            }
            ScalarValue::Int16(i16::from_le_bytes([bytes[0], bytes[1]]))
        }
        PhysicalType::UInt16 => {
            if inline_len != 2 {
                return Err(bad_len("invalid Const UInt16 inline length"));
            }
            ScalarValue::UInt16(u16::from_le_bytes([bytes[0], bytes[1]]))
        }
        PhysicalType::Float16 => {
            if inline_len != 2 {
                return Err(bad_len("invalid Const Float16 inline length"));
            }
            ScalarValue::Float16(u16::from_le_bytes([bytes[0], bytes[1]]))
        }
        PhysicalType::Int32 => {
            if inline_len != 4 {
                return Err(bad_len("invalid Const Int32 inline length"));
            }
            ScalarValue::Int32(i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
        }
        PhysicalType::UInt32 => {
            if inline_len != 4 {
                return Err(bad_len("invalid Const UInt32 inline length"));
            }
            ScalarValue::UInt32(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
        }
        PhysicalType::Float32 => {
            if inline_len != 4 {
                return Err(bad_len("invalid Const Float32 inline length"));
            }
            ScalarValue::Float32(f32::from_bits(u32::from_le_bytes([
                bytes[0], bytes[1], bytes[2], bytes[3],
            ])))
        }
        PhysicalType::Date32 => {
            if inline_len != 4 {
                return Err(bad_len("invalid Const Date inline length"));
            }
            ScalarValue::Date32(i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
        }
        PhysicalType::Time32(unit) => {
            if inline_len != 4 {
                return Err(bad_len("invalid Const Time32 inline length"));
            }
            ScalarValue::Time32 {
                value: i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]),
                unit: *unit,
            }
        }
        PhysicalType::Int64 => {
            if inline_len != 8 {
                return Err(bad_len("invalid Const I64 inline length"));
            }
            ScalarValue::Int64(i64::from_le_bytes(
                bytes
                    .try_into()
                    .map_err(|_| bad_len("invalid Const I64 slice"))?,
            ))
        }
        PhysicalType::UInt64 => {
            if inline_len != 8 {
                return Err(bad_len("invalid Const UInt64 inline length"));
            }
            ScalarValue::UInt64(u64::from_le_bytes(
                bytes
                    .try_into()
                    .map_err(|_| bad_len("invalid Const UInt64 slice"))?,
            ))
        }
        PhysicalType::Float64 => {
            if inline_len != 8 {
                return Err(bad_len("invalid Const F64 inline length"));
            }
            let bits = u64::from_le_bytes(
                bytes
                    .try_into()
                    .map_err(|_| bad_len("invalid Const F64 slice"))?,
            );
            ScalarValue::Float64(f64::from_bits(bits))
        }
        PhysicalType::Date64 => {
            if inline_len != 8 {
                return Err(bad_len("invalid Const Date64 inline length"));
            }
            ScalarValue::Date64(i64::from_le_bytes(
                bytes
                    .try_into()
                    .map_err(|_| bad_len("invalid Const Date64 slice"))?,
            ))
        }
        PhysicalType::Time64(unit) => {
            if inline_len != 8 {
                return Err(bad_len("invalid Const Time64 inline length"));
            }
            ScalarValue::Time64 {
                value: i64::from_le_bytes(
                    bytes
                        .try_into()
                        .map_err(|_| bad_len("invalid Const Time64 slice"))?,
                ),
                unit: *unit,
            }
        }
        PhysicalType::Timestamp { unit, tz } => {
            if inline_len != 8 {
                return Err(bad_len("invalid Const Timestamp inline length"));
            }
            let value = i64::from_le_bytes(
                bytes
                    .try_into()
                    .map_err(|_| bad_len("invalid Const Timestamp slice"))?,
            );
            ScalarValue::Timestamp {
                value,
                unit: *unit,
                tz: tz.clone(),
            }
        }
        PhysicalType::Duration(unit) => {
            if inline_len != 8 {
                return Err(bad_len("invalid Const Duration inline length"));
            }
            ScalarValue::Duration {
                value: i64::from_le_bytes(
                    bytes
                        .try_into()
                        .map_err(|_| bad_len("invalid Const Duration slice"))?,
                ),
                unit: *unit,
            }
        }
        PhysicalType::Decimal128 { precision, scale } => {
            if inline_len != 16 {
                return Err(bad_len("invalid Const Decimal128 inline length"));
            }
            ScalarValue::Decimal128 {
                value: i128::from_le_bytes(entry.min_inline),
                precision: *precision,
                scale: *scale,
            }
        }
        PhysicalType::Interval => {
            if inline_len != 16 {
                return Err(bad_len("invalid Const Interval inline length"));
            }
            let months = i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
            let days = i32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
            let nanos = i64::from_le_bytes([
                bytes[8], bytes[9], bytes[10], bytes[11], bytes[12], bytes[13], bytes[14],
                bytes[15],
            ]);
            ScalarValue::Interval(Interval {
                months,
                days,
                nanos,
            })
        }
        PhysicalType::FixedSizeBinary(w) => {
            if *w == 0 || *w > 16 || inline_len != *w as usize {
                return Err(bad_len(
                    "invalid Const FixedSizeBinary width or inline length",
                ));
            }
            ScalarValue::FixedSizeBinary(bytes.to_vec())
        }
        PhysicalType::Utf8 => {
            let s = std::str::from_utf8(bytes)
                .map_err(|_| bad_len("invalid UTF-8 in Const Utf8 inline"))?;
            ScalarValue::Utf8(s.to_owned())
        }
        PhysicalType::Binary => ScalarValue::Binary(bytes.to_vec()),
        _ => {
            return Err(FormatError::Corrupt {
                reason: "unsupported PhysicalType for Const encoding",
            });
        }
    };

    Ok(DecodedColumn::Const {
        value: val,
        len: row_count,
    })
}

/// Encodes a narrow scalar [`DecodedColumn`] (not `Dict`, not nested) into [`EncodedMiniBlock`].
#[cfg(feature = "write")]
pub(crate) fn encode_narrow_column(
    col: &DecodedColumn,
    dt: &PhysicalType,
    profile: WriteProfile,
    precomputed_zm: Option<&ZoneMapSummary>,
) -> Result<EncodedMiniBlock, FormatError> {
    encode_narrow_column_with_locality(col, dt, profile, precomputed_zm, false)
}

/// Encodes a narrow scalar [`DecodedColumn`] with `is_wide_row` hint to skip FSST on `WideRow` strings.
#[cfg(feature = "write")]
pub(crate) fn encode_narrow_column_with_locality(
    col: &DecodedColumn,
    dt: &PhysicalType,
    profile: WriteProfile,
    precomputed_zm: Option<&ZoneMapSummary>,
    is_wide_row: bool,
) -> Result<EncodedMiniBlock, FormatError> {
    if col.is_empty() {
        return Ok(EncodedMiniBlock {
            encoding: Encoding::Plain,
            block_flags: 0,
            null_count: 0,
            min_inline_len: 0,
            max_inline_len: 0,
            min_inline: [0u8; 16],
            max_inline: [0u8; 16],
            raw_body: Vec::new(),
            preferred_codec: Codec::None,
        });
    }

    let owned_zm;
    let zm = match precomputed_zm {
        Some(z) => z,
        None => {
            owned_zm = compute_zone_map(col);
            if let Some(inline) = try_encode_const_or_null(col, dt, &owned_zm) {
                return Ok(inline);
            }
            &owned_zm
        }
    };

    // Try Sparse when a Flat nullable column has < 15% non-null density (>= 16 rows).
    if let DecodedColumn::Flat(flat) = col
        && let Some(sparse_block) = try_encode_sparse(flat, dt, profile, zm)?
    {
        return Ok(sparse_block);
    }

    // Try RLE when input is already Rle, constant >16B, or has average run length >= 4.
    if let Some(rle_block) = try_encode_rle(col, dt, profile, zm)? {
        return Ok(rle_block);
    }

    let owned_flat;
    let flat = match col {
        DecodedColumn::Flat(f) => f,
        other => {
            owned_flat = other.materialize()?;
            &owned_flat
        }
    };

    match dt {
        PhysicalType::Bool => {
            let mut raw = Vec::new();
            write_optional_nulls(flat.nulls(), &mut raw);
            if let DecodedFlat::Bool(bm) = flat.data() {
                raw.extend_from_slice(&bm.to_bytes());
            }
            let preferred_codec = preferred_block_codec(profile, raw.len(), false);
            Ok(EncodedMiniBlock {
                encoding: Encoding::BitpackBool,
                block_flags: zm.block_flags,
                null_count: zm.null_count,
                min_inline_len: zm.min_inline_len,
                max_inline_len: zm.max_inline_len,
                min_inline: zm.min_inline,
                max_inline: zm.max_inline,
                raw_body: raw,
                preferred_codec,
            })
        }
        PhysicalType::Int8
        | PhysicalType::Int16
        | PhysicalType::Int32
        | PhysicalType::Int64
        | PhysicalType::UInt8
        | PhysicalType::UInt16
        | PhysicalType::UInt32
        | PhysicalType::UInt64
        | PhysicalType::Date32
        | PhysicalType::Date64
        | PhysicalType::Time32(_)
        | PhysicalType::Time64(_)
        | PhysicalType::Timestamp { .. }
        | PhysicalType::Duration(_) => {
            let (enc, inner_body) = if is_monotonic_sample_32(flat) {
                if let Some(db) = encode_delta_bitpack_body(flat)? {
                    (Encoding::DeltaBitpack, db)
                } else {
                    (Encoding::Plain, encode_plain_body(flat)?)
                }
            } else if let Some(fb) = encode_for_bitpack_body(flat)? {
                (Encoding::ForBitpack, fb)
            } else {
                (Encoding::Plain, encode_plain_body(flat)?)
            };

            let raw = prepend_optional_nulls(flat.nulls(), inner_body);

            let block_codec = preferred_block_codec(profile, raw.len(), enc == Encoding::Plain);
            Ok(EncodedMiniBlock {
                encoding: enc,
                block_flags: zm.block_flags,
                null_count: zm.null_count,
                min_inline_len: zm.min_inline_len,
                max_inline_len: zm.max_inline_len,
                min_inline: zm.min_inline,
                max_inline: zm.max_inline,
                raw_body: raw,
                preferred_codec: block_codec,
            })
        }
        PhysicalType::Decimal128 { .. } => {
            let (enc, inner_body) = if let Some(fb) = encode_for_bitpack_body(flat)? {
                (Encoding::ForBitpack, fb)
            } else {
                (Encoding::Plain, encode_plain_body(flat)?)
            };
            let raw = prepend_optional_nulls(flat.nulls(), inner_body);
            let block_codec = preferred_block_codec(profile, raw.len(), enc == Encoding::Plain);
            Ok(EncodedMiniBlock {
                encoding: enc,
                block_flags: zm.block_flags,
                null_count: zm.null_count,
                min_inline_len: zm.min_inline_len,
                max_inline_len: zm.max_inline_len,
                min_inline: zm.min_inline,
                max_inline: zm.max_inline,
                raw_body: raw,
                preferred_codec: block_codec,
            })
        }
        PhysicalType::Float64 => {
            let (enc, inner_body) = if profile == WriteProfile::L1Compact {
                let DecodedFlat::Float64(vals) = flat.data() else {
                    return Err(FormatError::SchemaMismatch {
                        reason: "expected F64 DecodedFlat",
                    });
                };
                if let Some(alp) = encode_alp_body(vals, flat.nulls())? {
                    (Encoding::Alp, alp)
                } else {
                    (Encoding::Plain, encode_plain_body(flat)?)
                }
            } else {
                (Encoding::Plain, encode_plain_body(flat)?)
            };
            let raw = prepend_optional_nulls(flat.nulls(), inner_body);
            let block_codec = preferred_block_codec(profile, raw.len(), false);
            Ok(EncodedMiniBlock {
                encoding: enc,
                block_flags: zm.block_flags,
                null_count: zm.null_count,
                min_inline_len: zm.min_inline_len,
                max_inline_len: zm.max_inline_len,
                min_inline: zm.min_inline,
                max_inline: zm.max_inline,
                raw_body: raw,
                preferred_codec: block_codec,
            })
        }
        PhysicalType::Utf8 | PhysicalType::Binary => {
            let raw_varlen_bytes = match flat.data() {
                DecodedFlat::Utf8(_) | DecodedFlat::Utf8Raw(_) => {
                    flat.data().as_utf8_raw_parts().map_or(0, |(_, b)| b.len())
                }
                DecodedFlat::Binary(b) => b.bytes().len(),
                _ => 0,
            };
            let nulls_prefix_len = flat.nulls().map_or(0, |bm| bm.len().div_ceil(8));
            let (enc, raw, subchunk_flag) = if profile == WriteProfile::L1Compact
                && !is_wide_row
                && (256..=8 * 1024 * 1024).contains(&raw_varlen_bytes)
            {
                let slices = extract_varlen_slices(flat)?;
                if let Some((fsst, subchunked)) = encode_fsst_body_adaptive(&slices, profile)? {
                    (
                        Encoding::Fsst,
                        prepend_optional_nulls(flat.nulls(), fsst),
                        if subchunked {
                            BLOCK_FLAG_FSST_SUBCHUNKED
                        } else {
                            0
                        },
                    )
                } else {
                    let plain_raw = prepend_optional_nulls(flat.nulls(), encode_plain_body(flat)?);
                    if flat.len() > 512 && raw_varlen_bytes >= 64 * 1024 {
                        if let Some(sub_body) =
                            encode_plain_subchunked(flat, &plain_raw, nulls_prefix_len)?
                        {
                            (
                                Encoding::Plain,
                                prepend_optional_nulls(flat.nulls(), sub_body),
                                BLOCK_FLAG_PLAIN_SUBCHUNKED,
                            )
                        } else {
                            (Encoding::Plain, plain_raw, 0)
                        }
                    } else {
                        (Encoding::Plain, plain_raw, 0)
                    }
                }
            } else if profile == WriteProfile::L1Compact
                && is_wide_row
                && matches!(dt, PhysicalType::Utf8)
                && flat.len() > FSST_SUBCHUNK_MIN_ROWS
                && (64 * 1024..=8 * 1024 * 1024).contains(&raw_varlen_bytes)
            {
                let plain_raw = prepend_optional_nulls(flat.nulls(), encode_plain_body(flat)?);
                let slices = extract_varlen_slices(flat)?;
                if let Some(fsst_subchunked) =
                    encode_fsst_subchunked_only(&slices, profile, &plain_raw, nulls_prefix_len)?
                {
                    (
                        Encoding::Fsst,
                        prepend_optional_nulls(flat.nulls(), fsst_subchunked),
                        BLOCK_FLAG_FSST_SUBCHUNKED,
                    )
                } else if let Some(sub_body) =
                    encode_plain_subchunked(flat, &plain_raw, nulls_prefix_len)?
                {
                    (
                        Encoding::Plain,
                        prepend_optional_nulls(flat.nulls(), sub_body),
                        BLOCK_FLAG_PLAIN_SUBCHUNKED,
                    )
                } else {
                    (Encoding::Plain, plain_raw, 0)
                }
            } else if profile == WriteProfile::L1Compact
                && is_wide_row
                && matches!(dt, PhysicalType::Utf8)
                && (256..64 * 1024).contains(&raw_varlen_bytes)
            {
                let slices = extract_varlen_slices(flat)?;
                if let Some((fsst, subchunked)) = encode_fsst_body_adaptive(&slices, profile)? {
                    (
                        Encoding::Fsst,
                        prepend_optional_nulls(flat.nulls(), fsst),
                        if subchunked {
                            BLOCK_FLAG_FSST_SUBCHUNKED
                        } else {
                            0
                        },
                    )
                } else {
                    (
                        Encoding::Plain,
                        prepend_optional_nulls(flat.nulls(), encode_plain_body(flat)?),
                        0,
                    )
                }
            } else if profile == WriteProfile::L1Compact
                && flat.len() > 512
                && raw_varlen_bytes >= 64 * 1024
            {
                let plain_raw = prepend_optional_nulls(flat.nulls(), encode_plain_body(flat)?);
                if let Some(sub_body) = encode_plain_subchunked(flat, &plain_raw, nulls_prefix_len)?
                {
                    (
                        Encoding::Plain,
                        prepend_optional_nulls(flat.nulls(), sub_body),
                        BLOCK_FLAG_PLAIN_SUBCHUNKED,
                    )
                } else {
                    (Encoding::Plain, plain_raw, 0)
                }
            } else {
                (
                    Encoding::Plain,
                    prepend_optional_nulls(flat.nulls(), encode_plain_body(flat)?),
                    0,
                )
            };
            let mut block_flags = zm.block_flags;
            let block_codec = if subchunk_flag != 0 {
                block_flags |= subchunk_flag;
                Codec::None
            } else {
                preferred_block_codec(profile, raw.len(), true)
            };
            Ok(EncodedMiniBlock {
                encoding: enc,
                block_flags,
                null_count: zm.null_count,
                min_inline_len: zm.min_inline_len,
                max_inline_len: zm.max_inline_len,
                min_inline: zm.min_inline,
                max_inline: zm.max_inline,
                raw_body: raw,
                preferred_codec: block_codec,
            })
        }
        PhysicalType::Float16
        | PhysicalType::Float32
        | PhysicalType::Decimal256 { .. }
        | PhysicalType::Interval
        | PhysicalType::FixedSizeBinary(_)
        | PhysicalType::Null => {
            let raw = prepend_optional_nulls(flat.nulls(), encode_plain_body(flat)?);
            let preferred_codec = preferred_block_codec(profile, raw.len(), false);
            Ok(EncodedMiniBlock {
                encoding: Encoding::Plain,
                block_flags: zm.block_flags,
                null_count: zm.null_count,
                min_inline_len: zm.min_inline_len,
                max_inline_len: zm.max_inline_len,
                min_inline: zm.min_inline,
                max_inline: zm.max_inline,
                raw_body: raw,
                preferred_codec,
            })
        }
        PhysicalType::List(_)
        | PhysicalType::FixedSizeList { .. }
        | PhysicalType::Map { .. }
        | PhysicalType::Struct(_) => Err(FormatError::SchemaMismatch {
            reason: "nested PhysicalType passed to narrow encoder",
        }),
    }
}

#[inline]
#[cfg(feature = "write")]
pub(crate) fn prepend_optional_nulls(nulls: Option<&Bitmap>, inner_body: Vec<u8>) -> Vec<u8> {
    let Some(bm) = nulls else {
        return inner_body;
    };
    let bm_bytes = bm.to_bytes();
    let mut raw = Vec::with_capacity(bm_bytes.len() + inner_body.len());
    raw.extend_from_slice(&bm_bytes);
    raw.extend_from_slice(&inner_body);
    raw
}

#[cfg(feature = "write")]
fn is_monotonic_ord<T: Ord + Copy>(vals: &[T], nulls: Option<&Bitmap>) -> bool {
    let mut prev: Option<T> = None;
    let mut dir: i8 = 0;
    let mut sampled = 0usize;
    for (i, &v) in vals.iter().enumerate() {
        if nulls.is_some_and(|bm| !bm.get(i)) {
            continue;
        }
        sampled += 1;
        if let Some(p) = prev {
            if v > p {
                if dir == -1 {
                    return false;
                }
                dir = 1;
            } else if v < p {
                if dir == 1 {
                    return false;
                }
                dir = -1;
            }
        }
        prev = Some(v);
        if sampled >= 32 {
            break;
        }
    }
    sampled >= 2
}

#[cfg(feature = "write")]
fn is_monotonic_sample_32(flat: &DecodedFlatColumn) -> bool {
    let nulls = flat.nulls();
    match flat.data() {
        DecodedFlat::Int8(vals) => is_monotonic_ord(vals, nulls),
        DecodedFlat::Int16(vals) => is_monotonic_ord(vals, nulls),
        DecodedFlat::Int32(vals)
        | DecodedFlat::Date32(vals)
        | DecodedFlat::Time32 { values: vals, .. } => is_monotonic_ord(vals, nulls),
        DecodedFlat::Int64(vals)
        | DecodedFlat::Date64(vals)
        | DecodedFlat::Time64 { values: vals, .. }
        | DecodedFlat::Timestamp { values: vals, .. }
        | DecodedFlat::Duration { values: vals, .. } => is_monotonic_ord(vals, nulls),
        DecodedFlat::UInt8(vals) => is_monotonic_ord(vals, nulls),
        DecodedFlat::UInt16(vals) => is_monotonic_ord(vals, nulls),
        DecodedFlat::UInt32(vals) => is_monotonic_ord(vals, nulls),
        DecodedFlat::UInt64(vals) => is_monotonic_ord(vals, nulls),
        _ => false,
    }
}

#[cfg(feature = "write")]
fn extract_varlen_slices(flat: &DecodedFlatColumn) -> Result<Vec<&[u8]>, FormatError> {
    let n = flat.len();
    let nulls = flat.nulls();
    let mut out: Vec<&[u8]> = Vec::with_capacity(n);
    match flat.data() {
        DecodedFlat::Utf8(_) | DecodedFlat::Utf8Raw(_) => {
            if let Some((offs, bytes)) = flat.data().as_utf8_raw_parts() {
                for i in 0..n {
                    if nulls.is_some_and(|bm| !bm.get(i)) {
                        out.push(&[]);
                    } else {
                        out.push(crate::codec::utf8_bytes_at(offs, bytes, i).unwrap_or(&[]));
                    }
                }
            }
        }
        DecodedFlat::Binary(b) => {
            for i in 0..n {
                if nulls.is_some_and(|bm| !bm.get(i)) {
                    out.push(&[]);
                } else {
                    out.push(b.get(i).unwrap_or(&[]));
                }
            }
        }
        _ => {
            return Err(FormatError::SchemaMismatch {
                reason: "expected Utf8 or Binary DecodedFlat",
            });
        }
    }
    Ok(out)
}

#[cfg(feature = "write")]
const SPARSE_MIN_ROWS: usize = 16;
#[cfg(feature = "write")]
const SPARSE_MAX_DENSITY_PCT: usize = 15;

#[inline]
fn is_sparse_supported_type(dt: &PhysicalType) -> bool {
    matches!(
        dt,
        PhysicalType::Bool
            | PhysicalType::Int8
            | PhysicalType::Int16
            | PhysicalType::Int32
            | PhysicalType::Int64
            | PhysicalType::UInt8
            | PhysicalType::UInt16
            | PhysicalType::UInt32
            | PhysicalType::UInt64
            | PhysicalType::Float16
            | PhysicalType::Float32
            | PhysicalType::Float64
            | PhysicalType::Decimal128 { .. }
            | PhysicalType::Decimal256 { .. }
            | PhysicalType::Date32
            | PhysicalType::Date64
            | PhysicalType::Time32(_)
            | PhysicalType::Time64(_)
            | PhysicalType::Timestamp { .. }
            | PhysicalType::Duration(_)
            | PhysicalType::Interval
            | PhysicalType::FixedSizeBinary(_)
            | PhysicalType::Utf8
            | PhysicalType::Binary
    )
}

#[cfg(feature = "write")]
fn try_encode_sparse(
    flat: &DecodedFlatColumn,
    dt: &PhysicalType,
    profile: WriteProfile,
    zm: &ZoneMapSummary,
) -> Result<Option<EncodedMiniBlock>, FormatError> {
    if !is_sparse_supported_type(dt) {
        return Ok(None);
    }
    let Some(nulls) = flat.nulls() else {
        return Ok(None);
    };
    let row_count = flat.len();
    let non_null_count = nulls.count_ones();
    if row_count < SPARSE_MIN_ROWS
        || non_null_count == 0
        || non_null_count >= row_count
        || non_null_count.saturating_mul(100) >= row_count.saturating_mul(SPARSE_MAX_DENSITY_PCT)
    {
        return Ok(None);
    }
    check_block_row_bytes(
        row_count,
        dt,
        "Sparse logical bytes exceed MAX_BLOCK_RAW_BYTES",
    )?;
    let _ = u32::try_from(row_count).map_err(|_| FormatError::BoundsExceeded {
        reason: "Sparse row_count exceeds u32::MAX",
    })?;

    let mut indices = Vec::with_capacity(non_null_count);
    for idx in nulls.iter_ones() {
        indices.push(idx as u32);
    }
    let mut deltas = Vec::with_capacity(indices.len());
    deltas.push(indices[0]);
    for w in indices.windows(2) {
        deltas.push(w[1] - w[0] - 1);
    }

    let dense_values = flat.take(&indices, None)?;
    let (inner_enc, inner_body) = encode_rle_inner(&dense_values, dt, profile)?;

    let delta_bw = min_bits_u32(&deltas);
    let packed_len = packed_bytes_len(non_null_count, delta_bw)?;
    let mut raw = Vec::with_capacity(6 + packed_len + inner_body.len());
    raw.extend_from_slice(&(non_null_count as u32).to_le_bytes());
    raw.push(delta_bw);
    pack_u32(&deltas, delta_bw, &mut raw)?;
    raw.push(inner_enc as u8);
    raw.extend_from_slice(&inner_body);

    let preferred_codec = preferred_block_codec(profile, raw.len(), false);
    Ok(Some(EncodedMiniBlock {
        encoding: Encoding::Sparse,
        block_flags: zm.block_flags | BLOCK_FLAG_HAS_NULLS,
        null_count: zm.null_count,
        min_inline_len: zm.min_inline_len,
        max_inline_len: zm.max_inline_len,
        min_inline: zm.min_inline,
        max_inline: zm.max_inline,
        raw_body: raw,
        preferred_codec,
    }))
}

#[cfg(feature = "write")]
fn try_encode_rle(
    col: &DecodedColumn,
    dt: &PhysicalType,
    profile: WriteProfile,
    zm: &ZoneMapSummary,
) -> Result<Option<EncodedMiniBlock>, FormatError> {
    if !matches!(
        dt,
        PhysicalType::Bool
            | PhysicalType::Int8
            | PhysicalType::Int16
            | PhysicalType::Int32
            | PhysicalType::Int64
            | PhysicalType::UInt8
            | PhysicalType::UInt16
            | PhysicalType::UInt32
            | PhysicalType::UInt64
            | PhysicalType::Float16
            | PhysicalType::Float32
            | PhysicalType::Float64
            | PhysicalType::Decimal128 { .. }
            | PhysicalType::Decimal256 { .. }
            | PhysicalType::Date32
            | PhysicalType::Date64
            | PhysicalType::Time32(_)
            | PhysicalType::Time64(_)
            | PhysicalType::Timestamp { .. }
            | PhysicalType::Duration(_)
            | PhysicalType::Interval
            | PhysicalType::FixedSizeBinary(_)
            | PhysicalType::Utf8
            | PhysicalType::Binary
    ) {
        return Ok(None);
    }

    let n = col.len();
    if n < 2 {
        return Ok(None);
    }
    check_block_row_bytes(n, dt, "Rle logical bytes exceed MAX_BLOCK_RAW_BYTES")?;

    let (run_values, run_ends) = match col {
        DecodedColumn::Rle(r) => {
            if r.run_ends().is_empty() {
                return Ok(None);
            }
            (r.values().as_ref().clone(), r.run_ends().to_vec())
        }
        DecodedColumn::Const { value, len } if *len >= 4 && !value.is_null() => {
            let single = col.slice(0, 1)?.materialize()?;
            (single, vec![*len as u32])
        }
        DecodedColumn::Flat(f) => {
            if !has_runs_sample_64(f) {
                return Ok(None);
            }
            let Some((vals, ends)) = compute_flat_runs(f)? else {
                return Ok(None);
            };
            if ends.is_empty() || ends.len() * 4 > n {
                return Ok(None);
            }
            (vals, ends)
        }
        _ => return Ok(None),
    };

    if logical_rle_parts_bytes(&run_values, &run_ends)? > MAX_BLOCK_RAW_BYTES {
        return Err(FormatError::BoundsExceeded {
            reason: "Rle logical bytes exceed MAX_BLOCK_RAW_BYTES",
        });
    }

    let num_runs = run_ends.len();
    let run_nulls = run_values.nulls();
    let has_run_nulls = run_nulls.is_some();

    let (inner_enc, inner_body) = encode_rle_inner(&run_values, dt, profile)?;

    let re_bw = min_bits_u32(&run_ends);
    let mut raw = Vec::new();
    raw.extend_from_slice(&(num_runs as u32).to_le_bytes());
    if has_run_nulls {
        write_optional_nulls(run_nulls, &mut raw);
    }
    raw.push(re_bw);
    pack_u32(&run_ends, re_bw, &mut raw)?;
    raw.push(inner_enc as u8);
    raw.extend_from_slice(&inner_body);

    let mut block_flags = zm.block_flags;
    if has_run_nulls {
        block_flags |= BLOCK_FLAG_HAS_NULLS;
    }

    let preferred_codec = preferred_block_codec(profile, raw.len(), false);
    Ok(Some(EncodedMiniBlock {
        encoding: Encoding::Rle,
        block_flags,
        null_count: zm.null_count,
        min_inline_len: zm.min_inline_len,
        max_inline_len: zm.max_inline_len,
        min_inline: zm.min_inline,
        max_inline: zm.max_inline,
        raw_body: raw,
        preferred_codec,
    }))
}

#[cfg(feature = "write")]
fn encode_rle_inner(
    run_values: &DecodedFlatColumn,
    dt: &PhysicalType,
    profile: WriteProfile,
) -> Result<(Encoding, Vec<u8>), FormatError> {
    match dt {
        PhysicalType::Bool => Ok((Encoding::BitpackBool, encode_plain_body(run_values)?)),
        PhysicalType::Int8
        | PhysicalType::Int16
        | PhysicalType::Int32
        | PhysicalType::Int64
        | PhysicalType::UInt8
        | PhysicalType::UInt16
        | PhysicalType::UInt32
        | PhysicalType::UInt64
        | PhysicalType::Date32
        | PhysicalType::Date64
        | PhysicalType::Time32(_)
        | PhysicalType::Time64(_)
        | PhysicalType::Timestamp { .. }
        | PhysicalType::Duration(_) => {
            if let Some(fb) = encode_for_bitpack_body(run_values)? {
                Ok((Encoding::ForBitpack, fb))
            } else {
                Ok((Encoding::Plain, encode_plain_body(run_values)?))
            }
        }
        PhysicalType::Decimal128 { .. } => {
            if let Some(fb) = encode_for_bitpack_body(run_values)? {
                Ok((Encoding::ForBitpack, fb))
            } else {
                Ok((Encoding::Plain, encode_plain_body(run_values)?))
            }
        }
        PhysicalType::Float64 => {
            if profile == WriteProfile::L1Compact
                && let DecodedFlat::Float64(vals) = run_values.data()
                && let Some(alp) = encode_alp_body(vals, run_values.nulls())?
            {
                return Ok((Encoding::Alp, alp));
            }
            Ok((Encoding::Plain, encode_plain_body(run_values)?))
        }
        PhysicalType::Utf8 | PhysicalType::Binary => {
            if profile == WriteProfile::L1Compact && !run_values.is_empty() {
                let raw_bytes = match run_values.data() {
                    DecodedFlat::Utf8(_) | DecodedFlat::Utf8Raw(_) => run_values
                        .data()
                        .as_utf8_raw_parts()
                        .map_or(0, |(_, b)| b.len()),
                    DecodedFlat::Binary(b) => b.bytes().len(),
                    _ => 0,
                };
                if raw_bytes <= 16 * 1024 {
                    let slices = extract_varlen_slices(run_values)?;
                    if let Some(fsst) = encode_fsst_body(&slices)? {
                        return Ok((Encoding::Fsst, fsst));
                    }
                }
            }
            Ok((Encoding::Plain, encode_plain_body(run_values)?))
        }
        _ => Ok((Encoding::Plain, encode_plain_body(run_values)?)),
    }
}

#[inline]
#[cfg(feature = "write")]
fn count_transitions_with<F: FnMut(usize, usize) -> bool>(
    sample_n: usize,
    nulls: Option<&Bitmap>,
    mut eq_val: F,
) -> usize {
    let mut transitions = 0usize;
    let mut run_start = 0usize;
    if let Some(bm) = nulls {
        let mut run_is_null = !bm.get(0);
        for i in 1..sample_n {
            let is_null = !bm.get(i);
            if run_is_null {
                if is_null {
                    continue;
                }
            } else if !is_null && eq_val(run_start, i) {
                continue;
            }
            transitions += 1;
            run_start = i;
            run_is_null = is_null;
        }
    } else {
        for i in 1..sample_n {
            if eq_val(run_start, i) {
                continue;
            }
            transitions += 1;
            run_start = i;
        }
    }
    transitions
}

#[inline]
#[cfg(feature = "write")]
fn collect_runs_with<F: FnMut(usize, usize) -> bool>(
    n: usize,
    max_runs: usize,
    nulls: Option<&Bitmap>,
    mut eq_val: F,
) -> Option<(Vec<u32>, Vec<u32>)> {
    let mut run_ends = Vec::new();
    let mut rep_indices = Vec::new();
    let mut run_start = 0usize;
    if let Some(bm) = nulls {
        let mut run_is_null = !bm.get(0);
        for i in 1..n {
            let is_null = !bm.get(i);
            if run_is_null {
                if is_null {
                    continue;
                }
            } else if !is_null && eq_val(run_start, i) {
                continue;
            }
            rep_indices.push(run_start as u32);
            run_ends.push(i as u32);
            if run_ends.len() >= max_runs {
                return None;
            }
            run_start = i;
            run_is_null = is_null;
        }
    } else {
        for i in 1..n {
            if eq_val(run_start, i) {
                continue;
            }
            rep_indices.push(run_start as u32);
            run_ends.push(i as u32);
            if run_ends.len() >= max_runs {
                return None;
            }
            run_start = i;
        }
    }
    rep_indices.push(run_start as u32);
    run_ends.push(n as u32);
    Some((rep_indices, run_ends))
}

#[cfg(feature = "write")]
fn has_runs_sample_64(flat: &DecodedFlatColumn) -> bool {
    let sample_n = flat.len().min(64);
    if sample_n < 4 {
        return true;
    }
    let nulls = flat.nulls();
    let transitions = match flat.data() {
        DecodedFlat::Bool(bm) => {
            count_transitions_with(sample_n, nulls, |a, b| bm.get(a) == bm.get(b))
        }
        DecodedFlat::Int8(v) => count_transitions_with(sample_n, nulls, |a, b| v[a] == v[b]),
        DecodedFlat::Int16(v) => count_transitions_with(sample_n, nulls, |a, b| v[a] == v[b]),
        DecodedFlat::Int32(v) | DecodedFlat::Date32(v) | DecodedFlat::Time32 { values: v, .. } => {
            count_transitions_with(sample_n, nulls, |a, b| v[a] == v[b])
        }
        DecodedFlat::Int64(v)
        | DecodedFlat::Date64(v)
        | DecodedFlat::Time64 { values: v, .. }
        | DecodedFlat::Timestamp { values: v, .. }
        | DecodedFlat::Duration { values: v, .. } => {
            count_transitions_with(sample_n, nulls, |a, b| v[a] == v[b])
        }
        DecodedFlat::UInt8(v) => count_transitions_with(sample_n, nulls, |a, b| v[a] == v[b]),
        DecodedFlat::UInt16(v) => count_transitions_with(sample_n, nulls, |a, b| v[a] == v[b]),
        DecodedFlat::UInt32(v) => count_transitions_with(sample_n, nulls, |a, b| v[a] == v[b]),
        DecodedFlat::UInt64(v) => count_transitions_with(sample_n, nulls, |a, b| v[a] == v[b]),
        DecodedFlat::Float16(v) => count_transitions_with(sample_n, nulls, |a, b| v[a] == v[b]),
        DecodedFlat::Float32(v) => {
            count_transitions_with(sample_n, nulls, |a, b| v[a].to_bits() == v[b].to_bits())
        }
        DecodedFlat::Float64(v) => {
            count_transitions_with(sample_n, nulls, |a, b| v[a].to_bits() == v[b].to_bits())
        }
        DecodedFlat::Decimal128 { values, .. } => {
            count_transitions_with(sample_n, nulls, |a, b| values[a] == values[b])
        }
        DecodedFlat::Decimal256 { values, .. } => {
            count_transitions_with(sample_n, nulls, |a, b| values[a] == values[b])
        }
        DecodedFlat::Interval(v) => count_transitions_with(sample_n, nulls, |a, b| v[a] == v[b]),
        DecodedFlat::FixedSizeBinary(v) => match v.width() {
            8 => {
                let chunks = v.bytes().as_chunks::<8>().0;
                count_transitions_with(sample_n, nulls, |a, b| chunks[a] == chunks[b])
            }
            16 => {
                let chunks = v.bytes().as_chunks::<16>().0;
                count_transitions_with(sample_n, nulls, |a, b| chunks[a] == chunks[b])
            }
            _ => count_transitions_with(sample_n, nulls, |a, b| v.get(a) == v.get(b)),
        },
        DecodedFlat::Utf8(_) | DecodedFlat::Utf8Raw(_) => {
            let (offs, bytes) = flat.data().as_utf8_raw_parts().unwrap_or((&[], &[]));
            count_transitions_with(sample_n, nulls, |a, b| {
                crate::codec::utf8_bytes_at(offs, bytes, a)
                    == crate::codec::utf8_bytes_at(offs, bytes, b)
            })
        }
        DecodedFlat::Binary(bd) => {
            count_transitions_with(sample_n, nulls, |a, b| bd.get(a) == bd.get(b))
        }
        _ => count_transitions_with(sample_n, nulls, |_, _| false),
    };
    transitions * 4 <= sample_n
}

#[cfg(feature = "write")]
fn compute_flat_runs(
    flat: &DecodedFlatColumn,
) -> Result<Option<(DecodedFlatColumn, Vec<u32>)>, FormatError> {
    let n = flat.len();
    if n < 2 {
        return Ok(None);
    }

    // Early bail-out if runs exceed n / 4 after scanning.
    let max_runs = n / 4;
    if max_runs < 1 {
        return Ok(None);
    }

    let nulls = flat.nulls();
    let collected = match flat.data() {
        DecodedFlat::Bool(bm) => {
            collect_runs_with(n, max_runs, nulls, |a, b| bm.get(a) == bm.get(b))
        }
        DecodedFlat::Int8(v) => collect_runs_with(n, max_runs, nulls, |a, b| v[a] == v[b]),
        DecodedFlat::Int16(v) => collect_runs_with(n, max_runs, nulls, |a, b| v[a] == v[b]),
        DecodedFlat::Int32(v) | DecodedFlat::Date32(v) | DecodedFlat::Time32 { values: v, .. } => {
            collect_runs_with(n, max_runs, nulls, |a, b| v[a] == v[b])
        }
        DecodedFlat::Int64(v)
        | DecodedFlat::Date64(v)
        | DecodedFlat::Time64 { values: v, .. }
        | DecodedFlat::Timestamp { values: v, .. }
        | DecodedFlat::Duration { values: v, .. } => {
            collect_runs_with(n, max_runs, nulls, |a, b| v[a] == v[b])
        }
        DecodedFlat::UInt8(v) => collect_runs_with(n, max_runs, nulls, |a, b| v[a] == v[b]),
        DecodedFlat::UInt16(v) => collect_runs_with(n, max_runs, nulls, |a, b| v[a] == v[b]),
        DecodedFlat::UInt32(v) => collect_runs_with(n, max_runs, nulls, |a, b| v[a] == v[b]),
        DecodedFlat::UInt64(v) => collect_runs_with(n, max_runs, nulls, |a, b| v[a] == v[b]),
        DecodedFlat::Float16(v) => collect_runs_with(n, max_runs, nulls, |a, b| v[a] == v[b]),
        DecodedFlat::Float32(v) => {
            collect_runs_with(n, max_runs, nulls, |a, b| v[a].to_bits() == v[b].to_bits())
        }
        DecodedFlat::Float64(v) => {
            collect_runs_with(n, max_runs, nulls, |a, b| v[a].to_bits() == v[b].to_bits())
        }
        DecodedFlat::Decimal128 { values, .. } => {
            collect_runs_with(n, max_runs, nulls, |a, b| values[a] == values[b])
        }
        DecodedFlat::Decimal256 { values, .. } => {
            collect_runs_with(n, max_runs, nulls, |a, b| values[a] == values[b])
        }
        DecodedFlat::Interval(v) => collect_runs_with(n, max_runs, nulls, |a, b| v[a] == v[b]),
        DecodedFlat::FixedSizeBinary(v) => match v.width() {
            8 => {
                let chunks = v.bytes().as_chunks::<8>().0;
                collect_runs_with(n, max_runs, nulls, |a, b| chunks[a] == chunks[b])
            }
            16 => {
                let chunks = v.bytes().as_chunks::<16>().0;
                collect_runs_with(n, max_runs, nulls, |a, b| chunks[a] == chunks[b])
            }
            _ => collect_runs_with(n, max_runs, nulls, |a, b| v.get(a) == v.get(b)),
        },
        DecodedFlat::Utf8(_) | DecodedFlat::Utf8Raw(_) => {
            let (offs, bytes) = flat.data().as_utf8_raw_parts().unwrap_or((&[], &[]));
            collect_runs_with(n, max_runs, nulls, |a, b| {
                crate::codec::utf8_bytes_at(offs, bytes, a)
                    == crate::codec::utf8_bytes_at(offs, bytes, b)
            })
        }
        DecodedFlat::Binary(bd) => {
            collect_runs_with(n, max_runs, nulls, |a, b| bd.get(a) == bd.get(b))
        }
        _ => collect_runs_with(n, max_runs, nulls, |_, _| false),
    };
    let Some((rep_indices, run_ends)) = collected else {
        return Ok(None);
    };

    let run_values = flat.take(&rep_indices, None)?;
    Ok(Some((run_values, run_ends)))
}

#[cfg(feature = "write")]
fn encode_for_i64_slice(vals: &[i64], nulls: Option<&Bitmap>) -> Result<Vec<u8>, FormatError> {
    let n = vals.len();
    let mut min_v = i64::MAX;
    let mut any = false;
    for (i, &v) in vals.iter().enumerate() {
        if nulls.is_none_or(|bm| bm.get(i)) {
            any = true;
            min_v = min_v.min(v);
        }
    }
    if !any {
        min_v = 0;
    }
    let mut deltas = Vec::with_capacity(n);
    for (i, &v) in vals.iter().enumerate() {
        if nulls.is_some_and(|bm| !bm.get(i)) {
            deltas.push(0);
        } else {
            deltas.push(v.wrapping_sub(min_v) as u64);
        }
    }
    let bw = min_bits_u64(&deltas);
    let mut out = Vec::with_capacity(9 + packed_bytes_len(n, bw)?);
    out.extend_from_slice(&min_v.to_le_bytes());
    out.push(bw);
    pack_u64(&deltas, bw, &mut out)?;
    Ok(out)
}

#[cfg(feature = "write")]
fn encode_for_u64_slice(vals: &[u64], nulls: Option<&Bitmap>) -> Result<Vec<u8>, FormatError> {
    let n = vals.len();
    let mut min_v = u64::MAX;
    let mut any = false;
    for (i, &v) in vals.iter().enumerate() {
        if nulls.is_none_or(|bm| bm.get(i)) {
            any = true;
            min_v = min_v.min(v);
        }
    }
    if !any {
        min_v = 0;
    }
    let mut deltas = Vec::with_capacity(n);
    for (i, &v) in vals.iter().enumerate() {
        if nulls.is_some_and(|bm| !bm.get(i)) {
            deltas.push(0);
        } else {
            deltas.push(v.wrapping_sub(min_v));
        }
    }
    let bw = min_bits_u64(&deltas);
    let mut out = Vec::with_capacity(9 + packed_bytes_len(n, bw)?);
    out.extend_from_slice(&min_v.to_le_bytes());
    out.push(bw);
    pack_u64(&deltas, bw, &mut out)?;
    Ok(out)
}

#[cfg(feature = "write")]
fn encode_for_u32_with<T: Ord + Copy>(
    vals: &[T],
    nulls: Option<&Bitmap>,
    init_max: T,
    zero: T,
    base_len: usize,
    to_delta: impl Fn(T, T) -> u32,
    write_base: impl Fn(T, &mut Vec<u8>),
) -> Result<Vec<u8>, FormatError> {
    let n = vals.len();
    let mut min_v = init_max;
    let mut any = false;
    for (i, &v) in vals.iter().enumerate() {
        if nulls.is_none_or(|bm| bm.get(i)) {
            any = true;
            min_v = min_v.min(v);
        }
    }
    if !any {
        min_v = zero;
    }
    let mut deltas = Vec::with_capacity(n);
    for (i, &v) in vals.iter().enumerate() {
        if nulls.is_some_and(|bm| !bm.get(i)) {
            deltas.push(0);
        } else {
            deltas.push(to_delta(v, min_v));
        }
    }
    let bw = min_bits_u32(&deltas);
    let mut out = Vec::with_capacity(base_len + 1 + packed_bytes_len(n, bw)?);
    write_base(min_v, &mut out);
    out.push(bw);
    pack_u32(&deltas, bw, &mut out)?;
    Ok(out)
}

/// Encodes `ForBitpack` body (without leading row null bitmap).
#[cfg(feature = "write")]
pub(crate) fn encode_for_bitpack_body(
    flat: &DecodedFlatColumn,
) -> Result<Option<Vec<u8>>, FormatError> {
    let n = flat.len();
    let nulls = flat.nulls();
    match flat.data() {
        DecodedFlat::Int8(vals) => Ok(Some(encode_for_u32_with(
            vals,
            nulls,
            i8::MAX,
            0,
            1,
            |v, b| u32::from(v.wrapping_sub(b) as u8),
            |b, out| out.push(b as u8),
        )?)),
        DecodedFlat::Int16(vals) => Ok(Some(encode_for_u32_with(
            vals,
            nulls,
            i16::MAX,
            0,
            2,
            |v, b| u32::from(v.wrapping_sub(b) as u16),
            |b, out| out.extend_from_slice(&b.to_le_bytes()),
        )?)),
        DecodedFlat::Int32(vals)
        | DecodedFlat::Date32(vals)
        | DecodedFlat::Time32 { values: vals, .. } => Ok(Some(encode_for_u32_with(
            vals,
            nulls,
            i32::MAX,
            0,
            4,
            |v, b| v.wrapping_sub(b) as u32,
            |b, out| out.extend_from_slice(&b.to_le_bytes()),
        )?)),
        DecodedFlat::Int64(vals)
        | DecodedFlat::Date64(vals)
        | DecodedFlat::Time64 { values: vals, .. }
        | DecodedFlat::Timestamp { values: vals, .. }
        | DecodedFlat::Duration { values: vals, .. } => {
            Ok(Some(encode_for_i64_slice(vals, nulls)?))
        }
        DecodedFlat::UInt8(vals) => Ok(Some(encode_for_u32_with(
            vals,
            nulls,
            u8::MAX,
            0,
            1,
            |v, b| u32::from(v.wrapping_sub(b)),
            |b, out| out.push(b),
        )?)),
        DecodedFlat::UInt16(vals) => Ok(Some(encode_for_u32_with(
            vals,
            nulls,
            u16::MAX,
            0,
            2,
            |v, b| u32::from(v.wrapping_sub(b)),
            |b, out| out.extend_from_slice(&b.to_le_bytes()),
        )?)),
        DecodedFlat::UInt32(vals) => Ok(Some(encode_for_u32_with(
            vals,
            nulls,
            u32::MAX,
            0,
            4,
            |v, b| v.wrapping_sub(b),
            |b, out| out.extend_from_slice(&b.to_le_bytes()),
        )?)),
        DecodedFlat::UInt64(vals) => Ok(Some(encode_for_u64_slice(vals, nulls)?)),
        DecodedFlat::Decimal128 { values, .. } => {
            let mut min_v = i128::MAX;
            let mut max_v = i128::MIN;
            let mut any = false;
            for (i, &v) in values.iter().enumerate() {
                if nulls.is_none_or(|bm| bm.get(i)) {
                    any = true;
                    min_v = min_v.min(v);
                    max_v = max_v.max(v);
                }
            }
            if !any {
                min_v = 0;
                max_v = 0;
            }
            let Some(span) = max_v.checked_sub(min_v) else {
                return Ok(None);
            };
            if span > i128::from(u64::MAX) {
                return Ok(None);
            }
            let mut deltas = Vec::with_capacity(n);
            for (i, &v) in values.iter().enumerate() {
                if nulls.is_some_and(|bm| !bm.get(i)) {
                    deltas.push(0);
                } else {
                    deltas.push((v - min_v) as u64);
                }
            }
            let bw = min_bits_u64(&deltas);
            let mut out = Vec::with_capacity(17 + packed_bytes_len(n, bw)?);
            out.extend_from_slice(&min_v.to_le_bytes());
            out.push(bw);
            pack_u64(&deltas, bw, &mut out)?;
            Ok(Some(out))
        }
        _ => Ok(None),
    }
}

#[cfg(feature = "write")]
fn fill_delta_norm<T: Copy>(
    vals: &[T],
    nulls: Option<&Bitmap>,
    norm: &mut Vec<i64>,
    to_i64: impl Fn(T) -> i64,
) {
    let n = vals.len();
    let first_valid = (0..n)
        .find(|&i| nulls.is_none_or(|bm| bm.get(i)))
        .map_or(0, |i| to_i64(vals[i]));
    let mut last_valid: Option<i64> = None;
    for (i, &v) in vals.iter().enumerate() {
        if nulls.is_some_and(|bm| !bm.get(i)) {
            norm.push(last_valid.unwrap_or(first_valid));
        } else {
            let iv = to_i64(v);
            norm.push(iv);
            last_valid = Some(iv);
        }
    }
}

/// Encodes `DeltaBitpack` body (without leading row null bitmap) for integer and temporal types.
#[cfg(feature = "write")]
pub(crate) fn encode_delta_bitpack_body(
    flat: &DecodedFlatColumn,
) -> Result<Option<Vec<u8>>, FormatError> {
    let n = flat.len();
    if n == 0 {
        return Ok(None);
    }
    let nulls = flat.nulls();
    let mut norm = Vec::with_capacity(n);

    match flat.data() {
        DecodedFlat::Int8(vals) => fill_delta_norm(vals, nulls, &mut norm, i64::from),
        DecodedFlat::Int16(vals) => fill_delta_norm(vals, nulls, &mut norm, i64::from),
        DecodedFlat::Int32(vals)
        | DecodedFlat::Date32(vals)
        | DecodedFlat::Time32 { values: vals, .. } => {
            fill_delta_norm(vals, nulls, &mut norm, i64::from);
        }
        DecodedFlat::Int64(vals)
        | DecodedFlat::Date64(vals)
        | DecodedFlat::Time64 { values: vals, .. }
        | DecodedFlat::Timestamp { values: vals, .. }
        | DecodedFlat::Duration { values: vals, .. } => {
            fill_delta_norm(vals, nulls, &mut norm, |v| v);
        }
        DecodedFlat::UInt8(vals) => fill_delta_norm(vals, nulls, &mut norm, i64::from),
        DecodedFlat::UInt16(vals) => fill_delta_norm(vals, nulls, &mut norm, i64::from),
        DecodedFlat::UInt32(vals) => fill_delta_norm(vals, nulls, &mut norm, i64::from),
        DecodedFlat::UInt64(vals) => fill_delta_norm(vals, nulls, &mut norm, |v| v as i64),
        _ => return Ok(None),
    }

    let mut bases = Vec::new();
    let mut raw_deltas = Vec::new();
    delta_encode_i64(&norm, &mut bases, &mut raw_deltas);

    let all_non_neg = raw_deltas.iter().all(|&d| d >= 0);
    let is_zigzag = u8::from(!all_non_neg);
    let mut packed_deltas = Vec::with_capacity(raw_deltas.len());
    if all_non_neg {
        for d in raw_deltas {
            packed_deltas.push(d as u64);
        }
    } else {
        for d in raw_deltas {
            packed_deltas.push(zigzag_encode_i64(d));
        }
    }

    let bw = min_bits_u64(&packed_deltas);
    let mut out = Vec::with_capacity(2 + bases.len() * 8 + packed_bytes_len(n, bw)?);
    out.push(is_zigzag);
    out.push(bw);
    for b in bases {
        out.extend_from_slice(&b.to_le_bytes());
    }
    pack_u64(&packed_deltas, bw, &mut out)?;
    Ok(Some(out))
}

/// Encodes `Plain` body (without leading row null bitmap).
#[cfg(feature = "write")]
pub(crate) fn encode_plain_body(flat: &DecodedFlatColumn) -> Result<Vec<u8>, FormatError> {
    let mut out = Vec::new();
    match flat.data() {
        DecodedFlat::Null(_) => {}
        DecodedFlat::Bool(bm) => {
            out.extend_from_slice(&bm.to_bytes());
        }
        DecodedFlat::Int8(v) => {
            out.reserve(v.len());
            for &x in v {
                out.push(x as u8);
            }
        }
        DecodedFlat::Int16(v) => {
            out.reserve(v.len() * 2);
            for &x in v {
                out.extend_from_slice(&x.to_le_bytes());
            }
        }
        DecodedFlat::Int32(v) | DecodedFlat::Date32(v) | DecodedFlat::Time32 { values: v, .. } => {
            out.reserve(v.len() * 4);
            for &x in v {
                out.extend_from_slice(&x.to_le_bytes());
            }
        }
        DecodedFlat::Int64(v)
        | DecodedFlat::Date64(v)
        | DecodedFlat::Time64 { values: v, .. }
        | DecodedFlat::Timestamp { values: v, .. }
        | DecodedFlat::Duration { values: v, .. } => {
            out.reserve(v.len() * 8);
            for &x in v {
                out.extend_from_slice(&x.to_le_bytes());
            }
        }
        DecodedFlat::UInt8(v) => {
            out.extend_from_slice(v);
        }
        DecodedFlat::UInt16(v) => {
            out.reserve(v.len() * 2);
            for &x in v {
                out.extend_from_slice(&x.to_le_bytes());
            }
        }
        DecodedFlat::UInt32(v) => {
            out.reserve(v.len() * 4);
            for &x in v {
                out.extend_from_slice(&x.to_le_bytes());
            }
        }
        DecodedFlat::UInt64(v) => {
            out.reserve(v.len() * 8);
            for &x in v {
                out.extend_from_slice(&x.to_le_bytes());
            }
        }
        DecodedFlat::Float16(v) => {
            out.reserve(v.len() * 2);
            for &x in v {
                out.extend_from_slice(&x.to_le_bytes());
            }
        }
        DecodedFlat::Float32(v) => {
            out.reserve(v.len() * 4);
            for &x in v {
                out.extend_from_slice(&x.to_bits().to_le_bytes());
            }
        }
        DecodedFlat::Float64(v) => {
            out.reserve(v.len() * 8);
            for &x in v {
                out.extend_from_slice(&x.to_bits().to_le_bytes());
            }
        }
        DecodedFlat::Decimal128 { values, .. } => {
            out.reserve(values.len() * 16);
            for &x in values {
                out.extend_from_slice(&x.to_le_bytes());
            }
        }
        DecodedFlat::Decimal256 { values, .. } => {
            out.reserve(values.len() * 32);
            for x in values {
                out.extend_from_slice(x);
            }
        }
        DecodedFlat::Interval(v) => {
            out.reserve(v.len() * 16);
            for iv in v {
                out.extend_from_slice(&iv.months.to_le_bytes());
                out.extend_from_slice(&iv.days.to_le_bytes());
                out.extend_from_slice(&iv.nanos.to_le_bytes());
            }
        }
        DecodedFlat::FixedSizeBinary(v) => {
            out.extend_from_slice(v.bytes());
        }
        DecodedFlat::Utf8(u) => return Ok(encode_plain_utf8(u.offsets(), u.bytes().as_bytes())),
        DecodedFlat::Utf8Raw(u) => return Ok(encode_plain_utf8(u.offsets(), u.bytes())),
        DecodedFlat::Binary(b) => {
            out.reserve(b.offsets().len() * 4 + b.bytes().len());
            for &off in b.offsets() {
                out.extend_from_slice(&off.to_le_bytes());
            }
            out.extend_from_slice(b.bytes());
        }
        DecodedFlat::MapUtf8(m) => {
            let offsets = m.offsets();
            let entry_count = m.entry_count();
            let keys = m.keys();
            let vals = m.values();
            out.reserve(
                offsets.len() * 4
                    + if entry_count > 0 {
                        5 + keys.offsets().len() * 4
                            + keys.bytes().len()
                            + vals.offsets().len() * 4
                            + vals.bytes().len()
                    } else {
                        0
                    },
            );
            for &off in offsets {
                out.extend_from_slice(&off.to_le_bytes());
            }
            if entry_count > 0 {
                if let Some(vn) = m.value_nulls() {
                    out.push(1);
                    out.extend_from_slice(&vn.to_bytes());
                } else {
                    out.push(0);
                }
                let keys_bytes_len =
                    u32::try_from(keys.bytes().len()).map_err(|_| FormatError::BoundsExceeded {
                        reason: "Plain MapUtf8 keys bytes exceeds u32::MAX",
                    })?;
                out.extend_from_slice(&keys_bytes_len.to_le_bytes());
                for &off in keys.offsets() {
                    out.extend_from_slice(&off.to_le_bytes());
                }
                out.extend_from_slice(keys.bytes());
                for &off in vals.offsets() {
                    out.extend_from_slice(&off.to_le_bytes());
                }
                out.extend_from_slice(vals.bytes());
            }
        }
        _ => {
            return Err(FormatError::SchemaMismatch {
                reason: "nested DecodedFlat passed to encode_plain_body",
            });
        }
    }
    Ok(out)
}

/// Encodes raw UTF-8 offsets and bytes directly as `Plain` without cloning into a `DecodedFlatColumn`.
#[cfg(feature = "write")]
pub(crate) fn encode_plain_utf8(offsets: &[u32], bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(offsets.len() * 4 + bytes.len());
    for &off in offsets {
        out.extend_from_slice(&off.to_le_bytes());
    }
    out.extend_from_slice(bytes);
    out
}

/// Sparsely decodes only `mask`-selected rows of an already-split inner block body
/// (`nulls` already separated from `body`), falling back to [`decode_inner_flat`] for
/// encodings without a sparse selected path.
pub(crate) fn decode_inner_flat_selected(
    body: &[u8],
    encoding: Encoding,
    row_count: usize,
    dt: &PhysicalType,
    nulls: Option<Bitmap>,
    mask: &Bitmap,
) -> Result<DecodedFlatColumn, FormatError> {
    match (encoding, dt) {
        (Encoding::BitpackBool | Encoding::Plain, PhysicalType::Bool) => {
            let expected = row_count.div_ceil(8);
            if body.len() != expected {
                return Err(FormatError::Corrupt {
                    reason: "bool block byte length mismatch",
                });
            }
            let mut bm = Bitmap::new_zeroed(row_count);
            for row in mask.iter_ones() {
                if row >= row_count {
                    break;
                }
                if nulls.as_ref().is_none_or(|nbm| nbm.get(row))
                    && ((body[row / 8] >> (row % 8)) & 1) != 0
                {
                    let _ = bm.set(row, true);
                }
            }
            DecodedFlatColumn::try_new(DecodedFlat::Bool(bm), nulls)
        }
        (Encoding::Plain, PhysicalType::Int8 | PhysicalType::UInt8) => {
            let expected = check_mul(row_count, 1, "plain 1-byte int size overflow")?;
            if body.len() != expected {
                return Err(FormatError::Corrupt {
                    reason: "plain 1-byte int length mismatch",
                });
            }
            let data = match dt {
                PhysicalType::Int8 => {
                    let mut vals = vec![0i8; row_count];
                    for row in mask.iter_ones() {
                        if row >= row_count {
                            break;
                        }
                        if nulls.as_ref().is_none_or(|bm| bm.get(row)) {
                            vals[row] = body[row] as i8;
                        }
                    }
                    DecodedFlat::Int8(vals)
                }
                PhysicalType::UInt8 => {
                    let mut vals = vec![0u8; row_count];
                    for row in mask.iter_ones() {
                        if row >= row_count {
                            break;
                        }
                        if nulls.as_ref().is_none_or(|bm| bm.get(row)) {
                            vals[row] = body[row];
                        }
                    }
                    DecodedFlat::UInt8(vals)
                }
                _ => unreachable!(),
            };
            DecodedFlatColumn::try_new(data, nulls)
        }
        (Encoding::Plain, PhysicalType::Int16 | PhysicalType::UInt16 | PhysicalType::Float16) => {
            let expected = check_mul(row_count, 2, "plain 2-byte scalar size overflow")?;
            if body.len() != expected {
                return Err(FormatError::Corrupt {
                    reason: "plain 2-byte scalar length mismatch",
                });
            }
            let mut vals = vec![0u16; row_count];
            for row in mask.iter_ones() {
                if row >= row_count {
                    break;
                }
                if nulls.as_ref().is_none_or(|bm| bm.get(row)) {
                    let off = row * 2;
                    vals[row] = u16::from_le_bytes([body[off], body[off + 1]]);
                }
            }
            let data = match dt {
                PhysicalType::Int16 => {
                    DecodedFlat::Int16(vals.into_iter().map(|v| v as i16).collect())
                }
                PhysicalType::UInt16 => DecodedFlat::UInt16(vals),
                PhysicalType::Float16 => DecodedFlat::Float16(vals),
                _ => unreachable!(),
            };
            DecodedFlatColumn::try_new(data, nulls)
        }
        (
            Encoding::Plain,
            PhysicalType::Int32
            | PhysicalType::UInt32
            | PhysicalType::Float32
            | PhysicalType::Date32
            | PhysicalType::Time32(_),
        ) => {
            let expected = check_mul(row_count, 4, "plain 4-byte scalar size overflow")?;
            if body.len() != expected {
                return Err(FormatError::Corrupt {
                    reason: "plain 4-byte scalar length mismatch",
                });
            }
            let mut vals = vec![0u32; row_count];
            for row in mask.iter_ones() {
                if row >= row_count {
                    break;
                }
                if nulls.as_ref().is_none_or(|bm| bm.get(row)) {
                    let off = row * 4;
                    vals[row] = u32::from_le_bytes([
                        body[off],
                        body[off + 1],
                        body[off + 2],
                        body[off + 3],
                    ]);
                }
            }
            let data = match dt {
                PhysicalType::Int32 => {
                    DecodedFlat::Int32(vals.into_iter().map(|v| v as i32).collect())
                }
                PhysicalType::UInt32 => DecodedFlat::UInt32(vals),
                PhysicalType::Float32 => {
                    DecodedFlat::Float32(vals.into_iter().map(f32::from_bits).collect())
                }
                PhysicalType::Date32 => {
                    DecodedFlat::Date32(vals.into_iter().map(|v| v as i32).collect())
                }
                PhysicalType::Time32(unit) => DecodedFlat::Time32 {
                    values: vals.into_iter().map(|v| v as i32).collect(),
                    unit: *unit,
                },
                _ => unreachable!(),
            };
            DecodedFlatColumn::try_new(data, nulls)
        }
        (
            Encoding::Plain,
            PhysicalType::Int64
            | PhysicalType::UInt64
            | PhysicalType::Float64
            | PhysicalType::Date64
            | PhysicalType::Time64(_)
            | PhysicalType::Timestamp { .. }
            | PhysicalType::Duration(_),
        ) => {
            let expected = check_mul(row_count, 8, "plain 8-byte scalar size overflow")?;
            if body.len() != expected {
                return Err(FormatError::Corrupt {
                    reason: "plain 8-byte scalar byte length mismatch",
                });
            }
            let mut vals = vec![0u64; row_count];
            for row in mask.iter_ones() {
                if row >= row_count {
                    break;
                }
                if nulls.as_ref().is_none_or(|bm| bm.get(row)) {
                    let off = row * 8;
                    vals[row] = u64::from_le_bytes([
                        body[off],
                        body[off + 1],
                        body[off + 2],
                        body[off + 3],
                        body[off + 4],
                        body[off + 5],
                        body[off + 6],
                        body[off + 7],
                    ]);
                }
            }
            let data = match dt {
                PhysicalType::Int64 => {
                    DecodedFlat::Int64(vals.into_iter().map(|v| v as i64).collect())
                }
                PhysicalType::UInt64 => DecodedFlat::UInt64(vals),
                PhysicalType::Float64 => {
                    DecodedFlat::Float64(vals.into_iter().map(f64::from_bits).collect())
                }
                PhysicalType::Date64 => {
                    DecodedFlat::Date64(vals.into_iter().map(|v| v as i64).collect())
                }
                PhysicalType::Time64(unit) => DecodedFlat::Time64 {
                    values: vals.into_iter().map(|v| v as i64).collect(),
                    unit: *unit,
                },
                PhysicalType::Timestamp { unit, tz } => DecodedFlat::Timestamp {
                    values: vals.into_iter().map(|v| v as i64).collect(),
                    unit: *unit,
                    tz: tz.clone(),
                },
                PhysicalType::Duration(unit) => DecodedFlat::Duration {
                    values: vals.into_iter().map(|v| v as i64).collect(),
                    unit: *unit,
                },
                _ => unreachable!(),
            };
            DecodedFlatColumn::try_new(data, nulls)
        }
        (Encoding::Plain, PhysicalType::Decimal128 { precision, scale }) => {
            let expected = check_mul(row_count, 16, "plain decimal128 size overflow")?;
            if body.len() != expected {
                return Err(FormatError::Corrupt {
                    reason: "plain decimal128 byte length mismatch",
                });
            }
            let mut vals = vec![0i128; row_count];
            for row in mask.iter_ones() {
                if row >= row_count {
                    break;
                }
                if nulls.as_ref().is_none_or(|bm| bm.get(row)) {
                    let off = row * 16;
                    let arr: [u8; 16] =
                        body[off..off + 16]
                            .try_into()
                            .map_err(|_| FormatError::Corrupt {
                                reason: "plain decimal128 slice mismatch",
                            })?;
                    vals[row] = i128::from_le_bytes(arr);
                }
            }
            DecodedFlatColumn::try_new(
                DecodedFlat::Decimal128 {
                    values: vals,
                    precision: *precision,
                    scale: *scale,
                },
                nulls,
            )
        }
        (Encoding::Plain, PhysicalType::Decimal256 { precision, scale }) => {
            let expected = check_mul(row_count, 32, "plain decimal256 size overflow")?;
            if body.len() != expected {
                return Err(FormatError::Corrupt {
                    reason: "plain decimal256 byte length mismatch",
                });
            }
            let mut vals = vec![[0u8; 32]; row_count];
            for row in mask.iter_ones() {
                if row >= row_count {
                    break;
                }
                if nulls.as_ref().is_none_or(|bm| bm.get(row)) {
                    let off = row * 32;
                    vals[row].copy_from_slice(&body[off..off + 32]);
                }
            }
            DecodedFlatColumn::try_new(
                DecodedFlat::Decimal256 {
                    values: vals,
                    precision: *precision,
                    scale: *scale,
                },
                nulls,
            )
        }
        (Encoding::Plain, PhysicalType::Interval) => {
            let expected = check_mul(row_count, 16, "plain interval size overflow")?;
            if body.len() != expected {
                return Err(FormatError::Corrupt {
                    reason: "plain interval byte length mismatch",
                });
            }
            let mut vals = vec![
                Interval {
                    months: 0,
                    days: 0,
                    nanos: 0,
                };
                row_count
            ];
            for row in mask.iter_ones() {
                if row >= row_count {
                    break;
                }
                if nulls.as_ref().is_none_or(|bm| bm.get(row)) {
                    let off = row * 16;
                    vals[row] = Interval {
                        months: i32::from_le_bytes([
                            body[off],
                            body[off + 1],
                            body[off + 2],
                            body[off + 3],
                        ]),
                        days: i32::from_le_bytes([
                            body[off + 4],
                            body[off + 5],
                            body[off + 6],
                            body[off + 7],
                        ]),
                        nanos: i64::from_le_bytes([
                            body[off + 8],
                            body[off + 9],
                            body[off + 10],
                            body[off + 11],
                            body[off + 12],
                            body[off + 13],
                            body[off + 14],
                            body[off + 15],
                        ]),
                    };
                }
            }
            DecodedFlatColumn::try_new(DecodedFlat::Interval(vals), nulls)
        }
        (Encoding::Plain, PhysicalType::FixedSizeBinary(width)) => {
            if *width == 0 || *width > MAX_FIXED_BINARY_WIDTH {
                return Err(FormatError::Corrupt {
                    reason: "invalid FixedSizeBinary width",
                });
            }
            let w = *width as usize;
            let expected = check_mul(row_count, w, "plain FixedSizeBinary size overflow")?;
            if body.len() != expected {
                return Err(FormatError::Corrupt {
                    reason: "plain FixedSizeBinary byte length mismatch",
                });
            }
            let vals = match *width {
                8 => decode_fixed_binary_selected_const::<8>(body, row_count, mask, nulls.as_ref()),
                16 => {
                    decode_fixed_binary_selected_const::<16>(body, row_count, mask, nulls.as_ref())
                }
                _ => {
                    let mut vals = vec![0u8; expected];
                    for row in mask.iter_ones() {
                        if row >= row_count {
                            break;
                        }
                        if nulls.as_ref().is_none_or(|bm| bm.get(row)) {
                            let off = row * w;
                            vals[off..off + w].copy_from_slice(&body[off..off + w]);
                        }
                    }
                    vals
                }
            };
            DecodedFlatColumn::try_new(
                DecodedFlat::FixedSizeBinary(FixedBinaryBuffer::try_new(*width, vals)?),
                nulls,
            )
        }
        (Encoding::Plain, PhysicalType::Utf8) => {
            let (offsets, data_bytes) =
                decode_plain_varlen_selected(body, row_count, mask, nulls.as_ref())?;
            DecodedFlatColumn::try_new(
                DecodedFlat::Utf8Raw(RawUtf8Buffer::from_monotonic_parts(offsets, data_bytes)),
                nulls,
            )
        }
        (Encoding::Plain, PhysicalType::Binary) => {
            let (offsets, data_bytes) =
                decode_plain_varlen_selected(body, row_count, mask, nulls.as_ref())?;
            DecodedFlatColumn::try_new(
                DecodedFlat::Binary(BinaryBuffer::from_monotonic_parts(offsets, data_bytes)),
                nulls,
            )
        }
        (Encoding::Plain, dt) if dt.is_map_utf8() => {
            let data = decode_plain_map_selected(body, row_count, mask)?;
            DecodedFlatColumn::try_new(data, nulls)
        }
        (Encoding::ForBitpack, _) if for_bitpack_u32_spec(dt).is_some() => {
            let (elem_bytes, max_bw) = for_bitpack_u32_spec(dt).unwrap_or((4, 32));
            let (base, bw, packed) = parse_for_u32_header(body, row_count, elem_bytes, max_bw)?;
            let data = decode_for_u32_selected_flat(
                dt,
                row_count,
                mask,
                nulls.as_ref(),
                base,
                bw,
                elem_bytes,
                packed,
            )?;
            DecodedFlatColumn::try_new(data, nulls)
        }
        (Encoding::ForBitpack, _) if is_for_bitpack_u64(dt) => {
            let (base, bw, packed) = parse_for_u64_header(body, row_count)?;
            let data = decode_for_u64_selected_flat(
                dt,
                row_count,
                mask,
                nulls.as_ref(),
                base,
                bw,
                packed,
            )?;
            DecodedFlatColumn::try_new(data, nulls)
        }
        (Encoding::ForBitpack, PhysicalType::Decimal128 { precision, scale }) => {
            let (base, bw, packed) = parse_for_decimal128_header(body, row_count)?;
            let mut vals = vec![0i128; row_count];
            for row in mask.iter_ones() {
                if row >= row_count {
                    break;
                }
                if nulls.as_ref().is_none_or(|bm| bm.get(row)) {
                    let d = unpack_u64_at(packed, row_count, bw, row)?;
                    vals[row] = base.wrapping_add(i128::from(d));
                }
            }
            DecodedFlatColumn::try_new(
                DecodedFlat::Decimal128 {
                    values: vals,
                    precision: *precision,
                    scale: *scale,
                },
                nulls,
            )
        }
        (Encoding::DeltaBitpack, _) if is_delta_bitpack_type(dt) => {
            let hdr = parse_delta_i64_header(body, row_count)?;
            let selected_rows: Vec<usize> =
                mask.iter_ones().take_while(|&r| r < row_count).collect();
            let decoded = delta_decode_i64_indices(
                &hdr.bases,
                hdr.packed,
                row_count,
                hdr.bw,
                hdr.is_zigzag,
                &selected_rows,
            )?;
            let data = delta_i64_to_decoded_flat(
                dt,
                row_count,
                Some(&selected_rows),
                &decoded,
                nulls.as_ref(),
            )?;
            DecodedFlatColumn::try_new(data, nulls)
        }
        (Encoding::Alp, PhysicalType::Float64) => {
            let vals = decode_alp_selected(body, row_count, nulls.as_ref(), mask)?;
            DecodedFlatColumn::try_new(DecodedFlat::Float64(vals), nulls)
        }
        _ => decode_inner_flat(body, encoding, row_count, dt, nulls),
    }
}

/// Decodes a narrow scalar mini-block, decoding only `mask`-selected rows for
/// encodings that support sparse selective decode (`Fsst`, sparse `Plain`, `BitpackBool`,
/// `ForBitpack`, `DeltaBitpack`, and `Alp`).
pub(crate) fn decode_narrow_column_selected(
    raw_body: &[u8],
    entry: &BlockEntry,
    dt: &PhysicalType,
    mask: &Bitmap,
) -> Result<DecodedColumn, FormatError> {
    decode_narrow_column_selected_with_len(raw_body, entry, dt, entry.row_count as usize, mask)
}

pub(crate) fn decode_narrow_column_selected_with_len(
    raw_body: &[u8],
    entry: &BlockEntry,
    dt: &PhysicalType,
    row_count: usize,
    mask: &Bitmap,
) -> Result<DecodedColumn, FormatError> {
    if mask.len() != row_count {
        return Err(FormatError::Corrupt {
            reason: "selection mask length mismatch",
        });
    }
    if entry.encoding == Encoding::ConstNull || entry.encoding == Encoding::Const {
        return decode_const_block_with_len(entry, dt, row_count);
    }
    if row_count == 0 {
        if !raw_body.is_empty() {
            return Err(FormatError::Corrupt {
                reason: "trailing bytes in empty narrow block",
            });
        }
        return Ok(DecodedColumn::Flat(DecodedFlatColumn::empty(dt)));
    }

    if (entry.block_flags & BLOCK_FLAG_PLAIN_SUBCHUNKED) != 0
        && !(entry.encoding == Encoding::Plain
            && matches!(dt, PhysicalType::Utf8 | PhysicalType::Binary))
    {
        return Err(FormatError::Corrupt {
            reason: "BLOCK_FLAG_PLAIN_SUBCHUNKED is only valid for Plain Utf8/Binary",
        });
    }

    if !mask.all_ones() {
        if entry.encoding == Encoding::Sparse {
            return decode_sparse_block_selected(raw_body, row_count, entry.block_flags, dt, mask);
        }

        let selected_count = mask.count_ones();
        let is_plain_map = entry.encoding == Encoding::Plain && dt.is_map_utf8();

        // Zero-allocation all-null & single-row DecodedColumn::Const short-circuit.
        if !matches!(entry.encoding, Encoding::Rle | Encoding::Sparse)
            && !is_plain_map
            && (selected_count <= 1 || selected_count.saturating_mul(16) < row_count)
        {
            let (null_bytes, body) =
                split_optional_null_bytes(raw_body, row_count, entry.block_flags)?;
            let any_valid = if selected_count == 0 {
                false
            } else if let Some(nb) = null_bytes {
                mask.iter_ones()
                    .take_while(|&r| r < row_count)
                    .any(|r| null_bytes_is_valid(Some(nb), r))
            } else {
                true
            };
            if !any_valid {
                validate_inner_take_body(body, entry.encoding, entry.block_flags, dt, row_count)?;
                return Ok(DecodedColumn::Const {
                    value: ScalarValue::Null(dt.clone()),
                    len: row_count,
                });
            }
            if selected_count == 1
                && let Some(only_row) = mask.iter_ones().next()
                && let Some(col) =
                    decode_narrow_column_take_with_len(raw_body, entry, dt, row_count, &[only_row])?
            {
                let scalar = col.get_scalar(0)?;
                return Ok(DecodedColumn::Const {
                    value: scalar,
                    len: row_count,
                });
            }
        }

        if entry.encoding == Encoding::Plain
            && (entry.block_flags & BLOCK_FLAG_PLAIN_SUBCHUNKED) != 0
            && matches!(dt, PhysicalType::Utf8 | PhysicalType::Binary)
        {
            let (nulls, body) = read_optional_nulls(raw_body, row_count, entry.block_flags)?;
            let view = PlainSubchunkedView::parse(body, row_count)?;
            let (offsets, bytes) =
                view.decode_selected(mask, nulls.as_ref(), MAX_BLOCK_RAW_BYTES)?;
            let data = match dt {
                PhysicalType::Utf8 => {
                    DecodedFlat::Utf8Raw(RawUtf8Buffer::from_monotonic_parts(offsets, bytes))
                }
                PhysicalType::Binary => {
                    DecodedFlat::Binary(BinaryBuffer::from_monotonic_parts(offsets, bytes))
                }
                _ => unreachable!(),
            };
            return Ok(DecodedColumn::Flat(DecodedFlatColumn::try_new(
                data, nulls,
            )?));
        }

        if entry.encoding == Encoding::Fsst
            && matches!(dt, PhysicalType::Utf8 | PhysicalType::Binary)
        {
            let (nulls, body) = read_optional_nulls(raw_body, row_count, entry.block_flags)?;
            let subchunked = (entry.block_flags & BLOCK_FLAG_FSST_SUBCHUNKED) != 0;
            let (data, out_nulls) = match dt {
                PhysicalType::Utf8 => {
                    let (u, n) = decode_fsst_utf8_selected_with_flag(
                        body,
                        row_count,
                        mask,
                        nulls.as_ref(),
                        subchunked,
                        MAX_BLOCK_RAW_BYTES,
                    )?;
                    (DecodedFlat::Utf8Raw(u), n)
                }
                PhysicalType::Binary => {
                    let (b, n) = decode_fsst_binary_selected_with_flag(
                        body,
                        row_count,
                        mask,
                        nulls.as_ref(),
                        subchunked,
                        MAX_BLOCK_RAW_BYTES,
                    )?;
                    (DecodedFlat::Binary(b), n)
                }
                _ => unreachable!(),
            };
            return Ok(DecodedColumn::Flat(DecodedFlatColumn::try_new(
                data, out_nulls,
            )?));
        }

        if !matches!(entry.encoding, Encoding::Rle | Encoding::Sparse)
            && selected_count.saturating_mul(16) < row_count
        {
            let (nulls, body) = read_optional_nulls(raw_body, row_count, entry.block_flags)?;
            return Ok(DecodedColumn::Flat(decode_inner_flat_selected(
                body,
                entry.encoding,
                row_count,
                dt,
                nulls,
                mask,
            )?));
        }
    }

    decode_narrow_column_with_len(raw_body, entry, dt, row_count)
}

#[derive(Clone, Copy)]
enum NullRef<'a> {
    None,
    Bytes(&'a [u8]),
    Bitmap(&'a Bitmap),
}

impl<'a> NullRef<'a> {
    #[inline]
    fn is_valid(self, row: usize) -> bool {
        match self {
            Self::None => true,
            Self::Bytes(nb) => null_bytes_is_valid(Some(nb), row),
            Self::Bitmap(bm) => bm.get(row),
        }
    }

    fn check_len(self, row_count: usize) -> Result<(), FormatError> {
        match self {
            Self::None => Ok(()),
            Self::Bytes(nb) if nb.len() == row_count.div_ceil(8) => Ok(()),
            Self::Bitmap(bm) if bm.len() == row_count => Ok(()),
            _ => Err(FormatError::Corrupt {
                reason: "null bitmap length mismatch",
            }),
        }
    }

    fn resolve_bitmap<'b>(
        self,
        has_mixed_nulls: bool,
        row_count: usize,
        owned: &'b mut Option<Bitmap>,
    ) -> Result<Option<&'b Bitmap>, FormatError>
    where
        'a: 'b,
    {
        if !has_mixed_nulls {
            return Ok(None);
        }
        match self {
            Self::None => Ok(None),
            Self::Bitmap(bm) => Ok(Some(bm)),
            Self::Bytes(nb) => {
                *owned = Some(Bitmap::from_bytes(nb, row_count)?);
                Ok(owned.as_ref())
            }
        }
    }
}

enum GatheredNulls {
    AllValid,
    AllNull,
    Mixed(Bitmap),
}

fn gather_nulls(nulls: NullRef<'_>, indices: &[usize]) -> GatheredNulls {
    if matches!(nulls, NullRef::None) || indices.is_empty() {
        return GatheredNulls::AllValid;
    }
    let mut any_valid = false;
    let mut any_null = false;
    for &row in indices {
        if nulls.is_valid(row) {
            any_valid = true;
        } else {
            any_null = true;
        }
        if any_valid && any_null {
            break;
        }
    }
    if !any_valid {
        return GatheredNulls::AllNull;
    }
    if !any_null {
        return GatheredNulls::AllValid;
    }
    let mut out = Bitmap::new_ones(indices.len());
    for (pos, &row) in indices.iter().enumerate() {
        if !nulls.is_valid(row) {
            let _ = out.set(pos, false);
        }
    }
    GatheredNulls::Mixed(out)
}

/// Validates an inner narrow block body's encoding, header, and byte length without decoding values.
pub(crate) fn validate_inner_take_body(
    body: &[u8],
    encoding: Encoding,
    block_flags: u8,
    dt: &PhysicalType,
    row_count: usize,
) -> Result<(), FormatError> {
    let subchunked_fsst = (block_flags & BLOCK_FLAG_FSST_SUBCHUNKED) != 0;
    let subchunked_plain = (block_flags & BLOCK_FLAG_PLAIN_SUBCHUNKED) != 0;
    if subchunked_plain
        && !(encoding == Encoding::Plain && matches!(dt, PhysicalType::Utf8 | PhysicalType::Binary))
    {
        return Err(FormatError::Corrupt {
            reason: "BLOCK_FLAG_PLAIN_SUBCHUNKED is only valid for Plain Utf8/Binary",
        });
    }
    match (encoding, dt) {
        (Encoding::Plain, PhysicalType::Null) => {
            if !body.is_empty() {
                return Err(FormatError::Corrupt {
                    reason: "non-empty Plain Null block",
                });
            }
        }
        (Encoding::BitpackBool | Encoding::Plain, PhysicalType::Bool) => {
            let expected = row_count.div_ceil(8);
            if body.len() != expected {
                return Err(FormatError::Corrupt {
                    reason: "bool block byte length mismatch",
                });
            }
        }
        (Encoding::Plain, _) if plain_fixed_elem_bytes(dt)?.is_some() => {
            let elem_bytes = plain_fixed_elem_bytes(dt)?.unwrap_or(1);
            let expected = check_mul(row_count, elem_bytes, "plain fixed scalar size overflow")?;
            if body.len() != expected {
                return Err(FormatError::Corrupt {
                    reason: "plain fixed scalar byte length mismatch",
                });
            }
        }
        (Encoding::Plain, PhysicalType::Utf8 | PhysicalType::Binary) => {
            if subchunked_plain {
                let _ = PlainSubchunkedView::parse(body, row_count)?;
            } else {
                let offsets_count =
                    row_count
                        .checked_add(1)
                        .ok_or(FormatError::BoundsExceeded {
                            reason: "plain varlen offsets count overflow",
                        })?;
                let offsets_bytes =
                    check_mul(offsets_count, 4, "plain varlen offsets size overflow")?;
                if body.len() < offsets_bytes {
                    return Err(FormatError::Corrupt {
                        reason: "truncated plain varlen offsets",
                    });
                }
                let data_len = body.len() - offsets_bytes;
                if data_len > MAX_BLOCK_RAW_BYTES {
                    return Err(FormatError::BoundsExceeded {
                        reason: "plain varlen data exceeds MAX_BLOCK_RAW_BYTES",
                    });
                }
                let off_raw = &body[..offsets_bytes];
                validate_plain_offsets_raw(off_raw, data_len)?;
            }
        }
        (Encoding::Fsst, PhysicalType::Utf8 | PhysicalType::Binary) => {
            if subchunked_fsst {
                let _ = FsstSubchunkedView::parse(body, row_count)?;
            } else {
                let _ = FsstBlockView::parse(body, row_count)?;
            }
        }
        (Encoding::ForBitpack, _) if for_bitpack_u32_spec(dt).is_some() => {
            let (elem_bytes, max_bw) = for_bitpack_u32_spec(dt).unwrap_or((4, 32));
            let _ = parse_for_u32_header(body, row_count, elem_bytes, max_bw)?;
        }
        (Encoding::ForBitpack, _) if is_for_bitpack_u64(dt) => {
            let _ = parse_for_u64_header(body, row_count)?;
        }
        (Encoding::ForBitpack, PhysicalType::Decimal128 { .. }) => {
            let _ = parse_for_decimal128_header(body, row_count)?;
        }
        (Encoding::DeltaBitpack, _) if is_delta_bitpack_type(dt) => {
            let _ = validate_delta_i64_header(body, row_count)?;
        }
        (Encoding::Alp, PhysicalType::Float64) => {
            validate_alp_body(body, row_count)?;
        }
        _ => {
            return Err(FormatError::Corrupt {
                reason: "incompatible encoding for PhysicalType",
            });
        }
    }
    Ok(())
}

fn decode_inner_body_take(
    body: &[u8],
    encoding: Encoding,
    block_flags: u8,
    row_count: usize,
    nulls: NullRef<'_>,
    dt: &PhysicalType,
    indices: &[usize],
) -> Result<DecodedColumn, FormatError> {
    let subchunked_fsst = (block_flags & BLOCK_FLAG_FSST_SUBCHUNKED) != 0;
    let subchunked_plain = (block_flags & BLOCK_FLAG_PLAIN_SUBCHUNKED) != 0;
    if subchunked_plain
        && !(encoding == Encoding::Plain && matches!(dt, PhysicalType::Utf8 | PhysicalType::Binary))
    {
        return Err(FormatError::Corrupt {
            reason: "BLOCK_FLAG_PLAIN_SUBCHUNKED is only valid for Plain Utf8/Binary",
        });
    }
    if indices.is_empty() {
        validate_inner_take_body(body, encoding, block_flags, dt, row_count)?;
        return Ok(DecodedColumn::Flat(DecodedFlatColumn::empty(dt)));
    }
    check_block_row_bytes(
        indices.len(),
        dt,
        "narrow take indices exceed MAX_BLOCK_RAW_BYTES",
    )?;

    let compact_nulls = match gather_nulls(nulls, indices) {
        GatheredNulls::AllNull => {
            validate_inner_take_body(body, encoding, block_flags, dt, row_count)?;
            return Ok(DecodedColumn::Const {
                value: ScalarValue::Null(dt.clone()),
                len: indices.len(),
            });
        }
        GatheredNulls::AllValid => None,
        GatheredNulls::Mixed(bm) => Some(bm),
    };
    let has_mixed_nulls = compact_nulls.is_some();
    let mut owned_full_nulls: Option<Bitmap> = None;

    let data = match (encoding, dt) {
        (Encoding::Plain, PhysicalType::Null) => {
            if !body.is_empty() {
                return Err(FormatError::Corrupt {
                    reason: "non-empty Plain Null block",
                });
            }
            DecodedFlat::Null(indices.len())
        }
        (Encoding::BitpackBool | Encoding::Plain, PhysicalType::Bool) => {
            let expected = row_count.div_ceil(8);
            if body.len() != expected {
                return Err(FormatError::Corrupt {
                    reason: "bool block byte length mismatch",
                });
            }
            let mut bm = Bitmap::new_zeroed(indices.len());
            for (pos, &row) in indices.iter().enumerate() {
                if (!has_mixed_nulls || nulls.is_valid(row))
                    && ((body[row / 8] >> (row % 8)) & 1) != 0
                {
                    let _ = bm.set(pos, true);
                }
            }
            DecodedFlat::Bool(bm)
        }
        (Encoding::Plain, PhysicalType::Int8 | PhysicalType::UInt8) => {
            let expected = check_mul(row_count, 1, "plain 1-byte int size overflow")?;
            if body.len() != expected {
                return Err(FormatError::Corrupt {
                    reason: "plain 1-byte int length mismatch",
                });
            }
            match dt {
                PhysicalType::Int8 => {
                    let mut vals = Vec::with_capacity(indices.len());
                    for &row in indices {
                        if has_mixed_nulls && !nulls.is_valid(row) {
                            vals.push(0);
                        } else {
                            vals.push(body[row] as i8);
                        }
                    }
                    DecodedFlat::Int8(vals)
                }
                PhysicalType::UInt8 => {
                    let mut vals = Vec::with_capacity(indices.len());
                    for &row in indices {
                        if has_mixed_nulls && !nulls.is_valid(row) {
                            vals.push(0);
                        } else {
                            vals.push(body[row]);
                        }
                    }
                    DecodedFlat::UInt8(vals)
                }
                _ => unreachable!(),
            }
        }
        (Encoding::Plain, PhysicalType::Int16 | PhysicalType::UInt16 | PhysicalType::Float16) => {
            let expected = check_mul(row_count, 2, "plain 2-byte scalar size overflow")?;
            if body.len() != expected {
                return Err(FormatError::Corrupt {
                    reason: "plain 2-byte scalar length mismatch",
                });
            }
            let mut vals = Vec::with_capacity(indices.len());
            for &row in indices {
                if has_mixed_nulls && !nulls.is_valid(row) {
                    vals.push(0u16);
                } else {
                    let off = row * 2;
                    vals.push(u16::from_le_bytes([body[off], body[off + 1]]));
                }
            }
            match dt {
                PhysicalType::Int16 => {
                    DecodedFlat::Int16(vals.into_iter().map(|v| v as i16).collect())
                }
                PhysicalType::UInt16 => DecodedFlat::UInt16(vals),
                PhysicalType::Float16 => DecodedFlat::Float16(vals),
                _ => unreachable!(),
            }
        }
        (
            Encoding::Plain,
            PhysicalType::Int32
            | PhysicalType::UInt32
            | PhysicalType::Float32
            | PhysicalType::Date32
            | PhysicalType::Time32(_),
        ) => {
            let expected = check_mul(row_count, 4, "plain 4-byte scalar size overflow")?;
            if body.len() != expected {
                return Err(FormatError::Corrupt {
                    reason: "plain 4-byte scalar length mismatch",
                });
            }
            let mut vals = Vec::with_capacity(indices.len());
            for &row in indices {
                if has_mixed_nulls && !nulls.is_valid(row) {
                    vals.push(0u32);
                } else {
                    let off = row * 4;
                    vals.push(u32::from_le_bytes([
                        body[off],
                        body[off + 1],
                        body[off + 2],
                        body[off + 3],
                    ]));
                }
            }
            u32_bits_to_decoded_flat_owned(dt, vals)?
        }
        (
            Encoding::Plain,
            PhysicalType::Int64
            | PhysicalType::UInt64
            | PhysicalType::Float64
            | PhysicalType::Date64
            | PhysicalType::Time64(_)
            | PhysicalType::Timestamp { .. }
            | PhysicalType::Duration(_),
        ) => {
            let expected = check_mul(row_count, 8, "plain 8-byte scalar size overflow")?;
            if body.len() != expected {
                return Err(FormatError::Corrupt {
                    reason: "plain 8-byte scalar byte length mismatch",
                });
            }
            let mut vals = Vec::with_capacity(indices.len());
            for &row in indices {
                if has_mixed_nulls && !nulls.is_valid(row) {
                    vals.push(0u64);
                } else {
                    let off = row * 8;
                    vals.push(u64::from_le_bytes([
                        body[off],
                        body[off + 1],
                        body[off + 2],
                        body[off + 3],
                        body[off + 4],
                        body[off + 5],
                        body[off + 6],
                        body[off + 7],
                    ]));
                }
            }
            u64_bits_to_decoded_flat_owned(dt, vals)?
        }
        (Encoding::Plain, PhysicalType::Decimal128 { precision, scale }) => {
            let expected = check_mul(row_count, 16, "plain decimal128 size overflow")?;
            if body.len() != expected {
                return Err(FormatError::Corrupt {
                    reason: "plain decimal128 byte length mismatch",
                });
            }
            let mut vals = Vec::with_capacity(indices.len());
            for &row in indices {
                if has_mixed_nulls && !nulls.is_valid(row) {
                    vals.push(0);
                } else {
                    let off = row * 16;
                    let arr: [u8; 16] =
                        body[off..off + 16]
                            .try_into()
                            .map_err(|_| FormatError::Corrupt {
                                reason: "plain decimal128 slice mismatch",
                            })?;
                    vals.push(i128::from_le_bytes(arr));
                }
            }
            DecodedFlat::Decimal128 {
                values: vals,
                precision: *precision,
                scale: *scale,
            }
        }
        (Encoding::Plain, PhysicalType::Decimal256 { precision, scale }) => {
            let expected = check_mul(row_count, 32, "plain decimal256 size overflow")?;
            if body.len() != expected {
                return Err(FormatError::Corrupt {
                    reason: "plain decimal256 byte length mismatch",
                });
            }
            let mut vals = Vec::with_capacity(indices.len());
            for &row in indices {
                if has_mixed_nulls && !nulls.is_valid(row) {
                    vals.push([0u8; 32]);
                } else {
                    let off = row * 32;
                    let arr: [u8; 32] =
                        body[off..off + 32]
                            .try_into()
                            .map_err(|_| FormatError::Corrupt {
                                reason: "plain decimal256 slice mismatch",
                            })?;
                    vals.push(arr);
                }
            }
            DecodedFlat::Decimal256 {
                values: vals,
                precision: *precision,
                scale: *scale,
            }
        }
        (Encoding::Plain, PhysicalType::Interval) => {
            let expected = check_mul(row_count, 16, "plain interval size overflow")?;
            if body.len() != expected {
                return Err(FormatError::Corrupt {
                    reason: "plain interval byte length mismatch",
                });
            }
            let mut vals = Vec::with_capacity(indices.len());
            for &row in indices {
                if has_mixed_nulls && !nulls.is_valid(row) {
                    vals.push(Interval {
                        months: 0,
                        days: 0,
                        nanos: 0,
                    });
                } else {
                    let off = row * 16;
                    vals.push(Interval {
                        months: i32::from_le_bytes([
                            body[off],
                            body[off + 1],
                            body[off + 2],
                            body[off + 3],
                        ]),
                        days: i32::from_le_bytes([
                            body[off + 4],
                            body[off + 5],
                            body[off + 6],
                            body[off + 7],
                        ]),
                        nanos: i64::from_le_bytes([
                            body[off + 8],
                            body[off + 9],
                            body[off + 10],
                            body[off + 11],
                            body[off + 12],
                            body[off + 13],
                            body[off + 14],
                            body[off + 15],
                        ]),
                    });
                }
            }
            DecodedFlat::Interval(vals)
        }
        (Encoding::Plain, PhysicalType::FixedSizeBinary(width)) => {
            if *width == 0 || *width > MAX_FIXED_BINARY_WIDTH {
                return Err(FormatError::Corrupt {
                    reason: "invalid FixedSizeBinary width",
                });
            }
            let w = *width as usize;
            let expected = check_mul(row_count, w, "plain FixedSizeBinary size overflow")?;
            if body.len() != expected {
                return Err(FormatError::Corrupt {
                    reason: "plain FixedSizeBinary byte length mismatch",
                });
            }
            let out_bytes = check_mul(
                indices.len(),
                w,
                "plain FixedSizeBinary take output exceeds MAX_BLOCK_RAW_BYTES",
            )?;
            let vals = match *width {
                8 => decode_fixed_binary_take_const::<8>(body, indices, has_mixed_nulls, nulls),
                16 => decode_fixed_binary_take_const::<16>(body, indices, has_mixed_nulls, nulls),
                _ => {
                    let mut vals = vec![0u8; out_bytes];
                    for (pos, &row) in indices.iter().enumerate() {
                        if !has_mixed_nulls || nulls.is_valid(row) {
                            let src_off = row * w;
                            let dst_off = pos * w;
                            vals[dst_off..dst_off + w].copy_from_slice(&body[src_off..src_off + w]);
                        }
                    }
                    vals
                }
            };
            DecodedFlat::FixedSizeBinary(FixedBinaryBuffer::try_new(*width, vals)?)
        }
        (Encoding::Plain, PhysicalType::Utf8) => {
            let active_nulls = if has_mixed_nulls {
                nulls
            } else {
                NullRef::None
            };
            let (offsets, bytes) = if subchunked_plain {
                PlainSubchunkedView::parse(body, row_count)?.decode_take(indices, active_nulls)?
            } else {
                decode_plain_varlen_take(body, row_count, indices, active_nulls)?
            };
            DecodedFlat::Utf8Raw(RawUtf8Buffer::from_monotonic_parts(offsets, bytes))
        }
        (Encoding::Plain, PhysicalType::Binary) => {
            let active_nulls = if has_mixed_nulls {
                nulls
            } else {
                NullRef::None
            };
            let (offsets, bytes) = if subchunked_plain {
                PlainSubchunkedView::parse(body, row_count)?.decode_take(indices, active_nulls)?
            } else {
                decode_plain_varlen_take(body, row_count, indices, active_nulls)?
            };
            DecodedFlat::Binary(BinaryBuffer::from_monotonic_parts(offsets, bytes))
        }
        (Encoding::Fsst, PhysicalType::Utf8) => {
            let full_nulls =
                nulls.resolve_bitmap(has_mixed_nulls, row_count, &mut owned_full_nulls)?;
            let (u, fsst_nulls) =
                decode_fsst_utf8_take(body, row_count, indices, full_nulls, subchunked_fsst)?;
            return Ok(DecodedColumn::Flat(DecodedFlatColumn::try_new(
                DecodedFlat::Utf8Raw(u),
                fsst_nulls,
            )?));
        }
        (Encoding::Fsst, PhysicalType::Binary) => {
            let full_nulls =
                nulls.resolve_bitmap(has_mixed_nulls, row_count, &mut owned_full_nulls)?;
            let (b, fsst_nulls) =
                decode_fsst_binary_take(body, row_count, indices, full_nulls, subchunked_fsst)?;
            return Ok(DecodedColumn::Flat(DecodedFlatColumn::try_new(
                DecodedFlat::Binary(b),
                fsst_nulls,
            )?));
        }
        (Encoding::Alp, PhysicalType::Float64) => {
            let full_nulls =
                nulls.resolve_bitmap(has_mixed_nulls, row_count, &mut owned_full_nulls)?;
            let vals = decode_alp_take(body, row_count, full_nulls, indices)?;
            DecodedFlat::Float64(vals)
        }
        (Encoding::ForBitpack, _) if for_bitpack_u32_spec(dt).is_some() => {
            let (elem_bytes, max_bw) = for_bitpack_u32_spec(dt).unwrap_or((4, 32));
            let vals = if indices.len().saturating_mul(16) < row_count {
                let (base, bw, packed) = parse_for_u32_header(body, row_count, elem_bytes, max_bw)?;
                let mut out = Vec::with_capacity(indices.len());
                for &row in indices {
                    if has_mixed_nulls && !nulls.is_valid(row) {
                        out.push(0);
                    } else {
                        let d = unpack_u32_at(packed, row_count, bw, row)?;
                        out.push(for_u32_apply(base, d, elem_bytes));
                    }
                }
                out
            } else {
                let full_nulls =
                    nulls.resolve_bitmap(has_mixed_nulls, row_count, &mut owned_full_nulls)?;
                let all = decode_for_u32_body(body, row_count, elem_bytes, max_bw, full_nulls)?;
                indices.iter().map(|&r| all[r]).collect()
            };
            u32_bits_to_decoded_flat_owned(dt, vals)?
        }
        (Encoding::ForBitpack, _) if is_for_bitpack_u64(dt) => {
            let vals = if indices.len().saturating_mul(16) < row_count {
                let (base, bw, packed) = parse_for_u64_header(body, row_count)?;
                let mut out = Vec::with_capacity(indices.len());
                for &row in indices {
                    if has_mixed_nulls && !nulls.is_valid(row) {
                        out.push(0);
                    } else {
                        let d = unpack_u64_at(packed, row_count, bw, row)?;
                        out.push(base.wrapping_add(d));
                    }
                }
                out
            } else {
                let full_nulls =
                    nulls.resolve_bitmap(has_mixed_nulls, row_count, &mut owned_full_nulls)?;
                let all = decode_for_u64_body(body, row_count, full_nulls)?;
                indices.iter().map(|&r| all[r]).collect()
            };
            u64_bits_to_decoded_flat_owned(dt, vals)?
        }
        (Encoding::ForBitpack, PhysicalType::Decimal128 { precision, scale }) => {
            let vals = if indices.len().saturating_mul(16) < row_count {
                let (base, bw, packed) = parse_for_decimal128_header(body, row_count)?;
                let mut out = Vec::with_capacity(indices.len());
                for &row in indices {
                    if has_mixed_nulls && !nulls.is_valid(row) {
                        out.push(0);
                    } else {
                        let d = unpack_u64_at(packed, row_count, bw, row)?;
                        out.push(base.wrapping_add(i128::from(d)));
                    }
                }
                out
            } else {
                let full_nulls =
                    nulls.resolve_bitmap(has_mixed_nulls, row_count, &mut owned_full_nulls)?;
                let all = decode_for_decimal128_body(body, row_count, full_nulls)?;
                indices.iter().map(|&r| all[r]).collect()
            };
            DecodedFlat::Decimal128 {
                values: vals,
                precision: *precision,
                scale: *scale,
            }
        }
        (Encoding::DeltaBitpack, _) if is_delta_bitpack_type(dt) => {
            let decoded_i64 = if indices.len().saturating_mul(16) < row_count {
                let hdr = parse_delta_i64_header(body, row_count)?;
                let mut vals = delta_decode_i64_indices(
                    &hdr.bases,
                    hdr.packed,
                    row_count,
                    hdr.bw,
                    hdr.is_zigzag,
                    indices,
                )?;
                if has_mixed_nulls {
                    for (&row, slot) in indices.iter().zip(vals.iter_mut()) {
                        if !nulls.is_valid(row) {
                            *slot = 0;
                        }
                    }
                }
                vals
            } else {
                let full_nulls =
                    nulls.resolve_bitmap(has_mixed_nulls, row_count, &mut owned_full_nulls)?;
                let all = decode_delta_i64_body(body, row_count, full_nulls)?;
                indices.iter().map(|&r| all[r]).collect()
            };
            delta_i64_to_decoded_flat_owned(dt, decoded_i64)?
        }
        _ => {
            return Err(FormatError::Corrupt {
                reason: "incompatible encoding for PhysicalType",
            });
        }
    };

    Ok(DecodedColumn::Flat(DecodedFlatColumn::try_new(
        data,
        compact_nulls,
    )?))
}

/// Decodes only `run_indices` from an RLE inner value payload without unpacking untouched runs.
pub(crate) fn decode_inner_take(
    body: &[u8],
    inner_enc: Encoding,
    num_runs: usize,
    run_nulls: Option<&Bitmap>,
    dt: &PhysicalType,
    run_indices: &[usize],
) -> Result<DecodedColumn, FormatError> {
    let null_ref = match run_nulls {
        Some(bm) => NullRef::Bitmap(bm),
        None => NullRef::None,
    };
    decode_inner_body_take(body, inner_enc, 0, num_runs, null_ref, dt, run_indices)
}

/// Decodes only `indices` of an `Encoding::Rle` mini-block directly into a compact
/// `indices.len()`-row [`DecodedColumn`], bypassing `Bitmap`/`DecodedRleColumn`/budget allocation.
pub(crate) fn decode_rle_block_take_with_len(
    raw_body: &[u8],
    entry: &BlockEntry,
    dt: &PhysicalType,
    row_count: usize,
    indices: &[usize],
) -> Result<DecodedColumn, FormatError> {
    check_block_row_bytes(
        indices.len(),
        dt,
        "narrow take indices exceed MAX_BLOCK_RAW_BYTES",
    )?;
    for &row in indices {
        if row >= row_count {
            return Err(FormatError::Corrupt {
                reason: "narrow take index out of bounds",
            });
        }
    }
    if row_count == 0 {
        if !raw_body.is_empty() {
            return Err(FormatError::Corrupt {
                reason: "trailing bytes in empty narrow block",
            });
        }
        return Ok(DecodedColumn::Flat(DecodedFlatColumn::empty(dt)));
    }

    let hdr = parse_rle_header(raw_body, row_count, entry.block_flags)?;
    let mut run_indices = Vec::with_capacity(indices.len());
    let mut run_idx = 0usize;
    let mut run_start = 0usize;
    for &row in indices {
        if row < run_start {
            run_idx = hdr.run_ends.partition_point(|&e| (e as usize) <= row);
        } else {
            while (hdr.run_ends[run_idx] as usize) <= row {
                run_idx += 1;
            }
        }
        run_start = if run_idx == 0 {
            0
        } else {
            hdr.run_ends[run_idx - 1] as usize
        };
        run_indices.push(run_idx);
    }

    decode_inner_take(
        hdr.inner_body,
        hdr.inner_enc,
        hdr.num_runs,
        hdr.run_nulls.as_ref(),
        dt,
        &run_indices,
    )
}

/// Decodes only `indices` of a narrow scalar mini-block directly into a compact
/// `indices.len()`-row [`DecodedColumn`], returning `Ok(None)` when the encoding/type should
/// fall back to `decode_mini_block_selected` + `DecodedColumn::take`.
pub(crate) fn decode_narrow_column_take(
    raw_body: &[u8],
    entry: &BlockEntry,
    dt: &PhysicalType,
    indices: &[usize],
) -> Result<Option<DecodedColumn>, FormatError> {
    decode_narrow_column_take_with_len(raw_body, entry, dt, entry.row_count as usize, indices)
}

pub(crate) fn decode_narrow_column_take_with_len(
    raw_body: &[u8],
    entry: &BlockEntry,
    dt: &PhysicalType,
    row_count: usize,
    indices: &[usize],
) -> Result<Option<DecodedColumn>, FormatError> {
    check_block_row_bytes(
        indices.len(),
        dt,
        "narrow take indices exceed MAX_BLOCK_RAW_BYTES",
    )?;
    for &row in indices {
        if row >= row_count {
            return Err(FormatError::Corrupt {
                reason: "narrow take index out of bounds",
            });
        }
    }

    if entry.encoding == Encoding::ConstNull || entry.encoding == Encoding::Const {
        let col = decode_const_block_with_len(entry, dt, row_count)?;
        return match col {
            DecodedColumn::Const { value, .. } => Ok(Some(DecodedColumn::Const {
                value,
                len: indices.len(),
            })),
            other => Ok(Some(other)),
        };
    }

    if row_count == 0 {
        if !raw_body.is_empty() {
            return Err(FormatError::Corrupt {
                reason: "trailing bytes in empty narrow block",
            });
        }
        return Ok(Some(DecodedColumn::Flat(DecodedFlatColumn::empty(dt))));
    }

    if entry.encoding == Encoding::Rle {
        return decode_rle_block_take_with_len(raw_body, entry, dt, row_count, indices).map(Some);
    }
    if entry.encoding == Encoding::Sparse {
        return decode_sparse_block_take_with_len(
            raw_body,
            row_count,
            entry.block_flags,
            dt,
            indices,
        )
        .map(Some);
    }

    if (entry.block_flags & BLOCK_FLAG_PLAIN_SUBCHUNKED) != 0
        && !(entry.encoding == Encoding::Plain
            && matches!(dt, PhysicalType::Utf8 | PhysicalType::Binary))
    {
        return Err(FormatError::Corrupt {
            reason: "BLOCK_FLAG_PLAIN_SUBCHUNKED is only valid for Plain Utf8/Binary",
        });
    }

    if entry.encoding == Encoding::Plain && dt.is_map_utf8() {
        return Ok(None);
    }

    let (null_bytes, body) = split_optional_null_bytes(raw_body, row_count, entry.block_flags)?;
    let null_ref = match null_bytes {
        Some(nb) => NullRef::Bytes(nb),
        None => NullRef::None,
    };
    decode_inner_body_take(
        body,
        entry.encoding,
        entry.block_flags,
        row_count,
        null_ref,
        dt,
        indices,
    )
    .map(Some)
}

/// Decodes a narrow scalar mini-block (`ConstNull`, `Const`, `Rle`, `Sparse`, `ForBitpack`,
/// `DeltaBitpack`, `Alp`, `Fsst`, `BitpackBool`, `Plain`).
pub(crate) fn decode_narrow_column(
    raw_body: &[u8],
    entry: &BlockEntry,
    dt: &PhysicalType,
) -> Result<DecodedColumn, FormatError> {
    decode_narrow_column_with_len(raw_body, entry, dt, entry.row_count as usize)
}

/// Decodes a narrow scalar mini-block (`ConstNull`, `Const`, `Rle`, `Sparse`, `ForBitpack`,
/// `DeltaBitpack`, `Alp`, `Fsst`, `BitpackBool`, `Plain`) with an explicit `row_count: usize`.
pub(crate) fn decode_narrow_column_with_len(
    raw_body: &[u8],
    entry: &BlockEntry,
    dt: &PhysicalType,
    row_count: usize,
) -> Result<DecodedColumn, FormatError> {
    if (entry.block_flags & BLOCK_FLAG_PLAIN_SUBCHUNKED) != 0
        && !(entry.encoding == Encoding::Plain
            && matches!(dt, PhysicalType::Utf8 | PhysicalType::Binary))
    {
        return Err(FormatError::Corrupt {
            reason: "BLOCK_FLAG_PLAIN_SUBCHUNKED is only valid for Plain Utf8/Binary",
        });
    }
    if entry.encoding == Encoding::ConstNull || entry.encoding == Encoding::Const {
        return decode_const_block_with_len(entry, dt, row_count);
    }

    if row_count == 0 {
        if !raw_body.is_empty() {
            return Err(FormatError::Corrupt {
                reason: "trailing bytes in empty narrow block",
            });
        }
        return Ok(DecodedColumn::Flat(DecodedFlatColumn::empty(dt)));
    }

    if entry.encoding == Encoding::Rle {
        return decode_rle_block(raw_body, row_count, entry.block_flags, dt);
    }
    if entry.encoding == Encoding::Sparse {
        return decode_sparse_block(raw_body, row_count, entry.block_flags, dt);
    }

    let (nulls, body) = read_optional_nulls(raw_body, row_count, entry.block_flags)?;
    if entry.encoding == Encoding::Plain && (entry.block_flags & BLOCK_FLAG_PLAIN_SUBCHUNKED) != 0 {
        let view = PlainSubchunkedView::parse(body, row_count)?;
        let (offsets, bytes) = view.decode_all(MAX_BLOCK_RAW_BYTES)?;
        let data = match dt {
            PhysicalType::Utf8 => {
                DecodedFlat::Utf8Raw(RawUtf8Buffer::from_monotonic_parts(offsets, bytes))
            }
            PhysicalType::Binary => {
                DecodedFlat::Binary(BinaryBuffer::from_monotonic_parts(offsets, bytes))
            }
            _ => {
                return Err(FormatError::Corrupt {
                    reason: "incompatible encoding for PhysicalType",
                });
            }
        };
        return Ok(DecodedColumn::Flat(DecodedFlatColumn::try_new(
            data, nulls,
        )?));
    }
    if entry.encoding == Encoding::Fsst && (entry.block_flags & BLOCK_FLAG_FSST_SUBCHUNKED) != 0 {
        let data = match dt {
            PhysicalType::Utf8 => DecodedFlat::Utf8Raw(decode_fsst_utf8_subchunked(
                body,
                row_count,
                MAX_BLOCK_RAW_BYTES,
            )?),
            PhysicalType::Binary => DecodedFlat::Binary(decode_fsst_binary_subchunked(
                body,
                row_count,
                MAX_BLOCK_RAW_BYTES,
            )?),
            _ => {
                return Err(FormatError::Corrupt {
                    reason: "incompatible encoding for PhysicalType",
                });
            }
        };
        return Ok(DecodedColumn::Flat(DecodedFlatColumn::try_new(
            data, nulls,
        )?));
    }
    let flat = decode_inner_flat(body, entry.encoding, row_count, dt, nulls)?;
    Ok(DecodedColumn::Flat(flat))
}

pub(crate) struct ParsedRleHeader<'a> {
    pub num_runs: usize,
    pub run_nulls: Option<Bitmap>,
    pub run_ends: Vec<u32>,
    pub inner_enc: Encoding,
    pub inner_body: &'a [u8],
}

pub(crate) fn parse_rle_header(
    raw_body: &[u8],
    row_count: usize,
    block_flags: u8,
) -> Result<ParsedRleHeader<'_>, FormatError> {
    if raw_body.len() < 4 {
        return Err(FormatError::Corrupt {
            reason: "truncated Rle num_runs",
        });
    }
    let num_runs =
        u32::from_le_bytes([raw_body[0], raw_body[1], raw_body[2], raw_body[3]]) as usize;
    if num_runs == 0 || num_runs > row_count {
        return Err(FormatError::Corrupt {
            reason: "invalid Rle num_runs",
        });
    }
    check_mul(num_runs, 4, "Rle num_runs exceeds MAX_BLOCK_RAW_BYTES")?;
    let (run_nulls, after_nulls) = read_optional_nulls(&raw_body[4..], num_runs, block_flags)?;
    let Some(&re_bw) = after_nulls.first() else {
        return Err(FormatError::Corrupt {
            reason: "truncated Rle run_ends bit_width",
        });
    };
    if re_bw > 32 {
        return Err(FormatError::Corrupt {
            reason: "invalid Rle run_ends bit_width",
        });
    }
    let re_bytes = packed_bytes_len(num_runs, re_bw)?;
    if after_nulls.len() < 1 + re_bytes + 1 {
        return Err(FormatError::Corrupt {
            reason: "truncated Rle body",
        });
    }
    let mut run_ends = Vec::with_capacity(num_runs);
    unpack_u32(
        &after_nulls[1..1 + re_bytes],
        num_runs,
        re_bw,
        &mut run_ends,
    )?;
    let mut prev = 0u32;
    for &end in &run_ends {
        if end <= prev || (end as usize) > row_count {
            return Err(FormatError::Corrupt {
                reason: "invalid Rle run_ends monotonicity",
            });
        }
        prev = end;
    }
    if prev as usize != row_count {
        return Err(FormatError::Corrupt {
            reason: "Rle run_ends do not sum to row_count",
        });
    }

    let inner_enc = Encoding::from_u8(after_nulls[1 + re_bytes])?;
    let inner_body = &after_nulls[1 + re_bytes + 1..];
    Ok(ParsedRleHeader {
        num_runs,
        run_nulls,
        run_ends,
        inner_enc,
        inner_body,
    })
}

pub(crate) fn decode_rle_block(
    raw_body: &[u8],
    row_count: usize,
    block_flags: u8,
    dt: &PhysicalType,
) -> Result<DecodedColumn, FormatError> {
    check_block_row_bytes(
        row_count,
        dt,
        "Rle block logical bytes exceed MAX_BLOCK_RAW_BYTES",
    )?;
    let hdr = parse_rle_header(raw_body, row_count, block_flags)?;
    let run_values = decode_inner_flat(
        hdr.inner_body,
        hdr.inner_enc,
        hdr.num_runs,
        dt,
        hdr.run_nulls,
    )?;
    let rle = DecodedRleColumn::try_new(std::sync::Arc::new(run_values), hdr.run_ends)?;
    if rle.logical_materialized_bytes()? > MAX_BLOCK_RAW_BYTES {
        return Err(FormatError::BoundsExceeded {
            reason: "Rle block logical bytes exceed MAX_BLOCK_RAW_BYTES",
        });
    }
    Ok(DecodedColumn::Rle(rle))
}

pub(crate) fn decode_inner_flat(
    body: &[u8],
    encoding: Encoding,
    row_count: usize,
    dt: &PhysicalType,
    nulls: Option<Bitmap>,
) -> Result<DecodedFlatColumn, FormatError> {
    let data = decode_inner_data(body, encoding, row_count, dt, nulls.as_ref())?;
    DecodedFlatColumn::try_new(data, nulls)
}

pub(crate) fn decode_inner_data(
    body: &[u8],
    encoding: Encoding,
    row_count: usize,
    dt: &PhysicalType,
    nulls: Option<&Bitmap>,
) -> Result<DecodedFlat, FormatError> {
    let data = match (encoding, dt) {
        (Encoding::BitpackBool | Encoding::Plain, PhysicalType::Bool) => {
            let expected = row_count.div_ceil(8);
            if body.len() != expected {
                return Err(FormatError::Corrupt {
                    reason: "bool block byte length mismatch",
                });
            }
            let mut bm = Bitmap::from_bytes(body, row_count)?;
            if let Some(nbm) = nulls {
                for i in 0..row_count {
                    if !nbm.get(i) {
                        let _ = bm.set(i, false);
                    }
                }
            }
            DecodedFlat::Bool(bm)
        }
        (Encoding::ForBitpack, _) if for_bitpack_u32_spec(dt).is_some() => {
            let (elem_bytes, max_bw) = for_bitpack_u32_spec(dt).unwrap_or((4, 32));
            let vals = decode_for_u32_body(body, row_count, elem_bytes, max_bw, nulls)?;
            u32_bits_to_decoded_flat_owned(dt, vals)?
        }
        (Encoding::ForBitpack, _) if is_for_bitpack_u64(dt) => {
            let vals = decode_for_u64_body(body, row_count, nulls)?;
            u64_bits_to_decoded_flat_owned(dt, vals)?
        }
        (Encoding::ForBitpack, PhysicalType::Decimal128 { precision, scale }) => {
            let vals = decode_for_decimal128_body(body, row_count, nulls)?;
            DecodedFlat::Decimal128 {
                values: vals,
                precision: *precision,
                scale: *scale,
            }
        }
        (Encoding::DeltaBitpack, _) if is_delta_bitpack_type(dt) => {
            let vals = decode_delta_i64_body(body, row_count, nulls)?;
            delta_i64_to_decoded_flat_owned(dt, vals)?
        }
        (Encoding::Alp, PhysicalType::Float64) => {
            let vals = decode_alp_body(body, row_count, nulls)?;
            DecodedFlat::Float64(vals)
        }
        (Encoding::Fsst, PhysicalType::Utf8) => {
            let u = decode_fsst_utf8(body, row_count)?;
            DecodedFlat::Utf8Raw(u)
        }
        (Encoding::Fsst, PhysicalType::Binary) => {
            let b = decode_fsst_binary(body, row_count)?;
            DecodedFlat::Binary(b)
        }
        (Encoding::Plain, PhysicalType::Null) => {
            if !body.is_empty() {
                return Err(FormatError::Corrupt {
                    reason: "non-empty Plain Null block",
                });
            }
            DecodedFlat::Null(row_count)
        }
        (Encoding::Plain, PhysicalType::Int8) => {
            let expected = check_mul(row_count, 1, "plain i8 size overflow")?;
            if body.len() != expected {
                return Err(FormatError::Corrupt {
                    reason: "plain i8 byte length mismatch",
                });
            }
            DecodedFlat::Int8(body.iter().map(|&b| b as i8).collect())
        }
        (Encoding::Plain, PhysicalType::UInt8) => {
            let expected = check_mul(row_count, 1, "plain u8 size overflow")?;
            if body.len() != expected {
                return Err(FormatError::Corrupt {
                    reason: "plain u8 byte length mismatch",
                });
            }
            DecodedFlat::UInt8(body.to_vec())
        }
        (Encoding::Plain, PhysicalType::Int16 | PhysicalType::UInt16 | PhysicalType::Float16) => {
            let expected = check_mul(row_count, 2, "plain 2-byte scalar size overflow")?;
            if body.len() != expected {
                return Err(FormatError::Corrupt {
                    reason: "plain 2-byte scalar byte length mismatch",
                });
            }
            let mut vals = Vec::with_capacity(row_count);
            for &chunk in body.as_chunks::<2>().0 {
                vals.push(u16::from_le_bytes(chunk));
            }
            match dt {
                PhysicalType::Int16 => {
                    DecodedFlat::Int16(vals.into_iter().map(|v| v as i16).collect())
                }
                PhysicalType::UInt16 => DecodedFlat::UInt16(vals),
                PhysicalType::Float16 => DecodedFlat::Float16(vals),
                _ => unreachable!(),
            }
        }
        (
            Encoding::Plain,
            PhysicalType::Int32
            | PhysicalType::UInt32
            | PhysicalType::Float32
            | PhysicalType::Date32
            | PhysicalType::Time32(_),
        ) => {
            let expected = check_mul(row_count, 4, "plain 4-byte scalar size overflow")?;
            if body.len() != expected {
                return Err(FormatError::Corrupt {
                    reason: "plain 4-byte scalar byte length mismatch",
                });
            }
            let mut vals = Vec::with_capacity(row_count);
            for &chunk in body.as_chunks::<4>().0 {
                vals.push(u32::from_le_bytes(chunk));
            }
            u32_bits_to_decoded_flat_owned(dt, vals)?
        }
        (
            Encoding::Plain,
            PhysicalType::Int64
            | PhysicalType::UInt64
            | PhysicalType::Float64
            | PhysicalType::Date64
            | PhysicalType::Time64(_)
            | PhysicalType::Timestamp { .. }
            | PhysicalType::Duration(_),
        ) => {
            let vals = decode_plain_u64(body, row_count)?;
            u64_bits_to_decoded_flat_owned(dt, vals)?
        }
        (Encoding::Plain, PhysicalType::Decimal128 { precision, scale }) => {
            let expected = check_mul(row_count, 16, "plain decimal128 size overflow")?;
            if body.len() != expected {
                return Err(FormatError::Corrupt {
                    reason: "plain decimal128 byte length mismatch",
                });
            }
            let mut vals = Vec::with_capacity(row_count);
            for &chunk in body.as_chunks::<16>().0 {
                vals.push(i128::from_le_bytes(chunk));
            }
            DecodedFlat::Decimal128 {
                values: vals,
                precision: *precision,
                scale: *scale,
            }
        }
        (Encoding::Plain, PhysicalType::Decimal256 { precision, scale }) => {
            let expected = check_mul(row_count, 32, "plain decimal256 size overflow")?;
            if body.len() != expected {
                return Err(FormatError::Corrupt {
                    reason: "plain decimal256 byte length mismatch",
                });
            }
            let mut vals = Vec::with_capacity(row_count);
            for &chunk in body.as_chunks::<32>().0 {
                vals.push(chunk);
            }
            DecodedFlat::Decimal256 {
                values: vals,
                precision: *precision,
                scale: *scale,
            }
        }
        (Encoding::Plain, PhysicalType::Interval) => {
            let expected = check_mul(row_count, 16, "plain interval size overflow")?;
            if body.len() != expected {
                return Err(FormatError::Corrupt {
                    reason: "plain interval byte length mismatch",
                });
            }
            let mut vals = Vec::with_capacity(row_count);
            for &chunk in body.as_chunks::<16>().0 {
                let months = i32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
                let days = i32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]);
                let nanos = i64::from_le_bytes([
                    chunk[8], chunk[9], chunk[10], chunk[11], chunk[12], chunk[13], chunk[14],
                    chunk[15],
                ]);
                vals.push(Interval {
                    months,
                    days,
                    nanos,
                });
            }
            DecodedFlat::Interval(vals)
        }
        (Encoding::Plain, PhysicalType::FixedSizeBinary(width)) => {
            if *width == 0 || *width > MAX_FIXED_BINARY_WIDTH {
                return Err(FormatError::Corrupt {
                    reason: "invalid FixedSizeBinary width",
                });
            }
            let expected = check_mul(
                row_count,
                *width as usize,
                "plain FixedSizeBinary size overflow",
            )?;
            if body.len() != expected {
                return Err(FormatError::Corrupt {
                    reason: "plain FixedSizeBinary byte length mismatch",
                });
            }
            DecodedFlat::FixedSizeBinary(FixedBinaryBuffer::try_new(*width, body.to_vec())?)
        }
        (Encoding::Plain, PhysicalType::Utf8) => {
            let (offsets, data_bytes) = decode_plain_varlen(body, row_count)?;
            DecodedFlat::Utf8Raw(RawUtf8Buffer::try_new(offsets, data_bytes)?)
        }
        (Encoding::Plain, PhysicalType::Binary) => {
            let (offsets, data_bytes) = decode_plain_varlen(body, row_count)?;
            DecodedFlat::Binary(BinaryBuffer::try_new(offsets, data_bytes)?)
        }
        (Encoding::Plain, dt) if dt.is_map_utf8() => decode_plain_map(body, row_count)?,
        _ => {
            return Err(FormatError::Corrupt {
                reason: "incompatible encoding for PhysicalType",
            });
        }
    };

    Ok(data)
}

pub(crate) struct ParsedSparseHeader<'a> {
    pub(crate) indices: Vec<u32>,
    pub(crate) inner_enc: Encoding,
    pub(crate) inner_body: &'a [u8],
}

pub(crate) fn parse_sparse_header<'a>(
    raw_body: &'a [u8],
    row_count: usize,
    block_flags: u8,
    dt: &PhysicalType,
) -> Result<ParsedSparseHeader<'a>, FormatError> {
    if !is_sparse_supported_type(dt) {
        return Err(FormatError::Corrupt {
            reason: "unsupported physical type for Sparse encoding",
        });
    }
    if (block_flags & BLOCK_FLAG_HAS_NULLS) == 0 || (block_flags & BLOCK_FLAG_ALL_NULL) != 0 {
        return Err(FormatError::Corrupt {
            reason: "invalid block_flags for Sparse encoding",
        });
    }
    if raw_body.len() < 6 {
        return Err(FormatError::Corrupt {
            reason: "truncated Sparse block header",
        });
    }
    let non_null_count =
        u32::from_le_bytes([raw_body[0], raw_body[1], raw_body[2], raw_body[3]]) as usize;
    let delta_bw = raw_body[4];
    if row_count <= 1 || non_null_count == 0 || non_null_count >= row_count {
        return Err(FormatError::Corrupt {
            reason: "invalid Sparse non_null_count",
        });
    }
    if delta_bw > 32 {
        return Err(FormatError::Corrupt {
            reason: "invalid Sparse delta bit_width",
        });
    }
    check_mul(
        non_null_count,
        4,
        "Sparse non_null_count exceeds MAX_BLOCK_RAW_BYTES",
    )?;
    let packed_len = packed_bytes_len(non_null_count, delta_bw)?;
    let header_end = 5usize
        .checked_add(packed_len)
        .and_then(|n| n.checked_add(1))
        .ok_or(FormatError::BoundsExceeded {
            reason: "Sparse header size overflow",
        })?;
    if header_end > raw_body.len() {
        return Err(FormatError::Corrupt {
            reason: "truncated Sparse block body",
        });
    }

    let mut deltas = Vec::with_capacity(non_null_count);
    unpack_u32(
        &raw_body[5..5 + packed_len],
        non_null_count,
        delta_bw,
        &mut deltas,
    )?;
    if (deltas[0] as usize) >= row_count {
        return Err(FormatError::Corrupt {
            reason: "Sparse index out of bounds",
        });
    }
    for i in 1..deltas.len() {
        let next = deltas[i - 1]
            .checked_add(1)
            .and_then(|v| v.checked_add(deltas[i]))
            .ok_or(FormatError::Corrupt {
                reason: "Sparse index overflow",
            })?;
        if (next as usize) >= row_count {
            return Err(FormatError::Corrupt {
                reason: "Sparse index out of bounds",
            });
        }
        deltas[i] = next;
    }

    let inner_enc = Encoding::from_u8(raw_body[5 + packed_len])?;
    if !matches!(
        inner_enc,
        Encoding::BitpackBool
            | Encoding::Plain
            | Encoding::ForBitpack
            | Encoding::DeltaBitpack
            | Encoding::Alp
            | Encoding::Fsst
    ) {
        return Err(FormatError::Corrupt {
            reason: "unsupported inner encoding for Sparse block",
        });
    }
    let inner_body = &raw_body[header_end..];
    Ok(ParsedSparseHeader {
        indices: deltas,
        inner_enc,
        inner_body,
    })
}

fn scatter_slice<T: Copy>(src: &[T], dst_positions: &[usize], out_len: usize, fill: T) -> Vec<T> {
    let mut out = vec![fill; out_len];
    for (&v, &dst) in src.iter().zip(dst_positions) {
        out[dst] = v;
    }
    out
}

fn scatter_varlen_offsets(
    src_offsets: &[u32],
    dst_positions: &[usize],
    out_len: usize,
) -> Result<Vec<u32>, FormatError> {
    let off_len = out_len.checked_add(1).ok_or(FormatError::BoundsExceeded {
        reason: "Sparse varlen offsets count overflow",
    })?;
    let mut out_offsets = Vec::with_capacity(off_len);
    out_offsets.push(0);
    let mut cursor = 0usize;
    let mut cur_byte_off = 0u32;
    for (dense_idx, &dst_pos) in dst_positions.iter().enumerate() {
        while cursor < dst_pos {
            out_offsets.push(cur_byte_off);
            cursor += 1;
        }
        let item_len = src_offsets[dense_idx + 1] - src_offsets[dense_idx];
        cur_byte_off += item_len;
        out_offsets.push(cur_byte_off);
        cursor += 1;
    }
    while cursor < out_len {
        out_offsets.push(cur_byte_off);
        cursor += 1;
    }
    Ok(out_offsets)
}

fn bitmap_from_positions(positions: &[usize], len: usize) -> Bitmap {
    let mut bm = Bitmap::new_zeroed(len);
    for &pos in positions {
        let _ = bm.set(pos, true);
    }
    bm
}

fn scatter_dense_into_sparse(
    dense: DecodedFlat,
    dst_positions: &[usize],
    out_len: usize,
    dt: &PhysicalType,
) -> Result<DecodedFlat, FormatError> {
    if dense.len() != dst_positions.len() || !dense.matches_type(dt) {
        return Err(FormatError::Corrupt {
            reason: "Sparse dense scatter mismatch",
        });
    }
    match dense {
        DecodedFlat::Bool(bm) => {
            let mut out = Bitmap::new_zeroed(out_len);
            for (src_idx, &dst_pos) in dst_positions.iter().enumerate() {
                if bm.get(src_idx) {
                    let _ = out.set(dst_pos, true);
                }
            }
            Ok(DecodedFlat::Bool(out))
        }
        DecodedFlat::Int8(vals) => Ok(DecodedFlat::Int8(scatter_slice(
            &vals,
            dst_positions,
            out_len,
            0,
        ))),
        DecodedFlat::Int16(vals) => Ok(DecodedFlat::Int16(scatter_slice(
            &vals,
            dst_positions,
            out_len,
            0,
        ))),
        DecodedFlat::Int32(vals) => Ok(DecodedFlat::Int32(scatter_slice(
            &vals,
            dst_positions,
            out_len,
            0,
        ))),
        DecodedFlat::Int64(vals) => Ok(DecodedFlat::Int64(scatter_slice(
            &vals,
            dst_positions,
            out_len,
            0,
        ))),
        DecodedFlat::UInt8(vals) => Ok(DecodedFlat::UInt8(scatter_slice(
            &vals,
            dst_positions,
            out_len,
            0,
        ))),
        DecodedFlat::UInt16(vals) => Ok(DecodedFlat::UInt16(scatter_slice(
            &vals,
            dst_positions,
            out_len,
            0,
        ))),
        DecodedFlat::UInt32(vals) => Ok(DecodedFlat::UInt32(scatter_slice(
            &vals,
            dst_positions,
            out_len,
            0,
        ))),
        DecodedFlat::UInt64(vals) => Ok(DecodedFlat::UInt64(scatter_slice(
            &vals,
            dst_positions,
            out_len,
            0,
        ))),
        DecodedFlat::Float16(vals) => Ok(DecodedFlat::Float16(scatter_slice(
            &vals,
            dst_positions,
            out_len,
            0,
        ))),
        DecodedFlat::Float32(vals) => Ok(DecodedFlat::Float32(scatter_slice(
            &vals,
            dst_positions,
            out_len,
            0.0,
        ))),
        DecodedFlat::Float64(vals) => Ok(DecodedFlat::Float64(scatter_slice(
            &vals,
            dst_positions,
            out_len,
            0.0,
        ))),
        DecodedFlat::Decimal128 {
            values,
            precision,
            scale,
        } => Ok(DecodedFlat::Decimal128 {
            values: scatter_slice(&values, dst_positions, out_len, 0),
            precision,
            scale,
        }),
        DecodedFlat::Decimal256 {
            values,
            precision,
            scale,
        } => Ok(DecodedFlat::Decimal256 {
            values: scatter_slice(&values, dst_positions, out_len, [0u8; 32]),
            precision,
            scale,
        }),
        DecodedFlat::Date32(vals) => Ok(DecodedFlat::Date32(scatter_slice(
            &vals,
            dst_positions,
            out_len,
            0,
        ))),
        DecodedFlat::Date64(vals) => Ok(DecodedFlat::Date64(scatter_slice(
            &vals,
            dst_positions,
            out_len,
            0,
        ))),
        DecodedFlat::Time32 { values, unit } => Ok(DecodedFlat::Time32 {
            values: scatter_slice(&values, dst_positions, out_len, 0),
            unit,
        }),
        DecodedFlat::Time64 { values, unit } => Ok(DecodedFlat::Time64 {
            values: scatter_slice(&values, dst_positions, out_len, 0),
            unit,
        }),
        DecodedFlat::Timestamp { values, unit, tz } => Ok(DecodedFlat::Timestamp {
            values: scatter_slice(&values, dst_positions, out_len, 0),
            unit,
            tz,
        }),
        DecodedFlat::Duration { values, unit } => Ok(DecodedFlat::Duration {
            values: scatter_slice(&values, dst_positions, out_len, 0),
            unit,
        }),
        DecodedFlat::Interval(vals) => Ok(DecodedFlat::Interval(scatter_slice(
            &vals,
            dst_positions,
            out_len,
            Interval {
                months: 0,
                days: 0,
                nanos: 0,
            },
        ))),
        DecodedFlat::FixedSizeBinary(fb) => {
            let width = fb.width();
            let w = width as usize;
            let out_bytes = check_mul(out_len, w, "Sparse FixedSizeBinary size overflow")?;
            let mut out = vec![0u8; out_bytes];
            let src = fb.bytes();
            for (src_idx, &dst_pos) in dst_positions.iter().enumerate() {
                out[dst_pos * w..(dst_pos + 1) * w]
                    .copy_from_slice(&src[src_idx * w..(src_idx + 1) * w]);
            }
            Ok(DecodedFlat::FixedSizeBinary(FixedBinaryBuffer::try_new(
                width, out,
            )?))
        }
        DecodedFlat::Utf8Raw(raw) => {
            let (src_offsets, bytes) = raw.into_parts();
            let out_offsets = scatter_varlen_offsets(&src_offsets, dst_positions, out_len)?;
            Ok(DecodedFlat::Utf8Raw(RawUtf8Buffer::from_monotonic_parts(
                out_offsets,
                bytes,
            )))
        }
        DecodedFlat::Binary(bin) => {
            let (src_offsets, bytes) = bin.into_parts();
            let out_offsets = scatter_varlen_offsets(&src_offsets, dst_positions, out_len)?;
            Ok(DecodedFlat::Binary(BinaryBuffer::from_monotonic_parts(
                out_offsets,
                bytes,
            )))
        }
        _ => Err(FormatError::Corrupt {
            reason: "unsupported physical type for Sparse encoding",
        }),
    }
}

pub(crate) fn decode_sparse_block(
    raw_body: &[u8],
    row_count: usize,
    block_flags: u8,
    dt: &PhysicalType,
) -> Result<DecodedColumn, FormatError> {
    check_block_row_bytes(
        row_count,
        dt,
        "Sparse block decoded bytes exceed MAX_BLOCK_RAW_BYTES",
    )?;
    let hdr = parse_sparse_header(raw_body, row_count, block_flags, dt)?;
    let dense = decode_inner_data(hdr.inner_body, hdr.inner_enc, hdr.indices.len(), dt, None)?;
    let dst_positions: Vec<usize> = hdr.indices.iter().map(|&idx| idx as usize).collect();
    let scattered = scatter_dense_into_sparse(dense, &dst_positions, row_count, dt)?;
    let nulls = bitmap_from_positions(&dst_positions, row_count);
    Ok(DecodedColumn::Flat(DecodedFlatColumn::try_new(
        scattered,
        Some(nulls),
    )?))
}

pub(crate) fn decode_sparse_block_selected(
    raw_body: &[u8],
    row_count: usize,
    block_flags: u8,
    dt: &PhysicalType,
    mask: &Bitmap,
) -> Result<DecodedColumn, FormatError> {
    if mask.len() != row_count {
        return Err(FormatError::Corrupt {
            reason: "selection mask length mismatch",
        });
    }
    let hdr = parse_sparse_header(raw_body, row_count, block_flags, dt)?;
    let mut hit_positions = Vec::new();
    let mut hit_rows = Vec::new();
    for (dense_idx, &row_u32) in hdr.indices.iter().enumerate() {
        let row = row_u32 as usize;
        if mask.get(row) {
            hit_positions.push(dense_idx);
            hit_rows.push(row);
        }
    }
    if hit_positions.is_empty() {
        validate_inner_take_body(hdr.inner_body, hdr.inner_enc, 0, dt, hdr.indices.len())?;
        return Ok(DecodedColumn::Const {
            value: ScalarValue::Null(dt.clone()),
            len: row_count,
        });
    }
    if mask.count_ones() == 1 {
        let col = decode_inner_take(
            hdr.inner_body,
            hdr.inner_enc,
            hdr.indices.len(),
            None,
            dt,
            &hit_positions,
        )?;
        let value = col.get_scalar(0)?;
        return Ok(DecodedColumn::Const {
            value,
            len: row_count,
        });
    }
    check_block_row_bytes(
        row_count,
        dt,
        "Sparse selected block bytes exceed MAX_BLOCK_RAW_BYTES",
    )?;
    let col = decode_inner_take(
        hdr.inner_body,
        hdr.inner_enc,
        hdr.indices.len(),
        None,
        dt,
        &hit_positions,
    )?;
    let dense = match col {
        DecodedColumn::Flat(f) => f.into_parts().0,
        _ => {
            return Err(FormatError::Corrupt {
                reason: "expected Flat column from Sparse inner take",
            });
        }
    };
    let scattered = scatter_dense_into_sparse(dense, &hit_rows, row_count, dt)?;
    let nulls = bitmap_from_positions(&hit_rows, row_count);
    Ok(DecodedColumn::Flat(DecodedFlatColumn::try_new(
        scattered,
        Some(nulls),
    )?))
}

pub(crate) fn decode_sparse_block_take_with_len(
    raw_body: &[u8],
    row_count: usize,
    block_flags: u8,
    dt: &PhysicalType,
    req_indices: &[usize],
) -> Result<DecodedColumn, FormatError> {
    check_block_row_bytes(
        req_indices.len(),
        dt,
        "Sparse take decoded bytes exceed MAX_BLOCK_RAW_BYTES",
    )?;
    for &row in req_indices {
        if row >= row_count {
            return Err(FormatError::Corrupt {
                reason: "narrow take index out of bounds",
            });
        }
    }
    let hdr = parse_sparse_header(raw_body, row_count, block_flags, dt)?;
    if req_indices.is_empty() {
        validate_inner_take_body(hdr.inner_body, hdr.inner_enc, 0, dt, hdr.indices.len())?;
        return Ok(DecodedColumn::Flat(DecodedFlatColumn::empty(dt)));
    }
    let mut hit_dense_positions = Vec::new();
    let mut hit_out_positions = Vec::new();
    for (out_pos, &row_idx) in req_indices.iter().enumerate() {
        if let Some(dense_idx) = u32::try_from(row_idx)
            .ok()
            .and_then(|r| hdr.indices.binary_search(&r).ok())
        {
            hit_dense_positions.push(dense_idx);
            hit_out_positions.push(out_pos);
        }
    }
    if hit_dense_positions.is_empty() {
        validate_inner_take_body(hdr.inner_body, hdr.inner_enc, 0, dt, hdr.indices.len())?;
        return Ok(DecodedColumn::Const {
            value: ScalarValue::Null(dt.clone()),
            len: req_indices.len(),
        });
    }
    let col = decode_inner_take(
        hdr.inner_body,
        hdr.inner_enc,
        hdr.indices.len(),
        None,
        dt,
        &hit_dense_positions,
    )?;
    let dense = match col {
        DecodedColumn::Flat(f) => f.into_parts().0,
        _ => {
            return Err(FormatError::Corrupt {
                reason: "expected Flat column from Sparse inner take",
            });
        }
    };
    let scattered = scatter_dense_into_sparse(dense, &hit_out_positions, req_indices.len(), dt)?;
    let nulls = if hit_out_positions.len() == req_indices.len() {
        None
    } else {
        Some(bitmap_from_positions(&hit_out_positions, req_indices.len()))
    };
    Ok(DecodedColumn::Flat(DecodedFlatColumn::try_new(
        scattered, nulls,
    )?))
}

fn check_mul(a: usize, b: usize, reason: &'static str) -> Result<usize, FormatError> {
    let total = a
        .checked_mul(b)
        .ok_or(FormatError::BoundsExceeded { reason })?;
    if total > MAX_BLOCK_RAW_BYTES {
        return Err(FormatError::BoundsExceeded { reason });
    }
    Ok(total)
}

fn plain_fixed_elem_bytes(dt: &PhysicalType) -> Result<Option<usize>, FormatError> {
    let w = match dt {
        PhysicalType::Int8 | PhysicalType::UInt8 => Some(1),
        PhysicalType::Int16 | PhysicalType::UInt16 | PhysicalType::Float16 => Some(2),
        PhysicalType::Int32
        | PhysicalType::UInt32
        | PhysicalType::Float32
        | PhysicalType::Date32
        | PhysicalType::Time32(_) => Some(4),
        PhysicalType::Int64
        | PhysicalType::UInt64
        | PhysicalType::Float64
        | PhysicalType::Date64
        | PhysicalType::Time64(_)
        | PhysicalType::Timestamp { .. }
        | PhysicalType::Duration(_) => Some(8),
        PhysicalType::Decimal128 { .. } | PhysicalType::Interval => Some(16),
        PhysicalType::Decimal256 { .. } => Some(32),
        PhysicalType::FixedSizeBinary(width) => {
            if *width == 0 || *width > MAX_FIXED_BINARY_WIDTH {
                return Err(FormatError::Corrupt {
                    reason: "invalid FixedSizeBinary width",
                });
            }
            Some(*width as usize)
        }
        _ => None,
    };
    Ok(w)
}

fn decode_plain_u64(body: &[u8], row_count: usize) -> Result<Vec<u64>, FormatError> {
    let expected = check_mul(row_count, 8, "plain 8-byte scalar size overflow")?;
    if body.len() != expected {
        return Err(FormatError::Corrupt {
            reason: "plain 8-byte scalar byte length mismatch",
        });
    }
    let mut vals = Vec::with_capacity(row_count);
    for &chunk in body.as_chunks::<8>().0 {
        vals.push(u64::from_le_bytes(chunk));
    }
    Ok(vals)
}

fn decode_plain_varlen(body: &[u8], row_count: usize) -> Result<(Vec<u32>, Vec<u8>), FormatError> {
    let offsets_count = row_count
        .checked_add(1)
        .ok_or(FormatError::BoundsExceeded {
            reason: "plain varlen offsets count overflow",
        })?;
    let offsets_bytes = check_mul(offsets_count, 4, "plain varlen offsets size overflow")?;
    if body.len() < offsets_bytes {
        return Err(FormatError::Corrupt {
            reason: "truncated plain varlen offsets",
        });
    }
    let mut offsets = Vec::with_capacity(offsets_count);
    for &chunk in body[..offsets_bytes].as_chunks::<4>().0 {
        offsets.push(u32::from_le_bytes(chunk));
    }
    let data_len = body.len() - offsets_bytes;
    if data_len > MAX_BLOCK_RAW_BYTES {
        return Err(FormatError::BoundsExceeded {
            reason: "plain varlen data exceeds MAX_BLOCK_RAW_BYTES",
        });
    }
    let data_bytes = body[offsets_bytes..].to_vec();
    Ok((offsets, data_bytes))
}

#[derive(Clone, Copy)]
struct PlainSubchunkMeta {
    codec: Codec,
    raw_len: u32,
    stored_start: u32,
    stored_end: u32,
}

#[cfg(feature = "write")]
fn encode_plain_subchunked(
    flat: &DecodedFlatColumn,
    plain_raw_with_nulls: &[u8],
    nulls_prefix_len: usize,
) -> Result<Option<Vec<u8>>, FormatError> {
    if flat.is_empty() {
        return Ok(None);
    }

    #[cfg(not(miri))]
    let mut zstd_comp = zstd::bulk::Compressor::new(1).map_err(|_| FormatError::Corrupt {
        reason: "plain subchunk zstd compressor init failed",
    })?;

    #[cfg(not(miri))]
    let effective_plain_bytes = {
        let plain_len = plain_raw_with_nulls.len();
        if plain_len == 0 {
            0
        } else {
            let pz =
                zstd_comp
                    .compress(plain_raw_with_nulls)
                    .map_err(|_| FormatError::Corrupt {
                        reason: "plain subchunk zstd baseline compression failed",
                    })?;
            let ratio_ok = (plain_len as u64)
                <= (pz.len() as u64)
                    .saturating_mul(MAX_DECOMPRESS_RATIO)
                    .saturating_add(MAX_DECOMPRESS_SLACK);
            if pz.len().saturating_add(16) < plain_len && ratio_ok {
                pz.len()
            } else {
                plain_len
            }
        }
    };

    #[cfg(miri)]
    let effective_plain_bytes = {
        let plain_len = plain_raw_with_nulls.len();
        if plain_len == 0 {
            0
        } else {
            let pz = lz4_flex::block::compress(plain_raw_with_nulls);
            let ratio_ok = (plain_len as u64)
                <= (pz.len() as u64)
                    .saturating_mul(MAX_DECOMPRESS_RATIO)
                    .saturating_add(MAX_DECOMPRESS_SLACK);
            if pz.len().saturating_add(16) < plain_len && ratio_ok {
                pz.len()
            } else {
                plain_len
            }
        }
    };

    if let Some(body) = encode_plain_subchunked_with_rows(
        flat,
        plain_raw_with_nulls,
        nulls_prefix_len,
        PLAIN_SUBCHUNK_ROWS,
        115,
        true,
        effective_plain_bytes,
        #[cfg(not(miri))]
        &mut zstd_comp,
    )? {
        return Ok(Some(body));
    }

    if flat.len() >= 2048 && plain_raw_with_nulls.len() >= 512 * 1024 {
        return encode_plain_subchunked_with_rows(
            flat,
            plain_raw_with_nulls,
            nulls_prefix_len,
            128,
            145,
            false,
            effective_plain_bytes,
            #[cfg(not(miri))]
            &mut zstd_comp,
        );
    }

    Ok(None)
}

#[allow(clippy::too_many_arguments)]
#[cfg(feature = "write")]
fn encode_plain_subchunked_with_rows(
    flat: &DecodedFlatColumn,
    plain_raw_with_nulls: &[u8],
    nulls_prefix_len: usize,
    rows_per_chunk: u16,
    max_pct: u64,
    allow_small_cap: bool,
    effective_plain_bytes: usize,
    #[cfg(not(miri))] zstd_comp: &mut zstd::bulk::Compressor<'_>,
) -> Result<Option<Vec<u8>>, FormatError> {
    let (offsets, bytes): (&[u32], &[u8]) = match flat.data() {
        DecodedFlat::Utf8(_) | DecodedFlat::Utf8Raw(_) => {
            flat.data()
                .as_utf8_raw_parts()
                .ok_or(FormatError::SchemaMismatch {
                    reason: "PlainSubchunked requires Utf8 or Binary DecodedFlat",
                })?
        }
        DecodedFlat::Binary(b) => (b.offsets(), b.bytes()),
        _ => {
            return Err(FormatError::SchemaMismatch {
                reason: "PlainSubchunked requires Utf8 or Binary DecodedFlat",
            });
        }
    };
    let row_count = flat.len();
    if row_count == 0 || rows_per_chunk == 0 {
        return Ok(None);
    }
    let rows_per_chunk = usize::from(rows_per_chunk).min(row_count);
    let rows_per_chunk_u16 =
        u16::try_from(rows_per_chunk).map_err(|_| FormatError::BoundsExceeded {
            reason: "plain subchunk rows_per_chunk exceeds u16::MAX",
        })?;
    let chunk_count = row_count.div_ceil(rows_per_chunk);
    let chunk_count_u32 = u32::try_from(chunk_count).map_err(|_| FormatError::BoundsExceeded {
        reason: "plain subchunk count overflows u32",
    })?;

    let mut entries: Vec<(Codec, u32, u32)> = Vec::with_capacity(chunk_count);
    let mut payloads: Vec<u8> = Vec::with_capacity(bytes.len() / 2 + 256);
    let mut sub_raw: Vec<u8> = Vec::with_capacity(bytes.len() / chunk_count.max(1) + 1024);
    let mut total_sub_raw = 0usize;

    for chunk_idx in 0..chunk_count {
        let r_start = chunk_idx * rows_per_chunk;
        let r_end = (r_start + rows_per_chunk).min(row_count);
        let base_off = offsets[r_start];
        let end_off = offsets[r_end];
        let slice_bytes = &bytes[base_off as usize..end_off as usize];

        sub_raw.clear();
        sub_raw.reserve((r_end - r_start + 1) * 4 + slice_bytes.len());
        for &off in &offsets[r_start..=r_end] {
            sub_raw.extend_from_slice(&(off - base_off).to_le_bytes());
        }
        sub_raw.extend_from_slice(slice_bytes);

        let raw_len = sub_raw.len();
        total_sub_raw = total_sub_raw
            .checked_add(raw_len)
            .ok_or(FormatError::BoundsExceeded {
                reason: "plain subchunk total raw length overflow",
            })?;
        if total_sub_raw > MAX_BLOCK_RAW_BYTES {
            return Ok(None);
        }
        let raw_len_u32 = u32::try_from(raw_len).map_err(|_| FormatError::BoundsExceeded {
            reason: "plain subchunk raw_len exceeds u32::MAX",
        })?;

        let ratio_ok = |stored_len: usize| -> bool {
            (raw_len as u64)
                <= (stored_len as u64)
                    .saturating_mul(MAX_DECOMPRESS_RATIO)
                    .saturating_add(MAX_DECOMPRESS_SLACK)
        };

        let lz4_buf = lz4_flex::block::compress(&sub_raw);
        let lz4_len = lz4_buf.len();
        let lz4_ok = lz4_len.saturating_add(16) < raw_len && ratio_ok(lz4_len);

        #[cfg(not(miri))]
        let chosen = {
            let zstd_buf = zstd_comp
                .compress(&sub_raw)
                .map_err(|_| FormatError::Corrupt {
                    reason: "plain subchunk zstd compression failed",
                })?;
            let zstd_len = zstd_buf.len();
            let zstd_ok = zstd_len.saturating_add(16) < raw_len && ratio_ok(zstd_len);
            if lz4_ok
                && (!zstd_ok
                    || (lz4_len as u64).saturating_mul(100)
                        <= (zstd_len as u64).saturating_mul(112))
            {
                payloads.extend_from_slice(&lz4_buf);
                (Codec::Lz4, lz4_len)
            } else if zstd_ok {
                payloads.extend_from_slice(&zstd_buf);
                (Codec::Zstd, zstd_len)
            } else {
                payloads.extend_from_slice(&sub_raw);
                (Codec::None, raw_len)
            }
        };

        #[cfg(miri)]
        let chosen = if lz4_ok {
            payloads.extend_from_slice(&lz4_buf);
            (Codec::Lz4, lz4_len)
        } else {
            payloads.extend_from_slice(&sub_raw);
            (Codec::None, raw_len)
        };

        let stored_len_u32 = u32::try_from(chosen.1).map_err(|_| FormatError::BoundsExceeded {
            reason: "plain subchunk stored_len exceeds u32::MAX",
        })?;
        entries.push((chosen.0, raw_len_u32, stored_len_u32));
    }

    let body_len = 6usize
        .checked_add(chunk_count.saturating_mul(PLAIN_SUBCHUNK_ENTRY_LEN))
        .and_then(|n| n.checked_add(payloads.len()))
        .ok_or(FormatError::BoundsExceeded {
            reason: "plain subchunked body length overflow",
        })?;
    if body_len.saturating_add(nulls_prefix_len) > MAX_BLOCK_RAW_BYTES {
        return Ok(None);
    }

    let plain_len = plain_raw_with_nulls.len();
    let subchunked_total = body_len.saturating_add(nulls_prefix_len);
    let keep_subchunked = (subchunked_total as u64).saturating_mul(100)
        <= (effective_plain_bytes as u64).saturating_mul(max_pct)
        || (allow_small_cap
            && plain_len >= 256 * 1024
            && subchunked_total <= effective_plain_bytes.saturating_add(32 * 1024));
    if !keep_subchunked {
        return Ok(None);
    }

    let mut out = Vec::with_capacity(body_len);
    out.extend_from_slice(&chunk_count_u32.to_le_bytes());
    out.extend_from_slice(&rows_per_chunk_u16.to_le_bytes());
    for (codec, raw_len, stored_len) in entries {
        out.push(codec as u8);
        out.extend_from_slice(&raw_len.to_le_bytes());
        out.extend_from_slice(&stored_len.to_le_bytes());
    }
    out.extend_from_slice(&payloads);
    Ok(Some(out))
}

/// Zero-copy parsed view over a `BLOCK_FLAG_PLAIN_SUBCHUNKED` (`Encoding::Plain`, `Utf8`/`Binary`)
/// mini-block body supporting O(1) sub-chunk `take`, sparse `selected`, substring eval, and
/// parallel multi-core sub-chunk decoding.
pub(crate) struct PlainSubchunkedView<'a> {
    row_count: usize,
    rows_per_chunk: usize,
    chunks: Vec<PlainSubchunkMeta>,
    payload: &'a [u8],
}

impl<'a> PlainSubchunkedView<'a> {
    /// Strictly parses and validates a `BLOCK_FLAG_PLAIN_SUBCHUNKED` body (without leading row nulls).
    pub(crate) fn parse(body: &'a [u8], row_count: usize) -> Result<Self, FormatError> {
        if row_count == 0 {
            return Err(FormatError::Corrupt {
                reason: "plain subchunked block cannot have zero rows",
            });
        }
        if row_count
            .checked_mul(4)
            .is_none_or(|b| b > MAX_BLOCK_RAW_BYTES)
        {
            return Err(FormatError::BoundsExceeded {
                reason: "plain subchunked row_count exceeds MAX_BLOCK_RAW_BYTES",
            });
        }
        if body.len() < 6 {
            return Err(FormatError::Corrupt {
                reason: "truncated plain subchunked header",
            });
        }
        let chunk_count = u32::from_le_bytes([body[0], body[1], body[2], body[3]]) as usize;
        let rows_per_chunk = usize::from(u16::from_le_bytes([body[4], body[5]]));
        if rows_per_chunk == 0 || rows_per_chunk > row_count {
            return Err(FormatError::Corrupt {
                reason: "invalid plain subchunked rows_per_chunk",
            });
        }
        let expected_chunks = row_count.div_ceil(rows_per_chunk);
        if chunk_count != expected_chunks {
            return Err(FormatError::Corrupt {
                reason: "plain subchunked chunk_count mismatch",
            });
        }
        let dir_bytes = chunk_count.checked_mul(PLAIN_SUBCHUNK_ENTRY_LEN).ok_or(
            FormatError::BoundsExceeded {
                reason: "plain subchunked directory overflow",
            },
        )?;
        if body.len() - 6 < dir_bytes {
            return Err(FormatError::Corrupt {
                reason: "truncated plain subchunked directory",
            });
        }
        let dir_slice = &body[6..6 + dir_bytes];
        let payload = &body[6 + dir_bytes..];

        let mut chunks = Vec::with_capacity(chunk_count);
        let mut cur_off = 0u32;
        let mut total_raw = 0usize;
        for i in 0..chunk_count {
            let off = i * PLAIN_SUBCHUNK_ENTRY_LEN;
            let codec = Codec::from_u8(dir_slice[off])?;
            let raw_len = u32::from_le_bytes([
                dir_slice[off + 1],
                dir_slice[off + 2],
                dir_slice[off + 3],
                dir_slice[off + 4],
            ]);
            let stored_len = u32::from_le_bytes([
                dir_slice[off + 5],
                dir_slice[off + 6],
                dir_slice[off + 7],
                dir_slice[off + 8],
            ]);
            let stored_end =
                cur_off
                    .checked_add(stored_len)
                    .ok_or(FormatError::BoundsExceeded {
                        reason: "plain subchunked stored offset overflow",
                    })?;
            if (stored_end as usize) > payload.len() {
                return Err(FormatError::Corrupt {
                    reason: "plain subchunked stored payload out of bounds",
                });
            }
            if codec == Codec::None && raw_len != stored_len {
                return Err(FormatError::Corrupt {
                    reason: "uncompressed plain subchunk raw_len mismatch",
                });
            }
            let raw_len_usize = raw_len as usize;
            check_decompress_bounds(raw_len_usize, stored_len as usize, MAX_BLOCK_RAW_BYTES)?;
            total_raw =
                total_raw
                    .checked_add(raw_len_usize)
                    .ok_or(FormatError::BoundsExceeded {
                        reason: "plain subchunked total raw_len overflow",
                    })?;
            if total_raw > MAX_BLOCK_RAW_BYTES {
                return Err(FormatError::BoundsExceeded {
                    reason: "plain subchunked total raw_len exceeds MAX_BLOCK_RAW_BYTES",
                });
            }
            chunks.push(PlainSubchunkMeta {
                codec,
                raw_len,
                stored_start: cur_off,
                stored_end,
            });
            cur_off = stored_end;
        }
        if (cur_off as usize) != payload.len() {
            return Err(FormatError::Corrupt {
                reason: "trailing bytes in plain subchunked payload",
            });
        }
        Ok(Self {
            row_count,
            rows_per_chunk,
            chunks,
            payload,
        })
    }

    fn decompress_chunk_into<'b>(
        payload: &'b [u8],
        meta: PlainSubchunkMeta,
        chunk_rows: usize,
        scratch: &'b mut Vec<u8>,
    ) -> Result<(&'b [u8], usize), FormatError> {
        let stored = &payload[meta.stored_start as usize..meta.stored_end as usize];
        let raw = decompress_checked_into(
            stored,
            meta.codec,
            meta.raw_len as usize,
            MAX_BLOCK_RAW_BYTES,
            scratch,
        )?;
        let offs_bytes = chunk_rows
            .checked_add(1)
            .and_then(|n| n.checked_mul(4))
            .ok_or(FormatError::BoundsExceeded {
                reason: "plain subchunk offsets overflow",
            })?;
        if raw.len() < offs_bytes {
            return Err(FormatError::Corrupt {
                reason: "truncated plain subchunk varlen offsets",
            });
        }
        let data_len = raw.len() - offs_bytes;
        validate_plain_offsets_raw(&raw[..offs_bytes], data_len)?;
        Ok((raw, offs_bytes))
    }

    /// Decodes all rows across every sub-chunk, enforcing `max_total_bytes`.
    pub(crate) fn decode_all(
        &self,
        max_total_bytes: usize,
    ) -> Result<(Vec<u32>, Vec<u8>), FormatError> {
        let max_bytes = max_total_bytes.min(MAX_BLOCK_RAW_BYTES);
        let est_bytes: usize = self
            .chunks
            .iter()
            .map(|c| c.raw_len as usize)
            .sum::<usize>()
            .saturating_sub(self.row_count.saturating_mul(4))
            .min(max_bytes);
        let mut out_offsets = Vec::with_capacity(self.row_count + 1);
        out_offsets.push(0u32);
        let mut out_bytes = Vec::with_capacity(est_bytes);
        let mut scratch = Vec::new();

        for (chunk_idx, &meta) in self.chunks.iter().enumerate() {
            let r_start = chunk_idx * self.rows_per_chunk;
            let r_end = (r_start + self.rows_per_chunk).min(self.row_count);
            let chunk_rows = r_end - r_start;
            let (raw, offs_bytes) =
                Self::decompress_chunk_into(self.payload, meta, chunk_rows, &mut scratch)?;
            let data = &raw[offs_bytes..];
            if out_bytes
                .len()
                .checked_add(data.len())
                .is_none_or(|n| n > max_bytes)
            {
                return Err(FormatError::BoundsExceeded {
                    reason: "plain subchunked decoded bytes exceed MAX_BLOCK_RAW_BYTES",
                });
            }
            let base = u32::try_from(out_bytes.len()).map_err(|_| FormatError::BoundsExceeded {
                reason: "plain subchunked decoded offset exceeds u32::MAX",
            })?;
            out_bytes.extend_from_slice(data);
            let off_raw = &raw[..offs_bytes];
            for local in 1..=chunk_rows {
                let rel = read_u32_le_at(off_raw, local) as u32;
                let abs = base.checked_add(rel).ok_or(FormatError::BoundsExceeded {
                    reason: "plain subchunked decoded offset overflow",
                })?;
                out_offsets.push(abs);
            }
        }
        Ok((out_offsets, out_bytes))
    }

    /// Decodes only `mask`-selected non-null rows, decompressing ONLY touched sub-chunks.
    pub(crate) fn decode_selected(
        &self,
        mask: &Bitmap,
        nulls: Option<&Bitmap>,
        max_total_bytes: usize,
    ) -> Result<(Vec<u32>, Vec<u8>), FormatError> {
        let max_bytes = max_total_bytes.min(MAX_BLOCK_RAW_BYTES);
        if mask.len() != self.row_count {
            return Err(FormatError::Corrupt {
                reason: "selection mask length mismatch",
            });
        }
        if nulls.is_some_and(|bm| bm.len() != self.row_count) {
            return Err(FormatError::Corrupt {
                reason: "null bitmap length mismatch",
            });
        }
        if mask.count_ones() == 0 {
            return Ok((vec![0u32; self.row_count + 1], Vec::new()));
        }

        let mut out_offsets = Vec::with_capacity(self.row_count + 1);
        out_offsets.push(0u32);
        let mut out_bytes = Vec::new();
        let mut scratch = Vec::new();
        let mut chunk_rows_buf: Vec<usize> = Vec::with_capacity(self.rows_per_chunk.min(64));

        let mut iter = mask
            .iter_ones()
            .take_while(|&r| r < self.row_count)
            .peekable();
        while let Some(&first_row) = iter.peek() {
            let chunk_idx = first_row / self.rows_per_chunk;
            let chunk_start = chunk_idx * self.rows_per_chunk;
            let chunk_end = (chunk_start + self.rows_per_chunk).min(self.row_count);

            chunk_rows_buf.clear();
            let mut any_non_null = false;
            while let Some(&r) = iter.peek() {
                if r >= chunk_end {
                    break;
                }
                let _ = iter.next();
                if nulls.is_none_or(|bm| bm.get(r)) {
                    any_non_null = true;
                }
                chunk_rows_buf.push(r);
            }

            if any_non_null {
                let (raw, offs_bytes) = Self::decompress_chunk_into(
                    self.payload,
                    self.chunks[chunk_idx],
                    chunk_end - chunk_start,
                    &mut scratch,
                )?;
                let off_raw = &raw[..offs_bytes];
                let data = &raw[offs_bytes..];
                for &row in &chunk_rows_buf {
                    let cur_off = u32::try_from(out_bytes.len()).map_err(|_| {
                        FormatError::BoundsExceeded {
                            reason: "plain subchunked decoded offset exceeds u32::MAX",
                        }
                    })?;
                    if out_offsets.len() <= row {
                        out_offsets.resize(row + 1, cur_off);
                    }
                    if nulls.is_none_or(|bm| bm.get(row)) {
                        let local = row - chunk_start;
                        let s = read_u32_le_at(off_raw, local);
                        let e = read_u32_le_at(off_raw, local + 1);
                        let vlen = e - s;
                        if out_bytes
                            .len()
                            .checked_add(vlen)
                            .is_none_or(|n| n > max_bytes)
                        {
                            return Err(FormatError::BoundsExceeded {
                                reason: "plain subchunked decoded bytes exceed MAX_BLOCK_RAW_BYTES",
                            });
                        }
                        out_bytes.extend_from_slice(&data[s..e]);
                    }
                    let end_off = u32::try_from(out_bytes.len()).map_err(|_| {
                        FormatError::BoundsExceeded {
                            reason: "plain subchunked decoded offset exceeds u32::MAX",
                        }
                    })?;
                    out_offsets.push(end_off);
                }
            } else {
                let cur_off =
                    u32::try_from(out_bytes.len()).map_err(|_| FormatError::BoundsExceeded {
                        reason: "plain subchunked decoded offset exceeds u32::MAX",
                    })?;
                for &row in &chunk_rows_buf {
                    if out_offsets.len() <= row {
                        out_offsets.resize(row + 1, cur_off);
                    }
                    out_offsets.push(cur_off);
                }
            }
        }

        let tail_off = u32::try_from(out_bytes.len()).map_err(|_| FormatError::BoundsExceeded {
            reason: "plain subchunked decoded offset exceeds u32::MAX",
        })?;
        if out_offsets.len() < self.row_count + 1 {
            out_offsets.resize(self.row_count + 1, tail_off);
        }
        Ok((out_offsets, out_bytes))
    }

    /// Decodes only `indices` (arbitrary order or duplicates) in O(touched sub-chunks).
    fn decode_take(
        &self,
        indices: &[usize],
        nulls: NullRef<'_>,
    ) -> Result<(Vec<u32>, Vec<u8>), FormatError> {
        for &row in indices {
            if row >= self.row_count {
                return Err(FormatError::Corrupt {
                    reason: "plain subchunked take index out of bounds",
                });
            }
        }

        let mut out_offsets = Vec::with_capacity(indices.len() + 1);
        out_offsets.push(0u32);
        let mut out_bytes = Vec::new();
        let mut scratch = Vec::new();

        // Fast path: chunk indices are non-decreasing (100% of `take_rows_inner` calls).
        let chunks_monotonic = indices
            .windows(2)
            .all(|w| w[0] / self.rows_per_chunk <= w[1] / self.rows_per_chunk);

        if chunks_monotonic {
            let mut i = 0usize;
            while i < indices.len() {
                let chunk_idx = indices[i] / self.rows_per_chunk;
                let chunk_start = chunk_idx * self.rows_per_chunk;
                let chunk_end = (chunk_start + self.rows_per_chunk).min(self.row_count);

                let group_start = i;
                let mut any_valid = false;
                while i < indices.len() && indices[i] / self.rows_per_chunk == chunk_idx {
                    if nulls.is_valid(indices[i]) {
                        any_valid = true;
                    }
                    i += 1;
                }
                let group = &indices[group_start..i];

                if any_valid {
                    let (raw, offs_bytes) = Self::decompress_chunk_into(
                        self.payload,
                        self.chunks[chunk_idx],
                        chunk_end - chunk_start,
                        &mut scratch,
                    )?;
                    let off_raw = &raw[..offs_bytes];
                    let data = &raw[offs_bytes..];
                    for &row in group {
                        if nulls.is_valid(row) {
                            let local = row - chunk_start;
                            let s = read_u32_le_at(off_raw, local);
                            let e = read_u32_le_at(off_raw, local + 1);
                            let vlen = e - s;
                            if out_bytes
                                .len()
                                .checked_add(vlen)
                                .is_none_or(|n| n > MAX_BLOCK_RAW_BYTES)
                            {
                                return Err(FormatError::BoundsExceeded {
                                    reason: "plain subchunked take decoded bytes exceed MAX_BLOCK_RAW_BYTES",
                                });
                            }
                            out_bytes.extend_from_slice(&data[s..e]);
                        }
                        let end_off = u32::try_from(out_bytes.len()).map_err(|_| {
                            FormatError::BoundsExceeded {
                                reason: "plain subchunked take offset exceeds u32::MAX",
                            }
                        })?;
                        out_offsets.push(end_off);
                    }
                } else {
                    let cur_off = u32::try_from(out_bytes.len()).map_err(|_| {
                        FormatError::BoundsExceeded {
                            reason: "plain subchunked take offset exceeds u32::MAX",
                        }
                    })?;
                    out_offsets.resize(out_offsets.len() + group.len(), cur_off);
                }
            }
            return Ok((out_offsets, out_bytes));
        }

        // General path: unsorted or repeated indices across arbitrary chunks.
        let mut cache: HashMap<usize, (Vec<u8>, usize)> = HashMap::new();
        let mut cached_bytes = 0usize;
        for &row in indices {
            if nulls.is_valid(row) {
                let chunk_idx = row / self.rows_per_chunk;
                let chunk_start = chunk_idx * self.rows_per_chunk;
                let chunk_end = (chunk_start + self.rows_per_chunk).min(self.row_count);
                let (raw, offs_bytes) = if let Some(entry) = cache.get(&chunk_idx) {
                    entry
                } else {
                    let meta = self.chunks[chunk_idx];
                    cached_bytes = cached_bytes.checked_add(meta.raw_len as usize).ok_or(
                        FormatError::BoundsExceeded {
                            reason: "plain subchunked take cache overflow",
                        },
                    )?;
                    if cached_bytes > MAX_BLOCK_RAW_BYTES {
                        return Err(FormatError::BoundsExceeded {
                            reason: "plain subchunked take cache exceeds MAX_BLOCK_RAW_BYTES",
                        });
                    }
                    let (raw_slice, offs_bytes) = Self::decompress_chunk_into(
                        self.payload,
                        meta,
                        chunk_end - chunk_start,
                        &mut scratch,
                    )?;
                    cache
                        .entry(chunk_idx)
                        .or_insert_with(|| (raw_slice.to_vec(), offs_bytes))
                };
                let local = row - chunk_start;
                let off_raw = &raw[..*offs_bytes];
                let data = &raw[*offs_bytes..];
                let s = read_u32_le_at(off_raw, local);
                let e = read_u32_le_at(off_raw, local + 1);
                let vlen = e - s;
                if out_bytes
                    .len()
                    .checked_add(vlen)
                    .is_none_or(|n| n > MAX_BLOCK_RAW_BYTES)
                {
                    return Err(FormatError::BoundsExceeded {
                        reason: "plain subchunked take decoded bytes exceed MAX_BLOCK_RAW_BYTES",
                    });
                }
                out_bytes.extend_from_slice(&data[s..e]);
            }
            let end_off =
                u32::try_from(out_bytes.len()).map_err(|_| FormatError::BoundsExceeded {
                    reason: "plain subchunked take offset exceeds u32::MAX",
                })?;
            out_offsets.push(end_off);
        }
        Ok((out_offsets, out_bytes))
    }

    /// Decodes selected nested-list element ranges `[offsets[row]..offsets[row+1]]` for `mask`
    /// rows, decompressing only sub-chunks overlapping active non-null elements.
    #[allow(clippy::type_complexity)]
    pub(crate) fn decode_ranges(
        &self,
        offsets: &[u32],
        row_count: usize,
        mask: &Bitmap,
        nulls: Option<&Bitmap>,
        max_total_bytes: usize,
    ) -> Result<(Vec<u32>, Vec<u8>, Option<Bitmap>), FormatError> {
        let max_bytes = max_total_bytes.min(MAX_BLOCK_RAW_BYTES);
        let mut out_offsets = vec![0u32];
        let mut out_bytes = Vec::new();
        let mut out_nulls: Option<Bitmap> = None;
        let mut active_idx = 0usize;
        let mut scratch = Vec::new();
        let mut cur_chunk: Option<(usize, usize)> = None;

        for row in mask.iter_ones() {
            if row >= row_count {
                break;
            }
            let rs = offsets[row] as usize;
            let re = offsets[row + 1] as usize;
            for idx in rs..re {
                if idx >= self.row_count {
                    return Err(FormatError::Corrupt {
                        reason: "plain subchunked range element index out of bounds",
                    });
                }
                let valid = nulls.is_none_or(|bm| bm.get(idx));
                if valid {
                    let chunk_idx = idx / self.rows_per_chunk;
                    let chunk_start = chunk_idx * self.rows_per_chunk;
                    let chunk_end = (chunk_start + self.rows_per_chunk).min(self.row_count);
                    if cur_chunk.is_none_or(|(cid, _)| cid != chunk_idx) {
                        let (_, offs_bytes) = Self::decompress_chunk_into(
                            self.payload,
                            self.chunks[chunk_idx],
                            chunk_end - chunk_start,
                            &mut scratch,
                        )?;
                        cur_chunk = Some((chunk_idx, offs_bytes));
                    }
                    let (_, offs_bytes) = cur_chunk.ok_or(FormatError::Corrupt {
                        reason: "plain subchunked range chunk missing",
                    })?;
                    let meta = self.chunks[chunk_idx];
                    let raw = if meta.codec == Codec::None {
                        &self.payload[meta.stored_start as usize..meta.stored_end as usize]
                    } else {
                        &scratch[..meta.raw_len as usize]
                    };
                    let local = idx - chunk_start;
                    let off_raw = &raw[..offs_bytes];
                    let data = &raw[offs_bytes..];
                    let s = read_u32_le_at(off_raw, local);
                    let e = read_u32_le_at(off_raw, local + 1);
                    let vlen = e - s;
                    if out_bytes
                        .len()
                        .checked_add(vlen)
                        .is_none_or(|n| n > max_bytes)
                    {
                        return Err(FormatError::BoundsExceeded {
                            reason: "active varlen bytes exceed MAX_BLOCK_RAW_BYTES",
                        });
                    }
                    out_bytes.extend_from_slice(&data[s..e]);
                } else if out_nulls.is_none() {
                    let total_active: usize = mask
                        .iter_ones()
                        .take_while(|&r| r < row_count)
                        .map(|r| (offsets[r + 1] - offsets[r]) as usize)
                        .sum();
                    let mut bm = Bitmap::new_ones(total_active);
                    let _ = bm.set(active_idx, false);
                    out_nulls = Some(bm);
                } else if let Some(bm) = out_nulls.as_mut() {
                    let _ = bm.set(active_idx, false);
                }
                let end_off =
                    u32::try_from(out_bytes.len()).map_err(|_| FormatError::BoundsExceeded {
                        reason: "active varlen offset exceeds u32::MAX",
                    })?;
                out_offsets.push(end_off);
                active_idx += 1;
            }
        }
        Ok((out_offsets, out_bytes, out_nulls))
    }

    /// Evaluates a substring matcher over `active_mask`, completely skipping sub-chunks with
    /// zero active non-null rows.
    pub(crate) fn eval_substring<F>(
        &self,
        active_mask: &Bitmap,
        nulls: Option<&Bitmap>,
        mut matches: F,
    ) -> Result<Bitmap, FormatError>
    where
        F: FnMut(&[u8]) -> bool,
    {
        let mut out = Bitmap::new_zeroed(self.row_count);
        let mut scratch = Vec::new();
        let mut chunk_rows_buf: Vec<usize> = Vec::with_capacity(self.rows_per_chunk.min(64));
        let mut iter = active_mask
            .iter_ones()
            .take_while(|&r| r < self.row_count)
            .peekable();
        while let Some(&first_row) = iter.peek() {
            let chunk_idx = first_row / self.rows_per_chunk;
            let chunk_start = chunk_idx * self.rows_per_chunk;
            let chunk_end = (chunk_start + self.rows_per_chunk).min(self.row_count);

            chunk_rows_buf.clear();
            while let Some(&r) = iter.peek() {
                if r >= chunk_end {
                    break;
                }
                let _ = iter.next();
                if nulls.is_none_or(|bm| bm.get(r)) {
                    chunk_rows_buf.push(r);
                }
            }
            if chunk_rows_buf.is_empty() {
                continue;
            }
            let (raw, offs_bytes) = Self::decompress_chunk_into(
                self.payload,
                self.chunks[chunk_idx],
                chunk_end - chunk_start,
                &mut scratch,
            )?;
            let off_raw = &raw[..offs_bytes];
            let data = &raw[offs_bytes..];
            for &row in &chunk_rows_buf {
                let local = row - chunk_start;
                let s = read_u32_le_at(off_raw, local);
                let e = read_u32_le_at(off_raw, local + 1);
                if matches(&data[s..e]) {
                    let _ = out.set(row, true);
                }
            }
        }
        Ok(out)
    }

    /// Zero-copy parallel decode of all rows across sub-chunks with a shared atomic
    /// `MAX_BLOCK_RAW_BYTES` DoS budget across workers.
    pub(crate) fn decode_all_parallel_bytes(
        body: Bytes,
        payload_base: usize,
        row_count: usize,
        max_total_bytes: usize,
        threads: usize,
    ) -> Result<(Vec<u32>, Vec<u8>), FormatError> {
        struct AllTask {
            meta: PlainSubchunkMeta,
            chunk_rows: usize,
        }
        struct Ctx {
            body: Bytes,
            payload_start: usize,
            max_bytes: usize,
            decoded_total: AtomicUsize,
        }

        let max_bytes = max_total_bytes.min(MAX_BLOCK_RAW_BYTES);
        let (rows_per_chunk, chunks, payload_start) = {
            let src = body.get(payload_base..).ok_or(FormatError::Corrupt {
                reason: "plain subchunked payload base out of bounds",
            })?;
            let view = PlainSubchunkedView::parse(src, row_count)?;
            let sum_raw: usize = view.chunks.iter().map(|c| c.raw_len as usize).sum();
            if threads <= 1 || in_parallel_scope() || view.chunks.len() < 4 || sum_raw < 128 * 1024
            {
                return view.decode_all(max_bytes);
            }
            let payload_rel =
                src.len()
                    .checked_sub(view.payload.len())
                    .ok_or(FormatError::Corrupt {
                        reason: "plain subchunked payload relative offset underflow",
                    })?;
            let payload_start =
                payload_base
                    .checked_add(payload_rel)
                    .ok_or(FormatError::BoundsExceeded {
                        reason: "plain subchunked payload start overflow",
                    })?;
            (view.rows_per_chunk, view.chunks, payload_start)
        };

        let mut tasks = Vec::with_capacity(chunks.len());
        for (chunk_idx, meta) in chunks.into_iter().enumerate() {
            let r_start = chunk_idx * rows_per_chunk;
            let r_end = (r_start + rows_per_chunk).min(row_count);
            tasks.push(AllTask {
                meta,
                chunk_rows: r_end - r_start,
            });
        }

        let ctx = Ctx {
            body,
            payload_start,
            max_bytes,
            decoded_total: AtomicUsize::new(0),
        };
        let parts: Vec<(Vec<u32>, Vec<u8>)> =
            parallel_map_in_order_static_with_ctx(ctx, tasks, threads, |ctx, worker| {
                worker.run_with_init(
                    || Ok(Vec::new()),
                    |scratch, task| {
                        let payload =
                            ctx.body
                                .get(ctx.payload_start..)
                                .ok_or(FormatError::Corrupt {
                                    reason: "plain subchunked parallel payload out of bounds",
                                })?;
                        let (raw, offs_bytes) = Self::decompress_chunk_into(
                            payload,
                            task.meta,
                            task.chunk_rows,
                            scratch,
                        )?;
                        let data_len = raw.len() - offs_bytes;
                        let prev = ctx.decoded_total.fetch_add(data_len, Ordering::AcqRel);
                        if prev.saturating_add(data_len) > ctx.max_bytes {
                            return Err(FormatError::BoundsExceeded {
                                reason: "plain subchunked decoded bytes exceed MAX_BLOCK_RAW_BYTES",
                            });
                        }
                        let off_raw = &raw[..offs_bytes];
                        let mut rel_offs = Vec::with_capacity(task.chunk_rows);
                        for local in 1..=task.chunk_rows {
                            rel_offs.push(read_u32_le_at(off_raw, local) as u32);
                        }
                        Ok((rel_offs, raw[offs_bytes..].to_vec()))
                    },
                )
            })?;

        let mut total_bytes = 0usize;
        for (_, data) in &parts {
            total_bytes =
                total_bytes
                    .checked_add(data.len())
                    .ok_or(FormatError::BoundsExceeded {
                        reason: "plain subchunked decoded bytes overflow",
                    })?;
            if total_bytes > max_bytes {
                return Err(FormatError::BoundsExceeded {
                    reason: "plain subchunked decoded bytes exceed MAX_BLOCK_RAW_BYTES",
                });
            }
        }
        let _ = u32::try_from(total_bytes).map_err(|_| FormatError::BoundsExceeded {
            reason: "plain subchunked decoded offset exceeds u32::MAX",
        })?;

        let mut out_offsets = Vec::with_capacity(row_count + 1);
        out_offsets.push(0u32);
        let mut out_bytes = Vec::with_capacity(total_bytes);
        for (rel_offs, data) in parts {
            let base = out_bytes.len() as u32;
            out_bytes.extend_from_slice(&data);
            for rel in rel_offs {
                out_offsets.push(base + rel);
            }
        }
        Ok((out_offsets, out_bytes))
    }

    /// Zero-copy parallel selective decode across touched sub-chunks with a shared atomic
    /// `MAX_BLOCK_RAW_BYTES` DoS budget across workers.
    pub(crate) fn decode_selected_parallel_bytes(
        body: Bytes,
        payload_base: usize,
        row_count: usize,
        mask: &Bitmap,
        nulls: Option<&Bitmap>,
        max_total_bytes: usize,
        threads: usize,
    ) -> Result<(Vec<u32>, Vec<u8>), FormatError> {
        struct SelectedTask {
            chunk_start: usize,
            meta: PlainSubchunkMeta,
            chunk_rows: usize,
            active_locals: Vec<u16>,
        }
        struct SelectedOut {
            chunk_start: usize,
            active_locals: Vec<u16>,
            row_lens: Vec<u32>,
            chunk_bytes: Vec<u8>,
        }
        struct Ctx {
            body: Bytes,
            payload_start: usize,
            max_bytes: usize,
            decoded_total: AtomicUsize,
        }

        let max_bytes = max_total_bytes.min(MAX_BLOCK_RAW_BYTES);
        if mask.len() != row_count {
            return Err(FormatError::Corrupt {
                reason: "selection mask length mismatch",
            });
        }
        if nulls.is_some_and(|bm| bm.len() != row_count) {
            return Err(FormatError::Corrupt {
                reason: "null bitmap length mismatch",
            });
        }

        let (tasks, payload_start) = {
            let src = body.get(payload_base..).ok_or(FormatError::Corrupt {
                reason: "plain subchunked payload base out of bounds",
            })?;
            let view = PlainSubchunkedView::parse(src, row_count)?;
            if threads <= 1 || in_parallel_scope() {
                return view.decode_selected(mask, nulls, max_bytes);
            }
            if mask.count_ones() == 0 {
                return Ok((vec![0u32; row_count + 1], Vec::new()));
            }

            let mut tasks: Vec<SelectedTask> = Vec::new();
            let mut touched_raw_bytes = 0usize;
            let mut iter = mask.iter_ones().take_while(|&r| r < row_count).peekable();
            while let Some(&first_row) = iter.peek() {
                let chunk_idx = first_row / view.rows_per_chunk;
                let chunk_start = chunk_idx * view.rows_per_chunk;
                let chunk_end = (chunk_start + view.rows_per_chunk).min(row_count);
                let mut active_locals = Vec::new();
                while let Some(&r) = iter.peek() {
                    if r >= chunk_end {
                        break;
                    }
                    let _ = iter.next();
                    if nulls.is_none_or(|bm| bm.get(r)) {
                        active_locals.push((r - chunk_start) as u16);
                    }
                }
                if !active_locals.is_empty() {
                    let meta = view.chunks[chunk_idx];
                    touched_raw_bytes = touched_raw_bytes.saturating_add(meta.raw_len as usize);
                    tasks.push(SelectedTask {
                        chunk_start,
                        meta,
                        chunk_rows: chunk_end - chunk_start,
                        active_locals,
                    });
                }
            }
            if tasks.is_empty() {
                return Ok((vec![0u32; row_count + 1], Vec::new()));
            }
            if tasks.len() < 4 || touched_raw_bytes < 128 * 1024 {
                return view.decode_selected(mask, nulls, max_bytes);
            }
            let payload_rel =
                src.len()
                    .checked_sub(view.payload.len())
                    .ok_or(FormatError::Corrupt {
                        reason: "plain subchunked payload relative offset underflow",
                    })?;
            let payload_start =
                payload_base
                    .checked_add(payload_rel)
                    .ok_or(FormatError::BoundsExceeded {
                        reason: "plain subchunked payload start overflow",
                    })?;
            (tasks, payload_start)
        };

        let ctx = Ctx {
            body,
            payload_start,
            max_bytes,
            decoded_total: AtomicUsize::new(0),
        };
        let parts: Vec<SelectedOut> =
            parallel_map_in_order_static_with_ctx(ctx, tasks, threads, |ctx, worker| {
                worker.run_with_init(
                    || Ok(Vec::new()),
                    |scratch, task| {
                        let payload =
                            ctx.body
                                .get(ctx.payload_start..)
                                .ok_or(FormatError::Corrupt {
                                    reason: "plain subchunked parallel payload out of bounds",
                                })?;
                        let (raw, offs_bytes) = Self::decompress_chunk_into(
                            payload,
                            task.meta,
                            task.chunk_rows,
                            scratch,
                        )?;
                        let off_raw = &raw[..offs_bytes];
                        let data = &raw[offs_bytes..];

                        let mut row_lens = Vec::with_capacity(task.active_locals.len());
                        let mut total_chunk_bytes = 0usize;
                        for &local_u16 in &task.active_locals {
                            let local = usize::from(local_u16);
                            let s = read_u32_le_at(off_raw, local);
                            let e = read_u32_le_at(off_raw, local + 1);
                            let vlen = e - s;
                            total_chunk_bytes = total_chunk_bytes.checked_add(vlen).ok_or(
                                FormatError::BoundsExceeded {
                                    reason: "plain subchunked selected bytes overflow",
                                },
                            )?;
                            row_lens.push(vlen as u32);
                        }
                        let prev = ctx
                            .decoded_total
                            .fetch_add(total_chunk_bytes, Ordering::AcqRel);
                        if prev.saturating_add(total_chunk_bytes) > ctx.max_bytes {
                            return Err(FormatError::BoundsExceeded {
                                reason: "plain subchunked decoded bytes exceed MAX_BLOCK_RAW_BYTES",
                            });
                        }
                        let mut chunk_bytes = Vec::with_capacity(total_chunk_bytes);
                        for &local_u16 in &task.active_locals {
                            let local = usize::from(local_u16);
                            let s = read_u32_le_at(off_raw, local);
                            let e = read_u32_le_at(off_raw, local + 1);
                            chunk_bytes.extend_from_slice(&data[s..e]);
                        }
                        Ok(SelectedOut {
                            chunk_start: task.chunk_start,
                            active_locals: task.active_locals,
                            row_lens,
                            chunk_bytes,
                        })
                    },
                )
            })?;

        let mut total_bytes = 0usize;
        for part in &parts {
            total_bytes = total_bytes.checked_add(part.chunk_bytes.len()).ok_or(
                FormatError::BoundsExceeded {
                    reason: "plain subchunked selected bytes overflow",
                },
            )?;
            if total_bytes > max_bytes {
                return Err(FormatError::BoundsExceeded {
                    reason: "plain subchunked decoded bytes exceed MAX_BLOCK_RAW_BYTES",
                });
            }
        }
        let _ = u32::try_from(total_bytes).map_err(|_| FormatError::BoundsExceeded {
            reason: "plain subchunked decoded offset exceeds u32::MAX",
        })?;

        let mut out_offsets = Vec::with_capacity(row_count + 1);
        out_offsets.push(0u32);
        let mut out_bytes = Vec::with_capacity(total_bytes);
        let mut cur_off = 0u32;
        for part in parts {
            out_bytes.extend_from_slice(&part.chunk_bytes);
            for (local_u16, rlen) in part.active_locals.into_iter().zip(part.row_lens) {
                let row = part.chunk_start + usize::from(local_u16);
                if out_offsets.len() <= row {
                    out_offsets.resize(row + 1, cur_off);
                }
                cur_off = cur_off
                    .checked_add(rlen)
                    .ok_or(FormatError::BoundsExceeded {
                        reason: "plain subchunked decoded offset overflow",
                    })?;
                out_offsets.push(cur_off);
            }
        }
        if out_offsets.len() < row_count + 1 {
            out_offsets.resize(row_count + 1, cur_off);
        }
        Ok((out_offsets, out_bytes))
    }

    /// Parallel `Bytes`-backed `take` decoder for `PlainSubchunked` blocks: decompresses
    /// `>= 2` touched sub-chunks concurrently across `threads` outside an existing parallel scope
    /// and stitches the compact `indices.len()`-row result in exact `indices` order.
    pub(crate) fn decode_take_parallel_bytes(
        body: Bytes,
        payload_base: usize,
        row_count: usize,
        indices: &[usize],
        compact_nulls: Option<&Bitmap>,
        max_total_bytes: usize,
        threads: usize,
    ) -> Result<(Vec<u32>, Vec<u8>), FormatError> {
        struct TakeChunkTask {
            chunk_idx: usize,
            meta: PlainSubchunkMeta,
            chunk_rows: usize,
            /// Unique local row indices requested inside this chunk.
            locals: Vec<u16>,
        }
        struct TakeChunkOut {
            chunk_idx: usize,
            /// `(local_u16, start, end)` in `chunk_bytes`.
            spans: Vec<(u16, u32, u32)>,
            chunk_bytes: Vec<u8>,
        }
        struct Ctx {
            body: Bytes,
            payload_start: usize,
        }

        if compact_nulls.is_some_and(|bm| bm.len() != indices.len()) {
            return Err(FormatError::Corrupt {
                reason: "plain subchunked take null bitmap length mismatch",
            });
        }
        let max_bytes = max_total_bytes.min(MAX_BLOCK_RAW_BYTES);
        let (tasks, rows_per_chunk, payload_start) = {
            let src = body.get(payload_base..).ok_or(FormatError::Corrupt {
                reason: "plain subchunked take payload base out of bounds",
            })?;
            let view = PlainSubchunkedView::parse(src, row_count)?;
            let mut by_chunk: std::collections::BTreeMap<usize, Vec<u16>> =
                std::collections::BTreeMap::new();
            for (pos, &row) in indices.iter().enumerate() {
                if row >= row_count {
                    return Err(FormatError::Corrupt {
                        reason: "plain subchunked take index out of bounds",
                    });
                }
                if compact_nulls.is_some_and(|bm| !bm.get(pos)) {
                    continue;
                }
                let ci = row / view.rows_per_chunk;
                let local = (row - ci * view.rows_per_chunk) as u16;
                by_chunk.entry(ci).or_default().push(local);
            }
            if by_chunk.is_empty() {
                return Ok((vec![0u32; indices.len() + 1], Vec::new()));
            }
            if threads <= 1 || in_parallel_scope() || by_chunk.len() < 2 {
                // Build full-length null bitmap only if needed; otherwise fall back to `NullRef::None`
                // and zero out null positions using `compact_nulls`.
                let mut scratch = Vec::new();
                let mut out_offsets = Vec::with_capacity(indices.len() + 1);
                out_offsets.push(0u32);
                let mut out_bytes = Vec::new();
                let chunks_monotonic = indices
                    .windows(2)
                    .all(|w| w[0] / view.rows_per_chunk <= w[1] / view.rows_per_chunk);
                if chunks_monotonic {
                    let mut i = 0usize;
                    while i < indices.len() {
                        let ci = indices[i] / view.rows_per_chunk;
                        let chunk_start = ci * view.rows_per_chunk;
                        let chunk_end = (chunk_start + view.rows_per_chunk).min(row_count);
                        let group_start = i;
                        let mut any_valid = false;
                        while i < indices.len() && indices[i] / view.rows_per_chunk == ci {
                            if compact_nulls.is_none_or(|bm| bm.get(i)) {
                                any_valid = true;
                            }
                            i += 1;
                        }
                        let group_len = i - group_start;
                        if any_valid {
                            let (raw, offs_bytes) = Self::decompress_chunk_into(
                                view.payload,
                                view.chunks[ci],
                                chunk_end - chunk_start,
                                &mut scratch,
                            )?;
                            let off_raw = &raw[..offs_bytes];
                            let data = &raw[offs_bytes..];
                            for (offset_in_group, &row) in
                                indices[group_start..i].iter().enumerate()
                            {
                                let pos = group_start + offset_in_group;
                                if compact_nulls.is_none_or(|bm| bm.get(pos)) {
                                    let local = row - chunk_start;
                                    let s = read_u32_le_at(off_raw, local);
                                    let e = read_u32_le_at(off_raw, local + 1);
                                    let vlen = e - s;
                                    if out_bytes
                                        .len()
                                        .checked_add(vlen)
                                        .is_none_or(|n| n > max_bytes)
                                    {
                                        return Err(FormatError::BoundsExceeded {
                                            reason: "plain subchunked take decoded bytes exceed MAX_BLOCK_RAW_BYTES",
                                        });
                                    }
                                    out_bytes.extend_from_slice(&data[s..e]);
                                }
                                let end_off = u32::try_from(out_bytes.len()).map_err(|_| {
                                    FormatError::BoundsExceeded {
                                        reason: "plain subchunked take offset exceeds u32::MAX",
                                    }
                                })?;
                                out_offsets.push(end_off);
                            }
                        } else {
                            let cur_off = u32::try_from(out_bytes.len()).map_err(|_| {
                                FormatError::BoundsExceeded {
                                    reason: "plain subchunked take offset exceeds u32::MAX",
                                }
                            })?;
                            out_offsets.resize(out_offsets.len() + group_len, cur_off);
                        }
                    }
                    return Ok((out_offsets, out_bytes));
                }

                let mut cache: HashMap<usize, (Vec<u8>, usize)> = HashMap::new();
                let mut cached_bytes = 0usize;
                for (pos, &row) in indices.iter().enumerate() {
                    if compact_nulls.is_none_or(|bm| bm.get(pos)) {
                        let ci = row / view.rows_per_chunk;
                        let chunk_start = ci * view.rows_per_chunk;
                        let chunk_end = (chunk_start + view.rows_per_chunk).min(row_count);
                        let (raw, offs_bytes) = if let Some(entry) = cache.get(&ci) {
                            entry
                        } else {
                            let meta = view.chunks[ci];
                            cached_bytes = cached_bytes.checked_add(meta.raw_len as usize).ok_or(
                                FormatError::BoundsExceeded {
                                    reason: "plain subchunked take cache overflow",
                                },
                            )?;
                            if cached_bytes > MAX_BLOCK_RAW_BYTES {
                                return Err(FormatError::BoundsExceeded {
                                    reason: "plain subchunked take cache exceeds MAX_BLOCK_RAW_BYTES",
                                });
                            }
                            let (raw_slice, offs_bytes) = Self::decompress_chunk_into(
                                view.payload,
                                meta,
                                chunk_end - chunk_start,
                                &mut scratch,
                            )?;
                            cache
                                .entry(ci)
                                .or_insert_with(|| (raw_slice.to_vec(), offs_bytes))
                        };
                        let local = row - chunk_start;
                        let off_raw = &raw[..*offs_bytes];
                        let data = &raw[*offs_bytes..];
                        let s = read_u32_le_at(off_raw, local);
                        let e = read_u32_le_at(off_raw, local + 1);
                        let vlen = e - s;
                        if out_bytes
                            .len()
                            .checked_add(vlen)
                            .is_none_or(|n| n > max_bytes)
                        {
                            return Err(FormatError::BoundsExceeded {
                                reason: "plain subchunked take decoded bytes exceed MAX_BLOCK_RAW_BYTES",
                            });
                        }
                        out_bytes.extend_from_slice(&data[s..e]);
                    }
                    let end_off = u32::try_from(out_bytes.len()).map_err(|_| {
                        FormatError::BoundsExceeded {
                            reason: "plain subchunked take offset exceeds u32::MAX",
                        }
                    })?;
                    out_offsets.push(end_off);
                }
                return Ok((out_offsets, out_bytes));
            }
            let mut tasks = Vec::with_capacity(by_chunk.len());
            for (ci, mut locals) in by_chunk {
                locals.sort_unstable();
                locals.dedup();
                let chunk_start = ci * view.rows_per_chunk;
                let chunk_end = (chunk_start + view.rows_per_chunk).min(row_count);
                tasks.push(TakeChunkTask {
                    chunk_idx: ci,
                    meta: view.chunks[ci],
                    chunk_rows: chunk_end - chunk_start,
                    locals,
                });
            }
            let payload_rel =
                src.len()
                    .checked_sub(view.payload.len())
                    .ok_or(FormatError::Corrupt {
                        reason: "plain subchunked payload relative offset underflow",
                    })?;
            let payload_start =
                payload_base
                    .checked_add(payload_rel)
                    .ok_or(FormatError::BoundsExceeded {
                        reason: "plain subchunked payload start overflow",
                    })?;
            (tasks, view.rows_per_chunk, payload_start)
        };

        let workers = threads.min(tasks.len());
        let ctx = Ctx {
            body,
            payload_start,
        };
        let parts: Vec<TakeChunkOut> =
            parallel_map_in_order_static_with_ctx(ctx, tasks, workers, |ctx, worker| {
                worker.run_with_init(
                    || Ok(Vec::new()),
                    |scratch, task| {
                        let payload =
                            ctx.body
                                .get(ctx.payload_start..)
                                .ok_or(FormatError::Corrupt {
                                    reason: "plain subchunked take parallel payload out of bounds",
                                })?;
                        let (raw, offs_bytes) = Self::decompress_chunk_into(
                            payload,
                            task.meta,
                            task.chunk_rows,
                            scratch,
                        )?;
                        let off_raw = &raw[..offs_bytes];
                        let data = &raw[offs_bytes..];
                        let mut spans = Vec::with_capacity(task.locals.len());
                        let mut chunk_bytes = Vec::new();
                        for &local_u16 in &task.locals {
                            let local = usize::from(local_u16);
                            let s = read_u32_le_at(off_raw, local);
                            let e = read_u32_le_at(off_raw, local + 1);
                            let dst_s = u32::try_from(chunk_bytes.len()).map_err(|_| {
                                FormatError::BoundsExceeded {
                                    reason: "plain subchunked take chunk offset exceeds u32::MAX",
                                }
                            })?;
                            chunk_bytes.extend_from_slice(&data[s..e]);
                            let dst_e = u32::try_from(chunk_bytes.len()).map_err(|_| {
                                FormatError::BoundsExceeded {
                                    reason: "plain subchunked take chunk offset exceeds u32::MAX",
                                }
                            })?;
                            spans.push((local_u16, dst_s, dst_e));
                        }
                        Ok(TakeChunkOut {
                            chunk_idx: task.chunk_idx,
                            spans,
                            chunk_bytes,
                        })
                    },
                )
            })?;

        let mut by_chunk_idx: HashMap<usize, usize> = HashMap::with_capacity(parts.len());
        for (slot, part) in parts.iter().enumerate() {
            by_chunk_idx.insert(part.chunk_idx, slot);
        }

        let mut out_offsets = Vec::with_capacity(indices.len() + 1);
        out_offsets.push(0u32);
        let mut out_bytes = Vec::new();
        for (pos, &row) in indices.iter().enumerate() {
            if compact_nulls.is_none_or(|bm| bm.get(pos)) {
                let ci = row / rows_per_chunk;
                let local_u16 = (row - ci * rows_per_chunk) as u16;
                let part = &parts[*by_chunk_idx.get(&ci).ok_or(FormatError::Corrupt {
                    reason: "missing plain subchunked take part",
                })?];
                let idx = part
                    .spans
                    .binary_search_by_key(&local_u16, |&(l, _, _)| l)
                    .map_err(|_| FormatError::Corrupt {
                        reason: "missing plain subchunked take local row",
                    })?;
                let (_, s, e) = part.spans[idx];
                let slice = &part.chunk_bytes[s as usize..e as usize];
                if out_bytes
                    .len()
                    .checked_add(slice.len())
                    .is_none_or(|n| n > max_bytes)
                {
                    return Err(FormatError::BoundsExceeded {
                        reason: "plain subchunked take decoded bytes exceed MAX_BLOCK_RAW_BYTES",
                    });
                }
                out_bytes.extend_from_slice(slice);
            }
            let end_off =
                u32::try_from(out_bytes.len()).map_err(|_| FormatError::BoundsExceeded {
                    reason: "plain subchunked take offset exceeds u32::MAX",
                })?;
            out_offsets.push(end_off);
        }
        Ok((out_offsets, out_bytes))
    }
}

fn decode_plain_map(body: &[u8], row_count: usize) -> Result<DecodedFlat, FormatError> {
    let offsets_count = row_count
        .checked_add(1)
        .ok_or(FormatError::BoundsExceeded {
            reason: "plain map offsets count overflow",
        })?;
    let offsets_bytes = check_mul(offsets_count, 4, "plain map offsets size overflow")?;
    if body.len() < offsets_bytes {
        return Err(FormatError::Corrupt {
            reason: "truncated plain map offsets",
        });
    }
    let mut offsets = Vec::with_capacity(offsets_count);
    let mut prev = 0u32;
    for (idx, &chunk) in body[..offsets_bytes].as_chunks::<4>().0.iter().enumerate() {
        let v = u32::from_le_bytes(chunk);
        if (idx == 0 && v != 0) || v < prev {
            return Err(FormatError::Corrupt {
                reason: "non-monotonic plain map offsets",
            });
        }
        prev = v;
        offsets.push(v);
    }
    let entry_count = prev as usize;
    if entry_count > MAX_BLOCK_RAW_BYTES {
        return Err(FormatError::BoundsExceeded {
            reason: "plain map entry_count exceeds MAX_BLOCK_RAW_BYTES",
        });
    }
    let rest = &body[offsets_bytes..];
    if entry_count == 0 {
        if !rest.is_empty() {
            return Err(FormatError::Corrupt {
                reason: "trailing bytes in empty plain map",
            });
        }
        let map = MapUtf8Buffer::try_new(
            offsets,
            RawUtf8Buffer::empty(),
            RawUtf8Buffer::empty(),
            None,
        )?;
        return Ok(DecodedFlat::MapUtf8(Box::new(map)));
    }

    let Some(&has_vn) = rest.first() else {
        return Err(FormatError::Corrupt {
            reason: "truncated plain map value_nulls flag",
        });
    };
    let rest = &rest[1..];
    let (val_nulls, rest) = match has_vn {
        0 => (None, rest),
        1 => {
            let vn_bytes = entry_count.div_ceil(8);
            if rest.len() < vn_bytes {
                return Err(FormatError::Corrupt {
                    reason: "truncated plain map value_nulls bitmap",
                });
            }
            let bm = Bitmap::from_bytes(&rest[..vn_bytes], entry_count)?;
            (Some(bm), &rest[vn_bytes..])
        }
        _ => {
            return Err(FormatError::Corrupt {
                reason: "invalid plain map value_nulls flag",
            });
        }
    };

    if rest.len() < 4 {
        return Err(FormatError::Corrupt {
            reason: "truncated plain map keys_bytes_len",
        });
    }
    let keys_bytes_len = u32::from_le_bytes([rest[0], rest[1], rest[2], rest[3]]) as usize;
    if keys_bytes_len > MAX_BLOCK_RAW_BYTES {
        return Err(FormatError::BoundsExceeded {
            reason: "plain map keys_bytes_len exceeds MAX_BLOCK_RAW_BYTES",
        });
    }
    let rest = &rest[4..];

    let kv_offsets_count = entry_count
        .checked_add(1)
        .ok_or(FormatError::BoundsExceeded {
            reason: "plain map kv offsets overflow",
        })?;
    let kv_offsets_bytes = check_mul(kv_offsets_count, 4, "plain map kv offsets size overflow")?;
    let keys_total =
        kv_offsets_bytes
            .checked_add(keys_bytes_len)
            .ok_or(FormatError::BoundsExceeded {
                reason: "plain map keys section overflow",
            })?;
    let min_needed =
        keys_total
            .checked_add(kv_offsets_bytes)
            .ok_or(FormatError::BoundsExceeded {
                reason: "plain map total payload overflow",
            })?;
    if rest.len() < min_needed {
        return Err(FormatError::Corrupt {
            reason: "truncated plain map keys/values payload",
        });
    }

    let mut key_offsets = Vec::with_capacity(kv_offsets_count);
    for &chunk in rest[..kv_offsets_bytes].as_chunks::<4>().0 {
        key_offsets.push(u32::from_le_bytes(chunk));
    }
    let key_bytes = rest[kv_offsets_bytes..keys_total].to_vec();
    let keys = RawUtf8Buffer::try_new(key_offsets, key_bytes)?;

    let v_rest = &rest[keys_total..];
    let val_bytes_len = v_rest.len() - kv_offsets_bytes;
    if val_bytes_len > MAX_BLOCK_RAW_BYTES {
        return Err(FormatError::BoundsExceeded {
            reason: "plain map values exceed MAX_BLOCK_RAW_BYTES",
        });
    }
    let mut val_offsets = Vec::with_capacity(kv_offsets_count);
    for &chunk in v_rest[..kv_offsets_bytes].as_chunks::<4>().0 {
        val_offsets.push(u32::from_le_bytes(chunk));
    }
    let val_bytes = v_rest[kv_offsets_bytes..].to_vec();
    let vals = RawUtf8Buffer::try_new(val_offsets, val_bytes)?;

    let map = MapUtf8Buffer::try_new(offsets, keys, vals, val_nulls)?;
    Ok(DecodedFlat::MapUtf8(Box::new(map)))
}

pub(crate) fn validate_plain_offsets_raw(
    offsets_bytes: &[u8],
    expected_last: usize,
) -> Result<(), FormatError> {
    let chunks = offsets_bytes.as_chunks::<4>().0;
    let mut prev = 0u32;
    for (idx, &chunk) in chunks.iter().enumerate() {
        let v = u32::from_le_bytes(chunk);
        if (idx == 0 && v != 0) || v < prev {
            return Err(FormatError::Corrupt {
                reason: "non-monotonic plain varlen offsets",
            });
        }
        prev = v;
    }
    if prev as usize != expected_last {
        return Err(FormatError::Corrupt {
            reason: "plain varlen last offset does not match data length",
        });
    }
    Ok(())
}

#[inline]
pub(crate) fn read_u32_le_at(raw: &[u8], idx: usize) -> usize {
    let off = idx * 4;
    u32::from_le_bytes([raw[off], raw[off + 1], raw[off + 2], raw[off + 3]]) as usize
}

pub(crate) fn decode_plain_varlen_selected(
    body: &[u8],
    row_count: usize,
    mask: &Bitmap,
    nulls: Option<&Bitmap>,
) -> Result<(Vec<u32>, Vec<u8>), FormatError> {
    if mask.len() != row_count {
        return Err(FormatError::Corrupt {
            reason: "selection mask length mismatch",
        });
    }
    if nulls.is_some_and(|bm| bm.len() != row_count) {
        return Err(FormatError::Corrupt {
            reason: "null bitmap length mismatch",
        });
    }
    let offsets_count = row_count
        .checked_add(1)
        .ok_or(FormatError::BoundsExceeded {
            reason: "plain varlen offsets count overflow",
        })?;
    let offsets_bytes = check_mul(offsets_count, 4, "plain varlen offsets size overflow")?;
    if body.len() < offsets_bytes {
        return Err(FormatError::Corrupt {
            reason: "truncated plain varlen offsets",
        });
    }
    let data_len = body.len() - offsets_bytes;
    if data_len > MAX_BLOCK_RAW_BYTES {
        return Err(FormatError::BoundsExceeded {
            reason: "plain varlen data exceeds MAX_BLOCK_RAW_BYTES",
        });
    }
    let off_raw = &body[..offsets_bytes];
    validate_plain_offsets_raw(off_raw, data_len)?;
    let data = &body[offsets_bytes..];

    let mut out_offsets = Vec::with_capacity(row_count + 1);
    out_offsets.push(0u32);
    let mut out_bytes = Vec::new();
    for row in mask.iter_ones() {
        if row >= row_count {
            break;
        }
        let cur_off = out_bytes.len() as u32;
        if out_offsets.len() <= row {
            out_offsets.resize(row + 1, cur_off);
        }
        if nulls.is_none_or(|bm| bm.get(row)) {
            let start = read_u32_le_at(off_raw, row);
            let end = read_u32_le_at(off_raw, row + 1);
            out_bytes.extend_from_slice(&data[start..end]);
        }
        out_offsets.push(out_bytes.len() as u32);
    }
    let tail_off = out_bytes.len() as u32;
    if out_offsets.len() < row_count + 1 {
        out_offsets.resize(row_count + 1, tail_off);
    }
    Ok((out_offsets, out_bytes))
}

pub(crate) fn decode_plain_map_selected(
    body: &[u8],
    row_count: usize,
    mask: &Bitmap,
) -> Result<DecodedFlat, FormatError> {
    if mask.len() != row_count {
        return Err(FormatError::Corrupt {
            reason: "selection mask length mismatch",
        });
    }
    let offsets_count = row_count
        .checked_add(1)
        .ok_or(FormatError::BoundsExceeded {
            reason: "plain map offsets count overflow",
        })?;
    let offsets_bytes = check_mul(offsets_count, 4, "plain map offsets size overflow")?;
    if body.len() < offsets_bytes {
        return Err(FormatError::Corrupt {
            reason: "truncated plain map offsets",
        });
    }
    let row_off_raw = &body[..offsets_bytes];
    let mut prev = 0u32;
    for (idx, &chunk) in row_off_raw.as_chunks::<4>().0.iter().enumerate() {
        let v = u32::from_le_bytes(chunk);
        if (idx == 0 && v != 0) || v < prev {
            return Err(FormatError::Corrupt {
                reason: "non-monotonic plain map offsets",
            });
        }
        prev = v;
    }
    let entry_count = prev as usize;
    if entry_count > MAX_BLOCK_RAW_BYTES {
        return Err(FormatError::BoundsExceeded {
            reason: "plain map entry_count exceeds MAX_BLOCK_RAW_BYTES",
        });
    }
    let rest = &body[offsets_bytes..];
    if entry_count == 0 {
        if !rest.is_empty() {
            return Err(FormatError::Corrupt {
                reason: "trailing bytes in empty plain map",
            });
        }
        let map = MapUtf8Buffer::try_new(
            vec![0u32; row_count + 1],
            RawUtf8Buffer::empty(),
            RawUtf8Buffer::empty(),
            None,
        )?;
        return Ok(DecodedFlat::MapUtf8(Box::new(map)));
    }

    let Some(&has_vn) = rest.first() else {
        return Err(FormatError::Corrupt {
            reason: "truncated plain map value_nulls flag",
        });
    };
    let rest = &rest[1..];
    let (val_nulls, rest) = match has_vn {
        0 => (None, rest),
        1 => {
            let vn_bytes = entry_count.div_ceil(8);
            if rest.len() < vn_bytes {
                return Err(FormatError::Corrupt {
                    reason: "truncated plain map value_nulls bitmap",
                });
            }
            let bm = Bitmap::from_bytes(&rest[..vn_bytes], entry_count)?;
            (Some(bm), &rest[vn_bytes..])
        }
        _ => {
            return Err(FormatError::Corrupt {
                reason: "invalid plain map value_nulls flag",
            });
        }
    };

    if rest.len() < 4 {
        return Err(FormatError::Corrupt {
            reason: "truncated plain map keys_bytes_len",
        });
    }
    let keys_bytes_len = u32::from_le_bytes([rest[0], rest[1], rest[2], rest[3]]) as usize;
    if keys_bytes_len > MAX_BLOCK_RAW_BYTES {
        return Err(FormatError::BoundsExceeded {
            reason: "plain map keys_bytes_len exceeds MAX_BLOCK_RAW_BYTES",
        });
    }
    let rest = &rest[4..];

    let kv_offsets_count = entry_count
        .checked_add(1)
        .ok_or(FormatError::BoundsExceeded {
            reason: "plain map kv offsets overflow",
        })?;
    let kv_offsets_bytes = check_mul(kv_offsets_count, 4, "plain map kv offsets size overflow")?;
    let keys_total =
        kv_offsets_bytes
            .checked_add(keys_bytes_len)
            .ok_or(FormatError::BoundsExceeded {
                reason: "plain map keys section overflow",
            })?;
    let min_needed =
        keys_total
            .checked_add(kv_offsets_bytes)
            .ok_or(FormatError::BoundsExceeded {
                reason: "plain map total payload overflow",
            })?;
    if rest.len() < min_needed {
        return Err(FormatError::Corrupt {
            reason: "truncated plain map keys/values payload",
        });
    }

    let key_off_raw = &rest[..kv_offsets_bytes];
    validate_plain_offsets_raw(key_off_raw, keys_bytes_len)?;
    let key_blob = &rest[kv_offsets_bytes..keys_total];

    let v_rest = &rest[keys_total..];
    let val_bytes_len = v_rest.len() - kv_offsets_bytes;
    if val_bytes_len > MAX_BLOCK_RAW_BYTES {
        return Err(FormatError::BoundsExceeded {
            reason: "plain map values exceed MAX_BLOCK_RAW_BYTES",
        });
    }
    let val_off_raw = &v_rest[..kv_offsets_bytes];
    validate_plain_offsets_raw(val_off_raw, val_bytes_len)?;
    let val_blob = &v_rest[kv_offsets_bytes..];

    let mut out_offsets = Vec::with_capacity(row_count + 1);
    out_offsets.push(0u32);
    let mut out_key_offsets = vec![0u32];
    let mut out_key_bytes = Vec::new();
    let mut out_val_offsets = vec![0u32];
    let mut out_val_bytes = Vec::new();
    let mut out_val_valid = Vec::new();

    for row in mask.iter_ones() {
        if row >= row_count {
            break;
        }
        let cur_entries = out_val_valid.len() as u32;
        if out_offsets.len() <= row {
            out_offsets.resize(row + 1, cur_entries);
        }
        let rs = read_u32_le_at(row_off_raw, row);
        let re = read_u32_le_at(row_off_raw, row + 1);
        for idx in rs..re {
            let ks = read_u32_le_at(key_off_raw, idx);
            let ke = read_u32_le_at(key_off_raw, idx + 1);
            out_key_bytes.extend_from_slice(&key_blob[ks..ke]);
            out_key_offsets.push(out_key_bytes.len() as u32);

            let vs = read_u32_le_at(val_off_raw, idx);
            let ve = read_u32_le_at(val_off_raw, idx + 1);
            out_val_bytes.extend_from_slice(&val_blob[vs..ve]);
            out_val_offsets.push(out_val_bytes.len() as u32);

            out_val_valid.push(val_nulls.as_ref().is_none_or(|bm| bm.get(idx)));
        }
        out_offsets.push(out_val_valid.len() as u32);
    }
    let tail_entries = out_val_valid.len() as u32;
    if out_offsets.len() < row_count + 1 {
        out_offsets.resize(row_count + 1, tail_entries);
    }

    let keys = RawUtf8Buffer::from_monotonic_parts(out_key_offsets, out_key_bytes);
    let vals = RawUtf8Buffer::from_monotonic_parts(out_val_offsets, out_val_bytes);
    let out_val_nulls = if out_val_valid.iter().all(|&b| b) {
        None
    } else {
        Some(Bitmap::from_bools(&out_val_valid))
    };
    let map = MapUtf8Buffer::try_new(out_offsets, keys, vals, out_val_nulls)?;
    Ok(DecodedFlat::MapUtf8(Box::new(map)))
}

/// Decodes ONLY keys from a `Plain`-encoded `MapUtf8` block body, emitting empty `""`
/// placeholder values and skipping value byte validation/copies.
pub(crate) fn decode_plain_map_keys_only(
    body: &[u8],
    row_count: usize,
    mask: &Bitmap,
) -> Result<DecodedFlat, FormatError> {
    if mask.len() != row_count {
        return Err(FormatError::Corrupt {
            reason: "selection mask length mismatch",
        });
    }
    let offsets_count = row_count
        .checked_add(1)
        .ok_or(FormatError::BoundsExceeded {
            reason: "plain map offsets count overflow",
        })?;
    let offsets_bytes = check_mul(offsets_count, 4, "plain map offsets size overflow")?;
    if body.len() < offsets_bytes {
        return Err(FormatError::Corrupt {
            reason: "truncated plain map offsets",
        });
    }
    let row_off_raw = &body[..offsets_bytes];
    let mut prev = 0u32;
    for (idx, &chunk) in row_off_raw.as_chunks::<4>().0.iter().enumerate() {
        let v = u32::from_le_bytes(chunk);
        if (idx == 0 && v != 0) || v < prev {
            return Err(FormatError::Corrupt {
                reason: "non-monotonic plain map offsets",
            });
        }
        prev = v;
    }
    let entry_count = prev as usize;
    if entry_count > MAX_BLOCK_RAW_BYTES {
        return Err(FormatError::BoundsExceeded {
            reason: "plain map entry_count exceeds MAX_BLOCK_RAW_BYTES",
        });
    }
    let rest = &body[offsets_bytes..];
    if entry_count == 0 {
        if !rest.is_empty() {
            return Err(FormatError::Corrupt {
                reason: "trailing bytes in empty plain map",
            });
        }
        let map = MapUtf8Buffer::try_new(
            vec![0u32; row_count + 1],
            RawUtf8Buffer::empty(),
            RawUtf8Buffer::empty(),
            None,
        )?;
        return Ok(DecodedFlat::MapUtf8(Box::new(map)));
    }

    let Some(&has_vn) = rest.first() else {
        return Err(FormatError::Corrupt {
            reason: "truncated plain map value_nulls flag",
        });
    };
    let rest = &rest[1..];
    let rest = match has_vn {
        0 => rest,
        1 => {
            let vn_bytes = entry_count.div_ceil(8);
            if rest.len() < vn_bytes {
                return Err(FormatError::Corrupt {
                    reason: "truncated plain map value_nulls bitmap",
                });
            }
            &rest[vn_bytes..]
        }
        _ => {
            return Err(FormatError::Corrupt {
                reason: "invalid plain map value_nulls flag",
            });
        }
    };

    if rest.len() < 4 {
        return Err(FormatError::Corrupt {
            reason: "truncated plain map keys_bytes_len",
        });
    }
    let keys_bytes_len = u32::from_le_bytes([rest[0], rest[1], rest[2], rest[3]]) as usize;
    if keys_bytes_len > MAX_BLOCK_RAW_BYTES {
        return Err(FormatError::BoundsExceeded {
            reason: "plain map keys_bytes_len exceeds MAX_BLOCK_RAW_BYTES",
        });
    }
    let rest = &rest[4..];

    let kv_offsets_count = entry_count
        .checked_add(1)
        .ok_or(FormatError::BoundsExceeded {
            reason: "plain map kv offsets overflow",
        })?;
    let kv_offsets_bytes = check_mul(kv_offsets_count, 4, "plain map kv offsets size overflow")?;
    let keys_total =
        kv_offsets_bytes
            .checked_add(keys_bytes_len)
            .ok_or(FormatError::BoundsExceeded {
                reason: "plain map keys section overflow",
            })?;
    if rest.len() < keys_total {
        return Err(FormatError::Corrupt {
            reason: "truncated plain map keys payload",
        });
    }

    let key_off_raw = &rest[..kv_offsets_bytes];
    validate_plain_offsets_raw(key_off_raw, keys_bytes_len)?;
    let key_blob = &rest[kv_offsets_bytes..keys_total];

    if mask.all_ones() || mask.count_ones().saturating_mul(16) >= row_count {
        let mut out_offsets = Vec::with_capacity(row_count + 1);
        for &chunk in row_off_raw.as_chunks::<4>().0 {
            out_offsets.push(u32::from_le_bytes(chunk));
        }
        let mut out_key_offsets = Vec::with_capacity(entry_count + 1);
        for &chunk in key_off_raw.as_chunks::<4>().0 {
            out_key_offsets.push(u32::from_le_bytes(chunk));
        }
        let keys = RawUtf8Buffer::from_monotonic_parts(out_key_offsets, key_blob.to_vec());
        let vals = RawUtf8Buffer::from_monotonic_parts(vec![0u32; entry_count + 1], Vec::new());
        let map = MapUtf8Buffer::try_new(out_offsets, keys, vals, None)?;
        return Ok(DecodedFlat::MapUtf8(Box::new(map)));
    }

    let mut out_offsets = Vec::with_capacity(row_count + 1);
    out_offsets.push(0u32);
    let mut out_key_offsets = vec![0u32];
    let mut out_key_bytes = Vec::new();
    let mut out_entry_count = 0usize;

    for row in mask.iter_ones() {
        if row >= row_count {
            break;
        }
        let cur_entries = out_entry_count as u32;
        if out_offsets.len() <= row {
            out_offsets.resize(row + 1, cur_entries);
        }
        let rs = read_u32_le_at(row_off_raw, row);
        let re = read_u32_le_at(row_off_raw, row + 1);
        for idx in rs..re {
            let ks = read_u32_le_at(key_off_raw, idx);
            let ke = read_u32_le_at(key_off_raw, idx + 1);
            out_key_bytes.extend_from_slice(&key_blob[ks..ke]);
            out_key_offsets.push(out_key_bytes.len() as u32);
            out_entry_count += 1;
        }
        out_offsets.push(out_entry_count as u32);
    }
    let tail_entries = out_entry_count as u32;
    if out_offsets.len() < row_count + 1 {
        out_offsets.resize(row_count + 1, tail_entries);
    }

    let keys = RawUtf8Buffer::from_monotonic_parts(out_key_offsets, out_key_bytes);
    let vals = RawUtf8Buffer::from_monotonic_parts(vec![0u32; out_entry_count + 1], Vec::new());
    let map = MapUtf8Buffer::try_new(out_offsets, keys, vals, None)?;
    Ok(DecodedFlat::MapUtf8(Box::new(map)))
}

fn decode_plain_varlen_take(
    body: &[u8],
    row_count: usize,
    indices: &[usize],
    nulls: NullRef<'_>,
) -> Result<(Vec<u32>, Vec<u8>), FormatError> {
    nulls.check_len(row_count)?;
    let offsets_count = row_count
        .checked_add(1)
        .ok_or(FormatError::BoundsExceeded {
            reason: "plain varlen offsets count overflow",
        })?;
    let offsets_bytes = check_mul(offsets_count, 4, "plain varlen offsets size overflow")?;
    if body.len() < offsets_bytes {
        return Err(FormatError::Corrupt {
            reason: "truncated plain varlen offsets",
        });
    }
    let data_len = body.len() - offsets_bytes;
    if data_len > MAX_BLOCK_RAW_BYTES {
        return Err(FormatError::BoundsExceeded {
            reason: "plain varlen data exceeds MAX_BLOCK_RAW_BYTES",
        });
    }
    let off_raw = &body[..offsets_bytes];
    validate_plain_offsets_raw(off_raw, data_len)?;
    let data = &body[offsets_bytes..];

    let mut out_offsets = Vec::with_capacity(indices.len() + 1);
    out_offsets.push(0u32);
    let mut out_bytes = Vec::new();
    for &row in indices {
        if nulls.is_valid(row) {
            let start = read_u32_le_at(off_raw, row);
            let end = read_u32_le_at(off_raw, row + 1);
            if out_bytes
                .len()
                .checked_add(end - start)
                .is_none_or(|n| n > MAX_BLOCK_RAW_BYTES)
            {
                return Err(FormatError::BoundsExceeded {
                    reason: "plain varlen take exceeds MAX_BLOCK_RAW_BYTES",
                });
            }
            out_bytes.extend_from_slice(&data[start..end]);
        }
        let off = u32::try_from(out_bytes.len()).map_err(|_| FormatError::BoundsExceeded {
            reason: "plain varlen take offset exceeds u32::MAX",
        })?;
        out_offsets.push(off);
    }
    Ok((out_offsets, out_bytes))
}

#[inline]
fn for_bitpack_u32_spec(dt: &PhysicalType) -> Option<(usize, u8)> {
    match dt {
        PhysicalType::Int8 | PhysicalType::UInt8 => Some((1, 8)),
        PhysicalType::Int16 | PhysicalType::UInt16 => Some((2, 16)),
        PhysicalType::Int32
        | PhysicalType::UInt32
        | PhysicalType::Date32
        | PhysicalType::Time32(_) => Some((4, 32)),
        _ => None,
    }
}

#[inline]
fn is_for_bitpack_u64(dt: &PhysicalType) -> bool {
    matches!(
        dt,
        PhysicalType::Int64
            | PhysicalType::UInt64
            | PhysicalType::Date64
            | PhysicalType::Time64(_)
            | PhysicalType::Timestamp { .. }
            | PhysicalType::Duration(_)
    )
}

#[inline]
fn is_delta_bitpack_type(dt: &PhysicalType) -> bool {
    for_bitpack_u32_spec(dt).is_some() || is_for_bitpack_u64(dt)
}

#[inline]
fn for_u32_apply(base: u32, d: u32, elem_bytes: usize) -> u32 {
    match elem_bytes {
        1 => u32::from((base as u8).wrapping_add(d as u8)),
        2 => u32::from((base as u16).wrapping_add(d as u16)),
        _ => base.wrapping_add(d),
    }
}

fn parse_for_u32_header(
    body: &[u8],
    row_count: usize,
    elem_bytes: usize,
    max_bw: u8,
) -> Result<(u32, u8, &[u8]), FormatError> {
    check_mul(
        row_count,
        elem_bytes,
        "ForBitpack integer exceeds MAX_BLOCK_RAW_BYTES",
    )?;
    let hdr_len = elem_bytes + 1;
    if body.len() < hdr_len {
        return Err(FormatError::Corrupt {
            reason: "truncated ForBitpack header",
        });
    }
    let base = match elem_bytes {
        1 => u32::from(body[0]),
        2 => u32::from(u16::from_le_bytes([body[0], body[1]])),
        4 => u32::from_le_bytes([body[0], body[1], body[2], body[3]]),
        _ => {
            return Err(FormatError::Corrupt {
                reason: "invalid ForBitpack elem_bytes",
            });
        }
    };
    let bw = body[elem_bytes];
    if bw > max_bw {
        return Err(FormatError::Corrupt {
            reason: "invalid ForBitpack bit_width",
        });
    }
    let needed = packed_bytes_len(row_count, bw)?;
    if body.len() != hdr_len + needed {
        return Err(FormatError::Corrupt {
            reason: "ForBitpack length mismatch",
        });
    }
    Ok((base, bw, &body[hdr_len..]))
}

fn parse_for_u64_header(body: &[u8], row_count: usize) -> Result<(u64, u8, &[u8]), FormatError> {
    check_mul(row_count, 8, "ForBitpack u64 exceeds MAX_BLOCK_RAW_BYTES")?;
    if body.len() < 9 {
        return Err(FormatError::Corrupt {
            reason: "truncated ForBitpack u64 header",
        });
    }
    let base = u64::from_le_bytes([
        body[0], body[1], body[2], body[3], body[4], body[5], body[6], body[7],
    ]);
    let bw = body[8];
    if bw > 64 {
        return Err(FormatError::Corrupt {
            reason: "invalid u64 bit_width",
        });
    }
    let needed = packed_bytes_len(row_count, bw)?;
    if body.len() != 9 + needed {
        return Err(FormatError::Corrupt {
            reason: "ForBitpack u64 length mismatch",
        });
    }
    Ok((base, bw, &body[9..]))
}

fn parse_for_decimal128_header(
    body: &[u8],
    row_count: usize,
) -> Result<(i128, u8, &[u8]), FormatError> {
    check_mul(
        row_count,
        16,
        "ForBitpack Decimal128 exceeds MAX_BLOCK_RAW_BYTES",
    )?;
    if body.len() < 17 {
        return Err(FormatError::Corrupt {
            reason: "truncated ForBitpack Decimal128 header",
        });
    }
    let base_arr: [u8; 16] = body[0..16].try_into().map_err(|_| FormatError::Corrupt {
        reason: "invalid ForBitpack Decimal128 base",
    })?;
    let base = i128::from_le_bytes(base_arr);
    let bw = body[16];
    if bw > 64 {
        return Err(FormatError::Corrupt {
            reason: "invalid u64 bit_width",
        });
    }
    let needed = packed_bytes_len(row_count, bw)?;
    if body.len() != 17 + needed {
        return Err(FormatError::Corrupt {
            reason: "ForBitpack Decimal128 length mismatch",
        });
    }
    Ok((base, bw, &body[17..]))
}

struct DeltaI64HeaderMeta<'a> {
    is_zigzag: bool,
    bw: u8,
    num_bases: usize,
    bases_raw: &'a [u8],
    packed: &'a [u8],
}

fn validate_delta_i64_header(
    body: &[u8],
    row_count: usize,
) -> Result<DeltaI64HeaderMeta<'_>, FormatError> {
    check_mul(row_count, 8, "DeltaBitpack i64 exceeds MAX_BLOCK_RAW_BYTES")?;
    if body.len() < 2 {
        return Err(FormatError::Corrupt {
            reason: "truncated DeltaBitpack header",
        });
    }
    let is_zigzag = match body[0] {
        0 => false,
        1 => true,
        _ => {
            return Err(FormatError::Corrupt {
                reason: "invalid DeltaBitpack is_zigzag flag",
            });
        }
    };
    let bw = body[1];
    if bw > 64 {
        return Err(FormatError::Corrupt {
            reason: "invalid DeltaBitpack bit_width",
        });
    }
    let num_bases = delta_bases_len(row_count);
    let bases_bytes = check_mul(num_bases, 8, "delta bases size overflow")?;
    let deltas_bytes = packed_bytes_len(row_count, bw)?;
    let expected_total = 2usize
        .checked_add(bases_bytes)
        .and_then(|v| v.checked_add(deltas_bytes))
        .ok_or(FormatError::BoundsExceeded {
            reason: "delta block length overflow",
        })?;
    if body.len() != expected_total {
        return Err(FormatError::Corrupt {
            reason: "DeltaBitpack byte length mismatch",
        });
    }
    Ok(DeltaI64HeaderMeta {
        is_zigzag,
        bw,
        num_bases,
        bases_raw: &body[2..2 + bases_bytes],
        packed: &body[2 + bases_bytes..],
    })
}

struct DeltaI64Header<'a> {
    is_zigzag: bool,
    bw: u8,
    bases: Vec<i64>,
    packed: &'a [u8],
}

fn parse_delta_i64_header(
    body: &[u8],
    row_count: usize,
) -> Result<DeltaI64Header<'_>, FormatError> {
    let meta = validate_delta_i64_header(body, row_count)?;
    let mut bases = Vec::with_capacity(meta.num_bases);
    for &chunk in meta.bases_raw.as_chunks::<8>().0 {
        bases.push(i64::from_le_bytes(chunk));
    }
    Ok(DeltaI64Header {
        is_zigzag: meta.is_zigzag,
        bw: meta.bw,
        bases,
        packed: meta.packed,
    })
}

#[inline]
fn decode_fixed_binary_selected_const<const W: usize>(
    body: &[u8],
    row_count: usize,
    mask: &Bitmap,
    nulls: Option<&Bitmap>,
) -> Vec<u8> {
    let mut vals = vec![0u8; row_count * W];
    let src_chunks = body.as_chunks::<W>().0;
    let dst_chunks = vals.as_chunks_mut::<W>().0;
    match nulls {
        None => {
            for row in mask.iter_ones() {
                if row >= row_count {
                    break;
                }
                dst_chunks[row] = src_chunks[row];
            }
        }
        Some(bm) => {
            for row in mask.iter_ones() {
                if row >= row_count {
                    break;
                }
                if bm.get(row) {
                    dst_chunks[row] = src_chunks[row];
                }
            }
        }
    }
    vals
}

#[inline]
fn decode_fixed_binary_take_const<const W: usize>(
    body: &[u8],
    indices: &[usize],
    has_mixed_nulls: bool,
    nulls: NullRef<'_>,
) -> Vec<u8> {
    let mut vals = vec![0u8; indices.len() * W];
    let src_chunks = body.as_chunks::<W>().0;
    let dst_chunks = vals.as_chunks_mut::<W>().0;
    if !has_mixed_nulls {
        for (dst, &row) in dst_chunks.iter_mut().zip(indices.iter()) {
            *dst = src_chunks[row];
        }
    } else {
        for (dst, &row) in dst_chunks.iter_mut().zip(indices.iter()) {
            if nulls.is_valid(row) {
                *dst = src_chunks[row];
            }
        }
    }
    vals
}

fn decode_for_u32_body(
    body: &[u8],
    row_count: usize,
    elem_bytes: usize,
    max_bw: u8,
    nulls: Option<&Bitmap>,
) -> Result<Vec<u32>, FormatError> {
    let (base, bw, packed) = parse_for_u32_header(body, row_count, elem_bytes, max_bw)?;
    let mut vals = Vec::with_capacity(row_count);
    unpack_u32(packed, row_count, bw, &mut vals)?;
    for d in &mut vals {
        *d = for_u32_apply(base, *d, elem_bytes);
    }
    if let Some(bm) = nulls {
        for (i, slot) in vals.iter_mut().enumerate() {
            if !bm.get(i) {
                *slot = 0;
            }
        }
    }
    Ok(vals)
}

fn decode_for_u64_body(
    body: &[u8],
    row_count: usize,
    nulls: Option<&Bitmap>,
) -> Result<Vec<u64>, FormatError> {
    let (base, bw, packed) = parse_for_u64_header(body, row_count)?;
    let mut vals = Vec::with_capacity(row_count);
    unpack_u64(packed, row_count, bw, &mut vals)?;
    for d in &mut vals {
        *d = base.wrapping_add(*d);
    }
    if let Some(bm) = nulls {
        for (i, slot) in vals.iter_mut().enumerate() {
            if !bm.get(i) {
                *slot = 0;
            }
        }
    }
    Ok(vals)
}

fn decode_for_decimal128_body(
    body: &[u8],
    row_count: usize,
    nulls: Option<&Bitmap>,
) -> Result<Vec<i128>, FormatError> {
    let (base, bw, packed) = parse_for_decimal128_header(body, row_count)?;
    let mut deltas = Vec::with_capacity(row_count);
    unpack_u64(packed, row_count, bw, &mut deltas)?;
    let mut out = Vec::with_capacity(row_count);
    for (i, d) in deltas.into_iter().enumerate() {
        if nulls.is_some_and(|bm| !bm.get(i)) {
            out.push(0);
        } else {
            out.push(base.wrapping_add(i128::from(d)));
        }
    }
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn scatter_for_u32_selected<T: Copy + Default>(
    row_count: usize,
    mask: &Bitmap,
    nulls: Option<&Bitmap>,
    base: u32,
    bw: u8,
    elem_bytes: usize,
    packed: &[u8],
    conv: impl Fn(u32) -> T,
) -> Result<Vec<T>, FormatError> {
    let mut out = vec![T::default(); row_count];
    for row in mask.iter_ones() {
        if row >= row_count {
            break;
        }
        if nulls.is_none_or(|bm| bm.get(row)) {
            let d = unpack_u32_at(packed, row_count, bw, row)?;
            out[row] = conv(for_u32_apply(base, d, elem_bytes));
        }
    }
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn decode_for_u32_selected_flat(
    dt: &PhysicalType,
    row_count: usize,
    mask: &Bitmap,
    nulls: Option<&Bitmap>,
    base: u32,
    bw: u8,
    elem_bytes: usize,
    packed: &[u8],
) -> Result<DecodedFlat, FormatError> {
    let flat = match dt {
        PhysicalType::Int8 => DecodedFlat::Int8(scatter_for_u32_selected(
            row_count,
            mask,
            nulls,
            base,
            bw,
            elem_bytes,
            packed,
            |v| v as u8 as i8,
        )?),
        PhysicalType::UInt8 => DecodedFlat::UInt8(scatter_for_u32_selected(
            row_count,
            mask,
            nulls,
            base,
            bw,
            elem_bytes,
            packed,
            |v| v as u8,
        )?),
        PhysicalType::Int16 => DecodedFlat::Int16(scatter_for_u32_selected(
            row_count,
            mask,
            nulls,
            base,
            bw,
            elem_bytes,
            packed,
            |v| v as u16 as i16,
        )?),
        PhysicalType::UInt16 => DecodedFlat::UInt16(scatter_for_u32_selected(
            row_count,
            mask,
            nulls,
            base,
            bw,
            elem_bytes,
            packed,
            |v| v as u16,
        )?),
        PhysicalType::Int32 => DecodedFlat::Int32(scatter_for_u32_selected(
            row_count,
            mask,
            nulls,
            base,
            bw,
            elem_bytes,
            packed,
            |v| v as i32,
        )?),
        PhysicalType::UInt32 => DecodedFlat::UInt32(scatter_for_u32_selected(
            row_count,
            mask,
            nulls,
            base,
            bw,
            elem_bytes,
            packed,
            |v| v,
        )?),
        PhysicalType::Float32 => DecodedFlat::Float32(scatter_for_u32_selected(
            row_count,
            mask,
            nulls,
            base,
            bw,
            elem_bytes,
            packed,
            f32::from_bits,
        )?),
        PhysicalType::Date32 => DecodedFlat::Date32(scatter_for_u32_selected(
            row_count,
            mask,
            nulls,
            base,
            bw,
            elem_bytes,
            packed,
            |v| v as i32,
        )?),
        PhysicalType::Time32(unit) => DecodedFlat::Time32 {
            values: scatter_for_u32_selected(
                row_count,
                mask,
                nulls,
                base,
                bw,
                elem_bytes,
                packed,
                |v| v as i32,
            )?,
            unit: *unit,
        },
        _ => {
            return Err(FormatError::Corrupt {
                reason: "incompatible encoding for PhysicalType",
            });
        }
    };
    Ok(flat)
}

#[allow(clippy::too_many_arguments)]
fn scatter_for_u64_selected<T: Copy + Default>(
    row_count: usize,
    mask: &Bitmap,
    nulls: Option<&Bitmap>,
    base: u64,
    bw: u8,
    packed: &[u8],
    conv: impl Fn(u64) -> T,
) -> Result<Vec<T>, FormatError> {
    let mut out = vec![T::default(); row_count];
    for row in mask.iter_ones() {
        if row >= row_count {
            break;
        }
        if nulls.is_none_or(|bm| bm.get(row)) {
            let d = unpack_u64_at(packed, row_count, bw, row)?;
            out[row] = conv(base.wrapping_add(d));
        }
    }
    Ok(out)
}

fn decode_for_u64_selected_flat(
    dt: &PhysicalType,
    row_count: usize,
    mask: &Bitmap,
    nulls: Option<&Bitmap>,
    base: u64,
    bw: u8,
    packed: &[u8],
) -> Result<DecodedFlat, FormatError> {
    let flat = match dt {
        PhysicalType::Int64 => DecodedFlat::Int64(scatter_for_u64_selected(
            row_count,
            mask,
            nulls,
            base,
            bw,
            packed,
            |v| v as i64,
        )?),
        PhysicalType::UInt64 => DecodedFlat::UInt64(scatter_for_u64_selected(
            row_count,
            mask,
            nulls,
            base,
            bw,
            packed,
            |v| v,
        )?),
        PhysicalType::Float64 => DecodedFlat::Float64(scatter_for_u64_selected(
            row_count,
            mask,
            nulls,
            base,
            bw,
            packed,
            f64::from_bits,
        )?),
        PhysicalType::Date64 => DecodedFlat::Date64(scatter_for_u64_selected(
            row_count,
            mask,
            nulls,
            base,
            bw,
            packed,
            |v| v as i64,
        )?),
        PhysicalType::Time64(unit) => DecodedFlat::Time64 {
            values: scatter_for_u64_selected(row_count, mask, nulls, base, bw, packed, |v| {
                v as i64
            })?,
            unit: *unit,
        },
        PhysicalType::Timestamp { unit, tz } => DecodedFlat::Timestamp {
            values: scatter_for_u64_selected(row_count, mask, nulls, base, bw, packed, |v| {
                v as i64
            })?,
            unit: *unit,
            tz: tz.clone(),
        },
        PhysicalType::Duration(unit) => DecodedFlat::Duration {
            values: scatter_for_u64_selected(row_count, mask, nulls, base, bw, packed, |v| {
                v as i64
            })?,
            unit: *unit,
        },
        _ => {
            return Err(FormatError::Corrupt {
                reason: "incompatible encoding for PhysicalType",
            });
        }
    };
    Ok(flat)
}

fn u32_bits_to_decoded_flat_owned(
    dt: &PhysicalType,
    vals: Vec<u32>,
) -> Result<DecodedFlat, FormatError> {
    // Same-size/same-align `into_iter().map(...).collect()` reuses the allocation in place.
    let flat = match dt {
        PhysicalType::Int8 => DecodedFlat::Int8(vals.into_iter().map(|v| v as u8 as i8).collect()),
        PhysicalType::UInt8 => DecodedFlat::UInt8(vals.into_iter().map(|v| v as u8).collect()),
        PhysicalType::Int16 => {
            DecodedFlat::Int16(vals.into_iter().map(|v| v as u16 as i16).collect())
        }
        PhysicalType::UInt16 => DecodedFlat::UInt16(vals.into_iter().map(|v| v as u16).collect()),
        PhysicalType::Int32 => DecodedFlat::Int32(vals.into_iter().map(|v| v as i32).collect()),
        PhysicalType::UInt32 => DecodedFlat::UInt32(vals),
        PhysicalType::Float32 => {
            DecodedFlat::Float32(vals.into_iter().map(f32::from_bits).collect())
        }
        PhysicalType::Date32 => DecodedFlat::Date32(vals.into_iter().map(|v| v as i32).collect()),
        PhysicalType::Time32(unit) => DecodedFlat::Time32 {
            values: vals.into_iter().map(|v| v as i32).collect(),
            unit: *unit,
        },
        _ => {
            return Err(FormatError::Corrupt {
                reason: "incompatible encoding for PhysicalType",
            });
        }
    };
    Ok(flat)
}

fn u64_bits_to_decoded_flat_owned(
    dt: &PhysicalType,
    vals: Vec<u64>,
) -> Result<DecodedFlat, FormatError> {
    // Same-size/same-align `into_iter().map(...).collect()` reuses the allocation in place.
    let flat = match dt {
        PhysicalType::Int64 => DecodedFlat::Int64(vals.into_iter().map(|v| v as i64).collect()),
        PhysicalType::UInt64 => DecodedFlat::UInt64(vals),
        PhysicalType::Float64 => {
            DecodedFlat::Float64(vals.into_iter().map(f64::from_bits).collect())
        }
        PhysicalType::Date64 => DecodedFlat::Date64(vals.into_iter().map(|v| v as i64).collect()),
        PhysicalType::Time64(unit) => DecodedFlat::Time64 {
            values: vals.into_iter().map(|v| v as i64).collect(),
            unit: *unit,
        },
        PhysicalType::Timestamp { unit, tz } => DecodedFlat::Timestamp {
            values: vals.into_iter().map(|v| v as i64).collect(),
            unit: *unit,
            tz: tz.clone(),
        },
        PhysicalType::Duration(unit) => DecodedFlat::Duration {
            values: vals.into_iter().map(|v| v as i64).collect(),
            unit: *unit,
        },
        _ => {
            return Err(FormatError::Corrupt {
                reason: "incompatible encoding for PhysicalType",
            });
        }
    };
    Ok(flat)
}

fn delta_i64_to_decoded_flat_owned(
    dt: &PhysicalType,
    decoded: Vec<i64>,
) -> Result<DecodedFlat, FormatError> {
    let range_err = |_| FormatError::Corrupt {
        reason: "delta decoded integer out of type range",
    };
    let flat = match dt {
        PhysicalType::Int8 => DecodedFlat::Int8(
            decoded
                .into_iter()
                .map(|v| i8::try_from(v).map_err(range_err))
                .collect::<Result<Vec<_>, _>>()?,
        ),
        PhysicalType::UInt8 => DecodedFlat::UInt8(
            decoded
                .into_iter()
                .map(|v| u8::try_from(v).map_err(range_err))
                .collect::<Result<Vec<_>, _>>()?,
        ),
        PhysicalType::Int16 => DecodedFlat::Int16(
            decoded
                .into_iter()
                .map(|v| i16::try_from(v).map_err(range_err))
                .collect::<Result<Vec<_>, _>>()?,
        ),
        PhysicalType::UInt16 => DecodedFlat::UInt16(
            decoded
                .into_iter()
                .map(|v| u16::try_from(v).map_err(range_err))
                .collect::<Result<Vec<_>, _>>()?,
        ),
        PhysicalType::Int32 => DecodedFlat::Int32(
            decoded
                .into_iter()
                .map(|v| i32::try_from(v).map_err(range_err))
                .collect::<Result<Vec<_>, _>>()?,
        ),
        PhysicalType::UInt32 => DecodedFlat::UInt32(
            decoded
                .into_iter()
                .map(|v| u32::try_from(v).map_err(range_err))
                .collect::<Result<Vec<_>, _>>()?,
        ),
        PhysicalType::Date32 => DecodedFlat::Date32(
            decoded
                .into_iter()
                .map(|v| i32::try_from(v).map_err(range_err))
                .collect::<Result<Vec<_>, _>>()?,
        ),
        PhysicalType::Time32(unit) => DecodedFlat::Time32 {
            values: decoded
                .into_iter()
                .map(|v| i32::try_from(v).map_err(range_err))
                .collect::<Result<Vec<_>, _>>()?,
            unit: *unit,
        },
        PhysicalType::Int64 => DecodedFlat::Int64(decoded),
        PhysicalType::UInt64 => {
            DecodedFlat::UInt64(decoded.into_iter().map(|v| v as u64).collect())
        }
        PhysicalType::Date64 => DecodedFlat::Date64(decoded),
        PhysicalType::Time64(unit) => DecodedFlat::Time64 {
            values: decoded,
            unit: *unit,
        },
        PhysicalType::Timestamp { unit, tz } => DecodedFlat::Timestamp {
            values: decoded,
            unit: *unit,
            tz: tz.clone(),
        },
        PhysicalType::Duration(unit) => DecodedFlat::Duration {
            values: decoded,
            unit: *unit,
        },
        _ => {
            return Err(FormatError::Corrupt {
                reason: "incompatible encoding for PhysicalType",
            });
        }
    };
    Ok(flat)
}

fn scatter_or_try_map_i64<T: Copy + Default>(
    out_len: usize,
    fill_indices: Option<&[usize]>,
    decoded: &[i64],
    nulls: Option<&Bitmap>,
    conv: impl Fn(i64) -> Result<T, FormatError>,
) -> Result<Vec<T>, FormatError> {
    if let Some(rows) = fill_indices {
        let mut out = vec![T::default(); out_len];
        for (&row, &v) in rows.iter().zip(decoded.iter()) {
            if nulls.is_none_or(|bm| bm.get(row)) {
                out[row] = conv(v)?;
            }
        }
        Ok(out)
    } else {
        let mut out = Vec::with_capacity(out_len);
        for (i, &v) in decoded.iter().enumerate() {
            if nulls.is_some_and(|bm| !bm.get(i)) {
                out.push(T::default());
            } else {
                out.push(conv(v)?);
            }
        }
        Ok(out)
    }
}

fn delta_i64_to_decoded_flat(
    dt: &PhysicalType,
    out_len: usize,
    fill_indices: Option<&[usize]>,
    decoded: &[i64],
    nulls: Option<&Bitmap>,
) -> Result<DecodedFlat, FormatError> {
    let range_err = |_| FormatError::Corrupt {
        reason: "delta decoded integer out of type range",
    };
    let flat = match dt {
        PhysicalType::Int8 => DecodedFlat::Int8(scatter_or_try_map_i64(
            out_len,
            fill_indices,
            decoded,
            nulls,
            |v| i8::try_from(v).map_err(range_err),
        )?),
        PhysicalType::UInt8 => DecodedFlat::UInt8(scatter_or_try_map_i64(
            out_len,
            fill_indices,
            decoded,
            nulls,
            |v| u8::try_from(v).map_err(range_err),
        )?),
        PhysicalType::Int16 => DecodedFlat::Int16(scatter_or_try_map_i64(
            out_len,
            fill_indices,
            decoded,
            nulls,
            |v| i16::try_from(v).map_err(range_err),
        )?),
        PhysicalType::UInt16 => DecodedFlat::UInt16(scatter_or_try_map_i64(
            out_len,
            fill_indices,
            decoded,
            nulls,
            |v| u16::try_from(v).map_err(range_err),
        )?),
        PhysicalType::Int32 => DecodedFlat::Int32(scatter_or_try_map_i64(
            out_len,
            fill_indices,
            decoded,
            nulls,
            |v| i32::try_from(v).map_err(range_err),
        )?),
        PhysicalType::UInt32 => DecodedFlat::UInt32(scatter_or_try_map_i64(
            out_len,
            fill_indices,
            decoded,
            nulls,
            |v| u32::try_from(v).map_err(range_err),
        )?),
        PhysicalType::Date32 => DecodedFlat::Date32(scatter_or_try_map_i64(
            out_len,
            fill_indices,
            decoded,
            nulls,
            |v| i32::try_from(v).map_err(range_err),
        )?),
        PhysicalType::Time32(unit) => DecodedFlat::Time32 {
            values: scatter_or_try_map_i64(out_len, fill_indices, decoded, nulls, |v| {
                i32::try_from(v).map_err(range_err)
            })?,
            unit: *unit,
        },
        PhysicalType::Int64 => DecodedFlat::Int64(scatter_or_try_map_i64(
            out_len,
            fill_indices,
            decoded,
            nulls,
            Ok,
        )?),
        PhysicalType::UInt64 => DecodedFlat::UInt64(scatter_or_try_map_i64(
            out_len,
            fill_indices,
            decoded,
            nulls,
            |v| Ok(v as u64),
        )?),
        PhysicalType::Date64 => DecodedFlat::Date64(scatter_or_try_map_i64(
            out_len,
            fill_indices,
            decoded,
            nulls,
            Ok,
        )?),
        PhysicalType::Time64(unit) => DecodedFlat::Time64 {
            values: scatter_or_try_map_i64(out_len, fill_indices, decoded, nulls, Ok)?,
            unit: *unit,
        },
        PhysicalType::Timestamp { unit, tz } => DecodedFlat::Timestamp {
            values: scatter_or_try_map_i64(out_len, fill_indices, decoded, nulls, Ok)?,
            unit: *unit,
            tz: tz.clone(),
        },
        PhysicalType::Duration(unit) => DecodedFlat::Duration {
            values: scatter_or_try_map_i64(out_len, fill_indices, decoded, nulls, Ok)?,
            unit: *unit,
        },
        _ => {
            return Err(FormatError::Corrupt {
                reason: "incompatible encoding for PhysicalType",
            });
        }
    };
    Ok(flat)
}

fn decode_delta_i64_body(
    body: &[u8],
    row_count: usize,
    nulls: Option<&Bitmap>,
) -> Result<Vec<i64>, FormatError> {
    let hdr = parse_delta_i64_header(body, row_count)?;
    let mut packed_deltas = Vec::with_capacity(row_count);
    unpack_u64(hdr.packed, row_count, hdr.bw, &mut packed_deltas)?;
    // Same-size/same-align `into_iter().map(...).collect()` reuses `packed_deltas`'s buffer in place.
    let deltas: Vec<i64> = if hdr.is_zigzag {
        packed_deltas.into_iter().map(zigzag_decode_i64).collect()
    } else {
        packed_deltas.into_iter().map(|d| d as i64).collect()
    };

    let mut out = Vec::with_capacity(row_count);
    delta_decode_i64(&hdr.bases, &deltas, row_count, &mut out)?;
    if let Some(bm) = nulls {
        for (i, slot) in out.iter_mut().enumerate() {
            if !bm.get(i) {
                *slot = 0;
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::column::Utf8Buffer;

    #[test]
    fn for_and_delta_decoders_reject_huge_row_count_with_bw0_before_alloc() {
        let huge_rows = MAX_BLOCK_RAW_BYTES; // 64M * elem_bytes > 64 MiB for all 2/4/8/16-byte types
        let for_i64_bw0 = [0u8; 9];
        assert!(matches!(
            decode_for_u64_body(&for_i64_bw0, huge_rows, None),
            Err(FormatError::BoundsExceeded { .. })
        ));

        let for_date_bw0 = [0u8; 5];
        assert!(matches!(
            decode_for_u32_body(&for_date_bw0, huge_rows, 4, 32, None),
            Err(FormatError::BoundsExceeded { .. })
        ));

        let for_dec_bw0 = [0u8; 17];
        assert!(matches!(
            decode_for_decimal128_body(&for_dec_bw0, huge_rows, None),
            Err(FormatError::BoundsExceeded { .. })
        ));

        let delta_bw0 = [0u8; 2];
        assert!(matches!(
            decode_delta_i64_body(&delta_bw0, huge_rows, None),
            Err(FormatError::BoundsExceeded { .. })
        ));
    }

    #[test]
    fn decode_const_block_rejects_inline_len_over_16() {
        let bad_entry = BlockEntry {
            first_row: 0,
            row_count: 4,
            null_count: 0,
            offset: 0,
            stored_len: 0,
            raw_len: 0,
            encoding: Encoding::Const,
            codec: Codec::None,
            block_flags: 0,
            min_inline_len: 17,
            max_inline_len: 17,
            ext_flags: 0,
            reserved: [0; 2],
            min_inline: [0; 16],
            max_inline: [0; 16],
        };
        assert!(matches!(
            decode_const_block(&bad_entry, &PhysicalType::Utf8),
            Err(FormatError::Corrupt {
                reason: "Const inline length exceeds 16",
            })
        ));
    }

    #[test]
    fn decode_narrow_column_take_rejects_malformed_plain_varlen_offsets_on_all_null_and_empty() {
        // M2 regression: crafted Plain Utf8/Binary block with valid endpoints (0 and data_len)
        // but non-monotonic interior offsets must be rejected even on all-null or empty indices.
        let mut raw_body = Vec::new();
        // Null bitmap for 3 all-null rows (1 byte = 0x00).
        raw_body.push(0x00);
        // 4 offsets for 3 rows: [0, u32::MAX, 0, 4]
        for off in [0u32, u32::MAX, 0, 4] {
            raw_body.extend_from_slice(&off.to_le_bytes());
        }
        raw_body.extend_from_slice(b"abcd");

        let entry = BlockEntry {
            first_row: 0,
            row_count: 3,
            null_count: 3,
            offset: 0,
            stored_len: raw_body.len() as u32,
            raw_len: raw_body.len() as u32,
            encoding: Encoding::Plain,
            codec: Codec::None,
            block_flags: 0,
            min_inline_len: 0,
            max_inline_len: 0,
            ext_flags: 0,
            reserved: [0; 2],
            min_inline: [0; 16],
            max_inline: [0; 16],
        };

        for dt in [PhysicalType::Utf8, PhysicalType::Binary] {
            for indices in [&[][..], &[0usize, 2][..]] {
                let err = decode_narrow_column_take(&raw_body, &entry, &dt, indices).unwrap_err();
                assert!(
                    matches!(
                        err,
                        FormatError::Corrupt {
                            reason: "non-monotonic plain varlen offsets",
                        }
                    ),
                    "expected non-monotonic offsets error for {dt:?}, indices={indices:?}, got {err:?}"
                );
            }
        }
    }

    #[test]
    fn pass16a_compute_flat_runs_and_sample_64_parity_95pct_null_and_all_variants() {
        // 95%-NULL wide-table pattern: long runs of NULLs interrupted by occasional values.
        let n = 128usize;
        let mut valid_bits = vec![false; n];
        valid_bits[10] = true;
        valid_bits[11] = true;
        valid_bits[50] = true;
        valid_bits[100] = true;
        valid_bits[101] = true;
        valid_bits[102] = true;
        let nulls = Bitmap::from_bools(&valid_bits);

        let verify_runs = |flat: &DecodedFlatColumn, expected_ends: &[u32]| {
            assert!(has_runs_sample_64(flat));
            let (run_vals, run_ends) = compute_flat_runs(flat).unwrap().unwrap();
            assert_eq!(run_ends, expected_ends);
            let rle = DecodedColumn::Rle(
                DecodedRleColumn::try_new(std::sync::Arc::new(run_vals), run_ends).unwrap(),
            );
            let mat = rle.materialize().unwrap();
            assert!(mat.semantic_eq(flat));
        };

        // Same value across [10, 11] and [100, 101, 102] -> 7 runs:
        // [0..10)=N, [10..12)=V, [12..50)=N, [50..51)=V, [51..100)=N, [100..103)=V, [103..128)=N.
        let expected_7 = [10u32, 12, 50, 51, 100, 103, 128];
        let mut i64s = vec![0i64; n];
        i64s[10] = 42;
        i64s[11] = 42;
        i64s[50] = 99;
        i64s[100] = -7;
        i64s[101] = -7;
        i64s[102] = -7;
        let flat_i64 =
            DecodedFlatColumn::try_new(DecodedFlat::Int64(i64s), Some(nulls.clone())).unwrap();
        verify_runs(&flat_i64, &expected_7);

        // Distinguish -0.0 vs +0.0 and treat NaN with identical bit patterns as equal runs.
        let mut f64s = vec![0.0f64; n];
        f64s[10] = -0.0;
        f64s[11] = 0.0; // splits run at 11!
        f64s[50] = f64::NAN;
        f64s[100] = f64::NAN;
        f64s[101] = f64::NAN;
        f64s[102] = f64::NAN;
        let flat_f64 =
            DecodedFlatColumn::try_new(DecodedFlat::Float64(f64s), Some(nulls.clone())).unwrap();
        verify_runs(&flat_f64, &[10, 11, 12, 50, 51, 100, 103, 128]);

        // Utf8 with nulls and no nulls.
        let mut strs = vec![""; n];
        strs[10] = "alpha";
        strs[11] = "alpha";
        strs[50] = "beta";
        strs[100] = "gamma";
        strs[101] = "gamma";
        strs[102] = "gamma";
        let flat_utf8 = DecodedFlatColumn::try_new(
            DecodedFlat::Utf8(Utf8Buffer::try_from_slices(strs).unwrap()),
            Some(nulls),
        )
        .unwrap();
        verify_runs(&flat_utf8, &expected_7);

        // Non-null alternating every row -> bails out cleanly in both sample_64 and compute_flat_runs.
        let alt_i64 = DecodedFlatColumn::try_new(
            DecodedFlat::Int64((0..n).map(|i| (i % 2) as i64).collect()),
            None,
        )
        .unwrap();
        assert!(!has_runs_sample_64(&alt_i64));
        assert!(compute_flat_runs(&alt_i64).unwrap().is_none());
    }

    #[test]
    fn pass26_plain_subchunked_roundtrip_take_parallel_selected_and_corrupt_validation() {
        // 1. Build a 1,024-row Utf8 column with >= 64 KiB incompressible/high-entropy strings
        //    (so FSST is rejected or skipped and `BLOCK_FLAG_PLAIN_SUBCHUNKED` activates in L1Compact)
        //    with some NULLs sprinkled across sub-chunks.
        let n = 1_024usize;
        let mut rng = 0x2626_1111_2222_3333u64;
        let mut next_bytes = |len: usize| -> String {
            let mut s = Vec::with_capacity(len);
            for _ in 0..len {
                rng = rng
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                s.push(0x21 + ((rng >> 56) as u8 % 94));
            }
            String::from_utf8(s).unwrap()
        };

        let mut strings = Vec::with_capacity(n);
        let mut valid_bits = vec![true; n];
        for (i, valid) in valid_bits.iter_mut().enumerate() {
            if i % 37 == 0 {
                *valid = false;
                strings.push(String::new());
            } else {
                strings.push(format!("row_{i:04}_{}", next_bytes(160)));
            }
        }
        let nulls = Bitmap::from_bools(&valid_bits);
        let flat = DecodedFlatColumn::try_new(
            DecodedFlat::Utf8(
                Utf8Buffer::try_from_slices(strings.iter().map(String::as_str)).unwrap(),
            ),
            Some(nulls.clone()),
        )
        .unwrap();
        let col = DecodedColumn::Flat(flat.clone());

        let enc =
            encode_narrow_column(&col, &PhysicalType::Utf8, WriteProfile::L1Compact, None).unwrap();
        assert_eq!(enc.encoding, Encoding::Plain);
        assert_ne!(
            enc.block_flags & BLOCK_FLAG_PLAIN_SUBCHUNKED,
            0,
            "high-entropy >= 64 KiB Utf8 in L1Compact must emit BLOCK_FLAG_PLAIN_SUBCHUNKED"
        );
        assert_eq!(enc.preferred_codec, Codec::None);

        let entry = BlockEntry {
            first_row: 0,
            row_count: n as u16,
            null_count: enc.null_count,
            offset: 0,
            stored_len: enc.raw_body.len() as u32,
            raw_len: enc.raw_body.len() as u32,
            encoding: enc.encoding,
            codec: Codec::None,
            block_flags: enc.block_flags,
            min_inline_len: enc.min_inline_len,
            max_inline_len: enc.max_inline_len,
            ext_flags: 0,
            reserved: [0; 2],
            min_inline: enc.min_inline,
            max_inline: enc.max_inline,
        };

        // 2. Full decode parity.
        let decoded_all = decode_narrow_column(&enc.raw_body, &entry, &PhysicalType::Utf8)
            .unwrap()
            .materialize()
            .unwrap();
        assert!(decoded_all.semantic_eq(&flat));

        // 3. O(1) take parity (including NULL rows, duplicates, and out-of-order indices).
        let take_idxs = [1023, 0, 255, 256, 37, 74, 512, 768, 256, 1022];
        let taken =
            decode_narrow_column_take(&enc.raw_body, &entry, &PhysicalType::Utf8, &take_idxs)
                .unwrap()
                .unwrap();
        assert_eq!(taken.len(), take_idxs.len());
        for (pos, &r) in take_idxs.iter().enumerate() {
            assert_eq!(
                taken.get_scalar(pos).unwrap(),
                flat.get_scalar(r).unwrap(),
                "take mismatch at pos {pos} (row {r})"
            );
        }

        // 4. Selected decode parity (sparse mask, all-null-rows mask, and parallel Bytes path).
        let mut sparse_mask = Bitmap::new_zeroed(n);
        for &r in &[0usize, 1, 256, 512, 768, 1023] {
            let _ = sparse_mask.set(r, true);
        }
        let sel =
            decode_narrow_column_selected(&enc.raw_body, &entry, &PhysicalType::Utf8, &sparse_mask)
                .unwrap()
                .materialize()
                .unwrap();
        for &r in &[0usize, 1, 256, 512, 768, 1023] {
            assert_eq!(sel.get_scalar(r).unwrap(), flat.get_scalar(r).unwrap());
        }

        let mut all_null_mask = Bitmap::new_zeroed(n);
        let _ = all_null_mask.set(0, true);
        let _ = all_null_mask.set(37, true);
        let sel_null = decode_narrow_column_selected(
            &enc.raw_body,
            &entry,
            &PhysicalType::Utf8,
            &all_null_mask,
        )
        .unwrap()
        .materialize()
        .unwrap();
        assert!(sel_null.is_null(0));
        assert!(sel_null.is_null(37));

        let body_bytes = Bytes::copy_from_slice(&enc.raw_body);
        let null_prefix = if (enc.block_flags & BLOCK_FLAG_HAS_NULLS) != 0 {
            n.div_ceil(8)
        } else {
            0
        };
        let (p_offs, p_data) = PlainSubchunkedView::decode_all_parallel_bytes(
            body_bytes.clone(),
            null_prefix,
            n,
            MAX_BLOCK_RAW_BYTES,
            4,
        )
        .unwrap();
        let par_all = DecodedFlatColumn::try_new(
            DecodedFlat::Utf8Raw(RawUtf8Buffer::try_new(p_offs, p_data).unwrap()),
            Some(nulls.clone()),
        )
        .unwrap();
        assert!(par_all.semantic_eq(&flat));

        let full_mask = Bitmap::new_ones(n);
        let (ps_offs, ps_data) = PlainSubchunkedView::decode_selected_parallel_bytes(
            body_bytes,
            null_prefix,
            n,
            &full_mask,
            Some(&nulls),
            MAX_BLOCK_RAW_BYTES,
            4,
        )
        .unwrap();
        let par_sel = DecodedFlatColumn::try_new(
            DecodedFlat::Utf8Raw(RawUtf8Buffer::try_new(ps_offs, ps_data).unwrap()),
            Some(nulls),
        )
        .unwrap();
        assert!(par_sel.semantic_eq(&flat));

        // 5. Reject BLOCK_FLAG_PLAIN_SUBCHUNKED for non-Utf8/Binary types (Map<Utf8, Utf8>, I64).
        for bad_dt in [PhysicalType::map_utf8(), PhysicalType::Int64] {
            assert!(matches!(
                decode_narrow_column(&enc.raw_body, &entry, &bad_dt),
                Err(FormatError::Corrupt { .. })
            ));
            assert!(matches!(
                decode_narrow_column_selected(&enc.raw_body, &entry, &bad_dt, &sparse_mask),
                Err(FormatError::Corrupt { .. })
            ));
            assert!(matches!(
                decode_narrow_column_take(&enc.raw_body, &entry, &bad_dt, &[0]),
                Err(FormatError::Corrupt { .. })
            ));
        }

        // 6. Corrupt PlainSubchunkedView bounds / DoS checks.
        //    Wire layout: `chunk_count(u32: 0..4) || rows_per_chunk(u16: 4..6) ||
        //    per-chunk dir[codec(u8: +0), raw_len(u32: +1..+5), stored_len(u32: +5..+9)]`.
        let sub_slice = &enc.raw_body[null_prefix..];
        // 6a. rows_per_chunk == 0 (bytes 4..6).
        let mut bad_rpc = sub_slice.to_vec();
        bad_rpc[4..6].copy_from_slice(&0u16.to_le_bytes());
        assert!(matches!(
            PlainSubchunkedView::parse(&bad_rpc, n),
            Err(FormatError::Corrupt {
                reason: "invalid plain subchunked rows_per_chunk",
            })
        ));
        // 6b. Wrong chunk_count (bytes 0..4).
        let mut bad_cc = sub_slice.to_vec();
        bad_cc[0..4].copy_from_slice(&99u32.to_le_bytes());
        assert!(matches!(
            PlainSubchunkedView::parse(&bad_cc, n),
            Err(FormatError::Corrupt {
                reason: "plain subchunked chunk_count mismatch",
            })
        ));
        // 6c. Trailing garbage byte.
        let mut trailing = sub_slice.to_vec();
        trailing.push(0xAA);
        assert!(matches!(
            PlainSubchunkedView::parse(&trailing, n),
            Err(FormatError::Corrupt {
                reason: "trailing bytes in plain subchunked payload",
            })
        ));
        // 6d. Zip-bomb raw_len > MAX_BLOCK_RAW_BYTES (entry 0 codec at byte 6, raw_len at bytes 7..11).
        let mut bomb = sub_slice.to_vec();
        bomb[6] = Codec::Zstd as u8;
        bomb[7..11].copy_from_slice(&((MAX_BLOCK_RAW_BYTES as u32) + 1).to_le_bytes());
        assert!(matches!(
            PlainSubchunkedView::parse(&bomb, n),
            Err(FormatError::BoundsExceeded { .. })
        ));
    }

    #[test]
    fn plain_subchunked_512_row_chunks_roundtrip_and_take_parity() {
        let n = 2_048usize;
        let rows: Vec<String> = (0..n)
            .map(|i| {
                let phrase = match i % 8 {
                    0 => "assistant_summary_report_alpha",
                    1 => "tool_invocation_response_beta",
                    2 => "retrieval_context_snippet_gamma",
                    3 => "structured_telemetry_payload_delta",
                    4 => "workflow_execution_checkpoint_epsilon",
                    5 => "evaluation_rubric_feedback_zeta",
                    6 => "prompt_template_variables_eta",
                    _ => "reasoning_trace_conclusion_theta",
                };
                format!(
                    "{phrase}_{i:05}_{:016x}_padding_payload_content_to_exceed_260_bytes_per_row_with_cross_row_patterns_0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
                    (i as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15)
                )
            })
            .collect();
        let flat = DecodedFlatColumn::try_new(
            DecodedFlat::Utf8(
                Utf8Buffer::try_from_slices(rows.iter().map(String::as_str)).unwrap(),
            ),
            None,
        )
        .unwrap();
        let plain_raw = encode_plain_body(&flat).unwrap();
        assert!(plain_raw.len() >= 512 * 1024);

        #[cfg(not(miri))]
        let mut zstd_comp = zstd::bulk::Compressor::new(1).unwrap();
        let body = encode_plain_subchunked_with_rows(
            &flat,
            &plain_raw,
            0,
            512,
            200,
            false,
            plain_raw.len(),
            #[cfg(not(miri))]
            &mut zstd_comp,
        )
        .unwrap()
        .expect("512-row plain subchunked encoding must succeed");

        let view = PlainSubchunkedView::parse(&body, n).unwrap();
        assert_eq!(view.rows_per_chunk, 512);
        assert_eq!(view.chunks.len(), 4);

        let (offs, data) = view.decode_all(MAX_BLOCK_RAW_BYTES).unwrap();
        let decoded = DecodedFlatColumn::try_new(
            DecodedFlat::Utf8Raw(RawUtf8Buffer::try_new(offs, data).unwrap()),
            None,
        )
        .unwrap();
        assert!(decoded.semantic_eq(&flat));

        let idxs = [0usize, 511, 512, 1_024, 1_535, 2_047];
        let (t_offs, t_data) = view.decode_take(&idxs, NullRef::None).unwrap();
        let taken = DecodedFlatColumn::try_new(
            DecodedFlat::Utf8Raw(RawUtf8Buffer::try_new(t_offs, t_data).unwrap()),
            None,
        )
        .unwrap();
        for (pos, &r) in idxs.iter().enumerate() {
            assert_eq!(taken.get_scalar(pos).unwrap(), flat.get_scalar(r).unwrap());
        }
    }

    #[test]
    fn plain_subchunked_decode_take_monotonic_and_unsorted_parity() {
        let rows_per_chunk = 8usize;
        let row_count = 28usize; // 4 chunks: [0..8, 8..16, 16..24, 24..28]
        let rows: Vec<String> = (0..row_count)
            .map(|i| {
                format!(
                    "row_{i:02}_repeating_prefix_for_lz4_and_zstd_compression_0123456789abcdef_0123456789abcdef_{}",
                    "x".repeat((i % 7) * 11 + 16)
                )
            })
            .collect();

        let codecs = [
            Codec::None,
            Codec::Lz4,
            #[cfg(not(miri))]
            Codec::Zstd,
            #[cfg(miri)]
            Codec::Lz4,
            Codec::None,
        ];

        #[cfg(not(miri))]
        let mut zstd_comp = zstd::bulk::Compressor::new(3).unwrap();

        let chunk_count = row_count.div_ceil(rows_per_chunk);
        let mut entries = Vec::with_capacity(chunk_count);
        let mut payloads = Vec::new();
        for (ci, &codec) in codecs.iter().enumerate() {
            let start = ci * rows_per_chunk;
            let end = (start + rows_per_chunk).min(row_count);
            let mut sub_raw = Vec::new();
            let mut rel_off = 0u32;
            sub_raw.extend_from_slice(&rel_off.to_le_bytes());
            for row in &rows[start..end] {
                rel_off += row.len() as u32;
                sub_raw.extend_from_slice(&rel_off.to_le_bytes());
            }
            for row in &rows[start..end] {
                sub_raw.extend_from_slice(row.as_bytes());
            }
            let raw_len = sub_raw.len() as u32;
            let stored = match codec {
                Codec::None => sub_raw,
                Codec::Lz4 => lz4_flex::block::compress(&sub_raw),
                Codec::Zstd => {
                    #[cfg(not(miri))]
                    {
                        zstd_comp.compress(&sub_raw).unwrap()
                    }
                    #[cfg(miri)]
                    {
                        unreachable!()
                    }
                }
            };
            entries.push((codec, raw_len, stored.len() as u32));
            payloads.extend_from_slice(&stored);
        }

        let mut body = Vec::new();
        body.extend_from_slice(&(chunk_count as u32).to_le_bytes());
        body.extend_from_slice(&(rows_per_chunk as u16).to_le_bytes());
        for (codec, raw_len, stored_len) in entries {
            body.push(codec as u8);
            body.extend_from_slice(&raw_len.to_le_bytes());
            body.extend_from_slice(&stored_len.to_le_bytes());
        }
        body.extend_from_slice(&payloads);

        let view = PlainSubchunkedView::parse(&body, row_count).unwrap();
        assert_eq!(view.chunks.len(), 4);
        assert_eq!(view.chunks[0].codec, Codec::None);
        assert_eq!(view.chunks[1].codec, Codec::Lz4);
        #[cfg(not(miri))]
        assert_eq!(view.chunks[2].codec, Codec::Zstd);
        assert_eq!(view.chunks[3].codec, Codec::None);

        let check_take = |indices: &[usize], nulls: Option<&Bitmap>| {
            let null_ref = nulls.map_or(NullRef::None, NullRef::Bitmap);
            let (offs, data) = view.decode_take(indices, null_ref).unwrap();
            assert_eq!(offs.len(), indices.len() + 1);
            assert_eq!(offs[0], 0);
            for (pos, &row) in indices.iter().enumerate() {
                let s = offs[pos] as usize;
                let e = offs[pos + 1] as usize;
                if nulls.is_some_and(|bm| !bm.get(row)) {
                    assert_eq!(s, e, "null row {row} at pos {pos} must have empty slice");
                } else {
                    assert_eq!(
                        &data[s..e],
                        rows[row].as_bytes(),
                        "value mismatch for row {row} at pos {pos}"
                    );
                }
            }
        };

        // 1. Empty indices.
        check_take(&[], None);

        // 2. Monotonic sorted indices spanning None, Lz4, Zstd, and partial trailing None chunks.
        let mono_sorted = [0, 3, 7, 8, 11, 15, 16, 20, 23, 24, 27];
        check_take(&mono_sorted, None);

        // 3. Monotonic indices with duplicates and nulls (including an all-null group in chunk 2).
        let mut nulls = Bitmap::new_ones(row_count);
        for r in [3usize, 10, 16, 17, 18, 25] {
            let _ = nulls.set(r, false);
        }
        let mono_dups_nulls = [0, 0, 3, 3, 8, 10, 11, 11, 16, 17, 18, 24, 25, 25, 27, 27];
        check_take(&mono_dups_nulls, Some(&nulls));

        // 4. Unsorted / reverse indices with duplicates (both non-null and with nulls).
        let unsorted_dups = [27, 2, 20, 9, 27, 0, 16, 8, 20, 24, 2, 15, 19, 0];
        check_take(&unsorted_dups, None);
        check_take(&unsorted_dups, Some(&nulls));

        // 5. Out-of-bounds error handling (monotonic and unsorted).
        for bad in [&[row_count][..], &[0, row_count], &[row_count + 5, 1]] {
            assert!(matches!(
                view.decode_take(bad, NullRef::None),
                Err(FormatError::Corrupt {
                    reason: "plain subchunked take index out of bounds",
                })
            ));
        }
    }

    #[test]
    fn plain_subchunked_uses_lz4_and_roundtrips_take() {
        // 1. Standard >=64 KiB block uses PLAIN_SUBCHUNK_ROWS (64) with adaptive LZ4/Zstd-1/None.
        let n_small = 700usize;
        let rows_small: Vec<Option<String>> = (0..n_small)
            .map(|i| {
                if i % 37 == 0 {
                    None
                } else {
                    let mut x =
                        (i as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ 0xA5A5_5A5A_1234_5678;
                    let mut uniq = String::with_capacity(96);
                    for _ in 0..6 {
                        x ^= x << 13;
                        x ^= x >> 7;
                        x ^= x << 17;
                        uniq.push_str(&format!("{x:016x}"));
                    }
                    Some(format!(
                        "{{\"id\":{i:04},\"nonce\":\"{uniq}\",\"msg\":\"{}\"}}",
                        "repeating_lz4_template_0123456789_".repeat(4)
                    ))
                }
            })
            .collect();
        let flat_small = DecodedFlatColumn::try_new(
            DecodedFlat::Utf8(
                Utf8Buffer::try_from_slices(rows_small.iter().map(|s| s.as_deref().unwrap_or("")))
                    .unwrap(),
            ),
            {
                let mut bm = Bitmap::new_ones(n_small);
                for (i, r) in rows_small.iter().enumerate() {
                    if r.is_none() {
                        let _ = bm.set(i, false);
                    }
                }
                Some(bm)
            },
        )
        .unwrap();
        let nulls_prefix_len = flat_small.nulls().map_or(0, |bm| bm.len().div_ceil(8));
        let plain_raw =
            prepend_optional_nulls(flat_small.nulls(), encode_plain_body(&flat_small).unwrap());
        let body = encode_plain_subchunked(&flat_small, &plain_raw, nulls_prefix_len)
            .unwrap()
            .expect("64-row LZ4 PlainSubchunked must encode");
        let view = PlainSubchunkedView::parse(&body, n_small).unwrap();
        assert_eq!(view.rows_per_chunk, usize::from(PLAIN_SUBCHUNK_ROWS));
        assert_eq!(PLAIN_SUBCHUNK_ROWS, 64);
        assert!(
            view.chunks
                .iter()
                .any(|c| matches!(c.codec, Codec::Lz4 | Codec::Zstd))
        );
        assert!(
            view.chunks
                .iter()
                .all(|c| matches!(c.codec, Codec::Lz4 | Codec::Zstd | Codec::None)),
            "PlainSubchunked must only emit Lz4, Zstd, or None subchunks"
        );

        let idxs = [0usize, 1, 63, 64, 65, 37 * 3, 699, 64, 2];
        let null_ref = flat_small.nulls().map_or(NullRef::None, NullRef::Bitmap);
        let (offs, data) = view.decode_take(&idxs, null_ref).unwrap();
        for (pos, &r) in idxs.iter().enumerate() {
            let s = offs[pos] as usize;
            let e = offs[pos + 1] as usize;
            match &rows_small[r] {
                None => assert_eq!(s, e),
                Some(expected) => assert_eq!(&data[s..e], expected.as_bytes()),
            }
        }

        // 2. Large >=512 KiB block uses either 64 or 128 fallback rows_per_chunk with adaptive LZ4/Zstd-1/None.
        let n_large = 2_048usize;
        let rows_large: Vec<String> = (0..n_large)
            .map(|i| {
                format!(
                    "large_{i:05}_{:016x}_{}",
                    (i as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15),
                    "abcdefghij_0123456789_".repeat(13)
                )
            })
            .collect();
        let flat_large = DecodedFlatColumn::try_new(
            DecodedFlat::Utf8(
                Utf8Buffer::try_from_slices(rows_large.iter().map(String::as_str)).unwrap(),
            ),
            None,
        )
        .unwrap();
        let plain_large = encode_plain_body(&flat_large).unwrap();
        assert!(plain_large.len() >= 512 * 1024);
        let body_large = encode_plain_subchunked(&flat_large, &plain_large, 0)
            .unwrap()
            .expect("large PlainSubchunked must encode");
        let view_large = PlainSubchunkedView::parse(&body_large, n_large).unwrap();
        assert!(
            view_large.rows_per_chunk == 64 || view_large.rows_per_chunk == 128,
            "unexpected rows_per_chunk {}",
            view_large.rows_per_chunk
        );
        assert!(
            view_large
                .chunks
                .iter()
                .all(|c| matches!(c.codec, Codec::Lz4 | Codec::Zstd | Codec::None))
        );
    }

    #[test]
    fn wide_fixed_size_binary_rle_and_duplicate_take_rejects_oom_above_max_block_raw_bytes() {
        use std::collections::HashMap;
        use std::io::Cursor;
        use std::sync::Arc;

        use crate::codec::{decode_mini_block_take, decode_rle_block_selected, encode_mini_block};
        use crate::column::{DecodedBatch, DecodedRleColumn, FixedBinaryBuffer, Selection};
        use crate::format::Codec;
        use crate::gdpr::{GdprFileInput, gdpr_rewrite_day};
        use crate::io::{RangeReader, SliceReader};
        use crate::reader::{CetraReader, ScanRequest, TopKSpec};
        use crate::types::{FormatField, FormatSchema};
        use crate::writer::{CetraWriter, WriteOptions};

        const WIDE: u32 = 65_536;
        let dt = PhysicalType::FixedSizeBinary(WIDE);
        let over_block_rows = 1_025usize; // 1_025 * 65_536 = 67_174_400 > MAX_BLOCK_RAW_BYTES (64 MiB)

        // 1. try_encode_rle rejects > MAX_BLOCK_RAW_BYTES symmetrically with decode_rle_block.
        let single_val = DecodedFlatColumn::try_new(
            DecodedFlat::FixedSizeBinary(
                FixedBinaryBuffer::try_new(WIDE, vec![0xAAu8; WIDE as usize]).unwrap(),
            ),
            None,
        )
        .unwrap();
        let rle_col = DecodedColumn::Rle(
            DecodedRleColumn::try_new(Arc::new(single_val), vec![over_block_rows as u32]).unwrap(),
        );
        assert!(matches!(
            encode_mini_block(&rle_col, &dt, WriteProfile::L1Compact, None),
            Err(FormatError::BoundsExceeded { .. })
        ));

        // 2. Crafted 1-run Rle body for 1,025 rows of FixedSizeBinary(65_536) (~64 KiB body)
        // must be rejected BEFORE decoding or materializing across all RLE decode paths.
        let re_bw = min_bits_u32(&[over_block_rows as u32]);
        let mut rle_body = Vec::with_capacity(6 + (WIDE as usize));
        rle_body.extend_from_slice(&1u32.to_le_bytes()); // num_runs = 1
        rle_body.push(re_bw);
        pack_u32(&[over_block_rows as u32], re_bw, &mut rle_body).unwrap();
        rle_body.push(Encoding::Plain as u8);
        rle_body.extend_from_slice(&vec![0xAAu8; WIDE as usize]);

        let base_entry = BlockEntry {
            first_row: 0,
            row_count: over_block_rows as u16,
            null_count: 0,
            offset: 0,
            stored_len: rle_body.len() as u32,
            raw_len: rle_body.len() as u32,
            encoding: Encoding::Rle,
            codec: Codec::None,
            block_flags: 0,
            min_inline_len: 0,
            max_inline_len: 0,
            ext_flags: 0,
            reserved: [0; 2],
            min_inline: [0; 16],
            max_inline: [0; 16],
        };

        assert!(matches!(
            decode_rle_block(&rle_body, over_block_rows, 0, &dt),
            Err(FormatError::BoundsExceeded { .. })
        ));
        let all_ones = Bitmap::new_ones(over_block_rows);
        assert!(matches!(
            decode_rle_block_selected(&rle_body, &base_entry, &dt, &all_ones),
            Err(FormatError::BoundsExceeded { .. })
        ));
        let dup_indices = vec![0usize; over_block_rows];
        assert!(matches!(
            decode_rle_block_take_with_len(
                &rle_body,
                &base_entry,
                &dt,
                base_entry.row_count as usize,
                &dup_indices,
            ),
            Err(FormatError::BoundsExceeded { .. })
        ));

        // 3. Duplicate-index take over a tiny valid 2-row Plain block must reject before alloc.
        let plain_2row = vec![0xCDu8; 2 * (WIDE as usize)];
        let plain_entry = BlockEntry {
            first_row: 0,
            row_count: 2,
            null_count: 0,
            offset: 0,
            stored_len: plain_2row.len() as u32,
            raw_len: plain_2row.len() as u32,
            encoding: Encoding::Plain,
            codec: Codec::None,
            block_flags: 0,
            min_inline_len: 0,
            max_inline_len: 0,
            ext_flags: 0,
            reserved: [0; 2],
            min_inline: [0; 16],
            max_inline: [0; 16],
        };
        assert!(matches!(
            decode_narrow_column_take(&plain_2row, &plain_entry, &dt, &dup_indices),
            Err(FormatError::BoundsExceeded { .. })
        ));
        assert!(matches!(
            decode_mini_block_take(&plain_2row, &plain_entry, &dt, None, &dup_indices),
            Err(FormatError::BoundsExceeded { .. })
        ));

        // 4. End-to-end file with 4 x 1,024 ConstNull rows + 1 Flat row = 4,097 rows (> 256 MiB
        // logical wide bytes across the file, < 100 KiB on disk):
        // - read_non_payload_rg_batch, gdpr_rewrite_day, take_rows, and small scan_top_k run without OOM;
        // - DecodedBatch::concat and scan_top_k(4_097) reject > MAX_BATCH_DECODED_BYTES cleanly.
        let schema = FormatSchema::try_new_arc(vec![
            FormatField::new("id", PhysicalType::UInt64, false),
            FormatField::new("wide", dt.clone(), true),
        ])
        .unwrap();
        let opts = WriteOptions {
            profile: WriteProfile::L1Compact,
            mini_block_size: 1_024,
            row_group_size: 2_048,
            max_row_group_bytes: 64 * 1024 * 1024,
            ..WriteOptions::default()
        };
        let mut file_bytes = Vec::new();
        {
            let mut w = CetraWriter::new(
                Cursor::new(&mut file_bytes),
                Arc::clone(&schema),
                opts,
                None,
            )
            .unwrap();
            for chunk in 0..4usize {
                let base = (chunk * 1_024) as u64;
                let id_col = DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::UInt64((base..base + 1_024).collect()),
                        None,
                    )
                    .unwrap(),
                );
                let wide_col = DecodedColumn::try_all_nulls(&dt, 1_024).unwrap();
                let batch = DecodedBatch::try_new(
                    Arc::clone(&schema),
                    vec![id_col, wide_col],
                    1_024,
                    Selection::All,
                )
                .unwrap();
                w.write_batch(&batch).unwrap();
            }
            let last_id = DecodedColumn::Flat(
                DecodedFlatColumn::try_new(DecodedFlat::UInt64(vec![4_096]), None).unwrap(),
            );
            let last_wide = DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::FixedSizeBinary(
                        FixedBinaryBuffer::try_new(WIDE, vec![0x5Au8; WIDE as usize]).unwrap(),
                    ),
                    None,
                )
                .unwrap(),
            );
            let last_batch = DecodedBatch::try_new(
                Arc::clone(&schema),
                vec![last_id, last_wide],
                1,
                Selection::All,
            )
            .unwrap();
            w.write_batch(&last_batch).unwrap();
            w.finish().unwrap();
        }
        assert!(file_bytes.len() < 256 * 1024);

        let file_reader: Arc<dyn RangeReader> = Arc::new(SliceReader::new(file_bytes));
        let reader = CetraReader::open(Arc::clone(&file_reader), None).unwrap();
        let total_rows: u64 = reader
            .meta()
            .rg_dir
            .iter()
            .map(|rg| u64::from(rg.row_count))
            .sum();
        assert_eq!(total_rows, 4_097);

        let rg_count = reader.meta().rg_dir.len();
        assert!(rg_count >= 2);
        let mut rg_batches = Vec::with_capacity(rg_count);
        for rg_idx in 0..rg_count {
            rg_batches.push(reader.read_non_payload_rg_batch(rg_idx).unwrap());
        }
        assert!(matches!(
            rg_batches[0].column(1).unwrap(),
            DecodedColumn::Const { .. }
        ));
        let rg_refs: Vec<&DecodedBatch> = rg_batches.iter().collect();
        assert!(matches!(
            DecodedBatch::concat(Arc::clone(&schema), &rg_refs),
            Err(FormatError::BoundsExceeded { .. })
        ));

        let topk_small = reader
            .scan(&ScanRequest {
                top_k: Some(TopKSpec::asc(0, 4)),
                ..ScanRequest::default()
            })
            .unwrap();
        assert_eq!(
            topk_small.iter().map(DecodedBatch::num_rows).sum::<usize>(),
            4
        );
        assert!(matches!(
            reader.scan(&ScanRequest {
                top_k: Some(TopKSpec::asc(0, 4_097)),
                ..ScanRequest::default()
            }),
            Err(FormatError::BoundsExceeded { .. })
        ));

        let all_idxs: Vec<u64> = (0u64..4_097).collect();
        let taken = reader.take_rows(&all_idxs, None, 1).unwrap();
        assert_eq!(
            taken.iter().map(DecodedBatch::num_rows).sum::<usize>(),
            4_097
        );

        let inputs = vec![GdprFileInput {
            file_id: "wide.cetra".to_owned(),
            reader: Arc::clone(&file_reader),
            write_options: None,
        }];
        let packs = HashMap::new();
        let rewritten = gdpr_rewrite_day(&inputs, &packs, &|batch, row| {
            matches!(
                batch.column(0).and_then(|c| c.get_scalar(row).ok()),
                Some(ScalarValue::UInt64(0))
            )
        })
        .unwrap();
        assert_eq!(rewritten.stats.files_rewritten, 1);
        let rewritten_reader = CetraReader::open(
            Arc::new(SliceReader::new(rewritten.rewritten_files[0].bytes.clone()))
                as Arc<dyn RangeReader>,
            None,
        )
        .unwrap();
        let surviving_rows: u64 = rewritten_reader
            .meta()
            .rg_dir
            .iter()
            .map(|rg| u64::from(rg.row_count))
            .sum();
        assert_eq!(surviving_rows, 4_096);
    }

    #[test]
    fn utf8_rle_rejects_oom_above_max_block_and_batch_bytes() {
        use std::sync::Arc;

        use crate::codec::{decode_rle_block_selected, encode_mini_block};
        use crate::column::{DecodedRleColumn, RawUtf8Buffer};
        use crate::format::Codec;

        const ROW_COUNT: usize = 65_535;
        const STR_LEN: usize = 50 * 1024;
        let big_str = vec![b'x'; STR_LEN];

        // 1. DecodedRleColumn::materialize rejects > MAX_BATCH_DECODED_BYTES (~3.35 GiB) without OOM.
        let single_val = DecodedFlatColumn::try_new(
            DecodedFlat::Utf8Raw(
                RawUtf8Buffer::try_new(vec![0u32, STR_LEN as u32], big_str.clone()).unwrap(),
            ),
            None,
        )
        .unwrap();
        let rle_col =
            DecodedRleColumn::try_new(Arc::new(single_val), vec![ROW_COUNT as u32]).unwrap();
        assert!(matches!(
            rle_col.materialize(),
            Err(FormatError::BoundsExceeded { .. })
        ));

        // 2. try_encode_rle rejects > MAX_BLOCK_RAW_BYTES symmetrically.
        let wrapped = DecodedColumn::Rle(rle_col);
        assert!(matches!(
            encode_mini_block(&wrapped, &PhysicalType::Utf8, WriteProfile::L1Compact, None),
            Err(FormatError::BoundsExceeded { .. })
        ));

        // 3. Crafted 1-run Utf8 Encoding::Rle block (row_count = 65_535, single 50 KiB string)
        // is rejected with FormatError::BoundsExceeded across decode_rle_block and decode_rle_block_selected.
        let re_bw = min_bits_u32(&[ROW_COUNT as u32]);
        let mut rle_body = Vec::with_capacity(16 + STR_LEN);
        rle_body.extend_from_slice(&1u32.to_le_bytes()); // num_runs = 1
        rle_body.push(re_bw);
        pack_u32(&[ROW_COUNT as u32], re_bw, &mut rle_body).unwrap();
        rle_body.push(Encoding::Plain as u8);
        // Plain Utf8 inner body for 1 row: offsets [0, STR_LEN] + bytes.
        rle_body.extend_from_slice(&0u32.to_le_bytes());
        rle_body.extend_from_slice(&(STR_LEN as u32).to_le_bytes());
        rle_body.extend_from_slice(&big_str);

        let entry = BlockEntry {
            first_row: 0,
            row_count: ROW_COUNT as u16,
            null_count: 0,
            offset: 0,
            stored_len: rle_body.len() as u32,
            raw_len: rle_body.len() as u32,
            encoding: Encoding::Rle,
            codec: Codec::None,
            block_flags: 0,
            min_inline_len: 0,
            max_inline_len: 0,
            ext_flags: 0,
            reserved: [0; 2],
            min_inline: [0; 16],
            max_inline: [0; 16],
        };

        assert!(matches!(
            decode_rle_block(&rle_body, ROW_COUNT, 0, &PhysicalType::Utf8),
            Err(FormatError::BoundsExceeded { .. })
        ));
        let all_ones = Bitmap::new_ones(ROW_COUNT);
        assert!(matches!(
            decode_rle_block_selected(&rle_body, &entry, &PhysicalType::Utf8, &all_ones),
            Err(FormatError::BoundsExceeded { .. })
        ));
    }

    #[test]
    fn sparse_roundtrip_full_selected_and_take_basic() {
        use crate::codec::{
            decode_mini_block, decode_mini_block_selected, decode_mini_block_take,
            encode_mini_block,
        };
        use crate::format::Codec;

        const ROW_COUNT: usize = 1024;
        const NON_NULLS: usize = 50;
        let mut is_valid = vec![false; ROW_COUNT];
        for k in 0..NON_NULLS {
            // Deterministic ~5% non-null positions spread across 0..1024.
            is_valid[(k * 20 + 7) % ROW_COUNT] = true;
        }
        let nulls = Bitmap::from_bools(&is_valid);

        let cols: Vec<(PhysicalType, DecodedFlat)> = vec![
            (
                PhysicalType::Int64,
                DecodedFlat::Int64(
                    (0..ROW_COUNT)
                        .map(|i| {
                            if is_valid[i] {
                                (i as i64) * 100 - 500
                            } else {
                                0
                            }
                        })
                        .collect(),
                ),
            ),
            (
                PhysicalType::Float64,
                DecodedFlat::Float64(
                    (0..ROW_COUNT)
                        .map(|i| {
                            if is_valid[i] {
                                (i as f64) * 0.25 + 1.5
                            } else {
                                0.0
                            }
                        })
                        .collect(),
                ),
            ),
            (
                PhysicalType::Utf8,
                DecodedFlat::Utf8(
                    Utf8Buffer::try_from_slices(
                        (0..ROW_COUNT)
                            .map(|i| {
                                if is_valid[i] {
                                    format!("sparse_row_{i:04}")
                                } else {
                                    String::new()
                                }
                            })
                            .collect::<Vec<_>>()
                            .iter()
                            .map(String::as_str),
                    )
                    .unwrap(),
                ),
            ),
            (
                PhysicalType::Bool,
                DecodedFlat::Bool(Bitmap::from_bools(
                    &(0..ROW_COUNT)
                        .map(|i| is_valid[i] && (i % 2 == 1))
                        .collect::<Vec<_>>(),
                )),
            ),
            (
                PhysicalType::Decimal128 {
                    precision: 38,
                    scale: 6,
                },
                DecodedFlat::Decimal128 {
                    values: (0..ROW_COUNT)
                        .map(|i| {
                            if is_valid[i] {
                                (i as i128) * 123_456
                            } else {
                                0
                            }
                        })
                        .collect(),
                    precision: 38,
                    scale: 6,
                },
            ),
            (
                PhysicalType::Interval,
                DecodedFlat::Interval(
                    (0..ROW_COUNT)
                        .map(|i| Interval {
                            months: if is_valid[i] { i as i32 } else { 0 },
                            days: if is_valid[i] { (i % 7) as i32 } else { 0 },
                            nanos: if is_valid[i] { (i as i64) * 1_000 } else { 0 },
                        })
                        .collect(),
                ),
            ),
            (
                PhysicalType::FixedSizeBinary(8),
                DecodedFlat::FixedSizeBinary(
                    FixedBinaryBuffer::try_new(
                        8,
                        (0..ROW_COUNT)
                            .flat_map(|i| {
                                if is_valid[i] {
                                    (i as u64).to_le_bytes()
                                } else {
                                    [0u8; 8]
                                }
                            })
                            .collect(),
                    )
                    .unwrap(),
                ),
            ),
        ];

        // Find one null index and two non-null indices.
        let null_idx = is_valid.iter().position(|&v| !v).unwrap();
        let hit_indices: Vec<usize> = is_valid
            .iter()
            .enumerate()
            .filter_map(|(i, &v)| v.then_some(i))
            .collect();
        let first_hit = hit_indices[0];
        let mid_hit = hit_indices[hit_indices.len() / 2];

        for (dt, data) in cols {
            let flat = DecodedFlatColumn::try_new(data, Some(nulls.clone())).unwrap();
            let col = DecodedColumn::Flat(flat);
            for profile in [WriteProfile::L0Fast, WriteProfile::L1Compact] {
                let enc = encode_mini_block(&col, &dt, profile, None).unwrap();
                assert_eq!(
                    enc.encoding,
                    Encoding::Sparse,
                    "dt={dt:?} profile={profile:?}"
                );
                assert_ne!(enc.block_flags & BLOCK_FLAG_HAS_NULLS, 0);
                assert_eq!(enc.block_flags & BLOCK_FLAG_ALL_NULL, 0);

                // Compare raw_body size against Encoding::Rle on the same sparse column.
                let zm = compute_zone_map(&col);
                if let Some(rle_enc) = try_encode_rle(&col, &dt, profile, &zm).unwrap() {
                    assert!(
                        enc.raw_body.len() < rle_enc.raw_body.len(),
                        "expected Sparse ({}) < Rle ({}) for dt={dt:?}",
                        enc.raw_body.len(),
                        rle_enc.raw_body.len()
                    );
                }

                let entry = BlockEntry {
                    first_row: 0,
                    row_count: ROW_COUNT as u16,
                    null_count: enc.null_count,
                    offset: 0,
                    stored_len: enc.raw_body.len() as u32,
                    raw_len: enc.raw_body.len() as u32,
                    encoding: enc.encoding,
                    codec: Codec::None,
                    block_flags: enc.block_flags,
                    min_inline_len: enc.min_inline_len,
                    max_inline_len: enc.max_inline_len,
                    ext_flags: 0,
                    reserved: [0; 2],
                    min_inline: enc.min_inline,
                    max_inline: enc.max_inline,
                };

                // 1. Full decode.
                let full = decode_mini_block(&enc.raw_body, &entry, &dt, None).unwrap();
                assert!(full.semantic_eq(&col), "full decode mismatch for {dt:?}");

                // 2. Selected decode: 0 hits (empty mask and null-only mask).
                let empty_mask = Bitmap::new_zeroed(ROW_COUNT);
                let dec_empty =
                    decode_mini_block_selected(&enc.raw_body, &entry, &dt, None, &empty_mask)
                        .unwrap();
                assert!(matches!(
                    dec_empty,
                    DecodedColumn::Const { ref value, len } if value.is_null() && len == ROW_COUNT
                ));

                let mut null_only_mask = Bitmap::new_zeroed(ROW_COUNT);
                let _ = null_only_mask.set(null_idx, true);
                let dec_null_only =
                    decode_mini_block_selected(&enc.raw_body, &entry, &dt, None, &null_only_mask)
                        .unwrap();
                assert!(matches!(
                    dec_null_only,
                    DecodedColumn::Const { ref value, len } if value.is_null() && len == ROW_COUNT
                ));

                // 3. Selected decode: 1 hit -> Const fast path.
                let mut one_hit_mask = Bitmap::new_zeroed(ROW_COUNT);
                let _ = one_hit_mask.set(first_hit, true);
                let dec_one =
                    decode_mini_block_selected(&enc.raw_body, &entry, &dt, None, &one_hit_mask)
                        .unwrap();
                match &dec_one {
                    DecodedColumn::Const { value, len } => {
                        assert_eq!(*len, ROW_COUNT);
                        assert!(value.semantic_eq(&col.get_scalar(first_hit).unwrap()));
                    }
                    other => panic!("expected Const fast path for 1-row hit, got {other:?}"),
                }

                // 4. Selected decode: partial hits & all hits.
                let mut partial_mask = Bitmap::new_zeroed(ROW_COUNT);
                let _ = partial_mask.set(null_idx, true);
                let _ = partial_mask.set(first_hit, true);
                let _ = partial_mask.set(mid_hit, true);
                let dec_partial =
                    decode_mini_block_selected(&enc.raw_body, &entry, &dt, None, &partial_mask)
                        .unwrap();
                for r in [null_idx, first_hit, mid_hit] {
                    assert!(
                        dec_partial
                            .get_scalar(r)
                            .unwrap()
                            .semantic_eq(&col.get_scalar(r).unwrap())
                    );
                }

                let all_ones = Bitmap::new_ones(ROW_COUNT);
                let dec_all =
                    decode_mini_block_selected(&enc.raw_body, &entry, &dt, None, &all_ones)
                        .unwrap();
                assert!(dec_all.semantic_eq(&col));

                // 5. Take decode: empty, sorted, unsorted, duplicate indices, all-null selection.
                let take_empty =
                    decode_mini_block_take(&enc.raw_body, &entry, &dt, None, &[]).unwrap();
                assert_eq!(take_empty.len(), 0);

                let take_cases: &[Vec<usize>] = &[
                    vec![first_hit, mid_hit],
                    vec![mid_hit, null_idx, first_hit, mid_hit, null_idx],
                    vec![null_idx, (null_idx + 1).min(ROW_COUNT - 1)],
                ];
                for req in take_cases {
                    let dec_take =
                        decode_mini_block_take(&enc.raw_body, &entry, &dt, None, req).unwrap();
                    let u32_req: Vec<u32> = req.iter().map(|&r| r as u32).collect();
                    let expected = col.take(&u32_req, None).unwrap();
                    assert!(
                        dec_take.semantic_eq(&expected),
                        "take mismatch for {dt:?} req={req:?}"
                    );
                }

                // All-null take explicitly returns Const(Null).
                let all_null_take =
                    decode_mini_block_take(&enc.raw_body, &entry, &dt, None, &[null_idx, null_idx])
                        .unwrap();
                assert!(matches!(
                    all_null_take,
                    DecodedColumn::Const { ref value, len: 2 } if value.is_null()
                ));
            }
        }
    }

    #[test]
    fn sparse_rejects_corrupt_inputs() {
        use crate::codec::{
            decode_mini_block, decode_mini_block_selected, decode_mini_block_take,
            encode_mini_block,
        };
        use crate::format::Codec;

        const ROW_COUNT: usize = 32;
        let mut is_valid = vec![false; ROW_COUNT];
        is_valid[3] = true;
        is_valid[17] = true;
        let nulls = Bitmap::from_bools(&is_valid);
        let col = DecodedColumn::Flat(
            DecodedFlatColumn::try_new(DecodedFlat::Int32(vec![42i32; ROW_COUNT]), Some(nulls))
                .unwrap(),
        );
        let enc =
            encode_mini_block(&col, &PhysicalType::Int32, WriteProfile::L0Fast, None).unwrap();
        assert_eq!(enc.encoding, Encoding::Sparse);

        let base_entry = BlockEntry {
            first_row: 0,
            row_count: ROW_COUNT as u16,
            null_count: enc.null_count,
            offset: 0,
            stored_len: enc.raw_body.len() as u32,
            raw_len: enc.raw_body.len() as u32,
            encoding: Encoding::Sparse,
            codec: Codec::None,
            block_flags: enc.block_flags,
            min_inline_len: 0,
            max_inline_len: 0,
            ext_flags: 0,
            reserved: [0; 2],
            min_inline: [0; 16],
            max_inline: [0; 16],
        };

        // 1. Truncated < 6 bytes.
        for len in 0..6 {
            assert!(
                parse_sparse_header(
                    &enc.raw_body[..len],
                    ROW_COUNT,
                    BLOCK_FLAG_HAS_NULLS,
                    &PhysicalType::Int32
                )
                .is_err()
            );
        }

        // 2. Missing BLOCK_FLAG_HAS_NULLS or BLOCK_FLAG_ALL_NULL set.
        assert!(parse_sparse_header(&enc.raw_body, ROW_COUNT, 0, &PhysicalType::Int32).is_err());
        assert!(
            parse_sparse_header(
                &enc.raw_body,
                ROW_COUNT,
                BLOCK_FLAG_HAS_NULLS | BLOCK_FLAG_ALL_NULL,
                &PhysicalType::Int32
            )
            .is_err()
        );

        // 3. non_null_count == 0 and non_null_count == row_count.
        let mut zero_nn = enc.raw_body.clone();
        zero_nn[..4].copy_from_slice(&0u32.to_le_bytes());
        assert!(
            parse_sparse_header(
                &zero_nn,
                ROW_COUNT,
                BLOCK_FLAG_HAS_NULLS,
                &PhysicalType::Int32
            )
            .is_err()
        );

        let mut full_nn = enc.raw_body.clone();
        full_nn[..4].copy_from_slice(&(ROW_COUNT as u32).to_le_bytes());
        assert!(
            parse_sparse_header(
                &full_nn,
                ROW_COUNT,
                BLOCK_FLAG_HAS_NULLS,
                &PhysicalType::Int32
            )
            .is_err()
        );

        // 4. delta_bw > 32.
        let mut bad_bw = enc.raw_body.clone();
        bad_bw[4] = 33;
        assert!(
            parse_sparse_header(
                &bad_bw,
                ROW_COUNT,
                BLOCK_FLAG_HAS_NULLS,
                &PhysicalType::Int32
            )
            .is_err()
        );

        // 5. Truncated packed_deltas.
        let mut trunc_deltas = Vec::new();
        trunc_deltas.extend_from_slice(&2u32.to_le_bytes());
        trunc_deltas.push(8); // 2 * 8 bits = 2 bytes needed, plus 1 byte inner_enc
        trunc_deltas.push(0); // only 1 byte -> truncated
        assert!(
            parse_sparse_header(
                &trunc_deltas,
                ROW_COUNT,
                BLOCK_FLAG_HAS_NULLS,
                &PhysicalType::Int32
            )
            .is_err()
        );

        // 6. Index overflow >= row_count (both deltas[0] and prefix-summed deltas[1]).
        for deltas in [vec![ROW_COUNT as u32, 0], vec![5, ROW_COUNT as u32 - 5]] {
            let bw = min_bits_u32(&deltas);
            let mut body = Vec::new();
            body.extend_from_slice(&(deltas.len() as u32).to_le_bytes());
            body.push(bw);
            pack_u32(&deltas, bw, &mut body).unwrap();
            body.push(Encoding::Plain as u8);
            body.extend_from_slice(&[0u8; 8]);
            assert!(
                parse_sparse_header(&body, ROW_COUNT, BLOCK_FLAG_HAS_NULLS, &PhysicalType::Int32)
                    .is_err()
            );
        }

        // 7. Forbidden inner_enc (Sparse, Rle, Const, Dict).
        let hdr_only_len = 5 + packed_bytes_len(2, enc.raw_body[4]).unwrap();
        for forbidden in [
            Encoding::Sparse,
            Encoding::Rle,
            Encoding::Const,
            Encoding::Dict,
        ] {
            let mut bad_inner = enc.raw_body.clone();
            bad_inner[hdr_only_len] = forbidden as u8;
            assert!(
                parse_sparse_header(
                    &bad_inner,
                    ROW_COUNT,
                    BLOCK_FLAG_HAS_NULLS,
                    &PhysicalType::Int32
                )
                .is_err()
            );
        }

        // 8. Corrupt inner_body rejected even on 0-hit selected & take decode.
        let mut corrupt_inner = enc.raw_body[..=hdr_only_len].to_vec();
        corrupt_inner.extend_from_slice(&[0xFF; 1]); // truncated Plain Int32 (needs 8 bytes)
        let mut corrupt_entry = base_entry;
        corrupt_entry.raw_len = corrupt_inner.len() as u32;
        corrupt_entry.stored_len = corrupt_inner.len() as u32;
        let zero_mask = Bitmap::new_zeroed(ROW_COUNT);
        assert!(
            decode_mini_block_selected(
                &corrupt_inner,
                &corrupt_entry,
                &PhysicalType::Int32,
                None,
                &zero_mask
            )
            .is_err()
        );
        assert!(
            decode_mini_block_take(
                &corrupt_inner,
                &corrupt_entry,
                &PhysicalType::Int32,
                None,
                &[]
            )
            .is_err()
        );
        assert!(
            decode_mini_block_take(
                &corrupt_inner,
                &corrupt_entry,
                &PhysicalType::Int32,
                None,
                &[0] // null row -> 0 hits
            )
            .is_err()
        );

        // 9. PhysicalType::Null rejected directly and in validate_list_child_header.
        assert!(
            parse_sparse_header(
                &enc.raw_body,
                ROW_COUNT,
                BLOCK_FLAG_HAS_NULLS,
                &PhysicalType::Null
            )
            .is_err()
        );
        let mut list_null_body = Vec::new();
        let l_bw = min_bits_u32(&[ROW_COUNT as u32]);
        list_null_body.push(l_bw);
        pack_u32(&[ROW_COUNT as u32], l_bw, &mut list_null_body).unwrap();
        list_null_body.push(Encoding::Sparse as u8);
        list_null_body.push(BLOCK_FLAG_HAS_NULLS);
        list_null_body.extend_from_slice(&(ROW_COUNT as u32).to_le_bytes());
        list_null_body.extend_from_slice(&(ROW_COUNT as u32 - 2).to_le_bytes());
        list_null_body.push(0); // min_inline_len
        list_null_body.extend_from_slice(&[0u8; 16]);
        list_null_body.push(0); // has_dict = 0
        list_null_body.extend_from_slice(&(enc.raw_body.len() as u32).to_le_bytes());
        list_null_body.extend_from_slice(&enc.raw_body);
        let list_entry = BlockEntry {
            first_row: 0,
            row_count: 1,
            null_count: 0,
            offset: 0,
            stored_len: list_null_body.len() as u32,
            raw_len: list_null_body.len() as u32,
            encoding: Encoding::ListEncoded,
            codec: Codec::None,
            block_flags: 0,
            min_inline_len: 0,
            max_inline_len: 0,
            ext_flags: 0,
            reserved: [0; 2],
            min_inline: [0; 16],
            max_inline: [0; 16],
        };
        let list_null_dt = PhysicalType::List(Box::new(PhysicalType::Null));
        assert!(decode_mini_block(&list_null_body, &list_entry, &list_null_dt, None).is_err());
    }
}
