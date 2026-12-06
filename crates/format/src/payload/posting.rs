//! `PB02` bucketed trigram posting index codec, lock-free 1024-shard builder,
//! lazy per-key reader/lookup, and direct 64-bit word intersection/union.

use std::cmp::Ordering;
use std::fmt;
#[cfg(feature = "write")]
use std::sync::Arc;

use crate::FormatError;
#[cfg(feature = "write")]
use crate::format::MAX_POSTING_BUCKETS;
#[cfg(feature = "write")]
use crate::format::MAX_POSTING_INDEX_BYTES;
#[cfg(feature = "write")]
use crate::format::compress_guarded;
use crate::format::{
    Codec, MAX_POSTING_BUCKET_RAW_BYTES, MAX_POSTING_BUCKET_STORED_BYTES, POSTING_BUCKET_MAGIC,
    decompress_checked,
};
#[cfg(feature = "write")]
use crate::parallel::parallel_map_in_order_static;
#[cfg(feature = "write")]
use crate::simd::trigram::TrigramBloom;
#[cfg(feature = "write")]
use crate::simd::trigram::ascii_lowercase_fold_ks_into;
#[cfg(feature = "write")]
use crate::simd::trigram::ascii_lowercase_into;
#[cfg(feature = "write")]
use crate::simd::trigram::contains_kelvin_or_long_s;
use crate::simd::trigram::trigram_hash_key;
#[cfg(feature = "write")]
use crate::simd::trigram::trigram_key_u24;

pub(crate) const PB02_HEADER_LEN: usize = 12;
pub(crate) const PB02_FLAG_ZSTD: u16 = 0x0001;
pub(crate) const PB02_TAG_ALL: u8 = 0;
pub(crate) const PB02_TAG_UNIT_DELTA: u8 = 1;
pub(crate) const PB02_TAG_UNIT_BITSET: u8 = 2;
pub(crate) const PB02_TAG_FRAME_DELTA: u8 = 3;
pub(crate) const PB02_TAG_FRAME_BITSET: u8 = 4;
#[cfg(feature = "write")]
pub(crate) const PB02_ZSTD_LEVEL: i32 = 1;
pub(crate) const MAX_PB02_ENTRY_COUNT: usize = 1_048_576;
pub(crate) const BLOCK16_SHIFT: u32 = 4;
pub(crate) const FRAME16_CAP_BYTES: usize = 16 * 1024;
pub(crate) const FRAME32_CAP_BYTES: usize = 32 * 1024;
pub(crate) const FRAME64_CAP_BYTES: usize = 64 * 1024;
/// Maximum auto-selected PB02 bucket count (wire decoder still accepts up to `MAX_POSTING_BUCKETS = 1024`).
/// Keeping auto-buckets `<= 128` improves Zstd compression per bucket and coalesces 8 trigram probes
/// into 1–2 S3 GETs instead of 8–10 scattered micro-GETs.
#[cfg(feature = "write")]
const MAX_AUTO_POSTING_BUCKETS: usize = 128;
#[cfg(feature = "write")]
pub(crate) const HIGH_DENSITY_FRAME_TRIGRAMS: usize = 4_200;
/// Minimum matching ID count before promoting a posting ID list to a bitset.
pub(crate) const BITSET_PROMOTE_MIN_IDS: usize = 16;
/// Maximum unit/frame count for promoting a posting ID list to a 256 KiB bitset.
pub(crate) const MAX_FILTER_BITSET_UNITS: u32 = 2_097_152;

/// Posting-list unit granularity stored in a `.ctpk` pack's `TS03` + `PB02` index.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum PackPostingGranularity {
    /// One posting unit per pack frame (`unit_id = frame_id`).
    #[default]
    Frame = 0,
    /// One posting unit per chunk (`unit_id = chunk_id`).
    Chunk = 1,
    /// One posting unit per 16-chunk mini-block (`unit_id = chunk_id >> 4`).
    Block16 = 2,
    /// Frequency-tiered chunk-level for rare trigrams, frame-level for warmer trigrams.
    Hybrid = 3,
}

impl PackPostingGranularity {
    /// Decodes a wire `u8` granularity tag.
    pub const fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Frame),
            1 => Some(Self::Chunk),
            2 => Some(Self::Block16),
            3 => Some(Self::Hybrid),
            _ => None,
        }
    }

    /// Returns the canonical lowercase label for this granularity.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Frame => "frame",
            Self::Chunk => "chunk",
            Self::Block16 => "block16",
            Self::Hybrid => "hybrid",
        }
    }

    /// Pure parser (unit-testable without unsafe `std::env::set_var` under Rust 2024).
    /// Returns `(granularity, max_frame_raw_bytes_cap, canonical_label)`.
    /// Defaults to `frame16` (16 KiB cap); `adaptive` (`16–64 KiB`) and `adaptive32` (`16–32 KiB`)
    /// remain opt-in modes.
    pub fn parse_mode(raw: &str) -> (Self, Option<usize>, &'static str) {
        match raw.trim().to_ascii_lowercase().as_str() {
            "frame16" | "" => (Self::Frame, Some(FRAME16_CAP_BYTES), "frame16"),
            "adaptive" => (Self::Frame, None, "adaptive"),
            "adaptive32" => (Self::Frame, Some(FRAME32_CAP_BYTES), "adaptive32"),
            "frame" => (Self::Frame, None, "frame"),
            "frame32" => (Self::Frame, Some(FRAME32_CAP_BYTES), "frame32"),
            "frame64" => (Self::Frame, Some(FRAME64_CAP_BYTES), "frame64"),
            "block16" => (Self::Block16, None, "block16"),
            "block16_16" => (Self::Block16, Some(FRAME16_CAP_BYTES), "block16_16"),
            "hybrid" => (Self::Hybrid, None, "hybrid"),
            "chunk" => (Self::Chunk, None, "chunk"),
            "chunk16" => (Self::Chunk, Some(FRAME16_CAP_BYTES), "chunk16"),
            _ => (Self::Frame, Some(FRAME16_CAP_BYTES), "frame16"),
        }
    }

    /// Reads the posting granularity configured by `CETRA_PACK_POSTING_MODE`.
    pub fn from_env() -> Self {
        Self::mode_from_env().0
    }

    /// Reads `(granularity, max_frame_raw_bytes_cap)` from `CETRA_PACK_POSTING_MODE`.
    pub fn mode_from_env() -> (Self, Option<usize>) {
        match std::env::var("CETRA_PACK_POSTING_MODE") {
            Ok(v) => {
                let (g, cap, _) = Self::parse_mode(&v);
                (g, cap)
            }
            Err(_) => (Self::Frame, Some(FRAME16_CAP_BYTES)),
        }
    }

    /// Returns the canonical mode label configured by `CETRA_PACK_POSTING_MODE`.
    pub fn env_mode_label() -> &'static str {
        match std::env::var("CETRA_PACK_POSTING_MODE") {
            Ok(v) => Self::parse_mode(&v).2,
            Err(_) => "frame16",
        }
    }
}

/// Metadata parsed from `TS03` describing the `PB02` posting buckets.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PostingIndexMeta {
    pub(crate) granularity: PackPostingGranularity,
    pub(crate) unit_count: u32,
    pub(crate) num_buckets: u16,
    pub(crate) bucket_offsets: Vec<u32>,
}

/// Zero-copy reference to a single key's posting entry inside a decoded [`PostingBucket`].
#[derive(Clone, Copy)]
pub(crate) enum PostingEntryRef<'a> {
    All,
    UnitDelta(&'a [u8]),
    UnitBitset(&'a [u8]),
    FrameDelta(&'a [u8]),
    FrameBitset(&'a [u8]),
}

impl fmt::Debug for PostingEntryRef<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::All => f.write_str("All"),
            Self::UnitDelta(s) => f.debug_tuple("UnitDelta").field(&s.len()).finish(),
            Self::UnitBitset(s) => f.debug_tuple("UnitBitset").field(&s.len()).finish(),
            Self::FrameDelta(s) => f.debug_tuple("FrameDelta").field(&s.len()).finish(),
            Self::FrameBitset(s) => f.debug_tuple("FrameBitset").field(&s.len()).finish(),
        }
    }
}

/// Decoded `PB02` posting bucket holding sorted 24-bit keys, byte offsets, and lazy payloads.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct PostingBucket {
    keys: Vec<u32>,
    offsets: Vec<u32>,
    payload: Vec<u8>,
}

impl fmt::Debug for PostingBucket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PostingBucket")
            .field("entry_count", &self.keys.len())
            .field("payload_bytes", &self.payload.len())
            .finish()
    }
}

impl PostingBucket {
    /// Returns an empty bucket corresponding to a 0-byte bucket slice on disk.
    pub(crate) fn empty() -> Self {
        Self {
            keys: Vec::new(),
            offsets: Vec::new(),
            payload: Vec::new(),
        }
    }

    /// Approximate heap memory held by this cached bucket.
    pub(crate) fn memory_bytes(&self) -> usize {
        self.keys.capacity() * size_of::<u32>()
            + self.offsets.capacity() * size_of::<u32>()
            + self.payload.capacity()
    }

    /// Decodes a `PB02` bucket without eagerly decoding per-key varint posting lists.
    pub(crate) fn decode(bytes: &[u8]) -> Result<Self, FormatError> {
        if bytes.is_empty() {
            return Ok(Self::empty());
        }
        if bytes.len() < PB02_HEADER_LEN + 4 {
            return Err(FormatError::Corrupt {
                reason: "truncated pb02 posting bucket",
            });
        }
        if bytes.len() > MAX_POSTING_BUCKET_STORED_BYTES {
            return Err(FormatError::BoundsExceeded {
                reason: "pb02 posting bucket exceeds MAX_POSTING_BUCKET_STORED_BYTES",
            });
        }
        if bytes[0..4] != POSTING_BUCKET_MAGIC {
            return Err(FormatError::Corrupt {
                reason: "invalid pb02 posting bucket magic",
            });
        }
        let crc_start = bytes.len() - 4;
        let expected_crc = u32::from_le_bytes([
            bytes[crc_start],
            bytes[crc_start + 1],
            bytes[crc_start + 2],
            bytes[crc_start + 3],
        ]);
        let actual_crc = crc32c::crc32c(&bytes[..crc_start]);
        if expected_crc != actual_crc {
            return Err(FormatError::ChecksumMismatch {
                context: "pb02 posting bucket",
            });
        }

        let flags = u16::from_le_bytes([bytes[4], bytes[5]]);
        let reserved = u16::from_le_bytes([bytes[6], bytes[7]]);
        if reserved != 0 {
            return Err(FormatError::Corrupt {
                reason: "non-zero reserved bytes in pb02 posting bucket",
            });
        }
        if (flags & !PB02_FLAG_ZSTD) != 0 {
            return Err(FormatError::Corrupt {
                reason: "unknown pb02 posting bucket flags",
            });
        }

        let raw_body_len = u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]) as usize;
        if raw_body_len > MAX_POSTING_BUCKET_RAW_BYTES {
            return Err(FormatError::BoundsExceeded {
                reason: "pb02 raw_body_len exceeds MAX_POSTING_BUCKET_RAW_BYTES",
            });
        }

        let stored_body = &bytes[PB02_HEADER_LEN..crc_start];
        let codec = if (flags & PB02_FLAG_ZSTD) != 0 {
            Codec::Zstd
        } else {
            Codec::None
        };
        let decompressed;
        let body: &[u8] = if codec == Codec::None {
            if stored_body.len() != raw_body_len {
                return Err(FormatError::Corrupt {
                    reason: "uncompressed pb02 body length mismatch",
                });
            }
            stored_body
        } else {
            decompressed = decompress_checked(
                stored_body,
                codec,
                raw_body_len,
                MAX_POSTING_BUCKET_RAW_BYTES,
            )?;
            &decompressed
        };

        if body.len() < 4 {
            return Err(FormatError::Corrupt {
                reason: "truncated pb02 posting bucket body",
            });
        }
        let entry_count = u32::from_le_bytes([body[0], body[1], body[2], body[3]]) as usize;
        if entry_count == 0 {
            return Err(FormatError::Corrupt {
                reason: "pb02 posting bucket has zero entries",
            });
        }
        if entry_count > MAX_PB02_ENTRY_COUNT {
            return Err(FormatError::BoundsExceeded {
                reason: "pb02 entry_count exceeds MAX_PB02_ENTRY_COUNT",
            });
        }
        let keys_bytes = entry_count * 4;
        let offsets_bytes = (entry_count + 1) * 4;
        let dir_end = 4 + keys_bytes + offsets_bytes;
        if body.len() < dir_end + entry_count {
            return Err(FormatError::Corrupt {
                reason: "truncated pb02 posting bucket directory",
            });
        }

        let mut keys = Vec::with_capacity(entry_count);
        let mut prev_key = 0u32;
        for i in 0..entry_count {
            let off = 4 + i * 4;
            let k = u32::from_le_bytes([body[off], body[off + 1], body[off + 2], body[off + 3]]);
            if k >= (1 << 24) {
                return Err(FormatError::Corrupt {
                    reason: "pb02 key exceeds 24-bit range",
                });
            }
            if i > 0 && k <= prev_key {
                return Err(FormatError::Corrupt {
                    reason: "pb02 keys are not strictly ascending",
                });
            }
            prev_key = k;
            keys.push(k);
        }

        let offsets_base = 4 + keys_bytes;
        let payload_len = body.len() - dir_end;
        let mut offsets = Vec::with_capacity(entry_count + 1);
        let off0 = u32::from_le_bytes([
            body[offsets_base],
            body[offsets_base + 1],
            body[offsets_base + 2],
            body[offsets_base + 3],
        ]);
        if off0 != 0 {
            return Err(FormatError::Corrupt {
                reason: "pb02 initial offset is non-zero",
            });
        }
        offsets.push(0);
        let mut prev_off = 0u32;
        for i in 1..=entry_count {
            let p = offsets_base + i * 4;
            let off = u32::from_le_bytes([body[p], body[p + 1], body[p + 2], body[p + 3]]);
            if off <= prev_off {
                return Err(FormatError::Corrupt {
                    reason: "pb02 offsets are not strictly increasing",
                });
            }
            prev_off = off;
            offsets.push(off);
        }
        if prev_off as usize != payload_len {
            return Err(FormatError::Corrupt {
                reason: "pb02 final offset does not match payload length",
            });
        }

        Ok(Self {
            keys,
            offsets,
            payload: body[dir_end..].to_vec(),
        })
    }

    fn entry_at(
        &self,
        idx: usize,
        granularity: PackPostingGranularity,
    ) -> Result<PostingEntryRef<'_>, FormatError> {
        let start = self.offsets[idx] as usize;
        let end = self.offsets[idx + 1] as usize;
        let slice = &self.payload[start..end];
        let Some((&tag, rest)) = slice.split_first() else {
            return Err(FormatError::Corrupt {
                reason: "empty pb02 posting entry",
            });
        };
        match tag {
            PB02_TAG_ALL => {
                if !rest.is_empty() {
                    return Err(FormatError::Corrupt {
                        reason: "pb02 tag All has non-empty payload",
                    });
                }
                Ok(PostingEntryRef::All)
            }
            PB02_TAG_UNIT_DELTA => Ok(PostingEntryRef::UnitDelta(rest)),
            PB02_TAG_UNIT_BITSET => Ok(PostingEntryRef::UnitBitset(rest)),
            PB02_TAG_FRAME_DELTA => {
                if granularity != PackPostingGranularity::Hybrid {
                    return Err(FormatError::Corrupt {
                        reason: "frame-level posting tag in non-hybrid pack",
                    });
                }
                Ok(PostingEntryRef::FrameDelta(rest))
            }
            PB02_TAG_FRAME_BITSET => {
                if granularity != PackPostingGranularity::Hybrid {
                    return Err(FormatError::Corrupt {
                        reason: "frame-level posting tag in non-hybrid pack",
                    });
                }
                Ok(PostingEntryRef::FrameBitset(rest))
            }
            _ => Err(FormatError::Corrupt {
                reason: "unknown pb02 posting entry tag",
            }),
        }
    }

    /// Binary-searches `key` and returns a zero-copy [`PostingEntryRef`] without decoding varints.
    pub(crate) fn lookup(
        &self,
        key: u32,
        granularity: PackPostingGranularity,
    ) -> Result<Option<PostingEntryRef<'_>>, FormatError> {
        match self.keys.binary_search(&key) {
            Ok(idx) => self.entry_at(idx, granularity).map(Some),
            Err(_) => Ok(None),
        }
    }

    /// Validates every entry in this bucket in-place with `O(1)` heap memory.
    pub(crate) fn verify_all_entries(
        &self,
        unit_count: u32,
        frame_count: u32,
        granularity: PackPostingGranularity,
    ) -> Result<(), FormatError> {
        for idx in 0..self.keys.len() {
            match self.entry_at(idx, granularity)? {
                PostingEntryRef::All => {}
                PostingEntryRef::UnitDelta(slice) => {
                    validate_delta_list_in_place(slice, unit_count)?;
                }
                PostingEntryRef::UnitBitset(bits) => {
                    validate_bitset(bits, unit_count)?;
                }
                PostingEntryRef::FrameDelta(slice) => {
                    validate_delta_list_in_place(slice, frame_count)?;
                }
                PostingEntryRef::FrameBitset(bits) => {
                    validate_bitset(bits, frame_count)?;
                }
            }
        }
        Ok(())
    }
}

