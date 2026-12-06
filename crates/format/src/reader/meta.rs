//! File metadata (`CetraFileMeta`), tail parsing, bounds validation, and lazy index caches.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::ops::Range;
use std::sync::{Arc, Mutex, OnceLock};

use crate::types::{FormatField, FormatSchema, PhysicalType};
use bytes::Bytes;

use crate::FormatError;
use crate::codec::dict::FileDict;
use crate::format::NARROW_TRIGRAM_MAGIC;
use crate::format::{
    BLOCK_FLAG_HAS_NULLS, BLOCK_FRAME_HEADER_LEN, BlockEntry, CHECKSUM_ALG_CRC32C,
    COL_FLAG_BLOOM_IN_HOT_TAIL, COL_FLAG_DICT_IN_HOT_TAIL, COL_FLAG_DICT_SORTED,
    COL_FLAG_HAS_FILE_DICT, COL_FLAG_IS_PAYLOAD_REFS, COL_FLAG_IS_SHREDDED_SUBCOL,
    COL_FLAG_IS_VARLEN_CHILD, COLUMN_DIR_ENTRY_LEN, Codec, ColumnDirEntry, DEFAULT_TAIL_HINT,
    Encoding, ExternalPackHint, FILE_HEADER_LEN, FLAG_EMBEDDED_PACK, FLAG_HAS_PACK_HINTS,
    FLAG_HAS_PACK_PATHS, FLAG_HAS_PACK_REFS, FLAG_HAS_SHREDDED_STRUCTS, FLAG_HOT_TAIL_LZ4,
    FLAG_HOT_TAIL_ZSTD, FLAG_L1_COMPACT, FileHeader, FileSchemaMeta, LAZY_INDEX_ENTRY_LEN,
    LazyIndexEntry, LazyIndexKind, LocalityGroup, MAX_BATCH_DECODED_BYTES,
    MAX_CHUNK_ROW_INDEX_BYTES, MAX_CR01_HEADER_BYTES, MAX_HOT_TAIL_BYTES, MAX_NESTING_DEPTH,
    PACK_HEADER_LEN, PACK_POSTSCRIPT_LEN, POSTSCRIPT_LEN, Postscript, RowGroupEntry,
    STATIC_FILE_FLAGS, ShreddedStructDir, ShreddedStructField, decode_block_dir_soa,
    decode_rg_dir_soa, decode_schema_with_flags, decompress_checked,
};
use crate::io::{RangeReader, SubRangeReader};
use crate::payload::chunk_row_index::{
    CR01_MAX_HEADER_BYTES, ChunkRowIndexBucket, ChunkRowIndexHeader, cr01_bucket_for_chunk,
};
use crate::payload::pack::ChunkPackReader;
use crate::sans_io::{OpenMachine, OpenStep};
use crate::simd::bloom::BloomIndex;
use crate::simd::trigram::TrigramBloom;

use super::plan::{fetch_coalesced_blocks, fetch_exact_blocks};
use super::{CetraReader, ReaderCaches};

/// Buckets of one `CR01` section that are not cached yet: `(bucket id, absolute byte range)`.
pub(crate) type MissingBucketRanges = Vec<(usize, (u64, u64))>;

/// Lazily loaded `CR01` (`chunk_id -> file-global row_ids`) index cache for one column.
pub(crate) struct ChunkRowIndexCache {
    section_offset: u64,
    header: ChunkRowIndexHeader,
    inline_section: Option<Bytes>,
    buckets: Mutex<Vec<Option<Arc<ChunkRowIndexBucket>>>>,
}

impl fmt::Debug for ChunkRowIndexCache {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let cached_buckets = self
            .buckets
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .filter(|b| b.is_some())
            .count();
        f.debug_struct("ChunkRowIndexCache")
            .field("num_buckets", &self.header.num_buckets)
            .field("entry_count", &self.header.entry_count)
            .field("cached_buckets", &cached_buckets)
            .finish()
    }
}

impl ChunkRowIndexCache {
    fn new(
        section_offset: u64,
        header: ChunkRowIndexHeader,
        inline_section: Option<Bytes>,
    ) -> Self {
        let nb = usize::from(header.num_buckets);
        Self {
            section_offset,
            header,
            inline_section,
            buckets: Mutex::new(vec![None; nb]),
        }
    }

    pub(crate) fn memory_bytes(&self) -> usize {
        let mut total = size_of::<Self>()
            + self.header.bucket_offsets.capacity() * size_of::<u32>()
            + self.inline_section.as_ref().map_or(0, Bytes::len);
        let guard = self.buckets.lock().unwrap_or_else(|p| p.into_inner());
        total =
            total.saturating_add(guard.capacity() * size_of::<Option<Arc<ChunkRowIndexBucket>>>());
        for b in guard.iter().flatten() {
            total = total.saturating_add(size_of::<ChunkRowIndexBucket>() + b.memory_bytes());
        }
        total
    }

    /// Bucket ids touched by `cids` in `pack_idx` whose payload range is non-empty, sorted and deduplicated.
    fn touched_bucket_ids(&self, pack_idx: u16, cids: &[u32]) -> Vec<usize> {
        let nb = usize::from(self.header.num_buckets);
        let mut touched_bids: Vec<usize> = Vec::with_capacity(cids.len().min(nb));
        for &cid in cids {
            let bid = cr01_bucket_for_chunk(pack_idx, cid, nb);
            let (s, e) = self.header.bucket_payload_range(bid);
            if s < e {
                touched_bids.push(bid);
            }
        }
        touched_bids.sort_unstable();
        touched_bids.dedup();
        touched_bids
    }

    /// For a non-inline section: the touched non-empty buckets of `(pack_idx, cids)` that are not cached yet, with
    /// their absolute ranges in the .cetra file. Returns `vec![]` for an inline section, empty `cids`, or no index entries.
    pub(crate) fn plan_missing_bucket_ranges(
        &self,
        pack_idx: u16,
        cids: &[u32],
    ) -> Result<MissingBucketRanges, FormatError> {
        if self.inline_section.is_some() || cids.is_empty() || self.header.entry_count == 0 {
            return Ok(Vec::new());
        }
        let touched = self.touched_bucket_ids(pack_idx, cids);
        let missing_bids: Vec<usize> = {
            let guard = self.buckets.lock().unwrap_or_else(|p| p.into_inner());
            touched
                .into_iter()
                .filter(|&bid| guard[bid].is_none())
                .collect()
        };
        if missing_bids.is_empty() {
            return Ok(Vec::new());
        }
        let payloads_abs_off = self
            .section_offset
            .checked_add(self.header.payloads_rel_off as u64)
            .ok_or(FormatError::BoundsExceeded {
                reason: "cr01 payloads offset overflow",
            })?;
        let mut ranges = Vec::with_capacity(missing_bids.len());
        for bid in missing_bids {
            let (s, e) = self.header.bucket_payload_range(bid);
            let rs = payloads_abs_off
                .checked_add(s as u64)
                .ok_or(FormatError::BoundsExceeded {
                    reason: "cr01 bucket range start overflow",
                })?;
            let re = payloads_abs_off
                .checked_add(e as u64)
                .ok_or(FormatError::BoundsExceeded {
                    reason: "cr01 bucket range end overflow",
                })?;
            ranges.push((bid, (rs, re)));
        }
        Ok(ranges)
    }

    /// Decodes all `(bid, bytes)` first, then installs them under one lock with first-insert-wins. A decode
    /// error installs nothing.
    pub(crate) fn install_fetched_buckets(
        &self,
        fetched: &[(usize, Bytes)],
    ) -> Result<(), FormatError> {
        let nb = usize::from(self.header.num_buckets);
        let mut decoded: Vec<(usize, Arc<ChunkRowIndexBucket>)> = Vec::with_capacity(fetched.len());
        for (bid, bytes) in fetched {
            if *bid >= nb {
                return Err(FormatError::Corrupt {
                    reason: "chunk row index bucket id out of range",
                });
            }
            let bucket = ChunkRowIndexBucket::decode(
                bytes,
                *bid,
                nb,
                self.header.total_rows,
                self.header.flags,
            )?;
            decoded.push((*bid, Arc::new(bucket)));
        }
        self.install_decoded_buckets(decoded);
        Ok(())
    }

    /// Installs already decoded buckets under one lock, first-insert-wins.
    fn install_decoded_buckets(&self, decoded: Vec<(usize, Arc<ChunkRowIndexBucket>)>) {
        let mut guard = self.buckets.lock().unwrap_or_else(|p| p.into_inner());
        for (bid, bucket) in decoded {
            guard[bid].get_or_insert(bucket);
        }
    }

    /// Maps each `(bid, range)` of `missing` through `fetched` and installs the buckets. A missing fetched range
    /// is `Corrupt`, and nothing is installed in that case.
    pub(crate) fn install_fetched_bucket_map(
        &self,
        missing: &[(usize, (u64, u64))],
        fetched: &HashMap<(u64, u64), Bytes>,
    ) -> Result<(), FormatError> {
        let mut pairs: Vec<(usize, Bytes)> = Vec::with_capacity(missing.len());
        for &(bid, range) in missing {
            let bytes = fetched.get(&range).ok_or(FormatError::Corrupt {
                reason: "missing fetched cr01 bucket",
            })?;
            pairs.push((bid, bytes.clone()));
        }
        self.install_fetched_buckets(&pairs)
    }

    /// Zero-I/O lookup of RG-local row IDs (`global_row - rg_first_row`) in `rg_first_row..rg_end_row` that
    /// reference any `(pack_idx, cid)` in `cids`. Uncached touched buckets are decoded from the inline section
    /// (`ChunkRowIndexCache` built with an inline section); every touched bucket must already be cached otherwise.
    pub(crate) fn lookup_cached_rows_in_rg(
        &self,
        pack_idx: u16,
        cids: &[u32],
        rg_first_row: u32,
        rg_end_row: u32,
    ) -> Result<Vec<u32>, FormatError> {
        if cids.is_empty() || rg_first_row >= rg_end_row || self.header.entry_count == 0 {
            return Ok(Vec::new());
        }
        let nb = usize::from(self.header.num_buckets);
        let mut unique_cids = cids.to_vec();
        unique_cids.sort_unstable();
        unique_cids.dedup();

        let touched_bids = self.touched_bucket_ids(pack_idx, &unique_cids);
        if touched_bids.is_empty() {
            return Ok(Vec::new());
        }

        if let Some(ref inline) = self.inline_section {
            let missing_bids: Vec<usize> = {
                let guard = self.buckets.lock().unwrap_or_else(|p| p.into_inner());
                touched_bids
                    .iter()
                    .copied()
                    .filter(|&bid| guard[bid].is_none())
                    .collect()
            };
            if !missing_bids.is_empty() {
                let mut decoded: Vec<(usize, Arc<ChunkRowIndexBucket>)> =
                    Vec::with_capacity(missing_bids.len());
                for &bid in &missing_bids {
                    let (s, e) = self.header.bucket_payload_range(bid);
                    let abs_s = self.header.payloads_rel_off + s;
                    let abs_e = self.header.payloads_rel_off + e;
                    let slice = inline.get(abs_s..abs_e).ok_or(FormatError::Corrupt {
                        reason: "cr01 inline bucket slice out of bounds",
                    })?;
                    let bucket = ChunkRowIndexBucket::decode(
                        slice,
                        bid,
                        nb,
                        self.header.total_rows,
                        self.header.flags,
                    )?;
                    decoded.push((bid, Arc::new(bucket)));
                }
                self.install_decoded_buckets(decoded);
            }
        }

        let mut bucket_refs: Vec<Option<Arc<ChunkRowIndexBucket>>> = vec![None; nb];
        {
            let guard = self.buckets.lock().unwrap_or_else(|p| p.into_inner());
            for &bid in &touched_bids {
                let bucket = guard[bid].as_ref().ok_or(FormatError::Corrupt {
                    reason: "cr01 bucket missing after install",
                })?;
                bucket_refs[bid] = Some(Arc::clone(bucket));
            }
        }

        let mut out = Vec::new();
        for &cid in &unique_cids {
            let bid = cr01_bucket_for_chunk(pack_idx, cid, nb);
            if let Some(ref bucket) = bucket_refs[bid] {
                let rows = bucket.lookup(pack_idx, cid);
                if !rows.is_empty() {
                    let lo = rows.partition_point(|&r| r < rg_first_row);
                    let hi = rows[lo..].partition_point(|&r| r < rg_end_row) + lo;
                    for &r in &rows[lo..hi] {
                        out.push(r - rg_first_row);
                    }
                }
            }
        }
        out.sort_unstable();
        out.dedup();
        Ok(out)
    }

    /// Looks up all RG-local row IDs (`global_row - rg_first_row`) in `rg_first_row..rg_end_row`
    /// that reference any `(pack_idx, cid)` in `cids`, loading only uncached touched buckets.
    /// Uncached non-inline buckets are read with one `fetch_coalesced_blocks` call when `coalesce`, else
    /// with one `fetch_exact_blocks` call. Test-only: evaluation drives `Cr01ColEvalStepper` instead.
    #[cfg(test)]
    pub(crate) fn lookup_rows_in_rg(
        &self,
        reader: &dyn RangeReader,
        pack_idx: u16,
        cids: &[u32],
        rg_first_row: u32,
        rg_end_row: u32,
        coalesce: bool,
    ) -> Result<Vec<u32>, FormatError> {
        if cids.is_empty() || rg_first_row >= rg_end_row || self.header.entry_count == 0 {
            return Ok(Vec::new());
        }
        if self.inline_section.is_none() {
            let missing = self.plan_missing_bucket_ranges(pack_idx, cids)?;
            if !missing.is_empty() {
                let raw: Vec<(u64, u64)> = missing.iter().map(|&(_, range)| range).collect();
                let fetched = if coalesce {
                    fetch_coalesced_blocks(reader, &raw, None)?
                } else {
                    fetch_exact_blocks(reader, &raw)?
                };
                self.install_fetched_bucket_map(&missing, &fetched)?;
            }
        }
        self.lookup_cached_rows_in_rg(pack_idx, cids, rg_first_row, rg_end_row)
    }
}

/// What `chunk_row_index` needs for a column's `CR01` header before any I/O.
pub(crate) enum Cr01HeaderPlan {
    /// No `ChunkRowIndex` lazy-dir entry for the column.
    NoIndex,
    /// Already cached, or built from inline bytes and now cached.
    Ready(Arc<ChunkRowIndexCache>),
    /// The caller must read exactly this range and pass the bytes to `install_chunk_row_index_header`.
    Fetch(Range<u64>),
}

