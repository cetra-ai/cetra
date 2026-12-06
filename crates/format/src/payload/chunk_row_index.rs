//! `CR01` bucketed `chunk_id -> file-global row_ids` inverted index codec and parallel builder.

use std::fmt;

use crate::FormatError;
#[cfg(feature = "write")]
use crate::format::compress_guarded;
use crate::format::{
    Codec, MAX_CHUNK_ROW_INDEX_BYTES, MAX_CR01_BUCKET_RAW_BYTES, decompress_checked,
};
#[cfg(feature = "write")]
use crate::parallel::MAX_PARALLEL_THREADS;
#[cfg(feature = "write")]
use crate::parallel::parallel_map_in_order_static;

/// Magic bytes at offset 0 of a `CR01` inverted chunk->row index section.
pub(crate) const CR01_MAGIC: [u8; 4] = *b"CR01";
/// Fixed header byte length of a `CR01` section (`magic + flags + num_buckets + total_rows + entry_count`).
pub(crate) const CR01_HEADER_LEN: usize = 16;
/// Header flag bit 0 indicating buckets may use `Codec::Zstd`.
pub(crate) const CR01_FLAG_ZSTD: u16 = 0x0001;
/// Minimum supported `CR01` bucket count (power of two).
pub(crate) const CR01_MIN_BUCKETS: usize = 16;
/// Maximum supported `CR01` bucket count (power of two).
pub(crate) const CR01_MAX_BUCKETS: usize = 64;
/// Maximum header + offset table + CRC byte size (`16 + (64 + 1) * 4 + 4 = 280`).
pub(crate) const CR01_MAX_HEADER_BYTES: usize = CR01_HEADER_LEN + (CR01_MAX_BUCKETS + 1) * 4 + 4;
/// Fixed per-non-empty-bucket prefix length (`codec(1) + raw_len(4) + bucket_crc32c(4)`).
pub(crate) const CR01_BUCKET_HEADER_LEN: usize = 9;
#[cfg(not(miri))]
#[cfg(feature = "write")]
const CR01_ZSTD_LEVEL: i32 = 1;

/// Computes the deterministic `CR01` bucket index for `(pack_idx, cid)`.
#[inline]
pub(crate) fn cr01_bucket_for_chunk(pack_idx: u16, cid: u32, num_buckets: usize) -> usize {
    debug_assert!(num_buckets.is_power_of_two());
    ((pack_idx as usize).wrapping_mul(0x9e37) ^ (cid as usize)) & (num_buckets - 1)
}

/// Chooses a power-of-two `CR01` bucket count in `16..=64` from the estimated entry count.
#[inline]
#[cfg(feature = "write")]
pub(crate) fn choose_cr01_num_buckets(entry_hint: usize) -> usize {
    (entry_hint / 256)
        .max(1)
        .next_power_of_two()
        .clamp(CR01_MIN_BUCKETS, CR01_MAX_BUCKETS)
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
            reason: "truncated leb128 in cr01 bucket",
        })?;
        *pos += 1;
        if byte_idx == 4 && b > 0x0F {
            return Err(FormatError::Corrupt {
                reason: "overlong or overflowing leb128 in cr01 bucket",
            });
        }
        val |= u32::from(b & 0x7F) << shift;
        if (b & 0x80) == 0 {
            return Ok(val);
        }
        shift += 7;
    }
    Err(FormatError::Corrupt {
        reason: "leb128 exceeds 5 bytes in cr01 bucket",
    })
}

/// Parsed `CR01` header and bucket offset table (`20 + (num_buckets + 1) * 4` bytes).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ChunkRowIndexHeader {
    pub(crate) flags: u16,
    pub(crate) num_buckets: u16,
    pub(crate) total_rows: u32,
    pub(crate) entry_count: u32,
    pub(crate) bucket_offsets: Vec<u32>,
    pub(crate) payloads_rel_off: usize,
}

