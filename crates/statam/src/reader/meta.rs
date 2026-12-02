//! File metadata (`StatamFileMeta`), tail parsing, bounds validation, and lazy index caches.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::{Arc, Mutex, OnceLock};

use bytes::Bytes;
use cetra_column::{DataType, Schema};

use crate::StatamError;
use crate::codec::dict::FileDict;
use crate::format::{
    BLOCK_ENTRY_LEN, BLOCK_FRAME_HEADER_LEN, BlockEntry, COL_FLAG_BLOOM_IN_HOT_TAIL,
    COL_FLAG_DICT_IN_HOT_TAIL, COL_FLAG_DICT_SORTED, COL_FLAG_HAS_FILE_DICT,
    COL_FLAG_IS_SHREDDED_SUBCOL, COLUMN_DIR_ENTRY_LEN, Codec, ColumnDirEntry, DEFAULT_TAIL_HINT,
    Encoding, FILE_HEADER_LEN, FLAG_HOT_TAIL_LZ4, FileHeader, FileSchemaMeta, LAZY_INDEX_ENTRY_LEN,
    LazyIndexEntry, LazyIndexKind, MAX_BATCH_DECODED_BYTES, MAX_CHUNK_ROW_INDEX_BYTES,
    MAX_HOT_TAIL_BYTES, POSTSCRIPT_LEN, Postscript, ROW_GROUP_ENTRY_LEN, RowGroupEntry,
    decode_schema, decompress_checked,
};
use crate::io::RangeReader;
use crate::payload::chunk_row_index::{
    CR01_MAX_HEADER_BYTES, ChunkRowIndexBucket, ChunkRowIndexHeader, cr01_bucket_for_chunk,
};
use crate::payload::pack::ChunkPackReader;
use crate::simd::bloom::BloomIndex;
use crate::simd::trigram::TrigramBloom;
use crate::writer::NARROW_TRIGRAM_MAGIC;