/// Parsed Hot Tail metadata for a `.cetra` file (opened in 1 GET).
pub struct CetraFileMeta {
    /// Total file byte length.
    pub file_len: u64,
    /// Decoded 112-byte Postscript.
    pub postscript: Postscript,
    /// Decoded FormatSchema, sort key, pack IDs, locality groups, and shredded map metadata.
    pub schema_meta: FileSchemaMeta,
    /// Physical column directory (`num_phys_cols` entries).
    pub col_dir: Vec<ColumnDirEntry>,
    /// Row-group directory (`num_row_groups` entries).
    pub rg_dir: Vec<RowGroupEntry>,
    /// Mini-block directory (`total_blocks` entries).
    pub block_dir: Vec<BlockEntry>,
    /// Raw Hot Bloom bytes from the Hot Tail.
    pub hot_bloom_bytes: Bytes,
    /// Raw Hot Dict bytes from the Hot Tail.
    pub hot_dict_bytes: Bytes,
    /// Lazy Index directory entries (`lazy_dir_len / 24` entries).
    pub lazy_dir: Vec<LazyIndexEntry>,
    /// Absolute byte offset where the stored Hot Tail begins.
    pub hot_tail_start: u64,
    /// Lazy index sections already captured inside the initial tail prefetch, keyed by
    /// index into `lazy_dir`.
    pub(crate) inline_lazy: HashMap<usize, Bytes>,
    /// Lazily loaded `CR01` bucketed chunk->row indexes, keyed by `phys_col_id`.
    pub(crate) chunk_row_indexes: Mutex<HashMap<usize, Arc<ChunkRowIndexCache>>>,
    /// Exact [`PhysicalType`] per physical column index (`0..num_phys_cols`).
    pub(crate) phys_col_types: Vec<PhysicalType>,
    /// Lazily decoded Hot-Tail SBBF bloom indexes, indexed by physical column ID (`col_dir` order).
    hot_bloom_cache: Vec<OnceLock<Arc<BloomIndex>>>,
}

impl Clone for CetraFileMeta {
    fn clone(&self) -> Self {
        let cr01_clone = self
            .chunk_row_indexes
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let num_cols = self.col_dir.len();
        Self {
            file_len: self.file_len,
            postscript: self.postscript,
            schema_meta: self.schema_meta.clone(),
            col_dir: self.col_dir.clone(),
            rg_dir: self.rg_dir.clone(),
            block_dir: self.block_dir.clone(),
            hot_bloom_bytes: self.hot_bloom_bytes.clone(),
            hot_dict_bytes: self.hot_dict_bytes.clone(),
            lazy_dir: self.lazy_dir.clone(),
            hot_tail_start: self.hot_tail_start,
            inline_lazy: self.inline_lazy.clone(),
            chunk_row_indexes: Mutex::new(cr01_clone),
            phys_col_types: self.phys_col_types.clone(),
            hot_bloom_cache: (0..num_cols).map(|_| OnceLock::new()).collect(),
        }
    }
}

impl fmt::Debug for CetraFileMeta {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let cr01_cached = self
            .chunk_row_indexes
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .len();
        f.debug_struct("CetraFileMeta")
            .field("file_len", &self.file_len)
            .field("row_count", &self.postscript.row_count)
            .field("num_logical_cols", &self.postscript.num_logical_cols)
            .field("num_phys_cols", &self.postscript.num_phys_cols)
            .field("num_row_groups", &self.postscript.num_row_groups)
            .field("total_blocks", &self.postscript.total_blocks)
            .field("cr01_cached_cols", &cr01_cached)
            .finish()
    }
}

/// Returns the initial tail range `tail_start..file_len` of a `.cetra` file.
///
/// Validates `file_len >= FILE_HEADER_LEN + POSTSCRIPT_LEN` first; `tail_start` is
/// `file_len - max(tail_hint or DEFAULT_TAIL_HINT, POSTSCRIPT_LEN)`, saturating at 0.
pub(crate) fn cetra_open_tail_range(
    file_len: u64,
    tail_hint: Option<u32>,
) -> Result<Range<u64>, FormatError> {
    let min_len = (FILE_HEADER_LEN + POSTSCRIPT_LEN) as u64;
    if file_len < min_len {
        return Err(FormatError::Corrupt {
            reason: "cetra file smaller than header + postscript",
        });
    }

    let hint = u64::from(tail_hint.unwrap_or(DEFAULT_TAIL_HINT)).max(POSTSCRIPT_LEN as u64);
    let tail_start = file_len.saturating_sub(hint);
    Ok(tail_start..file_len)
}

/// Result of the tail step of a `.cetra` open.
pub(crate) struct CetraOpenPrefix {
    pub(crate) ps: Postscript,
    pub(crate) hot_tail_start: u64,
    /// The `tail_start` passed to `cetra_open_prefix` (the finish step slices `tail` relative to it).
    pub(crate) tail_start: u64,
    /// `Some(hot_tail_start..tail_start)` iff `tail.len() < ps.hot_tail_len as usize`
    /// (the missing prefix of the stored Hot Tail body not already captured in `tail`).
    pub(crate) body_range: Option<Range<u64>>,
}

/// Runs the tail checks of a `.cetra` open, in order: the tail length check, `Postscript::decode`,
/// the flag checks, the row-group/logical-column check, the `hot_tail_len` bounds check, and the
/// `tail_start == 0` `FileHeader` check.
pub(crate) fn cetra_open_prefix(
    file_len: u64,
    tail_start: u64,
    tail: &[u8],
) -> Result<CetraOpenPrefix, FormatError> {
    let expected_tail_len = file_len
        .checked_sub(tail_start)
        .ok_or(FormatError::Corrupt {
            reason: "invalid tail_start",
        })?;
    if tail.len() as u64 != expected_tail_len || tail.len() < POSTSCRIPT_LEN {
        return Err(FormatError::Corrupt {
            reason: "short read on cetra postscript",
        });
    }

    let ps = Postscript::decode(&tail[tail.len() - POSTSCRIPT_LEN..])?;
    if (ps.flags & FLAG_HAS_PACK_PATHS) != 0 && (ps.flags & FLAG_HAS_PACK_REFS) == 0 {
        return Err(FormatError::Corrupt {
            reason: "FLAG_HAS_PACK_PATHS requires FLAG_HAS_PACK_REFS",
        });
    }
    if (ps.flags & FLAG_HAS_PACK_HINTS) != 0 && (ps.flags & FLAG_HAS_PACK_REFS) == 0 {
        return Err(FormatError::Corrupt {
            reason: "FLAG_HAS_PACK_HINTS requires FLAG_HAS_PACK_REFS",
        });
    }
    if (ps.flags & FLAG_EMBEDDED_PACK) != 0 {
        if (ps.flags & FLAG_HAS_PACK_PATHS) != 0 {
            return Err(FormatError::Corrupt {
                reason: "FLAG_EMBEDDED_PACK and FLAG_HAS_PACK_PATHS are mutually exclusive",
            });
        }
        if (ps.flags & FLAG_HAS_PACK_HINTS) != 0 {
            return Err(FormatError::Corrupt {
                reason: "FLAG_EMBEDDED_PACK and FLAG_HAS_PACK_HINTS are mutually exclusive",
            });
        }
        if (ps.flags & FLAG_HAS_PACK_REFS) == 0 {
            return Err(FormatError::Corrupt {
                reason: "FLAG_EMBEDDED_PACK requires FLAG_HAS_PACK_REFS",
            });
        }
        if (ps.flags & FLAG_L1_COMPACT) == 0 {
            return Err(FormatError::Corrupt {
                reason: "FLAG_EMBEDDED_PACK requires FLAG_L1_COMPACT",
            });
        }
    }
    if ps.num_row_groups > 0 && ps.num_logical_cols == 0 {
        return Err(FormatError::Corrupt {
            reason: "non-empty row groups with zero logical columns",
        });
    }
    let hot_tail_u64 = u64::from(ps.hot_tail_len);
    if hot_tail_u64 > file_len - FILE_HEADER_LEN as u64 {
        return Err(FormatError::Corrupt {
            reason: "hot_tail_len overlaps file header",
        });
    }
    let hot_tail_start = file_len - hot_tail_u64;

    if tail_start == 0 && tail.len() >= FILE_HEADER_LEN {
        let hdr = FileHeader::decode(&tail[0..FILE_HEADER_LEN])?;
        if hdr.format_version != ps.format_version
            || hdr.flags != (ps.flags & STATIC_FILE_FLAGS)
            || hdr.checksum_alg != CHECKSUM_ALG_CRC32C
        {
            return Err(FormatError::Corrupt {
                reason: "file header and postscript metadata mismatch",
            });
        }
    }
    let body_range = if tail.len() < ps.hot_tail_len as usize {
        Some(hot_tail_start..tail_start)
    } else {
        None
    };
    Ok(CetraOpenPrefix {
        ps,
        hot_tail_start,
        tail_start,
        body_range,
    })
}

/// Selects the stored hot tail body (from `tail` when `prefix.body_range` is `None`, else
/// stitching `body` — the missing prefix `[hot_tail_start..tail_start)` — with the non-postscript
/// prefix of `tail`), then runs the CRC, decompression, schema, directory, bounds and
/// `inline_lazy` steps in order and returns the [`CetraFileMeta`].
///
/// A `body` that does not match `prefix.body_range` (missing, or present when not needed) is an
/// open-machine misuse and returns `Corrupt { reason: "open machine misuse" }`.
pub(crate) fn cetra_open_finish(
    prefix: &CetraOpenPrefix,
    file_len: u64,
    tail: &[u8],
    body: Option<&[u8]>,
) -> Result<CetraFileMeta, FormatError> {
    let ps = prefix.ps;
    let hot_tail_start = prefix.hot_tail_start;
    let tail_start = prefix.tail_start;
    let stored_body_len = (ps.hot_tail_len as usize) - POSTSCRIPT_LEN;
    let stored_body: Cow<'_, [u8]> = match (&prefix.body_range, body) {
        (None, None) => {
            let start =
                tail.len()
                    .checked_sub(ps.hot_tail_len as usize)
                    .ok_or(FormatError::Corrupt {
                        reason: "open machine misuse",
                    })?;
            Cow::Borrowed(&tail[start..start + stored_body_len])
        }
        (Some(body_range), Some(missing_prefix)) => {
            if body_range.start != hot_tail_start
                || body_range.end != tail_start
                || tail.len() < POSTSCRIPT_LEN
            {
                return Err(FormatError::Corrupt {
                    reason: "open machine misuse",
                });
            }
            let expected_missing = usize::try_from(tail_start.saturating_sub(hot_tail_start))
                .map_err(|_| FormatError::BoundsExceeded {
                    reason: "hot tail prefix exceeds usize",
                })?;
            if missing_prefix.len() != expected_missing {
                return Err(FormatError::Corrupt {
                    reason: "short follow-up read on hot tail body",
                });
            }
            let tail_body = &tail[..tail.len() - POSTSCRIPT_LEN];
            if missing_prefix.len().checked_add(tail_body.len()) != Some(stored_body_len) {
                return Err(FormatError::Corrupt {
                    reason: "open machine misuse",
                });
            }
            if tail_body.is_empty() {
                Cow::Borrowed(missing_prefix)
            } else {
                let mut stitched = Vec::with_capacity(stored_body_len);
                stitched.extend_from_slice(missing_prefix);
                stitched.extend_from_slice(tail_body);
                Cow::Owned(stitched)
            }
        }
        _ => {
            return Err(FormatError::Corrupt {
                reason: "open machine misuse",
            });
        }
    };

    parse_hot_tail(
        file_len,
        hot_tail_start,
        ps,
        stored_body.as_ref(),
        Some((tail_start, tail_start, tail)),
    )
}