impl ChunkRowIndexHeader {
    /// Parses and CRC-verifies the `CR01` header and `bucket_offsets` table from `buf`.
    pub(crate) fn parse(buf: &[u8], expected_section_len: usize) -> Result<Self, FormatError> {
        if expected_section_len > MAX_CHUNK_ROW_INDEX_BYTES {
            return Err(FormatError::BoundsExceeded {
                reason: "cr01 section exceeds MAX_CHUNK_ROW_INDEX_BYTES",
            });
        }
        let min_header_len = CR01_HEADER_LEN + (CR01_MIN_BUCKETS + 1) * 4 + 4;
        if buf.len() < min_header_len || expected_section_len < min_header_len {
            return Err(FormatError::Corrupt {
                reason: "truncated cr01 header",
            });
        }
        if buf[0..4] != CR01_MAGIC {
            return Err(FormatError::Corrupt {
                reason: "invalid cr01 magic",
            });
        }
        let flags = u16::from_le_bytes([buf[4], buf[5]]);
        if (flags & !CR01_FLAG_ZSTD) != 0 {
            return Err(FormatError::Corrupt {
                reason: "unknown cr01 header flags",
            });
        }
        let num_buckets = u16::from_le_bytes([buf[6], buf[7]]);
        let nb_usize = usize::from(num_buckets);
        if !(CR01_MIN_BUCKETS..=CR01_MAX_BUCKETS).contains(&nb_usize) || !nb_usize.is_power_of_two()
        {
            return Err(FormatError::Corrupt {
                reason: "invalid cr01 num_buckets",
            });
        }
        let total_rows = u32::from_le_bytes([buf[8], buf[9], buf[10], buf[11]]);
        let entry_count = u32::from_le_bytes([buf[12], buf[13], buf[14], buf[15]]);

        let crc_off = CR01_HEADER_LEN + (nb_usize + 1) * 4;
        let payloads_rel_off = crc_off + 4;
        if buf.len() < payloads_rel_off || expected_section_len < payloads_rel_off {
            return Err(FormatError::Corrupt {
                reason: "truncated cr01 bucket offset table",
            });
        }
        let expected_crc = u32::from_le_bytes([
            buf[crc_off],
            buf[crc_off + 1],
            buf[crc_off + 2],
            buf[crc_off + 3],
        ]);
        let actual_crc = crc32c::crc32c(&buf[..crc_off]);
        if actual_crc != expected_crc {
            return Err(FormatError::ChecksumMismatch {
                context: "cr01 header",
            });
        }

        let payloads_len = expected_section_len - payloads_rel_off;
        if (entry_count == 0) != (payloads_len == 0) {
            return Err(FormatError::Corrupt {
                reason: "cr01 entry_count and payloads_len emptiness mismatch",
            });
        }
        if total_rows == 0 && entry_count > 0 {
            return Err(FormatError::Corrupt {
                reason: "cr01 non-zero entry_count with zero total_rows",
            });
        }
        let mut bucket_offsets = Vec::with_capacity(nb_usize + 1);
        let mut prev = 0u32;
        for i in 0..=nb_usize {
            let p = CR01_HEADER_LEN + i * 4;
            let off = u32::from_le_bytes([buf[p], buf[p + 1], buf[p + 2], buf[p + 3]]);
            if i == 0 && off != 0 {
                return Err(FormatError::Corrupt {
                    reason: "cr01 bucket_offsets[0] must be zero",
                });
            }
            if off < prev {
                return Err(FormatError::Corrupt {
                    reason: "non-monotonic cr01 bucket_offsets",
                });
            }
            if (off as usize) > payloads_len {
                return Err(FormatError::Corrupt {
                    reason: "cr01 bucket offset exceeds section payload length",
                });
            }
            prev = off;
            bucket_offsets.push(off);
        }
        if bucket_offsets[nb_usize] as usize != payloads_len {
            return Err(FormatError::Corrupt {
                reason: "cr01 final bucket offset does not match payload length",
            });
        }

        Ok(Self {
            flags,
            num_buckets,
            total_rows,
            entry_count,
            bucket_offsets,
            payloads_rel_off,
        })
    }

    /// Returns `(start_rel, end_rel)` relative to `payloads_rel_off` for `bucket_id`.
    #[inline]
    pub(crate) fn bucket_payload_range(&self, bucket_id: usize) -> (usize, usize) {
        (
            self.bucket_offsets[bucket_id] as usize,
            self.bucket_offsets[bucket_id + 1] as usize,
        )
    }
}

