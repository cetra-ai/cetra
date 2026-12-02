//! Wide payload chunking, `.ctpk` chunk packs, tail-sharing `PayloadRefs`, and exact substring search.

pub(crate) mod chunk_row_index;
#[cfg(feature = "write")]
pub mod chunker;
pub mod pack;
pub(crate) mod posting;
pub mod search;

use std::borrow::Cow;
#[cfg(feature = "write")]
use std::collections::BTreeMap;
use std::collections::VecDeque;
use std::fmt;

use crate::FormatError;
use crate::bitmap::Bitmap;
#[cfg(feature = "write")]
use crate::codec::WriteProfile;
#[cfg(feature = "write")]
use crate::format::MAX_DECOMPRESS_RATIO;
#[cfg(feature = "write")]
use crate::format::MAX_DECOMPRESS_SLACK;
#[cfg(feature = "write")]
use crate::format::MAX_ROW_PAYLOAD_BYTES;
use crate::format::{
    BLOCK_FRAME_HEADER_LEN, BLOCK_MAGIC, BlockEntry, Codec, Encoding, MAX_BATCH_DECODED_BYTES,
    MAX_BLOCK_RAW_BYTES, MAX_CHUNKS_PER_ROW, MAX_REF_CHAIN_DEPTH, MAX_ROWS_PER_FILE,
    check_decompress_bounds, decompress_checked, decompress_checked_into,
};
use crate::simd::bitpack::zigzag_decode_i64;
#[cfg(feature = "write")]
use crate::simd::bitpack::zigzag_encode_i64;

/// Mode byte at offset 0 of a sub-chunked `PayloadRefs` mini-block body (`0`/`1` = monolithic
/// null-flag prefix, `2` = independently compressed 1024-row sub-chunks with outer `Codec::None`,
/// `3` = split inline/refs container with outer `Codec::None`).
pub(crate) const PAYLOAD_REFS_MODE_SUBCHUNKED: u8 = 2;
/// Container mode byte for split inline/refs `PayloadRefs` blocks (outer block `Codec::None`).
pub(crate) const PAYLOAD_REFS_MODE_SPLIT_INLINE: u8 = 3;
/// Fixed header bytes before `pack_bounds` in `PAYLOAD_REFS_MODE_SPLIT_INLINE`.
pub(crate) const SPLIT_INLINE_HEADER_LEN: usize = 14;
/// Per-pack bound record `(pack_idx: u16, max_chunk_id: u32, pack_flags: u8)` in `SplitInline` prefix.
pub(crate) const SPLIT_INLINE_PACK_BOUND_LEN: usize = 7;
/// Bit 0 of `pack_flags` in a `SplitInline` pack-bound entry: at least one multi-chunk row references this pack.
const SPLIT_INLINE_PACK_FLAG_MULTI_CHUNK: u8 = 0x01;
/// Trailing `inline_crc32c` (4 B) immediately following `inline_stream_stored`.
pub(crate) const SPLIT_INLINE_CRC_LEN: usize = 4;
/// `refs_raw_len: u32` (4 B) immediately following `inline_crc32c` (`0` when `refs_codec == 0xFF`).
pub(crate) const SPLIT_INLINE_REFS_RAW_LEN_BYTES: usize = 4;
/// `refs_codec` sentinel meaning `refs_stream_stored` is a `PAYLOAD_REFS_MODE_SUBCHUNKED` container.
const SPLIT_INLINE_REFS_CODEC_SUBCHUNKED: u8 = 0xFF;
/// Target row count per independent sub-chunk inside a sub-chunked `PayloadRefs` mini-block.
#[cfg(feature = "write")]
const PAYLOAD_REFS_SUBCHUNK_ROWS: u16 = 1024;
/// Minimum monolithic raw byte size (`64 KiB`) required to attempt sub-chunked `PayloadRefs`.
#[cfg(feature = "write")]
const PAYLOAD_REFS_SUBCHUNK_MIN_RAW: usize = 64 * 1024;
/// Hard per-block overhead ceiling (`16 KiB`) over monolithic Zstd for sub-chunked `PayloadRefs`.
#[cfg(feature = "write")]
const PAYLOAD_REFS_SUBCHUNK_MAX_EXTRA_BYTES: usize = 16 * 1024;
/// Fixed header length (`mode(1) + chunk_count(4) + rows_per_chunk(2)`) of a sub-chunked body.
const PAYLOAD_REFS_SUBCHUNK_HEADER_LEN: usize = 7;
/// Per-chunk table entry length (`codec(1) + raw_len(4) + stored_len(4)`).
const PAYLOAD_REFS_SUBCHUNK_ENTRY_LEN: usize = 9;

/// Maximum lookback distance (`1..=32`) allowed by the wire decoder for `PayloadRefs` delta rows.
const MAX_TAIL_SHARE_BACK: usize = 32;
/// Encoder lookback window (`1..=8`) for fast `PayloadRefs` tail-sharing.
#[cfg(feature = "write")]
const ENCODE_TAIL_SHARE_BACK: usize = 8;
/// Tag for inline payload bytes (`<= 256 B`, or up to `u16::MAX`).
const TAG_INLINE: u8 = 0;
/// Tag for keyframe chunk reference list.
const TAG_KEYFRAME: u8 = 1;
/// Tag for delta tail-sharing chunk reference list.
const TAG_DELTA: u8 = 2;
/// Row tag inside a `SplitInline` `refs_stream` indicating the row's inline bytes live in `inline_stream`.
const TAG_SPLIT_INLINE: u8 = 3;
/// Bit 0 of `SplitInline` `flags: u16`: at least one row in `refs_stream` has `chunk_ids.len() >= 2`.
const SPLIT_INLINE_FLAG_HAS_MULTI_CHUNK: u16 = 0x0001;

type RefHistoryEntry = Option<(Vec<(u16, u32)>, u8)>;
type RefHistory = VecDeque<RefHistoryEntry>;

/// One logical row in a `PayloadRefs` column block.
#[derive(Clone, PartialEq, Eq)]
pub enum PayloadRefRow {
    /// SQL NULL payload.
    Null,
    /// Short payload stored inline inside the `.cetra` block (`<= 256 B`).
    Inline(Vec<u8>),
    /// Sequence of `(pack_idx, chunk_id)` references into `.ctpk` packs (or `0xFFFF` for L0 local).
    Chunks(Vec<(u16, u32)>),
}

impl fmt::Debug for PayloadRefRow {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Null => f.write_str("Null"),
            Self::Inline(bytes) => f.debug_struct("Inline").field("len", &bytes.len()).finish(),
            Self::Chunks(chunks) => f
                .debug_struct("Chunks")
                .field("count", &chunks.len())
                .finish(),
        }
    }
}

/// Encodes `rows` using null-bitmap prefix + tail-sharing keyframe/delta compression.
#[cfg(feature = "write")]
pub fn encode_payload_refs(rows: &[PayloadRefRow], out: &mut Vec<u8>) -> Result<(), FormatError> {
    let _ = encode_payload_refs_with_inline_mode(rows, false, out)?;
    Ok(())
}

/// Encodes `rows` using either monolithic `TAG_INLINE` or `SplitInline` `TAG_SPLIT_INLINE`,
/// returning `true` if any `Chunks` row contains `>= 2` chunks.
#[cfg(feature = "write")]
fn encode_payload_refs_with_inline_mode(
    rows: &[PayloadRefRow],
    use_split_inline_tag: bool,
    out: &mut Vec<u8>,
) -> Result<bool, FormatError> {
    if rows.len() as u64 > MAX_ROWS_PER_FILE {
        return Err(FormatError::BoundsExceeded {
            reason: "payload refs row count exceeds MAX_ROWS_PER_FILE",
        });
    }

    let has_nulls = rows.iter().any(|r| matches!(r, PayloadRefRow::Null));
    out.push(u8::from(has_nulls));
    if has_nulls {
        let mut validity = Bitmap::new_zeroed(rows.len());
        for (i, row) in rows.iter().enumerate() {
            if !matches!(row, PayloadRefRow::Null) {
                let _ = validity.set(i, true);
            }
        }
        out.extend_from_slice(&validity.to_bytes());
    }

    let mut history: RefHistory = VecDeque::with_capacity(ENCODE_TAIL_SHARE_BACK);
    let mut scratch_delta = Vec::new();
    let mut has_multi_chunk = false;

    for row in rows {
        match row {
            PayloadRefRow::Null => {}
            PayloadRefRow::Inline(bytes) => {
                let len = u16::try_from(bytes.len()).map_err(|_| FormatError::BoundsExceeded {
                    reason: "inline payload length exceeds u16::MAX",
                })?;
                if use_split_inline_tag {
                    out.push(TAG_SPLIT_INLINE);
                } else {
                    out.push(TAG_INLINE);
                    out.extend_from_slice(&len.to_le_bytes());
                    out.extend_from_slice(bytes);
                }
                push_history_capped(&mut history, None, ENCODE_TAIL_SHARE_BACK);
            }
            PayloadRefRow::Chunks(chunks) => {
                if chunks.len() > MAX_CHUNKS_PER_ROW {
                    return Err(FormatError::BoundsExceeded {
                        reason: "row chunks exceed MAX_CHUNKS_PER_ROW",
                    });
                }
                if chunks.len() >= 2 {
                    has_multi_chunk = true;
                }

                // Search lookback window (1..=8) for longest shared prefix with chain depth < 15.
                let mut best: Option<(usize, usize, u8)> = None;
                let max_back = history.len().min(ENCODE_TAIL_SHARE_BACK);
                let cur_len = chunks.len();
                for back in 1..=max_back {
                    if let Some((prev_chunks, prev_depth)) = &history[history.len() - back] {
                        if (*prev_depth as usize) >= MAX_REF_CHAIN_DEPTH {
                            continue;
                        }
                        let lcp = common_prefix_len(prev_chunks, chunks).min(u16::MAX as usize);
                        let n_new = cur_len - lcp;
                        if lcp > 0
                            && n_new <= u16::MAX as usize
                            && best.is_none_or(|(_, best_lcp, _)| lcp > best_lcp)
                        {
                            best = Some((back, lcp, *prev_depth + 1));
                            if lcp == cur_len.min(prev_chunks.len()) {
                                break;
                            }
                        }
                    }
                }

                let keyframe_bytes = 1usize + 2 + chunks.len() * 6;
                let mut wrote_delta = false;

                if let Some((back, keep_prefix, new_depth)) = best {
                    scratch_delta.clear();
                    let mut prev = if keep_prefix > 0 {
                        chunks[keep_prefix - 1]
                    } else {
                        (0u16, 0u32)
                    };
                    for &(pack_idx, chunk_id) in &chunks[keep_prefix..] {
                        let p_delta = i64::from(pack_idx) - i64::from(prev.0);
                        let c_delta = i64::from(chunk_id) - i64::from(prev.1);
                        encode_varint_u64(zigzag_encode_i64(p_delta), &mut scratch_delta);
                        encode_varint_u64(zigzag_encode_i64(c_delta), &mut scratch_delta);
                        prev = (pack_idx, chunk_id);
                    }
                    let delta_total_bytes = 1 + 1 + 2 + 2 + scratch_delta.len();
                    if delta_total_bytes < keyframe_bytes {
                        out.push(TAG_DELTA);
                        out.push(back as u8);
                        out.extend_from_slice(&(keep_prefix as u16).to_le_bytes());
                        out.extend_from_slice(&((chunks.len() - keep_prefix) as u16).to_le_bytes());
                        out.extend_from_slice(&scratch_delta);
                        push_history_capped(
                            &mut history,
                            Some((chunks.clone(), new_depth)),
                            ENCODE_TAIL_SHARE_BACK,
                        );
                        wrote_delta = true;
                    }
                }

                if !wrote_delta {
                    let n_chunks =
                        u16::try_from(chunks.len()).map_err(|_| FormatError::BoundsExceeded {
                            reason: "keyframe chunk count exceeds u16::MAX",
                        })?;
                    out.push(TAG_KEYFRAME);
                    out.extend_from_slice(&n_chunks.to_le_bytes());
                    for &(pack_idx, chunk_id) in chunks {
                        out.extend_from_slice(&pack_idx.to_le_bytes());
                        out.extend_from_slice(&chunk_id.to_le_bytes());
                    }
                    push_history_capped(
                        &mut history,
                        Some((chunks.clone(), 0)),
                        ENCODE_TAIL_SHARE_BACK,
                    );
                }
            }
        }
    }

    Ok(has_multi_chunk)
}

/// Fast `L0Fast` encoder emitting `TAG_INLINE` / `TAG_KEYFRAME` directly without tail-sharing.
#[cfg(feature = "write")]
pub fn encode_payload_refs_l0_direct(
    rows: &[PayloadRefRow],
    out: &mut Vec<u8>,
) -> Result<(), FormatError> {
    if rows.len() as u64 > MAX_ROWS_PER_FILE {
        return Err(FormatError::BoundsExceeded {
            reason: "payload refs row count exceeds MAX_ROWS_PER_FILE",
        });
    }

    let has_nulls = rows.iter().any(|r| matches!(r, PayloadRefRow::Null));
    out.push(u8::from(has_nulls));
    if has_nulls {
        let mut validity = Bitmap::new_zeroed(rows.len());
        for (i, row) in rows.iter().enumerate() {
            if !matches!(row, PayloadRefRow::Null) {
                let _ = validity.set(i, true);
            }
        }
        out.extend_from_slice(&validity.to_bytes());
    }

    for row in rows {
        match row {
            PayloadRefRow::Null => {}
            PayloadRefRow::Inline(bytes) => {
                let len = u16::try_from(bytes.len()).map_err(|_| FormatError::BoundsExceeded {
                    reason: "inline payload length exceeds u16::MAX",
                })?;
                out.push(TAG_INLINE);
                out.extend_from_slice(&len.to_le_bytes());
                out.extend_from_slice(bytes);
            }
            PayloadRefRow::Chunks(chunks) => {
                if chunks.len() > MAX_CHUNKS_PER_ROW {
                    return Err(FormatError::BoundsExceeded {
                        reason: "row chunks exceed MAX_CHUNKS_PER_ROW",
                    });
                }
                let n_chunks =
                    u16::try_from(chunks.len()).map_err(|_| FormatError::BoundsExceeded {
                        reason: "keyframe chunk count exceeds u16::MAX",
                    })?;
                out.push(TAG_KEYFRAME);
                out.extend_from_slice(&n_chunks.to_le_bytes());
                for &(pack_idx, chunk_id) in chunks {
                    out.extend_from_slice(&pack_idx.to_le_bytes());
                    out.extend_from_slice(&chunk_id.to_le_bytes());
                }
            }
        }
    }

    Ok(())
}

/// Zero-copy `L0Fast` streaming encoder directly from `(offsets, all_bytes)` (`Utf8Buffer`, `RawUtf8Buffer`, or `BinaryBuffer`) into `out`.
///
/// Returns the mini-block's `null_count`. When all `mb_len` rows are null, `out` is left empty.
#[allow(clippy::too_many_arguments)]
#[cfg(feature = "write")]
pub(crate) fn encode_payload_refs_l0_from_bytes<F>(
    offsets: &[u32],
    all_bytes: &[u8],
    col_nulls: Option<&Bitmap>,
    row_off: usize,
    mb_len: usize,
    inline_threshold: usize,
    l0_pack_idx: u16,
    mut append_row_chunks: F,
    out: &mut Vec<u8>,
) -> Result<u32, FormatError>
where
    F: FnMut(&[u8], &mut Vec<u32>) -> Result<(), FormatError>,
{
    if mb_len as u64 > MAX_ROWS_PER_FILE {
        return Err(FormatError::BoundsExceeded {
            reason: "payload refs row count exceeds MAX_ROWS_PER_FILE",
        });
    }

    let mut null_count = 0usize;
    if let Some(bm) = col_nulls {
        for r in row_off..row_off + mb_len {
            if !bm.get(r) {
                null_count += 1;
            }
        }
    }
    let null_count_u32 = u32::try_from(null_count).map_err(|_| FormatError::BoundsExceeded {
        reason: "payload refs null_count overflows u32",
    })?;
    if null_count == mb_len {
        return Ok(null_count_u32);
    }

    let has_nulls = null_count > 0;
    out.push(u8::from(has_nulls));
    if let Some(bm) = col_nulls
        && has_nulls
    {
        let mut validity = Bitmap::new_zeroed(mb_len);
        for i in 0..mb_len {
            if bm.get(row_off + i) {
                let _ = validity.set(i, true);
            }
        }
        out.extend_from_slice(&validity.to_bytes());
    }

    let mut row_cids = Vec::new();
    for r in row_off..row_off + mb_len {
        if col_nulls.is_some_and(|bm| !bm.get(r)) {
            continue;
        }
        let s = offsets[r] as usize;
        let e = offsets[r + 1] as usize;
        let bytes = &all_bytes[s..e];
        if bytes.len() > MAX_ROW_PAYLOAD_BYTES {
            return Err(FormatError::BoundsExceeded {
                reason: "row payload exceeds MAX_ROW_PAYLOAD_BYTES",
            });
        }
        if bytes.len() <= inline_threshold {
            let len = u16::try_from(bytes.len()).map_err(|_| FormatError::BoundsExceeded {
                reason: "inline payload length exceeds u16::MAX",
            })?;
            out.push(TAG_INLINE);
            out.extend_from_slice(&len.to_le_bytes());
            out.extend_from_slice(bytes);
        } else {
            row_cids.clear();
            append_row_chunks(bytes, &mut row_cids)?;
            if row_cids.len() > MAX_CHUNKS_PER_ROW {
                return Err(FormatError::BoundsExceeded {
                    reason: "row chunks exceed MAX_CHUNKS_PER_ROW",
                });
            }
            let n_chunks =
                u16::try_from(row_cids.len()).map_err(|_| FormatError::BoundsExceeded {
                    reason: "keyframe chunk count exceeds u16::MAX",
                })?;
            out.push(TAG_KEYFRAME);
            out.extend_from_slice(&n_chunks.to_le_bytes());
            for &cid in &row_cids {
                out.extend_from_slice(&l0_pack_idx.to_le_bytes());
                out.extend_from_slice(&cid.to_le_bytes());
            }
        }
    }

    Ok(null_count_u32)
}

/// Returns `true` if `raw_body` uses the self-framed `PAYLOAD_REFS_MODE_SUBCHUNKED` wire format
/// (which already compresses each 1024-row sub-chunk independently and must use outer `Codec::None`).
#[cfg(test)]
#[inline]
pub(crate) fn payload_refs_is_subchunked(raw_body: &[u8]) -> bool {
    raw_body.first() == Some(&PAYLOAD_REFS_MODE_SUBCHUNKED)
}

/// Result of adaptive `PayloadRefs` mini-block encoding.
#[cfg(feature = "write")]
pub(crate) enum EncodedPayloadRefs {
    /// Uncompressed monolithic `PayloadRefs` body (outer codec chosen by writer).
    Raw(Vec<u8>),
    /// Sub-chunked `PayloadRefs` body (`PAYLOAD_REFS_MODE_SUBCHUNKED`, stored with outer `Codec::None`).
    Subchunked(Vec<u8>),
    /// Split inline/refs `PayloadRefs` body (`PAYLOAD_REFS_MODE_SPLIT_INLINE`, stored with outer `Codec::None`).
    SplitInline {
        body: Vec<u8>,
        inline_prefix_len: u32,
        /// Sum of uncompressed inline + refs byte lengths (used by `encoded_payload_refs_trigram_len`
        /// so Wave-1 narrow inline trigram blooms use uncompressed size, preserving `>= 512 B` threshold).
        uncompressed_len: usize,
    },
}

#[cfg(feature = "write")]
impl EncodedPayloadRefs {
    #[cfg(feature = "write")]
    pub(crate) fn empty() -> Self {
        Self::Raw(Vec::new())
    }

    #[cfg(feature = "write")]
    pub(crate) fn byte_len(&self) -> usize {
        match self {
            Self::Raw(b) | Self::Subchunked(b) | Self::SplitInline { body: b, .. } => b.len(),
        }
    }
}

#[inline]
#[cfg(feature = "write")]
fn split_inline_ratio_ok(raw_len: usize, stored_len: usize) -> bool {
    (raw_len as u64)
        <= (stored_len as u64)
            .saturating_mul(MAX_DECOMPRESS_RATIO)
            .saturating_add(MAX_DECOMPRESS_SLACK)
}

#[cfg(feature = "write")]
fn try_encode_payload_refs_split_inline(
    rows: &[PayloadRefRow],
) -> Result<Option<EncodedPayloadRefs>, FormatError> {
    if rows.len() > u16::MAX as usize {
        return Ok(None);
    }
    let mut inline_count = 0u32;
    let mut inline_bytes_total = 0usize;
    let mut pack_map: BTreeMap<u16, (u32, bool)> = BTreeMap::new();
    for row in rows {
        match row {
            PayloadRefRow::Null => {}
            PayloadRefRow::Inline(bytes) => {
                if bytes.len() > u16::MAX as usize {
                    return Ok(None);
                }
                inline_count = inline_count.saturating_add(1);
                inline_bytes_total = inline_bytes_total.saturating_add(4 + bytes.len());
            }
            PayloadRefRow::Chunks(refs) => {
                let is_multi = refs.len() >= 2;
                for &(pack_idx, chunk_id) in refs {
                    pack_map
                        .entry(pack_idx)
                        .and_modify(|(max_cid, multi)| {
                            *max_cid = (*max_cid).max(chunk_id);
                            *multi |= is_multi;
                        })
                        .or_insert((chunk_id, is_multi));
                    if pack_map.len() > usize::from(u8::MAX) {
                        return Ok(None);
                    }
                }
            }
        }
    }
    if inline_count == 0 || pack_map.is_empty() {
        return Ok(None);
    }
    let Ok(pack_bound_count) = u8::try_from(pack_map.len()) else {
        return Ok(None);
    };

    let inline_raw_len = 4usize.saturating_add(inline_bytes_total);
    if inline_raw_len > MAX_BLOCK_RAW_BYTES {
        return Ok(None);
    }
    let mut inline_raw = Vec::with_capacity(inline_raw_len);
    inline_raw.extend_from_slice(&inline_count.to_le_bytes());
    for (r, row) in rows.iter().enumerate() {
        if let PayloadRefRow::Inline(bytes) = row {
            inline_raw.extend_from_slice(&(r as u16).to_le_bytes());
            inline_raw.extend_from_slice(&(bytes.len() as u16).to_le_bytes());
            inline_raw.extend_from_slice(bytes);
        }
    }

    let inline_lz4 = lz4_flex::block::compress(&inline_raw);
    let (inline_codec, inline_stored) = if inline_lz4.len() < inline_raw.len()
        && split_inline_ratio_ok(inline_raw.len(), inline_lz4.len())
    {
        (Codec::Lz4, inline_lz4)
    } else {
        (Codec::None, inline_raw)
    };
    let Ok(inline_raw_len_u32) = u32::try_from(inline_raw_len) else {
        return Ok(None);
    };
    let Ok(inline_stored_len_u32) = u32::try_from(inline_stored.len()) else {
        return Ok(None);
    };

    let mut has_multi_chunk = false;
    let refs_codec_byte: u8;
    let refs_raw_len_u32: u32;
    let refs_uncompressed_len: usize;
    let refs_stored: Vec<u8>;

    if rows.len() > usize::from(PAYLOAD_REFS_SUBCHUNK_ROWS) {
        let rows_per_chunk = usize::from(PAYLOAD_REFS_SUBCHUNK_ROWS);
        let chunk_count = rows.len().div_ceil(rows_per_chunk);
        let Ok(chunk_count_u32) = u32::try_from(chunk_count) else {
            return Ok(None);
        };
        let mut meta: Vec<(Codec, u32, u32)> = Vec::with_capacity(chunk_count);
        let mut payloads = Vec::new();
        let mut sub_raw = Vec::new();
        let mut total_raw = 0usize;

        for chunk in rows.chunks(rows_per_chunk) {
            sub_raw.clear();
            has_multi_chunk |= encode_payload_refs_with_inline_mode(chunk, true, &mut sub_raw)?;
            let raw_len = sub_raw.len();
            total_raw = total_raw
                .checked_add(raw_len)
                .ok_or(FormatError::BoundsExceeded {
                    reason: "split-inline subchunked refs raw size overflow",
                })?;
            if total_raw > MAX_BLOCK_RAW_BYTES {
                return Ok(None);
            }
            let Ok(raw_len_u32) = u32::try_from(raw_len) else {
                return Ok(None);
            };
            let lb = lz4_flex::block::compress(&sub_raw);
            let (codec, bytes): (Codec, &[u8]) =
                if lb.len() < raw_len && split_inline_ratio_ok(raw_len, lb.len()) {
                    (Codec::Lz4, &lb)
                } else {
                    (Codec::None, &sub_raw)
                };
            let Ok(stored_len_u32) = u32::try_from(bytes.len()) else {
                return Ok(None);
            };
            meta.push((codec, raw_len_u32, stored_len_u32));
            payloads.extend_from_slice(bytes);
        }

        let header_len = PAYLOAD_REFS_SUBCHUNK_HEADER_LEN
            .saturating_add(chunk_count.saturating_mul(PAYLOAD_REFS_SUBCHUNK_ENTRY_LEN));
        let sub_total = header_len.saturating_add(payloads.len());
        if sub_total > MAX_BLOCK_RAW_BYTES {
            return Ok(None);
        }
        let mut sub_out = Vec::with_capacity(sub_total);
        sub_out.push(PAYLOAD_REFS_MODE_SUBCHUNKED);
        sub_out.extend_from_slice(&chunk_count_u32.to_le_bytes());
        sub_out.extend_from_slice(&PAYLOAD_REFS_SUBCHUNK_ROWS.to_le_bytes());
        for &(codec, raw_len, stored_len) in &meta {
            sub_out.push(codec as u8);
            sub_out.extend_from_slice(&raw_len.to_le_bytes());
            sub_out.extend_from_slice(&stored_len.to_le_bytes());
        }
        sub_out.extend_from_slice(&payloads);

        refs_codec_byte = SPLIT_INLINE_REFS_CODEC_SUBCHUNKED;
        refs_raw_len_u32 = 0;
        refs_uncompressed_len = total_raw;
        refs_stored = sub_out;
    } else {
        let mut refs_raw = Vec::new();
        has_multi_chunk = encode_payload_refs_with_inline_mode(rows, true, &mut refs_raw)?;
        if refs_raw.len() > MAX_BLOCK_RAW_BYTES {
            return Ok(None);
        }
        let Ok(raw_len_u32) = u32::try_from(refs_raw.len()) else {
            return Ok(None);
        };
        refs_uncompressed_len = refs_raw.len();
        refs_raw_len_u32 = raw_len_u32;
        let lb = lz4_flex::block::compress(&refs_raw);
        if lb.len() < refs_raw.len() && split_inline_ratio_ok(refs_raw.len(), lb.len()) {
            refs_codec_byte = Codec::Lz4 as u8;
            refs_stored = lb;
        } else {
            refs_codec_byte = Codec::None as u8;
            refs_stored = refs_raw;
        }
    }

    let bounds_bytes = usize::from(pack_bound_count).saturating_mul(SPLIT_INLINE_PACK_BOUND_LEN);
    let body_len = SPLIT_INLINE_HEADER_LEN
        .saturating_add(bounds_bytes)
        .saturating_add(inline_stored.len())
        .saturating_add(SPLIT_INLINE_CRC_LEN)
        .saturating_add(SPLIT_INLINE_REFS_RAW_LEN_BYTES)
        .saturating_add(refs_stored.len());
    if body_len > MAX_BLOCK_RAW_BYTES {
        return Ok(None);
    }

    let prefix_usize = BLOCK_FRAME_HEADER_LEN
        .saturating_add(SPLIT_INLINE_HEADER_LEN)
        .saturating_add(bounds_bytes)
        .saturating_add(inline_stored.len())
        .saturating_add(SPLIT_INLINE_CRC_LEN);
    let Ok(inline_prefix_len) = u32::try_from(prefix_usize) else {
        return Ok(None);
    };

    let flags: u16 = if has_multi_chunk {
        SPLIT_INLINE_FLAG_HAS_MULTI_CHUNK
    } else {
        0
    };
    let mut body = Vec::with_capacity(body_len);
    body.push(PAYLOAD_REFS_MODE_SPLIT_INLINE);
    body.push(inline_codec as u8);
    body.push(refs_codec_byte);
    body.push(pack_bound_count);
    body.extend_from_slice(&flags.to_le_bytes());
    body.extend_from_slice(&inline_raw_len_u32.to_le_bytes());
    body.extend_from_slice(&inline_stored_len_u32.to_le_bytes());
    for (pack_idx, (max_chunk_id, is_multi)) in pack_map {
        body.extend_from_slice(&pack_idx.to_le_bytes());
        body.extend_from_slice(&max_chunk_id.to_le_bytes());
        body.push(if is_multi {
            SPLIT_INLINE_PACK_FLAG_MULTI_CHUNK
        } else {
            0
        });
    }
    body.extend_from_slice(&inline_stored);
    let inline_crc = crc32c::crc32c(&body);
    body.extend_from_slice(&inline_crc.to_le_bytes());
    body.extend_from_slice(&refs_raw_len_u32.to_le_bytes());
    body.extend_from_slice(&refs_stored);

    Ok(Some(EncodedPayloadRefs::SplitInline {
        body,
        inline_prefix_len,
        uncompressed_len: inline_raw_len.saturating_add(refs_uncompressed_len),
    }))
}