/// Decodes and validates the Hot Tail body (`stored_body`) and constructs a [`CetraFileMeta`].
///
/// When `tail_prefetch` is `Some((prefetch_floor_off, buf_start_off, buf))`, lazy index entries
/// lying in `max(prefetch_floor_off, buf_start_off)..hot_tail_start` are copied into `inline_lazy`.
fn parse_hot_tail(
    file_len: u64,
    hot_tail_start: u64,
    ps: Postscript,
    stored_body: &[u8],
    tail_prefetch: Option<(u64, u64, &[u8])>,
) -> Result<CetraFileMeta, FormatError> {
    if crc32c::crc32c(stored_body) != ps.hot_tail_crc32c {
        return Err(FormatError::ChecksumMismatch {
            context: "hot tail",
        });
    }

    let hot_codec = if (ps.flags & FLAG_HOT_TAIL_ZSTD) != 0 {
        Codec::Zstd
    } else if (ps.flags & FLAG_HOT_TAIL_LZ4) != 0 {
        Codec::Lz4
    } else {
        Codec::None
    };
    let raw_body = decompress_checked(
        stored_body,
        hot_codec,
        ps.hot_tail_raw_len as usize,
        MAX_HOT_TAIL_BYTES,
    )?;
    let schema_slice =
        &raw_body[ps.schema_off as usize..ps.schema_off as usize + ps.schema_len as usize];
    let schema_meta = decode_schema_with_flags(schema_slice, ps.flags)?;
    if schema_meta.schema.len() != ps.num_logical_cols as usize {
        return Err(FormatError::Corrupt {
            reason: "schema logical field count mismatch with postscript",
        });
    }

    let num_phys_cols = ps.num_phys_cols as usize;
    let mut col_dir = Vec::with_capacity(num_phys_cols);
    for idx in 0..num_phys_cols {
        let off = ps.col_dir_off as usize + idx * COLUMN_DIR_ENTRY_LEN;
        let entry = ColumnDirEntry::decode(&raw_body[off..off + COLUMN_DIR_ENTRY_LEN])?;
        if entry.phys_col_id as usize != idx {
            return Err(FormatError::Corrupt {
                reason: "column directory phys_col_id out of sequence",
            });
        }
        if (entry.logical_col_id as usize) >= ps.num_logical_cols as usize {
            return Err(FormatError::Corrupt {
                reason: "column directory logical_col_id out of bounds",
            });
        }
        if idx < ps.num_logical_cols as usize && entry.logical_col_id as usize != idx {
            return Err(FormatError::Corrupt {
                reason: "logical column directory logical_col_id mismatch",
            });
        }
        let blk_end = entry.first_block_idx.checked_add(entry.num_blocks).ok_or(
            FormatError::BoundsExceeded {
                reason: "column block range overflow",
            },
        )?;
        if blk_end > ps.total_blocks {
            return Err(FormatError::Corrupt {
                reason: "column block range exceeds total_blocks",
            });
        }
        col_dir.push(entry);
    }

    let num_logical_cols = ps.num_logical_cols as usize;
    for cd in col_dir.iter().take(num_logical_cols) {
        if (cd.col_flags & COL_FLAG_IS_VARLEN_CHILD) != 0 {
            return Err(FormatError::Corrupt {
                reason: "logical column cannot have COL_FLAG_IS_VARLEN_CHILD set",
            });
        }
    }

    let mut phys_col_types = Vec::with_capacity(num_phys_cols);
    for field in schema_meta.schema.fields() {
        phys_col_types.push(field.data_type.clone());
    }
    phys_col_types.resize(num_phys_cols, PhysicalType::Null);
    let mut owned_subcols = vec![false; num_phys_cols];

    for sm in &schema_meta.shredded_maps {
        if (sm.logical_col_idx as usize) >= num_logical_cols {
            return Err(FormatError::Corrupt {
                reason: "shredded map logical_col_idx out of bounds",
            });
        }
        if !schema_meta.schema.fields()[sm.logical_col_idx as usize]
            .data_type
            .is_map_utf8()
        {
            return Err(FormatError::Corrupt {
                reason: "shredded map logical_col_idx is not Map<Utf8, Utf8, nullable>",
            });
        }
        for k in &sm.keys {
            let sidx = k.sub_col_idx as usize;
            if sidx < num_logical_cols || sidx >= num_phys_cols {
                return Err(FormatError::Corrupt {
                    reason: "shredded map sub_col_idx out of physical column range",
                });
            }
            if col_dir[sidx].logical_col_id != sm.logical_col_idx {
                return Err(FormatError::Corrupt {
                    reason: "shredded map sub_col_idx logical_col_id mismatch",
                });
            }
            if (col_dir[sidx].col_flags & COL_FLAG_IS_VARLEN_CHILD) != 0 {
                return Err(FormatError::Corrupt {
                    reason: "shredded map sub-column cannot have COL_FLAG_IS_VARLEN_CHILD set",
                });
            }
            if owned_subcols[sidx] {
                return Err(FormatError::Corrupt {
                    reason: "duplicate shredded map sub_col_idx",
                });
            }
            owned_subcols[sidx] = true;
            phys_col_types[sidx] = PhysicalType::Utf8;
        }
    }

    let expected_struct_cols = schema_meta
        .schema
        .fields()
        .iter()
        .filter(|f| peel_struct_logical_type(&f.data_type).is_some())
        .count();
    if expected_struct_cols > 0 && (ps.flags & FLAG_HAS_SHREDDED_STRUCTS) == 0 {
        return Err(FormatError::Corrupt {
            reason: "schema contains Struct column without FLAG_HAS_SHREDDED_STRUCTS",
        });
    }
    if schema_meta.shredded_structs.len() != expected_struct_cols {
        return Err(FormatError::Corrupt {
            reason: "shredded_structs count does not match schema Struct columns",
        });
    }

    let mut prev_struct_logical: Option<usize> = None;
    for dir in &schema_meta.shredded_structs {
        let lidx = dir.logical_col_idx as usize;
        if lidx >= num_logical_cols {
            return Err(FormatError::Corrupt {
                reason: "shredded struct logical_col_idx out of bounds",
            });
        }
        if let Some(prev) = prev_struct_logical
            && lidx <= prev
        {
            return Err(FormatError::Corrupt {
                reason: "shredded_structs must have strictly increasing logical_col_idx",
            });
        }
        prev_struct_logical = Some(lidx);

        let Some((expected_depth, struct_fields)) =
            peel_struct_logical_type(&schema_meta.schema.fields()[lidx].data_type)
        else {
            return Err(FormatError::Corrupt {
                reason: "shredded struct logical_col_idx is not Struct or List<Struct>",
            });
        };
        if dir.list_depth != expected_depth || usize::from(dir.list_depth) > MAX_NESTING_DEPTH {
            return Err(FormatError::Corrupt {
                reason: "shredded struct dir list_depth mismatch with schema",
            });
        }
        let Some(remaining_depth) = MAX_NESTING_DEPTH.checked_sub(usize::from(dir.list_depth) + 1)
        else {
            return Err(FormatError::Corrupt {
                reason: "shredded struct list_depth exceeds MAX_NESTING_DEPTH",
            });
        };
        validate_shredded_struct_children(
            dir.logical_col_idx,
            col_dir[lidx].locality_group,
            &dir.children,
            struct_fields,
            dir.list_depth > 0,
            remaining_depth,
            num_logical_cols,
            &col_dir,
            &mut owned_subcols,
            &mut phys_col_types,
        )?;
    }

    if owned_subcols[num_logical_cols..]
        .iter()
        .any(|&owned| !owned)
    {
        return Err(FormatError::Corrupt {
            reason: "orphan physical sub-column not owned by shredded_maps or shredded_structs",
        });
    }

    for (pidx, cd) in col_dir.iter().enumerate() {
        let has_payload_flag = (cd.col_flags & COL_FLAG_IS_PAYLOAD_REFS) != 0;
        let is_ext_payload = cd.locality_group == LocalityGroup::ExternalPayload;
        if has_payload_flag != is_ext_payload {
            return Err(FormatError::Corrupt {
                reason: "COL_FLAG_IS_PAYLOAD_REFS must match LocalityGroup::ExternalPayload",
            });
        }
        if is_ext_payload
            && !matches!(
                phys_col_types[pidx],
                PhysicalType::Utf8 | PhysicalType::Binary
            )
        {
            return Err(FormatError::Corrupt {
                reason: "ExternalPayload column must have Utf8 or Binary physical type",
            });
        }
    }

    let num_row_groups = ps.num_row_groups as usize;
    let rg_dir = decode_rg_dir_soa(&raw_body[ps.rg_dir_off as usize..], num_row_groups)?;
    let mut expected_first_row = 0u64;
    for rg in &rg_dir {
        if u64::from(rg.first_row) != expected_first_row {
            return Err(FormatError::Corrupt {
                reason: "row group first_row not contiguous",
            });
        }
        expected_first_row = expected_first_row
            .checked_add(u64::from(rg.row_count))
            .ok_or(FormatError::BoundsExceeded {
                reason: "row group row_count sum overflow",
            })?;
        validate_rg_bounds(rg, hot_tail_start)?;
    }
    if expected_first_row != ps.row_count {
        return Err(FormatError::Corrupt {
            reason: "row group row_counts do not sum to postscript row_count",
        });
    }

    let total_blocks = ps.total_blocks as usize;
    let block_dir = decode_block_dir_soa(&raw_body[ps.block_dir_off as usize..], total_blocks)?;
    for blk in &block_dir {
        if blk.stored_len > 0 {
            let total_blk = (BLOCK_FRAME_HEADER_LEN as u64)
                .checked_add(u64::from(blk.stored_len))
                .ok_or(FormatError::BoundsExceeded {
                    reason: "block byte span overflow",
                })?;
            let blk_end = blk
                .offset
                .checked_add(total_blk)
                .ok_or(FormatError::BoundsExceeded {
                    reason: "block end offset overflow",
                })?;
            if blk.offset < FILE_HEADER_LEN as u64 || blk_end > hot_tail_start {
                return Err(FormatError::Corrupt {
                    reason: "block offset lies outside file data region",
                });
            }
        }
    }

    // Validate every physical column's blocks partition each RG's exact row range
    // with identical mini-block count and identical (first_row, row_count), and every
    // non-inline block lies within its owning RG's [core_offset .. wide_offset + wide_len].
    let mut cursors = vec![0usize; num_phys_cols];
    for rg in &rg_dir {
        let rg_start = u64::from(rg.first_row);
        let rg_end =
            rg_start
                .checked_add(u64::from(rg.row_count))
                .ok_or(FormatError::BoundsExceeded {
                    reason: "row group row end overflow",
                })?;
        let rg_wide_end = rg.wide_offset.checked_add(u64::from(rg.wide_len)).ok_or(
            FormatError::BoundsExceeded {
                reason: "row group wide end overflow",
            },
        )?;

        if num_phys_cols == 0 {
            continue;
        }

        let mut expected_mbs: Vec<(u32, u16)> = Vec::new();
        {
            let cd0 = &col_dir[0];
            let col0_start = cd0.first_block_idx as usize;
            let col0_end = col0_start + cd0.num_blocks as usize;
            let mut cursor = col0_start + cursors[0];
            let mut expected_row = rg_start;
            while expected_row < rg_end {
                if cursor >= col0_end {
                    return Err(FormatError::Corrupt {
                        reason: "column 0 blocks do not cover row group row range",
                    });
                }
                let blk = &block_dir[cursor];
                if blk.row_count == 0 || blk.null_count > blk.row_count {
                    return Err(FormatError::Corrupt {
                        reason: "invalid mini-block row_count or null_count",
                    });
                }
                if u64::from(blk.first_row) != expected_row {
                    return Err(FormatError::Corrupt {
                        reason: "mini-block first_row not contiguous within row group",
                    });
                }
                let next_row = expected_row + u64::from(blk.row_count);
                if next_row > rg_end {
                    return Err(FormatError::Corrupt {
                        reason: "mini-block extends past row group row range",
                    });
                }
                if (cd0.col_flags & COL_FLAG_IS_VARLEN_CHILD) != 0 {
                    if blk.null_count != 0 {
                        return Err(FormatError::Corrupt {
                            reason: "varlen child BlockEntry must have null_count == 0",
                        });
                    }
                    if blk.payload_split_inline_prefix_len()?.is_some() {
                        return Err(FormatError::Corrupt {
                            reason: "varlen child PayloadRefs cannot use split-inline mode",
                        });
                    }
                }
                validate_block_in_rg(blk, cd0.col_flags, rg, rg_wide_end)?;
                expected_mbs.push((blk.first_row, blk.row_count));
                expected_row = next_row;
                cursor += 1;
                cursors[0] += 1;
            }
        }

        for (pidx, cd) in col_dir.iter().enumerate().skip(1) {
            let col_start = cd.first_block_idx as usize;
            let col_end = col_start + cd.num_blocks as usize;
            let start_cursor = col_start + cursors[pidx];
            for (cursor, &(exp_first, exp_count)) in (start_cursor..).zip(expected_mbs.iter()) {
                if cursor >= col_end {
                    return Err(FormatError::Corrupt {
                        reason: "physical column missing mini-blocks for row group",
                    });
                }
                let blk = &block_dir[cursor];
                if blk.first_row != exp_first
                    || blk.row_count != exp_count
                    || blk.null_count > blk.row_count
                {
                    return Err(FormatError::Corrupt {
                        reason: "physical column mini-block layout mismatch in row group",
                    });
                }
                if (cd.col_flags & COL_FLAG_IS_VARLEN_CHILD) != 0 {
                    if blk.null_count != 0 {
                        return Err(FormatError::Corrupt {
                            reason: "varlen child BlockEntry must have null_count == 0",
                        });
                    }
                    if blk.payload_split_inline_prefix_len()?.is_some() {
                        return Err(FormatError::Corrupt {
                            reason: "varlen child PayloadRefs cannot use split-inline mode",
                        });
                    }
                }
                validate_block_in_rg(blk, cd.col_flags, rg, rg_wide_end)?;
                cursors[pidx] += 1;
            }
        }
    }
    for (pidx, cd) in col_dir.iter().enumerate() {
        if cursors[pidx] != cd.num_blocks as usize {
            return Err(FormatError::Corrupt {
                reason: "column directory has blocks outside row groups",
            });
        }
    }

    let hot_bloom_bytes = Bytes::copy_from_slice(
        &raw_body[ps.hot_bloom_off as usize..ps.hot_bloom_off as usize + ps.hot_bloom_len as usize],
    );
    let hot_dict_bytes = Bytes::copy_from_slice(
        &raw_body[ps.hot_dict_off as usize..ps.hot_dict_off as usize + ps.hot_dict_len as usize],
    );

    let hot_cr01_base = (ps.lazy_dir_off as usize) + (ps.lazy_dir_len as usize);
    let lazy_count = (ps.lazy_dir_len as usize) / LAZY_INDEX_ENTRY_LEN;
    let mut lazy_dir = Vec::with_capacity(lazy_count);
    let mut inline_lazy: HashMap<usize, Bytes> = HashMap::new();
    let mut seen_lazy_keys: HashSet<(u8, u32)> = HashSet::new();
    let mut inline_lazy_bytes = 0usize;
    for idx in 0..lazy_count {
        let off = ps.lazy_dir_off as usize + idx * LAZY_INDEX_ENTRY_LEN;
        let entry = LazyIndexEntry::decode(&raw_body[off..off + LAZY_INDEX_ENTRY_LEN])?;
        if (entry.phys_col_id as usize) >= num_phys_cols {
            return Err(FormatError::Corrupt {
                reason: "lazy index phys_col_id out of bounds",
            });
        }
        let is_first_for_key = seen_lazy_keys.insert((entry.kind as u8, entry.phys_col_id));
        if entry.kind == LazyIndexKind::ChunkRowHeader {
            if (entry.len as usize) > MAX_CR01_HEADER_BYTES {
                return Err(FormatError::BoundsExceeded {
                    reason: "inline cr01 header exceeds MAX_CR01_HEADER_BYTES",
                });
            }
            let rel_s = usize::try_from(entry.offset).map_err(|_| FormatError::Corrupt {
                reason: "inline cr01 header lies outside hot tail",
            })?;
            let abs_s = hot_cr01_base
                .checked_add(rel_s)
                .ok_or(FormatError::Corrupt {
                    reason: "inline cr01 header lies outside hot tail",
                })?;
            let abs_e = abs_s
                .checked_add(entry.len as usize)
                .ok_or(FormatError::Corrupt {
                    reason: "inline cr01 header lies outside hot tail",
                })?;
            let slice = raw_body.get(abs_s..abs_e).ok_or(FormatError::Corrupt {
                reason: "inline cr01 header lies outside hot tail",
            })?;
            if crc32c::crc32c(slice) != entry.crc32c {
                return Err(FormatError::ChecksumMismatch {
                    context: "inline cr01 header",
                });
            }
            if is_first_for_key {
                inline_lazy.insert(idx, Bytes::copy_from_slice(slice));
            }
        } else {
            let end = entry.offset.checked_add(u64::from(entry.len)).ok_or(
                FormatError::BoundsExceeded {
                    reason: "lazy index end offset overflow",
                },
            )?;
            if entry.offset < FILE_HEADER_LEN as u64 || end > hot_tail_start {
                return Err(FormatError::Corrupt {
                    reason: "lazy index section lies outside file data region",
                });
            }
            if is_first_for_key
                && let Some((prefetch_floor_off, buf_start_off, buf)) = tail_prefetch
            {
                let effective_floor = prefetch_floor_off.max(buf_start_off);
                if entry.offset >= effective_floor
                    && end <= hot_tail_start
                    && let Ok(rel_s) = usize::try_from(entry.offset - buf_start_off)
                    && let Some(rel_e) = rel_s.checked_add(entry.len as usize)
                    && let Some(slice) = buf.get(rel_s..rel_e)
                    && let Some(next_total) = inline_lazy_bytes.checked_add(slice.len())
                    && next_total <= buf.len()
                {
                    inline_lazy_bytes = next_total;
                    inline_lazy.insert(idx, Bytes::copy_from_slice(slice));
                }
            }
        }
        lazy_dir.push(entry);
    }

    for cd in &col_dir {
        if cd.col_flags & COL_FLAG_BLOOM_IN_HOT_TAIL != 0 && cd.bloom_len > 0 {
            let end = cd.bloom_offset.checked_add(u64::from(cd.bloom_len)).ok_or(
                FormatError::BoundsExceeded {
                    reason: "hot bloom offset + len overflow",
                },
            )?;
            if end > hot_bloom_bytes.len() as u64 {
                return Err(FormatError::Corrupt {
                    reason: "column hot bloom out of bounds",
                });
            }
        }
        if cd.col_flags & COL_FLAG_DICT_IN_HOT_TAIL != 0 && cd.dict_len > 0 {
            let end = cd.dict_offset.checked_add(u64::from(cd.dict_len)).ok_or(
                FormatError::BoundsExceeded {
                    reason: "hot dict offset + len overflow",
                },
            )?;
            if end > hot_dict_bytes.len() as u64 {
                return Err(FormatError::Corrupt {
                    reason: "column hot dict out of bounds",
                });
            }
        }
    }

    if let Some((off, len)) = schema_meta.embedded_pack {
        if schema_meta.pack_ids.len() != 1 {
            return Err(FormatError::Corrupt {
                reason: "embedded pack requires exactly one pack_id",
            });
        }
        if len < (PACK_HEADER_LEN + PACK_POSTSCRIPT_LEN) as u64 {
            return Err(FormatError::Corrupt {
                reason: "embedded pack smaller than header + postscript",
            });
        }
        let emb_end = off.checked_add(len).ok_or(FormatError::BoundsExceeded {
            reason: "embedded pack end offset overflows u64",
        })?;
        let mut max_rg_end = FILE_HEADER_LEN as u64;
        for rg in &rg_dir {
            if rg.core_len > 0 {
                let end = rg.core_offset.checked_add(u64::from(rg.core_len)).ok_or(
                    FormatError::BoundsExceeded {
                        reason: "row group core end overflow",
                    },
                )?;
                max_rg_end = max_rg_end.max(end);
            }
            if rg.wide_len > 0 {
                let end = rg.wide_offset.checked_add(u64::from(rg.wide_len)).ok_or(
                    FormatError::BoundsExceeded {
                        reason: "row group wide end overflow",
                    },
                )?;
                max_rg_end = max_rg_end.max(end);
            }
            if rg.l0_payload_len > 0 {
                let end = rg
                    .l0_payload_offset
                    .checked_add(u64::from(rg.l0_payload_len))
                    .ok_or(FormatError::BoundsExceeded {
                        reason: "row group l0_payload end overflow",
                    })?;
                max_rg_end = max_rg_end.max(end);
            }
        }
        let min_lazy_off = lazy_dir
            .iter()
            .filter(|e| e.kind != LazyIndexKind::ChunkRowHeader)
            .map(|e| e.offset)
            .min()
            .unwrap_or(hot_tail_start);
        let upper_bound = min_lazy_off.min(hot_tail_start);
        if off < max_rg_end || emb_end > upper_bound {
            return Err(FormatError::Corrupt {
                reason: "embedded pack overlaps row groups or lazy/hot tail sections",
            });
        }
    }

    let num_cols = col_dir.len();
    Ok(CetraFileMeta {
        file_len,
        postscript: ps,
        schema_meta,
        col_dir,
        rg_dir,
        block_dir,
        hot_bloom_bytes,
        hot_dict_bytes,
        lazy_dir,
        hot_tail_start,
        inline_lazy,
        chunk_row_indexes: Mutex::new(HashMap::new()),
        phys_col_types,
        hot_bloom_cache: (0..num_cols).map(|_| OnceLock::new()).collect(),
    })
}