/// Decoded `CR01` bucket storing sorted `(pack_idx, cid)` keys and CSR file-global row IDs.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct ChunkRowIndexBucket {
    keys: Vec<(u16, u32)>,
    row_starts: Vec<u32>,
    rows: Vec<u32>,
}

impl fmt::Debug for ChunkRowIndexBucket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ChunkRowIndexBucket")
            .field("entry_count", &self.keys.len())
            .field("row_count", &self.rows.len())
            .finish()
    }
}

impl ChunkRowIndexBucket {
    /// Returns an empty decoded bucket (matching a 0-byte bucket slice on disk).
    pub(crate) fn empty() -> Self {
        Self {
            keys: Vec::new(),
            row_starts: vec![0],
            rows: Vec::new(),
        }
    }

    /// Approximate heap memory held by this cached bucket.
    pub(crate) fn memory_bytes(&self) -> usize {
        self.keys.capacity() * size_of::<(u16, u32)>()
            + self.row_starts.capacity() * size_of::<u32>()
            + self.rows.capacity() * size_of::<u32>()
    }

    /// Decodes and validates one `CR01` bucket payload slice.
    pub(crate) fn decode(
        slice: &[u8],
        expected_bucket_id: usize,
        num_buckets: usize,
        total_rows: u32,
        header_flags: u16,
    ) -> Result<Self, FormatError> {
        if slice.is_empty() {
            return Ok(Self::empty());
        }
        if slice.len() < CR01_BUCKET_HEADER_LEN {
            return Err(FormatError::Corrupt {
                reason: "truncated cr01 bucket header",
            });
        }
        let codec = Codec::from_u8(slice[0])?;
        match codec {
            Codec::None => {}
            Codec::Zstd => {
                if (header_flags & CR01_FLAG_ZSTD) == 0 {
                    return Err(FormatError::Corrupt {
                        reason: "cr01 zstd bucket without CR01_FLAG_ZSTD header bit",
                    });
                }
            }
            Codec::Lz4 => {
                return Err(FormatError::Corrupt {
                    reason: "unsupported lz4 codec in cr01 bucket",
                });
            }
        }
        let raw_len = u32::from_le_bytes([slice[1], slice[2], slice[3], slice[4]]) as usize;
        if raw_len > MAX_CR01_BUCKET_RAW_BYTES {
            return Err(FormatError::BoundsExceeded {
                reason: "cr01 bucket raw_len exceeds MAX_CR01_BUCKET_RAW_BYTES",
            });
        }
        let expected_crc = u32::from_le_bytes([slice[5], slice[6], slice[7], slice[8]]);
        let stored = &slice[CR01_BUCKET_HEADER_LEN..];
        if crc32c::crc32c(stored) != expected_crc {
            return Err(FormatError::ChecksumMismatch {
                context: "cr01 bucket",
            });
        }

        let decompressed;
        let body: &[u8] = if codec == Codec::None {
            if stored.len() != raw_len {
                return Err(FormatError::Corrupt {
                    reason: "uncompressed cr01 bucket length mismatch",
                });
            }
            stored
        } else {
            decompressed = decompress_checked(stored, codec, raw_len, MAX_CR01_BUCKET_RAW_BYTES)?;
            &decompressed
        };

        if body.len() < 4 {
            return Err(FormatError::Corrupt {
                reason: "truncated cr01 bucket body",
            });
        }
        let entry_count = u32::from_le_bytes([body[0], body[1], body[2], body[3]]) as usize;
        if entry_count == 0 {
            return Err(FormatError::Corrupt {
                reason: "non-empty cr01 bucket has zero entries",
            });
        }
        let min_bytes_per_entry = 11usize;
        if entry_count
            .checked_mul(min_bytes_per_entry)
            .is_none_or(|min_b| min_b > body.len() - 4)
        {
            return Err(FormatError::Corrupt {
                reason: "cr01 bucket entry_count exceeds body bytes",
            });
        }

        let mut keys = Vec::with_capacity(entry_count);
        let mut row_starts = Vec::with_capacity(entry_count + 1);
        row_starts.push(0);
        let mut rows = Vec::new();

        let mut pos = 4usize;
        let mut prev_key: Option<(u16, u32)> = None;
        for _ in 0..entry_count {
            if pos + 10 > body.len() {
                return Err(FormatError::Corrupt {
                    reason: "truncated cr01 bucket entry header",
                });
            }
            let pack_idx = u16::from_le_bytes([body[pos], body[pos + 1]]);
            let cid =
                u32::from_le_bytes([body[pos + 2], body[pos + 3], body[pos + 4], body[pos + 5]]);
            let row_count =
                u32::from_le_bytes([body[pos + 6], body[pos + 7], body[pos + 8], body[pos + 9]]);
            pos += 10;

            if row_count == 0
                || row_count > total_rows
                || (row_count as usize) > body.len().saturating_sub(pos)
            {
                return Err(FormatError::Corrupt {
                    reason: "invalid cr01 entry row_count",
                });
            }
            let key = (pack_idx, cid);
            if let Some(prev) = prev_key
                && key <= prev
            {
                return Err(FormatError::Corrupt {
                    reason: "cr01 bucket keys are not strictly ascending",
                });
            }
            if cr01_bucket_for_chunk(pack_idx, cid, num_buckets) != expected_bucket_id {
                return Err(FormatError::Corrupt {
                    reason: "cr01 entry placed in wrong bucket",
                });
            }
            prev_key = Some(key);

            let mut cur = read_leb128_u32(body, &mut pos)?;
            if cur >= total_rows {
                return Err(FormatError::Corrupt {
                    reason: "cr01 row_id out of bounds",
                });
            }
            rows.reserve(row_count as usize);
            rows.push(cur);
            for _ in 1..row_count {
                let d = read_leb128_u32(body, &mut pos)?;
                cur = cur.checked_add(1).and_then(|v| v.checked_add(d)).ok_or(
                    FormatError::Corrupt {
                        reason: "cr01 row_id delta overflow",
                    },
                )?;
                if cur >= total_rows {
                    return Err(FormatError::Corrupt {
                        reason: "cr01 row_id out of bounds",
                    });
                }
                rows.push(cur);
            }

            let end = u32::try_from(rows.len()).map_err(|_| FormatError::BoundsExceeded {
                reason: "cr01 bucket row offset overflows u32",
            })?;
            keys.push(key);
            row_starts.push(end);
        }

        if pos != body.len() {
            return Err(FormatError::Corrupt {
                reason: "trailing bytes in cr01 bucket body",
            });
        }

        Ok(Self {
            keys,
            row_starts,
            rows,
        })
    }