use super::plan::fetch_coalesced_blocks;
use super::{ReaderCaches, StatamReader};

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

    /// Looks up all RG-local row IDs (`global_row - rg_first_row`) in `rg_first_row..rg_end_row`
    /// that reference any `(pack_idx, cid)` in `cids`, loading only uncached touched buckets in
    /// one coalesced `read_ranges` call.
    pub(crate) fn lookup_rows_in_rg(
        &self,
        reader: &dyn RangeReader,
        pack_idx: u16,
        cids: &[u32],
        rg_first_row: u32,
        rg_end_row: u32,
    ) -> Result<Vec<u32>, StatamError> {
        if cids.is_empty() || rg_first_row >= rg_end_row || self.header.entry_count == 0 {
            return Ok(Vec::new());
        }
        let nb = usize::from(self.header.num_buckets);
        let mut unique_cids = cids.to_vec();
        unique_cids.sort_unstable();
        unique_cids.dedup();

        let mut touched_bids: Vec<usize> = Vec::with_capacity(unique_cids.len().min(nb));
        for &cid in &unique_cids {
            let bid = cr01_bucket_for_chunk(pack_idx, cid, nb);
            let (s, e) = self.header.bucket_payload_range(bid);
            if s < e {
                touched_bids.push(bid);
            }
        }
        if touched_bids.is_empty() {
            return Ok(Vec::new());
        }
        touched_bids.sort_unstable();
        touched_bids.dedup();

        let mut bucket_refs: Vec<Option<Arc<ChunkRowIndexBucket>>> = vec![None; nb];
        let missing_bids: Vec<usize> = {
            let guard = self.buckets.lock().unwrap_or_else(|p| p.into_inner());
            let mut missing = Vec::new();
            for &bid in &touched_bids {
                if let Some(ref bucket) = guard[bid] {
                    bucket_refs[bid] = Some(Arc::clone(bucket));
                } else {
                    missing.push(bid);
                }
            }
            missing
        };

        if !missing_bids.is_empty() {
            let mut decoded: Vec<(usize, Arc<ChunkRowIndexBucket>)> =
                Vec::with_capacity(missing_bids.len());
            if let Some(ref inline) = self.inline_section {
                for &bid in &missing_bids {
                    let (s, e) = self.header.bucket_payload_range(bid);
                    let abs_s = self.header.payloads_rel_off + s;
                    let abs_e = self.header.payloads_rel_off + e;
                    let slice = inline.get(abs_s..abs_e).ok_or(StatamError::Corrupt {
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
            } else {
                let payloads_abs_off = self
                    .section_offset
                    .checked_add(self.header.payloads_rel_off as u64)
                    .ok_or(StatamError::BoundsExceeded {
                        reason: "cr01 payloads offset overflow",
                    })?;
                let mut ranges = Vec::with_capacity(missing_bids.len());
                for &bid in &missing_bids {
                    let (s, e) = self.header.bucket_payload_range(bid);
                    let rs = payloads_abs_off.checked_add(s as u64).ok_or(
                        StatamError::BoundsExceeded {
                            reason: "cr01 bucket range start overflow",
                        },
                    )?;
                    let re = payloads_abs_off.checked_add(e as u64).ok_or(
                        StatamError::BoundsExceeded {
                            reason: "cr01 bucket range end overflow",
                        },
                    )?;
                    ranges.push((rs, re));
                }
                let fetched = fetch_coalesced_blocks(reader, &ranges, None)?;
                for (&bid, &key) in missing_bids.iter().zip(ranges.iter()) {
                    let bytes = fetched.get(&key).ok_or(StatamError::Corrupt {
                        reason: "missing fetched cr01 bucket",
                    })?;
                    let bucket = ChunkRowIndexBucket::decode(
                        bytes,
                        bid,
                        nb,
                        self.header.total_rows,
                        self.header.flags,
                    )?;
                    decoded.push((bid, Arc::new(bucket)));
                }
            }
            let mut guard = self.buckets.lock().unwrap_or_else(|p| p.into_inner());
            for (bid, bucket) in decoded {
                let cached = guard[bid].get_or_insert(bucket);
                bucket_refs[bid] = Some(Arc::clone(cached));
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
}

/// Parsed Hot Tail metadata for a `.statam` file (opened in 1 GET).
pub struct StatamFileMeta {
    /// Total file byte length.
    pub file_len: u64,
    /// Decoded 112-byte Postscript.
    pub postscript: Postscript,
    /// Decoded Schema, sort key, pack IDs, locality groups, and shredded map metadata.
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
    /// Lazily decoded Hot-Tail SBBF bloom indexes, indexed by physical column ID (`col_dir` order).
    hot_bloom_cache: Vec<OnceLock<Arc<BloomIndex>>>,
}

impl Clone for StatamFileMeta {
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
            hot_bloom_cache: (0..num_cols).map(|_| OnceLock::new()).collect(),
        }
    }
}

impl fmt::Debug for StatamFileMeta {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let cr01_cached = self
            .chunk_row_indexes
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .len();
        f.debug_struct("StatamFileMeta")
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

impl StatamFileMeta {
    /// Reads and validates the Hot Tail in **1 GET** (with at most 1 follow-up read if `hot_tail_len > tail_hint`).
    pub fn read_from(
        reader: &dyn RangeReader,
        tail_hint: Option<u32>,
    ) -> Result<Self, StatamError> {
        Self::read_from_with_tail(reader, tail_hint).map(|(meta, _, _)| meta)
    }

    /// Reads and validates the Hot Tail using an optional catalog-stored footer size hint.
    ///
    /// On remote readers (`reader.is_remote()`), expands the tail fetch ONLY upward from
    /// `DEFAULT_TAIL_HINT` (preserving 1-GET prefetch of `inline_lazy` sections on small files
    /// while also opening large Hot Tails in 1 GET), clamped to `MAX_HOT_TAIL_BYTES`.
    /// On local readers, uses `stored_footer_bytes` directly (clamped to `MAX_HOT_TAIL_BYTES`).
    pub fn read_from_with_hint(
        reader: &dyn RangeReader,
        stored_footer_bytes: Option<u64>,
    ) -> Result<Self, StatamError> {
        let tail_hint = stored_footer_bytes.map(|h| {
            let bytes = if reader.is_remote() {
                h.max(u64::from(DEFAULT_TAIL_HINT))
            } else {
                h
            };
            bytes.min(MAX_HOT_TAIL_BYTES as u64) as u32
        });
        Self::read_from(reader, tail_hint)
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
                .saturating_mul(size_of::<crate::format::LocalityGroup>()),
        );
        for field in self.schema_meta.schema.fields() {
            total = total
                .saturating_add(size_of::<cetra_column::Field>())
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
    pub(crate) fn read_from_with_tail(
        reader: &dyn RangeReader,
        tail_hint: Option<u32>,
    ) -> Result<(Self, u64, Bytes), StatamError> {
        let file_len = reader.file_len();
        let min_len = (FILE_HEADER_LEN + POSTSCRIPT_LEN) as u64;
        if file_len < min_len {
            return Err(StatamError::Corrupt {
                reason: "statam file smaller than header + postscript",
            });
        }

        let hint = u64::from(tail_hint.unwrap_or(DEFAULT_TAIL_HINT)).max(POSTSCRIPT_LEN as u64);
        let tail_start = file_len.saturating_sub(hint);
        let expected_tail_len = file_len
            .checked_sub(tail_start)
            .ok_or(StatamError::Corrupt {
                reason: "invalid tail_start",
            })?;
        let tail = reader.read_range(tail_start..file_len)?;
        if tail.len() as u64 != expected_tail_len || tail.len() < POSTSCRIPT_LEN {
            return Err(StatamError::Corrupt {
                reason: "short read on statam postscript",
            });
        }

        let ps = Postscript::decode(&tail[tail.len() - POSTSCRIPT_LEN..])?;
        if ps.num_row_groups > 0 && ps.num_logical_cols == 0 {
            return Err(StatamError::Corrupt {
                reason: "non-empty row groups with zero logical columns",
            });
        }
        let hot_tail_u64 = u64::from(ps.hot_tail_len);
        if hot_tail_u64 > file_len - FILE_HEADER_LEN as u64 {
            return Err(StatamError::Corrupt {
                reason: "hot_tail_len overlaps file header",
            });
        }
        let hot_tail_start = file_len - hot_tail_u64;

        let header_opt = if tail_start == 0 && tail.len() >= FILE_HEADER_LEN {
            let hdr = FileHeader::decode(&tail[0..FILE_HEADER_LEN])?;
            if hdr.flags != ps.flags || hdr.required_features != ps.required_features {
                return Err(StatamError::Corrupt {
                    reason: "file header and postscript flags mismatch",
                });
            }
            Some(hdr)
        } else {
            None
        };

        let stored_body_len = (ps.hot_tail_len as usize) - POSTSCRIPT_LEN;
        let owned_body: Bytes;
        let stored_body: &[u8] = if tail.len() >= ps.hot_tail_len as usize {
            let start = tail.len() - ps.hot_tail_len as usize;
            &tail[start..start + stored_body_len]
        } else {
            let body_end = file_len - POSTSCRIPT_LEN as u64;
            owned_body = reader.read_range(hot_tail_start..body_end)?;
            if owned_body.len() != stored_body_len {
                return Err(StatamError::Corrupt {
                    reason: "short follow-up read on hot tail body",
                });
            }
            &owned_body
        };

        if crc32c::crc32c(stored_body) != ps.hot_tail_crc32c {
            return Err(StatamError::ChecksumMismatch {
                context: "hot tail",
            });
        }

        let meta = Self::parse_hot_tail(
            file_len,
            hot_tail_start,
            ps,
            header_opt,
            stored_body,
            Some((tail_start, tail_start, tail.as_ref())),
        )?;
        Ok((meta, tail_start, tail))
    }

    /// Builds a [`StatamFileMeta`] directly from the in-memory Hot Tail, Postscript, and
    /// `lazy_data_buf` (written at `lazy_data_start..hot_tail_start`) just emitted by
    /// [`crate::StatamWriter`], preserving `inline_lazy` entries within the trailing
    /// `DEFAULT_TAIL_HINT` window for 0-GET remote parity without re-reading disk.
    pub(crate) fn from_written_tail(
        file_len: u64,
        hot_tail_start: u64,
        ps: Postscript,
        hot_tail_stored: &[u8],
        lazy_data_start: u64,
        lazy_data_buf: &[u8],
    ) -> Result<Self, StatamError> {
        let prefetch_floor = file_len.saturating_sub(u64::from(DEFAULT_TAIL_HINT));
        let tail_prefetch =
            (!lazy_data_buf.is_empty()).then_some((prefetch_floor, lazy_data_start, lazy_data_buf));
        Self::parse_hot_tail(
            file_len,
            hot_tail_start,
            ps,
            None,
            hot_tail_stored,
            tail_prefetch,
        )
    }

    /// Decodes and validates the Hot Tail body into a [`StatamFileMeta`].
    ///
    /// `tail_prefetch` is `Some((prefetch_floor_off, buf_start_off, buf))`: any lazy index entry
    /// whose `[offset .. offset + len)` lies inside `[prefetch_floor_off.max(buf_start_off) .. hot_tail_start)`
    /// is copied into `inline_lazy` from `buf[(offset - buf_start_off) ..]`.
    fn parse_hot_tail(
        file_len: u64,
        hot_tail_start: u64,
        ps: Postscript,
        header_opt: Option<FileHeader>,
        stored_body: &[u8],
        tail_prefetch: Option<(u64, u64, &[u8])>,
    ) -> Result<Self, StatamError> {
        let hot_codec = if ps.flags & FLAG_HOT_TAIL_LZ4 != 0 {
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
        let schema_meta = decode_schema(schema_slice)?;
        if schema_meta.schema.len() != ps.num_logical_cols as usize {
            return Err(StatamError::Corrupt {
                reason: "schema logical field count mismatch with postscript",
            });
        }
        if let Some(hdr) = header_opt
            && hdr.table_kind != schema_meta.table_kind
        {
            return Err(StatamError::Corrupt {
                reason: "file header and schema table_kind mismatch",
            });
        }

        let num_phys_cols = ps.num_phys_cols as usize;
        let mut col_dir = Vec::with_capacity(num_phys_cols);
        for idx in 0..num_phys_cols {
            let off = ps.col_dir_off as usize + idx * COLUMN_DIR_ENTRY_LEN;
            let entry = ColumnDirEntry::decode(&raw_body[off..off + COLUMN_DIR_ENTRY_LEN])?;
            if entry.phys_col_id as usize != idx {
                return Err(StatamError::Corrupt {
                    reason: "column directory phys_col_id out of sequence",
                });
            }
            if (entry.logical_col_id as usize) >= ps.num_logical_cols as usize {
                return Err(StatamError::Corrupt {
                    reason: "column directory logical_col_id out of bounds",
                });
            }
            if idx < ps.num_logical_cols as usize && entry.logical_col_id as usize != idx {
                return Err(StatamError::Corrupt {
                    reason: "logical column directory logical_col_id mismatch",
                });
            }
            let blk_end = entry.first_block_idx.checked_add(entry.num_blocks).ok_or(
                StatamError::BoundsExceeded {
                    reason: "column block range overflow",
                },
            )?;
            if blk_end > ps.total_blocks {
                return Err(StatamError::Corrupt {
                    reason: "column block range exceeds total_blocks",
                });
            }
            col_dir.push(entry);
        }

        for sm in &schema_meta.shredded_maps {
            if (sm.logical_col_idx as usize) >= ps.num_logical_cols as usize {
                return Err(StatamError::Corrupt {
                    reason: "shredded map logical_col_idx out of bounds",
                });
            }
            if schema_meta.schema.fields()[sm.logical_col_idx as usize].data_type
                != DataType::MapUtf8
            {
                return Err(StatamError::Corrupt {
                    reason: "shredded map logical_col_idx is not MapUtf8",
                });
            }
            for k in &sm.keys {
                let sidx = k.sub_col_idx as usize;
                if sidx < ps.num_logical_cols as usize || sidx >= num_phys_cols {
                    return Err(StatamError::Corrupt {
                        reason: "shredded map sub_col_idx out of physical column range",
                    });
                }
                if col_dir[sidx].logical_col_id != sm.logical_col_idx {
                    return Err(StatamError::Corrupt {
                        reason: "shredded map sub_col_idx logical_col_id mismatch",
                    });
                }
            }
        }

        let num_row_groups = ps.num_row_groups as usize;
        let mut rg_dir = Vec::with_capacity(num_row_groups);
        let mut expected_first_row = 0u64;
        for idx in 0..num_row_groups {
            let off = ps.rg_dir_off as usize + idx * ROW_GROUP_ENTRY_LEN;
            let rg = RowGroupEntry::decode(&raw_body[off..off + ROW_GROUP_ENTRY_LEN])?;
            if u64::from(rg.first_row) != expected_first_row {
                return Err(StatamError::Corrupt {
                    reason: "row group first_row not contiguous",
                });
            }
            expected_first_row = expected_first_row
                .checked_add(u64::from(rg.row_count))
                .ok_or(StatamError::BoundsExceeded {
                    reason: "row group row_count sum overflow",
                })?;
            validate_rg_bounds(&rg, hot_tail_start)?;
            rg_dir.push(rg);
        }
        if expected_first_row != ps.row_count {
            return Err(StatamError::Corrupt {
                reason: "row group row_counts do not sum to postscript row_count",
            });
        }

        let total_blocks = ps.total_blocks as usize;
        let mut block_dir = Vec::with_capacity(total_blocks);
        for idx in 0..total_blocks {
            let off = ps.block_dir_off as usize + idx * BLOCK_ENTRY_LEN;
            let blk = BlockEntry::decode(&raw_body[off..off + BLOCK_ENTRY_LEN])?;
            if blk.stored_len > 0 {
                let total_blk = (BLOCK_FRAME_HEADER_LEN as u64)
                    .checked_add(u64::from(blk.stored_len))
                    .ok_or(StatamError::BoundsExceeded {
                        reason: "block byte span overflow",
                    })?;
                let blk_end =
                    blk.offset
                        .checked_add(total_blk)
                        .ok_or(StatamError::BoundsExceeded {
                            reason: "block end offset overflow",
                        })?;
                if blk.offset < FILE_HEADER_LEN as u64 || blk_end > hot_tail_start {
                    return Err(StatamError::Corrupt {
                        reason: "block offset lies outside file data region",
                    });
                }
            }
            block_dir.push(blk);
        }

        // Validate every physical column's blocks partition each RG's exact row range
        // with identical mini-block count and identical (first_row, row_count), and every
        // non-inline block lies within its owning RG's [core_offset .. wide_offset + wide_len].
        let mut cursors = vec![0usize; num_phys_cols];
        for rg in &rg_dir {
            let rg_start = u64::from(rg.first_row);
            let rg_end = rg_start.checked_add(u64::from(rg.row_count)).ok_or(
                StatamError::BoundsExceeded {
                    reason: "row group row end overflow",
                },
            )?;
            let rg_wide_end = rg.wide_offset.checked_add(u64::from(rg.wide_len)).ok_or(
                StatamError::BoundsExceeded {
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
                        return Err(StatamError::Corrupt {
                            reason: "column 0 blocks do not cover row group row range",
                        });
                    }
                    let blk = &block_dir[cursor];
                    if blk.row_count == 0 || blk.null_count > blk.row_count {
                        return Err(StatamError::Corrupt {
                            reason: "invalid mini-block row_count or null_count",
                        });
                    }
                    if u64::from(blk.first_row) != expected_row {
                        return Err(StatamError::Corrupt {
                            reason: "mini-block first_row not contiguous within row group",
                        });
                    }
                    let next_row = expected_row + u64::from(blk.row_count);
                    if next_row > rg_end {
                        return Err(StatamError::Corrupt {
                            reason: "mini-block extends past row group row range",
                        });
                    }
                    validate_block_in_rg(blk, rg, rg_wide_end)?;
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
                        return Err(StatamError::Corrupt {
                            reason: "physical column missing mini-blocks for row group",
                        });
                    }
                    let blk = &block_dir[cursor];
                    if blk.first_row != exp_first
                        || blk.row_count != exp_count
                        || blk.null_count > blk.row_count
                    {
                        return Err(StatamError::Corrupt {
                            reason: "physical column mini-block layout mismatch in row group",
                        });
                    }
                    validate_block_in_rg(blk, rg, rg_wide_end)?;
                    cursors[pidx] += 1;
                }
            }
        }
        for (pidx, cd) in col_dir.iter().enumerate() {
            if cursors[pidx] != cd.num_blocks as usize {
                return Err(StatamError::Corrupt {
                    reason: "column directory has blocks outside row groups",
                });
            }
        }

        let hot_bloom_bytes = Bytes::copy_from_slice(
            &raw_body
                [ps.hot_bloom_off as usize..ps.hot_bloom_off as usize + ps.hot_bloom_len as usize],
        );
        let hot_dict_bytes = Bytes::copy_from_slice(
            &raw_body
                [ps.hot_dict_off as usize..ps.hot_dict_off as usize + ps.hot_dict_len as usize],
        );

        let lazy_count = (ps.lazy_dir_len as usize) / LAZY_INDEX_ENTRY_LEN;
        let mut lazy_dir = Vec::with_capacity(lazy_count);
        let mut inline_lazy: HashMap<usize, Bytes> = HashMap::new();
        let mut seen_lazy_keys: HashSet<(u8, u32)> = HashSet::new();
        let mut inline_lazy_bytes = 0usize;
        for idx in 0..lazy_count {
            let off = ps.lazy_dir_off as usize + idx * LAZY_INDEX_ENTRY_LEN;
            let entry = LazyIndexEntry::decode(&raw_body[off..off + LAZY_INDEX_ENTRY_LEN])?;
            if (entry.phys_col_id as usize) >= num_phys_cols {
                return Err(StatamError::Corrupt {
                    reason: "lazy index phys_col_id out of bounds",
                });
            }
            let end = entry.offset.checked_add(u64::from(entry.len)).ok_or(
                StatamError::BoundsExceeded {
                    reason: "lazy index end offset overflow",
                },
            )?;
            if entry.offset < FILE_HEADER_LEN as u64 || end > hot_tail_start {
                return Err(StatamError::Corrupt {
                    reason: "lazy index section lies outside file data region",
                });
            }
            let is_first_for_key = seen_lazy_keys.insert((entry.kind as u8, entry.phys_col_id));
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
            lazy_dir.push(entry);
        }

        for cd in &col_dir {
            if cd.col_flags & COL_FLAG_BLOOM_IN_HOT_TAIL != 0 && cd.bloom_len > 0 {
                let end = cd.bloom_offset.checked_add(u64::from(cd.bloom_len)).ok_or(
                    StatamError::BoundsExceeded {
                        reason: "hot bloom offset + len overflow",
                    },
                )?;
                if end > hot_bloom_bytes.len() as u64 {
                    return Err(StatamError::Corrupt {
                        reason: "column hot bloom out of bounds",
                    });
                }
            }
            if cd.col_flags & COL_FLAG_DICT_IN_HOT_TAIL != 0 && cd.dict_len > 0 {
                let end = cd.dict_offset.checked_add(u64::from(cd.dict_len)).ok_or(
                    StatamError::BoundsExceeded {
                        reason: "hot dict offset + len overflow",
                    },
                )?;
                if end > hot_dict_bytes.len() as u64 {
                    return Err(StatamError::Corrupt {
                        reason: "column hot dict out of bounds",
                    });
                }
            }
        }

        let num_cols = col_dir.len();
        Ok(Self {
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
            hot_bloom_cache: (0..num_cols).map(|_| OnceLock::new()).collect(),
        })
    }

    /// Returns the logical [`Schema`].
    pub fn schema(&self) -> &Arc<Schema> {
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

    /// Decodes (and caches) a Hot-Tail-resident SBBF bloom index (`BF01`/`BF02`) for physical column `pidx`, if present.
    pub fn hot_bloom(&self, pidx: usize) -> Result<Option<Arc<BloomIndex>>, StatamError> {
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
            return Err(StatamError::Corrupt {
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

    fn expected_dict_data_type(&self, pidx: usize) -> Result<DataType, StatamError> {
        let cd = self.col_dir.get(pidx).ok_or(StatamError::Corrupt {
            reason: "physical column index out of bounds",
        })?;
        if (cd.col_flags & COL_FLAG_IS_SHREDDED_SUBCOL) != 0 {
            Ok(DataType::Utf8)
        } else {
            self.schema_meta
                .schema
                .fields()
                .get(cd.logical_col_id as usize)
                .map(|f| f.data_type.clone())
                .ok_or(StatamError::Corrupt {
                    reason: "logical column index out of bounds",
                })
        }
    }

    /// Decodes a Hot-Tail-resident `FileDict` for physical column `pidx`, if present.
    pub fn hot_dict(&self, pidx: usize) -> Result<Option<FileDict>, StatamError> {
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
            return Err(StatamError::Corrupt {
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

    /// Returns the lazily cached [`ChunkRowIndexCache`] for physical column `cidx`, loading
    /// ONLY its `~1 KiB` header on first access (or slicing `inline_lazy` with 0 I/O).
    pub(crate) fn chunk_row_index(
        &self,
        cidx: usize,
        reader: &dyn RangeReader,
    ) -> Result<Option<Arc<ChunkRowIndexCache>>, StatamError> {
        {
            let guard = self
                .chunk_row_indexes
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if let Some(cache) = guard.get(&cidx) {
                return Ok(Some(Arc::clone(cache)));
            }
        }

        let Some((idx, entry)) = self.lazy_dir.iter().enumerate().find(|(_, e)| {
            e.kind == LazyIndexKind::ChunkRowIndex && e.phys_col_id as usize == cidx
        }) else {
            return Ok(None);
        };

        let section_len = entry.len as usize;
        if section_len > MAX_CHUNK_ROW_INDEX_BYTES {
            return Err(StatamError::BoundsExceeded {
                reason: "cr01 lazy index exceeds MAX_CHUNK_ROW_INDEX_BYTES",
            });
        }
        let section_end =
            entry
                .offset
                .checked_add(u64::from(entry.len))
                .ok_or(StatamError::BoundsExceeded {
                    reason: "cr01 lazy index end overflow",
                })?;
        if section_end > self.hot_tail_start {
            return Err(StatamError::Corrupt {
                reason: "cr01 lazy index overlaps hot tail",
            });
        }

        let (header, inline_section) =
            if let Some(inline) = self.inline_lazy.get(&idx) {
                if inline.len() != section_len {
                    return Err(StatamError::Corrupt {
                        reason: "cr01 inline lazy section length mismatch",
                    });
                }
                if crc32c::crc32c(inline) != entry.crc32c {
                    return Err(StatamError::ChecksumMismatch {
                        context: "cr01 lazy index",
                    });
                }
                let header = ChunkRowIndexHeader::parse(inline, section_len)?;
                (header, Some(inline.clone()))
            } else if let Some((hdr_idx, hdr_entry)) =
                self.lazy_dir.iter().enumerate().find(|(_, e)| {
                    e.kind == LazyIndexKind::ChunkRowHeader && e.phys_col_id as usize == cidx
                })
                && let Some(hdr_bytes) = self.inline_lazy.get(&hdr_idx)
            {
                if hdr_bytes.len() != hdr_entry.len as usize {
                    return Err(StatamError::Corrupt {
                        reason: "cr01 inline header length mismatch",
                    });
                }
                if crc32c::crc32c(hdr_bytes) != hdr_entry.crc32c {
                    return Err(StatamError::ChecksumMismatch {
                        context: "cr01 inline header",
                    });
                }
                let header = ChunkRowIndexHeader::parse(hdr_bytes, section_len)?;
                if hdr_bytes.len() != header.payloads_rel_off {
                    return Err(StatamError::Corrupt {
                        reason: "cr01 inline header payloads_rel_off mismatch",
                    });
                }
                (header, None)
            } else {
                let fetch_len = section_len.min(CR01_MAX_HEADER_BYTES);
                let hdr_end = entry.offset.checked_add(fetch_len as u64).ok_or(
                    StatamError::BoundsExceeded {
                        reason: "cr01 header fetch end overflow",
                    },
                )?;
                let hdr_bytes = reader.read_range(entry.offset..hdr_end)?;
                if hdr_bytes.len() != fetch_len {
                    return Err(StatamError::Corrupt {
                        reason: "short read on cr01 header",
                    });
                }
                let header = ChunkRowIndexHeader::parse(&hdr_bytes, section_len)?;
                let inline_section = if fetch_len == section_len {
                    if crc32c::crc32c(&hdr_bytes) != entry.crc32c {
                        return Err(StatamError::ChecksumMismatch {
                            context: "cr01 lazy index",
                        });
                    }
                    Some(hdr_bytes)
                } else {
                    None
                };
                (header, inline_section)
            };
        if u64::from(header.total_rows) != self.postscript.row_count {
            return Err(StatamError::Corrupt {
                reason: "cr01 header total_rows does not match postscript row_count",
            });
        }
        let cache = ChunkRowIndexCache::new(entry.offset, header, inline_section);

        let mut guard = self
            .chunk_row_indexes
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let arc = guard.entry(cidx).or_insert_with(|| Arc::new(cache));
        Ok(Some(Arc::clone(arc)))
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
}

fn validate_rg_bounds(rg: &RowGroupEntry, hot_tail_start: u64) -> Result<(), StatamError> {
    if rg.core_len as usize > MAX_BATCH_DECODED_BYTES
        || rg.wide_len as usize > MAX_BATCH_DECODED_BYTES
        || rg.l0_payload_len as usize > MAX_BATCH_DECODED_BYTES
    {
        return Err(StatamError::BoundsExceeded {
            reason: "row group region exceeds MAX_BATCH_DECODED_BYTES",
        });
    }
    if rg.core_offset < FILE_HEADER_LEN as u64 {
        return Err(StatamError::Corrupt {
            reason: "row group core_offset overlaps file header",
        });
    }
    let core_end =
        rg.core_offset
            .checked_add(u64::from(rg.core_len))
            .ok_or(StatamError::BoundsExceeded {
                reason: "row group core_end overflow",
            })?;
    if rg.wide_offset != core_end {
        return Err(StatamError::Corrupt {
            reason: "row group wide_offset not contiguous with core_offset + core_len",
        });
    }
    let wide_end =
        rg.wide_offset
            .checked_add(u64::from(rg.wide_len))
            .ok_or(StatamError::BoundsExceeded {
                reason: "row group wide end overflow",
            })?;
    if wide_end > hot_tail_start {
        return Err(StatamError::Corrupt {
            reason: "row group wide region overlaps hot tail",
        });
    }
    if rg.l0_payload_len > 0 {
        if rg.l0_payload_offset != wide_end {
            return Err(StatamError::Corrupt {
                reason: "row group l0_payload_offset not contiguous with wide_offset + wide_len",
            });
        }
        let l0_end = rg
            .l0_payload_offset
            .checked_add(u64::from(rg.l0_payload_len))
            .ok_or(StatamError::BoundsExceeded {
                reason: "row group l0_payload end overflow",
            })?;
        if l0_end > hot_tail_start {
            return Err(StatamError::Corrupt {
                reason: "row group l0_payload overlaps hot tail",
            });
        }
    }
    let total_end = core_end
        .checked_add(u64::from(rg.wide_len))
        .and_then(|v| v.checked_add(u64::from(rg.l0_payload_len)))
        .ok_or(StatamError::BoundsExceeded {
            reason: "row group total extent overflow",
        })?;
    if total_end > hot_tail_start {
        return Err(StatamError::Corrupt {
            reason: "row group total extent overlaps hot tail",
        });
    }
    Ok(())
}

fn validate_block_in_rg(
    blk: &BlockEntry,
    rg: &RowGroupEntry,
    rg_wide_end: u64,
) -> Result<(), StatamError> {
    let is_inline = matches!(blk.encoding, Encoding::Const | Encoding::ConstNull);
    if blk.stored_len > 0 || !is_inline {
        let total_blk = (BLOCK_FRAME_HEADER_LEN as u64)
            .checked_add(u64::from(blk.stored_len))
            .ok_or(StatamError::BoundsExceeded {
                reason: "block byte span overflow",
            })?;
        let blk_end = blk
            .offset
            .checked_add(total_blk)
            .ok_or(StatamError::BoundsExceeded {
                reason: "block end offset overflow",
            })?;
        if blk.offset < rg.core_offset || blk_end > rg_wide_end {
            return Err(StatamError::Corrupt {
                reason: "non-inline block lies outside owning row group bounds",
            });
        }
    }
    Ok(())
}

impl StatamReader {
    fn decode_and_cache_lazy_entry(
        &self,
        guard: &mut ReaderCaches,
        entry: LazyIndexEntry,
        bytes: &[u8],
    ) -> Result<(), StatamError> {
        let pidx = entry.phys_col_id as usize;
        match entry.kind {
            LazyIndexKind::Bloom => {
                if bytes.len() != entry.len as usize {
                    return Err(StatamError::Corrupt {
                        reason: "short read on lazy bloom filter",
                    });
                }
                if crc32c::crc32c(bytes) != entry.crc32c {
                    return Err(StatamError::ChecksumMismatch {
                        context: "lazy bloom filter",
                    });
                }
                let bloom = BloomIndex::from_bytes(bytes)?;
                if let BloomIndex::PerRowGroup(rgs) = &bloom
                    && rgs.len() != self.meta.rg_dir.len()
                {
                    return Err(StatamError::Corrupt {
                        reason: "per-RG bloom count does not match num_row_groups",
                    });
                }
                guard.blooms.insert(pidx, Arc::new(bloom));
            }
            LazyIndexKind::NarrowTrigram => {
                if bytes.len() != entry.len as usize {
                    return Err(StatamError::Corrupt {
                        reason: "short read on narrow trigram index",
                    });
                }
                if crc32c::crc32c(bytes) != entry.crc32c {
                    return Err(StatamError::ChecksumMismatch {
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
                    return Err(StatamError::Corrupt {
                        reason: "short read on lazy dictionary",
                    });
                }
                if crc32c::crc32c(bytes) != entry.crc32c {
                    return Err(StatamError::ChecksumMismatch {
                        context: "lazy dictionary",
                    });
                }
                let sorted = (self.meta.col_dir[pidx].col_flags & COL_FLAG_DICT_SORTED) != 0;
                let dict = Arc::new(FileDict::decode(bytes, sorted)?);
                let expected_dt = self.meta.expected_dict_data_type(pidx)?;
                if dict.values().data_type() != expected_dt {
                    return Err(StatamError::Corrupt {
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
    fn collect_missing_lazy_entries(
        &self,
        bloom_cols: &[usize],
        trigram_cols: &[usize],
        dict_cols: &[usize],
    ) -> Result<Vec<LazyIndexEntry>, StatamError> {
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
    pub(super) fn load_inline_lazy_indexes(
        &self,
        bloom_cols: &[usize],
        trigram_cols: &[usize],
        dict_cols: &[usize],
    ) -> Result<(), StatamError> {
        let _ = self.collect_missing_lazy_entries(bloom_cols, trigram_cols, dict_cols)?;
        Ok(())
    }

    /// Sums the byte lengths of all unique uncached, non-inline lazy dictionaries required by
    /// `dict_cols` (deduping `dict_cols` first so shared dicts across RGs are counted once).
    pub(super) fn uncached_non_inline_lazy_dict_bytes(&self, dict_cols: &[usize]) -> u64 {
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
    pub(super) fn fetch_blocks_and_lazy(
        &self,
        block_ranges: &[(u64, u64)],
        bloom_cols: &[usize],
        trigram_cols: &[usize],
        dict_cols: &[usize],
    ) -> Result<HashMap<(u64, u64), Bytes>, StatamError> {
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
                StatamError::BoundsExceeded {
                    reason: "lazy index end offset overflow",
                },
            )?;
            all_ranges.push((entry.offset, end));
        }

        let fetched =
            fetch_coalesced_blocks(self.reader.as_ref(), &all_ranges, self.retained_tail_start)?;

        if !missing_lazy.is_empty() {
            let mut guard = self.caches.lock().unwrap_or_else(|p| p.into_inner());
            for entry in missing_lazy {
                let key = (entry.offset, entry.offset + u64::from(entry.len));
                let bytes = fetched.get(&key).ok_or(StatamError::Corrupt {
                    reason: "missing fetched lazy index section",
                })?;
                self.decode_and_cache_lazy_entry(&mut guard, entry, bytes)?;
            }
        }

        Ok(fetched)
    }

    /// Ensures all requested blooms, narrow trigrams, and lazy dictionaries are cached,
    /// using `inline_lazy` first and fetching any remaining entries in **ONE** `read_ranges` wave.
    pub(super) fn ensure_lazy_indexes_loaded(
        &self,
        bloom_cols: &[usize],
        trigram_cols: &[usize],
        dict_cols: &[usize],
    ) -> Result<(), StatamError> {
        let _ = self.fetch_blocks_and_lazy(&[], bloom_cols, trigram_cols, dict_cols)?;
        Ok(())
    }

    /// Checks already-loaded file-level SBBF blooms against `lookups_with_hashes` (0 I/O).
    pub(super) fn blooms_may_match(&self, lookups_with_hashes: &[(usize, Vec<u64>)]) -> bool {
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

    pub(super) fn ensure_dicts_loaded(&self, phys_cols: &[usize]) -> Result<(), StatamError> {
        self.ensure_lazy_indexes_loaded(&[], &[], phys_cols)
    }

    pub(super) fn get_cached_dict(&self, pidx: usize) -> Option<Arc<FileDict>> {
        self.caches
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .dicts
            .get(&pidx)
            .map(Arc::clone)
    }

    pub(super) fn resolve_pack(
        &self,
        pack_id: [u8; 16],
    ) -> Result<Arc<ChunkPackReader>, StatamError> {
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
        let resolver = self
            .packs
            .as_ref()
            .ok_or(StatamError::MissingPack { pack_id })?;
        let pack = resolver.resolve(pack_id)?;
        let mut guard = self.caches.lock().unwrap_or_else(|p| p.into_inner());
        guard.packs.insert(pack_id, Arc::clone(&pack));
        Ok(pack)
    }
}

fn decode_narrow_trigram_section(
    bytes: &[u8],
    expected_blocks: usize,
) -> Result<Vec<Option<TrigramBloom>>, StatamError> {
    if bytes.len() < 8 || bytes[0..4] != NARROW_TRIGRAM_MAGIC {
        return Err(StatamError::Corrupt {
            reason: "invalid narrow trigram section header",
        });
    }
    let count = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]) as usize;
    if count != expected_blocks {
        return Err(StatamError::Corrupt {
            reason: "narrow trigram block count mismatch",
        });
    }
    let table_bytes = count.checked_mul(8).ok_or(StatamError::BoundsExceeded {
        reason: "narrow trigram table overflow",
    })?;
    let body_start = 8usize
        .checked_add(table_bytes)
        .ok_or(StatamError::BoundsExceeded {
            reason: "narrow trigram header overflow",
        })?;
    if body_start > bytes.len() {
        return Err(StatamError::Corrupt {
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
            let end = off.checked_add(len).ok_or(StatamError::BoundsExceeded {
                reason: "narrow trigram filter slice overflow",
            })?;
            let slice = body.get(off..end).ok_or(StatamError::Corrupt {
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

    use cetra_column::{Batch, Column, DataType, Field, FlatColumn, FlatData, Schema, Utf8Data};

    use crate::StatamError;
    use crate::format::LazyIndexKind;
    use crate::io::SliceReader;
    use crate::payload::chunk_row_index::ChunkRowIndexBuilder;

    #[test]
    fn cr01_header_total_rows_mismatch_is_rejected() {
        let schema = Arc::new(
            Schema::try_new(vec![
                Field::new("id", DataType::I64, false),
                Field::new("input", DataType::Utf8, true),
            ])
            .unwrap(),
        );
        let n = 4usize;
        let pad = "x".repeat(350);
        let inputs: Vec<String> = (0..n).map(|i| format!("{pad}_{i}")).collect();
        let refs: Vec<&str> = inputs.iter().map(String::as_str).collect();
        let batch = Batch::try_new_all(
            Arc::clone(&schema),
            vec![
                Column::Flat(
                    FlatColumn::try_new(FlatData::I64((0..n as i64).collect()), None).unwrap(),
                ),
                Column::Flat(
                    FlatColumn::try_new(
                        FlatData::Utf8(Utf8Data::try_from_slices(refs).unwrap()),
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
        let mut opts = crate::writer::WriteOptions::for_table(
            crate::format::TableKind::Spans,
            crate::WriteProfile::L1Compact,
        );
        opts.pack_id = Some(pack_id);
        let mut statam_bytes = Vec::new();
        let mut w = crate::writer::StatamWriter::new(
            Cursor::new(&mut statam_bytes),
            Arc::clone(&schema),
            opts,
            Some(&mut pb),
        )
        .unwrap();
        w.write_batch(&batch).unwrap();
        w.finish().unwrap();

        let sr = SliceReader::new(statam_bytes);
        let mut meta = super::StatamFileMeta::read_from(&sr, None).unwrap();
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
        assert!(matches!(err, StatamError::Corrupt { .. }));
    }
}
