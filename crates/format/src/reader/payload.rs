//! Local L0 and external `.ctpk` payload parsing, chunk resolution, substring scan, and reconstruction.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};

use crate::column::{
    BinaryBuffer, DecodedBatch, DecodedColumn, DecodedFlat, DecodedFlatColumn, RawUtf8Buffer,
    Selection,
};
use crate::types::ScalarValue;
use crate::types::{FormatSchema, PhysicalType};
use bytes::Bytes;

use crate::FormatError;
use crate::bitmap::Bitmap;
use crate::codec::decode_mini_block_take;
use crate::codec::dict::FileDict;
use crate::codec::nested::{
    decode_shredded_residual_block_keys_only, decode_shredded_residual_block_selected,
    decode_shredded_subcol_in_map_only, decode_shredded_subcol_selected,
};
use crate::format::{
    BlockEntry, ChunkLoc, Codec, Encoding, LocalityGroup, MAX_BATCH_DECODED_BYTES,
    MAX_FRAME_RAW_BYTES, MAX_ROW_PAYLOAD_BYTES, PackDecoderDict, PackFrameDecompressor,
    read_framed_pack_frame,
};
use crate::format::{L0_LOCAL_PACK_IDX, L0_PAYLOAD_DIR_MAGIC};
use crate::hooks::CancelFlag;
use crate::io::RangeReader;
use crate::parallel::{
    MAX_PARALLEL_THREADS, in_parallel_scope, parallel_map_in_order_static,
    parallel_map_in_order_static_with_ctx,
};
use crate::payload::pack::{ChunkPackReader, PackCoalesceMode};
use crate::payload::search::{
    MULTI_MB_PARALLEL_MIN_ROWS, NeedleMatcher, NeedleTrigramProbes, RetainedPackChunks,
    extract_needle_trigram_probes, pack_hint_short_circuits_all, pack_short_circuits_all,
    search_pack_rows_flat_multi_chunk_rows_with_threads,
};
use crate::payload::{
    FLAT_REF_CHUNKS, FLAT_REF_INLINE, FLAT_REF_NULL, FlatPayloadRefs, PayloadRefRow,
    decode_payload_refs_flat, decode_payload_refs_selected, parse_varlen_payload_refs_body,
};
use crate::simd::trigram::{MAX_TRIGRAM_BLOOM_BYTES, MIN_TRIGRAM_BLOOM_BYTES};

use super::eval::{AncestorChainMap, decode_ancestor_chain_map};
use super::materialize::{
    DecodedSubCol, DictSource, build_shredded_map_col_with_meta,
    decode_shredded_struct_col_with_meta, decode_uncached_p2_non_payload_col_with_meta,
    mask_from_indices, materialize_cached_p1_col_with_meta,
};
use super::meta::{CetraFileMeta, ProjectedStructNode};
use super::plan::{
    ActiveMiniBlock, BlockCacheReader, DecodedPhase1, RgIoPlan, TouchedMbRows,
    fetch_coalesced_blocks, fetch_exact_blocks,
};
use super::{CetraReader, MapReadMode, ReaderCaches, effective_read_threads};

pub(crate) type CollectedChunkRefs = (BTreeMap<u16, BTreeSet<u32>>, BTreeSet<u32>);

/// Computes `(unweighted_raw_bytes, lpt_work_len)` for a `.ctpk` `PackFrame` task.
#[inline]
fn pack_frame_work_bytes(codec: Codec, raw_len: u32) -> (usize, usize) {
    let raw = raw_len as usize;
    match codec {
        Codec::None => (0, 0),
        Codec::Lz4 => (raw, raw.saturating_mul(2)),
        Codec::Zstd => (raw, raw.saturating_mul(4)),
    }
}

/// Maximum projected `ExternalPayload` bytes resolved in a single Phase-2 wave (`128 MiB`).
pub(crate) const PHASE2_PAYLOAD_WAVE_TARGET_BYTES: usize = MAX_BATCH_DECODED_BYTES / 2;

/// Maximum number of external `.ctpk` packs allowed on the dense hash-free single-wave fast path.
const MAX_FAST_PATH_PACKS: usize = 1024;
/// Maximum chunk or frame ID count allowed for a single pack bitset (`<= 256 KiB` per bitset).
const MAX_BITSET_IDS: usize = 2 * 1024 * 1024;
/// Hard cumulative memory cap across all allocated bitsets (`ext_slots` + `l0_slot`) on the fast path.
const MAX_TOTAL_BITSET_BYTES: usize = 2 * 1024 * 1024;

/// Output of hash-free single-pass payload wave planning.
pub(crate) enum PayloadWavePlan {
    SingleWave {
        /// Ascending `pack_idx` (`0..pack_ids.len()`, then `L0_LOCAL_PACK_IDX`),
        /// each with sorted unique `chunk_id`s (exact `BTreeMap<u16, BTreeSet<u32>>` order).
        by_pack: Vec<(u16, Vec<u32>)>,
        /// Total decoded payload bytes per projected payload column (indexed by `proj_payload_cols`),
        /// including both chunked and inline rows. Used by Stage B scheduling.
        col_decoded: Vec<usize>,
    },
    MultiWave(Vec<Vec<(usize, Bitmap)>>),
}

struct PackBitsetSlot {
    chunk_bits: Vec<u64>,
    frame_bits: Vec<u64>,
    unique_cids: Vec<u32>,
}

impl PackBitsetSlot {
    fn try_new(
        num_chunks: usize,
        num_frames: usize,
        total_bitset_bytes: &mut usize,
        max_bitset_ids: usize,
        max_total_bitset_bytes: usize,
    ) -> Option<Self> {
        if num_chunks > max_bitset_ids || num_frames > max_bitset_ids {
            return None;
        }
        let chunk_words = num_chunks.div_ceil(64);
        let frame_words = num_frames.div_ceil(64);
        let slot_bytes = chunk_words
            .checked_add(frame_words)?
            .checked_mul(size_of::<u64>())?;
        let next_total = total_bitset_bytes.checked_add(slot_bytes)?;
        if next_total > max_total_bitset_bytes {
            return None;
        }
        *total_bitset_bytes = next_total;
        Some(Self {
            chunk_bits: vec![0u64; chunk_words],
            frame_bits: vec![0u64; frame_words],
            unique_cids: Vec::new(),
        })
    }

    #[inline]
    fn mark_chunk(&mut self, cid: u32) -> Result<bool, FormatError> {
        let idx = cid as usize;
        let word = self
            .chunk_bits
            .get_mut(idx >> 6)
            .ok_or(FormatError::Corrupt {
                reason: "chunk_id out of bounds",
            })?;
        let bit = 1u64 << (idx & 63);
        if (*word & bit) == 0 {
            *word |= bit;
            self.unique_cids.push(cid);
            Ok(true)
        } else {
            Ok(false)
        }
    }

    #[inline]
    fn mark_frame(&mut self, fid: u32) -> Result<bool, FormatError> {
        let idx = fid as usize;
        let word = self
            .frame_bits
            .get_mut(idx >> 6)
            .ok_or(FormatError::Corrupt {
                reason: "frame_id out of bounds",
            })?;
        let bit = 1u64 << (idx & 63);
        if (*word & bit) == 0 {
            *word |= bit;
            Ok(true)
        } else {
            Ok(false)
        }
    }
}

enum PackChunkStore {
    Dense {
        min_cid: u32,
        slots: Vec<Option<Bytes>>,
    },
    Sparse(Vec<(u32, Bytes)>),
}

impl std::fmt::Debug for PackChunkStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Dense { min_cid, slots } => f
                .debug_struct("PackChunkStore::Dense")
                .field("min_cid", min_cid)
                .field("slot_count", &slots.len())
                .finish(),
            Self::Sparse(entries) => f
                .debug_struct("PackChunkStore::Sparse")
                .field("entry_count", &entries.len())
                .finish(),
        }
    }
}

impl PackChunkStore {
    fn from_entries(mut entries: Vec<(u32, Bytes)>) -> (Self, usize) {
        if entries.is_empty() {
            return (Self::Sparse(Vec::new()), 0);
        }
        entries.sort_unstable_by_key(|&(cid, _)| cid);
        entries.dedup_by_key(|(cid, _)| *cid);

        let total_bytes = entries
            .iter()
            .map(|(_, b)| b.len())
            .fold(0usize, usize::saturating_add);

        let min_cid = entries[0].0;
        let max_cid = entries[entries.len() - 1].0;
        let span_u64 = u64::from(max_cid - min_cid) + 1;
        let max_dense = (entries.len() as u64)
            .saturating_mul(4)
            .clamp(64, 1_048_576);
        if span_u64 <= max_dense
            && let Ok(span) = usize::try_from(span_u64)
        {
            let mut slots: Vec<Option<Bytes>> = vec![None; span];
            for (cid, bytes) in entries {
                let idx = (cid - min_cid) as usize;
                slots[idx] = Some(bytes);
            }
            (Self::Dense { min_cid, slots }, total_bytes)
        } else {
            (Self::Sparse(entries), total_bytes)
        }
    }

    #[inline]
    fn get(&self, cid: u32) -> Option<&Bytes> {
        match self {
            Self::Dense { min_cid, slots } => {
                let idx = usize::try_from(cid.checked_sub(*min_cid)?).ok()?;
                slots.get(idx)?.as_ref()
            }
            Self::Sparse(entries) => {
                let idx = entries.binary_search_by_key(&cid, |&(id, _)| id).ok()?;
                Some(&entries[idx].1)
            }
        }
    }
}

/// Hash-free, overflow-safe resolved chunk lookup table with dedicated per-RG L0 storage.
#[derive(Clone)]
pub(crate) struct ResolvedChunks {
    ext_packs: Arc<Vec<(u16, PackChunkStore)>>,
    l0: Option<Arc<(PackChunkStore, usize)>>,
    ext_chunk_bytes: usize,
}

impl std::fmt::Debug for ResolvedChunks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResolvedChunks")
            .field("ext_pack_count", &self.ext_packs.len())
            .field("has_l0", &self.l0.is_some())
            .field("total_bytes", &self.total_bytes())
            .finish()
    }
}

impl ResolvedChunks {
    pub(crate) fn empty() -> Self {
        Self {
            ext_packs: Arc::new(Vec::new()),
            l0: None,
            ext_chunk_bytes: 0,
        }
    }

    pub(crate) fn from_pack_entries(entries_by_pack: Vec<(u16, Vec<(u32, Bytes)>)>) -> Self {
        let mut grouped: BTreeMap<u16, Vec<(u32, Bytes)>> = BTreeMap::new();
        for (pidx, mut entries) in entries_by_pack {
            if entries.is_empty() {
                continue;
            }
            match grouped.entry(pidx) {
                std::collections::btree_map::Entry::Vacant(v) => {
                    v.insert(entries);
                }
                std::collections::btree_map::Entry::Occupied(mut o) => {
                    o.get_mut().append(&mut entries);
                }
            }
        }

        let mut ext_packs = Vec::with_capacity(grouped.len());
        let mut l0 = None;
        let mut ext_chunk_bytes = 0usize;
        for (pidx, entries) in grouped {
            let (store, bytes) = PackChunkStore::from_entries(entries);
            if pidx == L0_LOCAL_PACK_IDX {
                l0 = Some(Arc::new((store, bytes)));
            } else {
                ext_chunk_bytes = ext_chunk_bytes.saturating_add(bytes);
                ext_packs.push((pidx, store));
            }
        }
        Self {
            ext_packs: Arc::new(ext_packs),
            l0,
            ext_chunk_bytes,
        }
    }

    pub(crate) fn set_l0(&mut self, entries: Vec<(u32, Bytes)>) {
        if entries.is_empty() {
            self.l0 = None;
        } else {
            self.l0 = Some(Arc::new(PackChunkStore::from_entries(entries)));
        }
    }

    pub(crate) fn clear_l0(&mut self) {
        self.l0 = None;
    }

    #[inline]
    pub(crate) fn get(&self, pack_idx: u16, cid: u32) -> Option<&Bytes> {
        if pack_idx == L0_LOCAL_PACK_IDX {
            return self.l0.as_deref()?.0.get(cid);
        }
        match self.ext_packs.len() {
            0 => None,
            1 => {
                let (pidx, store) = &self.ext_packs[0];
                if *pidx == pack_idx {
                    store.get(cid)
                } else {
                    None
                }
            }
            2..=4 => self
                .ext_packs
                .iter()
                .find(|(pidx, _)| *pidx == pack_idx)
                .and_then(|(_, store)| store.get(cid)),
            _ => {
                let idx = self
                    .ext_packs
                    .binary_search_by_key(&pack_idx, |&(pidx, _)| pidx)
                    .ok()?;
                self.ext_packs[idx].1.get(cid)
            }
        }
    }

    #[inline]
    pub(super) fn total_bytes(&self) -> usize {
        self.ext_chunk_bytes
            .saturating_add(self.l0.as_deref().map_or(0, |(_, b)| *b))
    }
}

#[inline]
fn item_range_for_top_row(anc: Option<&AncestorChainMap>, r: usize) -> std::ops::Range<usize> {
    match anc.and_then(|a| a.top_offsets.as_deref()) {
        Some(offs) => offs[r] as usize..offs[r + 1] as usize,
        None => r..r + 1,
    }
}

fn load_payload_col_ancestors(
    meta: &CetraFileMeta,
    rg_idx: usize,
    active_mbs: &[ActiveMiniBlock],
    proj_payload_cols: &[usize],
    read_block: &BlockCacheReader,
) -> Result<Vec<Vec<Option<Arc<AncestorChainMap>>>>, FormatError> {
    let col_ancs: Vec<Vec<usize>> = proj_payload_cols
        .iter()
        .map(|&pidx| meta.ancestor_headers_for_pidx(pidx).unwrap_or_default().0)
        .collect();
    if col_ancs.iter().all(Vec::is_empty) {
        return Ok(Vec::new());
    }
    let mut per_mb = Vec::with_capacity(active_mbs.len());
    let read_fn = |blk: &BlockEntry| read_block.read_block(blk);
    for (mb_idx, _, _) in active_mbs {
        let mb_row_count = meta.rg_blocks(0, rg_idx)[*mb_idx].row_count as usize;
        let mut by_chain: HashMap<Vec<usize>, Arc<AncestorChainMap>> = HashMap::new();
        let mut row = Vec::with_capacity(proj_payload_cols.len());
        for headers in &col_ancs {
            if headers.is_empty() {
                row.push(None);
            } else if let Some(cached) = by_chain.get(headers) {
                row.push(Some(Arc::clone(cached)));
            } else {
                let anc = Arc::new(decode_ancestor_chain_map(
                    meta,
                    rg_idx,
                    *mb_idx,
                    mb_row_count,
                    headers,
                    &read_fn,
                )?);
                by_chain.insert(headers.clone(), Arc::clone(&anc));
                row.push(Some(anc));
            }
        }
        per_mb.push(row);
    }
    Ok(per_mb)
}

impl CetraReader {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn resolve_and_materialize_phase2_mbs(
        &self,
        rg_idx: usize,
        mut active_mbs: Vec<ActiveMiniBlock>,
        plan: &Arc<RgIoPlan>,
        proj_indices: &[usize],
        proj_schema: &Arc<FormatSchema>,
        map_proj_by_col: &Arc<HashMap<usize, MapReadMode>>,
        projected_structs: &Arc<HashMap<usize, ProjectedStructNode>>,
        l0_local: Option<&Arc<ParsedL0Payload>>,
        pre_resolved: &HashMap<([u8; 16], u32), Bytes>,
        read_block: &BlockCacheReader,
        read_threads: usize,
        pack_mode: PackCoalesceMode,
    ) -> Result<Vec<DecodedBatch>, FormatError> {
        let proj_payload_cols = self
            .meta
            .collect_proj_payload_cols(proj_indices, projected_structs);
        if proj_payload_cols.is_empty() {
            return self.materialize_phase2_mbs(
                rg_idx,
                active_mbs,
                plan,
                proj_indices,
                proj_schema,
                map_proj_by_col,
                projected_structs,
                &ResolvedChunks::empty(),
                read_block,
                read_threads,
            );
        }

        let threads = read_threads.clamp(1, MAX_PARALLEL_THREADS);
        let l0_ref = l0_local.map(Arc::as_ref);

        // Decode all projected ExternalPayload `PayloadRefs` mini-blocks once (in parallel when worthwhile).
        self.ensure_rg_payload_refs_decoded(
            rg_idx,
            &mut active_mbs,
            &proj_payload_cols,
            read_block,
            read_threads,
        )?;

        // Plan payload waves in a single hash-free pass when all active rows fit within 128 MiB,
        // falling back to row-by-row multi-wave splitting on > 128 MiB tables or bitset cap hits.
        match self.plan_payload_waves(
            rg_idx,
            &active_mbs,
            &proj_payload_cols,
            l0_ref,
            read_block,
        )? {
            PayloadWavePlan::SingleWave {
                by_pack,
                col_decoded,
            } => {
                if active_mbs.len() == 1
                    && threads > 1
                    && !in_parallel_scope()
                    && !proj_indices.is_empty()
                {
                    let (mb_idx, mask, decoded_p1) =
                        active_mbs.pop().ok_or(FormatError::Corrupt {
                            reason: "missing single active mini-block",
                        })?;
                    let batch = self.resolve_and_materialize_single_mb_fused(
                        rg_idx,
                        mb_idx,
                        mask,
                        decoded_p1,
                        plan,
                        proj_indices,
                        &proj_payload_cols,
                        by_pack,
                        &col_decoded,
                        proj_schema,
                        map_proj_by_col,
                        projected_structs,
                        l0_local.map(Arc::clone),
                        pre_resolved,
                        read_block,
                        threads,
                        pack_mode,
                    )?;
                    return Ok(vec![batch]);
                }
                let resolved = self.resolve_rg_payload_chunks_from_by_pack(
                    by_pack,
                    l0_ref.map(L0PayloadSource::Full),
                    pre_resolved,
                    read_threads,
                    pack_mode,
                )?;
                self.materialize_phase2_mbs(
                    rg_idx,
                    active_mbs,
                    plan,
                    proj_indices,
                    proj_schema,
                    map_proj_by_col,
                    projected_structs,
                    &resolved,
                    read_block,
                    read_threads,
                )
            }
            PayloadWavePlan::MultiWave(waves) => {
                if waves.is_empty() {
                    return Ok(Vec::new());
                }
                let mut last_wave_for_pos = vec![0usize; active_mbs.len()];
                for (wave_idx, wave) in waves.iter().enumerate() {
                    for &(pos, _) in wave {
                        last_wave_for_pos[pos] = wave_idx;
                    }
                }
                let mut active_slots: Vec<Option<ActiveMiniBlock>> =
                    active_mbs.into_iter().map(Some).collect();
                let mut out_batches = Vec::with_capacity(waves.len());

                for (wave_idx, wave) in waves.into_iter().enumerate() {
                    let mut wave_mbs = Vec::with_capacity(wave.len());
                    for (pos, sub_mask) in wave {
                        if last_wave_for_pos[pos] == wave_idx {
                            if let Some((mb_idx, _, decoded_p1)) = active_slots[pos].take() {
                                wave_mbs.push((mb_idx, sub_mask, decoded_p1));
                            }
                        } else if let Some((mb_idx, _, decoded_p1)) = active_slots[pos].as_ref() {
                            wave_mbs.push((
                                *mb_idx,
                                sub_mask,
                                clone_decoded_p1_for_wave(decoded_p1),
                            ));
                        }
                    }
                    let resolved = self.resolve_rg_payload_chunks(
                        rg_idx,
                        &mut wave_mbs,
                        &proj_payload_cols,
                        l0_ref.map(L0PayloadSource::Full),
                        pre_resolved,
                        read_block,
                        read_threads,
                        pack_mode,
                    )?;
                    let mut wave_batches = self.materialize_phase2_mbs(
                        rg_idx,
                        wave_mbs,
                        plan,
                        proj_indices,
                        proj_schema,
                        map_proj_by_col,
                        projected_structs,
                        &resolved,
                        read_block,
                        read_threads,
                    )?;
                    out_batches.append(&mut wave_batches);
                }

                Ok(out_batches)
            }
        }
    }

    pub(crate) fn ensure_rg_payload_refs_decoded(
        &self,
        rg_idx: usize,
        active_mbs: &mut [ActiveMiniBlock],
        proj_payload_cols: &[usize],
        read_block: &BlockCacheReader,
        read_threads: usize,
    ) -> Result<(), FormatError> {
        let anc_maps = load_payload_col_ancestors(
            &self.meta,
            rg_idx,
            active_mbs,
            proj_payload_cols,
            read_block,
        )?;
        let col_is_varlen: Vec<bool> = proj_payload_cols
            .iter()
            .map(|&pidx| {
                self.meta
                    .ancestor_headers_for_pidx(pidx)
                    .unwrap_or_default()
                    .1
            })
            .collect();

        // (active_pos, mb_idx, cidx, is_varlen_child, expected_len, item_mask_opt, raw_len)
        struct DecodeTask {
            active_pos: usize,
            mb_idx: usize,
            cidx: usize,
            is_varlen_child: bool,
            expected_len: usize,
            is_sparse: bool,
            item_mask: Option<Arc<Bitmap>>,
            raw_len: usize,
        }

        let mut tasks: Vec<DecodeTask> = Vec::new();
        let mut work_bytes = 0usize;
        for (active_pos, (mb_idx, mask, decoded_p1)) in active_mbs.iter_mut().enumerate() {
            let mb_row_count = self.meta.rg_blocks(0, rg_idx)[*mb_idx].row_count as usize;
            let mut top_mask_arc: Option<Arc<Bitmap>> = None;
            for (col_pos, &cidx) in proj_payload_cols.iter().enumerate() {
                if let std::collections::hash_map::Entry::Vacant(e) = decoded_p1.entry(cidx) {
                    let is_varlen_child = col_is_varlen[col_pos];
                    let anc_opt = anc_maps
                        .get(active_pos)
                        .and_then(|row| row[col_pos].as_ref());
                    let (expected_len, eff_mask): (usize, Arc<Bitmap>) = match anc_opt {
                        Some(anc) => (
                            anc.expected_item_count,
                            Arc::new(anc.expand_top_mask(mask, true)?),
                        ),
                        None => {
                            let m_arc = top_mask_arc.get_or_insert_with(|| Arc::new(mask.clone()));
                            (mb_row_count, Arc::clone(m_arc))
                        }
                    };
                    let is_sparse = !eff_mask.all_ones()
                        && eff_mask.count_ones().saturating_mul(8) < expected_len;
                    let blk = &self.meta.rg_blocks(cidx, rg_idx)[*mb_idx];
                    if blk.encoding == Encoding::ConstNull {
                        if is_sparse {
                            let selected = eff_mask
                                .iter_ones()
                                .map(|r| (r, PayloadRefRow::Null))
                                .collect();
                            e.insert(DecodedPhase1::SelectedPayloadRefs(selected));
                        } else {
                            e.insert(DecodedPhase1::FlatPayloadRefs(Arc::new(
                                FlatPayloadRefs::all_null(expected_len),
                            )));
                        }
                    } else {
                        let raw_len = blk.raw_len as usize;
                        work_bytes = work_bytes.saturating_add(raw_len);
                        tasks.push(DecodeTask {
                            active_pos,
                            mb_idx: *mb_idx,
                            cidx,
                            is_varlen_child,
                            expected_len,
                            is_sparse,
                            item_mask: if is_sparse { Some(eff_mask) } else { None },
                            raw_len,
                        });
                    }
                }
            }
        }
        if tasks.is_empty() {
            return Ok(());
        }

        let workers = effective_read_threads(work_bytes, read_threads);
        if tasks.len() >= 2 && workers > 1 && !in_parallel_scope() {
            // LPT scheduling: decode the largest `PayloadRefs` blocks first.
            tasks.sort_unstable_by_key(|a| std::cmp::Reverse(a.raw_len));
            let meta = Arc::clone(&self.meta);
            let block_reader = read_block.clone();
            let decoded = parallel_map_in_order_static(tasks, workers, move |t| {
                let blk = &meta.rg_blocks(t.cidx, rg_idx)[t.mb_idx];
                let raw = block_reader.read_block(blk)?;
                let body = if t.is_varlen_child {
                    parse_varlen_payload_refs_body(&raw, t.expected_len)?.1
                } else {
                    &raw
                };
                let item = if let Some(mask) = t.item_mask.as_deref() {
                    let selected = decode_payload_refs_selected(
                        body,
                        t.expected_len,
                        mask,
                        MAX_BATCH_DECODED_BYTES,
                    )?;
                    DecodedPhase1::SelectedPayloadRefs(selected)
                } else {
                    let refs =
                        decode_payload_refs_flat(body, t.expected_len, MAX_BATCH_DECODED_BYTES)?;
                    DecodedPhase1::FlatPayloadRefs(Arc::new(refs))
                };
                Ok((t.active_pos, t.cidx, item))
            })?;
            for (active_pos, cidx, item) in decoded {
                active_mbs[active_pos].2.insert(cidx, item);
            }
        } else {
            for t in tasks {
                let blk = &self.meta.rg_blocks(t.cidx, rg_idx)[t.mb_idx];
                let raw = read_block.read_block(blk)?;
                let body = if t.is_varlen_child {
                    parse_varlen_payload_refs_body(&raw, t.expected_len)?.1
                } else {
                    &raw
                };
                let item = if t.is_sparse
                    && let Some(mask) = t.item_mask.as_deref()
                {
                    let selected = decode_payload_refs_selected(
                        body,
                        t.expected_len,
                        mask,
                        MAX_BATCH_DECODED_BYTES,
                    )?;
                    DecodedPhase1::SelectedPayloadRefs(selected)
                } else {
                    let refs =
                        decode_payload_refs_flat(body, t.expected_len, MAX_BATCH_DECODED_BYTES)?;
                    DecodedPhase1::FlatPayloadRefs(Arc::new(refs))
                };
                active_mbs[t.active_pos].2.insert(t.cidx, item);
            }
        }
        Ok(())
    }