    /// Returns the sorted slice of file-global row IDs for `(pack_idx, cid)`, or `&[]` if absent.
    #[inline]
    pub(crate) fn lookup(&self, pack_idx: u16, cid: u32) -> &[u32] {
        let Ok(idx) = self.keys.binary_search(&(pack_idx, cid)) else {
            return &[];
        };
        let s = self.row_starts[idx] as usize;
        let e = self.row_starts[idx + 1] as usize;
        &self.rows[s..e]
    }
}

/// Parallel builder for `CR01` inverted `chunk_id -> file-global row_ids` index sections.
#[cfg(feature = "write")]
pub(crate) struct ChunkRowIndexBuilder;

#[cfg(feature = "write")]
impl ChunkRowIndexBuilder {
    /// Builds a serialized `CR01` section from `(pack_idx, cid, global_row_id)` tuples.
    pub(crate) fn build(
        entries: Vec<(u16, u32, u32)>,
        total_rows: u32,
        num_buckets: usize,
        threads: usize,
    ) -> Result<Vec<u8>, FormatError> {
        if !(CR01_MIN_BUCKETS..=CR01_MAX_BUCKETS).contains(&num_buckets)
            || !num_buckets.is_power_of_two()
        {
            return Err(FormatError::Corrupt {
                reason: "invalid cr01 num_buckets",
            });
        }

        let mut shards: Vec<Vec<(u16, u32, u32)>> = vec![Vec::new(); num_buckets];
        for (pack_idx, cid, global_row_id) in entries {
            if global_row_id >= total_rows {
                return Err(FormatError::BoundsExceeded {
                    reason: "cr01 global_row_id exceeds total_rows",
                });
            }
            let bid = cr01_bucket_for_chunk(pack_idx, cid, num_buckets);
            shards[bid].push((pack_idx, cid, global_row_id));
        }

        let non_empty_shards = shards.iter().filter(|s| !s.is_empty()).count();
        let workers = threads.clamp(1, MAX_PARALLEL_THREADS);
        let encoded_buckets: Vec<(u32, bool, Vec<u8>)> =
            if workers > 1 && !crate::parallel::in_parallel_scope() && non_empty_shards >= 2 {
                parallel_map_in_order_static(shards, workers, encode_cr01_bucket)?
            } else {
                let mut out = Vec::with_capacity(num_buckets);
                for shard in shards {
                    out.push(encode_cr01_bucket(shard)?);
                }
                out
            };

        let mut total_entry_count: u32 = 0;
        let mut any_zstd = false;
        let mut payloads_len: usize = 0;
        let mut bucket_offsets = Vec::with_capacity(num_buckets + 1);
        bucket_offsets.push(0u32);
        for (b_entries, used_zstd, b_bytes) in &encoded_buckets {
            total_entry_count =
                total_entry_count
                    .checked_add(*b_entries)
                    .ok_or(FormatError::BoundsExceeded {
                        reason: "cr01 total entry_count overflows u32",
                    })?;
            any_zstd |= *used_zstd;
            payloads_len =
                payloads_len
                    .checked_add(b_bytes.len())
                    .ok_or(FormatError::BoundsExceeded {
                        reason: "cr01 total payload length overflows usize",
                    })?;
            let off_u32 = u32::try_from(payloads_len).map_err(|_| FormatError::BoundsExceeded {
                reason: "cr01 bucket offset overflows u32",
            })?;
            bucket_offsets.push(off_u32);
        }

        let header_total_len = CR01_HEADER_LEN + (num_buckets + 1) * 4 + 4;
        let total_len =
            header_total_len
                .checked_add(payloads_len)
                .ok_or(FormatError::BoundsExceeded {
                    reason: "cr01 section length overflows usize",
                })?;
        if total_len > MAX_CHUNK_ROW_INDEX_BYTES {
            return Err(FormatError::BoundsExceeded {
                reason: "cr01 section exceeds MAX_CHUNK_ROW_INDEX_BYTES",
            });
        }

        let flags: u16 = if any_zstd { CR01_FLAG_ZSTD } else { 0 };
        let mut out = Vec::with_capacity(total_len);
        out.extend_from_slice(&CR01_MAGIC);
        out.extend_from_slice(&flags.to_le_bytes());
        out.extend_from_slice(&(num_buckets as u16).to_le_bytes());
        out.extend_from_slice(&total_rows.to_le_bytes());
        out.extend_from_slice(&total_entry_count.to_le_bytes());
        for off in &bucket_offsets {
            out.extend_from_slice(&off.to_le_bytes());
        }
        let header_crc = crc32c::crc32c(&out);
        out.extend_from_slice(&header_crc.to_le_bytes());
        for (_, _, b_bytes) in encoded_buckets {
            if !b_bytes.is_empty() {
                out.extend_from_slice(&b_bytes);
            }
        }
        Ok(out)
    }
}