impl CetraFileMeta {
    /// Builds a [`CetraFileMeta`] directly from the in-memory Hot Tail, Postscript, and
    /// `lazy_data_buf` (written at `lazy_data_start..hot_tail_start`) just emitted by
    /// [`crate::CetraWriter`], preserving `inline_lazy` entries within the trailing
    /// `DEFAULT_TAIL_HINT` window for 0-GET remote parity without re-reading disk.
    #[cfg(feature = "write")]
    pub(crate) fn from_written_tail(
        file_len: u64,
        hot_tail_start: u64,
        ps: Postscript,
        hot_tail_stored: &[u8],
        lazy_data_start: u64,
        lazy_data_buf: &[u8],
    ) -> Result<Self, FormatError> {
        let prefetch_floor = file_len.saturating_sub(u64::from(DEFAULT_TAIL_HINT));
        let tail_prefetch =
            (!lazy_data_buf.is_empty()).then_some((prefetch_floor, lazy_data_start, lazy_data_buf));
        parse_hot_tail(file_len, hot_tail_start, ps, hot_tail_stored, tail_prefetch)
    }
    /// Reads and validates the Hot Tail in **1 GET** (with at most 1 follow-up read if `hot_tail_len > tail_hint`).
    pub fn read_from(
        reader: &dyn RangeReader,
        tail_hint: Option<u32>,
    ) -> Result<Self, FormatError> {
        Self::read_from_with_tail(reader, tail_hint).map(|(meta, _, _)| meta)
    }

    /// Reads and validates the Hot Tail using an optional catalog-stored `footer_size` hint
    /// (`Some(0)` is treated as `None`) and returns `(meta, tail_start, tail)` so remote callers
    /// can retain the fetched suffix in [`crate::CetraReader::open_with_shared_meta_and_tail`].
    ///
    /// On remote readers (`reader.is_remote()`), expands the tail fetch ONLY upward from
    /// `DEFAULT_TAIL_HINT` (preserving 1-GET prefetch of `inline_lazy` sections on small files
    /// while also opening large Hot Tails in 1 GET), clamped to `MAX_HOT_TAIL_BYTES`.
    /// On local readers, uses `stored_footer_bytes` directly (ignoring `Some(0)`, clamped to
    /// `MAX_HOT_TAIL_BYTES`).
    pub fn read_from_with_hint_and_tail(
        reader: &dyn RangeReader,
        stored_footer_bytes: Option<u64>,
    ) -> Result<(Self, u64, Bytes), FormatError> {
        let tail_hint = stored_footer_bytes.filter(|&h| h > 0).map(|h| {
            let bytes = if reader.is_remote() {
                h.max(u64::from(DEFAULT_TAIL_HINT))
            } else {
                h
            };
            bytes.min(MAX_HOT_TAIL_BYTES as u64) as u32
        });
        Self::read_from_with_tail(reader, tail_hint)
    }

    /// Reads and validates the Hot Tail using an optional catalog-stored footer size hint
    /// (`Some(0)` is treated as `None`).
    ///
    /// On remote readers (`reader.is_remote()`), expands the tail fetch ONLY upward from
    /// `DEFAULT_TAIL_HINT` (preserving 1-GET prefetch of `inline_lazy` sections on small files
    /// while also opening large Hot Tails in 1 GET), clamped to `MAX_HOT_TAIL_BYTES`.
    /// On local readers, uses `stored_footer_bytes` directly (ignoring `Some(0)`, clamped to
    /// `MAX_HOT_TAIL_BYTES`).
    pub fn read_from_with_hint(
        reader: &dyn RangeReader,
        stored_footer_bytes: Option<u64>,
    ) -> Result<Self, FormatError> {
        Self::read_from_with_hint_and_tail(reader, stored_footer_bytes).map(|(meta, _, _)| meta)
    }

    /// Returns a deterministic non-zero heap memory estimate in bytes for external metadata caches.
    pub fn memory_bytes(&self) -> usize {
        let mut total = size_of::<Self>();
        total = total.saturating_add(
            self.schema_meta
                .sort_cols
                .len()
                .saturating_mul(size_of::<u16>()),
        );
        total = total.saturating_add(self.schema_meta.pack_ids.len().saturating_mul(16));
        total = total.saturating_add(
            self.schema_meta
                .locality_groups
                .len()
                .saturating_mul(size_of::<LocalityGroup>()),
        );
        for field in self.schema_meta.schema.fields() {
            total = total
                .saturating_add(size_of::<FormatField>())
                .saturating_add(field.name.len());
        }
        for sm in &self.schema_meta.shredded_maps {
            total = total.saturating_add(size_of::<crate::format::ShreddedMapDir>());
            for k in &sm.keys {
                total = total
                    .saturating_add(size_of::<crate::format::ShreddedMapKeyEntry>())
                    .saturating_add(k.key.len());
            }
        }
        for dir in &self.schema_meta.shredded_structs {
            total = total
                .saturating_add(size_of::<ShreddedStructDir>())
                .saturating_add(shredded_struct_fields_memory_bytes(&dir.children));
        }
        total = total.saturating_add(
            self.phys_col_types
                .len()
                .saturating_mul(size_of::<PhysicalType>()),
        );
        for p in &self.schema_meta.pack_paths {
            total = total
                .saturating_add(size_of::<String>())
                .saturating_add(p.len());
        }
        for hint in &self.schema_meta.pack_hints {
            total = total
                .saturating_add(size_of::<ExternalPackHint>())
                .saturating_add(
                    hint.compact_trigram_bloom
                        .as_ref()
                        .map_or(0, |b| b.as_bytes().len()),
                )
                .saturating_add(hint.inline_toc.as_ref().map_or(0, Bytes::len));
        }
        if let Some(ref ipc) = self.schema_meta.arrow_schema_ipc {
            total = total.saturating_add(ipc.len());
        }
        total = total.saturating_add(
            self.col_dir
                .len()
                .saturating_mul(size_of::<ColumnDirEntry>()),
        );
        total = total.saturating_add(self.rg_dir.len().saturating_mul(size_of::<RowGroupEntry>()));
        total = total.saturating_add(self.block_dir.len().saturating_mul(size_of::<BlockEntry>()));
        total = total.saturating_add(self.hot_bloom_bytes.len());
        total = total.saturating_add(self.hot_dict_bytes.len());
        total = total.saturating_add(
            self.lazy_dir
                .len()
                .saturating_mul(size_of::<LazyIndexEntry>()),
        );
        for b in self.inline_lazy.values() {
            total = total
                .saturating_add(size_of::<usize>())
                .saturating_add(size_of::<Bytes>())
                .saturating_add(b.len());
        }
        {
            let cr01_guard = self
                .chunk_row_indexes
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            for cache in cr01_guard.values() {
                total = total
                    .saturating_add(size_of::<usize>())
                    .saturating_add(size_of::<Arc<ChunkRowIndexCache>>())
                    .saturating_add(cache.memory_bytes());
            }
        }
        total = total.saturating_add(
            self.hot_bloom_cache
                .len()
                .saturating_mul(size_of::<OnceLock<Arc<BloomIndex>>>()),
        );
        for slot in &self.hot_bloom_cache {
            if let Some(bloom) = slot.get() {
                let bloom_bytes = match bloom.as_ref() {
                    BloomIndex::File(bf) => bf.num_blocks().saturating_mul(32),
                    BloomIndex::PerRowGroup(rgs) => rgs
                        .iter()
                        .map(|bf| bf.num_blocks().saturating_mul(32))
                        .sum(),
                };
                total = total
                    .saturating_add(size_of::<BloomIndex>())
                    .saturating_add(bloom_bytes);
            }
        }
        total
    }

    /// Reads and validates the Hot Tail, also returning `(tail_start, tail)` from the initial
    /// tail prefetch so remote readers can retain covered data bytes in [`crate::io::TailCachedReader`].
    ///
    /// This is the sync driver of [`OpenMachine`]: it performs the same reads in the same order.
    pub(crate) fn read_from_with_tail(
        reader: &dyn RangeReader,
        tail_hint: Option<u32>,
    ) -> Result<(Self, u64, Bytes), FormatError> {
        let mut machine = OpenMachine::new(reader.file_len(), tail_hint)?;
        loop {
            match machine.poll()? {
                OpenStep::NeedRange(range) => machine.feed(reader.read_range(range)?)?,
                OpenStep::Done(opened) => return Ok((opened.meta, opened.tail_start, opened.tail)),
            }
        }
    }

    /// Returns the logical [`FormatSchema`].
    pub fn schema(&self) -> &Arc<FormatSchema> {
        &self.schema_meta.schema
    }

    /// Total row count in the file.
    pub fn row_count(&self) -> u64 {
        self.postscript.row_count
    }

    /// Number of PAX Row Groups.
    pub fn num_row_groups(&self) -> usize {
        self.rg_dir.len()
    }

    /// Returns the `(offset, len)` byte span of the embedded `.ctpk` pack, if present.
    pub fn embedded_pack(&self) -> Option<(u64, u64)> {
        self.schema_meta.embedded_pack
    }

    /// Returns `true` when this file embeds a self-contained `.ctpk` pack.
    pub fn has_embedded_pack(&self) -> bool {
        self.schema_meta.embedded_pack.is_some()
    }

    /// Returns the optional 1:1 [`ExternalPackHint`] recorded for `pack_id`, if present.
    pub fn pack_hint(&self, pack_id: [u8; 16]) -> Option<&ExternalPackHint> {
        let idx = self
            .schema_meta
            .pack_ids
            .iter()
            .position(|&id| id == pack_id)?;
        self.schema_meta.pack_hints.get(idx)
    }

    /// Decodes (and caches) a Hot-Tail-resident SBBF bloom index (`BF01`/`BF02`) for physical column `pidx`, if present.
    pub fn hot_bloom(&self, pidx: usize) -> Result<Option<Arc<BloomIndex>>, FormatError> {
        let Some(cd) = self.col_dir.get(pidx) else {
            return Ok(None);
        };
        if cd.bloom_len == 0 || (cd.col_flags & COL_FLAG_BLOOM_IN_HOT_TAIL) == 0 {
            return Ok(None);
        }
        if let Some(slot) = self.hot_bloom_cache.get(pidx)
            && let Some(cached) = slot.get()
        {
            return Ok(Some(Arc::clone(cached)));
        }
        let start = cd.bloom_offset as usize;
        let end = start + cd.bloom_len as usize;
        let bloom = BloomIndex::from_bytes(&self.hot_bloom_bytes[start..end])?;
        if let BloomIndex::PerRowGroup(rgs) = &bloom
            && rgs.len() != self.rg_dir.len()
        {
            return Err(FormatError::Corrupt {
                reason: "per-RG bloom count does not match num_row_groups",
            });
        }
        let arc = Arc::new(bloom);
        if let Some(slot) = self.hot_bloom_cache.get(pidx) {
            let _ = slot.set(Arc::clone(&arc));
            if let Some(cached) = slot.get() {
                return Ok(Some(Arc::clone(cached)));
            }
        }
        Ok(Some(arc))
    }

    fn expected_dict_data_type(&self, pidx: usize) -> Result<PhysicalType, FormatError> {
        self.phys_col_types
            .get(pidx)
            .cloned()
            .ok_or(FormatError::Corrupt {
                reason: "physical column index out of bounds",
            })
    }

    /// Decodes a Hot-Tail-resident `FileDict` for physical column `pidx`, if present.
    pub fn hot_dict(&self, pidx: usize) -> Result<Option<FileDict>, FormatError> {
        let Some(cd) = self.col_dir.get(pidx) else {
            return Ok(None);
        };
        if cd.dict_len == 0
            || (cd.col_flags & COL_FLAG_HAS_FILE_DICT) == 0
            || (cd.col_flags & COL_FLAG_DICT_IN_HOT_TAIL) == 0
        {
            return Ok(None);
        }
        let start = cd.dict_offset as usize;
        let end = start + cd.dict_len as usize;
        let sorted = (cd.col_flags & COL_FLAG_DICT_SORTED) != 0;
        let dict = FileDict::decode(&self.hot_dict_bytes[start..end], sorted)?;
        let expected_dt = self.expected_dict_data_type(pidx)?;
        if dict.values().data_type() != expected_dt {
            return Err(FormatError::Corrupt {
                reason: "dictionary data type does not match column schema",
            });
        }
        Ok(Some(dict))
    }

    /// Returns `true` iff `lazy_dir` contains a `CR01` `ChunkRowIndex` entry for physical column `cidx`.
    pub(crate) fn has_chunk_row_index(&self, cidx: usize) -> bool {
        self.lazy_dir
            .iter()
            .any(|e| e.kind == LazyIndexKind::ChunkRowIndex && e.phys_col_id as usize == cidx)
    }