/// Result of intersecting exact and disjunctive `PB02` posting probes.
pub(crate) enum PostingIntersection {
    All,
    Empty,
    UnitIds(Vec<u32>),
    UnitBitset(Vec<u8>),
    FrameIds(Vec<u32>),
    FrameBitset(Vec<u8>),
}

impl fmt::Debug for PostingIntersection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::All => f.write_str("All"),
            Self::Empty => f.write_str("Empty"),
            Self::UnitIds(v) => f.debug_tuple("UnitIds").field(&v.len()).finish(),
            Self::UnitBitset(b) => f.debug_tuple("UnitBitset").field(&b.len()).finish(),
            Self::FrameIds(v) => f.debug_tuple("FrameIds").field(&v.len()).finish(),
            Self::FrameBitset(b) => f.debug_tuple("FrameBitset").field(&b.len()).finish(),
        }
    }
}

/// Maps a 24-bit trigram key to its `PB02` bucket index in `0..num_buckets`.
#[inline]
pub(crate) fn posting_bucket_for_key(key: u32, num_buckets: u16) -> u16 {
    if num_buckets <= 1 {
        return 0;
    }
    (trigram_hash_key(key) as u16) & (num_buckets - 1)
}

#[inline]
#[cfg(feature = "write")]
fn write_leb128_u32(mut v: u32, out: &mut Vec<u8>) {
    loop {
        let byte = (v & 0x7F) as u8;
        v >>= 7;
        if v == 0 {
            out.push(byte);
            break;
        }
        out.push(byte | 0x80);
    }
}

#[inline]
fn read_leb128_u32(slice: &[u8], pos: &mut usize) -> Result<u32, FormatError> {
    let mut val = 0u32;
    let mut shift = 0u32;
    for byte_idx in 0..5 {
        let b = *slice.get(*pos).ok_or(FormatError::Corrupt {
            reason: "truncated leb128 in pb02 posting",
        })?;
        *pos += 1;
        if byte_idx == 4 && b > 0x0F {
            return Err(FormatError::Corrupt {
                reason: "overlong or overflowing leb128 in pb02 posting",
            });
        }
        val |= u32::from(b & 0x7F) << shift;
        if (b & 0x80) == 0 {
            return Ok(val);
        }
        shift += 7;
    }
    Err(FormatError::Corrupt {
        reason: "leb128 exceeds 5 bytes in pb02 posting",
    })
}

fn validate_delta_list_in_place(slice: &[u8], max_id: u32) -> Result<(), FormatError> {
    let mut pos = 0usize;
    let count = read_leb128_u32(slice, &mut pos)?;
    if count == 0 || count > max_id || (count as usize) > slice.len().saturating_sub(pos) {
        return Err(FormatError::Corrupt {
            reason: "invalid pb02 delta entry count",
        });
    }
    let mut cur = read_leb128_u32(slice, &mut pos)?;
    if cur >= max_id {
        return Err(FormatError::Corrupt {
            reason: "pb02 delta id out of range",
        });
    }
    for _ in 1..count {
        let delta_minus_1 = read_leb128_u32(slice, &mut pos)?;
        cur = cur
            .checked_add(1)
            .and_then(|c| c.checked_add(delta_minus_1))
            .ok_or(FormatError::Corrupt {
                reason: "pb02 delta id overflow",
            })?;
        if cur >= max_id {
            return Err(FormatError::Corrupt {
                reason: "pb02 delta id out of range",
            });
        }
    }
    if pos != slice.len() {
        return Err(FormatError::Corrupt {
            reason: "trailing bytes in pb02 delta entry",
        });
    }
    Ok(())
}

/// Decodes a `PB02` delta-minus-1 varint list after validating bounds before allocation.
pub(crate) fn decode_delta_list(slice: &[u8], max_id: u32) -> Result<Vec<u32>, FormatError> {
    let mut pos = 0usize;
    let count = read_leb128_u32(slice, &mut pos)?;
    if count == 0 || count > max_id || (count as usize) > slice.len().saturating_sub(pos) {
        return Err(FormatError::Corrupt {
            reason: "invalid pb02 delta entry count",
        });
    }
    let mut ids = Vec::with_capacity(count as usize);
    let mut cur = read_leb128_u32(slice, &mut pos)?;
    if cur >= max_id {
        return Err(FormatError::Corrupt {
            reason: "pb02 delta id out of range",
        });
    }
    ids.push(cur);
    for _ in 1..count {
        let delta_minus_1 = read_leb128_u32(slice, &mut pos)?;
        cur = cur
            .checked_add(1)
            .and_then(|c| c.checked_add(delta_minus_1))
            .ok_or(FormatError::Corrupt {
                reason: "pb02 delta id overflow",
            })?;
        if cur >= max_id {
            return Err(FormatError::Corrupt {
                reason: "pb02 delta id out of range",
            });
        }
        ids.push(cur);
    }
    if pos != slice.len() {
        return Err(FormatError::Corrupt {
            reason: "trailing bytes in pb02 delta entry",
        });
    }
    Ok(ids)
}

#[inline]
fn bitset_get_bytes(bits: &[u8], idx: usize) -> bool {
    bits.get(idx >> 3)
        .is_some_and(|&b| (b & (1u8 << (idx & 7))) != 0)
}

#[inline]
fn bitset_set_bytes(bits: &mut [u8], idx: usize) {
    if let Some(b) = bits.get_mut(idx >> 3) {
        *b |= 1u8 << (idx & 7);
    }
}

/// Validates an LSB-first `PB02` bitset slice against `max_id`.
pub(crate) fn validate_bitset(bits: &[u8], max_id: u32) -> Result<(), FormatError> {
    if max_id == 0 {
        return Err(FormatError::Corrupt {
            reason: "pb02 bitset with zero unit/frame count",
        });
    }
    let expected_len = (max_id as usize).div_ceil(8);
    if bits.len() != expected_len {
        return Err(FormatError::Corrupt {
            reason: "pb02 bitset length mismatch",
        });
    }
    let rem = (max_id as usize) & 7;
    if rem != 0 {
        let valid_mask = (1u8 << rem) - 1;
        if let Some(&last) = bits.last()
            && (last & !valid_mask) != 0
        {
            return Err(FormatError::Corrupt {
                reason: "pb02 bitset has non-zero trailing padding bits",
            });
        }
    }
    if bits.iter().all(|&b| b == 0) {
        return Err(FormatError::Corrupt {
            reason: "empty pb02 bitset",
        });
    }
    Ok(())
}

/// Pre-decoded `PB02` posting entry used for repeated `DisjointPostingProbe` membership tests.
pub(crate) enum DecodedDisjointEntry {
    All,
    UnitIds(Vec<u32>),
    UnitBitset(Vec<u8>),
    FrameIds(Vec<u32>),
    FrameBitset(Vec<u8>),
}

pub(crate) fn bitset_popcount_bytes(bits: &[u8]) -> usize {
    let (chunks, rem) = bits.as_chunks::<8>();
    let mut count = 0usize;
    for chunk in chunks {
        count += u64::from_le_bytes(*chunk).count_ones() as usize;
    }
    for &b in rem {
        count += b.count_ones() as usize;
    }
    count
}

pub(crate) fn ids_to_bitset(ids: &[u32], unit_count: u32) -> Vec<u8> {
    let mut bits = vec![0u8; (unit_count as usize).div_ceil(8)];
    for &id in ids {
        bitset_set_bytes(&mut bits, id as usize);
    }
    bits
}

/// Decodes and validates a [`PostingEntryRef`] once per pack for [`DecodedDisjointEntry::contains_any`].
pub(crate) fn decode_disjoint_entry(
    entry: PostingEntryRef<'_>,
    unit_count: u32,
    frame_count: u32,
    granularity: PackPostingGranularity,
) -> Result<DecodedDisjointEntry, FormatError> {
    match entry {
        PostingEntryRef::All => Ok(DecodedDisjointEntry::All),
        PostingEntryRef::UnitDelta(slice) => {
            let ids = decode_delta_list(slice, unit_count)?;
            if ids.len() > BITSET_PROMOTE_MIN_IDS && unit_count <= MAX_FILTER_BITSET_UNITS {
                Ok(DecodedDisjointEntry::UnitBitset(ids_to_bitset(
                    &ids, unit_count,
                )))
            } else {
                Ok(DecodedDisjointEntry::UnitIds(ids))
            }
        }
        PostingEntryRef::UnitBitset(bits) => {
            validate_bitset(bits, unit_count)?;
            Ok(DecodedDisjointEntry::UnitBitset(bits.to_vec()))
        }
        PostingEntryRef::FrameDelta(slice) => {
            if granularity != PackPostingGranularity::Hybrid {
                return Err(FormatError::Corrupt {
                    reason: "frame-level posting tag in non-hybrid pack",
                });
            }
            let ids = decode_delta_list(slice, frame_count)?;
            if ids.len() > BITSET_PROMOTE_MIN_IDS && frame_count <= MAX_FILTER_BITSET_UNITS {
                Ok(DecodedDisjointEntry::FrameBitset(ids_to_bitset(
                    &ids,
                    frame_count,
                )))
            } else {
                Ok(DecodedDisjointEntry::FrameIds(ids))
            }
        }
        PostingEntryRef::FrameBitset(bits) => {
            if granularity != PackPostingGranularity::Hybrid {
                return Err(FormatError::Corrupt {
                    reason: "frame-level posting tag in non-hybrid pack",
                });
            }
            validate_bitset(bits, frame_count)?;
            Ok(DecodedDisjointEntry::FrameBitset(bits.to_vec()))
        }
    }
}

impl DecodedDisjointEntry {
    /// Returns the estimated number of unit hits in this decoded entry (`usize::MAX` for `All`).
    #[inline]
    pub(crate) fn estimated_hits(&self, frame_scale: usize) -> usize {
        let scale = frame_scale.max(1);
        match self {
            Self::All => usize::MAX,
            Self::UnitIds(v) => v.len(),
            Self::UnitBitset(b) => bitset_popcount_bytes(b),
            Self::FrameIds(v) => v.len().saturating_mul(scale),
            Self::FrameBitset(b) => bitset_popcount_bytes(b).saturating_mul(scale),
        }
    }

    /// Returns `true` if this entry contains any ID from `sorted_unit_ids` / `sorted_frame_ids`.
    #[inline]
    pub(crate) fn contains_any(&self, sorted_unit_ids: &[u32], sorted_frame_ids: &[u32]) -> bool {
        match self {
            Self::All => true,
            Self::UnitIds(ids) => sorted_unit_ids
                .iter()
                .any(|id| ids.binary_search(id).is_ok()),
            Self::UnitBitset(bits) => sorted_unit_ids
                .iter()
                .any(|&id| bitset_get_bytes(bits, id as usize)),
            Self::FrameIds(ids) => sorted_frame_ids
                .iter()
                .any(|id| ids.binary_search(id).is_ok()),
            Self::FrameBitset(bits) => sorted_frame_ids
                .iter()
                .any(|&id| bitset_get_bytes(bits, id as usize)),
        }
    }
}

enum Acc {
    Ids(Vec<u32>),
    Bits(Vec<u8>),
}