#[cfg(feature = "write")]
fn encode_cr01_bucket(
    mut items: Vec<(u16, u32, u32)>,
) -> Result<(u32, bool, Vec<u8>), FormatError> {
    if items.is_empty() {
        return Ok((0, false, Vec::new()));
    }
    items.sort_unstable();
    items.dedup();

    let mut raw_body = Vec::with_capacity(4 + items.len() * 4);
    raw_body.extend_from_slice(&0u32.to_le_bytes());
    let mut bucket_entry_count: u32 = 0;

    let mut run_start = 0usize;
    while run_start < items.len() {
        let (pack_idx, cid, first_row) = items[run_start];
        let mut run_end = run_start + 1;
        while run_end < items.len() && items[run_end].0 == pack_idx && items[run_end].1 == cid {
            run_end += 1;
        }
        let row_count =
            u32::try_from(run_end - run_start).map_err(|_| FormatError::BoundsExceeded {
                reason: "cr01 entry row_count overflows u32",
            })?;
        raw_body.extend_from_slice(&pack_idx.to_le_bytes());
        raw_body.extend_from_slice(&cid.to_le_bytes());
        raw_body.extend_from_slice(&row_count.to_le_bytes());
        write_leb128_u32(first_row, &mut raw_body);

        let mut prev = first_row;
        for &(_, _, row_id) in &items[run_start + 1..run_end] {
            let delta_minus_1 = row_id - prev - 1;
            write_leb128_u32(delta_minus_1, &mut raw_body);
            prev = row_id;
        }

        bucket_entry_count =
            bucket_entry_count
                .checked_add(1)
                .ok_or(FormatError::BoundsExceeded {
                    reason: "cr01 bucket entry_count overflows u32",
                })?;
        run_start = run_end;
    }

    raw_body[0..4].copy_from_slice(&bucket_entry_count.to_le_bytes());
    if raw_body.len() > MAX_CR01_BUCKET_RAW_BYTES {
        return Err(FormatError::BoundsExceeded {
            reason: "cr01 bucket raw body exceeds MAX_CR01_BUCKET_RAW_BYTES",
        });
    }
    let raw_len = u32::try_from(raw_body.len()).map_err(|_| FormatError::BoundsExceeded {
        reason: "cr01 bucket raw_len overflows u32",
    })?;

    #[cfg(not(miri))]
    let (codec, stored) = compress_guarded(&raw_body, Codec::Zstd, CR01_ZSTD_LEVEL)?;
    #[cfg(miri)]
    let (codec, stored) = (Codec::None, raw_body);

    let bucket_crc = crc32c::crc32c(&stored);
    let mut bucket_bytes = Vec::with_capacity(CR01_BUCKET_HEADER_LEN + stored.len());
    bucket_bytes.push(codec as u8);
    bucket_bytes.extend_from_slice(&raw_len.to_le_bytes());
    bucket_bytes.extend_from_slice(&bucket_crc.to_le_bytes());
    bucket_bytes.extend_from_slice(&stored);

    Ok((bucket_entry_count, codec == Codec::Zstd, bucket_bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode_all_buckets(
        section: &[u8],
    ) -> Result<(ChunkRowIndexHeader, Vec<ChunkRowIndexBucket>), FormatError> {
        let hdr = ChunkRowIndexHeader::parse(section, section.len())?;
        let mut buckets = Vec::with_capacity(hdr.num_buckets as usize);
        for b in 0..hdr.num_buckets as usize {
            let (s, e) = hdr.bucket_payload_range(b);
            let slice = &section[hdr.payloads_rel_off + s..hdr.payloads_rel_off + e];
            buckets.push(ChunkRowIndexBucket::decode(
                slice,
                b,
                hdr.num_buckets as usize,
                hdr.total_rows,
                hdr.flags,
            )?);
        }
        Ok((hdr, buckets))
    }

    #[test]
    fn cr01_chunk_row_index_roundtrip_corruption_and_bounds() {
        // 1. Empty CR01 roundtrip.
        let empty = ChunkRowIndexBuilder::build(Vec::new(), 0, 16, 2).unwrap();
        let (hdr, buckets) = decode_all_buckets(&empty).unwrap();
        assert_eq!(hdr.total_rows, 0);
        assert_eq!(hdr.entry_count, 0);
        assert_eq!(hdr.flags, 0);
        assert_eq!(buckets.len(), 16);
        assert!(buckets.iter().all(|b| b.lookup(0, 0).is_empty()));

        // 2. Deduped multi-chunk rows + multiple packs + parallel build.
        let mut entries = Vec::new();
        for r in 0..2_500u32 {
            // Same chunk referenced twice in one row (must dedup!).
            entries.push((0u16, r % 19, r));
            entries.push((0u16, r % 19, r));
            if r % 3 == 0 {
                entries.push((0u16, 100 + (r % 7), r));
            }
            if r % 5 == 0 {
                entries.push((2u16, r % 11, r));
            }
        }
        let sec = ChunkRowIndexBuilder::build(entries, 2_500, 32, 4).unwrap();
        let (hdr, buckets) = decode_all_buckets(&sec).unwrap();
        assert_eq!(hdr.total_rows, 2_500);
        assert_eq!(hdr.num_buckets, 32);
        assert_eq!(hdr.entry_count, 19 + 7 + 11);

        let b0 = cr01_bucket_for_chunk(0, 5, 32);
        let expected_p0_c5: Vec<u32> = (0..2_500u32).filter(|r| r % 19 == 5).collect();
        assert_eq!(buckets[b0].lookup(0, 5), expected_p0_c5.as_slice());

        let b1 = cr01_bucket_for_chunk(2, 4, 32);
        let expected_p2_c4: Vec<u32> = (0..2_500u32)
            .filter(|r| r % 5 == 0 && r % 11 == 4)
            .collect();
        assert_eq!(buckets[b1].lookup(2, 4), expected_p2_c4.as_slice());
        assert!(buckets[b1].lookup(2, 999).is_empty());

        // 3. Rejection cases: bad magic, unknown flags, header CRC, bucket CRC, non-monotonic offsets,
        //    non-monotonic row_ids, out-of-bounds row_id, and overflow.
        let mut bad_magic = sec.clone();
        bad_magic[0] = b'X';
        assert!(matches!(
            ChunkRowIndexHeader::parse(&bad_magic, bad_magic.len()),
            Err(FormatError::Corrupt { .. })
        ));

        let mut bad_flags = sec.clone();
        bad_flags[4] |= 0x02;
        assert!(matches!(
            ChunkRowIndexHeader::parse(&bad_flags, bad_flags.len()),
            Err(FormatError::Corrupt { .. })
        ));

        let mut bad_hdr_crc = sec.clone();
        let crc_off = CR01_HEADER_LEN + (32 + 1) * 4;
        bad_hdr_crc[crc_off] ^= 0xFF;
        assert!(matches!(
            ChunkRowIndexHeader::parse(&bad_hdr_crc, bad_hdr_crc.len()),
            Err(FormatError::ChecksumMismatch { .. })
        ));

        // Non-monotonic bucket_offsets with recomputed header CRC.
        let mut non_mono_off = sec.clone();
        non_mono_off[CR01_HEADER_LEN + 4..CR01_HEADER_LEN + 8]
            .copy_from_slice(&100u32.to_le_bytes());
        non_mono_off[CR01_HEADER_LEN + 8..CR01_HEADER_LEN + 12]
            .copy_from_slice(&50u32.to_le_bytes());
        let new_crc = crc32c::crc32c(&non_mono_off[..crc_off]);
        non_mono_off[crc_off..crc_off + 4].copy_from_slice(&new_crc.to_le_bytes());
        assert!(matches!(
            ChunkRowIndexHeader::parse(&non_mono_off, non_mono_off.len()),
            Err(FormatError::Corrupt { .. })
        ));

        // Header consistency checks: (entry_count == 0) != (payloads_len == 0) and
        // total_rows == 0 && entry_count > 0.
        let mut zero_entries_nonempty_payload = sec.clone();
        zero_entries_nonempty_payload[12..16].copy_from_slice(&0u32.to_le_bytes());
        let crc_zero_entries = crc32c::crc32c(&zero_entries_nonempty_payload[..crc_off]);
        zero_entries_nonempty_payload[crc_off..crc_off + 4]
            .copy_from_slice(&crc_zero_entries.to_le_bytes());
        assert!(matches!(
            ChunkRowIndexHeader::parse(
                &zero_entries_nonempty_payload,
                zero_entries_nonempty_payload.len()
            ),
            Err(FormatError::Corrupt { .. })
        ));

        let mut nonzero_entries_empty_payload = empty;
        let empty_crc_off = CR01_HEADER_LEN + (16 + 1) * 4;
        nonzero_entries_empty_payload[8..12].copy_from_slice(&10u32.to_le_bytes());
        nonzero_entries_empty_payload[12..16].copy_from_slice(&1u32.to_le_bytes());
        let crc_nonzero_empty = crc32c::crc32c(&nonzero_entries_empty_payload[..empty_crc_off]);
        nonzero_entries_empty_payload[empty_crc_off..empty_crc_off + 4]
            .copy_from_slice(&crc_nonzero_empty.to_le_bytes());
        assert!(matches!(
            ChunkRowIndexHeader::parse(
                &nonzero_entries_empty_payload,
                nonzero_entries_empty_payload.len()
            ),
            Err(FormatError::Corrupt { .. })
        ));

        let mut zero_rows_nonzero_entries = sec.clone();
        zero_rows_nonzero_entries[8..12].copy_from_slice(&0u32.to_le_bytes());
        let crc_zero_rows = crc32c::crc32c(&zero_rows_nonzero_entries[..crc_off]);
        zero_rows_nonzero_entries[crc_off..crc_off + 4]
            .copy_from_slice(&crc_zero_rows.to_le_bytes());
        assert!(matches!(
            ChunkRowIndexHeader::parse(&zero_rows_nonzero_entries, zero_rows_nonzero_entries.len()),
            Err(FormatError::Corrupt { .. })
        ));

        // Bucket CRC mismatch on first non-empty bucket.
        let first_non_empty = (0..32)
            .find(|&b| hdr.bucket_payload_range(b).0 < hdr.bucket_payload_range(b).1)
            .unwrap();
        let (bs, be) = hdr.bucket_payload_range(first_non_empty);
        let mut bad_bucket_crc = sec;
        bad_bucket_crc[hdr.payloads_rel_off + be - 1] ^= 0x01;
        assert!(matches!(
            ChunkRowIndexBucket::decode(
                &bad_bucket_crc[hdr.payloads_rel_off + bs..hdr.payloads_rel_off + be],
                first_non_empty,
                32,
                hdr.total_rows,
                hdr.flags,
            ),
            Err(FormatError::ChecksumMismatch { .. })
        ));

        // Out-of-bounds row_id in builder and decoder.
        assert!(matches!(
            ChunkRowIndexBuilder::build(vec![(0, 1, 10)], 10, 16, 1),
            Err(FormatError::BoundsExceeded { .. })
        ));

        // Manually craft uncompressed bucket with out-of-bounds row_id and non-monotonic keys.
        let bid_0_1 = cr01_bucket_for_chunk(0, 1, 16);
        let mut oob_body = Vec::new();
        oob_body.extend_from_slice(&1u32.to_le_bytes());
        oob_body.extend_from_slice(&0u16.to_le_bytes());
        oob_body.extend_from_slice(&1u32.to_le_bytes());
        oob_body.extend_from_slice(&1u32.to_le_bytes());
        write_leb128_u32(10, &mut oob_body); // >= total_rows (10)
        let mut oob_slice = Vec::new();
        oob_slice.push(Codec::None as u8);
        oob_slice.extend_from_slice(&(oob_body.len() as u32).to_le_bytes());
        oob_slice.extend_from_slice(&crc32c::crc32c(&oob_body).to_le_bytes());
        oob_slice.extend_from_slice(&oob_body);
        assert!(matches!(
            ChunkRowIndexBucket::decode(&oob_slice, bid_0_1, 16, 10, 0),
            Err(FormatError::Corrupt { .. })
        ));

        // Overflowing delta_minus_1 in uncompressed bucket.
        let mut ovf_body = Vec::new();
        ovf_body.extend_from_slice(&1u32.to_le_bytes());
        ovf_body.extend_from_slice(&0u16.to_le_bytes());
        ovf_body.extend_from_slice(&1u32.to_le_bytes());
        ovf_body.extend_from_slice(&2u32.to_le_bytes());
        write_leb128_u32(5, &mut ovf_body);
        write_leb128_u32(u32::MAX, &mut ovf_body);
        let mut ovf_slice = Vec::new();
        ovf_slice.push(Codec::None as u8);
        ovf_slice.extend_from_slice(&(ovf_body.len() as u32).to_le_bytes());
        ovf_slice.extend_from_slice(&crc32c::crc32c(&ovf_body).to_le_bytes());
        ovf_slice.extend_from_slice(&ovf_body);
        assert!(matches!(
            ChunkRowIndexBucket::decode(&ovf_slice, bid_0_1, 16, u32::MAX, 0),
            Err(FormatError::Corrupt { .. })
        ));
    }
}
