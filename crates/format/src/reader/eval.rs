//! Phase 1 predicate evaluation, raw UTF-8 substring matching, and SIMD filter dispatch.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::hash::BuildHasherDefault;
use std::ops::Range;
use std::sync::Arc;

use crate::column::{
    DecodedColumn, DecodedDictColumn, DecodedFlat, DecodedFlatColumn, MapUtf8Buffer, RawUtf8Buffer,
};
use crate::types::{PhysicalType, ScalarValue, f16_to_f32};
use bytes::Bytes;

use crate::FormatError;
use crate::bitmap::Bitmap;
use crate::codec::dict::{FileDict, decode_dict_codes_body};
use crate::codec::fsst::{FsstBlockView, FsstSubchunkedView};
use crate::codec::nested::{
    ShreddedSubCol, decode_shredded_list_header, decode_shredded_outer_nulls,
    decode_shredded_residual_block, decode_shredded_struct_header, decode_shredded_subcol,
    decode_single_map_key,
};
use crate::codec::numeric::{PlainSubchunkedView, parse_sparse_header, read_optional_nulls};
use crate::codec::{
    FastUtf8Ref, ZonePred, ZoneValue, decode_mini_block, decode_varlen_child_block, utf8_bytes_at,
    zone_map_always_matches, zone_map_may_match,
};
use crate::format::{
    BLOCK_FLAG_ALL_NULL, BLOCK_FLAG_CONST_EMPTY_COLLECTION, BLOCK_FLAG_FSST_SUBCHUNKED,
    BLOCK_FLAG_HAS_NAN, BLOCK_FLAG_HAS_NULLS, BLOCK_FLAG_NO_INLINE_PAYLOADS,
    BLOCK_FLAG_PLAIN_SUBCHUNKED, BLOCK_FRAME_HEADER_LEN, BlockEntry, COL_FLAG_HAS_FILE_DICT,
    COL_FLAG_IS_SHREDDED_SUBCOL, COL_FLAG_IS_VARLEN_CHILD, ChunkLoc, Encoding, LocalityGroup,
    MAX_BATCH_DECODED_BYTES, MAX_BLOCK_RAW_BYTES, PackDecoderDict,
};
use crate::hooks::CancelFlag;
use crate::parallel::{MAX_PARALLEL_THREADS, in_parallel_scope, parallel_map_in_order_static};
use crate::payload::PayloadRefRow;
use crate::payload::pack::{
    ChunkPackReader, FlatEdgeTable, PackCoalesceMode, PackCoalescedPlan,
    decompress_fetched_frame_groups_as_bytes_with_toc, plan_pack_coalesced_ranges,
    unpack_pack_coalesced_ranges,
};
use crate::payload::search::{
    BoundaryPairFilter, Cr01BoundaryPlan, Cr01PackPlan, FastPairHasher, NeedleMatcher,
    RetainedPackChunks, extract_needle_trigram_probes, match_edge_pairs_with_table,
    match_long_needle_chunk_iter, pack_hint_short_circuits_all, pack_short_circuits_all,
    prepare_cr01_pack_plan,
};
use crate::payload::{
    FLAT_REF_NULL, FlatPayloadRefs, decode_payload_refs_flat, decode_payload_refs_selected,
    parse_varlen_payload_refs_body, scan_payload_refs_inline_substring,
    scan_split_inline_body_substring, scan_split_inline_prefix_substring,
};
use crate::simd::bitpack::{packed_bytes_len, unpack_u32};
use crate::simd::filter::{FilterOp, filter_f64, filter_i64, filter_i64_between, filter_u32};

use super::meta::{CetraFileMeta, ChunkRowIndexCache, Cr01HeaderPlan, MissingBucketRanges};
use super::payload::ParsedL0Payload;
use super::plan::{
    ActiveMiniBlock, BlockCacheReader, DecodedPhase1, ResolvedFilterExpr, ResolvedSubTarget,
    RgIoPlan, fetch_coalesced_blocks, fetch_exact_blocks, find_shredded_subcol_in_meta,
    plan_coalesced_blocks, plan_exact_blocks, unpack_coalesced_blocks, unpack_exact_blocks,
};
use super::{CetraReader, IdLookup, Predicate, TimeRange, effective_read_threads};

#[derive(Clone, Debug)]
pub(crate) struct AncestorChainMap {
    pub(crate) expected_item_count: usize,
    pub(crate) top_offsets: Option<Vec<u32>>,
    pub(crate) item_active: Option<Bitmap>,
    #[cfg(feature = "write")]
    pub(crate) item_kept_on_take: Option<Bitmap>,
}

impl AncestorChainMap {
    pub(crate) fn expand_top_mask(
        &self,
        top_mask: &Bitmap,
        apply_active: bool,
    ) -> Result<Bitmap, FormatError> {
        let Some(offs) = &self.top_offsets else {
            if top_mask.len() != self.expected_item_count {
                return Err(FormatError::Corrupt {
                    reason: "top_mask length mismatch in AncestorChainMap",
                });
            }
            return match (apply_active, &self.item_active) {
                (true, Some(act)) => top_mask.and(act),
                _ => Ok(top_mask.clone()),
            };
        };
        if offs.len() != top_mask.len() + 1 {
            return Err(FormatError::Corrupt {
                reason: "top_offsets length mismatch in AncestorChainMap",
            });
        }
        let mut out = Bitmap::new_zeroed(self.expected_item_count);
        for r in top_mask.iter_ones() {
            let s = offs[r] as usize;
            let e = offs[r + 1] as usize;
            for item_idx in s..e {
                if !apply_active
                    || self
                        .item_active
                        .as_ref()
                        .is_none_or(|act| act.get(item_idx))
                {
                    let _ = out.set(item_idx, true);
                }
            }
        }
        Ok(out)
    }

    #[cfg(feature = "write")]
    pub(crate) fn expand_top_mask_for_gdpr(
        &self,
        top_mask: &Bitmap,
        did_take: bool,
    ) -> Result<Bitmap, FormatError> {
        let expanded = self.expand_top_mask(top_mask, false)?;
        if did_take && let Some(kept) = &self.item_kept_on_take {
            return expanded.and(kept);
        }
        Ok(expanded)
    }

    pub(crate) fn fold_item_hits_to_top(
        &self,
        item_hits: &Bitmap,
        mb_row_count: usize,
    ) -> Result<Bitmap, FormatError> {
        let Some(offs) = &self.top_offsets else {
            if item_hits.len() != mb_row_count {
                return Err(FormatError::Corrupt {
                    reason: "item_hits length mismatch in AncestorChainMap",
                });
            }
            return match &self.item_active {
                Some(act) => item_hits.and(act),
                None => Ok(item_hits.clone()),
            };
        };
        if offs.len() != mb_row_count + 1 {
            return Err(FormatError::Corrupt {
                reason: "top_offsets length mismatch in fold_item_hits_to_top",
            });
        }
        let mut top = Bitmap::new_zeroed(mb_row_count);
        if item_hits.all_zeros() {
            return Ok(top);
        }
        for item_idx in item_hits.iter_ones() {
            if self
                .item_active
                .as_ref()
                .is_some_and(|act| !act.get(item_idx))
            {
                continue;
            }
            let r = top_row_for_item(offs, item_idx);
            let _ = top.set(r, true);
        }
        Ok(top)
    }
}

#[inline]
pub(crate) fn top_row_for_item(offs: &[u32], item_idx: usize) -> usize {
    offs[1..].partition_point(|&end| (end as usize) <= item_idx)
}

pub(crate) type AncestorReadFn<'a> = &'a dyn Fn(&BlockEntry) -> Result<Cow<'a, [u8]>, FormatError>;

pub(crate) fn decode_ancestor_chain_map<'a>(
    meta: &CetraFileMeta,
    rg_idx: usize,
    mb_idx: usize,
    mb_row_count: usize,
    ancestor_headers: &[usize],
    read_block: AncestorReadFn<'a>,
) -> Result<AncestorChainMap, FormatError> {
    let mut cur_len = mb_row_count;
    let mut cur_active: Option<Bitmap> = None;
    let mut top_offsets: Option<Vec<u32>> = None;
    #[cfg(feature = "write")]
    let mut item_kept_on_take: Option<Bitmap> = None;

    for &h_pidx in ancestor_headers {
        let list_depth = meta
            .shredded_node_list_depth(h_pidx)
            .ok_or(FormatError::Corrupt {
                reason: "ancestor header not found in shredded_structs",
            })?;
        let is_h_varlen = (meta.col_dir[h_pidx].col_flags & COL_FLAG_IS_VARLEN_CHILD) != 0;
        let blk = &meta.rg_blocks(h_pidx, rg_idx)[mb_idx];
        let raw = if blk.stored_len > 0 {
            read_block(blk)?
        } else {
            Cow::Borrowed(&[][..])
        };

        if list_depth == 0 {
            let s_nulls = decode_shredded_struct_header(&raw, blk, cur_len, is_h_varlen)?;
            if let Some(s_bm) = s_nulls {
                cur_active = Some(match cur_active {
                    Some(prev) => prev.and(&s_bm)?,
                    None => s_bm,
                });
            }
        } else {
            let hdr = decode_shredded_list_header(
                &raw,
                blk,
                cur_len,
                usize::from(list_depth),
                is_h_varlen,
            )?;
            let mut composed = hdr.layers[0].0.clone();
            for layer in &hdr.layers[1..] {
                for off in &mut composed {
                    let idx = *off as usize;
                    *off = *layer.0.get(idx).ok_or(FormatError::Corrupt {
                        reason: "composed list offset out of bounds",
                    })?;
                }
            }
            let next_len = hdr.total_struct_items;
            let mut next_active = if let Some(prev) = &cur_active {
                let mut bm = Bitmap::new_ones(next_len);
                let mut has_zero = false;
                for r in 0..prev.len() {
                    if !prev.get(r) {
                        let s = composed[r] as usize;
                        let e = composed[r + 1] as usize;
                        for item in s..e {
                            let _ = bm.set(item, false);
                            has_zero = true;
                        }
                    }
                }
                has_zero.then_some(bm)
            } else {
                None
            };
            #[cfg(feature = "write")]
            {
                item_kept_on_take = next_active.clone();
            }
            if let Some((_, Some(elem_nulls))) = hdr.layers.last() {
                next_active = Some(match next_active {
                    Some(prev) => prev.and(elem_nulls)?,
                    None => elem_nulls.clone(),
                });
            }
            cur_active = next_active;
            cur_len = next_len;

            if let Some(ref mut top) = top_offsets {
                for off in top.iter_mut() {
                    let idx = *off as usize;
                    *off = *composed.get(idx).ok_or(FormatError::Corrupt {
                        reason: "nested top list offset out of bounds",
                    })?;
                }
            } else {
                top_offsets = Some(composed);
            }
        }
    }

    Ok(AncestorChainMap {
        expected_item_count: cur_len,
        top_offsets,
        item_active: cur_active,
        #[cfg(feature = "write")]
        item_kept_on_take,
    })
}

impl CetraReader {
    fn preload_p1_dicts(&self, plan: &RgIoPlan) -> Arc<HashMap<usize, Arc<FileDict>>> {
        let caches = self.caches.lock().unwrap_or_else(|p| p.into_inner());
        let mut out = HashMap::new();
        for &pidx in &plan.phase1_phys_cols {
            if (self.meta.col_dir[pidx].col_flags & COL_FLAG_HAS_FILE_DICT) != 0
                && let Some(dict) = caches.dicts.get(&pidx)
            {
                out.insert(pidx, Arc::clone(dict));
            }
        }
        Arc::new(out)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn eval_phase1_mbs(
        &self,
        rg_idx: usize,
        surviving_mbs: &[usize],
        plan: &Arc<RgIoPlan>,
        proj_indices: &[usize],
        proj_payload_cols: &[usize],
        time_col_idx: Option<usize>,
        time_range: &TimeRange,
        lookups: &[(usize, &IdLookup)],
        preds: &[(usize, &Predicate)],
        filter_exprs: &[ResolvedFilterExpr],
        subs: &[Vec<ResolvedSubTarget>],
        dict_sub_bitmaps: &[Vec<Option<Bitmap>>],
        l0_local: Option<&ParsedL0Payload>,
        read_block: &BlockCacheReader,
        limit_remaining: Option<usize>,
        trim_tail: bool,
        read_threads: usize,
        retained: &RetainedPackChunks,
        cancel: Option<&Arc<dyn CancelFlag>>,
    ) -> Result<Vec<ActiveMiniBlock>, FormatError> {
        if cancel.is_some_and(|c| c.is_cancelled()) {
            return Err(FormatError::Cancelled);
        }
        if limit_remaining == Some(0) {
            return Ok(Vec::new());
        }
        let threads = read_threads.clamp(1, MAX_PARALLEL_THREADS);
        let has_payload_sub = subs.iter().any(|clause| {
            clause.iter().any(|target| {
                self.meta.col_dir[target.phys_col].locality_group == LocalityGroup::ExternalPayload
            })
        });
        if has_payload_sub && surviving_mbs.len() >= 2 && limit_remaining.is_none() {
            return self.eval_phase1_mbs_batched_payload(
                rg_idx,
                surviving_mbs,
                plan,
                proj_payload_cols,
                time_col_idx,
                time_range,
                lookups,
                preds,
                filter_exprs,
                subs,
                dict_sub_bitmaps,
                l0_local,
                read_block,
                threads,
                retained,
                cancel,
            );
        }
        let mb_workers = if has_payload_sub {
            threads
        } else {
            let mut work_bytes = 0usize;
            for &mb_idx in surviving_mbs {
                for &pidx in &plan.phase1_phys_cols {
                    work_bytes = work_bytes
                        .saturating_add(self.meta.rg_blocks(pidx, rg_idx)[mb_idx].raw_len as usize);
                }
            }
            effective_read_threads(work_bytes, threads)
        };
        if !has_payload_sub
            && mb_workers > 1
            && surviving_mbs.len() >= 2
            && limit_remaining.is_none()
        {
            let fields = self.meta.schema_meta.schema.fields();
            let preload_always_matched_col = if !self.reader.is_remote()
                && preds.len() == 1
                && preds[0].1.map_key.is_none()
                && filter_exprs.is_empty()
                && lookups.is_empty()
                && subs.is_empty()
                && time_col_idx.is_none()
            {
                let cidx = preds[0].0;
                if plan.phase1_phys_cols.contains(&cidx)
                    && proj_indices.contains(&cidx)
                    && self.meta.col_dir[cidx].locality_group != LocalityGroup::ExternalPayload
                    && !fields[cidx].data_type.is_map_utf8()
                    && !self
                        .meta
                        .schema_meta
                        .shredded_structs
                        .iter()
                        .any(|s| s.logical_col_idx as usize == cidx)
                {
                    Some(cidx)
                } else {
                    None
                }
            } else {
                None
            };
            let meta = Arc::clone(&self.meta);
            let plan_arc = Arc::clone(plan);
            let block_reader = read_block.clone();
            let p1_dicts = self.preload_p1_dicts(plan);
            let owned_lookups: Arc<Vec<(usize, IdLookup)>> =
                Arc::new(lookups.iter().map(|&(c, lk)| (c, (*lk).clone())).collect());
            let owned_preds: Arc<Vec<(usize, Predicate)>> =
                Arc::new(preds.iter().map(|&(c, p)| (c, (*p).clone())).collect());
            let owned_filter_exprs: Arc<Vec<ResolvedFilterExpr>> = Arc::new(filter_exprs.to_vec());
            let owned_subs: Arc<Vec<Vec<ResolvedSubTarget>>> = Arc::new(subs.to_vec());
            let owned_dict_sub_bitmaps: Arc<Vec<Vec<Option<Bitmap>>>> =
                Arc::new(dict_sub_bitmaps.to_vec());
            let time_bounds = time_range.bounds_ns();
            let per_mb =
                parallel_map_in_order_static(surviving_mbs.to_vec(), mb_workers, move |mb_idx| {
                    let (mask, decoded_p1) = eval_phase1_mb_narrow_static(
                        &meta,
                        rg_idx,
                        mb_idx,
                        &plan_arc,
                        time_col_idx,
                        time_bounds,
                        &owned_lookups,
                        &owned_preds,
                        &owned_filter_exprs,
                        &owned_subs,
                        &owned_dict_sub_bitmaps,
                        &p1_dicts,
                        &block_reader,
                        preload_always_matched_col,
                    )?;
                    Ok((mb_idx, mask, decoded_p1))
                })?;
            let mut active = Vec::new();
            for (mb_idx, mask, decoded_p1) in per_mb {
                if mask.count_ones() > 0 {
                    active.push((mb_idx, mask, decoded_p1));
                }
            }
            return Ok(active);
        }

        let mut active_mbs = Vec::new();
        let mut active_rows = 0usize;
        for &mb_idx in surviving_mbs {
            if cancel.is_some_and(|c| c.is_cancelled()) {
                return Err(FormatError::Cancelled);
            }
            let (mut mask, decoded_p1) = self.eval_phase1_mb(
                rg_idx,
                mb_idx,
                plan,
                proj_payload_cols,
                time_col_idx,
                time_range,
                lookups,
                preds,
                filter_exprs,
                subs,
                dict_sub_bitmaps,
                l0_local,
                read_block,
                read_threads,
                retained,
                None,
                cancel,
            )?;
            let hits = mask.count_ones();
            if hits > 0 {
                if let Some(lim) = limit_remaining {
                    let rem = lim.saturating_sub(active_rows);
                    if rem == 0 {
                        break;
                    }
                    if hits > rem {
                        trim_bitmap_mask(&mut mask, rem, trim_tail);
                        active_mbs.push((mb_idx, mask, decoded_p1));
                        break;
                    }
                    active_rows = active_rows.saturating_add(hits);
                    active_mbs.push((mb_idx, mask, decoded_p1));
                    if active_rows >= lim {
                        break;
                    }
                } else {
                    active_rows = active_rows.saturating_add(hits);
                    active_mbs.push((mb_idx, mask, decoded_p1));
                }
            }
        }
        Ok(active_mbs)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn eval_phase1_mbs_batched_payload(
        &self,
        rg_idx: usize,
        surviving_mbs: &[usize],
        plan: &Arc<RgIoPlan>,
        proj_payload_cols: &[usize],
        time_col_idx: Option<usize>,
        time_range: &TimeRange,
        lookups: &[(usize, &IdLookup)],
        preds: &[(usize, &Predicate)],
        filter_exprs: &[ResolvedFilterExpr],
        subs: &[Vec<ResolvedSubTarget>],
        dict_sub_bitmaps: &[Vec<Option<Bitmap>>],
        l0_local: Option<&ParsedL0Payload>,
        read_block: &BlockCacheReader,
        threads: usize,
        retained: &RetainedPackChunks,
        cancel: Option<&Arc<dyn CancelFlag>>,
    ) -> Result<Vec<ActiveMiniBlock>, FormatError> {
        if cancel.is_some_and(|c| c.is_cancelled()) {
            return Err(FormatError::Cancelled);
        }
        // Stage 1: Evaluate narrow predicates, 3VL filter_exprs, and pure-narrow CNF substring
        // clauses across surviving MBs so masks are as selective as possible before touching `.ctpk`.
        let mut narrow_work_bytes = 0usize;
        for &mb_idx in surviving_mbs {
            for &pidx in &plan.phase1_phys_cols {
                if self.meta.col_dir[pidx].locality_group != LocalityGroup::ExternalPayload {
                    narrow_work_bytes = narrow_work_bytes
                        .saturating_add(self.meta.rg_blocks(pidx, rg_idx)[mb_idx].raw_len as usize);
                }
            }
        }
        let narrow_workers = effective_read_threads(narrow_work_bytes, threads);
        let mut active: Vec<ActiveMiniBlock> = if narrow_workers > 1 && surviving_mbs.len() >= 2 {
            let meta = Arc::clone(&self.meta);
            let plan_arc = Arc::clone(plan);
            let block_reader = read_block.clone();
            let p1_dicts = self.preload_p1_dicts(plan);
            let owned_lookups: Arc<Vec<(usize, IdLookup)>> =
                Arc::new(lookups.iter().map(|&(c, lk)| (c, (*lk).clone())).collect());
            let owned_preds: Arc<Vec<(usize, Predicate)>> =
                Arc::new(preds.iter().map(|&(c, p)| (c, (*p).clone())).collect());
            let owned_filter_exprs: Arc<Vec<ResolvedFilterExpr>> = Arc::new(filter_exprs.to_vec());
            let owned_subs: Arc<Vec<Vec<ResolvedSubTarget>>> = Arc::new(subs.to_vec());
            let owned_dict_sub_bitmaps: Arc<Vec<Vec<Option<Bitmap>>>> =
                Arc::new(dict_sub_bitmaps.to_vec());
            let time_bounds = time_range.bounds_ns();
            let per_mb = parallel_map_in_order_static(
                surviving_mbs.to_vec(),
                narrow_workers,
                move |mb_idx| {
                    let (mask, decoded_p1) = eval_phase1_mb_narrow_static(
                        &meta,
                        rg_idx,
                        mb_idx,
                        &plan_arc,
                        time_col_idx,
                        time_bounds,
                        &owned_lookups,
                        &owned_preds,
                        &owned_filter_exprs,
                        &owned_subs,
                        &owned_dict_sub_bitmaps,
                        &p1_dicts,
                        &block_reader,
                        None,
                    )?;
                    Ok((mb_idx, mask, decoded_p1))
                },
            )?;
            per_mb
                .into_iter()
                .filter(|(_, mask, _)| mask.count_ones() > 0)
                .collect()
        } else {
            let mut out = Vec::with_capacity(surviving_mbs.len());
            for &mb_idx in surviving_mbs {
                if cancel.is_some_and(|c| c.is_cancelled()) {
                    return Err(FormatError::Cancelled);
                }
                let (mask, decoded_p1) = self.eval_phase1_mb_narrow(
                    rg_idx,
                    mb_idx,
                    plan,
                    time_col_idx,
                    time_range,
                    lookups,
                    preds,
                    filter_exprs,
                    subs,
                    dict_sub_bitmaps,
                    read_block,
                    None,
                )?;
                if mask.count_ones() > 0 {
                    out.push((mb_idx, mask, decoded_p1));
                }
            }
            out
        };

        if active.is_empty() {
            return Ok(active);
        }

        // Stage 2: Evaluate each mixed/payload CNF clause ONCE across all surviving MBs so `.ctpk`
        // frame reads are deduplicated into a single wave per pack, evaluating narrow disjuncts
        // first to shrink per-MB remaining masks before touching ExternalPayload columns.
        for (ci, clause) in subs.iter().enumerate() {
            let clause_has_payload = clause.iter().any(|t| {
                self.meta.col_dir[t.phys_col].locality_group == LocalityGroup::ExternalPayload
            });
            if !clause_has_payload {
                continue;
            }
            if clause.is_empty() {
                return Ok(Vec::new());
            }

            let mut clause_matched: Vec<Bitmap> = active
                .iter()
                .map(|(_, mask, _)| Bitmap::new_zeroed(mask.len()))
                .collect();
            let mut remaining: Vec<Bitmap> =
                active.iter().map(|(_, mask, _)| mask.clone()).collect();

            // 2a. Narrow disjuncts first across all active MBs.
            for (di, target) in clause.iter().enumerate() {
                let cidx = target.phys_col;
                if self.meta.col_dir[cidx].locality_group == LocalityGroup::ExternalPayload {
                    continue;
                }
                let dict_bm = dict_sub_bitmaps
                    .get(ci)
                    .and_then(|v| v.get(di))
                    .and_then(Option::as_ref);
                for (pos, (mb_idx, _, decoded_p1)) in active.iter_mut().enumerate() {
                    if remaining[pos].all_zeros() {
                        continue;
                    }
                    let mb_row_count = self.meta.rg_blocks(0, rg_idx)[*mb_idx].row_count as usize;
                    let hits = eval_narrow_sub_disjunct(
                        &self.meta,
                        rg_idx,
                        *mb_idx,
                        mb_row_count,
                        target,
                        dict_bm,
                        &remaining[pos],
                        &|c| self.get_cached_dict(c),
                        read_block,
                        decoded_p1,
                    )?;
                    if !hits.all_zeros() {
                        clause_matched[pos] = clause_matched[pos].or(&hits)?;
                        remaining[pos] = remaining[pos].and(&hits.not())?;
                    }
                }
            }

            // 2b. ExternalPayload disjuncts grouped by `(needle, case_insensitive)` ONLY on rows
            // still unmatched in `remaining`, so all grouped columns share one `.ctpk` pass.
            let payload_groups = group_payload_or_disjuncts(&self.meta, clause);
            for group in payload_groups {
                if cancel.is_some_and(|c| c.is_cancelled()) {
                    return Err(FormatError::Cancelled);
                }
                if remaining.iter().all(Bitmap::all_zeros) {
                    break;
                }

                let any_projected = group
                    .targets
                    .iter()
                    .any(|t| proj_payload_cols.contains(&t.phys_col));
                let needs_fast_path_meta = group.targets.iter().any(|t| {
                    let cidx = t.phys_col;
                    let rg_blocks = self.meta.rg_blocks(cidx, rg_idx);
                    active
                        .iter()
                        .enumerate()
                        .any(|(pos, (mb_idx, _, decoded_p1))| {
                            !remaining[pos].all_zeros()
                                && !decoded_p1.contains_key(&cidx)
                                && !is_payload_blk_all_null(&rg_blocks[*mb_idx])
                        })
                });
                let fast_meta = if needs_fast_path_meta {
                    self.compute_inline_fast_path_meta(subs, ci, &group, l0_local, rg_idx)?
                } else {
                    InlineFastPathMeta::default()
                };

                let mut inline_tasks: Vec<(usize, usize, usize, usize, BlockEntry, Bitmap)> =
                    Vec::new();
                for &t in &group.targets {
                    let cidx = t.phys_col;
                    let col_inline_ok =
                        fast_meta.col_inline_ok.get(&cidx).copied().unwrap_or(false);
                    if !col_inline_ok {
                        continue;
                    }
                    let rg_blocks = self.meta.rg_blocks(cidx, rg_idx);
                    for (pos, (mb_idx, _, decoded_p1)) in active.iter().enumerate() {
                        if remaining[pos].all_zeros() || decoded_p1.contains_key(&cidx) {
                            continue;
                        }
                        let blk = &rg_blocks[*mb_idx];
                        if is_payload_blk_all_null(blk) {
                            // Disjunct produces 0 hits for this MB (do NOT zero other OR branches).
                            continue;
                        }
                        let mb_row_count =
                            self.meta.rg_blocks(0, rg_idx)[*mb_idx].row_count as usize;
                        inline_tasks.push((
                            pos,
                            cidx,
                            *mb_idx,
                            mb_row_count,
                            *blk,
                            remaining[pos].clone(),
                        ));
                    }
                }

                if !inline_tasks.is_empty() {
                    let (inline_results, _) = self.eval_inline_fast_path_blocks(
                        rg_idx,
                        group.needle,
                        group.case_insensitive,
                        &fast_meta.pack_chunk_counts,
                        &fast_meta.pack_has_edges,
                        read_block,
                        threads,
                        inline_tasks,
                        cancel,
                    )?;
                    for (pos, bm) in inline_results {
                        let hits = bm.and(&remaining[pos])?;
                        if !hits.all_zeros() {
                            clause_matched[pos] = clause_matched[pos].or(&hits)?;
                            remaining[pos] = remaining[pos].and(&hits.not())?;
                        }
                    }
                    if remaining.iter().all(Bitmap::all_zeros) {
                        break;
                    }
                }

                // Hoist the `.ctpk` CR01 plan ONCE per `group` across all grouped columns.
                let mut cr01_pack_and_plan: Option<(Arc<ChunkPackReader>, Arc<Cr01PackPlan>)> =
                    None;
                if l0_local.is_none()
                    && self.meta.schema_meta.pack_ids.len() == 1
                    && !any_projected
                    && !group.needle.is_empty()
                {
                    let any_cr01_col = group.targets.iter().any(|t| {
                        let cidx = t.phys_col;
                        let col_inline_ok =
                            fast_meta.col_inline_ok.get(&cidx).copied().unwrap_or(false);
                        !col_inline_ok && self.meta.has_chunk_row_index(cidx) && {
                            let rg_blocks = self.meta.rg_blocks(cidx, rg_idx);
                            active
                                .iter()
                                .enumerate()
                                .any(|(pos, (mb_idx, _, decoded_p1))| {
                                    !remaining[pos].all_zeros()
                                        && !decoded_p1.contains_key(&cidx)
                                        && !is_payload_blk_all_null(&rg_blocks[*mb_idx])
                                })
                        }
                    });
                    if any_cr01_col {
                        let pack_id = self.meta.schema_meta.pack_ids[0];
                        let hint_short_circuits = self.meta.pack_hint(pack_id).is_some_and(|h| {
                            pack_hint_short_circuits_all(h, group.needle, group.case_insensitive)
                        });
                        if !hint_short_circuits {
                            let pack_opt = match self.resolve_pack(pack_id) {
                                Ok(pack) => Some(pack),
                                Err(FormatError::MissingPack { .. }) => None,
                                Err(e) => return Err(e),
                            };
                            if let Some(pack) = pack_opt
                                && let Some(cr01_plan) = prepare_cr01_pack_plan(
                                    &pack,
                                    group.needle,
                                    group.case_insensitive,
                                    threads,
                                    cancel,
                                )?
                            {
                                cr01_pack_and_plan = Some((pack, Arc::new(cr01_plan)));
                            }
                        }
                    }
                }

                let mut batch_pairs: Vec<(usize, &ResolvedSubTarget)> = Vec::new();
                let mut missing: Vec<(usize, &ResolvedSubTarget, usize, BlockEntry)> = Vec::new();

                for &t in &group.targets {
                    let cidx = t.phys_col;
                    let col_inline_ok =
                        fast_meta.col_inline_ok.get(&cidx).copied().unwrap_or(false);
                    let rg_blocks = self.meta.rg_blocks(cidx, rg_idx);
                    if col_inline_ok {
                        for (pos, (mb_idx, _, decoded_p1)) in active.iter().enumerate() {
                            if !remaining[pos].all_zeros()
                                && decoded_p1.contains_key(&cidx)
                                && !is_payload_blk_all_null(&rg_blocks[*mb_idx])
                            {
                                batch_pairs.push((pos, t));
                            }
                        }
                        continue;
                    }
                    if let Some((ref pack, ref cr01_plan)) = cr01_pack_and_plan
                        && self.meta.has_chunk_row_index(cidx)
                    {
                        for (pos, (mb_idx, _, decoded_p1)) in active.iter().enumerate() {
                            if !remaining[pos].all_zeros()
                                && decoded_p1.contains_key(&cidx)
                                && !is_payload_blk_all_null(&rg_blocks[*mb_idx])
                            {
                                batch_pairs.push((pos, t));
                            }
                        }
                        self.eval_cr01_col_in_rg(
                            rg_idx,
                            cidx,
                            pack,
                            cr01_plan,
                            group.needle,
                            group.case_insensitive,
                            &active,
                            &mut remaining,
                            &mut clause_matched,
                            read_block,
                            threads,
                            cancel,
                        )?;
                        continue;
                    }
                    for (pos, (mb_idx, _, decoded_p1)) in active.iter().enumerate() {
                        if remaining[pos].all_zeros() {
                            continue;
                        }
                        let blk = &rg_blocks[*mb_idx];
                        if is_payload_blk_all_null(blk) {
                            // Disjunct produces 0 hits for this MB (do NOT zero other OR branches).
                            continue;
                        }
                        let mb_row_count =
                            self.meta.rg_blocks(0, rg_idx)[*mb_idx].row_count as usize;
                        if !decoded_p1.contains_key(&cidx) {
                            missing.push((pos, t, mb_row_count, *blk));
                        }
                        batch_pairs.push((pos, t));
                    }
                }

                if !batch_pairs.is_empty() {
                    missing.retain(|&(pos, _, _, _)| !remaining[pos].all_zeros());
                    let active_pairs: Vec<(usize, &ResolvedSubTarget)> = batch_pairs
                        .into_iter()
                        .filter(|&(pos, _)| !remaining[pos].all_zeros())
                        .collect();

                    let mut needed_blks: Vec<BlockEntry> =
                        missing.iter().map(|&(_, _, _, blk)| blk).collect();
                    for &(pos, t) in &active_pairs {
                        let mb_idx = active[pos].0;
                        for &h in &t.ancestor_headers {
                            needed_blks.push(self.meta.rg_blocks(h, rg_idx)[mb_idx]);
                        }
                    }
                    let on_demand_reader = self.load_blocks_on_demand(&needed_blks, read_block)?;

                    let mut anc_by_pair: HashMap<(usize, usize), AncestorChainMap> = HashMap::new();
                    for &(pos, t) in &active_pairs {
                        if t.ancestor_headers.is_empty()
                            || anc_by_pair.contains_key(&(pos, t.phys_col))
                        {
                            continue;
                        }
                        let mb_idx = active[pos].0;
                        let mb_row_count =
                            self.meta.rg_blocks(0, rg_idx)[mb_idx].row_count as usize;
                        let anc = decode_ancestor_chain_map(
                            &self.meta,
                            rg_idx,
                            mb_idx,
                            mb_row_count,
                            &t.ancestor_headers,
                            &|b| on_demand_reader.read_block(b),
                        )?;
                        anc_by_pair.insert((pos, t.phys_col), anc);
                    }

                    if !missing.is_empty() {
                        if threads > 1 && missing.len() >= 2 {
                            let block_reader = on_demand_reader.clone();
                            let decode_items: Vec<(usize, usize, usize, bool, BlockEntry)> =
                                missing
                                    .iter()
                                    .map(|&(pos, t, mb_row_count, blk)| {
                                        let expected_len = anc_by_pair
                                            .get(&(pos, t.phys_col))
                                            .map_or(mb_row_count, |a| a.expected_item_count);
                                        (pos, t.phys_col, expected_len, t.is_varlen_child, blk)
                                    })
                                    .collect();
                            let decoded_missing = parallel_map_in_order_static(
                                decode_items,
                                threads,
                                move |(pos, cidx, expected_len, is_varlen, blk)| {
                                    let raw = block_reader.read_block(&blk)?;
                                    let inner = if is_varlen {
                                        parse_varlen_payload_refs_body(&raw, expected_len)?.1
                                    } else {
                                        &raw
                                    };
                                    let refs = decode_payload_refs_flat(
                                        inner,
                                        expected_len,
                                        MAX_BATCH_DECODED_BYTES,
                                    )?;
                                    Ok((pos, cidx, refs))
                                },
                            )?;
                            for (pos, cidx, refs) in decoded_missing {
                                active[pos]
                                    .2
                                    .insert(cidx, DecodedPhase1::FlatPayloadRefs(Arc::new(refs)));
                            }
                        } else {
                            for (pos, t, mb_row_count, _) in missing {
                                if cancel.is_some_and(|c| c.is_cancelled()) {
                                    return Err(FormatError::Cancelled);
                                }
                                let mb_idx = active[pos].0;
                                let expected_len = anc_by_pair
                                    .get(&(pos, t.phys_col))
                                    .map_or(mb_row_count, |a| a.expected_item_count);
                                self.ensure_p1_col(
                                    t.phys_col,
                                    rg_idx,
                                    mb_idx,
                                    expected_len,
                                    &on_demand_reader,
                                    &mut active[pos].2,
                                )?;
                            }
                        }
                    }

                    let mut expanded_masks: Vec<Option<Bitmap>> =
                        Vec::with_capacity(active_pairs.len());
                    let mut entries: Vec<(usize, usize)> = Vec::with_capacity(active_pairs.len());
                    for &(pos, t) in &active_pairs {
                        if let Some(anc) = anc_by_pair.get(&(pos, t.phys_col)) {
                            let imask = anc.expand_top_mask(&remaining[pos], true)?;
                            if imask.all_zeros() {
                                continue;
                            }
                            expanded_masks.push(Some(imask));
                        } else {
                            expanded_masks.push(None);
                        }
                        entries.push((pos, t.phys_col));
                    }

                    let mut mb_inputs: Vec<(Arc<FlatPayloadRefs>, &Bitmap)> =
                        Vec::with_capacity(entries.len());
                    for (&(pos, cidx), item_mask_opt) in entries.iter().zip(expanded_masks.iter()) {
                        let (_, _, decoded_p1) = &active[pos];
                        let DecodedPhase1::FlatPayloadRefs(refs) = &decoded_p1[&cidx] else {
                            return Err(FormatError::Corrupt {
                                reason: "unexpected Phase 1 variant for ExternalPayload substring query",
                            });
                        };
                        let mask_ref = item_mask_opt.as_ref().unwrap_or(&remaining[pos]);
                        mb_inputs.push((Arc::clone(refs), mask_ref));
                    }
                    if !mb_inputs.is_empty() {
                        let batch_bms = self.eval_payload_refs_substring_batch(
                            &mb_inputs,
                            group.needle,
                            group.case_insensitive,
                            l0_local,
                            threads,
                            any_projected.then_some(retained),
                            cancel,
                        )?;
                        for ((pos, cidx), bm) in entries.into_iter().zip(batch_bms) {
                            let top_bm = if let Some(anc) = anc_by_pair.get(&(pos, cidx)) {
                                let mb_row_count = self.meta.rg_blocks(0, rg_idx)[active[pos].0]
                                    .row_count
                                    as usize;
                                Some(anc.fold_item_hits_to_top(&bm, mb_row_count)?)
                            } else {
                                None
                            };
                            let hits = top_bm.as_ref().unwrap_or(&bm).and(&remaining[pos])?;
                            if !hits.all_zeros() {
                                clause_matched[pos] = clause_matched[pos].or(&hits)?;
                                remaining[pos] = remaining[pos].and(&hits.not())?;
                            }
                        }
                    }
                }
            }

            for (pos, (_, mask, _)) in active.iter_mut().enumerate() {
                *mask = mask.and(&clause_matched[pos])?;
            }
            active.retain(|(_, mask, _)| mask.count_ones() > 0);
            if active.is_empty() {
                break;
            }
        }

        Ok(active)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn eval_phase1_mb(
        &self,
        rg_idx: usize,
        mb_idx: usize,
        plan: &RgIoPlan,
        proj_payload_cols: &[usize],
        time_col_idx: Option<usize>,
        time_range: &TimeRange,
        lookups: &[(usize, &IdLookup)],
        preds: &[(usize, &Predicate)],
        filter_exprs: &[ResolvedFilterExpr],
        subs: &[Vec<ResolvedSubTarget>],
        dict_sub_bitmaps: &[Vec<Option<Bitmap>>],
        l0_local: Option<&ParsedL0Payload>,
        read_block: &BlockCacheReader,
        read_threads: usize,
        retained: &RetainedPackChunks,
        preload_always_matched_col: Option<usize>,
        cancel: Option<&Arc<dyn CancelFlag>>,
    ) -> Result<(Bitmap, HashMap<usize, DecodedPhase1>), FormatError> {
        let (mut mask, mut decoded_p1) = self.eval_phase1_mb_narrow(
            rg_idx,
            mb_idx,
            plan,
            time_col_idx,
            time_range,
            lookups,
            preds,
            filter_exprs,
            subs,
            dict_sub_bitmaps,
            read_block,
            preload_always_matched_col,
        )?;
        if mask.all_zeros() {
            return Ok((mask, decoded_p1));
        }

        let mb_row_count = self.meta.rg_blocks(0, rg_idx)[mb_idx].row_count as usize;
        for (ci, clause) in subs.iter().enumerate() {
            let clause_has_payload = clause.iter().any(|t| {
                self.meta.col_dir[t.phys_col].locality_group == LocalityGroup::ExternalPayload
            });
            if !clause_has_payload {
                continue;
            }
            if clause.is_empty() {
                return Ok((Bitmap::new_zeroed(mb_row_count), decoded_p1));
            }

            let mut clause_matched = Bitmap::new_zeroed(mb_row_count);
            let mut remaining = mask.clone();

            // Narrow disjuncts first so `remaining` is minimized before touching `.ctpk` / L0.
            for (di, target) in clause.iter().enumerate() {
                let cidx = target.phys_col;
                if self.meta.col_dir[cidx].locality_group == LocalityGroup::ExternalPayload {
                    continue;
                }
                if remaining.all_zeros() {
                    break;
                }
                let dict_bm = dict_sub_bitmaps
                    .get(ci)
                    .and_then(|v| v.get(di))
                    .and_then(Option::as_ref);
                let hits = eval_narrow_sub_disjunct(
                    &self.meta,
                    rg_idx,
                    mb_idx,
                    mb_row_count,
                    target,
                    dict_bm,
                    &remaining,
                    &|c| self.get_cached_dict(c),
                    read_block,
                    &mut decoded_p1,
                )?;
                if !hits.all_zeros() {
                    clause_matched = clause_matched.or(&hits)?;
                    remaining = remaining.and(&hits.not())?;
                }
            }

            // ExternalPayload disjuncts grouped by `(needle, case_insensitive)` ONLY on rows
            // still in `remaining`.
            let payload_groups = group_payload_or_disjuncts(&self.meta, clause);
            for group in payload_groups {
                if remaining.all_zeros() {
                    break;
                }
                if cancel.is_some_and(|c| c.is_cancelled()) {
                    return Err(FormatError::Cancelled);
                }

                let needs_fast_path_meta = !remaining.all_zeros()
                    && group.targets.iter().any(|t| {
                        let cidx = t.phys_col;
                        let blk = &self.meta.rg_blocks(cidx, rg_idx)[mb_idx];
                        !decoded_p1.contains_key(&cidx) && !is_payload_blk_all_null(blk)
                    });
                let fast_meta = if needs_fast_path_meta {
                    self.compute_inline_fast_path_meta(subs, ci, &group, l0_local, rg_idx)?
                } else {
                    InlineFastPathMeta::default()
                };

                let mut inline_tasks: Vec<(usize, usize, usize, usize, BlockEntry, Bitmap)> =
                    Vec::new();
                let mut batch_targets: Vec<&ResolvedSubTarget> = Vec::new();
                let mut missing: Vec<(&ResolvedSubTarget, BlockEntry)> = Vec::new();

                for &t in &group.targets {
                    let cidx = t.phys_col;
                    let blk = &self.meta.rg_blocks(cidx, rg_idx)[mb_idx];
                    if is_payload_blk_all_null(blk) {
                        continue;
                    }
                    let col_inline_ok =
                        fast_meta.col_inline_ok.get(&cidx).copied().unwrap_or(false);
                    if !decoded_p1.contains_key(&cidx) && col_inline_ok {
                        inline_tasks.push((0, cidx, mb_idx, mb_row_count, *blk, remaining.clone()));
                    } else {
                        if !decoded_p1.contains_key(&cidx) {
                            missing.push((t, *blk));
                        }
                        batch_targets.push(t);
                    }
                }

                if !inline_tasks.is_empty() {
                    let (inline_results, _) = self.eval_inline_fast_path_blocks(
                        rg_idx,
                        group.needle,
                        group.case_insensitive,
                        &fast_meta.pack_chunk_counts,
                        &fast_meta.pack_has_edges,
                        read_block,
                        read_threads,
                        inline_tasks,
                        cancel,
                    )?;
                    for (_, bm) in inline_results {
                        let hits = bm.and(&remaining)?;
                        if !hits.all_zeros() {
                            clause_matched = clause_matched.or(&hits)?;
                            remaining = remaining.and(&hits.not())?;
                        }
                    }
                }

                if !remaining.all_zeros() && !batch_targets.is_empty() {
                    let mut needed_blks: Vec<BlockEntry> =
                        missing.iter().map(|&(_, blk)| blk).collect();
                    for t in &batch_targets {
                        for &h in &t.ancestor_headers {
                            needed_blks.push(self.meta.rg_blocks(h, rg_idx)[mb_idx]);
                        }
                    }
                    let on_demand_reader = self.load_blocks_on_demand(&needed_blks, read_block)?;

                    let mut anc_by_col: HashMap<usize, AncestorChainMap> = HashMap::new();
                    for t in &batch_targets {
                        if t.ancestor_headers.is_empty() || anc_by_col.contains_key(&t.phys_col) {
                            continue;
                        }
                        let anc = decode_ancestor_chain_map(
                            &self.meta,
                            rg_idx,
                            mb_idx,
                            mb_row_count,
                            &t.ancestor_headers,
                            &|b| on_demand_reader.read_block(b),
                        )?;
                        anc_by_col.insert(t.phys_col, anc);
                    }

                    if !missing.is_empty() {
                        if read_threads > 1 && missing.len() >= 2 {
                            let block_reader = on_demand_reader.clone();
                            let decode_items: Vec<(usize, usize, bool, BlockEntry)> = missing
                                .iter()
                                .map(|&(t, blk)| {
                                    let expected_len = anc_by_col
                                        .get(&t.phys_col)
                                        .map_or(mb_row_count, |a| a.expected_item_count);
                                    (t.phys_col, expected_len, t.is_varlen_child, blk)
                                })
                                .collect();
                            let decoded_missing = parallel_map_in_order_static(
                                decode_items,
                                read_threads,
                                move |(cidx, expected_len, is_varlen, blk)| {
                                    let raw = block_reader.read_block(&blk)?;
                                    let inner = if is_varlen {
                                        parse_varlen_payload_refs_body(&raw, expected_len)?.1
                                    } else {
                                        &raw
                                    };
                                    let refs = decode_payload_refs_flat(
                                        inner,
                                        expected_len,
                                        MAX_BATCH_DECODED_BYTES,
                                    )?;
                                    Ok((cidx, refs))
                                },
                            )?;
                            for (cidx, refs) in decoded_missing {
                                decoded_p1
                                    .insert(cidx, DecodedPhase1::FlatPayloadRefs(Arc::new(refs)));
                            }
                        } else {
                            for (t, _) in missing {
                                if cancel.is_some_and(|c| c.is_cancelled()) {
                                    return Err(FormatError::Cancelled);
                                }
                                let expected_len = anc_by_col
                                    .get(&t.phys_col)
                                    .map_or(mb_row_count, |a| a.expected_item_count);
                                self.ensure_p1_col(
                                    t.phys_col,
                                    rg_idx,
                                    mb_idx,
                                    expected_len,
                                    &on_demand_reader,
                                    &mut decoded_p1,
                                )?;
                            }
                        }
                    }

                    let mut expanded_masks: Vec<Option<Bitmap>> =
                        Vec::with_capacity(batch_targets.len());
                    let mut active_cols: Vec<usize> = Vec::with_capacity(batch_targets.len());
                    for &t in &batch_targets {
                        if let Some(anc) = anc_by_col.get(&t.phys_col) {
                            let imask = anc.expand_top_mask(&remaining, true)?;
                            if imask.all_zeros() {
                                continue;
                            }
                            expanded_masks.push(Some(imask));
                        } else {
                            expanded_masks.push(None);
                        }
                        active_cols.push(t.phys_col);
                    }

                    let mut mb_inputs: Vec<(Arc<FlatPayloadRefs>, &Bitmap)> =
                        Vec::with_capacity(active_cols.len());
                    for (&cidx, item_mask_opt) in active_cols.iter().zip(expanded_masks.iter()) {
                        let DecodedPhase1::FlatPayloadRefs(refs) = &decoded_p1[&cidx] else {
                            return Err(FormatError::Corrupt {
                                reason: "unexpected Phase 1 variant for substring query",
                            });
                        };
                        let mask_ref = item_mask_opt.as_ref().unwrap_or(&remaining);
                        mb_inputs.push((Arc::clone(refs), mask_ref));
                    }
                    if !mb_inputs.is_empty() {
                        let any_projected = group
                            .targets
                            .iter()
                            .any(|t| proj_payload_cols.contains(&t.phys_col));
                        let batch_bms = self.eval_payload_refs_substring_batch(
                            &mb_inputs,
                            group.needle,
                            group.case_insensitive,
                            l0_local,
                            read_threads,
                            any_projected.then_some(retained),
                            cancel,
                        )?;
                        for (cidx, bm) in active_cols.into_iter().zip(batch_bms) {
                            let top_bm = if let Some(anc) = anc_by_col.get(&cidx) {
                                Some(anc.fold_item_hits_to_top(&bm, mb_row_count)?)
                            } else {
                                None
                            };
                            let hits = top_bm.as_ref().unwrap_or(&bm).and(&remaining)?;
                            if !hits.all_zeros() {
                                clause_matched = clause_matched.or(&hits)?;
                                remaining = remaining.and(&hits.not())?;
                            }
                        }
                    }
                }
            }

            mask = mask.and(&clause_matched)?;
            if mask.all_zeros() {
                return Ok((mask, decoded_p1));
            }
        }

        Ok((mask, decoded_p1))
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn eval_phase1_mb_narrow(
        &self,
        rg_idx: usize,
        mb_idx: usize,
        plan: &RgIoPlan,
        time_col_idx: Option<usize>,
        time_range: &TimeRange,
        lookups: &[(usize, &IdLookup)],
        preds: &[(usize, &Predicate)],
        filter_exprs: &[ResolvedFilterExpr],
        subs: &[Vec<ResolvedSubTarget>],
        dict_sub_bitmaps: &[Vec<Option<Bitmap>>],
        read_block: &BlockCacheReader,
        preload_always_matched_col: Option<usize>,
    ) -> Result<(Bitmap, HashMap<usize, DecodedPhase1>), FormatError> {
        eval_phase1_mb_narrow_impl(
            &self.meta,
            rg_idx,
            mb_idx,
            plan,
            time_col_idx,
            time_range.bounds_ns(),
            lookups,
            preds,
            filter_exprs,
            subs,
            dict_sub_bitmaps,
            &|cidx| self.get_cached_dict(cidx),
            read_block,
            preload_always_matched_col,
        )
    }

    pub(crate) fn ensure_p1_col(
        &self,
        pidx: usize,
        rg_idx: usize,
        mb_idx: usize,
        mb_row_count: usize,
        read_block: &BlockCacheReader,
        decoded_p1: &mut HashMap<usize, DecodedPhase1>,
    ) -> Result<(), FormatError> {
        ensure_p1_col_with_meta(
            &self.meta,
            pidx,
            rg_idx,
            mb_idx,
            mb_row_count,
            &|cidx| self.get_cached_dict(cidx),
            read_block,
            decoded_p1,
        )
    }

    pub(crate) fn compute_inline_fast_path_meta(
        &self,
        subs: &[Vec<ResolvedSubTarget>],
        ci: usize,
        group: &PayloadOrGroup<'_>,
        l0_local: Option<&ParsedL0Payload>,
        rg_idx: usize,
    ) -> Result<InlineFastPathMeta, FormatError> {
        enum ShortCircuitPack {
            Hint(usize),
            Resolved(Arc<ChunkPackReader>),
        }

        let mut pack_chunk_counts = Vec::new();
        let mut pack_has_edges = Vec::new();
        let mut checked_packs: Vec<ShortCircuitPack> = Vec::new();
        let mut all_short_circuit = false;

        if l0_local.is_none() && !self.meta.schema_meta.pack_ids.is_empty() {
            all_short_circuit = true;
            pack_chunk_counts.reserve(self.meta.schema_meta.pack_ids.len());
            pack_has_edges.reserve(self.meta.schema_meta.pack_ids.len());
            checked_packs.reserve(self.meta.schema_meta.pack_ids.len());
            let rg = &self.meta.rg_dir[rg_idx];
            for (pack_idx, &pack_id) in self.meta.schema_meta.pack_ids.iter().enumerate() {
                if !rg.may_ref_pack(pack_idx) {
                    pack_chunk_counts.push(0);
                    pack_has_edges.push(false);
                    continue;
                }
                if let Some(hint) = self.meta.schema_meta.pack_hints.get(pack_idx)
                    && pack_hint_short_circuits_all(hint, group.needle, group.case_insensitive)
                {
                    pack_chunk_counts.push(hint.chunk_count as usize);
                    pack_has_edges.push(hint.has_edges);
                    checked_packs.push(ShortCircuitPack::Hint(pack_idx));
                    continue;
                }
                let pack = match self.resolve_pack(pack_id) {
                    Ok(p) => p,
                    Err(FormatError::MissingPack { .. }) => {
                        all_short_circuit = false;
                        break;
                    }
                    Err(e) => return Err(e),
                };
                if !pack_short_circuits_all(&pack, group.needle, group.case_insensitive)? {
                    all_short_circuit = false;
                    break;
                }
                pack_chunk_counts.push(pack.toc().chunks.len());
                pack_has_edges.push(pack.postscript().edge_table_len > 0);
                checked_packs.push(ShortCircuitPack::Resolved(pack));
            }
        }

        let mut col_inline_ok = HashMap::with_capacity(group.targets.len());
        if all_short_circuit {
            for &t in &group.targets {
                let cidx = t.phys_col;
                let mut needed_by_other = false;
                'other: for (oci, oclause) in subs.iter().enumerate() {
                    for ot in oclause {
                        let oc = ot.phys_col;
                        let osq = &ot.query;
                        if (oci != ci
                            || (osq.needle.as_slice(), osq.case_insensitive)
                                != (group.needle, group.case_insensitive))
                            && oc == cidx
                        {
                            for checked in &checked_packs {
                                let sc = match checked {
                                    ShortCircuitPack::Hint(pidx) => {
                                        self.meta.schema_meta.pack_hints.get(*pidx).is_some_and(
                                            |hint| {
                                                pack_hint_short_circuits_all(
                                                    hint,
                                                    &osq.needle,
                                                    osq.case_insensitive,
                                                )
                                            },
                                        )
                                    }
                                    ShortCircuitPack::Resolved(pack) => pack_short_circuits_all(
                                        pack,
                                        &osq.needle,
                                        osq.case_insensitive,
                                    )?,
                                };
                                if !sc {
                                    needed_by_other = true;
                                    break 'other;
                                }
                            }
                        }
                    }
                }
                col_inline_ok.insert(cidx, !needed_by_other);
            }
        }

        Ok(InlineFastPathMeta {
            col_inline_ok,
            pack_chunk_counts,
            pack_has_edges,
        })
    }

    /// Coalesce-reads any `blocks` missing from `read_block` in one batch.
    pub(crate) fn load_blocks_on_demand(
        &self,
        blocks: &[BlockEntry],
        read_block: &BlockCacheReader,
    ) -> Result<BlockCacheReader, FormatError> {
        let plan = plan_missing_blocks_on_demand(blocks, read_block)?;
        if plan.missing.is_empty() {
            return Ok(read_block.clone());
        }
        let fetched = if self.staged_exact_reads {
            fetch_exact_blocks(self.reader.as_ref(), &plan.missing)?
        } else {
            fetch_coalesced_blocks(
                self.reader.as_ref(),
                &plan.missing,
                self.retained_tail_start,
            )?
        };
        Ok(install_blocks_on_demand(
            read_block,
            plan.carried_from_primary,
            fetched,
        ))
    }

    /// Evaluates one CR01 column of a row group by driving [`Cr01ColEvalStepper`]: every `.cetra` and `.ctpk`
    /// wave is read here, and the hits are applied to `remaining` and `clause_matched` at the end.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn eval_cr01_col_in_rg(
        &self,
        rg_idx: usize,
        cidx: usize,
        pack: &ChunkPackReader,
        cr01_plan: &Arc<Cr01PackPlan>,
        needle: &[u8],
        case_insensitive: bool,
        active: &[ActiveMiniBlock],
        remaining: &mut [Bitmap],
        clause_matched: &mut [Bitmap],
        read_block: &BlockCacheReader,
        threads: usize,
        cancel: Option<&Arc<dyn CancelFlag>>,
    ) -> Result<(), FormatError> {
        let rg_blocks0 = self.meta.rg_blocks(0, rg_idx);
        let mut surviving_mbs = Vec::with_capacity(active.len());
        for (pos, (mb_idx, _, decoded_p1)) in active.iter().enumerate() {
            if decoded_p1.contains_key(&cidx) {
                continue;
            }
            let mb_row_count = rg_blocks0
                .get(*mb_idx)
                .ok_or(FormatError::Corrupt {
                    reason: "cr01 mini-block index out of range",
                })?
                .row_count as usize;
            surviving_mbs.push((pos, *mb_idx, mb_row_count, remaining[pos].clone()));
        }

        let mut stepper = Cr01ColEvalStepper::new(
            self,
            rg_idx,
            cidx,
            needle.to_vec(),
            case_insensitive,
            Arc::clone(cr01_plan),
            pack.toc().chunks.len(),
            pack.postscript().edge_table_len > 0,
            read_block.clone(),
            surviving_mbs,
            threads,
            self.reader.is_remote(),
            pack.is_remote(),
            self.staged_exact_reads,
            self.retained_tail_start,
            pack.retained_tail_start(),
        )?;
        loop {
            match stepper.step(self, pack, cancel)? {
                Cr01ColEvalWave::NeedCetraRanges(ranges) => {
                    let bufs = self.reader.read_ranges(&ranges)?;
                    stepper.feed_cetra(bufs)?;
                }
                Cr01ColEvalWave::NeedPackRanges(ranges) => {
                    let bufs = pack.read_pack_ranges_raw(&ranges)?;
                    stepper.feed_pack(bufs)?;
                }
                Cr01ColEvalWave::Done => break,
            }
        }
        for (pos, hits) in stepper.into_hits() {
            clause_matched[pos] = clause_matched[pos].or(&hits)?;
            remaining[pos] = remaining[pos].and(&hits.not())?;
        }
        Ok(())
    }

    /// Pure range planner for `eval_inline_fast_path_blocks`: narrows `tasks` by the trigram blooms and the
    /// inline-payload flag, plans the `full` (missing) and split-inline `prefix` reads, and performs no I/O
    /// beyond the zero-I/O `read_block` lookups.
    pub(crate) fn plan_inline_fast_path_blocks(
        &self,
        rg_idx: usize,
        needle: &[u8],
        case_insensitive: bool,
        read_block: &BlockCacheReader,
        tasks: Vec<(usize, usize, usize, usize, BlockEntry, Bitmap)>,
    ) -> Result<InlineFastPathPlan, FormatError> {
        let tri_probes = extract_needle_trigram_probes(needle, case_insensitive);
        let surviving: Vec<(usize, usize, usize, usize, BlockEntry, Bitmap)> =
            if !tri_probes.is_empty() {
                let caches = self.caches.lock().unwrap_or_else(|p| p.into_inner());
                tasks
                    .into_iter()
                    .filter_map(|(pos, cidx, mb_idx, mb_row_count, blk, mask)| {
                        if (blk.block_flags & BLOCK_FLAG_NO_INLINE_PAYLOADS) != 0 {
                            return None;
                        }
                        let pruned = caches
                            .narrow_trigrams
                            .get(&cidx)
                            .and_then(|tri_vec| {
                                let global_mb_idx = self.global_mb_idx(cidx, rg_idx, mb_idx);
                                tri_vec.get(global_mb_idx).and_then(Option::as_ref)
                            })
                            .is_some_and(|bloom| !tri_probes.may_match(bloom));
                        (!pruned).then_some((pos, cidx, mb_idx, mb_row_count, blk, mask))
                    })
                    .collect()
            } else {
                tasks
                    .into_iter()
                    .filter_map(|(pos, cidx, mb_idx, mb_row_count, blk, mask)| {
                        ((blk.block_flags & BLOCK_FLAG_NO_INLINE_PAYLOADS) == 0).then_some((
                            pos,
                            cidx,
                            mb_idx,
                            mb_row_count,
                            blk,
                            mask,
                        ))
                    })
                    .collect()
            };

        let mut plan_items = Vec::with_capacity(surviving.len());
        let mut full_blks = Vec::new();
        let mut partial_ranges: Vec<Range<u64>> = Vec::new();

        for (pos, cidx, mb_idx, mb_row_count, blk, mask) in surviving {
            let (ancestor_headers, is_varlen_child) = self
                .meta
                .ancestor_headers_for_pidx(cidx)
                .unwrap_or_default();
            for &h in &ancestor_headers {
                full_blks.push(self.meta.rg_blocks(h, rg_idx)[mb_idx]);
            }
            let split_prefix = blk.payload_split_inline_prefix_len()?;
            if let Some(prefix_len) = split_prefix {
                let prefix_end = blk.offset.checked_add(u64::from(prefix_len)).ok_or(
                    FormatError::BoundsExceeded {
                        reason: "split-inline prefix end overflow",
                    },
                )?;
                let is_cached = match read_block {
                    BlockCacheReader::Slice { .. } => true,
                    BlockCacheReader::Map {
                        primary,
                        fallback,
                        overflow_reason,
                        ..
                    } => {
                        let total = (BLOCK_FRAME_HEADER_LEN as u64)
                            .checked_add(u64::from(blk.stored_len))
                            .ok_or(FormatError::BoundsExceeded {
                                reason: overflow_reason,
                            })?;
                        let full_end =
                            blk.offset
                                .checked_add(total)
                                .ok_or(FormatError::BoundsExceeded {
                                    reason: overflow_reason,
                                })?;
                        let key = (blk.offset, full_end);
                        primary.contains_key(&key)
                            || fallback.as_ref().is_some_and(|fb| fb.contains_key(&key))
                    }
                };
                if !is_cached {
                    partial_ranges.push(blk.offset..prefix_end);
                }
                plan_items.push(SurvivingInlineBlock {
                    pos,
                    mb_idx,
                    mb_row_count,
                    blk,
                    mask,
                    split_prefix_end: Some(prefix_end),
                    cached_full: is_cached,
                    ancestor_headers,
                    is_varlen_child,
                });
            } else {
                full_blks.push(blk);
                plan_items.push(SurvivingInlineBlock {
                    pos,
                    mb_idx,
                    mb_row_count,
                    blk,
                    mask,
                    split_prefix_end: None,
                    cached_full: false,
                    ancestor_headers,
                    is_varlen_child,
                });
            }
        }

        let full = plan_missing_blocks_on_demand(&full_blks, read_block)?;
        partial_ranges.sort_unstable_by_key(|r| (r.start, r.end));
        partial_ranges.dedup();
        Ok(InlineFastPathPlan {
            items: plan_items,
            missing_full_ranges: full.missing,
            carried_full_from_primary: full.carried_from_primary,
            partial_ranges,
        })
    }

    /// Evaluates the surviving inline blocks by driving [`InlineFastPathStepper`], reading each of its waves.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn eval_inline_fast_path_blocks(
        &self,
        rg_idx: usize,
        needle: &[u8],
        case_insensitive: bool,
        pack_chunk_counts: &[usize],
        pack_has_edges: &[bool],
        read_block: &BlockCacheReader,
        threads: usize,
        tasks: Vec<(usize, usize, usize, usize, BlockEntry, Bitmap)>,
        cancel: Option<&Arc<dyn CancelFlag>>,
    ) -> Result<(Vec<(usize, Bitmap)>, BlockCacheReader), FormatError> {
        let mut stepper = InlineFastPathStepper::new(
            self,
            rg_idx,
            needle.to_vec(),
            case_insensitive,
            pack_chunk_counts.to_vec(),
            pack_has_edges.to_vec(),
            read_block.clone(),
            threads,
            tasks,
            self.reader.is_remote(),
            self.staged_exact_reads,
            self.retained_tail_start,
        )?;
        loop {
            match stepper.step(self, cancel)? {
                CetraRangesWave::NeedCetraRanges(ranges) => {
                    let bufs = self.reader.read_ranges(&ranges)?;
                    stepper.feed(bufs)?;
                }
                CetraRangesWave::Done => return Ok(stepper.into_result()),
            }
        }
    }
}

/// One `.cetra` wave of the inline fast path: the ranges to read, or `Done`.
#[derive(Debug)]
pub(crate) enum CetraRangesWave {
    /// Read these `.cetra` ranges (exact, or coalesced spans) in order and pass the buffers to `feed`.
    NeedCetraRanges(Vec<Range<u64>>),
    /// Finished: call `into_result`.
    Done,
}

/// How one `.cetra` block wave is read: the exact sorted ranges, or the coalesced spans and their members.
enum CetraFetch {
    Exact(Vec<Range<u64>>),
    Coalesced(Vec<Range<u64>>, Vec<Vec<(u64, u64)>>),
}

impl CetraFetch {
    /// Plans the wave for the non-empty `missing` block ranges (the pure part of `fetch_exact_blocks` and
    /// `fetch_coalesced_blocks`). Performs no I/O.
    fn plan(
        missing: &[(u64, u64)],
        exact: bool,
        is_remote: bool,
        retained_tail_start: Option<u64>,
    ) -> Result<Self, FormatError> {
        if exact {
            return Ok(Self::Exact(plan_exact_blocks(missing)?));
        }
        let (spans, groups) = plan_coalesced_blocks(missing, is_remote, retained_tail_start)?;
        Ok(Self::Coalesced(spans, groups))
    }

    /// The ranges the caller reads: the exact ranges, or the coalesced spans.
    fn ranges(&self) -> &[Range<u64>] {
        match self {
            Self::Exact(ranges) | Self::Coalesced(ranges, _) => ranges.as_slice(),
        }
    }

    /// Maps the fetched buffers (one per `ranges` entry) back to the requested block ranges.
    fn unpack(&self, bufs: Vec<Bytes>) -> Result<HashMap<(u64, u64), Bytes>, FormatError> {
        match self {
            Self::Exact(ranges) => unpack_exact_blocks(ranges, bufs),
            Self::Coalesced(spans, groups) => unpack_coalesced_blocks(spans, groups, bufs),
        }
    }
}

/// The stage the inline fast path runs next.
#[derive(Clone, Copy, Debug)]
enum InlineStage {
    /// Single fused wave: any missing full blocks AND any split-inline prefixes together.
    Fetch,
    /// Evaluates every surviving item.
    Finish,
}

/// Planned fused wave for missing full blocks and split-inline prefixes.
struct FusedInlineFetch {
    full: Option<CetraFetch>,
    partial_ranges: Vec<Range<u64>>,
    wire_ranges: Vec<Range<u64>>,
}

/// Where the inline fast path stands between its waves.
enum InlineState {
    /// The next `step` runs this stage.
    Working(InlineStage),
    /// Awaiting `feed` for the fused full + split-inline prefix wave.
    AwaitFetch(Box<FusedInlineFetch>),
    /// The fused bytes are ready, resumed by the next `step`.
    FedFetch {
        fetched_full: Option<HashMap<(u64, u64), Bytes>>,
        partial_map: HashMap<(u64, u64), Bytes>,
    },
    /// Finished: `hits` and `read_block` are final.
    Done,
    /// Sticky after any error or misuse.
    Failed,
}

/// Owned `'static + Send` wave driver of the inline fast path (`eval_inline_fast_path_blocks`): the same reads, in
/// the same order, with the same results, yielding each `.cetra` wave to the caller.
/// Manual privacy-safe `fmt::Debug`: it never prints the needle.
pub(crate) struct InlineFastPathStepper {
    rg_idx: usize,
    needle: Vec<u8>,
    case_insensitive: bool,
    pack_chunk_counts: Vec<usize>,
    pack_has_edges: Vec<bool>,
    threads: usize,
    coalesce_remote: bool,
    exact_cetra_reads: bool,
    cetra_retained_tail_start: Option<u64>,
    read_block: BlockCacheReader,
    items: Vec<SurvivingInlineBlock>,
    missing_full: Vec<(u64, u64)>,
    carried_full: Vec<((u64, u64), Bytes)>,
    partial_ranges: Vec<Range<u64>>,
    partial_map: HashMap<(u64, u64), Bytes>,
    hits: Vec<(usize, Bitmap)>,
    state: InlineState,
}

impl fmt::Debug for InlineFastPathStepper {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state = match &self.state {
            InlineState::Working(_) => "working",
            InlineState::AwaitFetch(_) => "awaiting",
            InlineState::FedFetch { .. } => "fed",
            InlineState::Done => "done",
            InlineState::Failed => "failed",
        };
        f.debug_struct("InlineFastPathStepper")
            .field("state", &state)
            .field("rg_idx", &self.rg_idx)
            .field("needle_len", &self.needle.len())
            .field("case_insensitive", &self.case_insensitive)
            .field("items", &self.items.len())
            .field("partial_ranges", &self.partial_ranges.len())
            .finish()
    }
}

impl InlineFastPathStepper {
    /// Plans the inline fast path. Evaluates nothing: even a zero-I/O `BlockCacheReader::Slice` is evaluated by
    /// `step`, after its `cancel` check.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        reader: &CetraReader,
        rg_idx: usize,
        needle: Vec<u8>,
        case_insensitive: bool,
        pack_chunk_counts: Vec<usize>,
        pack_has_edges: Vec<bool>,
        read_block: BlockCacheReader,
        threads: usize,
        tasks: Vec<(usize, usize, usize, usize, BlockEntry, Bitmap)>,
        coalesce_remote: bool,
        exact_cetra_reads: bool,
        cetra_retained_tail_start: Option<u64>,
    ) -> Result<Self, FormatError> {
        let mut stepper = Self {
            rg_idx,
            needle,
            case_insensitive,
            pack_chunk_counts,
            pack_has_edges,
            threads,
            coalesce_remote,
            exact_cetra_reads,
            cetra_retained_tail_start,
            read_block,
            items: Vec::new(),
            missing_full: Vec::new(),
            carried_full: Vec::new(),
            partial_ranges: Vec::new(),
            partial_map: HashMap::new(),
            hits: Vec::new(),
            state: InlineState::Done,
        };
        if tasks.is_empty() {
            return Ok(stepper);
        }
        let plan = reader.plan_inline_fast_path_blocks(
            rg_idx,
            &stepper.needle,
            case_insensitive,
            &stepper.read_block,
            tasks,
        )?;
        if plan.items.is_empty() {
            return Ok(stepper);
        }
        stepper.items = plan.items;
        stepper.missing_full = plan.missing_full_ranges;
        stepper.carried_full = plan.carried_full_from_primary;
        stepper.partial_ranges = plan.partial_ranges;
        stepper.state = InlineState::Working(InlineStage::Fetch);
        Ok(stepper)
    }

    /// Advances to the next `.cetra` wave or to `Done`. While a wave awaits `feed`, returns the same wave again.
    /// An error leaves the stepper `Failed`.
    pub(crate) fn step(
        &mut self,
        reader: &CetraReader,
        cancel: Option<&Arc<dyn CancelFlag>>,
    ) -> Result<CetraRangesWave, FormatError> {
        loop {
            match std::mem::replace(&mut self.state, InlineState::Failed) {
                InlineState::Done => {
                    self.state = InlineState::Done;
                    return Ok(CetraRangesWave::Done);
                }
                InlineState::Failed => {
                    return Err(FormatError::Corrupt {
                        reason: "inline fast path stepper already failed",
                    });
                }
                InlineState::AwaitFetch(fetch) => {
                    let ranges = fetch.wire_ranges.clone();
                    self.state = InlineState::AwaitFetch(fetch);
                    return Ok(CetraRangesWave::NeedCetraRanges(ranges));
                }
                InlineState::FedFetch {
                    fetched_full,
                    partial_map,
                } => {
                    if let Some(fetched) = fetched_full {
                        let carried = std::mem::take(&mut self.carried_full);
                        self.read_block =
                            install_blocks_on_demand(&self.read_block, carried, fetched);
                    }
                    self.partial_map = partial_map;
                    self.state = InlineState::Working(InlineStage::Finish);
                }
                InlineState::Working(stage) => {
                    if cancel.is_some_and(|c| c.is_cancelled()) {
                        return Err(FormatError::Cancelled);
                    }
                    match stage {
                        InlineStage::Fetch => {
                            let full = if self.missing_full.is_empty() {
                                None
                            } else {
                                let missing = std::mem::take(&mut self.missing_full);
                                Some(CetraFetch::plan(
                                    &missing,
                                    self.exact_cetra_reads,
                                    self.coalesce_remote,
                                    self.cetra_retained_tail_start,
                                )?)
                            };
                            let partial_ranges = std::mem::take(&mut self.partial_ranges);
                            if full.is_none() && partial_ranges.is_empty() {
                                self.state = InlineState::Working(InlineStage::Finish);
                            } else {
                                let full_ranges = full.as_ref().map_or(&[][..], CetraFetch::ranges);
                                let mut wire_ranges =
                                    Vec::with_capacity(full_ranges.len() + partial_ranges.len());
                                wire_ranges.extend_from_slice(full_ranges);
                                wire_ranges.extend_from_slice(&partial_ranges);
                                self.state = InlineState::AwaitFetch(Box::new(FusedInlineFetch {
                                    full,
                                    partial_ranges,
                                    wire_ranges: wire_ranges.clone(),
                                }));
                                return Ok(CetraRangesWave::NeedCetraRanges(wire_ranges));
                            }
                        }
                        InlineStage::Finish => {
                            let hits = finish_inline_fast_path_blocks(
                                &reader.meta,
                                self.rg_idx,
                                &self.needle,
                                self.case_insensitive,
                                &self.pack_chunk_counts,
                                &self.pack_has_edges,
                                &self.read_block,
                                std::mem::take(&mut self.partial_map),
                                std::mem::take(&mut self.items),
                                self.threads,
                                cancel,
                            )?;
                            self.hits = hits;
                            self.state = InlineState::Done;
                        }
                    }
                }
            }
        }
    }

    /// Delivers the buffers of the wave last returned by `step`. Feeding when no wave awaits restores the previous
    /// state and returns `Corrupt`; wrong buffers make the stepper `Failed`.
    pub(crate) fn feed(&mut self, bufs: Vec<Bytes>) -> Result<(), FormatError> {
        match std::mem::replace(&mut self.state, InlineState::Failed) {
            InlineState::AwaitFetch(fetch) => {
                let full_count = fetch.full.as_ref().map_or(0, |f| f.ranges().len());
                let expected_total = full_count + fetch.partial_ranges.len();
                if bufs.len() != expected_total {
                    return Err(FormatError::Corrupt {
                        reason: "inline fast path range count mismatch",
                    });
                }
                let mut full_bufs = bufs;
                let partial_bufs = full_bufs.split_off(full_count);
                let fetched_full = match fetch.full {
                    Some(f) => Some(f.unpack(full_bufs)?),
                    None => None,
                };
                let partial_map = if fetch.partial_ranges.is_empty() {
                    HashMap::new()
                } else {
                    unpack_split_inline_prefixes(&fetch.partial_ranges, partial_bufs)?
                };
                self.state = InlineState::FedFetch {
                    fetched_full,
                    partial_map,
                };
                Ok(())
            }
            other => {
                self.state = other;
                Err(FormatError::Corrupt {
                    reason: "inline fast path stepper is not awaiting cetra ranges",
                })
            }
        }
    }

    /// The hits and the on-demand block reader. Returns `(Vec::new(), read_block)` unless `Done`.
    pub(crate) fn into_result(self) -> (Vec<(usize, Bitmap)>, BlockCacheReader) {
        if matches!(self.state, InlineState::Done) {
            (self.hits, self.read_block)
        } else {
            (Vec::new(), self.read_block)
        }
    }
}

/// One `.ctpk` wave of a CR01 evaluation: the ranges to read, or `Done`.
#[derive(Debug)]
pub(crate) enum Cr01ColEvalWave {
    /// Read these `.cetra` ranges and pass the buffers to `feed_cetra`.
    NeedCetraRanges(Vec<Range<u64>>),
    /// Read these `.ctpk` ranges and pass the buffers to `feed_pack`.
    NeedPackRanges(Vec<Range<u64>>),
    /// Finished: call `into_hits`.
    Done,
}

/// The lookup a CR01 evaluation runs over the `.cetra` CR01 index.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Cr01Lookup {
    /// The `matched_cids` of a short needle: their rows are hits.
    ShortMatched,
    /// The boundary `cand_cids` of a short needle: their rows are candidates.
    ShortCandidates,
    /// The `cand_cids` of a long needle: their rows are candidates.
    LongCandidates,
}

/// The stage a CR01 evaluation runs next (`Working`).
enum Cr01Stage {
    /// Site 2: the CR01 chunk row index header.
    Header,
    /// Site 3: a bucket lookup.
    Lookup(Cr01Lookup),
    /// Site 4: the candidate mini-blocks and their ancestor blocks (`items` are `(slot, mb_idx, cand_mask)`).
    Load {
        items: Vec<Cr01CandItem>,
        long: bool,
    },
    /// Site 5, short needle: the boundary chunk pairs and the edge table.
    ShortEdges(Vec<Cr01DecodedBlock>),
    /// Site 5, long needle: the candidate chunk ids and their frames.
    LongFrames(Vec<Cr01DecodedBlock>),
}

/// A `.cetra` wave of a CR01 evaluation, with what resumes after its bytes arrive.
enum Cr01CetraWait {
    /// Site 2: the exact CR01 header range.
    Header(Range<u64>),
    /// Site 3: the missing bucket ranges and the lookup they serve.
    Buckets {
        lookup: Cr01Lookup,
        missing: MissingBucketRanges,
        fetch: CetraFetch,
    },
    /// Site 4: the missing candidate blocks, with the blocks already in the primary map.
    Blocks {
        items: Vec<Cr01CandItem>,
        long: bool,
        carried: Vec<((u64, u64), Bytes)>,
        fetch: CetraFetch,
    },
}

impl Cr01CetraWait {
    fn ranges(&self) -> &[Range<u64>] {
        match self {
            Self::Header(range) => std::slice::from_ref(range),
            Self::Buckets { fetch, .. } | Self::Blocks { fetch, .. } => fetch.ranges(),
        }
    }
}

/// The bytes of a resumed `.cetra` wave.
enum Cr01CetraPayload {
    Header(Bytes),
    Blocks(HashMap<(u64, u64), Bytes>),
}

/// The resume data of a `.ctpk` wave.
enum PackResume {
    /// The short edge check: the boundary pairs and the multi-chunk rows to decide with them.
    EdgeTable {
        pairs: Vec<(u32, u32)>,
        decoded_rows: Cr01DecodedRows,
    },
    /// The long frames: boxed because it holds the frame groups and the dictionary.
    Frames(Box<FramesWait>),
}

/// The frame groups awaiting their frames (and any trailing dictionary).
struct FramesWait {
    frame_groups: Vec<(u32, Vec<u32>)>,
    dict: Option<Arc<PackDecoderDict>>,
    has_trailing_dict: bool,
    decoded_rows: Cr01DecodedRows,
}

/// A `.ctpk` wave: the ranges to yield (`yielded`, the coalesced spans when `coalesced` is set), the input ranges
/// the bytes are unpacked against, and what resumes after the bytes arrive.
struct PackWait {
    yielded: Vec<Range<u64>>,
    input: Vec<Range<u64>>,
    coalesced: Option<PackCoalescedPlan>,
    resume: PackResume,
}

/// Where a CR01 evaluation stands between its waves.
enum Cr01State {
    /// The next `step` runs this stage.
    Working(Cr01Stage),
    /// The inline fast path (Site 1) is due its next `step`.
    RunInline(Box<InlineFastPathStepper>),
    /// The inline fast path awaits `feed_cetra` for its current `.cetra` wave.
    AwaitInline(Box<InlineFastPathStepper>),
    /// Awaiting `feed_cetra` for a `.cetra` wave of Sites 2-4.
    AwaitCetra(Box<Cr01CetraWait>),
    /// The `.cetra` bytes are ready, resumed by the next `step`.
    FedCetra(Box<Cr01CetraWait>, Cr01CetraPayload),
    /// Awaiting `feed_pack` for a `.ctpk` wave of Site 5.
    AwaitPack(Box<PackWait>),
    /// The `.ctpk` bytes (one per input range) are ready, resumed by the next `step`.
    FedPack(Box<PackWait>, Vec<Bytes>),
    /// Finished: `matched` and `remaining` are final.
    Done,
    /// Sticky after any error or misuse.
    Failed,
}

/// Owned `'static + Send` 2-target wave driver of one CR01 column evaluation (`eval_cr01_col_in_rg`): the same
/// reads, in the same order, with the same results, yielding each `.cetra` and `.ctpk` wave to the caller.
/// Manual privacy-safe `fmt::Debug`: it never prints the needle.
pub(crate) struct Cr01ColEvalStepper {
    rg_idx: usize,
    cidx: usize,
    needle: Vec<u8>,
    case_insensitive: bool,
    cr01_plan: Arc<Cr01PackPlan>,
    rg_first_row: u32,
    rg_end_row: u32,
    threads: usize,
    cetra_coalesce_remote: bool,
    pack_coalesce_remote: bool,
    exact_cetra_reads: bool,
    cetra_retained_tail_start: Option<u64>,
    pack_retained_tail_start: Option<u64>,
    pack_chunk_count: usize,
    pack_has_edges: bool,
    ancestor_headers: Vec<usize>,
    is_varlen_child: bool,
    /// The `.cetra` block reader: the caller's, then the inline fast path's on-demand reader.
    read_block: BlockCacheReader,
    /// Dense slot `0..n` to the caller's `pos`.
    positions: Vec<usize>,
    /// Dense slot to the mini-block index.
    mb_indices: Vec<usize>,
    /// Dense slot to the mini-block row count (from the `(cidx 0)` block header).
    mb_row_counts: Vec<usize>,
    remaining: Vec<Bitmap>,
    matched: Vec<Bitmap>,
    /// Sorted by start: `(start, end, slot)` in RG-relative rows.
    mb_spans: Vec<(u32, u32, usize)>,
    needs_cr01: bool,
    cr01: Option<Arc<ChunkRowIndexCache>>,
    state: Cr01State,
}

impl fmt::Debug for Cr01ColEvalStepper {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state = match &self.state {
            Cr01State::Working(_) => "working",
            Cr01State::RunInline(_) | Cr01State::AwaitInline(_) => "inline",
            Cr01State::AwaitCetra(_) | Cr01State::AwaitPack(_) => "awaiting",
            Cr01State::FedCetra(..) | Cr01State::FedPack(..) => "fed",
            Cr01State::Done => "done",
            Cr01State::Failed => "failed",
        };
        f.debug_struct("Cr01ColEvalStepper")
            .field("state", &state)
            .field("rg_idx", &self.rg_idx)
            .field("cidx", &self.cidx)
            .field("needle_len", &self.needle.len())
            .field("case_insensitive", &self.case_insensitive)
            .field("slots", &self.positions.len())
            .field("needs_cr01", &self.needs_cr01)
            .finish()
    }
}

/// The `cand_cids` or `matched_cids` a lookup runs over, from the plan. Errors when the lookup does not belong to it.
fn cr01_lookup_cids(plan: &Cr01PackPlan, lookup: Cr01Lookup) -> Result<&[u32], FormatError> {
    match (plan, lookup) {
        (Cr01PackPlan::Short { matched_cids, .. }, Cr01Lookup::ShortMatched) => {
            Ok(matched_cids.as_slice())
        }
        (
            Cr01PackPlan::Short {
                boundary: Cr01BoundaryPlan::Candidates { cand_cids, .. },
                ..
            },
            Cr01Lookup::ShortCandidates,
        ) => Ok(cand_cids.as_slice()),
        (Cr01PackPlan::Long { cand_cids }, Cr01Lookup::LongCandidates) => Ok(cand_cids.as_slice()),
        _ => Err(FormatError::Corrupt {
            reason: "cr01 col eval stepper lookup does not match its plan",
        }),
    }
}

/// Unpacks the bytes of a `.ctpk` wave: the coalesced plan's spans, or the exact input ranges.
fn unpack_pack_wave(
    input: &[Range<u64>],
    coalesced: Option<&PackCoalescedPlan>,
    bufs: Vec<Bytes>,
) -> Result<Vec<Bytes>, FormatError> {
    match coalesced {
        Some(plan) => unpack_pack_coalesced_ranges(input, plan, bufs),
        None => {
            if bufs.len() != input.len() {
                return Err(FormatError::Corrupt {
                    reason: "pack wave buffer count mismatch",
                });
            }
            for (r, buf) in input.iter().zip(&bufs) {
                if r.end.checked_sub(r.start) != Some(buf.len() as u64) {
                    return Err(FormatError::Corrupt {
                        reason: "pack wave buffer length mismatch",
                    });
                }
            }
            Ok(bufs)
        }
    }
}

fn check_cr01_cancel(cancel: Option<&Arc<dyn CancelFlag>>) -> Result<(), FormatError> {
    if cancel.is_some_and(|c| c.is_cancelled()) {
        return Err(FormatError::Cancelled);
    }
    Ok(())
}

impl Cr01ColEvalStepper {
    /// Plans one CR01 column evaluation over the `surviving_mbs` `(pos, mb_idx, mb_row_count, remaining)` of
    /// the row group. Evaluates nothing: the inline fast path, the header and every read happen in `step`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        reader: &CetraReader,
        rg_idx: usize,
        cidx: usize,
        needle: Vec<u8>,
        case_insensitive: bool,
        cr01_plan: Arc<Cr01PackPlan>,
        pack_chunk_count: usize,
        pack_has_edges: bool,
        read_block: BlockCacheReader,
        surviving_mbs: Vec<(usize, usize, usize, Bitmap)>,
        threads: usize,
        cetra_coalesce_remote: bool,
        pack_coalesce_remote: bool,
        exact_cetra_reads: bool,
        cetra_retained_tail_start: Option<u64>,
        pack_retained_tail_start: Option<u64>,
    ) -> Result<Self, FormatError> {
        let rg = &reader.meta.rg_dir[rg_idx];
        let rg_first_row = rg.first_row;
        let rg_end_row =
            rg.first_row
                .checked_add(rg.row_count)
                .ok_or(FormatError::BoundsExceeded {
                    reason: "rg_end_row overflow during CR01 evaluation",
                })?;
        let rg_blocks = reader.meta.rg_blocks(cidx, rg_idx);
        let (ancestor_headers, is_varlen_child) = reader
            .meta
            .ancestor_headers_for_pidx(cidx)
            .unwrap_or_default();

        let mut positions = Vec::with_capacity(surviving_mbs.len());
        let mut mb_indices = Vec::with_capacity(surviving_mbs.len());
        let mut mb_row_counts = Vec::with_capacity(surviving_mbs.len());
        let mut slot_blocks: Vec<BlockEntry> = Vec::with_capacity(surviving_mbs.len());
        let mut remaining = Vec::with_capacity(surviving_mbs.len());
        let mut matched = Vec::with_capacity(surviving_mbs.len());
        let mut mb_spans: Vec<(u32, u32, usize)> = Vec::with_capacity(surviving_mbs.len());
        for (pos, mb_idx, mb_row_count, mask) in surviving_mbs {
            let blk = *rg_blocks.get(mb_idx).ok_or(FormatError::Corrupt {
                reason: "cr01 mini-block index out of range",
            })?;
            if mask.all_zeros() || is_payload_blk_all_null(&blk) {
                continue;
            }
            let slot = positions.len();
            let s = blk.first_row.saturating_sub(rg_first_row);
            let e = s.saturating_add(u32::from(blk.row_count));
            positions.push(pos);
            mb_indices.push(mb_idx);
            mb_row_counts.push(mb_row_count);
            slot_blocks.push(blk);
            remaining.push(mask);
            matched.push(Bitmap::new_zeroed(mb_row_count));
            mb_spans.push((s, e, slot));
        }
        mb_spans.sort_unstable_by_key(|&(s, _, _)| s);

        let mut inline_tasks: Vec<(usize, usize, usize, usize, BlockEntry, Bitmap)> = Vec::new();
        for &(_, _, slot) in &mb_spans {
            let blk = slot_blocks[slot];
            if (blk.block_flags & BLOCK_FLAG_NO_INLINE_PAYLOADS) == 0 {
                inline_tasks.push((
                    slot,
                    cidx,
                    mb_indices[slot],
                    mb_row_counts[slot],
                    blk,
                    remaining[slot].clone(),
                ));
            }
        }

        let needs_cr01 = match cr01_plan.as_ref() {
            Cr01PackPlan::Short {
                matched_cids,
                boundary,
            } => !matched_cids.is_empty() || !matches!(boundary, Cr01BoundaryPlan::Skip),
            Cr01PackPlan::Long { cand_cids } => !cand_cids.is_empty(),
        };

        let state = if positions.is_empty() {
            Cr01State::Done
        } else if !inline_tasks.is_empty() {
            Cr01State::RunInline(Box::new(InlineFastPathStepper::new(
                reader,
                rg_idx,
                needle.clone(),
                case_insensitive,
                vec![pack_chunk_count],
                vec![pack_has_edges],
                read_block.clone(),
                threads,
                inline_tasks,
                cetra_coalesce_remote,
                exact_cetra_reads,
                cetra_retained_tail_start,
            )?))
        } else if !needs_cr01 {
            Cr01State::Done
        } else {
            Cr01State::Working(Cr01Stage::Header)
        };

        Ok(Self {
            rg_idx,
            cidx,
            needle,
            case_insensitive,
            cr01_plan,
            rg_first_row,
            rg_end_row,
            threads,
            cetra_coalesce_remote,
            pack_coalesce_remote,
            exact_cetra_reads,
            cetra_retained_tail_start,
            pack_retained_tail_start,
            pack_chunk_count,
            pack_has_edges,
            ancestor_headers,
            is_varlen_child,
            read_block,
            positions,
            mb_indices,
            mb_row_counts,
            remaining,
            matched,
            mb_spans,
            needs_cr01,
            cr01: None,
            state,
        })
    }

    /// Advances to the next `.cetra` or `.ctpk` wave, or to `Done`. A wave awaiting its `feed_*` is returned again
    /// without re-running any work. An error leaves the stepper `Failed`.
    pub(crate) fn step(
        &mut self,
        reader: &CetraReader,
        pack: &ChunkPackReader,
        cancel: Option<&Arc<dyn CancelFlag>>,
    ) -> Result<Cr01ColEvalWave, FormatError> {
        loop {
            match std::mem::replace(&mut self.state, Cr01State::Failed) {
                Cr01State::Done => {
                    self.state = Cr01State::Done;
                    return Ok(Cr01ColEvalWave::Done);
                }
                Cr01State::Failed => {
                    return Err(FormatError::Corrupt {
                        reason: "cr01 col eval stepper already failed",
                    });
                }
                Cr01State::AwaitCetra(wait) => {
                    let ranges = wait.ranges().to_vec();
                    self.state = Cr01State::AwaitCetra(wait);
                    return Ok(Cr01ColEvalWave::NeedCetraRanges(ranges));
                }
                Cr01State::AwaitPack(wait) => {
                    let ranges = wait.yielded.clone();
                    self.state = Cr01State::AwaitPack(wait);
                    return Ok(Cr01ColEvalWave::NeedPackRanges(ranges));
                }
                Cr01State::AwaitInline(mut inline) => {
                    // Idempotent: the inline stepper returns the wave it is awaiting without any work.
                    let CetraRangesWave::NeedCetraRanges(ranges) = inline.step(reader, cancel)?
                    else {
                        return Err(FormatError::Corrupt {
                            reason: "cr01 col eval stepper inline wave has no pending read",
                        });
                    };
                    self.state = Cr01State::AwaitInline(inline);
                    return Ok(Cr01ColEvalWave::NeedCetraRanges(ranges));
                }
                Cr01State::RunInline(mut inline) => match inline.step(reader, cancel)? {
                    CetraRangesWave::NeedCetraRanges(ranges) => {
                        self.state = Cr01State::AwaitInline(inline);
                        return Ok(Cr01ColEvalWave::NeedCetraRanges(ranges));
                    }
                    CetraRangesWave::Done => {
                        let (hits, on_demand) = (*inline).into_result();
                        self.read_block = on_demand;
                        for (slot, bm) in hits {
                            let hits = bm.and(&self.remaining[slot])?;
                            if !hits.all_zeros() {
                                self.matched[slot] = self.matched[slot].or(&hits)?;
                                self.remaining[slot] = self.remaining[slot].and(&hits.not())?;
                            }
                        }
                        self.state = if self
                            .mb_spans
                            .iter()
                            .all(|&(_, _, slot)| self.remaining[slot].all_zeros())
                            || !self.needs_cr01
                        {
                            Cr01State::Done
                        } else {
                            Cr01State::Working(Cr01Stage::Header)
                        };
                    }
                },
                Cr01State::Working(stage) => {
                    // Site 5 long runs its budget check before its cancel check (`run_long_frames`).
                    if !matches!(stage, Cr01Stage::LongFrames(_)) {
                        check_cr01_cancel(cancel)?;
                    }
                    if let Some(wave) = self.run_stage(stage, reader, pack, cancel)? {
                        return Ok(wave);
                    }
                }
                Cr01State::FedCetra(wait, payload) => {
                    check_cr01_cancel(cancel)?;
                    if let Some(wave) = self.resume_cetra(*wait, payload, reader, cancel)? {
                        return Ok(wave);
                    }
                }
                Cr01State::FedPack(wait, bufs) => {
                    check_cr01_cancel(cancel)?;
                    let PackWait { resume, .. } = *wait;
                    match resume {
                        PackResume::EdgeTable {
                            pairs,
                            decoded_rows,
                        } => {
                            let Some(bytes) = bufs.into_iter().next() else {
                                return Err(FormatError::Corrupt {
                                    reason: "cr01 edge table wave resumed without bytes",
                                });
                            };
                            let edges = pack.install_edge_table(Some(bytes))?;
                            self.finish_edges(edges, pairs, decoded_rows, cancel)?;
                        }
                        PackResume::Frames(frames) => {
                            self.resume_frames(*frames, bufs, pack, cancel)?;
                        }
                    }
                }
            }
        }
    }

    /// Delivers the `.cetra` buffers of the wave last returned by `step`. Feeding when no `.cetra` wave awaits
    /// restores the previous state and returns `Corrupt`; wrong buffers make the stepper `Failed`.
    pub(crate) fn feed_cetra(&mut self, bufs: Vec<Bytes>) -> Result<(), FormatError> {
        match std::mem::replace(&mut self.state, Cr01State::Failed) {
            Cr01State::AwaitInline(mut inline) => {
                inline.feed(bufs)?;
                self.state = Cr01State::RunInline(inline);
                Ok(())
            }
            Cr01State::AwaitCetra(wait) => {
                let payload = match wait.as_ref() {
                    Cr01CetraWait::Header(range) => {
                        let len =
                            range
                                .end
                                .checked_sub(range.start)
                                .ok_or(FormatError::Corrupt {
                                    reason: "invalid cr01 header range",
                                })?;
                        let mut bufs = bufs;
                        if bufs.len() != 1 {
                            return Err(FormatError::Corrupt {
                                reason: "short range count on cr01 header read",
                            });
                        }
                        let Some(bytes) = bufs.pop() else {
                            return Err(FormatError::Corrupt {
                                reason: "short range count on cr01 header read",
                            });
                        };
                        if bytes.len() as u64 != len {
                            return Err(FormatError::Corrupt {
                                reason: "short read on cr01 header",
                            });
                        }
                        Cr01CetraPayload::Header(bytes)
                    }
                    Cr01CetraWait::Buckets { fetch, .. } | Cr01CetraWait::Blocks { fetch, .. } => {
                        Cr01CetraPayload::Blocks(fetch.unpack(bufs)?)
                    }
                };
                self.state = Cr01State::FedCetra(wait, payload);
                Ok(())
            }
            other => {
                self.state = other;
                Err(FormatError::Corrupt {
                    reason: "cr01 col eval stepper is not awaiting cetra ranges",
                })
            }
        }
    }

    /// Delivers the `.ctpk` buffers of the wave last returned by `step`. Feeding when no `.ctpk` wave awaits
    /// restores the previous state and returns `Corrupt`; wrong buffers make the stepper `Failed`.
    pub(crate) fn feed_pack(&mut self, bufs: Vec<Bytes>) -> Result<(), FormatError> {
        match std::mem::replace(&mut self.state, Cr01State::Failed) {
            Cr01State::AwaitPack(wait) => {
                let out = unpack_pack_wave(&wait.input, wait.coalesced.as_ref(), bufs)?;
                self.state = Cr01State::FedPack(wait, out);
                Ok(())
            }
            other => {
                self.state = other;
                Err(FormatError::Corrupt {
                    reason: "cr01 col eval stepper is not awaiting pack ranges",
                })
            }
        }
    }

    /// The hits `(pos, matched mask)` of every slot with a hit, once `Done`. Empty before that.
    pub(crate) fn into_hits(self) -> Vec<(usize, Bitmap)> {
        if !matches!(self.state, Cr01State::Done) {
            return Vec::new();
        }
        self.positions
            .into_iter()
            .zip(self.matched)
            .filter(|(_, bm)| !bm.all_zeros())
            .collect()
    }

    fn all_remaining_zero(&self) -> bool {
        self.mb_spans
            .iter()
            .all(|&(_, _, slot)| self.remaining[slot].all_zeros())
    }

    fn first_lookup(&self) -> Cr01Lookup {
        match self.cr01_plan.as_ref() {
            Cr01PackPlan::Short { .. } => Cr01Lookup::ShortMatched,
            Cr01PackPlan::Long { .. } => Cr01Lookup::LongCandidates,
        }
    }

    /// Runs one working stage. Returns the wave to yield when the stage awaits bytes; otherwise sets the next
    /// state and returns `None`.
    fn run_stage(
        &mut self,
        stage: Cr01Stage,
        reader: &CetraReader,
        pack: &ChunkPackReader,
        cancel: Option<&Arc<dyn CancelFlag>>,
    ) -> Result<Option<Cr01ColEvalWave>, FormatError> {
        match stage {
            Cr01Stage::Header => match reader.meta.plan_chunk_row_index_header(self.cidx)? {
                Cr01HeaderPlan::NoIndex => Err(FormatError::Corrupt {
                    reason: "missing expected CR01 chunk row index",
                }),
                Cr01HeaderPlan::Ready(cr01) => {
                    self.cr01 = Some(cr01);
                    self.state = Cr01State::Working(Cr01Stage::Lookup(self.first_lookup()));
                    Ok(None)
                }
                Cr01HeaderPlan::Fetch(range) => {
                    let ranges = vec![range.clone()];
                    self.state = Cr01State::AwaitCetra(Box::new(Cr01CetraWait::Header(range)));
                    Ok(Some(Cr01ColEvalWave::NeedCetraRanges(ranges)))
                }
            },
            Cr01Stage::Lookup(lookup) => self.run_lookup(lookup),
            Cr01Stage::Load { items, long } => self.run_load(items, long, reader, cancel),
            Cr01Stage::ShortEdges(blocks) => self.run_short_edges(blocks, pack, cancel),
            Cr01Stage::LongFrames(blocks) => self.run_long_frames(blocks, pack, cancel),
        }
    }

    /// Site 3: the bucket lookup of `lookup`'s CIDs, reading the missing buckets first.
    fn run_lookup(&mut self, lookup: Cr01Lookup) -> Result<Option<Cr01ColEvalWave>, FormatError> {
        let plan = Arc::clone(&self.cr01_plan);
        let cids = cr01_lookup_cids(plan.as_ref(), lookup)?;
        let Some(cr01) = self.cr01.clone() else {
            return Err(FormatError::Corrupt {
                reason: "cr01 col eval stepper looked up before the CR01 header",
            });
        };
        let (first, end) = (self.rg_first_row, self.rg_end_row);
        if cids.is_empty() || first >= end {
            return self.after_lookup(lookup, &[]);
        }
        let missing = cr01.plan_missing_bucket_ranges(0, cids)?;
        if missing.is_empty() {
            let rows = cr01.lookup_cached_rows_in_rg(0, cids, first, end)?;
            return self.after_lookup(lookup, &rows);
        }
        let raw: Vec<(u64, u64)> = missing.iter().map(|&(_, range)| range).collect();
        let fetch = CetraFetch::plan(
            &raw,
            self.exact_cetra_reads,
            self.cetra_coalesce_remote,
            None,
        )?;
        let ranges = fetch.ranges().to_vec();
        self.state = Cr01State::AwaitCetra(Box::new(Cr01CetraWait::Buckets {
            lookup,
            missing,
            fetch,
        }));
        Ok(Some(Cr01ColEvalWave::NeedCetraRanges(ranges)))
    }

    /// After a lookup's rows: a hit lookup clears the matched rows and moves to the boundary candidates; a
    /// candidate lookup builds the candidate masks and moves to Site 4.
    fn after_lookup(
        &mut self,
        lookup: Cr01Lookup,
        rows: &[u32],
    ) -> Result<Option<Cr01ColEvalWave>, FormatError> {
        match lookup {
            Cr01Lookup::ShortMatched => {
                apply_cr01_hit_rows(rows, &self.mb_spans, &mut self.remaining, &mut self.matched);
                let has_candidates = matches!(
                    self.cr01_plan.as_ref(),
                    Cr01PackPlan::Short {
                        boundary: Cr01BoundaryPlan::Candidates { .. },
                        ..
                    }
                );
                self.state = if has_candidates && !self.all_remaining_zero() {
                    Cr01State::Working(Cr01Stage::Lookup(Cr01Lookup::ShortCandidates))
                } else {
                    Cr01State::Done
                };
                Ok(None)
            }
            Cr01Lookup::ShortCandidates | Cr01Lookup::LongCandidates => {
                let masks =
                    collect_cr01_cand_masks(rows, &self.mb_spans, &self.remaining, |slot| {
                        self.mb_row_counts[slot]
                    });
                if masks.is_empty() {
                    self.state = Cr01State::Done;
                } else {
                    let items: Vec<Cr01CandItem> = masks
                        .into_iter()
                        .map(|(slot, mask)| (slot, self.mb_indices[slot], mask))
                        .collect();
                    self.state = Cr01State::Working(Cr01Stage::Load {
                        items,
                        long: lookup == Cr01Lookup::LongCandidates,
                    });
                }
                Ok(None)
            }
        }
    }

    /// Site 4: loads the candidate blocks that are missing, then decodes the candidates.
    fn run_load(
        &mut self,
        items: Vec<Cr01CandItem>,
        long: bool,
        reader: &CetraReader,
        cancel: Option<&Arc<dyn CancelFlag>>,
    ) -> Result<Option<Cr01ColEvalWave>, FormatError> {
        let needed = collect_cr01_cand_blocks(
            &reader.meta,
            self.rg_idx,
            self.cidx,
            &self.ancestor_headers,
            &items,
        );
        let plan = plan_missing_blocks_on_demand(&needed, &self.read_block)?;
        if plan.missing.is_empty() {
            let blocks = decode_cr01_cand_blocks(
                &reader.meta,
                self.rg_idx,
                self.cidx,
                &self.ancestor_headers,
                self.is_varlen_child,
                items,
                &self.read_block,
                self.threads,
                cancel,
            )?;
            self.state = Cr01State::Working(if long {
                Cr01Stage::LongFrames(blocks)
            } else {
                Cr01Stage::ShortEdges(blocks)
            });
            return Ok(None);
        }
        let fetch = CetraFetch::plan(
            &plan.missing,
            self.exact_cetra_reads,
            self.cetra_coalesce_remote,
            self.cetra_retained_tail_start,
        )?;
        let ranges = fetch.ranges().to_vec();
        self.state = Cr01State::AwaitCetra(Box::new(Cr01CetraWait::Blocks {
            items,
            long,
            carried: plan.carried_from_primary,
            fetch,
        }));
        Ok(Some(Cr01ColEvalWave::NeedCetraRanges(ranges)))
    }

    /// Resumes a `.cetra` wave with its bytes.
    fn resume_cetra(
        &mut self,
        wait: Cr01CetraWait,
        payload: Cr01CetraPayload,
        reader: &CetraReader,
        cancel: Option<&Arc<dyn CancelFlag>>,
    ) -> Result<Option<Cr01ColEvalWave>, FormatError> {
        match (wait, payload) {
            (Cr01CetraWait::Header(_), Cr01CetraPayload::Header(bytes)) => {
                let cr01 = reader
                    .meta
                    .install_chunk_row_index_header(self.cidx, bytes)?;
                self.cr01 = Some(cr01);
                self.state = Cr01State::Working(Cr01Stage::Lookup(self.first_lookup()));
                Ok(None)
            }
            (
                Cr01CetraWait::Buckets {
                    lookup, missing, ..
                },
                Cr01CetraPayload::Blocks(fetched),
            ) => {
                let Some(cr01) = self.cr01.clone() else {
                    return Err(FormatError::Corrupt {
                        reason: "cr01 col eval stepper looked up before the CR01 header",
                    });
                };
                cr01.install_fetched_bucket_map(&missing, &fetched)?;
                let plan = Arc::clone(&self.cr01_plan);
                let cids = cr01_lookup_cids(plan.as_ref(), lookup)?;
                let rows =
                    cr01.lookup_cached_rows_in_rg(0, cids, self.rg_first_row, self.rg_end_row)?;
                self.after_lookup(lookup, &rows)
            }
            (
                Cr01CetraWait::Blocks {
                    items,
                    long,
                    carried,
                    ..
                },
                Cr01CetraPayload::Blocks(fetched),
            ) => {
                let on_demand = install_blocks_on_demand(&self.read_block, carried, fetched);
                let blocks = decode_cr01_cand_blocks(
                    &reader.meta,
                    self.rg_idx,
                    self.cidx,
                    &self.ancestor_headers,
                    self.is_varlen_child,
                    items,
                    &on_demand,
                    self.threads,
                    cancel,
                )?;
                self.state = Cr01State::Working(if long {
                    Cr01Stage::LongFrames(blocks)
                } else {
                    Cr01Stage::ShortEdges(blocks)
                });
                Ok(None)
            }
            _ => Err(FormatError::Corrupt {
                reason: "cr01 col eval stepper resumed with mismatched cetra bytes",
            }),
        }
    }

    /// Site 5, short needle: the boundary pairs, then the edge table and its match.
    fn run_short_edges(
        &mut self,
        blocks: Vec<Cr01DecodedBlock>,
        pack: &ChunkPackReader,
        cancel: Option<&Arc<dyn CancelFlag>>,
    ) -> Result<Option<Cr01ColEvalWave>, FormatError> {
        let plan = Arc::clone(&self.cr01_plan);
        let Cr01PackPlan::Short {
            boundary: Cr01BoundaryPlan::Candidates { filter, .. },
            ..
        } = plan.as_ref()
        else {
            return Err(FormatError::Corrupt {
                reason: "cr01 col eval stepper short boundary without candidates",
            });
        };
        let (pairs, decoded_rows) = collect_cr01_short_boundary_pairs(
            blocks,
            filter,
            &pack.toc().chunks,
            self.pack_chunk_count,
            !self.pack_has_edges,
        )?;
        if pairs.is_empty() {
            self.state = Cr01State::Done;
            return Ok(None);
        }
        match pack.plan_edge_table_range()? {
            Some(range) => {
                let ranges = vec![range];
                self.state = Cr01State::AwaitPack(Box::new(PackWait {
                    yielded: ranges.clone(),
                    input: ranges.clone(),
                    coalesced: None,
                    resume: PackResume::EdgeTable {
                        pairs,
                        decoded_rows,
                    },
                }));
                Ok(Some(Cr01ColEvalWave::NeedPackRanges(ranges)))
            }
            None => {
                let edges = pack.install_edge_table(None)?;
                self.finish_edges(edges, pairs, decoded_rows, cancel)?;
                Ok(None)
            }
        }
    }

    /// Matches the boundary pairs against the edge table and clears the rows that cross a matched pair.
    fn finish_edges(
        &mut self,
        edges: Arc<FlatEdgeTable>,
        pairs: Vec<(u32, u32)>,
        decoded_rows: Cr01DecodedRows,
        cancel: Option<&Arc<dyn CancelFlag>>,
    ) -> Result<(), FormatError> {
        let matched_pairs = match_edge_pairs_with_table(
            edges,
            pairs,
            &self.needle,
            self.case_insensitive,
            self.threads,
            cancel,
        )?;
        if !matched_pairs.is_empty() {
            for (slot, local_r, refs) in decoded_rows {
                if refs
                    .windows(2)
                    .any(|w| matched_pairs.contains(&(w[0].1, w[1].1)))
                {
                    let _ = self.matched[slot].set(local_r, true);
                    let _ = self.remaining[slot].set(local_r, false);
                }
            }
        }
        self.state = Cr01State::Done;
        Ok(())
    }

    /// Site 5, long needle: the candidate chunks' frames (and any trailing dictionary), then the long match.
    fn run_long_frames(
        &mut self,
        blocks: Vec<Cr01DecodedBlock>,
        pack: &ChunkPackReader,
        cancel: Option<&Arc<dyn CancelFlag>>,
    ) -> Result<Option<Cr01ColEvalWave>, FormatError> {
        let (unique_cids, decoded_rows) =
            collect_cr01_long_chunk_ids(blocks, self.pack_chunk_count, !self.pack_has_edges)?;
        if unique_cids.is_empty() {
            self.state = Cr01State::Done;
            return Ok(None);
        }
        pack.check_chunks_budget(&unique_cids, &mut 0usize, &mut 0usize)?;
        check_cr01_cancel(cancel)?;
        let (frame_groups, ranges, dict, has_trailing_dict) =
            pack.prepare_frame_chunk_groups(&unique_cids)?;
        if ranges.len() != frame_groups.len() + usize::from(has_trailing_dict) {
            return Err(FormatError::Corrupt {
                reason: "read_ranges input range count mismatch",
            });
        }
        let frames = FramesWait {
            frame_groups,
            dict,
            has_trailing_dict,
            decoded_rows,
        };
        if ranges.is_empty() {
            self.resume_frames(frames, Vec::new(), pack, cancel)?;
            return Ok(None);
        }
        if !self.pack_coalesce_remote || ranges.len() <= 1 {
            let yielded = ranges.clone();
            self.state = Cr01State::AwaitPack(Box::new(PackWait {
                yielded: yielded.clone(),
                input: ranges,
                coalesced: None,
                resume: PackResume::Frames(Box::new(frames)),
            }));
            return Ok(Some(Cr01ColEvalWave::NeedPackRanges(yielded)));
        }
        let plan = plan_pack_coalesced_ranges(
            &ranges,
            self.pack_retained_tail_start,
            PackCoalesceMode::Scan,
        )?;
        if plan.spans.is_empty() {
            let bufs = unpack_pack_coalesced_ranges(&ranges, &plan, Vec::new())?;
            self.resume_frames(frames, bufs, pack, cancel)?;
            return Ok(None);
        }
        let yielded = plan.spans.clone();
        self.state = Cr01State::AwaitPack(Box::new(PackWait {
            yielded: yielded.clone(),
            input: ranges,
            coalesced: Some(plan),
            resume: PackResume::Frames(Box::new(frames)),
        }));
        Ok(Some(Cr01ColEvalWave::NeedPackRanges(yielded)))
    }

    /// Installs the trailing dictionary, decompresses the frames and matches the long needle; sets `Done`.
    fn resume_frames(
        &mut self,
        frames: FramesWait,
        bufs: Vec<Bytes>,
        pack: &ChunkPackReader,
        cancel: Option<&Arc<dyn CancelFlag>>,
    ) -> Result<(), FormatError> {
        let FramesWait {
            frame_groups,
            dict,
            has_trailing_dict,
            decoded_rows,
        } = frames;
        let mut fetched = bufs;
        let dict = if has_trailing_dict {
            let Some(dict_framed) = fetched.pop() else {
                return Err(FormatError::Corrupt {
                    reason: "read_ranges missing trailing pack dict range",
                });
            };
            Some(pack.install_decoder_dict_from_framed(&dict_framed)?)
        } else {
            dict
        };
        let chunks = decompress_fetched_frame_groups_as_bytes_with_toc(
            pack.toc(),
            &frame_groups,
            &fetched,
            dict.as_deref(),
        )?;
        match_cr01_long_needle_rows(
            &decoded_rows,
            &chunks,
            &self.needle,
            self.case_insensitive,
            cancel,
            &mut self.remaining,
            &mut self.matched,
        )?;
        self.state = Cr01State::Done;
        Ok(())
    }
}

/// Compile-time check: the steppers are `Send + 'static` (no borrows, no lock held across a yield).
#[cfg(all(test, not(target_arch = "wasm32")))]
const _: fn() = || {
    fn assert_send_static<T: Send + 'static>() {}
    assert_send_static::<InlineFastPathStepper>();
    assert_send_static::<Cr01ColEvalStepper>();
};

/// Owned plan of `CetraReader::plan_inline_fast_path_blocks`: the surviving inline blocks, the missing full
/// block ranges with their carried primary entries, and the split-inline prefix ranges.
pub(crate) struct InlineFastPathPlan {
    pub(crate) items: Vec<SurvivingInlineBlock>,
    pub(crate) missing_full_ranges: Vec<(u64, u64)>,
    /// `plan_missing_blocks_on_demand(&full_blks, read_block)?.carried_from_primary` (amended: needed to
    /// reproduce `load_blocks_on_demand` exactly in sub-wave 1a).
    pub(crate) carried_full_from_primary: Vec<((u64, u64), Bytes)>,
    pub(crate) partial_ranges: Vec<Range<u64>>,
}

/// One surviving inline block of `eval_inline_fast_path_blocks`.
pub(crate) struct SurvivingInlineBlock {
    pos: usize,
    mb_idx: usize,
    mb_row_count: usize,
    blk: BlockEntry,
    mask: Bitmap,
    split_prefix_end: Option<u64>,
    cached_full: bool,
    ancestor_headers: Vec<usize>,
    is_varlen_child: bool,
}

/// Output of [`plan_missing_blocks_on_demand`] (amended during implementation: carries the requested
/// `primary` entries so the installer reproduces `load_blocks_on_demand` exactly).
pub(crate) struct BlocksOnDemandPlan {
    /// Uncached `(start, end)` block ranges, in `blocks` order (the legacy `missing_ranges`).
    pub(crate) missing: Vec<(u64, u64)>,
    /// Requested blocks already in `primary`, filled ONLY when `read_block` is `Map { fallback: Some(_), .. }`
    /// (the legacy `existing_from_primary`).
    pub(crate) carried_from_primary: Vec<((u64, u64), Bytes)>,
}

/// Pure range planner of `CetraReader::load_blocks_on_demand`, with the same `stored_len == 0` skip,
/// `overflow_reason` errors and fallback lookup. Returns an empty plan for `BlockCacheReader::Slice`.
pub(crate) fn plan_missing_blocks_on_demand(
    blocks: &[BlockEntry],
    read_block: &BlockCacheReader,
) -> Result<BlocksOnDemandPlan, FormatError> {
    let BlockCacheReader::Map {
        primary,
        fallback,
        overflow_reason,
        ..
    } = read_block
    else {
        return Ok(BlocksOnDemandPlan {
            missing: Vec::new(),
            carried_from_primary: Vec::new(),
        });
    };

    let mut missing: Vec<(u64, u64)> = Vec::new();
    let mut carried_from_primary: Vec<((u64, u64), Bytes)> = Vec::new();
    for blk in blocks {
        if blk.stored_len == 0 {
            continue;
        }
        let total = (BLOCK_FRAME_HEADER_LEN as u64)
            .checked_add(u64::from(blk.stored_len))
            .ok_or(FormatError::BoundsExceeded {
                reason: overflow_reason,
            })?;
        let end = blk
            .offset
            .checked_add(total)
            .ok_or(FormatError::BoundsExceeded {
                reason: overflow_reason,
            })?;
        let key = (blk.offset, end);
        if let Some(b) = primary.get(&key) {
            if fallback.is_some() {
                carried_from_primary.push((key, b.clone()));
            }
        } else if !fallback.as_ref().is_some_and(|fb| fb.contains_key(&key)) {
            missing.push(key);
        }
    }
    Ok(BlocksOnDemandPlan {
        missing,
        carried_from_primary,
    })
}

/// Pure installer of `CetraReader::load_blocks_on_demand`. Callers invoke it only when `plan.missing` is
/// non-empty. Returns `read_block.clone()` for `BlockCacheReader::Slice`. When `read_block` is
/// `Map { fallback: Some(fb), .. }`, the new `primary` is `fetched` plus `carried_from_primary` (inserted after
/// `fetched`) and `fallback` stays `fb`; unrequested `primary` entries are dropped, as before. When `fallback`
/// is `None`, the new map chains `fallback: Some(Arc::clone(primary))` with zero copies.
pub(crate) fn install_blocks_on_demand(
    read_block: &BlockCacheReader,
    carried_from_primary: Vec<((u64, u64), Bytes)>,
    mut fetched: HashMap<(u64, u64), Bytes>,
) -> BlockCacheReader {
    let BlockCacheReader::Map {
        primary,
        fallback,
        missing_reason,
        overflow_reason,
    } = read_block
    else {
        return read_block.clone();
    };
    if let Some(fb) = fallback {
        for (k, v) in carried_from_primary {
            fetched.insert(k, v);
        }
        BlockCacheReader::Map {
            primary: Arc::new(fetched),
            fallback: Some(Arc::clone(fb)),
            missing_reason,
            overflow_reason,
        }
    } else {
        BlockCacheReader::Map {
            primary: Arc::new(fetched),
            fallback: Some(Arc::clone(primary)),
            missing_reason,
            overflow_reason,
        }
    }
}

/// Validates the split-inline prefix reads: one fetched buffer per range, each `start <= end`, with the exact
/// length, building the `(start, end) -> bytes` map. Performs no I/O.
pub(crate) fn unpack_split_inline_prefixes(
    partial_ranges: &[Range<u64>],
    fetched: Vec<Bytes>,
) -> Result<HashMap<(u64, u64), Bytes>, FormatError> {
    if fetched.len() != partial_ranges.len() {
        return Err(FormatError::Corrupt {
            reason: "short range count on split-inline prefix read",
        });
    }
    let mut map = HashMap::with_capacity(partial_ranges.len());
    for (range, bytes) in partial_ranges.iter().zip(fetched) {
        let Some(len) = range.end.checked_sub(range.start) else {
            return Err(FormatError::Corrupt {
                reason: "invalid block range with start > end",
            });
        };
        if bytes.len() as u64 != len {
            return Err(FormatError::Corrupt {
                reason: "short range read on split-inline prefix",
            });
        }
        map.insert((range.start, range.end), bytes);
    }
    Ok(map)
}

/// Pure post-fetch evaluator of `eval_inline_fast_path_blocks`: evaluates every planned item, sequentially or
/// in parallel, checking `cancel` before each item.
#[allow(clippy::too_many_arguments)]
pub(crate) fn finish_inline_fast_path_blocks(
    meta: &Arc<CetraFileMeta>,
    rg_idx: usize,
    needle: &[u8],
    case_insensitive: bool,
    pack_chunk_counts: &[usize],
    pack_has_edges: &[bool],
    on_demand: &BlockCacheReader,
    partial_map: HashMap<(u64, u64), Bytes>,
    plan_items: Vec<SurvivingInlineBlock>,
    threads: usize,
    cancel: Option<&Arc<dyn CancelFlag>>,
) -> Result<Vec<(usize, Bitmap)>, FormatError> {
    if threads > 1 && plan_items.len() >= 2 {
        let meta_arc = Arc::clone(meta);
        let needle_arc: Arc<[u8]> = Arc::from(needle);
        let counts_arc = Arc::new(pack_chunk_counts.to_vec());
        let edges_arc = Arc::new(pack_has_edges.to_vec());
        let block_reader = on_demand.clone();
        let partial_arc = Arc::new(partial_map);
        let cancel_opt = cancel.map(Arc::clone);
        parallel_map_in_order_static(plan_items, threads, move |item| {
            if cancel_opt.as_ref().is_some_and(|c| c.is_cancelled()) {
                return Err(FormatError::Cancelled);
            }
            let mut matcher = NeedleMatcher::new(&needle_arc, case_insensitive);
            eval_inline_fast_path_item(
                &meta_arc,
                rg_idx,
                &item,
                &block_reader,
                &partial_arc,
                &counts_arc,
                &edges_arc,
                &mut matcher,
            )
        })
    } else {
        let mut matcher = NeedleMatcher::new(needle, case_insensitive);
        let mut out = Vec::with_capacity(plan_items.len());
        for item in plan_items {
            if cancel.is_some_and(|c| c.is_cancelled()) {
                return Err(FormatError::Cancelled);
            }
            out.push(eval_inline_fast_path_item(
                meta,
                rg_idx,
                &item,
                on_demand,
                &partial_map,
                pack_chunk_counts,
                pack_has_edges,
                &mut matcher,
            )?);
        }
        Ok(out)
    }
}

/// Evaluates one surviving inline block against the needle (moved out of `eval_inline_fast_path_blocks`).
#[allow(clippy::too_many_arguments)]
fn eval_inline_fast_path_item(
    meta: &CetraFileMeta,
    rg_idx: usize,
    item: &SurvivingInlineBlock,
    block_reader: &BlockCacheReader,
    partial_map: &HashMap<(u64, u64), Bytes>,
    counts: &[usize],
    edges: &[bool],
    matcher: &mut NeedleMatcher,
) -> Result<(usize, Bitmap), FormatError> {
    let anc_opt = if item.ancestor_headers.is_empty() {
        None
    } else {
        Some(decode_ancestor_chain_map(
            meta,
            rg_idx,
            item.mb_idx,
            item.mb_row_count,
            &item.ancestor_headers,
            &|b| block_reader.read_block(b),
        )?)
    };
    let (item_count, item_mask): (usize, Cow<'_, Bitmap>) = if let Some(anc) = &anc_opt {
        (
            anc.expected_item_count,
            Cow::Owned(anc.expand_top_mask(&item.mask, true)?),
        )
    } else {
        (item.mb_row_count, Cow::Borrowed(&item.mask))
    };
    if item_mask.all_zeros() {
        return Ok((item.pos, Bitmap::new_zeroed(item.mb_row_count)));
    }

    let bm = if let Some(prefix_end) = item.split_prefix_end {
        if item.is_varlen_child {
            return Err(FormatError::Corrupt {
                reason: "SplitInline is forbidden on varlen PayloadRefs",
            });
        }
        if item.cached_full {
            let raw = block_reader.read_block(&item.blk)?;
            let expected_body_prefix_len = (prefix_end - item.blk.offset)
                .checked_sub(BLOCK_FRAME_HEADER_LEN as u64)
                .and_then(|v| usize::try_from(v).ok())
                .ok_or(FormatError::Corrupt {
                    reason: "invalid split-inline prefix_len in block entry",
                })?;
            scan_split_inline_body_substring(
                &raw,
                item_count,
                &item_mask,
                counts,
                edges,
                Some(expected_body_prefix_len),
                |bytes| matcher.matches(bytes),
            )?
        } else {
            let framed_prefix =
                partial_map
                    .get(&(item.blk.offset, prefix_end))
                    .ok_or(FormatError::Corrupt {
                        reason: "missing split-inline prefix slice",
                    })?;
            scan_split_inline_prefix_substring(
                framed_prefix,
                &item.blk,
                item_count,
                &item_mask,
                counts,
                edges,
                |bytes| matcher.matches(bytes),
            )?
        }
    } else {
        let raw = block_reader.read_block(&item.blk)?;
        let inner = if item.is_varlen_child {
            parse_varlen_payload_refs_body(&raw, item_count)?.1
        } else {
            &raw
        };
        scan_payload_refs_inline_substring(inner, item_count, &item_mask, counts, edges, |bytes| {
            matcher.matches(bytes)
        })?
    };
    let top_bm = if let Some(anc) = &anc_opt {
        anc.fold_item_hits_to_top(&bm, item.mb_row_count)?
    } else {
        bm
    };
    Ok((item.pos, top_bm))
}

/// `(pos_or_slot, mb_idx, cand_mask)`: one candidate mini-block of a CR01 column evaluation.
pub(crate) type Cr01CandItem = (usize, usize, Bitmap);
/// `(pos, selected rows)` of one decoded candidate mini-block.
pub(crate) type Cr01DecodedBlock = (usize, Vec<(usize, PayloadRefRow)>);
/// `(pos, local row, chunk refs)` of one decoded multi-chunk row.
pub(crate) type Cr01DecodedRow = (usize, usize, Vec<(u16, u32)>);
pub(crate) type Cr01DecodedRows = Vec<Cr01DecodedRow>;

/// Clears the `remaining` bits of the RG-relative `hit_rows` that fall in a mini-block span and sets their
/// `clause_matched` bits. `mb_spans` is sorted by start and holds `(start, end, pos)`.
pub(crate) fn apply_cr01_hit_rows(
    hit_rows: &[u32],
    mb_spans: &[(u32, u32, usize)],
    remaining: &mut [Bitmap],
    clause_matched: &mut [Bitmap],
) {
    let mut span_idx = 0usize;
    for &r in hit_rows {
        while span_idx < mb_spans.len() && mb_spans[span_idx].1 <= r {
            span_idx += 1;
        }
        if span_idx >= mb_spans.len() {
            break;
        }
        let (s, e, pos) = mb_spans[span_idx];
        if r >= s && r < e {
            let local_r = (r - s) as usize;
            if remaining[pos].get(local_r) {
                let _ = clause_matched[pos].set(local_r, true);
                let _ = remaining[pos].set(local_r, false);
            }
        }
    }
}

/// Builds one candidate `Bitmap` per mini-block span that holds a still-remaining candidate row. Each bitmap
/// is sized by `mb_row_count(pos)`, the mini-block's row count from the `(cidx 0)` block header (as at
/// `f073ea6`). Output is sorted by `pos`.
pub(crate) fn collect_cr01_cand_masks(
    cand_rows: &[u32],
    mb_spans: &[(u32, u32, usize)],
    remaining: &[Bitmap],
    mb_row_count: impl Fn(usize) -> usize,
) -> Vec<(usize, Bitmap)> {
    let mut per_pos: HashMap<usize, Bitmap> = HashMap::new();
    let mut span_idx = 0usize;
    for &r in cand_rows {
        while span_idx < mb_spans.len() && mb_spans[span_idx].1 <= r {
            span_idx += 1;
        }
        if span_idx >= mb_spans.len() {
            break;
        }
        let (s, e, pos) = mb_spans[span_idx];
        if r >= s && r < e {
            let local_r = (r - s) as usize;
            if remaining[pos].get(local_r) {
                let bm = per_pos
                    .entry(pos)
                    .or_insert_with(|| Bitmap::new_zeroed(mb_row_count(pos)));
                let _ = bm.set(local_r, true);
            }
        }
    }
    let mut out: Vec<(usize, Bitmap)> = per_pos.into_iter().collect();
    out.sort_unstable_by_key(|(pos, _)| *pos);
    out
}

/// The blocks a CR01 candidate evaluation needs: each candidate's mini-block plus its ancestor headers' blocks.
pub(crate) fn collect_cr01_cand_blocks(
    meta: &CetraFileMeta,
    rg_idx: usize,
    cidx: usize,
    ancestor_headers: &[usize],
    cand_items: &[Cr01CandItem],
) -> Vec<BlockEntry> {
    let rg_blocks = meta.rg_blocks(cidx, rg_idx);
    let mut needed =
        Vec::with_capacity(cand_items.len().saturating_mul(1 + ancestor_headers.len()));
    for &(_, mb_idx, _) in cand_items {
        needed.push(rg_blocks[mb_idx]);
        for &h in ancestor_headers {
            needed.push(meta.rg_blocks(h, rg_idx)[mb_idx]);
        }
    }
    needed
}

struct CandDecodeTask {
    pos: usize,
    expected_len: usize,
    is_varlen: bool,
    top_offsets: Option<Vec<u32>>,
    blk: BlockEntry,
    cand_mask: Bitmap,
}

fn decode_cr01_cand_task(
    task: &CandDecodeTask,
    block_reader: &BlockCacheReader,
) -> Result<Cr01DecodedBlock, FormatError> {
    let raw = block_reader.read_block(&task.blk)?;
    let inner = if task.is_varlen {
        parse_varlen_payload_refs_body(&raw, task.expected_len)?.1
    } else {
        &raw
    };
    let mut selected = decode_payload_refs_selected(
        inner,
        task.expected_len,
        &task.cand_mask,
        MAX_BATCH_DECODED_BYTES,
    )?;
    if let Some(offs) = &task.top_offsets {
        for (item_idx, _) in &mut selected {
            *item_idx = top_row_for_item(offs, *item_idx);
        }
    }
    Ok((task.pos, selected))
}

/// Decodes the candidate mini-blocks (with their ancestor chains) from `on_demand`, in parallel when allowed.
/// The blocks must already be loaded into `on_demand` (see [`collect_cr01_cand_blocks`]).
#[allow(clippy::too_many_arguments)]
pub(crate) fn decode_cr01_cand_blocks(
    meta: &CetraFileMeta,
    rg_idx: usize,
    cidx: usize,
    ancestor_headers: &[usize],
    is_varlen_child: bool,
    cand_items: Vec<Cr01CandItem>,
    on_demand: &BlockCacheReader,
    threads: usize,
    cancel: Option<&Arc<dyn CancelFlag>>,
) -> Result<Vec<Cr01DecodedBlock>, FormatError> {
    let rg_blocks = meta.rg_blocks(cidx, rg_idx);
    let rg_blocks0 = meta.rg_blocks(0, rg_idx);
    let mut tasks = Vec::with_capacity(cand_items.len());
    for (pos, mb_idx, cand_mask) in cand_items {
        let blk = rg_blocks[mb_idx];
        let mb_row_count = rg_blocks0[mb_idx].row_count as usize;
        if ancestor_headers.is_empty() {
            tasks.push(CandDecodeTask {
                pos,
                expected_len: mb_row_count,
                is_varlen: false,
                top_offsets: None,
                blk,
                cand_mask,
            });
        } else {
            let anc = decode_ancestor_chain_map(
                meta,
                rg_idx,
                mb_idx,
                mb_row_count,
                ancestor_headers,
                &|b| on_demand.read_block(b),
            )?;
            let item_mask = anc.expand_top_mask(&cand_mask, true)?;
            if item_mask.all_zeros() {
                continue;
            }
            tasks.push(CandDecodeTask {
                pos,
                expected_len: anc.expected_item_count,
                is_varlen: is_varlen_child,
                top_offsets: anc.top_offsets,
                blk,
                cand_mask: item_mask,
            });
        }
    }
    if threads > 1 && tasks.len() >= 2 && !in_parallel_scope() {
        let block_reader = on_demand.clone();
        let cancel_opt = cancel.map(Arc::clone);
        parallel_map_in_order_static(tasks, threads, move |task| {
            if cancel_opt.as_ref().is_some_and(|c| c.is_cancelled()) {
                return Err(FormatError::Cancelled);
            }
            decode_cr01_cand_task(&task, &block_reader)
        })
    } else {
        let mut out = Vec::with_capacity(tasks.len());
        for task in tasks {
            if cancel.is_some_and(|c| c.is_cancelled()) {
                return Err(FormatError::Cancelled);
            }
            out.push(decode_cr01_cand_task(&task, on_demand)?);
        }
        Ok(out)
    }
}

/// Short-needle CR01 boundary step: validates the chunk refs of every decoded row, collects the distinct
/// boundary chunk pairs that `filter` admits, and keeps the multi-chunk rows for the edge match.
pub(crate) fn collect_cr01_short_boundary_pairs(
    decoded_blocks: Vec<Cr01DecodedBlock>,
    filter: &BoundaryPairFilter,
    toc_chunks: &[ChunkLoc],
    pack_chunk_count: usize,
    no_edges: bool,
) -> Result<(Vec<(u32, u32)>, Cr01DecodedRows), FormatError> {
    let mut distinct_pairs: HashSet<(u32, u32), BuildHasherDefault<FastPairHasher>> =
        HashSet::default();
    let mut decoded_rows: Cr01DecodedRows = Vec::new();
    for (pos, selected) in decoded_blocks {
        for (local_r, row) in selected {
            if let PayloadRefRow::Chunks(refs) = row {
                let mut prev_cid: Option<u32> = None;
                let mut pack_refs = 0usize;
                for &(p, cid) in &refs {
                    if p != 0 || (cid as usize) >= pack_chunk_count {
                        return Err(FormatError::Corrupt {
                            reason: "cr01 payload ref chunk_id out of pack bounds",
                        });
                    }
                    pack_refs += 1;
                    if no_edges && pack_refs > 1 {
                        return Err(FormatError::Corrupt {
                            reason: "multi-chunk row references pack without edge table",
                        });
                    }
                    if let Some(left) = prev_cid
                        && filter.pair_may_match(left, cid, toc_chunks)
                    {
                        distinct_pairs.insert((left, cid));
                    }
                    prev_cid = Some(cid);
                }
                if refs.len() > 1 {
                    decoded_rows.push((pos, local_r, refs));
                }
            }
        }
    }
    Ok((distinct_pairs.into_iter().collect(), decoded_rows))
}

/// Long-needle CR01 step: validates the chunk refs of every decoded row and returns the sorted, deduplicated
/// pack chunk IDs to fetch, with the decoded rows.
pub(crate) fn collect_cr01_long_chunk_ids(
    decoded_blocks: Vec<Cr01DecodedBlock>,
    pack_chunk_count: usize,
    no_edges: bool,
) -> Result<(Vec<u32>, Cr01DecodedRows), FormatError> {
    let mut decoded_rows: Cr01DecodedRows = Vec::new();
    let mut unique_cids: Vec<u32> = Vec::new();
    for (pos, selected) in decoded_blocks {
        for (local_r, row) in selected {
            if let PayloadRefRow::Chunks(refs) = row {
                let mut pack_refs = 0usize;
                for &(p, cid) in &refs {
                    if p != 0 || (cid as usize) >= pack_chunk_count {
                        return Err(FormatError::Corrupt {
                            reason: "cr01 payload ref chunk_id out of pack bounds",
                        });
                    }
                    pack_refs += 1;
                    if no_edges && pack_refs > 1 {
                        return Err(FormatError::Corrupt {
                            reason: "multi-chunk row references pack without edge table",
                        });
                    }
                    unique_cids.push(cid);
                }
                decoded_rows.push((pos, local_r, refs));
            }
        }
    }
    unique_cids.sort_unstable();
    unique_cids.dedup();
    Ok((unique_cids, decoded_rows))
}

/// Long-needle CR01 match: a row hits when one of its chunks (or their concatenation) matches `needle`.
/// Clears `remaining` and sets `clause_matched` for every hit row.
pub(crate) fn match_cr01_long_needle_rows(
    decoded_rows: &[Cr01DecodedRow],
    fetched: &HashMap<u32, Bytes>,
    needle: &[u8],
    case_insensitive: bool,
    cancel: Option<&Arc<dyn CancelFlag>>,
    remaining: &mut [Bitmap],
    clause_matched: &mut [Bitmap],
) -> Result<(), FormatError> {
    let mut matcher = NeedleMatcher::new(needle, case_insensitive);
    let mut scratch_buf = Vec::new();
    let mut seq_cache: HashMap<&[(u16, u32)], bool> = HashMap::new();
    for (pos, local_r, refs) in decoded_rows {
        if cancel.is_some_and(|c| c.is_cancelled()) {
            return Err(FormatError::Cancelled);
        }
        let hit = if let Some(&cached) = seq_cache.get(refs.as_slice()) {
            cached
        } else {
            let res = if refs.len() == 1 {
                let cid = refs[0].1;
                let chunk = fetched.get(&cid).ok_or(FormatError::Corrupt {
                    reason: "missing fetched chunk during cr01 long-needle match",
                })?;
                matcher.matches(chunk)
            } else {
                match_long_needle_chunk_iter(
                    refs.iter().copied(),
                    0,
                    fetched,
                    &mut matcher,
                    &mut scratch_buf,
                )?
            };
            seq_cache.insert(refs.as_slice(), res);
            res
        };
        if hit {
            let _ = clause_matched[*pos].set(*local_r, true);
            let _ = remaining[*pos].set(*local_r, false);
        }
    }
    Ok(())
}

#[inline]
pub(crate) fn is_payload_blk_all_null(blk: &BlockEntry) -> bool {
    blk.encoding == Encoding::ConstNull || (blk.block_flags & BLOCK_FLAG_ALL_NULL) != 0
}

pub(crate) struct PayloadOrGroup<'a> {
    pub(crate) needle: &'a [u8],
    pub(crate) case_insensitive: bool,
    pub(crate) targets: Vec<&'a ResolvedSubTarget>,
}

#[derive(Default)]
pub(crate) struct InlineFastPathMeta {
    pub(crate) col_inline_ok: HashMap<usize, bool>,
    pub(crate) pack_chunk_counts: Vec<usize>,
    pub(crate) pack_has_edges: Vec<bool>,
}

pub(crate) fn group_payload_or_disjuncts<'a>(
    meta: &CetraFileMeta,
    clause: &'a [ResolvedSubTarget],
) -> Vec<PayloadOrGroup<'a>> {
    let mut groups: Vec<PayloadOrGroup<'a>> = Vec::new();
    for target in clause {
        let cidx = target.phys_col;
        let sq = &target.query;
        if meta.col_dir[cidx].locality_group != LocalityGroup::ExternalPayload {
            continue;
        }
        if let Some(g) = groups
            .iter_mut()
            .find(|g| g.needle == sq.needle.as_slice() && g.case_insensitive == sq.case_insensitive)
        {
            if !g.targets.iter().any(|t| t.phys_col == cidx) {
                g.targets.push(target);
            }
        } else {
            groups.push(PayloadOrGroup {
                needle: sq.needle.as_slice(),
                case_insensitive: sq.case_insensitive,
                targets: vec![target],
            });
        }
    }
    groups
}

#[allow(clippy::too_many_arguments)]
fn eval_phase1_mb_narrow_static(
    meta: &CetraFileMeta,
    rg_idx: usize,
    mb_idx: usize,
    plan: &RgIoPlan,
    time_col_idx: Option<usize>,
    time_bounds: (i64, i64),
    lookups: &[(usize, IdLookup)],
    preds: &[(usize, Predicate)],
    filter_exprs: &[ResolvedFilterExpr],
    subs: &[Vec<ResolvedSubTarget>],
    dict_sub_bitmaps: &[Vec<Option<Bitmap>>],
    p1_dicts: &HashMap<usize, Arc<FileDict>>,
    read_block: &BlockCacheReader,
    preload_always_matched_col: Option<usize>,
) -> Result<(Bitmap, HashMap<usize, DecodedPhase1>), FormatError> {
    let lookup_refs: Vec<(usize, &IdLookup)> = lookups.iter().map(|(c, lk)| (*c, lk)).collect();
    let pred_refs: Vec<(usize, &Predicate)> = preds.iter().map(|(c, p)| (*c, p)).collect();
    eval_phase1_mb_narrow_impl(
        meta,
        rg_idx,
        mb_idx,
        plan,
        time_col_idx,
        time_bounds,
        &lookup_refs,
        &pred_refs,
        filter_exprs,
        subs,
        dict_sub_bitmaps,
        &|cidx| p1_dicts.get(&cidx).map(Arc::clone),
        read_block,
        preload_always_matched_col,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn eval_narrow_sub_disjunct(
    meta: &CetraFileMeta,
    rg_idx: usize,
    mb_idx: usize,
    mb_row_count: usize,
    target: &ResolvedSubTarget,
    dict_bm: Option<&Bitmap>,
    active_mask: &Bitmap,
    get_dict: &dyn Fn(usize) -> Option<Arc<FileDict>>,
    read_block: &BlockCacheReader,
    decoded_p1: &mut HashMap<usize, DecodedPhase1>,
) -> Result<Bitmap, FormatError> {
    if active_mask.all_zeros() {
        return Ok(Bitmap::new_zeroed(mb_row_count));
    }
    let cidx = target.phys_col;
    let sq = &target.query;
    let blk = &meta.rg_blocks(cidx, rg_idx)[mb_idx];
    if !decoded_p1.contains_key(&cidx) && blk.encoding == Encoding::ConstNull {
        return Ok(Bitmap::new_zeroed(mb_row_count));
    }

    let anc_opt = if target.ancestor_headers.is_empty() {
        None
    } else {
        Some(decode_ancestor_chain_map(
            meta,
            rg_idx,
            mb_idx,
            mb_row_count,
            &target.ancestor_headers,
            &|b| read_block.read_block(b),
        )?)
    };
    let (item_count, item_mask): (usize, Cow<'_, Bitmap>) = if let Some(anc) = &anc_opt {
        (
            anc.expected_item_count,
            Cow::Owned(anc.expand_top_mask(active_mask, true)?),
        )
    } else {
        (mb_row_count, Cow::Borrowed(active_mask))
    };
    if item_mask.all_zeros() {
        return Ok(Bitmap::new_zeroed(mb_row_count));
    }

    if !target.is_varlen_child
        && !decoded_p1.contains_key(&cidx)
        && matches!(
            blk.encoding,
            Encoding::Const
                | Encoding::Rle
                | Encoding::Sparse
                | Encoding::Plain
                | Encoding::Fsst
                | Encoding::Dict
        )
    {
        let dict = if blk.encoding == Encoding::Dict {
            get_dict(cidx)
        } else {
            None
        };
        if blk.encoding != Encoding::Dict
            || (dict.is_some() && (dict_bm.is_some() || sq.needle.is_empty()))
        {
            let raw = if blk.encoding == Encoding::Const || blk.stored_len == 0 {
                Cow::Borrowed(&[][..])
            } else {
                read_block.read_block(blk)?
            };
            let bm = eval_utf8_block_substring_raw(
                &raw,
                blk,
                item_count,
                &item_mask,
                &sq.needle,
                sq.case_insensitive,
                dict_bm,
                dict.as_deref(),
            )?;
            return bm.and(&item_mask);
        }
    }
    ensure_p1_col_with_meta(
        meta, cidx, rg_idx, mb_idx, item_count, get_dict, read_block, decoded_p1,
    )?;
    let item = &decoded_p1[&cidx];
    let item_bm = match item {
        DecodedPhase1::Col(col) => {
            eval_utf8_substring(col, &sq.needle, sq.case_insensitive, dict_bm)?
        }
        DecodedPhase1::FlatPayloadRefs(_)
        | DecodedPhase1::SelectedPayloadRefs(_)
        | DecodedPhase1::ShreddedSub(_)
        | DecodedPhase1::OuterNulls(_) => {
            return Err(FormatError::Corrupt {
                reason: "unexpected Phase 1 variant for substring query",
            });
        }
    };
    let masked_item_bm = item_bm.and(&item_mask)?;
    if let Some(anc) = &anc_opt {
        anc.fold_item_hits_to_top(&masked_item_bm, mb_row_count)
    } else {
        Ok(masked_item_bm)
    }
}

#[allow(clippy::too_many_arguments)]
fn eval_phase1_mb_narrow_impl(
    meta: &CetraFileMeta,
    rg_idx: usize,
    mb_idx: usize,
    plan: &RgIoPlan,
    time_col_idx: Option<usize>,
    time_bounds: (i64, i64),
    lookups: &[(usize, &IdLookup)],
    preds: &[(usize, &Predicate)],
    filter_exprs: &[ResolvedFilterExpr],
    subs: &[Vec<ResolvedSubTarget>],
    dict_sub_bitmaps: &[Vec<Option<Bitmap>>],
    get_dict: &dyn Fn(usize) -> Option<Arc<FileDict>>,
    read_block: &BlockCacheReader,
    preload_always_matched_col: Option<usize>,
) -> Result<(Bitmap, HashMap<usize, DecodedPhase1>), FormatError> {
    let fields = meta.schema_meta.schema.fields();
    let mb_row_count = meta.rg_blocks(0, rg_idx)[mb_idx].row_count as usize;
    let mut mask = Bitmap::new_ones(mb_row_count);
    let mut decoded_p1: HashMap<usize, DecodedPhase1> = HashMap::new();

    if let Some(tc) = time_col_idx {
        let blk = &meta.rg_blocks(tc, rg_idx)[mb_idx];
        let time_pred = ZonePred::Between(
            ZoneValue::TimestampNs(time_bounds.0),
            ZoneValue::TimestampNs(time_bounds.1),
        );
        if !zone_map_always_matches(blk, &fields[tc].data_type, &time_pred) {
            ensure_p1_col_with_meta(
                meta,
                tc,
                rg_idx,
                mb_idx,
                mb_row_count,
                get_dict,
                read_block,
                &mut decoded_p1,
            )?;
            let DecodedPhase1::Col(col) = &decoded_p1[&tc] else {
                return Err(FormatError::Corrupt {
                    reason: "unexpected Phase 1 decoded type for time column",
                });
            };
            let bm =
                eval_column_pred(col, &time_pred, (blk.block_flags & BLOCK_FLAG_HAS_NAN) != 0)?;
            mask = mask.and(&bm)?;
            if mask.all_zeros() {
                return Ok((mask, decoded_p1));
            }
        }
    }

    for &(cidx, lk) in lookups {
        ensure_p1_col_with_meta(
            meta,
            cidx,
            rg_idx,
            mb_idx,
            mb_row_count,
            get_dict,
            read_block,
            &mut decoded_p1,
        )?;
        let DecodedPhase1::Col(col) = &decoded_p1[&cidx] else {
            return Err(match &decoded_p1[&cidx] {
                DecodedPhase1::FlatPayloadRefs(_) | DecodedPhase1::SelectedPayloadRefs(_) => {
                    FormatError::SchemaMismatch {
                        reason: "id_lookup not supported on ExternalPayload column",
                    }
                }
                _ => FormatError::Corrupt {
                    reason: "unexpected Phase 1 decoded type for id_lookup",
                },
            });
        };
        let bm = eval_id_lookup(col, &fields[cidx].data_type, &lk.values)?;
        mask = mask.and(&bm)?;
        if mask.all_zeros() {
            return Ok((mask, decoded_p1));
        }
    }

    for &(cidx, pred) in preds {
        if let Some(key) = &pred.map_key {
            let bm = if let Some((sub_pidx, res_count)) =
                find_shredded_subcol_in_meta(meta, cidx, key)
            {
                let fast_no_res =
                    res_count == 0 && plan.phase1_map_fast_path.contains(&(mb_idx, cidx));
                if fast_no_res {
                    ensure_p1_col_with_meta(
                        meta,
                        sub_pidx,
                        rg_idx,
                        mb_idx,
                        mb_row_count,
                        get_dict,
                        read_block,
                        &mut decoded_p1,
                    )?;
                    let DecodedPhase1::ShreddedSub(sub) = &decoded_p1[&sub_pidx] else {
                        return Err(FormatError::Corrupt {
                            reason: "expected ShreddedSub in Phase 1",
                        });
                    };
                    eval_shredded_subcol_pred(sub, &pred.pred)?
                } else {
                    ensure_p1_col_with_meta(
                        meta,
                        sub_pidx,
                        rg_idx,
                        mb_idx,
                        mb_row_count,
                        get_dict,
                        read_block,
                        &mut decoded_p1,
                    )?;
                    ensure_p1_col_with_meta(
                        meta,
                        cidx,
                        rg_idx,
                        mb_idx,
                        mb_row_count,
                        get_dict,
                        read_block,
                        &mut decoded_p1,
                    )?;
                    let DecodedPhase1::ShreddedSub(sub) = &decoded_p1[&sub_pidx] else {
                        return Err(FormatError::Corrupt {
                            reason: "expected ShreddedSub in Phase 1",
                        });
                    };
                    let DecodedPhase1::Col(res_col) = &decoded_p1[&cidx] else {
                        return Err(FormatError::Corrupt {
                            reason: "expected MapUtf8 residual in Phase 1",
                        });
                    };
                    let res_flat = res_col.materialize()?;
                    let single_map = decode_single_map_key(
                        mb_row_count,
                        res_flat.nulls(),
                        key,
                        sub,
                        res_count,
                        Some(&res_flat),
                    )?;
                    eval_map_key_pred(&single_map, key, &pred.pred)?
                }
            } else {
                ensure_p1_col_with_meta(
                    meta,
                    cidx,
                    rg_idx,
                    mb_idx,
                    mb_row_count,
                    get_dict,
                    read_block,
                    &mut decoded_p1,
                )?;
                let DecodedPhase1::Col(col) = &decoded_p1[&cidx] else {
                    return Err(FormatError::Corrupt {
                        reason: "expected MapUtf8 in Phase 1",
                    });
                };
                let flat = col.materialize()?;
                eval_map_key_pred(&flat, key, &pred.pred)?
            };
            mask = mask.and(&bm)?;
            if mask.all_zeros() {
                return Ok((mask, decoded_p1));
            }
        } else {
            let blk = &meta.rg_blocks(cidx, rg_idx)[mb_idx];
            if !zone_map_always_matches(blk, &fields[cidx].data_type, &pred.pred) {
                ensure_p1_col_with_meta(
                    meta,
                    cidx,
                    rg_idx,
                    mb_idx,
                    mb_row_count,
                    get_dict,
                    read_block,
                    &mut decoded_p1,
                )?;
                let bm = match &decoded_p1[&cidx] {
                    DecodedPhase1::Col(col) => eval_column_pred(
                        col,
                        &pred.pred,
                        (blk.block_flags & BLOCK_FLAG_HAS_NAN) != 0,
                    )?,
                    DecodedPhase1::FlatPayloadRefs(refs) => {
                        eval_payload_refs_pred(refs, &pred.pred)?
                    }
                    DecodedPhase1::OuterNulls(opt_nulls) => {
                        eval_outer_nulls_pred(opt_nulls.as_ref(), mb_row_count, &pred.pred)
                    }
                    _ => {
                        return Err(FormatError::Corrupt {
                            reason: "expected scalar/nested Column or FlatPayloadRefs in Phase 1",
                        });
                    }
                };
                mask = mask.and(&bm)?;
                if mask.all_zeros() {
                    return Ok((mask, decoded_p1));
                }
            } else if preload_always_matched_col == Some(cidx) {
                ensure_p1_col_with_meta(
                    meta,
                    cidx,
                    rg_idx,
                    mb_idx,
                    mb_row_count,
                    get_dict,
                    read_block,
                    &mut decoded_p1,
                )?;
            }
        }
    }

    for expr in filter_exprs {
        let (is_true, _) = eval_filter_expr_3vl(
            meta,
            rg_idx,
            mb_idx,
            mb_row_count,
            plan,
            expr,
            get_dict,
            read_block,
            &mut decoded_p1,
        )?;
        mask = mask.and(&is_true)?;
        if mask.all_zeros() {
            return Ok((mask, decoded_p1));
        }
    }

    // Evaluate pure-narrow CNF substring clauses BEFORE ExternalPayload clauses so
    // `mask` is as narrow as possible before touching `.ctpk` or L0 payload chunks.
    for (ci, clause) in subs.iter().enumerate() {
        let clause_has_payload = clause
            .iter()
            .any(|t| meta.col_dir[t.phys_col].locality_group == LocalityGroup::ExternalPayload);
        if clause_has_payload {
            continue;
        }
        if clause.is_empty() {
            return Ok((Bitmap::new_zeroed(mb_row_count), decoded_p1));
        }
        let mut clause_matched = Bitmap::new_zeroed(mb_row_count);
        let mut remaining = mask.clone();
        for (di, target) in clause.iter().enumerate() {
            if remaining.all_zeros() {
                break;
            }
            let dict_bm = dict_sub_bitmaps
                .get(ci)
                .and_then(|v| v.get(di))
                .and_then(Option::as_ref);
            let hits = eval_narrow_sub_disjunct(
                meta,
                rg_idx,
                mb_idx,
                mb_row_count,
                target,
                dict_bm,
                &remaining,
                get_dict,
                read_block,
                &mut decoded_p1,
            )?;
            if !hits.all_zeros() {
                clause_matched = clause_matched.or(&hits)?;
                remaining = remaining.and(&hits.not())?;
            }
        }
        mask = mask.and(&clause_matched)?;
        if mask.all_zeros() {
            return Ok((mask, decoded_p1));
        }
    }

    Ok((mask, decoded_p1))
}

/// Evaluates a [`ResolvedFilterExpr`] in exact SQL 3-valued logic, returning
/// `(is_true, is_valid)` where `is_true` has 1s for TRUE rows and `is_valid` has 1s
/// for known (TRUE or FALSE) rows (`is_true <= is_valid`).
#[allow(clippy::too_many_arguments)]
fn eval_filter_expr_3vl(
    meta: &CetraFileMeta,
    rg_idx: usize,
    mb_idx: usize,
    mb_row_count: usize,
    plan: &RgIoPlan,
    expr: &ResolvedFilterExpr,
    get_dict: &dyn Fn(usize) -> Option<Arc<FileDict>>,
    read_block: &BlockCacheReader,
    decoded_p1: &mut HashMap<usize, DecodedPhase1>,
) -> Result<(Bitmap, Bitmap), FormatError> {
    let fields = meta.schema_meta.schema.fields();
    match expr {
        ResolvedFilterExpr::Pred { cidx, pred } => {
            if let Some(key) = &pred.map_key {
                if let Some((sub_pidx, res_count)) = find_shredded_subcol_in_meta(meta, *cidx, key)
                {
                    let fast_no_res =
                        res_count == 0 && plan.phase1_map_fast_path.contains(&(mb_idx, *cidx));
                    if fast_no_res {
                        ensure_p1_col_with_meta(
                            meta,
                            sub_pidx,
                            rg_idx,
                            mb_idx,
                            mb_row_count,
                            get_dict,
                            read_block,
                            decoded_p1,
                        )?;
                        let DecodedPhase1::ShreddedSub(sub) = &decoded_p1[&sub_pidx] else {
                            return Err(FormatError::Corrupt {
                                reason: "expected ShreddedSub in Phase 1",
                            });
                        };
                        eval_shredded_subcol_pred_3vl(sub, &pred.pred)
                    } else {
                        ensure_p1_col_with_meta(
                            meta,
                            sub_pidx,
                            rg_idx,
                            mb_idx,
                            mb_row_count,
                            get_dict,
                            read_block,
                            decoded_p1,
                        )?;
                        ensure_p1_col_with_meta(
                            meta,
                            *cidx,
                            rg_idx,
                            mb_idx,
                            mb_row_count,
                            get_dict,
                            read_block,
                            decoded_p1,
                        )?;
                        let DecodedPhase1::ShreddedSub(sub) = &decoded_p1[&sub_pidx] else {
                            return Err(FormatError::Corrupt {
                                reason: "expected ShreddedSub in Phase 1",
                            });
                        };
                        let DecodedPhase1::Col(res_col) = &decoded_p1[cidx] else {
                            return Err(FormatError::Corrupt {
                                reason: "expected MapUtf8 residual in Phase 1",
                            });
                        };
                        let res_flat = res_col.materialize()?;
                        let single_map = decode_single_map_key(
                            mb_row_count,
                            res_flat.nulls(),
                            key,
                            sub,
                            res_count,
                            Some(&res_flat),
                        )?;
                        eval_map_key_pred_3vl(&single_map, key, &pred.pred)
                    }
                } else {
                    ensure_p1_col_with_meta(
                        meta,
                        *cidx,
                        rg_idx,
                        mb_idx,
                        mb_row_count,
                        get_dict,
                        read_block,
                        decoded_p1,
                    )?;
                    let DecodedPhase1::Col(col) = &decoded_p1[cidx] else {
                        return Err(FormatError::Corrupt {
                            reason: "expected MapUtf8 in Phase 1",
                        });
                    };
                    let flat = col.materialize()?;
                    eval_map_key_pred_3vl(&flat, key, &pred.pred)
                }
            } else {
                let blk = &meta.rg_blocks(*cidx, rg_idx)[mb_idx];
                let dt = &fields[*cidx].data_type;
                if zone_map_always_matches(blk, dt, &pred.pred) {
                    return Ok((
                        Bitmap::new_ones(mb_row_count),
                        Bitmap::new_ones(mb_row_count),
                    ));
                }
                let dict = if blk.encoding == Encoding::Dict {
                    get_dict(*cidx)
                } else {
                    None
                };
                if (blk.null_count == 0
                    || matches!(pred.pred, ZonePred::IsNull | ZonePred::IsNotNull))
                    && !zone_map_may_match(
                        blk,
                        dt,
                        meta.col_dir[*cidx].col_flags,
                        &pred.pred,
                        dict.as_deref(),
                    )
                {
                    return Ok((
                        Bitmap::new_zeroed(mb_row_count),
                        Bitmap::new_ones(mb_row_count),
                    ));
                }
                ensure_p1_col_with_meta(
                    meta,
                    *cidx,
                    rg_idx,
                    mb_idx,
                    mb_row_count,
                    get_dict,
                    read_block,
                    decoded_p1,
                )?;
                match &decoded_p1[cidx] {
                    DecodedPhase1::Col(col) => eval_column_pred_3vl(
                        col,
                        &pred.pred,
                        (blk.block_flags & BLOCK_FLAG_HAS_NAN) != 0,
                    ),
                    DecodedPhase1::FlatPayloadRefs(refs) => {
                        eval_payload_refs_pred_3vl(refs, &pred.pred)
                    }
                    DecodedPhase1::OuterNulls(opt_nulls) => {
                        eval_outer_nulls_pred_3vl(opt_nulls.as_ref(), mb_row_count, &pred.pred)
                    }
                    _ => Err(FormatError::Corrupt {
                        reason: "expected scalar/nested Column or FlatPayloadRefs in Phase 1",
                    }),
                }
            }
        }
        ResolvedFilterExpr::Not(inner) => {
            let (t, v) = eval_filter_expr_3vl(
                meta,
                rg_idx,
                mb_idx,
                mb_row_count,
                plan,
                inner,
                get_dict,
                read_block,
                decoded_p1,
            )?;
            Ok((t.not().and(&v)?, v))
        }
        ResolvedFilterExpr::And(children) => {
            let mut acc_t = Bitmap::new_ones(mb_row_count);
            let mut acc_v = Bitmap::new_ones(mb_row_count);
            for child in children {
                let (ct, cv) = eval_filter_expr_3vl(
                    meta,
                    rg_idx,
                    mb_idx,
                    mb_row_count,
                    plan,
                    child,
                    get_dict,
                    read_block,
                    decoded_p1,
                )?;
                let next_t = acc_t.and(&ct)?;
                let known_both = acc_v.and(&cv)?;
                let known_false_acc = acc_t.not().and(&acc_v)?;
                let known_false_c = ct.not().and(&cv)?;
                let next_v = known_both.or(&known_false_acc)?.or(&known_false_c)?;
                acc_t = next_t;
                acc_v = next_v;
                // Early exit only when EVERY row is already known FALSE (`acc_t == 0 && acc_v == all_ones`).
                if acc_t.all_zeros() && acc_v.all_ones() {
                    break;
                }
            }
            Ok((acc_t, acc_v))
        }
        ResolvedFilterExpr::Or(children) => {
            let mut acc_t = Bitmap::new_zeroed(mb_row_count);
            let mut acc_v = Bitmap::new_ones(mb_row_count);
            for child in children {
                let (ct, cv) = eval_filter_expr_3vl(
                    meta,
                    rg_idx,
                    mb_idx,
                    mb_row_count,
                    plan,
                    child,
                    get_dict,
                    read_block,
                    decoded_p1,
                )?;
                let next_t = acc_t.or(&ct)?;
                let known_both = acc_v.and(&cv)?;
                let next_v = known_both.or(&acc_t)?.or(&ct)?;
                acc_t = next_t;
                acc_v = next_v;
                // Early exit when EVERY row is already known TRUE (`acc_t == all_ones`).
                if acc_t.all_ones() {
                    break;
                }
            }
            Ok((acc_t, acc_v))
        }
    }
}

fn eval_payload_refs_pred_3vl(
    refs: &FlatPayloadRefs,
    pred: &ZonePred,
) -> Result<(Bitmap, Bitmap), FormatError> {
    let is_true = eval_payload_refs_pred(refs, pred)?;
    let is_valid = Bitmap::new_ones(refs.len());
    Ok((is_true, is_valid))
}

fn eval_column_pred_3vl(
    col: &DecodedColumn,
    pred: &ZonePred,
    has_nan: bool,
) -> Result<(Bitmap, Bitmap), FormatError> {
    let n = col.len();
    match pred {
        ZonePred::IsNull | ZonePred::IsNotNull => {
            let is_true = eval_column_pred(col, pred, has_nan)?;
            Ok((is_true, Bitmap::new_ones(n)))
        }
        ZonePred::In(vs) if vs.is_empty() => Ok((Bitmap::new_zeroed(n), Bitmap::new_ones(n))),
        _ => {
            let is_true = eval_column_pred(col, pred, has_nan)?;
            let is_valid = eval_column_pred(col, &ZonePred::IsNotNull, false)?;
            Ok((is_true, is_valid))
        }
    }
}

fn eval_shredded_subcol_pred_3vl(
    sub: &ShreddedSubCol,
    pred: &ZonePred,
) -> Result<(Bitmap, Bitmap), FormatError> {
    let n = sub.in_map.len();
    match pred {
        ZonePred::IsNull | ZonePred::IsNotNull => {
            let is_true = eval_shredded_subcol_pred(sub, pred)?;
            Ok((is_true, Bitmap::new_ones(n)))
        }
        ZonePred::In(vs) if vs.is_empty() => Ok((Bitmap::new_zeroed(n), Bitmap::new_ones(n))),
        _ => {
            let is_true = eval_shredded_subcol_pred(sub, pred)?;
            let is_valid = sub.in_map.and(&sub.value_null)?;
            Ok((is_true, is_valid))
        }
    }
}

fn eval_map_key_pred_3vl(
    map_col: &DecodedFlatColumn,
    key: &str,
    pred: &ZonePred,
) -> Result<(Bitmap, Bitmap), FormatError> {
    let DecodedFlat::MapUtf8(map) = map_col.data() else {
        return Err(FormatError::SchemaMismatch {
            reason: "eval_map_key_pred_3vl expects MapUtf8",
        });
    };
    let n = map_col.len();
    if matches!(pred, ZonePred::In(vs) if vs.is_empty()) {
        return Ok((Bitmap::new_zeroed(n), Bitmap::new_ones(n)));
    }
    let mut is_true = Bitmap::new_zeroed(n);
    let mut is_valid = if matches!(pred, ZonePred::IsNull | ZonePred::IsNotNull) {
        Bitmap::new_ones(n)
    } else {
        Bitmap::new_zeroed(n)
    };
    let offsets = map.offsets();
    let keys = map.keys();
    let vals = map.values();
    let val_nulls = map.value_nulls();
    let row_nulls = map_col.nulls();
    let key_bytes = key.as_bytes();

    for r in 0..n {
        if row_nulls.is_some_and(|bm| !bm.get(r)) {
            if matches!(pred, ZonePred::IsNull) {
                let _ = is_true.set(r, true);
            }
            continue;
        }
        let s = offsets[r] as usize;
        let e = offsets[r + 1] as usize;
        let mut found: Option<Option<&[u8]>> = None;
        for idx in s..e {
            if utf8_bytes_at(keys.offsets(), keys.bytes(), idx) == Some(key_bytes) {
                if val_nulls.is_some_and(|bm| !bm.get(idx)) {
                    found = Some(None);
                } else {
                    found = Some(utf8_bytes_at(vals.offsets(), vals.bytes(), idx));
                }
                break;
            }
        }
        match (found, pred) {
            (None | Some(None), ZonePred::IsNull) => {
                let _ = is_true.set(r, true);
            }
            (Some(Some(_)), ZonePred::IsNotNull) => {
                let _ = is_true.set(r, true);
            }
            (Some(Some(b)), _) => {
                let _ = is_valid.set(r, true);
                if eval_bytes_val(b, pred) {
                    let _ = is_true.set(r, true);
                }
            }
            _ => {}
        }
    }
    Ok((is_true, is_valid))
}

fn eval_outer_nulls_pred(opt_nulls: Option<&Bitmap>, row_count: usize, pred: &ZonePred) -> Bitmap {
    match pred {
        ZonePred::IsNull => match opt_nulls {
            Some(bm) => bm.not(),
            None => Bitmap::new_zeroed(row_count),
        },
        ZonePred::IsNotNull => match opt_nulls {
            Some(bm) => bm.clone(),
            None => Bitmap::new_ones(row_count),
        },
        _ => Bitmap::new_zeroed(row_count),
    }
}

fn eval_outer_nulls_pred_3vl(
    opt_nulls: Option<&Bitmap>,
    row_count: usize,
    pred: &ZonePred,
) -> Result<(Bitmap, Bitmap), FormatError> {
    match pred {
        ZonePred::IsNull => {
            let is_true = match opt_nulls {
                Some(bm) => bm.not(),
                None => Bitmap::new_zeroed(row_count),
            };
            Ok((is_true, Bitmap::new_ones(row_count)))
        }
        ZonePred::IsNotNull => {
            let is_true = match opt_nulls {
                Some(bm) => bm.clone(),
                None => Bitmap::new_ones(row_count),
            };
            Ok((is_true, Bitmap::new_ones(row_count)))
        }
        ZonePred::In(vs) if vs.is_empty() => {
            Ok((Bitmap::new_zeroed(row_count), Bitmap::new_ones(row_count)))
        }
        _ => {
            let is_valid = match opt_nulls {
                Some(bm) => bm.clone(),
                None => Bitmap::new_ones(row_count),
            };
            Ok((Bitmap::new_zeroed(row_count), is_valid))
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn ensure_p1_col_with_meta(
    meta: &CetraFileMeta,
    pidx: usize,
    rg_idx: usize,
    mb_idx: usize,
    mb_row_count: usize,
    get_dict: &dyn Fn(usize) -> Option<Arc<FileDict>>,
    read_block: &BlockCacheReader,
    decoded_p1: &mut HashMap<usize, DecodedPhase1>,
) -> Result<(), FormatError> {
    if decoded_p1.contains_key(&pidx) {
        return Ok(());
    }
    let blk = &meta.rg_blocks(pidx, rg_idx)[mb_idx];
    let cd = &meta.col_dir[pidx];
    let is_shredded_map_subcol = (cd.col_flags & COL_FLAG_IS_SHREDDED_SUBCOL) != 0
        && meta
            .schema_meta
            .shredded_maps
            .iter()
            .any(|sm| sm.keys.iter().any(|k| k.sub_col_idx as usize == pidx));
    let item = if is_shredded_map_subcol {
        let raw = read_block.read_block(blk)?;
        let sub = decode_shredded_subcol(&raw, mb_row_count)?;
        DecodedPhase1::ShreddedSub(sub)
    } else if cd.locality_group == LocalityGroup::ExternalPayload {
        if blk.encoding == Encoding::ConstNull {
            DecodedPhase1::FlatPayloadRefs(Arc::new(FlatPayloadRefs::all_null(mb_row_count)))
        } else {
            let raw = read_block.read_block(blk)?;
            let inner = if (cd.col_flags & COL_FLAG_IS_VARLEN_CHILD) != 0 {
                parse_varlen_payload_refs_body(&raw, mb_row_count)?.1
            } else {
                &raw
            };
            let refs = decode_payload_refs_flat(inner, mb_row_count, MAX_BATCH_DECODED_BYTES)?;
            DecodedPhase1::FlatPayloadRefs(Arc::new(refs))
        }
    } else if meta
        .schema_meta
        .shredded_maps
        .iter()
        .any(|s| s.logical_col_idx as usize == pidx)
    {
        let raw = if blk.stored_len > 0 {
            read_block.read_block(blk)?
        } else {
            Cow::Borrowed(&[][..])
        };
        let flat = decode_shredded_residual_block(&raw, blk)?;
        DecodedPhase1::Col(DecodedColumn::Flat(flat))
    } else if let Some(dir) = meta
        .schema_meta
        .shredded_structs
        .iter()
        .find(|s| s.logical_col_idx as usize == pidx)
    {
        let raw = if blk.stored_len > 0 {
            read_block.read_block(blk)?
        } else {
            Cow::Borrowed(&[][..])
        };
        let nulls = decode_shredded_outer_nulls(&raw, blk, mb_row_count, dir.list_depth)?;
        DecodedPhase1::OuterNulls(nulls)
    } else if (cd.col_flags & COL_FLAG_IS_VARLEN_CHILD) != 0 {
        let raw = if blk.stored_len > 0 {
            read_block.read_block(blk)?
        } else {
            Cow::Borrowed(&[][..])
        };
        let dict = if blk.encoding == Encoding::Dict {
            get_dict(pidx)
        } else {
            None
        };
        let dt = &meta.phys_col_types[pidx];
        let col = decode_varlen_child_block(&raw, blk, dt, mb_row_count, dict.as_deref())?;
        DecodedPhase1::Col(col)
    } else {
        let raw = if blk.stored_len > 0 {
            read_block.read_block(blk)?
        } else {
            Cow::Borrowed(&[][..])
        };
        let dict = if blk.encoding == Encoding::Dict {
            get_dict(pidx)
        } else {
            None
        };
        let dt = &meta.phys_col_types[pidx];
        let col = decode_mini_block(&raw, blk, dt, dict.as_deref())?;
        DecodedPhase1::Col(col)
    };
    decoded_p1.insert(pidx, item);
    Ok(())
}

#[inline]
fn f64_total_cmp(a: f64, b: f64) -> std::cmp::Ordering {
    match (a.is_nan(), b.is_nan()) {
        (true, true) => std::cmp::Ordering::Equal,
        (true, false) => std::cmp::Ordering::Greater,
        (false, true) => std::cmp::Ordering::Less,
        (false, false) => {
            let ca = if a == 0.0 { 0.0 } else { a };
            let cb = if b == 0.0 { 0.0 } else { b };
            ca.total_cmp(&cb)
        }
    }
}

fn filter_f64_total_cmp(vals: &[f64], op: FilterOp, rhs: f64) -> Bitmap {
    let mut out = Bitmap::new_zeroed(vals.len());
    for (r, &v) in vals.iter().enumerate() {
        let ord = f64_total_cmp(v, rhs);
        let hit = match op {
            FilterOp::Eq => ord == std::cmp::Ordering::Equal,
            FilterOp::Ne => ord != std::cmp::Ordering::Equal,
            FilterOp::Lt => ord == std::cmp::Ordering::Less,
            FilterOp::Le => ord != std::cmp::Ordering::Greater,
            FilterOp::Gt => ord == std::cmp::Ordering::Greater,
            FilterOp::Ge => ord != std::cmp::Ordering::Less,
        };
        if hit {
            let _ = out.set(r, true);
        }
    }
    out
}

pub(crate) fn is_always_false_pred(pred: &ZonePred) -> bool {
    match pred {
        ZonePred::In(vs) => vs.is_empty(),
        ZonePred::Between(a, b) => match (a, b) {
            (ZoneValue::I64(x), ZoneValue::I64(y))
            | (ZoneValue::TimestampNs(x), ZoneValue::TimestampNs(y)) => x > y,
            (ZoneValue::U64(x), ZoneValue::U64(y)) => x > y,
            (ZoneValue::Date(x), ZoneValue::Date(y)) => x > y,
            (ZoneValue::Decimal128(x), ZoneValue::Decimal128(y)) => x > y,
            (ZoneValue::Bytes(x), ZoneValue::Bytes(y)) => x > y,
            (ZoneValue::F64(x), ZoneValue::F64(y)) => {
                f64_total_cmp(*x, *y) == std::cmp::Ordering::Greater
            }
            _ => false,
        },
        _ => false,
    }
}

pub(crate) fn is_supported_id_lookup_type(dt: &PhysicalType) -> bool {
    matches!(
        dt,
        PhysicalType::Utf8
            | PhysicalType::Binary
            | PhysicalType::FixedSizeBinary(_)
            | PhysicalType::Int8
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
            | PhysicalType::Duration(_)
            | PhysicalType::Decimal128 { .. }
    )
}

pub(super) fn id_lookup_zone_pred(dt: &PhysicalType, values: &[Vec<u8>]) -> Option<ZonePred> {
    let to_zval = |b: &[u8]| -> Option<ZoneValue> {
        match dt {
            PhysicalType::Utf8 | PhysicalType::Binary | PhysicalType::FixedSizeBinary(_) => {
                Some(ZoneValue::Bytes(b.to_vec()))
            }
            PhysicalType::Int8 if b.len() == 1 => Some(ZoneValue::I64(i64::from(b[0] as i8))),
            PhysicalType::Int16 if b.len() == 2 => Some(ZoneValue::I64(i64::from(
                i16::from_le_bytes(b.try_into().ok()?),
            ))),
            PhysicalType::Int32 | PhysicalType::Time32(_) if b.len() == 4 => Some(ZoneValue::I64(
                i64::from(i32::from_le_bytes(b.try_into().ok()?)),
            )),
            PhysicalType::Int64
            | PhysicalType::Date64
            | PhysicalType::Time64(_)
            | PhysicalType::Duration(_)
                if b.len() == 8 =>
            {
                Some(ZoneValue::I64(i64::from_le_bytes(b.try_into().ok()?)))
            }
            PhysicalType::Timestamp { .. } if b.len() == 8 => Some(ZoneValue::TimestampNs(
                i64::from_le_bytes(b.try_into().ok()?),
            )),
            PhysicalType::UInt8 if b.len() == 1 => Some(ZoneValue::U64(u64::from(b[0]))),
            PhysicalType::UInt16 if b.len() == 2 => Some(ZoneValue::U64(u64::from(
                u16::from_le_bytes(b.try_into().ok()?),
            ))),
            PhysicalType::UInt32 if b.len() == 4 => Some(ZoneValue::U64(u64::from(
                u32::from_le_bytes(b.try_into().ok()?),
            ))),
            PhysicalType::UInt64 if b.len() == 8 => {
                Some(ZoneValue::U64(u64::from_le_bytes(b.try_into().ok()?)))
            }
            PhysicalType::Date32 if b.len() == 4 => {
                Some(ZoneValue::Date(i32::from_le_bytes(b.try_into().ok()?)))
            }
            PhysicalType::Decimal128 { .. } if b.len() == 16 => Some(ZoneValue::Decimal128(
                i128::from_le_bytes(b.try_into().ok()?),
            )),
            _ => None,
        }
    };
    if values.len() == 1 {
        to_zval(&values[0]).map(ZonePred::Eq)
    } else {
        let mut zvals = Vec::with_capacity(values.len());
        for v in values {
            zvals.push(to_zval(v)?);
        }
        Some(ZonePred::In(zvals))
    }
}

fn eval_payload_refs_pred(refs: &FlatPayloadRefs, pred: &ZonePred) -> Result<Bitmap, FormatError> {
    let n = refs.len();
    match pred {
        ZonePred::IsNull => {
            let mut bm = Bitmap::new_zeroed(n);
            for r in 0..n {
                if refs.row_kind(r) == FLAT_REF_NULL {
                    let _ = bm.set(r, true);
                }
            }
            Ok(bm)
        }
        ZonePred::IsNotNull => {
            let mut bm = Bitmap::new_zeroed(n);
            for r in 0..n {
                if refs.row_kind(r) != FLAT_REF_NULL {
                    let _ = bm.set(r, true);
                }
            }
            Ok(bm)
        }
        _ => Err(FormatError::SchemaMismatch {
            reason: "value predicate not supported on ExternalPayload column",
        }),
    }
}

fn eval_id_lookup(
    col: &DecodedColumn,
    dt: &PhysicalType,
    values: &[Vec<u8>],
) -> Result<Bitmap, FormatError> {
    if let Some(pred) = id_lookup_zone_pred(dt, values) {
        eval_column_pred(col, &pred, false)
    } else {
        Ok(Bitmap::new_zeroed(col.len()))
    }
}

fn eval_column_pred(
    col: &DecodedColumn,
    pred: &ZonePred,
    has_nan: bool,
) -> Result<Bitmap, FormatError> {
    let n = col.len();
    if n == 0 {
        return Ok(Bitmap::new_zeroed(0));
    }

    match col {
        DecodedColumn::Const { value, .. } => {
            let hit = eval_scalar_pred(value, pred);
            Ok(if hit {
                Bitmap::new_ones(n)
            } else {
                Bitmap::new_zeroed(n)
            })
        }
        DecodedColumn::Rle(r) => {
            let run_mask = eval_flat_pred(r.values(), pred, has_nan)?;
            let mut out = Bitmap::new_zeroed(n);
            let mut prev = 0u32;
            for (run_idx, &end) in r.run_ends().iter().enumerate() {
                if run_mask.get(run_idx) {
                    for row in prev as usize..end as usize {
                        let _ = out.set(row, true);
                    }
                }
                prev = end;
            }
            Ok(out)
        }
        DecodedColumn::Dict(d) => eval_dict_pred(d, pred, has_nan),
        DecodedColumn::Flat(f) => eval_flat_pred(f, pred, has_nan),
    }
}

pub(super) fn eval_dict_pred(
    d: &DecodedDictColumn,
    pred: &ZonePred,
    has_nan: bool,
) -> Result<Bitmap, FormatError> {
    let n = d.len();
    match pred {
        ZonePred::IsNull => {
            if d.values().nulls().is_none() && !matches!(d.values().data(), DecodedFlat::Null(_)) {
                return Ok(match d.nulls() {
                    Some(bm) => bm.not(),
                    None => Bitmap::new_zeroed(n),
                });
            }
            let mut bm = Bitmap::new_zeroed(n);
            for r in 0..n {
                if d.is_null(r) {
                    let _ = bm.set(r, true);
                }
            }
            Ok(bm)
        }
        ZonePred::IsNotNull => {
            if d.values().nulls().is_none() && !matches!(d.values().data(), DecodedFlat::Null(_)) {
                return Ok(match d.nulls() {
                    Some(bm) => bm.clone(),
                    None => Bitmap::new_ones(n),
                });
            }
            let mut bm = Bitmap::new_zeroed(n);
            for r in 0..n {
                if !d.is_null(r) {
                    let _ = bm.set(r, true);
                }
            }
            Ok(bm)
        }
        _ => {
            // Evaluate predicate on the small dictionary values table, then filter u32 codes via SIMD!
            let val_mask = eval_flat_pred(d.values(), pred, has_nan)?;
            let ones = val_mask.count_ones();
            if ones == 0 {
                return Ok(Bitmap::new_zeroed(n));
            }
            if ones == d.values().len() {
                return Ok(match d.nulls() {
                    Some(code_nulls) => code_nulls.clone(),
                    None => Bitmap::new_ones(n),
                });
            }
            let mut bm = if ones == 1
                && let Some(target_code) = val_mask.iter_ones().next()
            {
                filter_u32(d.codes(), FilterOp::Eq, target_code as u32)
            } else {
                let mut out = Bitmap::new_zeroed(n);
                for (r, &c) in d.codes().iter().enumerate() {
                    if val_mask.get(c as usize) {
                        let _ = out.set(r, true);
                    }
                }
                out
            };
            if let Some(code_nulls) = d.nulls() {
                bm = bm.and(code_nulls)?;
            }
            Ok(bm)
        }
    }
}

fn eval_flat_pred(
    flat: &DecodedFlatColumn,
    pred: &ZonePred,
    has_nan: bool,
) -> Result<Bitmap, FormatError> {
    let n = flat.len();
    let nulls = flat.nulls();

    match pred {
        ZonePred::IsNull => {
            if matches!(flat.data(), DecodedFlat::Null(_)) {
                return Ok(Bitmap::new_ones(n));
            }
            return Ok(match nulls {
                Some(bm) => bm.not(),
                None => Bitmap::new_zeroed(n),
            });
        }
        ZonePred::IsNotNull => {
            if matches!(flat.data(), DecodedFlat::Null(_)) {
                return Ok(Bitmap::new_zeroed(n));
            }
            return Ok(match nulls {
                Some(bm) => bm.clone(),
                None => Bitmap::new_ones(n),
            });
        }
        _ => {}
    }

    if matches!(flat.data(), DecodedFlat::Null(_)) {
        return Ok(Bitmap::new_zeroed(n));
    }

    let mut bm = match flat.data() {
        DecodedFlat::Null(_) => Bitmap::new_zeroed(n),
        DecodedFlat::Int8(vals) => {
            eval_ord_mapped_slice(vals, pred, |&v| i64::from(v), extract_i64_only)?
        }
        DecodedFlat::Int16(vals) => {
            eval_ord_mapped_slice(vals, pred, |&v| i64::from(v), extract_i64_only)?
        }
        DecodedFlat::Int32(vals) | DecodedFlat::Time32 { values: vals, .. } => {
            eval_ord_mapped_slice(vals, pred, |&v| i64::from(v), extract_i64_only)?
        }
        DecodedFlat::Int64(vals)
        | DecodedFlat::Date64(vals)
        | DecodedFlat::Time64 { values: vals, .. }
        | DecodedFlat::Duration { values: vals, .. } => eval_i64_slice(vals, pred, false)?,
        DecodedFlat::Timestamp { values: vals, .. } => eval_i64_slice(vals, pred, true)?,
        DecodedFlat::UInt8(vals) => {
            eval_ord_mapped_slice(vals, pred, |&v| u64::from(v), extract_u64_only)?
        }
        DecodedFlat::UInt16(vals) => {
            eval_ord_mapped_slice(vals, pred, |&v| u64::from(v), extract_u64_only)?
        }
        DecodedFlat::UInt32(vals) => {
            eval_ord_mapped_slice(vals, pred, |&v| u64::from(v), extract_u64_only)?
        }
        DecodedFlat::UInt64(vals) => eval_ord_slice(vals, pred, extract_u64_only),
        DecodedFlat::Float16(vals) => {
            let mut out = Bitmap::new_zeroed(n);
            for (r, &bits) in vals.iter().enumerate() {
                if eval_f64_val(f64::from(f16_to_f32(bits)), pred) {
                    let _ = out.set(r, true);
                }
            }
            out
        }
        DecodedFlat::Float32(vals) => {
            let mut out = Bitmap::new_zeroed(n);
            for (r, &v) in vals.iter().enumerate() {
                if eval_f64_val(f64::from(v), pred) {
                    let _ = out.set(r, true);
                }
            }
            out
        }
        DecodedFlat::Float64(vals) => {
            let eval_one = |op: FilterOp, rhs: f64| -> Bitmap {
                if !has_nan && !rhs.is_nan() {
                    filter_f64(vals, op, rhs)
                } else {
                    filter_f64_total_cmp(vals, op, rhs)
                }
            };
            match pred {
                ZonePred::Eq(ZoneValue::F64(x)) => eval_one(FilterOp::Eq, *x),
                ZonePred::Ne(ZoneValue::F64(x)) => eval_one(FilterOp::Ne, *x),
                ZonePred::Lt(ZoneValue::F64(x)) => eval_one(FilterOp::Lt, *x),
                ZonePred::Le(ZoneValue::F64(x)) => eval_one(FilterOp::Le, *x),
                ZonePred::Gt(ZoneValue::F64(x)) => eval_one(FilterOp::Gt, *x),
                ZonePred::Ge(ZoneValue::F64(x)) => eval_one(FilterOp::Ge, *x),
                ZonePred::Between(ZoneValue::F64(lo), ZoneValue::F64(hi)) => {
                    if f64_total_cmp(*lo, *hi) == std::cmp::Ordering::Greater {
                        Bitmap::new_zeroed(n)
                    } else if !has_nan && !lo.is_nan() && !hi.is_nan() {
                        let ge_lo = filter_f64(vals, FilterOp::Ge, *lo);
                        let le_hi = filter_f64(vals, FilterOp::Le, *hi);
                        ge_lo.and(&le_hi)?
                    } else {
                        let mut out = Bitmap::new_zeroed(n);
                        for (r, &v) in vals.iter().enumerate() {
                            if f64_total_cmp(v, *lo) != std::cmp::Ordering::Less
                                && f64_total_cmp(v, *hi) != std::cmp::Ordering::Greater
                            {
                                let _ = out.set(r, true);
                            }
                        }
                        out
                    }
                }
                ZonePred::In(vs) => {
                    let mut acc = Bitmap::new_zeroed(n);
                    for v in vs {
                        if let ZoneValue::F64(x) = v {
                            acc = acc.or(&eval_one(FilterOp::Eq, *x))?;
                        }
                    }
                    acc
                }
                _ => Bitmap::new_zeroed(n),
            }
        }
        DecodedFlat::Date32(vals) => eval_ord_slice(vals, pred, |zv| match zv {
            ZoneValue::Date(d) => Some(*d),
            _ => None,
        }),
        DecodedFlat::Decimal128 { values, .. } => eval_ord_slice(values, pred, |zv| match zv {
            ZoneValue::Decimal128(d) => Some(*d),
            _ => None,
        }),
        DecodedFlat::Bool(b_bm) => {
            let mut out = Bitmap::new_zeroed(n);
            for r in 0..n {
                if eval_ord_val(b_bm.get(r), pred, |zv| match zv {
                    ZoneValue::Bool(b) => Some(*b),
                    _ => None,
                }) {
                    let _ = out.set(r, true);
                }
            }
            out
        }
        DecodedFlat::Utf8(_) | DecodedFlat::Utf8Raw(_) => {
            let Some((offs, bytes)) = flat.data().as_utf8_raw_parts() else {
                unreachable!("Utf8 | Utf8Raw always yields raw parts");
            };
            eval_bytes_rows(n, |r| utf8_bytes_at(offs, bytes, r), pred)
        }
        DecodedFlat::Binary(b) => eval_bytes_rows(n, |r| b.get(r), pred),
        DecodedFlat::FixedSizeBinary(v) => eval_fixed_binary_pred(v, pred),
        DecodedFlat::Decimal256 { .. }
        | DecodedFlat::Interval(_)
        | DecodedFlat::List(_)
        | DecodedFlat::FixedSizeList { .. }
        | DecodedFlat::Map(_)
        | DecodedFlat::MapUtf8(_)
        | DecodedFlat::Struct(_) => Bitmap::new_zeroed(n),
    };

    if let Some(nbm) = nulls {
        bm = bm.and(nbm)?;
    }
    Ok(bm)
}

#[inline]
fn extract_i64_only(zv: &ZoneValue) -> Option<i64> {
    match zv {
        ZoneValue::I64(x) => Some(*x),
        _ => None,
    }
}

#[inline]
fn extract_ts_or_i64(zv: &ZoneValue) -> Option<i64> {
    match zv {
        ZoneValue::I64(x) | ZoneValue::TimestampNs(x) => Some(*x),
        _ => None,
    }
}

#[inline]
fn extract_u64_only(zv: &ZoneValue) -> Option<u64> {
    match zv {
        ZoneValue::U64(x) => Some(*x),
        _ => None,
    }
}

fn eval_i64_slice(vals: &[i64], pred: &ZonePred, allow_ts: bool) -> Result<Bitmap, FormatError> {
    let n = vals.len();
    let ext = |zv: &ZoneValue| -> Option<i64> {
        if allow_ts {
            extract_ts_or_i64(zv)
        } else {
            extract_i64_only(zv)
        }
    };
    let bm = match pred {
        ZonePred::Eq(zv) => ext(zv).map_or_else(
            || Bitmap::new_zeroed(n),
            |x| filter_i64(vals, FilterOp::Eq, x),
        ),
        ZonePred::Ne(zv) => ext(zv).map_or_else(
            || Bitmap::new_zeroed(n),
            |x| filter_i64(vals, FilterOp::Ne, x),
        ),
        ZonePred::Lt(zv) => ext(zv).map_or_else(
            || Bitmap::new_zeroed(n),
            |x| filter_i64(vals, FilterOp::Lt, x),
        ),
        ZonePred::Le(zv) => ext(zv).map_or_else(
            || Bitmap::new_zeroed(n),
            |x| filter_i64(vals, FilterOp::Le, x),
        ),
        ZonePred::Gt(zv) => ext(zv).map_or_else(
            || Bitmap::new_zeroed(n),
            |x| filter_i64(vals, FilterOp::Gt, x),
        ),
        ZonePred::Ge(zv) => ext(zv).map_or_else(
            || Bitmap::new_zeroed(n),
            |x| filter_i64(vals, FilterOp::Ge, x),
        ),
        ZonePred::Between(zlo, zhi) => match (ext(zlo), ext(zhi)) {
            (Some(lo), Some(hi)) => filter_i64_between(vals, lo, hi),
            _ => Bitmap::new_zeroed(n),
        },
        ZonePred::In(vs) => {
            let mut acc = Bitmap::new_zeroed(n);
            for v in vs {
                if let Some(x) = ext(v) {
                    acc = acc.or(&filter_i64(vals, FilterOp::Eq, x))?;
                }
            }
            acc
        }
        ZonePred::IsNull | ZonePred::IsNotNull | ZonePred::Prefix(_) => Bitmap::new_zeroed(n),
    };
    Ok(bm)
}

fn eval_ord_mapped_slice<S, T: Ord + Copy + std::hash::Hash + Eq>(
    vals: &[S],
    pred: &ZonePred,
    widen: impl Fn(&S) -> T,
    extract: impl Fn(&ZoneValue) -> Option<T>,
) -> Result<Bitmap, FormatError> {
    let mut out = Bitmap::new_zeroed(vals.len());
    if let ZonePred::In(vs) = pred
        && vs.len() > 8
    {
        let set: foldhash::HashSet<T> = vs.iter().filter_map(&extract).collect();
        if set.is_empty() {
            return Ok(out);
        }
        for (r, v) in vals.iter().enumerate() {
            if set.contains(&widen(v)) {
                let _ = out.set(r, true);
            }
        }
        return Ok(out);
    }
    for (r, v) in vals.iter().enumerate() {
        if eval_ord_val(widen(v), pred, &extract) {
            let _ = out.set(r, true);
        }
    }
    Ok(out)
}

fn eval_ord_slice<T: Ord + Copy + std::hash::Hash + Eq>(
    vals: &[T],
    pred: &ZonePred,
    extract: impl Fn(&ZoneValue) -> Option<T>,
) -> Bitmap {
    let mut out = Bitmap::new_zeroed(vals.len());
    if let ZonePred::In(vs) = pred
        && vs.len() > 8
    {
        let set: foldhash::HashSet<T> = vs.iter().filter_map(&extract).collect();
        if set.is_empty() {
            return out;
        }
        for (r, &v) in vals.iter().enumerate() {
            if set.contains(&v) {
                let _ = out.set(r, true);
            }
        }
        return out;
    }
    for (r, &v) in vals.iter().enumerate() {
        if eval_ord_val(v, pred, &extract) {
            let _ = out.set(r, true);
        }
    }
    out
}

fn eval_ord_val<T: Ord + Copy>(
    val: T,
    pred: &ZonePred,
    extract: impl Fn(&ZoneValue) -> Option<T>,
) -> bool {
    match pred {
        ZonePred::Eq(v) => extract(v).is_some_and(|x| val == x),
        ZonePred::Ne(v) => extract(v).is_some_and(|x| val != x),
        ZonePred::Lt(v) => extract(v).is_some_and(|x| val < x),
        ZonePred::Le(v) => extract(v).is_some_and(|x| val <= x),
        ZonePred::Gt(v) => extract(v).is_some_and(|x| val > x),
        ZonePred::Ge(v) => extract(v).is_some_and(|x| val >= x),
        ZonePred::Between(lo, hi) => match (extract(lo), extract(hi)) {
            (Some(l), Some(h)) => val >= l && val <= h,
            _ => false,
        },
        ZonePred::In(vs) => vs.iter().any(|v| extract(v).is_some_and(|x| val == x)),
        ZonePred::IsNull | ZonePred::IsNotNull | ZonePred::Prefix(_) => false,
    }
}

fn eval_bytes_rows<'a>(
    n: usize,
    get: impl Fn(usize) -> Option<&'a [u8]>,
    pred: &ZonePred,
) -> Bitmap {
    let mut out = Bitmap::new_zeroed(n);
    if let ZonePred::In(vs) = pred
        && vs.len() > 8
    {
        let set: foldhash::HashSet<&[u8]> = vs
            .iter()
            .filter_map(|v| match v {
                ZoneValue::Bytes(t) => Some(t.as_slice()),
                _ => None,
            })
            .collect();
        if set.is_empty() {
            return out;
        }
        for r in 0..n {
            if let Some(b) = get(r)
                && set.contains(b)
            {
                let _ = out.set(r, true);
            }
        }
        return out;
    }
    for r in 0..n {
        let Some(b) = get(r) else {
            continue;
        };
        let hit = match pred {
            ZonePred::Eq(ZoneValue::Bytes(t)) => b == t.as_slice(),
            ZonePred::Ne(ZoneValue::Bytes(t)) => b != t.as_slice(),
            ZonePred::Lt(ZoneValue::Bytes(t)) => b < t.as_slice(),
            ZonePred::Le(ZoneValue::Bytes(t)) => b <= t.as_slice(),
            ZonePred::Gt(ZoneValue::Bytes(t)) => b > t.as_slice(),
            ZonePred::Ge(ZoneValue::Bytes(t)) => b >= t.as_slice(),
            ZonePred::Between(ZoneValue::Bytes(lo), ZoneValue::Bytes(hi)) => {
                b >= lo.as_slice() && b <= hi.as_slice()
            }
            ZonePred::In(vs) => vs
                .iter()
                .any(|v| matches!(v, ZoneValue::Bytes(t) if b == t.as_slice())),
            ZonePred::Prefix(p) => b.starts_with(p),
            _ => false,
        };
        if hit {
            let _ = out.set(r, true);
        }
    }
    out
}

/// Evaluates `pred` against a [`crate::column::FixedBinaryBuffer`] with compile-time fixed-width
/// fast paths for 16-byte (`trace_id` / UUID) and 8-byte (`span_id`) values and hoisted predicate
/// dispatch for arbitrary widths.
fn eval_fixed_binary_pred(v: &crate::column::FixedBinaryBuffer, pred: &ZonePred) -> Bitmap {
    let n = v.len();
    if n == 0 {
        return Bitmap::new_zeroed(0);
    }
    match v.width() {
        16 => eval_fixed_binary_n::<16>(v.bytes().as_chunks::<16>().0, pred),
        8 => eval_fixed_binary_n::<8>(v.bytes().as_chunks::<8>().0, pred),
        w => eval_fixed_binary_generic(v.bytes(), w as usize, n, pred),
    }
}

fn eval_fixed_binary_n<const N: usize>(chunks: &[[u8; N]], pred: &ZonePred) -> Bitmap {
    let n = chunks.len();
    match pred {
        ZonePred::Eq(ZoneValue::Bytes(t)) => {
            let Ok(target) = <[u8; N]>::try_from(t.as_slice()) else {
                return Bitmap::new_zeroed(n);
            };
            let mut words = Vec::with_capacity(n.div_ceil(64));
            for block in chunks.chunks(64) {
                let mut bits = 0u64;
                for (bit, chunk) in block.iter().enumerate() {
                    if *chunk == target {
                        bits |= 1u64 << bit;
                    }
                }
                words.push(bits);
            }
            Bitmap::from_words(words, n).unwrap_or_else(|_| Bitmap::new_zeroed(n))
        }
        ZonePred::Ne(ZoneValue::Bytes(t)) => {
            let Ok(target) = <[u8; N]>::try_from(t.as_slice()) else {
                return Bitmap::new_ones(n);
            };
            let mut words = Vec::with_capacity(n.div_ceil(64));
            for block in chunks.chunks(64) {
                let mut bits = 0u64;
                for (bit, chunk) in block.iter().enumerate() {
                    if *chunk != target {
                        bits |= 1u64 << bit;
                    }
                }
                words.push(bits);
            }
            Bitmap::from_words(words, n).unwrap_or_else(|_| Bitmap::new_zeroed(n))
        }
        ZonePred::In(vs) => {
            let targets: Vec<[u8; N]> = vs
                .iter()
                .filter_map(|v| match v {
                    ZoneValue::Bytes(t) => <[u8; N]>::try_from(t.as_slice()).ok(),
                    _ => None,
                })
                .collect();
            if targets.is_empty() {
                return Bitmap::new_zeroed(n);
            }
            let mut words = Vec::with_capacity(n.div_ceil(64));
            if targets.len() > 8 {
                let set: foldhash::HashSet<[u8; N]> = targets.into_iter().collect();
                for block in chunks.chunks(64) {
                    let mut bits = 0u64;
                    for (bit, chunk) in block.iter().enumerate() {
                        if set.contains(chunk) {
                            bits |= 1u64 << bit;
                        }
                    }
                    words.push(bits);
                }
            } else {
                for block in chunks.chunks(64) {
                    let mut bits = 0u64;
                    for (bit, chunk) in block.iter().enumerate() {
                        if targets.contains(chunk) {
                            bits |= 1u64 << bit;
                        }
                    }
                    words.push(bits);
                }
            }
            Bitmap::from_words(words, n).unwrap_or_else(|_| Bitmap::new_zeroed(n))
        }
        ZonePred::Lt(ZoneValue::Bytes(t)) => {
            let mut out = Bitmap::new_zeroed(n);
            let t = t.as_slice();
            for (r, c) in chunks.iter().enumerate() {
                if c.as_slice() < t {
                    let _ = out.set(r, true);
                }
            }
            out
        }
        ZonePred::Le(ZoneValue::Bytes(t)) => {
            let mut out = Bitmap::new_zeroed(n);
            let t = t.as_slice();
            for (r, c) in chunks.iter().enumerate() {
                if c.as_slice() <= t {
                    let _ = out.set(r, true);
                }
            }
            out
        }
        ZonePred::Gt(ZoneValue::Bytes(t)) => {
            let mut out = Bitmap::new_zeroed(n);
            let t = t.as_slice();
            for (r, c) in chunks.iter().enumerate() {
                if c.as_slice() > t {
                    let _ = out.set(r, true);
                }
            }
            out
        }
        ZonePred::Ge(ZoneValue::Bytes(t)) => {
            let mut out = Bitmap::new_zeroed(n);
            let t = t.as_slice();
            for (r, c) in chunks.iter().enumerate() {
                if c.as_slice() >= t {
                    let _ = out.set(r, true);
                }
            }
            out
        }
        ZonePred::Between(ZoneValue::Bytes(lo), ZoneValue::Bytes(hi)) => {
            let mut out = Bitmap::new_zeroed(n);
            let (lo, hi) = (lo.as_slice(), hi.as_slice());
            for (r, c) in chunks.iter().enumerate() {
                let s = c.as_slice();
                if s >= lo && s <= hi {
                    let _ = out.set(r, true);
                }
            }
            out
        }
        ZonePred::Prefix(p) => {
            let mut out = Bitmap::new_zeroed(n);
            let p = p.as_slice();
            if p.len() > N {
                return out;
            }
            for (r, c) in chunks.iter().enumerate() {
                if c.starts_with(p) {
                    let _ = out.set(r, true);
                }
            }
            out
        }
        _ => Bitmap::new_zeroed(n),
    }
}

fn eval_fixed_binary_generic(bytes: &[u8], w: usize, n: usize, pred: &ZonePred) -> Bitmap {
    let mut out = Bitmap::new_zeroed(n);
    if w == 0 {
        return out;
    }
    match pred {
        ZonePred::Eq(ZoneValue::Bytes(t)) => {
            let t = t.as_slice();
            if t.len() != w {
                return out;
            }
            for (r, c) in bytes.chunks_exact(w).enumerate() {
                if c == t {
                    let _ = out.set(r, true);
                }
            }
            out
        }
        ZonePred::Ne(ZoneValue::Bytes(t)) => {
            let t = t.as_slice();
            if t.len() != w {
                return Bitmap::new_ones(n);
            }
            for (r, c) in bytes.chunks_exact(w).enumerate() {
                if c != t {
                    let _ = out.set(r, true);
                }
            }
            out
        }
        ZonePred::In(vs) => {
            if vs.len() > 8 {
                let set: foldhash::HashSet<&[u8]> = vs
                    .iter()
                    .filter_map(|v| match v {
                        ZoneValue::Bytes(t) if t.len() == w => Some(t.as_slice()),
                        _ => None,
                    })
                    .collect();
                if set.is_empty() {
                    return out;
                }
                for (r, c) in bytes.chunks_exact(w).enumerate() {
                    if set.contains(c) {
                        let _ = out.set(r, true);
                    }
                }
            } else {
                for (r, c) in bytes.chunks_exact(w).enumerate() {
                    if vs
                        .iter()
                        .any(|v| matches!(v, ZoneValue::Bytes(t) if c == t.as_slice()))
                    {
                        let _ = out.set(r, true);
                    }
                }
            }
            out
        }
        ZonePred::Lt(ZoneValue::Bytes(t)) => {
            let t = t.as_slice();
            for (r, c) in bytes.chunks_exact(w).enumerate() {
                if c < t {
                    let _ = out.set(r, true);
                }
            }
            out
        }
        ZonePred::Le(ZoneValue::Bytes(t)) => {
            let t = t.as_slice();
            for (r, c) in bytes.chunks_exact(w).enumerate() {
                if c <= t {
                    let _ = out.set(r, true);
                }
            }
            out
        }
        ZonePred::Gt(ZoneValue::Bytes(t)) => {
            let t = t.as_slice();
            for (r, c) in bytes.chunks_exact(w).enumerate() {
                if c > t {
                    let _ = out.set(r, true);
                }
            }
            out
        }
        ZonePred::Ge(ZoneValue::Bytes(t)) => {
            let t = t.as_slice();
            for (r, c) in bytes.chunks_exact(w).enumerate() {
                if c >= t {
                    let _ = out.set(r, true);
                }
            }
            out
        }
        ZonePred::Between(ZoneValue::Bytes(lo), ZoneValue::Bytes(hi)) => {
            let (lo, hi) = (lo.as_slice(), hi.as_slice());
            for (r, c) in bytes.chunks_exact(w).enumerate() {
                if c >= lo && c <= hi {
                    let _ = out.set(r, true);
                }
            }
            out
        }
        ZonePred::Prefix(p) => {
            let p = p.as_slice();
            if p.len() > w {
                return out;
            }
            for (r, c) in bytes.chunks_exact(w).enumerate() {
                if c.starts_with(p) {
                    let _ = out.set(r, true);
                }
            }
            out
        }
        _ => out,
    }
}

fn eval_f64_val(v: f64, pred: &ZonePred) -> bool {
    match pred {
        ZonePred::Eq(ZoneValue::F64(x)) => f64_total_cmp(v, *x) == std::cmp::Ordering::Equal,
        ZonePred::Ne(ZoneValue::F64(x)) => f64_total_cmp(v, *x) != std::cmp::Ordering::Equal,
        ZonePred::Lt(ZoneValue::F64(x)) => f64_total_cmp(v, *x) == std::cmp::Ordering::Less,
        ZonePred::Le(ZoneValue::F64(x)) => f64_total_cmp(v, *x) != std::cmp::Ordering::Greater,
        ZonePred::Gt(ZoneValue::F64(x)) => f64_total_cmp(v, *x) == std::cmp::Ordering::Greater,
        ZonePred::Ge(ZoneValue::F64(x)) => f64_total_cmp(v, *x) != std::cmp::Ordering::Less,
        ZonePred::Between(ZoneValue::F64(lo), ZoneValue::F64(hi)) => {
            f64_total_cmp(v, *lo) != std::cmp::Ordering::Less
                && f64_total_cmp(v, *hi) != std::cmp::Ordering::Greater
        }
        ZonePred::In(vs) => vs.iter().any(
            |z| matches!(z, ZoneValue::F64(x) if f64_total_cmp(v, *x) == std::cmp::Ordering::Equal),
        ),
        _ => false,
    }
}

fn eval_scalar_pred(val: &ScalarValue, pred: &ZonePred) -> bool {
    if val.is_null() {
        return matches!(pred, ZonePred::IsNull);
    }
    if matches!(pred, ZonePred::IsNotNull) {
        return true;
    }
    if matches!(pred, ZonePred::IsNull) {
        return false;
    }
    match val {
        ScalarValue::Bool(b) => eval_ord_val(*b, pred, |zv| match zv {
            ZoneValue::Bool(x) => Some(*x),
            _ => None,
        }),
        ScalarValue::Int8(v) => eval_ord_val(i64::from(*v), pred, extract_i64_only),
        ScalarValue::Int16(v) => eval_ord_val(i64::from(*v), pred, extract_i64_only),
        ScalarValue::Int32(v) | ScalarValue::Time32 { value: v, .. } => {
            eval_ord_val(i64::from(*v), pred, extract_i64_only)
        }
        ScalarValue::Int64(v)
        | ScalarValue::Date64(v)
        | ScalarValue::Time64 { value: v, .. }
        | ScalarValue::Duration { value: v, .. } => eval_ord_val(*v, pred, extract_i64_only),
        ScalarValue::Timestamp { value: v, .. } => eval_ord_val(*v, pred, extract_ts_or_i64),
        ScalarValue::UInt8(v) => eval_ord_val(u64::from(*v), pred, extract_u64_only),
        ScalarValue::UInt16(v) => eval_ord_val(u64::from(*v), pred, extract_u64_only),
        ScalarValue::UInt32(v) => eval_ord_val(u64::from(*v), pred, extract_u64_only),
        ScalarValue::UInt64(v) => eval_ord_val(*v, pred, extract_u64_only),
        ScalarValue::Date32(v) => eval_ord_val(*v, pred, |zv| match zv {
            ZoneValue::Date(x) => Some(*x),
            _ => None,
        }),
        ScalarValue::Decimal128 { value: v, .. } => eval_ord_val(*v, pred, |zv| match zv {
            ZoneValue::Decimal128(x) => Some(*x),
            _ => None,
        }),
        ScalarValue::Float16(bits) => eval_f64_val(f64::from(f16_to_f32(*bits)), pred),
        ScalarValue::Float32(v) => eval_f64_val(f64::from(*v), pred),
        ScalarValue::Float64(v) => eval_f64_val(*v, pred),
        ScalarValue::Utf8(s) => eval_bytes_val(s.as_bytes(), pred),
        ScalarValue::Binary(b) | ScalarValue::FixedSizeBinary(b) => eval_bytes_val(b, pred),
        ScalarValue::Null(_)
        | ScalarValue::Decimal256 { .. }
        | ScalarValue::Interval(_)
        | ScalarValue::List { .. }
        | ScalarValue::FixedSizeList { .. }
        | ScalarValue::Map(_)
        | ScalarValue::Struct { .. } => false,
    }
}

fn eval_bytes_val(b: &[u8], pred: &ZonePred) -> bool {
    match pred {
        ZonePred::Eq(ZoneValue::Bytes(t)) => b == t.as_slice(),
        ZonePred::Ne(ZoneValue::Bytes(t)) => b != t.as_slice(),
        ZonePred::Lt(ZoneValue::Bytes(t)) => b < t.as_slice(),
        ZonePred::Le(ZoneValue::Bytes(t)) => b <= t.as_slice(),
        ZonePred::Gt(ZoneValue::Bytes(t)) => b > t.as_slice(),
        ZonePred::Ge(ZoneValue::Bytes(t)) => b >= t.as_slice(),
        ZonePred::Between(ZoneValue::Bytes(lo), ZoneValue::Bytes(hi)) => {
            b >= lo.as_slice() && b <= hi.as_slice()
        }
        ZonePred::In(vs) => vs
            .iter()
            .any(|v| matches!(v, ZoneValue::Bytes(t) if b == t.as_slice())),
        ZonePred::Prefix(p) => b.starts_with(p),
        _ => false,
    }
}

fn eval_shredded_subcol_pred(sub: &ShreddedSubCol, pred: &ZonePred) -> Result<Bitmap, FormatError> {
    let n = sub.in_map.len();
    match pred {
        ZonePred::IsNull => {
            // Key absent OR key present with SQL NULL value.
            let present_valid = sub.in_map.and(&sub.value_null)?;
            Ok(present_valid.not())
        }
        ZonePred::IsNotNull => sub.in_map.and(&sub.value_null),
        _ => {
            let val_mask = eval_column_pred(&sub.values, pred, false)?;
            let present_valid = sub.in_map.and(&sub.value_null)?;
            if present_valid.len() != n {
                return Err(FormatError::Corrupt {
                    reason: "shredded subcol bitmap length mismatch",
                });
            }
            val_mask.and(&present_valid)
        }
    }
}

fn eval_map_key_pred(
    map_col: &DecodedFlatColumn,
    key: &str,
    pred: &ZonePred,
) -> Result<Bitmap, FormatError> {
    let DecodedFlat::MapUtf8(map) = map_col.data() else {
        return Err(FormatError::SchemaMismatch {
            reason: "eval_map_key_pred expects MapUtf8",
        });
    };
    let n = map_col.len();
    let mut out = Bitmap::new_zeroed(n);
    let offsets = map.offsets();
    let keys = map.keys();
    let vals = map.values();
    let val_nulls = map.value_nulls();
    let row_nulls = map_col.nulls();
    let key_bytes = key.as_bytes();

    for r in 0..n {
        if row_nulls.is_some_and(|bm| !bm.get(r)) {
            if matches!(pred, ZonePred::IsNull) {
                let _ = out.set(r, true);
            }
            continue;
        }
        let s = offsets[r] as usize;
        let e = offsets[r + 1] as usize;
        let mut found: Option<Option<&[u8]>> = None;
        for idx in s..e {
            if utf8_bytes_at(keys.offsets(), keys.bytes(), idx) == Some(key_bytes) {
                if val_nulls.is_some_and(|bm| !bm.get(idx)) {
                    found = Some(None);
                } else {
                    found = Some(utf8_bytes_at(vals.offsets(), vals.bytes(), idx));
                }
                break;
            }
        }
        let hit = match (found, pred) {
            (None | Some(None), ZonePred::IsNull) => true,
            (Some(Some(_)), ZonePred::IsNotNull) => true,
            (Some(Some(b)), _) => eval_bytes_val(b, pred),
            _ => false,
        };
        if hit {
            let _ = out.set(r, true);
        }
    }
    Ok(out)
}

pub(super) fn filter_residual_to_keys(
    map_col: &DecodedFlatColumn,
    keys_keep: &[String],
) -> Result<DecodedFlatColumn, FormatError> {
    let DecodedFlat::MapUtf8(map) = map_col.data() else {
        return Err(FormatError::SchemaMismatch {
            reason: "filter_residual_to_keys expects MapUtf8",
        });
    };
    if map.entry_count() == 0 {
        return Ok(map_col.clone());
    }
    let n = map_col.len();
    let mut out_offsets = Vec::with_capacity(n + 1);
    out_offsets.push(0u32);
    let mut k_offs = Vec::new();
    k_offs.push(0u32);
    let mut k_bytes = Vec::new();
    let mut v_offs = Vec::new();
    v_offs.push(0u32);
    let mut v_bytes = Vec::new();
    let mut out_val_valid = Vec::new();

    let offsets = map.offsets();
    let mkeys = FastUtf8Ref::from_raw(map.keys());
    let mvals = FastUtf8Ref::from_raw(map.values());
    let mval_nulls = map.value_nulls();
    let row_nulls = map_col.nulls();
    let mut entry_count = 0u32;

    for r in 0..n {
        if row_nulls.is_none_or(|bm| bm.get(r)) {
            let s = offsets[r] as usize;
            let e = offsets[r + 1] as usize;
            for idx in s..e {
                let k = mkeys.get(idx).unwrap_or(b"");
                if keys_keep.iter().any(|keep| keep.as_bytes() == k) {
                    let valid = mval_nulls.is_none_or(|bm| bm.get(idx));
                    let v = if valid {
                        mvals.get(idx).unwrap_or(b"")
                    } else {
                        b""
                    };
                    k_bytes.extend_from_slice(k);
                    k_offs.push(u32::try_from(k_bytes.len()).map_err(|_| {
                        FormatError::BoundsExceeded {
                            reason: "filtered map keys exceed u32::MAX",
                        }
                    })?);
                    v_bytes.extend_from_slice(v);
                    v_offs.push(u32::try_from(v_bytes.len()).map_err(|_| {
                        FormatError::BoundsExceeded {
                            reason: "filtered map values exceed u32::MAX",
                        }
                    })?);
                    out_val_valid.push(valid);
                    entry_count =
                        entry_count
                            .checked_add(1)
                            .ok_or(FormatError::BoundsExceeded {
                                reason: "filtered map entry count exceeds u32::MAX",
                            })?;
                }
            }
        }
        out_offsets.push(entry_count);
    }

    let keys_data = RawUtf8Buffer::try_new(k_offs, k_bytes)?;
    let vals_data = RawUtf8Buffer::try_new(v_offs, v_bytes)?;
    let val_nulls = if out_val_valid.iter().all(|&b| b) {
        None
    } else {
        Some(Bitmap::from_bools(&out_val_valid))
    };
    let m = MapUtf8Buffer::try_new(out_offsets, keys_data, vals_data, val_nulls)?;
    DecodedFlatColumn::try_new(DecodedFlat::MapUtf8(Box::new(m)), row_nulls.cloned())
}

/// Evaluates a `Utf8` mini-block substring filter directly over raw encoded block bytes.
///
/// Bits outside `active_mask` are unspecified; caller must intersect with `active_mask`.
#[allow(clippy::too_many_arguments)]
pub(super) fn eval_utf8_block_substring_raw(
    raw: &[u8],
    blk: &BlockEntry,
    mb_row_count: usize,
    active_mask: &Bitmap,
    needle: &[u8],
    case_insensitive: bool,
    dict_sub_bitmap: Option<&Bitmap>,
    file_dict: Option<&FileDict>,
) -> Result<Bitmap, FormatError> {
    if active_mask.len() != mb_row_count {
        return Err(FormatError::Corrupt {
            reason: "active_mask length mismatch in raw substring eval",
        });
    }
    if mb_row_count == 0 {
        if !matches!(blk.encoding, Encoding::ConstNull | Encoding::Const) && !raw.is_empty() {
            return Err(FormatError::Corrupt {
                reason: "trailing bytes in empty narrow block",
            });
        }
        return Ok(Bitmap::new_zeroed(0));
    }
    if active_mask.all_zeros() {
        return Ok(Bitmap::new_zeroed(mb_row_count));
    }

    match blk.encoding {
        Encoding::ConstNull => Ok(Bitmap::new_zeroed(mb_row_count)),
        Encoding::Const => {
            if blk.null_count != 0 || (blk.block_flags & BLOCK_FLAG_HAS_NULLS) != 0 {
                return Err(FormatError::Corrupt {
                    reason: "Const block cannot have non-zero null_count",
                });
            }
            if (blk.block_flags & BLOCK_FLAG_CONST_EMPTY_COLLECTION) != 0 {
                return Err(FormatError::Corrupt {
                    reason: "CONST_EMPTY_COLLECTION set on non-collection DataType",
                });
            }
            let inline_len = usize::from(blk.min_inline_len);
            if inline_len > 16 {
                return Err(FormatError::Corrupt {
                    reason: "invalid Const Utf8 inline length",
                });
            }
            let bytes = &blk.min_inline[..inline_len];
            let s = std::str::from_utf8(bytes).map_err(|_| FormatError::Corrupt {
                reason: "invalid UTF-8 in Const Utf8 inline",
            })?;
            let hit = needle.is_empty()
                || NeedleMatcher::new(needle, case_insensitive).matches(s.as_bytes());
            Ok(if hit {
                Bitmap::new_ones(mb_row_count)
            } else {
                Bitmap::new_zeroed(mb_row_count)
            })
        }
        Encoding::Plain => {
            let (nulls, body) = read_optional_nulls(raw, mb_row_count, blk.block_flags)?;
            if (blk.block_flags & BLOCK_FLAG_PLAIN_SUBCHUNKED) != 0 {
                let view = PlainSubchunkedView::parse(body, mb_row_count)?;
                if needle.is_empty() {
                    return Ok(nulls.unwrap_or_else(|| Bitmap::new_ones(mb_row_count)));
                }
                let mut matcher = NeedleMatcher::new(needle, case_insensitive);
                return view
                    .eval_substring(active_mask, nulls.as_ref(), |slice| matcher.matches(slice));
            }
            let (off_raw, data) = parse_plain_varlen_slices(body, mb_row_count)?;
            if needle.is_empty() {
                return Ok(nulls.unwrap_or_else(|| Bitmap::new_ones(mb_row_count)));
            }
            let mut matcher = NeedleMatcher::new(needle, case_insensitive);
            let mut out = Bitmap::new_zeroed(mb_row_count);
            for row in active_mask.iter_ones() {
                if row >= mb_row_count {
                    break;
                }
                if nulls.as_ref().is_none_or(|bm| bm.get(row)) {
                    let start = read_u32_le_at(off_raw, row);
                    let end = read_u32_le_at(off_raw, row + 1);
                    if matcher.matches(&data[start..end]) {
                        let _ = out.set(row, true);
                    }
                }
            }
            Ok(out)
        }
        Encoding::Fsst => {
            let (nulls, body) = read_optional_nulls(raw, mb_row_count, blk.block_flags)?;
            if (blk.block_flags & BLOCK_FLAG_FSST_SUBCHUNKED) != 0 {
                let view = FsstSubchunkedView::parse(body, mb_row_count)?;
                if needle.is_empty() {
                    return Ok(nulls.unwrap_or_else(|| Bitmap::new_ones(mb_row_count)));
                }
                let mut matcher = NeedleMatcher::new(needle, case_insensitive);
                return view
                    .eval_substring(active_mask, nulls.as_ref(), |slice| matcher.matches(slice));
            }
            let view = FsstBlockView::parse(body, mb_row_count)?;
            if needle.is_empty() {
                return Ok(nulls.unwrap_or_else(|| Bitmap::new_ones(mb_row_count)));
            }
            let mut matcher = NeedleMatcher::new(needle, case_insensitive);
            let mut scratch = Vec::new();
            let mut out = Bitmap::new_zeroed(mb_row_count);
            for row in active_mask.iter_ones() {
                if row >= mb_row_count {
                    break;
                }
                if nulls.as_ref().is_none_or(|bm| bm.get(row)) {
                    let slice = view.decode_row_into(row, &mut scratch)?;
                    if matcher.matches(slice) {
                        let _ = out.set(row, true);
                    }
                }
            }
            Ok(out)
        }
        Encoding::Rle => {
            if raw.len() < 4 {
                return Err(FormatError::Corrupt {
                    reason: "truncated Rle num_runs",
                });
            }
            let num_runs = u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]) as usize;
            if num_runs == 0 || num_runs > mb_row_count {
                return Err(FormatError::Corrupt {
                    reason: "invalid Rle num_runs",
                });
            }
            if num_runs
                .checked_mul(4)
                .is_none_or(|b| b > MAX_BLOCK_RAW_BYTES)
            {
                return Err(FormatError::BoundsExceeded {
                    reason: "Rle num_runs exceeds MAX_BLOCK_RAW_BYTES",
                });
            }
            let (run_nulls, after_nulls) =
                read_optional_nulls(&raw[4..], num_runs, blk.block_flags)?;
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
                if end <= prev || (end as usize) > mb_row_count {
                    return Err(FormatError::Corrupt {
                        reason: "invalid Rle run_ends monotonicity",
                    });
                }
                prev = end;
            }
            if prev as usize != mb_row_count {
                return Err(FormatError::Corrupt {
                    reason: "Rle run_ends do not sum to row_count",
                });
            }

            let inner_enc = Encoding::from_u8(after_nulls[1 + re_bytes])?;
            let inner_body = &after_nulls[1 + re_bytes + 1..];
            let mut out_words = vec![0u64; mb_row_count.div_ceil(64)];
            let active_words = active_mask.words();
            let mut matcher = NeedleMatcher::new(needle, case_insensitive);

            match inner_enc {
                Encoding::Plain => {
                    let (off_raw, data) = parse_plain_varlen_slices(inner_body, num_runs)?;
                    let mut run_start = 0usize;
                    for (run_idx, &end_u32) in run_ends.iter().enumerate() {
                        let run_end = end_u32 as usize;
                        if run_nulls.as_ref().is_none_or(|bm| bm.get(run_idx))
                            && range_has_any_one(active_words, run_start, run_end)
                        {
                            let start = read_u32_le_at(off_raw, run_idx);
                            let end = read_u32_le_at(off_raw, run_idx + 1);
                            if needle.is_empty() || matcher.matches(&data[start..end]) {
                                set_bit_range(&mut out_words, run_start, run_end);
                            }
                        }
                        run_start = run_end;
                    }
                }
                Encoding::Fsst => {
                    let view = FsstBlockView::parse(inner_body, num_runs)?;
                    let mut scratch = Vec::new();
                    let mut run_start = 0usize;
                    for (run_idx, &end_u32) in run_ends.iter().enumerate() {
                        let run_end = end_u32 as usize;
                        if run_nulls.as_ref().is_none_or(|bm| bm.get(run_idx))
                            && range_has_any_one(active_words, run_start, run_end)
                        {
                            let hit = if needle.is_empty() {
                                true
                            } else {
                                let slice = view.decode_row_into(run_idx, &mut scratch)?;
                                matcher.matches(slice)
                            };
                            if hit {
                                set_bit_range(&mut out_words, run_start, run_end);
                            }
                        }
                        run_start = run_end;
                    }
                }
                _ => {
                    return Err(FormatError::Corrupt {
                        reason: "incompatible Rle inner encoding for Utf8",
                    });
                }
            }
            Ok(Bitmap::from_words(out_words, mb_row_count)?)
        }
        Encoding::Sparse => {
            let hdr = parse_sparse_header(raw, mb_row_count, blk.block_flags, &PhysicalType::Utf8)?;
            let mut out_words = vec![0u64; mb_row_count.div_ceil(64)];
            let mut matcher = NeedleMatcher::new(needle, case_insensitive);
            match hdr.inner_enc {
                Encoding::Plain => {
                    let (off_raw, data) =
                        parse_plain_varlen_slices(hdr.inner_body, hdr.indices.len())?;
                    for (dense_idx, &row_u32) in hdr.indices.iter().enumerate() {
                        let row = row_u32 as usize;
                        if active_mask.get(row) {
                            let start = read_u32_le_at(off_raw, dense_idx);
                            let end = read_u32_le_at(off_raw, dense_idx + 1);
                            if needle.is_empty() || matcher.matches(&data[start..end]) {
                                out_words[row >> 6] |= 1u64 << (row & 63);
                            }
                        }
                    }
                }
                Encoding::Fsst => {
                    let view = FsstBlockView::parse(hdr.inner_body, hdr.indices.len())?;
                    let mut scratch = Vec::new();
                    for (dense_idx, &row_u32) in hdr.indices.iter().enumerate() {
                        let row = row_u32 as usize;
                        if active_mask.get(row) {
                            let hit = if needle.is_empty() {
                                true
                            } else {
                                let slice = view.decode_row_into(dense_idx, &mut scratch)?;
                                matcher.matches(slice)
                            };
                            if hit {
                                out_words[row >> 6] |= 1u64 << (row & 63);
                            }
                        }
                    }
                }
                _ => {
                    return Err(FormatError::Corrupt {
                        reason: "incompatible Sparse inner encoding for Utf8",
                    });
                }
            }
            Ok(Bitmap::from_words(out_words, mb_row_count)?)
        }
        Encoding::Dict => {
            let Some(dict) = file_dict else {
                return Err(FormatError::Corrupt {
                    reason: "Dict mini-block requires FileDict",
                });
            };
            if dict.values().data_type() != PhysicalType::Utf8 {
                return Err(FormatError::SchemaMismatch {
                    reason: "FileDict DataType mismatch",
                });
            }
            let (nulls, body) = read_optional_nulls(raw, mb_row_count, blk.block_flags)?;
            let codes = decode_dict_codes_body(body, mb_row_count, dict.len(), nulls.as_ref())?;
            if needle.is_empty() {
                return Ok(nulls.unwrap_or_else(|| Bitmap::new_ones(mb_row_count)));
            }
            let Some(code_bm) = dict_sub_bitmap else {
                return Err(FormatError::Corrupt {
                    reason: "missing dict_sub_bitmap for Dict substring",
                });
            };
            if code_bm.len() != dict.len() {
                return Err(FormatError::Corrupt {
                    reason: "dict_sub_bitmap length mismatch",
                });
            }
            if code_bm.all_zeros() {
                return Ok(Bitmap::new_zeroed(mb_row_count));
            }
            if code_bm.all_ones() {
                return Ok(nulls.unwrap_or_else(|| Bitmap::new_ones(mb_row_count)));
            }
            let mut out = Bitmap::new_zeroed(mb_row_count);
            for row in active_mask.iter_ones() {
                if row >= mb_row_count {
                    break;
                }
                if nulls.as_ref().is_none_or(|bm| bm.get(row)) && code_bm.get(codes[row] as usize) {
                    let _ = out.set(row, true);
                }
            }
            Ok(out)
        }
        _ => Err(FormatError::Corrupt {
            reason: "unsupported encoding for raw Utf8 substring eval",
        }),
    }
}

#[inline]
fn read_u32_le_at(raw: &[u8], idx: usize) -> usize {
    let off = idx * 4;
    u32::from_le_bytes([raw[off], raw[off + 1], raw[off + 2], raw[off + 3]]) as usize
}

fn parse_plain_varlen_slices(body: &[u8], row_count: usize) -> Result<(&[u8], &[u8]), FormatError> {
    let offsets_count = row_count
        .checked_add(1)
        .ok_or(FormatError::BoundsExceeded {
            reason: "plain varlen offsets count overflow",
        })?;
    let offsets_bytes = offsets_count
        .checked_mul(4)
        .ok_or(FormatError::BoundsExceeded {
            reason: "plain varlen offsets size overflow",
        })?;
    if offsets_bytes > MAX_BLOCK_RAW_BYTES {
        return Err(FormatError::BoundsExceeded {
            reason: "plain varlen offsets exceed MAX_BLOCK_RAW_BYTES",
        });
    }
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
    let mut prev = 0usize;
    for (idx, &chunk) in off_raw.as_chunks::<4>().0.iter().enumerate() {
        let v = u32::from_le_bytes(chunk) as usize;
        if (idx == 0 && v != 0) || v < prev || v > data_len {
            return Err(FormatError::Corrupt {
                reason: "invalid plain varlen offsets",
            });
        }
        prev = v;
    }
    if prev != data_len {
        return Err(FormatError::Corrupt {
            reason: "plain varlen final offset mismatch",
        });
    }
    Ok((off_raw, &body[offsets_bytes..]))
}

#[inline]
fn range_has_any_one(words: &[u64], start: usize, end: usize) -> bool {
    if start >= end {
        return false;
    }
    let first_w = start >> 6;
    let last_w = (end - 1) >> 6;
    let start_mask = !0u64 << (start & 63);
    let end_rem = end & 63;
    let end_mask = if end_rem == 0 {
        !0u64
    } else {
        (1u64 << end_rem) - 1
    };
    if first_w == last_w {
        return (words[first_w] & start_mask & end_mask) != 0;
    }
    if (words[first_w] & start_mask) != 0 {
        return true;
    }
    for &w in &words[first_w + 1..last_w] {
        if w != 0 {
            return true;
        }
    }
    (words[last_w] & end_mask) != 0
}

#[inline]
fn set_bit_range(words: &mut [u64], start: usize, end: usize) {
    if start >= end {
        return;
    }
    let first_w = start >> 6;
    let last_w = (end - 1) >> 6;
    let start_mask = !0u64 << (start & 63);
    let end_rem = end & 63;
    let end_mask = if end_rem == 0 {
        !0u64
    } else {
        (1u64 << end_rem) - 1
    };
    if first_w == last_w {
        words[first_w] |= start_mask & end_mask;
        return;
    }
    words[first_w] |= start_mask;
    for w in &mut words[first_w + 1..last_w] {
        *w = !0u64;
    }
    words[last_w] |= end_mask;
}

pub(super) fn eval_utf8_substring(
    col: &DecodedColumn,
    needle: &[u8],
    case_insensitive: bool,
    precomputed_dict_bm: Option<&Bitmap>,
) -> Result<Bitmap, FormatError> {
    let n = col.len();
    if needle.is_empty() {
        let mut out = Bitmap::new_zeroed(n);
        for r in 0..n {
            if !col.is_null(r) {
                let _ = out.set(r, true);
            }
        }
        return Ok(out);
    }
    match col {
        DecodedColumn::Const { value, .. } => {
            let mut matcher = NeedleMatcher::new(needle, case_insensitive);
            let hit = match value {
                ScalarValue::Utf8(s) => matcher.matches(s.as_bytes()),
                _ => false,
            };
            Ok(if hit {
                Bitmap::new_ones(n)
            } else {
                Bitmap::new_zeroed(n)
            })
        }
        DecodedColumn::Dict(d) => {
            if matches!(d.values().data(), DecodedFlat::Null(_)) {
                return Ok(Bitmap::new_zeroed(n));
            }
            let owned_bm;
            let val_match = if let Some(bm) = precomputed_dict_bm
                && bm.len() == d.values().len()
            {
                if let Some(val_nulls) = d.values().nulls() {
                    owned_bm = bm.and(val_nulls)?;
                    &owned_bm
                } else {
                    bm
                }
            } else {
                let mut matcher = NeedleMatcher::new(needle, case_insensitive);
                let mut vm = Bitmap::new_zeroed(d.values().len());
                if let Some((offs, bytes)) = d.values().data().as_utf8_raw_parts() {
                    for i in 0..d.values().len() {
                        if !d.values().is_null(i)
                            && let Some(b) = utf8_bytes_at(offs, bytes, i)
                            && matcher.matches(b)
                        {
                            let _ = vm.set(i, true);
                        }
                    }
                }
                owned_bm = vm;
                &owned_bm
            };
            if val_match.all_zeros() {
                return Ok(Bitmap::new_zeroed(n));
            }
            if val_match.all_ones() {
                return Ok(match d.nulls() {
                    Some(nulls) => nulls.clone(),
                    None => Bitmap::new_ones(n),
                });
            }
            let mut out = Bitmap::new_zeroed(n);
            for (r, &c) in d.codes().iter().enumerate() {
                if val_match.get(c as usize) {
                    let _ = out.set(r, true);
                }
            }
            if let Some(nulls) = d.nulls() {
                out = out.and(nulls)?;
            }
            Ok(out)
        }
        DecodedColumn::Rle(r) => {
            let mut matcher = NeedleMatcher::new(needle, case_insensitive);
            let mut run_match = Bitmap::new_zeroed(r.values().len());
            if let Some((offs, bytes)) = r.values().data().as_utf8_raw_parts() {
                for i in 0..r.values().len() {
                    if !r.values().is_null(i)
                        && let Some(b) = utf8_bytes_at(offs, bytes, i)
                        && matcher.matches(b)
                    {
                        let _ = run_match.set(i, true);
                    }
                }
            }
            let mut out = Bitmap::new_zeroed(n);
            let mut prev = 0u32;
            for (run_idx, &end) in r.run_ends().iter().enumerate() {
                if run_match.get(run_idx) {
                    for row in prev as usize..end as usize {
                        let _ = out.set(row, true);
                    }
                }
                prev = end;
            }
            Ok(out)
        }
        DecodedColumn::Flat(f) => {
            let mut matcher = NeedleMatcher::new(needle, case_insensitive);
            let mut out = Bitmap::new_zeroed(n);
            if let Some((offs, bytes)) = f.data().as_utf8_raw_parts() {
                let nulls = f.nulls();
                for r in 0..n {
                    if nulls.is_none_or(|bm| bm.get(r))
                        && let Some(b) = utf8_bytes_at(offs, bytes, r)
                        && matcher.matches(b)
                    {
                        let _ = out.set(r, true);
                    }
                }
            }
            Ok(out)
        }
    }
}

pub(crate) fn trim_bitmap_mask(mask: &mut Bitmap, keep: usize, trim_tail: bool) {
    let mut trimmed = Bitmap::new_zeroed(mask.len());
    if trim_tail {
        let skip = mask.count_ones().saturating_sub(keep);
        for idx in mask.iter_ones().skip(skip) {
            let _ = trimmed.set(idx, true);
        }
    } else {
        for idx in mask.iter_ones().take(keep) {
            let _ = trimmed.set(idx, true);
        }
    }
    *mask = trimmed;
}

#[cfg(test)]
mod tests {
    use super::NeedleMatcher;

    #[test]
    fn pass14a_utf8_matcher_unicode_ilike_special_foldings_and_ascii_fast_reject() {
        let mut kelvin = NeedleMatcher::new("\u{212A}".as_bytes(), true);
        assert!(kelvin.matches(b"k"));
        assert!(kelvin.matches(b"K"));
        assert!(kelvin.matches("300 \u{212A}".as_bytes()));
        assert!(!kelvin.matches(b"hello world"));

        // Long s U+017F stays U+017F under `char::to_lowercase()` (non-ASCII), matching "ſong"
        // and rejecting ASCII "s"/"S" consistently with `unicode_lowercase_context_free_into`.
        let mut long_s = NeedleMatcher::new("\u{017F}".as_bytes(), true);
        assert!(long_s.matches("\u{017F}ong".as_bytes()));
        assert!(!long_s.matches(b"s"));
        assert!(!long_s.matches(b"S"));
        assert!(!long_s.matches(b"hello world"));

        // Turkish dotted I (U+0130 -> "i\u{0307}") matches decomposed lowercase and uppercase, rejects ASCII.
        let mut dotted_i = NeedleMatcher::new("\u{0130}".as_bytes(), true);
        assert!(dotted_i.matches("i\u{0307}stanbul".as_bytes()));
        assert!(dotted_i.matches("\u{0130}STANBUL".as_bytes()));
        assert!(!dotted_i.matches(b"istanbul"));

        let mut sigma = NeedleMatcher::new("ς".as_bytes(), true);
        assert!(sigma.matches("ΟΔΥΣΣΕΥΣ".as_bytes()));
        assert!(!sigma.matches(b"pure ascii text without greek"));

        let mut alien = NeedleMatcher::new("Alienación".as_bytes(), true);
        assert!(!alien.matches(b"Alienacion without accent"));
        assert!(!alien.matches("PURE ASCII ".repeat(20).as_bytes()));
        assert!(alien.matches("la ALIENACIÓN moderna".as_bytes()));
        assert!(alien.matches("alienación".as_bytes()));
    }

    #[test]
    fn pass15a_utf8_matcher_ascii_anchor_prefilter_and_invalid_utf8_invariants() {
        let mut alien = NeedleMatcher::new("Alienación".as_bytes(), true);
        assert!(alien.matches("ALIENACIÓN".as_bytes()));
        assert!(!alien.matches("日本語テキスト".as_bytes()));

        let mut cafe = NeedleMatcher::new("café".as_bytes(), true);
        assert!(cafe.matches("CAFÉ".as_bytes()));
        assert!(cafe.matches("un café noir".as_bytes()));
        assert!(!cafe.matches("日本語テキスト".as_bytes()));

        let mut istanbul = NeedleMatcher::new("İSTANBUL".as_bytes(), true);
        assert!(istanbul.matches("i\u{0307}stanbul".as_bytes()));
        assert!(istanbul.matches("İSTANBUL".as_bytes()));
        assert!(!istanbul.matches(b"istanbul"));

        let mut istanbul_decomp = NeedleMatcher::new("i\u{0307}stanbul".as_bytes(), true);
        assert!(istanbul_decomp.matches("İSTANBUL".as_bytes()));

        let mut kelvin = NeedleMatcher::new("Kelvin".as_bytes(), true);
        assert!(kelvin.matches(b"kelvin"));
        assert!(kelvin.matches(b"KELVIN"));
        assert!(kelvin.matches("KELVIN".as_bytes()));
        assert!(!kelvin.matches(b"celsius"));

        let mut sigma = NeedleMatcher::new("ς".as_bytes(), true);
        assert!(sigma.matches("ΟΔΥΣΣΕΥΣ".as_bytes()));
        assert!(!sigma.matches("한국어".as_bytes()));

        let mut trailing_i = NeedleMatcher::new("abci\u{0307}".as_bytes(), true);
        assert!(trailing_i.matches("xxABC\u{0130}yy".as_bytes()));

        // Invalid UTF-8 slices must have zero false negatives on both lossy & raw-ASCII fallbacks.
        let mut invalid_alien = vec![0xFF, 0xFE];
        invalid_alien.extend_from_slice("ALIENACIÓN".as_bytes());
        invalid_alien.push(0xC3);
        assert!(std::str::from_utf8(&invalid_alien).is_err());
        assert!(alien.matches(&invalid_alien));

        let mut invalid_cafe = vec![0x80];
        invalid_cafe.extend_from_slice("CAFÉ".as_bytes());
        invalid_cafe.push(0xFF);
        assert!(cafe.matches(&invalid_cafe));
    }

    #[test]
    fn pass16c_utf8_matcher_invalid_utf8_scratch_reuse_does_not_poison() {
        // UnicodeIlike WITH ascii_anchor: valid match -> invalid non-match hitting anchor ->
        // valid non-match -> valid match.
        let mut alien = NeedleMatcher::new("Alienación".as_bytes(), true);
        assert!(alien.matches("prefix ALIENACIÓN suffix".as_bytes()));
        let invalid_non_match = b"\xFF\xFEalienac\x80\xC3no-accent";
        assert!(!alien.matches(invalid_non_match));
        assert!(!alien.matches("alienacion without accent".as_bytes()));
        assert!(alien.matches("un ALIENACIÓN nuevo".as_bytes()));

        // UnicodeIlike WITHOUT ascii_anchor: valid match -> invalid non-match ->
        // invalid match -> valid non-match -> valid match.
        let mut sigma = NeedleMatcher::new("ς".as_bytes(), true);
        assert!(sigma.matches("ΟΔΥΣΣΕΥΣ".as_bytes()));
        let invalid_no_sigma = b"\xFF\xFEhello\x80world\xC3";
        assert!(!sigma.matches(invalid_no_sigma));
        let mut invalid_with_sigma = vec![0xFF, 0xFE];
        invalid_with_sigma.extend_from_slice("ΟΔΥΣΣΕΥΣ".as_bytes());
        invalid_with_sigma.push(0x80);
        assert!(sigma.matches(&invalid_with_sigma));
        assert!(!sigma.matches("αβγδε".as_bytes()));
        assert!(sigma.matches("οδυσσευς".as_bytes()));

        // AsciiIlike: valid match -> invalid UTF-8 non-match -> invalid UTF-8 match -> valid non-match.
        let mut ascii = NeedleMatcher::new(b"Needle", true);
        assert!(ascii.matches(b"haystack NEEDLE here"));
        assert!(!ascii.matches(b"\xFF\xFEnot_here\x80"));
        assert!(ascii.matches(b"\xFF\xFEhas_NeEdLe\x80"));
        assert!(!ascii.matches(b"clean ascii without match"));
        assert!(ascii.matches(b"needle"));
    }

    fn collect_i64_ids(batches: &[crate::column::DecodedBatch]) -> Vec<i64> {
        let mut out = Vec::new();
        for b in batches {
            let col = b.columns()[0].materialize().unwrap();
            let crate::column::DecodedFlat::Int64(vals) = col.data() else {
                panic!("expected I64 id column");
            };
            match b.selection() {
                crate::column::Selection::All => out.extend_from_slice(vals),
                crate::column::Selection::Mask(bm) => {
                    for r in bm.iter_ones() {
                        out.push(vals[r]);
                    }
                }
                crate::column::Selection::Indices(idxs) => {
                    for &r in idxs {
                        out.push(vals[r as usize]);
                    }
                }
            }
        }
        out
    }

    fn collect_utf8_col(
        batches: &[crate::column::DecodedBatch],
        col_idx: usize,
    ) -> Vec<Option<String>> {
        let mut out = Vec::new();
        for b in batches {
            let col = b.columns()[col_idx].materialize().unwrap();
            let Some((offs, all_bytes)) = col.data().as_utf8_raw_parts() else {
                panic!("expected Utf8 column");
            };
            let push_row = |r: usize, dst: &mut Vec<Option<String>>| {
                if col.is_null(r) {
                    dst.push(None);
                } else {
                    dst.push(
                        crate::codec::utf8_bytes_at(offs, all_bytes, r)
                            .map(|bytes| String::from_utf8(bytes.to_vec()).unwrap()),
                    );
                }
            };
            match b.selection() {
                crate::column::Selection::All => {
                    for r in 0..b.num_rows() {
                        push_row(r, &mut out);
                    }
                }
                crate::column::Selection::Mask(bm) => {
                    for r in bm.iter_ones() {
                        push_row(r, &mut out);
                    }
                }
                crate::column::Selection::Indices(idxs) => {
                    for &r in idxs {
                        push_row(r as usize, &mut out);
                    }
                }
            }
        }
        out
    }

    fn opt_utf8_col(vals: &[Option<String>]) -> crate::column::DecodedColumn {
        let mut bm = crate::bitmap::Bitmap::new_zeroed(vals.len());
        let refs: Vec<&str> = vals
            .iter()
            .enumerate()
            .map(|(i, v)| match v {
                Some(s) => {
                    let _ = bm.set(i, true);
                    s.as_str()
                }
                None => "",
            })
            .collect();
        crate::column::DecodedColumn::Flat(
            crate::column::DecodedFlatColumn::try_new(
                crate::column::DecodedFlat::Utf8(
                    crate::column::Utf8Buffer::try_from_slices(refs).unwrap(),
                ),
                Some(bm),
            )
            .unwrap(),
        )
    }

    fn make_opt_test_pack_opts() -> crate::payload::pack::PackWriteOptions {
        crate::payload::pack::PackWriteOptions {
            #[cfg(miri)]
            codec: crate::format::Codec::Lz4,
            #[cfg(not(miri))]
            codec: crate::format::Codec::Zstd,
            zstd_level: 1,
            target_frame_raw_bytes: 16 * 1024,
            enable_trigram_skip: true,
            compress_toc_lz4: true,
            write_threads: 1,
            ..crate::payload::pack::PackWriteOptions::default()
        }
    }

    struct CountingPackResolver {
        inner: crate::reader::InMemoryPackResolver,
        gets: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        bytes_map: std::collections::HashMap<[u8; 16], bytes::Bytes>,
    }

    impl crate::reader::PackResolver for CountingPackResolver {
        fn resolve(
            &self,
            pack_id: [u8; 16],
        ) -> Result<std::sync::Arc<crate::payload::pack::ChunkPackReader>, crate::FormatError>
        {
            struct CountingReader {
                data: bytes::Bytes,
                gets: std::sync::Arc<std::sync::atomic::AtomicUsize>,
            }
            impl crate::io::RangeReader for CountingReader {
                fn file_len(&self) -> u64 {
                    self.data.len() as u64
                }
                fn is_remote(&self) -> bool {
                    true
                }
                fn read_range(
                    &self,
                    range: std::ops::Range<u64>,
                ) -> Result<bytes::Bytes, crate::FormatError> {
                    self.gets.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    Ok(self.data.slice(range.start as usize..range.end as usize))
                }
                fn read_ranges(
                    &self,
                    ranges: &[std::ops::Range<u64>],
                ) -> Result<Vec<bytes::Bytes>, crate::FormatError> {
                    self.gets.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    Ok(ranges
                        .iter()
                        .map(|r| self.data.slice(r.start as usize..r.end as usize))
                        .collect())
                }
            }
            if let Some(bytes) = self.bytes_map.get(&pack_id) {
                let rr = std::sync::Arc::new(CountingReader {
                    data: bytes.clone(),
                    gets: std::sync::Arc::clone(&self.gets),
                });
                Ok(std::sync::Arc::new(
                    crate::payload::pack::ChunkPackReader::open(rr)?,
                ))
            } else {
                self.inner.resolve(pack_id)
            }
        }
    }

    #[test]
    fn opt4_multicol_payload_or_dedup_parity() {
        use std::io::Cursor;
        use std::sync::Arc;

        let schema = crate::types::FormatSchema::try_new_arc(vec![
            crate::types::FormatField::new("id", crate::types::PhysicalType::Int64, false),
            crate::types::FormatField::new("name", crate::types::PhysicalType::Utf8, false),
            crate::types::FormatField::new("input", crate::types::PhysicalType::Utf8, true),
            crate::types::FormatField::new("output", crate::types::PhysicalType::Utf8, true),
            crate::types::FormatField::new(
                "system_instructions",
                crate::types::PhysicalType::Utf8,
                true,
            ),
        ])
        .unwrap();

        // Build a large string > MAX_CHUNK (8192) and extract a 12-byte slice straddling a chunk cut.
        let mut seam_buf = String::with_capacity(11_000);
        for i in 0..11_000 {
            seam_buf.push((b'a' + ((i * 7 + (i >> 5)) % 26) as u8) as char);
        }
        let mut seam_cuts = Vec::new();
        crate::payload::chunker::chunk_payload(seam_buf.as_bytes(), &mut seam_cuts);
        assert!(seam_cuts.len() >= 2, "expected multi-chunk payload");
        let seam_off = seam_cuts[0].len();
        let seam_needle = seam_buf[seam_off - 6..seam_off + 6].to_owned();

        let n = 64usize;
        let ids: Vec<i64> = (0..n as i64).collect();
        let names: Vec<String> = (0..n).map(|i| format!("span_name_{i:03}")).collect();
        let name_refs: Vec<&str> = names.iter().map(String::as_str).collect();
        let mut inputs: Vec<Option<String>> = Vec::with_capacity(n);
        let mut outputs: Vec<Option<String>> = Vec::with_capacity(n);
        let mut sys: Vec<Option<String>> = Vec::with_capacity(n);

        for r in 0..n {
            // MB 2 (rows 32..48): output is all-null (ConstNull).
            let inp = match r {
                2 => Some("inline hit OR_DEDUP_TOK in input".to_owned()),
                19 => Some(format!(
                    "{} OR_DEDUP_TOK {}",
                    "x".repeat(400),
                    "y".repeat(300)
                )),
                25 => Some(seam_buf.clone()),
                35 => Some(format!(
                    "{} SECONDARY_PACK_TOK {}",
                    "p".repeat(350),
                    "q".repeat(350)
                )),
                _ => Some(format!("plain_input_{r:03}_{}", "z".repeat(300))),
            };
            let out = if (32..48).contains(&r) {
                None
            } else {
                match r {
                    5 => Some("inline hit or_dedup_tok in output".to_owned()),
                    30 => Some(format!(
                        "{} OR_DEDUP_TOK {}",
                        "m".repeat(420),
                        "n".repeat(300)
                    )),
                    _ => Some(format!("plain_output_{r:03}_{}", "w".repeat(300))),
                }
            };
            let sy = match r {
                12 => Some("inline Or_DeDuP_ToK in sys".to_owned()),
                50 => Some(format!(
                    "{} OR_DEDUP_TOK {}",
                    "k".repeat(400),
                    "j".repeat(300)
                )),
                51 => Some(seam_buf.clone()),
                _ => Some(format!("plain_sys_{r:03}_{}", "v".repeat(300))),
            };
            inputs.push(inp);
            outputs.push(out);
            sys.push(sy);
        }

        let batch = crate::column::DecodedBatch::try_new_all(
            Arc::clone(&schema),
            vec![
                crate::column::DecodedColumn::Flat(
                    crate::column::DecodedFlatColumn::try_new(
                        crate::column::DecodedFlat::Int64(ids),
                        None,
                    )
                    .unwrap(),
                ),
                crate::column::DecodedColumn::Flat(
                    crate::column::DecodedFlatColumn::try_new(
                        crate::column::DecodedFlat::Utf8(
                            crate::column::Utf8Buffer::try_from_slices(name_refs).unwrap(),
                        ),
                        None,
                    )
                    .unwrap(),
                ),
                opt_utf8_col(&inputs),
                opt_utf8_col(&outputs),
                opt_utf8_col(&sys),
            ],
            n,
        )
        .unwrap();

        let pack_id = [0xA4u8; 16];
        let mut pb =
            crate::payload::pack::ChunkPackBuilder::new(pack_id, make_opt_test_pack_opts());
        let mut l1_opts = crate::writer::test_spans_write_options(crate::WriteProfile::L1Compact);
        l1_opts.mini_block_size = 16;
        l1_opts.pack_id = Some(pack_id);
        let mut l1_bytes = Vec::new();
        let mut w1 = crate::writer::CetraWriter::new(
            Cursor::new(&mut l1_bytes),
            Arc::clone(&schema),
            l1_opts,
            Some(&mut pb),
        )
        .unwrap();
        w1.write_batch(&batch).unwrap();
        w1.finish().unwrap();
        let mut pack_bytes = Vec::new();
        pb.finish(&mut pack_bytes).unwrap();

        let mut base_resolver = crate::reader::InMemoryPackResolver::new();
        base_resolver
            .insert_bytes(pack_id, pack_bytes.clone())
            .unwrap();
        let mut bytes_map = std::collections::HashMap::new();
        bytes_map.insert(pack_id, bytes::Bytes::from(pack_bytes));
        let pack_gets = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counting_resolver = Arc::new(CountingPackResolver {
            inner: base_resolver,
            gets: Arc::clone(&pack_gets),
            bytes_map,
        });

        let r_l1 = Arc::new(
            crate::reader::CetraReader::open(
                Arc::new(crate::io::SliceReader::new(l1_bytes.clone())),
                Some(Arc::clone(&counting_resolver) as Arc<dyn crate::reader::PackResolver>),
            )
            .unwrap(),
        );

        // 1. Multi-column OR with duplicate `input` disjunct + projection on `input` only (RetainedPackChunks).
        let or_clause = vec![
            crate::reader::SubstringQuery::ilike("input", "or_dedup_tok"),
            crate::reader::SubstringQuery::ilike("output", "or_dedup_tok"),
            crate::reader::SubstringQuery::ilike("input", "or_dedup_tok"),
            crate::reader::SubstringQuery::ilike("system_instructions", "or_dedup_tok"),
        ];
        pack_gets.store(0, std::sync::atomic::Ordering::Relaxed);
        for (limit, read_threads) in [(None, 1usize), (None, 2usize), (Some(10usize), 2usize)] {
            let req = crate::reader::ScanRequest {
                projection: Some(vec![0, 2]),
                substrings: vec![or_clause.clone()],
                limit,
                read_threads,
                ..crate::reader::ScanRequest::default()
            };
            let res = r_l1.scan(&req).unwrap();
            let got_ids = collect_i64_ids(&res);
            assert_eq!(
                got_ids,
                vec![2, 5, 12, 19, 30, 50],
                "limit={limit:?} read_threads={read_threads}"
            );
            assert!(pack_gets.load(std::sync::atomic::Ordering::Relaxed) > 0);
            let got_inputs = collect_utf8_col(&res, 1);
            for (idx, id) in got_ids.iter().enumerate() {
                assert_eq!(got_inputs[idx], inputs[*id as usize]);
            }
            // Streaming iterator parity (`eval_phase1_mb` path).
            if limit.is_none() {
                let mut iter = r_l1.scan_iter(req).unwrap();
                let mut iter_batches = Vec::new();
                while let Some(b) = iter.next_batch(None, None).unwrap() {
                    iter_batches.push(b);
                }
                assert_eq!(collect_i64_ids(&iter_batches), vec![2, 5, 12, 19, 30, 50]);
            }
        }

        // Verify Phase-1 `.ctpk` dedup: 3-column OR scan issues <= 1-column `input` scan `.ctpk` reads
        // on fresh readers (so ChunkPackReader frame caches start cold), using `projection: Some(vec![0])`
        // so Phase-2 `input` chunk materialization for rows matched by `output`/`system_instructions`
        // does not skew the Phase-1 dedup comparison.
        let r_or = crate::reader::CetraReader::open(
            Arc::new(crate::io::SliceReader::new(l1_bytes.clone())),
            Some(Arc::clone(&counting_resolver) as Arc<dyn crate::reader::PackResolver>),
        )
        .unwrap();
        pack_gets.store(0, std::sync::atomic::Ordering::Relaxed);
        let dedup_or_res = r_or
            .scan(&crate::reader::ScanRequest {
                projection: Some(vec![0]),
                substrings: vec![or_clause.clone()],
                read_threads: 1,
                ..crate::reader::ScanRequest::default()
            })
            .unwrap();
        assert_eq!(collect_i64_ids(&dedup_or_res), vec![2, 5, 12, 19, 30, 50]);
        let or_gets = pack_gets.load(std::sync::atomic::Ordering::Relaxed);

        let r_single = crate::reader::CetraReader::open(
            Arc::new(crate::io::SliceReader::new(l1_bytes)),
            Some(Arc::clone(&counting_resolver) as Arc<dyn crate::reader::PackResolver>),
        )
        .unwrap();
        pack_gets.store(0, std::sync::atomic::Ordering::Relaxed);
        let single_res = r_single
            .scan(&crate::reader::ScanRequest {
                projection: Some(vec![0]),
                substrings: vec![vec![crate::reader::SubstringQuery::ilike(
                    "input",
                    "or_dedup_tok",
                )]],
                read_threads: 1,
                ..crate::reader::ScanRequest::default()
            })
            .unwrap();
        assert_eq!(collect_i64_ids(&single_res), vec![2, 19]);
        let single_gets = pack_gets.load(std::sync::atomic::Ordering::Relaxed);
        assert!(
            or_gets > 0 && or_gets <= single_gets,
            "expected 3-col OR scan ({or_gets} .ctpk gets) <= 1-col scan ({single_gets} .ctpk gets)"
        );

        // 2. Boundary match across `.ctpk` frame/chunk seam in `input` OR `system_instructions`.
        let seam_res = r_l1
            .scan(&crate::reader::ScanRequest {
                projection: Some(vec![0]),
                substrings: vec![vec![
                    crate::reader::SubstringQuery::like("input", seam_needle.as_str()),
                    crate::reader::SubstringQuery::like(
                        "system_instructions",
                        seam_needle.as_str(),
                    ),
                ]],
                read_threads: 2,
                ..crate::reader::ScanRequest::default()
            })
            .unwrap();
        assert_eq!(collect_i64_ids(&seam_res), vec![25, 51]);

        // 3. `decoded_p1` reuse when same column appears in same clause with two different needles
        //    (one inline-friendly or different needle, one requiring `.ctpk`).
        for limit in [None, Some(10usize)] {
            let reuse_res = r_l1
                .scan(&crate::reader::ScanRequest {
                    projection: Some(vec![0]),
                    substrings: vec![vec![
                        crate::reader::SubstringQuery::ilike("input", "or_dedup_tok"),
                        crate::reader::SubstringQuery::ilike("output", "or_dedup_tok"),
                        crate::reader::SubstringQuery::like("input", "SECONDARY_PACK_TOK"),
                    ]],
                    limit,
                    read_threads: 2,
                    ..crate::reader::ScanRequest::default()
                })
                .unwrap();
            assert_eq!(collect_i64_ids(&reuse_res), vec![2, 5, 19, 30, 35]);
        }

        // 4. L0Fast (`L0Local`) multi-column OR dedup parity.
        let mut l0_opts = crate::writer::test_spans_write_options(crate::WriteProfile::L0Fast);
        l0_opts.mini_block_size = 16;
        let mut l0_bytes = Vec::new();
        let mut w0 = crate::writer::CetraWriter::new(
            Cursor::new(&mut l0_bytes),
            Arc::clone(&schema),
            l0_opts,
            None,
        )
        .unwrap();
        w0.write_batch(&batch).unwrap();
        w0.finish().unwrap();
        let r_l0 =
            crate::reader::CetraReader::open(Arc::new(crate::io::SliceReader::new(l0_bytes)), None)
                .unwrap();
        for limit in [None, Some(10usize)] {
            let l0_res = r_l0
                .scan(&crate::reader::ScanRequest {
                    projection: Some(vec![0, 2]),
                    substrings: vec![or_clause.clone()],
                    limit,
                    read_threads: 2,
                    ..crate::reader::ScanRequest::default()
                })
                .unwrap();
            assert_eq!(collect_i64_ids(&l0_res), vec![2, 5, 12, 19, 30, 50]);
        }
    }

    #[test]
    fn opt6_inline_narrow_trigram_soundness_and_zero_io() {
        use std::io::Cursor;
        use std::sync::Arc;

        let schema = crate::types::FormatSchema::try_new_arc(vec![
            crate::types::FormatField::new("id", crate::types::PhysicalType::Int64, false),
            crate::types::FormatField::new("name", crate::types::PhysicalType::Utf8, false),
            crate::types::FormatField::new("input", crate::types::PhysicalType::Utf8, true),
            crate::types::FormatField::new("output", crate::types::PhysicalType::Utf8, true),
            crate::types::FormatField::new(
                "system_instructions",
                crate::types::PhysicalType::Utf8,
                true,
            ),
        ])
        .unwrap();

        // 4 mini-blocks of 160 rows each (640 rows total, ensuring raw_body_len >= 512 B for every
        // non-ConstNull PayloadRefs MB including MB 2 which has 1/3 nulls + external chunk refs).
        let mb_size = 160usize;
        let mb1_hit_in = mb_size + 1;
        let mb1_hit_name = mb_size + 6;
        let mb1_hit_out = mb_size + 16;
        let mb2_short = 2 * mb_size + 2;
        let mb2_gamma = 2 * mb_size + 3;
        let n = 4 * mb_size;
        let ids: Vec<i64> = (0..n as i64).collect();
        let mut names = Vec::with_capacity(n);
        let mut inputs: Vec<Option<String>> = Vec::with_capacity(n);
        let mut outputs: Vec<Option<String>> = Vec::with_capacity(n);
        let mut sys: Vec<Option<String>> = Vec::with_capacity(n);

        for r in 0..n {
            let mb = r / mb_size;
            names.push(if r == mb1_hit_name {
                "ONLY_IN_NAME_DELTA".to_owned()
            } else {
                format!("span_unique_{r:04}")
            });
            let inp = match mb {
                // MB 0: 100% external .ctpk chunks -> zero inline rows -> all-zeros 256 B bloom.
                0 => {
                    if r == 10 {
                        Some(format!(
                            "{} CHUNKED_NEEDLE_ALPHA {}",
                            "a".repeat(350),
                            "b".repeat(350)
                        ))
                    } else {
                        Some(format!("{} filler_mb0_{r:03}", "c".repeat(350)))
                    }
                }
                // MB 1: mixed inline (<256 B) + external .ctpk chunks.
                1 => {
                    if r == mb1_hit_in {
                        Some("inline_hit_beta".to_owned())
                    } else if r % 2 == 0 {
                        Some(format!("inline_mb1_row_{r:03}"))
                    } else {
                        Some(format!("{} ext_mb1_{r:03}", "d".repeat(350)))
                    }
                }
                // MB 2: only <3 B inline ("ab"), nulls, and .ctpk chunks -> all-zeros 256 B bloom.
                2 => {
                    if r == mb2_short {
                        Some("ab".to_owned())
                    } else if r == mb2_gamma {
                        Some(format!(
                            "{} CHUNKED_NEEDLE_GAMMA {}",
                            "e".repeat(350),
                            "f".repeat(350)
                        ))
                    } else if r % 3 == 0 {
                        None
                    } else {
                        Some(format!("{} ext_mb2_{r:03}", "g".repeat(350)))
                    }
                }
                // MB 3: ConstNull.
                _ => None,
            };
            let out = if mb == 3 {
                None
            } else if r == mb1_hit_out {
                Some("inline_hit_beta_in_output".to_owned())
            } else {
                Some(format!("{} out_filler_{r:03}", "h".repeat(350)))
            };
            let sy = if mb == 3 {
                None
            } else {
                Some(format!("{} sys_filler_{r:03}", "k".repeat(350)))
            };
            inputs.push(inp);
            outputs.push(out);
            sys.push(sy);
        }
        let name_refs: Vec<&str> = names.iter().map(String::as_str).collect();

        let batch = crate::column::DecodedBatch::try_new_all(
            Arc::clone(&schema),
            vec![
                crate::column::DecodedColumn::Flat(
                    crate::column::DecodedFlatColumn::try_new(
                        crate::column::DecodedFlat::Int64(ids),
                        None,
                    )
                    .unwrap(),
                ),
                crate::column::DecodedColumn::Flat(
                    crate::column::DecodedFlatColumn::try_new(
                        crate::column::DecodedFlat::Utf8(
                            crate::column::Utf8Buffer::try_from_slices(name_refs).unwrap(),
                        ),
                        None,
                    )
                    .unwrap(),
                ),
                opt_utf8_col(&inputs),
                opt_utf8_col(&outputs),
                opt_utf8_col(&sys),
            ],
            n,
        )
        .unwrap();

        let pack_id = [0xB6u8; 16];
        let mut pb =
            crate::payload::pack::ChunkPackBuilder::new(pack_id, make_opt_test_pack_opts());
        let mut opts = crate::writer::test_spans_write_options(crate::WriteProfile::L1Compact);
        opts.mini_block_size = mb_size;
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
        let mut pack_bytes = Vec::new();
        pb.finish(&mut pack_bytes).unwrap();

        let mut resolver = crate::reader::InMemoryPackResolver::new();
        resolver.insert_bytes(pack_id, pack_bytes).unwrap();
        let resolver = Arc::new(resolver);

        let no_cache_cfg = crate::io::SimulatedS3Config {
            cache_capacity_blocks: 0,
            ..crate::io::SimulatedS3Config::default()
        };
        let s3_statam = Arc::new(
            crate::io::SimulatedS3Reader::from_bytes(statam_bytes.clone(), no_cache_cfg)
                .with_remote_hint(true),
        );
        let reader = Arc::new(
            crate::reader::CetraReader::open(
                s3_statam.clone(),
                Some(Arc::clone(&resolver) as Arc<dyn crate::reader::PackResolver>),
            )
            .unwrap(),
        );

        assert_ne!(
            reader.meta().postscript.flags & crate::format::FLAG_HAS_TRIGRAM_INDEX,
            0
        );
        // Payload columns (input=2, output=3, system_instructions=4) must have
        // COL_FLAG_HAS_TRIGRAM_INDEX; col 1 (`name`) is Dict-encoded so uses dict_sub_bitmaps.
        for col_idx in [2usize, 3, 4] {
            assert_ne!(
                reader.meta().col_dir[col_idx].col_flags
                    & crate::format::COL_FLAG_HAS_TRIGRAM_INDEX,
                0,
                "column {col_idx} must have COL_FLAG_HAS_TRIGRAM_INDEX"
            );
        }

        // Warm lazy trigram indexes by running one miss first, then reset counters to measure Wave-1 I/O!
        let miss_req = crate::reader::ScanRequest {
            projection: Some(vec![0]),
            substrings: vec![vec![
                crate::reader::SubstringQuery::ilike("input", "nonexistent_needle_9x7z"),
                crate::reader::SubstringQuery::ilike("output", "nonexistent_needle_9x7z"),
                crate::reader::SubstringQuery::ilike(
                    "system_instructions",
                    "nonexistent_needle_9x7z",
                ),
            ]],
            read_threads: 2,
            ..crate::reader::ScanRequest::default()
        };
        assert!(reader.scan(&miss_req).unwrap().is_empty());

        s3_statam.reset_counters();
        let miss_res = reader.scan(&miss_req).unwrap();
        assert!(miss_res.is_empty());
        assert_eq!(
            s3_statam.counters().gets,
            0,
            "Wave-1 pruning must issue ZERO .cetra PayloadRefs block reads on miss"
        );
        let mut iter = reader.scan_iter(miss_req.clone()).unwrap();
        assert!(iter.next_batch(None, None).unwrap().is_none());
        assert_eq!(
            s3_statam.counters().gets,
            0,
            "scan_iter Wave-1 pruning must issue ZERO .cetra reads on miss"
        );

        // Cold local-reader (`is_remote() == false`) first-query assertion:
        // with warm lazy trigrams and a cold `.ctpk` pack, Wave-1 pruning issues 0 `.cetra`
        // `PayloadRefs` block GETs on the very first miss!
        let local_s3 = Arc::new(
            crate::io::SimulatedS3Reader::from_bytes(statam_bytes, no_cache_cfg)
                .with_remote_hint(false),
        );
        let local_reader = Arc::new(
            crate::reader::CetraReader::open(
                local_s3.clone(),
                Some(Arc::clone(&resolver) as Arc<dyn crate::reader::PackResolver>),
            )
            .unwrap(),
        );
        assert!(!local_reader.reader.is_remote());
        local_reader
            .ensure_lazy_indexes_loaded(&[], &[2, 3, 4], &[])
            .unwrap();
        local_s3.reset_counters();
        assert!(local_reader.scan(&miss_req).unwrap().is_empty());
        assert_eq!(
            local_s3.counters().gets,
            0,
            "cold local-reader first miss must issue ZERO .cetra PayloadRefs block GETs"
        );

        // Chunked .ctpk hits when inline bloom is all-zeros (MB 0 and MB 2) MUST NOT false-negative!
        for (needle, expected) in [
            ("CHUNKED_NEEDLE_ALPHA", vec![10i64]),
            ("CHUNKED_NEEDLE_GAMMA", vec![mb2_gamma as i64]),
        ] {
            let res = reader
                .scan(&crate::reader::ScanRequest {
                    projection: Some(vec![0]),
                    substrings: vec![vec![crate::reader::SubstringQuery::like("input", needle)]],
                    read_threads: 2,
                    ..crate::reader::ScanRequest::default()
                })
                .unwrap();
            assert_eq!(collect_i64_ids(&res), expected, "needle={needle}");
        }

        // Inline hits when `.ctpk` packs short-circuit MUST match (sequential & parallel threads=2)!
        for threads in [1usize, 2usize] {
            let res_inline = reader
                .scan(&crate::reader::ScanRequest {
                    projection: Some(vec![0]),
                    substrings: vec![vec![
                        crate::reader::SubstringQuery::ilike("input", "INLINE_HIT_BETA"),
                        crate::reader::SubstringQuery::ilike("output", "INLINE_HIT_BETA"),
                        crate::reader::SubstringQuery::ilike(
                            "system_instructions",
                            "INLINE_HIT_BETA",
                        ),
                    ]],
                    read_threads: threads,
                    ..crate::reader::ScanRequest::default()
                })
                .unwrap();
            assert_eq!(
                collect_i64_ids(&res_inline),
                vec![mb1_hit_in as i64, mb1_hit_out as i64]
            );
        }

        // Short <3 B needle MUST NOT be pruned by the all-zeros 256 B bloom!
        let short_res = reader
            .scan(&crate::reader::ScanRequest {
                projection: Some(vec![0]),
                substrings: vec![vec![crate::reader::SubstringQuery::like("input", "ab")]],
                ..crate::reader::ScanRequest::default()
            })
            .unwrap();
        assert_eq!(collect_i64_ids(&short_res), vec![mb2_short as i64]);

        // Mixed OR (`name` matches MB 1, `input` inline trigram rejects inside `eval_inline_fast_path_blocks`).
        let mixed_res = reader
            .scan(&crate::reader::ScanRequest {
                projection: Some(vec![0]),
                substrings: vec![vec![
                    crate::reader::SubstringQuery::ilike("name", "ONLY_IN_NAME_DELTA"),
                    crate::reader::SubstringQuery::ilike("input", "ONLY_IN_NAME_DELTA"),
                ]],
                read_threads: 2,
                ..crate::reader::ScanRequest::default()
            })
            .unwrap();
        assert_eq!(collect_i64_ids(&mixed_res), vec![mb1_hit_name as i64]);
    }

    #[test]
    fn opt6_gdpr_rewrite_l1_no_pack_and_old_file_fallback() {
        use std::io::Cursor;
        use std::sync::Arc;

        let schema = crate::types::FormatSchema::try_new_arc(vec![
            crate::types::FormatField::new("id", crate::types::PhysicalType::Int64, false),
            crate::types::FormatField::new("name", crate::types::PhysicalType::Utf8, false),
            crate::types::FormatField::new("input", crate::types::PhysicalType::Utf8, true),
            crate::types::FormatField::new("output", crate::types::PhysicalType::Utf8, true),
        ])
        .unwrap();

        let mb_size = 64usize;
        let n = 128usize;
        let ids: Vec<i64> = (0..n as i64).collect();
        let names: Vec<String> = (0..n).map(|i| format!("gdpr_name_{i:03}")).collect();
        let name_refs: Vec<&str> = names.iter().map(String::as_str).collect();
        let mut inputs = Vec::with_capacity(n);
        let mut outputs = Vec::with_capacity(n);
        for r in 0..n {
            inputs.push(if r == 5 {
                Some("GDPR_ERASE_INLINE_SECRET".to_owned())
            } else if r == 6 {
                Some("SURVIVING_INLINE_TOKEN".to_owned())
            } else if r == 70 {
                Some(format!(
                    "{} SURVIVING_EXT_TOKEN {}",
                    "x".repeat(350),
                    "y".repeat(350)
                ))
            } else {
                Some(format!("{} normal_input_{r:03}", "z".repeat(350)))
            });
            outputs.push(Some(format!("inline_out_{r:03}")));
        }
        let batch = crate::column::DecodedBatch::try_new_all(
            Arc::clone(&schema),
            vec![
                crate::column::DecodedColumn::Flat(
                    crate::column::DecodedFlatColumn::try_new(
                        crate::column::DecodedFlat::Int64(ids),
                        None,
                    )
                    .unwrap(),
                ),
                crate::column::DecodedColumn::Flat(
                    crate::column::DecodedFlatColumn::try_new(
                        crate::column::DecodedFlat::Utf8(
                            crate::column::Utf8Buffer::try_from_slices(name_refs).unwrap(),
                        ),
                        None,
                    )
                    .unwrap(),
                ),
                opt_utf8_col(&inputs),
                opt_utf8_col(&outputs),
            ],
            n,
        )
        .unwrap();

        // 1. L1Compact with `pack_builder = None` (Branch 2 Site 5) writes and reads cleanly.
        let mut no_pack_opts =
            crate::writer::test_spans_write_options(crate::WriteProfile::L1Compact);
        no_pack_opts.mini_block_size = mb_size;
        let mut no_pack_bytes = Vec::new();
        let mut w_np = crate::writer::CetraWriter::new(
            Cursor::new(&mut no_pack_bytes),
            Arc::clone(&schema),
            no_pack_opts,
            None,
        )
        .unwrap();
        w_np.write_batch(&batch).unwrap();
        w_np.finish().unwrap();
        let r_np = crate::reader::CetraReader::open(
            Arc::new(crate::io::SliceReader::new(no_pack_bytes)),
            None,
        )
        .unwrap();
        let np_hits = r_np
            .scan(&crate::reader::ScanRequest {
                projection: Some(vec![0]),
                substrings: vec![vec![crate::reader::SubstringQuery::like(
                    "input",
                    "SURVIVING_INLINE_TOKEN",
                )]],
                ..crate::reader::ScanRequest::default()
            })
            .unwrap();
        assert_eq!(collect_i64_ids(&np_hits), vec![6]);

        // 2. Old-file fallback (no COL_FLAG_HAS_TRIGRAM_INDEX on payload cols).
        let old_pack_id = [0xC1u8; 16];
        let mut pb_old =
            crate::payload::pack::ChunkPackBuilder::new(old_pack_id, make_opt_test_pack_opts());
        let mut old_opts = crate::writer::test_spans_write_options(crate::WriteProfile::L1Compact);
        old_opts.mini_block_size = mb_size;
        old_opts.pack_id = Some(old_pack_id);
        old_opts.narrow_trigram_cols.clear();
        let mut old_statam = Vec::new();
        let mut w_old = crate::writer::CetraWriter::new(
            Cursor::new(&mut old_statam),
            Arc::clone(&schema),
            old_opts,
            Some(&mut pb_old),
        )
        .unwrap();
        w_old.write_batch(&batch).unwrap();
        w_old.finish().unwrap();
        let mut old_pack_bytes = Vec::new();
        pb_old.finish(&mut old_pack_bytes).unwrap();
        let mut old_res = crate::reader::InMemoryPackResolver::new();
        old_res
            .insert_bytes(old_pack_id, old_pack_bytes.clone())
            .unwrap();
        let r_old = crate::reader::CetraReader::open(
            Arc::new(crate::io::SliceReader::new(old_statam)),
            Some(Arc::new(old_res)),
        )
        .unwrap();
        assert_eq!(
            r_old.meta().col_dir[2].col_flags & crate::format::COL_FLAG_HAS_TRIGRAM_INDEX,
            0
        );
        let old_hit = r_old
            .scan(&crate::reader::ScanRequest {
                projection: Some(vec![0]),
                substrings: vec![vec![crate::reader::SubstringQuery::like(
                    "input",
                    "SURVIVING_INLINE_TOKEN",
                )]],
                ..crate::reader::ScanRequest::default()
            })
            .unwrap();
        assert_eq!(collect_i64_ids(&old_hit), vec![6]);

        // 3. GDPR rewrite parity on Opt-6 L1Compact file.
        let mut pb_src =
            crate::payload::pack::ChunkPackBuilder::new(old_pack_id, make_opt_test_pack_opts());
        let mut src_opts = crate::writer::test_spans_write_options(crate::WriteProfile::L1Compact);
        src_opts.mini_block_size = mb_size;
        src_opts.pack_id = Some(old_pack_id);
        let mut src_statam = Vec::new();
        let mut w_src = crate::writer::CetraWriter::new(
            Cursor::new(&mut src_statam),
            Arc::clone(&schema),
            src_opts,
            Some(&mut pb_src),
        )
        .unwrap();
        w_src.write_batch(&batch).unwrap();
        w_src.finish().unwrap();
        let mut src_pack_bytes = Vec::new();
        pb_src.finish(&mut src_pack_bytes).unwrap();

        let new_pack_id = [0xC2u8; 16];
        let new_statam_cur = Cursor::new(Vec::new());
        let new_pack_cur = Cursor::new(Vec::new());
        let (out_s, out_p, _gdpr_stats) = crate::gdpr::gdpr_rewrite_single_file_streaming(
            Arc::new(crate::io::SliceReader::new(src_statam)),
            Some((
                old_pack_id,
                Arc::new(crate::io::SliceReader::new(src_pack_bytes)),
            )),
            new_pack_id,
            new_statam_cur,
            Some(new_pack_cur),
            None,
            None,
            &mut |b| {
                let col = b.columns()[0].materialize()?;
                let crate::column::DecodedFlat::Int64(vals) = col.data() else {
                    unreachable!();
                };
                let mut erase = crate::bitmap::Bitmap::new_zeroed(vals.len());
                for (i, &id) in vals.iter().enumerate() {
                    if id == 5 {
                        let _ = erase.set(i, true);
                    }
                }
                Ok(erase)
            },
            &mut |_| Ok(()),
        )
        .unwrap();
        let rewritten_statam = out_s.into_inner();
        let rewritten_pack = out_p.unwrap().into_inner();

        let mut rw_res = crate::reader::InMemoryPackResolver::new();
        rw_res.insert_bytes(new_pack_id, rewritten_pack).unwrap();
        let s3_rw = Arc::new(
            crate::io::SimulatedS3Reader::from_bytes(
                rewritten_statam,
                crate::io::SimulatedS3Config {
                    cache_capacity_blocks: 0,
                    ..crate::io::SimulatedS3Config::default()
                },
            )
            .with_remote_hint(true),
        );
        let r_rw = crate::reader::CetraReader::open(s3_rw.clone(), Some(Arc::new(rw_res))).unwrap();
        assert_ne!(
            r_rw.meta().col_dir[2].col_flags & crate::format::COL_FLAG_HAS_TRIGRAM_INDEX,
            0
        );

        let erased_req = crate::reader::ScanRequest {
            projection: Some(vec![0]),
            substrings: vec![vec![crate::reader::SubstringQuery::like(
                "input",
                "GDPR_ERASE_INLINE_SECRET",
            )]],
            ..crate::reader::ScanRequest::default()
        };
        assert!(r_rw.scan(&erased_req).unwrap().is_empty());
        s3_rw.reset_counters();
        assert!(r_rw.scan(&erased_req).unwrap().is_empty());
        assert_eq!(
            s3_rw.counters().gets,
            0,
            "erased inline secret must NOT linger in rebuilt trigram bloom"
        );

        let surviving_inline = r_rw
            .scan(&crate::reader::ScanRequest {
                projection: Some(vec![0]),
                substrings: vec![vec![crate::reader::SubstringQuery::like(
                    "input",
                    "SURVIVING_INLINE_TOKEN",
                )]],
                ..crate::reader::ScanRequest::default()
            })
            .unwrap();
        assert_eq!(collect_i64_ids(&surviving_inline), vec![6]);

        let surviving_ext = r_rw
            .scan(&crate::reader::ScanRequest {
                projection: Some(vec![0]),
                substrings: vec![vec![crate::reader::SubstringQuery::like(
                    "input",
                    "SURVIVING_EXT_TOKEN",
                )]],
                ..crate::reader::ScanRequest::default()
            })
            .unwrap();
        assert_eq!(collect_i64_ids(&surviving_ext), vec![70]);
    }

    #[test]
    fn opt6_inline_fast_path_const_null_and_inline_missing_pack_isolation() {
        use std::io::Cursor;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        use crate::FormatError;
        use crate::bitmap::Bitmap;
        use crate::codec::{ZonePred, ZoneValue};
        use crate::format::Encoding;
        use crate::hooks::{AtomicCancelFlag, CancelFlag};

        struct MissingPackCountingResolver {
            calls: Arc<AtomicUsize>,
        }
        impl crate::reader::PackResolver for MissingPackCountingResolver {
            fn resolve(
                &self,
                pack_id: [u8; 16],
            ) -> Result<Arc<crate::payload::pack::ChunkPackReader>, FormatError> {
                self.calls.fetch_add(1, Ordering::Relaxed);
                Err(FormatError::MissingPack { pack_id })
            }
        }

        let schema = crate::types::FormatSchema::try_new_arc(vec![
            crate::types::FormatField::new("id", crate::types::PhysicalType::Int64, false),
            crate::types::FormatField::new("input", crate::types::PhysicalType::Utf8, true),
            crate::types::FormatField::new("output", crate::types::PhysicalType::Utf8, true),
        ])
        .unwrap();

        // 2 RGs of 4 rows each (2 MBs of 2 rows each):
        //  - RG 0 (ids 0..4): `input` has external `.ctpk` chunks, `output` is inline.
        //  - RG 1 (ids 4..8): `input` is all-null (`ConstNull`), `output` is inline (`"match_me"` at id=5).
        let n = 8usize;
        let ids: Vec<i64> = (0..n as i64).collect();
        let inputs: Vec<Option<String>> = (0..n)
            .map(|r| {
                if r < 4 {
                    Some(format!("{} rg0_chunk_{r}", "x".repeat(350)))
                } else {
                    None
                }
            })
            .collect();
        let outputs: Vec<Option<String>> = (0..n)
            .map(|r| {
                if r == 5 {
                    Some("match_me".to_owned())
                } else {
                    Some(format!("inline_out_{r}"))
                }
            })
            .collect();

        let batch = crate::column::DecodedBatch::try_new_all(
            Arc::clone(&schema),
            vec![
                crate::column::DecodedColumn::Flat(
                    crate::column::DecodedFlatColumn::try_new(
                        crate::column::DecodedFlat::Int64(ids),
                        None,
                    )
                    .unwrap(),
                ),
                opt_utf8_col(&inputs),
                opt_utf8_col(&outputs),
            ],
            n,
        )
        .unwrap();

        let pack_id = [0xD7u8; 16];
        let mut pb =
            crate::payload::pack::ChunkPackBuilder::new(pack_id, make_opt_test_pack_opts());
        let mut opts = crate::writer::test_spans_write_options(crate::WriteProfile::L1Compact);
        opts.row_group_size = 4;
        opts.mini_block_size = 2;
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
        let mut pack_bytes = Vec::new();
        pb.finish(&mut pack_bytes).unwrap();

        let resolve_calls = Arc::new(AtomicUsize::new(0));
        let reader = Arc::new(
            crate::reader::CetraReader::open(
                Arc::new(crate::io::SliceReader::new(statam_bytes)),
                Some(Arc::new(MissingPackCountingResolver {
                    calls: Arc::clone(&resolve_calls),
                })),
            )
            .unwrap(),
        );
        assert_eq!(reader.meta().rg_dir.len(), 2);
        assert_eq!(reader.meta().schema_meta.pack_ids, vec![pack_id]);
        for blk in reader.meta().rg_blocks(1, 1) {
            assert_eq!(blk.encoding, Encoding::ConstNull);
        }
        for blk in reader.meta().rg_blocks(2, 1) {
            assert_eq!(blk.encoding, Encoding::PayloadRefs);
        }

        let req_or = crate::reader::ScanRequest {
            projection: Some(vec![0]),
            predicates: vec![crate::reader::Predicate::new(
                "id",
                ZonePred::Eq(ZoneValue::I64(5)),
            )],
            substrings: vec![vec![
                crate::reader::SubstringQuery::like("input", "aaa"),
                crate::reader::SubstringQuery::like("output", "match_me"),
            ]],
            limit: Some(10),
            ..crate::reader::ScanRequest::default()
        };
        let res_scan = reader.scan(&req_or).unwrap();
        assert_eq!(collect_i64_ids(&res_scan), vec![5]);

        let mut iter = reader
            .scan_iter(crate::reader::ScanRequest {
                limit: None,
                ..req_or
            })
            .unwrap();
        let mut iter_batches = Vec::new();
        while let Some(b) = iter.next_batch(None, None).unwrap() {
            iter_batches.push(b);
        }
        assert_eq!(collect_i64_ids(&iter_batches), vec![5]);

        // Also cover `eval_phase1_mbs_batched_payload` (2 surviving MBs in RG 1, `limit: None`).
        let res_batched = reader
            .scan(&crate::reader::ScanRequest {
                projection: Some(vec![0]),
                predicates: vec![crate::reader::Predicate::new(
                    "id",
                    ZonePred::Ge(ZoneValue::I64(4)),
                )],
                substrings: vec![vec![
                    crate::reader::SubstringQuery::like("input", "aaa"),
                    crate::reader::SubstringQuery::like("output", "match_me"),
                ]],
                read_threads: 2,
                ..crate::reader::ScanRequest::default()
            })
            .unwrap();
        assert_eq!(collect_i64_ids(&res_batched), vec![5]);

        // Pure `ConstNull` payload column must never invoke `resolve_pack`.
        resolve_calls.store(0, Ordering::Relaxed);
        let res_null_only = reader
            .scan(&crate::reader::ScanRequest {
                projection: Some(vec![0]),
                predicates: vec![crate::reader::Predicate::new(
                    "id",
                    ZonePred::Eq(ZoneValue::I64(5)),
                )],
                substrings: vec![vec![crate::reader::SubstringQuery::like("input", "aaa")]],
                limit: Some(10),
                ..crate::reader::ScanRequest::default()
            })
            .unwrap();
        assert!(res_null_only.is_empty());
        assert_eq!(
            resolve_calls.load(Ordering::Relaxed),
            0,
            "ConstNull payload column must not call resolve_pack"
        );

        // Active RG 0 external-chunk row must still surface `FormatError::MissingPack`.
        let err = reader
            .scan(&crate::reader::ScanRequest {
                projection: Some(vec![0]),
                predicates: vec![crate::reader::Predicate::new(
                    "id",
                    ZonePred::Eq(ZoneValue::I64(0)),
                )],
                substrings: vec![vec![crate::reader::SubstringQuery::like(
                    "input",
                    "rg0_chunk",
                )]],
                ..crate::reader::ScanRequest::default()
            })
            .unwrap_err();
        assert!(matches!(err, FormatError::MissingPack { pack_id: pid } if pid == pack_id));

        // Cooperative cancellation in `eval_inline_fast_path_blocks` (sequential & parallel).
        let cancel_flag = Arc::new(AtomicCancelFlag::new());
        cancel_flag.cancel();
        let cancel: Arc<dyn CancelFlag> = cancel_flag;
        let rg1_out_blks = reader.meta().rg_blocks(2, 1);
        let dummy_reader = super::BlockCacheReader::Slice {
            base_offset: 0,
            bytes: bytes::Bytes::new(),
        };
        for threads in [1usize, 2usize] {
            let tasks = vec![
                (0, 2, 0, 2, rg1_out_blks[0], Bitmap::new_ones(2)),
                (1, 2, 1, 2, rg1_out_blks[1], Bitmap::new_ones(2)),
            ];
            let err = reader
                .eval_inline_fast_path_blocks(
                    1,
                    b"match_me",
                    false,
                    &[0],
                    &[false],
                    &dummy_reader,
                    threads,
                    tasks,
                    Some(&cancel),
                )
                .err()
                .expect("cancelled inline fast path must error");
            assert!(
                matches!(err, FormatError::Cancelled),
                "threads={threads} expected Cancelled, got {err:?}"
            );
        }
    }

    #[test]
    fn cr01_accelerated_search_matches_full_scan_parity() {
        use std::collections::HashMap;
        use std::io::Cursor;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        use crate::column::{DecodedBatch, DecodedColumn, DecodedFlat, DecodedFlatColumn};
        use crate::types::{FormatField, FormatSchema, PhysicalType};
        use bytes::Bytes;

        use crate::{FormatError, PayloadRefRow};

        struct StatamRangeTrackingReader {
            data: Bytes,
            payload_ref_ranges: Vec<(u64, u64)>,
            payload_ref_reads: AtomicUsize,
        }

        impl crate::io::RangeReader for StatamRangeTrackingReader {
            fn file_len(&self) -> u64 {
                self.data.len() as u64
            }
            fn is_remote(&self) -> bool {
                false
            }
            fn read_range(&self, range: std::ops::Range<u64>) -> Result<Bytes, FormatError> {
                for &(ps, pe) in &self.payload_ref_ranges {
                    if range.start < pe && range.end > ps {
                        self.payload_ref_reads.fetch_add(1, Ordering::Relaxed);
                    }
                }
                Ok(self.data.slice(range.start as usize..range.end as usize))
            }
            fn read_ranges(
                &self,
                ranges: &[std::ops::Range<u64>],
            ) -> Result<Vec<Bytes>, FormatError> {
                let mut out = Vec::with_capacity(ranges.len());
                for r in ranges {
                    out.push(self.read_range(r.clone())?);
                }
                Ok(out)
            }
        }

        let schema = Arc::new(
            FormatSchema::try_new(vec![
                FormatField::new("id", PhysicalType::Int64, false),
                FormatField::new("input", PhysicalType::Utf8, true),
                FormatField::new("output", PhysicalType::Utf8, true),
            ])
            .unwrap(),
        );

        let n = 400usize;
        let ids: Vec<i64> = (0..n as i64).collect();
        let mut inputs: Vec<Option<String>> = Vec::with_capacity(n);
        let mut outputs: Vec<Option<String>> = Vec::with_capacity(n);

        // Long >64B phrase, boundary-spanning phrase, Unicode ILIKE, short <6B, and inline mix.
        let long_single =
            "long_single_chunk_phrase_alpha_0123456789_ABCDEFGHIJKLMNOPQRSTUVWXYZ_end_77b";
        let long_boundary =
            "long_boundary_crossing_phrase_beta_9876543210_ZYXWVUTSRQPONMLKJIHGFEDCBA_end";

        for i in 0..n {
            let pad = "filler_text_without_needles_".repeat(15); // ~420 B (> INLINE_PAYLOAD_THRESHOLD)
            let inp = match i {
                5 => Some(format!("{pad} needle_short_hit {pad}")),
                12 => Some(format!("{pad} Programación en Rust {pad}")),
                19 => Some(format!("{pad} Привет мир {pad}")),
                27 => Some(format!("{pad} 人工智能模型 {pad}")),
                33 => Some(format!("{pad} qzx {pad}")), // short <6B needle
                45 => Some(format!("{pad} {long_single} {pad}")),
                // Multi-chunk row (>64 KiB) with boundary-spanning 20B needle and >64B boundary needle:
                60 => {
                    let big_a = "chunk_left_padding_0123456789_".repeat(320); // ~9.6 KiB
                    let big_b = "chunk_right_padding_abcdefghi_".repeat(320);
                    Some(format!("{big_a}BOUNDARY_CROSS_HIT{big_b}"))
                }
                72 => {
                    let big_a = "chunk_long_left_pad_0123456789_".repeat(320);
                    let big_b = "chunk_long_right_pad_abcdefghi_".repeat(320);
                    Some(format!("{big_a}{long_boundary}{big_b}"))
                }
                88 => Some("inline_tiny_hit".to_owned()), // <= 256 B inline row
                _ => {
                    if i % 40 == 0 {
                        None
                    } else {
                        Some(format!("row_{i:04}_{pad}"))
                    }
                }
            };
            let outp = match i {
                105 => Some(format!("{pad} needle_short_hit {pad}")),
                115 => Some(format!("{pad} PROGRAMACIÓN_OUT {pad}")),
                130 => Some("inline_out_hit".to_owned()),
                _ => Some(format!("out_{i:04}_{pad}")),
            };
            inputs.push(inp);
            outputs.push(outp);
        }

        let batch = DecodedBatch::try_new_all(
            Arc::clone(&schema),
            vec![
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(DecodedFlat::Int64(ids), None).unwrap(),
                ),
                opt_utf8_col(&inputs),
                opt_utf8_col(&outputs),
            ],
            n,
        )
        .unwrap();

        let pack_id = [0xC1u8; 16];
        let mut pack_opts = make_opt_test_pack_opts();
        pack_opts.target_frame_raw_bytes = 8 * 1024;
        pack_opts.posting_granularity = crate::payload::posting::PackPostingGranularity::Chunk;
        let mut pb = crate::payload::pack::ChunkPackBuilder::new(pack_id, pack_opts);
        let mut opts = crate::writer::test_spans_write_options(crate::WriteProfile::L1Compact);
        opts.row_group_size = 512;
        opts.mini_block_size = 64; // multiple MBs (>= 2 surviving MBs in RG 0)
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
        let mut pack_bytes = Vec::new();
        pb.finish(&mut pack_bytes).unwrap();

        let mut resolver = crate::reader::InMemoryPackResolver::new();
        resolver.insert_bytes(pack_id, pack_bytes.clone()).unwrap();
        let resolver = Arc::new(resolver);

        let base_reader = crate::reader::CetraReader::open(
            Arc::new(crate::io::SliceReader::new(statam_bytes.clone())),
            Some(Arc::clone(&resolver) as Arc<dyn crate::reader::PackResolver>),
        )
        .unwrap();
        assert!(base_reader.meta().has_chunk_row_index(1));
        assert!(base_reader.meta().has_chunk_row_index(2));

        // Collect all PayloadRef block byte ranges for input (col 1) and output (col 2).
        let mut payload_ref_ranges = Vec::new();
        for cidx in [1usize, 2usize] {
            for blk in base_reader.meta().rg_blocks(cidx, 0) {
                if blk.stored_len > 0 {
                    let end = blk.offset
                        + crate::format::BLOCK_FRAME_HEADER_LEN as u64
                        + u64::from(blk.stored_len);
                    payload_ref_ranges.push((blk.offset, end));
                }
            }
        }

        let tracking_rr = Arc::new(StatamRangeTrackingReader {
            data: Bytes::from(statam_bytes.clone()),
            payload_ref_ranges,
            payload_ref_reads: AtomicUsize::new(0),
        });
        let reader = Arc::new(
            crate::reader::CetraReader::open(
                Arc::clone(&tracking_rr) as Arc<dyn crate::io::RangeReader>,
                Some(Arc::clone(&resolver) as Arc<dyn crate::reader::PackResolver>),
            )
            .unwrap(),
        );

        let expected_ids = |clauses: &[Vec<(usize, &str, bool)>]| -> Vec<i64> {
            let mut out = Vec::new();
            for i in 0..n {
                let matches_all = clauses.iter().all(|clause| {
                    clause.iter().any(|&(col_idx, needle, ci)| {
                        let hay_opt = if col_idx == 1 {
                            &inputs[i]
                        } else {
                            &outputs[i]
                        };
                        let Some(hay) = hay_opt.as_deref() else {
                            return false;
                        };
                        let mut m = NeedleMatcher::new(needle.as_bytes(), ci);
                        m.matches(hay.as_bytes())
                    })
                });
                if matches_all {
                    out.push(i as i64);
                }
            }
            out
        };

        let check_parity = |clauses: Vec<Vec<(usize, &str, bool)>>, label: &str| {
            let subs: Vec<Vec<crate::reader::SubstringQuery>> = clauses
                .iter()
                .map(|cl| {
                    cl.iter()
                        .map(|&(c, pat, ci)| {
                            let name = if c == 1 { "input" } else { "output" };
                            if ci {
                                crate::reader::SubstringQuery::ilike(name, pat)
                            } else {
                                crate::reader::SubstringQuery::like(name, pat)
                            }
                        })
                        .collect()
                })
                .collect();
            let exp = expected_ids(&clauses);

            // 1. CR01 unprojected scan
            let req = crate::reader::ScanRequest {
                projection: Some(vec![0]),
                substrings: subs.clone(),
                read_threads: 2,
                ..crate::reader::ScanRequest::default()
            };
            let got_scan = collect_i64_ids(&reader.scan(&req).unwrap());
            assert_eq!(got_scan, exp, "scan parity mismatch for {label}");

            // 2. CR01 unprojected scan_iter
            let mut iter = Arc::clone(&reader).scan_iter(req).unwrap();
            let mut iter_batches = Vec::new();
            while let Some(b) = iter.next_batch(None, None).unwrap() {
                iter_batches.push(b);
            }
            assert_eq!(
                collect_i64_ids(&iter_batches),
                exp,
                "scan_iter parity mismatch for {label}"
            );

            // 3. Projected full-scan reference parity
            let req_proj = crate::reader::ScanRequest {
                projection: Some(vec![0, 1]),
                substrings: subs,
                read_threads: 2,
                ..crate::reader::ScanRequest::default()
            };
            let got_proj = collect_i64_ids(&reader.scan(&req_proj).unwrap());
            assert_eq!(got_proj, exp, "projected parity mismatch for {label}");
        };

        // Selective non-inline hit MUST read ZERO PayloadRefs blocks!
        tracking_rr.payload_ref_reads.store(0, Ordering::Relaxed);
        let req_sel = crate::reader::ScanRequest {
            projection: Some(vec![0]),
            substrings: vec![vec![crate::reader::SubstringQuery::like(
                "input",
                "needle_short_hit",
            )]],
            ..crate::reader::ScanRequest::default()
        };
        assert_eq!(collect_i64_ids(&reader.scan(&req_sel).unwrap()), vec![5]);
        assert_eq!(
            tracking_rr.payload_ref_reads.load(Ordering::Relaxed),
            0,
            "selective non-inline CR01 hit must read 0 PayloadRefs blocks"
        );
        let mut iter_sel = Arc::clone(&reader).scan_iter(req_sel).unwrap();
        let mut iter_sel_batches = Vec::new();
        while let Some(b) = iter_sel.next_batch(None, None).unwrap() {
            iter_sel_batches.push(b);
        }
        assert_eq!(collect_i64_ids(&iter_sel_batches), vec![5]);
        assert_eq!(
            tracking_rr.payload_ref_reads.load(Ordering::Relaxed),
            0,
            "selective non-inline CR01 scan_iter hit must read 0 PayloadRefs blocks"
        );

        // Full parity matrix:
        check_parity(vec![vec![(1, "needle_short_hit", false)]], "short like");
        check_parity(vec![vec![(1, "NEEDLE_SHORT_HIT", true)]], "short ilike");
        check_parity(vec![vec![(1, "qzx", false)]], "short <6B fallback");
        check_parity(vec![vec![(1, "programación", true)]], "unicode es ilike");
        check_parity(vec![vec![(1, "привет", true)]], "unicode cyrillic ilike");
        check_parity(vec![vec![(1, "人工智能", false)]], "unicode cjk like");
        check_parity(
            vec![vec![(1, "BOUNDARY_CROSS_HIT", false)]],
            "short boundary",
        );
        check_parity(vec![vec![(1, long_single, false)]], "long >64B single");
        check_parity(vec![vec![(1, long_boundary, false)]], "long >64B boundary");
        check_parity(
            vec![vec![(1, "inline_tiny_hit", false)]],
            "inline mixed hit",
        );
        check_parity(
            vec![vec![
                (1, "programación", true),
                (2, "programación_out", true),
            ]],
            "OR across two columns",
        );
        check_parity(
            vec![vec![(1, "ABSENT_CR01_MISS_XYZ", false)]],
            "absent miss",
        );

        // Verify EdgeTable sieve eliminates single-chunk / interior-only noise to
        // `Cr01BoundaryPlan::Skip` with ZERO `PayloadRefs` block reads!
        {
            let pack_id_sieve = [0xC3u8; 16];
            let mut sieve_pack_opts = make_opt_test_pack_opts();
            sieve_pack_opts.target_frame_raw_bytes = 4 * 1024;
            let mut pb_sieve =
                crate::payload::pack::ChunkPackBuilder::new(pack_id_sieve, sieve_pack_opts);
            pb_sieve.enable_boundary_tracking();
            let n_sieve = 160usize;
            let mut s_rows: Vec<Option<String>> = Vec::with_capacity(n_sieve);
            let mut s_refs: Vec<PayloadRefRow> = Vec::with_capacity(n_sieve);
            for i in 0..n_sieve {
                let txt = if i == 0 {
                    format!("{}siev_q_vel_q_lft_q_t_si", "pad_l_".repeat(50))
                } else if i == 1 {
                    format!("{}xeve_q_elf_q_ft_", "pad_m_".repeat(50))
                } else if i < 60 {
                    format!("{}sievelft_{i:04}{}", "s1_".repeat(45), "z".repeat(40))
                } else if i < 120 {
                    format!("{}sievergt_{i:04}{}", "s2_".repeat(45), "w".repeat(40))
                } else {
                    format!("{}neutral_{i:04}{}", "s3_".repeat(45), "n".repeat(40))
                };
                if i == 0 {
                    let c0 = pb_sieve.intern_chunk(txt.as_bytes()).unwrap();
                    let t1 = format!(
                        "start_pad_{}_sievergt_{}",
                        "y".repeat(80),
                        "pad_r_".repeat(50)
                    );
                    let c1 = pb_sieve.intern_chunk(t1.as_bytes()).unwrap();
                    pb_sieve.mark_boundary_chunks(&[c0, c1]);
                    s_refs.push(PayloadRefRow::Chunks(vec![(0, c0), (0, c1)]));
                } else if i == 1 {
                    let c2 = pb_sieve.intern_chunk(txt.as_bytes()).unwrap();
                    let t3 = format!(
                        "start_pad_{}_sievergt_{}",
                        "y".repeat(80),
                        "pad_r_".repeat(50)
                    );
                    let c3 = pb_sieve.intern_chunk(t3.as_bytes()).unwrap();
                    pb_sieve.mark_boundary_chunks(&[c2, c3]);
                    s_refs.push(PayloadRefRow::Chunks(vec![(0, c2), (0, c3)]));
                } else {
                    let c = pb_sieve.intern_chunk(txt.as_bytes()).unwrap();
                    s_refs.push(PayloadRefRow::Chunks(vec![(0, c)]));
                }
                s_rows.push(Some(txt));
            }
            let mut pb_sieve_bytes = Vec::new();
            pb_sieve.finish(&mut pb_sieve_bytes).unwrap();

            let mut res_sieve = crate::reader::InMemoryPackResolver::new();
            res_sieve
                .insert_bytes(pack_id_sieve, pb_sieve_bytes)
                .unwrap();
            let res_sieve = Arc::new(res_sieve);

            let schema_s = Arc::new(
                FormatSchema::try_new(vec![
                    FormatField::new("id", PhysicalType::Int64, false),
                    FormatField::new("input", PhysicalType::Utf8, true),
                ])
                .unwrap(),
            );
            let mut opts_s =
                crate::writer::test_spans_write_options(crate::WriteProfile::L1Compact);
            opts_s.mini_block_size = 32;
            opts_s.pack_id = Some(pack_id_sieve);
            let mut statam_s = Vec::new();
            let mut ws = crate::writer::CetraWriter::new_with_owned_pack(
                Cursor::new(&mut statam_s),
                Arc::clone(&schema_s),
                opts_s,
                None::<crate::payload::pack::ChunkPackBuilder>,
            )
            .unwrap();
            ws.set_pack_ids(vec![pack_id_sieve]);
            let s_batch = DecodedBatch::try_new_all(
                Arc::clone(&schema_s),
                vec![
                    DecodedColumn::Flat(
                        DecodedFlatColumn::try_new(
                            DecodedFlat::Int64((0..n_sieve as i64).collect()),
                            None,
                        )
                        .unwrap(),
                    ),
                    opt_utf8_col(&s_rows),
                ],
                n_sieve,
            )
            .unwrap();
            let mut refs_map = HashMap::new();
            refs_map.insert(1usize, s_refs);
            ws.write_batch_with_prechunked_refs(&s_batch, &refs_map, None)
                .unwrap();
            ws.finish().unwrap();

            let base_s = crate::reader::CetraReader::open(
                Arc::new(crate::io::SliceReader::new(statam_s.clone())),
                Some(Arc::clone(&res_sieve) as Arc<dyn crate::reader::PackResolver>),
            )
            .unwrap();
            let sieve_ranges: Vec<(u64, u64)> = base_s
                .meta()
                .rg_blocks(1, 0)
                .iter()
                .filter(|b| b.stored_len > 0)
                .map(|b| {
                    (
                        b.offset,
                        b.offset
                            + crate::format::BLOCK_FRAME_HEADER_LEN as u64
                            + u64::from(b.stored_len),
                    )
                })
                .collect();
            let track_s = Arc::new(StatamRangeTrackingReader {
                data: Bytes::from(statam_s),
                payload_ref_ranges: sieve_ranges,
                payload_ref_reads: AtomicUsize::new(0),
            });
            let reader_s = crate::reader::CetraReader::open(
                Arc::clone(&track_s) as Arc<dyn crate::io::RangeReader>,
                Some(Arc::clone(&res_sieve) as Arc<dyn crate::reader::PackResolver>),
            )
            .unwrap();
            let pack_s = reader_s.resolve_pack(pack_id_sieve).unwrap();
            assert!(
                !crate::payload::search::pack_rejects_boundary_pigeonhole(
                    pack_s
                        .trigram_section_cached()
                        .unwrap()
                        .edge_blooms
                        .as_ref(),
                    b"sievelft_sievergt",
                    false,
                ),
                "EdgeBloom must not reject so prepare_cr01_pack_plan reaches sieve_boundary_filter_with_edge_table"
            );
            let plan_s =
                super::prepare_cr01_pack_plan(&pack_s, b"sievelft_sievergt", false, 1, None)
                    .unwrap()
                    .expect("plan must be Some");
            assert!(
                matches!(
                    plan_s,
                    super::Cr01PackPlan::Short {
                        ref matched_cids,
                        boundary: super::Cr01BoundaryPlan::Skip,
                    } if matched_cids.is_empty()
                ),
                "expected Cr01BoundaryPlan::Skip after EdgeTable sieve"
            );
            track_s.payload_ref_reads.store(0, Ordering::Relaxed);
            let hits_s = collect_i64_ids(
                &reader_s
                    .scan(&crate::reader::ScanRequest {
                        projection: Some(vec![0]),
                        substrings: vec![vec![crate::reader::SubstringQuery::like(
                            "input",
                            "sievelft_sievergt",
                        )]],
                        read_threads: 2,
                        ..crate::reader::ScanRequest::default()
                    })
                    .unwrap(),
            );
            assert!(hits_s.is_empty());
            assert_eq!(
                track_s.payload_ref_reads.load(Ordering::Relaxed),
                0,
                "sieved Cr01BoundaryPlan::Skip must perform 0 PayloadRefs reads"
            );
        }

        // Verify repack_l1_cetra_preserving_packs preserves exact results & CR01!
        let mut repacked_bytes = Vec::new();
        crate::repack_l1_cetra_preserving_packs(
            Arc::new(crate::io::SliceReader::new(statam_bytes)),
            Cursor::new(&mut repacked_bytes),
            2,
        )
        .unwrap();
        let repacked_reader = crate::reader::CetraReader::open(
            Arc::new(crate::io::SliceReader::new(repacked_bytes)),
            Some(Arc::clone(&resolver) as Arc<dyn crate::reader::PackResolver>),
        )
        .unwrap();
        assert!(repacked_reader.meta().has_chunk_row_index(1));
        assert_eq!(
            collect_i64_ids(
                &repacked_reader
                    .scan(&crate::reader::ScanRequest {
                        projection: Some(vec![0]),
                        substrings: vec![vec![crate::reader::SubstringQuery::like(
                            "input",
                            long_boundary,
                        )]],
                        ..crate::reader::ScanRequest::default()
                    })
                    .unwrap()
            ),
            vec![72]
        );

        // Verify unindexed_frames fallback parity: build a pack with a raw bypass frame (unindexed).
        let pack_id_unidx = [0xC2u8; 16];
        let mut pb_unidx =
            crate::payload::pack::ChunkPackBuilder::new(pack_id_unidx, make_opt_test_pack_opts());
        let unidx_chunk_str = format!(
            "{} unindexed_bypass_needle {}",
            "pad_u_".repeat(50),
            "pad_u_".repeat(50)
        );
        let unidx_cid = pb_unidx
            .append_raw_bypass_with_edge(unidx_chunk_str.as_bytes(), false)
            .unwrap();
        let indexed_chunk_str = format!(
            "{} indexed_normal_hit {}",
            "pad_i_".repeat(50),
            "pad_i_".repeat(50)
        );
        let idx_cid = pb_unidx.intern_chunk(indexed_chunk_str.as_bytes()).unwrap();
        let mut pb_unidx_bytes = Vec::new();
        pb_unidx.finish(&mut pb_unidx_bytes).unwrap();

        let mut res_unidx = crate::reader::InMemoryPackResolver::new();
        res_unidx
            .insert_bytes(pack_id_unidx, pb_unidx_bytes)
            .unwrap();
        let res_unidx = Arc::new(res_unidx);

        let schema_u = Arc::new(
            FormatSchema::try_new(vec![
                FormatField::new("id", PhysicalType::Int64, false),
                FormatField::new("input", PhysicalType::Utf8, true),
            ])
            .unwrap(),
        );
        let mut opts_u = crate::writer::test_spans_write_options(crate::WriteProfile::L1Compact);
        opts_u.mini_block_size = 4;
        opts_u.pack_id = Some(pack_id_unidx);
        let mut statam_u = Vec::new();
        let mut wu = crate::writer::CetraWriter::new_with_owned_pack(
            Cursor::new(&mut statam_u),
            Arc::clone(&schema_u),
            opts_u,
            None::<crate::payload::pack::ChunkPackBuilder>,
        )
        .unwrap();
        wu.set_pack_ids(vec![pack_id_unidx]);
        let u_batch = DecodedBatch::try_new_all(
            Arc::clone(&schema_u),
            vec![
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(DecodedFlat::Int64((0..8).collect()), None).unwrap(),
                ),
                opt_utf8_col(&vec![Some("dummy".to_owned()); 8]),
            ],
            8,
        )
        .unwrap();
        let mut refs_u = HashMap::new();
        refs_u.insert(
            1usize,
            vec![
                PayloadRefRow::Chunks(vec![(0, idx_cid)]),
                PayloadRefRow::Chunks(vec![(0, unidx_cid)]),
                PayloadRefRow::Chunks(vec![(0, idx_cid)]),
                PayloadRefRow::Chunks(vec![(0, idx_cid)]),
                PayloadRefRow::Chunks(vec![(0, idx_cid)]),
                PayloadRefRow::Chunks(vec![(0, idx_cid)]),
                PayloadRefRow::Chunks(vec![(0, idx_cid)]),
                PayloadRefRow::Chunks(vec![(0, idx_cid)]),
            ],
        );
        wu.write_batch_with_prechunked_refs(&u_batch, &refs_u, None)
            .unwrap();
        wu.finish().unwrap();

        let ru = crate::reader::CetraReader::open(
            Arc::new(crate::io::SliceReader::new(statam_u)),
            Some(res_unidx),
        )
        .unwrap();
        let got_unidx = collect_i64_ids(
            &ru.scan(&crate::reader::ScanRequest {
                projection: Some(vec![0]),
                substrings: vec![vec![crate::reader::SubstringQuery::like(
                    "input",
                    "unindexed_bypass_needle",
                )]],
                ..crate::reader::ScanRequest::default()
            })
            .unwrap(),
        );
        assert_eq!(got_unidx, vec![1]);
    }

    #[test]
    fn cr01_multi_rg_and_ilike_fallback_and_missing_pack_isolation() {
        use std::io::Cursor;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        use crate::column::{DecodedBatch, DecodedColumn, DecodedFlat, DecodedFlatColumn};
        use crate::types::{FormatField, FormatSchema, PhysicalType};

        use crate::FormatError;
        use crate::codec::{ZonePred, ZoneValue};
        use crate::format::Encoding;

        let schema = Arc::new(
            FormatSchema::try_new(vec![
                FormatField::new("id", PhysicalType::Int64, false),
                FormatField::new("input", PhysicalType::Utf8, true),
            ])
            .unwrap(),
        );

        // 1. Multi-RG streaming multi-batch write (`row_group_size = 64`, `mini_block_size = 16`,
        //    210 rows written across 3 streaming batches -> 4 RGs with `rg_first_row` = 0, 64, 128, 192).
        let n = 210usize;
        let pad = "multi_rg_filler_without_hits_".repeat(14); // > INLINE_PAYLOAD_THRESHOLD
        let mut inputs: Vec<Option<String>> = Vec::with_capacity(n);
        for i in 0..n {
            let s = match i {
                // RG 0 (0..64): CR01 hit + short <6B hit, CR01 hit only, short hit only
                7 => Some(format!("{pad} CR01_ALPHA_MATCH qzx {pad}")),
                20 => Some(format!("{pad} CR01_ALPHA_MATCH {pad}")),
                35 => Some(format!("{pad} QZX {pad}")),
                // RG 1 (rg_first_row = 64): CR01 hit + short hit, CR01 hit only
                70 => Some(format!("{pad} cr01_alpha_match QzX {pad}")),
                95 => Some(format!("{pad} cr01_alpha_match {pad}")),
                // RG 2 (rg_first_row = 128): inline CR01+short hit and external CR01 hit
                133 => Some("inline cr01_alpha_match qzx".to_owned()),
                160 => Some(format!("{pad} CR01_ALPHA_MATCH {pad}")),
                // RG 3 (rg_first_row = 192): CR01 hit + short hit
                200 => Some(format!("{pad} Cr01_AlPhA_MaTcH qZx {pad}")),
                _ => {
                    if i % 30 == 0 {
                        None
                    } else {
                        Some(format!("row_{i:04}_{pad}"))
                    }
                }
            };
            inputs.push(s);
        }

        let pack_id = [0xC3u8; 16];
        let mut pb =
            crate::payload::pack::ChunkPackBuilder::new(pack_id, make_opt_test_pack_opts());
        let mut opts = crate::writer::test_spans_write_options(crate::WriteProfile::L1Compact);
        opts.row_group_size = 64;
        opts.mini_block_size = 16;
        opts.pack_id = Some(pack_id);

        let mut statam_bytes = Vec::new();
        let mut w = crate::writer::CetraWriter::new(
            Cursor::new(&mut statam_bytes),
            Arc::clone(&schema),
            opts,
            Some(&mut pb),
        )
        .unwrap();
        for &(start, end) in &[(0usize, 50usize), (50, 140), (140, n)] {
            let sub_ids: Vec<i64> = (start as i64..end as i64).collect();
            let sub_inputs = &inputs[start..end];
            let batch = DecodedBatch::try_new_all(
                Arc::clone(&schema),
                vec![
                    DecodedColumn::Flat(
                        DecodedFlatColumn::try_new(DecodedFlat::Int64(sub_ids), None).unwrap(),
                    ),
                    opt_utf8_col(sub_inputs),
                ],
                end - start,
            )
            .unwrap();
            w.write_batch(&batch).unwrap();
        }
        w.finish().unwrap();
        let mut pack_bytes = Vec::new();
        pb.finish(&mut pack_bytes).unwrap();

        let mut resolver = crate::reader::InMemoryPackResolver::new();
        resolver.insert_bytes(pack_id, pack_bytes).unwrap();
        let resolver = Arc::new(resolver);

        let multi_rg_reader = Arc::new(
            crate::reader::CetraReader::open(
                Arc::new(crate::io::SliceReader::new(statam_bytes.clone())),
                Some(Arc::clone(&resolver) as Arc<dyn crate::reader::PackResolver>),
            )
            .unwrap(),
        );
        assert_eq!(multi_rg_reader.meta().rg_dir.len(), 4);
        assert_eq!(multi_rg_reader.meta().rg_dir[0].first_row, 0);
        assert!(multi_rg_reader.meta().rg_dir[1].first_row > 0);
        assert!(
            multi_rg_reader.meta().rg_dir[2].first_row > multi_rg_reader.meta().rg_dir[1].first_row
        );
        assert!(
            multi_rg_reader.meta().rg_dir[3].first_row > multi_rg_reader.meta().rg_dir[2].first_row
        );
        assert!(multi_rg_reader.meta().has_chunk_row_index(1));

        let check_multi_rg = |reader: &Arc<crate::reader::CetraReader>, tag: &str| {
            // Single CR01 ILIKE across all 4 RGs.
            let exp_alpha = vec![7i64, 20, 70, 95, 133, 160, 200];
            let req_alpha = crate::reader::ScanRequest {
                projection: Some(vec![0]),
                substrings: vec![vec![crate::reader::SubstringQuery::ilike(
                    "input",
                    "cr01_alpha_match",
                )]],
                read_threads: 2,
                ..crate::reader::ScanRequest::default()
            };
            assert_eq!(
                collect_i64_ids(&reader.scan(&req_alpha).unwrap()),
                exp_alpha,
                "{tag} CR01 scan parity"
            );
            let mut it = Arc::clone(reader).scan_iter(req_alpha.clone()).unwrap();
            let mut it_batches = Vec::new();
            while let Some(b) = it.next_batch(None, None).unwrap() {
                it_batches.push(b);
            }
            assert_eq!(
                collect_i64_ids(&it_batches),
                exp_alpha,
                "{tag} CR01 scan_iter parity"
            );
            assert_eq!(
                collect_i64_ids(
                    &reader
                        .scan(&crate::reader::ScanRequest {
                            projection: Some(vec![0, 1]),
                            ..req_alpha
                        })
                        .unwrap()
                ),
                exp_alpha,
                "{tag} CR01 projected parity"
            );

            // AND of two ILIKE clauses on the same deferred column:
            // clause 1 uses CR01 (`>= 6 B`), clause 2 falls back (`< 6 B`).
            let exp_and = vec![7i64, 70, 133, 200];
            for (clauses, label) in [
                (
                    vec![
                        vec![crate::reader::SubstringQuery::ilike(
                            "input",
                            "cr01_alpha_match",
                        )],
                        vec![crate::reader::SubstringQuery::ilike("input", "qzx")],
                    ],
                    "CR01 then <6B fallback",
                ),
                (
                    vec![
                        vec![crate::reader::SubstringQuery::ilike("input", "qzx")],
                        vec![crate::reader::SubstringQuery::ilike(
                            "input",
                            "cr01_alpha_match",
                        )],
                    ],
                    "<6B fallback then CR01",
                ),
            ] {
                let req_and = crate::reader::ScanRequest {
                    projection: Some(vec![0]),
                    substrings: clauses,
                    read_threads: 2,
                    ..crate::reader::ScanRequest::default()
                };
                assert_eq!(
                    collect_i64_ids(&reader.scan(&req_and).unwrap()),
                    exp_and,
                    "{tag} {label} scan parity"
                );
                let mut it = Arc::clone(reader).scan_iter(req_and.clone()).unwrap();
                let mut it_batches = Vec::new();
                while let Some(b) = it.next_batch(None, None).unwrap() {
                    it_batches.push(b);
                }
                assert_eq!(
                    collect_i64_ids(&it_batches),
                    exp_and,
                    "{tag} {label} scan_iter parity"
                );
                assert_eq!(
                    collect_i64_ids(
                        &reader
                            .scan(&crate::reader::ScanRequest {
                                projection: Some(vec![0, 1]),
                                ..req_and
                            })
                            .unwrap()
                    ),
                    exp_and,
                    "{tag} {label} projected parity"
                );
            }
        };

        check_multi_rg(&multi_rg_reader, "streaming");

        // Repack preserving packs must keep multiple RGs (`rg_first_row > 0`) and CR01 parity.
        let mut repacked_bytes = Vec::new();
        crate::repack_l1_cetra_preserving_packs(
            Arc::new(crate::io::SliceReader::new(statam_bytes)),
            Cursor::new(&mut repacked_bytes),
            2,
        )
        .unwrap();
        let repacked_reader = Arc::new(
            crate::reader::CetraReader::open(
                Arc::new(crate::io::SliceReader::new(repacked_bytes)),
                Some(Arc::clone(&resolver) as Arc<dyn crate::reader::PackResolver>),
            )
            .unwrap(),
        );
        assert_eq!(repacked_reader.meta().rg_dir.len(), 4);
        assert!(repacked_reader.meta().rg_dir[1].first_row > 0);
        assert!(repacked_reader.meta().has_chunk_row_index(1));
        check_multi_rg(&repacked_reader, "repacked");

        // 2. MissingPack isolation: RG 0 has external chunks (CR01 present), RG 1 has ONLY inline
        //    strings (non-ConstNull PayloadRefs blocks). Querying RG 1 with a MissingPack resolver
        //    must fall through cleanly to FlatPayloadRefs and succeed without error.
        struct AlwaysMissingResolver {
            calls: Arc<AtomicUsize>,
        }
        impl crate::reader::PackResolver for AlwaysMissingResolver {
            fn resolve(
                &self,
                pack_id: [u8; 16],
            ) -> Result<Arc<crate::payload::pack::ChunkPackReader>, FormatError> {
                self.calls.fetch_add(1, Ordering::Relaxed);
                Err(FormatError::MissingPack { pack_id })
            }
        }

        let mp_pack_id = [0xC4u8; 16];
        let mut mp_pb =
            crate::payload::pack::ChunkPackBuilder::new(mp_pack_id, make_opt_test_pack_opts());
        let mut mp_opts = crate::writer::test_spans_write_options(crate::WriteProfile::L1Compact);
        mp_opts.row_group_size = 8;
        mp_opts.mini_block_size = 4;
        mp_opts.pack_id = Some(mp_pack_id);
        let mp_n = 16usize;
        let mp_inputs: Vec<Option<String>> = (0..mp_n)
            .map(|r| {
                if r < 8 {
                    Some(format!("{} rg0_external_chunk_{r}", "x".repeat(350)))
                } else if r == 11 {
                    Some("inline_rg1_cr01_isolation_hit".to_owned())
                } else {
                    Some(format!("inline_rg1_other_{r}"))
                }
            })
            .collect();
        let mp_batch = DecodedBatch::try_new_all(
            Arc::clone(&schema),
            vec![
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Int64((0..mp_n as i64).collect()),
                        None,
                    )
                    .unwrap(),
                ),
                opt_utf8_col(&mp_inputs),
            ],
            mp_n,
        )
        .unwrap();
        let mut mp_statam = Vec::new();
        let mut mp_w = crate::writer::CetraWriter::new(
            Cursor::new(&mut mp_statam),
            Arc::clone(&schema),
            mp_opts,
            Some(&mut mp_pb),
        )
        .unwrap();
        mp_w.write_batch(&mp_batch).unwrap();
        mp_w.finish().unwrap();

        let mp_calls = Arc::new(AtomicUsize::new(0));
        let mp_reader = Arc::new(
            crate::reader::CetraReader::open(
                Arc::new(crate::io::SliceReader::new(mp_statam)),
                Some(Arc::new(AlwaysMissingResolver {
                    calls: Arc::clone(&mp_calls),
                })),
            )
            .unwrap(),
        );
        assert_eq!(mp_reader.meta().rg_dir.len(), 2);
        assert!(mp_reader.meta().has_chunk_row_index(1));
        for blk in mp_reader.meta().rg_blocks(1, 1) {
            assert_eq!(blk.encoding, Encoding::PayloadRefs);
        }

        let req_rg1 = crate::reader::ScanRequest {
            projection: Some(vec![0]),
            predicates: vec![crate::reader::Predicate::new(
                "id",
                ZonePred::Ge(ZoneValue::I64(8)),
            )],
            substrings: vec![vec![crate::reader::SubstringQuery::ilike(
                "input",
                "INLINE_RG1_CR01_ISOLATION_HIT",
            )]],
            read_threads: 2,
            ..crate::reader::ScanRequest::default()
        };
        assert_eq!(
            collect_i64_ids(&mp_reader.scan(&req_rg1).unwrap()),
            vec![11]
        );
        let mut mp_iter = Arc::clone(&mp_reader).scan_iter(req_rg1).unwrap();
        let mut mp_iter_batches = Vec::new();
        while let Some(b) = mp_iter.next_batch(None, None).unwrap() {
            mp_iter_batches.push(b);
        }
        assert_eq!(collect_i64_ids(&mp_iter_batches), vec![11]);

        // Querying RG 0 (which actually references external chunks) must still fail with MissingPack.
        let err = mp_reader
            .scan(&crate::reader::ScanRequest {
                projection: Some(vec![0]),
                predicates: vec![crate::reader::Predicate::new(
                    "id",
                    ZonePred::Lt(ZoneValue::I64(8)),
                )],
                substrings: vec![vec![crate::reader::SubstringQuery::ilike(
                    "input",
                    "rg0_external_chunk",
                )]],
                ..crate::reader::ScanRequest::default()
            })
            .unwrap_err();
        assert!(matches!(err, FormatError::MissingPack { pack_id: pid } if pid == mp_pack_id));
    }

    #[cfg(not(miri))]
    #[test]
    fn cr01_inline_header_and_split_inline_s3_1_rtt_and_partial_read() {
        use crate::column::{
            DecodedBatch, DecodedColumn, DecodedFlat, DecodedFlatColumn, Utf8Buffer,
        };
        use crate::types::{FormatField, FormatSchema, PhysicalType};
        use crate::{FormatError, ZonePred, ZoneValue};
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct RecordingReader {
            data: bytes::Bytes,
            ranges: std::sync::Mutex<Vec<(u64, u64)>>,
            calls: AtomicUsize,
        }

        impl crate::io::RangeReader for RecordingReader {
            fn file_len(&self) -> u64 {
                self.data.len() as u64
            }
            fn is_remote(&self) -> bool {
                true
            }
            fn read_range(&self, range: std::ops::Range<u64>) -> Result<bytes::Bytes, FormatError> {
                self.calls.fetch_add(1, Ordering::Relaxed);
                self.ranges.lock().unwrap().push((range.start, range.end));
                Ok(self.data.slice(range.start as usize..range.end as usize))
            }
            fn read_ranges(
                &self,
                ranges: &[std::ops::Range<u64>],
            ) -> Result<Vec<bytes::Bytes>, FormatError> {
                self.calls.fetch_add(1, Ordering::Relaxed);
                {
                    let mut guard = self.ranges.lock().unwrap();
                    for r in ranges {
                        guard.push((r.start, r.end));
                    }
                }
                Ok(ranges
                    .iter()
                    .map(|r| self.data.slice(r.start as usize..r.end as usize))
                    .collect())
            }
        }

        // Build an L1Compact file whose CR01 section is > 100 KiB (pushed outside DEFAULT_TAIL_HINT's
        // 192 KiB inline window for the full CR01 section, while ChunkRowHeader stays inside!)
        // and whose PayloadRefs MBs mix inline + large unique external payloads (`SplitInline`).
        let schema = Arc::new(
            FormatSchema::try_new(vec![
                FormatField::new("id", PhysicalType::Int64, false),
                FormatField::new("trace_tag", PhysicalType::Utf8, false),
                FormatField::new("day", PhysicalType::Date32, false),
                FormatField::new("input", PhysicalType::Utf8, true),
            ])
            .unwrap(),
        );

        let n = 65_536usize;
        let mut ids = Vec::with_capacity(n);
        let mut tags = Vec::with_capacity(n);
        let mut days = Vec::with_capacity(n);
        let mut inputs = Vec::with_capacity(n);
        let pad_300 = "payload_pad_".repeat(24);
        let pad_10k = "payload_pad_".repeat(832);

        for i in 0..n {
            ids.push(i as i64);
            tags.push(format!("trace_{:04}", i % 64));
            days.push((i % 30) as i32);
            if i % 16 == 0 {
                // Inline row (<= 256 B) with hits in MB 0 and MB 4 so `surviving_mbs.len() >= 2`
                // and Wave 1 defers PayloadRefs blocks to `eval_inline_fast_path_blocks`.
                if i == 2_048 || i == 32_768 {
                    inputs.push("$inline~prefix@hit#marker!".to_owned());
                } else {
                    inputs.push(format!("in_{i:05}"));
                }
            } else if i == 1 {
                // Multi-chunk compressible payload so `edge_table_len > 0` and W4 bypass stays off.
                inputs.push(format!("EXT_CR01_HIT_MARKER_{pad_10k}"));
            } else {
                // Unique compressible >256 B payload -> distinct chunk -> >100 KiB CR01.
                inputs.push(format!("row_{i:06}_{pad_300}"));
            }
        }

        let batch = DecodedBatch::try_new_all(
            Arc::clone(&schema),
            vec![
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(DecodedFlat::Int64(ids), None).unwrap(),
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
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(DecodedFlat::Date32(days), None).unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Utf8(
                            Utf8Buffer::try_from_slices(inputs.iter().map(String::as_str)).unwrap(),
                        ),
                        None,
                    )
                    .unwrap(),
                ),
            ],
            n,
        )
        .unwrap();

        let pack_id = [0x91u8; 16];
        let mut pb =
            crate::payload::pack::ChunkPackBuilder::new(pack_id, make_opt_test_pack_opts());
        let mut opts = crate::writer::test_spans_write_options(crate::WriteProfile::L1Compact);
        opts.pack_id = Some(pack_id);
        opts.mini_block_size = 8_192;
        opts.row_group_size = 65_536;
        let mut statam_bytes = Vec::new();
        {
            let mut w = crate::writer::CetraWriter::new(
                std::io::Cursor::new(&mut statam_bytes),
                Arc::clone(&schema),
                opts,
                Some(&mut pb),
            )
            .unwrap();
            w.write_batch(&batch).unwrap();
            w.finish().unwrap();
        }
        let mut pack_bytes = Vec::new();
        pb.finish(&mut pack_bytes).unwrap();
        let mut resolver = crate::reader::InMemoryPackResolver::new();
        resolver.insert_bytes(pack_id, pack_bytes.clone()).unwrap();

        let rr = Arc::new(RecordingReader {
            data: bytes::Bytes::from(statam_bytes),
            ranges: std::sync::Mutex::new(Vec::new()),
            calls: AtomicUsize::new(0),
        });
        let reader = Arc::new(
            crate::reader::CetraReader::open(
                Arc::clone(&rr) as Arc<dyn crate::io::RangeReader>,
                Some(Arc::new(resolver)),
            )
            .unwrap(),
        );

        // (d) Cold open fit in 1 GET (`DEFAULT_TAIL_HINT`), and full CR01 > 100 KiB spilled from
        // inline_lazy while ChunkRowHeader stayed in inline_lazy!
        assert_eq!(rr.calls.load(Ordering::Relaxed), 1);
        let cr01_idx = reader
            .meta()
            .lazy_dir
            .iter()
            .position(|e| {
                e.kind == crate::format::LazyIndexKind::ChunkRowIndex && e.phys_col_id == 3
            })
            .unwrap();
        let cr01_entry = &reader.meta().lazy_dir[cr01_idx];
        assert!(
            cr01_entry.len > 100 * 1024,
            "expected CR01 > 100 KiB, got {}",
            cr01_entry.len
        );
        assert!(
            !reader.meta().inline_lazy.contains_key(&cr01_idx),
            "expected full CR01 ({} B) to spill outside DEFAULT_TAIL_HINT inline_lazy",
            cr01_entry.len
        );
        let hdr_idx = reader
            .meta()
            .lazy_dir
            .iter()
            .position(|e| {
                e.kind == crate::format::LazyIndexKind::ChunkRowHeader && e.phys_col_id == 3
            })
            .unwrap();
        let inline_hdr = reader.meta().inline_lazy.get(&hdr_idx).unwrap();
        let parsed_hdr = crate::payload::chunk_row_index::ChunkRowIndexHeader::parse(
            inline_hdr,
            cr01_entry.len as usize,
        )
        .unwrap();
        assert!(parsed_hdr.num_buckets <= 64);

        let blk = reader.meta().rg_blocks(3, 0)[0];
        let prefix_len = blk
            .payload_split_inline_prefix_len()
            .unwrap()
            .expect("expected SplitInline PayloadRefs block");
        assert!(
            u64::from(prefix_len) * 5 < u64::from(blk.stored_len),
            "expected split_inline_prefix_len ({prefix_len}) << stored_len ({})",
            blk.stored_len
        );

        // (a) Cold CR01 lookup uses 0 header GETs (served from ChunkRowHeader in inline_lazy).
        let calls_before_cr01 = rr.calls.load(Ordering::Relaxed);
        let cr01_cache = reader
            .meta()
            .chunk_row_index(3, rr.as_ref())
            .unwrap()
            .unwrap();
        assert_eq!(rr.calls.load(Ordering::Relaxed), calls_before_cr01);
        assert!(
            cr01_cache
                .lookup_rows_in_rg(rr.as_ref(), 0, &[], 0, n as u32, true)
                .unwrap()
                .is_empty()
        );

        // (b) `eval_inline_fast_path_blocks` on a fresh uncached reader reads ONLY `prefix_len` bytes!
        let rr2 = Arc::new(RecordingReader {
            data: rr.data.clone(),
            ranges: std::sync::Mutex::new(Vec::new()),
            calls: AtomicUsize::new(0),
        });
        let mut resolver2 = crate::reader::InMemoryPackResolver::new();
        resolver2.insert_bytes(pack_id, pack_bytes).unwrap();
        let reader2 = crate::reader::CetraReader::open(
            Arc::clone(&rr2) as Arc<dyn crate::io::RangeReader>,
            Some(Arc::new(resolver2)),
        )
        .unwrap();
        rr2.ranges.lock().unwrap().clear();
        rr2.calls.store(0, Ordering::Relaxed);

        let hits = reader2
            .scan(&crate::reader::ScanRequest {
                projection: Some(vec![0]),
                substrings: vec![vec![crate::reader::SubstringQuery::ilike(
                    "input",
                    "$inline~prefix@hit#marker!",
                )]],
                ..crate::reader::ScanRequest::default()
            })
            .unwrap();
        assert_eq!(collect_i64_ids(&hits), vec![2_048, 32_768]);
        let recorded = rr2.ranges.lock().unwrap().clone();
        assert!(
            recorded
                .iter()
                .any(|&(s, e)| s == blk.offset && e == blk.offset + u64::from(prefix_len)),
            "expected partial prefix range read ({}..{}), got {recorded:?}",
            blk.offset,
            blk.offset + u64::from(prefix_len)
        );
        assert!(
            !recorded.iter().any(|&(s, e)| s == blk.offset
                && e == blk.offset
                    + crate::format::BLOCK_FRAME_HEADER_LEN as u64
                    + u64::from(blk.stored_len)),
            "did not expect full PayloadRefs block read: {recorded:?}"
        );
        let ext_hits = reader2
            .scan(&crate::reader::ScanRequest {
                projection: Some(vec![0]),
                substrings: vec![vec![crate::reader::SubstringQuery::ilike(
                    "input",
                    "EXT_CR01_HIT_MARKER_",
                )]],
                ..crate::reader::ScanRequest::default()
            })
            .unwrap();
        assert_eq!(collect_i64_ids(&ext_hits), vec![1]);

        // (c) `ZonePred::In` with > 8 bytes & i64 & Date values matches exact results.
        let tag_set: Vec<ZoneValue> = (0..12)
            .map(|k| ZoneValue::Bytes(format!("trace_{k:04}").into_bytes()))
            .collect();
        let date_set: Vec<ZoneValue> = (0..10).map(ZoneValue::Date).collect();
        let i64_set: Vec<ZoneValue> = (0..12).map(|v| ZoneValue::I64(v * 64)).collect();
        let in_batches = reader2
            .scan(&crate::reader::ScanRequest {
                projection: Some(vec![0]),
                predicates: vec![
                    crate::reader::Predicate::new("trace_tag", ZonePred::In(tag_set)),
                    crate::reader::Predicate::new("day", ZonePred::In(date_set)),
                    crate::reader::Predicate::new("id", ZonePred::In(i64_set)),
                ],
                ..crate::reader::ScanRequest::default()
            })
            .unwrap();
        let expected_in_ids: Vec<i64> = (0..12)
            .map(|v| v * 64)
            .filter(|&id| (id as usize % 64) < 12 && (id as usize % 30) < 10)
            .collect();
        assert_eq!(collect_i64_ids(&in_batches), expected_in_ids);

        // Point lookup fits in 1 GET on a cold reader when CR01 header is inlined and payload fits.
        let rr3 = Arc::new(RecordingReader {
            data: rr.data.clone(),
            ranges: std::sync::Mutex::new(Vec::new()),
            calls: AtomicUsize::new(0),
        });
        let reader3 = crate::reader::CetraReader::open(
            Arc::clone(&rr3) as Arc<dyn crate::io::RangeReader>,
            None,
        )
        .unwrap();
        assert_eq!(rr3.calls.load(Ordering::Relaxed), 1);
        let pruned_empty = reader3
            .scan(&crate::reader::ScanRequest {
                projection: Some(vec![0]),
                predicates: vec![crate::reader::Predicate::new(
                    "id",
                    ZonePred::Eq(ZoneValue::I64(999_999)),
                )],
                ..crate::reader::ScanRequest::default()
            })
            .unwrap();
        assert!(collect_i64_ids(&pruned_empty).is_empty());
        assert_eq!(rr3.calls.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn eval_dict_pred_is_null_fast_path_and_nullable_values_parity() {
        use std::sync::Arc;

        use crate::bitmap::Bitmap;
        use crate::column::{
            DecodedColumn, DecodedDictColumn, DecodedFlat, DecodedFlatColumn, Utf8Buffer,
        };

        use super::{eval_dict_pred, eval_utf8_substring};
        use crate::codec::ZonePred;

        let n = 131usize; // non-multiple of 64 to exercise word-tail bits
        let make_code_nulls = || {
            let mut bm = Bitmap::new_ones(n);
            for r in (0..n).step_by(5) {
                let _ = bm.set(r, false);
            }
            bm
        };

        let check_case = |d: DecodedDictColumn, raw_dict_bm: &Bitmap| {
            let col = DecodedColumn::Dict(d.clone());
            let is_null_bm = eval_dict_pred(&d, &ZonePred::IsNull, false).unwrap();
            let is_not_null_bm = eval_dict_pred(&d, &ZonePred::IsNotNull, false).unwrap();
            let sub_uncached = eval_utf8_substring(&col, b"hit", false, None).unwrap();
            let sub_cached = eval_utf8_substring(&col, b"hit", false, Some(raw_dict_bm)).unwrap();
            let sub_empty = eval_utf8_substring(&col, b"", false, None).unwrap();

            for r in 0..d.len() {
                let expected_null = d.is_null(r);
                assert_eq!(
                    is_null_bm.get(r),
                    expected_null,
                    "IsNull mismatch at row {r}"
                );
                assert_eq!(
                    is_not_null_bm.get(r),
                    !expected_null,
                    "IsNotNull mismatch at row {r}"
                );
                assert_eq!(
                    sub_empty.get(r),
                    !expected_null,
                    "empty needle mismatch at row {r}"
                );
                let expected_sub = if expected_null {
                    false
                } else if let Some((offs, bytes)) = d.values().data().as_utf8_raw_parts() {
                    let c = d.codes()[r] as usize;
                    bytes[offs[c] as usize..offs[c + 1] as usize]
                        .windows(3)
                        .any(|w| w == b"hit")
                } else {
                    false
                };
                assert_eq!(
                    sub_uncached.get(r),
                    expected_sub,
                    "uncached substring mismatch at row {r}"
                );
                assert_eq!(
                    sub_cached.get(r),
                    expected_sub,
                    "cached substring mismatch at row {r}"
                );
            }
        };

        let codes: Vec<u32> = (0..n).map(|r| (r % 4) as u32).collect();
        let utf8_vals =
            Utf8Buffer::try_from_slices(["alpha", "hit_one", "miss", "hit_two"]).unwrap();
        let mut raw_bm_partial = Bitmap::new_zeroed(4);
        let _ = raw_bm_partial.set(1, true);
        let _ = raw_bm_partial.set(3, true);

        // (a) nulls = None, values.nulls = None
        let flat_no_nulls = Arc::new(
            DecodedFlatColumn::try_new(DecodedFlat::Utf8(utf8_vals.clone()), None).unwrap(),
        );
        let d_none_none =
            DecodedDictColumn::try_new(Arc::clone(&flat_no_nulls), codes.clone(), None).unwrap();
        check_case(d_none_none, &raw_bm_partial);

        // (b) nulls = Some(...), values.nulls = None
        let d_some_none =
            DecodedDictColumn::try_new(flat_no_nulls, codes.clone(), Some(make_code_nulls()))
                .unwrap();
        check_case(d_some_none, &raw_bm_partial);

        // (c) nulls = Some(...), values.nulls = Some(...)
        // Value 3 contains "hit_two" in underlying bytes, but is marked null in values.nulls!
        let mut val_nulls = Bitmap::new_ones(4);
        let _ = val_nulls.set(3, false);
        let flat_val_nulls = Arc::new(
            DecodedFlatColumn::try_new(DecodedFlat::Utf8(utf8_vals), Some(val_nulls)).unwrap(),
        );
        let d_some_some =
            DecodedDictColumn::try_new(flat_val_nulls, codes.clone(), Some(make_code_nulls()))
                .unwrap();
        check_case(d_some_some, &raw_bm_partial);

        // Also check val_match.all_ones() path on cached and uncached when all non-null values match.
        let all_hit_utf8 = Utf8Buffer::try_from_slices(["hit_a", "hit_b"]).unwrap();
        let all_ones_bm = Bitmap::new_ones(2);
        let mut one_null_val = Bitmap::new_ones(2);
        let _ = one_null_val.set(1, false);
        let all_hit_flat_clean = Arc::new(
            DecodedFlatColumn::try_new(DecodedFlat::Utf8(all_hit_utf8.clone()), None).unwrap(),
        );
        let all_hit_flat_nullable = Arc::new(
            DecodedFlatColumn::try_new(DecodedFlat::Utf8(all_hit_utf8), Some(one_null_val))
                .unwrap(),
        );
        let binary_codes: Vec<u32> = (0..n).map(|r| (r % 2) as u32).collect();
        check_case(
            DecodedDictColumn::try_new(
                all_hit_flat_clean,
                binary_codes.clone(),
                Some(make_code_nulls()),
            )
            .unwrap(),
            &all_ones_bm,
        );
        check_case(
            DecodedDictColumn::try_new(
                all_hit_flat_nullable,
                binary_codes,
                Some(make_code_nulls()),
            )
            .unwrap(),
            &all_ones_bm,
        );

        // (d) DecodedFlat::Null(_) dict values with both nulls = None and nulls = Some(...)
        let flat_null_data =
            Arc::new(DecodedFlatColumn::try_new(DecodedFlat::Null(4), None).unwrap());
        let all_ones_4 = Bitmap::new_ones(4);
        let d_flat_null_a =
            DecodedDictColumn::try_new(Arc::clone(&flat_null_data), codes.clone(), None).unwrap();
        check_case(d_flat_null_a, &all_ones_4);
        let d_flat_null_b =
            DecodedDictColumn::try_new(flat_null_data, codes, Some(make_code_nulls())).unwrap();
        check_case(d_flat_null_b, &all_ones_4);
    }

    /// Helpers of the CR01 stepper wave tests: the `.cetra` tap reader, the fixture and the driver.
    mod cr01_waves {
        use super::super::{BlockCacheReader, Cr01ColEvalStepper, Cr01ColEvalWave};
        use super::make_opt_test_pack_opts;
        use crate::FormatError;
        use crate::bitmap::Bitmap;
        use crate::column::{
            DecodedBatch, DecodedColumn, DecodedFlat, DecodedFlatColumn, Utf8Buffer,
        };
        use crate::payload::search::Cr01PackPlan;
        use crate::reader::CetraReader;
        use crate::types::{FormatField, FormatSchema, PhysicalType};
        use std::collections::HashMap;
        use std::ops::Range;
        use std::sync::Arc;

        /// A `.cetra` or pack reader of the CR01 stepper tests: serves ranges from memory and logs every range it serves.
        pub(super) struct WaveTapReader {
            data: bytes::Bytes,
            remote: bool,
            pub(super) log: std::sync::Mutex<Vec<Range<u64>>>,
        }

        impl WaveTapReader {
            pub(super) fn new(data: bytes::Bytes, remote: bool) -> Arc<Self> {
                Arc::new(Self {
                    data,
                    remote,
                    log: std::sync::Mutex::new(Vec::new()),
                })
            }
        }

        impl crate::io::RangeReader for WaveTapReader {
            fn file_len(&self) -> u64 {
                self.data.len() as u64
            }
            fn is_remote(&self) -> bool {
                self.remote
            }
            fn read_range(&self, range: Range<u64>) -> Result<bytes::Bytes, FormatError> {
                self.log.lock().unwrap().push(range.clone());
                Ok(self.data.slice(range.start as usize..range.end as usize))
            }
        }

        /// The flat CR01 fixture: the `input` column (physical column 3) of a 65,536-row L1Compact file whose CR01
        /// index is spilled out of the open tail and whose PayloadRefs mini-blocks are SplitInline, with the
        /// external payloads in one pack. `dict` trains the pack's zstd dictionary.
        pub(super) struct Cr01Fixture {
            pub(super) reader: CetraReader,
            pub(super) tap: Arc<WaveTapReader>,
            pub(super) pack: Arc<crate::payload::pack::ChunkPackReader>,
            pub(super) pack_bytes: bytes::Bytes,
            pub(super) resolver: Arc<dyn crate::reader::PackResolver>,
            pub(super) pack_id: [u8; 16],
        }

        pub(super) fn cr01_wave_fixture(exact: bool, dict: bool) -> Cr01Fixture {
            let schema = Arc::new(
                FormatSchema::try_new(vec![
                    FormatField::new("id", PhysicalType::Int64, false),
                    FormatField::new("trace_tag", PhysicalType::Utf8, false),
                    FormatField::new("day", PhysicalType::Date32, false),
                    FormatField::new("input", PhysicalType::Utf8, true),
                ])
                .unwrap(),
            );
            let n = 65_536usize;
            let mut ids = Vec::with_capacity(n);
            let mut tags = Vec::with_capacity(n);
            let mut days = Vec::with_capacity(n);
            let mut inputs = Vec::with_capacity(n);
            let pad_300 = "payload_pad_".repeat(24);
            let pad_10k = "payload_pad_".repeat(832);
            for i in 0..n {
                ids.push(i as i64);
                tags.push(format!("trace_{:04}", i % 64));
                days.push((i % 30) as i32);
                if i % 16 == 0 {
                    if i == 2_048 || i == 32_768 {
                        inputs.push("$inline~prefix@hit#marker!".to_owned());
                    } else {
                        inputs.push(format!("in_{i:05}"));
                    }
                } else if i == 1 {
                    inputs.push(format!("EXT_CR01_HIT_MARKER_{pad_10k}"));
                } else {
                    inputs.push(format!("row_{i:06}_{pad_300}"));
                }
            }
            let batch = DecodedBatch::try_new_all(
                Arc::clone(&schema),
                vec![
                    DecodedColumn::Flat(
                        DecodedFlatColumn::try_new(DecodedFlat::Int64(ids), None).unwrap(),
                    ),
                    DecodedColumn::Flat(
                        DecodedFlatColumn::try_new(
                            DecodedFlat::Utf8(
                                Utf8Buffer::try_from_slices(tags.iter().map(String::as_str))
                                    .unwrap(),
                            ),
                            None,
                        )
                        .unwrap(),
                    ),
                    DecodedColumn::Flat(
                        DecodedFlatColumn::try_new(DecodedFlat::Date32(days), None).unwrap(),
                    ),
                    DecodedColumn::Flat(
                        DecodedFlatColumn::try_new(
                            DecodedFlat::Utf8(
                                Utf8Buffer::try_from_slices(inputs.iter().map(String::as_str))
                                    .unwrap(),
                            ),
                            None,
                        )
                        .unwrap(),
                    ),
                ],
                n,
            )
            .unwrap();

            let pack_id = [0x92u8; 16];
            let mut pb = if dict {
                crate::payload::pack::ChunkPackBuilder::new_with_dict(
                    pack_id,
                    make_opt_test_pack_opts(),
                )
            } else {
                crate::payload::pack::ChunkPackBuilder::new(pack_id, make_opt_test_pack_opts())
            };
            let mut opts = crate::writer::test_spans_write_options(crate::WriteProfile::L1Compact);
            opts.pack_id = Some(pack_id);
            opts.mini_block_size = 8_192;
            opts.row_group_size = 65_536;
            let mut statam_bytes = Vec::new();
            {
                let mut w = crate::writer::CetraWriter::new(
                    std::io::Cursor::new(&mut statam_bytes),
                    Arc::clone(&schema),
                    opts,
                    Some(&mut pb),
                )
                .unwrap();
                w.write_batch(&batch).unwrap();
                w.finish().unwrap();
            }
            let mut pack_bytes = Vec::new();
            pb.finish(&mut pack_bytes).unwrap();
            let mut resolver = crate::reader::InMemoryPackResolver::new();
            resolver.insert_bytes(pack_id, pack_bytes.clone()).unwrap();
            let resolver: Arc<dyn crate::reader::PackResolver> = Arc::new(resolver);

            let tap = WaveTapReader::new(bytes::Bytes::from(statam_bytes), true);
            let opened = CetraReader::open(
                Arc::clone(&tap) as Arc<dyn crate::io::RangeReader>,
                Some(Arc::clone(&resolver)),
            )
            .unwrap();
            let reader = CetraReader::open_with_shared_meta_staged(
                Arc::clone(&tap) as Arc<dyn crate::io::RangeReader>,
                Arc::clone(&opened.meta),
                Some(Arc::clone(&resolver)),
                None,
                exact,
            )
            .unwrap();
            tap.log.lock().unwrap().clear();
            let pack = reader.resolve_pack(pack_id).unwrap();
            Cr01Fixture {
                reader,
                tap,
                pack,
                pack_bytes: bytes::Bytes::from(pack_bytes),
                resolver,
                pack_id,
            }
        }

        /// The nested CR01 fixture (copied from `nested_external_payload_cr01_substring_search_and_embedded_pack`):
        /// `messages` is a list of `{role, content}` structs and `messages.content` the embedded-pack CR01 column,
        /// with 8 KiB chunks. Row 45 holds `BOUNDARY_SPLIT_TOKEN_45` across the first chunk edge, row 19 holds
        /// `UniqueNestedToken_Alpha` in one chunk, and row 50 holds it in its second message.
        pub(super) struct NestedFixture {
            pub(super) reader: CetraReader,
            pub(super) tap: Arc<WaveTapReader>,
            pub(super) pack_bytes: bytes::Bytes,
            pub(super) resolver: Arc<dyn crate::reader::PackResolver>,
        }

        /// A pack reader over `bytes` with no inline sections (the edge table, trigram section and dictionary are
        /// read from the pack), as a standalone `.ctpk` file is. The TOC is taken from a fresh open, so nothing is
        /// cached yet.
        pub(super) fn standalone_pack(
            bytes: bytes::Bytes,
        ) -> crate::payload::pack::ChunkPackReader {
            let base =
                crate::payload::pack::ChunkPackReader::open(
                    WaveTapReader::new(bytes.clone(), false) as Arc<dyn crate::io::RangeReader>,
                )
                .unwrap();
            let toc = Arc::new(base.toc().clone());
            crate::payload::pack::ChunkPackReader::open_with_toc(
                WaveTapReader::new(bytes, false) as Arc<dyn crate::io::RangeReader>,
                toc,
            )
            .unwrap()
        }

        /// `random`: `Some(k)` replaces the repetitive filler of row 45 by pseudo-random text, `k` bytes before the token.
        pub(super) fn nested_wave_fixture(exact: bool, random: Option<usize>) -> NestedFixture {
            let msg_fields = vec![
                FormatField::new("role", PhysicalType::Utf8, false),
                FormatField::new("content", PhysicalType::Utf8, true),
            ];
            let msg_struct_dt = PhysicalType::Struct(msg_fields.clone());
            let schema = FormatSchema::try_new_arc(vec![
                FormatField::new("id", PhysicalType::Int64, false),
                FormatField::new("score", PhysicalType::Int64, false),
                FormatField::new(
                    "messages",
                    PhysicalType::List(Box::new(msg_struct_dt.clone())),
                    true,
                ),
            ])
            .unwrap();
            let n = 64usize;
            let mut ids = Vec::with_capacity(n);
            let mut scores = Vec::with_capacity(n);
            let mut offsets = Vec::with_capacity(n + 1);
            offsets.push(0u32);
            let mut roles: Vec<&str> = Vec::new();
            let mut contents: Vec<String> = Vec::new();
            for r in 0..n {
                ids.push(r as i64);
                scores.push((r as i64) * 10);
                if r == 7 {
                    offsets.push(roles.len() as u32);
                    continue;
                }
                roles.push("user");
                let filler = " alpha_beta_gamma_padding ".repeat(350);
                let first_msg = if r == 5 {
                    format!("short inline hit RareInlineNeedle row_{r}")
                } else if r == 19 {
                    format!("nested single chunk UniqueNestedToken_Alpha_{filler}")
                } else if r == 45 {
                    let mut seed = 0x9E37_79B9_7F4A_7C15u64;
                    let mut noise = |n: usize| -> String {
                        (0..n)
                            .map(|_| {
                                seed ^= seed << 13;
                                seed ^= seed >> 7;
                                seed ^= seed << 17;
                                char::from(b'a' + (seed % 26) as u8)
                            })
                            .collect()
                    };
                    let (head, tail) = match random {
                        Some(k) => (noise(k), noise(4096)),
                        None => ("x".repeat(8185), "y".repeat(4096)),
                    };
                    let mut s = head;
                    s.push_str("BOUNDARY_SPLIT_TOKEN_45");
                    s.push_str(&tail);
                    s
                } else {
                    format!("ordinary background message row_{r}_a {}", "z".repeat(400))
                };
                contents.push(first_msg);
                roles.push("assistant");
                let second_msg = if r == 50 {
                    format!("reply also has UniqueNestedToken_Alpha {}", "w".repeat(500))
                } else {
                    format!("ordinary background reply row_{r}_b {}", "q".repeat(400))
                };
                contents.push(second_msg);
                offsets.push(roles.len() as u32);
            }
            let batch = DecodedBatch::try_new_all(
                Arc::clone(&schema),
                vec![
                    DecodedColumn::Flat(
                        DecodedFlatColumn::try_new(DecodedFlat::Int64(ids), None).unwrap(),
                    ),
                    DecodedColumn::Flat(
                        DecodedFlatColumn::try_new(DecodedFlat::Int64(scores), None).unwrap(),
                    ),
                    DecodedColumn::Flat(
                        DecodedFlatColumn::try_new(
                            DecodedFlat::List(Box::new(crate::column::DecodedList {
                                item_type: msg_struct_dt,
                                offsets,
                                values: Box::new(DecodedColumn::Flat(
                                    DecodedFlatColumn::try_new(
                                        DecodedFlat::Struct(Box::new(
                                            crate::column::DecodedStruct {
                                                fields: msg_fields,
                                                columns: vec![
                                                    DecodedColumn::Flat(
                                                        DecodedFlatColumn::try_new(
                                                            DecodedFlat::Utf8(
                                                                Utf8Buffer::try_from_slices(roles)
                                                                    .unwrap(),
                                                            ),
                                                            None,
                                                        )
                                                        .unwrap(),
                                                    ),
                                                    DecodedColumn::Flat(
                                                        DecodedFlatColumn::try_new(
                                                            DecodedFlat::Utf8(
                                                                Utf8Buffer::try_from_slices(
                                                                    contents
                                                                        .iter()
                                                                        .map(String::as_str),
                                                                )
                                                                .unwrap(),
                                                            ),
                                                            None,
                                                        )
                                                        .unwrap(),
                                                    ),
                                                ],
                                                row_count: 126,
                                            },
                                        )),
                                        None,
                                    )
                                    .unwrap(),
                                )),
                            })),
                            None,
                        )
                        .unwrap(),
                    ),
                ],
                n,
            )
            .unwrap();
            let pack_id = [0x77u8; 16];
            let mut pack_opts = make_opt_test_pack_opts();
            pack_opts.target_frame_raw_bytes = 8 * 1024;
            let mut pb = crate::payload::pack::ChunkPackBuilder::new(pack_id, pack_opts);
            let mut opts = crate::writer::WriteOptions::new(crate::WriteProfile::L1Compact);
            opts.pack_id = Some(pack_id);
            opts.mini_block_size = 16;
            opts.row_group_size = 32;
            opts.payload_cols = vec!["messages.content".to_owned()];
            opts.narrow_trigram_cols = vec!["messages.role".to_owned()];
            let mut file_bytes = Vec::new();
            {
                let mut w = crate::writer::CetraWriter::new(
                    std::io::Cursor::new(&mut file_bytes),
                    Arc::clone(&schema),
                    opts,
                    Some(&mut pb),
                )
                .unwrap();
                w.write_batch(&batch).unwrap();
                w.finish().unwrap();
            }
            let mut pack_bytes = Vec::new();
            pb.finish(&mut pack_bytes).unwrap();
            let mut resolver = crate::reader::InMemoryPackResolver::new();
            resolver.insert_bytes(pack_id, pack_bytes.clone()).unwrap();
            let resolver: Arc<dyn crate::reader::PackResolver> = Arc::new(resolver);
            let tap = WaveTapReader::new(bytes::Bytes::from(file_bytes), true);
            let opened = CetraReader::open(
                Arc::clone(&tap) as Arc<dyn crate::io::RangeReader>,
                Some(Arc::clone(&resolver)),
            )
            .unwrap();
            let reader = CetraReader::open_with_shared_meta_staged(
                Arc::clone(&tap) as Arc<dyn crate::io::RangeReader>,
                Arc::clone(&opened.meta),
                Some(Arc::clone(&resolver)),
                None,
                exact,
            )
            .unwrap();
            tap.log.lock().unwrap().clear();
            NestedFixture {
                reader,
                tap,
                pack_bytes: bytes::Bytes::from(pack_bytes),
                resolver,
            }
        }

        /// One wave the test driver read, as `(start, end)` pairs.
        #[derive(Debug, PartialEq, Eq)]
        pub(super) enum DrivenWave {
            Cetra(Vec<(u64, u64)>),
            Pack(Vec<(u64, u64)>),
        }

        pub(super) fn range_pairs(ranges: &[Range<u64>]) -> Vec<(u64, u64)> {
            ranges.iter().map(|r| (r.start, r.end)).collect()
        }

        /// Drives `stepper` to `Done` the way `eval_cr01_col_in_rg` does, returning the waves it read in order.
        pub(super) fn drive_cr01(
            stepper: &mut Cr01ColEvalStepper,
            reader: &CetraReader,
            pack: &crate::payload::pack::ChunkPackReader,
        ) -> Vec<DrivenWave> {
            let mut waves = Vec::new();
            loop {
                match stepper.step(reader, pack, None).unwrap() {
                    Cr01ColEvalWave::NeedCetraRanges(ranges) => {
                        waves.push(DrivenWave::Cetra(range_pairs(&ranges)));
                        let bufs = reader.reader.read_ranges(&ranges).unwrap();
                        stepper.feed_cetra(bufs).unwrap();
                    }
                    Cr01ColEvalWave::NeedPackRanges(ranges) => {
                        waves.push(DrivenWave::Pack(range_pairs(&ranges)));
                        let bufs = pack.read_pack_ranges_raw(&ranges).unwrap();
                        stepper.feed_pack(bufs).unwrap();
                    }
                    Cr01ColEvalWave::Done => return waves,
                }
            }
        }

        /// The stepper of CR01 column `cidx` in row group `rg_idx` over `active`, a list of
        /// `(mini-block, remaining mask)` pairs whose index is the caller's `pos`.
        pub(super) fn cr01_stepper_at(
            reader: &CetraReader,
            pack: &crate::payload::pack::ChunkPackReader,
            rg_idx: usize,
            cidx: usize,
            needle: &[u8],
            plan: Arc<Cr01PackPlan>,
            active: Vec<(usize, Bitmap)>,
        ) -> Cr01ColEvalStepper {
            let rg0 = reader.meta().rg_blocks(0, rg_idx);
            let surviving = active
                .into_iter()
                .enumerate()
                .map(|(pos, (mb, mask))| (pos, mb, rg0[mb].row_count as usize, mask))
                .collect();
            Cr01ColEvalStepper::new(
                reader,
                rg_idx,
                cidx,
                needle.to_vec(),
                false,
                plan,
                pack.toc().chunks.len(),
                pack.postscript().edge_table_len > 0,
                BlockCacheReader::Map {
                    primary: Arc::new(HashMap::new()),
                    fallback: None,
                    missing_reason: "test: block not loaded",
                    overflow_reason: "test: block range overflow",
                },
                surviving,
                1,
                reader.reader.is_remote(),
                pack.is_remote(),
                reader.staged_exact_reads,
                reader.retained_tail_start,
                pack.retained_tail_start(),
            )
            .unwrap()
        }

        /// [`cr01_stepper_at`] for CR01 column 3 in row group 0 (the flat fixture).
        pub(super) fn cr01_stepper(
            reader: &CetraReader,
            pack: &crate::payload::pack::ChunkPackReader,
            needle: &[u8],
            plan: Arc<Cr01PackPlan>,
            active: Vec<(usize, Bitmap)>,
        ) -> Cr01ColEvalStepper {
            cr01_stepper_at(reader, pack, 0, 3, needle, plan, active)
        }

        /// Like `drive_cr01`, but returns the error of the first failing step instead of panicking.
        pub(super) fn try_drive_cr01(
            stepper: &mut Cr01ColEvalStepper,
            reader: &CetraReader,
            pack: &crate::payload::pack::ChunkPackReader,
        ) -> (Vec<DrivenWave>, Result<(), FormatError>) {
            let mut waves = Vec::new();
            loop {
                match stepper.step(reader, pack, None) {
                    Ok(Cr01ColEvalWave::NeedCetraRanges(ranges)) => {
                        waves.push(DrivenWave::Cetra(range_pairs(&ranges)));
                        let bufs = reader.reader.read_ranges(&ranges).unwrap();
                        stepper.feed_cetra(bufs).unwrap();
                    }
                    Ok(Cr01ColEvalWave::NeedPackRanges(ranges)) => {
                        waves.push(DrivenWave::Pack(range_pairs(&ranges)));
                        let bufs = pack.read_pack_ranges_raw(&ranges).unwrap();
                        stepper.feed_pack(bufs).unwrap();
                    }
                    Ok(Cr01ColEvalWave::Done) => return (waves, Ok(())),
                    Err(e) => return (waves, Err(e)),
                }
            }
        }

        /// The `(start, end)` of the split-inline prefix of mini-block `mb` of column `pidx` in row group `rg`.
        pub(super) fn split_prefix_range_at(
            reader: &CetraReader,
            pidx: usize,
            rg: usize,
            mb: usize,
        ) -> (u64, u64) {
            let blk = reader.meta().rg_blocks(pidx, rg)[mb];
            let len = blk
                .payload_split_inline_prefix_len()
                .unwrap()
                .expect("split-inline prefix");
            (blk.offset, blk.offset + u64::from(len))
        }

        /// The `(start, end)` of the whole stored block of mini-block `mb` of column `pidx` in row group `rg`.
        pub(super) fn full_block_range_at(
            reader: &CetraReader,
            pidx: usize,
            rg: usize,
            mb: usize,
        ) -> (u64, u64) {
            let blk = reader.meta().rg_blocks(pidx, rg)[mb];
            let total = crate::format::BLOCK_FRAME_HEADER_LEN as u64 + u64::from(blk.stored_len);
            (blk.offset, blk.offset + total)
        }

        /// The `(start, end)` of the lazy CR01 index of physical column `pidx` in the file.
        pub(super) fn cr01_section_range_of(reader: &CetraReader, pidx: usize) -> (u64, u64) {
            let entry = reader
                .meta()
                .lazy_dir
                .iter()
                .find(|e| {
                    e.kind == crate::format::LazyIndexKind::ChunkRowIndex
                        && e.phys_col_id as usize == pidx
                })
                .expect("CR01 index of the column");
            (entry.offset, entry.offset + u64::from(entry.len))
        }

        /// Hits as `(pos, matched row ids)`, for asserting exact rows.
        pub(super) fn hit_rows(hits: &[(usize, Bitmap)]) -> Vec<(usize, Vec<usize>)> {
            hits.iter()
                .map(|(pos, bm)| (*pos, bm.iter_ones().collect()))
                .collect()
        }
        /// Feeds the `.cetra` block wave of a long plan and resumes it by hand, so the stepper stands at
        /// `Working(LongFrames)` with no `step` call made yet. Only the checks of the long site run after this.
        pub(super) fn stand_at_long_frames(
            stepper: &mut Cr01ColEvalStepper,
            reader: &CetraReader,
            pack: &crate::payload::pack::ChunkPackReader,
        ) {
            use super::super::{Cr01CetraWait, Cr01Stage, Cr01State};
            loop {
                if let Cr01State::FedCetra(wait, _) = &stepper.state
                    && matches!(wait.as_ref(), Cr01CetraWait::Blocks { long: true, .. })
                {
                    break;
                }
                match stepper.step(reader, pack, None).unwrap() {
                    Cr01ColEvalWave::NeedCetraRanges(ranges) => {
                        let bufs = reader.reader.read_ranges(&ranges).unwrap();
                        stepper.feed_cetra(bufs).unwrap();
                    }
                    _ => panic!("a long plan reads its candidate blocks before any pack wave"),
                }
            }
            let Cr01State::FedCetra(wait, payload) =
                std::mem::replace(&mut stepper.state, Cr01State::Done)
            else {
                panic!("the loop broke on a fed cetra wave");
            };
            stepper.resume_cetra(*wait, payload, reader, None).unwrap();
            assert!(
                matches!(stepper.state, Cr01State::Working(Cr01Stage::LongFrames(_))),
                "resumed at the long frames stage"
            );
        }
    }

    use cr01_waves::*;

    /// Case 6, before Site 1: `feed_cetra` before the inline fast path has yielded its wave is `Corrupt` and restores
    /// the state. The stepper then yields the same prefix wave and completes with the inline hits.
    #[test]
    fn cr01_stepper_feed_cetra_before_site1_is_corrupt_and_restores() {
        use crate::bitmap::Bitmap;
        use std::sync::Arc;

        use crate::payload::search::prepare_cr01_pack_plan;
        let f = cr01_wave_fixture(true, false);
        let needle = b"$inline~prefix@hit#marker!".to_vec();
        let plan = Arc::new(
            prepare_cr01_pack_plan(&f.pack, &needle, false, 1, None)
                .unwrap()
                .expect("CR01 pack plan"),
        );
        let mut stepper = cr01_stepper(
            &f.reader,
            &f.pack,
            &needle,
            plan,
            vec![(0, Bitmap::new_ones(8192)), (4, Bitmap::new_ones(8192))],
        );
        assert!(
            stepper.feed_cetra(Vec::new()).is_err(),
            "feed before Site 1 yields is Corrupt"
        );
        let waves = drive_cr01(&mut stepper, &f.reader, &f.pack);
        assert_eq!(
            waves,
            vec![DrivenWave::Cetra(vec![
                split_prefix_range_at(&f.reader, 3, 0, 0),
                split_prefix_range_at(&f.reader, 3, 0, 4),
            ])],
            "case 6: the prefix wave is unchanged after the misuse"
        );
        assert_eq!(
            hit_rows(&stepper.into_hits()),
            vec![(0, vec![2048]), (1, vec![0])]
        );
    }

    /// Case 2: a CR01 header that is not inline is fetched as one exact range (`Cr01HeaderPlan::Fetch`). The fixture
    /// clones the meta with the column's inline CR01 header and index dropped, which is the same branch as a file
    /// whose tail does not hold them. Then a Candidates plan whose matched chunk resolves every remaining row never
    /// Case 3: a short boundary needle that crosses the 8 KiB chunk edge of row 45's nested `messages.content`.
    /// Site 4 reads the candidate block and its ancestor headers; Site 5 yields the FlatEdgeTable range. The fixture
    /// Case 4: a multi-chunk long needle, a dict-compressed pack read cold (trailing dictionary in the frame wave),
    /// Case 2: a CR01 header that is not inline is fetched as one exact range (`Cr01HeaderPlan::Fetch`). The fixture
    /// clones the meta with the column's inline CR01 header and index dropped, which is the same branch as a file
    /// whose tail does not hold them. Part B: a `Candidates` plan whose matched chunk resolves the only remaining row
    /// never reaches the candidate path (no candidate block, no pack wave).
    #[test]
    fn cr01_stepper_header_fetch_and_candidates_resolved_by_matched_rows() {
        use crate::bitmap::Bitmap;
        use crate::payload::search::Cr01PackPlan;
        use crate::reader::CetraReader;
        use std::sync::Arc;

        use crate::format::LazyIndexKind;
        use crate::payload::chunk_row_index::CR01_MAX_HEADER_BYTES;
        use crate::payload::search::{Cr01BoundaryPlan, prepare_cr01_pack_plan};

        // Part A: the header is fetched.
        let base = cr01_wave_fixture(true, false);
        let mut meta = base.reader.meta().clone();
        let dropped: Vec<usize> = meta
            .lazy_dir
            .iter()
            .enumerate()
            .filter(|(_, e)| {
                e.phys_col_id == 3
                    && matches!(
                        e.kind,
                        LazyIndexKind::ChunkRowIndex | LazyIndexKind::ChunkRowHeader
                    )
            })
            .map(|(i, _)| i)
            .collect();
        assert_eq!(
            dropped.len(),
            2,
            "the CR01 index and its header are both inline in the fixture"
        );
        for i in dropped {
            meta.inline_lazy.remove(&i);
        }
        let reader = CetraReader::open_with_shared_meta_staged(
            Arc::clone(&base.tap) as Arc<dyn crate::io::RangeReader>,
            Arc::new(meta),
            Some(Arc::clone(&base.resolver)),
            None,
            true,
        )
        .unwrap();
        base.tap.log.lock().unwrap().clear();
        let pack = reader.resolve_pack(base.pack_id).unwrap();
        let needle_short = b"EXT_CR01_HIT_MARKER".to_vec();
        let plan = Arc::new(
            prepare_cr01_pack_plan(&pack, &needle_short, false, 1, None)
                .unwrap()
                .expect("CR01 pack plan"),
        );
        let row1_only = Bitmap::from_bools(&(0..8192).map(|i| i == 1).collect::<Vec<_>>());
        let mut stepper = cr01_stepper(&reader, &pack, &needle_short, plan, vec![(0, row1_only)]);
        let waves = drive_cr01(&mut stepper, &reader, &pack);
        let (sec_start, sec_end) = cr01_section_range_of(&reader, 3);
        let header_len = (sec_end - sec_start).min(CR01_MAX_HEADER_BYTES as u64);
        assert_eq!(waves.len(), 3, "prefix, header, bucket: {waves:?}");
        assert_eq!(
            waves[1],
            DrivenWave::Cetra(vec![(sec_start, sec_start + header_len)])
        );
        assert_eq!(hit_rows(&stepper.into_hits()), vec![(0, vec![1])]);

        // Part B (nested fixture): chunk 89 is matched and resolves row 45, the only remaining row of row group 1,
        // mini-block 0. The `Candidates` boundary (candidate chunk 88) is never reached: no candidate block and no
        // pack wave are read, and the hit is row 45.
        let f = nested_wave_fixture(true, None);
        let pack = standalone_pack(f.pack_bytes.clone());
        let rfp = f
            .reader
            .meta()
            .resolve_field_path("messages.content")
            .unwrap()
            .unwrap();
        let cidx = rfp.phys_col_id;
        let token = b"TOKEN_45yyyy".to_vec();
        let filter = match prepare_cr01_pack_plan(&pack, &token, false, 1, None)
            .unwrap()
            .expect("CR01 pack plan")
        {
            Cr01PackPlan::Short {
                matched_cids,
                boundary: Cr01BoundaryPlan::Candidates { filter, .. },
            } => {
                assert_eq!(matched_cids, vec![89], "the token's matched chunk");
                filter
            }
            other => panic!("token plan has candidates: {other:?}"),
        };
        let plan = Arc::new(Cr01PackPlan::Short {
            matched_cids: vec![89],
            boundary: Cr01BoundaryPlan::Candidates {
                filter,
                cand_cids: vec![88],
            },
        });
        let pack = standalone_pack(f.pack_bytes.clone());
        f.tap.log.lock().unwrap().clear();
        let row13 = Bitmap::from_bools(&(0..16).map(|i| i == 13).collect::<Vec<_>>());
        let mut stepper =
            cr01_stepper_at(&f.reader, &pack, 1, cidx, &token, plan, vec![(0, row13)]);
        let waves = drive_cr01(&mut stepper, &f.reader, &pack);
        assert!(
            !waves.iter().any(|w| matches!(w, DrivenWave::Pack(_))),
            "B: no pack wave: {waves:?}"
        );
        let content = full_block_range_at(&f.reader, cidx, 1, 0);
        assert!(
            !waves
                .iter()
                .any(|w| matches!(w, DrivenWave::Cetra(r) if r.contains(&content))),
            "B: the candidate block {content:?} is not read: {waves:?}"
        );
        assert_eq!(
            hit_rows(&stepper.into_hits()),
            vec![(0, vec![13])],
            "B: the matched hit"
        );
    }

    /// Part C of the test above: the nested fixture with its CR01 index and header not inline (the meta clone of
    /// part A), and the `Candidates` plan of part B. Only the header and the matched chunk's bucket are read; the
    /// candidate chunk's bucket range is never requested, and no candidate block or pack wave is read.
    #[test]
    fn cr01_stepper_matched_rows_resolve_candidates_without_inline_index() {
        use crate::bitmap::Bitmap;
        use crate::format::LazyIndexKind;
        use crate::payload::search::{Cr01BoundaryPlan, Cr01PackPlan, prepare_cr01_pack_plan};
        use crate::reader::CetraReader;
        use crate::reader::meta::{CetraFileMeta, Cr01HeaderPlan};
        use std::sync::Arc;

        let f = nested_wave_fixture(true, None);
        let cidx = f
            .reader
            .meta()
            .resolve_field_path("messages.content")
            .unwrap()
            .unwrap()
            .phys_col_id;
        let token = b"TOKEN_45yyyy".to_vec();
        let pack = standalone_pack(f.pack_bytes.clone());
        let filter = match prepare_cr01_pack_plan(&pack, &token, false, 1, None)
            .unwrap()
            .expect("CR01 pack plan")
        {
            Cr01PackPlan::Short {
                boundary: Cr01BoundaryPlan::Candidates { filter, .. },
                ..
            } => filter,
            other => panic!("token plan has candidates: {other:?}"),
        };
        let plan = Arc::new(Cr01PackPlan::Short {
            matched_cids: vec![89],
            boundary: Cr01BoundaryPlan::Candidates {
                filter,
                cand_cids: vec![88],
            },
        });

        // A meta with the CR01 index and header of `cidx` dropped from the inline sections, as in part A.
        let mut meta = f.reader.meta().clone();
        let dropped: Vec<usize> = meta
            .lazy_dir
            .iter()
            .enumerate()
            .filter(|(_, e)| {
                e.phys_col_id as usize == cidx
                    && matches!(
                        e.kind,
                        LazyIndexKind::ChunkRowIndex | LazyIndexKind::ChunkRowHeader
                    )
            })
            .map(|(i, _)| i)
            .collect();
        assert_eq!(
            dropped.len(),
            2,
            "the nested CR01 index and its header are both inline"
        );
        for i in dropped {
            meta.inline_lazy.remove(&i);
        }
        let open = |meta: CetraFileMeta| {
            CetraReader::open_with_shared_meta_staged(
                Arc::clone(&f.tap) as Arc<dyn crate::io::RangeReader>,
                Arc::new(meta),
                Some(Arc::clone(&f.resolver)),
                None,
                true,
            )
            .unwrap()
        };

        // The bucket ranges of chunks 88 and 89, planned on a probe reader whose header is installed by hand
        // (its own meta copy, so the stepper's reader starts cold).
        let probe = open(meta.clone());
        let Cr01HeaderPlan::Fetch(header_range) =
            probe.meta().plan_chunk_row_index_header(cidx).unwrap()
        else {
            panic!("the CR01 header is not inline, so it is fetched");
        };
        let header = probe
            .reader
            .read_ranges(std::slice::from_ref(&header_range))
            .unwrap()
            .remove(0);
        let cr01 = probe
            .meta()
            .install_chunk_row_index_header(cidx, header)
            .unwrap();
        let cand_buckets = cr01.plan_missing_bucket_ranges(0, &[88]).unwrap();
        let matched_buckets = cr01.plan_missing_bucket_ranges(0, &[89]).unwrap();
        assert!(!cand_buckets.is_empty(), "chunk 88 has a bucket to request");
        assert!(
            cand_buckets.iter().all(|c| !matched_buckets.contains(c)),
            "chunks 88 and 89 do not share a bucket: {cand_buckets:?} / {matched_buckets:?}"
        );

        let reader = open(meta);
        f.tap.log.lock().unwrap().clear();
        let row13 = Bitmap::from_bools(&(0..16).map(|i| i == 13).collect::<Vec<_>>());
        let mut stepper = cr01_stepper_at(&reader, &pack, 1, cidx, &token, plan, vec![(0, row13)]);
        let waves = drive_cr01(&mut stepper, &reader, &pack);
        let overlaps = |w: &DrivenWave, (start, end): (u64, u64)| matches!(w, DrivenWave::Cetra(r) if r.iter().any(|&(s, e)| s < end && e > start));
        for &(_, range) in &cand_buckets {
            assert!(
                !waves.iter().any(|w| overlaps(w, range)),
                "chunk 88's bucket {range:?} is never requested: {waves:?}"
            );
        }
        for &(_, range) in &matched_buckets {
            assert!(
                waves.iter().any(|w| overlaps(w, range)),
                "chunk 89's bucket {range:?} is requested: {waves:?}"
            );
        }
        assert!(
            !waves.iter().any(|w| matches!(w, DrivenWave::Pack(_))),
            "no pack wave: {waves:?}"
        );
        assert_eq!(
            hit_rows(&stepper.into_hits()),
            vec![(0, vec![13])],
            "the matched hit"
        );
    }

    /// Case 3: a short boundary needle that crosses the 8 KiB chunk edge between chunks 88 and 89 of row 45's nested
    /// `messages.content` (the needle is the last 12 bytes of chunk 88 and the first 12 of chunk 89). Site 4 reads the
    /// candidate block and its ancestor header; Site 5 yields the FlatEdgeTable range as one `.ctpk` wave, and the
    /// edge match yields row 45. The fixture also covers `feed_cetra` while awaiting pack bytes (Corrupt, state
    /// restored).
    #[test]
    fn cr01_stepper_nested_short_boundary_edge_table_and_ancestor_waves() {
        use super::Cr01ColEvalWave;
        use crate::bitmap::Bitmap;
        use crate::payload::search::Cr01PackPlan;
        use std::sync::Arc;

        use crate::payload::search::{Cr01BoundaryPlan, prepare_cr01_pack_plan};

        let f = nested_wave_fixture(true, None);
        let pack = standalone_pack(f.pack_bytes.clone());
        let chunks = pack.read_chunks(&[88, 89]).unwrap();
        let mut needle = chunks[&88][chunks[&88].len() - 12..].to_vec();
        needle.extend_from_slice(&chunks[&89][..12]);
        let rg = 1usize;
        let cidx = f
            .reader
            .meta()
            .resolve_field_path("messages.content")
            .unwrap()
            .unwrap()
            .phys_col_id;
        let plan = Arc::new(
            prepare_cr01_pack_plan(
                &standalone_pack(f.pack_bytes.clone()),
                &needle,
                false,
                1,
                None,
            )
            .unwrap()
            .expect("CR01 pack plan"),
        );
        assert!(matches!(
            plan.as_ref(),
            Cr01PackPlan::Short {
                boundary: Cr01BoundaryPlan::Candidates { .. },
                ..
            }
        ));
        // The edge table range is read from a fresh pack: the stepper's own pack caches it once installed.
        let edge = standalone_pack(f.pack_bytes.clone())
            .plan_edge_table_range()
            .unwrap()
            .expect("edge table range");
        let pack = standalone_pack(f.pack_bytes.clone());
        f.tap.log.lock().unwrap().clear();
        // Row 45 is local row 13 of row group 1, mini-block 0 (rows 32..48).
        let row13 = Bitmap::from_bools(&(0..16).map(|i| i == 13).collect::<Vec<_>>());
        let mut stepper =
            cr01_stepper_at(&f.reader, &pack, rg, cidx, &needle, plan, vec![(0, row13)]);

        let mut waves = Vec::new();
        let mut misuse_checked = false;
        loop {
            match stepper.step(&f.reader, &pack, None).unwrap() {
                Cr01ColEvalWave::NeedCetraRanges(ranges) => {
                    waves.push(DrivenWave::Cetra(range_pairs(&ranges)));
                    let bufs = f.reader.reader.read_ranges(&ranges).unwrap();
                    stepper.feed_cetra(bufs).unwrap();
                }
                Cr01ColEvalWave::NeedPackRanges(ranges) => {
                    if !misuse_checked {
                        // Case 6: feed_cetra while awaiting pack is Corrupt, and the wave is still the same.
                        assert!(stepper.feed_cetra(Vec::new()).is_err());
                        let again = match stepper.step(&f.reader, &pack, None).unwrap() {
                            Cr01ColEvalWave::NeedPackRanges(r) => r,
                            other => panic!("after misuse the pack wave is {other:?}"),
                        };
                        assert_eq!(again, ranges, "misuse restores the awaiting pack wave");
                        misuse_checked = true;
                    }
                    waves.push(DrivenWave::Pack(range_pairs(&ranges)));
                    let bufs = pack.read_pack_ranges_raw(&ranges).unwrap();
                    stepper.feed_pack(bufs).unwrap();
                }
                Cr01ColEvalWave::Done => break,
            }
        }
        assert!(misuse_checked, "the stepper reached the pack wave");

        assert_eq!(
            waves.last(),
            Some(&DrivenWave::Pack(vec![(edge.start, edge.end)]))
        );
        assert_eq!(
            waves
                .iter()
                .filter(|w| matches!(w, DrivenWave::Pack(_)))
                .count(),
            1,
            "one pack wave: the edge table"
        );
        let cetra: Vec<(u64, u64)> = waves
            .iter()
            .filter_map(|w| match w {
                DrivenWave::Cetra(r) => Some(r.clone()),
                DrivenWave::Pack(_) => None,
            })
            .flatten()
            .collect();
        let (anc, _varlen) = f
            .reader
            .meta()
            .ancestor_headers_for_pidx(cidx)
            .expect("ancestor headers");
        assert!(!anc.is_empty(), "nested column has ancestor headers");
        for h in anc {
            let want = full_block_range_at(&f.reader, h, rg, 0);
            assert!(
                cetra.contains(&want),
                "ancestor {h} block {want:?} read: {waves:?}"
            );
        }
        assert!(
            cetra.contains(&full_block_range_at(&f.reader, cidx, rg, 0)),
            "candidate block read"
        );
        assert_eq!(hit_rows(&stepper.into_hits()), vec![(0, vec![13])]);
    }

    /// Case 4: a multi-chunk long needle (the last 60 bytes of chunk 88 and the first 60 of chunk 89, so the match is
    /// rebuilt across the edge), a dict-compressed pack reopened from its TOC without the inline dictionary (the
    /// trailing dictionary is part of the frame wave), and the `MAX_BATCH_DECODED_BYTES` rejection through an
    /// inflated `raw_len` in a cloned pack TOC.
    #[test]
    fn cr01_stepper_long_multi_chunk_trailing_dict_and_budget_rejection() {
        use crate::FormatError;
        use crate::bitmap::Bitmap;
        use crate::payload::search::Cr01PackPlan;
        use std::sync::Arc;

        use crate::payload::search::prepare_cr01_pack_plan;

        // (a) Multi-chunk long needle.
        let f = nested_wave_fixture(true, None);
        let pack = standalone_pack(f.pack_bytes.clone());
        let chunks = pack.read_chunks(&[88, 89]).unwrap();
        let (c88, c89) = (&chunks[&88], &chunks[&89]);
        let mut long = c88[c88.len() - 60..].to_vec();
        long.extend_from_slice(&c89[..60]);
        let cidx = f
            .reader
            .meta()
            .resolve_field_path("messages.content")
            .unwrap()
            .unwrap()
            .phys_col_id;
        let plan = Arc::new(
            prepare_cr01_pack_plan(
                &standalone_pack(f.pack_bytes.clone()),
                &long,
                false,
                1,
                None,
            )
            .unwrap()
            .expect("CR01 pack plan"),
        );
        assert!(
            matches!(plan.as_ref(), Cr01PackPlan::Long { .. }),
            "(a) long plan"
        );
        let pack = standalone_pack(f.pack_bytes.clone());
        let row13 = Bitmap::from_bools(&(0..16).map(|i| i == 13).collect::<Vec<_>>());
        let mut stepper = cr01_stepper_at(&f.reader, &pack, 1, cidx, &long, plan, vec![(0, row13)]);
        let waves = drive_cr01(&mut stepper, &f.reader, &pack);
        assert_eq!(
            hit_rows(&stepper.into_hits()),
            vec![(0, vec![13])],
            "(a) multi-chunk hit"
        );
        assert!(
            matches!(waves.last(), Some(DrivenWave::Pack(r)) if !r.is_empty()),
            "(a) the frames of the chunks come from the pack last: {waves:?}"
        );

        // (b) Dict-compressed pack with a trailing dictionary: a cold pack reopened from the TOC of a fresh open.
        let flat = cr01_wave_fixture(true, true);
        let needle_long = format!("EXT_CR01_HIT_MARKER_{}", "payload_pad_".repeat(8)).into_bytes();
        let pack = standalone_pack(flat.pack_bytes.clone());
        let plan = Arc::new(
            prepare_cr01_pack_plan(&pack, &needle_long, false, 1, None)
                .unwrap()
                .expect("CR01 pack plan"),
        );
        let Cr01PackPlan::Long { cand_cids } = plan.as_ref() else {
            panic!("(b) long plan");
        };
        let (groups, ranges, _dict, trailing) = standalone_pack(flat.pack_bytes.clone())
            .prepare_frame_chunk_groups(cand_cids)
            .unwrap();
        assert!(
            trailing,
            "(b) the dictionary is a trailing range of a cold pack"
        );
        assert_eq!(
            ranges.len(),
            groups.len() + 1,
            "(b) frames plus the trailing dictionary"
        );
        let row1 = Bitmap::from_bools(&(0..8192).map(|i| i == 1).collect::<Vec<_>>());
        let pack = standalone_pack(flat.pack_bytes.clone());
        let mut stepper = cr01_stepper(
            &flat.reader,
            &pack,
            &needle_long,
            plan,
            vec![(0, row1.clone())],
        );
        let waves = drive_cr01(&mut stepper, &flat.reader, &pack);
        assert_eq!(
            waves.last(),
            Some(&DrivenWave::Pack(range_pairs(&ranges))),
            "(b) the frame wave is the frame ranges plus the trailing dictionary"
        );
        assert_eq!(
            hit_rows(&stepper.into_hits()),
            vec![(0, vec![1])],
            "(b) dict hit"
        );

        // (c) Budget: every chunk's raw_len is inflated past MAX_BATCH_DECODED_BYTES in a cloned TOC.
        let plain = cr01_wave_fixture(true, false);
        let plan = Arc::new(
            prepare_cr01_pack_plan(
                &standalone_pack(plain.pack_bytes.clone()),
                &needle_long,
                false,
                1,
                None,
            )
            .unwrap()
            .expect("CR01 pack plan"),
        );
        let mut toc = standalone_pack(plain.pack_bytes.clone()).toc().clone();
        for chunk in toc.chunks.iter_mut() {
            chunk.raw_len = u32::try_from(crate::format::MAX_BATCH_DECODED_BYTES + 1).unwrap();
        }
        let inflated = crate::payload::pack::ChunkPackReader::open_with_toc(
            WaveTapReader::new(plain.pack_bytes.clone(), false) as Arc<dyn crate::io::RangeReader>,
            Arc::new(toc),
        )
        .unwrap();
        let mut stepper = cr01_stepper(
            &plain.reader,
            &inflated,
            &needle_long,
            plan,
            vec![(0, row1)],
        );
        let (waves, result) = try_drive_cr01(&mut stepper, &plain.reader, &inflated);
        assert!(
            matches!(result, Err(FormatError::BoundsExceeded { .. })),
            "(c) budget rejection, got {result:?}"
        );
        assert!(
            waves.iter().all(|w| matches!(w, DrivenWave::Cetra(_))),
            "(c) rejected before any frame read: {waves:?}"
        );
    }

    /// Site 5 long checks the budget before the cancel check, as the old `read_chunks_as_bytes` path did: with
    /// cancel set, an over-budget plan fails with `BoundsExceeded`, and a within-budget plan fails with
    /// `Cancelled` before any pack wave.
    #[test]
    fn cr01_stepper_long_budget_runs_before_cancel() {
        use crate::FormatError;
        use crate::bitmap::Bitmap;
        use crate::hooks::{AtomicCancelFlag, CancelFlag};
        use crate::payload::search::prepare_cr01_pack_plan;
        use std::sync::Arc;

        let plain = cr01_wave_fixture(true, false);
        let needle_long = format!("EXT_CR01_HIT_MARKER_{}", "payload_pad_".repeat(8)).into_bytes();
        let plan = Arc::new(
            prepare_cr01_pack_plan(
                &standalone_pack(plain.pack_bytes.clone()),
                &needle_long,
                false,
                1,
                None,
            )
            .unwrap()
            .expect("CR01 pack plan"),
        );
        let row1 = || {
            vec![(
                0,
                Bitmap::from_bools(&(0..8192).map(|i| i == 1).collect::<Vec<_>>()),
            )]
        };
        let cancelled = AtomicCancelFlag::new();
        cancelled.cancel();
        let flag: Arc<dyn CancelFlag> = Arc::new(cancelled);

        // Over budget: every chunk's raw_len is inflated past MAX_BATCH_DECODED_BYTES in a cloned TOC.
        let mut toc = standalone_pack(plain.pack_bytes.clone()).toc().clone();
        for chunk in toc.chunks.iter_mut() {
            chunk.raw_len = u32::try_from(crate::format::MAX_BATCH_DECODED_BYTES + 1).unwrap();
        }
        let inflated = crate::payload::pack::ChunkPackReader::open_with_toc(
            WaveTapReader::new(plain.pack_bytes.clone(), false) as Arc<dyn crate::io::RangeReader>,
            Arc::new(toc),
        )
        .unwrap();
        let mut stepper = cr01_stepper(
            &plain.reader,
            &inflated,
            &needle_long,
            Arc::clone(&plan),
            row1(),
        );
        stand_at_long_frames(&mut stepper, &plain.reader, &inflated);
        assert!(
            matches!(
                stepper.step(&plain.reader, &inflated, Some(&flag)),
                Err(FormatError::BoundsExceeded { .. })
            ),
            "over budget and cancelled: the budget error comes first"
        );

        // Within budget and cancelled: Cancelled comes before the pack wave of the frames.
        let pack = standalone_pack(plain.pack_bytes.clone());
        let mut stepper = cr01_stepper(&plain.reader, &pack, &needle_long, plan, row1());
        stand_at_long_frames(&mut stepper, &plain.reader, &pack);
        assert!(
            matches!(
                stepper.step(&plain.reader, &pack, Some(&flag)),
                Err(FormatError::Cancelled)
            ),
            "within budget and cancelled: Cancelled before any pack wave"
        );
    }

    /// Test 5 of the plan: the inline fast path reads no `.cetra` range for blocks whose narrow trigram blooms reject
    /// the needle, and reads the split-inline prefixes for the same blocks when the needle is present (control).
    #[test]
    fn inline_fast_path_stepper_prunes_blocks_by_narrow_trigram_blooms() {
        use crate::bitmap::Bitmap;
        use crate::reader::eval::{BlockCacheReader, CetraRangesWave, InlineFastPathStepper};
        use std::collections::HashMap;
        use std::sync::Arc;

        let Cr01Fixture {
            reader, tap, pack, ..
        } = cr01_wave_fixture(true, false);
        reader.ensure_lazy_indexes_loaded(&[], &[3], &[]).unwrap();
        tap.log.lock().unwrap().clear();
        let rg0 = reader.meta().rg_blocks(0, 0);
        let rg3 = reader.meta().rg_blocks(3, 0);
        let tasks = || {
            (0..8)
                .map(|mb| {
                    let rows = rg0[mb].row_count as usize;
                    (mb, 3, mb, rows, rg3[mb], Bitmap::new_ones(rows))
                })
                .collect::<Vec<_>>()
        };
        let stepper_for = |needle: &[u8]| {
            InlineFastPathStepper::new(
                &reader,
                0,
                needle.to_vec(),
                false,
                vec![pack.toc().chunks.len()],
                vec![pack.postscript().edge_table_len > 0],
                BlockCacheReader::Map {
                    primary: Arc::new(HashMap::new()),
                    fallback: None,
                    missing_reason: "test: block not loaded",
                    overflow_reason: "test: block range overflow",
                },
                1,
                tasks(),
                true,
                true,
                None,
            )
            .unwrap()
        };

        // The needle's trigrams are absent from every narrow bloom: no item survives, nothing is read.
        let mut absent = stepper_for(b"ZQXJKV");
        assert!(
            matches!(absent.step(&reader, None).unwrap(), CetraRangesWave::Done),
            "pruned to Done"
        );
        assert!(
            tap.log.lock().unwrap().is_empty(),
            "pruned blocks read no range"
        );

        // Control: a needle present in the split-inline blocks is read as prefixes.
        let mut present = stepper_for(b"$inline~prefix@hit#marker!");
        assert!(
            matches!(present.step(&reader, None).unwrap(), CetraRangesWave::NeedCetraRanges(r) if !r.is_empty()),
            "present needle reads prefixes"
        );
    }

    #[test]
    fn inline_fast_path_stepper_fuses_full_and_partial_into_single_wave() {
        use crate::FormatError;
        use crate::WriteProfile;
        use crate::bitmap::Bitmap;
        use crate::column::{
            DecodedBatch, DecodedColumn, DecodedFlat, DecodedFlatColumn, Utf8Buffer,
        };
        use crate::io::RangeReader;
        use crate::payload::pack::ChunkPackBuilder;
        use crate::reader::CetraReader;
        use crate::reader::eval::{BlockCacheReader, CetraRangesWave, InlineFastPathStepper};
        use crate::types::{FormatField, FormatSchema, PhysicalType};
        use crate::writer::CetraWriter;
        use std::collections::HashMap;
        use std::sync::Arc;

        let schema = FormatSchema::try_new_arc(vec![
            FormatField::new("id", PhysicalType::Int64, false),
            FormatField::new("input", PhysicalType::Utf8, true),
        ])
        .unwrap();
        let n = 128usize;
        let ids: Vec<i64> = (0..n as i64).collect();
        let pad_10k = "external_chunk_pad_".repeat(600);
        let mut inputs = Vec::with_capacity(n);
        for i in 0..n {
            if i == 1 {
                inputs.push(format!("EXT_CHUNK_{pad_10k}"));
            } else if i == 5 || i == 64 {
                inputs.push("$inline~prefix@hit#marker!".to_owned());
            } else {
                inputs.push(format!("short_inline_row_{i:03}"));
            }
        }
        let batch = DecodedBatch::try_new_all(
            Arc::clone(&schema),
            vec![
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(DecodedFlat::Int64(ids), None).unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Utf8(
                            Utf8Buffer::try_from_slices(inputs.iter().map(String::as_str)).unwrap(),
                        ),
                        None,
                    )
                    .unwrap(),
                ),
            ],
            n,
        )
        .unwrap();

        let pack_id = [0xA5u8; 16];
        let mut pb = ChunkPackBuilder::new(pack_id, make_opt_test_pack_opts());
        let mut opts = crate::writer::test_spans_write_options(WriteProfile::L1Compact);
        opts.pack_id = Some(pack_id);
        opts.mini_block_size = 64;
        opts.row_group_size = 128;
        opts.payload_cols = vec!["input".to_owned()];
        let mut file_bytes = Vec::new();
        {
            let mut w = CetraWriter::new(
                std::io::Cursor::new(&mut file_bytes),
                Arc::clone(&schema),
                opts,
                Some(&mut pb),
            )
            .unwrap();
            w.write_batch(&batch).unwrap();
            w.finish().unwrap();
        }
        let mut pack_bytes = Vec::new();
        pb.finish(&mut pack_bytes).unwrap();
        let pack = standalone_pack(bytes::Bytes::from(pack_bytes.clone()));
        let mut resolver = crate::reader::InMemoryPackResolver::new();
        resolver.insert_bytes(pack_id, pack_bytes).unwrap();
        let resolver: Arc<dyn crate::reader::PackResolver> = Arc::new(resolver);

        let tap = WaveTapReader::new(bytes::Bytes::from(file_bytes), true);
        let opened = CetraReader::open(
            Arc::clone(&tap) as Arc<dyn RangeReader>,
            Some(Arc::clone(&resolver)),
        )
        .unwrap();
        let reader = CetraReader::open_with_shared_meta_staged(
            Arc::clone(&tap) as Arc<dyn RangeReader>,
            Arc::clone(&opened.meta),
            Some(resolver),
            None,
            true,
        )
        .unwrap();
        reader.ensure_lazy_indexes_loaded(&[], &[1], &[]).unwrap();
        tap.log.lock().unwrap().clear();

        let rg0 = reader.meta().rg_blocks(0, 0);
        let rg1 = reader.meta().rg_blocks(1, 0);
        // MB 0 has both external (row 1) and inline rows -> split-inline (`partial_ranges`).
        // MB 1 has only short inline rows (no external chunks) -> non-split-inline (`missing_full`).
        assert!(
            rg1[0].payload_split_inline_prefix_len().unwrap().is_some(),
            "MB 0 must be split-inline"
        );
        assert!(
            rg1[1].payload_split_inline_prefix_len().unwrap().is_none(),
            "MB 1 must be a full non-split-inline block"
        );

        let tasks = vec![0usize, 1]
            .into_iter()
            .enumerate()
            .map(|(pos, mb)| {
                let rows = rg0[mb].row_count as usize;
                (pos, 1, mb, rows, rg1[mb], Bitmap::new_ones(rows))
            })
            .collect::<Vec<_>>();

        let empty_cache = BlockCacheReader::Map {
            primary: Arc::new(HashMap::new()),
            fallback: None,
            missing_reason: "test: block not loaded",
            overflow_reason: "test: block range overflow",
        };
        let make_stepper = || {
            InlineFastPathStepper::new(
                &reader,
                0,
                b"$inline~prefix@hit#marker!".to_vec(),
                false,
                vec![pack.toc().chunks.len()],
                vec![pack.postscript().edge_table_len > 0],
                empty_cache.clone(),
                1,
                tasks.clone(),
                true,
                true,
                None,
            )
            .unwrap()
        };

        let mut stepper = make_stepper();
        let expected_partial = split_prefix_range_at(&reader, 1, 0, 0);
        let expected_full = full_block_range_at(&reader, 1, 0, 1);

        // Wave 1 must fuse BOTH the missing full block and the split-inline prefix into a single wave.
        let ranges = match stepper.step(&reader, None).unwrap() {
            CetraRangesWave::NeedCetraRanges(r) => r,
            CetraRangesWave::Done => panic!("expected fused NeedCetraRanges wave"),
        };
        assert_eq!(
            ranges,
            vec![
                expected_full.0..expected_full.1,
                expected_partial.0..expected_partial.1,
            ],
            "fused wave must contain both full block and split-inline prefix in one wave"
        );

        // Idempotent re-poll returns the exact same fused wave.
        let ranges_again = match stepper.step(&reader, None).unwrap() {
            CetraRangesWave::NeedCetraRanges(r) => r,
            CetraRangesWave::Done => panic!("expected idempotent NeedCetraRanges wave"),
        };
        assert_eq!(ranges_again, ranges);

        let bufs = tap.read_ranges(&ranges).unwrap();
        stepper.feed(bufs).unwrap();

        // Next step must immediately reach Done with exact hits across both MBs.
        assert!(
            matches!(stepper.step(&reader, None).unwrap(), CetraRangesWave::Done),
            "expected Done immediately after feeding single fused wave"
        );
        let (hits, _) = stepper.into_result();
        assert_eq!(hit_rows(&hits), vec![(0, vec![5]), (1, vec![0])]);
        assert_eq!(
            *tap.log.lock().unwrap(),
            ranges,
            "only the 2 fused ranges must be read"
        );

        // Error path: wrong bufs.len() fails and sticks in Failed.
        let mut bad_stepper = make_stepper();
        let CetraRangesWave::NeedCetraRanges(_) = bad_stepper.step(&reader, None).unwrap() else {
            panic!("expected NeedCetraRanges");
        };
        assert!(matches!(
            bad_stepper.feed(Vec::new()),
            Err(FormatError::Corrupt {
                reason: "inline fast path range count mismatch"
            })
        ));
        assert!(matches!(
            bad_stepper.step(&reader, None),
            Err(FormatError::Corrupt {
                reason: "inline fast path stepper already failed"
            })
        ));
    }

    /// Waves of the CR01 stepper parity and wave-shape test (plan `2b-c.3`, Tests 1-6).
    #[test]
    fn cr01_col_eval_stepper_waves_split_inline_and_multi_target_parity() {
        use super::Cr01ColEvalWave;
        use crate::FormatError;
        use crate::bitmap::Bitmap;
        use crate::hooks::CancelFlag;
        use crate::payload::search::{Cr01PackPlan, prepare_cr01_pack_plan};
        use std::sync::Arc;

        let Cr01Fixture {
            reader, tap, pack, ..
        } = cr01_wave_fixture(true, false);
        let needle_inline = b"$inline~prefix@hit#marker!".to_vec();
        let needle_short = b"EXT_CR01_HIT_MARKER".to_vec();
        let needle_long = format!("EXT_CR01_HIT_MARKER_{}", "payload_pad_".repeat(8)).into_bytes();
        let plan_for = |needle: &[u8]| {
            Arc::new(
                prepare_cr01_pack_plan(&pack, needle, false, 1, None)
                    .unwrap()
                    .expect("CR01 pack plan"),
            )
        };
        let row1_only = || Bitmap::from_bools(&(0..8192).map(|i| i == 1).collect::<Vec<_>>());

        // Test 1: the inline needle sits in two inline rows (MB 0 row 2048, MB 4 row 0). Only the two
        // split-inline prefixes are read, in one exact wave, never a full block, and never the CR01 header.
        let plan1 = plan_for(&needle_inline);
        let mut stepper = cr01_stepper(
            &reader,
            &pack,
            &needle_inline,
            plan1,
            vec![(0, Bitmap::new_ones(8192)), (4, Bitmap::new_ones(8192))],
        );
        let waves = drive_cr01(&mut stepper, &reader, &pack);
        assert_eq!(
            waves,
            vec![DrivenWave::Cetra(vec![
                split_prefix_range_at(&reader, 3, 0, 0),
                split_prefix_range_at(&reader, 3, 0, 4),
            ])],
            "test 1: split-inline prefixes only"
        );
        assert_eq!(
            hit_rows(&stepper.into_hits()),
            vec![(0, vec![2048]), (1, vec![0])],
            "test 1: inline hits"
        );

        // Test 2: row 1 (external payload) is the only remaining row of MB 0, and the short needle matches its
        // chunk. The waves are the prefix, the CR01 header, then the bucket of the matched chunk. The matched
        // rows clear the only remaining row, so the boundary candidates are never looked up.
        let plan2 = plan_for(&needle_short);
        let mut stepper =
            cr01_stepper(&reader, &pack, &needle_short, plan2, vec![(0, row1_only())]);
        let waves2 = drive_cr01(&mut stepper, &reader, &pack);
        // The CR01 header of this fixture is inline (no header wave); the matched chunk's bucket is the second wave.
        assert_eq!(
            waves2.len(),
            2,
            "test 2: prefix then one bucket wave: {waves2:?}"
        );
        assert_eq!(
            waves2[0],
            DrivenWave::Cetra(vec![split_prefix_range_at(&reader, 3, 0, 0)])
        );
        let (sec_start, sec_end) = cr01_section_range_of(&reader, 3);
        match &waves2[1] {
            DrivenWave::Cetra(r) => assert!(
                r.len() == 1 && r[0].0 >= sec_start && r[0].1 <= sec_end,
                "test 2: bucket range {r:?} outside CR01 section"
            ),
            other => panic!("test 2: bucket wave is {other:?}"),
        }
        assert_eq!(
            hit_rows(&stepper.into_hits()),
            vec![(0, vec![1])],
            "test 2: hit"
        );
        // Exact reads and coalesced reads of the same buckets emit the same single-bucket wave.
        let Cr01Fixture {
            reader: reader_c,
            pack: pack_c,
            ..
        } = cr01_wave_fixture(false, false);
        let mut stepper_c = cr01_stepper(
            &reader_c,
            &pack_c,
            &needle_short,
            plan_for(&needle_short),
            vec![(0, row1_only())],
        );
        let waves2_c = drive_cr01(&mut stepper_c, &reader_c, &pack_c);
        assert_eq!(waves2, waves2_c, "test 2: exact and coalesced waves match");

        // Test 6: step idempotency while awaiting, cross-target misuse, wrong feed shape (sticky Failed) and
        // the privacy-safe Debug output.
        let mut stepper = cr01_stepper(
            &reader,
            &pack,
            &needle_short,
            plan_for(&needle_short),
            vec![(0, row1_only())],
        );
        let log_before = tap.log.lock().unwrap().len();
        let first = match stepper.step(&reader, &pack, None).unwrap() {
            Cr01ColEvalWave::NeedCetraRanges(r) => r,
            other => panic!("test 6: first wave is {other:?}"),
        };
        let again = match stepper.step(&reader, &pack, None).unwrap() {
            Cr01ColEvalWave::NeedCetraRanges(r) => r,
            other => panic!("test 6: re-step is {other:?}"),
        };
        assert_eq!(
            first, again,
            "test 6: step while awaiting returns the same wave"
        );
        assert_eq!(
            tap.log.lock().unwrap().len(),
            log_before,
            "test 6: no read while awaiting"
        );
        assert!(
            stepper.feed_pack(Vec::new()).is_err(),
            "test 6: feed_pack while awaiting cetra"
        );
        let again2 = match stepper.step(&reader, &pack, None).unwrap() {
            Cr01ColEvalWave::NeedCetraRanges(r) => r,
            other => panic!("test 6: after misuse is {other:?}"),
        };
        assert_eq!(first, again2, "test 6: misuse restores the awaiting state");
        let bufs = reader.reader.read_ranges(&first).unwrap();
        assert!(
            stepper
                .feed_cetra(vec![bufs[0].clone(), bufs[0].clone()])
                .is_err(),
            "test 6: wrong buffer count"
        );
        assert!(
            stepper.step(&reader, &pack, None).is_err(),
            "test 6: Failed is sticky"
        );
        let debug = format!("{stepper:?}");
        assert!(
            debug.contains("Cr01ColEvalStepper"),
            "test 6: debug names the stepper"
        );
        assert!(
            !debug.contains("EXT_CR01"),
            "test 6: debug never prints needle bytes"
        );

        // Test 6 (cancel): a flag raised between two waves stops the stepper with Cancelled, then sticks.
        let mut stepper = cr01_stepper(
            &reader,
            &pack,
            &needle_short,
            plan_for(&needle_short),
            vec![(0, row1_only())],
        );
        let atomic = Arc::new(crate::hooks::AtomicCancelFlag::new());
        let flag: Arc<dyn CancelFlag> = atomic.clone();
        let Cr01ColEvalWave::NeedCetraRanges(first) =
            stepper.step(&reader, &pack, Some(&flag)).unwrap()
        else {
            panic!("test 6: cancel run starts with a cetra wave");
        };
        let bufs = reader.reader.read_ranges(&first).unwrap();
        stepper.feed_cetra(bufs).unwrap();
        atomic.cancel();
        assert!(
            matches!(
                stepper.step(&reader, &pack, Some(&flag)),
                Err(FormatError::Cancelled)
            ),
            "test 6: cancel between waves"
        );
        assert!(
            stepper.step(&reader, &pack, Some(&flag)).is_err(),
            "test 6: cancelled stepper is Failed"
        );

        // Test 4: the long needle (66+ bytes) takes the CR01 long path: the candidate block is read in full, then
        // the frames of its chunk come from the pack in one wave.
        let plan4 = plan_for(&needle_long);
        assert!(
            matches!(plan4.as_ref(), Cr01PackPlan::Long { .. }),
            "test 4: long plan"
        );
        let mut stepper = cr01_stepper(&reader, &pack, &needle_long, plan4, vec![(0, row1_only())]);
        let waves4 = drive_cr01(&mut stepper, &reader, &pack);
        assert_eq!(
            waves4.get(2),
            Some(&DrivenWave::Cetra(vec![full_block_range_at(
                &reader, 3, 0, 0
            )])),
            "test 4: candidate block read in full: {waves4:?}"
        );
        assert!(
            matches!(waves4.last(), Some(DrivenWave::Pack(_))),
            "test 4: frames from the pack last: {waves4:?}"
        );
        assert_eq!(
            hit_rows(&stepper.into_hits()),
            vec![(0, vec![1])],
            "test 4: long hit"
        );
    }

    #[test]
    fn sparse_utf8_raw_substring_pushdown_case_sensitive_and_ilike() {
        use crate::bitmap::Bitmap;
        use crate::codec::{ZonePred, ZoneValue, zone_map_always_matches};
        use crate::column::{DecodedBatch, DecodedColumn, DecodedFlat, DecodedFlatColumn};
        use crate::format::{
            BLOCK_FLAG_HAS_NULLS, BLOCK_FRAME_HEADER_LEN, Encoding, MAX_BLOCK_RAW_BYTES,
            read_framed_block,
        };
        use crate::io::{RangeReader, SliceReader};
        use crate::reader::{CetraReader, ScanRequest, SubstringQuery};
        use crate::sans_io::{IoTarget, ScanMachine, ScanStep};
        use crate::types::{FormatField, FormatSchema, PhysicalType};
        use crate::{AsyncCetraReader, AsyncSliceReader, WriteProfile};
        use std::io::Cursor;
        use std::sync::Arc;

        let n = 512usize;
        let mb_size = 128usize;
        let schema = FormatSchema::try_new_arc(vec![
            FormatField::new("id", PhysicalType::Int64, false),
            FormatField::new("ts", PhysicalType::timestamp_utc(), false),
            FormatField::new("fsst_msg", PhysicalType::Utf8, true),
            FormatField::new("plain_msg", PhysicalType::Utf8, true),
            FormatField::new("same_prefix", PhysicalType::Utf8, true),
        ])
        .unwrap();

        let ids: Vec<i64> = (0..n as i64).collect();
        let ts_vals: Vec<i64> = (0..n as i64)
            .map(|i| 1_700_000_000_000 + i * 1_000)
            .collect();

        let mut fsst_vals: Vec<Option<String>> = vec![None; n];
        let mut plain_vals: Vec<Option<String>> = vec![None; n];
        let mut prefix_vals: Vec<Option<String>> = vec![None; n];

        let mut expected_non_null_ids = Vec::new();
        let mut expected_fsst_like = Vec::new();
        let mut expected_fsst_ilike = Vec::new();
        let mut expected_plain_like_cafe = Vec::new();
        let mut expected_plain_ilike_cafe = Vec::new();

        for r in (0..n).step_by(20) {
            expected_non_null_ids.push(r as i64);
            let fsst_s = if r % 40 == 0 {
                expected_fsst_like.push(r as i64);
                expected_fsst_ilike.push(r as i64);
                format!(
                    "https://api.example.com/v1/traces/AlphaNeedle/{r:04}/completion_payload_shared"
                )
            } else if r == 20 || r == 180 {
                expected_fsst_ilike.push(r as i64);
                format!(
                    "https://api.example.com/v1/traces/alphaneedle/{r:04}/completion_payload_shared"
                )
            } else {
                format!(
                    "https://api.example.com/v1/traces/BetaOther/{r:04}/completion_payload_shared"
                )
            };
            fsst_vals[r] = Some(fsst_s);

            // > 2.8 KiB per non-null row -> > 16 KiB per 128-row mini-block so encode_rle_inner uses Plain.
            let filler = "x".repeat(2_800);
            let plain_s = if r == 20 || r == 260 {
                expected_plain_like_cafe.push(r as i64);
                expected_plain_ilike_cafe.push(r as i64);
                format!("row_{r:04}_CAFÉ_marker_{filler}")
            } else if r == 60 || r == 300 {
                expected_plain_ilike_cafe.push(r as i64);
                format!("row_{r:04}_café_marker_{filler}")
            } else {
                format!("row_{r:04}_plain_marker_{filler}")
            };
            plain_vals[r] = Some(plain_s);

            prefix_vals[r] = Some(format!("SHARED_PREFIX_ONLY_{r:04}"));
        }

        let batch = DecodedBatch::try_new_all(
            Arc::clone(&schema),
            vec![
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(DecodedFlat::Int64(ids), None).unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Timestamp {
                            values: ts_vals,
                            unit: crate::types::TimeUnit::Nanosecond,
                            tz: Some("UTC".to_owned()),
                        },
                        None,
                    )
                    .unwrap(),
                ),
                opt_utf8_col(&fsst_vals),
                opt_utf8_col(&plain_vals),
                opt_utf8_col(&prefix_vals),
            ],
            n,
        )
        .unwrap();

        let mut opts = crate::writer::WriteOptions::new(WriteProfile::L1Compact);
        opts.mini_block_size = mb_size;
        let mut cetra_bytes = Vec::new();
        let mut writer = crate::writer::CetraWriter::new(
            Cursor::new(&mut cetra_bytes),
            Arc::clone(&schema),
            opts,
            None,
        )
        .unwrap();
        writer.write_batch(&batch).unwrap();
        writer.finish().unwrap();

        let slice_reader = Arc::new(SliceReader::new(cetra_bytes.clone()));
        let reader = Arc::new(CetraReader::open(slice_reader.clone(), None).unwrap());

        // Verify fsst_msg uses Sparse(Fsst), plain_msg uses Sparse(Plain), and zone_map_always_matches is false.
        let fsst_col_idx = schema.index_of("fsst_msg").unwrap();
        let plain_col_idx = schema.index_of("plain_msg").unwrap();
        let prefix_col_idx = schema.index_of("same_prefix").unwrap();
        for (col_idx, expected_inner) in [
            (fsst_col_idx, Encoding::Fsst),
            (plain_col_idx, Encoding::Plain),
        ] {
            let blocks = reader.meta().rg_blocks(col_idx, 0);
            assert_eq!(blocks.len(), 4);
            for blk in blocks {
                assert_eq!(blk.encoding, Encoding::Sparse);
                assert_ne!(blk.block_flags & BLOCK_FLAG_HAS_NULLS, 0);
                assert!(!zone_map_always_matches(
                    blk,
                    &PhysicalType::Utf8,
                    &ZonePred::Prefix(b"".to_vec())
                ));
                assert!(!zone_map_always_matches(
                    blk,
                    &PhysicalType::Utf8,
                    &ZonePred::Eq(ZoneValue::Bytes(b"https://".to_vec()))
                ));
                let framed = slice_reader
                    .read_range(
                        blk.offset
                            ..blk.offset
                                + BLOCK_FRAME_HEADER_LEN as u64
                                + u64::from(blk.stored_len),
                    )
                    .unwrap();
                let (_, _, raw_body) = read_framed_block(&framed, MAX_BLOCK_RAW_BYTES).unwrap();
                let hdr = super::parse_sparse_header(
                    &raw_body,
                    blk.row_count as usize,
                    blk.block_flags,
                    &PhysicalType::Utf8,
                )
                .unwrap();
                assert_eq!(hdr.inner_enc, expected_inner);
            }
        }
        for blk in reader.meta().rg_blocks(prefix_col_idx, 0) {
            assert_eq!(blk.encoding, Encoding::Sparse);
            assert!(!zone_map_always_matches(
                blk,
                &PhysicalType::Utf8,
                &ZonePred::Prefix(b"SHARED_PREFIX".to_vec())
            ));
            assert!(!zone_map_always_matches(
                blk,
                &PhysicalType::Utf8,
                &ZonePred::Eq(ZoneValue::Bytes(b"SHARED_PREFIX_ONLY".to_vec()))
            ));
        }

        let run_scan_machine = |req: ScanRequest| -> Vec<DecodedBatch> {
            let mut machine =
                ScanMachine::new(Arc::new(reader.meta().clone()), false, None, req, false).unwrap();
            let mut out = Vec::new();
            loop {
                match machine.poll(None, None).unwrap() {
                    ScanStep::Done => return out,
                    ScanStep::Batch { batch, .. } => out.push(batch),
                    ScanStep::NeedRanges { requests, .. } => {
                        let responses = requests
                            .into_iter()
                            .map(|req| {
                                assert_eq!(req.target, IoTarget::Cetra);
                                let bufs = slice_reader.read_ranges(&req.ranges).unwrap();
                                (req.target, bufs)
                            })
                            .collect();
                        machine.feed_ranges(responses).unwrap();
                    }
                    ScanStep::NeedPackOpen { .. } => panic!("unexpected external pack"),
                }
            }
        };

        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let async_reader = rt
            .block_on(AsyncCetraReader::open(
                Arc::new(AsyncSliceReader::new(cetra_bytes.clone())),
                None,
            ))
            .unwrap();

        let queries = [
            (
                SubstringQuery::like("fsst_msg", "AlphaNeedle"),
                &expected_fsst_like,
            ),
            (
                SubstringQuery::ilike("fsst_msg", "alphaneedle"),
                &expected_fsst_ilike,
            ),
            (SubstringQuery::like("fsst_msg", ""), &expected_non_null_ids),
            (
                SubstringQuery::like("plain_msg", "CAFÉ"),
                &expected_plain_like_cafe,
            ),
            (
                SubstringQuery::ilike("plain_msg", "café"),
                &expected_plain_ilike_cafe,
            ),
            (
                SubstringQuery::like("plain_msg", ""),
                &expected_non_null_ids,
            ),
        ];

        for (sq, expected) in queries {
            let req = ScanRequest {
                projection: Some(vec![0, fsst_col_idx, plain_col_idx]),
                substrings: vec![vec![sq]],
                ..ScanRequest::default()
            };

            let got_scan = collect_i64_ids(&reader.scan(&req).unwrap());
            assert_eq!(&got_scan, expected);

            let mut iter = reader.scan_iter(req.clone()).unwrap();
            let mut iter_batches = Vec::new();
            while let Some(b) = iter.next_batch(None, None).unwrap() {
                iter_batches.push(b);
            }
            assert_eq!(&collect_i64_ids(&iter_batches), expected);

            let machine_batches = run_scan_machine(req.clone());
            assert_eq!(&collect_i64_ids(&machine_batches), expected);

            let stream_batches = rt.block_on(async {
                let mut stream = async_reader.scan_stream(req.clone()).unwrap();
                let mut out = Vec::new();
                while let Some(b) = stream.next_batch(None, None).await.unwrap() {
                    out.push(b);
                }
                out
            });
            assert_eq!(&collect_i64_ids(&stream_batches), expected);
        }

        // 0-hit query and take_rows parity.
        let zero_req = ScanRequest {
            projection: Some(vec![0]),
            substrings: vec![vec![SubstringQuery::like(
                "fsst_msg",
                "NON_EXISTENT_NEEDLE",
            )]],
            ..ScanRequest::default()
        };
        assert!(collect_i64_ids(&reader.scan(&zero_req).unwrap()).is_empty());
        assert!(collect_i64_ids(&run_scan_machine(zero_req)).is_empty());

        let take_rows = [511u64, 0, 1, 20, 60, 140, 20];
        let taken = reader.take_rows(&take_rows, None, 1).unwrap();
        assert_eq!(taken.len(), 1);
        for (pos, &orig_r) in [0usize, 1, 20, 60, 140, 511].iter().enumerate() {
            assert_eq!(
                taken[0].columns()[fsst_col_idx].get_scalar(pos).unwrap(),
                batch.columns()[fsst_col_idx].get_scalar(orig_r).unwrap()
            );
            assert_eq!(
                taken[0].columns()[plain_col_idx].get_scalar(pos).unwrap(),
                batch.columns()[plain_col_idx].get_scalar(orig_r).unwrap()
            );
        }

        // Direct eval_utf8_block_substring_raw edge cases: partial active_mask, disjoint active_mask,
        // all-zero active_mask, and corrupt inner_enc validation.
        let blk0 = &reader.meta().rg_blocks(fsst_col_idx, 0)[0];
        let framed0 = slice_reader
            .read_range(
                blk0.offset
                    ..blk0.offset + BLOCK_FRAME_HEADER_LEN as u64 + u64::from(blk0.stored_len),
            )
            .unwrap();
        let (_, _, raw0) = read_framed_block(&framed0, MAX_BLOCK_RAW_BYTES).unwrap();
        let mb_len = blk0.row_count as usize;
        let mut null_only_mask = Bitmap::new_zeroed(mb_len);
        let _ = null_only_mask.set(1, true);
        let bm_null_only = super::eval_utf8_block_substring_raw(
            &raw0,
            blk0,
            mb_len,
            &null_only_mask,
            b"",
            false,
            None,
            None,
        )
        .unwrap();
        assert!(bm_null_only.all_zeros());

        let zero_mask = Bitmap::new_zeroed(mb_len);
        assert!(
            super::eval_utf8_block_substring_raw(
                &raw0, blk0, mb_len, &zero_mask, b"Alpha", false, None, None,
            )
            .unwrap()
            .all_zeros()
        );

        let mut partial_mask = Bitmap::new_zeroed(mb_len);
        let _ = partial_mask.set(0, true);
        let _ = partial_mask.set(20, true);
        let bm_partial = super::eval_utf8_block_substring_raw(
            &raw0,
            blk0,
            mb_len,
            &partial_mask,
            b"AlphaNeedle",
            false,
            None,
            None,
        )
        .unwrap();
        assert!(bm_partial.get(0));
        assert!(!bm_partial.get(20));

        // Corrupt inner_enc (`ForBitpack`) on Sparse Utf8 block is rejected even when active_mask misses all rows.
        let mut corrupt_sparse = raw0.clone();
        let hdr0 = super::parse_sparse_header(&raw0, mb_len, blk0.block_flags, &PhysicalType::Utf8)
            .unwrap();
        let enc_offset = raw0.len() - hdr0.inner_body.len() - 1;
        corrupt_sparse[enc_offset] = Encoding::ForBitpack as u8;
        assert!(
            super::eval_utf8_block_substring_raw(
                &corrupt_sparse,
                blk0,
                mb_len,
                &null_only_mask,
                b"Alpha",
                false,
                None,
                None,
            )
            .is_err()
        );
    }
}

#[cfg(test)]
mod on_demand_split_tests {
    use super::*;
    use crate::format::{Codec, Encoding};

    fn blk(offset: u64, stored_len: u32) -> BlockEntry {
        BlockEntry {
            first_row: 0,
            row_count: 1,
            null_count: 0,
            offset,
            stored_len,
            raw_len: 0,
            encoding: Encoding::Const,
            codec: Codec::None,
            block_flags: 0,
            min_inline_len: 0,
            max_inline_len: 0,
            ext_flags: 0,
            reserved: [0; 2],
            min_inline: [0; 16],
            max_inline: [0; 16],
        }
    }

    fn key(b: &BlockEntry) -> (u64, u64) {
        (
            b.offset,
            b.offset + BLOCK_FRAME_HEADER_LEN as u64 + u64::from(b.stored_len),
        )
    }

    fn map_of(entries: &[((u64, u64), &'static [u8])]) -> HashMap<(u64, u64), Bytes> {
        entries
            .iter()
            .map(|&(k, v)| (k, Bytes::from_static(v)))
            .collect()
    }

    #[test]
    fn install_blocks_on_demand_preserves_primary_across_chained_waves() {
        let b1 = blk(0, 4);
        let b2 = blk(100, 4);
        let b3 = blk(200, 4);
        let (k1, k2, k3) = (key(&b1), key(&b2), key(&b3));

        // Wave 1: no fallback, so the new map chains the old primary as its fallback.
        let p0 = Arc::new(HashMap::new());
        let w0 = BlockCacheReader::Map {
            primary: Arc::clone(&p0),
            fallback: None,
            missing_reason: "missing",
            overflow_reason: "overflow",
        };
        let plan1 = plan_missing_blocks_on_demand(&[b1, b2], &w0).expect("wave 1 plan");
        assert_eq!(plan1.missing, vec![k1, k2]);
        assert!(plan1.carried_from_primary.is_empty());
        let r1 = install_blocks_on_demand(
            &w0,
            plan1.carried_from_primary,
            map_of(&[(k1, b"a"), (k2, b"b")]),
        );
        let BlockCacheReader::Map {
            primary: p1,
            fallback: fb1,
            ..
        } = &r1
        else {
            panic!("wave 1 must stay a Map");
        };
        assert!(fb1.as_ref().is_some_and(|f| Arc::ptr_eq(f, &p0)));
        assert_eq!(p1.len(), 2);

        // Wave 2: k1 is requested and already in primary, so it is carried. k2 is not requested and is
        // dropped from the new primary. The fallback stays the original p0.
        let plan2 = plan_missing_blocks_on_demand(&[b1, b3], &r1).expect("wave 2 plan");
        assert_eq!(plan2.missing, vec![k3]);
        assert_eq!(plan2.carried_from_primary.len(), 1);
        assert_eq!(plan2.carried_from_primary[0].0, k1);
        let r2 = install_blocks_on_demand(&r1, plan2.carried_from_primary, map_of(&[(k3, b"c")]));
        let BlockCacheReader::Map {
            primary: p2,
            fallback: fb2,
            ..
        } = &r2
        else {
            panic!("wave 2 must stay a Map");
        };
        assert!(fb2.as_ref().is_some_and(|f| Arc::ptr_eq(f, &p0)));
        assert_eq!(p2.get(&k1).map(|b| b.as_ref()), Some(&b"a"[..]));
        assert_eq!(p2.get(&k3).map(|b| b.as_ref()), Some(&b"c"[..]));
        assert!(!p2.contains_key(&k2));

        // Fallback None with a primary hit: nothing is carried, and the installer chains the primary.
        let pa = Arc::new(map_of(&[(k1, b"a")]));
        let wa = BlockCacheReader::Map {
            primary: Arc::clone(&pa),
            fallback: None,
            missing_reason: "missing",
            overflow_reason: "overflow",
        };
        let plan3 = plan_missing_blocks_on_demand(&[b1, b3], &wa).expect("chain plan");
        assert_eq!(plan3.missing, vec![k3]);
        assert!(plan3.carried_from_primary.is_empty());
        let rc = install_blocks_on_demand(&wa, plan3.carried_from_primary, map_of(&[(k3, b"c")]));
        let BlockCacheReader::Map {
            primary: pc,
            fallback: fbc,
            ..
        } = &rc
        else {
            panic!("chained wave must stay a Map");
        };
        assert!(fbc.as_ref().is_some_and(|f| Arc::ptr_eq(f, &pa)));
        assert_eq!(pc.len(), 1);
        assert!(pc.contains_key(&k3));

        // Slice: no planning and no installing.
        let slice = BlockCacheReader::Slice {
            base_offset: 0,
            bytes: Bytes::new(),
        };
        let plan_s = plan_missing_blocks_on_demand(&[b1], &slice).expect("slice plan");
        assert!(plan_s.missing.is_empty() && plan_s.carried_from_primary.is_empty());
        assert!(matches!(
            install_blocks_on_demand(&slice, Vec::new(), HashMap::new()),
            BlockCacheReader::Slice { .. }
        ));
    }

    #[test]
    fn unpack_split_inline_prefixes_validates_count_range_and_length() {
        let reversed = Range {
            start: 5u64,
            end: 3,
        };
        assert!(matches!(
            unpack_split_inline_prefixes(std::slice::from_ref(&(0u64..4)), Vec::new()),
            Err(FormatError::Corrupt {
                reason: "short range count on split-inline prefix read"
            })
        ));
        assert!(matches!(
            unpack_split_inline_prefixes(
                std::slice::from_ref(&reversed),
                vec![Bytes::from_static(b"abc")]
            ),
            Err(FormatError::Corrupt {
                reason: "invalid block range with start > end"
            })
        ));
        assert!(matches!(
            unpack_split_inline_prefixes(
                std::slice::from_ref(&(0u64..4)),
                vec![Bytes::from_static(b"abc")]
            ),
            Err(FormatError::Corrupt {
                reason: "short range read on split-inline prefix"
            })
        ));
        let map = unpack_split_inline_prefixes(
            std::slice::from_ref(&(0u64..4)),
            vec![Bytes::from_static(b"abcd")],
        )
        .expect("exact prefix map");
        assert_eq!(map.get(&(0, 4)).map(|b| b.as_ref()), Some(&b"abcd"[..]));
    }

    #[test]
    fn eval_fixed_binary_pred_matches_generic_eval_bytes_rows() {
        for width in [3u32, 8, 16] {
            let w = width as usize;
            let n = 131usize;
            let mut raw = Vec::with_capacity(n * w);
            for r in 0..n {
                for b in 0..w {
                    raw.push(((r * 7 + b * 13) % 251) as u8);
                }
            }
            let buf = crate::column::FixedBinaryBuffer::try_new(width, raw).expect("valid buf");
            let row0 = buf.get(0).expect("row0").to_vec();
            let row64 = buf.get(64).expect("row64").to_vec();
            let row130 = buf.get(130).expect("row130").to_vec();
            let short = vec![0xAAu8; w - 1];
            let long = vec![0xBBu8; w + 1];
            let (lo, hi) = if row0 <= row130 {
                (row0.clone(), row130.clone())
            } else {
                (row130.clone(), row0.clone())
            };
            let many_in: Vec<ZoneValue> = (0..12)
                .map(|i| ZoneValue::Bytes(buf.get(i * 10).expect("row").to_vec()))
                .chain(std::iter::once(ZoneValue::Bytes(short.clone())))
                .collect();
            let preds = vec![
                ZonePred::Eq(ZoneValue::Bytes(row64.clone())),
                ZonePred::Eq(ZoneValue::Bytes(short.clone())),
                ZonePred::Eq(ZoneValue::Bytes(long.clone())),
                ZonePred::Ne(ZoneValue::Bytes(row64.clone())),
                ZonePred::Ne(ZoneValue::Bytes(short.clone())),
                ZonePred::In(vec![
                    ZoneValue::Bytes(row0.clone()),
                    ZoneValue::Bytes(row64.clone()),
                    ZoneValue::Bytes(short.clone()),
                ]),
                ZonePred::In(many_in),
                ZonePred::Lt(ZoneValue::Bytes(row64.clone())),
                ZonePred::Le(ZoneValue::Bytes(row64.clone())),
                ZonePred::Gt(ZoneValue::Bytes(row64.clone())),
                ZonePred::Ge(ZoneValue::Bytes(row64.clone())),
                ZonePred::Between(ZoneValue::Bytes(lo), ZoneValue::Bytes(hi)),
                ZonePred::Prefix(row64[..2].to_vec()),
                ZonePred::Prefix(long),
            ];
            for pred in &preds {
                let fast = eval_fixed_binary_pred(&buf, pred);
                let slow = eval_bytes_rows(n, |r| buf.get(r), pred);
                assert_eq!(fast, slow, "mismatch for width={width}, pred={pred:?}");
            }
        }
    }
}