/// Encodes `rows`, automatically choosing `PAYLOAD_REFS_MODE_SPLIT_INLINE` for mixed inline+chunk
/// `L1Compact` blocks (`<= u16::MAX` rows) when `allow_split_inline` is `true`, or 1024-row
/// independently LZ4-compressed sub-chunks (`PAYLOAD_REFS_MODE_SUBCHUNKED`) for large `L1Compact`
/// blocks (`> 1024` rows and `>= 64 KiB` raw) when the sub-chunked representation stays within
/// `115%` and `+16 KiB` of monolithic LZ4.
#[cfg(feature = "write")]
pub(crate) fn encode_payload_refs_adaptive(
    rows: &[PayloadRefRow],
    profile: WriteProfile,
    allow_split_inline: bool,
) -> Result<EncodedPayloadRefs, FormatError> {
    if allow_split_inline
        && profile == WriteProfile::L1Compact
        && let Some(split) = try_encode_payload_refs_split_inline(rows)?
    {
        return Ok(split);
    }

    let mut plain_raw = Vec::new();
    encode_payload_refs(rows, &mut plain_raw)?;

    if profile == WriteProfile::L1Compact
        && rows.len() > usize::from(PAYLOAD_REFS_SUBCHUNK_ROWS)
        && plain_raw.len() >= PAYLOAD_REFS_SUBCHUNK_MIN_RAW
    {
        return try_encode_payload_refs_subchunked(rows, plain_raw);
    }

    Ok(EncodedPayloadRefs::Raw(plain_raw))
}

/// Strips and validates the 8-byte `(item_count: u32 LE, null_count: u32 LE)` prefix of a
/// `COL_FLAG_IS_VARLEN_CHILD` `PayloadRefs` mini-block, rejecting `PAYLOAD_REFS_MODE_SPLIT_INLINE`
/// as `FormatError::Corrupt`.
pub(crate) fn parse_varlen_payload_refs_body(
    raw: &[u8],
    expected_item_count: usize,
) -> Result<(u32, &[u8]), FormatError> {
    if raw.len() < 8 {
        return Err(FormatError::Corrupt {
            reason: "truncated varlen PayloadRefs 8-byte header",
        });
    }
    let item_count = u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]) as usize;
    let null_count = u32::from_le_bytes([raw[4], raw[5], raw[6], raw[7]]);
    if item_count != expected_item_count || (null_count as usize) > item_count {
        return Err(FormatError::Corrupt {
            reason: "varlen PayloadRefs header item_count/null_count mismatch",
        });
    }
    let inner = &raw[8..];
    if inner.first() == Some(&PAYLOAD_REFS_MODE_SPLIT_INLINE) {
        return Err(FormatError::Corrupt {
            reason: "varlen child PayloadRefs cannot use split-inline mode",
        });
    }
    Ok((null_count, inner))
}

#[cfg(feature = "write")]
fn try_encode_payload_refs_subchunked(
    rows: &[PayloadRefRow],
    plain_raw: Vec<u8>,
) -> Result<EncodedPayloadRefs, FormatError> {
    if plain_raw.len() > MAX_BLOCK_RAW_BYTES {
        return Ok(EncodedPayloadRefs::Raw(plain_raw));
    }
    let rows_per_chunk = usize::from(PAYLOAD_REFS_SUBCHUNK_ROWS);
    let chunk_count = rows.len().div_ceil(rows_per_chunk);
    let Ok(chunk_count_u32) = u32::try_from(chunk_count) else {
        return Ok(EncodedPayloadRefs::Raw(plain_raw));
    };

    let ratio_ok = |raw_len: usize, stored_len: usize| -> bool {
        (raw_len as u64)
            <= (stored_len as u64)
                .saturating_mul(MAX_DECOMPRESS_RATIO)
                .saturating_add(MAX_DECOMPRESS_SLACK)
    };
    let plain_lz4_len = {
        let lb = lz4_flex::block::compress(&plain_raw);
        if lb.len().saturating_add(16) < plain_raw.len() && ratio_ok(plain_raw.len(), lb.len()) {
            lb.len()
        } else {
            plain_raw.len()
        }
    };

    let mut meta: Vec<(Codec, u32, u32)> = Vec::with_capacity(chunk_count);
    let mut payloads: Vec<u8> = Vec::with_capacity(plain_lz4_len);
    let mut sub_raw: Vec<u8> = Vec::new();
    let mut total_raw: usize = 0;

    for chunk in rows.chunks(rows_per_chunk) {
        sub_raw.clear();
        encode_payload_refs(chunk, &mut sub_raw)?;
        let raw_len = sub_raw.len();
        total_raw = total_raw
            .checked_add(raw_len)
            .ok_or(FormatError::BoundsExceeded {
                reason: "subchunked payload refs raw size overflow",
            })?;
        if total_raw > MAX_BLOCK_RAW_BYTES {
            return Ok(EncodedPayloadRefs::Raw(plain_raw));
        }
        let Ok(raw_len_u32) = u32::try_from(raw_len) else {
            return Ok(EncodedPayloadRefs::Raw(plain_raw));
        };

        let lz4_buf = lz4_flex::block::compress(&sub_raw);
        let lz4_ok = lz4_buf.len().saturating_add(16) < raw_len && ratio_ok(raw_len, lz4_buf.len());
        let (codec, bytes): (Codec, &[u8]) = if lz4_ok {
            (Codec::Lz4, &lz4_buf)
        } else {
            (Codec::None, &sub_raw)
        };
        let Ok(stored_len_u32) = u32::try_from(bytes.len()) else {
            return Ok(EncodedPayloadRefs::Raw(plain_raw));
        };
        meta.push((codec, raw_len_u32, stored_len_u32));
        payloads.extend_from_slice(bytes);
    }

    let header_len = PAYLOAD_REFS_SUBCHUNK_HEADER_LEN
        .saturating_add(chunk_count.saturating_mul(PAYLOAD_REFS_SUBCHUNK_ENTRY_LEN));
    let sub_total = header_len.saturating_add(payloads.len());
    if sub_total > MAX_BLOCK_RAW_BYTES
        || (sub_total as u64).saturating_mul(100) > (plain_lz4_len as u64).saturating_mul(115)
        || sub_total > plain_lz4_len.saturating_add(PAYLOAD_REFS_SUBCHUNK_MAX_EXTRA_BYTES)
    {
        return Ok(EncodedPayloadRefs::Raw(plain_raw));
    }

    let mut out = Vec::with_capacity(sub_total);
    out.push(PAYLOAD_REFS_MODE_SUBCHUNKED);
    out.extend_from_slice(&chunk_count_u32.to_le_bytes());
    out.extend_from_slice(&PAYLOAD_REFS_SUBCHUNK_ROWS.to_le_bytes());
    for &(codec, raw_len, stored_len) in &meta {
        out.push(codec as u8);
        out.extend_from_slice(&raw_len.to_le_bytes());
        out.extend_from_slice(&stored_len.to_le_bytes());
    }
    out.extend_from_slice(&payloads);
    Ok(EncodedPayloadRefs::Subchunked(out))
}

struct PayloadRefsSubchunkMeta {
    codec: Codec,
    raw_len: usize,
    payload_start: usize,
    payload_end: usize,
}

struct PayloadRefsSubchunkedView<'a> {
    src: &'a [u8],
    rows_per_chunk: usize,
    chunks: Vec<PayloadRefsSubchunkMeta>,
}

impl<'a> PayloadRefsSubchunkedView<'a> {
    fn parse(src: &'a [u8], row_count: usize) -> Result<Self, FormatError> {
        if row_count == 0 {
            return Err(FormatError::Corrupt {
                reason: "subchunked payload refs has zero rows",
            });
        }
        if src.len() < PAYLOAD_REFS_SUBCHUNK_HEADER_LEN || src[0] != PAYLOAD_REFS_MODE_SUBCHUNKED {
            return Err(FormatError::Corrupt {
                reason: "truncated subchunked payload refs header",
            });
        }
        let chunk_count = u32::from_le_bytes([src[1], src[2], src[3], src[4]]) as usize;
        let rows_per_chunk = usize::from(u16::from_le_bytes([src[5], src[6]]));
        if rows_per_chunk == 0 || rows_per_chunk > row_count {
            return Err(FormatError::Corrupt {
                reason: "invalid subchunked payload refs rows_per_chunk",
            });
        }
        let expected_chunks = row_count.div_ceil(rows_per_chunk);
        if chunk_count != expected_chunks {
            return Err(FormatError::Corrupt {
                reason: "subchunked payload refs chunk_count mismatch",
            });
        }
        let table_bytes = chunk_count
            .checked_mul(PAYLOAD_REFS_SUBCHUNK_ENTRY_LEN)
            .ok_or(FormatError::Corrupt {
                reason: "subchunked payload refs table overflow",
            })?;
        let header_end = PAYLOAD_REFS_SUBCHUNK_HEADER_LEN
            .checked_add(table_bytes)
            .ok_or(FormatError::Corrupt {
                reason: "subchunked payload refs header overflow",
            })?;
        if header_end > src.len() {
            return Err(FormatError::Corrupt {
                reason: "truncated subchunked payload refs table",
            });
        }

        let mut chunks = Vec::with_capacity(chunk_count);
        let mut total_raw = 0usize;
        let mut payload_off = header_end;
        let mut pos = PAYLOAD_REFS_SUBCHUNK_HEADER_LEN;
        for _ in 0..chunk_count {
            let codec = Codec::from_u8(src[pos])?;
            let raw_len =
                u32::from_le_bytes([src[pos + 1], src[pos + 2], src[pos + 3], src[pos + 4]])
                    as usize;
            let stored_len =
                u32::from_le_bytes([src[pos + 5], src[pos + 6], src[pos + 7], src[pos + 8]])
                    as usize;
            pos += PAYLOAD_REFS_SUBCHUNK_ENTRY_LEN;

            total_raw = total_raw
                .checked_add(raw_len)
                .ok_or(FormatError::BoundsExceeded {
                    reason: "subchunked payload refs raw_len overflow",
                })?;
            if total_raw > MAX_BLOCK_RAW_BYTES {
                return Err(FormatError::BoundsExceeded {
                    reason: "subchunked payload refs raw_len exceeds MAX_BLOCK_RAW_BYTES",
                });
            }
            check_decompress_bounds(raw_len, stored_len, MAX_BLOCK_RAW_BYTES)?;
            if codec == Codec::None && stored_len != raw_len {
                return Err(FormatError::Corrupt {
                    reason: "uncompressed subchunked payload refs length mismatch",
                });
            }
            let payload_end = payload_off
                .checked_add(stored_len)
                .ok_or(FormatError::Corrupt {
                    reason: "subchunked payload refs stored_len overflow",
                })?;
            if payload_end > src.len() {
                return Err(FormatError::Corrupt {
                    reason: "truncated subchunked payload refs payload",
                });
            }
            chunks.push(PayloadRefsSubchunkMeta {
                codec,
                raw_len,
                payload_start: payload_off,
                payload_end,
            });
            payload_off = payload_end;
        }
        if payload_off != src.len() {
            return Err(FormatError::Corrupt {
                reason: "trailing bytes in subchunked payload refs block",
            });
        }
        Ok(Self {
            src,
            rows_per_chunk,
            chunks,
        })
    }

    fn decompress_chunk_into<'b>(
        &'b self,
        idx: usize,
        scratch: &'b mut Vec<u8>,
    ) -> Result<&'b [u8], FormatError> {
        let meta = &self.chunks[idx];
        let stored = &self.src[meta.payload_start..meta.payload_end];
        let raw = decompress_checked_into(
            stored,
            meta.codec,
            meta.raw_len,
            MAX_BLOCK_RAW_BYTES,
            scratch,
        )?;
        if raw.first() == Some(&PAYLOAD_REFS_MODE_SUBCHUNKED)
            || raw.first() == Some(&PAYLOAD_REFS_MODE_SPLIT_INLINE)
        {
            return Err(FormatError::Corrupt {
                reason: "nested container payload refs not allowed",
            });
        }
        Ok(raw)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SplitInlinePackBound {
    pack_idx: u16,
    max_chunk_id: u32,
    pack_flags: u8,
}

#[inline]
fn validate_split_inline_pack_bound(
    pack_bounds: &[SplitInlinePackBound],
    pack_idx: u16,
    chunk_id: u32,
    is_multi_chunk_row: bool,
) -> Result<(), FormatError> {
    let idx = pack_bounds
        .binary_search_by_key(&pack_idx, |b| b.pack_idx)
        .map_err(|_| FormatError::Corrupt {
            reason: "split-inline row references pack_idx absent from pack_bounds",
        })?;
    let bound = pack_bounds[idx];
    if chunk_id > bound.max_chunk_id {
        return Err(FormatError::Corrupt {
            reason: "split-inline row chunk_id exceeds pack_bounds max_chunk_id",
        });
    }
    if is_multi_chunk_row && (bound.pack_flags & SPLIT_INLINE_PACK_FLAG_MULTI_CHUNK) == 0 {
        return Err(FormatError::Corrupt {
            reason: "split-inline multi-chunk row missing pack_bounds flag",
        });
    }
    Ok(())
}

struct SplitInlinePrefix<'a> {
    inline_codec: Codec,
    refs_codec_raw: u8,
    flags: u16,
    pack_bounds: Vec<SplitInlinePackBound>,
    inline_raw_len: usize,
    inline_stored: &'a [u8],
    after_crc_offset: usize,
}

struct DecodedSplitInline<'a> {
    buf: Cow<'a, [u8]>,
    entries: Vec<(u16, usize, usize)>,
}

impl<'a> DecodedSplitInline<'a> {
    #[inline]
    fn get(&self, global_row: usize) -> Option<&[u8]> {
        let target = u16::try_from(global_row).ok()?;
        let idx = self
            .entries
            .binary_search_by_key(&target, |&(r, _, _)| r)
            .ok()?;
        let (_, s, e) = self.entries[idx];
        Some(&self.buf[s..e])
    }
}

struct LazySplitInline<'a> {
    prefix: SplitInlinePrefix<'a>,
    row_count: usize,
    decoded: Option<DecodedSplitInline<'a>>,
}

impl<'a> LazySplitInline<'a> {
    fn new(prefix: SplitInlinePrefix<'a>, row_count: usize) -> Self {
        Self {
            prefix,
            row_count,
            decoded: None,
        }
    }

    fn decode_all(&mut self) -> Result<&DecodedSplitInline<'a>, FormatError> {
        if self.decoded.is_none() {
            self.decoded = Some(decode_split_inline_entries(&self.prefix, self.row_count)?);
        }
        self.decoded.as_ref().ok_or(FormatError::Corrupt {
            reason: "split-inline entries unavailable",
        })
    }

    fn get_or_decode(&mut self, global_row: usize) -> Result<&[u8], FormatError> {
        self.decode_all()?
            .get(global_row)
            .ok_or(FormatError::Corrupt {
                reason: "missing split-inline entry for TAG_SPLIT_INLINE row",
            })
    }
}

enum SplitInlineResolve<'a, 'b> {
    Eager {
        decoded: &'b DecodedSplitInline<'a>,
        pack_bounds: &'b [SplitInlinePackBound],
        base_row: usize,
        flags: u16,
    },
    Lazy {
        lazy: &'b mut LazySplitInline<'a>,
        base_row: usize,
        flags: u16,
    },
}

impl<'a, 'b> SplitInlineResolve<'a, 'b> {
    fn flags(&self) -> u16 {
        match self {
            Self::Eager { flags, .. } | Self::Lazy { flags, .. } => *flags,
        }
    }

    fn base_row(&self) -> usize {
        match self {
            Self::Eager { base_row, .. } | Self::Lazy { base_row, .. } => *base_row,
        }
    }

    fn pack_bounds(&self) -> &[SplitInlinePackBound] {
        match self {
            Self::Eager { pack_bounds, .. } => pack_bounds,
            Self::Lazy { lazy, .. } => &lazy.prefix.pack_bounds,
        }
    }

    fn resolve_row(&mut self, local_row: usize) -> Result<&[u8], FormatError> {
        let global_row = self.base_row().saturating_add(local_row);
        match self {
            Self::Eager { decoded, .. } => decoded.get(global_row).ok_or(FormatError::Corrupt {
                reason: "missing split-inline entry for TAG_SPLIT_INLINE row",
            }),
            Self::Lazy { lazy, .. } => lazy.get_or_decode(global_row),
        }
    }
}

enum SplitInlineRefs<'a> {
    Monolithic(Cow<'a, [u8]>),
    Subchunked(PayloadRefsSubchunkedView<'a>),
}

fn parse_split_inline_prefix(body: &[u8]) -> Result<SplitInlinePrefix<'_>, FormatError> {
    if body.len() < SPLIT_INLINE_HEADER_LEN + SPLIT_INLINE_PACK_BOUND_LEN + SPLIT_INLINE_CRC_LEN {
        return Err(FormatError::Corrupt {
            reason: "truncated split-inline payload refs header",
        });
    }
    if body[0] != PAYLOAD_REFS_MODE_SPLIT_INLINE {
        return Err(FormatError::Corrupt {
            reason: "invalid split-inline mode byte",
        });
    }
    let inline_codec = Codec::from_u8(body[1])?;
    if !matches!(inline_codec, Codec::None | Codec::Lz4) {
        return Err(FormatError::Corrupt {
            reason: "unsupported split-inline inline codec",
        });
    }
    let refs_codec_raw = body[2];
    if refs_codec_raw != Codec::None as u8
        && refs_codec_raw != Codec::Lz4 as u8
        && refs_codec_raw != SPLIT_INLINE_REFS_CODEC_SUBCHUNKED
    {
        return Err(FormatError::Corrupt {
            reason: "unsupported split-inline refs codec",
        });
    }
    let pack_bound_count = usize::from(body[3]);
    if pack_bound_count == 0 {
        return Err(FormatError::Corrupt {
            reason: "split-inline pack_bound_count must be >= 1",
        });
    }
    let flags = u16::from_le_bytes([body[4], body[5]]);
    if (flags & !SPLIT_INLINE_FLAG_HAS_MULTI_CHUNK) != 0 {
        return Err(FormatError::Corrupt {
            reason: "unknown split-inline flags",
        });
    }
    let inline_raw_len = u32::from_le_bytes([body[6], body[7], body[8], body[9]]) as usize;
    if inline_raw_len > MAX_BLOCK_RAW_BYTES {
        return Err(FormatError::BoundsExceeded {
            reason: "split-inline inline_raw_len exceeds MAX_BLOCK_RAW_BYTES",
        });
    }
    let inline_stored_len = u32::from_le_bytes([body[10], body[11], body[12], body[13]]) as usize;
    let bounds_bytes = pack_bound_count
        .checked_mul(SPLIT_INLINE_PACK_BOUND_LEN)
        .ok_or(FormatError::BoundsExceeded {
            reason: "split-inline pack_bounds byte length overflow",
        })?;
    let bounds_end =
        SPLIT_INLINE_HEADER_LEN
            .checked_add(bounds_bytes)
            .ok_or(FormatError::BoundsExceeded {
                reason: "split-inline pack_bounds offset overflow",
            })?;
    let inline_end =
        bounds_end
            .checked_add(inline_stored_len)
            .ok_or(FormatError::BoundsExceeded {
                reason: "split-inline inline_stored_len overflow",
            })?;
    let after_crc_offset =
        inline_end
            .checked_add(SPLIT_INLINE_CRC_LEN)
            .ok_or(FormatError::BoundsExceeded {
                reason: "split-inline crc end offset overflow",
            })?;
    if after_crc_offset > body.len() {
        return Err(FormatError::Corrupt {
            reason: "truncated split-inline inline stream",
        });
    }
    let mut pack_bounds = Vec::with_capacity(pack_bound_count);
    let mut prev_pack: Option<u16> = None;
    for i in 0..pack_bound_count {
        let off = SPLIT_INLINE_HEADER_LEN + i * SPLIT_INLINE_PACK_BOUND_LEN;
        let pack_idx = u16::from_le_bytes([body[off], body[off + 1]]);
        let max_chunk_id =
            u32::from_le_bytes([body[off + 2], body[off + 3], body[off + 4], body[off + 5]]);
        let pack_flags = body[off + 6];
        if (pack_flags & !SPLIT_INLINE_PACK_FLAG_MULTI_CHUNK) != 0 {
            return Err(FormatError::Corrupt {
                reason: "unknown split-inline pack_flags",
            });
        }
        if (pack_flags & SPLIT_INLINE_PACK_FLAG_MULTI_CHUNK) != 0
            && (flags & SPLIT_INLINE_FLAG_HAS_MULTI_CHUNK) == 0
        {
            return Err(FormatError::Corrupt {
                reason: "split-inline pack multi-chunk flag set without block flag",
            });
        }
        if prev_pack.is_some_and(|prev| pack_idx <= prev) {
            return Err(FormatError::Corrupt {
                reason: "split-inline pack_bounds not strictly ascending",
            });
        }
        prev_pack = Some(pack_idx);
        pack_bounds.push(SplitInlinePackBound {
            pack_idx,
            max_chunk_id,
            pack_flags,
        });
    }
    let expected_crc = u32::from_le_bytes([
        body[inline_end],
        body[inline_end + 1],
        body[inline_end + 2],
        body[inline_end + 3],
    ]);
    if crc32c::crc32c(&body[..inline_end]) != expected_crc {
        return Err(FormatError::ChecksumMismatch {
            context: "split-inline inline stream",
        });
    }
    check_decompress_bounds(inline_raw_len, inline_stored_len, MAX_BLOCK_RAW_BYTES)?;
    if inline_codec == Codec::None && inline_stored_len != inline_raw_len {
        return Err(FormatError::Corrupt {
            reason: "uncompressed split-inline length mismatch",
        });
    }
    Ok(SplitInlinePrefix {
        inline_codec,
        refs_codec_raw,
        flags,
        pack_bounds,
        inline_raw_len,
        inline_stored: &body[bounds_end..inline_end],
        after_crc_offset,
    })
}

fn decode_split_inline_entries<'a>(
    prefix: &SplitInlinePrefix<'a>,
    row_count: usize,
) -> Result<DecodedSplitInline<'a>, FormatError> {
    let buf: Cow<'a, [u8]> = match prefix.inline_codec {
        Codec::None => Cow::Borrowed(prefix.inline_stored),
        Codec::Lz4 => Cow::Owned(decompress_checked(
            prefix.inline_stored,
            Codec::Lz4,
            prefix.inline_raw_len,
            MAX_BLOCK_RAW_BYTES,
        )?),
        Codec::Zstd => {
            return Err(FormatError::Corrupt {
                reason: "unsupported split-inline inline codec",
            });
        }
    };
    if buf.len() < 4 {
        return Err(FormatError::Corrupt {
            reason: "truncated split-inline inline entry count",
        });
    }
    let inline_count = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
    if inline_count == 0 {
        return Err(FormatError::Corrupt {
            reason: "split-inline stream has zero inline entries",
        });
    }
    if inline_count > row_count
        || inline_count
            .checked_mul(4)
            .is_none_or(|min_b| min_b > buf.len() - 4)
    {
        return Err(FormatError::Corrupt {
            reason: "invalid split-inline inline_count",
        });
    }
    let mut entries = Vec::with_capacity(inline_count);
    let mut pos = 4usize;
    let mut prev_row: Option<u16> = None;
    for _ in 0..inline_count {
        if pos + 4 > buf.len() {
            return Err(FormatError::Corrupt {
                reason: "truncated split-inline entry header",
            });
        }
        let row_idx = u16::from_le_bytes([buf[pos], buf[pos + 1]]);
        let len = u16::from_le_bytes([buf[pos + 2], buf[pos + 3]]) as usize;
        pos += 4;
        if usize::from(row_idx) >= row_count {
            return Err(FormatError::Corrupt {
                reason: "split-inline row_idx out of bounds",
            });
        }
        if let Some(prev) = prev_row
            && row_idx <= prev
        {
            return Err(FormatError::Corrupt {
                reason: "split-inline row_idx not strictly ascending",
            });
        }
        prev_row = Some(row_idx);
        let end = pos.checked_add(len).ok_or(FormatError::Corrupt {
            reason: "split-inline entry length overflow",
        })?;
        if end > buf.len() {
            return Err(FormatError::Corrupt {
                reason: "truncated split-inline entry payload",
            });
        }
        entries.push((row_idx, pos, end));
        pos = end;
    }
    if pos != buf.len() {
        return Err(FormatError::Corrupt {
            reason: "trailing bytes in split-inline inline stream",
        });
    }
    Ok(DecodedSplitInline { buf, entries })
}