    /// Steps 1–6 of the CR01 header load: returns the cached index, `NoIndex`, a `Ready` index built from the
    /// inline bytes (branches A and B), or `Fetch(range)` for branch C, which the caller must read exactly.
    pub(crate) fn plan_chunk_row_index_header(
        &self,
        cidx: usize,
    ) -> Result<Cr01HeaderPlan, FormatError> {
        {
            let guard = self
                .chunk_row_indexes
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if let Some(cache) = guard.get(&cidx) {
                return Ok(Cr01HeaderPlan::Ready(Arc::clone(cache)));
            }
        }

        let Some((idx, entry)) = self.lazy_dir.iter().enumerate().find(|(_, e)| {
            e.kind == LazyIndexKind::ChunkRowIndex && e.phys_col_id as usize == cidx
        }) else {
            return Ok(Cr01HeaderPlan::NoIndex);
        };

        let section_len = entry.len as usize;
        if section_len > MAX_CHUNK_ROW_INDEX_BYTES {
            return Err(FormatError::BoundsExceeded {
                reason: "cr01 lazy index exceeds MAX_CHUNK_ROW_INDEX_BYTES",
            });
        }
        let section_end =
            entry
                .offset
                .checked_add(u64::from(entry.len))
                .ok_or(FormatError::BoundsExceeded {
                    reason: "cr01 lazy index end overflow",
                })?;
        if section_end > self.hot_tail_start {
            return Err(FormatError::Corrupt {
                reason: "cr01 lazy index overlaps hot tail",
            });
        }

        if let Some(inline) = self.inline_lazy.get(&idx) {
            if inline.len() != section_len {
                return Err(FormatError::Corrupt {
                    reason: "cr01 inline lazy section length mismatch",
                });
            }
            if crc32c::crc32c(inline) != entry.crc32c {
                return Err(FormatError::ChecksumMismatch {
                    context: "cr01 lazy index",
                });
            }
            let header = ChunkRowIndexHeader::parse(inline, section_len)?;
            return self
                .finish_chunk_row_index(cidx, entry.offset, header, Some(inline.clone()))
                .map(Cr01HeaderPlan::Ready);
        }
        if let Some((hdr_idx, hdr_entry)) = self.lazy_dir.iter().enumerate().find(|(_, e)| {
            e.kind == LazyIndexKind::ChunkRowHeader && e.phys_col_id as usize == cidx
        }) && let Some(hdr_bytes) = self.inline_lazy.get(&hdr_idx)
        {
            if hdr_bytes.len() != hdr_entry.len as usize {
                return Err(FormatError::Corrupt {
                    reason: "cr01 inline header length mismatch",
                });
            }
            if crc32c::crc32c(hdr_bytes) != hdr_entry.crc32c {
                return Err(FormatError::ChecksumMismatch {
                    context: "cr01 inline header",
                });
            }
            let header = ChunkRowIndexHeader::parse(hdr_bytes, section_len)?;
            if hdr_bytes.len() != header.payloads_rel_off {
                return Err(FormatError::Corrupt {
                    reason: "cr01 inline header payloads_rel_off mismatch",
                });
            }
            return self
                .finish_chunk_row_index(cidx, entry.offset, header, None)
                .map(Cr01HeaderPlan::Ready);
        }

        let fetch_len = section_len.min(CR01_MAX_HEADER_BYTES);
        let hdr_end =
            entry
                .offset
                .checked_add(fetch_len as u64)
                .ok_or(FormatError::BoundsExceeded {
                    reason: "cr01 header fetch end overflow",
                })?;
        Ok(Cr01HeaderPlan::Fetch(entry.offset..hdr_end))
    }

    /// Branch C after the exact read of `plan_chunk_row_index_header`'s `Fetch` range: validates the header bytes,
    /// caches the `ChunkRowIndex`, and returns it.
    pub(crate) fn install_chunk_row_index_header(
        &self,
        cidx: usize,
        header_bytes: Bytes,
    ) -> Result<Arc<ChunkRowIndexCache>, FormatError> {
        let Some(entry) = self
            .lazy_dir
            .iter()
            .find(|e| e.kind == LazyIndexKind::ChunkRowIndex && e.phys_col_id as usize == cidx)
        else {
            return Err(FormatError::Corrupt {
                reason: "cr01 header install without lazy index entry",
            });
        };
        let section_len = entry.len as usize;
        let fetch_len = section_len.min(CR01_MAX_HEADER_BYTES);
        if header_bytes.len() != fetch_len {
            return Err(FormatError::Corrupt {
                reason: "short read on cr01 header",
            });
        }
        let header = ChunkRowIndexHeader::parse(&header_bytes, section_len)?;
        let inline_section = if fetch_len == section_len {
            if crc32c::crc32c(&header_bytes) != entry.crc32c {
                return Err(FormatError::ChecksumMismatch {
                    context: "cr01 lazy index",
                });
            }
            Some(header_bytes)
        } else {
            None
        };
        self.finish_chunk_row_index(cidx, entry.offset, header, inline_section)
    }

    /// Steps 8–9 of the CR01 header load, shared by every branch: the `total_rows` check against the postscript,
    /// then a first-insert-wins cache insert.
    fn finish_chunk_row_index(
        &self,
        cidx: usize,
        entry_offset: u64,
        header: ChunkRowIndexHeader,
        inline_section: Option<Bytes>,
    ) -> Result<Arc<ChunkRowIndexCache>, FormatError> {
        if u64::from(header.total_rows) != self.postscript.row_count {
            return Err(FormatError::Corrupt {
                reason: "cr01 header total_rows does not match postscript row_count",
            });
        }
        let cache = ChunkRowIndexCache::new(entry_offset, header, inline_section);

        let mut guard = self
            .chunk_row_indexes
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let arc = guard.entry(cidx).or_insert_with(|| Arc::new(cache));
        Ok(Arc::clone(arc))
    }

    /// Returns the lazily cached [`ChunkRowIndexCache`] for physical column `cidx`, loading
    /// ONLY its `~1 KiB` header on first access (or slicing `inline_lazy` with 0 I/O).
    /// Test-only: evaluation drives the header plan of `Cr01ColEvalStepper` instead.
    #[cfg(test)]
    pub(crate) fn chunk_row_index(
        &self,
        cidx: usize,
        reader: &dyn RangeReader,
    ) -> Result<Option<Arc<ChunkRowIndexCache>>, FormatError> {
        match self.plan_chunk_row_index_header(cidx)? {
            Cr01HeaderPlan::NoIndex => Ok(None),
            Cr01HeaderPlan::Ready(cache) => Ok(Some(cache)),
            Cr01HeaderPlan::Fetch(range) => {
                let header_bytes = reader.read_range(range)?;
                Ok(Some(
                    self.install_chunk_row_index_header(cidx, header_bytes)?,
                ))
            }
        }
    }

    /// Returns the `BlockEntry` slice belonging to Row Group `rg_idx` for physical column `pidx`.
    pub(crate) fn rg_blocks(&self, pidx: usize, rg_idx: usize) -> &[BlockEntry] {
        let cd = &self.col_dir[pidx];
        let rg = &self.rg_dir[rg_idx];
        let col_blocks = &self.block_dir
            [cd.first_block_idx as usize..(cd.first_block_idx + cd.num_blocks) as usize];
        let rg_start = rg.first_row;
        let rg_end = rg.first_row + rg.row_count;
        let lo = col_blocks.partition_point(|b| b.first_row < rg_start);
        let hi = col_blocks.partition_point(|b| b.first_row < rg_end);
        &col_blocks[lo..hi]
    }

    /// Resolves `dotted_path`: checks exact top-level `self.schema_meta.schema.index_of(dotted_path)`
    /// FIRST (so top-level column names containing `.` are never shadowed!), then traverses `shredded_structs`
    /// using greedy child-field matching (checking exact `field.name == rem` first, then
    /// `rem.strip_prefix(&field.name).and_then(|r| r.strip_prefix('.'))`), collecting every ancestor
    /// `StructEncoded`/`ShreddedListHeader` `phys_col_id` into `ancestor_headers`.
    pub(crate) fn resolve_field_path(
        &self,
        dotted_path: &str,
    ) -> Result<Option<ResolvedFieldPath>, FormatError> {
        if dotted_path.is_empty() {
            return Ok(None);
        }
        if let Some(lidx) = self.schema_meta.schema.index_of(dotted_path) {
            let leaf_type = self
                .phys_col_types
                .get(lidx)
                .cloned()
                .ok_or(FormatError::Corrupt {
                    reason: "logical column index out of phys_col_types bounds",
                })?;
            return Ok(Some(ResolvedFieldPath {
                root_logical_col: lidx,
                phys_col_id: lidx,
                leaf_type,
                ancestor_headers: Vec::new(),
                is_varlen_child: false,
            }));
        }
        let fields = self.schema_meta.schema.fields();
        for dir in &self.schema_meta.shredded_structs {
            let lidx = dir.logical_col_idx as usize;
            let root_field = &fields[lidx];
            if let Some(rem) = dotted_path
                .strip_prefix(&root_field.name)
                .and_then(|r| r.strip_prefix('.'))
                && let Some((_, root_fields)) = peel_struct_logical_type(&root_field.data_type)
            {
                let mut ancestor_headers = vec![lidx];
                if let Some((phys_col_id, leaf_type, is_varlen_child)) =
                    resolve_in_shredded_children(
                        &self.col_dir,
                        root_fields,
                        &dir.children,
                        rem,
                        &mut ancestor_headers,
                    )
                {
                    return Ok(Some(ResolvedFieldPath {
                        root_logical_col: lidx,
                        phys_col_id,
                        leaf_type,
                        ancestor_headers,
                        is_varlen_child,
                    }));
                }
            }
        }
        Ok(None)
    }

    /// Reconstructs the dotted path (e.g. `"messages.content"`) for physical column `pidx`.
    #[cfg(feature = "write")]
    pub(crate) fn phys_col_path(&self, pidx: usize) -> Option<String> {
        let fields = self.schema_meta.schema.fields();
        if pidx < fields.len() {
            return Some(fields[pidx].name.clone());
        }
        if pidx >= self.col_dir.len() {
            return None;
        }
        for dir in &self.schema_meta.shredded_structs {
            let lidx = dir.logical_col_idx as usize;
            let root_name = &fields.get(lidx)?.name;
            if let Some((_, root_fields)) = peel_struct_logical_type(&fields[lidx].data_type)
                && let Some(found) =
                    find_phys_col_path_in_children(root_fields, &dir.children, pidx, root_name)
            {
                return Some(found);
            }
        }
        None
    }

    /// Validates `field_paths` against the file schema and `shredded_structs`, returning the
    /// pruned projected [`FormatSchema`] and a per-logical-column [`ProjectedStructNode`] map
    /// for all projected shredded `Struct` / `List<...<Struct>>` columns.
    pub(crate) fn resolve_field_paths_and_proj_schema(
        &self,
        proj_indices: &[usize],
        field_paths: &HashMap<String, Vec<String>>,
    ) -> Result<(FormatSchema, HashMap<usize, ProjectedStructNode>), FormatError> {
        let schema = &self.schema_meta.schema;
        let fields = schema.fields();
        let mut pruned_by_col: HashMap<usize, ProjectedStructNode> = HashMap::new();

        for (col_name, paths) in field_paths {
            let lidx = schema
                .index_of(col_name)
                .ok_or(FormatError::SchemaMismatch {
                    reason: "field_paths column not found in schema",
                })?;
            let Some(dir) = self
                .schema_meta
                .shredded_structs
                .iter()
                .find(|d| d.logical_col_idx as usize == lidx)
            else {
                return Err(FormatError::SchemaMismatch {
                    reason: "field_paths column is not a shredded Struct or List<Struct>",
                });
            };
            if paths.is_empty() {
                return Err(FormatError::SchemaMismatch {
                    reason: "field_paths entry must contain at least one path",
                });
            }
            let Some((_, root_fields)) = peel_struct_logical_type(&fields[lidx].data_type) else {
                return Err(FormatError::Corrupt {
                    reason: "shredded_structs column missing Struct type",
                });
            };
            let mut select_root = SelectNode::Partial(vec![None; root_fields.len()]);
            for p in paths {
                if p.is_empty() || p.starts_with('.') || p.ends_with('.') || p.contains("..") {
                    return Err(FormatError::SchemaMismatch {
                        reason: "field_paths contains empty path or segment",
                    });
                }
                mark_path_in_select_tree(root_fields, &dir.children, p, &mut select_root)?;
            }
            let node = build_projected_struct_node(
                lidx,
                dir.list_depth,
                root_fields,
                &dir.children,
                false,
                &select_root,
            )?;
            pruned_by_col.insert(lidx, node);
        }

        let mut proj_fields = Vec::with_capacity(proj_indices.len());
        let mut projected_structs = HashMap::new();
        for &cidx in proj_indices {
            let mut f = fields.get(cidx).cloned().ok_or(FormatError::InvalidBatch {
                reason: "projection index out of bounds",
            })?;
            if let Some(node) = pruned_by_col.get(&cidx) {
                f.data_type = node.data_type.clone();
                projected_structs
                    .entry(cidx)
                    .or_insert_with(|| node.clone());
            } else if let Some(dir) = self
                .schema_meta
                .shredded_structs
                .iter()
                .find(|d| d.logical_col_idx as usize == cidx)
                && !projected_structs.contains_key(&cidx)
            {
                let node = ProjectedStructNode::from_shredded_dir(dir, &f.data_type)?;
                projected_structs.insert(cidx, node);
            }
            proj_fields.push(f);
        }
        let proj_schema = FormatSchema::try_new(proj_fields)?;
        Ok((proj_schema, projected_structs))
    }

    pub(crate) fn collect_proj_payload_cols(
        &self,
        proj_indices: &[usize],
        projected_structs: &HashMap<usize, ProjectedStructNode>,
    ) -> Vec<usize> {
        let mut out = Vec::new();
        for &cidx in proj_indices {
            if let Some(node) = projected_structs.get(&cidx) {
                node.collect_payload_cols(self, &mut out);
            } else if self
                .col_dir
                .get(cidx)
                .is_some_and(|cd| cd.locality_group == LocalityGroup::ExternalPayload)
            {
                out.push(cidx);
            }
        }
        out.sort_unstable();
        out.dedup();
        out
    }

    pub(crate) fn shredded_node_list_depth(&self, pidx: usize) -> Option<u8> {
        fn find_in_children(children: &[ShreddedStructField], target: usize) -> Option<u8> {
            for sf in children {
                if sf.phys_col_id as usize == target {
                    return Some(sf.list_depth);
                }
                if !sf.children.is_empty()
                    && let Some(d) = find_in_children(&sf.children, target)
                {
                    return Some(d);
                }
            }
            None
        }
        for dir in &self.schema_meta.shredded_structs {
            if dir.logical_col_idx as usize == pidx {
                return Some(dir.list_depth);
            }
            if let Some(d) = find_in_children(&dir.children, pidx) {
                return Some(d);
            }
        }
        None
    }