fn bitset_and_in_place(dst: &mut [u8], src: &[u8]) -> bool {
    let mut any = 0u64;
    let (d_chunks, d_rem) = dst.as_chunks_mut::<8>();
    let (s_chunks, s_rem) = src.as_chunks::<8>();
    for (d, s) in d_chunks.iter_mut().zip(s_chunks.iter()) {
        let dw = u64::from_le_bytes(*d);
        let sw = u64::from_le_bytes(*s);
        let out = dw & sw;
        any |= out;
        *d = out.to_le_bytes();
    }
    let mut rem_any = 0u8;
    for (d, &s) in d_rem.iter_mut().zip(s_rem.iter()) {
        *d &= s;
        rem_any |= *d;
    }
    any != 0 || rem_any != 0
}

fn bitset_or_in_place(dst: &mut [u8], src: &[u8]) {
    let (d_chunks, d_rem) = dst.as_chunks_mut::<8>();
    let (s_chunks, s_rem) = src.as_chunks::<8>();
    for (d, s) in d_chunks.iter_mut().zip(s_chunks.iter()) {
        let dw = u64::from_le_bytes(*d);
        let sw = u64::from_le_bytes(*s);
        *d = (dw | sw).to_le_bytes();
    }
    for (d, &s) in d_rem.iter_mut().zip(s_rem.iter()) {
        *d |= s;
    }
}

fn intersect_sorted_ids_in_place(a: &mut Vec<u32>, b: &[u32]) -> bool {
    let mut i = 0usize;
    let mut j = 0usize;
    let mut w = 0usize;
    while i < a.len() && j < b.len() {
        match a[i].cmp(&b[j]) {
            Ordering::Less => i += 1,
            Ordering::Greater => j += 1,
            Ordering::Equal => {
                a[w] = a[i];
                w += 1;
                i += 1;
                j += 1;
            }
        }
    }
    a.truncate(w);
    !a.is_empty()
}

fn intersect_acc(acc: &mut Option<Acc>, next: Acc) -> bool {
    match (acc.as_mut(), next) {
        (None, next) => {
            let non_empty = match &next {
                Acc::Ids(v) => !v.is_empty(),
                Acc::Bits(b) => b.iter().any(|&x| x != 0),
            };
            *acc = Some(next);
            non_empty
        }
        (Some(Acc::Bits(b1)), Acc::Bits(b2)) => bitset_and_in_place(b1, &b2),
        (Some(Acc::Bits(b)), Acc::Ids(mut ids)) => {
            ids.retain(|&id| bitset_get_bytes(b, id as usize));
            let non_empty = !ids.is_empty();
            *acc = Some(Acc::Ids(ids));
            non_empty
        }
        (Some(Acc::Ids(ids)), Acc::Bits(b)) => {
            ids.retain(|&id| bitset_get_bytes(&b, id as usize));
            !ids.is_empty()
        }
        (Some(Acc::Ids(a)), Acc::Ids(b)) => intersect_sorted_ids_in_place(a, &b),
    }
}

fn union_acc(acc: &mut Option<Acc>, next: Acc) {
    match (acc.as_mut(), next) {
        (None, next) => *acc = Some(next),
        (Some(Acc::Bits(b1)), Acc::Bits(b2)) => bitset_or_in_place(b1, &b2),
        (Some(Acc::Bits(b)), Acc::Ids(ids)) => {
            for id in ids {
                bitset_set_bytes(b, id as usize);
            }
        }
        (Some(Acc::Ids(ids)), Acc::Bits(mut b)) => {
            for &id in ids.iter() {
                bitset_set_bytes(&mut b, id as usize);
            }
            *acc = Some(Acc::Bits(b));
        }
        (Some(Acc::Ids(a)), Acc::Ids(b)) => {
            a.extend_from_slice(&b);
            a.sort_unstable();
            a.dedup();
        }
    }
}

fn union_bitset_slice(acc: &mut Option<Acc>, bits: &[u8]) {
    match acc.as_mut() {
        Some(Acc::Bits(dst)) => bitset_or_in_place(dst, bits),
        _ => union_acc(acc, Acc::Bits(bits.to_vec())),
    }
}

fn promote_unit_bitset_into_frame<F>(
    bits: &[u8],
    unit_count: u32,
    frame_count: u32,
    chunk_frame_of: &F,
    fbits: &mut [u8],
) -> Result<(), FormatError>
where
    F: Fn(u32) -> Option<u32>,
{
    validate_bitset(bits, unit_count)?;
    if frame_count == 0 {
        return Err(FormatError::Corrupt {
            reason: "frame_count is zero during hybrid frame promotion",
        });
    }
    let mut byte_idx = 0usize;
    while byte_idx + 8 <= bits.len() {
        let mut word = u64::from_le_bytes([
            bits[byte_idx],
            bits[byte_idx + 1],
            bits[byte_idx + 2],
            bits[byte_idx + 3],
            bits[byte_idx + 4],
            bits[byte_idx + 5],
            bits[byte_idx + 6],
            bits[byte_idx + 7],
        ]);
        let base_cid = (byte_idx as u32) * 8;
        while word != 0 {
            let bit = word.trailing_zeros();
            word &= word - 1;
            let cid = base_cid + bit;
            let fid = chunk_frame_of(cid).ok_or(FormatError::Corrupt {
                reason: "chunk id missing frame mapping during posting union",
            })?;
            if fid >= frame_count {
                return Err(FormatError::Corrupt {
                    reason: "frame id exceeds frame_count during posting union",
                });
            }
            bitset_set_bytes(fbits, fid as usize);
        }
        byte_idx += 8;
    }
    while byte_idx < bits.len() {
        let mut byte = bits[byte_idx];
        let base_cid = (byte_idx as u32) * 8;
        while byte != 0 {
            let bit = byte.trailing_zeros();
            byte &= byte - 1;
            let cid = base_cid + bit;
            let fid = chunk_frame_of(cid).ok_or(FormatError::Corrupt {
                reason: "chunk id missing frame mapping during posting union",
            })?;
            if fid >= frame_count {
                return Err(FormatError::Corrupt {
                    reason: "frame id exceeds frame_count during posting union",
                });
            }
            bitset_set_bytes(fbits, fid as usize);
        }
        byte_idx += 1;
    }
    Ok(())
}

fn filter_unit_acc_by_frame<F>(
    unit_acc: Acc,
    frame_acc: &Acc,
    chunk_frame_of: &F,
) -> Result<PostingIntersection, FormatError>
where
    F: Fn(u32) -> Option<u32>,
{
    let frame_matches = |fid: u32| -> bool {
        match frame_acc {
            Acc::Bits(fbits) => bitset_get_bytes(fbits, fid as usize),
            Acc::Ids(fids) => fids.binary_search(&fid).is_ok(),
        }
    };

    match unit_acc {
        Acc::Ids(mut cids) => {
            let mut w = 0usize;
            for i in 0..cids.len() {
                let cid = cids[i];
                let fid = chunk_frame_of(cid).ok_or(FormatError::Corrupt {
                    reason: "chunk id missing frame mapping during posting intersection",
                })?;
                if frame_matches(fid) {
                    cids[w] = cid;
                    w += 1;
                }
            }
            cids.truncate(w);
            Ok(if cids.is_empty() {
                PostingIntersection::Empty
            } else {
                PostingIntersection::UnitIds(cids)
            })
        }
        Acc::Bits(mut cbits) => {
            let mut any_left = false;
            let num_bytes = cbits.len();
            let mut byte_idx = 0usize;
            while byte_idx + 8 <= num_bytes {
                let mut word = u64::from_le_bytes([
                    cbits[byte_idx],
                    cbits[byte_idx + 1],
                    cbits[byte_idx + 2],
                    cbits[byte_idx + 3],
                    cbits[byte_idx + 4],
                    cbits[byte_idx + 5],
                    cbits[byte_idx + 6],
                    cbits[byte_idx + 7],
                ]);
                if word != 0 {
                    let base_cid = (byte_idx as u32) * 8;
                    let mut rem_bits = word;
                    while rem_bits != 0 {
                        let bit = rem_bits.trailing_zeros();
                        rem_bits &= rem_bits - 1;
                        let cid = base_cid + bit;
                        let fid = chunk_frame_of(cid).ok_or(FormatError::Corrupt {
                            reason: "chunk id missing frame mapping during posting intersection",
                        })?;
                        if !frame_matches(fid) {
                            word &= !(1u64 << bit);
                        }
                    }
                    if word != 0 {
                        any_left = true;
                    }
                    cbits[byte_idx..byte_idx + 8].copy_from_slice(&word.to_le_bytes());
                }
                byte_idx += 8;
            }
            while byte_idx < num_bytes {
                let mut byte = cbits[byte_idx];
                if byte != 0 {
                    let base_cid = (byte_idx as u32) * 8;
                    let mut rem_bits = byte;
                    while rem_bits != 0 {
                        let bit = rem_bits.trailing_zeros();
                        rem_bits &= rem_bits - 1;
                        let cid = base_cid + bit;
                        let fid = chunk_frame_of(cid).ok_or(FormatError::Corrupt {
                            reason: "chunk id missing frame mapping during posting intersection",
                        })?;
                        if !frame_matches(fid) {
                            byte &= !(1u8 << bit);
                        }
                    }
                    if byte != 0 {
                        any_left = true;
                    }
                    cbits[byte_idx] = byte;
                }
                byte_idx += 1;
            }
            Ok(if any_left {
                PostingIntersection::UnitBitset(cbits)
            } else {
                PostingIntersection::Empty
            })
        }
    }
}