fn parse_split_inline_refs<'a>(
    body: &'a [u8],
    prefix: &SplitInlinePrefix<'a>,
    row_count: usize,
) -> Result<SplitInlineRefs<'a>, FormatError> {
    let refs_raw_len_end = prefix
        .after_crc_offset
        .checked_add(SPLIT_INLINE_REFS_RAW_LEN_BYTES)
        .ok_or(FormatError::BoundsExceeded {
            reason: "split-inline refs_raw_len end overflow",
        })?;
    if refs_raw_len_end > body.len() {
        return Err(FormatError::Corrupt {
            reason: "truncated split-inline refs_raw_len",
        });
    }
    let refs_raw_len = u32::from_le_bytes([
        body[prefix.after_crc_offset],
        body[prefix.after_crc_offset + 1],
        body[prefix.after_crc_offset + 2],
        body[prefix.after_crc_offset + 3],
    ]) as usize;
    let refs_stored = &body[refs_raw_len_end..];
    if prefix.refs_codec_raw == SPLIT_INLINE_REFS_CODEC_SUBCHUNKED {
        if refs_raw_len != 0 {
            return Err(FormatError::Corrupt {
                reason: "non-zero refs_raw_len for subchunked split-inline",
            });
        }
        if refs_stored.first() != Some(&PAYLOAD_REFS_MODE_SUBCHUNKED) {
            return Err(FormatError::Corrupt {
                reason: "split-inline subchunked refs missing MODE_SUBCHUNKED",
            });
        }
        let view = PayloadRefsSubchunkedView::parse(refs_stored, row_count)?;
        return Ok(SplitInlineRefs::Subchunked(view));
    }
    let refs_codec = Codec::from_u8(prefix.refs_codec_raw)?;
    if refs_raw_len > MAX_BLOCK_RAW_BYTES {
        return Err(FormatError::BoundsExceeded {
            reason: "split-inline refs_raw_len exceeds MAX_BLOCK_RAW_BYTES",
        });
    }
    check_decompress_bounds(refs_raw_len, refs_stored.len(), MAX_BLOCK_RAW_BYTES)?;
    match refs_codec {
        Codec::None => {
            if refs_stored.len() != refs_raw_len {
                return Err(FormatError::Corrupt {
                    reason: "uncompressed split-inline refs length mismatch",
                });
            }
            Ok(SplitInlineRefs::Monolithic(Cow::Borrowed(refs_stored)))
        }
        Codec::Lz4 => Ok(SplitInlineRefs::Monolithic(Cow::Owned(decompress_checked(
            refs_stored,
            Codec::Lz4,
            refs_raw_len,
            MAX_BLOCK_RAW_BYTES,
        )?))),
        Codec::Zstd => Err(FormatError::Corrupt {
            reason: "unsupported split-inline refs codec",
        }),
    }
}

/// Decodes `row_count` [`PayloadRefRow`] entries from `src`, enforcing chain-depth,
/// per-row chunk count, and `max_batch_bytes` bounds BEFORE allocating.
pub fn decode_payload_refs(
    src: &[u8],
    row_count: usize,
    max_batch_bytes: usize,
) -> Result<Vec<PayloadRefRow>, FormatError> {
    if row_count as u64 > MAX_ROWS_PER_FILE || row_count > MAX_BLOCK_RAW_BYTES / 32 {
        return Err(FormatError::BoundsExceeded {
            reason: "payload refs row_count exceeds safe block limit",
        });
    }
    let effective_max = max_batch_bytes.min(MAX_BATCH_DECODED_BYTES);
    let row_vec_bytes =
        row_count
            .checked_mul(size_of::<PayloadRefRow>())
            .ok_or(FormatError::BoundsExceeded {
                reason: "payload refs row vector size overflow",
            })?;
    if row_vec_bytes > effective_max {
        return Err(FormatError::BoundsExceeded {
            reason: "payload refs row vector exceeds max_batch_bytes",
        });
    }

    if src.first() == Some(&PAYLOAD_REFS_MODE_SPLIT_INLINE) {
        let prefix = parse_split_inline_prefix(src)?;
        let flags = prefix.flags;
        let refs = parse_split_inline_refs(src, &prefix, row_count)?;
        let decoded = decode_split_inline_entries(&prefix, row_count)?;
        let mut total_consumed = 0usize;
        let out = match refs {
            SplitInlineRefs::Subchunked(view) => {
                let mut out = Vec::with_capacity(row_count);
                let mut used_bytes = row_vec_bytes;
                let mut scratch = Vec::new();
                for ci in 0..view.chunks.len() {
                    let start = ci * view.rows_per_chunk;
                    let c_rows = view.rows_per_chunk.min(row_count - start);
                    let sub_raw = view.decompress_chunk_into(ci, &mut scratch)?;
                    let sub_budget = effective_max
                        .saturating_sub(used_bytes)
                        .saturating_add(c_rows.saturating_mul(size_of::<PayloadRefRow>()));
                    let mut ctx = SplitInlineResolve::Eager {
                        decoded: &decoded,
                        pack_bounds: &prefix.pack_bounds,
                        base_row: start,
                        flags,
                    };
                    let sub_rows = decode_payload_refs_monolithic(
                        sub_raw,
                        c_rows,
                        sub_budget,
                        Some(&mut ctx),
                        &mut total_consumed,
                    )?;
                    for r in &sub_rows {
                        let extra = match r {
                            PayloadRefRow::Null => 0,
                            PayloadRefRow::Inline(b) => b.len(),
                            PayloadRefRow::Chunks(c) => {
                                c.len().saturating_mul(size_of::<(u16, u32)>())
                            }
                        };
                        used_bytes = used_bytes.saturating_add(extra);
                        if used_bytes > effective_max {
                            return Err(FormatError::BoundsExceeded {
                                reason: "split-inline subchunked payload refs decoded bytes exceed max_batch_bytes",
                            });
                        }
                    }
                    out.extend(sub_rows);
                }
                out
            }
            SplitInlineRefs::Monolithic(refs_raw) => {
                let mut ctx = SplitInlineResolve::Eager {
                    decoded: &decoded,
                    pack_bounds: &prefix.pack_bounds,
                    base_row: 0,
                    flags,
                };
                decode_payload_refs_monolithic(
                    &refs_raw,
                    row_count,
                    effective_max,
                    Some(&mut ctx),
                    &mut total_consumed,
                )?
            }
        };
        if total_consumed != decoded.entries.len() {
            return Err(FormatError::Corrupt {
                reason: "split-inline unreferenced inline entries",
            });
        }
        return Ok(out);
    }

    if src.first() == Some(&PAYLOAD_REFS_MODE_SUBCHUNKED) {
        let view = PayloadRefsSubchunkedView::parse(src, row_count)?;
        let mut out = Vec::with_capacity(row_count);
        let mut used_bytes = row_vec_bytes;
        let mut scratch = Vec::new();
        for ci in 0..view.chunks.len() {
            let start = ci * view.rows_per_chunk;
            let c_rows = view.rows_per_chunk.min(row_count - start);
            let sub_raw = view.decompress_chunk_into(ci, &mut scratch)?;
            let sub_budget = effective_max
                .saturating_sub(used_bytes)
                .saturating_add(c_rows.saturating_mul(size_of::<PayloadRefRow>()));
            let sub_rows = decode_payload_refs(sub_raw, c_rows, sub_budget)?;
            for r in &sub_rows {
                let extra = match r {
                    PayloadRefRow::Null => 0,
                    PayloadRefRow::Inline(b) => b.len(),
                    PayloadRefRow::Chunks(c) => c.len().saturating_mul(size_of::<(u16, u32)>()),
                };
                used_bytes = used_bytes.saturating_add(extra);
                if used_bytes > effective_max {
                    return Err(FormatError::BoundsExceeded {
                        reason: "subchunked payload refs decoded bytes exceed max_batch_bytes",
                    });
                }
            }
            out.extend(sub_rows);
        }
        return Ok(out);
    }

    let mut total_consumed = 0usize;
    decode_payload_refs_monolithic(src, row_count, effective_max, None, &mut total_consumed)
}

fn decode_payload_refs_monolithic(
    src: &[u8],
    row_count: usize,
    effective_max: usize,
    mut inline_ctx: Option<&mut SplitInlineResolve<'_, '_>>,
    total_consumed: &mut usize,
) -> Result<Vec<PayloadRefRow>, FormatError> {
    if src.first() == Some(&PAYLOAD_REFS_MODE_SPLIT_INLINE)
        || src.first() == Some(&PAYLOAD_REFS_MODE_SUBCHUNKED)
    {
        return Err(FormatError::Corrupt {
            reason: "nested container payload refs not allowed",
        });
    }
    let mut cur = RefCursor::new(src);
    let has_nulls = cur.read_u8()?;
    let validity = match has_nulls {
        0 => None,
        1 => {
            let bm_bytes = row_count.div_ceil(8);
            if bm_bytes > cur.remaining() {
                return Err(FormatError::Corrupt {
                    reason: "truncated payload refs null bitmap",
                });
            }
            let bm_slice = cur.read_exact(bm_bytes)?;
            Some(Bitmap::from_bytes(bm_slice, row_count)?)
        }
        _ => {
            return Err(FormatError::Corrupt {
                reason: "invalid payload refs has_nulls flag",
            });
        }
    };

    let non_null_count = match &validity {
        Some(bm) => bm.count_ones(),
        None => row_count,
    };
    if non_null_count > cur.remaining() {
        return Err(FormatError::Corrupt {
            reason: "truncated payload refs row stream",
        });
    }

    let mut out = Vec::with_capacity(row_count);
    let mut history: RefHistory = VecDeque::with_capacity(MAX_TAIL_SHARE_BACK);
    let mut total_decoded_bytes: usize = 0;

    for row_idx in 0..row_count {
        if validity.as_ref().is_some_and(|bm| !bm.get(row_idx)) {
            out.push(PayloadRefRow::Null);
            continue;
        }

        let tag = cur.read_u8()?;
        match tag {
            TAG_INLINE => {
                if inline_ctx.is_some() {
                    return Err(FormatError::Corrupt {
                        reason: "TAG_INLINE not allowed inside split-inline payload refs",
                    });
                }
                let len = cur.read_u16()? as usize;
                if len > cur.remaining() {
                    return Err(FormatError::Corrupt {
                        reason: "truncated inline payload bytes",
                    });
                }
                total_decoded_bytes = add_budget(total_decoded_bytes, len, effective_max)?;
                let bytes = cur.read_exact(len)?.to_vec();
                push_history(&mut history, None);
                out.push(PayloadRefRow::Inline(bytes));
            }
            TAG_SPLIT_INLINE => {
                let Some(ctx) = inline_ctx.as_deref_mut() else {
                    return Err(FormatError::Corrupt {
                        reason: "TAG_SPLIT_INLINE not allowed outside split-inline payload refs",
                    });
                };
                let bytes = ctx.resolve_row(row_idx)?;
                total_decoded_bytes = add_budget(total_decoded_bytes, bytes.len(), effective_max)?;
                push_history(&mut history, None);
                out.push(PayloadRefRow::Inline(bytes.to_vec()));
                *total_consumed += 1;
            }
            TAG_KEYFRAME => {
                let n_chunks = cur.read_u16()? as usize;
                if n_chunks > MAX_CHUNKS_PER_ROW {
                    return Err(FormatError::BoundsExceeded {
                        reason: "keyframe chunk count exceeds MAX_CHUNKS_PER_ROW",
                    });
                }
                if n_chunks >= 2
                    && inline_ctx
                        .as_deref()
                        .is_some_and(|c| (c.flags() & SPLIT_INLINE_FLAG_HAS_MULTI_CHUNK) == 0)
                {
                    return Err(FormatError::Corrupt {
                        reason: "split-inline multi-chunk row missing flag",
                    });
                }
                let wire_bytes = n_chunks.checked_mul(6).ok_or(FormatError::BoundsExceeded {
                    reason: "keyframe wire byte size overflow",
                })?;
                if wire_bytes > cur.remaining() {
                    return Err(FormatError::Corrupt {
                        reason: "truncated keyframe chunk refs",
                    });
                }
                let mem_bytes = n_chunks.checked_mul(size_of::<(u16, u32)>()).ok_or(
                    FormatError::BoundsExceeded {
                        reason: "keyframe memory size overflow",
                    },
                )?;
                total_decoded_bytes = add_budget(total_decoded_bytes, mem_bytes, effective_max)?;

                let mut refs = Vec::with_capacity(n_chunks);
                let mut first_pack: Option<u16> = None;
                for _ in 0..n_chunks {
                    let pack_idx = cur.read_u16()?;
                    let chunk_id = cur.read_u32()?;
                    if let Some(fp) = first_pack {
                        if pack_idx != fp {
                            return Err(FormatError::Corrupt {
                                reason: "mixed pack indices within a single payload row",
                            });
                        }
                    } else {
                        first_pack = Some(pack_idx);
                    }
                    if let Some(ctx) = inline_ctx.as_deref() {
                        validate_split_inline_pack_bound(
                            ctx.pack_bounds(),
                            pack_idx,
                            chunk_id,
                            n_chunks >= 2,
                        )?;
                    }
                    refs.push((pack_idx, chunk_id));
                }
                push_history(&mut history, Some((refs.clone(), 0)));
                out.push(PayloadRefRow::Chunks(refs));
            }
            TAG_DELTA => {
                let back = cur.read_u8()? as usize;
                if back == 0 || back > MAX_TAIL_SHARE_BACK {
                    return Err(FormatError::Corrupt {
                        reason: "payload ref delta back offset outside 1..=32",
                    });
                }
                if back > history.len() {
                    return Err(FormatError::Corrupt {
                        reason: "payload ref delta back offset precedes block start",
                    });
                }
                let (parent_chunks, parent_depth) = match &history[history.len() - back] {
                    Some(pair) => pair,
                    None => {
                        return Err(FormatError::Corrupt {
                            reason: "payload ref delta references inline row",
                        });
                    }
                };
                if (*parent_depth as usize) >= MAX_REF_CHAIN_DEPTH {
                    return Err(FormatError::BoundsExceeded {
                        reason: "payload ref chain depth exceeds MAX_REF_CHAIN_DEPTH",
                    });
                }

                let keep_prefix = cur.read_u16()? as usize;
                if keep_prefix > parent_chunks.len() {
                    return Err(FormatError::Corrupt {
                        reason: "payload ref keep_prefix exceeds parent chunk count",
                    });
                }
                let n_new = cur.read_u16()? as usize;
                let total_chunks =
                    keep_prefix
                        .checked_add(n_new)
                        .ok_or(FormatError::BoundsExceeded {
                            reason: "payload ref total chunk count overflow",
                        })?;
                if total_chunks > MAX_CHUNKS_PER_ROW {
                    return Err(FormatError::BoundsExceeded {
                        reason: "row chunks exceed MAX_CHUNKS_PER_ROW",
                    });
                }
                if total_chunks >= 2
                    && inline_ctx
                        .as_deref()
                        .is_some_and(|c| (c.flags() & SPLIT_INLINE_FLAG_HAS_MULTI_CHUNK) == 0)
                {
                    return Err(FormatError::Corrupt {
                        reason: "split-inline multi-chunk row missing flag",
                    });
                }
                let min_wire = n_new.checked_mul(2).ok_or(FormatError::BoundsExceeded {
                    reason: "payload ref delta wire size overflow",
                })?;
                if min_wire > cur.remaining() {
                    return Err(FormatError::Corrupt {
                        reason: "truncated payload ref delta entries",
                    });
                }
                let mem_bytes = total_chunks.checked_mul(size_of::<(u16, u32)>()).ok_or(
                    FormatError::BoundsExceeded {
                        reason: "payload ref delta memory size overflow",
                    },
                )?;
                total_decoded_bytes = add_budget(total_decoded_bytes, mem_bytes, effective_max)?;

                let mut refs = Vec::with_capacity(total_chunks);
                refs.extend_from_slice(&parent_chunks[..keep_prefix]);

                let mut prev = if keep_prefix > 0 {
                    parent_chunks[keep_prefix - 1]
                } else {
                    (0u16, 0u32)
                };
                let mut row_pack = (keep_prefix > 0).then_some(prev.0);
                for _ in 0..n_new {
                    let p_delta = zigzag_decode_i64(cur.read_varint_u64()?);
                    let c_delta = zigzag_decode_i64(cur.read_varint_u64()?);
                    let next_pack = i64::from(prev.0)
                        .checked_add(p_delta)
                        .and_then(|v| u16::try_from(v).ok())
                        .ok_or(FormatError::Corrupt {
                            reason: "payload ref pack_idx delta out of u16 range",
                        })?;
                    if let Some(rp) = row_pack {
                        if next_pack != rp {
                            return Err(FormatError::Corrupt {
                                reason: "mixed pack indices within a single payload row",
                            });
                        }
                    } else {
                        row_pack = Some(next_pack);
                    }
                    let next_chunk = i64::from(prev.1)
                        .checked_add(c_delta)
                        .and_then(|v| u32::try_from(v).ok())
                        .ok_or(FormatError::Corrupt {
                            reason: "payload ref chunk_id delta out of u32 range",
                        })?;
                    prev = (next_pack, next_chunk);
                    refs.push(prev);
                }

                if let Some(ctx) = inline_ctx.as_deref() {
                    let is_multi = refs.len() >= 2;
                    let bounds = ctx.pack_bounds();
                    for &(p, c) in &refs {
                        validate_split_inline_pack_bound(bounds, p, c, is_multi)?;
                    }
                }

                let new_depth = *parent_depth + 1;
                push_history(&mut history, Some((refs.clone(), new_depth)));
                out.push(PayloadRefRow::Chunks(refs));
            }
            _ => {
                return Err(FormatError::Corrupt {
                    reason: "unknown payload ref row tag",
                });
            }
        }
    }

    if !cur.is_eof() {
        return Err(FormatError::Corrupt {
            reason: "trailing bytes after payload refs block",
        });
    }

    Ok(out)
}

/// Row kind tag in [`FlatPayloadRefs`] representing SQL NULL.
pub const FLAT_REF_NULL: u8 = 0;
/// Row kind tag in [`FlatPayloadRefs`] representing an inline payload slice.
pub const FLAT_REF_INLINE: u8 = 1;
/// Row kind tag in [`FlatPayloadRefs`] representing `.ctpk`/L0 chunk references.
pub const FLAT_REF_CHUNKS: u8 = 2;

/// Zero-per-row-allocation CSR representation of a decoded `PayloadRefs` mini-block.
#[derive(Clone, PartialEq, Eq)]
pub struct FlatPayloadRefs {
    row_kinds: Vec<u8>,
    chunk_offsets: Vec<u32>,
    inline_offsets: Vec<u32>,
    row_pack_idxs: Vec<u16>,
    chunk_ids: Vec<u32>,
    inline_data: Vec<u8>,
}

impl fmt::Debug for FlatPayloadRefs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FlatPayloadRefs")
            .field("row_count", &self.row_kinds.len())
            .field("total_chunks", &self.chunk_ids.len())
            .field("inline_bytes", &self.inline_data.len())
            .finish()
    }
}

impl FlatPayloadRefs {
    /// Constructs an all-NULL `FlatPayloadRefs` of `row_count` rows.
    pub fn all_null(row_count: usize) -> Self {
        Self {
            row_kinds: vec![FLAT_REF_NULL; row_count],
            chunk_offsets: vec![0u32; row_count + 1],
            inline_offsets: vec![0u32; row_count + 1],
            row_pack_idxs: Vec::new(),
            chunk_ids: Vec::new(),
            inline_data: Vec::new(),
        }
    }

    /// Number of logical rows.
    #[inline]
    pub fn len(&self) -> usize {
        self.row_kinds.len()
    }

    /// True when `len() == 0`.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.row_kinds.is_empty()
    }

    /// Row kind tag (`FLAT_REF_NULL`, `FLAT_REF_INLINE`, or `FLAT_REF_CHUNKS`).
    #[inline]
    pub fn row_kind(&self, row: usize) -> u8 {
        self.row_kinds[row]
    }

    /// Inline payload slice for `row` (empty if `row` is Null or Chunks).
    #[inline]
    pub fn inline_bytes(&self, row: usize) -> &[u8] {
        let start = self.inline_offsets[row] as usize;
        let end = self.inline_offsets[row + 1] as usize;
        &self.inline_data[start..end]
    }

    /// `(pack_idxs, chunk_ids)` slices for `row` (empty slices if `row` is Null or Inline).
    #[inline]
    pub fn chunk_refs(&self, row: usize) -> (&[u16], &[u32]) {
        let start = self.chunk_offsets[row] as usize;
        let end = self.chunk_offsets[row + 1] as usize;
        (&self.row_pack_idxs[start..end], &self.chunk_ids[start..end])
    }

    /// Converts to `Vec<PayloadRefRow>` (for test parity verification).
    pub fn to_rows(&self) -> Vec<PayloadRefRow> {
        let mut out = Vec::with_capacity(self.row_kinds.len());
        for r in 0..self.row_kinds.len() {
            match self.row_kinds[r] {
                FLAT_REF_NULL => out.push(PayloadRefRow::Null),
                FLAT_REF_INLINE => out.push(PayloadRefRow::Inline(self.inline_bytes(r).to_vec())),
                FLAT_REF_CHUNKS => {
                    let (ps, cs) = self.chunk_refs(r);
                    let refs = ps.iter().copied().zip(cs.iter().copied()).collect();
                    out.push(PayloadRefRow::Chunks(refs));
                }
                _ => out.push(PayloadRefRow::Null),
            }
        }
        out
    }
}

struct FlatRefHistory {
    entries: [Option<(u32, u32, u8)>; MAX_TAIL_SHARE_BACK],
    len: usize,
    write_idx: usize,
}

impl FlatRefHistory {
    fn new() -> Self {
        Self {
            entries: [None; MAX_TAIL_SHARE_BACK],
            len: 0,
            write_idx: 0,
        }
    }

    #[inline]
    fn push(&mut self, entry: Option<(u32, u32, u8)>) {
        self.entries[self.write_idx] = entry;
        self.write_idx = (self.write_idx + 1) % MAX_TAIL_SHARE_BACK;
        if self.len < MAX_TAIL_SHARE_BACK {
            self.len += 1;
        }
    }

    #[inline]
    fn get_back(&self, back: usize) -> Option<(u32, u32, u8)> {
        let idx = (self.write_idx + MAX_TAIL_SHARE_BACK - back) % MAX_TAIL_SHARE_BACK;
        self.entries[idx]
    }
}

/// Decodes `row_count` payload reference entries from `raw` into flat CSR arrays with
/// **zero per-row heap allocations**, enforcing the exact same bounds and delta-chain
/// invariants as [`decode_payload_refs`].
pub fn decode_payload_refs_flat(
    raw: &[u8],
    row_count: usize,
    max_decoded_bytes: usize,
) -> Result<FlatPayloadRefs, FormatError> {
    if row_count as u64 > MAX_ROWS_PER_FILE || row_count > MAX_BLOCK_RAW_BYTES / 32 {
        return Err(FormatError::BoundsExceeded {
            reason: "payload refs row_count exceeds safe block limit",
        });
    }
    let effective_max = max_decoded_bytes.min(MAX_BATCH_DECODED_BYTES);
    let row_vec_bytes =
        row_count
            .checked_mul(size_of::<PayloadRefRow>())
            .ok_or(FormatError::BoundsExceeded {
                reason: "payload refs row vector size overflow",
            })?;
    if row_vec_bytes > effective_max {
        return Err(FormatError::BoundsExceeded {
            reason: "payload refs row vector exceeds max_batch_bytes",
        });
    }

    if raw.first() == Some(&PAYLOAD_REFS_MODE_SPLIT_INLINE) {
        let prefix = parse_split_inline_prefix(raw)?;
        let flags = prefix.flags;
        let refs = parse_split_inline_refs(raw, &prefix, row_count)?;
        let decoded = decode_split_inline_entries(&prefix, row_count)?;
        let mut total_consumed = 0usize;
        let flat = match refs {
            SplitInlineRefs::Subchunked(view) => decode_payload_refs_flat_subchunked(
                &view,
                row_count,
                effective_max,
                row_vec_bytes,
                Some((&decoded, &prefix.pack_bounds, flags)),
                &mut total_consumed,
            )?,
            SplitInlineRefs::Monolithic(refs_raw) => {
                let mut ctx = SplitInlineResolve::Eager {
                    decoded: &decoded,
                    pack_bounds: &prefix.pack_bounds,
                    base_row: 0,
                    flags,
                };
                decode_payload_refs_flat_monolithic(
                    &refs_raw,
                    row_count,
                    effective_max,
                    Some(&mut ctx),
                    &mut total_consumed,
                )?
            }
        };
        if total_consumed != decoded.entries.len() {
            return Err(FormatError::Corrupt {
                reason: "split-inline unreferenced inline entries",
            });
        }
        return Ok(flat);
    }

    if raw.first() == Some(&PAYLOAD_REFS_MODE_SUBCHUNKED) {
        let view = PayloadRefsSubchunkedView::parse(raw, row_count)?;
        let mut total_consumed = 0usize;
        return decode_payload_refs_flat_subchunked(
            &view,
            row_count,
            effective_max,
            row_vec_bytes,
            None,
            &mut total_consumed,
        );
    }

    let mut total_consumed = 0usize;
    decode_payload_refs_flat_monolithic(raw, row_count, effective_max, None, &mut total_consumed)
}