    pub(crate) fn ancestor_headers_for_pidx(&self, pidx: usize) -> Option<(Vec<usize>, bool)> {
        fn walk_children(
            children: &[ShreddedStructField],
            target: usize,
            ancestors: &mut Vec<usize>,
        ) -> bool {
            for sf in children {
                if sf.phys_col_id as usize == target {
                    return true;
                }
                if !sf.children.is_empty() {
                    ancestors.push(sf.phys_col_id as usize);
                    if walk_children(&sf.children, target, ancestors) {
                        return true;
                    }
                    ancestors.pop();
                }
            }
            false
        }
        let cd = self.col_dir.get(pidx)?;
        let is_varlen = (cd.col_flags & COL_FLAG_IS_VARLEN_CHILD) != 0;
        if pidx < self.schema_meta.schema.len() {
            return Some((Vec::new(), is_varlen));
        }
        for dir in &self.schema_meta.shredded_structs {
            let mut ancestors = vec![dir.logical_col_idx as usize];
            if walk_children(&dir.children, pidx, &mut ancestors) {
                return Some((ancestors, is_varlen));
            }
        }
        None
    }
}

/// Resolved dotted field path target within a [`CetraFileMeta`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResolvedFieldPath {
    pub(crate) root_logical_col: usize,
    pub(crate) phys_col_id: usize,
    pub(crate) leaf_type: PhysicalType,
    /// Ordered chain of ALL ancestor `StructEncoded` AND `ShreddedListHeader` physical columns
    /// (outermost -> innermost) needed to apply ancestor Struct/List NULL masks and map top-level
    /// row masks <-> nested item masks. Empty ONLY for top-level logical columns.
    pub(crate) ancestor_headers: Vec<usize>,
    pub(crate) is_varlen_child: bool,
}

/// Projected (possibly field-pruned) shredded `Struct` / `List<...<Struct>>` descriptor tree.
#[derive(Debug, Clone)]
pub(crate) struct ProjectedStructNode {
    pub(crate) phys_col_id: usize,
    pub(crate) list_depth: u8,
    pub(crate) data_type: PhysicalType,
    pub(crate) children: Vec<ProjectedStructNode>,
    pub(crate) is_varlen_child: bool,
}

impl ProjectedStructNode {
    pub(crate) fn from_shredded_dir(
        dir: &ShreddedStructDir,
        root_dt: &PhysicalType,
    ) -> Result<Self, FormatError> {
        let Some((_, root_fields)) = peel_struct_logical_type(root_dt) else {
            return Err(FormatError::Corrupt {
                reason: "shredded_structs column missing Struct type",
            });
        };
        build_projected_struct_node(
            dir.logical_col_idx as usize,
            dir.list_depth,
            root_fields,
            &dir.children,
            false,
            &SelectNode::All,
        )
    }

    pub(crate) fn collect_phys_cols(&self, out: &mut std::collections::BTreeSet<usize>) {
        out.insert(self.phys_col_id);
        for child in &self.children {
            child.collect_phys_cols(out);
        }
    }

    pub(crate) fn collect_payload_cols(&self, meta: &CetraFileMeta, out: &mut Vec<usize>) {
        if self.children.is_empty() {
            if meta.col_dir[self.phys_col_id].locality_group == LocalityGroup::ExternalPayload {
                out.push(self.phys_col_id);
            }
            return;
        }
        for child in &self.children {
            child.collect_payload_cols(meta, out);
        }
    }

    pub(crate) fn has_payload_leaf(&self, meta: &CetraFileMeta) -> bool {
        if self.children.is_empty() {
            return meta.col_dir[self.phys_col_id].locality_group == LocalityGroup::ExternalPayload;
        }
        self.children.iter().any(|c| c.has_payload_leaf(meta))
    }

    pub(crate) fn sum_raw_len(&self, meta: &CetraFileMeta, rg_idx: usize, mb_idx: usize) -> usize {
        let mut total = meta.rg_blocks(self.phys_col_id, rg_idx)[mb_idx].raw_len as usize;
        for child in &self.children {
            total = total.saturating_add(child.sum_raw_len(meta, rg_idx, mb_idx));
        }
        total
    }
}

#[derive(Clone)]
enum SelectNode {
    All,
    Partial(Vec<Option<SelectNode>>),
}

fn mark_path_in_select_tree(
    fields: &[FormatField],
    children: &[ShreddedStructField],
    rem: &str,
    node: &mut SelectNode,
) -> Result<(), FormatError> {
    if fields.len() != children.len() {
        return Err(FormatError::Corrupt {
            reason: "shredded struct children length mismatch",
        });
    }
    for (idx, (f, sf)) in fields.iter().zip(children.iter()).enumerate() {
        if f.name == rem {
            if let SelectNode::Partial(slots) = node {
                slots[idx] = Some(SelectNode::All);
            }
            let _ = sf;
            return Ok(());
        }
    }
    for (idx, (f, sf)) in fields.iter().zip(children.iter()).enumerate() {
        if let Some(sub_rem) = rem.strip_prefix(&f.name).and_then(|r| r.strip_prefix('.'))
            && let Some((_, inner_fields)) = peel_struct_logical_type(&f.data_type)
        {
            match node {
                SelectNode::All => {
                    let mut dummy = SelectNode::All;
                    match mark_path_in_select_tree(inner_fields, &sf.children, sub_rem, &mut dummy)
                    {
                        Ok(()) => return Ok(()),
                        Err(FormatError::SchemaMismatch { .. }) => continue,
                        Err(err) => return Err(err),
                    }
                }
                SelectNode::Partial(slots) => {
                    if let Some(existing) = slots[idx].as_mut() {
                        match mark_path_in_select_tree(
                            inner_fields,
                            &sf.children,
                            sub_rem,
                            existing,
                        ) {
                            Ok(()) => return Ok(()),
                            Err(FormatError::SchemaMismatch { .. }) => continue,
                            Err(err) => return Err(err),
                        }
                    } else {
                        let mut candidate = SelectNode::Partial(vec![None; inner_fields.len()]);
                        match mark_path_in_select_tree(
                            inner_fields,
                            &sf.children,
                            sub_rem,
                            &mut candidate,
                        ) {
                            Ok(()) => {
                                slots[idx] = Some(candidate);
                                return Ok(());
                            }
                            Err(FormatError::SchemaMismatch { .. }) => continue,
                            Err(err) => return Err(err),
                        }
                    }
                }
            }
        }
    }
    Err(FormatError::SchemaMismatch {
        reason: "field_paths path not found in shredded struct",
    })
}

fn build_projected_struct_node(
    phys_col_id: usize,
    list_depth: u8,
    struct_fields: &[FormatField],
    children: &[ShreddedStructField],
    is_varlen_child: bool,
    select: &SelectNode,
) -> Result<ProjectedStructNode, FormatError> {
    if struct_fields.len() != children.len() {
        return Err(FormatError::Corrupt {
            reason: "shredded struct children length mismatch",
        });
    }
    let child_is_varlen = is_varlen_child || list_depth > 0;
    let mut out_fields = Vec::new();
    let mut out_children = Vec::new();

    for (idx, (f, sf)) in struct_fields.iter().zip(children.iter()).enumerate() {
        let child_select = match select {
            SelectNode::All => Some(&SelectNode::All),
            SelectNode::Partial(slots) => slots[idx].as_ref(),
        };
        let Some(sel) = child_select else {
            continue;
        };
        let child_pidx = sf.phys_col_id as usize;
        if let Some((_, inner_fields)) = peel_struct_logical_type(&f.data_type) {
            let child_node = build_projected_struct_node(
                child_pidx,
                sf.list_depth,
                inner_fields,
                &sf.children,
                child_is_varlen,
                sel,
            )?;
            out_fields.push(FormatField::new(
                f.name.clone(),
                child_node.data_type.clone(),
                f.nullable,
            ));
            out_children.push(child_node);
        } else {
            out_fields.push(f.clone());
            out_children.push(ProjectedStructNode {
                phys_col_id: child_pidx,
                list_depth: 0,
                data_type: f.data_type.clone(),
                children: Vec::new(),
                is_varlen_child: child_is_varlen,
            });
        }
    }

    let mut dt = PhysicalType::Struct(out_fields);
    for _ in 0..list_depth {
        dt = PhysicalType::List(Box::new(dt));
    }
    Ok(ProjectedStructNode {
        phys_col_id,
        list_depth,
        data_type: dt,
        children: out_children,
        is_varlen_child,
    })
}

fn resolve_in_shredded_children(
    col_dir: &[ColumnDirEntry],
    fields: &[FormatField],
    children: &[ShreddedStructField],
    rem: &str,
    ancestor_headers: &mut Vec<usize>,
) -> Option<(usize, PhysicalType, bool)> {
    if rem.is_empty() || fields.len() != children.len() {
        return None;
    }
    for (f, sf) in fields.iter().zip(children.iter()) {
        if f.name == rem {
            let pidx = sf.phys_col_id as usize;
            let is_varlen_child = (col_dir[pidx].col_flags & COL_FLAG_IS_VARLEN_CHILD) != 0;
            return Some((pidx, f.data_type.clone(), is_varlen_child));
        }
    }
    for (f, sf) in fields.iter().zip(children.iter()) {
        if let Some(sub_rem) = rem.strip_prefix(&f.name).and_then(|r| r.strip_prefix('.'))
            && let Some((_, inner_fields)) = peel_struct_logical_type(&f.data_type)
        {
            let hdr_pidx = sf.phys_col_id as usize;
            ancestor_headers.push(hdr_pidx);
            if let Some(found) = resolve_in_shredded_children(
                col_dir,
                inner_fields,
                &sf.children,
                sub_rem,
                ancestor_headers,
            ) {
                return Some(found);
            }
            ancestor_headers.pop();
        }
    }
    None
}

#[cfg(feature = "write")]
fn find_phys_col_path_in_children(
    fields: &[FormatField],
    children: &[ShreddedStructField],
    target_pidx: usize,
    prefix: &str,
) -> Option<String> {
    if fields.len() != children.len() {
        return None;
    }
    for (f, sf) in fields.iter().zip(children.iter()) {
        let path = format!("{prefix}.{}", f.name);
        if sf.phys_col_id as usize == target_pidx {
            return Some(path);
        }
        if !sf.children.is_empty()
            && let Some((_, inner_fields)) = peel_struct_logical_type(&f.data_type)
            && let Some(found) =
                find_phys_col_path_in_children(inner_fields, &sf.children, target_pidx, &path)
        {
            return Some(found);
        }
    }
    None
}

fn validate_rg_bounds(rg: &RowGroupEntry, hot_tail_start: u64) -> Result<(), FormatError> {
    if rg.core_len as usize > MAX_BATCH_DECODED_BYTES
        || rg.wide_len as usize > MAX_BATCH_DECODED_BYTES
        || rg.l0_payload_len as usize > MAX_BATCH_DECODED_BYTES
    {
        return Err(FormatError::BoundsExceeded {
            reason: "row group region exceeds MAX_BATCH_DECODED_BYTES",
        });
    }
    if rg.core_offset < FILE_HEADER_LEN as u64 {
        return Err(FormatError::Corrupt {
            reason: "row group core_offset overlaps file header",
        });
    }
    let core_end =
        rg.core_offset
            .checked_add(u64::from(rg.core_len))
            .ok_or(FormatError::BoundsExceeded {
                reason: "row group core_end overflow",
            })?;
    if rg.wide_offset != core_end {
        return Err(FormatError::Corrupt {
            reason: "row group wide_offset not contiguous with core_offset + core_len",
        });
    }
    let wide_end =
        rg.wide_offset
            .checked_add(u64::from(rg.wide_len))
            .ok_or(FormatError::BoundsExceeded {
                reason: "row group wide end overflow",
            })?;
    if wide_end > hot_tail_start {
        return Err(FormatError::Corrupt {
            reason: "row group wide region overlaps hot tail",
        });
    }
    if rg.l0_payload_len == 0 {
        if rg.l0_dir_len != 0 {
            return Err(FormatError::Corrupt {
                reason: "non-zero l0_dir_len with empty l0_payload",
            });
        }
    } else if rg.l0_dir_len < 16 || rg.l0_dir_len > rg.l0_payload_len {
        return Err(FormatError::Corrupt {
            reason: "invalid l0_dir_len for L0 payload",
        });
    } else {
        if rg.l0_payload_offset != wide_end {
            return Err(FormatError::Corrupt {
                reason: "row group l0_payload_offset not contiguous with wide_offset + wide_len",
            });
        }
        let l0_end = rg
            .l0_payload_offset
            .checked_add(u64::from(rg.l0_payload_len))
            .ok_or(FormatError::BoundsExceeded {
                reason: "row group l0_payload end overflow",
            })?;
        if l0_end > hot_tail_start {
            return Err(FormatError::Corrupt {
                reason: "row group l0_payload overlaps hot tail",
            });
        }
    }
    let total_end = core_end
        .checked_add(u64::from(rg.wide_len))
        .and_then(|v| v.checked_add(u64::from(rg.l0_payload_len)))
        .ok_or(FormatError::BoundsExceeded {
            reason: "row group total extent overflow",
        })?;
    if total_end > hot_tail_start {
        return Err(FormatError::Corrupt {
            reason: "row group total extent overlaps hot tail",
        });
    }
    Ok(())
}

fn shredded_struct_fields_memory_bytes(fields: &[ShreddedStructField]) -> usize {
    let mut total = fields
        .len()
        .saturating_mul(size_of::<ShreddedStructField>());
    for sf in fields {
        if !sf.children.is_empty() {
            total = total.saturating_add(shredded_struct_fields_memory_bytes(&sf.children));
        }
    }
    total
}