    pub(crate) fn plan_payload_waves(
        &self,
        rg_idx: usize,
        active_mbs: &[ActiveMiniBlock],
        proj_payload_cols: &[usize],
        l0_local: Option<&ParsedL0Payload>,
        read_block: &BlockCacheReader,
    ) -> Result<PayloadWavePlan, FormatError> {
        self.plan_payload_waves_with_caps(
            rg_idx,
            active_mbs,
            proj_payload_cols,
            l0_local,
            read_block,
            MAX_FAST_PATH_PACKS,
            MAX_BITSET_IDS,
            MAX_TOTAL_BITSET_BYTES,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn plan_payload_waves_with_caps(
        &self,
        rg_idx: usize,
        active_mbs: &[ActiveMiniBlock],
        proj_payload_cols: &[usize],
        l0_local: Option<&ParsedL0Payload>,
        read_block: &BlockCacheReader,
        max_fast_path_packs: usize,
        max_bitset_ids: usize,
        max_total_bitset_bytes: usize,
    ) -> Result<PayloadWavePlan, FormatError> {
        let num_packs = self.meta.schema_meta.pack_ids.len();
        if num_packs > max_fast_path_packs {
            return Ok(PayloadWavePlan::MultiWave(self.split_payload_waves_multi(
                rg_idx,
                active_mbs,
                proj_payload_cols,
                l0_local.map(L0PayloadSource::Full),
                read_block,
            )?));
        }

        let anc_maps = load_payload_col_ancestors(
            &self.meta,
            rg_idx,
            active_mbs,
            proj_payload_cols,
            read_block,
        )?;
        let num_pcols = proj_payload_cols.len();
        let mut pack_cache: Vec<Option<Arc<ChunkPackReader>>> = vec![None; num_packs];
        let mut ext_slots: Vec<Option<PackBitsetSlot>> = (0..num_packs).map(|_| None).collect();
        let mut l0_slot: Option<PackBitsetSlot> = None;
        let mut total_bitset_bytes = 0usize;
        let mut total_chunk_bytes = 0usize;
        let mut total_frame_bytes = 0usize;
        let mut col_decoded = vec![0usize; num_pcols];
        let mut sel_cursors = vec![0usize; num_pcols];
        let mut has_active_rows = false;
        let mut fallback_multi = false;

        'outer: for (active_pos, (_, mask, decoded_p1)) in active_mbs.iter().enumerate() {
            sel_cursors.fill(0);
            for r in mask.iter_ones() {
                has_active_rows = true;
                for (col_pos, &cidx) in proj_payload_cols.iter().enumerate() {
                    let anc_opt = anc_maps
                        .get(active_pos)
                        .and_then(|row| row[col_pos].as_deref());
                    let item_range = item_range_for_top_row(anc_opt, r);
                    for item_idx in item_range {
                        if let Some(anc) = anc_opt
                            && anc.item_active.as_ref().is_some_and(|a| !a.get(item_idx))
                        {
                            continue;
                        }
                        let mut col_row_len = 0usize;
                        match decoded_p1.get(&cidx) {
                            Some(DecodedPhase1::FlatPayloadRefs(refs)) => {
                                match refs.row_kind(item_idx) {
                                    FLAT_REF_NULL => continue,
                                    FLAT_REF_INLINE => {
                                        let inline_len = refs.inline_bytes(item_idx).len();
                                        if inline_len > MAX_ROW_PAYLOAD_BYTES {
                                            return Err(FormatError::BoundsExceeded {
                                                reason: "reconstructed row payload exceeds MAX_ROW_PAYLOAD_BYTES",
                                            });
                                        }
                                        match col_decoded[col_pos].checked_add(inline_len) {
                                            Some(next)
                                                if next <= PHASE2_PAYLOAD_WAVE_TARGET_BYTES =>
                                            {
                                                col_decoded[col_pos] = next;
                                            }
                                            _ => {
                                                fallback_multi = true;
                                                break 'outer;
                                            }
                                        }
                                        continue;
                                    }
                                    FLAT_REF_CHUNKS => {
                                        let (ps, cs) = refs.chunk_refs(item_idx);
                                        for (&pidx, &cid) in ps.iter().zip(cs.iter()) {
                                            let (clen, fid, flen, slot) = if pidx
                                                == L0_LOCAL_PACK_IDX
                                            {
                                                let l0 = l0_local.ok_or(FormatError::Corrupt {
                                                    reason: "missing L0 local payload region",
                                                })?;
                                                let loc = l0.chunks.get(cid as usize).ok_or(
                                                    FormatError::Corrupt {
                                                        reason: "L0 chunk_id out of bounds",
                                                    },
                                                )?;
                                                let &(_, _, f_raw) = l0
                                                    .frames
                                                    .get(loc.frame_id as usize)
                                                    .ok_or(FormatError::Corrupt {
                                                        reason: "L0 frame_id out of bounds",
                                                    })?;
                                                col_row_len = col_row_len
                                                    .checked_add(loc.raw_len as usize)
                                                    .ok_or(FormatError::BoundsExceeded {
                                                        reason: "row payload byte size overflow",
                                                    })?;
                                                if col_row_len > MAX_ROW_PAYLOAD_BYTES {
                                                    return Err(FormatError::BoundsExceeded {
                                                        reason: "reconstructed row payload exceeds MAX_ROW_PAYLOAD_BYTES",
                                                    });
                                                }
                                                let slot = match l0_slot.as_mut() {
                                                    Some(s) => s,
                                                    None => {
                                                        let Some(new_slot) =
                                                            PackBitsetSlot::try_new(
                                                                l0.chunks.len(),
                                                                l0.frames.len(),
                                                                &mut total_bitset_bytes,
                                                                max_bitset_ids,
                                                                max_total_bitset_bytes,
                                                            )
                                                        else {
                                                            fallback_multi = true;
                                                            break 'outer;
                                                        };
                                                        l0_slot.insert(new_slot)
                                                    }
                                                };
                                                (
                                                    loc.raw_len as usize,
                                                    loc.frame_id,
                                                    f_raw as usize,
                                                    slot,
                                                )
                                            } else {
                                                let p_usize = pidx as usize;
                                                if p_usize >= num_packs {
                                                    return Err(FormatError::Corrupt {
                                                        reason: "payload ref pack_idx out of bounds",
                                                    });
                                                }
                                                let pack = match pack_cache[p_usize].as_ref() {
                                                    Some(p) => p,
                                                    None => {
                                                        let pack_id =
                                                            self.meta.schema_meta.pack_ids[p_usize];
                                                        let resolved =
                                                            self.resolve_pack(pack_id)?;
                                                        pack_cache[p_usize].insert(resolved)
                                                    }
                                                };
                                                let toc = pack.toc();
                                                let loc = toc.chunks.get(cid as usize).ok_or(
                                                    FormatError::Corrupt {
                                                        reason: "chunk_id out of bounds",
                                                    },
                                                )?;
                                                let f_entry = toc
                                                    .frames
                                                    .get(loc.frame_id as usize)
                                                    .ok_or(FormatError::Corrupt {
                                                        reason: "frame_id out of bounds",
                                                    })?;
                                                col_row_len = col_row_len
                                                    .checked_add(loc.raw_len as usize)
                                                    .ok_or(FormatError::BoundsExceeded {
                                                        reason: "row payload byte size overflow",
                                                    })?;
                                                if col_row_len > MAX_ROW_PAYLOAD_BYTES {
                                                    return Err(FormatError::BoundsExceeded {
                                                        reason: "reconstructed row payload exceeds MAX_ROW_PAYLOAD_BYTES",
                                                    });
                                                }
                                                let slot = match ext_slots[p_usize].as_mut() {
                                                    Some(s) => s,
                                                    None => {
                                                        let Some(new_slot) =
                                                            PackBitsetSlot::try_new(
                                                                toc.chunks.len(),
                                                                toc.frames.len(),
                                                                &mut total_bitset_bytes,
                                                                max_bitset_ids,
                                                                max_total_bitset_bytes,
                                                            )
                                                        else {
                                                            fallback_multi = true;
                                                            break 'outer;
                                                        };
                                                        ext_slots[p_usize].insert(new_slot)
                                                    }
                                                };
                                                (
                                                    loc.raw_len as usize,
                                                    loc.frame_id,
                                                    f_entry.raw_len as usize,
                                                    slot,
                                                )
                                            };
                                            if slot.mark_chunk(cid)? {
                                                match total_chunk_bytes.checked_add(clen) {
                                                    Some(next)
                                                        if next
                                                            <= PHASE2_PAYLOAD_WAVE_TARGET_BYTES =>
                                                    {
                                                        total_chunk_bytes = next;
                                                    }
                                                    _ => {
                                                        fallback_multi = true;
                                                        break 'outer;
                                                    }
                                                }
                                            }
                                            if slot.mark_frame(fid)? {
                                                match total_frame_bytes.checked_add(flen) {
                                                    Some(next)
                                                        if next
                                                            <= PHASE2_PAYLOAD_WAVE_TARGET_BYTES =>
                                                    {
                                                        total_frame_bytes = next;
                                                    }
                                                    _ => {
                                                        fallback_multi = true;
                                                        break 'outer;
                                                    }
                                                }
                                            }
                                        }
                                    }
                                    _ => continue,
                                }
                            }
                            Some(DecodedPhase1::SelectedPayloadRefs(selected)) => {
                                let cur = &mut sel_cursors[col_pos];
                                while *cur < selected.len() && selected[*cur].0 < item_idx {
                                    *cur += 1;
                                }
                                if *cur < selected.len() && selected[*cur].0 == item_idx {
                                    match &selected[*cur].1 {
                                        PayloadRefRow::Null => continue,
                                        PayloadRefRow::Inline(b) => {
                                            let inline_len = b.len();
                                            if inline_len > MAX_ROW_PAYLOAD_BYTES {
                                                return Err(FormatError::BoundsExceeded {
                                                    reason: "reconstructed row payload exceeds MAX_ROW_PAYLOAD_BYTES",
                                                });
                                            }
                                            match col_decoded[col_pos].checked_add(inline_len) {
                                                Some(next)
                                                    if next <= PHASE2_PAYLOAD_WAVE_TARGET_BYTES =>
                                                {
                                                    col_decoded[col_pos] = next;
                                                }
                                                _ => {
                                                    fallback_multi = true;
                                                    break 'outer;
                                                }
                                            }
                                            continue;
                                        }
                                        PayloadRefRow::Chunks(chunks) => {
                                            for &(pidx, cid) in chunks {
                                                let (clen, fid, flen, slot) = if pidx
                                                    == L0_LOCAL_PACK_IDX
                                                {
                                                    let l0 =
                                                            l0_local.ok_or(FormatError::Corrupt {
                                                                reason: "missing L0 local payload region",
                                                            })?;
                                                    let loc = l0.chunks.get(cid as usize).ok_or(
                                                        FormatError::Corrupt {
                                                            reason: "L0 chunk_id out of bounds",
                                                        },
                                                    )?;
                                                    let &(_, _, f_raw) = l0
                                                        .frames
                                                        .get(loc.frame_id as usize)
                                                        .ok_or(FormatError::Corrupt {
                                                            reason: "L0 frame_id out of bounds",
                                                        })?;
                                                    col_row_len = col_row_len
                                                            .checked_add(loc.raw_len as usize)
                                                            .ok_or(FormatError::BoundsExceeded {
                                                                reason: "row payload byte size overflow",
                                                            })?;
                                                    if col_row_len > MAX_ROW_PAYLOAD_BYTES {
                                                        return Err(FormatError::BoundsExceeded {
                                                            reason: "reconstructed row payload exceeds MAX_ROW_PAYLOAD_BYTES",
                                                        });
                                                    }
                                                    let slot = match l0_slot.as_mut() {
                                                        Some(s) => s,
                                                        None => {
                                                            let Some(new_slot) =
                                                                PackBitsetSlot::try_new(
                                                                    l0.chunks.len(),
                                                                    l0.frames.len(),
                                                                    &mut total_bitset_bytes,
                                                                    max_bitset_ids,
                                                                    max_total_bitset_bytes,
                                                                )
                                                            else {
                                                                fallback_multi = true;
                                                                break 'outer;
                                                            };
                                                            l0_slot.insert(new_slot)
                                                        }
                                                    };
                                                    (
                                                        loc.raw_len as usize,
                                                        loc.frame_id,
                                                        f_raw as usize,
                                                        slot,
                                                    )
                                                } else {
                                                    let p_usize = pidx as usize;
                                                    if p_usize >= num_packs {
                                                        return Err(FormatError::Corrupt {
                                                            reason: "payload ref pack_idx out of bounds",
                                                        });
                                                    }
                                                    let pack = match pack_cache[p_usize].as_ref() {
                                                        Some(p) => p,
                                                        None => {
                                                            let pack_id =
                                                                self.meta.schema_meta.pack_ids
                                                                    [p_usize];
                                                            let resolved =
                                                                self.resolve_pack(pack_id)?;
                                                            pack_cache[p_usize].insert(resolved)
                                                        }
                                                    };
                                                    let toc = pack.toc();
                                                    let loc = toc.chunks.get(cid as usize).ok_or(
                                                        FormatError::Corrupt {
                                                            reason: "chunk_id out of bounds",
                                                        },
                                                    )?;
                                                    let f_entry = toc
                                                        .frames
                                                        .get(loc.frame_id as usize)
                                                        .ok_or(FormatError::Corrupt {
                                                            reason: "frame_id out of bounds",
                                                        })?;
                                                    col_row_len = col_row_len
                                                            .checked_add(loc.raw_len as usize)
                                                            .ok_or(FormatError::BoundsExceeded {
                                                                reason: "row payload byte size overflow",
                                                            })?;
                                                    if col_row_len > MAX_ROW_PAYLOAD_BYTES {
                                                        return Err(FormatError::BoundsExceeded {
                                                            reason: "reconstructed row payload exceeds MAX_ROW_PAYLOAD_BYTES",
                                                        });
                                                    }
                                                    let slot = match ext_slots[p_usize].as_mut() {
                                                        Some(s) => s,
                                                        None => {
                                                            let Some(new_slot) =
                                                                PackBitsetSlot::try_new(
                                                                    toc.chunks.len(),
                                                                    toc.frames.len(),
                                                                    &mut total_bitset_bytes,
                                                                    max_bitset_ids,
                                                                    max_total_bitset_bytes,
                                                                )
                                                            else {
                                                                fallback_multi = true;
                                                                break 'outer;
                                                            };
                                                            ext_slots[p_usize].insert(new_slot)
                                                        }
                                                    };
                                                    (
                                                        loc.raw_len as usize,
                                                        loc.frame_id,
                                                        f_entry.raw_len as usize,
                                                        slot,
                                                    )
                                                };
                                                if slot.mark_chunk(cid)? {
                                                    match total_chunk_bytes.checked_add(clen) {
                                                        Some(next)
                                                            if next
                                                                <= PHASE2_PAYLOAD_WAVE_TARGET_BYTES =>
                                                        {
                                                            total_chunk_bytes = next;
                                                        }
                                                        _ => {
                                                            fallback_multi = true;
                                                            break 'outer;
                                                        }
                                                    }
                                                }
                                                if slot.mark_frame(fid)? {
                                                    match total_frame_bytes.checked_add(flen) {
                                                        Some(next)
                                                            if next
                                                                <= PHASE2_PAYLOAD_WAVE_TARGET_BYTES =>
                                                        {
                                                            total_frame_bytes = next;
                                                        }
                                                        _ => {
                                                            fallback_multi = true;
                                                            break 'outer;
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    }
                                } else {
                                    continue;
                                }
                            }
                            _ => continue,
                        }

                        match col_decoded[col_pos].checked_add(col_row_len) {
                            Some(next) if next <= PHASE2_PAYLOAD_WAVE_TARGET_BYTES => {
                                col_decoded[col_pos] = next;
                            }
                            _ => {
                                fallback_multi = true;
                                break 'outer;
                            }
                        }
                    }
                }
            }
        }

        if fallback_multi {
            return Ok(PayloadWavePlan::MultiWave(self.split_payload_waves_multi(
                rg_idx,
                active_mbs,
                proj_payload_cols,
                l0_local.map(L0PayloadSource::Full),
                read_block,
            )?));
        }
        if !has_active_rows {
            return Ok(PayloadWavePlan::MultiWave(Vec::new()));
        }

        let mut by_pack: Vec<(u16, Vec<u32>)> = Vec::new();
        for (p_usize, slot_opt) in ext_slots.into_iter().enumerate() {
            if let Some(mut slot) = slot_opt
                && !slot.unique_cids.is_empty()
            {
                slot.unique_cids.sort_unstable();
                by_pack.push((p_usize as u16, slot.unique_cids));
            }
        }
        if let Some(mut slot) = l0_slot
            && !slot.unique_cids.is_empty()
        {
            slot.unique_cids.sort_unstable();
            by_pack.push((L0_LOCAL_PACK_IDX, slot.unique_cids));
        }

        Ok(PayloadWavePlan::SingleWave {
            by_pack,
            col_decoded,
        })
    }

    #[allow(clippy::type_complexity)]
    pub(crate) fn split_payload_waves_multi(
        &self,
        rg_idx: usize,
        active_mbs: &[ActiveMiniBlock],
        proj_payload_cols: &[usize],
        l0_local: Option<L0PayloadSource<'_>>,
        read_block: &BlockCacheReader,
    ) -> Result<Vec<Vec<(usize, Bitmap)>>, FormatError> {
        let anc_maps = load_payload_col_ancestors(
            &self.meta,
            rg_idx,
            active_mbs,
            proj_payload_cols,
            read_block,
        )?;
        let mut pack_cache: HashMap<u16, Arc<ChunkPackReader>> = HashMap::new();
        let mut resolve_chunk_and_frame = |pidx: u16,
                                           cid: u32|
         -> Result<(usize, u32, usize), FormatError> {
            if pidx == L0_LOCAL_PACK_IDX {
                let l0 = l0_local.ok_or(FormatError::Corrupt {
                    reason: "missing L0 local payload region",
                })?;
                let loc = l0.chunks().get(cid as usize).ok_or(FormatError::Corrupt {
                    reason: "L0 chunk_id out of bounds",
                })?;
                let &(_, _, f_raw) =
                    l0.frames()
                        .get(loc.frame_id as usize)
                        .ok_or(FormatError::Corrupt {
                            reason: "L0 frame_id out of bounds",
                        })?;
                Ok((loc.raw_len as usize, loc.frame_id, f_raw as usize))
            } else {
                let pack = match pack_cache.entry(pidx) {
                    std::collections::hash_map::Entry::Occupied(o) => Arc::clone(o.get()),
                    std::collections::hash_map::Entry::Vacant(v) => {
                        let pack_id = *self.meta.schema_meta.pack_ids.get(pidx as usize).ok_or(
                            FormatError::Corrupt {
                                reason: "payload ref pack_idx out of bounds",
                            },
                        )?;
                        let resolved = self.resolve_pack(pack_id)?;
                        v.insert(Arc::clone(&resolved));
                        resolved
                    }
                };
                let toc = pack.toc();
                let loc = toc.chunks.get(cid as usize).ok_or(FormatError::Corrupt {
                    reason: "chunk_id out of bounds",
                })?;
                let f_raw = toc
                    .frames
                    .get(loc.frame_id as usize)
                    .ok_or(FormatError::Corrupt {
                        reason: "frame_id out of bounds",
                    })?
                    .raw_len as usize;
                Ok((loc.raw_len as usize, loc.frame_id, f_raw))
            }
        };

        let num_pcols = proj_payload_cols.len();
        let mut waves: Vec<Vec<(usize, Bitmap)>> = Vec::new();
        let mut cur_wave: Vec<(usize, Bitmap)> = Vec::new();
        let mut wave_seen_chunks: HashSet<(u16, u32)> = HashSet::new();
        let mut wave_seen_frames: HashSet<(u16, u32)> = HashSet::new();
        let mut wave_chunk_bytes = 0usize;
        let mut wave_frame_bytes = 0usize;
        let mut wave_col_decoded = vec![0usize; num_pcols];

        let mut row_col_bytes = vec![0usize; num_pcols];
        let mut sel_cursors = vec![0usize; num_pcols];
        let mut row_chunks: Vec<(u16, u32, usize, u32, usize)> = Vec::new();
        let mut row_unique_chunks: HashSet<(u16, u32)> = HashSet::new();
        let mut row_unique_frames: HashSet<(u16, u32)> = HashSet::new();
        let mut seen_new_chunks: HashSet<(u16, u32)> = HashSet::new();
        let mut seen_new_frames: HashSet<(u16, u32)> = HashSet::new();

        for (pos, (_, mask, decoded_p1)) in active_mbs.iter().enumerate() {
            let mb_row_count = mask.len();
            sel_cursors.fill(0);
            for r in mask.iter_ones() {
                row_col_bytes.fill(0);
                row_chunks.clear();
                row_unique_chunks.clear();
                row_unique_frames.clear();
                let mut row_unique_chunk_bytes = 0usize;
                let mut row_unique_frame_bytes = 0usize;

                for (col_pos, &cidx) in proj_payload_cols.iter().enumerate() {
                    let anc_opt = anc_maps.get(pos).and_then(|row| row[col_pos].as_deref());
                    let item_range = item_range_for_top_row(anc_opt, r);
                    let mut top_row_bytes = 0usize;
                    for item_idx in item_range {
                        if let Some(anc) = anc_opt
                            && anc.item_active.as_ref().is_some_and(|a| !a.get(item_idx))
                        {
                            continue;
                        }
                        let mut item_len = 0usize;
                        match decoded_p1.get(&cidx) {
                            Some(DecodedPhase1::FlatPayloadRefs(refs)) => {
                                match refs.row_kind(item_idx) {
                                    FLAT_REF_INLINE => {
                                        item_len = refs.inline_bytes(item_idx).len();
                                        if item_len > MAX_ROW_PAYLOAD_BYTES {
                                            return Err(FormatError::BoundsExceeded {
                                                reason: "reconstructed row payload exceeds MAX_ROW_PAYLOAD_BYTES",
                                            });
                                        }
                                    }
                                    FLAT_REF_CHUNKS => {
                                        let (ps, cs) = refs.chunk_refs(item_idx);
                                        for (&pidx, &cid) in ps.iter().zip(cs.iter()) {
                                            let (clen, fid, flen) =
                                                resolve_chunk_and_frame(pidx, cid)?;
                                            item_len = item_len.checked_add(clen).ok_or(
                                                FormatError::BoundsExceeded {
                                                    reason: "row payload byte size overflow",
                                                },
                                            )?;
                                            if item_len > MAX_ROW_PAYLOAD_BYTES {
                                                return Err(FormatError::BoundsExceeded {
                                                    reason: "reconstructed row payload exceeds MAX_ROW_PAYLOAD_BYTES",
                                                });
                                            }
                                            if row_unique_chunks.insert((pidx, cid)) {
                                                row_unique_chunk_bytes = row_unique_chunk_bytes
                                                    .checked_add(clen)
                                                    .ok_or(FormatError::BoundsExceeded {
                                                        reason: "row chunk decoded bytes overflow",
                                                    })?;
                                                if row_unique_chunk_bytes > MAX_BATCH_DECODED_BYTES
                                                {
                                                    return Err(FormatError::BoundsExceeded {
                                                        reason: "single row chunk bytes exceed MAX_BATCH_DECODED_BYTES",
                                                    });
                                                }
                                            }
                                            if row_unique_frames.insert((pidx, fid)) {
                                                row_unique_frame_bytes = row_unique_frame_bytes
                                                    .checked_add(flen)
                                                    .ok_or(FormatError::BoundsExceeded {
                                                        reason: "row frame decoded bytes overflow",
                                                    })?;
                                                if row_unique_frame_bytes > MAX_BATCH_DECODED_BYTES
                                                {
                                                    return Err(FormatError::BoundsExceeded {
                                                        reason: "single row frame bytes exceed MAX_BATCH_DECODED_BYTES",
                                                    });
                                                }
                                            }
                                            row_chunks.push((pidx, cid, clen, fid, flen));
                                        }
                                    }
                                    _ => {}
                                }
                            }
                            Some(DecodedPhase1::SelectedPayloadRefs(selected)) => {
                                let cur = &mut sel_cursors[col_pos];
                                while *cur < selected.len() && selected[*cur].0 < item_idx {
                                    *cur += 1;
                                }
                                if *cur < selected.len() && selected[*cur].0 == item_idx {
                                    match &selected[*cur].1 {
                                        PayloadRefRow::Null => {}
                                        PayloadRefRow::Inline(b) => {
                                            item_len = b.len();
                                            if item_len > MAX_ROW_PAYLOAD_BYTES {
                                                return Err(FormatError::BoundsExceeded {
                                                    reason: "reconstructed row payload exceeds MAX_ROW_PAYLOAD_BYTES",
                                                });
                                            }
                                        }
                                        PayloadRefRow::Chunks(chunks) => {
                                            for &(pidx, cid) in chunks {
                                                let (clen, fid, flen) =
                                                    resolve_chunk_and_frame(pidx, cid)?;
                                                item_len = item_len.checked_add(clen).ok_or(
                                                    FormatError::BoundsExceeded {
                                                        reason: "row payload byte size overflow",
                                                    },
                                                )?;
                                                if item_len > MAX_ROW_PAYLOAD_BYTES {
                                                    return Err(FormatError::BoundsExceeded {
                                                        reason: "reconstructed row payload exceeds MAX_ROW_PAYLOAD_BYTES",
                                                    });
                                                }
                                                if row_unique_chunks.insert((pidx, cid)) {
                                                    row_unique_chunk_bytes = row_unique_chunk_bytes
                                                        .checked_add(clen)
                                                        .ok_or(FormatError::BoundsExceeded {
                                                            reason: "row chunk decoded bytes overflow",
                                                        })?;
                                                    if row_unique_chunk_bytes
                                                        > MAX_BATCH_DECODED_BYTES
                                                    {
                                                        return Err(FormatError::BoundsExceeded {
                                                            reason: "single row chunk bytes exceed MAX_BATCH_DECODED_BYTES",
                                                        });
                                                    }
                                                }
                                                if row_unique_frames.insert((pidx, fid)) {
                                                    row_unique_frame_bytes = row_unique_frame_bytes
                                                        .checked_add(flen)
                                                        .ok_or(FormatError::BoundsExceeded {
                                                            reason: "row frame decoded bytes overflow",
                                                        })?;
                                                    if row_unique_frame_bytes
                                                        > MAX_BATCH_DECODED_BYTES
                                                    {
                                                        return Err(FormatError::BoundsExceeded {
                                                            reason: "single row frame bytes exceed MAX_BATCH_DECODED_BYTES",
                                                        });
                                                    }
                                                }
                                                row_chunks.push((pidx, cid, clen, fid, flen));
                                            }
                                        }
                                    }
                                }
                            }
                            _ => {}
                        }
                        top_row_bytes = top_row_bytes.saturating_add(item_len);
                    }
                    row_col_bytes[col_pos] = top_row_bytes;
                }

                // Compute incremental bytes if added to `cur_wave`.
                let mut delta_chunk_bytes = 0usize;
                let mut delta_frame_bytes = 0usize;
                if !cur_wave.is_empty() {
                    seen_new_chunks.clear();
                    seen_new_frames.clear();
                    for &(pidx, cid, clen, fid, flen) in &row_chunks {
                        if !wave_seen_chunks.contains(&(pidx, cid))
                            && seen_new_chunks.insert((pidx, cid))
                        {
                            delta_chunk_bytes = delta_chunk_bytes.saturating_add(clen);
                        }
                        if !wave_seen_frames.contains(&(pidx, fid))
                            && seen_new_frames.insert((pidx, fid))
                        {
                            delta_frame_bytes = delta_frame_bytes.saturating_add(flen);
                        }
                    }
                    let exceeds_wave =
                        wave_chunk_bytes.saturating_add(delta_chunk_bytes)
                            > PHASE2_PAYLOAD_WAVE_TARGET_BYTES
                            || wave_frame_bytes.saturating_add(delta_frame_bytes)
                                > PHASE2_PAYLOAD_WAVE_TARGET_BYTES
                            || wave_col_decoded.iter().zip(row_col_bytes.iter()).any(
                                |(&w, &rb)| w.saturating_add(rb) > PHASE2_PAYLOAD_WAVE_TARGET_BYTES,
                            );
                    if exceeds_wave {
                        waves.push(std::mem::take(&mut cur_wave));
                        wave_seen_chunks.clear();
                        wave_seen_frames.clear();
                        wave_chunk_bytes = 0;
                        wave_frame_bytes = 0;
                        wave_col_decoded.fill(0);
                    }
                }

                for &(pidx, cid, clen, fid, flen) in &row_chunks {
                    if wave_seen_chunks.insert((pidx, cid)) {
                        wave_chunk_bytes = wave_chunk_bytes.saturating_add(clen);
                    }
                    if wave_seen_frames.insert((pidx, fid)) {
                        wave_frame_bytes = wave_frame_bytes.saturating_add(flen);
                    }
                }
                for (w, &rb) in wave_col_decoded.iter_mut().zip(row_col_bytes.iter()) {
                    *w = w.saturating_add(rb);
                }

                if cur_wave.last().is_some_and(|(p, _)| *p == pos) {
                    if let Some((_, sub_mask)) = cur_wave.last_mut() {
                        let _ = sub_mask.set(r, true);
                    }
                } else {
                    let mut sub_mask = Bitmap::new_zeroed(mb_row_count);
                    let _ = sub_mask.set(r, true);
                    cur_wave.push((pos, sub_mask));
                }
            }
        }
        if !cur_wave.is_empty() {
            waves.push(cur_wave);
        }
        Ok(waves)
    }

    #[allow(clippy::too_many_arguments)]
    fn resolve_and_materialize_single_mb_fused(
        &self,
        rg_idx: usize,
        mb_idx: usize,
        mask: Bitmap,
        mut decoded_p1: HashMap<usize, DecodedPhase1>,
        plan: &Arc<RgIoPlan>,
        proj_indices: &[usize],
        proj_payload_cols: &[usize],
        by_pack: Vec<(u16, Vec<u32>)>,
        col_decoded: &[usize],
        proj_schema: &Arc<FormatSchema>,
        map_proj_by_col: &Arc<HashMap<usize, MapReadMode>>,
        projected_structs: &Arc<HashMap<usize, ProjectedStructNode>>,
        l0_local: Option<Arc<ParsedL0Payload>>,
        pre_resolved: &HashMap<([u8; 16], u32), Bytes>,
        read_block: &BlockCacheReader,
        threads: usize,
        pack_mode: PackCoalesceMode,
    ) -> Result<DecodedBatch, FormatError> {
        struct PreparedExternalPack {
            pack_idx: u16,
            pack: Arc<ChunkPackReader>,
            dict: Option<Arc<PackDecoderDict>>,
        }

        enum Stage1Task {
            PackFrame {
                pack_slot: usize,
                fid: u32,
                raw: Bytes,
                cids: Vec<u32>,
            },
            L0Chunks {
                cids: Vec<u32>,
            },
            ShreddedSub {
                sub_pidx: usize,
                in_map_only: bool,
            },
            ShreddedResidual {
                cidx: usize,
                keys_only: bool,
            },
            IndepCol {
                cidx: usize,
            },
        }

        struct Stage1TaskItem {
            work_len: usize,
            task: Stage1Task,
        }

        enum Stage1Out {
            PackChunks(u16, Vec<(u32, Bytes)>),
            L0Chunks(Vec<(u32, Bytes)>),
            ShreddedSub(usize, DecodedSubCol),
            ShreddedResidual(usize, DecodedFlatColumn),
            IndepCol(usize, DecodedColumn),
        }

        struct Stage1Ctx {
            meta: Arc<CetraFileMeta>,
            prepared_packs: Vec<PreparedExternalPack>,
            l0_local: Option<Arc<ParsedL0Payload>>,
            block_reader: BlockCacheReader,
            mask: Arc<Bitmap>,
            plan: Arc<RgIoPlan>,
            map_proj: Arc<HashMap<usize, MapReadMode>>,
            projected_structs: Arc<HashMap<usize, ProjectedStructNode>>,
            empty_subs: HashMap<usize, DecodedSubCol>,
            pre_dicts: Arc<HashMap<usize, Arc<FileDict>>>,
            rg_idx: usize,
            mb_idx: usize,
            mb_row_count: usize,
        }

        enum StageBTask {
            PayloadCol {
                cidx: usize,
                refs: DecodedPhase1,
                est_bytes: usize,
            },
            ShreddedMap {
                cidx: usize,
                cached_p1: Option<DecodedPhase1>,
                pre_residual: Option<DecodedFlatColumn>,
                est_bytes: usize,
            },
            ShreddedStruct {
                cidx: usize,
                node: ProjectedStructNode,
                payload_p1: HashMap<usize, DecodedPhase1>,
                est_bytes: usize,
            },
        }

        #[allow(clippy::too_many_arguments)]
        fn run_stage_b_task_static(
            meta: &CetraFileMeta,
            rg_idx: usize,
            mb_idx: usize,
            mb_row_count: usize,
            mask: &Bitmap,
            plan: &RgIoPlan,
            map_proj_by_col: &HashMap<usize, MapReadMode>,
            projected_structs: &HashMap<usize, ProjectedStructNode>,
            decoded_subs: &HashMap<usize, DecodedSubCol>,
            pre_dicts: &HashMap<usize, Arc<FileDict>>,
            resolved_chunks: &ResolvedChunks,
            block_reader: &BlockCacheReader,
            task: StageBTask,
        ) -> Result<(usize, DecodedColumn), FormatError> {
            let fields = meta.schema_meta.schema.fields();
            match task {
                StageBTask::PayloadCol { cidx, refs, .. } => {
                    let dt = &fields[cidx].data_type;
                    let col = match refs {
                        DecodedPhase1::SelectedPayloadRefs(selected) => {
                            reconstruct_payload_column_selected(
                                mb_row_count,
                                &selected,
                                mask,
                                resolved_chunks,
                                dt,
                            )?
                        }
                        DecodedPhase1::FlatPayloadRefs(refs) => {
                            reconstruct_payload_column_from_flat(&refs, mask, resolved_chunks, dt)?
                        }
                        _ => {
                            return Err(FormatError::Corrupt {
                                reason: "missing pre-decoded payload refs in fused Phase 2",
                            });
                        }
                    };
                    Ok((cidx, col))
                }
                StageBTask::ShreddedStruct {
                    cidx,
                    node,
                    payload_p1,
                    ..
                } => {
                    let col = decode_shredded_struct_col_with_meta(
                        meta,
                        rg_idx,
                        mb_idx,
                        mb_row_count,
                        &node,
                        Some(mask),
                        DictSource::Pre(pre_dicts),
                        block_reader,
                        Some(resolved_chunks),
                        Some(&payload_p1),
                    )?;
                    Ok((cidx, col))
                }
                StageBTask::ShreddedMap {
                    cidx,
                    cached_p1,
                    pre_residual,
                    ..
                } => {
                    let col = if let Some(cached) = cached_p1 {
                        materialize_cached_p1_col_with_meta(
                            meta,
                            mb_row_count,
                            cidx,
                            &fields[cidx].data_type,
                            mask,
                            cached,
                            plan,
                            mb_idx,
                            map_proj_by_col,
                            decoded_subs,
                        )?
                    } else if let Some(sm) = meta
                        .schema_meta
                        .shredded_maps
                        .iter()
                        .find(|s| s.logical_col_idx as usize == cidx)
                    {
                        let keys_only =
                            matches!(map_proj_by_col.get(&cidx), Some(MapReadMode::KeysOnly));
                        let blk = &meta.rg_blocks(cidx, rg_idx)[mb_idx];
                        if keys_only && blk.encoding == Encoding::ConstNull {
                            return Ok((
                                cidx,
                                DecodedColumn::try_new_const(
                                    ScalarValue::Null(PhysicalType::map_utf8()),
                                    mb_row_count,
                                )?,
                            ));
                        }
                        let skip_residual = plan.phase2_map_fast_path.contains(&(mb_idx, cidx));
                        let residual_flat = if skip_residual {
                            None
                        } else if let Some(pre) = pre_residual {
                            Some(pre)
                        } else {
                            let raw = if blk.stored_len > 0 {
                                block_reader.read_block(blk)?
                            } else {
                                Cow::Borrowed(&[][..])
                            };
                            Some(if keys_only {
                                decode_shredded_residual_block_keys_only(&raw, blk, mask)?
                            } else {
                                decode_shredded_residual_block_selected(&raw, blk, mask)?
                            })
                        };
                        build_shredded_map_col_with_meta(
                            mb_row_count,
                            cidx,
                            sm,
                            skip_residual,
                            residual_flat.as_ref(),
                            mask,
                            map_proj_by_col,
                            decoded_subs,
                        )?
                    } else {
                        decode_uncached_p2_non_payload_col_with_meta(
                            meta,
                            rg_idx,
                            mb_idx,
                            mb_row_count,
                            cidx,
                            mask,
                            plan,
                            map_proj_by_col,
                            projected_structs,
                            decoded_subs,
                            DictSource::Pre(pre_dicts),
                            block_reader,
                            Some(resolved_chunks),
                            None,
                        )?
                    };
                    Ok((cidx, col))
                }
            }
        }

        let mask = Arc::new(mask);
        let mut prepared_packs: Vec<PreparedExternalPack> = Vec::new();
        let mut pre_resolved_by_pack: Vec<(u16, Vec<(u32, Bytes)>)> = Vec::new();
        let mut pending_ext_fetches: Vec<(u16, Arc<ChunkPackReader>, Vec<u32>)> = Vec::new();
        let mut stage1_tasks: Vec<Stage1TaskItem> = Vec::new();
        let mut stage1_work_bytes = 0usize;
        let mut total_chunk_bytes = 0usize;
        let mut total_frame_bytes = 0usize;

        // 1. Validate cumulative chunk/frame budgets across all packs (L0 + external) in
        //    deterministic ascending `pack_idx` order before issuing any external pack frame I/O.
        for (pidx, cids) in by_pack {
            if cids.is_empty() {
                continue;
            }
            if pidx == L0_LOCAL_PACK_IDX {
                let l0 = l0_local.as_deref().ok_or(FormatError::Corrupt {
                    reason: "missing L0 local payload region",
                })?;
                l0.check_chunks_budget(&cids, &mut total_chunk_bytes, &mut total_frame_bytes)?;
                let work_len = l0.compressed_frame_bytes_for_chunks(&cids);
                stage1_work_bytes = stage1_work_bytes.saturating_add(work_len);
                stage1_tasks.push(Stage1TaskItem {
                    work_len,
                    task: Stage1Task::L0Chunks { cids },
                });
            } else {
                let pack_id = *self.meta.schema_meta.pack_ids.get(pidx as usize).ok_or(
                    FormatError::Corrupt {
                        reason: "payload ref pack_idx out of bounds",
                    },
                )?;
                let pack = self.resolve_pack(pack_id)?;
                pack.check_chunks_budget(&cids, &mut total_chunk_bytes, &mut total_frame_bytes)?;

                let missing_cids = if pre_resolved.is_empty() {
                    cids
                } else {
                    let mut hits = Vec::new();
                    let mut missing = Vec::new();
                    for cid in cids {
                        if let Some(cached) = pre_resolved.get(&(pack_id, cid)) {
                            hits.push((cid, cached.clone()));
                        } else {
                            missing.push(cid);
                        }
                    }
                    if !hits.is_empty() {
                        pre_resolved_by_pack.push((pidx, hits));
                    }
                    missing
                };

                if !missing_cids.is_empty() {
                    pending_ext_fetches.push((pidx, pack, missing_cids));
                }
            }
        }

        let mut compressed_pack_frames = 0usize;
        for (pidx, pack, missing_cids) in pending_ext_fetches {
            let (frame_groups, frame_bytes_list, dict) =
                pack.prepare_and_fetch_frames_with_mode(&missing_cids, pack_mode)?;
            let pack_slot = prepared_packs.len();
            for ((fid, fcids), raw) in frame_groups.into_iter().zip(frame_bytes_list) {
                let entry = &pack.toc().frames[fid as usize];
                if entry.codec != Codec::None {
                    compressed_pack_frames += 1;
                }
                let (unweighted_bytes, work_len) =
                    pack_frame_work_bytes(entry.codec, entry.raw_len);
                stage1_work_bytes = stage1_work_bytes.saturating_add(unweighted_bytes);
                stage1_tasks.push(Stage1TaskItem {
                    work_len,
                    task: Stage1Task::PackFrame {
                        pack_slot,
                        fid,
                        raw,
                        cids: fcids,
                    },
                });
            }
            prepared_packs.push(PreparedExternalPack {
                pack_idx: pidx,
                pack,
                dict,
            });
        }

        // 2. Extract P1-cached shredded sub-columns first, then enqueue uncached sub-columns.
        let fields = self.meta.schema_meta.schema.fields();
        let mb_row_count = self.meta.rg_blocks(0, rg_idx)[mb_idx].row_count as usize;
        let mut decoded_subs: HashMap<usize, DecodedSubCol> = HashMap::new();
        let mut uncached_subs: Vec<(usize, bool)> = Vec::new();
        for &cidx in proj_indices {
            if fields[cidx].data_type.is_map_utf8()
                && let Some(sm) = self
                    .meta
                    .schema_meta
                    .shredded_maps
                    .iter()
                    .find(|s| s.logical_col_idx as usize == cidx)
            {
                let mode = map_proj_by_col.get(&cidx).unwrap_or(&MapReadMode::Full);
                match mode {
                    MapReadMode::KeysOnly => {
                        let res_blk = &self.meta.rg_blocks(cidx, rg_idx)[mb_idx];
                        if res_blk.encoding == Encoding::ConstNull {
                            continue;
                        }
                        for ke in &sm.keys {
                            let sub_pidx = ke.sub_col_idx as usize;
                            if decoded_subs.contains_key(&sub_pidx)
                                || uncached_subs.iter().any(|&(p, _)| p == sub_pidx)
                            {
                                continue;
                            }
                            let sblk = &self.meta.rg_blocks(sub_pidx, rg_idx)[mb_idx];
                            if sblk.null_count == 0 {
                                decoded_subs.insert(
                                    sub_pidx,
                                    DecodedSubCol::InMapOnly(Bitmap::new_ones(mb_row_count)),
                                );
                            } else if sblk.null_count == sblk.row_count {
                                decoded_subs.insert(
                                    sub_pidx,
                                    DecodedSubCol::InMapOnly(Bitmap::new_zeroed(mb_row_count)),
                                );
                            } else if let Some(DecodedPhase1::ShreddedSub(sub)) =
                                decoded_p1.remove(&sub_pidx)
                            {
                                decoded_subs.insert(sub_pidx, DecodedSubCol::Full(sub));
                            } else {
                                uncached_subs.push((sub_pidx, true));
                            }
                        }
                    }
                    MapReadMode::Keys(req_keys) => {
                        for ke in &sm.keys {
                            if !req_keys.iter().any(|rk| rk == &ke.key) {
                                continue;
                            }
                            let sub_pidx = ke.sub_col_idx as usize;
                            if decoded_subs.contains_key(&sub_pidx)
                                || uncached_subs.iter().any(|&(p, _)| p == sub_pidx)
                            {
                                continue;
                            }
                            if let Some(DecodedPhase1::ShreddedSub(sub)) =
                                decoded_p1.remove(&sub_pidx)
                            {
                                decoded_subs.insert(sub_pidx, DecodedSubCol::Full(sub));
                            } else {
                                uncached_subs.push((sub_pidx, false));
                            }
                        }
                    }
                    MapReadMode::Full => {
                        for ke in &sm.keys {
                            let sub_pidx = ke.sub_col_idx as usize;
                            if decoded_subs.contains_key(&sub_pidx)
                                || uncached_subs.iter().any(|&(p, _)| p == sub_pidx)
                            {
                                continue;
                            }
                            if let Some(DecodedPhase1::ShreddedSub(sub)) =
                                decoded_p1.remove(&sub_pidx)
                            {
                                decoded_subs.insert(sub_pidx, DecodedSubCol::Full(sub));
                            } else {
                                uncached_subs.push((sub_pidx, false));
                            }
                        }
                    }
                }
            }
        }
        for (sub_pidx, in_map_only) in uncached_subs {
            let work_len = self.meta.rg_blocks(sub_pidx, rg_idx)[mb_idx].raw_len as usize;
            stage1_work_bytes = stage1_work_bytes.saturating_add(work_len);
            stage1_tasks.push(Stage1TaskItem {
                work_len,
                task: Stage1Task::ShreddedSub {
                    sub_pidx,
                    in_map_only,
                },
            });
        }

        // 3. Pre-populate cached FileDicts on main thread and enqueue deduplicated independent
        //    non-payload columns (including shredded structs with NO ExternalPayload leaves) plus
        //    non-skipped shredded MapUtf8 residuals (whose merge runs in Stage B).
        let mut seen_indep: HashSet<usize> = HashSet::new();
        let mut seen_shredded_res: HashSet<usize> = HashSet::new();
        for &cidx in proj_indices {
            let cd = &self.meta.col_dir[cidx];
            if cd.locality_group == LocalityGroup::ExternalPayload {
                continue;
            }
            if let Some(node) = projected_structs.get(&cidx) {
                if node.has_payload_leaf(&self.meta) {
                    continue;
                }
                if !seen_indep.insert(cidx) {
                    continue;
                }
                let work_len = node.sum_raw_len(&self.meta, rg_idx, mb_idx);
                stage1_work_bytes = stage1_work_bytes.saturating_add(work_len);
                stage1_tasks.push(Stage1TaskItem {
                    work_len,
                    task: Stage1Task::IndepCol { cidx },
                });
                continue;
            }
            if matches!(
                decoded_p1.get(&cidx),
                Some(d) if !matches!(d, DecodedPhase1::OuterNulls(_))
            ) {
                continue;
            }
            let is_shredded_map = fields[cidx].data_type.is_map_utf8()
                && self
                    .meta
                    .schema_meta
                    .shredded_maps
                    .iter()
                    .any(|s| s.logical_col_idx as usize == cidx);
            if is_shredded_map {
                if seen_shredded_res.insert(cidx) {
                    let keys_only =
                        matches!(map_proj_by_col.get(&cidx), Some(MapReadMode::KeysOnly));
                    let skip_residual = plan.phase2_map_fast_path.contains(&(mb_idx, cidx));
                    let blk = &self.meta.rg_blocks(cidx, rg_idx)[mb_idx];
                    if !skip_residual
                        && !(keys_only && blk.encoding == Encoding::ConstNull)
                        && blk.stored_len > 0
                    {
                        let work_len = blk.raw_len as usize;
                        stage1_work_bytes = stage1_work_bytes.saturating_add(work_len);
                        stage1_tasks.push(Stage1TaskItem {
                            work_len,
                            task: Stage1Task::ShreddedResidual { cidx, keys_only },
                        });
                    }
                }
                continue;
            }
            if !seen_indep.insert(cidx) {
                continue;
            }
            let work_len = self.meta.rg_blocks(cidx, rg_idx)[mb_idx].raw_len as usize;
            stage1_work_bytes = stage1_work_bytes.saturating_add(work_len);
            stage1_tasks.push(Stage1TaskItem {
                work_len,
                task: Stage1Task::IndepCol { cidx },
            });
        }

        // 4. LPT-schedule Stage 1 so the largest blocks/frames start first at t=0, using the
        //    persistent WorkerPool when `stage1_tasks.len() >= 2 && stage1_workers > 1`.
        stage1_tasks.sort_unstable_by_key(|a| std::cmp::Reverse(a.work_len));
        let stage1_workers = if mask.count_ones() <= 16 && stage1_work_bytes < 4 * 1024 * 1024 {
            threads.min(compressed_pack_frames.saturating_add(2))
        } else if stage1_tasks.len() >= 16 {
            threads
        } else {
            effective_read_threads(stage1_work_bytes, threads)
        };
        let effective_stage1_workers = if stage1_tasks.len() >= 2 && stage1_workers > 1 {
            stage1_workers
        } else {
            1
        };
        let pre_dicts = self.preload_proj_dicts(plan.all_phys_cols());
        let stage1_ctx = Stage1Ctx {
            meta: Arc::clone(&self.meta),
            prepared_packs,
            l0_local,
            block_reader: read_block.clone(),
            mask: Arc::clone(&mask),
            plan: Arc::clone(plan),
            map_proj: Arc::clone(map_proj_by_col),
            projected_structs: Arc::clone(projected_structs),
            empty_subs: HashMap::new(),
            pre_dicts: Arc::clone(&pre_dicts),
            rg_idx,
            mb_idx,
            mb_row_count,
        };
        let stage1_outputs = parallel_map_in_order_static_with_ctx(
            stage1_ctx,
            stage1_tasks,
            effective_stage1_workers,
            |ctx, worker| {
                worker.run_with_init(
                    || Ok(PackFrameDecompressor::new()),
                    |dict_decomp, item| match item.task {
                        Stage1Task::PackFrame {
                            pack_slot,
                            fid,
                            raw,
                            cids,
                        } => {
                            let prep = &ctx.prepared_packs[pack_slot];
                            let pairs = prep.pack.decompress_frame_chunks_as_bytes(
                                fid,
                                &raw,
                                &cids,
                                prep.dict.as_deref(),
                                dict_decomp,
                            )?;
                            Ok(Stage1Out::PackChunks(prep.pack_idx, pairs))
                        }
                        Stage1Task::L0Chunks { cids } => {
                            let l0 = ctx.l0_local.as_deref().ok_or(FormatError::Corrupt {
                                reason: "missing L0 local payload region",
                            })?;
                            let pairs = l0.read_chunks_vec(&cids)?;
                            Ok(Stage1Out::L0Chunks(pairs))
                        }
                        Stage1Task::ShreddedSub {
                            sub_pidx,
                            in_map_only,
                        } => {
                            let blk = &ctx.meta.rg_blocks(sub_pidx, ctx.rg_idx)[ctx.mb_idx];
                            let raw = ctx.block_reader.read_block(blk)?;
                            let sub = if in_map_only {
                                DecodedSubCol::InMapOnly(decode_shredded_subcol_in_map_only(
                                    &raw,
                                    ctx.mb_row_count,
                                )?)
                            } else {
                                DecodedSubCol::Full(decode_shredded_subcol_selected(
                                    &raw,
                                    ctx.mb_row_count,
                                    &ctx.mask,
                                )?)
                            };
                            Ok(Stage1Out::ShreddedSub(sub_pidx, sub))
                        }
                        Stage1Task::ShreddedResidual { cidx, keys_only } => {
                            let blk = &ctx.meta.rg_blocks(cidx, ctx.rg_idx)[ctx.mb_idx];
                            let raw = ctx.block_reader.read_block(blk)?;
                            let res = if keys_only {
                                decode_shredded_residual_block_keys_only(&raw, blk, &ctx.mask)?
                            } else {
                                decode_shredded_residual_block_selected(&raw, blk, &ctx.mask)?
                            };
                            Ok(Stage1Out::ShreddedResidual(cidx, res))
                        }
                        Stage1Task::IndepCol { cidx } => {
                            let col = decode_uncached_p2_non_payload_col_with_meta(
                                &ctx.meta,
                                ctx.rg_idx,
                                ctx.mb_idx,
                                ctx.mb_row_count,
                                cidx,
                                &ctx.mask,
                                &ctx.plan,
                                &ctx.map_proj,
                                &ctx.projected_structs,
                                &ctx.empty_subs,
                                DictSource::Pre(&ctx.pre_dicts),
                                &ctx.block_reader,
                                None,
                                None,
                            )?;
                            Ok(Stage1Out::IndepCol(cidx, col))
                        }
                    },
                )
            },
        )?;

        let mut chunk_groups = pre_resolved_by_pack;
        let mut stage1_cols: HashMap<usize, DecodedColumn> = HashMap::new();
        let mut decoded_residuals: HashMap<usize, DecodedFlatColumn> = HashMap::new();
        for out in stage1_outputs {
            match out {
                Stage1Out::PackChunks(pidx, pairs) => chunk_groups.push((pidx, pairs)),
                Stage1Out::L0Chunks(pairs) => chunk_groups.push((L0_LOCAL_PACK_IDX, pairs)),
                Stage1Out::ShreddedSub(sub_pidx, sub) => {
                    decoded_subs.insert(sub_pidx, sub);
                }
                Stage1Out::ShreddedResidual(cidx, res) => {
                    decoded_residuals.insert(cidx, res);
                }
                Stage1Out::IndepCol(cidx, col) => {
                    stage1_cols.insert(cidx, col);
                }
            }
        }
        let resolved_chunks = ResolvedChunks::from_pack_entries(chunk_groups);
        let decoded_subs = Arc::new(decoded_subs);

        // 5. Smart Parallel Stage B: reconstruct `ExternalPayload` cols, payload-bearing shredded
        //    struct cols, and shredded `MapUtf8` cols.
        let mut seen_stage_b: HashSet<usize> = HashSet::new();
        let mut small_stage_b: Vec<StageBTask> = Vec::new();
        for &cidx in proj_indices {
            let cd = &self.meta.col_dir[cidx];
            if cd.locality_group == LocalityGroup::ExternalPayload {
                if !seen_stage_b.insert(cidx) {
                    continue;
                }
                let refs = decoded_p1.remove(&cidx).ok_or(FormatError::Corrupt {
                    reason: "missing pre-decoded payload refs in fused Phase 2",
                })?;
                let est_bytes = proj_payload_cols
                    .binary_search(&cidx)
                    .ok()
                    .and_then(|pos| col_decoded.get(pos).copied())
                    .unwrap_or(0);
                small_stage_b.push(StageBTask::PayloadCol {
                    cidx,
                    refs,
                    est_bytes,
                });
            } else if let Some(node) = projected_structs.get(&cidx)
                && node.has_payload_leaf(&self.meta)
            {
                if !seen_stage_b.insert(cidx) {
                    continue;
                }
                let mut leaf_pidxs = Vec::new();
                node.collect_payload_cols(&self.meta, &mut leaf_pidxs);
                let mut payload_p1 = HashMap::with_capacity(leaf_pidxs.len());
                let mut est_bytes = node.sum_raw_len(&self.meta, rg_idx, mb_idx);
                for pidx in leaf_pidxs {
                    if let Some(entry) = decoded_p1.remove(&pidx) {
                        payload_p1.insert(pidx, entry);
                    }
                    if let Ok(pos) = proj_payload_cols.binary_search(&pidx)
                        && let Some(&b) = col_decoded.get(pos)
                    {
                        est_bytes = est_bytes.saturating_add(b);
                    }
                }
                small_stage_b.push(StageBTask::ShreddedStruct {
                    cidx,
                    node: node.clone(),
                    payload_p1,
                    est_bytes,
                });
            } else if fields[cidx].data_type.is_map_utf8()
                && self
                    .meta
                    .schema_meta
                    .shredded_maps
                    .iter()
                    .any(|s| s.logical_col_idx as usize == cidx)
            {
                if !seen_stage_b.insert(cidx) {
                    continue;
                }
                let cached_p1 = decoded_p1.remove(&cidx);
                let pre_residual = decoded_residuals.remove(&cidx);
                let raw_len = self.meta.rg_blocks(cidx, rg_idx)[mb_idx].raw_len as usize;
                let selected_rows = mask.count_ones();
                let est_bytes = if mb_row_count > 0 && selected_rows < mb_row_count {
                    raw_len.saturating_mul(selected_rows).div_ceil(mb_row_count)
                } else {
                    raw_len
                };
                small_stage_b.push(StageBTask::ShreddedMap {
                    cidx,
                    cached_p1,
                    pre_residual,
                    est_bytes,
                });
            }
        }

        let mut stage_b_cols: HashMap<usize, DecodedColumn> =
            HashMap::with_capacity(small_stage_b.len());

        let small_stage_b_bytes: usize = small_stage_b
            .iter()
            .map(|t| match t {
                StageBTask::PayloadCol { est_bytes, .. }
                | StageBTask::ShreddedMap { est_bytes, .. }
                | StageBTask::ShreddedStruct { est_bytes, .. } => *est_bytes,
            })
            .fold(0usize, usize::saturating_add);

        if small_stage_b.len() >= 2 && small_stage_b_bytes >= 64 * 1024 {
            small_stage_b.sort_unstable_by(|a, b| {
                let ea = match a {
                    StageBTask::PayloadCol { est_bytes, .. }
                    | StageBTask::ShreddedMap { est_bytes, .. }
                    | StageBTask::ShreddedStruct { est_bytes, .. } => *est_bytes,
                };
                let eb = match b {
                    StageBTask::PayloadCol { est_bytes, .. }
                    | StageBTask::ShreddedMap { est_bytes, .. }
                    | StageBTask::ShreddedStruct { est_bytes, .. } => *est_bytes,
                };
                eb.cmp(&ea)
            });
            let stage_b_workers = threads.min(small_stage_b.len());
            let meta_b = Arc::clone(&self.meta);
            let mask_b = Arc::clone(&mask);
            let plan_b = Arc::clone(plan);
            let map_proj_b = Arc::clone(map_proj_by_col);
            let proj_structs_b = Arc::clone(projected_structs);
            let decoded_subs_b = Arc::clone(&decoded_subs);
            let pre_dicts_b = Arc::clone(&pre_dicts);
            let resolved_b = resolved_chunks;
            let block_reader_b = read_block.clone();
            let decoded_b =
                parallel_map_in_order_static(small_stage_b, stage_b_workers, move |task| {
                    run_stage_b_task_static(
                        &meta_b,
                        rg_idx,
                        mb_idx,
                        mb_row_count,
                        &mask_b,
                        &plan_b,
                        &map_proj_b,
                        &proj_structs_b,
                        &decoded_subs_b,
                        &pre_dicts_b,
                        &resolved_b,
                        &block_reader_b,
                        task,
                    )
                })?;
            for (cidx, col) in decoded_b {
                stage_b_cols.insert(cidx, col);
            }
        } else {
            for task in small_stage_b {
                let (cidx, col) = run_stage_b_task_static(
                    &self.meta,
                    rg_idx,
                    mb_idx,
                    mb_row_count,
                    &mask,
                    plan,
                    map_proj_by_col,
                    projected_structs,
                    &decoded_subs,
                    &pre_dicts,
                    &resolved_chunks,
                    read_block,
                    task,
                )?;
                stage_b_cols.insert(cidx, col);
            }
        }

        // 6. Assemble projected columns in `proj_indices` order, handling duplicates via `remaining_uses`.
        let mut remaining_uses: HashMap<usize, usize> = HashMap::with_capacity(proj_indices.len());
        for &cidx in proj_indices {
            *remaining_uses.entry(cidx).or_insert(0) += 1;
        }

        let mut out_cols = Vec::with_capacity(proj_indices.len());
        let mut stage2_cached_cols: HashMap<usize, DecodedColumn> = HashMap::new();
        for &cidx in proj_indices {
            let is_last = match remaining_uses.get_mut(&cidx) {
                Some(cnt) => {
                    *cnt = cnt.saturating_sub(1);
                    *cnt == 0
                }
                None => true,
            };

            if let Some(col) = stage_b_cols.get(&cidx) {
                if is_last {
                    let owned = stage_b_cols.remove(&cidx).ok_or(FormatError::Corrupt {
                        reason: "missing Stage B column",
                    })?;
                    out_cols.push(owned);
                } else {
                    out_cols.push(col.clone());
                }
                continue;
            }

            if let Some(col) = stage1_cols.get(&cidx) {
                if is_last {
                    let owned = stage1_cols.remove(&cidx).ok_or(FormatError::Corrupt {
                        reason: "missing Stage 1 column",
                    })?;
                    out_cols.push(owned);
                } else {
                    out_cols.push(col.clone());
                }
                continue;
            }

            if let Some(col) = stage2_cached_cols.get(&cidx) {
                if is_last {
                    let owned = stage2_cached_cols
                        .remove(&cidx)
                        .ok_or(FormatError::Corrupt {
                            reason: "missing Stage 2 cached column",
                        })?;
                    out_cols.push(owned);
                } else {
                    out_cols.push(col.clone());
                }
                continue;
            }

            let dt = &fields[cidx].data_type;
            if let Some(cached) = decoded_p1
                .remove(&cidx)
                .filter(|d| !matches!(d, DecodedPhase1::OuterNulls(_)))
            {
                let col = materialize_cached_p1_col_with_meta(
                    &self.meta,
                    mb_row_count,
                    cidx,
                    dt,
                    &mask,
                    cached,
                    plan,
                    mb_idx,
                    map_proj_by_col,
                    &decoded_subs,
                )?;
                if !is_last {
                    stage2_cached_cols.insert(cidx, col.clone());
                }
                out_cols.push(col);
                continue;
            }

            let col = decode_uncached_p2_non_payload_col_with_meta(
                &self.meta,
                rg_idx,
                mb_idx,
                mb_row_count,
                cidx,
                &mask,
                plan,
                map_proj_by_col,
                projected_structs,
                &decoded_subs,
                DictSource::Reader(self),
                read_block,
                None,
                None,
            )?;
            if !is_last {
                stage2_cached_cols.insert(cidx, col.clone());
            }
            out_cols.push(col);
        }

        let sel = if mask.all_ones() {
            Selection::All
        } else {
            Selection::Mask((*mask).clone())
        };
        DecodedBatch::try_new(Arc::clone(proj_schema), out_cols, mb_row_count, sel)
    }

    /// Fused LPT single-RG `take_rows` fast path: collapses external `.ctpk` frame decompression,
    /// shredded map sub-column decode, and non-payload `decode_mini_block_take` across all touched
    /// mini-blocks into ONE LPT-sorted Stage-1 dispatch on the persistent `WorkerPool`, then
    /// assembles per-MB batches (sequentially for a single MB or below the byte threshold, or in
    /// parallel across MBs when `mb_jobs.len() >= 2 && step4_bytes >= step4_min_bytes`).
    #[allow(clippy::too_many_arguments)]
    pub(super) fn resolve_and_materialize_take_rg_fused(
        &self,
        rg_idx: usize,
        mb_rows: Vec<TouchedMbRows>,
        active_mbs: Vec<ActiveMiniBlock>,
        plan: &Arc<RgIoPlan>,
        proj_indices: &[usize],
        proj_schema: &Arc<FormatSchema>,
        empty_map_proj: &Arc<HashMap<usize, MapReadMode>>,
        projected_structs: &Arc<HashMap<usize, ProjectedStructNode>>,
        merged_ext_by_pack: BTreeMap<u16, BTreeSet<u32>>,
        read_block: &BlockCacheReader,
        threads: usize,
    ) -> Result<Vec<DecodedBatch>, FormatError> {
        struct PreparedExternalPack {
            pack_idx: u16,
            pack: Arc<ChunkPackReader>,
            dict: Option<Arc<PackDecoderDict>>,
        }

        enum TakeStage1Task {
            PackFrame {
                pack_slot: usize,
                fid: u32,
                raw: Bytes,
                cids: Vec<u32>,
            },
            ShreddedSub {
                mb_pos: usize,
                sub_pidx: usize,
                blk: BlockEntry,
                mb_row_count: usize,
                mask: Arc<Bitmap>,
            },
            ShreddedResidual {
                mb_pos: usize,
                cidx: usize,
                blk: BlockEntry,
                mask: Arc<Bitmap>,
            },
            NonPayloadCol {
                mb_pos: usize,
                mb_idx: usize,
                mb_row_count: usize,
                cidx: usize,
                local_indices: Arc<Vec<usize>>,
            },
        }

        struct TakeStage1Item {
            work_len: usize,
            task: TakeStage1Task,
        }

        enum TakeStage1Out {
            PackChunks(u16, Vec<(u32, Bytes)>),
            ShreddedSub(usize, usize, DecodedSubCol),
            ShreddedResidual(usize, usize, DecodedFlatColumn),
            NonPayloadCol(usize, usize, DecodedColumn),
        }

        struct TakeStage1Ctx {
            meta: Arc<CetraFileMeta>,
            rg_idx: usize,
            pre_dicts: Arc<HashMap<usize, Arc<FileDict>>>,
            projected_structs: Arc<HashMap<usize, ProjectedStructNode>>,
            prepared_packs: Vec<PreparedExternalPack>,
            block_reader: BlockCacheReader,
        }

        struct FusedTakeMbJob {
            mb_idx: usize,
            mb_row_count: usize,
            local_indices: Arc<Vec<usize>>,
            u32_indices: Option<Vec<u32>>,
            mask_opt: Option<Arc<Bitmap>>,
            payload_p1: HashMap<usize, DecodedPhase1>,
            mb_cols: HashMap<usize, DecodedColumn>,
            mb_subs: HashMap<usize, DecodedSubCol>,
            mb_residuals: HashMap<usize, DecodedFlatColumn>,
        }

        #[allow(clippy::too_many_arguments)]
        fn assemble_fused_take_mb(
            meta: &CetraFileMeta,
            rg_idx: usize,
            plan: &RgIoPlan,
            proj_indices: &[usize],
            proj_schema: &Arc<FormatSchema>,
            empty_map_proj: &HashMap<usize, MapReadMode>,
            projected_structs: &HashMap<usize, ProjectedStructNode>,
            pre_dicts: &HashMap<usize, Arc<FileDict>>,
            resolved_chunks: &ResolvedChunks,
            block_reader: &BlockCacheReader,
            mut job: FusedTakeMbJob,
        ) -> Result<DecodedBatch, FormatError> {
            let fields = meta.schema_meta.schema.fields();
            let mut remaining_uses: HashMap<usize, usize> =
                HashMap::with_capacity(proj_indices.len());
            for &cidx in proj_indices {
                *remaining_uses.entry(cidx).or_insert(0) += 1;
            }

            let mut out_cols = Vec::with_capacity(proj_indices.len());
            let mut reconstructed_cache: HashMap<usize, DecodedColumn> = HashMap::new();
            for &cidx in proj_indices {
                let is_last = match remaining_uses.get_mut(&cidx) {
                    Some(cnt) => {
                        *cnt = cnt.saturating_sub(1);
                        *cnt == 0
                    }
                    None => true,
                };

                if let Some(col) = job.mb_cols.get(&cidx) {
                    if is_last {
                        let owned = job.mb_cols.remove(&cidx).ok_or(FormatError::Corrupt {
                            reason: "missing fused take non-payload column",
                        })?;
                        out_cols.push(owned);
                    } else {
                        out_cols.push(col.clone());
                    }
                    continue;
                }

                if let Some(col) = reconstructed_cache.get(&cidx) {
                    if is_last {
                        let owned =
                            reconstructed_cache
                                .remove(&cidx)
                                .ok_or(FormatError::Corrupt {
                                    reason: "missing fused take cached column",
                                })?;
                        out_cols.push(owned);
                    } else {
                        out_cols.push(col.clone());
                    }
                    continue;
                }

                let dt = &fields[cidx].data_type;
                let col = if meta.col_dir[cidx].locality_group == LocalityGroup::ExternalPayload {
                    if job.local_indices.is_empty() {
                        DecodedColumn::Flat(DecodedFlatColumn::empty(dt))
                    } else {
                        match job.payload_p1.remove(&cidx) {
                            Some(DecodedPhase1::SelectedPayloadRefs(selected)) => {
                                reconstruct_payload_column_take_selected(
                                    job.mb_row_count,
                                    &selected,
                                    &job.local_indices,
                                    resolved_chunks,
                                    dt,
                                )?
                            }
                            Some(DecodedPhase1::FlatPayloadRefs(refs)) => {
                                reconstruct_payload_column_take_from_flat(
                                    &refs,
                                    &job.local_indices,
                                    resolved_chunks,
                                    dt,
                                )?
                            }
                            _ => {
                                let blk = &meta.rg_blocks(cidx, rg_idx)[job.mb_idx];
                                if blk.encoding == Encoding::ConstNull {
                                    DecodedColumn::try_new_const(
                                        ScalarValue::Null(dt.clone()),
                                        job.local_indices.len(),
                                    )?
                                } else {
                                    let raw = block_reader.read_block(blk)?;
                                    let is_sparse_payload =
                                        job.local_indices.len().saturating_mul(8)
                                            < job.mb_row_count;
                                    if is_sparse_payload {
                                        let owned_mask;
                                        let m = match job.mask_opt.as_deref() {
                                            Some(m) => m,
                                            None => {
                                                owned_mask = mask_from_indices(
                                                    job.mb_row_count,
                                                    &job.local_indices,
                                                );
                                                &owned_mask
                                            }
                                        };
                                        let selected = decode_payload_refs_selected(
                                            &raw,
                                            job.mb_row_count,
                                            m,
                                            MAX_BATCH_DECODED_BYTES,
                                        )?;
                                        reconstruct_payload_column_take_selected(
                                            job.mb_row_count,
                                            &selected,
                                            &job.local_indices,
                                            resolved_chunks,
                                            dt,
                                        )?
                                    } else {
                                        let refs = decode_payload_refs_flat(
                                            &raw,
                                            job.mb_row_count,
                                            MAX_BATCH_DECODED_BYTES,
                                        )?;
                                        reconstruct_payload_column_take_from_flat(
                                            &refs,
                                            &job.local_indices,
                                            resolved_chunks,
                                            dt,
                                        )?
                                    }
                                }
                            }
                        }
                    }
                } else if let Some(node) = projected_structs.get(&cidx) {
                    if job.local_indices.is_empty() {
                        DecodedColumn::Flat(DecodedFlatColumn::empty(&node.data_type))
                    } else {
                        let u32_idx = job.u32_indices.as_deref().ok_or(FormatError::Corrupt {
                            reason: "missing take_rows u32 indices for shredded struct",
                        })?;
                        let full_col = decode_shredded_struct_col_with_meta(
                            meta,
                            rg_idx,
                            job.mb_idx,
                            job.mb_row_count,
                            node,
                            job.mask_opt.as_deref(),
                            DictSource::Pre(pre_dicts),
                            block_reader,
                            Some(resolved_chunks),
                            Some(&job.payload_p1),
                        )?;
                        full_col.take(u32_idx, None)?
                    }
                } else if dt.is_map_utf8()
                    && let Some(sm) = meta
                        .schema_meta
                        .shredded_maps
                        .iter()
                        .find(|s| s.logical_col_idx as usize == cidx)
                {
                    let mask = job.mask_opt.as_deref().ok_or(FormatError::Corrupt {
                        reason: "missing take_rows shredded map mask",
                    })?;
                    let u32_idx = job.u32_indices.as_deref().ok_or(FormatError::Corrupt {
                        reason: "missing take_rows u32 indices",
                    })?;
                    let skip_residual = plan.phase2_map_fast_path.contains(&(job.mb_idx, cidx));
                    let residual_flat: Option<Cow<'_, DecodedFlatColumn>> = if skip_residual {
                        None
                    } else if let Some(pre) = job.mb_residuals.get(&cidx) {
                        Some(Cow::Borrowed(pre))
                    } else {
                        let blk = &meta.rg_blocks(cidx, rg_idx)[job.mb_idx];
                        let raw = if blk.stored_len > 0 {
                            block_reader.read_block(blk)?
                        } else {
                            Cow::Borrowed(&[][..])
                        };
                        Some(Cow::Owned(decode_shredded_residual_block_selected(
                            &raw, blk, mask,
                        )?))
                    };
                    let full_col = build_shredded_map_col_with_meta(
                        job.mb_row_count,
                        cidx,
                        sm,
                        skip_residual,
                        residual_flat.as_deref(),
                        mask,
                        empty_map_proj,
                        &job.mb_subs,
                    )?;
                    full_col.take(u32_idx, None)?
                } else {
                    return Err(FormatError::Corrupt {
                        reason: "missing fused take projected column",
                    });
                };

                if !is_last {
                    reconstructed_cache.insert(cidx, col.clone());
                }
                out_cols.push(col);
            }

            DecodedBatch::try_new(
                Arc::clone(proj_schema),
                out_cols,
                job.local_indices.len(),
                Selection::All,
            )
        }

        // Step 1 (Exact two-loop S3-invariant budget check + fetch):
        //   Loop 1: validate `check_chunks_budget` across ALL non-empty packs in ascending
        //           `pack_idx` order BEFORE calling `prepare_and_fetch_frames_with_mode` on any pack.
        let mut pending_ext_fetches: Vec<(u16, Arc<ChunkPackReader>, Vec<u32>)> =
            Vec::with_capacity(merged_ext_by_pack.len());
        let mut total_chunk_bytes = 0usize;
        let mut total_frame_bytes = 0usize;
        for (pidx, cids_set) in merged_ext_by_pack {
            if cids_set.is_empty() {
                continue;
            }
            let cids: Vec<u32> = cids_set.into_iter().collect();
            let pack_id =
                *self
                    .meta
                    .schema_meta
                    .pack_ids
                    .get(pidx as usize)
                    .ok_or(FormatError::Corrupt {
                        reason: "payload ref pack_idx out of bounds",
                    })?;
            let pack = self.resolve_pack(pack_id)?;
            pack.check_chunks_budget(&cids, &mut total_chunk_bytes, &mut total_frame_bytes)?;
            pending_ext_fetches.push((pidx, pack, cids));
        }

        //   Loop 2: fetch frames in exact ascending `pack_idx` order.
        let mut prepared_packs: Vec<PreparedExternalPack> =
            Vec::with_capacity(pending_ext_fetches.len());
        let mut stage1_tasks: Vec<TakeStage1Item> = Vec::new();
        let mut stage1_work_bytes = 0usize;
        for (pidx, pack, cids) in pending_ext_fetches {
            let (frame_groups, frame_bytes_list, dict) =
                pack.prepare_and_fetch_frames_with_mode(&cids, PackCoalesceMode::Point)?;
            let pack_slot = prepared_packs.len();
            for ((fid, fcids), raw) in frame_groups.into_iter().zip(frame_bytes_list) {
                let entry = &pack.toc().frames[fid as usize];
                let (unweighted_bytes, work_len) =
                    pack_frame_work_bytes(entry.codec, entry.raw_len);
                stage1_work_bytes = stage1_work_bytes.saturating_add(unweighted_bytes);
                stage1_tasks.push(TakeStage1Item {
                    work_len,
                    task: TakeStage1Task::PackFrame {
                        pack_slot,
                        fid,
                        raw,
                        cids: fcids,
                    },
                });
            }
            prepared_packs.push(PreparedExternalPack {
                pack_idx: pidx,
                pack,
                dict,
            });
        }

        // Step 2: Pre-populate dicts, `local_indices`, `u32_indices`, and masks on main thread.
        let fields = self.meta.schema_meta.schema.fields();
        let pre_dicts = self.preload_proj_dicts(plan.all_phys_cols());

        let mut shredded_map_cols: HashSet<usize> = HashSet::new();
        let mut shredded_map_cols_order: Vec<usize> = Vec::new();
        let mut needed_sub_pidxs: Vec<usize> = Vec::new();
        let mut payload_struct_cols: HashSet<usize> = HashSet::new();
        let mut non_payload_cols: Vec<usize> = Vec::new();
        let mut seen_non_payload: HashSet<usize> = HashSet::new();
        for &cidx in proj_indices {
            if self.meta.col_dir[cidx].locality_group == LocalityGroup::ExternalPayload {
                continue;
            }
            if let Some(node) = projected_structs.get(&cidx) {
                if node.has_payload_leaf(&self.meta) {
                    payload_struct_cols.insert(cidx);
                } else if seen_non_payload.insert(cidx) {
                    non_payload_cols.push(cidx);
                }
                continue;
            }
            if fields[cidx].data_type.is_map_utf8()
                && let Some(sm) = self
                    .meta
                    .schema_meta
                    .shredded_maps
                    .iter()
                    .find(|s| s.logical_col_idx as usize == cidx)
            {
                if shredded_map_cols.insert(cidx) {
                    shredded_map_cols_order.push(cidx);
                    for ke in &sm.keys {
                        let sub_pidx = ke.sub_col_idx as usize;
                        if !needed_sub_pidxs.contains(&sub_pidx) {
                            needed_sub_pidxs.push(sub_pidx);
                        }
                    }
                }
            } else if seen_non_payload.insert(cidx) {
                non_payload_cols.push(cidx);
            }
        }
        let needs_shredded_map = !shredded_map_cols.is_empty();
        let needs_payload_struct = !payload_struct_cols.is_empty();
        let needs_mask_and_u32 = needs_shredded_map || needs_payload_struct;

        let num_mbs = mb_rows.len();
        let mut mb_jobs: Vec<FusedTakeMbJob> = Vec::with_capacity(num_mbs);
        for (mb_pos, ((mb_idx, local_indices), (_, mask, payload_p1))) in
            mb_rows.into_iter().zip(active_mbs).enumerate()
        {
            let mb_row_count = self.meta.rg_blocks(0, rg_idx)[mb_idx].row_count as usize;
            let local_indices_arc = Arc::new(local_indices);
            let u32_indices = if needs_mask_and_u32 {
                let mut out = Vec::with_capacity(local_indices_arc.len());
                for &r in local_indices_arc.iter() {
                    out.push(u32::try_from(r).map_err(|_| FormatError::BoundsExceeded {
                        reason: "take_rows local index overflows u32",
                    })?);
                }
                Some(out)
            } else {
                None
            };
            let mask_opt = if needs_mask_and_u32 {
                Some(Arc::new(mask))
            } else {
                None
            };

            if needs_shredded_map && let Some(ref mask_arc) = mask_opt {
                for &sub_pidx in &needed_sub_pidxs {
                    let blk = self.meta.rg_blocks(sub_pidx, rg_idx)[mb_idx];
                    let work_len = blk.raw_len as usize;
                    stage1_work_bytes = stage1_work_bytes.saturating_add(work_len);
                    stage1_tasks.push(TakeStage1Item {
                        work_len,
                        task: TakeStage1Task::ShreddedSub {
                            mb_pos,
                            sub_pidx,
                            blk,
                            mb_row_count,
                            mask: Arc::clone(mask_arc),
                        },
                    });
                }
                for &cidx in &shredded_map_cols_order {
                    let skip_residual = plan.phase2_map_fast_path.contains(&(mb_idx, cidx));
                    let blk = self.meta.rg_blocks(cidx, rg_idx)[mb_idx];
                    if !skip_residual && blk.stored_len > 0 {
                        let work_len = blk.raw_len as usize;
                        stage1_work_bytes = stage1_work_bytes.saturating_add(work_len);
                        stage1_tasks.push(TakeStage1Item {
                            work_len,
                            task: TakeStage1Task::ShreddedResidual {
                                mb_pos,
                                cidx,
                                blk,
                                mask: Arc::clone(mask_arc),
                            },
                        });
                    }
                }
            }

            for &cidx in &non_payload_cols {
                let work_len = if let Some(node) = projected_structs.get(&cidx) {
                    node.sum_raw_len(&self.meta, rg_idx, mb_idx)
                } else {
                    self.meta.rg_blocks(cidx, rg_idx)[mb_idx].raw_len as usize
                };
                stage1_work_bytes = stage1_work_bytes.saturating_add(work_len);
                stage1_tasks.push(TakeStage1Item {
                    work_len,
                    task: TakeStage1Task::NonPayloadCol {
                        mb_pos,
                        mb_idx,
                        mb_row_count,
                        cidx,
                        local_indices: Arc::clone(&local_indices_arc),
                    },
                });
            }

            mb_jobs.push(FusedTakeMbJob {
                mb_idx,
                mb_row_count,
                local_indices: local_indices_arc,
                u32_indices,
                mask_opt,
                payload_p1,
                mb_cols: HashMap::with_capacity(non_payload_cols.len()),
                mb_subs: HashMap::with_capacity(needed_sub_pidxs.len()),
                mb_residuals: HashMap::with_capacity(shredded_map_cols_order.len()),
            });
        }

        // Step 3: ONE LPT-sorted Stage-1 dispatch on the persistent `WorkerPool`.
        stage1_tasks.sort_unstable_by_key(|a| std::cmp::Reverse(a.work_len));
        let stage1_workers = if stage1_tasks.len() >= 16 && stage1_work_bytes >= 64 * 1024 {
            threads
        } else {
            effective_read_threads(stage1_work_bytes, threads)
        };
        let effective_stage1_workers = if stage1_tasks.len() >= 2 && stage1_workers > 1 {
            stage1_workers
        } else {
            1
        };
        let stage1_ctx = TakeStage1Ctx {
            meta: Arc::clone(&self.meta),
            rg_idx,
            pre_dicts: Arc::clone(&pre_dicts),
            projected_structs: Arc::clone(projected_structs),
            prepared_packs,
            block_reader: read_block.clone(),
        };
        let stage1_outputs = parallel_map_in_order_static_with_ctx(
            stage1_ctx,
            stage1_tasks,
            effective_stage1_workers,
            |ctx, worker| {
                worker.run_with_init(
                    || Ok(PackFrameDecompressor::new()),
                    |dict_decomp, item| match item.task {
                        TakeStage1Task::PackFrame {
                            pack_slot,
                            fid,
                            raw,
                            cids,
                        } => {
                            let prep = &ctx.prepared_packs[pack_slot];
                            let pairs = prep.pack.decompress_frame_chunks_as_bytes(
                                fid,
                                &raw,
                                &cids,
                                prep.dict.as_deref(),
                                dict_decomp,
                            )?;
                            Ok(TakeStage1Out::PackChunks(prep.pack_idx, pairs))
                        }
                        TakeStage1Task::ShreddedSub {
                            mb_pos,
                            sub_pidx,
                            blk,
                            mb_row_count,
                            mask,
                        } => {
                            let raw = ctx.block_reader.read_block(&blk)?;
                            let sub = decode_shredded_subcol_selected(&raw, mb_row_count, &mask)?;
                            Ok(TakeStage1Out::ShreddedSub(
                                mb_pos,
                                sub_pidx,
                                DecodedSubCol::Full(sub),
                            ))
                        }
                        TakeStage1Task::ShreddedResidual {
                            mb_pos,
                            cidx,
                            blk,
                            mask,
                        } => {
                            let raw = ctx.block_reader.read_block(&blk)?;
                            let res = decode_shredded_residual_block_selected(&raw, &blk, &mask)?;
                            Ok(TakeStage1Out::ShreddedResidual(mb_pos, cidx, res))
                        }
                        TakeStage1Task::NonPayloadCol {
                            mb_pos,
                            mb_idx,
                            mb_row_count,
                            cidx,
                            local_indices,
                        } => {
                            let dt = &ctx.meta.schema_meta.schema.fields()[cidx].data_type;
                            let col = if let Some(node) = ctx.projected_structs.get(&cidx) {
                                if local_indices.is_empty() {
                                    DecodedColumn::Flat(DecodedFlatColumn::empty(&node.data_type))
                                } else {
                                    let u32_idx = local_indices
                                        .iter()
                                        .map(|&r| {
                                            u32::try_from(r).map_err(|_| {
                                                FormatError::BoundsExceeded {
                                                    reason: "take row index exceeds u32::MAX",
                                                }
                                            })
                                        })
                                        .collect::<Result<Vec<u32>, _>>()?;
                                    let full_col = decode_shredded_struct_col_with_meta(
                                        &ctx.meta,
                                        ctx.rg_idx,
                                        mb_idx,
                                        mb_row_count,
                                        node,
                                        None,
                                        DictSource::Pre(&ctx.pre_dicts),
                                        &ctx.block_reader,
                                        Some(&ResolvedChunks::empty()),
                                        None,
                                    )?;
                                    full_col.take(&u32_idx, None)?
                                }
                            } else if local_indices.is_empty() {
                                DecodedColumn::Flat(DecodedFlatColumn::empty(dt))
                            } else {
                                let blk = &ctx.meta.rg_blocks(cidx, ctx.rg_idx)[mb_idx];
                                let dict = if blk.encoding == Encoding::Dict {
                                    ctx.pre_dicts.get(&cidx).map(Arc::as_ref)
                                } else {
                                    None
                                };
                                let raw = if blk.stored_len > 0 {
                                    ctx.block_reader.read_block(blk)?
                                } else {
                                    Cow::Borrowed(&[][..])
                                };
                                decode_mini_block_take(&raw, blk, dt, dict, &local_indices)?
                            };
                            Ok(TakeStage1Out::NonPayloadCol(mb_pos, cidx, col))
                        }
                    },
                )
            },
        )?;

        let mut chunk_groups: Vec<(u16, Vec<(u32, Bytes)>)> = Vec::new();
        for out in stage1_outputs {
            match out {
                TakeStage1Out::PackChunks(pidx, pairs) => chunk_groups.push((pidx, pairs)),
                TakeStage1Out::ShreddedSub(mb_pos, sub_pidx, sub) => {
                    mb_jobs[mb_pos].mb_subs.insert(sub_pidx, sub);
                }
                TakeStage1Out::ShreddedResidual(mb_pos, cidx, res) => {
                    mb_jobs[mb_pos].mb_residuals.insert(cidx, res);
                }
                TakeStage1Out::NonPayloadCol(mb_pos, cidx, col) => {
                    mb_jobs[mb_pos].mb_cols.insert(cidx, col);
                }
            }
        }
        let resolved_chunks = ResolvedChunks::from_pack_entries(chunk_groups);

        // Step 4: Per-MB batch assembly (`ExternalPayload` + payload-bearing `ShreddedStruct` +
        // `ShreddedMap` gather + non-payload).
        let mut step4_bytes = resolved_chunks.total_bytes();
        if needs_shredded_map {
            for job in &mb_jobs {
                for &cidx in &shredded_map_cols {
                    step4_bytes = step4_bytes.saturating_add(
                        self.meta.rg_blocks(cidx, rg_idx)[job.mb_idx].raw_len as usize,
                    );
                }
            }
        }
        if needs_payload_struct {
            for job in &mb_jobs {
                for &cidx in &payload_struct_cols {
                    if let Some(node) = projected_structs.get(&cidx) {
                        step4_bytes = step4_bytes
                            .saturating_add(node.sum_raw_len(&self.meta, rg_idx, job.mb_idx));
                    }
                }
            }
        }

        let step4_min_bytes = if needs_shredded_map || needs_payload_struct {
            64 * 1024
        } else {
            256 * 1024
        };
        if mb_jobs.len() >= 2 && step4_bytes >= step4_min_bytes {
            let step4_workers = threads.min(mb_jobs.len());
            let meta_arc = Arc::clone(&self.meta);
            let plan_arc = Arc::clone(plan);
            let proj_indices_arc = Arc::new(proj_indices.to_vec());
            let proj_schema_arc = Arc::clone(proj_schema);
            let empty_map_proj_arc = Arc::clone(empty_map_proj);
            let proj_structs_arc = Arc::clone(projected_structs);
            let pre_dicts_arc = pre_dicts;
            let resolved_arc = resolved_chunks;
            let block_reader_arc = read_block.clone();
            parallel_map_in_order_static(mb_jobs, step4_workers, move |job| {
                assemble_fused_take_mb(
                    &meta_arc,
                    rg_idx,
                    &plan_arc,
                    &proj_indices_arc,
                    &proj_schema_arc,
                    &empty_map_proj_arc,
                    &proj_structs_arc,
                    &pre_dicts_arc,
                    &resolved_arc,
                    &block_reader_arc,
                    job,
                )
            })
        } else {
            let mut batches = Vec::with_capacity(mb_jobs.len());
            for job in mb_jobs {
                batches.push(assemble_fused_take_mb(
                    &self.meta,
                    rg_idx,
                    plan,
                    proj_indices,
                    proj_schema,
                    empty_map_proj,
                    projected_structs,
                    &pre_dicts,
                    &resolved_chunks,
                    read_block,
                    job,
                )?);
            }
            Ok(batches)
        }
    }

    pub(crate) fn resolve_rg_payload_chunks_from_by_pack(
        &self,
        by_pack: Vec<(u16, Vec<u32>)>,
        l0_local: Option<L0PayloadSource<'_>>,
        pre_resolved: &HashMap<([u8; 16], u32), Bytes>,
        read_threads: usize,
        pack_mode: PackCoalesceMode,
    ) -> Result<ResolvedChunks, FormatError> {
        if by_pack.is_empty() {
            return Ok(ResolvedChunks::empty());
        }

        // Pre-validate cumulative unique chunk bytes AND unique frame bytes across ALL packs
        // (L0 local + all external packs) before fetching or decompressing any frame.
        enum PackWork {
            L0(Vec<u32>),
            External(u16, Arc<ChunkPackReader>, Vec<u32>),
        }
        let mut work_items = Vec::with_capacity(by_pack.len());
        let mut total_chunk_bytes = 0usize;
        let mut total_frame_bytes = 0usize;
        let mut entries_by_pack: Vec<(u16, Vec<(u32, Bytes)>)> = Vec::new();
        for (pidx, cids) in by_pack {
            if cids.is_empty() {
                continue;
            }
            if pidx == L0_LOCAL_PACK_IDX {
                let l0 = l0_local.ok_or(FormatError::Corrupt {
                    reason: "missing L0 local payload region",
                })?;
                l0.check_chunks_budget(&cids, &mut total_chunk_bytes, &mut total_frame_bytes)?;
                work_items.push(PackWork::L0(cids));
            } else {
                let pack_id = *self.meta.schema_meta.pack_ids.get(pidx as usize).ok_or(
                    FormatError::Corrupt {
                        reason: "payload ref pack_idx out of bounds",
                    },
                )?;
                let pack = self.resolve_pack(pack_id)?;
                pack.check_chunks_budget(&cids, &mut total_chunk_bytes, &mut total_frame_bytes)?;
                if pre_resolved.is_empty() {
                    work_items.push(PackWork::External(pidx, pack, cids));
                } else {
                    let mut hits = Vec::new();
                    let mut missing_cids = Vec::new();
                    for cid in cids {
                        if let Some(cached) = pre_resolved.get(&(pack_id, cid)) {
                            hits.push((cid, cached.clone()));
                        } else {
                            missing_cids.push(cid);
                        }
                    }
                    if !hits.is_empty() {
                        entries_by_pack.push((pidx, hits));
                    }
                    if !missing_cids.is_empty() {
                        work_items.push(PackWork::External(pidx, pack, missing_cids));
                    }
                }
            }
        }

        let threads = read_threads.clamp(1, MAX_PARALLEL_THREADS);
        for item in work_items {
            match item {
                PackWork::L0(cids) => {
                    let l0 = l0_local.ok_or(FormatError::Corrupt {
                        reason: "missing L0 local payload region",
                    })?;
                    let pairs = l0.read_chunks_vec(
                        self.reader.as_ref(),
                        &self.caches,
                        self.retained_tail_start,
                        &cids,
                        !self.staged_exact_reads,
                    )?;
                    entries_by_pack.push((L0_LOCAL_PACK_IDX, pairs));
                }
                PackWork::External(pidx, pack, cids) => {
                    let pairs = pack.scan_chunks_as_bytes_parallel(&cids, threads, pack_mode)?;
                    entries_by_pack.push((pidx, pairs));
                }
            }
        }
        Ok(ResolvedChunks::from_pack_entries(entries_by_pack))
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn resolve_rg_payload_chunks(
        &self,
        rg_idx: usize,
        active_mbs: &mut [(usize, Bitmap, HashMap<usize, DecodedPhase1>)],
        proj_payload_cols: &[usize],
        l0_local: Option<L0PayloadSource<'_>>,
        pre_resolved: &HashMap<([u8; 16], u32), Bytes>,
        read_block: &BlockCacheReader,
        read_threads: usize,
        pack_mode: PackCoalesceMode,
    ) -> Result<ResolvedChunks, FormatError> {
        if proj_payload_cols.is_empty() {
            return Ok(ResolvedChunks::empty());
        }

        self.ensure_rg_payload_refs_decoded(
            rg_idx,
            active_mbs,
            proj_payload_cols,
            read_block,
            read_threads,
        )?;

        let (ext_by_pack, l0_cids) =
            self.collect_chunk_refs_for_mbs(rg_idx, active_mbs, proj_payload_cols, read_block)?;

        let mut by_pack_vec: Vec<(u16, Vec<u32>)> = ext_by_pack
            .into_iter()
            .map(|(pidx, cids_set)| (pidx, cids_set.into_iter().collect()))
            .collect();
        if !l0_cids.is_empty() {
            by_pack_vec.push((L0_LOCAL_PACK_IDX, l0_cids.into_iter().collect()));
        }
        self.resolve_rg_payload_chunks_from_by_pack(
            by_pack_vec,
            l0_local,
            pre_resolved,
            read_threads,
            pack_mode,
        )
    }

    /// Collects all unique `(pack_idx, chunk_id)` references for `active_mbs` across
    /// `proj_payload_cols`, separated into external `.ctpk` chunks and local L0 chunks.
    pub(crate) fn collect_chunk_refs_for_mbs(
        &self,
        rg_idx: usize,
        active_mbs: &[ActiveMiniBlock],
        proj_payload_cols: &[usize],
        read_block: &BlockCacheReader,
    ) -> Result<CollectedChunkRefs, FormatError> {
        let anc_maps = load_payload_col_ancestors(
            &self.meta,
            rg_idx,
            active_mbs,
            proj_payload_cols,
            read_block,
        )?;
        let mut ext_by_pack: BTreeMap<u16, BTreeSet<u32>> = BTreeMap::new();
        let mut l0_cids: BTreeSet<u32> = BTreeSet::new();
        let mut sel_cursors = vec![0usize; proj_payload_cols.len()];
        for (active_pos, (_, mask, decoded_p1)) in active_mbs.iter().enumerate() {
            sel_cursors.fill(0);
            for r in mask.iter_ones() {
                for (col_pos, &cidx) in proj_payload_cols.iter().enumerate() {
                    let anc_opt = anc_maps
                        .get(active_pos)
                        .and_then(|row| row[col_pos].as_deref());
                    for item_idx in item_range_for_top_row(anc_opt, r) {
                        if let Some(anc) = anc_opt
                            && anc.item_active.as_ref().is_some_and(|a| !a.get(item_idx))
                        {
                            continue;
                        }
                        match decoded_p1.get(&cidx) {
                            Some(DecodedPhase1::FlatPayloadRefs(refs)) => {
                                if refs.row_kind(item_idx) == FLAT_REF_CHUNKS {
                                    let (ps, cs) = refs.chunk_refs(item_idx);
                                    for (&pidx, &cid) in ps.iter().zip(cs.iter()) {
                                        if pidx == L0_LOCAL_PACK_IDX {
                                            l0_cids.insert(cid);
                                        } else {
                                            ext_by_pack.entry(pidx).or_default().insert(cid);
                                        }
                                    }
                                }
                            }
                            Some(DecodedPhase1::SelectedPayloadRefs(selected)) => {
                                let cur = &mut sel_cursors[col_pos];
                                while *cur < selected.len() && selected[*cur].0 < item_idx {
                                    *cur += 1;
                                }
                                if *cur < selected.len()
                                    && selected[*cur].0 == item_idx
                                    && let PayloadRefRow::Chunks(chunks) = &selected[*cur].1
                                {
                                    for &(pidx, cid) in chunks {
                                        if pidx == L0_LOCAL_PACK_IDX {
                                            l0_cids.insert(cid);
                                        } else {
                                            ext_by_pack.entry(pidx).or_default().insert(cid);
                                        }
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
        Ok((ext_by_pack, l0_cids))
    }

    /// Computes cumulative unique `(chunk_bytes, frame_bytes)` for `ext_by_pack`, validating
    /// every pack index and chunk ID against pack TOC bounds.
    pub(crate) fn measure_external_pack_bytes(
        &self,
        ext_by_pack: &BTreeMap<u16, BTreeSet<u32>>,
    ) -> Result<(usize, usize), FormatError> {
        let mut total_chunk_bytes = 0usize;
        let mut total_frame_bytes = 0usize;
        for (&pidx, cids_set) in ext_by_pack {
            let pack_id =
                *self
                    .meta
                    .schema_meta
                    .pack_ids
                    .get(pidx as usize)
                    .ok_or(FormatError::Corrupt {
                        reason: "payload ref pack_idx out of bounds",
                    })?;
            let pack = self.resolve_pack(pack_id)?;
            let toc = pack.toc();
            let mut seen_frames: BTreeSet<u32> = BTreeSet::new();
            for &cid in cids_set {
                let loc = toc.chunks.get(cid as usize).ok_or(FormatError::Corrupt {
                    reason: "chunk_id out of bounds",
                })?;
                total_chunk_bytes = total_chunk_bytes.saturating_add(loc.raw_len as usize);
                if seen_frames.insert(loc.frame_id) {
                    total_frame_bytes = total_frame_bytes
                        .saturating_add(toc.frames[loc.frame_id as usize].raw_len as usize);
                }
            }
        }
        Ok((total_chunk_bytes, total_frame_bytes))
    }

    /// Computes the maximum reconstructed logical byte size across all `(mini_block, payload_col)`
    /// pairs in `active_mbs` (summing inline + referenced chunk `raw_len` for active rows).
    /// Used by `take_rows` to detect CDC-deduplicated RGs whose unique physical chunk bytes fit
    /// in <= 128 MiB but whose logical reconstructed column exceeds `PHASE2_PAYLOAD_WAVE_TARGET_BYTES`.
    pub(crate) fn max_mb_col_decoded_bytes(
        &self,
        rg_idx: usize,
        active_mbs: &[ActiveMiniBlock],
        proj_payload_cols: &[usize],
        l0_local: Option<L0PayloadSource<'_>>,
        read_block: &BlockCacheReader,
    ) -> Result<usize, FormatError> {
        let anc_maps = load_payload_col_ancestors(
            &self.meta,
            rg_idx,
            active_mbs,
            proj_payload_cols,
            read_block,
        )?;
        let mut pack_cache: HashMap<u16, Arc<ChunkPackReader>> = HashMap::new();
        let mut chunk_raw_len = |pidx: u16, cid: u32| -> Result<usize, FormatError> {
            if pidx == L0_LOCAL_PACK_IDX {
                let l0 = l0_local.ok_or(FormatError::Corrupt {
                    reason: "missing L0 local payload region",
                })?;
                let loc = l0.chunks().get(cid as usize).ok_or(FormatError::Corrupt {
                    reason: "L0 chunk_id out of bounds",
                })?;
                Ok(loc.raw_len as usize)
            } else {
                let pack = match pack_cache.entry(pidx) {
                    std::collections::hash_map::Entry::Occupied(o) => Arc::clone(o.get()),
                    std::collections::hash_map::Entry::Vacant(v) => {
                        let pack_id = *self.meta.schema_meta.pack_ids.get(pidx as usize).ok_or(
                            FormatError::Corrupt {
                                reason: "payload ref pack_idx out of bounds",
                            },
                        )?;
                        let resolved = self.resolve_pack(pack_id)?;
                        v.insert(Arc::clone(&resolved));
                        resolved
                    }
                };
                let loc = pack
                    .toc()
                    .chunks
                    .get(cid as usize)
                    .ok_or(FormatError::Corrupt {
                        reason: "chunk_id out of bounds",
                    })?;
                Ok(loc.raw_len as usize)
            }
        };

        let mut max_col_bytes = 0usize;
        for (active_pos, (_, mask, decoded_p1)) in active_mbs.iter().enumerate() {
            for (col_pos, &cidx) in proj_payload_cols.iter().enumerate() {
                let anc_opt = anc_maps
                    .get(active_pos)
                    .and_then(|row| row[col_pos].as_deref());
                let mut col_bytes = 0usize;
                let mut sel_cur = 0usize;
                for r in mask.iter_ones() {
                    for item_idx in item_range_for_top_row(anc_opt, r) {
                        if let Some(anc) = anc_opt
                            && anc.item_active.as_ref().is_some_and(|a| !a.get(item_idx))
                        {
                            continue;
                        }
                        match decoded_p1.get(&cidx) {
                            Some(DecodedPhase1::FlatPayloadRefs(refs)) => {
                                match refs.row_kind(item_idx) {
                                    FLAT_REF_INLINE => {
                                        col_bytes = col_bytes
                                            .saturating_add(refs.inline_bytes(item_idx).len());
                                    }
                                    FLAT_REF_CHUNKS => {
                                        let (ps, cs) = refs.chunk_refs(item_idx);
                                        for (&pidx, &cid) in ps.iter().zip(cs.iter()) {
                                            col_bytes =
                                                col_bytes.saturating_add(chunk_raw_len(pidx, cid)?);
                                        }
                                    }
                                    _ => {}
                                }
                            }
                            Some(DecodedPhase1::SelectedPayloadRefs(selected)) => {
                                while sel_cur < selected.len() && selected[sel_cur].0 < item_idx {
                                    sel_cur += 1;
                                }
                                if sel_cur < selected.len() && selected[sel_cur].0 == item_idx {
                                    match &selected[sel_cur].1 {
                                        PayloadRefRow::Null => {}
                                        PayloadRefRow::Inline(b) => {
                                            col_bytes = col_bytes.saturating_add(b.len());
                                        }
                                        PayloadRefRow::Chunks(chunks) => {
                                            for &(pidx, cid) in chunks {
                                                col_bytes = col_bytes
                                                    .saturating_add(chunk_raw_len(pidx, cid)?);
                                            }
                                        }
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }
                if col_bytes > max_col_bytes {
                    max_col_bytes = col_bytes;
                }
            }
        }
        Ok(max_col_bytes)
    }

    /// Resolves all external `.ctpk` chunks in `ext_by_pack` in **ONE** coalesced read wave per
    /// pack (preserving `read_threads` parallelism and enforcing `MAX_BATCH_DECODED_BYTES`).
    pub(crate) fn resolve_external_pack_chunks(
        &self,
        ext_by_pack: BTreeMap<u16, BTreeSet<u32>>,
        read_threads: usize,
        pack_mode: PackCoalesceMode,
    ) -> Result<ResolvedChunks, FormatError> {
        if ext_by_pack.is_empty() {
            return Ok(ResolvedChunks::empty());
        }
        let mut work_items: Vec<(u16, Arc<ChunkPackReader>, Vec<u32>)> =
            Vec::with_capacity(ext_by_pack.len());
        let mut total_chunk_bytes = 0usize;
        let mut total_frame_bytes = 0usize;
        for (pidx, cids_set) in ext_by_pack {
            let cids: Vec<u32> = cids_set.into_iter().collect();
            let pack_id =
                *self
                    .meta
                    .schema_meta
                    .pack_ids
                    .get(pidx as usize)
                    .ok_or(FormatError::Corrupt {
                        reason: "payload ref pack_idx out of bounds",
                    })?;
            let pack = self.resolve_pack(pack_id)?;
            pack.check_chunks_budget(&cids, &mut total_chunk_bytes, &mut total_frame_bytes)?;
            work_items.push((pidx, pack, cids));
        }
        let threads = read_threads.clamp(1, MAX_PARALLEL_THREADS);
        let mut entries_by_pack = Vec::with_capacity(work_items.len());
        for (pidx, pack, cids) in work_items {
            let pairs = pack.scan_chunks_as_bytes_parallel(&cids, threads, pack_mode)?;
            entries_by_pack.push((pidx, pairs));
        }
        Ok(ResolvedChunks::from_pack_entries(entries_by_pack))
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn eval_payload_refs_substring_batch(
        &self,
        mb_inputs: &[(Arc<FlatPayloadRefs>, &Bitmap)],
        needle: &[u8],
        case_insensitive: bool,
        l0_local: Option<&ParsedL0Payload>,
        read_threads: usize,
        retain: Option<&RetainedPackChunks>,
        cancel: Option<&Arc<dyn CancelFlag>>,
    ) -> Result<Vec<Bitmap>, FormatError> {
        if cancel.is_some_and(|c| c.is_cancelled()) {
            return Err(FormatError::Cancelled);
        }
        if mb_inputs.is_empty() || mb_inputs.iter().all(|(_, mask)| mask.all_zeros()) {
            return Ok(mb_inputs
                .iter()
                .map(|(refs, _)| Bitmap::new_zeroed(refs.len()))
                .collect());
        }
        if needle.is_empty() {
            let mut results: Vec<Bitmap> = mb_inputs
                .iter()
                .map(|(refs, _)| Bitmap::new_zeroed(refs.len()))
                .collect();
            for (m, (refs, active_mask)) in mb_inputs.iter().enumerate() {
                for i in active_mask.iter_ones() {
                    if i < refs.len() && refs.row_kind(i) != FLAT_REF_NULL {
                        let _ = results[m].set(i, true);
                    }
                }
            }
            return Ok(results);
        }

        // Pass 1: Scan active inline rows + discover external pack_idxs & L0 local chunks.
        let total_active_rows: usize = mb_inputs.iter().map(|(_, mask)| mask.count_ones()).sum();
        let threads = read_threads.clamp(1, MAX_PARALLEL_THREADS);
        let mut matcher: Option<NeedleMatcher> = None;
        let mut external_pack_idxs = BTreeSet::new();
        let mut has_l0_chunks = false;

        let (mut results, active_chunk_rows): (Vec<Bitmap>, Vec<Arc<Vec<usize>>>) = if threads > 1
            && !in_parallel_scope()
            && mb_inputs.len() >= 2
            && total_active_rows >= MULTI_MB_PARALLEL_MIN_ROWS
        {
            let tasks: Vec<(Arc<FlatPayloadRefs>, Bitmap)> = mb_inputs
                .iter()
                .map(|(refs, mask)| (Arc::clone(refs), (*mask).clone()))
                .collect();
            let needle_arc: Arc<[u8]> = Arc::from(needle);
            let cancel_opt = cancel.map(Arc::clone);
            let workers = threads.min(tasks.len());
            let per_mb = parallel_map_in_order_static_with_ctx(
                (needle_arc, case_insensitive, cancel_opt),
                tasks,
                workers,
                |(needle_ctx, ci, cancel_ctx), worker| {
                    worker.run_with_init(
                        || Ok(None::<NeedleMatcher>),
                        |matcher_opt, (refs, active_mask)| {
                            if cancel_ctx.as_ref().is_some_and(|c| c.is_cancelled()) {
                                return Err(FormatError::Cancelled);
                            }
                            Ok(scan_mb_pass1(
                                &refs,
                                &active_mask,
                                needle_ctx,
                                *ci,
                                matcher_opt,
                            ))
                        },
                    )
                },
            )?;
            let mut results_vec = Vec::with_capacity(per_mb.len());
            let mut chunk_rows_vec = Vec::with_capacity(per_mb.len());
            for (bm, chunk_rows, ext_packs, mb_has_l0) in per_mb {
                results_vec.push(bm);
                chunk_rows_vec.push(Arc::new(chunk_rows));
                for pidx in ext_packs {
                    external_pack_idxs.insert(pidx);
                }
                has_l0_chunks |= mb_has_l0;
            }
            (results_vec, chunk_rows_vec)
        } else {
            let mut results_vec = Vec::with_capacity(mb_inputs.len());
            let mut chunk_rows_vec = Vec::with_capacity(mb_inputs.len());
            for (refs, active_mask) in mb_inputs {
                if cancel.is_some_and(|c| c.is_cancelled()) {
                    return Err(FormatError::Cancelled);
                }
                let (bm, chunk_rows, ext_packs, mb_has_l0) =
                    scan_mb_pass1(refs, active_mask, needle, case_insensitive, &mut matcher);
                results_vec.push(bm);
                chunk_rows_vec.push(Arc::new(chunk_rows));
                for pidx in ext_packs {
                    external_pack_idxs.insert(pidx);
                }
                has_l0_chunks |= mb_has_l0;
            }
            (results_vec, chunk_rows_vec)
        };

        if external_pack_idxs.is_empty() && !has_l0_chunks {
            return Ok(results);
        }

        let all_mb_refs: Vec<Arc<FlatPayloadRefs>> =
            mb_inputs.iter().map(|(refs, _)| Arc::clone(refs)).collect();
        let multi_pack = external_pack_idxs.len() > 1;
        for (pack_pos, pack_idx) in external_pack_idxs.into_iter().enumerate() {
            if cancel.is_some_and(|c| c.is_cancelled()) {
                return Err(FormatError::Cancelled);
            }
            let pack_id = *self
                .meta
                .schema_meta
                .pack_ids
                .get(pack_idx as usize)
                .ok_or(FormatError::Corrupt {
                    reason: "payload ref pack_idx out of bounds",
                })?;
            if let Some(hint) = self.meta.schema_meta.pack_hints.get(pack_idx as usize)
                && pack_hint_short_circuits_all(hint, needle, case_insensitive)
            {
                let pack_chunk_count = hint.chunk_count as usize;
                let no_edges = !hint.has_edges;
                for (m, (refs, _)) in mb_inputs.iter().enumerate() {
                    validate_pack_refs_against_bounds(
                        refs,
                        &active_chunk_rows[m],
                        pack_idx,
                        pack_chunk_count,
                        no_edges,
                    )?;
                }
                continue;
            }
            let pack = self.resolve_pack(pack_id)?;
            if pack_short_circuits_all(&pack, needle, case_insensitive)? {
                let pack_chunk_count = pack.toc().chunks.len();
                let no_edges = pack.postscript().edge_table_len == 0;
                for (m, (refs, _)) in mb_inputs.iter().enumerate() {
                    validate_pack_refs_against_bounds(
                        refs,
                        &active_chunk_rows[m],
                        pack_idx,
                        pack_chunk_count,
                        no_edges,
                    )?;
                }
                continue;
            }

            let filtered_rows: Vec<Arc<Vec<usize>>>;
            let pack_chunk_rows_slice: &[Arc<Vec<usize>>] = if !multi_pack || pack_pos == 0 {
                &active_chunk_rows
            } else {
                filtered_rows = active_chunk_rows
                    .iter()
                    .enumerate()
                    .map(|(m, rows)| {
                        let rem: Vec<usize> = rows
                            .iter()
                            .copied()
                            .filter(|&r| !results[m].get(r))
                            .collect();
                        Arc::new(rem)
                    })
                    .collect();
                &filtered_rows
            };

            let bms = search_pack_rows_flat_multi_chunk_rows_with_threads(
                &pack,
                &all_mb_refs,
                pack_chunk_rows_slice,
                pack_idx,
                needle,
                case_insensitive,
                read_threads,
                retain.map(|r| (pack_id, r)),
                cancel,
            )?;
            for (m, bm) in bms.into_iter().enumerate() {
                for bit in bm.iter_ones() {
                    let _ = results[m].set(bit, true);
                }
            }
        }

        if has_l0_chunks {
            let l0 = l0_local.ok_or(FormatError::Corrupt {
                reason: "missing L0 local payload region for chunked L0 row",
            })?;
            let matcher_ref =
                matcher.get_or_insert_with(|| NeedleMatcher::new(needle, case_insensitive));
            eval_l0_local_chunks_substring(
                l0,
                &all_mb_refs,
                &active_chunk_rows,
                needle,
                case_insensitive,
                matcher_ref,
                read_threads,
                cancel,
                &mut results,
            )?;
        }

        Ok(results)
    }
}

pub(crate) fn validate_pack_refs_against_bounds(
    refs: &FlatPayloadRefs,
    rows: &[usize],
    pack_idx: u16,
    pack_chunk_count: usize,
    no_edges: bool,
) -> Result<(), FormatError> {
    for &r in rows {
        let (ps, cs) = refs.chunk_refs(r);
        let mut pack_refs = 0usize;
        for (&p, &cid) in ps.iter().zip(cs.iter()) {
            if p == pack_idx {
                if (cid as usize) >= pack_chunk_count {
                    return Err(FormatError::Corrupt {
                        reason: "payload ref chunk_id out of pack bounds",
                    });
                }
                pack_refs += 1;
                if no_edges && pack_refs > 1 {
                    return Err(FormatError::Corrupt {
                        reason: "multi-chunk row references pack without edge table",
                    });
                }
            }
        }
    }
    Ok(())
}

pub(crate) fn scan_mb_pass1(
    refs: &FlatPayloadRefs,
    active_mask: &Bitmap,
    needle: &[u8],
    case_insensitive: bool,
    matcher: &mut Option<NeedleMatcher>,
) -> (Bitmap, Vec<usize>, Vec<u16>, bool) {
    let mut bm = Bitmap::new_zeroed(refs.len());
    let mut chunk_rows = Vec::new();
    let mut ext_packs: Vec<u16> = Vec::new();
    let mut last_ext_pack: Option<u16> = None;
    let mut has_l0 = false;

    for i in active_mask.iter_ones() {
        if i >= refs.len() {
            break;
        }
        match refs.row_kind(i) {
            FLAT_REF_NULL => {}
            FLAT_REF_INLINE => {
                let m_state =
                    matcher.get_or_insert_with(|| NeedleMatcher::new(needle, case_insensitive));
                if m_state.matches(refs.inline_bytes(i)) {
                    let _ = bm.set(i, true);
                }
            }
            FLAT_REF_CHUNKS => {
                chunk_rows.push(i);
                let (ps, _) = refs.chunk_refs(i);
                for &pidx in ps {
                    if pidx == L0_LOCAL_PACK_IDX {
                        has_l0 = true;
                    } else if last_ext_pack != Some(pidx) {
                        last_ext_pack = Some(pidx);
                        if !ext_packs.contains(&pidx) {
                            ext_packs.push(pidx);
                        }
                    }
                }
            }
            _ => {}
        }
    }

    (bm, chunk_rows, ext_packs, has_l0)
}

const L0_PARALLEL_MIN_FRAMES: usize = 4;
const L0_PARALLEL_MIN_RAW_BYTES: usize = 1024 * 1024;
const L0_FLAT_BUCKET_MIN_ENTRIES: usize = 128;

type L0ChunkRow = (u32, usize, usize);
type L0FrameTask = (u32, Vec<L0ChunkRow>);

enum L0FrameBuckets {
    Flat(Vec<Vec<L0ChunkRow>>),
    Map(BTreeMap<u32, Vec<L0ChunkRow>>),
}

impl L0FrameBuckets {
    #[inline]
    fn push(&mut self, fid: u32, entry: L0ChunkRow) -> Result<(), FormatError> {
        match self {
            Self::Flat(buckets) => {
                let bucket = buckets.get_mut(fid as usize).ok_or(FormatError::Corrupt {
                    reason: "L0 frame_id out of bounds",
                })?;
                bucket.push(entry);
            }
            Self::Map(buckets) => {
                buckets.entry(fid).or_default().push(entry);
            }
        }
        Ok(())
    }

    #[inline]
    fn is_empty(&self) -> bool {
        match self {
            Self::Flat(buckets) => buckets.iter().all(Vec::is_empty),
            Self::Map(buckets) => buckets.is_empty(),
        }
    }

    fn into_tasks(self, frames: &[(u64, u32, u32)]) -> (Vec<L0FrameTask>, usize) {
        let mut frame_tasks = Vec::new();
        let mut total_raw_bytes = 0usize;
        match self {
            Self::Flat(buckets) => {
                for (fid, rows) in buckets.into_iter().enumerate() {
                    if !rows.is_empty() {
                        if let Some(&(_, _, raw_len)) = frames.get(fid) {
                            total_raw_bytes = total_raw_bytes.saturating_add(raw_len as usize);
                        }
                        frame_tasks.push((fid as u32, rows));
                    }
                }
            }
            Self::Map(buckets) => {
                frame_tasks.reserve(buckets.len());
                for (fid, rows) in buckets {
                    if let Some(&(_, _, raw_len)) = frames.get(fid as usize) {
                        total_raw_bytes = total_raw_bytes.saturating_add(raw_len as usize);
                    }
                    frame_tasks.push((fid, rows));
                }
            }
        }
        (frame_tasks, total_raw_bytes)
    }
}

fn scan_l0_single_frame(
    l0: &ParsedL0Payload,
    fid: u32,
    mut cid_rows: Vec<L0ChunkRow>,
    matcher: &mut NeedleMatcher,
    decompressor: &mut PackFrameDecompressor<'static>,
) -> Result<Vec<(usize, usize)>, FormatError> {
    let decoded = l0.decompress_frame_into(fid, decompressor)?;
    cid_rows.sort_unstable_by_key(|&(cid, _, _)| cid);
    let mut unique_chunks: Vec<(u32, usize, usize)> = Vec::new();
    let mut unique_ranges: Vec<(usize, usize)> = Vec::new();
    let mut idx = 0usize;
    while idx < cid_rows.len() {
        let cid = cid_rows[idx].0;
        let loc = l0.chunks.get(cid as usize).ok_or(FormatError::Corrupt {
            reason: "L0 chunk slice out of frame bounds",
        })?;
        let s = loc.offset_in_frame as usize;
        let e = s
            .checked_add(loc.raw_len as usize)
            .ok_or(FormatError::Corrupt {
                reason: "L0 chunk slice out of frame bounds",
            })?;
        if e > decoded.len() {
            return Err(FormatError::Corrupt {
                reason: "L0 chunk slice out of frame bounds",
            });
        }
        let rs = idx;
        while idx < cid_rows.len() && cid_rows[idx].0 == cid {
            idx += 1;
        }
        unique_chunks.push((cid, s, e));
        unique_ranges.push((rs, idx));
    }
    let mut matched_cids = Vec::new();
    matcher.scan_frame_chunks(decoded, &unique_chunks, &mut matched_cids);
    let mut hits = Vec::new();
    let mut u_idx = 0usize;
    for mcid in matched_cids {
        while u_idx < unique_chunks.len() && unique_chunks[u_idx].0 != mcid {
            u_idx += 1;
        }
        if u_idx < unique_chunks.len() {
            let (rs, re) = unique_ranges[u_idx];
            for &(_, m, r) in &cid_rows[rs..re] {
                hits.push((m, r));
            }
            u_idx += 1;
        }
    }
    Ok(hits)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn eval_l0_local_chunks_substring(
    l0: &ParsedL0Payload,
    mb_refs: &[Arc<FlatPayloadRefs>],
    active_chunk_rows: &[Arc<Vec<usize>>],
    needle: &[u8],
    case_insensitive: bool,
    matcher: &mut NeedleMatcher,
    read_threads: usize,
    cancel: Option<&Arc<dyn CancelFlag>>,
    results: &mut [Bitmap],
) -> Result<(), FormatError> {
    if cancel.is_some_and(|c| c.is_cancelled()) {
        return Err(FormatError::Cancelled);
    }
    if mb_refs.len() != active_chunk_rows.len() || mb_refs.len() != results.len() {
        return Err(FormatError::Corrupt {
            reason: "L0 local substring input length mismatch",
        });
    }

    let probes = extract_needle_trigram_probes(needle, case_insensitive);
    let frame_ok: Vec<bool> = (0..l0.frame_count())
        .map(|fid| l0.frame_may_match(fid as u32, &probes))
        .collect();

    let candidate_rows: usize = active_chunk_rows.iter().map(|v| v.len()).sum();
    let use_flat = !l0.frames.is_empty()
        && candidate_rows >= L0_FLAT_BUCKET_MIN_ENTRIES
        && l0.frames.len() <= candidate_rows.saturating_mul(4);
    let mut buckets = if use_flat {
        L0FrameBuckets::Flat(vec![Vec::new(); l0.frames.len()])
    } else {
        L0FrameBuckets::Map(BTreeMap::new())
    };
    let mut multi_chunk_rows: Vec<(usize, usize)> = Vec::new();

    for (m, refs) in mb_refs.iter().enumerate() {
        for &r in active_chunk_rows[m].iter() {
            if r >= refs.len() {
                continue;
            }
            if results[m].get(r) {
                continue;
            }
            let (ps, cs) = refs.chunk_refs(r);
            if ps.first().copied() != Some(L0_LOCAL_PACK_IDX) {
                continue;
            }
            for &cid in cs {
                if (cid as usize) >= l0.chunks.len() {
                    return Err(FormatError::Corrupt {
                        reason: "L0 chunk_id out of bounds",
                    });
                }
            }
            if cs.len() == 1 {
                let cid = cs[0];
                let fid = l0.chunks[cid as usize].frame_id;
                if frame_ok[fid as usize] {
                    buckets.push(fid, (cid, m, r))?;
                }
            } else if cs.len() > 1 {
                multi_chunk_rows.push((m, r));
            }
        }
    }

    if buckets.is_empty() && multi_chunk_rows.is_empty() {
        return Ok(());
    }

    let (frame_tasks, total_raw_bytes) = buckets.into_tasks(&l0.frames);
    let threads = read_threads.clamp(1, MAX_PARALLEL_THREADS);
    if threads > 1
        && !in_parallel_scope()
        && frame_tasks.len() >= 2
        && (frame_tasks.len() >= L0_PARALLEL_MIN_FRAMES
            || total_raw_bytes >= L0_PARALLEL_MIN_RAW_BYTES)
    {
        let l0_arc = l0.clone();
        let needle_arc: Arc<[u8]> = Arc::from(needle);
        let cancel_opt = cancel.map(Arc::clone);
        let workers = threads.min(frame_tasks.len());
        let all_hits = parallel_map_in_order_static_with_ctx(
            (l0_arc, needle_arc, case_insensitive, cancel_opt),
            frame_tasks,
            workers,
            |(l0_ctx, needle_ctx, ci, cancel_ctx), worker| {
                worker.run_with_init(
                    || {
                        Ok((
                            NeedleMatcher::new(needle_ctx, *ci),
                            PackFrameDecompressor::new(),
                        ))
                    },
                    |(m_state, decomp), (fid, cid_rows)| {
                        if cancel_ctx.as_ref().is_some_and(|c| c.is_cancelled()) {
                            return Err(FormatError::Cancelled);
                        }
                        scan_l0_single_frame(l0_ctx, fid, cid_rows, m_state, decomp)
                    },
                )
            },
        )?;
        for hits in all_hits {
            for (m, r) in hits {
                let _ = results[m].set(r, true);
            }
        }
    } else {
        let mut decomp = PackFrameDecompressor::new();
        for (fid, cid_rows) in frame_tasks {
            if cancel.is_some_and(|c| c.is_cancelled()) {
                return Err(FormatError::Cancelled);
            }
            let hits = scan_l0_single_frame(l0, fid, cid_rows, matcher, &mut decomp)?;
            for (m, r) in hits {
                let _ = results[m].set(r, true);
            }
        }
    }

    // Reconstruct rare multi-chunk L0 rows row-by-row with a reusable decompressor and 1-frame cache.
    if !multi_chunk_rows.is_empty() {
        let mut decomp = PackFrameDecompressor::new();
        let mut cached_fid: Option<u32> = None;
        let mut cached_buf: Vec<u8> = Vec::new();
        let mut buf: Vec<u8> = Vec::new();
        for (m, r) in multi_chunk_rows {
            if cancel.is_some_and(|c| c.is_cancelled()) {
                return Err(FormatError::Cancelled);
            }
            let (_, cs) = mb_refs[m].chunk_refs(r);
            buf.clear();
            for &cid in cs {
                let loc = l0.chunks[cid as usize];
                let next_len = buf.len().checked_add(loc.raw_len as usize).ok_or(
                    FormatError::BoundsExceeded {
                        reason: "L0 payload exceeds MAX_ROW_PAYLOAD_BYTES",
                    },
                )?;
                if next_len > MAX_ROW_PAYLOAD_BYTES {
                    return Err(FormatError::BoundsExceeded {
                        reason: "L0 payload exceeds MAX_ROW_PAYLOAD_BYTES",
                    });
                }
                if cached_fid != Some(loc.frame_id) {
                    let decoded = l0.decompress_frame_into(loc.frame_id, &mut decomp)?;
                    cached_buf.clear();
                    cached_buf.extend_from_slice(decoded);
                    cached_fid = Some(loc.frame_id);
                }
                let s = loc.offset_in_frame as usize;
                let e = s + loc.raw_len as usize;
                let slice = cached_buf.get(s..e).ok_or(FormatError::Corrupt {
                    reason: "L0 chunk slice out of frame bounds",
                })?;
                buf.extend_from_slice(slice);
            }
            if matcher.matches(&buf) {
                let _ = results[m].set(r, true);
            }
        }
    }

    Ok(())
}

pub(crate) fn clone_decoded_p1_for_wave(
    src: &HashMap<usize, DecodedPhase1>,
) -> HashMap<usize, DecodedPhase1> {
    let mut out = HashMap::with_capacity(src.len());
    for (&k, v) in src {
        match v {
            DecodedPhase1::Col(c) => {
                out.insert(k, DecodedPhase1::Col(c.clone()));
            }
            DecodedPhase1::FlatPayloadRefs(r) => {
                out.insert(k, DecodedPhase1::FlatPayloadRefs(Arc::clone(r)));
            }
            DecodedPhase1::SelectedPayloadRefs(s) => {
                out.insert(k, DecodedPhase1::SelectedPayloadRefs(s.clone()));
            }
            DecodedPhase1::ShreddedSub(_) | DecodedPhase1::OuterNulls(_) => {}
        }
    }
    out
}

fn finish_payload_column(
    dt: &PhysicalType,
    offsets: Vec<u32>,
    data_bytes: Vec<u8>,
    nulls: Bitmap,
) -> Result<DecodedColumn, FormatError> {
    let flat_data = match dt {
        PhysicalType::Binary => {
            DecodedFlat::Binary(BinaryBuffer::from_monotonic_parts(offsets, data_bytes))
        }
        PhysicalType::Utf8 => {
            DecodedFlat::Utf8Raw(RawUtf8Buffer::from_monotonic_parts(offsets, data_bytes))
        }
        _ => {
            return Err(FormatError::SchemaMismatch {
                reason: "ExternalPayload column must be PhysicalType::Utf8 or PhysicalType::Binary",
            });
        }
    };
    let nulls_opt = if nulls.all_ones() { None } else { Some(nulls) };
    Ok(DecodedColumn::Flat(DecodedFlatColumn::try_new(
        flat_data, nulls_opt,
    )?))
}

fn measure_payload_row(
    row: &PayloadRefRow,
    row_idx: usize,
    nulls: &mut Bitmap,
    offsets: &mut Vec<u32>,
    total_decoded: &mut usize,
    active_non_null_rows: &mut usize,
    resolved_chunks: &ResolvedChunks,
) -> Result<(), FormatError> {
    match row {
        PayloadRefRow::Null => {
            offsets.push(*total_decoded as u32);
        }
        PayloadRefRow::Inline(bytes) => {
            *total_decoded =
                total_decoded
                    .checked_add(bytes.len())
                    .ok_or(FormatError::BoundsExceeded {
                        reason: "decoded payload column overflows usize",
                    })?;
            if *total_decoded > MAX_BATCH_DECODED_BYTES {
                return Err(FormatError::BoundsExceeded {
                    reason: "decoded payload column exceeds MAX_BATCH_DECODED_BYTES",
                });
            }
            let next_off =
                u32::try_from(*total_decoded).map_err(|_| FormatError::BoundsExceeded {
                    reason: "payload column exceeds u32::MAX",
                })?;
            let _ = nulls.set(row_idx, true);
            *active_non_null_rows += 1;
            offsets.push(next_off);
        }
        PayloadRefRow::Chunks(chunks) => {
            let mut row_len = 0usize;
            for &(pidx, cid) in chunks {
                let chunk = resolved_chunks.get(pidx, cid).ok_or(FormatError::Corrupt {
                    reason: "missing resolved payload chunk",
                })?;
                row_len = row_len
                    .checked_add(chunk.len())
                    .ok_or(FormatError::BoundsExceeded {
                        reason: "row payload byte size overflow",
                    })?;
                if row_len > MAX_ROW_PAYLOAD_BYTES {
                    return Err(FormatError::BoundsExceeded {
                        reason: "reconstructed row payload exceeds MAX_ROW_PAYLOAD_BYTES",
                    });
                }
                *total_decoded =
                    total_decoded
                        .checked_add(chunk.len())
                        .ok_or(FormatError::BoundsExceeded {
                            reason: "decoded payload column overflows usize",
                        })?;
                if *total_decoded > MAX_BATCH_DECODED_BYTES {
                    return Err(FormatError::BoundsExceeded {
                        reason: "decoded payload column exceeds MAX_BATCH_DECODED_BYTES",
                    });
                }
            }
            let next_off =
                u32::try_from(*total_decoded).map_err(|_| FormatError::BoundsExceeded {
                    reason: "payload column exceeds u32::MAX",
                })?;
            let _ = nulls.set(row_idx, true);
            *active_non_null_rows += 1;
            offsets.push(next_off);
        }
    }
    Ok(())
}

fn extend_payload_row_into_vec(
    row: &PayloadRefRow,
    resolved_chunks: &ResolvedChunks,
    out: &mut Vec<u8>,
) -> Result<(), FormatError> {
    match row {
        PayloadRefRow::Null => {}
        PayloadRefRow::Inline(bytes) => {
            out.extend_from_slice(bytes);
        }
        PayloadRefRow::Chunks(chunks) => {
            for &(pidx, cid) in chunks {
                let chunk = resolved_chunks.get(pidx, cid).ok_or(FormatError::Corrupt {
                    reason: "missing resolved payload chunk",
                })?;
                out.extend_from_slice(chunk);
            }
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn measure_flat_row(
    refs: &FlatPayloadRefs,
    src_row: usize,
    dst_row: usize,
    nulls: &mut Bitmap,
    offsets: &mut Vec<u32>,
    total_decoded: &mut usize,
    active_non_null_rows: &mut usize,
    resolved_chunks: &ResolvedChunks,
) -> Result<(), FormatError> {
    match refs.row_kind(src_row) {
        FLAT_REF_NULL => {
            offsets.push(*total_decoded as u32);
        }
        FLAT_REF_INLINE => {
            let len = refs.inline_bytes(src_row).len();
            *total_decoded = total_decoded
                .checked_add(len)
                .ok_or(FormatError::BoundsExceeded {
                    reason: "decoded payload column overflows usize",
                })?;
            if *total_decoded > MAX_BATCH_DECODED_BYTES {
                return Err(FormatError::BoundsExceeded {
                    reason: "decoded payload column exceeds MAX_BATCH_DECODED_BYTES",
                });
            }
            let next_off =
                u32::try_from(*total_decoded).map_err(|_| FormatError::BoundsExceeded {
                    reason: "payload column exceeds u32::MAX",
                })?;
            let _ = nulls.set(dst_row, true);
            *active_non_null_rows += 1;
            offsets.push(next_off);
        }
        FLAT_REF_CHUNKS => {
            let mut row_len = 0usize;
            let (ps, cs) = refs.chunk_refs(src_row);
            for (&pidx, &cid) in ps.iter().zip(cs.iter()) {
                let chunk = resolved_chunks.get(pidx, cid).ok_or(FormatError::Corrupt {
                    reason: "missing resolved payload chunk during column reconstruction",
                })?;
                row_len = row_len
                    .checked_add(chunk.len())
                    .ok_or(FormatError::BoundsExceeded {
                        reason: "row payload byte size overflow",
                    })?;
                if row_len > MAX_ROW_PAYLOAD_BYTES {
                    return Err(FormatError::BoundsExceeded {
                        reason: "reconstructed row payload exceeds MAX_ROW_PAYLOAD_BYTES",
                    });
                }
                *total_decoded =
                    total_decoded
                        .checked_add(chunk.len())
                        .ok_or(FormatError::BoundsExceeded {
                            reason: "decoded payload column overflows usize",
                        })?;
                if *total_decoded > MAX_BATCH_DECODED_BYTES {
                    return Err(FormatError::BoundsExceeded {
                        reason: "decoded payload column exceeds MAX_BATCH_DECODED_BYTES",
                    });
                }
            }
            let next_off =
                u32::try_from(*total_decoded).map_err(|_| FormatError::BoundsExceeded {
                    reason: "payload column exceeds u32::MAX",
                })?;
            let _ = nulls.set(dst_row, true);
            *active_non_null_rows += 1;
            offsets.push(next_off);
        }
        _ => {
            offsets.push(*total_decoded as u32);
        }
    }
    Ok(())
}

pub(super) fn reconstruct_payload_column_from_flat(
    refs: &FlatPayloadRefs,
    active_mask: &Bitmap,
    resolved_chunks: &ResolvedChunks,
    dt: &PhysicalType,
) -> Result<DecodedColumn, FormatError> {
    reconstruct_payload_column_from_flat_with_opts(refs, active_mask, false, resolved_chunks, dt)
}

pub(super) fn reconstruct_payload_column_from_flat_with_opts(
    refs: &FlatPayloadRefs,
    active_mask: &Bitmap,
    fill_masked_empty: bool,
    resolved_chunks: &ResolvedChunks,
    dt: &PhysicalType,
) -> Result<DecodedColumn, FormatError> {
    let row_count = refs.len();
    let mut offsets = Vec::with_capacity(row_count + 1);
    offsets.push(0u32);
    let mut nulls = Bitmap::new_zeroed(row_count);
    let mut total_decoded = 0usize;
    let mut active_non_null_rows = 0usize;

    if !fill_masked_empty && !active_mask.all_ones() {
        for r in active_mask.iter_ones() {
            if r >= row_count {
                break;
            }
            if offsets.len() <= r {
                offsets.resize(r + 1, total_decoded as u32);
            }
            measure_flat_row(
                refs,
                r,
                r,
                &mut nulls,
                &mut offsets,
                &mut total_decoded,
                &mut active_non_null_rows,
                resolved_chunks,
            )?;
        }
        if offsets.len() < row_count + 1 {
            offsets.resize(row_count + 1, total_decoded as u32);
        }
    } else {
        for r in 0..row_count {
            if !active_mask.get(r) {
                if fill_masked_empty {
                    let _ = nulls.set(r, true);
                    active_non_null_rows += 1;
                }
                offsets.push(total_decoded as u32);
                continue;
            }
            measure_flat_row(
                refs,
                r,
                r,
                &mut nulls,
                &mut offsets,
                &mut total_decoded,
                &mut active_non_null_rows,
                resolved_chunks,
            )?;
        }
    }

    if active_non_null_rows == 0 {
        return DecodedColumn::try_new_const(ScalarValue::Null(dt.clone()), row_count);
    }

    let mut data_bytes = Vec::with_capacity(total_decoded);
    if !fill_masked_empty && !active_mask.all_ones() {
        for r in active_mask.iter_ones() {
            if r >= row_count {
                break;
            }
            match refs.row_kind(r) {
                FLAT_REF_INLINE => data_bytes.extend_from_slice(refs.inline_bytes(r)),
                FLAT_REF_CHUNKS => {
                    let (ps, cs) = refs.chunk_refs(r);
                    for (&pidx, &cid) in ps.iter().zip(cs.iter()) {
                        let chunk = resolved_chunks.get(pidx, cid).ok_or(FormatError::Corrupt {
                            reason: "missing resolved payload chunk during column reconstruction",
                        })?;
                        data_bytes.extend_from_slice(chunk);
                    }
                }
                _ => {}
            }
        }
    } else {
        for r in 0..row_count {
            if !active_mask.get(r) {
                continue;
            }
            match refs.row_kind(r) {
                FLAT_REF_INLINE => data_bytes.extend_from_slice(refs.inline_bytes(r)),
                FLAT_REF_CHUNKS => {
                    let (ps, cs) = refs.chunk_refs(r);
                    for (&pidx, &cid) in ps.iter().zip(cs.iter()) {
                        let chunk = resolved_chunks.get(pidx, cid).ok_or(FormatError::Corrupt {
                            reason: "missing resolved payload chunk during column reconstruction",
                        })?;
                        data_bytes.extend_from_slice(chunk);
                    }
                }
                _ => {}
            }
        }
    }

    finish_payload_column(dt, offsets, data_bytes, nulls)
}

pub(super) fn reconstruct_payload_column_selected(
    row_count: usize,
    selected: &[(usize, PayloadRefRow)],
    active_mask: &Bitmap,
    resolved_chunks: &ResolvedChunks,
    dt: &PhysicalType,
) -> Result<DecodedColumn, FormatError> {
    reconstruct_payload_column_selected_with_opts(
        row_count,
        selected,
        active_mask,
        false,
        resolved_chunks,
        dt,
    )
}

pub(super) fn reconstruct_payload_column_selected_with_opts(
    row_count: usize,
    selected: &[(usize, PayloadRefRow)],
    active_mask: &Bitmap,
    fill_masked_empty: bool,
    resolved_chunks: &ResolvedChunks,
    dt: &PhysicalType,
) -> Result<DecodedColumn, FormatError> {
    let mut offsets = Vec::with_capacity(row_count + 1);
    offsets.push(0u32);
    let mut nulls = Bitmap::new_zeroed(row_count);
    let mut total_decoded = 0usize;
    let mut active_non_null_rows = 0usize;

    if !fill_masked_empty {
        let mut prev_r: Option<usize> = None;
        for &(r, ref row) in selected {
            if r >= row_count {
                break;
            }
            if prev_r == Some(r) || !active_mask.get(r) {
                continue;
            }
            prev_r = Some(r);
            if offsets.len() <= r {
                offsets.resize(r + 1, total_decoded as u32);
            }
            measure_payload_row(
                row,
                r,
                &mut nulls,
                &mut offsets,
                &mut total_decoded,
                &mut active_non_null_rows,
                resolved_chunks,
            )?;
        }
        if offsets.len() < row_count + 1 {
            offsets.resize(row_count + 1, total_decoded as u32);
        }
    } else {
        let mut sel_idx = 0usize;
        for r in 0..row_count {
            while sel_idx < selected.len() && selected[sel_idx].0 < r {
                sel_idx += 1;
            }
            if !active_mask.get(r) {
                if sel_idx < selected.len() && selected[sel_idx].0 == r {
                    sel_idx += 1;
                }
                let _ = nulls.set(r, true);
                active_non_null_rows += 1;
                offsets.push(total_decoded as u32);
                continue;
            }
            if sel_idx < selected.len() && selected[sel_idx].0 == r {
                let row = &selected[sel_idx].1;
                sel_idx += 1;
                measure_payload_row(
                    row,
                    r,
                    &mut nulls,
                    &mut offsets,
                    &mut total_decoded,
                    &mut active_non_null_rows,
                    resolved_chunks,
                )?;
            } else {
                offsets.push(total_decoded as u32);
            }
        }
    }

    if active_non_null_rows == 0 {
        return DecodedColumn::try_new_const(ScalarValue::Null(dt.clone()), row_count);
    }

    let mut data_bytes = Vec::with_capacity(total_decoded);
    let mut s_idx = 0usize;
    let mut prev_r: Option<usize> = None;
    while s_idx < selected.len() && selected[s_idx].0 < row_count {
        let (r, ref row) = selected[s_idx];
        s_idx += 1;
        if prev_r == Some(r) || !active_mask.get(r) {
            continue;
        }
        prev_r = Some(r);
        extend_payload_row_into_vec(row, resolved_chunks, &mut data_bytes)?;
    }

    finish_payload_column(dt, offsets, data_bytes, nulls)
}

pub(super) fn reconstruct_payload_column_take_from_flat(
    refs: &FlatPayloadRefs,
    local_indices: &[usize],
    resolved_chunks: &ResolvedChunks,
    dt: &PhysicalType,
) -> Result<DecodedColumn, FormatError> {
    if local_indices.is_empty() {
        return Ok(DecodedColumn::Flat(DecodedFlatColumn::empty(dt)));
    }
    let mb_row_count = refs.len();
    for &r in local_indices {
        if r >= mb_row_count {
            return Err(FormatError::Corrupt {
                reason: "take_rows local index out of bounds",
            });
        }
    }

    let out_len = local_indices.len();
    let mut offsets = Vec::with_capacity(out_len + 1);
    offsets.push(0u32);
    let mut nulls = Bitmap::new_zeroed(out_len);
    let mut total_decoded = 0usize;
    let mut active_non_null_rows = 0usize;

    for (out_idx, &r) in local_indices.iter().enumerate() {
        measure_flat_row(
            refs,
            r,
            out_idx,
            &mut nulls,
            &mut offsets,
            &mut total_decoded,
            &mut active_non_null_rows,
            resolved_chunks,
        )?;
    }

    if active_non_null_rows == 0 {
        return DecodedColumn::try_new_const(ScalarValue::Null(dt.clone()), out_len);
    }

    let mut data_bytes = Vec::with_capacity(total_decoded);
    for &r in local_indices {
        match refs.row_kind(r) {
            FLAT_REF_INLINE => data_bytes.extend_from_slice(refs.inline_bytes(r)),
            FLAT_REF_CHUNKS => {
                let (ps, cs) = refs.chunk_refs(r);
                for (&pidx, &cid) in ps.iter().zip(cs.iter()) {
                    let chunk = resolved_chunks.get(pidx, cid).ok_or(FormatError::Corrupt {
                        reason: "missing resolved payload chunk during column reconstruction",
                    })?;
                    data_bytes.extend_from_slice(chunk);
                }
            }
            _ => {}
        }
    }

    finish_payload_column(dt, offsets, data_bytes, nulls)
}

pub(super) fn reconstruct_payload_column_take_selected(
    mb_row_count: usize,
    selected: &[(usize, PayloadRefRow)],
    local_indices: &[usize],
    resolved_chunks: &ResolvedChunks,
    dt: &PhysicalType,
) -> Result<DecodedColumn, FormatError> {
    if local_indices.is_empty() {
        return Ok(DecodedColumn::Flat(DecodedFlatColumn::empty(dt)));
    }
    for &r in local_indices {
        if r >= mb_row_count {
            return Err(FormatError::Corrupt {
                reason: "take_rows local index out of bounds",
            });
        }
    }

    let lookup_selected =
        |r: usize, sel_idx: &mut usize, prev_r: &mut usize| -> Option<&PayloadRefRow> {
            if r < *prev_r {
                *sel_idx = selected.partition_point(|&(sr, _)| sr < r);
            } else {
                while *sel_idx < selected.len() && selected[*sel_idx].0 < r {
                    *sel_idx += 1;
                }
            }
            *prev_r = r;
            if *sel_idx < selected.len() && selected[*sel_idx].0 == r {
                Some(&selected[*sel_idx].1)
            } else {
                None
            }
        };

    let out_len = local_indices.len();
    let mut offsets = Vec::with_capacity(out_len + 1);
    offsets.push(0u32);
    let mut nulls = Bitmap::new_zeroed(out_len);
    let mut total_decoded = 0usize;
    let mut active_non_null_rows = 0usize;
    let mut sel_idx = 0usize;
    let mut prev_r = 0usize;

    for (out_idx, &r) in local_indices.iter().enumerate() {
        if let Some(row) = lookup_selected(r, &mut sel_idx, &mut prev_r) {
            measure_payload_row(
                row,
                out_idx,
                &mut nulls,
                &mut offsets,
                &mut total_decoded,
                &mut active_non_null_rows,
                resolved_chunks,
            )?;
        } else {
            offsets.push(total_decoded as u32);
        }
    }

    if active_non_null_rows == 0 {
        return DecodedColumn::try_new_const(ScalarValue::Null(dt.clone()), out_len);
    }

    let mut data_bytes = Vec::with_capacity(total_decoded);
    let mut s_idx = 0usize;
    let mut p_r = 0usize;
    for &r in local_indices {
        if let Some(row) = lookup_selected(r, &mut s_idx, &mut p_r) {
            extend_payload_row_into_vec(row, resolved_chunks, &mut data_bytes)?;
        }
    }

    finish_payload_column(dt, offsets, data_bytes, nulls)
}

fn measure_l0_chunks_bytes(
    chunks: &[ChunkLoc],
    frames: &[(u64, u32, u32)],
    cids: &BTreeSet<u32>,
) -> Result<(usize, usize), FormatError> {
    let mut total_chunk_bytes = 0usize;
    let mut total_frame_bytes = 0usize;
    let mut seen_frames = BTreeSet::new();
    for &cid in cids {
        let loc = chunks.get(cid as usize).ok_or(FormatError::Corrupt {
            reason: "L0 chunk_id out of bounds",
        })?;
        total_chunk_bytes = total_chunk_bytes.saturating_add(loc.raw_len as usize);
        if seen_frames.insert(loc.frame_id) {
            let &(_, _, raw_len) =
                frames
                    .get(loc.frame_id as usize)
                    .ok_or(FormatError::Corrupt {
                        reason: "L0 frame_id out of bounds",
                    })?;
            total_frame_bytes = total_frame_bytes.saturating_add(raw_len as usize);
        }
    }
    Ok((total_chunk_bytes, total_frame_bytes))
}

fn check_l0_chunks_budget(
    chunks: &[ChunkLoc],
    frames: &[(u64, u32, u32)],
    cids: &[u32],
    total_chunk_bytes: &mut usize,
    total_frame_bytes: &mut usize,
) -> Result<(), FormatError> {
    let mut seen_chunks = BTreeSet::new();
    let mut seen_frames = BTreeSet::new();
    for &cid in cids {
        let loc = chunks.get(cid as usize).ok_or(FormatError::Corrupt {
            reason: "L0 chunk_id out of bounds",
        })?;
        if seen_chunks.insert(cid) {
            *total_chunk_bytes = total_chunk_bytes.checked_add(loc.raw_len as usize).ok_or(
                FormatError::BoundsExceeded {
                    reason: "L0 chunk decoded bytes overflow",
                },
            )?;
            if *total_chunk_bytes > MAX_BATCH_DECODED_BYTES {
                return Err(FormatError::BoundsExceeded {
                    reason: "requested L0 chunk bytes exceed MAX_BATCH_DECODED_BYTES",
                });
            }
        }
        if seen_frames.insert(loc.frame_id) {
            let &(_, _, raw_len) =
                frames
                    .get(loc.frame_id as usize)
                    .ok_or(FormatError::Corrupt {
                        reason: "L0 frame_id out of bounds",
                    })?;
            *total_frame_bytes = total_frame_bytes.checked_add(raw_len as usize).ok_or(
                FormatError::BoundsExceeded {
                    reason: "L0 frame decoded bytes overflow",
                },
            )?;
            if *total_frame_bytes > MAX_BATCH_DECODED_BYTES {
                return Err(FormatError::BoundsExceeded {
                    reason: "requested L0 frame bytes exceed MAX_BATCH_DECODED_BYTES",
                });
            }
        }
    }
    Ok(())
}

fn plan_l0_chunk_reads(
    chunks: &[ChunkLoc],
    frames: &[(u64, u32, u32)],
    cids: &[u32],
) -> Result<(BTreeSet<u32>, BTreeSet<u32>), FormatError> {
    let mut unique_cids = BTreeSet::new();
    let mut needed_frames = BTreeSet::new();
    let mut total_chunk_bytes = 0usize;
    let mut total_frame_bytes = 0usize;
    for &cid in cids {
        let loc = chunks.get(cid as usize).ok_or(FormatError::Corrupt {
            reason: "L0 chunk_id out of bounds",
        })?;
        if unique_cids.insert(cid) {
            total_chunk_bytes = total_chunk_bytes.checked_add(loc.raw_len as usize).ok_or(
                FormatError::BoundsExceeded {
                    reason: "L0 chunk decoded bytes overflow",
                },
            )?;
            if total_chunk_bytes > MAX_BATCH_DECODED_BYTES {
                return Err(FormatError::BoundsExceeded {
                    reason: "requested L0 chunk bytes exceed MAX_BATCH_DECODED_BYTES",
                });
            }
        }
        if needed_frames.insert(loc.frame_id) {
            let &(_, _, raw_len) =
                frames
                    .get(loc.frame_id as usize)
                    .ok_or(FormatError::Corrupt {
                        reason: "L0 frame_id out of bounds",
                    })?;
            total_frame_bytes = total_frame_bytes.checked_add(raw_len as usize).ok_or(
                FormatError::BoundsExceeded {
                    reason: "L0 frame decoded bytes overflow",
                },
            )?;
            if total_frame_bytes > MAX_BATCH_DECODED_BYTES {
                return Err(FormatError::BoundsExceeded {
                    reason: "requested L0 frame bytes exceed MAX_BATCH_DECODED_BYTES",
                });
            }
        }
    }
    Ok((unique_cids, needed_frames))
}

fn slice_l0_chunks_from_frames(
    chunks: &[ChunkLoc],
    unique_cids: &BTreeSet<u32>,
    decoded_frames: &HashMap<u32, Bytes>,
) -> Result<Vec<(u32, Bytes)>, FormatError> {
    let mut out = Vec::with_capacity(unique_cids.len());
    for &cid in unique_cids {
        let loc = chunks.get(cid as usize).ok_or(FormatError::Corrupt {
            reason: "L0 chunk_id out of bounds",
        })?;
        let frame_buf = decoded_frames
            .get(&loc.frame_id)
            .ok_or(FormatError::Corrupt {
                reason: "missing decompressed L0 frame",
            })?;
        let s = loc.offset_in_frame as usize;
        let e = s
            .checked_add(loc.raw_len as usize)
            .ok_or(FormatError::BoundsExceeded {
                reason: "L0 chunk slice end overflow",
            })?;
        if e > frame_buf.len() {
            return Err(FormatError::Corrupt {
                reason: "L0 chunk slice out of frame bounds",
            });
        }
        out.push((cid, frame_buf.slice(s..e)));
    }
    Ok(out)
}

pub(crate) struct L0HeaderInfo {
    pub(crate) frame_count: usize,
    pub(crate) chunk_count: usize,
    pub(crate) frame_bloom_bytes: usize,
    pub(crate) frame_blooms_off: usize,
    pub(crate) dir_bytes: usize,
}

#[derive(Clone)]
pub(crate) struct L0PayloadDir {
    pub(crate) frames: Arc<[(u64, u32, u32)]>,
    pub(crate) chunks: Arc<[ChunkLoc]>,
}

impl L0PayloadDir {
    pub(crate) fn parse_header(hdr: &[u8], region_len: u64) -> Result<L0HeaderInfo, FormatError> {
        if hdr.len() < 16 || hdr[0..4] != L0_PAYLOAD_DIR_MAGIC {
            return Err(FormatError::Corrupt {
                reason: "invalid L0 payload directory header",
            });
        }
        let frame_count = u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]) as usize;
        let chunk_count = u32::from_le_bytes([hdr[8], hdr[9], hdr[10], hdr[11]]) as usize;
        let frame_bloom_bytes = u32::from_le_bytes([hdr[12], hdr[13], hdr[14], hdr[15]]) as usize;
        if frame_bloom_bytes != 0
            && (!(MIN_TRIGRAM_BLOOM_BYTES..=MAX_TRIGRAM_BLOOM_BYTES).contains(&frame_bloom_bytes)
                || !frame_bloom_bytes.is_power_of_two())
        {
            return Err(FormatError::Corrupt {
                reason: "invalid L0 payload frame bloom size",
            });
        }
        let frames_bytes = frame_count
            .checked_mul(16)
            .ok_or(FormatError::BoundsExceeded {
                reason: "L0 payload frame table overflow",
            })?;
        let chunks_bytes = chunk_count
            .checked_mul(12)
            .ok_or(FormatError::BoundsExceeded {
                reason: "L0 payload chunk table overflow",
            })?;
        let blooms_bytes =
            frame_count
                .checked_mul(frame_bloom_bytes)
                .ok_or(FormatError::BoundsExceeded {
                    reason: "L0 payload frame bloom table overflow",
                })?;
        let frame_blooms_off = 16usize
            .checked_add(frames_bytes)
            .and_then(|v| v.checked_add(chunks_bytes))
            .ok_or(FormatError::BoundsExceeded {
                reason: "L0 payload directory size overflow",
            })?;
        let dir_bytes =
            frame_blooms_off
                .checked_add(blooms_bytes)
                .ok_or(FormatError::BoundsExceeded {
                    reason: "L0 payload directory size overflow",
                })?;
        if (dir_bytes as u64) > region_len {
            return Err(FormatError::Corrupt {
                reason: "truncated L0 payload directory",
            });
        }
        Ok(L0HeaderInfo {
            frame_count,
            chunk_count,
            frame_bloom_bytes,
            frame_blooms_off,
            dir_bytes,
        })
    }

    pub(crate) fn parse_tables(
        buf: &[u8],
        info: &L0HeaderInfo,
        region_len: u64,
    ) -> Result<Self, FormatError> {
        if buf.len() < info.frame_blooms_off {
            return Err(FormatError::Corrupt {
                reason: "truncated L0 payload directory",
            });
        }
        let mut frames = Vec::with_capacity(info.frame_count);
        let mut pos = 16usize;
        for _ in 0..info.frame_count {
            let rel_off = u64::from_le_bytes(buf[pos..pos + 8].try_into().unwrap_or([0; 8]));
            let stored_len =
                u32::from_le_bytes([buf[pos + 8], buf[pos + 9], buf[pos + 10], buf[pos + 11]]);
            let raw_len =
                u32::from_le_bytes([buf[pos + 12], buf[pos + 13], buf[pos + 14], buf[pos + 15]]);
            let total = (crate::format::PACK_FRAME_HEADER_LEN as u64)
                .checked_add(u64::from(stored_len))
                .ok_or(FormatError::BoundsExceeded {
                    reason: "L0 frame length overflow",
                })?;
            let end = rel_off
                .checked_add(total)
                .ok_or(FormatError::BoundsExceeded {
                    reason: "L0 frame end overflow",
                })?;
            if rel_off < info.dir_bytes as u64 || end > region_len {
                return Err(FormatError::Corrupt {
                    reason: "L0 frame out of region bounds",
                });
            }
            frames.push((rel_off, stored_len, raw_len));
            pos += 16;
        }

        let mut chunks = Vec::with_capacity(info.chunk_count);
        for _ in 0..info.chunk_count {
            let loc = ChunkLoc::decode(&buf[pos..pos + 12])?;
            let Some(&(_, _, f_raw)) = frames.get(loc.frame_id as usize) else {
                return Err(FormatError::Corrupt {
                    reason: "L0 chunk frame_id out of bounds",
                });
            };
            let end = loc.offset_in_frame.checked_add(loc.raw_len).ok_or(
                FormatError::BoundsExceeded {
                    reason: "L0 chunk end overflow",
                },
            )?;
            if end > f_raw {
                return Err(FormatError::Corrupt {
                    reason: "L0 chunk exceeds frame raw_len",
                });
            }
            chunks.push(loc);
            pos += 12;
        }

        Ok(Self {
            frames: frames.into(),
            chunks: chunks.into(),
        })
    }

    #[inline]
    pub(crate) fn chunks(&self) -> &[ChunkLoc] {
        &self.chunks
    }

    #[inline]
    pub(crate) fn frames(&self) -> &[(u64, u32, u32)] {
        &self.frames
    }

    pub(crate) fn measure_chunks_bytes(
        &self,
        cids: &BTreeSet<u32>,
    ) -> Result<(usize, usize), FormatError> {
        measure_l0_chunks_bytes(&self.chunks, &self.frames, cids)
    }

    pub(crate) fn check_chunks_budget(
        &self,
        cids: &[u32],
        total_chunk_bytes: &mut usize,
        total_frame_bytes: &mut usize,
    ) -> Result<(), FormatError> {
        check_l0_chunks_budget(
            &self.chunks,
            &self.frames,
            cids,
            total_chunk_bytes,
            total_frame_bytes,
        )
    }

    /// Steps 2–4 of the L0 frame read: plans the chunk reads, takes cached frames from `caches.l0_frames`, and
    /// computes the byte range of each missing frame. Callers handle empty `cids` first.
    pub(crate) fn plan_missing_frame_ranges(
        &self,
        caches: &Mutex<ReaderCaches>,
        rg_idx: usize,
        l0_offset: u64,
        cids: &[u32],
    ) -> Result<L0FramePlan, FormatError> {
        let (unique_cids, needed_frames) = plan_l0_chunk_reads(&self.chunks, &self.frames, cids)?;

        let mut cached: HashMap<u32, Bytes> = HashMap::with_capacity(needed_frames.len());
        let mut missed_frames: Vec<u32> = Vec::new();
        {
            let mut guard = caches.lock().unwrap_or_else(|p| p.into_inner());
            for fid in needed_frames {
                if let Some(bytes) = guard.l0_frames.get(rg_idx, fid) {
                    cached.insert(fid, bytes);
                } else {
                    missed_frames.push(fid);
                }
            }
        }

        let mut missing: Vec<(u32, u64, u64, u32)> = Vec::with_capacity(missed_frames.len());
        for fid in missed_frames {
            let &(rel_off, stored_len, raw_len) =
                self.frames.get(fid as usize).ok_or(FormatError::Corrupt {
                    reason: "L0 frame_id out of bounds",
                })?;
            let start = l0_offset
                .checked_add(rel_off)
                .ok_or(FormatError::BoundsExceeded {
                    reason: "L0 frame offset overflow",
                })?;
            let total = (crate::format::PACK_FRAME_HEADER_LEN as u64)
                .checked_add(u64::from(stored_len))
                .ok_or(FormatError::BoundsExceeded {
                    reason: "L0 frame length overflow",
                })?;
            let end = start
                .checked_add(total)
                .ok_or(FormatError::BoundsExceeded {
                    reason: "L0 frame end overflow",
                })?;
            missing.push((fid, start, end, raw_len));
        }

        Ok(L0FramePlan {
            unique_cids,
            cached,
            missing,
        })
    }

    /// Steps 6–8 of the L0 frame read: decodes each missing frame from `fetched`, caches the new frames, and
    /// slices the requested chunks out of the decompressed frames.
    pub(crate) fn install_fetched_frames(
        &self,
        caches: &Mutex<ReaderCaches>,
        rg_idx: usize,
        plan: L0FramePlan,
        fetched: &HashMap<(u64, u64), Bytes>,
    ) -> Result<Vec<(u32, Bytes)>, FormatError> {
        let L0FramePlan {
            unique_cids,
            cached,
            missing,
        } = plan;
        let mut decompressed = cached;
        let mut newly_decoded: Vec<(u32, Bytes)> = Vec::with_capacity(missing.len());
        for (fid, start, end, raw_len) in missing {
            let frame_bytes = fetched.get(&(start, end)).ok_or(FormatError::Corrupt {
                reason: "missing L0 payload frame range",
            })?;
            let (_, _, decoded) = read_framed_pack_frame(frame_bytes, MAX_FRAME_RAW_BYTES)?;
            if decoded.len() != raw_len as usize {
                return Err(FormatError::Corrupt {
                    reason: "L0 frame raw_len mismatch",
                });
            }
            let bytes = Bytes::from(decoded);
            newly_decoded.push((fid, bytes.clone()));
            decompressed.insert(fid, bytes);
        }
        if !newly_decoded.is_empty() {
            let mut guard = caches.lock().unwrap_or_else(|p| p.into_inner());
            for (fid, bytes) in newly_decoded {
                guard.l0_frames.insert(rg_idx, fid, bytes);
            }
        }

        slice_l0_chunks_from_frames(&self.chunks, &unique_cids, &decompressed)
    }

    /// Reads the L0 chunks `cids` of one RG. Missing frames are read with one `fetch_coalesced_blocks` call when
    /// `coalesce`, else with one `fetch_exact_blocks` call.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn read_chunks_from_reader(
        &self,
        reader: &dyn RangeReader,
        caches: &Mutex<ReaderCaches>,
        rg_idx: usize,
        l0_offset: u64,
        retained_tail_start: Option<u64>,
        cids: &[u32],
        coalesce: bool,
    ) -> Result<Vec<(u32, Bytes)>, FormatError> {
        if cids.is_empty() {
            return Ok(Vec::new());
        }
        let plan = self.plan_missing_frame_ranges(caches, rg_idx, l0_offset, cids)?;
        let fetched = if plan.missing.is_empty() {
            HashMap::new()
        } else {
            let raw_ranges: Vec<(u64, u64)> = plan
                .missing
                .iter()
                .map(|&(_, start, end, _)| (start, end))
                .collect();
            if coalesce {
                fetch_coalesced_blocks(reader, &raw_ranges, retained_tail_start)?
            } else {
                fetch_exact_blocks(reader, &raw_ranges)?
            }
        };
        self.install_fetched_frames(caches, rg_idx, plan, &fetched)
    }
}

/// Owned plan of the missing `L0P2` frames of one call.
pub(crate) struct L0FramePlan {
    /// `plan_l0_chunk_reads`'s unique chunk ids.
    pub(crate) unique_cids: BTreeSet<u32>,
    /// Frames served from `caches.l0_frames` (fid -> decompressed bytes).
    pub(crate) cached: HashMap<u32, Bytes>,
    /// Frames to read: `(fid, abs_start, abs_end, raw_len)`.
    pub(crate) missing: Vec<(u32, u64, u64, u32)>,
}

/// Maximum number of decompressed L0P2 payload frames cached per [`CetraReader`].
/// Sized to hold the active column frontier across all 4 span payload columns plus boundary frames.
pub(super) const MAX_CACHED_L0_FRAMES: usize = 16;
/// Maximum total decompressed bytes cached in [`L0FrameCache`] per [`CetraReader`] (8 MiB).
pub(super) const MAX_CACHED_L0_FRAME_BYTES: usize = 8 * 1024 * 1024;

/// Bounded per-reader LRU cache of decompressed L0P2 payload frames keyed by `(rg_idx, frame_id)`.
#[derive(Default)]
pub(crate) struct L0FrameCache {
    entries: HashMap<(usize, u32), Bytes>,
    lru: VecDeque<(usize, u32)>,
    total_bytes: usize,
}

impl L0FrameCache {
    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.entries.len()
    }

    #[cfg(test)]
    pub(super) fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    pub(crate) fn get(&mut self, rg_idx: usize, fid: u32) -> Option<Bytes> {
        let key = (rg_idx, fid);
        let bytes = self.entries.get(&key)?.clone();
        if let Some(pos) = self.lru.iter().position(|k| *k == key) {
            self.lru.remove(pos);
            self.lru.push_back(key);
        }
        Some(bytes)
    }

    pub(super) fn insert(&mut self, rg_idx: usize, fid: u32, frame: Bytes) {
        let len = frame.len();
        if len > MAX_CACHED_L0_FRAME_BYTES {
            return;
        }
        let key = (rg_idx, fid);
        if let Some(prev) = self.entries.insert(key, frame) {
            self.total_bytes = self.total_bytes.saturating_sub(prev.len());
            if let Some(pos) = self.lru.iter().position(|k| *k == key) {
                self.lru.remove(pos);
            }
        }
        self.total_bytes = self.total_bytes.saturating_add(len);
        self.lru.push_back(key);
        while self.entries.len() > MAX_CACHED_L0_FRAMES
            || self.total_bytes > MAX_CACHED_L0_FRAME_BYTES
        {
            let Some(evict_key) = self.lru.pop_front() else {
                break;
            };
            if let Some(evicted) = self.entries.remove(&evict_key) {
                self.total_bytes = self.total_bytes.saturating_sub(evicted.len());
            }
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) enum L0PayloadSource<'a> {
    Full(&'a ParsedL0Payload),
    DirOnly {
        dir: &'a L0PayloadDir,
        rg_idx: usize,
        l0_offset: u64,
    },
}

impl<'a> L0PayloadSource<'a> {
    #[inline]
    pub(crate) fn chunks(&self) -> &[ChunkLoc] {
        match self {
            Self::Full(p) => &p.chunks,
            Self::DirOnly { dir, .. } => dir.chunks(),
        }
    }

    #[inline]
    pub(crate) fn frames(&self) -> &[(u64, u32, u32)] {
        match self {
            Self::Full(p) => &p.frames,
            Self::DirOnly { dir, .. } => dir.frames(),
        }
    }

    pub(crate) fn measure_chunks_bytes(
        &self,
        cids: &BTreeSet<u32>,
    ) -> Result<(usize, usize), FormatError> {
        match self {
            Self::Full(p) => p.measure_chunks_bytes(cids),
            Self::DirOnly { dir, .. } => dir.measure_chunks_bytes(cids),
        }
    }

    pub(crate) fn check_chunks_budget(
        &self,
        cids: &[u32],
        total_chunk_bytes: &mut usize,
        total_frame_bytes: &mut usize,
    ) -> Result<(), FormatError> {
        match self {
            Self::Full(p) => p.check_chunks_budget(cids, total_chunk_bytes, total_frame_bytes),
            Self::DirOnly { dir, .. } => {
                dir.check_chunks_budget(cids, total_chunk_bytes, total_frame_bytes)
            }
        }
    }

    pub(crate) fn read_chunks_vec(
        &self,
        reader: &dyn RangeReader,
        caches: &Mutex<ReaderCaches>,
        retained_tail_start: Option<u64>,
        cids: &[u32],
        coalesce: bool,
    ) -> Result<Vec<(u32, Bytes)>, FormatError> {
        match self {
            Self::Full(p) => p.read_chunks_vec(cids),
            Self::DirOnly {
                dir,
                rg_idx,
                l0_offset,
            } => dir.read_chunks_from_reader(
                reader,
                caches,
                *rg_idx,
                *l0_offset,
                retained_tail_start,
                cids,
                coalesce,
            ),
        }
    }
}

#[derive(Clone)]
pub(crate) struct ParsedL0Payload {
    buf: Bytes,
    frames: Arc<[(u64, u32, u32)]>,
    chunks: Arc<[ChunkLoc]>,
    frame_bloom_bytes: usize,
    frame_blooms_off: usize,
}

impl ParsedL0Payload {
    pub(crate) fn parse(buf: Bytes) -> Result<Self, FormatError> {
        let region_len = buf.len() as u64;
        let info = L0PayloadDir::parse_header(&buf, region_len)?;
        let dir = L0PayloadDir::parse_tables(&buf, &info, region_len)?;
        Ok(Self {
            buf,
            frames: dir.frames,
            chunks: dir.chunks,
            frame_bloom_bytes: info.frame_bloom_bytes,
            frame_blooms_off: info.frame_blooms_off,
        })
    }

    #[inline]
    pub(crate) fn frame_count(&self) -> usize {
        self.frames.len()
    }

    #[cfg(test)]
    #[inline]
    pub(crate) fn frame_bloom_bytes(&self) -> usize {
        self.frame_bloom_bytes
    }

    /// Zero-copy per-frame trigram bloom probe for `fid` (`true` if bloom is absent or probes match).
    #[inline]
    pub(crate) fn frame_may_match(&self, fid: u32, probes: &NeedleTrigramProbes) -> bool {
        if self.frame_bloom_bytes == 0 || probes.is_empty() {
            return true;
        }
        let Some(rel) = (fid as usize).checked_mul(self.frame_bloom_bytes) else {
            return true;
        };
        let Some(off) = self.frame_blooms_off.checked_add(rel) else {
            return true;
        };
        let Some(end) = off.checked_add(self.frame_bloom_bytes) else {
            return true;
        };
        let Some(slice) = self.buf.get(off..end) else {
            return true;
        };
        probes.may_match_slice(slice)
    }

    pub(super) fn verify_all_frames(&self) -> Result<(), FormatError> {
        for &(rel_off, stored_len, raw_len) in self.frames.iter() {
            let start = rel_off as usize;
            let end = start + crate::format::PACK_FRAME_HEADER_LEN + stored_len as usize;
            let (_, _, decoded) =
                read_framed_pack_frame(&self.buf[start..end], MAX_FRAME_RAW_BYTES)?;
            if decoded.len() != raw_len as usize {
                return Err(FormatError::Corrupt {
                    reason: "L0 frame raw_len mismatch",
                });
            }
        }
        Ok(())
    }

    fn decompress_frame_into<'a>(
        &self,
        fid: u32,
        decompressor: &'a mut PackFrameDecompressor<'static>,
    ) -> Result<&'a [u8], FormatError> {
        let (rel_off, stored_len, raw_len) =
            *self.frames.get(fid as usize).ok_or(FormatError::Corrupt {
                reason: "L0 frame_id out of bounds",
            })?;
        let start = rel_off as usize;
        let end = start + crate::format::PACK_FRAME_HEADER_LEN + stored_len as usize;
        let vf =
            crate::format::parse_verified_pack_frame(&self.buf[start..end], MAX_FRAME_RAW_BYTES)?;
        let decoded =
            decompressor.decompress_verified_frame_into_scratch(vf, MAX_FRAME_RAW_BYTES, None)?;
        if decoded.len() != raw_len as usize {
            return Err(FormatError::Corrupt {
                reason: "L0 frame raw_len mismatch",
            });
        }
        Ok(decoded)
    }

    fn decompress_frame(&self, fid: u32) -> Result<Vec<u8>, FormatError> {
        let (rel_off, stored_len, raw_len) =
            *self.frames.get(fid as usize).ok_or(FormatError::Corrupt {
                reason: "L0 frame_id out of bounds",
            })?;
        let start = rel_off as usize;
        let end = start + crate::format::PACK_FRAME_HEADER_LEN + stored_len as usize;
        let (_, _, decoded) = read_framed_pack_frame(&self.buf[start..end], MAX_FRAME_RAW_BYTES)?;
        if decoded.len() != raw_len as usize {
            return Err(FormatError::Corrupt {
                reason: "L0 frame raw_len mismatch",
            });
        }
        Ok(decoded)
    }

    pub(crate) fn measure_chunks_bytes(
        &self,
        cids: &BTreeSet<u32>,
    ) -> Result<(usize, usize), FormatError> {
        measure_l0_chunks_bytes(&self.chunks, &self.frames, cids)
    }

    pub(crate) fn check_chunks_budget(
        &self,
        cids: &[u32],
        total_chunk_bytes: &mut usize,
        total_frame_bytes: &mut usize,
    ) -> Result<(), FormatError> {
        check_l0_chunks_budget(
            &self.chunks,
            &self.frames,
            cids,
            total_chunk_bytes,
            total_frame_bytes,
        )
    }

    pub(super) fn compressed_frame_bytes_for_chunks(&self, cids: &[u32]) -> usize {
        let mut seen_frames = BTreeSet::new();
        let mut total = 0usize;
        for &cid in cids {
            if let Some(loc) = self.chunks.get(cid as usize)
                && seen_frames.insert(loc.frame_id)
                && let Some(&(rel_off, _, raw_len)) = self.frames.get(loc.frame_id as usize)
                && (rel_off as usize)
                    .checked_add(2)
                    .and_then(|idx| self.buf.get(idx))
                    .copied()
                    != Some(Codec::None as u8)
            {
                total = total.saturating_add(raw_len as usize);
            }
        }
        total
    }

    pub(crate) fn read_chunks_vec(&self, cids: &[u32]) -> Result<Vec<(u32, Bytes)>, FormatError> {
        if cids.is_empty() {
            return Ok(Vec::new());
        }
        let (unique_cids, needed_frames) = plan_l0_chunk_reads(&self.chunks, &self.frames, cids)?;

        let mut decoded_frames: HashMap<u32, Bytes> = HashMap::with_capacity(needed_frames.len());
        for fid in needed_frames {
            let decoded = self.decompress_frame(fid)?;
            decoded_frames.insert(fid, Bytes::from(decoded));
        }

        slice_l0_chunks_from_frames(&self.chunks, &unique_cids, &decoded_frames)
    }
}

/// On-demand streaming reader over an RG's local L0 payload region holding at most one
/// decompressed frame in memory (`<= MAX_FRAME_RAW_BYTES`), used by GDPR rewrites.
#[cfg(feature = "write")]
pub(crate) struct StreamingL0Payload {
    buf: Bytes,
    frames: Arc<[(u64, u32, u32)]>,
    chunks: Arc<[ChunkLoc]>,
    cached_frame: Option<(u32, Vec<u8>)>,
}

#[cfg(feature = "write")]
impl StreamingL0Payload {
    pub(super) fn from_bytes(buf: Bytes) -> Result<Self, FormatError> {
        let parsed = ParsedL0Payload::parse(buf)?;
        Ok(Self {
            buf: parsed.buf,
            frames: parsed.frames,
            chunks: parsed.chunks,
            cached_frame: None,
        })
    }

    pub(crate) fn read_chunk(&mut self, cid: u32) -> Result<&[u8], FormatError> {
        let loc = *self.chunks.get(cid as usize).ok_or(FormatError::Corrupt {
            reason: "L0 chunk_id out of bounds",
        })?;
        if self
            .cached_frame
            .as_ref()
            .is_none_or(|(fid, _)| *fid != loc.frame_id)
        {
            let (rel_off, stored_len, raw_len) =
                *self
                    .frames
                    .get(loc.frame_id as usize)
                    .ok_or(FormatError::Corrupt {
                        reason: "L0 frame_id out of bounds",
                    })?;
            let start = rel_off as usize;
            let end = start + crate::format::PACK_FRAME_HEADER_LEN + stored_len as usize;
            let (_, _, decoded) =
                read_framed_pack_frame(&self.buf[start..end], MAX_FRAME_RAW_BYTES)?;
            if decoded.len() != raw_len as usize {
                return Err(FormatError::Corrupt {
                    reason: "L0 frame raw_len mismatch",
                });
            }
            self.cached_frame = Some((loc.frame_id, decoded));
        }
        let s = loc.offset_in_frame as usize;
        let e = s + loc.raw_len as usize;
        let Some((_, ref frame_buf)) = self.cached_frame else {
            return Err(FormatError::Corrupt {
                reason: "missing cached L0 frame",
            });
        };
        frame_buf.get(s..e).ok_or(FormatError::Corrupt {
            reason: "L0 chunk slice out of frame bounds",
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::write_framed_pack_frame;
    use crate::payload::encode_payload_refs;

    #[test]
    fn l0_local_chunks_substring_respects_cancel_token() {
        let frame_count = 4u32;
        let payload_bytes = b"alpha_beta_gamma_delta_payload_chunk";
        let mut framed_parts = Vec::with_capacity(frame_count as usize);
        let mut frame_entries = Vec::with_capacity(frame_count as usize);
        let mut chunk_locs = Vec::with_capacity(frame_count as usize);

        let header_len = 16 + (frame_count as usize) * 16 + (frame_count as usize) * 12;
        let mut rel_off = header_len as u64;
        for fid in 0..frame_count {
            let mut framed = Vec::new();
            let info =
                write_framed_pack_frame(payload_bytes, Codec::Lz4, 0, 1, &mut framed).unwrap();
            frame_entries.push((rel_off, info.stored_len, info.raw_len));
            chunk_locs.push(ChunkLoc {
                frame_id: fid,
                offset_in_frame: 0,
                raw_len: payload_bytes.len() as u32,
            });
            rel_off += framed.len() as u64;
            framed_parts.push(framed);
        }

        let mut l0_buf = Vec::with_capacity(rel_off as usize);
        l0_buf.extend_from_slice(&L0_PAYLOAD_DIR_MAGIC);
        l0_buf.extend_from_slice(&frame_count.to_le_bytes());
        l0_buf.extend_from_slice(&frame_count.to_le_bytes());
        l0_buf.extend_from_slice(&0u32.to_le_bytes());
        for (off, stored_len, raw_len) in frame_entries {
            l0_buf.extend_from_slice(&off.to_le_bytes());
            l0_buf.extend_from_slice(&stored_len.to_le_bytes());
            l0_buf.extend_from_slice(&raw_len.to_le_bytes());
        }
        for loc in chunk_locs {
            l0_buf.extend_from_slice(&loc.encode());
        }
        for framed in framed_parts {
            l0_buf.extend_from_slice(&framed);
        }

        let l0 = ParsedL0Payload::parse(Bytes::from(l0_buf)).unwrap();
        let ref_rows: Vec<PayloadRefRow> = (0..frame_count)
            .map(|cid| PayloadRefRow::Chunks(vec![(L0_LOCAL_PACK_IDX, cid)]))
            .collect();
        let mut encoded_refs = Vec::new();
        encode_payload_refs(&ref_rows, &mut encoded_refs).unwrap();
        let flat_refs = Arc::new(
            decode_payload_refs_flat(&encoded_refs, ref_rows.len(), MAX_BATCH_DECODED_BYTES)
                .unwrap(),
        );
        let active_chunk_rows = vec![Arc::new((0..frame_count as usize).collect::<Vec<usize>>())];

        let cancel_flag = Arc::new(crate::hooks::AtomicCancelFlag::new());
        cancel_flag.cancel();
        let cancel: Arc<dyn CancelFlag> = cancel_flag;

        for read_threads in [1usize, 4usize] {
            let mut matcher = NeedleMatcher::new(b"gamma", false);
            let mut results = vec![Bitmap::new_zeroed(ref_rows.len())];
            let err = eval_l0_local_chunks_substring(
                &l0,
                &[Arc::clone(&flat_refs)],
                &active_chunk_rows,
                b"gamma",
                false,
                &mut matcher,
                read_threads,
                Some(&cancel),
                &mut results,
            )
            .unwrap_err();
            assert!(
                matches!(err, FormatError::Cancelled),
                "expected FormatError::Cancelled for read_threads={read_threads}, got {err:?}"
            );
        }
    }
}