fn decode_payload_refs_flat_subchunked(
    view: &PayloadRefsSubchunkedView<'_>,
    row_count: usize,
    effective_max: usize,
    row_vec_bytes: usize,
    inline_ctx: Option<(&DecodedSplitInline<'_>, &[SplitInlinePackBound], u16)>,
    total_consumed: &mut usize,
) -> Result<FlatPayloadRefs, FormatError> {
    let mut row_kinds = Vec::with_capacity(row_count);
    let mut chunk_offsets = Vec::with_capacity(row_count + 1);
    chunk_offsets.push(0u32);
    let mut inline_offsets = Vec::with_capacity(row_count + 1);
    inline_offsets.push(0u32);
    let mut row_pack_idxs: Vec<u16> = Vec::new();
    let mut chunk_ids: Vec<u32> = Vec::new();
    let mut inline_data: Vec<u8> = Vec::new();
    let mut used_bytes = row_vec_bytes;
    let mut scratch = Vec::new();

    for ci in 0..view.chunks.len() {
        let start = ci * view.rows_per_chunk;
        let c_rows = view.rows_per_chunk.min(row_count - start);
        let sub_raw = view.decompress_chunk_into(ci, &mut scratch)?;
        let sub_budget = effective_max
            .saturating_sub(used_bytes)
            .saturating_add(c_rows.saturating_mul(size_of::<PayloadRefRow>()));
        let sub_flat = if let Some((decoded, pack_bounds, flags)) = inline_ctx {
            let mut ctx = SplitInlineResolve::Eager {
                decoded,
                pack_bounds,
                base_row: start,
                flags,
            };
            decode_payload_refs_flat_monolithic(
                sub_raw,
                c_rows,
                sub_budget,
                Some(&mut ctx),
                total_consumed,
            )?
        } else {
            decode_payload_refs_flat_monolithic(sub_raw, c_rows, sub_budget, None, total_consumed)?
        };

        let extra = sub_flat.inline_data.len().saturating_add(
            sub_flat
                .chunk_ids
                .len()
                .saturating_mul(size_of::<(u16, u32)>()),
        );
        used_bytes = used_bytes.saturating_add(extra);
        if used_bytes > effective_max {
            return Err(FormatError::BoundsExceeded {
                reason: "subchunked payload refs flat bytes exceed max_batch_bytes",
            });
        }

        let base_chunk_off =
            u32::try_from(chunk_ids.len()).map_err(|_| FormatError::BoundsExceeded {
                reason: "subchunked payload refs chunk count overflows u32",
            })?;
        let base_inline_off =
            u32::try_from(inline_data.len()).map_err(|_| FormatError::BoundsExceeded {
                reason: "subchunked payload refs inline bytes overflow u32",
            })?;
        row_kinds.extend_from_slice(&sub_flat.row_kinds);
        for &off in &sub_flat.chunk_offsets[1..] {
            let adj = base_chunk_off
                .checked_add(off)
                .ok_or(FormatError::BoundsExceeded {
                    reason: "subchunked payload refs chunk offset overflows u32",
                })?;
            chunk_offsets.push(adj);
        }
        for &off in &sub_flat.inline_offsets[1..] {
            let adj = base_inline_off
                .checked_add(off)
                .ok_or(FormatError::BoundsExceeded {
                    reason: "subchunked payload refs inline offset overflows u32",
                })?;
            inline_offsets.push(adj);
        }
        row_pack_idxs.extend_from_slice(&sub_flat.row_pack_idxs);
        chunk_ids.extend_from_slice(&sub_flat.chunk_ids);
        inline_data.extend_from_slice(&sub_flat.inline_data);
    }

    Ok(FlatPayloadRefs {
        row_kinds,
        chunk_offsets,
        inline_offsets,
        row_pack_idxs,
        chunk_ids,
        inline_data,
    })
}

fn decode_payload_refs_flat_monolithic(
    raw: &[u8],
    row_count: usize,
    effective_max: usize,
    mut inline_ctx: Option<&mut SplitInlineResolve<'_, '_>>,
    total_consumed: &mut usize,
) -> Result<FlatPayloadRefs, FormatError> {
    if raw.first() == Some(&PAYLOAD_REFS_MODE_SPLIT_INLINE)
        || raw.first() == Some(&PAYLOAD_REFS_MODE_SUBCHUNKED)
    {
        return Err(FormatError::Corrupt {
            reason: "nested container payload refs not allowed",
        });
    }
    let mut cur = RefCursor::new(raw);
    let has_nulls = cur.read_u8()?;
    let validity = match has_nulls {
        0 => None,
        1 => {
            let bm_bytes = row_count.div_ceil(8);
            if bm_bytes > cur.remaining() {
                return Err(FormatError::Corrupt {
                    reason: "truncated payload refs null bitmap",
                });
            }
            let bm_slice = cur.read_exact(bm_bytes)?;
            Some(Bitmap::from_bytes(bm_slice, row_count)?)
        }
        _ => {
            return Err(FormatError::Corrupt {
                reason: "invalid payload refs has_nulls flag",
            });
        }
    };

    let non_null_count = match &validity {
        Some(bm) => bm.count_ones(),
        None => row_count,
    };
    if non_null_count > cur.remaining() {
        return Err(FormatError::Corrupt {
            reason: "truncated payload refs row stream",
        });
    }

    let mut row_kinds = Vec::with_capacity(row_count);
    let mut chunk_offsets = Vec::with_capacity(row_count + 1);
    chunk_offsets.push(0u32);
    let mut inline_offsets = Vec::with_capacity(row_count + 1);
    inline_offsets.push(0u32);
    let mut row_pack_idxs: Vec<u16> = Vec::new();
    let mut chunk_ids: Vec<u32> = Vec::new();
    let mut inline_data: Vec<u8> = Vec::new();

    let mut history = FlatRefHistory::new();
    let mut total_decoded_bytes: usize = 0;

    for row_idx in 0..row_count {
        if validity.as_ref().is_some_and(|bm| !bm.get(row_idx)) {
            row_kinds.push(FLAT_REF_NULL);
            chunk_offsets.push(chunk_ids.len() as u32);
            inline_offsets.push(inline_data.len() as u32);
            continue;
        }

        let tag = cur.read_u8()?;
        match tag {
            TAG_INLINE => {
                if inline_ctx.is_some() {
                    return Err(FormatError::Corrupt {
                        reason: "TAG_INLINE not allowed inside split-inline payload refs",
                    });
                }
                let len = cur.read_u16()? as usize;
                if len > cur.remaining() {
                    return Err(FormatError::Corrupt {
                        reason: "truncated inline payload bytes",
                    });
                }
                total_decoded_bytes = add_budget(total_decoded_bytes, len, effective_max)?;
                let bytes = cur.read_exact(len)?;
                inline_data.extend_from_slice(bytes);
                let inline_end =
                    u32::try_from(inline_data.len()).map_err(|_| FormatError::BoundsExceeded {
                        reason: "flat inline_data exceeds u32::MAX",
                    })?;
                history.push(None);
                row_kinds.push(FLAT_REF_INLINE);
                chunk_offsets.push(chunk_ids.len() as u32);
                inline_offsets.push(inline_end);
            }
            TAG_SPLIT_INLINE => {
                let Some(ctx) = inline_ctx.as_deref_mut() else {
                    return Err(FormatError::Corrupt {
                        reason: "TAG_SPLIT_INLINE not allowed outside split-inline payload refs",
                    });
                };
                let bytes = ctx.resolve_row(row_idx)?;
                total_decoded_bytes = add_budget(total_decoded_bytes, bytes.len(), effective_max)?;
                inline_data.extend_from_slice(bytes);
                let inline_end =
                    u32::try_from(inline_data.len()).map_err(|_| FormatError::BoundsExceeded {
                        reason: "flat inline_data exceeds u32::MAX",
                    })?;
                history.push(None);
                row_kinds.push(FLAT_REF_INLINE);
                chunk_offsets.push(chunk_ids.len() as u32);
                inline_offsets.push(inline_end);
                *total_consumed += 1;
            }
            TAG_KEYFRAME => {
                let n_chunks = cur.read_u16()? as usize;
                if n_chunks > MAX_CHUNKS_PER_ROW {
                    return Err(FormatError::BoundsExceeded {
                        reason: "keyframe chunk count exceeds MAX_CHUNKS_PER_ROW",
                    });
                }
                if n_chunks >= 2
                    && inline_ctx
                        .as_deref()
                        .is_some_and(|c| (c.flags() & SPLIT_INLINE_FLAG_HAS_MULTI_CHUNK) == 0)
                {
                    return Err(FormatError::Corrupt {
                        reason: "split-inline multi-chunk row missing flag",
                    });
                }
                let wire_bytes = n_chunks.checked_mul(6).ok_or(FormatError::BoundsExceeded {
                    reason: "keyframe wire byte size overflow",
                })?;
                if wire_bytes > cur.remaining() {
                    return Err(FormatError::Corrupt {
                        reason: "truncated keyframe chunk refs",
                    });
                }
                let mem_bytes = n_chunks.checked_mul(size_of::<(u16, u32)>()).ok_or(
                    FormatError::BoundsExceeded {
                        reason: "keyframe memory size overflow",
                    },
                )?;
                total_decoded_bytes = add_budget(total_decoded_bytes, mem_bytes, effective_max)?;

                let start_idx =
                    u32::try_from(chunk_ids.len()).map_err(|_| FormatError::BoundsExceeded {
                        reason: "flat chunk_ids exceeds u32::MAX",
                    })?;
                row_pack_idxs.reserve(n_chunks);
                chunk_ids.reserve(n_chunks);
                let mut first_pack: Option<u16> = None;
                for _ in 0..n_chunks {
                    let pack_idx = cur.read_u16()?;
                    let chunk_id = cur.read_u32()?;
                    if let Some(fp) = first_pack {
                        if pack_idx != fp {
                            return Err(FormatError::Corrupt {
                                reason: "mixed pack indices within a single payload row",
                            });
                        }
                    } else {
                        first_pack = Some(pack_idx);
                    }
                    if let Some(ctx) = inline_ctx.as_deref() {
                        validate_split_inline_pack_bound(
                            ctx.pack_bounds(),
                            pack_idx,
                            chunk_id,
                            n_chunks >= 2,
                        )?;
                    }
                    row_pack_idxs.push(pack_idx);
                    chunk_ids.push(chunk_id);
                }
                let end_idx =
                    u32::try_from(chunk_ids.len()).map_err(|_| FormatError::BoundsExceeded {
                        reason: "flat chunk_ids exceeds u32::MAX",
                    })?;
                history.push(Some((start_idx, n_chunks as u32, 0)));
                row_kinds.push(FLAT_REF_CHUNKS);
                chunk_offsets.push(end_idx);
                inline_offsets.push(inline_data.len() as u32);
            }
            TAG_DELTA => {
                let back = cur.read_u8()? as usize;
                if back == 0 || back > MAX_TAIL_SHARE_BACK {
                    return Err(FormatError::Corrupt {
                        reason: "payload ref delta back offset outside 1..=32",
                    });
                }
                if back > history.len {
                    return Err(FormatError::Corrupt {
                        reason: "payload ref delta back offset precedes block start",
                    });
                }
                let Some((parent_start, parent_len, parent_depth)) = history.get_back(back) else {
                    return Err(FormatError::Corrupt {
                        reason: "payload ref delta references inline row",
                    });
                };
                if (parent_depth as usize) >= MAX_REF_CHAIN_DEPTH {
                    return Err(FormatError::BoundsExceeded {
                        reason: "payload ref chain depth exceeds MAX_REF_CHAIN_DEPTH",
                    });
                }

                let keep_prefix = cur.read_u16()? as usize;
                if keep_prefix > parent_len as usize {
                    return Err(FormatError::Corrupt {
                        reason: "payload ref keep_prefix exceeds parent chunk count",
                    });
                }
                let n_new = cur.read_u16()? as usize;
                let total_chunks =
                    keep_prefix
                        .checked_add(n_new)
                        .ok_or(FormatError::BoundsExceeded {
                            reason: "payload ref total chunk count overflow",
                        })?;
                if total_chunks > MAX_CHUNKS_PER_ROW {
                    return Err(FormatError::BoundsExceeded {
                        reason: "row chunks exceed MAX_CHUNKS_PER_ROW",
                    });
                }
                if total_chunks >= 2
                    && inline_ctx
                        .as_deref()
                        .is_some_and(|c| (c.flags() & SPLIT_INLINE_FLAG_HAS_MULTI_CHUNK) == 0)
                {
                    return Err(FormatError::Corrupt {
                        reason: "split-inline multi-chunk row missing flag",
                    });
                }
                let min_wire = n_new.checked_mul(2).ok_or(FormatError::BoundsExceeded {
                    reason: "payload ref delta wire size overflow",
                })?;
                if min_wire > cur.remaining() {
                    return Err(FormatError::Corrupt {
                        reason: "truncated payload ref delta entries",
                    });
                }
                let mem_bytes = total_chunks.checked_mul(size_of::<(u16, u32)>()).ok_or(
                    FormatError::BoundsExceeded {
                        reason: "payload ref delta memory size overflow",
                    },
                )?;
                total_decoded_bytes = add_budget(total_decoded_bytes, mem_bytes, effective_max)?;

                let cur_start =
                    u32::try_from(chunk_ids.len()).map_err(|_| FormatError::BoundsExceeded {
                        reason: "flat chunk_ids exceeds u32::MAX",
                    })?;
                row_pack_idxs.reserve(total_chunks);
                chunk_ids.reserve(total_chunks);

                let p_start = parent_start as usize;
                let p_end = p_start + keep_prefix;
                row_pack_idxs.extend_from_within(p_start..p_end);
                chunk_ids.extend_from_within(p_start..p_end);

                let mut prev = if keep_prefix > 0 {
                    (row_pack_idxs[p_end - 1], chunk_ids[p_end - 1])
                } else {
                    (0u16, 0u32)
                };
                let mut row_pack = (keep_prefix > 0).then_some(prev.0);
                for _ in 0..n_new {
                    let p_delta = zigzag_decode_i64(cur.read_varint_u64()?);
                    let c_delta = zigzag_decode_i64(cur.read_varint_u64()?);
                    let next_pack = i64::from(prev.0)
                        .checked_add(p_delta)
                        .and_then(|v| u16::try_from(v).ok())
                        .ok_or(FormatError::Corrupt {
                            reason: "payload ref pack_idx delta out of u16 range",
                        })?;
                    if let Some(rp) = row_pack {
                        if next_pack != rp {
                            return Err(FormatError::Corrupt {
                                reason: "mixed pack indices within a single payload row",
                            });
                        }
                    } else {
                        row_pack = Some(next_pack);
                    }
                    let next_chunk = i64::from(prev.1)
                        .checked_add(c_delta)
                        .and_then(|v| u32::try_from(v).ok())
                        .ok_or(FormatError::Corrupt {
                            reason: "payload ref chunk_id delta out of u32 range",
                        })?;
                    prev = (next_pack, next_chunk);
                    row_pack_idxs.push(prev.0);
                    chunk_ids.push(prev.1);
                }
                if let Some(ctx) = inline_ctx.as_deref() {
                    let is_multi = total_chunks >= 2;
                    let bounds = ctx.pack_bounds();
                    for (&p, &c) in row_pack_idxs[cur_start as usize..]
                        .iter()
                        .zip(&chunk_ids[cur_start as usize..])
                    {
                        validate_split_inline_pack_bound(bounds, p, c, is_multi)?;
                    }
                }

                let end_idx =
                    u32::try_from(chunk_ids.len()).map_err(|_| FormatError::BoundsExceeded {
                        reason: "flat chunk_ids exceeds u32::MAX",
                    })?;
                let new_depth = parent_depth + 1;
                history.push(Some((cur_start, total_chunks as u32, new_depth)));
                row_kinds.push(FLAT_REF_CHUNKS);
                chunk_offsets.push(end_idx);
                inline_offsets.push(inline_data.len() as u32);
            }
            _ => {
                return Err(FormatError::Corrupt {
                    reason: "unknown payload ref row tag",
                });
            }
        }
    }

    if !cur.is_eof() {
        return Err(FormatError::Corrupt {
            reason: "trailing bytes after payload refs block",
        });
    }

    Ok(FlatPayloadRefs {
        row_kinds,
        chunk_offsets,
        inline_offsets,
        row_pack_idxs,
        chunk_ids,
        inline_data,
    })
}

/// Sparsely decodes only `mask`-active `(row_idx, PayloadRefRow)` entries from `src`,
/// skipping inactive rows outside the `MAX_REF_CHAIN_DEPTH * MAX_TAIL_SHARE_BACK` (`480`)
/// non-null transitive history window with zero per-row heap allocation.
pub(crate) fn decode_payload_refs_selected(
    src: &[u8],
    row_count: usize,
    mask: &Bitmap,
    max_batch_bytes: usize,
) -> Result<Vec<(usize, PayloadRefRow)>, FormatError> {
    let mut used_fallback = false;
    decode_payload_refs_selected_inner(src, row_count, mask, max_batch_bytes, &mut used_fallback)
}

#[cfg(test)]
fn decode_payload_refs_selected_with_fallback_flag(
    src: &[u8],
    row_count: usize,
    mask: &Bitmap,
    max_batch_bytes: usize,
) -> Result<(Vec<(usize, PayloadRefRow)>, bool), FormatError> {
    let mut used_fallback = false;
    let out = decode_payload_refs_selected_inner(
        src,
        row_count,
        mask,
        max_batch_bytes,
        &mut used_fallback,
    )?;
    Ok((out, used_fallback))
}

/// Validates and skips `n_new` delta varint pairs for a non-active `TAG_DELTA` row outside the
/// materialized history window (or whose parent is `HistorySlot::Summary`).
///
/// When initial `prev` is known (`keep_prefix == 0` or `parent_chunks_opt.is_some()`), exact
/// cumulative `u16`/`u32` bounds are validated identically to `decode_payload_refs`. When
/// `keep_prefix > 0` and the parent is `Summary`, exact `prev` is not materialized for skipped
/// rows outside `HISTORY_WINDOW`, so unconditional delta bounds (`|p_delta| <= u16::MAX` and
/// `|c_delta| <= u32::MAX`) are validated while active rows validate exact cumulative bounds.
fn skip_payload_delta_entries(
    cur: &mut RefCursor<'_>,
    keep_prefix: usize,
    n_new: usize,
    parent_chunks_opt: Option<&[(u16, u32)]>,
) -> Result<(), FormatError> {
    let exact_prev = if keep_prefix == 0 {
        Some((0u16, 0u32))
    } else {
        parent_chunks_opt.map(|p| p[keep_prefix - 1])
    };
    if let Some(mut prev) = exact_prev {
        let mut row_pack = (keep_prefix > 0).then_some(prev.0);
        for _ in 0..n_new {
            let p_delta = zigzag_decode_i64(cur.read_varint_u64()?);
            let c_delta = zigzag_decode_i64(cur.read_varint_u64()?);
            let next_pack = i64::from(prev.0)
                .checked_add(p_delta)
                .and_then(|v| u16::try_from(v).ok())
                .ok_or(FormatError::Corrupt {
                    reason: "payload ref pack_idx delta out of u16 range",
                })?;
            if let Some(rp) = row_pack {
                if next_pack != rp {
                    return Err(FormatError::Corrupt {
                        reason: "mixed pack indices within a single payload row",
                    });
                }
            } else {
                row_pack = Some(next_pack);
            }
            let next_chunk = i64::from(prev.1)
                .checked_add(c_delta)
                .and_then(|v| u32::try_from(v).ok())
                .ok_or(FormatError::Corrupt {
                    reason: "payload ref chunk_id delta out of u32 range",
                })?;
            prev = (next_pack, next_chunk);
        }
    } else {
        // `keep_prefix > 0` with `HistorySlot::Summary`: every new entry must keep the parent's
        // uniform pack_idx, so `p_delta` must be `0`.
        for _ in 0..n_new {
            let p_delta = zigzag_decode_i64(cur.read_varint_u64()?);
            let c_delta = zigzag_decode_i64(cur.read_varint_u64()?);
            if p_delta != 0 {
                return Err(FormatError::Corrupt {
                    reason: "mixed pack indices within a single payload row",
                });
            }
            if c_delta.unsigned_abs() > u64::from(u32::MAX) {
                return Err(FormatError::Corrupt {
                    reason: "payload ref chunk_id delta out of u32 range",
                });
            }
        }
    }
    Ok(())
}

fn decode_payload_refs_selected_inner(
    src: &[u8],
    row_count: usize,
    mask: &Bitmap,
    max_batch_bytes: usize,
    used_fallback: &mut bool,
) -> Result<Vec<(usize, PayloadRefRow)>, FormatError> {
    if mask.len() != row_count {
        return Err(FormatError::Corrupt {
            reason: "selection mask length mismatch",
        });
    }
    if row_count as u64 > MAX_ROWS_PER_FILE || row_count > MAX_BLOCK_RAW_BYTES / 32 {
        return Err(FormatError::BoundsExceeded {
            reason: "payload refs row_count exceeds safe block limit",
        });
    }

    let selected_count = mask.count_ones();
    let effective_max = max_batch_bytes.min(MAX_BATCH_DECODED_BYTES);
    let selected_vec_bytes = selected_count
        .checked_mul(size_of::<(usize, PayloadRefRow)>())
        .ok_or(FormatError::BoundsExceeded {
            reason: "payload refs selected vector size overflow",
        })?;
    if selected_vec_bytes > effective_max {
        return Err(FormatError::BoundsExceeded {
            reason: "payload refs selected vector exceeds max_batch_bytes",
        });
    }

    if src.first() == Some(&PAYLOAD_REFS_MODE_SPLIT_INLINE) {
        let prefix = parse_split_inline_prefix(src)?;
        let flags = prefix.flags;
        let refs = parse_split_inline_refs(src, &prefix, row_count)?;
        let mut lazy_inline = LazySplitInline::new(prefix, row_count);
        let mut total_consumed = 0usize;
        let out = match refs {
            SplitInlineRefs::Subchunked(view) => {
                if selected_count == 0 && !mask.all_ones() {
                    return Ok(Vec::new());
                }
                decode_payload_refs_selected_subchunked(
                    &view,
                    row_count,
                    mask,
                    selected_count,
                    effective_max,
                    selected_vec_bytes,
                    used_fallback,
                    Some((&mut lazy_inline, flags)),
                    &mut total_consumed,
                )?
            }
            SplitInlineRefs::Monolithic(refs_raw) => decode_payload_refs_selected_monolithic(
                &refs_raw,
                row_count,
                mask,
                selected_count,
                effective_max,
                used_fallback,
                Some((&mut lazy_inline, 0, flags)),
                &mut total_consumed,
            )?,
        };
        if mask.all_ones() {
            let decoded = lazy_inline.decode_all()?;
            if total_consumed != decoded.entries.len() {
                return Err(FormatError::Corrupt {
                    reason: "split-inline unreferenced inline entries",
                });
            }
        }
        return Ok(out);
    }

    if src.first() == Some(&PAYLOAD_REFS_MODE_SUBCHUNKED) {
        let view = PayloadRefsSubchunkedView::parse(src, row_count)?;
        if selected_count == 0 {
            return Ok(Vec::new());
        }
        let mut total_consumed = 0usize;
        return decode_payload_refs_selected_subchunked(
            &view,
            row_count,
            mask,
            selected_count,
            effective_max,
            selected_vec_bytes,
            used_fallback,
            None,
            &mut total_consumed,
        );
    }

    let mut total_consumed = 0usize;
    decode_payload_refs_selected_monolithic(
        src,
        row_count,
        mask,
        selected_count,
        effective_max,
        used_fallback,
        None,
        &mut total_consumed,
    )
}

#[allow(clippy::too_many_arguments)]
fn decode_payload_refs_selected_subchunked(
    view: &PayloadRefsSubchunkedView<'_>,
    row_count: usize,
    mask: &Bitmap,
    selected_count: usize,
    effective_max: usize,
    selected_vec_bytes: usize,
    used_fallback: &mut bool,
    mut lazy_ctx: Option<(&mut LazySplitInline<'_>, u16)>,
    total_consumed: &mut usize,
) -> Result<Vec<(usize, PayloadRefRow)>, FormatError> {
    let mut out = Vec::with_capacity(selected_count);
    let mut used_bytes = selected_vec_bytes;
    let mut scratch = Vec::new();
    let mut iter = mask.iter_ones().peekable();
    for ci in 0..view.chunks.len() {
        let start = ci * view.rows_per_chunk;
        let end = (start + view.rows_per_chunk).min(row_count);
        while iter.peek().is_some_and(|&r| r < start) {
            iter.next();
        }
        if iter.peek().is_none_or(|&r| r >= end) {
            continue;
        }
        let c_rows = end - start;
        let mut sub_mask = Bitmap::new_zeroed(c_rows);
        let mut sub_sel_count = 0usize;
        while let Some(&r) = iter.peek() {
            if r >= end {
                break;
            }
            iter.next();
            let _ = sub_mask.set(r - start, true);
            sub_sel_count += 1;
        }
        let sub_raw = view.decompress_chunk_into(ci, &mut scratch)?;
        let sub_budget = effective_max
            .saturating_sub(used_bytes)
            .saturating_add(sub_sel_count.saturating_mul(size_of::<(usize, PayloadRefRow)>()));
        let sub_selected = if let Some((lazy, flags)) = lazy_ctx.as_mut() {
            decode_payload_refs_selected_monolithic(
                sub_raw,
                c_rows,
                &sub_mask,
                sub_sel_count,
                sub_budget.min(effective_max),
                used_fallback,
                Some((*lazy, start, *flags)),
                total_consumed,
            )?
        } else {
            decode_payload_refs_selected_monolithic(
                sub_raw,
                c_rows,
                &sub_mask,
                sub_sel_count,
                sub_budget.min(effective_max),
                used_fallback,
                None,
                total_consumed,
            )?
        };
        for (local_r, row) in sub_selected {
            let extra = match &row {
                PayloadRefRow::Null => 0,
                PayloadRefRow::Inline(b) => b.len(),
                PayloadRefRow::Chunks(c) => c.len().saturating_mul(size_of::<(u16, u32)>()),
            };
            used_bytes = used_bytes.saturating_add(extra);
            if used_bytes > effective_max {
                return Err(FormatError::BoundsExceeded {
                    reason: "subchunked selected payload refs exceed max_batch_bytes",
                });
            }
            out.push((start + local_r, row));
        }
    }
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn decode_payload_refs_selected_monolithic(
    src: &[u8],
    row_count: usize,
    mask: &Bitmap,
    selected_count: usize,
    effective_max: usize,
    used_fallback: &mut bool,
    mut inline_ctx: Option<(&mut LazySplitInline<'_>, usize, u16)>,
    total_consumed: &mut usize,
) -> Result<Vec<(usize, PayloadRefRow)>, FormatError> {
    if src.first() == Some(&PAYLOAD_REFS_MODE_SPLIT_INLINE)
        || src.first() == Some(&PAYLOAD_REFS_MODE_SUBCHUNKED)
    {
        return Err(FormatError::Corrupt {
            reason: "nested container payload refs not allowed",
        });
    }
    if selected_count > 0
        && (mask.all_ones()
            || (inline_ctx.is_none() && selected_count.saturating_mul(8) >= row_count))
        && row_count
            .checked_mul(size_of::<PayloadRefRow>())
            .is_some_and(|b| b <= effective_max)
    {
        let mut sub_consumed = 0usize;
        let full = if let Some((lazy, base_row, flags)) = inline_ctx.as_mut() {
            let mut resolve = SplitInlineResolve::Lazy {
                lazy,
                base_row: *base_row,
                flags: *flags,
            };
            decode_payload_refs_monolithic(
                src,
                row_count,
                effective_max,
                Some(&mut resolve),
                &mut sub_consumed,
            )?
        } else {
            decode_payload_refs_monolithic(src, row_count, effective_max, None, &mut sub_consumed)?
        };
        *total_consumed += sub_consumed;
        return Ok(full
            .into_iter()
            .enumerate()
            .filter(|(r, _)| mask.get(*r))
            .collect());
    }

    let mut cur = RefCursor::new(src);
    let has_nulls = cur.read_u8()?;
    let validity = match has_nulls {
        0 => None,
        1 => {
            let bm_bytes = row_count.div_ceil(8);
            if bm_bytes > cur.remaining() {
                return Err(FormatError::Corrupt {
                    reason: "truncated payload refs null bitmap",
                });
            }
            let bm_slice = cur.read_exact(bm_bytes)?;
            Some(Bitmap::from_bytes(bm_slice, row_count)?)
        }
        _ => {
            return Err(FormatError::Corrupt {
                reason: "invalid payload refs has_nulls flag",
            });
        }
    };

    let non_null_count = match &validity {
        Some(bm) => bm.count_ones(),
        None => row_count,
    };
    if non_null_count > cur.remaining() {
        return Err(FormatError::Corrupt {
            reason: "truncated payload refs row stream",
        });
    }

    enum HistorySlot {
        Inline,
        Summary { len: usize, depth: u8 },
        Full { chunks: Vec<(u16, u32)>, depth: u8 },
    }

    const HISTORY_WINDOW: usize = MAX_REF_CHAIN_DEPTH * MAX_TAIL_SHARE_BACK;

    let active_rows: Vec<usize> = if selected_count == 0 {
        Vec::new()
    } else {
        let mut rows = Vec::with_capacity(selected_count);
        rows.extend(mask.iter_ones());
        rows
    };

    // Map active non-null rows to their 0-based non-null ordinals (`nn_idx`) in O(row_count / 64).
    let active_nn: Vec<usize> = match &validity {
        None => active_rows.clone(),
        Some(bm) => {
            let words = bm.words();
            let mut nn_list = Vec::with_capacity(active_rows.len());
            let mut cur_word_idx = 0usize;
            let mut prefix_nn = 0usize;
            for &r in &active_rows {
                let w_idx = r / 64;
                while cur_word_idx < w_idx {
                    prefix_nn += words[cur_word_idx].count_ones() as usize;
                    cur_word_idx += 1;
                }
                let bit = r % 64;
                let word = words[w_idx];
                if ((word >> bit) & 1) != 0 {
                    let low_mask = (1u64 << bit) - 1;
                    let nn = prefix_nn + (word & low_mask).count_ones() as usize;
                    nn_list.push(nn);
                }
            }
            nn_list
        }
    };

    let mut next_active_idx = 0usize;
    let mut next_active_nn = 0usize;
    let mut nn_idx = 0usize;

    let mut out = Vec::with_capacity(active_rows.len());
    let mut history: VecDeque<HistorySlot> = VecDeque::with_capacity(MAX_TAIL_SHARE_BACK);
    let mut total_decoded_bytes: usize = 0;
    let mut local_consumed: usize = 0;

    let push_slot = |history: &mut VecDeque<HistorySlot>, slot: HistorySlot| {
        if history.len() == MAX_TAIL_SHARE_BACK {
            history.pop_front();
        }
        history.push_back(slot);
    };

    for row_idx in 0..row_count {
        let is_active = if active_rows.get(next_active_idx).copied() == Some(row_idx) {
            next_active_idx += 1;
            true
        } else {
            false
        };
        if validity.as_ref().is_some_and(|bm| !bm.get(row_idx)) {
            if is_active {
                out.push((row_idx, PayloadRefRow::Null));
            }
            continue;
        }

        if is_active && active_nn.get(next_active_nn).copied() == Some(nn_idx) {
            next_active_nn += 1;
        }
        let need_full = active_nn
            .get(next_active_nn)
            .is_some_and(|&a_nn| a_nn <= nn_idx.saturating_add(HISTORY_WINDOW));

        let tag = cur.read_u8()?;
        match tag {
            TAG_INLINE => {
                if inline_ctx.is_some() {
                    return Err(FormatError::Corrupt {
                        reason: "TAG_INLINE not allowed inside split-inline payload refs",
                    });
                }
                let len = cur.read_u16()? as usize;
                if len > cur.remaining() {
                    return Err(FormatError::Corrupt {
                        reason: "truncated inline payload bytes",
                    });
                }
                let bytes = cur.read_exact(len)?;
                if is_active {
                    total_decoded_bytes = add_budget(total_decoded_bytes, len, effective_max)?;
                    out.push((row_idx, PayloadRefRow::Inline(bytes.to_vec())));
                }
                push_slot(&mut history, HistorySlot::Inline);
            }
            TAG_SPLIT_INLINE => {
                let Some((lazy, base_row, _)) = inline_ctx.as_mut() else {
                    return Err(FormatError::Corrupt {
                        reason: "TAG_SPLIT_INLINE not allowed outside split-inline payload refs",
                    });
                };
                if is_active {
                    let bytes = lazy.get_or_decode(base_row.saturating_add(row_idx))?;
                    total_decoded_bytes =
                        add_budget(total_decoded_bytes, bytes.len(), effective_max)?;
                    out.push((row_idx, PayloadRefRow::Inline(bytes.to_vec())));
                    local_consumed += 1;
                }
                push_slot(&mut history, HistorySlot::Inline);
            }
            TAG_KEYFRAME => {
                let n_chunks = cur.read_u16()? as usize;
                if n_chunks > MAX_CHUNKS_PER_ROW {
                    return Err(FormatError::BoundsExceeded {
                        reason: "keyframe chunk count exceeds MAX_CHUNKS_PER_ROW",
                    });
                }
                if n_chunks >= 2
                    && inline_ctx.as_ref().is_some_and(|(_, _, flags)| {
                        (flags & SPLIT_INLINE_FLAG_HAS_MULTI_CHUNK) == 0
                    })
                {
                    return Err(FormatError::Corrupt {
                        reason: "split-inline multi-chunk row missing flag",
                    });
                }
                let wire_bytes = n_chunks.checked_mul(6).ok_or(FormatError::BoundsExceeded {
                    reason: "keyframe wire byte size overflow",
                })?;
                if wire_bytes > cur.remaining() {
                    return Err(FormatError::Corrupt {
                        reason: "truncated keyframe chunk refs",
                    });
                }
                if !is_active && !need_full {
                    let raw_pairs = cur.read_exact(wire_bytes)?;
                    if n_chunks > 1 {
                        let first_pack = u16::from_le_bytes([raw_pairs[0], raw_pairs[1]]);
                        for pair in raw_pairs.as_chunks::<6>().0.iter().skip(1) {
                            let pack_idx = u16::from_le_bytes([pair[0], pair[1]]);
                            if pack_idx != first_pack {
                                return Err(FormatError::Corrupt {
                                    reason: "mixed pack indices within a single payload row",
                                });
                            }
                        }
                    }
                    push_slot(
                        &mut history,
                        HistorySlot::Summary {
                            len: n_chunks,
                            depth: 0,
                        },
                    );
                } else {
                    let mem_bytes = n_chunks.checked_mul(size_of::<(u16, u32)>()).ok_or(
                        FormatError::BoundsExceeded {
                            reason: "keyframe memory size overflow",
                        },
                    )?;
                    total_decoded_bytes =
                        add_budget(total_decoded_bytes, mem_bytes, effective_max)?;
                    let mut refs = Vec::with_capacity(n_chunks);
                    let mut first_pack: Option<u16> = None;
                    for _ in 0..n_chunks {
                        let pack_idx = cur.read_u16()?;
                        let chunk_id = cur.read_u32()?;
                        if let Some(fp) = first_pack {
                            if pack_idx != fp {
                                return Err(FormatError::Corrupt {
                                    reason: "mixed pack indices within a single payload row",
                                });
                            }
                        } else {
                            first_pack = Some(pack_idx);
                        }
                        if let Some((lazy, _, _)) = inline_ctx.as_ref() {
                            validate_split_inline_pack_bound(
                                &lazy.prefix.pack_bounds,
                                pack_idx,
                                chunk_id,
                                n_chunks >= 2,
                            )?;
                        }
                        refs.push((pack_idx, chunk_id));
                    }
                    if is_active && need_full {
                        out.push((row_idx, PayloadRefRow::Chunks(refs.clone())));
                        push_slot(
                            &mut history,
                            HistorySlot::Full {
                                chunks: refs,
                                depth: 0,
                            },
                        );
                    } else if is_active {
                        out.push((row_idx, PayloadRefRow::Chunks(refs)));
                        push_slot(
                            &mut history,
                            HistorySlot::Summary {
                                len: n_chunks,
                                depth: 0,
                            },
                        );
                    } else {
                        push_slot(
                            &mut history,
                            HistorySlot::Full {
                                chunks: refs,
                                depth: 0,
                            },
                        );
                    }
                }
            }
            TAG_DELTA => {
                let back = cur.read_u8()? as usize;
                if back == 0 || back > MAX_TAIL_SHARE_BACK {
                    return Err(FormatError::Corrupt {
                        reason: "payload ref delta back offset outside 1..=32",
                    });
                }
                if back > history.len() {
                    return Err(FormatError::Corrupt {
                        reason: "payload ref delta back offset precedes block start",
                    });
                }
                let (parent_len, parent_depth, parent_chunks_opt) =
                    match &history[history.len() - back] {
                        HistorySlot::Inline => {
                            return Err(FormatError::Corrupt {
                                reason: "payload ref delta references inline row",
                            });
                        }
                        HistorySlot::Summary { len, depth } => (*len, *depth, None),
                        HistorySlot::Full { chunks, depth } => {
                            (chunks.len(), *depth, Some(chunks.as_slice()))
                        }
                    };
                if (parent_depth as usize) >= MAX_REF_CHAIN_DEPTH {
                    return Err(FormatError::BoundsExceeded {
                        reason: "payload ref chain depth exceeds MAX_REF_CHAIN_DEPTH",
                    });
                }

                let keep_prefix = cur.read_u16()? as usize;
                if keep_prefix > parent_len {
                    return Err(FormatError::Corrupt {
                        reason: "payload ref keep_prefix exceeds parent chunk count",
                    });
                }
                let n_new = cur.read_u16()? as usize;
                let total_chunks =
                    keep_prefix
                        .checked_add(n_new)
                        .ok_or(FormatError::BoundsExceeded {
                            reason: "payload ref total chunk count overflow",
                        })?;
                if total_chunks > MAX_CHUNKS_PER_ROW {
                    return Err(FormatError::BoundsExceeded {
                        reason: "row chunks exceed MAX_CHUNKS_PER_ROW",
                    });
                }
                if total_chunks >= 2
                    && inline_ctx.as_ref().is_some_and(|(_, _, flags)| {
                        (flags & SPLIT_INLINE_FLAG_HAS_MULTI_CHUNK) == 0
                    })
                {
                    return Err(FormatError::Corrupt {
                        reason: "split-inline multi-chunk row missing flag",
                    });
                }
                let min_wire = n_new.checked_mul(2).ok_or(FormatError::BoundsExceeded {
                    reason: "payload ref delta wire size overflow",
                })?;
                if min_wire > cur.remaining() {
                    return Err(FormatError::Corrupt {
                        reason: "truncated payload ref delta entries",
                    });
                }

                let new_depth = parent_depth + 1;
                if !is_active && (!need_full || parent_chunks_opt.is_none()) {
                    skip_payload_delta_entries(&mut cur, keep_prefix, n_new, parent_chunks_opt)?;
                    push_slot(
                        &mut history,
                        HistorySlot::Summary {
                            len: total_chunks,
                            depth: new_depth,
                        },
                    );
                } else {
                    let Some(parent_chunks) = parent_chunks_opt else {
                        *used_fallback = true;
                        let mut fallback_consumed = 0usize;
                        let full = if let Some((lazy, base_row, flags)) = inline_ctx.as_mut() {
                            let mut resolve = SplitInlineResolve::Lazy {
                                lazy,
                                base_row: *base_row,
                                flags: *flags,
                            };
                            decode_payload_refs_monolithic(
                                src,
                                row_count,
                                effective_max,
                                Some(&mut resolve),
                                &mut fallback_consumed,
                            )?
                        } else {
                            decode_payload_refs_monolithic(
                                src,
                                row_count,
                                effective_max,
                                None,
                                &mut fallback_consumed,
                            )?
                        };
                        *total_consumed += fallback_consumed;
                        return Ok(full
                            .into_iter()
                            .enumerate()
                            .filter(|(r, _)| mask.get(*r))
                            .collect());
                    };
                    let mem_bytes = total_chunks.checked_mul(size_of::<(u16, u32)>()).ok_or(
                        FormatError::BoundsExceeded {
                            reason: "payload ref delta memory size overflow",
                        },
                    )?;
                    total_decoded_bytes =
                        add_budget(total_decoded_bytes, mem_bytes, effective_max)?;

                    let mut refs = Vec::with_capacity(total_chunks);
                    refs.extend_from_slice(&parent_chunks[..keep_prefix]);

                    let mut prev = if keep_prefix > 0 {
                        parent_chunks[keep_prefix - 1]
                    } else {
                        (0u16, 0u32)
                    };
                    let mut row_pack = (keep_prefix > 0).then_some(prev.0);
                    for _ in 0..n_new {
                        let p_delta = zigzag_decode_i64(cur.read_varint_u64()?);
                        let c_delta = zigzag_decode_i64(cur.read_varint_u64()?);
                        let next_pack = i64::from(prev.0)
                            .checked_add(p_delta)
                            .and_then(|v| u16::try_from(v).ok())
                            .ok_or(FormatError::Corrupt {
                                reason: "payload ref pack_idx delta out of u16 range",
                            })?;
                        if let Some(rp) = row_pack {
                            if next_pack != rp {
                                return Err(FormatError::Corrupt {
                                    reason: "mixed pack indices within a single payload row",
                                });
                            }
                        } else {
                            row_pack = Some(next_pack);
                        }
                        let next_chunk = i64::from(prev.1)
                            .checked_add(c_delta)
                            .and_then(|v| u32::try_from(v).ok())
                            .ok_or(FormatError::Corrupt {
                                reason: "payload ref chunk_id delta out of u32 range",
                            })?;
                        prev = (next_pack, next_chunk);
                        refs.push(prev);
                    }
                    if let Some((lazy, _, _)) = inline_ctx.as_ref() {
                        let is_multi = refs.len() >= 2;
                        for &(p, c) in &refs {
                            validate_split_inline_pack_bound(
                                &lazy.prefix.pack_bounds,
                                p,
                                c,
                                is_multi,
                            )?;
                        }
                    }

                    if is_active && need_full {
                        out.push((row_idx, PayloadRefRow::Chunks(refs.clone())));
                        push_slot(
                            &mut history,
                            HistorySlot::Full {
                                chunks: refs,
                                depth: new_depth,
                            },
                        );
                    } else if is_active {
                        out.push((row_idx, PayloadRefRow::Chunks(refs)));
                        push_slot(
                            &mut history,
                            HistorySlot::Summary {
                                len: total_chunks,
                                depth: new_depth,
                            },
                        );
                    } else {
                        push_slot(
                            &mut history,
                            HistorySlot::Full {
                                chunks: refs,
                                depth: new_depth,
                            },
                        );
                    }
                }
            }
            _ => {
                return Err(FormatError::Corrupt {
                    reason: "unknown payload ref row tag",
                });
            }
        }
        nn_idx += 1;
    }

    if !cur.is_eof() {
        return Err(FormatError::Corrupt {
            reason: "trailing bytes after payload refs block",
        });
    }

    *total_consumed += local_consumed;
    Ok(out)
}

enum ScanHistoryEntry<'a> {
    Inline,
    Keyframe {
        raw_pairs: &'a [u8],
        n_chunks: usize,
    },
    Delta {
        chunks: Vec<(u16, u32)>,
        depth: u8,
    },
    DeltaAtMaxDepth,
}

#[inline]
fn validate_pack_chunk(
    pack_idx: u16,
    chunk_id: u32,
    pack_chunk_counts: &[usize],
) -> Result<(), FormatError> {
    let max_chunks =
        pack_chunk_counts
            .get(pack_idx as usize)
            .copied()
            .ok_or(FormatError::Corrupt {
                reason: "payload ref pack_idx out of bounds",
            })?;
    if (chunk_id as usize) >= max_chunks {
        return Err(FormatError::Corrupt {
            reason: "payload ref chunk_id out of pack bounds",
        });
    }
    Ok(())
}

#[inline]
fn record_pack_ref_in_row(
    pack_idx: u16,
    pack_has_edges: &[bool],
    pack_counts: &mut [u32],
    touched_packs: &mut Vec<u16>,
) -> Result<(), FormatError> {
    let pidx = pack_idx as usize;
    if !pack_has_edges[pidx] {
        if pack_counts[pidx] == 0 {
            touched_packs.push(pack_idx);
        }
        pack_counts[pidx] += 1;
        if pack_counts[pidx] > 1 {
            return Err(FormatError::Corrupt {
                reason: "multi-chunk row references pack without edge table",
            });
        }
    }
    Ok(())
}

#[inline]
fn push_scan_history<'a>(
    history: &mut VecDeque<ScanHistoryEntry<'a>>,
    entry: ScanHistoryEntry<'a>,
    recycle_vecs: &mut Vec<Vec<(u16, u32)>>,
) {
    if history.len() == MAX_TAIL_SHARE_BACK
        && let Some(ScanHistoryEntry::Delta { mut chunks, .. }) = history.pop_front()
    {
        chunks.clear();
        recycle_vecs.push(chunks);
    }
    history.push_back(entry);
}

#[inline]
fn read_raw_pair(raw_pairs: &[u8], idx: usize) -> (u16, u32) {
    let off = idx * 6;
    let p = u16::from_le_bytes([raw_pairs[off], raw_pairs[off + 1]]);
    let c = u32::from_le_bytes([
        raw_pairs[off + 2],
        raw_pairs[off + 3],
        raw_pairs[off + 4],
        raw_pairs[off + 5],
    ]);
    (p, c)
}

/// Scans an unframed `PAYLOAD_REFS_MODE_SPLIT_INLINE` body (or prefix `[0..inline_prefix_len]`)
/// directly on its inline stream while validating per-pack chunk bounds and edge-table flags.
pub(crate) fn scan_split_inline_body_substring(
    body: &[u8],
    row_count: usize,
    active_mask: &Bitmap,
    pack_chunk_counts: &[usize],
    pack_has_edges: &[bool],
    expected_body_prefix_len: Option<usize>,
    mut match_inline: impl FnMut(&[u8]) -> bool,
) -> Result<Bitmap, FormatError> {
    if active_mask.len() != row_count {
        return Err(FormatError::Corrupt {
            reason: "active mask length mismatch in payload refs scan",
        });
    }
    if pack_has_edges.len() != pack_chunk_counts.len() {
        return Err(FormatError::Corrupt {
            reason: "pack metadata length mismatch in payload refs scan",
        });
    }
    if row_count as u64 > MAX_ROWS_PER_FILE || row_count > MAX_BLOCK_RAW_BYTES / 32 {
        return Err(FormatError::BoundsExceeded {
            reason: "payload refs row_count exceeds safe block limit",
        });
    }
    let prefix = parse_split_inline_prefix(body)?;
    if let Some(expected) = expected_body_prefix_len
        && prefix.after_crc_offset != expected
    {
        return Err(FormatError::Corrupt {
            reason: "split-inline prefix_len does not match BlockEntry",
        });
    }
    for &bound in &prefix.pack_bounds {
        validate_pack_chunk(bound.pack_idx, bound.max_chunk_id, pack_chunk_counts)?;
        if (bound.pack_flags & SPLIT_INLINE_PACK_FLAG_MULTI_CHUNK) != 0
            && !pack_has_edges[bound.pack_idx as usize]
        {
            return Err(FormatError::Corrupt {
                reason: "multi-chunk row references pack without edge table",
            });
        }
    }
    let decoded = decode_split_inline_entries(&prefix, row_count)?;
    let mut out = Bitmap::new_zeroed(row_count);
    for &(row_u16, start, end) in &decoded.entries {
        let r = usize::from(row_u16);
        if active_mask.get(r) && match_inline(&decoded.buf[start..end]) {
            let _ = out.set(r, true);
        }
    }
    Ok(out)
}

/// Validates a framed partial-prefix range read `[0..inline_prefix_len]` of a `SplitInline` block
/// against its [`BlockEntry`] metadata and scans its inline entries.
pub(crate) fn scan_split_inline_prefix_substring(
    framed_prefix: &[u8],
    blk: &BlockEntry,
    row_count: usize,
    active_mask: &Bitmap,
    pack_chunk_counts: &[usize],
    pack_has_edges: &[bool],
    match_inline: impl FnMut(&[u8]) -> bool,
) -> Result<Bitmap, FormatError> {
    let Some(expected_prefix_len) = blk.payload_split_inline_prefix_len()? else {
        return Err(FormatError::Corrupt {
            reason: "block entry is not split-inline PayloadRefs",
        });
    };
    if framed_prefix.len() != expected_prefix_len as usize
        || framed_prefix.len()
            < BLOCK_FRAME_HEADER_LEN
                + SPLIT_INLINE_HEADER_LEN
                + SPLIT_INLINE_PACK_BOUND_LEN
                + SPLIT_INLINE_CRC_LEN
    {
        return Err(FormatError::Corrupt {
            reason: "split-inline framed prefix length mismatch",
        });
    }
    if framed_prefix[0..2] != BLOCK_MAGIC {
        return Err(FormatError::Corrupt {
            reason: "invalid block frame magic in split-inline prefix",
        });
    }
    let encoding = Encoding::from_u8(framed_prefix[2])?;
    let codec = Codec::from_u8(framed_prefix[3])?;
    let raw_len = u32::from_le_bytes([
        framed_prefix[4],
        framed_prefix[5],
        framed_prefix[6],
        framed_prefix[7],
    ]);
    let stored_len = u32::from_le_bytes([
        framed_prefix[8],
        framed_prefix[9],
        framed_prefix[10],
        framed_prefix[11],
    ]);
    if encoding != Encoding::PayloadRefs
        || codec != Codec::None
        || raw_len != blk.raw_len
        || stored_len != blk.stored_len
    {
        return Err(FormatError::Corrupt {
            reason: "split-inline prefix frame header does not match BlockEntry",
        });
    }
    let body = &framed_prefix[BLOCK_FRAME_HEADER_LEN..];
    let pack_bound_count = usize::from(body[3]);
    let inline_stored_len = u32::from_le_bytes([body[10], body[11], body[12], body[13]]) as usize;
    let expected_body_len = SPLIT_INLINE_HEADER_LEN
        .checked_add(pack_bound_count.saturating_mul(SPLIT_INLINE_PACK_BOUND_LEN))
        .and_then(|v| v.checked_add(inline_stored_len))
        .and_then(|v| v.checked_add(SPLIT_INLINE_CRC_LEN));
    if expected_body_len != Some(body.len()) {
        return Err(FormatError::Corrupt {
            reason: "split-inline inline_stored_len does not match prefix length",
        });
    }
    scan_split_inline_body_substring(
        body,
        row_count,
        active_mask,
        pack_chunk_counts,
        pack_has_edges,
        Some(body.len()),
        match_inline,
    )
}

/// Scans a `PayloadRefs` wire block directly when all external packs short-circuit,
/// validating all wire bounds and chunk references without allocating `PayloadRefRow` vectors.
pub(crate) fn scan_payload_refs_inline_substring(
    src: &[u8],
    row_count: usize,
    active_mask: &Bitmap,
    pack_chunk_counts: &[usize],
    pack_has_edges: &[bool],
    mut match_inline: impl FnMut(&[u8]) -> bool,
) -> Result<Bitmap, FormatError> {
    if active_mask.len() != row_count {
        return Err(FormatError::Corrupt {
            reason: "active mask length mismatch in payload refs scan",
        });
    }
    if pack_has_edges.len() != pack_chunk_counts.len() {
        return Err(FormatError::Corrupt {
            reason: "pack metadata length mismatch in payload refs scan",
        });
    }
    if row_count as u64 > MAX_ROWS_PER_FILE || row_count > MAX_BLOCK_RAW_BYTES / 32 {
        return Err(FormatError::BoundsExceeded {
            reason: "payload refs row_count exceeds safe block limit",
        });
    }

    let mut total_decoded_bytes: usize = 0;
    if src.first() == Some(&PAYLOAD_REFS_MODE_SPLIT_INLINE) {
        let prefix = parse_split_inline_prefix(src)?;
        let flags = prefix.flags;
        let refs = parse_split_inline_refs(src, &prefix, row_count)?;
        let decoded = decode_split_inline_entries(&prefix, row_count)?;
        return match refs {
            SplitInlineRefs::Subchunked(view) => {
                let mut out = Bitmap::new_zeroed(row_count);
                let mut scratch = Vec::new();
                let mut iter = active_mask.iter_ones().peekable();
                for ci in 0..view.chunks.len() {
                    let start = ci * view.rows_per_chunk;
                    let end = (start + view.rows_per_chunk).min(row_count);
                    while iter.peek().is_some_and(|&r| r < start) {
                        iter.next();
                    }
                    if iter.peek().is_none_or(|&r| r >= end) {
                        continue;
                    }
                    let c_rows = end - start;
                    let mut sub_mask = Bitmap::new_zeroed(c_rows);
                    while let Some(&r) = iter.peek() {
                        if r >= end {
                            break;
                        }
                        iter.next();
                        let _ = sub_mask.set(r - start, true);
                    }
                    let sub_raw = view.decompress_chunk_into(ci, &mut scratch)?;
                    let (sub_hits, sub_consumed) = scan_payload_refs_inline_substring_monolithic(
                        sub_raw,
                        c_rows,
                        &sub_mask,
                        pack_chunk_counts,
                        pack_has_edges,
                        &mut total_decoded_bytes,
                        Some((&decoded, &prefix.pack_bounds, start, flags)),
                        &mut match_inline,
                    )?;
                    let lo = decoded
                        .entries
                        .partition_point(|&(r, _, _)| usize::from(r) < start);
                    let hi = decoded
                        .entries
                        .partition_point(|&(r, _, _)| usize::from(r) < end);
                    if sub_consumed != hi - lo {
                        return Err(FormatError::Corrupt {
                            reason: "split-inline subchunk unreferenced inline entries",
                        });
                    }
                    for local_r in sub_hits.iter_ones() {
                        let _ = out.set(start + local_r, true);
                    }
                }
                Ok(out)
            }
            SplitInlineRefs::Monolithic(refs_raw) => {
                let (hits, consumed) = scan_payload_refs_inline_substring_monolithic(
                    &refs_raw,
                    row_count,
                    active_mask,
                    pack_chunk_counts,
                    pack_has_edges,
                    &mut total_decoded_bytes,
                    Some((&decoded, &prefix.pack_bounds, 0, flags)),
                    &mut match_inline,
                )?;
                if consumed != decoded.entries.len() {
                    return Err(FormatError::Corrupt {
                        reason: "split-inline unreferenced inline entries",
                    });
                }
                Ok(hits)
            }
        };
    }

    if src.first() == Some(&PAYLOAD_REFS_MODE_SUBCHUNKED) {
        let view = PayloadRefsSubchunkedView::parse(src, row_count)?;
        let mut out = Bitmap::new_zeroed(row_count);
        let mut scratch = Vec::new();
        let mut iter = active_mask.iter_ones().peekable();
        for ci in 0..view.chunks.len() {
            let start = ci * view.rows_per_chunk;
            let end = (start + view.rows_per_chunk).min(row_count);
            while iter.peek().is_some_and(|&r| r < start) {
                iter.next();
            }
            if iter.peek().is_none_or(|&r| r >= end) {
                continue;
            }
            let c_rows = end - start;
            let mut sub_mask = Bitmap::new_zeroed(c_rows);
            while let Some(&r) = iter.peek() {
                if r >= end {
                    break;
                }
                iter.next();
                let _ = sub_mask.set(r - start, true);
            }
            let sub_raw = view.decompress_chunk_into(ci, &mut scratch)?;
            let (sub_hits, _) = scan_payload_refs_inline_substring_monolithic(
                sub_raw,
                c_rows,
                &sub_mask,
                pack_chunk_counts,
                pack_has_edges,
                &mut total_decoded_bytes,
                None,
                &mut match_inline,
            )?;
            for local_r in sub_hits.iter_ones() {
                let _ = out.set(start + local_r, true);
            }
        }
        return Ok(out);
    }

    let (hits, _) = scan_payload_refs_inline_substring_monolithic(
        src,
        row_count,
        active_mask,
        pack_chunk_counts,
        pack_has_edges,
        &mut total_decoded_bytes,
        None,
        &mut match_inline,
    )?;
    Ok(hits)
}

#[allow(clippy::too_many_arguments)]
fn scan_payload_refs_inline_substring_monolithic(
    src: &[u8],
    row_count: usize,
    active_mask: &Bitmap,
    pack_chunk_counts: &[usize],
    pack_has_edges: &[bool],
    total_decoded_bytes: &mut usize,
    inline_ctx: Option<(&DecodedSplitInline<'_>, &[SplitInlinePackBound], usize, u16)>,
    match_inline: &mut impl FnMut(&[u8]) -> bool,
) -> Result<(Bitmap, usize), FormatError> {
    if src.first() == Some(&PAYLOAD_REFS_MODE_SPLIT_INLINE)
        || src.first() == Some(&PAYLOAD_REFS_MODE_SUBCHUNKED)
    {
        return Err(FormatError::Corrupt {
            reason: "nested container payload refs not allowed",
        });
    }
    let mut cur = RefCursor::new(src);
    let has_nulls = cur.read_u8()?;
    let validity = match has_nulls {
        0 => None,
        1 => {
            let bm_bytes = row_count.div_ceil(8);
            if bm_bytes > cur.remaining() {
                return Err(FormatError::Corrupt {
                    reason: "truncated payload refs null bitmap",
                });
            }
            let bm_slice = cur.read_exact(bm_bytes)?;
            Some(Bitmap::from_bytes(bm_slice, row_count)?)
        }
        _ => {
            return Err(FormatError::Corrupt {
                reason: "invalid payload refs has_nulls flag",
            });
        }
    };

    let non_null_count = match &validity {
        Some(bm) => bm.count_ones(),
        None => row_count,
    };
    if non_null_count > cur.remaining() {
        return Err(FormatError::Corrupt {
            reason: "truncated payload refs row stream",
        });
    }

    let mut results = Bitmap::new_zeroed(row_count);
    let mut history: VecDeque<ScanHistoryEntry<'_>> = VecDeque::with_capacity(MAX_TAIL_SHARE_BACK);
    let mut recycle_vecs: Vec<Vec<(u16, u32)>> = Vec::new();
    let any_no_edges = pack_has_edges.iter().any(|&has| !has);
    let mut pack_counts = if any_no_edges {
        vec![0u32; pack_has_edges.len()]
    } else {
        Vec::new()
    };
    let mut touched_packs: Vec<u16> = Vec::new();
    let mut consumed_inline = 0usize;

    for row_idx in 0..row_count {
        if validity.as_ref().is_some_and(|bm| !bm.get(row_idx)) {
            continue;
        }

        let tag = cur.read_u8()?;
        match tag {
            TAG_INLINE => {
                if inline_ctx.is_some() {
                    return Err(FormatError::Corrupt {
                        reason: "TAG_INLINE not allowed inside split-inline payload refs",
                    });
                }
                let len = cur.read_u16()? as usize;
                if len > cur.remaining() {
                    return Err(FormatError::Corrupt {
                        reason: "truncated inline payload bytes",
                    });
                }
                *total_decoded_bytes =
                    add_budget(*total_decoded_bytes, len, MAX_BATCH_DECODED_BYTES)?;
                let bytes = cur.read_exact(len)?;
                if active_mask.get(row_idx) && match_inline(bytes) {
                    let _ = results.set(row_idx, true);
                }
                push_scan_history(&mut history, ScanHistoryEntry::Inline, &mut recycle_vecs);
            }
            TAG_SPLIT_INLINE => {
                let Some((decoded, _, base_row, _)) = inline_ctx else {
                    return Err(FormatError::Corrupt {
                        reason: "TAG_SPLIT_INLINE not allowed outside split-inline payload refs",
                    });
                };
                let bytes =
                    decoded
                        .get(base_row.saturating_add(row_idx))
                        .ok_or(FormatError::Corrupt {
                            reason: "missing split-inline entry for TAG_SPLIT_INLINE row",
                        })?;
                *total_decoded_bytes =
                    add_budget(*total_decoded_bytes, bytes.len(), MAX_BATCH_DECODED_BYTES)?;
                if active_mask.get(row_idx) && match_inline(bytes) {
                    let _ = results.set(row_idx, true);
                }
                push_scan_history(&mut history, ScanHistoryEntry::Inline, &mut recycle_vecs);
                consumed_inline += 1;
            }
            TAG_KEYFRAME => {
                let n_chunks = cur.read_u16()? as usize;
                if n_chunks > MAX_CHUNKS_PER_ROW {
                    return Err(FormatError::BoundsExceeded {
                        reason: "keyframe chunk count exceeds MAX_CHUNKS_PER_ROW",
                    });
                }
                if n_chunks >= 2
                    && inline_ctx.is_some_and(|(_, _, _, flags)| {
                        (flags & SPLIT_INLINE_FLAG_HAS_MULTI_CHUNK) == 0
                    })
                {
                    return Err(FormatError::Corrupt {
                        reason: "split-inline multi-chunk row missing flag",
                    });
                }
                let wire_bytes = n_chunks.checked_mul(6).ok_or(FormatError::BoundsExceeded {
                    reason: "keyframe wire byte size overflow",
                })?;
                if wire_bytes > cur.remaining() {
                    return Err(FormatError::Corrupt {
                        reason: "truncated keyframe chunk refs",
                    });
                }
                let mem_bytes = n_chunks.checked_mul(size_of::<(u16, u32)>()).ok_or(
                    FormatError::BoundsExceeded {
                        reason: "keyframe memory size overflow",
                    },
                )?;
                *total_decoded_bytes =
                    add_budget(*total_decoded_bytes, mem_bytes, MAX_BATCH_DECODED_BYTES)?;
                let raw_pairs = cur.read_exact(wire_bytes)?;
                let check_edges = any_no_edges && n_chunks > 1;
                let mut first_pack: Option<u16> = None;
                for pair in raw_pairs.as_chunks::<6>().0 {
                    let pack_idx = u16::from_le_bytes([pair[0], pair[1]]);
                    let chunk_id = u32::from_le_bytes([pair[2], pair[3], pair[4], pair[5]]);
                    if let Some(fp) = first_pack {
                        if pack_idx != fp {
                            return Err(FormatError::Corrupt {
                                reason: "mixed pack indices within a single payload row",
                            });
                        }
                    } else {
                        first_pack = Some(pack_idx);
                    }
                    validate_pack_chunk(pack_idx, chunk_id, pack_chunk_counts)?;
                    if let Some((_, bounds, _, _)) = inline_ctx {
                        validate_split_inline_pack_bound(
                            bounds,
                            pack_idx,
                            chunk_id,
                            n_chunks >= 2,
                        )?;
                    }
                    if check_edges {
                        record_pack_ref_in_row(
                            pack_idx,
                            pack_has_edges,
                            &mut pack_counts,
                            &mut touched_packs,
                        )?;
                    }
                }
                if check_edges {
                    for p in touched_packs.drain(..) {
                        pack_counts[p as usize] = 0;
                    }
                }
                push_scan_history(
                    &mut history,
                    ScanHistoryEntry::Keyframe {
                        raw_pairs,
                        n_chunks,
                    },
                    &mut recycle_vecs,
                );
            }
            TAG_DELTA => {
                let back = cur.read_u8()? as usize;
                if back == 0 || back > MAX_TAIL_SHARE_BACK {
                    return Err(FormatError::Corrupt {
                        reason: "payload ref delta back offset outside 1..=32",
                    });
                }
                if back > history.len() {
                    return Err(FormatError::Corrupt {
                        reason: "payload ref delta back offset precedes block start",
                    });
                }

                let (parent_len, parent_depth) = match &history[history.len() - back] {
                    ScanHistoryEntry::Inline => {
                        return Err(FormatError::Corrupt {
                            reason: "payload ref delta references inline row",
                        });
                    }
                    ScanHistoryEntry::Keyframe { n_chunks, .. } => (*n_chunks, 0u8),
                    ScanHistoryEntry::Delta { chunks, depth } => (chunks.len(), *depth),
                    ScanHistoryEntry::DeltaAtMaxDepth => {
                        return Err(FormatError::BoundsExceeded {
                            reason: "payload ref chain depth exceeds MAX_REF_CHAIN_DEPTH",
                        });
                    }
                };
                if (parent_depth as usize) >= MAX_REF_CHAIN_DEPTH {
                    return Err(FormatError::BoundsExceeded {
                        reason: "payload ref chain depth exceeds MAX_REF_CHAIN_DEPTH",
                    });
                }

                let keep_prefix = cur.read_u16()? as usize;
                if keep_prefix > parent_len {
                    return Err(FormatError::Corrupt {
                        reason: "payload ref keep_prefix exceeds parent chunk count",
                    });
                }
                let n_new = cur.read_u16()? as usize;
                let total_chunks =
                    keep_prefix
                        .checked_add(n_new)
                        .ok_or(FormatError::BoundsExceeded {
                            reason: "payload ref total chunk count overflow",
                        })?;
                if total_chunks > MAX_CHUNKS_PER_ROW {
                    return Err(FormatError::BoundsExceeded {
                        reason: "row chunks exceed MAX_CHUNKS_PER_ROW",
                    });
                }
                if total_chunks >= 2
                    && inline_ctx.is_some_and(|(_, _, _, flags)| {
                        (flags & SPLIT_INLINE_FLAG_HAS_MULTI_CHUNK) == 0
                    })
                {
                    return Err(FormatError::Corrupt {
                        reason: "split-inline multi-chunk row missing flag",
                    });
                }
                let min_wire = n_new.checked_mul(2).ok_or(FormatError::BoundsExceeded {
                    reason: "payload ref delta wire size overflow",
                })?;
                if min_wire > cur.remaining() {
                    return Err(FormatError::Corrupt {
                        reason: "truncated payload ref delta entries",
                    });
                }
                let mem_bytes = total_chunks.checked_mul(size_of::<(u16, u32)>()).ok_or(
                    FormatError::BoundsExceeded {
                        reason: "payload ref delta memory size overflow",
                    },
                )?;
                *total_decoded_bytes =
                    add_budget(*total_decoded_bytes, mem_bytes, MAX_BATCH_DECODED_BYTES)?;

                let new_depth = parent_depth + 1;
                let mut prev = if keep_prefix > 0 {
                    match &history[history.len() - back] {
                        ScanHistoryEntry::Keyframe { raw_pairs, .. } => {
                            read_raw_pair(raw_pairs, keep_prefix - 1)
                        }
                        ScanHistoryEntry::Delta { chunks, .. } => chunks[keep_prefix - 1],
                        ScanHistoryEntry::Inline | ScanHistoryEntry::DeltaAtMaxDepth => {
                            unreachable!()
                        }
                    }
                } else {
                    (0u16, 0u32)
                };

                if (new_depth as usize) >= MAX_REF_CHAIN_DEPTH {
                    let check_edges = any_no_edges && total_chunks > 1;
                    if (check_edges || inline_ctx.is_some()) && keep_prefix > 0 {
                        match &history[history.len() - back] {
                            ScanHistoryEntry::Keyframe { raw_pairs, .. } => {
                                for idx in 0..keep_prefix {
                                    let (p, c) = read_raw_pair(raw_pairs, idx);
                                    if let Some((_, bounds, _, _)) = inline_ctx {
                                        validate_split_inline_pack_bound(
                                            bounds,
                                            p,
                                            c,
                                            total_chunks >= 2,
                                        )?;
                                    }
                                    if check_edges {
                                        record_pack_ref_in_row(
                                            p,
                                            pack_has_edges,
                                            &mut pack_counts,
                                            &mut touched_packs,
                                        )?;
                                    }
                                }
                            }
                            ScanHistoryEntry::Delta { chunks, .. } => {
                                for &(p, c) in &chunks[..keep_prefix] {
                                    if let Some((_, bounds, _, _)) = inline_ctx {
                                        validate_split_inline_pack_bound(
                                            bounds,
                                            p,
                                            c,
                                            total_chunks >= 2,
                                        )?;
                                    }
                                    if check_edges {
                                        record_pack_ref_in_row(
                                            p,
                                            pack_has_edges,
                                            &mut pack_counts,
                                            &mut touched_packs,
                                        )?;
                                    }
                                }
                            }
                            ScanHistoryEntry::Inline | ScanHistoryEntry::DeltaAtMaxDepth => {
                                unreachable!()
                            }
                        }
                    }
                    let mut row_pack = (keep_prefix > 0).then_some(prev.0);
                    for _ in 0..n_new {
                        let p_delta = zigzag_decode_i64(cur.read_varint_u64()?);
                        let c_delta = zigzag_decode_i64(cur.read_varint_u64()?);
                        let next_pack = i64::from(prev.0)
                            .checked_add(p_delta)
                            .and_then(|v| u16::try_from(v).ok())
                            .ok_or(FormatError::Corrupt {
                                reason: "payload ref pack_idx delta out of u16 range",
                            })?;
                        if let Some(rp) = row_pack {
                            if next_pack != rp {
                                return Err(FormatError::Corrupt {
                                    reason: "mixed pack indices within a single payload row",
                                });
                            }
                        } else {
                            row_pack = Some(next_pack);
                        }
                        let next_chunk = i64::from(prev.1)
                            .checked_add(c_delta)
                            .and_then(|v| u32::try_from(v).ok())
                            .ok_or(FormatError::Corrupt {
                                reason: "payload ref chunk_id delta out of u32 range",
                            })?;
                        validate_pack_chunk(next_pack, next_chunk, pack_chunk_counts)?;
                        if let Some((_, bounds, _, _)) = inline_ctx {
                            validate_split_inline_pack_bound(
                                bounds,
                                next_pack,
                                next_chunk,
                                total_chunks >= 2,
                            )?;
                        }
                        if check_edges {
                            record_pack_ref_in_row(
                                next_pack,
                                pack_has_edges,
                                &mut pack_counts,
                                &mut touched_packs,
                            )?;
                        }
                        prev = (next_pack, next_chunk);
                    }
                    if check_edges {
                        for p in touched_packs.drain(..) {
                            pack_counts[p as usize] = 0;
                        }
                    }
                    push_scan_history(
                        &mut history,
                        ScanHistoryEntry::DeltaAtMaxDepth,
                        &mut recycle_vecs,
                    );
                } else {
                    let mut refs = recycle_vecs.pop().unwrap_or_default();
                    refs.clear();
                    refs.reserve(total_chunks);
                    match &history[history.len() - back] {
                        ScanHistoryEntry::Keyframe { raw_pairs, .. } => {
                            for idx in 0..keep_prefix {
                                refs.push(read_raw_pair(raw_pairs, idx));
                            }
                        }
                        ScanHistoryEntry::Delta { chunks, .. } => {
                            refs.extend_from_slice(&chunks[..keep_prefix]);
                        }
                        ScanHistoryEntry::Inline | ScanHistoryEntry::DeltaAtMaxDepth => {
                            unreachable!()
                        }
                    }
                    let mut row_pack = (keep_prefix > 0).then_some(prev.0);
                    for _ in 0..n_new {
                        let p_delta = zigzag_decode_i64(cur.read_varint_u64()?);
                        let c_delta = zigzag_decode_i64(cur.read_varint_u64()?);
                        let next_pack = i64::from(prev.0)
                            .checked_add(p_delta)
                            .and_then(|v| u16::try_from(v).ok())
                            .ok_or(FormatError::Corrupt {
                                reason: "payload ref pack_idx delta out of u16 range",
                            })?;
                        if let Some(rp) = row_pack {
                            if next_pack != rp {
                                return Err(FormatError::Corrupt {
                                    reason: "mixed pack indices within a single payload row",
                                });
                            }
                        } else {
                            row_pack = Some(next_pack);
                        }
                        let next_chunk = i64::from(prev.1)
                            .checked_add(c_delta)
                            .and_then(|v| u32::try_from(v).ok())
                            .ok_or(FormatError::Corrupt {
                                reason: "payload ref chunk_id delta out of u32 range",
                            })?;
                        validate_pack_chunk(next_pack, next_chunk, pack_chunk_counts)?;
                        prev = (next_pack, next_chunk);
                        refs.push(prev);
                    }
                    if let Some((_, bounds, _, _)) = inline_ctx {
                        let is_multi = refs.len() >= 2;
                        for &(p, c) in &refs {
                            validate_split_inline_pack_bound(bounds, p, c, is_multi)?;
                        }
                    }
                    if any_no_edges && refs.len() > 1 {
                        for &(p, _) in &refs {
                            record_pack_ref_in_row(
                                p,
                                pack_has_edges,
                                &mut pack_counts,
                                &mut touched_packs,
                            )?;
                        }
                        for p in touched_packs.drain(..) {
                            pack_counts[p as usize] = 0;
                        }
                    }
                    push_scan_history(
                        &mut history,
                        ScanHistoryEntry::Delta {
                            chunks: refs,
                            depth: new_depth,
                        },
                        &mut recycle_vecs,
                    );
                }
            }
            _ => {
                return Err(FormatError::Corrupt {
                    reason: "unknown payload ref row tag",
                });
            }
        }
    }

    if !cur.is_eof() {
        return Err(FormatError::Corrupt {
            reason: "trailing bytes after payload refs block",
        });
    }

    Ok((results, consumed_inline))
}

#[cfg(feature = "write")]
fn common_prefix_len(a: &[(u16, u32)], b: &[(u16, u32)]) -> usize {
    a.iter().zip(b.iter()).take_while(|(x, y)| x == y).count()
}

fn push_history_capped(history: &mut RefHistory, entry: RefHistoryEntry, cap: usize) {
    if history.len() == cap {
        history.pop_front();
    }
    history.push_back(entry);
}

fn push_history(history: &mut RefHistory, entry: RefHistoryEntry) {
    push_history_capped(history, entry, MAX_TAIL_SHARE_BACK);
}

fn add_budget(current: usize, delta: usize, max_bytes: usize) -> Result<usize, FormatError> {
    let next = current
        .checked_add(delta)
        .ok_or(FormatError::BoundsExceeded {
            reason: "payload refs decoded byte count overflow",
        })?;
    if next > max_bytes {
        return Err(FormatError::BoundsExceeded {
            reason: "payload refs decoded bytes exceed max_batch_bytes",
        });
    }
    Ok(next)
}

#[cfg(feature = "write")]
fn encode_varint_u64(mut val: u64, out: &mut Vec<u8>) {
    while val >= 0x80 {
        out.push(((val as u8) & 0x7F) | 0x80);
        val >>= 7;
    }
    out.push(val as u8);
}

struct RefCursor<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> RefCursor<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    fn remaining(&self) -> usize {
        self.buf.len().saturating_sub(self.pos)
    }

    fn is_eof(&self) -> bool {
        self.pos == self.buf.len()
    }

    fn read_exact(&mut self, len: usize) -> Result<&'a [u8], FormatError> {
        let end = self.pos.checked_add(len).ok_or(FormatError::Corrupt {
            reason: "payload ref cursor overflow",
        })?;
        if end > self.buf.len() {
            return Err(FormatError::Corrupt {
                reason: "unexpected end of payload ref buffer",
            });
        }
        let s = &self.buf[self.pos..end];
        self.pos = end;
        Ok(s)
    }

    fn read_u8(&mut self) -> Result<u8, FormatError> {
        Ok(self.read_exact(1)?[0])
    }

    fn read_u16(&mut self) -> Result<u16, FormatError> {
        let s = self.read_exact(2)?;
        Ok(u16::from_le_bytes([s[0], s[1]]))
    }

    fn read_u32(&mut self) -> Result<u32, FormatError> {
        let s = self.read_exact(4)?;
        Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
    }

    fn read_varint_u64(&mut self) -> Result<u64, FormatError> {
        let mut res: u64 = 0;
        let mut shift: u32 = 0;
        for _ in 0..10 {
            let b = self.read_u8()?;
            let low = u64::from(b & 0x7F);
            if shift == 63 && low > 1 {
                return Err(FormatError::Corrupt {
                    reason: "varint overflow in payload ref delta",
                });
            }
            res |= low << shift;
            if b & 0x80 == 0 {
                return Ok(res);
            }
            shift += 7;
        }
        Err(FormatError::Corrupt {
            reason: "overlong varint in payload ref delta",
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn payload_refs_tail_sharing_collapses_multiturn_and_bounds_depth_15() {
        // 40 turns growing monotonically by 1 chunk each -> tests both lookback and depth 15 reset!
        let mut rows = Vec::new();
        for turn in 1..=40u32 {
            if turn % 11 == 0 {
                rows.push(PayloadRefRow::Null);
            } else if turn == 1 {
                rows.push(PayloadRefRow::Inline(b"short".to_vec()));
            }
            let refs: Vec<(u16, u32)> = (0..turn * 2).map(|c| (0u16, c)).collect();
            rows.push(PayloadRefRow::Chunks(refs));
        }

        let raw_ref_bytes: usize = rows
            .iter()
            .map(|r| match r {
                PayloadRefRow::Null => 0,
                PayloadRefRow::Inline(b) => 3 + b.len(),
                PayloadRefRow::Chunks(c) => 3 + c.len() * 6,
            })
            .sum();

        let mut encoded = Vec::new();
        encode_payload_refs(&rows, &mut encoded).unwrap();
        // Tail sharing should achieve huge compression over naive keyframe encoding.
        assert!(
            encoded.len() * 4 < raw_ref_bytes,
            "expected >4x ref compression, got {} vs {raw_ref_bytes}",
            encoded.len()
        );

        let decoded = decode_payload_refs(&encoded, rows.len(), MAX_BATCH_DECODED_BYTES).unwrap();
        assert_eq!(decoded, rows);

        // Specifically verify depth never exceeded 15 even over a 40-row chain.
        // Build a pure 25-row chain where each row appends 1 chunk to the previous row.
        let mut chain_rows = Vec::new();
        for len in 10..=34u32 {
            let refs: Vec<(u16, u32)> = (0..len).map(|c| (0u16, c)).collect();
            chain_rows.push(PayloadRefRow::Chunks(refs));
        }
        let mut chain_enc = Vec::new();
        encode_payload_refs(&chain_rows, &mut chain_enc).unwrap();
        let chain_dec =
            decode_payload_refs(&chain_enc, chain_rows.len(), MAX_BATCH_DECODED_BYTES).unwrap();
        assert_eq!(chain_dec, chain_rows);
    }

    #[test]
    fn payload_refs_rejects_amplification_bomb_and_cycle_depth() {
        // 1. Amplification bomb: 1 keyframe of 1,000 chunks + 50 delta rows cloning all 1,000 chunks.
        // Encoded size is ~6 KB, decoded heap ref footprint is 51 * 1,000 * 8 = 408 KB.
        let mut bomb = Vec::new();
        bomb.push(0); // has_nulls = 0
        bomb.push(TAG_KEYFRAME);
        bomb.extend_from_slice(&1000u16.to_le_bytes());
        for i in 0..1000u32 {
            bomb.extend_from_slice(&0u16.to_le_bytes());
            bomb.extend_from_slice(&i.to_le_bytes());
        }
        for _ in 0..50 {
            bomb.push(TAG_DELTA);
            bomb.push(1); // back = 1 (actually stays depth <= 15 if alternating back, wait: let's point back=1 up to 15, or back=1..15 to row 0!)
            bomb.extend_from_slice(&1000u16.to_le_bytes());
            bomb.extend_from_slice(&0u16.to_le_bytes());
        }
        // Wait: using back=1 50 times would hit depth 15 first; point every delta to row 0 (back = i)!
        let mut bomb_depth1 = Vec::new();
        bomb_depth1.push(0); // has_nulls = 0
        bomb_depth1.push(TAG_KEYFRAME);
        bomb_depth1.extend_from_slice(&1000u16.to_le_bytes());
        for i in 0..1000u32 {
            bomb_depth1.extend_from_slice(&0u16.to_le_bytes());
            bomb_depth1.extend_from_slice(&i.to_le_bytes());
        }
        for i in 1..=30u8 {
            bomb_depth1.push(TAG_DELTA);
            bomb_depth1.push(i); // always points directly to row 0 (depth 1!)
            bomb_depth1.extend_from_slice(&1000u16.to_le_bytes());
            bomb_depth1.extend_from_slice(&0u16.to_le_bytes());
        }
        let err = decode_payload_refs(&bomb_depth1, 31, 64 * 1024).unwrap_err();
        assert!(matches!(err, FormatError::BoundsExceeded { .. }));

        // 2. Chain depth > 15 (1 keyframe + 16 consecutive back=1 deltas -> depth 16).
        let mut deep = Vec::new();
        deep.push(0); // has_nulls = 0
        deep.push(TAG_KEYFRAME);
        deep.extend_from_slice(&2u16.to_le_bytes());
        deep.extend_from_slice(&0u16.to_le_bytes());
        deep.extend_from_slice(&0u32.to_le_bytes());
        deep.extend_from_slice(&0u16.to_le_bytes());
        deep.extend_from_slice(&1u32.to_le_bytes());
        for _ in 0..=MAX_REF_CHAIN_DEPTH {
            deep.push(TAG_DELTA);
            deep.push(1);
            deep.extend_from_slice(&2u16.to_le_bytes());
            deep.extend_from_slice(&0u16.to_le_bytes());
        }
        let err = decode_payload_refs(&deep, MAX_REF_CHAIN_DEPTH + 2, MAX_BATCH_DECODED_BYTES)
            .unwrap_err();
        assert!(matches!(err, FormatError::BoundsExceeded { .. }));

        // 3. Self-cycle (back == 0) rejected cleanly.
        let mut cycle = Vec::new();
        cycle.push(0);
        cycle.push(TAG_DELTA);
        cycle.push(0); // back = 0 (self-cycle!)
        cycle.extend_from_slice(&0u16.to_le_bytes());
        cycle.extend_from_slice(&0u16.to_le_bytes());
        assert!(matches!(
            decode_payload_refs(&cycle, 1, MAX_BATCH_DECODED_BYTES),
            Err(FormatError::Corrupt { .. })
        ));

        // 4. keep_prefix + n_new > MAX_CHUNKS_PER_ROW rejected before allocating.
        let mut over_chunks = Vec::new();
        over_chunks.push(0);
        over_chunks.push(TAG_KEYFRAME);
        over_chunks.extend_from_slice(&40_000u16.to_le_bytes());
        for i in 0..40_000u32 {
            over_chunks.extend_from_slice(&0u16.to_le_bytes());
            over_chunks.extend_from_slice(&i.to_le_bytes());
        }
        over_chunks.push(TAG_DELTA);
        over_chunks.push(1);
        over_chunks.extend_from_slice(&40_000u16.to_le_bytes());
        over_chunks.extend_from_slice(&30_000u16.to_le_bytes()); // 70,000 > 65,536
        assert!(matches!(
            decode_payload_refs(&over_chunks, 2, MAX_BATCH_DECODED_BYTES),
            Err(FormatError::BoundsExceeded { .. })
        ));

        // 5. Huge row_count in tiny buffer rejected before Vec::with_capacity.
        assert!(matches!(
            decode_payload_refs(&[0, TAG_INLINE, 0, 0], 1_000_000, MAX_BATCH_DECODED_BYTES),
            Err(FormatError::Corrupt { .. })
        ));

        // 6. All-null bitmap bomb with huge row_count or exceeding effective_max rejected before alloc.
        let zero_bm = vec![0u8; 1 + 10_000usize.div_ceil(8)];
        let mut all_null_bomb = vec![1u8];
        all_null_bomb.extend_from_slice(&zero_bm[1..]);
        assert!(matches!(
            decode_payload_refs(&all_null_bomb, 10_000, 64 * 1024),
            Err(FormatError::BoundsExceeded { .. })
        ));
        assert!(matches!(
            decode_payload_refs(
                &[1, 0, 0, 0],
                MAX_BLOCK_RAW_BYTES / 32 + 1,
                MAX_BATCH_DECODED_BYTES
            ),
            Err(FormatError::BoundsExceeded { .. })
        ));
    }

    #[test]
    fn payload_refs_l0_direct_and_utf8_streaming_roundtrip() {
        let rows = vec![
            PayloadRefRow::Inline(b"tiny".to_vec()),
            PayloadRefRow::Null,
            PayloadRefRow::Chunks(vec![(0xFFFF, 0)]),
            PayloadRefRow::Inline(b"also short".to_vec()),
        ];
        let mut direct = Vec::new();
        encode_payload_refs_l0_direct(&rows, &mut direct).unwrap();
        let decoded = decode_payload_refs(&direct, rows.len(), MAX_BATCH_DECODED_BYTES).unwrap();
        assert_eq!(decoded, rows);

        let long = "Z".repeat(300);
        let u =
            crate::column::Utf8Buffer::try_from_slices(["tiny", "", long.as_str(), "also short"])
                .unwrap();
        let nulls = Bitmap::from_bools(&[true, false, true, true]);
        let mut streamed = Vec::new();
        let mut next_cid = 0u32;
        let nc = encode_payload_refs_l0_from_bytes(
            u.offsets(),
            u.bytes().as_bytes(),
            Some(&nulls),
            0,
            4,
            256,
            0xFFFF,
            |_slice, cids| {
                let cid = next_cid;
                next_cid += 1;
                cids.push(cid);
                Ok(())
            },
            &mut streamed,
        )
        .unwrap();
        assert_eq!(nc, 1);
        assert_eq!(streamed, direct);
    }

    #[test]
    fn decode_payload_refs_selected_matches_full_across_patterns() {
        // Build >650 rows mixing Null, Inline, Keyframe, and 15-hop TAG_DELTA chains (with
        // maximal back=32 hops constructed directly on wire too!).
        let mut rows = Vec::new();
        for i in 0..700u32 {
            if i % 17 == 0 {
                rows.push(PayloadRefRow::Null);
            } else if i % 7 == 0 {
                rows.push(PayloadRefRow::Inline(format!("inline-{i}").into_bytes()));
            } else {
                let base = (i / 25) * 25;
                let len = ((i - base) + 2) as usize;
                let refs: Vec<(u16, u32)> =
                    (0..len).map(|k| (0u16, base * 10 + k as u32)).collect();
                rows.push(PayloadRefRow::Chunks(refs));
            }
        }

        let mut encoded = Vec::new();
        encode_payload_refs(&rows, &mut encoded).unwrap();
        let full = decode_payload_refs(&encoded, rows.len(), MAX_BATCH_DECODED_BYTES).unwrap();
        assert_eq!(full, rows);

        // 1. Empty mask
        let empty = Bitmap::new_zeroed(rows.len());
        assert!(
            decode_payload_refs_selected(&encoded, rows.len(), &empty, MAX_BATCH_DECODED_BYTES)
                .unwrap()
                .is_empty()
        );

        // 2. Single row (including null, inline, and deep delta row > 500) with ZERO fallback!
        for target in [0usize, 7, 17, 512, 699] {
            let mut m = Bitmap::new_zeroed(rows.len());
            let _ = m.set(target, true);
            let (got, used_fallback) = decode_payload_refs_selected_with_fallback_flag(
                &encoded,
                rows.len(),
                &m,
                MAX_BATCH_DECODED_BYTES,
            )
            .unwrap();
            assert!(!used_fallback, "unexpected fallback at target={target}");
            assert_eq!(got, vec![(target, full[target].clone())]);
        }

        // 2b. > 480 consecutive nulls between TAG_KEYFRAME and active TAG_DELTA(back = 1),
        //     verifying non-null ordinal windowing takes the sparse path with ZERO fallback!
        let mut null_gap_rows = Vec::with_capacity(550);
        null_gap_rows.push(PayloadRefRow::Chunks(vec![(0, 10), (0, 11), (0, 12)]));
        for _ in 0..520 {
            null_gap_rows.push(PayloadRefRow::Null);
        }
        null_gap_rows.push(PayloadRefRow::Chunks(vec![
            (0, 10),
            (0, 11),
            (0, 12),
            (0, 13),
        ]));
        let mut null_gap_enc = Vec::new();
        encode_payload_refs(&null_gap_rows, &mut null_gap_enc).unwrap();
        let mut null_gap_mask = Bitmap::new_zeroed(null_gap_rows.len());
        let target_after_nulls = 521usize;
        let _ = null_gap_mask.set(target_after_nulls, true);
        let (null_gap_got, null_gap_fb) = decode_payload_refs_selected_with_fallback_flag(
            &null_gap_enc,
            null_gap_rows.len(),
            &null_gap_mask,
            MAX_BATCH_DECODED_BYTES,
        )
        .unwrap();
        assert!(!null_gap_fb);
        assert_eq!(
            null_gap_got,
            vec![(
                target_after_nulls,
                null_gap_rows[target_after_nulls].clone()
            )]
        );

        // 3. Clustered & scattered masks
        let mut clustered = Bitmap::new_zeroed(rows.len());
        for r in 300..310 {
            let _ = clustered.set(r, true);
        }
        let got_clustered =
            decode_payload_refs_selected(&encoded, rows.len(), &clustered, MAX_BATCH_DECODED_BYTES)
                .unwrap();
        let exp_clustered: Vec<(usize, PayloadRefRow)> =
            (300..310).map(|r| (r, full[r].clone())).collect();
        assert_eq!(got_clustered, exp_clustered);

        let mut scattered = Bitmap::new_zeroed(rows.len());
        for r in (5..rows.len()).step_by(97) {
            let _ = scattered.set(r, true);
        }
        let got_scattered =
            decode_payload_refs_selected(&encoded, rows.len(), &scattered, MAX_BATCH_DECODED_BYTES)
                .unwrap();
        let exp_scattered: Vec<(usize, PayloadRefRow)> = scattered
            .iter_ones()
            .map(|r| (r, full[r].clone()))
            .collect();
        assert_eq!(got_scattered, exp_scattered);

        // 4. Explicit 15-hop TAG_DELTA chain with back=32 hops spanning 520+ rows!
        //    Row 0 = Keyframe, rows 1..520: every 32nd row deltas from 32 non-null rows back,
        //    reaching depth=15 at row 480 and depth=15 again after a reset at row 512.
        let total = 560usize;
        let mut wire = Vec::new();
        wire.push(0); // has_nulls = 0
        wire.push(TAG_KEYFRAME);
        wire.extend_from_slice(&2u16.to_le_bytes());
        wire.extend_from_slice(&0u16.to_le_bytes());
        wire.extend_from_slice(&10u32.to_le_bytes());
        wire.extend_from_slice(&0u16.to_le_bytes());
        wire.extend_from_slice(&11u32.to_le_bytes());
        for r in 1..total {
            if r <= 15 * 32 && r % 32 == 0 {
                // back=32 chain: depth = r / 32 (1..=15)
                wire.push(TAG_DELTA);
                wire.push(32);
                let keep = 2 + (r / 32 - 1);
                wire.extend_from_slice(&(keep as u16).to_le_bytes());
                wire.extend_from_slice(&1u16.to_le_bytes());
                encode_varint_u64(zigzag_encode_i64(0), &mut wire);
                encode_varint_u64(zigzag_encode_i64(1), &mut wire);
            } else {
                wire.push(TAG_KEYFRAME);
                wire.extend_from_slice(&2u16.to_le_bytes());
                wire.extend_from_slice(&0u16.to_le_bytes());
                wire.extend_from_slice(&(1000 + r as u32).to_le_bytes());
                wire.extend_from_slice(&0u16.to_le_bytes());
                wire.extend_from_slice(&(2000 + r as u32).to_le_bytes());
            }
        }
        let chain_full = decode_payload_refs(&wire, total, MAX_BATCH_DECODED_BYTES).unwrap();
        let mut chain_mask = Bitmap::new_zeroed(total);
        let _ = chain_mask.set(15 * 32, true); // exact 480-row boundary!
        let _ = chain_mask.set(550, true);
        let (chain_sel, chain_fb) = decode_payload_refs_selected_with_fallback_flag(
            &wire,
            total,
            &chain_mask,
            MAX_BATCH_DECODED_BYTES,
        )
        .unwrap();
        assert!(!chain_fb);
        assert_eq!(
            chain_sel,
            vec![
                (15 * 32, chain_full[15 * 32].clone()),
                (550, chain_full[550].clone()),
            ]
        );

        // 5. L0Fast direct keyframes
        let l0_rows = vec![
            PayloadRefRow::Inline(b"a".to_vec()),
            PayloadRefRow::Null,
            PayloadRefRow::Chunks(vec![(0xFFFF, 0), (0xFFFF, 1)]),
            PayloadRefRow::Inline(b"b".to_vec()),
            PayloadRefRow::Chunks(vec![(0xFFFF, 2)]),
            PayloadRefRow::Null,
            PayloadRefRow::Inline(b"c".to_vec()),
            PayloadRefRow::Inline(b"d".to_vec()),
            PayloadRefRow::Inline(b"e".to_vec()),
            PayloadRefRow::Inline(b"f".to_vec()),
        ];
        let mut l0_enc = Vec::new();
        encode_payload_refs_l0_direct(&l0_rows, &mut l0_enc).unwrap();
        let mut l0_mask = Bitmap::new_zeroed(l0_rows.len());
        let _ = l0_mask.set(2, true);
        assert_eq!(
            decode_payload_refs_selected(&l0_enc, l0_rows.len(), &l0_mask, MAX_BATCH_DECODED_BYTES)
                .unwrap(),
            vec![(2, l0_rows[2].clone())]
        );

        // 6. Corrupt / truncated inputs rejected even on empty/sparse masks
        let mut truncated = encoded.clone();
        truncated.pop();
        assert!(matches!(
            decode_payload_refs_selected(&truncated, rows.len(), &empty, MAX_BATCH_DECODED_BYTES),
            Err(FormatError::Corrupt { .. })
        ));
        let mut trailing = encoded.clone();
        trailing.push(0xAA);
        assert!(matches!(
            decode_payload_refs_selected(&trailing, rows.len(), &empty, MAX_BATCH_DECODED_BYTES),
            Err(FormatError::Corrupt { .. })
        ));
        let wrong_mask = Bitmap::new_zeroed(rows.len() + 1);
        assert!(matches!(
            decode_payload_refs_selected(
                &encoded,
                rows.len(),
                &wrong_mask,
                MAX_BATCH_DECODED_BYTES
            ),
            Err(FormatError::Corrupt { .. })
        ));

        // 7. Skipped TAG_DELTA rows with out-of-range pack_idx/chunk_id deltas are rejected
        //    even on an empty mask (both keep_prefix == 0 exact and keep_prefix > 0 unconditional).
        let mut bad_skip_kp0 = Vec::new();
        bad_skip_kp0.push(0); // has_nulls = 0
        bad_skip_kp0.push(TAG_KEYFRAME);
        bad_skip_kp0.extend_from_slice(&1u16.to_le_bytes());
        bad_skip_kp0.extend_from_slice(&0u16.to_le_bytes());
        bad_skip_kp0.extend_from_slice(&0u32.to_le_bytes());
        bad_skip_kp0.push(TAG_DELTA);
        bad_skip_kp0.push(1);
        bad_skip_kp0.extend_from_slice(&0u16.to_le_bytes()); // keep_prefix = 0
        bad_skip_kp0.extend_from_slice(&1u16.to_le_bytes());
        encode_varint_u64(zigzag_encode_i64(-1), &mut bad_skip_kp0); // negative pack_idx from 0!
        encode_varint_u64(zigzag_encode_i64(0), &mut bad_skip_kp0);
        let empty_2 = Bitmap::new_zeroed(2);
        assert!(matches!(
            decode_payload_refs_selected(&bad_skip_kp0, 2, &empty_2, MAX_BATCH_DECODED_BYTES),
            Err(FormatError::Corrupt { .. })
        ));

        let mut bad_skip_kp1 = Vec::new();
        bad_skip_kp1.push(0); // has_nulls = 0
        bad_skip_kp1.push(TAG_KEYFRAME);
        bad_skip_kp1.extend_from_slice(&1u16.to_le_bytes());
        bad_skip_kp1.extend_from_slice(&0u16.to_le_bytes());
        bad_skip_kp1.extend_from_slice(&0u32.to_le_bytes());
        bad_skip_kp1.push(TAG_DELTA);
        bad_skip_kp1.push(1);
        bad_skip_kp1.extend_from_slice(&1u16.to_le_bytes()); // keep_prefix = 1
        bad_skip_kp1.extend_from_slice(&1u16.to_le_bytes());
        encode_varint_u64(
            zigzag_encode_i64(i64::from(u16::MAX) + 1),
            &mut bad_skip_kp1,
        );
        encode_varint_u64(zigzag_encode_i64(0), &mut bad_skip_kp1);
        assert!(matches!(
            decode_payload_refs_selected(&bad_skip_kp1, 2, &empty_2, MAX_BATCH_DECODED_BYTES),
            Err(FormatError::Corrupt { .. })
        ));
    }

    #[test]
    fn decode_payload_refs_flat_matches_decode_payload_refs_bit_for_bit() {
        let mut rows = Vec::with_capacity(600);
        for i in 0..600usize {
            match i % 7 {
                0 => rows.push(PayloadRefRow::Null),
                1 => rows.push(PayloadRefRow::Inline(
                    format!("inline-row-{i}").into_bytes(),
                )),
                _ => {
                    let base = (i / 10) as u32;
                    let pidx = if i % 3 == 0 { 1u16 } else { 0u16 };
                    let mut chunks = vec![(pidx, base), (pidx, base + 1), (pidx, base + 2)];
                    if i % 5 == 0 {
                        chunks.push((pidx, i as u32));
                    }
                    rows.push(PayloadRefRow::Chunks(chunks));
                }
            }
        }
        let mut encoded = Vec::new();
        encode_payload_refs(&rows, &mut encoded).unwrap();
        let expected = decode_payload_refs(&encoded, rows.len(), MAX_BATCH_DECODED_BYTES).unwrap();
        let flat = decode_payload_refs_flat(&encoded, rows.len(), MAX_BATCH_DECODED_BYTES).unwrap();
        assert_eq!(flat.len(), expected.len());
        assert_eq!(flat.to_rows(), expected);

        // Also test explicit 15-hop TAG_DELTA chain with ring-buffer wraparound (>32 rows) and L0 direct.
        let mut chain_rows = Vec::new();
        let mut cur = vec![(0u16, 10u32), (0, 11)];
        for step in 0..80u32 {
            if step % 15 == 0 {
                cur = vec![(0, 100 + step), (0, 101 + step)];
            } else {
                cur.push((0, 200 + step));
            }
            if step % 9 == 4 {
                chain_rows.push(PayloadRefRow::Null);
            } else if step % 9 == 8 {
                chain_rows.push(PayloadRefRow::Inline(b"tiny".to_vec()));
            } else {
                chain_rows.push(PayloadRefRow::Chunks(cur.clone()));
            }
        }
        let mut chain_enc = Vec::new();
        encode_payload_refs(&chain_rows, &mut chain_enc).unwrap();
        let chain_expected =
            decode_payload_refs(&chain_enc, chain_rows.len(), MAX_BATCH_DECODED_BYTES).unwrap();
        let chain_flat =
            decode_payload_refs_flat(&chain_enc, chain_rows.len(), MAX_BATCH_DECODED_BYTES)
                .unwrap();
        assert_eq!(chain_flat.to_rows(), chain_expected);

        let mut l0_enc = Vec::new();
        encode_payload_refs_l0_direct(&rows, &mut l0_enc).unwrap();
        let l0_expected =
            decode_payload_refs(&l0_enc, rows.len(), MAX_BATCH_DECODED_BYTES).unwrap();
        let l0_flat =
            decode_payload_refs_flat(&l0_enc, rows.len(), MAX_BATCH_DECODED_BYTES).unwrap();
        assert_eq!(l0_flat.to_rows(), l0_expected);

        // Bounds & corruption parity.
        let truncated = &encoded[..encoded.len() - 1];
        assert!(decode_payload_refs_flat(truncated, rows.len(), MAX_BATCH_DECODED_BYTES).is_err());
        let mut trailing = encoded.clone();
        trailing.push(0);
        assert!(decode_payload_refs_flat(&trailing, rows.len(), MAX_BATCH_DECODED_BYTES).is_err());
    }

    #[test]
    fn scan_payload_refs_inline_rejects_multi_chunk_row_without_edge_table() {
        // Keyframe 2-chunk row referencing pack 0 with pack_has_edges[0] == false.
        let kf_rows = vec![PayloadRefRow::Chunks(vec![(0, 0), (0, 1)])];
        let mut kf_enc = Vec::new();
        encode_payload_refs(&kf_rows, &mut kf_enc).unwrap();
        let mask1 = Bitmap::new_ones(1);
        let err = scan_payload_refs_inline_substring(&kf_enc, 1, &mask1, &[4], &[false], |_| false)
            .unwrap_err();
        assert!(matches!(
            err,
            FormatError::Corrupt {
                reason: "multi-chunk row references pack without edge table",
            }
        ));

        // Delta row extending a 1-chunk parent to 2 chunks in pack 0 where !pack_has_edges[0].
        let delta_rows = vec![
            PayloadRefRow::Chunks(vec![(0, 0)]),
            PayloadRefRow::Chunks(vec![(0, 0), (0, 1)]),
        ];
        let mut delta_enc = Vec::new();
        encode_payload_refs(&delta_rows, &mut delta_enc).unwrap();
        let mask2 = Bitmap::new_ones(2);
        let err_delta =
            scan_payload_refs_inline_substring(&delta_enc, 2, &mask2, &[4], &[false], |_| false)
                .unwrap_err();
        assert!(matches!(
            err_delta,
            FormatError::Corrupt {
                reason: "multi-chunk row references pack without edge table",
            }
        ));

        // Single-chunk rows succeed when !pack_has_edges[0].
        let ok_rows = vec![
            PayloadRefRow::Chunks(vec![(0, 0)]),
            PayloadRefRow::Inline(b"hello needle".to_vec()),
        ];
        let mut ok_enc = Vec::new();
        encode_payload_refs(&ok_rows, &mut ok_enc).unwrap();
        let bm = scan_payload_refs_inline_substring(&ok_enc, 2, &mask2, &[4], &[false], |b| {
            b.windows(6).any(|w| w == b"needle")
        })
        .unwrap();
        assert_eq!(bm.iter_ones().collect::<Vec<_>>(), vec![1]);
    }

    #[test]
    fn m7_m19_rejects_mixed_pack_indices_across_all_decoders_and_bad_mask_len() {
        // 1. Keyframe mixing (0, 1) + (1, 2) and (0xFFFF, 0) + (0, 1).
        for pair in [
            ((0u16, 1u32), (1u16, 2u32)),
            ((0xFFFFu16, 0u32), (0u16, 1u32)),
        ] {
            let mut enc = vec![0u8]; // has_nulls = 0
            enc.push(TAG_KEYFRAME);
            enc.extend_from_slice(&2u16.to_le_bytes());
            enc.extend_from_slice(&pair.0.0.to_le_bytes());
            enc.extend_from_slice(&pair.0.1.to_le_bytes());
            enc.extend_from_slice(&pair.1.0.to_le_bytes());
            enc.extend_from_slice(&pair.1.1.to_le_bytes());

            let all_active = Bitmap::new_ones(1);
            let none_active = Bitmap::new_zeroed(1);
            assert!(matches!(
                decode_payload_refs(&enc, 1, MAX_BATCH_DECODED_BYTES),
                Err(FormatError::Corrupt { .. })
            ));
            assert!(matches!(
                decode_payload_refs_flat(&enc, 1, MAX_BATCH_DECODED_BYTES),
                Err(FormatError::Corrupt { .. })
            ));
            assert!(matches!(
                decode_payload_refs_selected(&enc, 1, &all_active, MAX_BATCH_DECODED_BYTES),
                Err(FormatError::Corrupt { .. })
            ));
            assert!(matches!(
                decode_payload_refs_selected(&enc, 1, &none_active, MAX_BATCH_DECODED_BYTES),
                Err(FormatError::Corrupt { .. })
            ));
            assert!(matches!(
                scan_payload_refs_inline_substring(
                    &enc,
                    1,
                    &all_active,
                    &[10, 10],
                    &[true, true],
                    |_| false,
                ),
                Err(FormatError::Corrupt { .. })
            ));
        }

        // 2. Delta with keep_prefix = 1 changing pack_idx (p_delta = +1), both active and skipped.
        let mut enc_delta_kp1 = vec![0u8];
        enc_delta_kp1.push(TAG_KEYFRAME);
        enc_delta_kp1.extend_from_slice(&1u16.to_le_bytes());
        enc_delta_kp1.extend_from_slice(&0u16.to_le_bytes());
        enc_delta_kp1.extend_from_slice(&5u32.to_le_bytes());
        enc_delta_kp1.push(TAG_DELTA);
        enc_delta_kp1.push(1); // back = 1
        enc_delta_kp1.extend_from_slice(&1u16.to_le_bytes()); // keep_prefix = 1
        enc_delta_kp1.extend_from_slice(&1u16.to_le_bytes()); // n_new = 1
        encode_varint_u64(zigzag_encode_i64(1), &mut enc_delta_kp1); // p_delta = +1 -> pack 1
        encode_varint_u64(zigzag_encode_i64(1), &mut enc_delta_kp1);

        let all2 = Bitmap::new_ones(2);
        let none2 = Bitmap::new_zeroed(2);
        assert!(matches!(
            decode_payload_refs(&enc_delta_kp1, 2, MAX_BATCH_DECODED_BYTES),
            Err(FormatError::Corrupt { .. })
        ));
        assert!(matches!(
            decode_payload_refs_flat(&enc_delta_kp1, 2, MAX_BATCH_DECODED_BYTES),
            Err(FormatError::Corrupt { .. })
        ));
        assert!(matches!(
            decode_payload_refs_selected(&enc_delta_kp1, 2, &all2, MAX_BATCH_DECODED_BYTES),
            Err(FormatError::Corrupt { .. })
        ));
        assert!(matches!(
            decode_payload_refs_selected(&enc_delta_kp1, 2, &none2, MAX_BATCH_DECODED_BYTES),
            Err(FormatError::Corrupt { .. })
        ));
        assert!(matches!(
            scan_payload_refs_inline_substring(
                &enc_delta_kp1,
                2,
                &all2,
                &[10, 10],
                &[true, true],
                |_| false,
            ),
            Err(FormatError::Corrupt { .. })
        ));

        // 3. Delta with keep_prefix = 0, n_new = 2 where second entry changes pack_idx.
        let mut enc_delta_kp0 = vec![0u8];
        enc_delta_kp0.push(TAG_KEYFRAME);
        enc_delta_kp0.extend_from_slice(&1u16.to_le_bytes());
        enc_delta_kp0.extend_from_slice(&0u16.to_le_bytes());
        enc_delta_kp0.extend_from_slice(&5u32.to_le_bytes());
        enc_delta_kp0.push(TAG_DELTA);
        enc_delta_kp0.push(1);
        enc_delta_kp0.extend_from_slice(&0u16.to_le_bytes()); // keep_prefix = 0
        enc_delta_kp0.extend_from_slice(&2u16.to_le_bytes()); // n_new = 2
        encode_varint_u64(zigzag_encode_i64(0), &mut enc_delta_kp0); // pack 0
        encode_varint_u64(zigzag_encode_i64(1), &mut enc_delta_kp0);
        encode_varint_u64(zigzag_encode_i64(1), &mut enc_delta_kp0); // pack 1 (mixed!)
        encode_varint_u64(zigzag_encode_i64(1), &mut enc_delta_kp0);

        assert!(matches!(
            decode_payload_refs(&enc_delta_kp0, 2, MAX_BATCH_DECODED_BYTES),
            Err(FormatError::Corrupt { .. })
        ));
        assert!(matches!(
            decode_payload_refs_flat(&enc_delta_kp0, 2, MAX_BATCH_DECODED_BYTES),
            Err(FormatError::Corrupt { .. })
        ));
        assert!(matches!(
            decode_payload_refs_selected(&enc_delta_kp0, 2, &none2, MAX_BATCH_DECODED_BYTES),
            Err(FormatError::Corrupt { .. })
        ));
        assert!(matches!(
            scan_payload_refs_inline_substring(
                &enc_delta_kp0,
                2,
                &all2,
                &[10, 10],
                &[true, true],
                |_| false,
            ),
            Err(FormatError::Corrupt { .. })
        ));

        // 4. m19: mismatched active_mask.len() returns Corrupt.
        let mut valid = Vec::new();
        encode_payload_refs(&[PayloadRefRow::Inline(b"ok".to_vec())], &mut valid).unwrap();
        let wrong_mask = Bitmap::new_ones(2);
        assert!(matches!(
            scan_payload_refs_inline_substring(&valid, 1, &wrong_mask, &[], &[], |_| false),
            Err(FormatError::Corrupt { .. })
        ));
    }

    #[cfg(not(miri))]
    #[test]
    fn subchunked_payload_refs_roundtrip_selected_inline_and_corrupt_guards() {
        // > 1024 rows and >= 64 KiB monolithic PayloadRefs mixing Null, Inline, and Chunks.
        let row_count = 2_400usize;
        let mut rows = Vec::with_capacity(row_count);
        for i in 0..row_count {
            if i % 13 == 0 {
                rows.push(PayloadRefRow::Null);
            } else if i % 3 == 0 {
                let tag = if i == 1_236 { "NEEDLE_HIT" } else { "normal" };
                let payload = format!("inline-msg-{i:04}-{tag}-{}", "x".repeat(96)).into_bytes();
                rows.push(PayloadRefRow::Inline(payload));
            } else {
                let base = (i / 16) as u32 * 4;
                rows.push(PayloadRefRow::Chunks(vec![
                    (0u16, base),
                    (0u16, base + 1),
                    (0u16, base + (i % 16) as u32),
                ]));
            }
        }

        let mut plain_raw = Vec::new();
        encode_payload_refs(&rows, &mut plain_raw).unwrap();
        let encoded = match try_encode_payload_refs_subchunked(&rows, plain_raw).unwrap() {
            EncodedPayloadRefs::Subchunked(b) => b,
            _ => panic!(
                "expected >1024 rows & >=64 KiB mixed PayloadRefs to emit MODE_SUBCHUNKED via try_encode_payload_refs_subchunked"
            ),
        };
        assert!(payload_refs_is_subchunked(&encoded));

        // Non-mixed Chunks + Null rows (>1024 rows & >=64 KiB) still select MODE_SUBCHUNKED adaptively.
        let mut chunks_only = Vec::with_capacity(row_count);
        for i in 0..row_count {
            if i % 13 == 0 {
                chunks_only.push(PayloadRefRow::Null);
            } else {
                let base = (i as u32) * 3;
                chunks_only.push(PayloadRefRow::Chunks(vec![
                    (0u16, base),
                    (0u16, base + 1),
                    (0u16, base + 2),
                    (0u16, base + 3),
                    (0u16, base + 4),
                    (0u16, base + 5),
                ]));
            }
        }
        assert!(matches!(
            encode_payload_refs_adaptive(&chunks_only, WriteProfile::L1Compact, true).unwrap(),
            EncodedPayloadRefs::Subchunked(_)
        ));

        // Full decode parity (`decode_payload_refs` and `decode_payload_refs_flat`).
        let decoded = decode_payload_refs(&encoded, row_count, MAX_BATCH_DECODED_BYTES).unwrap();
        assert_eq!(decoded, rows);
        let flat = decode_payload_refs_flat(&encoded, row_count, MAX_BATCH_DECODED_BYTES).unwrap();
        assert_eq!(flat.to_rows(), rows);

        // Empty selection & single-row point lookup across chunk boundaries.
        let empty = Bitmap::new_zeroed(row_count);
        assert!(
            decode_payload_refs_selected(&encoded, row_count, &empty, MAX_BATCH_DECODED_BYTES)
                .unwrap()
                .is_empty()
        );
        for target in [0usize, 13, 511, 512, 1_236, row_count - 1] {
            let mut m = Bitmap::new_zeroed(row_count);
            let _ = m.set(target, true);
            let sel =
                decode_payload_refs_selected(&encoded, row_count, &m, MAX_BATCH_DECODED_BYTES)
                    .unwrap();
            assert_eq!(sel, vec![(target, rows[target].clone())]);
        }

        // Sparse multi-chunk selection.
        let mut multi = Bitmap::new_zeroed(row_count);
        for idx in [3usize, 515, 1_024, 1_599] {
            let _ = multi.set(idx, true);
        }
        let sel_multi =
            decode_payload_refs_selected(&encoded, row_count, &multi, MAX_BATCH_DECODED_BYTES)
                .unwrap();
        assert_eq!(
            sel_multi,
            vec![
                (3, rows[3].clone()),
                (515, rows[515].clone()),
                (1_024, rows[1_024].clone()),
                (1_599, rows[1_599].clone()),
            ]
        );

        // Inline substring scan on sub-chunked PayloadRefs.
        let all = Bitmap::new_ones(row_count);
        let hits = scan_payload_refs_inline_substring(
            &encoded,
            row_count,
            &all,
            &[10_000],
            &[true],
            |b| b.windows(10).any(|w| w == b"NEEDLE_HIT"),
        )
        .unwrap();
        assert_eq!(hits.iter_ones().collect::<Vec<_>>(), vec![1_236]);

        // Corrupt / DoS guards: truncated, trailing byte, wrong row_count, nested mode=2.
        let mut trailing = encoded.clone();
        trailing.push(0);
        assert!(decode_payload_refs(&trailing, row_count, MAX_BATCH_DECODED_BYTES).is_err());
        assert!(decode_payload_refs(&encoded[..6], row_count, MAX_BATCH_DECODED_BYTES).is_err());
        assert!(decode_payload_refs(&encoded, row_count - 600, MAX_BATCH_DECODED_BYTES).is_err());

        // Nested mode=2 inside uncompressed sub-chunk must be rejected.
        let mut nested = vec![PAYLOAD_REFS_MODE_SUBCHUNKED];
        nested.extend_from_slice(&1u32.to_le_bytes()); // chunk_count = 1
        nested.extend_from_slice(&1u16.to_le_bytes()); // rows_per_chunk = 1
        nested.push(Codec::None as u8);
        nested.extend_from_slice(&1u32.to_le_bytes());
        nested.extend_from_slice(&1u32.to_le_bytes());
        nested.push(PAYLOAD_REFS_MODE_SUBCHUNKED);
        assert!(decode_payload_refs(&nested, 1, MAX_BATCH_DECODED_BYTES).is_err());
        assert!(decode_payload_refs_flat(&nested, 1, MAX_BATCH_DECODED_BYTES).is_err());
    }

    #[cfg(not(miri))]
    #[test]
    fn payload_refs_split_inline_roundtrip_partial_prefix_scan_and_corruption() {
        use crate::format::{BLOCK_FLAG_HAS_NULLS, write_framed_block};

        for &row_count in &[64usize, 1_500usize] {
            let mut rows = Vec::with_capacity(row_count);
            for i in 0..row_count {
                if i % 11 == 0 {
                    rows.push(PayloadRefRow::Null);
                } else if i % 3 == 0 {
                    let tag = if i == 12 || i == 1_236 {
                        "NEEDLE_HIT"
                    } else {
                        "normal"
                    };
                    let msg = format!("inline-{i:04}-{tag}-{}", "a".repeat(80)).into_bytes();
                    rows.push(PayloadRefRow::Inline(msg));
                } else {
                    let base = (i / 8) as u32 * 4;
                    rows.push(PayloadRefRow::Chunks(vec![
                        (0u16, base),
                        (0u16, base + 1),
                        (0u16, base + (i % 8) as u32),
                    ]));
                }
            }

            let EncodedPayloadRefs::SplitInline {
                body,
                inline_prefix_len,
                uncompressed_len,
            } = encode_payload_refs_adaptive(&rows, WriteProfile::L1Compact, true).unwrap()
            else {
                panic!("expected SplitInline for row_count={row_count}");
            };
            assert!(uncompressed_len > 0);
            assert_eq!(body[0], PAYLOAD_REFS_MODE_SPLIT_INLINE);
            if row_count > usize::from(PAYLOAD_REFS_SUBCHUNK_ROWS) {
                assert_eq!(body[2], SPLIT_INLINE_REFS_CODEC_SUBCHUNKED);
            }

            // 1. Full decode parity (`decode_payload_refs` and `decode_payload_refs_flat`).
            let dec = decode_payload_refs(&body, row_count, MAX_BATCH_DECODED_BYTES).unwrap();
            assert_eq!(dec, rows);
            let flat = decode_payload_refs_flat(&body, row_count, MAX_BATCH_DECODED_BYTES).unwrap();
            assert_eq!(flat.to_rows(), rows);

            // 2. Selected decode: empty, inline-only, external-only, and mixed across subchunks.
            let empty = Bitmap::new_zeroed(row_count);
            assert!(
                decode_payload_refs_selected(&body, row_count, &empty, MAX_BATCH_DECODED_BYTES)
                    .unwrap()
                    .is_empty()
            );
            let inline_idx = (0..row_count)
                .find(|&r| matches!(rows[r], PayloadRefRow::Inline(_)))
                .unwrap();
            let ext_idx = (0..row_count)
                .find(|&r| matches!(rows[r], PayloadRefRow::Chunks(_)))
                .unwrap();
            for target in [inline_idx, ext_idx, row_count - 1] {
                let mut m = Bitmap::new_zeroed(row_count);
                let _ = m.set(target, true);
                let sel =
                    decode_payload_refs_selected(&body, row_count, &m, MAX_BATCH_DECODED_BYTES)
                        .unwrap();
                assert_eq!(sel, vec![(target, rows[target].clone())]);
            }

            // 3. Full-block inline scan, unframed body scan, and framed partial-prefix scan parity.
            let all = Bitmap::new_ones(row_count);
            let expected_hits: Vec<usize> = rows
                .iter()
                .enumerate()
                .filter_map(|(r, row)| match row {
                    PayloadRefRow::Inline(b) if b.windows(10).any(|w| w == b"NEEDLE_HIT") => {
                        Some(r)
                    }
                    _ => None,
                })
                .collect();
            let hits_full = scan_payload_refs_inline_substring(
                &body,
                row_count,
                &all,
                &[10_000],
                &[true],
                |b| b.windows(10).any(|w| w == b"NEEDLE_HIT"),
            )
            .unwrap();
            assert_eq!(hits_full.iter_ones().collect::<Vec<_>>(), expected_hits);

            let hits_body = scan_split_inline_body_substring(
                &body,
                row_count,
                &all,
                &[10_000],
                &[true],
                Some(inline_prefix_len as usize - BLOCK_FRAME_HEADER_LEN),
                |b| b.windows(10).any(|w| w == b"NEEDLE_HIT"),
            )
            .unwrap();
            assert_eq!(hits_body.iter_ones().collect::<Vec<_>>(), expected_hits);
            assert!(matches!(
                scan_split_inline_body_substring(
                    &body,
                    row_count,
                    &all,
                    &[10_000],
                    &[true],
                    Some(inline_prefix_len as usize - BLOCK_FRAME_HEADER_LEN + 1),
                    |_| false,
                ),
                Err(FormatError::Corrupt {
                    reason: "split-inline prefix_len does not match BlockEntry"
                })
            ));

            let mut framed = Vec::new();
            let info =
                write_framed_block(Encoding::PayloadRefs, &body, Codec::None, 1, &mut framed)
                    .unwrap();
            let mut min_inline = [0u8; 16];
            min_inline[0..4].copy_from_slice(&inline_prefix_len.to_le_bytes());
            let blk = BlockEntry {
                first_row: 0,
                row_count: row_count as u16,
                null_count: rows
                    .iter()
                    .filter(|r| matches!(r, PayloadRefRow::Null))
                    .count() as u16,
                offset: 0,
                stored_len: info.stored_len,
                raw_len: info.raw_len,
                encoding: Encoding::PayloadRefs,
                codec: info.codec,
                block_flags: BLOCK_FLAG_HAS_NULLS,
                min_inline_len: 0,
                max_inline_len: 0,
                ext_flags: 0,
                reserved: [0; 2],
                min_inline,
                max_inline: [0; 16],
            };
            assert_eq!(
                blk.payload_split_inline_prefix_len().unwrap(),
                Some(inline_prefix_len)
            );
            let framed_prefix = &framed[..inline_prefix_len as usize];
            let hits_prefix = scan_split_inline_prefix_substring(
                framed_prefix,
                &blk,
                row_count,
                &all,
                &[10_000],
                &[true],
                |b| b.windows(10).any(|w| w == b"NEEDLE_HIT"),
            )
            .unwrap();
            assert_eq!(hits_prefix.iter_ones().collect::<Vec<_>>(), expected_hits);

            // Option B fast-path pack_bounds rejection without touching refs_stream:
            // out-of-bounds pack_idx, out-of-bounds max_chunk_id, multi-chunk on !pack_has_edges.
            assert!(matches!(
                scan_split_inline_prefix_substring(
                    framed_prefix,
                    &blk,
                    row_count,
                    &all,
                    &[],
                    &[],
                    |_| false
                ),
                Err(FormatError::Corrupt {
                    reason: "payload ref pack_idx out of bounds"
                })
            ));
            assert!(matches!(
                scan_split_inline_prefix_substring(
                    framed_prefix,
                    &blk,
                    row_count,
                    &all,
                    &[1],
                    &[true],
                    |_| false
                ),
                Err(FormatError::Corrupt {
                    reason: "payload ref chunk_id out of pack bounds"
                })
            ));
            assert!(matches!(
                scan_split_inline_prefix_substring(
                    framed_prefix,
                    &blk,
                    row_count,
                    &all,
                    &[10_000],
                    &[false],
                    |_| false
                ),
                Err(FormatError::Corrupt {
                    reason: "multi-chunk row references pack without edge table"
                })
            ));

            // 4. Corrupt inline_crc32c & corrupt SB header guards.
            let mut bad_crc = framed_prefix.to_vec();
            bad_crc[inline_prefix_len as usize - 1] ^= 0x01;
            assert!(matches!(
                scan_split_inline_prefix_substring(
                    &bad_crc,
                    &blk,
                    row_count,
                    &all,
                    &[10_000],
                    &[true],
                    |_| false
                ),
                Err(FormatError::ChecksumMismatch { .. })
            ));
            let mut bad_magic = framed_prefix.to_vec();
            bad_magic[0] = b'X';
            assert!(matches!(
                scan_split_inline_prefix_substring(
                    &bad_magic,
                    &blk,
                    row_count,
                    &all,
                    &[10_000],
                    &[true],
                    |_| false
                ),
                Err(FormatError::Corrupt { .. })
            ));
            let mut bad_raw_len = framed_prefix.to_vec();
            bad_raw_len[4] ^= 0x01;
            assert!(matches!(
                scan_split_inline_prefix_substring(
                    &bad_raw_len,
                    &blk,
                    row_count,
                    &all,
                    &[10_000],
                    &[true],
                    |_| false
                ),
                Err(FormatError::Corrupt { .. })
            ));
        }

        // 5. TAG_SPLIT_INLINE outside SplitInline & TAG_INLINE inside SplitInline & missing multi-chunk flag.
        let outside_tag = vec![0u8, TAG_SPLIT_INLINE];
        let m1 = Bitmap::new_ones(1);
        assert!(decode_payload_refs(&outside_tag, 1, MAX_BATCH_DECODED_BYTES).is_err());
        assert!(decode_payload_refs_flat(&outside_tag, 1, MAX_BATCH_DECODED_BYTES).is_err());
        assert!(
            decode_payload_refs_selected(&outside_tag, 1, &m1, MAX_BATCH_DECODED_BYTES).is_err()
        );
        assert!(
            scan_payload_refs_inline_substring(&outside_tag, 1, &m1, &[], &[], |_| false).is_err()
        );

        // Craft minimal SplitInline with TAG_INLINE in refs_stream -> rejected across all 4 entry points.
        let mut inline_raw = Vec::new();
        inline_raw.extend_from_slice(&1u32.to_le_bytes());
        inline_raw.extend_from_slice(&0u16.to_le_bytes());
        inline_raw.extend_from_slice(&2u16.to_le_bytes());
        inline_raw.extend_from_slice(b"hi");
        let refs_with_tag_inline = vec![
            0u8,
            TAG_INLINE,
            2,
            0,
            b'h',
            b'i',
            TAG_KEYFRAME,
            1,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
        ];
        let mut bad_body = vec![
            PAYLOAD_REFS_MODE_SPLIT_INLINE,
            Codec::None as u8,
            Codec::None as u8,
            1u8, // pack_bound_count
        ];
        bad_body.extend_from_slice(&0u16.to_le_bytes());
        bad_body.extend_from_slice(&(inline_raw.len() as u32).to_le_bytes());
        bad_body.extend_from_slice(&(inline_raw.len() as u32).to_le_bytes());
        bad_body.extend_from_slice(&0u16.to_le_bytes());
        bad_body.extend_from_slice(&0u32.to_le_bytes());
        bad_body.push(0u8);
        bad_body.extend_from_slice(&inline_raw);
        let crc = crc32c::crc32c(&bad_body);
        bad_body.extend_from_slice(&crc.to_le_bytes());
        bad_body.extend_from_slice(&(refs_with_tag_inline.len() as u32).to_le_bytes());
        bad_body.extend_from_slice(&refs_with_tag_inline);
        let m2 = Bitmap::new_ones(2);
        assert!(decode_payload_refs(&bad_body, 2, MAX_BATCH_DECODED_BYTES).is_err());
        assert!(decode_payload_refs_flat(&bad_body, 2, MAX_BATCH_DECODED_BYTES).is_err());
        assert!(decode_payload_refs_selected(&bad_body, 2, &m2, MAX_BATCH_DECODED_BYTES).is_err());
        assert!(
            scan_payload_refs_inline_substring(&bad_body, 2, &m2, &[10], &[true], |_| false)
                .is_err()
        );

        let recompute_crc = |buf: &mut Vec<u8>| {
            let pb = usize::from(buf[3]);
            let il = u32::from_le_bytes([buf[10], buf[11], buf[12], buf[13]]) as usize;
            let crc_off = SPLIT_INLINE_HEADER_LEN + pb * SPLIT_INLINE_PACK_BOUND_LEN + il;
            let new_crc = crc32c::crc32c(&buf[..crc_off]);
            buf[crc_off..crc_off + 4].copy_from_slice(&new_crc.to_le_bytes());
        };

        // Missing SPLIT_INLINE_FLAG_HAS_MULTI_CHUNK on a 2-chunk row -> rejected.
        let mut no_flag_rows = vec![
            PayloadRefRow::Inline(b"hello".to_vec()),
            PayloadRefRow::Chunks(vec![(0, 1), (0, 2)]),
        ];
        let EncodedPayloadRefs::SplitInline { mut body, .. } =
            encode_payload_refs_adaptive(&no_flag_rows, WriteProfile::L1Compact, true).unwrap()
        else {
            panic!("expected SplitInline");
        };
        assert_ne!(
            u16::from_le_bytes([body[4], body[5]]) & SPLIT_INLINE_FLAG_HAS_MULTI_CHUNK,
            0
        );
        body[4] = 0;
        body[5] = 0;
        recompute_crc(&mut body);
        assert!(decode_payload_refs(&body, 2, MAX_BATCH_DECODED_BYTES).is_err());
        assert!(decode_payload_refs_flat(&body, 2, MAX_BATCH_DECODED_BYTES).is_err());
        assert!(
            scan_payload_refs_inline_substring(&body, 2, &m2, &[10], &[true], |_| false).is_err()
        );

        // Forged pack_bounds (max_chunk_id too small OR pack_flags missing MULTI_CHUNK) -> rejected in all full decoders.
        let EncodedPayloadRefs::SplitInline {
            body: forged_base, ..
        } = encode_payload_refs_adaptive(&no_flag_rows, WriteProfile::L1Compact, true).unwrap()
        else {
            panic!("expected SplitInline");
        };
        let mut forged_max_cid = forged_base.clone();
        // Overwrite max_chunk_id (bytes 16..20) with 0 when actual row references chunk_id = 2.
        forged_max_cid[16..20].copy_from_slice(&0u32.to_le_bytes());
        recompute_crc(&mut forged_max_cid);
        assert!(decode_payload_refs(&forged_max_cid, 2, MAX_BATCH_DECODED_BYTES).is_err());
        assert!(decode_payload_refs_flat(&forged_max_cid, 2, MAX_BATCH_DECODED_BYTES).is_err());
        assert!(
            scan_payload_refs_inline_substring(&forged_max_cid, 2, &m2, &[10], &[true], |_| false)
                .is_err()
        );

        let mut forged_pack_flag = forged_base.clone();
        // Clear pack_flags bit 0 (byte 20) while leaving block flags intact.
        forged_pack_flag[20] = 0;
        recompute_crc(&mut forged_pack_flag);
        assert!(decode_payload_refs(&forged_pack_flag, 2, MAX_BATCH_DECODED_BYTES).is_err());
        assert!(decode_payload_refs_flat(&forged_pack_flag, 2, MAX_BATCH_DECODED_BYTES).is_err());
        assert!(
            scan_payload_refs_inline_substring(&forged_pack_flag, 2, &m2, &[10], &[true], |_| {
                false
            })
            .is_err()
        );

        let mut bad_pack_flag_bits = forged_base;
        bad_pack_flag_bits[20] = 0x02;
        recompute_crc(&mut bad_pack_flag_bits);
        assert!(parse_split_inline_prefix(&bad_pack_flag_bits).is_err());

        // 6. TAG_SPLIT_INLINE delta-history parity: Chunks(0), Inline(1), Chunks(2, delta back=2 to row 0)
        //    must roundtrip identically, while delta back=1 to Inline(1) must be rejected.
        no_flag_rows = vec![
            PayloadRefRow::Chunks(vec![(0, 10), (0, 11), (0, 12)]),
            PayloadRefRow::Inline(b"mid".to_vec()),
            PayloadRefRow::Chunks(vec![(0, 10), (0, 11), (0, 12), (0, 13)]),
        ];
        let EncodedPayloadRefs::SplitInline {
            body: hist_body, ..
        } = encode_payload_refs_adaptive(&no_flag_rows, WriteProfile::L1Compact, true).unwrap()
        else {
            panic!("expected SplitInline for history parity");
        };
        assert_eq!(
            decode_payload_refs(&hist_body, 3, MAX_BATCH_DECODED_BYTES).unwrap(),
            no_flag_rows
        );
        assert_eq!(
            decode_payload_refs_flat(&hist_body, 3, MAX_BATCH_DECODED_BYTES)
                .unwrap()
                .to_rows(),
            no_flag_rows
        );

        // 7. Major 1: decode_payload_refs_selected with Bitmap::new_ones(row_count) rejects
        //    SplitInline blocks with orphan unreferenced inline entries (both partial & 0-consumed,
        //    and both Monolithic & Subchunked).
        let build_split_inline_body = |inline_entries: &[(u16, &[u8])],
                                       refs_per_row: &[&[u8]],
                                       subchunked: bool|
         -> Vec<u8> {
            let mut inline_raw = Vec::new();
            inline_raw.extend_from_slice(&(inline_entries.len() as u32).to_le_bytes());
            for &(row_idx, bytes) in inline_entries {
                inline_raw.extend_from_slice(&row_idx.to_le_bytes());
                inline_raw.extend_from_slice(&(bytes.len() as u16).to_le_bytes());
                inline_raw.extend_from_slice(bytes);
            }
            let mut body = vec![
                PAYLOAD_REFS_MODE_SPLIT_INLINE,
                Codec::None as u8,
                if subchunked {
                    SPLIT_INLINE_REFS_CODEC_SUBCHUNKED
                } else {
                    Codec::None as u8
                },
                1u8, // pack_bound_count
            ];
            body.extend_from_slice(&0u16.to_le_bytes());
            body.extend_from_slice(&(inline_raw.len() as u32).to_le_bytes());
            body.extend_from_slice(&(inline_raw.len() as u32).to_le_bytes());
            body.extend_from_slice(&0u16.to_le_bytes());
            body.extend_from_slice(&0u32.to_le_bytes());
            body.push(0u8);
            body.extend_from_slice(&inline_raw);
            let crc = crc32c::crc32c(&body);
            body.extend_from_slice(&crc.to_le_bytes());
            if subchunked {
                body.extend_from_slice(&0u32.to_le_bytes());
                body.push(PAYLOAD_REFS_MODE_SUBCHUNKED);
                body.extend_from_slice(&(refs_per_row.len() as u32).to_le_bytes()); // chunk_count
                body.extend_from_slice(&1u16.to_le_bytes()); // rows_per_chunk = 1
                let mut sub_payloads = Vec::new();
                for row_wire in refs_per_row {
                    let mut chunk = Vec::with_capacity(1 + row_wire.len());
                    chunk.push(0u8); // has_nulls = 0
                    chunk.extend_from_slice(row_wire);
                    body.push(Codec::None as u8);
                    body.extend_from_slice(&(chunk.len() as u32).to_le_bytes());
                    body.extend_from_slice(&(chunk.len() as u32).to_le_bytes());
                    sub_payloads.extend_from_slice(&chunk);
                }
                body.extend_from_slice(&sub_payloads);
            } else {
                let mut refs_raw = vec![0u8];
                for row_wire in refs_per_row {
                    refs_raw.extend_from_slice(row_wire);
                }
                body.extend_from_slice(&(refs_raw.len() as u32).to_le_bytes());
                body.extend_from_slice(&refs_raw);
            }
            body
        };

        // Case A: 2 rows, inline_stream has 2 entries (rows 0 and 1), refs_stream uses only 1 TAG_SPLIT_INLINE.
        let row_split = [TAG_SPLIT_INLINE];
        let mut row_kf = vec![TAG_KEYFRAME];
        row_kf.extend_from_slice(&1u16.to_le_bytes());
        row_kf.extend_from_slice(&0u16.to_le_bytes());
        row_kf.extend_from_slice(&0u32.to_le_bytes());
        for sub in [false, true] {
            let orphan_body = build_split_inline_body(
                &[(0, b"used"), (1, b"orphan")],
                &[&row_split, &row_kf],
                sub,
            );
            assert!(matches!(
                decode_payload_refs_selected(
                    &orphan_body,
                    2,
                    &Bitmap::new_ones(2),
                    MAX_BATCH_DECODED_BYTES,
                ),
                Err(FormatError::Corrupt {
                    reason: "split-inline unreferenced inline entries"
                })
            ));
        }

        // Case B: 1 row, inline_stream has 1 entry, refs_stream has 0 TAG_SPLIT_INLINE rows (total_consumed == 0).
        for sub in [false, true] {
            let zero_consumed_body =
                build_split_inline_body(&[(0, b"unreferenced")], &[&row_kf], sub);
            assert!(matches!(
                decode_payload_refs_selected(
                    &zero_consumed_body,
                    1,
                    &Bitmap::new_ones(1),
                    MAX_BATCH_DECODED_BYTES,
                ),
                Err(FormatError::Corrupt {
                    reason: "split-inline unreferenced inline entries"
                })
            ));
        }

        // 8. Minor 3: partial mask selecting only Chunks rows (even when >= row_count / 8)
        //    must NOT eagerly decompress SplitInline's inline_stream.
        let mut partial_refs = vec![0u8]; // has_nulls = 0
        for r in 0..8usize {
            if r == 7 {
                partial_refs.push(TAG_SPLIT_INLINE);
            } else {
                partial_refs.push(TAG_KEYFRAME);
                partial_refs.extend_from_slice(&1u16.to_le_bytes());
                partial_refs.extend_from_slice(&0u16.to_le_bytes());
                partial_refs.extend_from_slice(&0u32.to_le_bytes());
            }
        }
        // Build SplitInline with Codec::Lz4 and deliberately invalid LZ4 bytes (with valid CRC)
        // so any attempt to decompress inline_stream fails immediately.
        let invalid_lz4 = [0xFFu8; 8];
        let mut lazy_body = vec![
            PAYLOAD_REFS_MODE_SPLIT_INLINE,
            Codec::Lz4 as u8,
            Codec::None as u8,
            1u8,
        ];
        lazy_body.extend_from_slice(&0u16.to_le_bytes());
        lazy_body.extend_from_slice(&64u32.to_le_bytes()); // inline_raw_len
        lazy_body.extend_from_slice(&(invalid_lz4.len() as u32).to_le_bytes());
        lazy_body.extend_from_slice(&0u16.to_le_bytes());
        lazy_body.extend_from_slice(&0u32.to_le_bytes());
        lazy_body.push(0u8);
        lazy_body.extend_from_slice(&invalid_lz4);
        let lazy_crc = crc32c::crc32c(&lazy_body);
        lazy_body.extend_from_slice(&lazy_crc.to_le_bytes());
        lazy_body.extend_from_slice(&(partial_refs.len() as u32).to_le_bytes());
        lazy_body.extend_from_slice(&partial_refs);

        let mut mask_chunks_only = Bitmap::new_zeroed(8);
        for r in 0..7 {
            let _ = mask_chunks_only.set(r, true);
        }
        let selected_chunks =
            decode_payload_refs_selected(&lazy_body, 8, &mask_chunks_only, MAX_BATCH_DECODED_BYTES)
                .unwrap();
        assert_eq!(selected_chunks.len(), 7);
        for (idx, (r, row)) in selected_chunks.into_iter().enumerate() {
            assert_eq!(r, idx);
            assert_eq!(row, PayloadRefRow::Chunks(vec![(0, 0)]));
        }
    }
}