fn peel_struct_logical_type(mut dt: &PhysicalType) -> Option<(u8, &[FormatField])> {
    let mut depth = 0u8;
    loop {
        match dt {
            PhysicalType::Struct(fields) => return Some((depth, fields.as_slice())),
            PhysicalType::List(inner) => {
                depth = depth.checked_add(1)?;
                dt = inner.as_ref();
            }
            _ => return None,
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn validate_shredded_struct_children(
    logical_col_idx: u16,
    parent_lg: LocalityGroup,
    children: &[ShreddedStructField],
    struct_fields: &[FormatField],
    under_list: bool,
    remaining_depth: usize,
    num_logical_cols: usize,
    col_dir: &[ColumnDirEntry],
    owned_subcols: &mut [bool],
    phys_col_types: &mut [PhysicalType],
) -> Result<(), FormatError> {
    if children.len() != struct_fields.len() {
        return Err(FormatError::Corrupt {
            reason: "shredded struct children count does not match schema field count",
        });
    }
    for (idx, sf) in children.iter().enumerate() {
        if sf.field_idx as usize != idx {
            return Err(FormatError::Corrupt {
                reason: "shredded struct field_idx out of sequence",
            });
        }
        let pidx = sf.phys_col_id as usize;
        if pidx < num_logical_cols || pidx >= col_dir.len() {
            return Err(FormatError::Corrupt {
                reason: "shredded struct phys_col_id out of physical column range",
            });
        }
        if owned_subcols[pidx] {
            return Err(FormatError::Corrupt {
                reason: "duplicate shredded struct phys_col_id",
            });
        }
        owned_subcols[pidx] = true;

        let cd = &col_dir[pidx];
        if cd.logical_col_id != logical_col_idx {
            return Err(FormatError::Corrupt {
                reason: "shredded struct phys_col_id logical_col_id mismatch",
            });
        }
        let child_dt = &struct_fields[idx].data_type;
        let is_leaf_payload = peel_struct_logical_type(child_dt).is_none()
            && cd.locality_group == LocalityGroup::ExternalPayload;
        if cd.locality_group != parent_lg && !is_leaf_payload {
            return Err(FormatError::Corrupt {
                reason: "shredded struct child locality_group does not match parent",
            });
        }
        if (cd.col_flags & COL_FLAG_IS_SHREDDED_SUBCOL) != 0 {
            return Err(FormatError::Corrupt {
                reason: "shredded struct child cannot have COL_FLAG_IS_SHREDDED_SUBCOL set",
            });
        }
        let has_varlen_flag = (cd.col_flags & COL_FLAG_IS_VARLEN_CHILD) != 0;
        if has_varlen_flag != under_list {
            return Err(FormatError::Corrupt {
                reason: "shredded struct child COL_FLAG_IS_VARLEN_CHILD flag mismatch",
            });
        }

        phys_col_types[pidx] = child_dt.clone();

        if let Some((expected_cd, inner_fields)) = peel_struct_logical_type(child_dt) {
            if sf.list_depth != expected_cd {
                return Err(FormatError::Corrupt {
                    reason: "shredded struct nested list_depth mismatch with schema",
                });
            }
            let Some(next_depth) = remaining_depth.checked_sub(usize::from(sf.list_depth) + 1)
            else {
                return Err(FormatError::Corrupt {
                    reason: "shredded struct nesting depth exceeds MAX_NESTING_DEPTH",
                });
            };
            validate_shredded_struct_children(
                logical_col_idx,
                parent_lg,
                &sf.children,
                inner_fields,
                under_list || sf.list_depth > 0,
                next_depth,
                num_logical_cols,
                col_dir,
                owned_subcols,
                phys_col_types,
            )?;
        } else if sf.list_depth != 0 || !sf.children.is_empty() {
            return Err(FormatError::Corrupt {
                reason: "shredded struct leaf field has unexpected list_depth or children",
            });
        }
    }
    Ok(())
}

fn validate_block_in_rg(
    blk: &BlockEntry,
    col_flags: u8,
    rg: &RowGroupEntry,
    rg_wide_end: u64,
) -> Result<(), FormatError> {
    let is_inline = matches!(blk.encoding, Encoding::Const | Encoding::ConstNull)
        || (blk.encoding == Encoding::StructEncoded
            && (col_flags & COL_FLAG_IS_VARLEN_CHILD) == 0
            && (blk.block_flags & BLOCK_FLAG_HAS_NULLS) == 0
            && blk.stored_len == 0
            && blk.raw_len == 0);
    if !is_inline && blk.stored_len == 0 {
        return Err(FormatError::Corrupt {
            reason: "non-inline block cannot have zero stored_len",
        });
    }
    if blk.stored_len > 0 || !is_inline {
        let total_blk = (BLOCK_FRAME_HEADER_LEN as u64)
            .checked_add(u64::from(blk.stored_len))
            .ok_or(FormatError::BoundsExceeded {
                reason: "block byte span overflow",
            })?;
        let blk_end = blk
            .offset
            .checked_add(total_blk)
            .ok_or(FormatError::BoundsExceeded {
                reason: "block end offset overflow",
            })?;
        if blk.offset < rg.core_offset || blk_end > rg_wide_end {
            return Err(FormatError::Corrupt {
                reason: "non-inline block lies outside owning row group bounds",
            });
        }
    }
    Ok(())
}

impl CetraReader {
    fn decode_and_cache_lazy_entry(
        &self,
        guard: &mut ReaderCaches,
        entry: LazyIndexEntry,
        bytes: &[u8],
    ) -> Result<(), FormatError> {
        let pidx = entry.phys_col_id as usize;
        match entry.kind {
            LazyIndexKind::Bloom => {
                if bytes.len() != entry.len as usize {
                    return Err(FormatError::Corrupt {
                        reason: "short read on lazy bloom filter",
                    });
                }
                if crc32c::crc32c(bytes) != entry.crc32c {
                    return Err(FormatError::ChecksumMismatch {
                        context: "lazy bloom filter",
                    });
                }
                let bloom = BloomIndex::from_bytes(bytes)?;
                if let BloomIndex::PerRowGroup(rgs) = &bloom
                    && rgs.len() != self.meta.rg_dir.len()
                {
                    return Err(FormatError::Corrupt {
                        reason: "per-RG bloom count does not match num_row_groups",
                    });
                }
                guard.blooms.insert(pidx, Arc::new(bloom));
            }
            LazyIndexKind::NarrowTrigram => {
                if bytes.len() != entry.len as usize {
                    return Err(FormatError::Corrupt {
                        reason: "short read on narrow trigram index",
                    });
                }
                if crc32c::crc32c(bytes) != entry.crc32c {
                    return Err(FormatError::ChecksumMismatch {
                        context: "narrow trigram index",
                    });
                }
                let blooms = decode_narrow_trigram_section(
                    bytes,
                    self.meta.col_dir[pidx].num_blocks as usize,
                )?;
                guard.narrow_trigrams.insert(pidx, blooms);
            }
            LazyIndexKind::Dict => {
                if bytes.len() != entry.len as usize {
                    return Err(FormatError::Corrupt {
                        reason: "short read on lazy dictionary",
                    });
                }
                if crc32c::crc32c(bytes) != entry.crc32c {
                    return Err(FormatError::ChecksumMismatch {
                        context: "lazy dictionary",
                    });
                }
                let sorted = (self.meta.col_dir[pidx].col_flags & COL_FLAG_DICT_SORTED) != 0;
                let dict = Arc::new(FileDict::decode(bytes, sorted)?);
                let expected_dt = self.meta.expected_dict_data_type(pidx)?;
                if dict.values().data_type() != expected_dt {
                    return Err(FormatError::Corrupt {
                        reason: "dictionary data type does not match column schema",
                    });
                }
                guard.dicts.insert(pidx, dict);
            }
            LazyIndexKind::ChunkRowIndex | LazyIndexKind::ChunkRowHeader => {}
        }
        Ok(())
    }

    /// Populates `self.caches` from any matching `inline_lazy` slices with 0 I/O, and returns
    /// the remaining uncached [`LazyIndexEntry`] items that still require remote reads.
    pub(crate) fn collect_missing_lazy_entries(
        &self,
        bloom_cols: &[usize],
        trigram_cols: &[usize],
        dict_cols: &[usize],
    ) -> Result<Vec<LazyIndexEntry>, FormatError> {
        let mut missing: Vec<LazyIndexEntry> = Vec::new();
        let mut guard = self.caches.lock().unwrap_or_else(|p| p.into_inner());

        for &cidx in bloom_cols {
            let cd = &self.meta.col_dir[cidx];
            if cd.bloom_len > 0
                && !guard.blooms.contains_key(&cidx)
                && !missing
                    .iter()
                    .any(|e| e.kind == LazyIndexKind::Bloom && e.phys_col_id as usize == cidx)
                && let Some((idx, entry)) =
                    self.meta.lazy_dir.iter().enumerate().find(|(_, e)| {
                        e.kind == LazyIndexKind::Bloom && e.phys_col_id as usize == cidx
                    })
            {
                if let Some(inline) = self.meta.inline_lazy.get(&idx) {
                    self.decode_and_cache_lazy_entry(&mut guard, *entry, inline)?;
                } else {
                    missing.push(*entry);
                }
            }
        }

        for &cidx in trigram_cols {
            if !guard.narrow_trigrams.contains_key(&cidx)
                && !missing.iter().any(|e| {
                    e.kind == LazyIndexKind::NarrowTrigram && e.phys_col_id as usize == cidx
                })
                && let Some((idx, entry)) = self.meta.lazy_dir.iter().enumerate().find(|(_, e)| {
                    e.kind == LazyIndexKind::NarrowTrigram && e.phys_col_id as usize == cidx
                })
            {
                if let Some(inline) = self.meta.inline_lazy.get(&idx) {
                    self.decode_and_cache_lazy_entry(&mut guard, *entry, inline)?;
                } else {
                    missing.push(*entry);
                }
            }
        }

        for &pidx in dict_cols {
            let cd = &self.meta.col_dir[pidx];
            if (cd.col_flags & COL_FLAG_HAS_FILE_DICT) != 0
                && !guard.dicts.contains_key(&pidx)
                && !missing
                    .iter()
                    .any(|e| e.kind == LazyIndexKind::Dict && e.phys_col_id as usize == pidx)
                && let Some((idx, entry)) =
                    self.meta.lazy_dir.iter().enumerate().find(|(_, e)| {
                        e.kind == LazyIndexKind::Dict && e.phys_col_id as usize == pidx
                    })
            {
                if let Some(inline) = self.meta.inline_lazy.get(&idx) {
                    self.decode_and_cache_lazy_entry(&mut guard, *entry, inline)?;
                } else {
                    missing.push(*entry);
                }
            }
        }

        Ok(missing)
    }

    /// Decodes any requested lazy indexes that were already prefetched in `inline_lazy` (0 I/O).
    pub(crate) fn load_inline_lazy_indexes(
        &self,
        bloom_cols: &[usize],
        trigram_cols: &[usize],
        dict_cols: &[usize],
    ) -> Result<(), FormatError> {
        let _ = self.collect_missing_lazy_entries(bloom_cols, trigram_cols, dict_cols)?;
        Ok(())
    }

    /// Sums the byte lengths of all unique uncached, non-inline lazy dictionaries required by
    /// `dict_cols` (deduping `dict_cols` first so shared dicts across RGs are counted once).
    pub(crate) fn uncached_non_inline_lazy_dict_bytes(&self, dict_cols: &[usize]) -> u64 {
        if dict_cols.is_empty() {
            return 0;
        }
        let mut unique_cols = dict_cols.to_vec();
        unique_cols.sort_unstable();
        unique_cols.dedup();
        let guard = self.caches.lock().unwrap_or_else(|p| p.into_inner());
        let mut total = 0u64;
        for pidx in unique_cols {
            let cd = &self.meta.col_dir[pidx];
            if (cd.col_flags & COL_FLAG_HAS_FILE_DICT) == 0 || guard.dicts.contains_key(&pidx) {
                continue;
            }
            if let Some((idx, entry)) = self
                .meta
                .lazy_dir
                .iter()
                .enumerate()
                .find(|(_, e)| e.kind == LazyIndexKind::Dict && e.phys_col_id as usize == pidx)
                && !self.meta.inline_lazy.contains_key(&idx)
            {
                total = total.saturating_add(u64::from(entry.len));
            }
        }
        total
    }

    /// Fetches `block_ranges` AND any remaining uncached lazy indexes (`bloom_cols`,
    /// `trigram_cols`, `dict_cols`) together in **ONE** coalesced `reader.read_ranges(...)` wave,
    /// consuming any `inline_lazy` slices first with 0 I/O.
    pub(crate) fn fetch_blocks_and_lazy(
        &self,
        block_ranges: &[(u64, u64)],
        bloom_cols: &[usize],
        trigram_cols: &[usize],
        dict_cols: &[usize],
    ) -> Result<HashMap<(u64, u64), Bytes>, FormatError> {
        let missing_lazy =
            self.collect_missing_lazy_entries(bloom_cols, trigram_cols, dict_cols)?;
        if block_ranges.is_empty() && missing_lazy.is_empty() {
            return Ok(HashMap::new());
        }

        let mut all_ranges: Vec<(u64, u64)> =
            Vec::with_capacity(block_ranges.len() + missing_lazy.len());
        all_ranges.extend_from_slice(block_ranges);
        for entry in &missing_lazy {
            let end = entry.offset.checked_add(u64::from(entry.len)).ok_or(
                FormatError::BoundsExceeded {
                    reason: "lazy index end offset overflow",
                },
            )?;
            all_ranges.push((entry.offset, end));
        }

        let fetched = if self.staged_exact_reads {
            fetch_exact_blocks(self.reader.as_ref(), &all_ranges)?
        } else {
            fetch_coalesced_blocks(self.reader.as_ref(), &all_ranges, self.retained_tail_start)?
        };

        if !missing_lazy.is_empty() {
            let mut guard = self.caches.lock().unwrap_or_else(|p| p.into_inner());
            for entry in missing_lazy {
                let key = (entry.offset, entry.offset + u64::from(entry.len));
                let bytes = fetched.get(&key).ok_or(FormatError::Corrupt {
                    reason: "missing fetched lazy index section",
                })?;
                self.decode_and_cache_lazy_entry(&mut guard, entry, bytes)?;
            }
        }

        Ok(fetched)
    }

    /// Ensures all requested blooms, narrow trigrams, and lazy dictionaries are cached,
    /// using `inline_lazy` first and fetching any remaining entries in **ONE** `read_ranges` wave.
    pub(crate) fn ensure_lazy_indexes_loaded(
        &self,
        bloom_cols: &[usize],
        trigram_cols: &[usize],
        dict_cols: &[usize],
    ) -> Result<(), FormatError> {
        let _ = self.fetch_blocks_and_lazy(&[], bloom_cols, trigram_cols, dict_cols)?;
        Ok(())
    }

    /// Checks already-loaded file-level SBBF blooms against `lookups_with_hashes` (0 I/O).
    pub(crate) fn blooms_may_match(&self, lookups_with_hashes: &[(usize, Vec<u64>)]) -> bool {
        let guard = self.caches.lock().unwrap_or_else(|p| p.into_inner());
        for (cidx, hashes) in lookups_with_hashes {
            if let Some(bloom) = guard.blooms.get(cidx)
                && !bloom.contains_any_hash(hashes)
            {
                return false;
            }
        }
        true
    }

    pub(super) fn ensure_dicts_loaded(&self, phys_cols: &[usize]) -> Result<(), FormatError> {
        self.ensure_lazy_indexes_loaded(&[], &[], phys_cols)
    }

    pub(crate) fn get_cached_dict(&self, pidx: usize) -> Option<Arc<FileDict>> {
        self.caches
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .dicts
            .get(&pidx)
            .map(Arc::clone)
    }

    pub(crate) fn resolve_pack(
        &self,
        pack_id: [u8; 16],
    ) -> Result<Arc<ChunkPackReader>, FormatError> {
        {
            let guard = self.caches.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(p) = guard.packs.get(&pack_id) {
                return Ok(Arc::clone(p));
            }
        }
        let _init_guard = self
            .pack_init_lock
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        {
            let guard = self.caches.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(p) = guard.packs.get(&pack_id) {
                return Ok(Arc::clone(p));
            }
        }
        let pack = if let Some((off, len)) = self.meta.embedded_pack() {
            if pack_id != self.meta.schema_meta.pack_ids[0] {
                return Err(FormatError::MissingPack { pack_id });
            }
            let sub: Arc<dyn RangeReader> =
                Arc::new(SubRangeReader::new(Arc::clone(&self.reader), off, len)?);
            let opened = ChunkPackReader::open(sub)?;
            if opened.pack_id() != pack_id {
                return Err(FormatError::Corrupt {
                    reason: "embedded pack_id header mismatch",
                });
            }
            Arc::new(opened)
        } else {
            let resolver = self
                .packs
                .as_ref()
                .ok_or(FormatError::MissingPack { pack_id })?;
            resolver.resolve_with_hint(pack_id, self.meta.pack_hint(pack_id))?
        };
        let mut guard = self.caches.lock().unwrap_or_else(|p| p.into_inner());
        guard.packs.insert(pack_id, Arc::clone(&pack));
        Ok(pack)
    }

    /// Registers an already-opened [`ChunkPackReader`] directly into `self.caches.packs`, so
    /// `resolve_pack` hits the cache with zero I/O (including for embedded `.ctpk` packs after
    /// `StagedRangeReader::clear_staged()` runs).
    pub(crate) fn insert_cached_pack(&self, pack_id: [u8; 16], pack: Arc<ChunkPackReader>) {
        let mut guard = self.caches.lock().unwrap_or_else(|p| p.into_inner());
        guard.packs.insert(pack_id, pack);
    }

    /// The shared metadata this reader was opened with.
    pub(crate) fn shared_meta(&self) -> &Arc<CetraFileMeta> {
        &self.meta
    }
}

fn decode_narrow_trigram_section(
    bytes: &[u8],
    expected_blocks: usize,
) -> Result<Vec<Option<TrigramBloom>>, FormatError> {
    if bytes.len() < 8 || bytes[0..4] != NARROW_TRIGRAM_MAGIC {
        return Err(FormatError::Corrupt {
            reason: "invalid narrow trigram section header",
        });
    }
    let count = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]) as usize;
    if count != expected_blocks {
        return Err(FormatError::Corrupt {
            reason: "narrow trigram block count mismatch",
        });
    }
    let table_bytes = count.checked_mul(8).ok_or(FormatError::BoundsExceeded {
        reason: "narrow trigram table overflow",
    })?;
    let body_start = 8usize
        .checked_add(table_bytes)
        .ok_or(FormatError::BoundsExceeded {
            reason: "narrow trigram header overflow",
        })?;
    if body_start > bytes.len() {
        return Err(FormatError::Corrupt {
            reason: "truncated narrow trigram offset table",
        });
    }
    let body = &bytes[body_start..];
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let p = 8 + i * 8;
        let off = u32::from_le_bytes([bytes[p], bytes[p + 1], bytes[p + 2], bytes[p + 3]]) as usize;
        let len =
            u32::from_le_bytes([bytes[p + 4], bytes[p + 5], bytes[p + 6], bytes[p + 7]]) as usize;
        if len == 0 {
            out.push(None);
        } else {
            let end = off.checked_add(len).ok_or(FormatError::BoundsExceeded {
                reason: "narrow trigram filter slice overflow",
            })?;
            let slice = body.get(off..end).ok_or(FormatError::Corrupt {
                reason: "narrow trigram filter out of section bounds",
            })?;
            out.push(Some(TrigramBloom::from_bytes(slice.to_vec())?));
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;
    use std::sync::Arc;

    use crate::column::{DecodedBatch, DecodedColumn, DecodedFlat, DecodedFlatColumn, Utf8Buffer};
    use crate::types::{FormatField, FormatSchema, PhysicalType};

    use crate::FormatError;
    use crate::format::LazyIndexKind;
    use crate::io::SliceReader;
    use crate::payload::chunk_row_index::{ChunkRowIndexBuilder, ChunkRowIndexHeader};

    use super::ChunkRowIndexCache;

    #[test]
    fn install_fetched_buckets_rejects_bucket_id_past_num_buckets() {
        let header = ChunkRowIndexHeader {
            flags: 0,
            num_buckets: 2,
            total_rows: 0,
            entry_count: 0,
            bucket_offsets: vec![0, 0, 0],
            payloads_rel_off: 0,
        };
        let cache = ChunkRowIndexCache::new(0, header, None);
        // Bucket id 2 is out of range for two buckets, even with an empty (early-return) body.
        assert!(matches!(
            cache.install_fetched_buckets(&[(2, bytes::Bytes::new())]),
            Err(FormatError::Corrupt {
                reason: "chunk row index bucket id out of range"
            })
        ));
    }

    #[test]
    fn cr01_header_total_rows_mismatch_is_rejected() {
        let schema = Arc::new(
            FormatSchema::try_new(vec![
                FormatField::new("id", PhysicalType::Int64, false),
                FormatField::new("input", PhysicalType::Utf8, true),
            ])
            .unwrap(),
        );
        let n = 4usize;
        let pad = "x".repeat(350);
        let inputs: Vec<String> = (0..n).map(|i| format!("{pad}_{i}")).collect();
        let refs: Vec<&str> = inputs.iter().map(String::as_str).collect();
        let batch = DecodedBatch::try_new_all(
            Arc::clone(&schema),
            vec![
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(DecodedFlat::Int64((0..n as i64).collect()), None)
                        .unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Utf8(Utf8Buffer::try_from_slices(refs).unwrap()),
                        None,
                    )
                    .unwrap(),
                ),
            ],
            n,
        )
        .unwrap();

        let pack_id = [0xE1u8; 16];
        let mut pb = crate::payload::pack::ChunkPackBuilder::new(
            pack_id,
            crate::payload::pack::PackWriteOptions::default(),
        );
        let mut opts = crate::writer::test_spans_write_options(crate::WriteProfile::L1Compact);
        opts.pack_id = Some(pack_id);
        let mut statam_bytes = Vec::new();
        let mut w = crate::writer::CetraWriter::new(
            Cursor::new(&mut statam_bytes),
            Arc::clone(&schema),
            opts,
            Some(&mut pb),
        )
        .unwrap();
        w.write_batch(&batch).unwrap();
        w.finish().unwrap();

        let sr = SliceReader::new(statam_bytes);
        let mut meta = super::CetraFileMeta::read_from(&sr, None).unwrap();
        let idx = meta
            .lazy_dir
            .iter()
            .position(|e| e.kind == LazyIndexKind::ChunkRowIndex && e.phys_col_id == 1)
            .unwrap();

        // Build a valid CR01 section whose `total_rows` disagrees with `postscript.row_count` (4).
        let mismatched_cr01 = ChunkRowIndexBuilder::build(vec![(0, 0, 0)], 999, 16, 1).unwrap();
        let new_crc = crc32c::crc32c(&mismatched_cr01);
        meta.lazy_dir[idx].len = mismatched_cr01.len() as u32;
        meta.lazy_dir[idx].crc32c = new_crc;
        meta.inline_lazy
            .insert(idx, bytes::Bytes::from(mismatched_cr01));

        let err = meta.chunk_row_index(1, &sr).unwrap_err();
        assert!(matches!(err, FormatError::Corrupt { .. }));
    }

    #[test]
    fn install_fetched_bucket_map_and_lookup_cached_rows_in_rg_paths() {
        let header = ChunkRowIndexHeader {
            flags: 0,
            num_buckets: 2,
            total_rows: 0,
            entry_count: 2,
            bucket_offsets: vec![0, 4, 8],
            payloads_rel_off: 0,
        };
        // A non-inline cache with nothing cached and no fetched bytes.
        let cache = ChunkRowIndexCache::new(0, header.clone(), None);
        let missing = [(0usize, (0u64, 4u64))];
        assert!(matches!(
            cache.install_fetched_bucket_map(&missing, &std::collections::HashMap::new()),
            Err(FormatError::Corrupt {
                reason: "missing fetched cr01 bucket"
            })
        ));
        // Empty `cids`, degenerate bounds and an empty index all return before any bucket lookup.
        assert!(
            cache
                .lookup_cached_rows_in_rg(0, &[], 0, 10)
                .expect("empty cids")
                .is_empty()
        );
        assert!(
            cache
                .lookup_cached_rows_in_rg(0, &[1], 5, 5)
                .expect("degenerate bounds")
                .is_empty()
        );
        let empty_index = ChunkRowIndexCache::new(
            0,
            ChunkRowIndexHeader {
                entry_count: 0,
                ..header.clone()
            },
            None,
        );
        assert!(
            empty_index
                .lookup_cached_rows_in_rg(0, &[1], 0, 10)
                .expect("empty index")
                .is_empty()
        );
        // Touched but not cached and not inline: nothing was installed, so the lookup reports it.
        assert!(matches!(
            cache.lookup_cached_rows_in_rg(0, &[1], 0, 10),
            Err(FormatError::Corrupt {
                reason: "cr01 bucket missing after install"
            })
        ));
        // Inline section too short for the bucket: zero-I/O decode reports the slice error.
        let inline = ChunkRowIndexCache::new(0, header, Some(bytes::Bytes::new()));
        assert!(matches!(
            inline.lookup_cached_rows_in_rg(0, &[1], 0, 10),
            Err(FormatError::Corrupt {
                reason: "cr01 inline bucket slice out of bounds"
            })
        ));
    }

    #[cfg(feature = "write")]
    #[test]
    fn read_from_with_hint_and_tail_ignores_zero_hint_and_retains_remote_tail() {
        use std::ops::Range;
        use std::sync::atomic::{AtomicUsize, Ordering};

        use crate::format::{DEFAULT_TAIL_HINT, POSTSCRIPT_LEN};
        use crate::io::{RangeReader, SimulatedS3Config, SimulatedS3Reader};
        use crate::reader::{CetraReader, ScanRequest};

        struct LocalCountingReader {
            inner: SliceReader,
            reads: AtomicUsize,
        }
        impl LocalCountingReader {
            fn new(data: Vec<u8>) -> Self {
                Self {
                    inner: SliceReader::new(data),
                    reads: AtomicUsize::new(0),
                }
            }
        }
        impl RangeReader for LocalCountingReader {
            fn file_len(&self) -> u64 {
                self.inner.file_len()
            }
            fn read_range(&self, range: Range<u64>) -> Result<bytes::Bytes, FormatError> {
                self.reads.fetch_add(1, Ordering::SeqCst);
                self.inner.read_range(range)
            }
        }

        let schema = Arc::new(
            FormatSchema::try_new(vec![
                FormatField::new("id", PhysicalType::Int64, false),
                FormatField::new("tag", PhysicalType::Utf8, false),
            ])
            .unwrap(),
        );
        let n = 16usize;
        let tags: Vec<String> = (0..n).map(|i| format!("tag_{i:02}")).collect();
        let batch = DecodedBatch::try_new_all(
            Arc::clone(&schema),
            vec![
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(DecodedFlat::Int64((0..n as i64).collect()), None)
                        .unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Utf8(
                            Utf8Buffer::try_from_slices(tags.iter().map(String::as_str)).unwrap(),
                        ),
                        None,
                    )
                    .unwrap(),
                ),
            ],
            n,
        )
        .unwrap();

        let opts = crate::writer::test_spans_write_options(crate::WriteProfile::L1Compact);
        let mut statam_bytes = Vec::new();
        let mut w = crate::writer::CetraWriter::new(
            Cursor::new(&mut statam_bytes),
            Arc::clone(&schema),
            opts,
            None,
        )
        .unwrap();
        w.write_batch(&batch).unwrap();
        w.finish().unwrap();

        assert!(statam_bytes.len() > POSTSCRIPT_LEN);
        assert!(statam_bytes.len() <= DEFAULT_TAIL_HINT as usize);

        // 1. Local counting reader with Some(0) ignores zero hint and reads in 1 read.
        let local_rr = Arc::new(LocalCountingReader::new(statam_bytes.clone()));
        let (local_meta, local_tail_start, local_tail) =
            super::CetraFileMeta::read_from_with_hint_and_tail(local_rr.as_ref(), Some(0)).unwrap();
        assert_eq!(
            local_rr.reads.load(Ordering::SeqCst),
            1,
            "Some(0) local hint must not shrink to 112 B and force 2 reads"
        );
        assert!(local_meta.hot_tail_start > 0);
        assert_eq!(
            local_tail_start + local_tail.len() as u64,
            local_meta.file_len
        );

        // 2. Remote counting reader retains cold-open tail covering data blocks -> 1 GET total for open + scan.
        let no_cache_cfg = SimulatedS3Config {
            cache_capacity_blocks: 0,
            ..SimulatedS3Config::default()
        };
        let remote_rr = Arc::new(
            SimulatedS3Reader::from_bytes(statam_bytes.clone(), no_cache_cfg)
                .with_remote_hint(true),
        );
        let (remote_meta, tail_start, tail) =
            super::CetraFileMeta::read_from_with_hint_and_tail(remote_rr.as_ref(), Some(0))
                .unwrap();
        assert_eq!(remote_rr.counters().gets, 1);
        assert_eq!(tail_start, 0);
        assert!(tail_start < remote_meta.hot_tail_start);

        let remote_meta = Arc::new(remote_meta);
        let remote_reader = CetraReader::open_with_shared_meta_and_tail(
            Arc::clone(&remote_rr) as Arc<dyn RangeReader>,
            Arc::clone(&remote_meta),
            None,
            Some((tail_start, tail.clone())),
        )
        .unwrap();
        let scanned = remote_reader.scan(&ScanRequest::default()).unwrap();
        let scanned_rows: usize = scanned.iter().map(DecodedBatch::num_rows).sum();
        assert_eq!(scanned_rows, n);
        assert_eq!(
            remote_rr.counters().gets,
            1,
            "open_with_shared_meta_and_tail + full scan on <= 192 KiB remote file must take 1 GET total"
        );

        // 3. Rejections: non-suffix tail on BOTH local and remote readers, and file_len mismatch.
        let truncated_tail = (tail_start, tail.slice(0..tail.len() - 1));
        assert!(matches!(
            CetraReader::open_with_shared_meta_and_tail(
                Arc::clone(&local_rr) as Arc<dyn RangeReader>,
                Arc::clone(&remote_meta),
                None,
                Some(truncated_tail.clone()),
            ),
            Err(FormatError::Corrupt {
                reason: "retained tail does not end at meta.file_len"
            })
        ));
        assert!(matches!(
            CetraReader::open_with_shared_meta_and_tail(
                Arc::clone(&remote_rr) as Arc<dyn RangeReader>,
                Arc::clone(&remote_meta),
                None,
                Some(truncated_tail),
            ),
            Err(FormatError::Corrupt {
                reason: "retained tail does not end at meta.file_len"
            })
        ));
        let shifted_tail = (tail_start + 1, tail.clone());
        assert!(matches!(
            CetraReader::open_with_shared_meta_and_tail(
                Arc::clone(&local_rr) as Arc<dyn RangeReader>,
                Arc::clone(&remote_meta),
                None,
                Some(shifted_tail),
            ),
            Err(FormatError::Corrupt {
                reason: "retained tail does not end at meta.file_len"
            })
        ));

        let wrong_len_local = Arc::new(SliceReader::new(
            statam_bytes[..statam_bytes.len() - 1].to_vec(),
        ));
        assert!(matches!(
            CetraReader::open_with_shared_meta_and_tail(
                wrong_len_local,
                Arc::clone(&remote_meta),
                None,
                Some((tail_start, tail)),
            ),
            Err(FormatError::Corrupt {
                reason: "shared metadata file_len disagrees with reader length"
            })
        ));
    }
}