/// Intersects exact posting entries and disjunctive groups without unpacking bitsets to `Vec<u32>`.
pub(crate) fn intersect_posting_probes<F>(
    exact_entries: &[PostingEntryRef<'_>],
    disjunctive_groups: &[Vec<PostingEntryRef<'_>>],
    unit_count: u32,
    frame_count: u32,
    granularity: PackPostingGranularity,
    chunk_frame_of: F,
) -> Result<PostingIntersection, FormatError>
where
    F: Fn(u32) -> Option<u32>,
{
    for &entry in exact_entries
        .iter()
        .chain(disjunctive_groups.iter().flat_map(|g| g.iter()))
    {
        if matches!(
            entry,
            PostingEntryRef::FrameDelta(_) | PostingEntryRef::FrameBitset(_)
        ) && granularity != PackPostingGranularity::Hybrid
        {
            return Err(FormatError::Corrupt {
                reason: "frame-level posting tag in non-hybrid pack",
            });
        }
    }

    let mut unit_acc: Option<Acc> = None;
    let mut frame_acc: Option<Acc> = None;

    // Order exact entries so shortest delta lists intersect first and bitsets filter ids in place
    // without allocating bitset clones when a delta list is already present.
    let mut ordered_exact: Vec<PostingEntryRef<'_>> = exact_entries
        .iter()
        .copied()
        .filter(|e| !matches!(e, PostingEntryRef::All))
        .collect();
    ordered_exact.sort_unstable_by_key(|e| match e {
        PostingEntryRef::All => (0u8, 0usize),
        PostingEntryRef::UnitDelta(s) => (1u8, s.len()),
        PostingEntryRef::FrameDelta(s) => (2u8, s.len()),
        PostingEntryRef::UnitBitset(b) => (3u8, b.len()),
        PostingEntryRef::FrameBitset(b) => (4u8, b.len()),
    });

    for entry in ordered_exact {
        match entry {
            PostingEntryRef::All => {}
            PostingEntryRef::UnitDelta(slice) => {
                let ids = decode_delta_list(slice, unit_count)?;
                if !intersect_acc(&mut unit_acc, Acc::Ids(ids)) {
                    return Ok(PostingIntersection::Empty);
                }
            }
            PostingEntryRef::UnitBitset(bits) => {
                validate_bitset(bits, unit_count)?;
                match unit_acc.as_mut() {
                    None => {
                        unit_acc = Some(Acc::Bits(bits.to_vec()));
                    }
                    Some(Acc::Ids(ids)) => {
                        ids.retain(|&id| bitset_get_bytes(bits, id as usize));
                        if ids.is_empty() {
                            return Ok(PostingIntersection::Empty);
                        }
                    }
                    Some(Acc::Bits(acc_bits)) => {
                        if !bitset_and_in_place(acc_bits, bits) {
                            return Ok(PostingIntersection::Empty);
                        }
                    }
                }
            }
            PostingEntryRef::FrameDelta(slice) => {
                let ids = decode_delta_list(slice, frame_count)?;
                if !intersect_acc(&mut frame_acc, Acc::Ids(ids)) {
                    return Ok(PostingIntersection::Empty);
                }
            }
            PostingEntryRef::FrameBitset(bits) => {
                validate_bitset(bits, frame_count)?;
                match frame_acc.as_mut() {
                    None => {
                        frame_acc = Some(Acc::Bits(bits.to_vec()));
                    }
                    Some(Acc::Ids(ids)) => {
                        ids.retain(|&id| bitset_get_bytes(bits, id as usize));
                        if ids.is_empty() {
                            return Ok(PostingIntersection::Empty);
                        }
                    }
                    Some(Acc::Bits(acc_bits)) => {
                        if !bitset_and_in_place(acc_bits, bits) {
                            return Ok(PostingIntersection::Empty);
                        }
                    }
                }
            }
        }
    }

    for group in disjunctive_groups {
        if group.is_empty() {
            return Ok(PostingIntersection::Empty);
        }
        if group.iter().any(|e| matches!(e, PostingEntryRef::All)) {
            continue;
        }
        let has_frame = group.iter().any(|e| {
            matches!(
                e,
                PostingEntryRef::FrameDelta(_) | PostingEntryRef::FrameBitset(_)
            )
        });
        if !has_frame {
            let mut group_acc: Option<Acc> = None;
            // Process bitsets before deltas so `Ids | Bits` avoids cloning if a bitset comes first.
            let mut ordered_group = group.clone();
            ordered_group.sort_unstable_by_key(|e| match e {
                PostingEntryRef::UnitBitset(_) => 0u8,
                PostingEntryRef::UnitDelta(_) => 1u8,
                _ => 2u8,
            });
            for entry in ordered_group {
                match entry {
                    PostingEntryRef::UnitBitset(bits) => {
                        validate_bitset(bits, unit_count)?;
                        union_bitset_slice(&mut group_acc, bits);
                    }
                    PostingEntryRef::UnitDelta(slice) => {
                        let ids = decode_delta_list(slice, unit_count)?;
                        union_acc(&mut group_acc, Acc::Ids(ids));
                    }
                    PostingEntryRef::All
                    | PostingEntryRef::FrameDelta(_)
                    | PostingEntryRef::FrameBitset(_) => {}
                }
            }
            if let Some(g_acc) = group_acc
                && !intersect_acc(&mut unit_acc, g_acc)
            {
                return Ok(PostingIntersection::Empty);
            }
        } else {
            let mut group_acc: Option<Acc> = None;
            let mut ordered_group = group.clone();
            ordered_group.sort_unstable_by_key(|e| match e {
                PostingEntryRef::FrameBitset(_) => 0u8,
                PostingEntryRef::UnitBitset(_) => 1u8,
                PostingEntryRef::FrameDelta(_) => 2u8,
                PostingEntryRef::UnitDelta(_) => 3u8,
                PostingEntryRef::All => 4u8,
            });
            for entry in ordered_group {
                match entry {
                    PostingEntryRef::FrameBitset(bits) => {
                        validate_bitset(bits, frame_count)?;
                        union_bitset_slice(&mut group_acc, bits);
                    }
                    PostingEntryRef::FrameDelta(slice) => {
                        let ids = decode_delta_list(slice, frame_count)?;
                        union_acc(&mut group_acc, Acc::Ids(ids));
                    }
                    PostingEntryRef::UnitBitset(bits) => {
                        if let Some(Acc::Bits(dst)) = group_acc.as_mut() {
                            promote_unit_bitset_into_frame(
                                bits,
                                unit_count,
                                frame_count,
                                &chunk_frame_of,
                                dst,
                            )?;
                        } else {
                            let mut fbits = vec![0u8; (frame_count as usize).div_ceil(8)];
                            promote_unit_bitset_into_frame(
                                bits,
                                unit_count,
                                frame_count,
                                &chunk_frame_of,
                                &mut fbits,
                            )?;
                            union_acc(&mut group_acc, Acc::Bits(fbits));
                        }
                    }
                    PostingEntryRef::UnitDelta(slice) => {
                        let cids = decode_delta_list(slice, unit_count)?;
                        let mut fids = Vec::with_capacity(cids.len());
                        for cid in cids {
                            let fid = chunk_frame_of(cid).ok_or(FormatError::Corrupt {
                                reason: "chunk id missing frame mapping during posting union",
                            })?;
                            if fid >= frame_count {
                                return Err(FormatError::Corrupt {
                                    reason: "frame id exceeds frame_count during posting union",
                                });
                            }
                            fids.push(fid);
                        }
                        fids.sort_unstable();
                        fids.dedup();
                        union_acc(&mut group_acc, Acc::Ids(fids));
                    }
                    PostingEntryRef::All => {}
                }
            }
            if let Some(g_acc) = group_acc
                && !intersect_acc(&mut frame_acc, g_acc)
            {
                return Ok(PostingIntersection::Empty);
            }
        }
    }

    match (unit_acc, frame_acc) {
        (None, None) => Ok(PostingIntersection::All),
        (Some(Acc::Ids(ids)), None) => Ok(if ids.is_empty() {
            PostingIntersection::Empty
        } else {
            PostingIntersection::UnitIds(ids)
        }),
        (Some(Acc::Bits(bits)), None) => Ok(if bits.iter().all(|&b| b == 0) {
            PostingIntersection::Empty
        } else {
            PostingIntersection::UnitBitset(bits)
        }),
        (None, Some(Acc::Ids(ids))) => Ok(if ids.is_empty() {
            PostingIntersection::Empty
        } else {
            PostingIntersection::FrameIds(ids)
        }),
        (None, Some(Acc::Bits(bits))) => Ok(if bits.iter().all(|&b| b == 0) {
            PostingIntersection::Empty
        } else {
            PostingIntersection::FrameBitset(bits)
        }),
        (Some(u), Some(f)) => filter_unit_acc_by_frame(u, &f, &chunk_frame_of),
    }
}

// Do NOT derive `Debug` on `FramePostingInput` or `PostingBuilder` (they hold raw 24-bit trigram keys).
#[cfg(feature = "write")]
pub(crate) enum FramePostingInput {
    /// Deduplicated 24-bit trigram keys for the entire frame (`Frame` mode).
    Frame(Vec<u32>),
    /// `frame_distinct_keys` (matching `Frame` count for `HIGH_DENSITY_FRAME_TRIGRAMS`)
    /// plus `(local_chunk_idx, key)` pairs deduplicated per chunk (`Chunk`, `Block16`, `Hybrid`).
    Chunk {
        frame_distinct_keys: usize,
        chunk_keys: Vec<(u32, u32)>,
    },
}

#[cfg(feature = "write")]
impl FramePostingInput {
    /// Number of distinct frame-level trigrams (matching `Frame` mode regardless of granularity).
    #[cfg(feature = "write")]
    pub(crate) fn frame_distinct_keys(&self) -> usize {
        match self {
            Self::Frame(keys) => keys.len(),
            Self::Chunk {
                frame_distinct_keys,
                ..
            } => *frame_distinct_keys,
        }
    }
}

/// Linear-probing open-addressed `u32` hash set for 24-bit trigram keys (`< 1 << 24`).
#[cfg(feature = "write")]
struct U24Set {
    slots: Vec<u32>,
    len: usize,
    grow_at: usize,
    mask: usize,
    shift: u32,
}

#[cfg(feature = "write")]
impl U24Set {
    const EMPTY: u32 = u32::MAX;

    fn with_estimated_keys(est_keys: usize) -> Self {
        let cap = est_keys
            .saturating_mul(2)
            .clamp(256, 16_384)
            .next_power_of_two();
        let bits = cap.trailing_zeros();
        Self {
            slots: vec![Self::EMPTY; cap],
            len: 0,
            grow_at: (cap * 65) / 100,
            mask: cap - 1,
            shift: 32 - bits,
        }
    }

    #[inline]
    fn insert(&mut self, key: u32) {
        if self.len >= self.grow_at {
            self.grow();
        }
        let mut idx = ((key.wrapping_mul(0x9E37_79B1)) >> self.shift) as usize;
        loop {
            let cur = self.slots[idx];
            if cur == Self::EMPTY {
                self.slots[idx] = key;
                self.len += 1;
                return;
            }
            if cur == key {
                return;
            }
            idx = (idx + 1) & self.mask;
        }
    }

    #[inline]
    fn insert_trigrams(&mut self, bytes: &[u8]) {
        for w in bytes.windows(3) {
            self.insert(trigram_key_u24(w[0], w[1], w[2]));
        }
    }

    #[cold]
    fn grow(&mut self) {
        let new_cap = self.slots.len() * 2;
        let bits = new_cap.trailing_zeros();
        let new_mask = new_cap - 1;
        let new_shift = 32 - bits;
        let mut new_slots = vec![Self::EMPTY; new_cap];
        for &k in &self.slots {
            if k != Self::EMPTY {
                let mut idx = ((k.wrapping_mul(0x9E37_79B1)) >> new_shift) as usize;
                while new_slots[idx] != Self::EMPTY {
                    idx = (idx + 1) & new_mask;
                }
                new_slots[idx] = k;
            }
        }
        self.slots = new_slots;
        self.grow_at = (new_cap * 65) / 100;
        self.mask = new_mask;
        self.shift = new_shift;
    }

    #[inline]
    fn len(&self) -> usize {
        self.len
    }

    fn into_keys(self) -> Vec<u32> {
        let mut out = Vec::with_capacity(self.len);
        for k in self.slots {
            if k != Self::EMPTY {
                out.push(k);
            }
        }
        out
    }
}

#[inline]
#[cfg(feature = "write")]
fn push_trigram_keys(bytes: &[u8], out: &mut Vec<u32>) {
    if bytes.len() < 3 {
        return;
    }
    out.reserve(bytes.len() - 2);
    for w in bytes.windows(3) {
        out.push(trigram_key_u24(w[0], w[1], w[2]));
    }
}

/// Extracts 24-bit trigram keys from a pack frame's chunk slices without crossing chunk
/// boundaries, using SIMD ASCII lowercasing and folding `K`/`ſ` only when present.
#[cfg(feature = "write")]
pub(crate) fn extract_frame_trigram_keys(
    raw: &[u8],
    chunks: &[(u32, u32)],
    granularity: PackPostingGranularity,
    need_frame_distinct: bool,
) -> FramePostingInput {
    let est_trigrams: usize = chunks
        .iter()
        .map(|&(_, len)| (len as usize).saturating_sub(2))
        .sum();
    let mut lowered = Vec::new();
    let mut folded = Vec::new();

    match granularity {
        PackPostingGranularity::Frame => {
            if est_trigrams == 0 {
                return FramePostingInput::Frame(Vec::new());
            }
            let mut set = U24Set::with_estimated_keys(est_trigrams);
            for &(off, len) in chunks {
                let start = off as usize;
                let end = start.saturating_add(len as usize);
                let Some(slice) = raw.get(start..end) else {
                    continue;
                };
                if slice.len() < 3 {
                    continue;
                }
                ascii_lowercase_into(slice, &mut lowered);
                set.insert_trigrams(&lowered);
                if contains_kelvin_or_long_s(slice) {
                    ascii_lowercase_fold_ks_into(slice, &mut folded);
                    set.insert_trigrams(&folded);
                }
            }
            FramePostingInput::Frame(set.into_keys())
        }
        PackPostingGranularity::Chunk
        | PackPostingGranularity::Block16
        | PackPostingGranularity::Hybrid => {
            if est_trigrams == 0 {
                return FramePostingInput::Chunk {
                    frame_distinct_keys: 0,
                    chunk_keys: Vec::new(),
                };
            }
            let mut chunk_keys = Vec::new();
            let mut per_chunk = Vec::new();
            let mut frame_set =
                need_frame_distinct.then(|| U24Set::with_estimated_keys(est_trigrams));
            for (local_idx, &(off, len)) in chunks.iter().enumerate() {
                let start = off as usize;
                let end = start.saturating_add(len as usize);
                let Some(slice) = raw.get(start..end) else {
                    continue;
                };
                if slice.len() < 3 {
                    continue;
                }
                let lid = local_idx as u32;
                if slice.len() <= 2048 {
                    ascii_lowercase_into(slice, &mut lowered);
                    chunk_keys.reserve(lowered.len().saturating_sub(2));
                    for w in lowered.windows(3) {
                        let k = trigram_key_u24(w[0], w[1], w[2]);
                        chunk_keys.push((lid, k));
                        if let Some(set) = frame_set.as_mut() {
                            set.insert(k);
                        }
                    }
                    if contains_kelvin_or_long_s(slice) {
                        ascii_lowercase_fold_ks_into(slice, &mut folded);
                        chunk_keys.reserve(folded.len().saturating_sub(2));
                        for w in folded.windows(3) {
                            let k = trigram_key_u24(w[0], w[1], w[2]);
                            chunk_keys.push((lid, k));
                            if let Some(set) = frame_set.as_mut() {
                                set.insert(k);
                            }
                        }
                    }
                } else {
                    per_chunk.clear();
                    ascii_lowercase_into(slice, &mut lowered);
                    push_trigram_keys(&lowered, &mut per_chunk);
                    if contains_kelvin_or_long_s(slice) {
                        ascii_lowercase_fold_ks_into(slice, &mut folded);
                        push_trigram_keys(&folded, &mut per_chunk);
                    }
                    per_chunk.sort_unstable();
                    per_chunk.dedup();
                    chunk_keys.reserve(per_chunk.len());
                    for &k in &per_chunk {
                        chunk_keys.push((lid, k));
                        if let Some(set) = frame_set.as_mut() {
                            set.insert(k);
                        }
                    }
                }
            }
            FramePostingInput::Chunk {
                frame_distinct_keys: frame_set.map_or(0, |s| s.len()),
                chunk_keys,
            }
        }
    }
}

/// Lock-free 1024-shard flat `Vec<u64>` posting builder (`(key << 32) | unit_id`).
#[cfg(feature = "write")]
pub(crate) struct PostingBuilder {
    granularity: PackPostingGranularity,
    shards: Vec<Vec<u64>>,
}

/// Options controlling how [`PostingBuilder::finish_with_options`] sizes and encodes buckets.
#[cfg(feature = "write")]
#[derive(Clone, Copy, Debug)]
pub(crate) struct PostingFinishOptions {
    pub(crate) forced_buckets: Option<u16>,
    /// Optional override for `dense_threshold` (used by `EB01` to scale against `boundary_count`
    /// while keeping `unit_count == chunk_count` for global chunk IDs).
    pub(crate) dense_threshold_override: Option<usize>,
    /// Whether `PB02_TAG_UNIT_BITSET` (`unit_count.div_ceil(8)` bytes) may be emitted.
    /// Disabled by `EB01` when `boundary_count << chunk_count`, promoting dense boundary trigrams
    /// directly to 1-byte `PB02_TAG_ALL`.
    pub(crate) allow_unit_bitset: bool,
}

#[cfg(feature = "write")]
impl Default for PostingFinishOptions {
    fn default() -> Self {
        Self {
            forced_buckets: None,
            dense_threshold_override: None,
            allow_unit_bitset: true,
        }
    }
}

#[cfg(feature = "write")]
struct BucketEncodeParams {
    granularity: PackPostingGranularity,
    unit_count: u32,
    frame_count: u32,
    dense_threshold: usize,
    hybrid_chunk_limit: usize,
    frame_dense_threshold: usize,
    allow_unit_bitset: bool,
    chunk_to_frame: Arc<Vec<u32>>,
    collect_hashes: bool,
}

#[cfg(feature = "write")]
fn encode_delta_payload(sorted_ids: &[u32], tag: u8, out: &mut Vec<u8>) -> Result<(), FormatError> {
    out.clear();
    out.push(tag);
    let count = u32::try_from(sorted_ids.len()).map_err(|_| FormatError::BoundsExceeded {
        reason: "pb02 delta list count exceeds u32::MAX",
    })?;
    write_leb128_u32(count, out);
    if let Some(&first) = sorted_ids.first() {
        write_leb128_u32(first, out);
        let mut prev = first;
        for &id in &sorted_ids[1..] {
            let delta = prev
                .checked_add(1)
                .and_then(|p1| id.checked_sub(p1))
                .ok_or(FormatError::Corrupt {
                    reason: "pb02 delta ids not strictly ascending",
                })?;
            write_leb128_u32(delta, out);
            prev = id;
        }
    }
    Ok(())
}

#[cfg(feature = "write")]
fn encode_bitset_payload(sorted_ids: &[u32], max_id: u32, tag: u8, out: &mut Vec<u8>) {
    let nbytes = (max_id as usize).div_ceil(8);
    out.clear();
    out.resize(1 + nbytes, 0);
    out[0] = tag;
    for &id in sorted_ids {
        let idx = id as usize;
        out[1 + (idx >> 3)] |= 1u8 << (idx & 7);
    }
}

#[cfg(feature = "write")]
fn encode_pb02_bucket(
    mut pairs: Vec<u64>,
    params: &BucketEncodeParams,
) -> Result<(Vec<u8>, Vec<u32>), FormatError> {
    if pairs.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }
    pairs.sort_unstable();
    pairs.dedup();

    let mut total_entries = 0usize;
    let mut prev_key = u32::MAX;
    for &pair in &pairs {
        let key = (pair >> 32) as u32;
        if key >= (1 << 24) {
            return Err(FormatError::Corrupt {
                reason: "pb02 key exceeds 24-bit range",
            });
        }
        if total_entries == 0 || key != prev_key {
            total_entries += 1;
            prev_key = key;
        }
    }
    if total_entries > MAX_PB02_ENTRY_COUNT {
        return Err(FormatError::BoundsExceeded {
            reason: "pb02 bucket entry count exceeds MAX_PB02_ENTRY_COUNT",
        });
    }
    let dir_bytes = 4 + total_entries * 4 + (total_entries + 1) * 4;
    if dir_bytes + total_entries > MAX_POSTING_BUCKET_RAW_BYTES {
        return Err(FormatError::BoundsExceeded {
            reason: "pb02 bucket directory exceeds MAX_POSTING_BUCKET_RAW_BYTES",
        });
    }

    let mut keys = Vec::with_capacity(total_entries);
    let mut offsets = Vec::with_capacity(total_entries + 1);
    offsets.push(0u32);
    let mut payload_blob = Vec::new();
    let mut bucket_hashes = if params.collect_hashes {
        Vec::with_capacity(total_entries)
    } else {
        Vec::new()
    };

    let mut ids = Vec::new();
    let mut fids = Vec::new();
    let mut delta_scratch = Vec::new();
    let mut bitset_scratch = Vec::new();

    let mut run_start = 0usize;
    let mut entry_idx = 0usize;
    while run_start < pairs.len() {
        let key = (pairs[run_start] >> 32) as u32;
        let mut run_end = run_start + 1;
        while run_end < pairs.len() && ((pairs[run_end] >> 32) as u32) == key {
            run_end += 1;
        }

        ids.clear();
        for &pair in &pairs[run_start..run_end] {
            ids.push(pair as u32);
        }
        if let Some(&last_id) = ids.last()
            && last_id >= params.unit_count
        {
            return Err(FormatError::Corrupt {
                reason: "pb02 unit id exceeds unit_count",
            });
        }

        keys.push(key);
        if params.collect_hashes {
            bucket_hashes.push(trigram_hash_key(key));
        }

        let remaining_entries = total_entries - entry_idx;
        let max_payload_for_entry = MAX_POSTING_BUCKET_RAW_BYTES
            .saturating_sub(dir_bytes)
            .saturating_sub(payload_blob.len())
            .saturating_sub(remaining_entries - 1);

        let encoded_slice: Option<&[u8]> = match params.granularity {
            PackPostingGranularity::Hybrid => {
                if ids.len() >= params.unit_count as usize {
                    None
                } else if ids.len() <= params.hybrid_chunk_limit {
                    encode_delta_payload(&ids, PB02_TAG_UNIT_DELTA, &mut delta_scratch)?;
                    let bitset_len = 1 + (params.unit_count as usize).div_ceil(8);
                    if delta_scratch.len() <= bitset_len {
                        Some(&delta_scratch)
                    } else {
                        encode_bitset_payload(
                            &ids,
                            params.unit_count,
                            PB02_TAG_UNIT_BITSET,
                            &mut bitset_scratch,
                        );
                        Some(&bitset_scratch)
                    }
                } else {
                    fids.clear();
                    for &cid in &ids {
                        let fid = *params.chunk_to_frame.get(cid as usize).ok_or(
                            FormatError::Corrupt {
                                reason: "chunk id missing from chunk_to_frame in posting builder",
                            },
                        )?;
                        if fid >= params.frame_count {
                            return Err(FormatError::Corrupt {
                                reason: "frame id exceeds frame_count in posting builder",
                            });
                        }
                        fids.push(fid);
                    }
                    fids.sort_unstable();
                    fids.dedup();
                    if fids.len() >= params.frame_count as usize
                        || fids.len() > params.frame_dense_threshold
                    {
                        None
                    } else {
                        encode_delta_payload(&fids, PB02_TAG_FRAME_DELTA, &mut delta_scratch)?;
                        let bitset_len = 1 + (params.frame_count as usize).div_ceil(8);
                        if delta_scratch.len() <= bitset_len {
                            Some(&delta_scratch)
                        } else {
                            encode_bitset_payload(
                                &fids,
                                params.frame_count,
                                PB02_TAG_FRAME_BITSET,
                                &mut bitset_scratch,
                            );
                            Some(&bitset_scratch)
                        }
                    }
                }
            }
            PackPostingGranularity::Frame
            | PackPostingGranularity::Block16
            | PackPostingGranularity::Chunk => {
                if ids.len() >= params.unit_count as usize || ids.len() > params.dense_threshold {
                    None
                } else {
                    encode_delta_payload(&ids, PB02_TAG_UNIT_DELTA, &mut delta_scratch)?;
                    let bitset_len = 1 + (params.unit_count as usize).div_ceil(8);
                    if delta_scratch.len() <= bitset_len {
                        Some(&delta_scratch)
                    } else if params.allow_unit_bitset {
                        encode_bitset_payload(
                            &ids,
                            params.unit_count,
                            PB02_TAG_UNIT_BITSET,
                            &mut bitset_scratch,
                        );
                        Some(&bitset_scratch)
                    } else {
                        None
                    }
                }
            }
        };

        match encoded_slice {
            Some(slice) if slice.len() <= max_payload_for_entry => {
                payload_blob.extend_from_slice(slice);
            }
            _ => {
                payload_blob.push(PB02_TAG_ALL);
            }
        }
        offsets.push(payload_blob.len() as u32);

        run_start = run_end;
        entry_idx += 1;
    }

    let raw_body_len = dir_bytes + payload_blob.len();
    let mut raw_body = Vec::with_capacity(raw_body_len);
    raw_body.extend_from_slice(&(total_entries as u32).to_le_bytes());
    for k in keys {
        raw_body.extend_from_slice(&k.to_le_bytes());
    }
    for off in offsets {
        raw_body.extend_from_slice(&off.to_le_bytes());
    }
    raw_body.extend_from_slice(&payload_blob);

    #[cfg(not(miri))]
    let (actual_codec, stored_body) = compress_guarded(&raw_body, Codec::Zstd, PB02_ZSTD_LEVEL)?;
    #[cfg(miri)]
    let (actual_codec, stored_body) = (Codec::None, raw_body);

    let flags: u16 = if actual_codec == Codec::Zstd {
        PB02_FLAG_ZSTD
    } else {
        0
    };
    let mut out = Vec::with_capacity(PB02_HEADER_LEN + stored_body.len() + 4);
    out.extend_from_slice(&POSTING_BUCKET_MAGIC);
    out.extend_from_slice(&flags.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&(raw_body_len as u32).to_le_bytes());
    out.extend_from_slice(&stored_body);
    let crc = crc32c::crc32c(&out);
    out.extend_from_slice(&crc.to_le_bytes());
    Ok((out, bucket_hashes))
}

#[cfg(feature = "write")]
impl PostingBuilder {
    /// Creates an empty 1024-shard builder for the given posting granularity.
    pub(crate) fn new(granularity: PackPostingGranularity) -> Self {
        Self {
            granularity,
            shards: (0..usize::from(MAX_POSTING_BUCKETS))
                .map(|_| Vec::new())
                .collect(),
        }
    }

    /// Appends one frame's extracted trigram keys into the 1024 shards.
    pub(crate) fn push_frame(
        &mut self,
        frame_id: u32,
        first_chunk_id: u32,
        input: FramePostingInput,
    ) {
        let shard_mask = usize::from(MAX_POSTING_BUCKETS) - 1;
        match input {
            FramePostingInput::Frame(keys) => {
                let unit_id = match self.granularity {
                    PackPostingGranularity::Frame => frame_id,
                    PackPostingGranularity::Chunk | PackPostingGranularity::Hybrid => {
                        first_chunk_id
                    }
                    PackPostingGranularity::Block16 => first_chunk_id >> BLOCK16_SHIFT,
                };
                for key in keys {
                    let shard = (trigram_hash_key(key) as usize) & shard_mask;
                    self.shards[shard].push((u64::from(key) << 32) | u64::from(unit_id));
                }
            }
            FramePostingInput::Chunk { chunk_keys, .. } => {
                for (local_idx, key) in chunk_keys {
                    let cid = first_chunk_id.saturating_add(local_idx);
                    let unit_id = match self.granularity {
                        PackPostingGranularity::Frame => frame_id,
                        PackPostingGranularity::Chunk | PackPostingGranularity::Hybrid => cid,
                        PackPostingGranularity::Block16 => cid >> BLOCK16_SHIFT,
                    };
                    let shard = (trigram_hash_key(key) as usize) & shard_mask;
                    self.shards[shard].push((u64::from(key) << 32) | u64::from(unit_id));
                }
            }
        }
    }

    /// Appends one chunk-edge byte slice for `unit_id`, applying SIMD ASCII lowercasing plus
    /// conditional `K`/`ſ` folding (matching [`extract_frame_trigram_keys`] and
    /// [`TrigramBloom::insert_bytes_ilike_folded`]).
    pub(crate) fn push_bytes_ilike_folded(&mut self, unit_id: u32, bytes: &[u8]) {
        if bytes.len() < 3 {
            return;
        }
        let shard_mask = usize::from(MAX_POSTING_BUCKETS) - 1;
        let mut push_folded = |folded: &[u8]| {
            for w in folded.windows(3) {
                let key = trigram_key_u24(w[0], w[1], w[2]);
                let shard = (trigram_hash_key(key) as usize) & shard_mask;
                self.shards[shard].push((u64::from(key) << 32) | u64::from(unit_id));
            }
        };
        if bytes.len() <= 64 {
            let mut stack_buf = [0u8; 64];
            for (dst, &b) in stack_buf.iter_mut().zip(bytes.iter()) {
                *dst = b.to_ascii_lowercase();
            }
            push_folded(&stack_buf[..bytes.len()]);
        } else {
            let mut lowered = Vec::new();
            ascii_lowercase_into(bytes, &mut lowered);
            push_folded(&lowered);
        }
        if contains_kelvin_or_long_s(bytes) {
            let mut ks_folded = Vec::new();
            ascii_lowercase_fold_ks_into(bytes, &mut ks_folded);
            push_folded(&ks_folded);
        }
    }

    /// Sorts, deduplicates, hybrid-downgrades, and encodes all buckets in parallel across `write_threads`.
    pub(crate) fn finish(
        self,
        unit_count: u32,
        frame_count: u32,
        chunk_to_frame: &[u32],
        pack_bloom_bytes: usize,
        write_threads: usize,
    ) -> Result<(Vec<u8>, PostingIndexMeta, Option<TrigramBloom>), FormatError> {
        self.finish_with_options(
            unit_count,
            frame_count,
            chunk_to_frame,
            pack_bloom_bytes,
            write_threads,
            PostingFinishOptions::default(),
        )
    }

    /// Sorts, deduplicates, hybrid-downgrades, and encodes all buckets in parallel across
    /// `write_threads` using [`PostingFinishOptions`].
    pub(crate) fn finish_with_options(
        self,
        unit_count: u32,
        frame_count: u32,
        chunk_to_frame: &[u32],
        pack_bloom_bytes: usize,
        write_threads: usize,
        options: PostingFinishOptions,
    ) -> Result<(Vec<u8>, PostingIndexMeta, Option<TrigramBloom>), FormatError> {
        if let Some(nb) = options.forced_buckets
            && (!nb.is_power_of_two() || !(1..=MAX_POSTING_BUCKETS).contains(&nb))
        {
            return Err(FormatError::Corrupt {
                reason: "invalid forced posting bucket count",
            });
        }
        let unindexed_meta = PostingIndexMeta {
            granularity: self.granularity,
            unit_count,
            num_buckets: 0,
            bucket_offsets: Vec::new(),
        };
        if unit_count == 0 {
            return Ok((Vec::new(), unindexed_meta, None));
        }
        if self.shards.iter().all(Vec::is_empty) {
            let empty_meta = match options.forced_buckets {
                Some(nb) => PostingIndexMeta {
                    granularity: self.granularity,
                    unit_count,
                    num_buckets: nb,
                    bucket_offsets: vec![0u32; usize::from(nb) + 1],
                },
                None => unindexed_meta,
            };
            return Ok((Vec::new(), empty_meta, None));
        }

        let num_buckets = if let Some(nb) = options.forced_buckets {
            nb
        } else {
            let mut sample_keys = Vec::new();
            for shard in self.shards.iter().take(16) {
                for &pair in shard {
                    sample_keys.push((pair >> 32) as u32);
                }
            }
            sample_keys.sort_unstable();
            sample_keys.dedup();
            let est_unique_keys = sample_keys.len().saturating_mul(64);
            (est_unique_keys / 384)
                .next_power_of_two()
                .clamp(16, MAX_AUTO_POSTING_BUCKETS) as u16
        };

        let nb = usize::from(num_buckets);
        let buckets: Vec<Vec<u64>> = if nb == usize::from(MAX_POSTING_BUCKETS) {
            self.shards
        } else {
            let mut merged = (0..nb).map(|_| Vec::new()).collect::<Vec<_>>();
            for (s, mut shard) in self.shards.into_iter().enumerate() {
                if shard.is_empty() {
                    continue;
                }
                let b = s & (nb - 1);
                if merged[b].is_empty() {
                    merged[b] = shard;
                } else {
                    merged[b].append(&mut shard);
                }
            }
            merged
        };

        let dense_threshold =
            options
                .dense_threshold_override
                .unwrap_or_else(|| match self.granularity {
                    PackPostingGranularity::Frame => ((unit_count as usize) * 90 / 100).max(64),
                    PackPostingGranularity::Block16 => ((unit_count as usize) * 60 / 100).max(64),
                    PackPostingGranularity::Chunk => ((unit_count as usize) * 35 / 100).max(64),
                    PackPostingGranularity::Hybrid => 0,
                });
        let hybrid_chunk_limit = (unit_count as usize / 100).clamp(64, 2_048);
        let frame_dense_threshold = ((frame_count as usize) * 90 / 100).max(64);
        let c2f = if self.granularity == PackPostingGranularity::Hybrid {
            Arc::new(chunk_to_frame.to_vec())
        } else {
            Arc::new(Vec::new())
        };
        let params = Arc::new(BucketEncodeParams {
            granularity: self.granularity,
            unit_count,
            frame_count,
            dense_threshold,
            hybrid_chunk_limit,
            frame_dense_threshold,
            allow_unit_bitset: options.allow_unit_bitset,
            chunk_to_frame: c2f,
            collect_hashes: pack_bloom_bytes > 0,
        });

        let results = parallel_map_in_order_static(buckets, write_threads, move |pairs| {
            encode_pb02_bucket(pairs, &params)
        })?;

        let total_bytes: usize = results.iter().map(|(b, _)| b.len()).sum();
        if total_bytes > MAX_POSTING_INDEX_BYTES {
            return Ok((Vec::new(), unindexed_meta, None));
        }

        let mut posting_bytes = Vec::with_capacity(total_bytes);
        let mut bucket_offsets = Vec::with_capacity(nb + 1);
        bucket_offsets.push(0u32);
        let mut pack_bloom = if pack_bloom_bytes > 0 {
            Some(TrigramBloom::new(pack_bloom_bytes))
        } else {
            None
        };
        for (bucket_bytes, hashes) in results {
            posting_bytes.extend_from_slice(&bucket_bytes);
            bucket_offsets.push(posting_bytes.len() as u32);
            if let Some(bloom) = pack_bloom.as_mut() {
                bloom.insert_hashes(&hashes);
            }
        }

        let meta = PostingIndexMeta {
            granularity: self.granularity,
            unit_count,
            num_buckets,
            bucket_offsets,
        };
        Ok((posting_bytes, meta, pack_bloom))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn slice_bucket(bytes: &[u8], meta: &PostingIndexMeta, key: u32) -> PostingBucket {
        let b = posting_bucket_for_key(key, meta.num_buckets) as usize;
        let start = meta.bucket_offsets[b] as usize;
        let end = meta.bucket_offsets[b + 1] as usize;
        PostingBucket::decode(&bytes[start..end]).unwrap()
    }

    fn key3(a: u8, b: u8, c: u8) -> u32 {
        trigram_key_u24(a, b, c)
    }

    fn build_single_bucket_bytes(raw_body: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(PB02_HEADER_LEN + raw_body.len() + 4);
        out.extend_from_slice(&POSTING_BUCKET_MAGIC);
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&(raw_body.len() as u32).to_le_bytes());
        out.extend_from_slice(raw_body);
        let crc = crc32c::crc32c(&out);
        out.extend_from_slice(&crc.to_le_bytes());
        out
    }

    #[test]
    fn parse_mode_all_five_modes_and_default() {
        assert_eq!(
            PackPostingGranularity::parse_mode("frame"),
            (PackPostingGranularity::Frame, None, "frame")
        );
        assert_eq!(
            PackPostingGranularity::parse_mode("frame16"),
            (
                PackPostingGranularity::Frame,
                Some(FRAME16_CAP_BYTES),
                "frame16"
            )
        );
        assert_eq!(
            PackPostingGranularity::parse_mode("frame64"),
            (
                PackPostingGranularity::Frame,
                Some(FRAME64_CAP_BYTES),
                "frame64"
            )
        );
        assert_eq!(
            PackPostingGranularity::parse_mode("  BLOCK16 "),
            (PackPostingGranularity::Block16, None, "block16")
        );
        assert_eq!(
            PackPostingGranularity::parse_mode("block16_16"),
            (
                PackPostingGranularity::Block16,
                Some(FRAME16_CAP_BYTES),
                "block16_16"
            )
        );
        assert_eq!(
            PackPostingGranularity::parse_mode("Hybrid"),
            (PackPostingGranularity::Hybrid, None, "hybrid")
        );
        assert_eq!(
            PackPostingGranularity::parse_mode("chunk"),
            (PackPostingGranularity::Chunk, None, "chunk")
        );
        assert_eq!(
            PackPostingGranularity::parse_mode("chunk16"),
            (
                PackPostingGranularity::Chunk,
                Some(FRAME16_CAP_BYTES),
                "chunk16"
            )
        );
        assert_eq!(
            PackPostingGranularity::parse_mode("unknown-mode"),
            (
                PackPostingGranularity::Frame,
                Some(FRAME16_CAP_BYTES),
                "frame16"
            )
        );
        assert_eq!(
            PackPostingGranularity::parse_mode(""),
            (
                PackPostingGranularity::Frame,
                Some(FRAME16_CAP_BYTES),
                "frame16"
            )
        );
    }

    #[test]
    fn parse_mode_defaults_to_frame16_and_supports_opt_in_adaptive_modes() {
        assert_eq!(
            PackPostingGranularity::parse_mode(""),
            (
                PackPostingGranularity::Frame,
                Some(FRAME16_CAP_BYTES),
                "frame16"
            )
        );
        assert_eq!(
            PackPostingGranularity::parse_mode("unknown"),
            (
                PackPostingGranularity::Frame,
                Some(FRAME16_CAP_BYTES),
                "frame16"
            )
        );
        assert_eq!(
            PackPostingGranularity::parse_mode("adaptive"),
            (PackPostingGranularity::Frame, None, "adaptive")
        );
        assert_eq!(
            PackPostingGranularity::parse_mode("adaptive32"),
            (
                PackPostingGranularity::Frame,
                Some(FRAME32_CAP_BYTES),
                "adaptive32"
            )
        );
        assert_eq!(
            PackPostingGranularity::parse_mode("frame16"),
            (
                PackPostingGranularity::Frame,
                Some(FRAME16_CAP_BYTES),
                "frame16"
            )
        );
        assert_eq!(
            PackPostingGranularity::parse_mode("frame32"),
            (
                PackPostingGranularity::Frame,
                Some(FRAME32_CAP_BYTES),
                "frame32"
            )
        );
        assert_eq!(
            PackPostingGranularity::parse_mode("frame64"),
            (
                PackPostingGranularity::Frame,
                Some(FRAME64_CAP_BYTES),
                "frame64"
            )
        );
    }

    #[test]
    fn pb02_roundtrip_all_modes_frame_block16_hybrid_chunk() {
        let frames: Vec<&[u8]> = (0..40)
            .map(|i| match i {
                3 => b"alpha rare_needle_xyz tail".as_slice(),
                17 => b"beta rare_needle_xyz mid".as_slice(),
                33 => b"gamma common_word_abc".as_slice(),
                _ => b"filler_row_with_common_word_abc_0123456789".as_slice(),
            })
            .collect();

        for granularity in [
            PackPostingGranularity::Frame,
            PackPostingGranularity::Block16,
            PackPostingGranularity::Hybrid,
            PackPostingGranularity::Chunk,
        ] {
            let mut builder = PostingBuilder::new(granularity);
            let mut chunk_to_frame = Vec::new();
            for (fid, payload) in frames.iter().enumerate() {
                let chunks = [(0u32, payload.len() as u32)];
                let input = extract_frame_trigram_keys(payload, &chunks, granularity, true);
                builder.push_frame(fid as u32, fid as u32, input);
                chunk_to_frame.push(fid as u32);
            }
            let unit_count = match granularity {
                PackPostingGranularity::Frame
                | PackPostingGranularity::Chunk
                | PackPostingGranularity::Hybrid => frames.len() as u32,
                PackPostingGranularity::Block16 => (frames.len() as u32).div_ceil(16),
            };
            let (bytes, meta, bloom) = builder
                .finish(unit_count, frames.len() as u32, &chunk_to_frame, 16_384, 2)
                .unwrap();
            assert!(!bytes.is_empty());
            assert_eq!(meta.granularity, granularity);
            assert_eq!(meta.unit_count, unit_count);
            let bloom = bloom.unwrap();

            for b in 0..usize::from(meta.num_buckets) {
                let s = meta.bucket_offsets[b] as usize;
                let e = meta.bucket_offsets[b + 1] as usize;
                let bucket = PostingBucket::decode(&bytes[s..e]).unwrap();
                bucket
                    .verify_all_entries(unit_count, frames.len() as u32, granularity)
                    .unwrap();
            }

            let rare_k = key3(b'x', b'y', b'z');
            assert!(bloom.may_contain_hash(trigram_hash_key(rare_k)));
            let bucket = slice_bucket(&bytes, &meta, rare_k);
            let entry = bucket.lookup(rare_k, granularity).unwrap().unwrap();
            let expected_units = match granularity {
                PackPostingGranularity::Block16 => vec![3 >> 4, 17 >> 4],
                _ => vec![3, 17],
            };
            let inter = intersect_posting_probes(
                &[entry],
                &[],
                unit_count,
                frames.len() as u32,
                granularity,
                |cid| chunk_to_frame.get(cid as usize).copied(),
            )
            .unwrap();
            match inter {
                PostingIntersection::UnitIds(ids) => assert_eq!(ids, expected_units),
                PostingIntersection::UnitBitset(bits) => {
                    let got: Vec<u32> = (0..unit_count)
                        .filter(|&uid| bitset_get_bytes(&bits, uid as usize))
                        .collect();
                    assert_eq!(got, expected_units);
                }
                other => panic!("unexpected intersection variant: {other:?}"),
            }
            let decoded =
                decode_disjoint_entry(entry, unit_count, frames.len() as u32, granularity).unwrap();
            assert!(decoded.contains_any(&[expected_units[1]], &[]));
            assert!(!decoded.contains_any(&[2], &[]));
        }
    }

    #[test]
    fn pb02_frame_dense_threshold_90pct_promotes_95pct_and_retains_80pct() {
        let total_frames = 200u32;
        let mut builder = PostingBuilder::new(PackPostingGranularity::Frame);
        let k_80 = key3(b'm', b'i', b'd');
        let k_95 = key3(b'h', b'o', b't');
        let k_sel = key3(b's', b'e', b'l');

        for fid in 0..total_frames {
            let mut keys = Vec::new();
            if fid < 160 {
                keys.push(k_80);
            }
            if fid < 190 {
                keys.push(k_95);
            }
            if matches!(fid, 10 | 50 | 170 | 195) {
                keys.push(k_sel);
            }
            builder.push_frame(fid, fid, FramePostingInput::Frame(keys));
        }

        let (bytes, meta, _) = builder
            .finish(total_frames, total_frames, &[], 0, 1)
            .unwrap();
        let b80 = slice_bucket(&bytes, &meta, k_80);
        let e80 = b80
            .lookup(k_80, PackPostingGranularity::Frame)
            .unwrap()
            .unwrap();
        assert!(matches!(
            e80,
            PostingEntryRef::UnitDelta(_) | PostingEntryRef::UnitBitset(_)
        ));

        let b95 = slice_bucket(&bytes, &meta, k_95);
        let e95 = b95
            .lookup(k_95, PackPostingGranularity::Frame)
            .unwrap()
            .unwrap();
        assert!(matches!(e95, PostingEntryRef::All));

        let b_sel = slice_bucket(&bytes, &meta, k_sel);
        let e_sel = b_sel
            .lookup(k_sel, PackPostingGranularity::Frame)
            .unwrap()
            .unwrap();

        let inter_all = intersect_posting_probes(
            &[e80, e95, e_sel],
            &[],
            total_frames,
            total_frames,
            PackPostingGranularity::Frame,
            Some,
        )
        .unwrap();
        match inter_all {
            PostingIntersection::UnitIds(ids) => assert_eq!(ids, vec![10, 50]),
            PostingIntersection::UnitBitset(bits) => {
                let got: Vec<u32> = (0..total_frames)
                    .filter(|&uid| bitset_get_bytes(&bits, uid as usize))
                    .collect();
                assert_eq!(got, vec![10, 50]);
            }
            other => panic!("unexpected intersection variant: {other:?}"),
        }

        let inter_sel = intersect_posting_probes(
            &[e95, e_sel],
            &[],
            total_frames,
            total_frames,
            PackPostingGranularity::Frame,
            Some,
        )
        .unwrap();
        match inter_sel {
            PostingIntersection::UnitIds(ids) => assert_eq!(ids, vec![10, 50, 170, 195]),
            PostingIntersection::UnitBitset(bits) => {
                let got: Vec<u32> = (0..total_frames)
                    .filter(|&uid| bitset_get_bytes(&bits, uid as usize))
                    .collect();
                assert_eq!(got, vec![10, 50, 170, 195]);
            }
            other => panic!("unexpected intersection variant: {other:?}"),
        }
    }

    #[test]
    fn pb02_auto_buckets_capped_at_128() {
        let mut builder = PostingBuilder::new(PackPostingGranularity::Frame);
        builder.push_frame(0, 0, FramePostingInput::Frame((0..50_000u32).collect()));
        builder.push_frame(
            1,
            1,
            FramePostingInput::Frame((50_000..100_000u32).collect()),
        );
        let (_bytes, meta, _) = builder.finish(10, 10, &[], 0, 2).unwrap();
        assert!(meta.num_buckets.is_power_of_two());
        assert!((16..=128).contains(&meta.num_buckets));
        assert_eq!(meta.num_buckets, 128);

        let mut forced_builder = PostingBuilder::new(PackPostingGranularity::Frame);
        forced_builder.push_frame(0, 0, FramePostingInput::Frame((0..1_000u32).collect()));
        let (_f_bytes, forced_meta, _) = forced_builder
            .finish_with_options(
                10,
                10,
                &[],
                0,
                1,
                PostingFinishOptions {
                    forced_buckets: Some(512),
                    ..PostingFinishOptions::default()
                },
            )
            .unwrap();
        assert_eq!(forced_meta.num_buckets, 512);
    }

    #[test]
    fn pb02_allow_unit_bitset_false_promotes_to_all_instead_of_emitting_bitset() {
        let unit_count = 10_000u32;
        let k_dense = key3(b'b', b'n', b'd');
        let k_sparse = key3(b'r', b'a', b'r');
        let mut builder = PostingBuilder::new(PackPostingGranularity::Chunk);
        for i in 0..1_500u32 {
            let uid = i * 6;
            let mut keys = vec![k_dense];
            if i < 3 {
                keys.push(k_sparse);
            }
            builder.push_frame(
                0,
                uid,
                FramePostingInput::Chunk {
                    frame_distinct_keys: 0,
                    chunk_keys: keys.into_iter().map(|k| (0, k)).collect(),
                },
            );
        }

        let (bytes, meta, _) = builder
            .finish_with_options(
                unit_count,
                1,
                &[],
                0,
                1,
                PostingFinishOptions {
                    forced_buckets: None,
                    dense_threshold_override: Some(2_000),
                    allow_unit_bitset: false,
                },
            )
            .unwrap();

        let b_dense = slice_bucket(&bytes, &meta, k_dense);
        let e_dense = b_dense
            .lookup(k_dense, PackPostingGranularity::Chunk)
            .unwrap()
            .unwrap();
        assert!(matches!(e_dense, PostingEntryRef::All));

        let b_sparse = slice_bucket(&bytes, &meta, k_sparse);
        let e_sparse = b_sparse
            .lookup(k_sparse, PackPostingGranularity::Chunk)
            .unwrap()
            .unwrap();
        assert!(matches!(e_sparse, PostingEntryRef::UnitDelta(_)));
    }

    #[test]
    fn pb02_hybrid_downgrades_hot_key_to_frame_bitset_and_small_pack_all() {
        // 4_096 chunks across 512 frames (8 chunks/frame): hybrid_chunk_limit = (4096/100).clamp(64,2048) = 64.
        let num_frames = 512u32;
        let chunks_per_frame = 8u32;
        let num_chunks = num_frames * chunks_per_frame;
        let mut chunk_to_frame = Vec::with_capacity(num_chunks as usize);
        let mut builder = PostingBuilder::new(PackPostingGranularity::Hybrid);

        let k_rare = key3(b'r', b'a', b'r');
        let k_warm = key3(b'w', b'r', b'm');
        let k_all = key3(b'a', b'l', b'l');

        for fid in 0..num_frames {
            let mut chunk_keys = Vec::new();
            for local in 0..chunks_per_frame {
                chunk_to_frame.push(fid);
                if fid < 5 && local == 0 {
                    chunk_keys.push((local, k_rare));
                }
                if fid < 200 && local == 0 {
                    chunk_keys.push((local, k_warm));
                }
                if fid < 480 && local == 0 {
                    chunk_keys.push((local, k_all));
                }
            }
            if !chunk_keys.is_empty() {
                builder.push_frame(
                    fid,
                    fid * chunks_per_frame,
                    FramePostingInput::Chunk {
                        frame_distinct_keys: 0,
                        chunk_keys,
                    },
                );
            }
        }

        let (bytes, meta, _) = builder
            .finish(num_chunks, num_frames, &chunk_to_frame, 0, 2)
            .unwrap();
        let br = slice_bucket(&bytes, &meta, k_rare);
        let er = br
            .lookup(k_rare, PackPostingGranularity::Hybrid)
            .unwrap()
            .unwrap();
        assert!(matches!(er, PostingEntryRef::UnitDelta(_)));

        let bw = slice_bucket(&bytes, &meta, k_warm);
        let ew = bw
            .lookup(k_warm, PackPostingGranularity::Hybrid)
            .unwrap()
            .unwrap();
        assert!(matches!(ew, PostingEntryRef::FrameBitset(_)));

        let ba = slice_bucket(&bytes, &meta, k_all);
        let ea = ba
            .lookup(k_all, PackPostingGranularity::Hybrid)
            .unwrap()
            .unwrap();
        assert!(matches!(ea, PostingEntryRef::All));

        // Small pack: unit_count = 1 -> ids.len() >= unit_count downgrades to All.
        let mut small_b = PostingBuilder::new(PackPostingGranularity::Hybrid);
        small_b.push_frame(
            0,
            0,
            FramePostingInput::Chunk {
                frame_distinct_keys: 1,
                chunk_keys: vec![(0, k_rare)],
            },
        );
        let (s_bytes, s_meta, _) = small_b.finish(1, 1, &[0], 0, 1).unwrap();
        let bs = slice_bucket(&s_bytes, &s_meta, k_rare);
        let es = bs
            .lookup(k_rare, PackPostingGranularity::Hybrid)
            .unwrap()
            .unwrap();
        assert!(matches!(es, PostingEntryRef::All));
    }

    #[test]
    fn pb02_intersect_and_disjunctive_union_all_combinations() {
        let mut d_cids_a = Vec::new();
        encode_delta_payload(&[1, 3, 5, 9, 12], PB02_TAG_UNIT_DELTA, &mut d_cids_a).unwrap();
        let mut d_cids_b = Vec::new();
        encode_delta_payload(&[3, 9, 10], PB02_TAG_UNIT_DELTA, &mut d_cids_b).unwrap();

        let mut b_u1 = Vec::new();
        encode_bitset_payload(&[0, 1, 3, 5, 8, 9, 14], 16, PB02_TAG_UNIT_BITSET, &mut b_u1);
        let mut b_u2 = Vec::new();
        encode_bitset_payload(&[1, 3, 9, 15], 16, PB02_TAG_UNIT_BITSET, &mut b_u2);

        let mut b_frame = Vec::new();
        encode_bitset_payload(&[0, 2], 4, PB02_TAG_FRAME_BITSET, &mut b_frame);
        let mut d_frame = Vec::new();
        encode_delta_payload(&[2], PB02_TAG_FRAME_DELTA, &mut d_frame).unwrap();

        // 16 chunks mapped across 4 frames (4 chunks per frame: frame = cid / 4).
        let c2f = |cid: u32| -> Option<u32> { (cid < 16).then_some(cid / 4) };

        // UnitBitset & UnitBitset -> [1, 3, 9]
        let r_bb = intersect_posting_probes(
            &[
                PostingEntryRef::UnitBitset(&b_u1[1..]),
                PostingEntryRef::UnitBitset(&b_u2[1..]),
            ],
            &[],
            16,
            4,
            PackPostingGranularity::Chunk,
            c2f,
        )
        .unwrap();
        match r_bb {
            PostingIntersection::UnitBitset(bits) => {
                assert!(bitset_get_bytes(&bits, 1));
                assert!(bitset_get_bytes(&bits, 3));
                assert!(bitset_get_bytes(&bits, 9));
                assert!(!bitset_get_bytes(&bits, 5));
            }
            other => panic!("expected UnitBitset, got {other:?}"),
        }

        // UnitDelta & UnitBitset -> UnitIds([1, 3, 9])
        let r_db = intersect_posting_probes(
            &[
                PostingEntryRef::UnitDelta(&d_cids_a[1..]),
                PostingEntryRef::UnitBitset(&b_u2[1..]),
            ],
            &[],
            16,
            4,
            PackPostingGranularity::Chunk,
            c2f,
        )
        .unwrap();
        assert!(matches!(r_db, PostingIntersection::UnitIds(ref v) if v == &[1, 3, 9]));

        // Hybrid UnitBitset & FrameBitset -> filters UnitBitset in place without unpacking!
        // b_u1 has {0,1,3,5,8,9,14}; b_frame has frames {0,2} => cids in [0..4) or [8..12) => {0,1,3,8,9}.
        let r_hybrid = intersect_posting_probes(
            &[
                PostingEntryRef::UnitBitset(&b_u1[1..]),
                PostingEntryRef::FrameBitset(&b_frame[1..]),
            ],
            &[],
            16,
            4,
            PackPostingGranularity::Hybrid,
            c2f,
        )
        .unwrap();
        match r_hybrid {
            PostingIntersection::UnitBitset(bits) => {
                let got: Vec<u32> = (0..16)
                    .filter(|&cid| bitset_get_bytes(&bits, cid as usize))
                    .collect();
                assert_eq!(got, vec![0, 1, 3, 8, 9]);
            }
            other => panic!("expected UnitBitset, got {other:?}"),
        }

        // Mixed disjunctive group: UnitDelta({3,9,10}) | FrameBitset({2} -> cids 8..12)
        // Union frames = {0, 2}; intersected with UnitDelta({1,3,5,9,12}) => cids in frames 0,2 => [1, 3, 9].
        let r_mixed_disj = intersect_posting_probes(
            &[PostingEntryRef::UnitDelta(&d_cids_a[1..])],
            &[vec![
                PostingEntryRef::UnitDelta(&d_cids_b[1..]),
                PostingEntryRef::FrameBitset(&b_frame[1..]),
            ]],
            16,
            4,
            PackPostingGranularity::Hybrid,
            c2f,
        )
        .unwrap();
        assert!(matches!(r_mixed_disj, PostingIntersection::UnitIds(ref v) if v == &[1, 3, 9]));

        // Disjunctive group containing All is skipped; empty disjunctive group returns Empty.
        let r_skip_all = intersect_posting_probes(
            &[],
            &[vec![
                PostingEntryRef::All,
                PostingEntryRef::UnitDelta(&d_cids_a[1..]),
            ]],
            16,
            4,
            PackPostingGranularity::Chunk,
            c2f,
        )
        .unwrap();
        assert!(matches!(r_skip_all, PostingIntersection::All));

        let r_empty_group = intersect_posting_probes(
            &[PostingEntryRef::FrameDelta(&d_frame[1..])],
            &[vec![]],
            16,
            4,
            PackPostingGranularity::Hybrid,
            c2f,
        )
        .unwrap();
        assert!(matches!(r_empty_group, PostingIntersection::Empty));
    }

    #[test]
    fn pb02_corruption_oom_and_granularity_mismatch_rejected() {
        assert_eq!(PostingBucket::decode(&[]).unwrap(), PostingBucket::empty());

        // Valid single-entry bucket baseline.
        let mut raw = Vec::new();
        raw.extend_from_slice(&1u32.to_le_bytes()); // entry_count = 1
        raw.extend_from_slice(&42u32.to_le_bytes()); // key = 42
        raw.extend_from_slice(&0u32.to_le_bytes()); // offset[0] = 0
        raw.extend_from_slice(&1u32.to_le_bytes()); // offset[1] = 1
        raw.push(PB02_TAG_ALL);
        let valid_bucket = build_single_bucket_bytes(&raw);

        // 1. Bad magic
        let mut bad_magic = valid_bucket.clone();
        bad_magic[0] = b'X';
        assert!(matches!(
            PostingBucket::decode(&bad_magic),
            Err(FormatError::Corrupt { .. })
        ));

        // 2. Bad CRC
        let mut bad_crc = valid_bucket.clone();
        let last = bad_crc.len() - 1;
        bad_crc[last] ^= 0xFF;
        assert!(matches!(
            PostingBucket::decode(&bad_crc),
            Err(FormatError::ChecksumMismatch { .. })
        ));

        // 3. Unknown flags (recomputed CRC)
        let mut bad_flags = valid_bucket.clone();
        bad_flags[4..6].copy_from_slice(&0x0002u16.to_le_bytes());
        let crc = crc32c::crc32c(&bad_flags[..bad_flags.len() - 4]);
        let end = bad_flags.len();
        bad_flags[end - 4..].copy_from_slice(&crc.to_le_bytes());
        assert!(matches!(
            PostingBucket::decode(&bad_flags),
            Err(FormatError::Corrupt { .. })
        ));

        // 4. raw_body_len > 16 MiB
        let mut bad_len = valid_bucket;
        bad_len[8..12].copy_from_slice(&((MAX_POSTING_BUCKET_RAW_BYTES + 1) as u32).to_le_bytes());
        let crc = crc32c::crc32c(&bad_len[..bad_len.len() - 4]);
        let end = bad_len.len();
        bad_len[end - 4..].copy_from_slice(&crc.to_le_bytes());
        assert!(matches!(
            PostingBucket::decode(&bad_len),
            Err(FormatError::BoundsExceeded { .. })
        ));

        // 5. Unsorted keys
        let mut raw_unsorted = Vec::new();
        raw_unsorted.extend_from_slice(&2u32.to_le_bytes());
        raw_unsorted.extend_from_slice(&10u32.to_le_bytes());
        raw_unsorted.extend_from_slice(&10u32.to_le_bytes());
        raw_unsorted.extend_from_slice(&0u32.to_le_bytes());
        raw_unsorted.extend_from_slice(&1u32.to_le_bytes());
        raw_unsorted.extend_from_slice(&2u32.to_le_bytes());
        raw_unsorted.extend_from_slice(&[PB02_TAG_ALL, PB02_TAG_ALL]);
        assert!(matches!(
            PostingBucket::decode(&build_single_bucket_bytes(&raw_unsorted)),
            Err(FormatError::Corrupt { .. })
        ));

        // 6. Key >= 1 << 24
        let mut raw_big_key = Vec::new();
        raw_big_key.extend_from_slice(&1u32.to_le_bytes());
        raw_big_key.extend_from_slice(&(1u32 << 24).to_le_bytes());
        raw_big_key.extend_from_slice(&0u32.to_le_bytes());
        raw_big_key.extend_from_slice(&1u32.to_le_bytes());
        raw_big_key.push(PB02_TAG_ALL);
        assert!(matches!(
            PostingBucket::decode(&build_single_bucket_bytes(&raw_big_key)),
            Err(FormatError::Corrupt { .. })
        ));

        // 7. Non-monotonic offsets
        let mut raw_bad_off = Vec::new();
        raw_bad_off.extend_from_slice(&2u32.to_le_bytes());
        raw_bad_off.extend_from_slice(&1u32.to_le_bytes());
        raw_bad_off.extend_from_slice(&2u32.to_le_bytes());
        raw_bad_off.extend_from_slice(&0u32.to_le_bytes());
        raw_bad_off.extend_from_slice(&2u32.to_le_bytes());
        raw_bad_off.extend_from_slice(&2u32.to_le_bytes());
        raw_bad_off.extend_from_slice(&[PB02_TAG_ALL, PB02_TAG_ALL]);
        assert!(matches!(
            PostingBucket::decode(&build_single_bucket_bytes(&raw_bad_off)),
            Err(FormatError::Corrupt { .. })
        ));

        // 8. Wrong offsets[last]
        let mut raw_wrong_last = Vec::new();
        raw_wrong_last.extend_from_slice(&1u32.to_le_bytes());
        raw_wrong_last.extend_from_slice(&1u32.to_le_bytes());
        raw_wrong_last.extend_from_slice(&0u32.to_le_bytes());
        raw_wrong_last.extend_from_slice(&2u32.to_le_bytes());
        raw_wrong_last.push(PB02_TAG_ALL);
        assert!(matches!(
            PostingBucket::decode(&build_single_bucket_bytes(&raw_wrong_last)),
            Err(FormatError::Corrupt { .. })
        ));

        // 9. Unknown tag & non-empty Tag All
        let mut raw_unknown_tag = Vec::new();
        raw_unknown_tag.extend_from_slice(&1u32.to_le_bytes());
        raw_unknown_tag.extend_from_slice(&1u32.to_le_bytes());
        raw_unknown_tag.extend_from_slice(&0u32.to_le_bytes());
        raw_unknown_tag.extend_from_slice(&1u32.to_le_bytes());
        raw_unknown_tag.push(99);
        let b_unknown =
            PostingBucket::decode(&build_single_bucket_bytes(&raw_unknown_tag)).unwrap();
        assert!(matches!(
            b_unknown.lookup(1, PackPostingGranularity::Frame),
            Err(FormatError::Corrupt { .. })
        ));

        let mut raw_bad_all = Vec::new();
        raw_bad_all.extend_from_slice(&1u32.to_le_bytes());
        raw_bad_all.extend_from_slice(&1u32.to_le_bytes());
        raw_bad_all.extend_from_slice(&0u32.to_le_bytes());
        raw_bad_all.extend_from_slice(&2u32.to_le_bytes());
        raw_bad_all.extend_from_slice(&[PB02_TAG_ALL, 0xAA]);
        let b_bad_all = PostingBucket::decode(&build_single_bucket_bytes(&raw_bad_all)).unwrap();
        assert!(matches!(
            b_bad_all.lookup(1, PackPostingGranularity::Frame),
            Err(FormatError::Corrupt { .. })
        ));

        // 10. FrameDelta / FrameBitset in non-Hybrid packs rejected in BOTH lookup and verify_all_entries
        let mut raw_frame_tag = Vec::new();
        raw_frame_tag.extend_from_slice(&1u32.to_le_bytes());
        raw_frame_tag.extend_from_slice(&5u32.to_le_bytes());
        raw_frame_tag.extend_from_slice(&0u32.to_le_bytes());
        raw_frame_tag.extend_from_slice(&2u32.to_le_bytes());
        raw_frame_tag.extend_from_slice(&[PB02_TAG_FRAME_BITSET, 0x01]);
        let b_frame_tag =
            PostingBucket::decode(&build_single_bucket_bytes(&raw_frame_tag)).unwrap();
        for g in [
            PackPostingGranularity::Frame,
            PackPostingGranularity::Block16,
            PackPostingGranularity::Chunk,
        ] {
            assert!(matches!(
                b_frame_tag.lookup(5, g),
                Err(FormatError::Corrupt { .. })
            ));
            assert!(matches!(
                b_frame_tag.verify_all_entries(4, 4, g),
                Err(FormatError::Corrupt { .. })
            ));
        }

        // Upfront Hybrid check even when disjunctive group contains All.
        assert!(matches!(
            intersect_posting_probes(
                &[],
                &[vec![
                    PostingEntryRef::All,
                    PostingEntryRef::FrameDelta(&[1, 0])
                ]],
                4,
                4,
                PackPostingGranularity::Frame,
                Some,
            ),
            Err(FormatError::Corrupt { .. })
        ));

        // 11. Bitset padding bits & all-zero bitset
        assert!(matches!(
            validate_bitset(&[0b1000_0001], 5),
            Err(FormatError::Corrupt { .. })
        ));
        assert!(matches!(
            validate_bitset(&[0x00], 5),
            Err(FormatError::Corrupt { .. })
        ));

        // 12. LEB128 > 5 bytes, 5th byte > 0x0F, OOM count > slice.len() - pos, out-of-range ID
        let leb_too_long = [0x80, 0x80, 0x80, 0x80, 0x80, 0x00];
        assert!(matches!(
            decode_delta_list(&leb_too_long, 100),
            Err(FormatError::Corrupt { .. })
        ));
        let leb_overflow_5th = [0x80, 0x80, 0x80, 0x80, 0x10];
        assert!(matches!(
            decode_delta_list(&leb_overflow_5th, 100),
            Err(FormatError::Corrupt { .. })
        ));
        // Claims count = 1_000_000 in 5 bytes (rejected before Vec::with_capacity!)
        let mut oom_claim = Vec::new();
        write_leb128_u32(1_000_000, &mut oom_claim);
        oom_claim.push(0);
        assert!(matches!(
            decode_delta_list(&oom_claim, 2_000_000),
            Err(FormatError::Corrupt { .. })
        ));
        // ID >= unit_count
        let mut oob_id = Vec::new();
        encode_delta_payload(&[0, 5], PB02_TAG_UNIT_DELTA, &mut oob_id).unwrap();
        assert!(matches!(
            decode_delta_list(&oob_id[1..], 5),
            Err(FormatError::Corrupt { .. })
        ));
    }

    #[test]
    fn posting_builder_extract_fold_k_and_long_s_parity() {
        // Contains Kelvin sign 'K' (U+212A) and long s 'ſ' (U+017F) as well as uppercase ASCII.
        let text = "Hello Keyword ſuper UPPER_CASE";
        let bytes = text.as_bytes();
        let chunks = [(0u32, bytes.len() as u32)];

        let frame_in =
            extract_frame_trigram_keys(bytes, &chunks, PackPostingGranularity::Frame, true);
        let chunk_in =
            extract_frame_trigram_keys(bytes, &chunks, PackPostingGranularity::Chunk, true);
        let chunk_in_skip_distinct =
            extract_frame_trigram_keys(bytes, &chunks, PackPostingGranularity::Chunk, false);
        assert_eq!(
            frame_in.frame_distinct_keys(),
            chunk_in.frame_distinct_keys()
        );
        assert_eq!(chunk_in_skip_distinct.frame_distinct_keys(), 0);

        let FramePostingInput::Frame(keys) = frame_in else {
            panic!("expected Frame input");
        };
        assert!(keys.contains(&key3(b'k', b'e', b'y')));
        assert!(keys.contains(&key3(b's', b'u', b'p')));
        assert!(keys.contains(&key3(b'u', b'p', b'p')));

        let mut builder = PostingBuilder::new(PackPostingGranularity::Frame);
        builder.push_frame(0, 0, FramePostingInput::Frame(keys));
        builder.push_frame(
            1,
            1,
            extract_frame_trigram_keys(
                b"another frame",
                &[(0, 13)],
                PackPostingGranularity::Frame,
                false,
            ),
        );
        let (p_bytes, p_meta, _) = builder.finish(2, 2, &[], 0, 1).unwrap();
        for needle_tri in [
            key3(b'k', b'e', b'y'),
            key3(b's', b'u', b'p'),
            key3(b'u', b'p', b'p'),
        ] {
            let bucket = slice_bucket(&p_bytes, &p_meta, needle_tri);
            let entry = bucket
                .lookup(needle_tri, PackPostingGranularity::Frame)
                .unwrap()
                .unwrap();
            let decoded =
                decode_disjoint_entry(entry, 2, 2, PackPostingGranularity::Frame).unwrap();
            assert!(decoded.contains_any(&[0], &[]));
        }
    }

    #[test]
    fn decoded_disjoint_entry_covers_all_variants_and_validates_hybrid() {
        let mut unit_delta = Vec::new();
        encode_delta_payload(&[1, 5, 9], PB02_TAG_UNIT_DELTA, &mut unit_delta).unwrap();
        let mut unit_bitset = Vec::new();
        encode_bitset_payload(&[2, 7], 16, PB02_TAG_UNIT_BITSET, &mut unit_bitset);
        let mut frame_delta = Vec::new();
        encode_delta_payload(&[0, 3], PB02_TAG_FRAME_DELTA, &mut frame_delta).unwrap();
        let mut frame_bitset = Vec::new();
        encode_bitset_payload(&[1, 2], 4, PB02_TAG_FRAME_BITSET, &mut frame_bitset);

        let all = decode_disjoint_entry(PostingEntryRef::All, 16, 4, PackPostingGranularity::Chunk)
            .unwrap();
        assert!(all.contains_any(&[], &[]));

        let ud = decode_disjoint_entry(
            PostingEntryRef::UnitDelta(&unit_delta[1..]),
            16,
            4,
            PackPostingGranularity::Chunk,
        )
        .unwrap();
        assert!(ud.contains_any(&[0, 5], &[]));
        assert!(!ud.contains_any(&[0, 2, 8], &[]));

        let ub = decode_disjoint_entry(
            PostingEntryRef::UnitBitset(&unit_bitset[1..]),
            16,
            4,
            PackPostingGranularity::Chunk,
        )
        .unwrap();
        assert!(ub.contains_any(&[3, 7], &[]));
        assert!(!ub.contains_any(&[1, 5], &[]));

        let fd = decode_disjoint_entry(
            PostingEntryRef::FrameDelta(&frame_delta[1..]),
            16,
            4,
            PackPostingGranularity::Hybrid,
        )
        .unwrap();
        assert!(fd.contains_any(&[], &[2, 3]));
        assert!(!fd.contains_any(&[], &[1, 2]));

        let fb = decode_disjoint_entry(
            PostingEntryRef::FrameBitset(&frame_bitset[1..]),
            16,
            4,
            PackPostingGranularity::Hybrid,
        )
        .unwrap();
        assert!(fb.contains_any(&[], &[0, 2]));
        assert!(!fb.contains_any(&[], &[0, 3]));

        assert!(matches!(
            decode_disjoint_entry(
                PostingEntryRef::FrameDelta(&frame_delta[1..]),
                16,
                4,
                PackPostingGranularity::Chunk,
            ),
            Err(FormatError::Corrupt { .. })
        ));
        assert!(matches!(
            decode_disjoint_entry(
                PostingEntryRef::FrameBitset(&frame_bitset[1..]),
                16,
                4,
                PackPostingGranularity::Frame,
            ),
            Err(FormatError::Corrupt { .. })
        ));
    }

    #[test]
    fn extract_frame_trigram_keys_handles_long_chunks_and_u24set_growth() {
        // Large repetitive chunk (> 2048 B) + many small chunks (<= 2048 B) + enough unique
        // trigrams to trigger U24Set growth across Frame and Chunk modes.
        let mut raw = vec![b'a'; 3_000];
        let mut chunks = vec![(0u32, 3_000u32)];
        for block in 0..18u32 {
            let start = raw.len() as u32;
            for j in 0..250u32 {
                let i = block * 250 + j;
                raw.push(b'a' + ((i % 26) as u8));
                raw.push(b'0' + (((i / 26) % 10) as u8));
                raw.push(b'A' + (((i / 260) % 26) as u8));
                raw.push(b'_');
            }
            chunks.push((start, raw.len() as u32 - start));
        }

        let frame_in =
            extract_frame_trigram_keys(&raw, &chunks, PackPostingGranularity::Frame, true);
        let chunk_in =
            extract_frame_trigram_keys(&raw, &chunks, PackPostingGranularity::Chunk, true);
        assert_eq!(
            frame_in.frame_distinct_keys(),
            chunk_in.frame_distinct_keys()
        );
        assert!(frame_in.frame_distinct_keys() > 1_000);

        let chunk_no_distinct =
            extract_frame_trigram_keys(&raw, &chunks, PackPostingGranularity::Chunk, false);
        assert_eq!(chunk_no_distinct.frame_distinct_keys(), 0);
    }

    #[test]
    fn posting_debug_hides_keys_and_payload() {
        let mut raw = Vec::new();
        raw.extend_from_slice(&1u32.to_le_bytes());
        raw.extend_from_slice(&key3(b's', b'e', b'c').to_le_bytes());
        raw.extend_from_slice(&0u32.to_le_bytes());
        raw.extend_from_slice(&3u32.to_le_bytes());
        raw.extend_from_slice(&[PB02_TAG_UNIT_DELTA, 1, 7]);
        let bucket = PostingBucket::decode(&build_single_bucket_bytes(&raw)).unwrap();
        let dbg_bucket = format!("{bucket:?}");
        assert!(dbg_bucket.contains("entry_count"));
        assert!(dbg_bucket.contains("payload_bytes"));
        assert!(!dbg_bucket.contains(&key3(b's', b'e', b'c').to_string()));

        let entry = bucket
            .lookup(key3(b's', b'e', b'c'), PackPostingGranularity::Frame)
            .unwrap()
            .unwrap();
        let dbg_entry = format!("{entry:?}");
        assert!(dbg_entry.contains("UnitDelta(2)"));
    }

    #[test]
    fn decoded_disjoint_entry_promotes_large_delta_lists_to_bitset() {
        let many_units: Vec<u32> = (0..20).map(|i| i * 3 + 1).collect();
        let mut unit_delta = Vec::new();
        encode_delta_payload(&many_units, PB02_TAG_UNIT_DELTA, &mut unit_delta).unwrap();
        let decoded_unit = decode_disjoint_entry(
            PostingEntryRef::UnitDelta(&unit_delta[1..]),
            128,
            8,
            PackPostingGranularity::Chunk,
        )
        .unwrap();
        assert!(matches!(decoded_unit, DecodedDisjointEntry::UnitBitset(_)));
        assert_eq!(decoded_unit.estimated_hits(1), 20);
        assert_eq!(decoded_unit.estimated_hits(4), 20);
        assert!(decoded_unit.contains_any(&[4], &[]));
        assert!(!decoded_unit.contains_any(&[0, 2, 3], &[]));

        let many_frames: Vec<u32> = (0..18).map(|i| i * 2).collect();
        let mut frame_delta = Vec::new();
        encode_delta_payload(&many_frames, PB02_TAG_FRAME_DELTA, &mut frame_delta).unwrap();
        let decoded_frame = decode_disjoint_entry(
            PostingEntryRef::FrameDelta(&frame_delta[1..]),
            128,
            64,
            PackPostingGranularity::Hybrid,
        )
        .unwrap();
        assert!(matches!(
            decoded_frame,
            DecodedDisjointEntry::FrameBitset(_)
        ));
        assert_eq!(decoded_frame.estimated_hits(1), 18);
        assert_eq!(decoded_frame.estimated_hits(2), 36);
        assert!(decoded_frame.contains_any(&[], &[6]));
        assert!(!decoded_frame.contains_any(&[], &[1, 3, 5]));
    }
}
