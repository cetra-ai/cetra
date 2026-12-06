//! Phase 2 late materialization and `take_rows` mini-block decode helpers.

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;

use crate::FormatError;
use crate::bitmap::Bitmap;
use crate::codec::dict::FileDict;
use crate::codec::nested::{
    ShreddedSubCol, decode_shredded_list_header, decode_shredded_residual_block_keys_only,
    decode_shredded_residual_block_selected, decode_shredded_struct_header,
    decode_shredded_subcol_in_map_only, decode_shredded_subcol_selected, decode_single_map_key,
    strip_map_values_to_keys_only, unshred_map_keys_only_selected, unshred_map_selected,
};
use crate::codec::{
    decode_mini_block, decode_mini_block_selected, decode_mini_block_selected_parallel_bytes,
    decode_mini_block_take, decode_varlen_child_block, decode_varlen_child_block_take,
    validate_varlen_child_block_entry,
};
use crate::column::{
    DecodedBatch, DecodedColumn, DecodedFlat, DecodedFlatColumn, DecodedList, DecodedStruct,
    Selection,
};
use crate::format::{
    BLOCK_FLAG_FSST_SUBCHUNKED, BLOCK_FLAG_PLAIN_SUBCHUNKED, COL_FLAG_HAS_FILE_DICT, Encoding,
    LocalityGroup, MAX_BATCH_DECODED_BYTES,
};
use crate::parallel::{MAX_PARALLEL_THREADS, in_parallel_scope, parallel_map_in_order_static};
use crate::payload::{
    decode_payload_refs_flat, decode_payload_refs_selected, parse_varlen_payload_refs_body,
};
use crate::types::ScalarValue;
use crate::types::{FormatSchema, PhysicalType};

use super::eval::filter_residual_to_keys;
use super::meta::{CetraFileMeta, ProjectedStructNode};
use super::payload::{
    ResolvedChunks, reconstruct_payload_column_from_flat,
    reconstruct_payload_column_from_flat_with_opts, reconstruct_payload_column_selected,
    reconstruct_payload_column_selected_with_opts, reconstruct_payload_column_take_from_flat,
    reconstruct_payload_column_take_selected,
};
use super::plan::{BlockCacheReader, DecodedPhase1, RgIoPlan, TakeMiniBlock};
use super::{CetraReader, MapReadMode, effective_read_threads};

pub(super) enum DecodedSubCol {
    Full(ShreddedSubCol),
    InMapOnly(Bitmap),
}

#[derive(Clone, Copy)]
pub(super) enum DictSource<'a> {
    Reader(&'a CetraReader),
    Pre(&'a HashMap<usize, Arc<FileDict>>),
}

impl DictSource<'_> {
    #[inline]
    pub(super) fn get(&self, cidx: usize) -> Option<Arc<FileDict>> {
        match self {
            Self::Reader(r) => r.get_cached_dict(cidx),
            Self::Pre(map) => map.get(&cidx).map(Arc::clone),
        }
    }
}

impl CetraReader {
    pub(super) fn preload_proj_dicts<'a>(
        &self,
        phys_indices: impl IntoIterator<Item = &'a usize>,
    ) -> Arc<HashMap<usize, Arc<FileDict>>> {
        let caches = self.caches.lock().unwrap_or_else(|p| p.into_inner());
        let mut out = HashMap::new();
        for &pidx in phys_indices {
            if self.meta.col_dir[pidx].locality_group != LocalityGroup::ExternalPayload
                && (self.meta.col_dir[pidx].col_flags & COL_FLAG_HAS_FILE_DICT) != 0
                && !out.contains_key(&pidx)
                && let Some(dict) = caches.dicts.get(&pidx)
            {
                out.insert(pidx, Arc::clone(dict));
            }
        }
        Arc::new(out)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn materialize_phase2_mbs(
        &self,
        rg_idx: usize,
        active_mbs: Vec<(usize, Bitmap, HashMap<usize, DecodedPhase1>)>,
        plan: &Arc<RgIoPlan>,
        proj_indices: &[usize],
        proj_schema: &Arc<FormatSchema>,
        map_proj_by_col: &Arc<HashMap<usize, MapReadMode>>,
        projected_structs: &Arc<HashMap<usize, ProjectedStructNode>>,
        resolved_chunks: &ResolvedChunks,
        read_block: &BlockCacheReader,
        read_threads: usize,
    ) -> Result<Vec<DecodedBatch>, FormatError> {
        let threads = read_threads.clamp(1, MAX_PARALLEL_THREADS);
        let mut work_bytes = resolved_chunks.total_bytes() / 4;
        for (mb_idx, _, decoded_p1) in &active_mbs {
            for &pidx in &plan.phase2_only_phys_cols {
                work_bytes = work_bytes
                    .saturating_add(self.meta.rg_blocks(pidx, rg_idx)[*mb_idx].raw_len as usize);
            }
            for &cidx in proj_indices {
                if !decoded_p1.contains_key(&cidx) && !plan.phase2_only_phys_cols.contains(&cidx) {
                    if let Some(node) = projected_structs.get(&cidx) {
                        work_bytes = work_bytes
                            .saturating_add(node.sum_raw_len(&self.meta, rg_idx, *mb_idx));
                    } else {
                        work_bytes = work_bytes.saturating_add(
                            self.meta.rg_blocks(cidx, rg_idx)[*mb_idx].raw_len as usize,
                        );
                    }
                }
            }
        }
        let mb_workers = effective_read_threads(work_bytes, threads);
        if mb_workers > 1 && active_mbs.len() >= 2 {
            let inner_threads = if active_mbs.len() >= mb_workers {
                1
            } else {
                (mb_workers / active_mbs.len()).max(1)
            };
            let meta = Arc::clone(&self.meta);
            let plan_arc = Arc::clone(plan);
            let proj_indices_arc = Arc::new(proj_indices.to_vec());
            let proj_schema_arc = Arc::clone(proj_schema);
            let map_proj_arc = Arc::clone(map_proj_by_col);
            let proj_structs_arc = Arc::clone(projected_structs);
            let resolved_arc = resolved_chunks.clone();
            let pre_dicts = self.preload_proj_dicts(plan.all_phys_cols());
            let block_reader = read_block.clone();
            return parallel_map_in_order_static(
                active_mbs,
                mb_workers,
                move |(mb_idx, mask, decoded_p1)| {
                    materialize_phase2_mb_with_meta(
                        &meta,
                        rg_idx,
                        mb_idx,
                        &mask,
                        decoded_p1,
                        &plan_arc,
                        &proj_indices_arc,
                        &proj_schema_arc,
                        &map_proj_arc,
                        &proj_structs_arc,
                        &resolved_arc,
                        DictSource::Pre(&pre_dicts),
                        &block_reader,
                        inner_threads,
                    )
                },
            );
        }

        let mut batches = Vec::with_capacity(active_mbs.len());
        for (mb_idx, mask, decoded_p1) in active_mbs {
            let batch = materialize_phase2_mb_with_meta(
                &self.meta,
                rg_idx,
                mb_idx,
                &mask,
                decoded_p1,
                plan,
                proj_indices,
                proj_schema,
                map_proj_by_col,
                projected_structs,
                resolved_chunks,
                DictSource::Reader(self),
                read_block,
                read_threads,
            )?;
            batches.push(batch);
        }
        Ok(batches)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn materialize_take_mbs(
        &self,
        rg_idx: usize,
        take_mbs: Vec<TakeMiniBlock>,
        plan: &Arc<RgIoPlan>,
        proj_indices: &[usize],
        proj_schema: &Arc<FormatSchema>,
        empty_map_proj: &Arc<HashMap<usize, MapReadMode>>,
        projected_structs: &Arc<HashMap<usize, ProjectedStructNode>>,
        resolved_chunks: &ResolvedChunks,
        read_block: &BlockCacheReader,
        read_threads: usize,
    ) -> Result<Vec<DecodedBatch>, FormatError> {
        let threads = read_threads.clamp(1, MAX_PARALLEL_THREADS);
        let mut work_bytes = resolved_chunks.total_bytes() / 4;
        for (mb_idx, _, _, _) in &take_mbs {
            for &pidx in plan.all_phys_cols() {
                work_bytes = work_bytes
                    .saturating_add(self.meta.rg_blocks(pidx, rg_idx)[*mb_idx].raw_len as usize);
            }
        }
        let mb_workers = if proj_indices.len() >= 16 {
            threads
        } else {
            effective_read_threads(work_bytes, threads)
        };
        if mb_workers > 1 && take_mbs.len() >= 2 {
            let inner_threads = if take_mbs.len() >= mb_workers {
                1
            } else {
                (mb_workers / take_mbs.len()).max(1)
            };
            let meta = Arc::clone(&self.meta);
            let plan_arc = Arc::clone(plan);
            let proj_indices_arc = Arc::new(proj_indices.to_vec());
            let proj_schema_arc = Arc::clone(proj_schema);
            let map_proj_arc = Arc::clone(empty_map_proj);
            let proj_structs_arc = Arc::clone(projected_structs);
            let resolved_arc = resolved_chunks.clone();
            let pre_dicts = self.preload_proj_dicts(plan.all_phys_cols());
            let block_reader = read_block.clone();
            return parallel_map_in_order_static(
                take_mbs,
                mb_workers,
                move |(mb_idx, local_indices, mask_opt, payload_p1)| {
                    materialize_take_mb_with_meta(
                        &meta,
                        rg_idx,
                        mb_idx,
                        &local_indices,
                        mask_opt,
                        payload_p1,
                        &plan_arc,
                        &proj_indices_arc,
                        &proj_schema_arc,
                        &map_proj_arc,
                        &proj_structs_arc,
                        &resolved_arc,
                        DictSource::Pre(&pre_dicts),
                        &block_reader,
                        inner_threads,
                    )
                },
            );
        }

        let mut batches = Vec::with_capacity(take_mbs.len());
        for (mb_idx, local_indices, mask_opt, payload_p1) in take_mbs {
            let batch = materialize_take_mb_with_meta(
                &self.meta,
                rg_idx,
                mb_idx,
                &local_indices,
                mask_opt,
                payload_p1,
                plan,
                proj_indices,
                proj_schema,
                empty_map_proj,
                projected_structs,
                resolved_chunks,
                DictSource::Reader(self),
                read_block,
                read_threads,
            )?;
            batches.push(batch);
        }
        Ok(batches)
    }
}

#[allow(clippy::too_many_arguments)]
fn materialize_phase2_mb_with_meta(
    meta: &Arc<CetraFileMeta>,
    rg_idx: usize,
    mb_idx: usize,
    mask: &Bitmap,
    mut decoded_p1: HashMap<usize, DecodedPhase1>,
    plan: &Arc<RgIoPlan>,
    proj_indices: &[usize],
    proj_schema: &Arc<FormatSchema>,
    map_proj_by_col: &Arc<HashMap<usize, MapReadMode>>,
    projected_structs: &Arc<HashMap<usize, ProjectedStructNode>>,
    resolved_chunks: &ResolvedChunks,
    dict_source: DictSource<'_>,
    read_block: &BlockCacheReader,
    read_threads: usize,
) -> Result<DecodedBatch, FormatError> {
    let fields = meta.schema_meta.schema.fields();
    let mb_row_count = meta.rg_blocks(0, rg_idx)[mb_idx].row_count as usize;
    let threads = read_threads.clamp(1, MAX_PARALLEL_THREADS);

    if proj_indices.is_empty() {
        let sel = if mask.all_ones() {
            Selection::All
        } else {
            Selection::Mask(mask.clone())
        };
        return DecodedBatch::try_new(Arc::clone(proj_schema), Vec::new(), mb_row_count, sel);
    }

    // Decode any needed shredded subcols for projected MapUtf8 columns (moving from decoded_p1).
    let mut decoded_subs: HashMap<usize, DecodedSubCol> = HashMap::new();
    let mut uncached_subs: Vec<(usize, bool)> = Vec::new();
    for &cidx in proj_indices {
        if fields[cidx].data_type.is_map_utf8()
            && let Some(sm) = meta
                .schema_meta
                .shredded_maps
                .iter()
                .find(|s| s.logical_col_idx as usize == cidx)
        {
            let mode = map_proj_by_col.get(&cidx).unwrap_or(&MapReadMode::Full);
            match mode {
                MapReadMode::KeysOnly => {
                    let res_blk = &meta.rg_blocks(cidx, rg_idx)[mb_idx];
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
                        let sblk = &meta.rg_blocks(sub_pidx, rg_idx)[mb_idx];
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
                        if let Some(DecodedPhase1::ShreddedSub(sub)) = decoded_p1.remove(&sub_pidx)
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
                        if let Some(DecodedPhase1::ShreddedSub(sub)) = decoded_p1.remove(&sub_pidx)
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

    if !uncached_subs.is_empty() {
        let sub_work_bytes: usize = uncached_subs
            .iter()
            .map(|&(sub_pidx, _)| meta.rg_blocks(sub_pidx, rg_idx)[mb_idx].raw_len as usize)
            .fold(0usize, usize::saturating_add);
        let sub_workers = if uncached_subs.len() >= 8 {
            threads
        } else {
            effective_read_threads(sub_work_bytes, threads)
        };
        if sub_workers > 1 && uncached_subs.len() >= 4 {
            let meta_arc = Arc::clone(meta);
            let block_reader = read_block.clone();
            let mask_arc = Arc::new(mask.clone());
            let decoded_pairs = parallel_map_in_order_static(
                uncached_subs,
                sub_workers,
                move |(sub_pidx, in_map_only)| {
                    let blk = &meta_arc.rg_blocks(sub_pidx, rg_idx)[mb_idx];
                    let raw = block_reader.read_block(blk)?;
                    let sub = if in_map_only {
                        DecodedSubCol::InMapOnly(decode_shredded_subcol_in_map_only(
                            &raw,
                            mb_row_count,
                        )?)
                    } else {
                        DecodedSubCol::Full(decode_shredded_subcol_selected(
                            &raw,
                            mb_row_count,
                            &mask_arc,
                        )?)
                    };
                    Ok((sub_pidx, sub))
                },
            )?;
            for (sub_pidx, sub) in decoded_pairs {
                decoded_subs.insert(sub_pidx, sub);
            }
        } else {
            for (sub_pidx, in_map_only) in uncached_subs {
                let blk = &meta.rg_blocks(sub_pidx, rg_idx)[mb_idx];
                let raw = read_block.read_block(blk)?;
                let sub = if in_map_only {
                    DecodedSubCol::InMapOnly(decode_shredded_subcol_in_map_only(
                        &raw,
                        mb_row_count,
                    )?)
                } else {
                    DecodedSubCol::Full(decode_shredded_subcol_selected(&raw, mb_row_count, mask)?)
                };
                decoded_subs.insert(sub_pidx, sub);
            }
        }
    }

    let is_sparse_payload = !mask.all_ones() && mask.count_ones().saturating_mul(8) < mb_row_count;

    let decode_payload_col =
        |cidx: usize, cached: Option<DecodedPhase1>| -> Result<DecodedColumn, FormatError> {
            let dt = &fields[cidx].data_type;
            match cached {
                Some(DecodedPhase1::SelectedPayloadRefs(selected)) => {
                    reconstruct_payload_column_selected(
                        mb_row_count,
                        &selected,
                        mask,
                        resolved_chunks,
                        dt,
                    )
                }
                Some(DecodedPhase1::FlatPayloadRefs(refs)) => {
                    reconstruct_payload_column_from_flat(&refs, mask, resolved_chunks, dt)
                }
                _ => {
                    let blk = &meta.rg_blocks(cidx, rg_idx)[mb_idx];
                    if blk.encoding == Encoding::ConstNull {
                        return DecodedColumn::try_new_const(
                            ScalarValue::Null(dt.clone()),
                            mb_row_count,
                        );
                    }
                    let raw = read_block.read_block(blk)?;
                    if is_sparse_payload {
                        let selected = decode_payload_refs_selected(
                            &raw,
                            mb_row_count,
                            mask,
                            MAX_BATCH_DECODED_BYTES,
                        )?;
                        reconstruct_payload_column_selected(
                            mb_row_count,
                            &selected,
                            mask,
                            resolved_chunks,
                            dt,
                        )
                    } else {
                        let refs =
                            decode_payload_refs_flat(&raw, mb_row_count, MAX_BATCH_DECODED_BYTES)?;
                        reconstruct_payload_column_from_flat(&refs, mask, resolved_chunks, dt)
                    }
                }
            }
        };

    let out_cols = if threads <= 1 {
        let mut out_cols = Vec::with_capacity(proj_indices.len());
        for &cidx in proj_indices {
            let dt = &fields[cidx].data_type;
            let cd = &meta.col_dir[cidx];
            if cd.locality_group == LocalityGroup::ExternalPayload {
                let cached = decoded_p1.remove(&cidx);
                out_cols.push(decode_payload_col(cidx, cached)?);
                continue;
            }
            if !projected_structs.contains_key(&cidx)
                && let Some(cached) = decoded_p1
                    .remove(&cidx)
                    .filter(|d| !matches!(d, DecodedPhase1::OuterNulls(_)))
            {
                out_cols.push(materialize_cached_p1_col_with_meta(
                    meta,
                    mb_row_count,
                    cidx,
                    dt,
                    mask,
                    cached,
                    plan,
                    mb_idx,
                    map_proj_by_col,
                    &decoded_subs,
                )?);
                continue;
            }
            out_cols.push(decode_uncached_p2_non_payload_col_with_meta(
                meta,
                rg_idx,
                mb_idx,
                mb_row_count,
                cidx,
                mask,
                plan,
                map_proj_by_col,
                projected_structs,
                &decoded_subs,
                dict_source,
                read_block,
                Some(resolved_chunks),
                Some(&decoded_p1),
            )?);
        }
        out_cols
    } else {
        // Pre-populate cached FileDicts on main thread so parallel workers never touch `caches` Mutex.
        let mut pre_dicts: HashMap<usize, Arc<FileDict>> = HashMap::new();
        for &pidx in plan.all_phys_cols() {
            let cd = &meta.col_dir[pidx];
            if cd.locality_group != LocalityGroup::ExternalPayload && !pre_dicts.contains_key(&pidx)
            {
                let blk = &meta.rg_blocks(pidx, rg_idx)[mb_idx];
                if blk.encoding == Encoding::Dict
                    && let Some(dict) = dict_source.get(pidx)
                {
                    pre_dicts.insert(pidx, dict);
                }
            }
        }

        let can_parallel_subchunked =
            !in_parallel_scope() && (mask.all_ones() || mask.count_ones() >= 1024);
        let mut slots: Vec<Option<DecodedColumn>> = vec![None; proj_indices.len()];
        let mut regular_tasks: Vec<(usize, usize)> = Vec::new();
        let mut large_subchunked_tasks: Vec<(usize, Vec<usize>)> = Vec::new();
        let mut large_subchunked_pos: HashMap<usize, usize> = HashMap::new();
        for (pos, &cidx) in proj_indices.iter().enumerate() {
            let dt = &fields[cidx].data_type;
            let cd = &meta.col_dir[cidx];
            if cd.locality_group == LocalityGroup::ExternalPayload {
                let cached = decoded_p1.remove(&cidx);
                slots[pos] = Some(decode_payload_col(cidx, cached)?);
            } else if !projected_structs.contains_key(&cidx)
                && let Some(cached) = decoded_p1
                    .remove(&cidx)
                    .filter(|d| !matches!(d, DecodedPhase1::OuterNulls(_)))
            {
                slots[pos] = Some(materialize_cached_p1_col_with_meta(
                    meta,
                    mb_row_count,
                    cidx,
                    dt,
                    mask,
                    cached,
                    plan,
                    mb_idx,
                    map_proj_by_col,
                    &decoded_subs,
                )?);
            } else {
                let blk = &meta.rg_blocks(cidx, rg_idx)[mb_idx];
                let is_subchunked_varlen = (blk.encoding == Encoding::Fsst
                    && (blk.block_flags & BLOCK_FLAG_FSST_SUBCHUNKED) != 0)
                    || (blk.encoding == Encoding::Plain
                        && (blk.block_flags & BLOCK_FLAG_PLAIN_SUBCHUNKED) != 0);
                if can_parallel_subchunked
                    && is_subchunked_varlen
                    && !projected_structs.contains_key(&cidx)
                    && matches!(dt, PhysicalType::Utf8 | PhysicalType::Binary)
                    && blk.raw_len >= 32 * 1024
                {
                    if let Some(&idx) = large_subchunked_pos.get(&cidx) {
                        large_subchunked_tasks[idx].1.push(pos);
                    } else {
                        let idx = large_subchunked_tasks.len();
                        large_subchunked_pos.insert(cidx, idx);
                        large_subchunked_tasks.push((cidx, vec![pos]));
                    }
                } else {
                    regular_tasks.push((pos, cidx));
                }
            }
        }

        let col_work_bytes = |cidx: usize| -> usize {
            if let Some(node) = projected_structs.get(&cidx) {
                node.sum_raw_len(meta, rg_idx, mb_idx)
            } else {
                meta.rg_blocks(cidx, rg_idx)[mb_idx].raw_len as usize
            }
        };
        let task_work_bytes: usize = regular_tasks
            .iter()
            .map(|&(_, cidx)| col_work_bytes(cidx))
            .fold(0usize, usize::saturating_add);
        let task_workers = if regular_tasks.len() >= 16 {
            threads
        } else {
            effective_read_threads(task_work_bytes, threads)
        };
        if regular_tasks.len() >= 4 && task_workers > 1 {
            regular_tasks.sort_unstable_by(|a, b| {
                let len_a = col_work_bytes(a.1);
                let len_b = col_work_bytes(b.1);
                len_b.cmp(&len_a).then_with(|| a.0.cmp(&b.0))
            });
            let meta_arc = Arc::clone(meta);
            let plan_arc = Arc::clone(plan);
            let map_proj_arc = Arc::clone(map_proj_by_col);
            let proj_structs_arc = Arc::clone(projected_structs);
            let decoded_subs_arc = Arc::new(decoded_subs);
            let mask_arc = Arc::new(mask.clone());
            let block_reader = read_block.clone();
            let pre_dicts_arc = Arc::new(pre_dicts);
            let resolved_arc = resolved_chunks.clone();
            let decoded_p1_arc = Arc::new(decoded_p1);
            let decoded_cols =
                parallel_map_in_order_static(regular_tasks, task_workers, move |(pos, cidx)| {
                    let col = decode_uncached_p2_non_payload_col_with_meta(
                        &meta_arc,
                        rg_idx,
                        mb_idx,
                        mb_row_count,
                        cidx,
                        &mask_arc,
                        &plan_arc,
                        &map_proj_arc,
                        &proj_structs_arc,
                        &decoded_subs_arc,
                        DictSource::Pre(&pre_dicts_arc),
                        &block_reader,
                        Some(&resolved_arc),
                        Some(&decoded_p1_arc),
                    )?;
                    Ok((pos, col))
                })?;
            for (pos, col) in decoded_cols {
                slots[pos] = Some(col);
            }
        } else {
            let pre_src = DictSource::Pre(&pre_dicts);
            for (pos, cidx) in regular_tasks {
                slots[pos] = Some(decode_uncached_p2_non_payload_col_with_meta(
                    meta,
                    rg_idx,
                    mb_idx,
                    mb_row_count,
                    cidx,
                    mask,
                    plan,
                    map_proj_by_col,
                    projected_structs,
                    &decoded_subs,
                    pre_src,
                    read_block,
                    Some(resolved_chunks),
                    Some(&decoded_p1),
                )?);
            }
        }

        // Large sub-chunked FSST/Plain columns run at top level (outside `in_parallel_scope()`) so
        // they fan out across all `threads` workers per column via zero-copy `Bytes`.
        if !large_subchunked_tasks.is_empty() {
            for (cidx, positions) in large_subchunked_tasks {
                let dt = &fields[cidx].data_type;
                let blk = &meta.rg_blocks(cidx, rg_idx)[mb_idx];
                let raw_bytes = read_block.read_block_bytes(blk)?;
                let col = decode_mini_block_selected_parallel_bytes(
                    raw_bytes, blk, dt, None, mask, threads,
                )?;
                if let Some((&last_pos, rest)) = positions.split_last() {
                    for &pos in rest {
                        slots[pos] = Some(col.clone());
                    }
                    slots[last_pos] = Some(col);
                }
            }
        }

        slots
            .into_iter()
            .map(|s| {
                s.ok_or(FormatError::Corrupt {
                    reason: "missing materialized column",
                })
            })
            .collect::<Result<Vec<_>, _>>()?
    };

    let sel = if mask.all_ones() {
        Selection::All
    } else {
        Selection::Mask(mask.clone())
    };
    DecodedBatch::try_new(Arc::clone(proj_schema), out_cols, mb_row_count, sel)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn materialize_cached_p1_col_with_meta(
    meta: &CetraFileMeta,
    mb_row_count: usize,
    cidx: usize,
    dt: &PhysicalType,
    mask: &Bitmap,
    cached: DecodedPhase1,
    plan: &RgIoPlan,
    mb_idx: usize,
    map_proj_by_col: &HashMap<usize, MapReadMode>,
    decoded_subs: &HashMap<usize, DecodedSubCol>,
) -> Result<DecodedColumn, FormatError> {
    let DecodedPhase1::Col(col) = cached else {
        return Err(FormatError::Corrupt {
            reason: "unexpected Phase 1 cache variant for Phase 2 column",
        });
    };
    if dt.is_map_utf8()
        && let Some(sm) = meta
            .schema_meta
            .shredded_maps
            .iter()
            .find(|s| s.logical_col_idx as usize == cidx)
    {
        if matches!(map_proj_by_col.get(&cidx), Some(MapReadMode::KeysOnly))
            && matches!(col, DecodedColumn::Const { ref value, .. } if value.is_null())
        {
            return Ok(col);
        }
        let skip_residual = plan.phase2_map_fast_path.contains(&(mb_idx, cidx));
        let residual_flat = if skip_residual {
            None
        } else {
            Some(col.materialize()?)
        };
        return build_shredded_map_col_with_meta(
            mb_row_count,
            cidx,
            sm,
            skip_residual,
            residual_flat.as_ref(),
            mask,
            map_proj_by_col,
            decoded_subs,
        );
    }
    if dt.is_map_utf8() {
        match map_proj_by_col.get(&cidx) {
            Some(MapReadMode::Keys(req_keys)) => {
                let flat = col.materialize()?;
                return Ok(DecodedColumn::Flat(filter_residual_to_keys(
                    &flat, req_keys,
                )?));
            }
            Some(MapReadMode::KeysOnly) => {
                if matches!(col, DecodedColumn::Const { ref value, .. } if value.is_null()) {
                    return Ok(col);
                }
                let flat = col.materialize()?;
                return Ok(DecodedColumn::Flat(strip_map_values_to_keys_only(&flat)?));
            }
            None | Some(MapReadMode::Full) => {}
        }
    }
    Ok(col)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn decode_uncached_p2_non_payload_col_with_meta(
    meta: &CetraFileMeta,
    rg_idx: usize,
    mb_idx: usize,
    mb_row_count: usize,
    cidx: usize,
    mask: &Bitmap,
    plan: &RgIoPlan,
    map_proj_by_col: &HashMap<usize, MapReadMode>,
    projected_structs: &HashMap<usize, ProjectedStructNode>,
    decoded_subs: &HashMap<usize, DecodedSubCol>,
    dict_source: DictSource<'_>,
    read_block: &BlockCacheReader,
    resolved_chunks: Option<&ResolvedChunks>,
    decoded_p1: Option<&HashMap<usize, DecodedPhase1>>,
) -> Result<DecodedColumn, FormatError> {
    let dt = &meta.schema_meta.schema.fields()[cidx].data_type;
    if let Some(node) = projected_structs.get(&cidx) {
        return decode_shredded_struct_col_with_meta(
            meta,
            rg_idx,
            mb_idx,
            mb_row_count,
            node,
            Some(mask),
            dict_source,
            read_block,
            resolved_chunks,
            decoded_p1,
        );
    }
    if dt.is_map_utf8()
        && let Some(sm) = meta
            .schema_meta
            .shredded_maps
            .iter()
            .find(|s| s.logical_col_idx as usize == cidx)
    {
        let keys_only = matches!(map_proj_by_col.get(&cidx), Some(MapReadMode::KeysOnly));
        let blk = &meta.rg_blocks(cidx, rg_idx)[mb_idx];
        if keys_only && blk.encoding == Encoding::ConstNull {
            return DecodedColumn::try_new_const(
                ScalarValue::Null(PhysicalType::map_utf8()),
                mb_row_count,
            );
        }
        let skip_residual = plan.phase2_map_fast_path.contains(&(mb_idx, cidx));
        let residual_flat = if skip_residual {
            None
        } else {
            let raw = if blk.stored_len > 0 {
                read_block.read_block(blk)?
            } else {
                Cow::Borrowed(&[][..])
            };
            Some(if keys_only {
                decode_shredded_residual_block_keys_only(&raw, blk, mask)?
            } else {
                decode_shredded_residual_block_selected(&raw, blk, mask)?
            })
        };
        return build_shredded_map_col_with_meta(
            mb_row_count,
            cidx,
            sm,
            skip_residual,
            residual_flat.as_ref(),
            mask,
            map_proj_by_col,
            decoded_subs,
        );
    }

    let blk = &meta.rg_blocks(cidx, rg_idx)[mb_idx];
    if dt.is_map_utf8() && matches!(map_proj_by_col.get(&cidx), Some(MapReadMode::KeysOnly)) {
        if blk.encoding == Encoding::ConstNull {
            return DecodedColumn::try_new_const(
                ScalarValue::Null(PhysicalType::map_utf8()),
                mb_row_count,
            );
        }
        let raw = if blk.stored_len > 0 {
            read_block.read_block(blk)?
        } else {
            Cow::Borrowed(&[][..])
        };
        return Ok(DecodedColumn::Flat(
            decode_shredded_residual_block_keys_only(&raw, blk, mask)?,
        ));
    }
    let raw = if blk.stored_len > 0 {
        read_block.read_block(blk)?
    } else {
        Cow::Borrowed(&[][..])
    };
    let dict = if blk.encoding == Encoding::Dict {
        dict_source.get(cidx)
    } else {
        None
    };
    let col = decode_mini_block_selected(&raw, blk, dt, dict.as_deref(), mask)?;
    if dt.is_map_utf8()
        && let Some(MapReadMode::Keys(req_keys)) = map_proj_by_col.get(&cidx)
    {
        let flat = col.materialize()?;
        return Ok(DecodedColumn::Flat(filter_residual_to_keys(
            &flat, req_keys,
        )?));
    }
    Ok(col)
}

#[allow(clippy::too_many_arguments)]
fn decode_non_payload_take_with_meta(
    meta: &CetraFileMeta,
    rg_idx: usize,
    mb_idx: usize,
    mb_row_count: usize,
    cidx: usize,
    dict_source: DictSource<'_>,
    local_indices: &[usize],
    mask_ref: Option<&Bitmap>,
    u32_indices: Option<&[u32]>,
    plan: &RgIoPlan,
    empty_map_proj: &HashMap<usize, MapReadMode>,
    projected_structs: &HashMap<usize, ProjectedStructNode>,
    decoded_subs: &HashMap<usize, DecodedSubCol>,
    read_block: &BlockCacheReader,
    resolved_chunks: &ResolvedChunks,
    payload_p1: &HashMap<usize, DecodedPhase1>,
) -> Result<DecodedColumn, FormatError> {
    let dt = &meta.schema_meta.schema.fields()[cidx].data_type;
    if let Some(node) = projected_structs.get(&cidx) {
        if local_indices.is_empty() {
            return Ok(DecodedColumn::Flat(DecodedFlatColumn::empty(
                &node.data_type,
            )));
        }
        let owned_u32;
        let u32_idx = match u32_indices {
            Some(u) => u,
            None => {
                owned_u32 = local_indices
                    .iter()
                    .map(|&r| {
                        u32::try_from(r).map_err(|_| FormatError::BoundsExceeded {
                            reason: "take row index exceeds u32::MAX",
                        })
                    })
                    .collect::<Result<Vec<u32>, _>>()?;
                &owned_u32
            }
        };
        let owned_mask;
        let effective_mask = match mask_ref {
            Some(m) => Some(m),
            None if local_indices.len().saturating_mul(8) < mb_row_count => {
                let mut m = Bitmap::new_zeroed(mb_row_count);
                for &r in local_indices {
                    let _ = m.set(r, true);
                }
                owned_mask = m;
                Some(&owned_mask)
            }
            None => None,
        };
        let full_col = decode_shredded_struct_col_with_meta(
            meta,
            rg_idx,
            mb_idx,
            mb_row_count,
            node,
            effective_mask,
            dict_source,
            read_block,
            Some(resolved_chunks),
            Some(payload_p1),
        )?;
        return full_col.take(u32_idx, None);
    }
    if dt.is_map_utf8()
        && let Some(sm) = meta
            .schema_meta
            .shredded_maps
            .iter()
            .find(|s| s.logical_col_idx as usize == cidx)
    {
        let keys_only = matches!(empty_map_proj.get(&cidx), Some(MapReadMode::KeysOnly));
        let blk = &meta.rg_blocks(cidx, rg_idx)[mb_idx];
        if keys_only && blk.encoding == Encoding::ConstNull {
            return DecodedColumn::try_new_const(
                ScalarValue::Null(PhysicalType::map_utf8()),
                local_indices.len(),
            );
        }
        let mask = mask_ref.ok_or(FormatError::Corrupt {
            reason: "missing take_rows shredded map mask",
        })?;
        let u32_idx = u32_indices.ok_or(FormatError::Corrupt {
            reason: "missing take_rows u32 indices",
        })?;
        let skip_residual = plan.phase2_map_fast_path.contains(&(mb_idx, cidx));
        let residual_flat = if skip_residual {
            None
        } else {
            let raw = if blk.stored_len > 0 {
                read_block.read_block(blk)?
            } else {
                Cow::Borrowed(&[][..])
            };
            Some(if keys_only {
                decode_shredded_residual_block_keys_only(&raw, blk, mask)?
            } else {
                decode_shredded_residual_block_selected(&raw, blk, mask)?
            })
        };
        let full_col = build_shredded_map_col_with_meta(
            mb_row_count,
            cidx,
            sm,
            skip_residual,
            residual_flat.as_ref(),
            mask,
            empty_map_proj,
            decoded_subs,
        )?;
        return full_col.take(u32_idx, None);
    }
    let blk = &meta.rg_blocks(cidx, rg_idx)[mb_idx];
    if dt.is_map_utf8() && matches!(empty_map_proj.get(&cidx), Some(MapReadMode::KeysOnly)) {
        if blk.encoding == Encoding::ConstNull {
            return DecodedColumn::try_new_const(
                ScalarValue::Null(PhysicalType::map_utf8()),
                local_indices.len(),
            );
        }
        let owned_mask;
        let mask = match mask_ref {
            Some(m) => m,
            None => {
                owned_mask = mask_from_indices(mb_row_count, local_indices);
                &owned_mask
            }
        };
        let owned_u32;
        let u32_idx = match u32_indices {
            Some(u) => u,
            None => {
                owned_u32 = local_indices
                    .iter()
                    .map(|&r| {
                        u32::try_from(r).map_err(|_| FormatError::BoundsExceeded {
                            reason: "take row index exceeds u32::MAX",
                        })
                    })
                    .collect::<Result<Vec<u32>, _>>()?;
                &owned_u32
            }
        };
        let raw = if blk.stored_len > 0 {
            read_block.read_block(blk)?
        } else {
            Cow::Borrowed(&[][..])
        };
        let full = DecodedColumn::Flat(decode_shredded_residual_block_keys_only(&raw, blk, mask)?);
        return full.take(u32_idx, None);
    }
    let raw = if blk.stored_len > 0 {
        read_block.read_block(blk)?
    } else {
        Cow::Borrowed(&[][..])
    };
    let dict = if blk.encoding == Encoding::Dict {
        dict_source.get(cidx)
    } else {
        None
    };
    let col = decode_mini_block_take(&raw, blk, dt, dict.as_deref(), local_indices)?;
    if dt.is_map_utf8()
        && let Some(MapReadMode::Keys(req_keys)) = empty_map_proj.get(&cidx)
    {
        let flat = col.materialize()?;
        return Ok(DecodedColumn::Flat(filter_residual_to_keys(
            &flat, req_keys,
        )?));
    }
    Ok(col)
}

#[allow(clippy::too_many_arguments)]
fn materialize_take_mb_with_meta(
    meta: &Arc<CetraFileMeta>,
    rg_idx: usize,
    mb_idx: usize,
    local_indices: &[usize],
    mut mask_opt: Option<Bitmap>,
    mut payload_p1: HashMap<usize, DecodedPhase1>,
    plan: &Arc<RgIoPlan>,
    proj_indices: &[usize],
    proj_schema: &Arc<FormatSchema>,
    empty_map_proj: &Arc<HashMap<usize, MapReadMode>>,
    projected_structs: &Arc<HashMap<usize, ProjectedStructNode>>,
    resolved_chunks: &ResolvedChunks,
    dict_source: DictSource<'_>,
    read_block: &BlockCacheReader,
    read_threads: usize,
) -> Result<DecodedBatch, FormatError> {
    if proj_indices.is_empty() {
        return DecodedBatch::try_new(
            Arc::clone(proj_schema),
            Vec::new(),
            local_indices.len(),
            Selection::All,
        );
    }

    let fields = meta.schema_meta.schema.fields();
    let mb_row_count = meta.rg_blocks(0, rg_idx)[mb_idx].row_count as usize;
    let threads = read_threads.clamp(1, MAX_PARALLEL_THREADS);

    let mut needs_shredded_map = false;
    let mut needs_shredded_struct = false;
    let mut decoded_subs: HashMap<usize, DecodedSubCol> = HashMap::new();
    let mut uncached_subs: Vec<(usize, bool)> = Vec::new();
    for &cidx in proj_indices {
        if projected_structs.contains_key(&cidx) {
            needs_shredded_struct = true;
            continue;
        }
        if meta.col_dir[cidx].locality_group != LocalityGroup::ExternalPayload
            && fields[cidx].data_type.is_map_utf8()
            && let Some(sm) = meta
                .schema_meta
                .shredded_maps
                .iter()
                .find(|s| s.logical_col_idx as usize == cidx)
        {
            needs_shredded_map = true;
            let mode = empty_map_proj.get(&cidx).unwrap_or(&MapReadMode::Full);
            match mode {
                MapReadMode::KeysOnly => {
                    let res_blk = &meta.rg_blocks(cidx, rg_idx)[mb_idx];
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
                        let sblk = &meta.rg_blocks(sub_pidx, rg_idx)[mb_idx];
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
                        uncached_subs.push((sub_pidx, false));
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
                        uncached_subs.push((sub_pidx, false));
                    }
                }
            }
        }
    }

    let needs_mask_and_u32 = needs_shredded_map || needs_shredded_struct;
    let mask_ref: Option<&Bitmap> = if needs_mask_and_u32 {
        Some(&*mask_opt.get_or_insert_with(|| mask_from_indices(mb_row_count, local_indices)))
    } else {
        mask_opt.as_ref()
    };
    let u32_indices = if needs_mask_and_u32 {
        let mut out = Vec::with_capacity(local_indices.len());
        for &r in local_indices {
            out.push(u32::try_from(r).map_err(|_| FormatError::BoundsExceeded {
                reason: "take_rows local index overflows u32",
            })?);
        }
        Some(out)
    } else {
        None
    };

    if needs_shredded_map
        && let Some(mask) = mask_ref
        && !uncached_subs.is_empty()
    {
        let sub_work_bytes: usize = uncached_subs
            .iter()
            .map(|&(sub_pidx, _)| meta.rg_blocks(sub_pidx, rg_idx)[mb_idx].raw_len as usize)
            .fold(0usize, usize::saturating_add);
        let sub_workers = if uncached_subs.len() >= 8 {
            threads
        } else {
            effective_read_threads(sub_work_bytes, threads)
        };
        if sub_workers > 1 && uncached_subs.len() >= 4 {
            let meta_arc = Arc::clone(meta);
            let block_reader = read_block.clone();
            let mask_arc = Arc::new(mask.clone());
            let decoded_pairs = parallel_map_in_order_static(
                uncached_subs,
                sub_workers,
                move |(sub_pidx, in_map_only)| {
                    let blk = &meta_arc.rg_blocks(sub_pidx, rg_idx)[mb_idx];
                    let raw = block_reader.read_block(blk)?;
                    let sub = if in_map_only {
                        DecodedSubCol::InMapOnly(decode_shredded_subcol_in_map_only(
                            &raw,
                            mb_row_count,
                        )?)
                    } else {
                        DecodedSubCol::Full(decode_shredded_subcol_selected(
                            &raw,
                            mb_row_count,
                            &mask_arc,
                        )?)
                    };
                    Ok((sub_pidx, sub))
                },
            )?;
            for (sub_pidx, sub) in decoded_pairs {
                decoded_subs.insert(sub_pidx, sub);
            }
        } else {
            for (sub_pidx, in_map_only) in uncached_subs {
                let blk = &meta.rg_blocks(sub_pidx, rg_idx)[mb_idx];
                let raw = read_block.read_block(blk)?;
                let sub = if in_map_only {
                    DecodedSubCol::InMapOnly(decode_shredded_subcol_in_map_only(
                        &raw,
                        mb_row_count,
                    )?)
                } else {
                    DecodedSubCol::Full(decode_shredded_subcol_selected(&raw, mb_row_count, mask)?)
                };
                decoded_subs.insert(sub_pidx, sub);
            }
        }
    }

    let decode_payload_take_col = |cidx: usize,
                                   cached: Option<DecodedPhase1>,
                                   mask: Option<&Bitmap>|
     -> Result<DecodedColumn, FormatError> {
        let dt = &fields[cidx].data_type;
        if local_indices.is_empty() {
            return Ok(DecodedColumn::Flat(DecodedFlatColumn::empty(dt)));
        }
        match cached {
            Some(DecodedPhase1::SelectedPayloadRefs(selected)) => {
                reconstruct_payload_column_take_selected(
                    mb_row_count,
                    &selected,
                    local_indices,
                    resolved_chunks,
                    dt,
                )
            }
            Some(DecodedPhase1::FlatPayloadRefs(refs)) => {
                reconstruct_payload_column_take_from_flat(&refs, local_indices, resolved_chunks, dt)
            }
            _ => {
                let blk = &meta.rg_blocks(cidx, rg_idx)[mb_idx];
                if blk.encoding == Encoding::ConstNull {
                    return DecodedColumn::try_new_const(
                        ScalarValue::Null(dt.clone()),
                        local_indices.len(),
                    );
                }
                let raw = read_block.read_block(blk)?;
                let is_sparse_payload = local_indices.len().saturating_mul(8) < mb_row_count;
                if is_sparse_payload {
                    let owned_mask;
                    let m = match mask {
                        Some(m) => m,
                        None => {
                            owned_mask = mask_from_indices(mb_row_count, local_indices);
                            &owned_mask
                        }
                    };
                    let selected = decode_payload_refs_selected(
                        &raw,
                        mb_row_count,
                        m,
                        MAX_BATCH_DECODED_BYTES,
                    )?;
                    reconstruct_payload_column_take_selected(
                        mb_row_count,
                        &selected,
                        local_indices,
                        resolved_chunks,
                        dt,
                    )
                } else {
                    let refs =
                        decode_payload_refs_flat(&raw, mb_row_count, MAX_BATCH_DECODED_BYTES)?;
                    reconstruct_payload_column_take_from_flat(
                        &refs,
                        local_indices,
                        resolved_chunks,
                        dt,
                    )
                }
            }
        }
    };

    let out_cols = if threads <= 1 {
        let mut out_cols = Vec::with_capacity(proj_indices.len());
        for &cidx in proj_indices {
            let cd = &meta.col_dir[cidx];
            if cd.locality_group == LocalityGroup::ExternalPayload {
                let cached = payload_p1.remove(&cidx);
                out_cols.push(decode_payload_take_col(cidx, cached, mask_ref)?);
            } else {
                out_cols.push(decode_non_payload_take_with_meta(
                    meta,
                    rg_idx,
                    mb_idx,
                    mb_row_count,
                    cidx,
                    dict_source,
                    local_indices,
                    mask_ref,
                    u32_indices.as_deref(),
                    plan,
                    empty_map_proj,
                    projected_structs,
                    &decoded_subs,
                    read_block,
                    resolved_chunks,
                    &payload_p1,
                )?);
            }
        }
        out_cols
    } else {
        let mut pre_dicts: HashMap<usize, Arc<FileDict>> = HashMap::new();
        for &pidx in plan.all_phys_cols() {
            let cd = &meta.col_dir[pidx];
            if cd.locality_group != LocalityGroup::ExternalPayload && !pre_dicts.contains_key(&pidx)
            {
                let blk = &meta.rg_blocks(pidx, rg_idx)[mb_idx];
                if blk.encoding == Encoding::Dict
                    && let Some(dict) = dict_source.get(pidx)
                {
                    pre_dicts.insert(pidx, dict);
                }
            }
        }

        let mut slots: Vec<Option<DecodedColumn>> = vec![None; proj_indices.len()];
        let mut parallel_tasks: Vec<(usize, usize)> = Vec::new();
        for (pos, &cidx) in proj_indices.iter().enumerate() {
            let cd = &meta.col_dir[cidx];
            if cd.locality_group == LocalityGroup::ExternalPayload {
                let cached = payload_p1.remove(&cidx);
                slots[pos] = Some(decode_payload_take_col(cidx, cached, mask_ref)?);
            } else {
                let blk = &meta.rg_blocks(cidx, rg_idx)[mb_idx];
                let dt = &fields[cidx].data_type;
                if !in_parallel_scope()
                    && local_indices.len() >= 2
                    && !projected_structs.contains_key(&cidx)
                    && blk.encoding == Encoding::Plain
                    && (blk.block_flags & BLOCK_FLAG_PLAIN_SUBCHUNKED) != 0
                    && matches!(dt, PhysicalType::Utf8 | PhysicalType::Binary)
                    && blk.raw_len as usize >= 64 * 1024
                {
                    let raw_bytes = read_block.read_block_bytes(blk)?;
                    slots[pos] = Some(crate::codec::decode_mini_block_take_parallel_bytes(
                        raw_bytes,
                        blk,
                        dt,
                        None,
                        local_indices,
                        threads,
                    )?);
                } else {
                    parallel_tasks.push((pos, cidx));
                }
            }
        }

        let col_work_bytes = |cidx: usize| -> usize {
            if let Some(node) = projected_structs.get(&cidx) {
                node.sum_raw_len(meta, rg_idx, mb_idx)
            } else {
                meta.rg_blocks(cidx, rg_idx)[mb_idx].raw_len as usize
            }
        };
        let task_work_bytes: usize = parallel_tasks
            .iter()
            .map(|&(_, cidx)| col_work_bytes(cidx))
            .fold(0usize, usize::saturating_add);
        let task_workers = if parallel_tasks.len() >= 16 {
            threads
        } else {
            effective_read_threads(task_work_bytes, threads)
        };
        if parallel_tasks.len() >= 4 && task_workers > 1 {
            parallel_tasks.sort_unstable_by(|a, b| {
                let len_a = col_work_bytes(a.1);
                let len_b = col_work_bytes(b.1);
                len_b.cmp(&len_a).then_with(|| a.0.cmp(&b.0))
            });
            let meta_arc = Arc::clone(meta);
            let plan_arc = Arc::clone(plan);
            let map_proj_arc = Arc::clone(empty_map_proj);
            let proj_structs_arc = Arc::clone(projected_structs);
            let decoded_subs_arc = Arc::new(decoded_subs);
            let local_indices_arc = Arc::new(local_indices.to_vec());
            let mask_arc_opt = mask_ref.map(|m| Arc::new(m.clone()));
            let u32_arc_opt = u32_indices.map(Arc::new);
            let block_reader = read_block.clone();
            let pre_dicts_arc = Arc::new(pre_dicts);
            let resolved_arc = resolved_chunks.clone();
            let payload_p1_arc = Arc::new(payload_p1);
            let decoded_cols =
                parallel_map_in_order_static(parallel_tasks, task_workers, move |(pos, cidx)| {
                    let col = decode_non_payload_take_with_meta(
                        &meta_arc,
                        rg_idx,
                        mb_idx,
                        mb_row_count,
                        cidx,
                        DictSource::Pre(&pre_dicts_arc),
                        &local_indices_arc,
                        mask_arc_opt.as_deref(),
                        u32_arc_opt.as_deref().map(Vec::as_slice),
                        &plan_arc,
                        &map_proj_arc,
                        &proj_structs_arc,
                        &decoded_subs_arc,
                        &block_reader,
                        &resolved_arc,
                        &payload_p1_arc,
                    )?;
                    Ok((pos, col))
                })?;
            for (pos, col) in decoded_cols {
                slots[pos] = Some(col);
            }
        } else {
            let pre_src = DictSource::Pre(&pre_dicts);
            for (pos, cidx) in parallel_tasks {
                slots[pos] = Some(decode_non_payload_take_with_meta(
                    meta,
                    rg_idx,
                    mb_idx,
                    mb_row_count,
                    cidx,
                    pre_src,
                    local_indices,
                    mask_ref,
                    u32_indices.as_deref(),
                    plan,
                    empty_map_proj,
                    projected_structs,
                    &decoded_subs,
                    read_block,
                    resolved_chunks,
                    &payload_p1,
                )?);
            }
        }

        slots
            .into_iter()
            .map(|s| {
                s.ok_or(FormatError::Corrupt {
                    reason: "missing materialized take column",
                })
            })
            .collect::<Result<Vec<_>, _>>()?
    };

    DecodedBatch::try_new(
        Arc::clone(proj_schema),
        out_cols,
        local_indices.len(),
        Selection::All,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn decode_shredded_struct_col_with_meta(
    meta: &CetraFileMeta,
    rg_idx: usize,
    mb_idx: usize,
    mb_row_count: usize,
    node: &ProjectedStructNode,
    mask: Option<&Bitmap>,
    dict_source: DictSource<'_>,
    read_block: &BlockCacheReader,
    resolved_chunks: Option<&ResolvedChunks>,
    decoded_p1: Option<&HashMap<usize, DecodedPhase1>>,
) -> Result<DecodedColumn, FormatError> {
    let nullable = meta
        .schema_meta
        .schema
        .fields()
        .get(node.phys_col_id)
        .is_none_or(|f| f.nullable);
    decode_shredded_struct_node_with_meta(
        meta,
        rg_idx,
        mb_idx,
        node,
        nullable,
        mb_row_count,
        mask,
        mask,
        dict_source,
        read_block,
        resolved_chunks,
        decoded_p1,
    )
}

fn expand_list_mask_for_layer(
    cur_mask: Option<&Bitmap>,
    cur_nulls: Option<&Bitmap>,
    offsets: &[u32],
    cur_len: usize,
    next_len: usize,
) -> Result<Option<Bitmap>, FormatError> {
    if cur_mask.is_none_or(Bitmap::all_ones) && cur_nulls.is_none_or(Bitmap::all_ones) {
        return Ok(None);
    }
    if offsets.len() != cur_len + 1 {
        return Err(FormatError::Corrupt {
            reason: "shredded list header offset length mismatch",
        });
    }
    let mut out = Bitmap::new_zeroed(next_len);
    for r in 0..cur_len {
        if !cur_mask.is_none_or(|m| m.get(r)) || !cur_nulls.is_none_or(|n| n.get(r)) {
            continue;
        }
        let s = offsets[r] as usize;
        let e = offsets[r + 1] as usize;
        if e < s || e > next_len {
            return Err(FormatError::Corrupt {
                reason: "shredded list header offset out of bounds",
            });
        }
        for i in s..e {
            let _ = out.set(i, true);
        }
    }
    Ok(Some(out))
}

#[allow(clippy::too_many_arguments)]
fn decode_shredded_struct_node_with_meta(
    meta: &CetraFileMeta,
    rg_idx: usize,
    mb_idx: usize,
    node: &ProjectedStructNode,
    nullable: bool,
    expected_len: usize,
    mask: Option<&Bitmap>,
    payload_mask: Option<&Bitmap>,
    dict_source: DictSource<'_>,
    read_block: &BlockCacheReader,
    resolved_chunks: Option<&ResolvedChunks>,
    decoded_p1: Option<&HashMap<usize, DecodedPhase1>>,
) -> Result<DecodedColumn, FormatError> {
    let pidx = node.phys_col_id;
    let dt = &node.data_type;
    let has_payload = node.has_payload_leaf(meta);

    if node.list_depth >= 1 {
        let mut list_types = Vec::with_capacity(usize::from(node.list_depth));
        let mut cur_t = dt;
        for _ in 0..node.list_depth {
            let PhysicalType::List(inner) = cur_t else {
                return Err(FormatError::Corrupt {
                    reason: "shredded struct list_depth does not match List type",
                });
            };
            list_types.push(inner.as_ref());
            cur_t = inner.as_ref();
        }
        let PhysicalType::Struct(struct_fields) = cur_t else {
            return Err(FormatError::Corrupt {
                reason: "shredded struct innermost type must be Struct",
            });
        };
        if struct_fields.len() != node.children.len() {
            return Err(FormatError::Corrupt {
                reason: "shredded struct children length mismatch",
            });
        }
        let blk = &meta.rg_blocks(pidx, rg_idx)[mb_idx];
        let raw = if blk.stored_len > 0 {
            read_block.read_block(blk)?
        } else {
            Cow::Borrowed(&[][..])
        };
        let mut hdr = decode_shredded_list_header(
            &raw,
            blk,
            expected_len,
            usize::from(node.list_depth),
            node.is_varlen_child,
        )?;
        if expected_len == 0 {
            return Ok(DecodedColumn::Flat(DecodedFlatColumn::empty(dt)));
        }
        if blk.encoding == Encoding::ConstNull {
            return DecodedColumn::try_new_const(ScalarValue::Null(dt.clone()), expected_len);
        }
        // Sparse compacted decode for 1-level non-payload `List<Struct>` (e.g. OTel `events`/`links`):
        // when `mask` selects only a small fraction of items, compact the outer list offsets so
        // unselected rows become empty slices and decode only the selected items from each leaf.
        if node.list_depth == 1
            && !has_payload
            && hdr.total_struct_items > 0
            && let Some(m) = mask
            && !m.all_ones()
            && node.children.iter().all(|c| {
                c.list_depth == 0
                    && c.children.is_empty()
                    && c.is_varlen_child
                    && meta.col_dir[c.phys_col_id].locality_group != LocalityGroup::ExternalPayload
            })
        {
            let orig_offsets = &hdr.layers[0].0;
            let orig_elem_nulls = hdr.layers[0].1.as_ref();
            let mut new_offsets = Vec::with_capacity(expected_len + 1);
            new_offsets.push(0u32);
            let mut selected_item_indices: Vec<usize> = Vec::new();
            for r in m.iter_ones() {
                if r >= expected_len {
                    break;
                }
                if hdr.outer_nulls.as_ref().is_none_or(|n| n.get(r)) {
                    let s = orig_offsets[r] as usize;
                    let e = orig_offsets[r + 1] as usize;
                    if s < e {
                        if new_offsets.len() <= r {
                            new_offsets.resize(r + 1, selected_item_indices.len() as u32);
                        }
                        selected_item_indices.extend(s..e);
                        new_offsets.push(selected_item_indices.len() as u32);
                    }
                }
            }
            if new_offsets.len() < expected_len + 1 {
                new_offsets.resize(expected_len + 1, selected_item_indices.len() as u32);
            }
            if selected_item_indices.is_empty()
                || selected_item_indices.len().saturating_mul(8) < hdr.total_struct_items
            {
                let compacted_elem_nulls = if let Some(en) = orig_elem_nulls
                    && !selected_item_indices.is_empty()
                {
                    let mut out = Bitmap::new_zeroed(selected_item_indices.len());
                    let mut all_valid = true;
                    for (pos, &idx) in selected_item_indices.iter().enumerate() {
                        if en.get(idx) {
                            let _ = out.set(pos, true);
                        } else {
                            all_valid = false;
                        }
                    }
                    if all_valid { None } else { Some(out) }
                } else {
                    None
                };
                let mut child_cols = Vec::with_capacity(node.children.len());
                if selected_item_indices.is_empty() {
                    for (f, child) in struct_fields.iter().zip(node.children.iter()) {
                        let cblk = &meta.rg_blocks(child.phys_col_id, rg_idx)[mb_idx];
                        validate_varlen_child_block_entry(cblk, &f.data_type)?;
                        child_cols
                            .push(DecodedColumn::Flat(DecodedFlatColumn::empty(&f.data_type)));
                    }
                } else {
                    for (f, child) in struct_fields.iter().zip(node.children.iter()) {
                        let cblk = &meta.rg_blocks(child.phys_col_id, rg_idx)[mb_idx];
                        let craw = if cblk.stored_len > 0 {
                            read_block.read_block(cblk)?
                        } else {
                            Cow::Borrowed(&[][..])
                        };
                        let dict = if cblk.encoding == Encoding::Dict {
                            dict_source.get(child.phys_col_id)
                        } else {
                            None
                        };
                        let child_col = decode_varlen_child_block_take(
                            &craw,
                            cblk,
                            &f.data_type,
                            hdr.total_struct_items,
                            dict.as_deref(),
                            &selected_item_indices,
                        )?;
                        child_cols.push(child_col);
                    }
                }
                let inner_struct = DecodedFlatColumn::try_new(
                    DecodedFlat::Struct(Box::new(DecodedStruct {
                        fields: struct_fields.clone(),
                        columns: child_cols,
                        row_count: selected_item_indices.len(),
                    })),
                    compacted_elem_nulls,
                )?;
                let outer = DecodedFlatColumn::try_new(
                    DecodedFlat::List(Box::new(DecodedList {
                        item_type: list_types[0].clone(),
                        offsets: new_offsets,
                        values: Box::new(DecodedColumn::Flat(inner_struct)),
                    })),
                    hdr.outer_nulls,
                )?;
                return Ok(DecodedColumn::Flat(outer));
            }
        }
        let elem_nulls = hdr.layers.last().and_then(|(_, n)| n.clone());
        let child_payload_mask: Option<Bitmap> = if has_payload {
            let mut cur: Option<Bitmap> = payload_mask.cloned();
            let mut cur_len = expected_len;
            for d in 0..hdr.layers.len() {
                let next_len = if d + 1 < hdr.layers.len() {
                    hdr.layers[d].0.last().copied().unwrap_or(0) as usize
                } else {
                    hdr.total_struct_items
                };
                let cur_nulls = if d == 0 {
                    hdr.outer_nulls.as_ref()
                } else {
                    hdr.layers[d - 1].1.as_ref()
                };
                cur = expand_list_mask_for_layer(
                    cur.as_ref(),
                    cur_nulls,
                    &hdr.layers[d].0,
                    cur_len,
                    next_len,
                )?;
                cur_len = next_len;
            }
            if let Some(en) = elem_nulls.as_ref()
                && !en.all_ones()
            {
                cur = Some(match cur {
                    Some(bm) => bm.and(en)?,
                    None => en.clone(),
                });
            }
            cur
        } else {
            None
        };

        let mut child_cols = Vec::with_capacity(node.children.len());
        for (f, child) in struct_fields.iter().zip(node.children.iter()) {
            let child_col = decode_shredded_struct_node_with_meta(
                meta,
                rg_idx,
                mb_idx,
                child,
                f.nullable,
                hdr.total_struct_items,
                None,
                child_payload_mask.as_ref(),
                dict_source,
                read_block,
                resolved_chunks,
                decoded_p1,
            )?;
            child_cols.push(child_col);
        }
        let inner_struct = DecodedFlatColumn::try_new(
            DecodedFlat::Struct(Box::new(DecodedStruct {
                fields: struct_fields.clone(),
                columns: child_cols,
                row_count: hdr.total_struct_items,
            })),
            elem_nulls,
        )?;
        let mut cur_col = DecodedColumn::Flat(inner_struct);
        for d in (0..hdr.layers.len()).rev() {
            let layer_nulls = if d == 0 {
                hdr.outer_nulls.clone()
            } else {
                hdr.layers[d - 1].1.clone()
            };
            let offsets = std::mem::take(&mut hdr.layers[d].0);
            cur_col = DecodedColumn::Flat(DecodedFlatColumn::try_new(
                DecodedFlat::List(Box::new(DecodedList {
                    item_type: list_types[d].clone(),
                    offsets,
                    values: Box::new(cur_col),
                })),
                layer_nulls,
            )?);
        }
        return Ok(cur_col);
    }

    if let PhysicalType::Struct(struct_fields) = dt {
        if struct_fields.len() != node.children.len() {
            return Err(FormatError::Corrupt {
                reason: "shredded struct children length mismatch",
            });
        }
        let blk = &meta.rg_blocks(pidx, rg_idx)[mb_idx];
        let raw = if blk.stored_len > 0 {
            read_block.read_block(blk)?
        } else {
            Cow::Borrowed(&[][..])
        };
        let mut struct_nulls =
            decode_shredded_struct_header(&raw, blk, expected_len, node.is_varlen_child)?;
        if expected_len == 0 {
            return Ok(DecodedColumn::Flat(DecodedFlatColumn::empty(dt)));
        }
        if !node.is_varlen_child
            && let Some(m) = mask
            && !m.all_ones()
        {
            struct_nulls = Some(match struct_nulls {
                Some(bm) => bm.and(m)?,
                None => m.clone(),
            });
        }
        if blk.encoding == Encoding::ConstNull
            || struct_nulls.as_ref().is_some_and(Bitmap::all_zeros)
        {
            return DecodedColumn::try_new_const(ScalarValue::Null(dt.clone()), expected_len);
        }
        let child_mask = if !node.is_varlen_child { mask } else { None };
        let child_payload_owned: Option<Bitmap>;
        let child_payload_mask: Option<&Bitmap> = if has_payload {
            match (
                payload_mask,
                struct_nulls.as_ref().filter(|n| !n.all_ones()),
            ) {
                (Some(pm), Some(sn)) => {
                    child_payload_owned = Some(pm.and(sn)?);
                    child_payload_owned.as_ref()
                }
                (Some(pm), None) => Some(pm),
                (None, Some(sn)) => Some(sn),
                (None, None) => None,
            }
        } else {
            None
        };
        let mut child_cols = Vec::with_capacity(node.children.len());
        for (f, child) in struct_fields.iter().zip(node.children.iter()) {
            let child_col = decode_shredded_struct_node_with_meta(
                meta,
                rg_idx,
                mb_idx,
                child,
                f.nullable,
                expected_len,
                child_mask,
                child_payload_mask,
                dict_source,
                read_block,
                resolved_chunks,
                decoded_p1,
            )?;
            child_cols.push(child_col);
        }
        return Ok(DecodedColumn::Flat(DecodedFlatColumn::try_new(
            DecodedFlat::Struct(Box::new(DecodedStruct {
                fields: struct_fields.clone(),
                columns: child_cols,
                row_count: expected_len,
            })),
            struct_nulls,
        )?));
    }

    // Leaf node.
    let blk = &meta.rg_blocks(pidx, rg_idx)[mb_idx];
    if meta.col_dir[pidx].locality_group == LocalityGroup::ExternalPayload {
        if expected_len == 0 {
            return Ok(DecodedColumn::Flat(DecodedFlatColumn::empty(dt)));
        }
        if blk.encoding == Encoding::ConstNull {
            if !nullable && payload_mask.is_some_and(Bitmap::all_zeros) {
                let placeholder = match dt {
                    PhysicalType::Binary => ScalarValue::Binary(Vec::new()),
                    _ => ScalarValue::Utf8(String::new()),
                };
                return DecodedColumn::try_new_const(placeholder, expected_len);
            }
            return DecodedColumn::try_new_const(ScalarValue::Null(dt.clone()), expected_len);
        }
        let Some(chunks) = resolved_chunks else {
            let placeholder = match dt {
                PhysicalType::Binary => ScalarValue::Binary(Vec::new()),
                _ => ScalarValue::Utf8(String::new()),
            };
            return DecodedColumn::try_new_const(placeholder, expected_len);
        };
        let owned_active;
        let active_mask: &Bitmap = match payload_mask {
            Some(m) => m,
            None => {
                owned_active = Bitmap::new_ones(expected_len);
                &owned_active
            }
        };
        let fill_masked_empty = !nullable;
        return match decoded_p1.and_then(|m| m.get(&pidx)) {
            Some(DecodedPhase1::SelectedPayloadRefs(selected)) => {
                reconstruct_payload_column_selected_with_opts(
                    expected_len,
                    selected,
                    active_mask,
                    fill_masked_empty,
                    chunks,
                    dt,
                )
            }
            Some(DecodedPhase1::FlatPayloadRefs(refs)) => {
                reconstruct_payload_column_from_flat_with_opts(
                    refs,
                    active_mask,
                    fill_masked_empty,
                    chunks,
                    dt,
                )
            }
            _ => {
                let raw = read_block.read_block(blk)?;
                let body = if node.is_varlen_child {
                    parse_varlen_payload_refs_body(&raw, expected_len)?.1
                } else {
                    &raw
                };
                let is_sparse = !active_mask.all_ones()
                    && active_mask.count_ones().saturating_mul(8) < expected_len;
                if is_sparse {
                    let selected = decode_payload_refs_selected(
                        body,
                        expected_len,
                        active_mask,
                        MAX_BATCH_DECODED_BYTES,
                    )?;
                    reconstruct_payload_column_selected_with_opts(
                        expected_len,
                        &selected,
                        active_mask,
                        fill_masked_empty,
                        chunks,
                        dt,
                    )
                } else {
                    let refs =
                        decode_payload_refs_flat(body, expected_len, MAX_BATCH_DECODED_BYTES)?;
                    reconstruct_payload_column_from_flat_with_opts(
                        &refs,
                        active_mask,
                        fill_masked_empty,
                        chunks,
                        dt,
                    )
                }
            }
        };
    }

    let raw = if blk.stored_len > 0 {
        read_block.read_block(blk)?
    } else {
        Cow::Borrowed(&[][..])
    };
    let dict = if blk.encoding == Encoding::Dict {
        dict_source.get(pidx)
    } else {
        None
    };
    if node.is_varlen_child {
        decode_varlen_child_block(&raw, blk, dt, expected_len, dict.as_deref())
    } else if let Some(m) = mask
        && !m.all_ones()
    {
        decode_mini_block_selected(&raw, blk, dt, dict.as_deref(), m)
    } else {
        decode_mini_block(&raw, blk, dt, dict.as_deref())
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn build_shredded_map_col_with_meta(
    mb_row_count: usize,
    cidx: usize,
    sm: &crate::format::ShreddedMapDir,
    skip_residual: bool,
    residual_flat: Option<&DecodedFlatColumn>,
    mask: &Bitmap,
    map_proj_by_col: &HashMap<usize, MapReadMode>,
    decoded_subs: &HashMap<usize, DecodedSubCol>,
) -> Result<DecodedColumn, FormatError> {
    let flat_map = match map_proj_by_col.get(&cidx) {
        Some(MapReadMode::KeysOnly) => {
            let mut sub_in_maps: Vec<(&str, &Bitmap)> = Vec::with_capacity(sm.keys.len());
            for ke in &sm.keys {
                if let Some(sub) = decoded_subs.get(&(ke.sub_col_idx as usize)) {
                    let bm = match sub {
                        DecodedSubCol::Full(s) => &s.in_map,
                        DecodedSubCol::InMapOnly(bm) => bm,
                    };
                    sub_in_maps.push((ke.key.as_str(), bm));
                }
            }
            unshred_map_keys_only_selected(
                mb_row_count,
                residual_flat.and_then(DecodedFlatColumn::nulls),
                residual_flat,
                &sub_in_maps,
                mask,
            )?
        }
        Some(MapReadMode::Keys(req_keys)) => {
            if req_keys.len() == 1
                && let Some(ke) = sm.keys.iter().find(|k| k.key == req_keys[0])
            {
                let Some(DecodedSubCol::Full(sub)) = decoded_subs.get(&(ke.sub_col_idx as usize))
                else {
                    return Err(FormatError::Corrupt {
                        reason: "missing full shredded subcol for single-key map read",
                    });
                };
                decode_single_map_key(
                    mb_row_count,
                    residual_flat.and_then(DecodedFlatColumn::nulls),
                    &ke.key,
                    sub,
                    if skip_residual { 0 } else { ke.residual_count },
                    residual_flat,
                )?
            } else {
                let mut subpairs: Vec<(&str, &ShreddedSubCol)> = Vec::new();
                for ke in &sm.keys {
                    if req_keys.iter().any(|rk| rk == &ke.key)
                        && let Some(DecodedSubCol::Full(sub)) =
                            decoded_subs.get(&(ke.sub_col_idx as usize))
                    {
                        subpairs.push((ke.key.as_str(), sub));
                    }
                }
                let pruned_residual = if skip_residual {
                    None
                } else {
                    residual_flat
                        .map(|res| filter_residual_to_keys(res, req_keys))
                        .transpose()?
                };
                unshred_map_selected(
                    mb_row_count,
                    pruned_residual.as_ref().and_then(DecodedFlatColumn::nulls),
                    pruned_residual.as_ref(),
                    &subpairs,
                    mask,
                )?
            }
        }
        None | Some(MapReadMode::Full) => {
            let mut subpairs: Vec<(&str, &ShreddedSubCol)> = Vec::with_capacity(sm.keys.len());
            for ke in &sm.keys {
                if let Some(DecodedSubCol::Full(sub)) = decoded_subs.get(&(ke.sub_col_idx as usize))
                {
                    subpairs.push((ke.key.as_str(), sub));
                }
            }
            unshred_map_selected(
                mb_row_count,
                residual_flat.and_then(DecodedFlatColumn::nulls),
                residual_flat,
                &subpairs,
                mask,
            )?
        }
    };
    Ok(DecodedColumn::Flat(flat_map))
}

pub(crate) fn mask_from_indices(row_count: usize, indices: &[usize]) -> Bitmap {
    let mut mask = Bitmap::new_zeroed(row_count);
    for &r in indices {
        let _ = mask.set(r, true);
    }
    mask
}
