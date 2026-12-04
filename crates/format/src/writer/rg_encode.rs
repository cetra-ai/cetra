//! Row Group and mini-block column encoding, shredded maps, blooms, and RG0 initialization.

use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::sync::Arc;

use crate::FormatError;
use crate::bitmap::Bitmap;
use crate::codec::dict::{DICT_PASSTHROUGH_MAX_BYTES, DictBuilder, DictValueKind, FileDict};
use crate::codec::nested::{
    encode_shredded_list_header, encode_shredded_struct_header, encode_shredded_subcol_with_codec,
    select_shredded_keys, shred_map,
};
use crate::codec::{
    EncodedMiniBlock, WriteProfile, encode_dict_codes_precomputed, encode_mini_block_with_locality,
    encode_varlen_child_block,
};
use crate::column::as_flat_cow;
use crate::column::{DecodedColumn, DecodedFlat, DecodedFlatColumn};
use crate::format::{
    BLOCK_FLAG_ALL_NULL, BLOCK_FLAG_HAS_NULLS, BLOCK_FLAG_NO_INLINE_PAYLOADS, BlockEntry, Codec,
    Encoding, FramedWriteInfo, LocalityGroup, MAX_BATCH_DECODED_BYTES, MAX_BLOOM_BYTES,
    MAX_FRAME_RAW_BYTES, MAX_PHYSICAL_COLUMNS, MAX_ROW_GROUPS, MAX_ROW_PAYLOAD_BYTES,
    MAX_ROWS_PER_FILE, RowGroupEntry, ShreddedMapDir, ShreddedMapKeyEntry, ShreddedStructDir,
    ShreddedStructField, write_framed_block, write_framed_block_adaptive,
};
use crate::parallel::{enter_executor_scope, parallel_map_in_order_static};
use crate::payload::chunker::{
    DedupBypassDetector, INLINE_PAYLOAD_THRESHOLD, chunk_json_array_continuation, chunk_payload,
};
use crate::payload::{
    EncodedPayloadRefs, PayloadRefRow, encode_payload_refs_adaptive, encode_payload_refs_l0_direct,
    encode_payload_refs_l0_from_bytes,
};
use crate::simd::bloom::{BloomIndex, Sbbf, cetra_bloom_hash};
use crate::simd::trigram::{MAX_TRIGRAM_BLOOM_BYTES, MIN_TRIGRAM_BLOOM_BYTES, TrigramBloom};
use crate::types::ScalarValue;
use crate::types::{FormatField, PhysicalType};

use super::l0_payload::{L0_LOCAL_PACK_IDX, LocalL0PayloadBuilder};
use super::{
    CetraWriter, LayoutHints, PendingPayloadMb, PhysColWriteState, PrechunkedRefs, Rg0DictResult,
    default_l1_codec,
};

/// Minimum compressed mini-block bytes required to emit a narrow-column trigram filter.
const MIN_NARROW_TRIGRAM_STORED_BYTES: usize = 2560;
/// Target SBBF false-positive probability.
const BLOOM_FPP: f64 = 0.01;
/// Tighter target SBBF false-positive probability for L1-sized `hot_bloom_col` lookups
/// (`16_000 < ndv <= 80_000`), keeping a 30k-key L1 Hot Tail well under `DEFAULT_TAIL_HINT` (`192 KiB`).
const HOT_BLOOM_FPP: f64 = 0.0001;
/// Ultra-tight SBBF false-positive probability for L0-sized `hot_bloom_col` files (`ndv <= 16_000`)
/// so multi-ID `IN` probes across hundreds of active L0 files produce ~0-1 false positives.
const HOT_BLOOM_L0_FPP: f64 = 0.00003;
/// Minimum Row Group rows required before spawning parallel RG worker threads.
pub(super) const MIN_PARALLEL_RG_ROWS: usize = 1_024;
/// Maximum bit density for narrow-column trigram blooms.
const MAX_NARROW_TRIGRAM_DENSITY: f64 = 0.50;
/// Maximum bit density for `L1Compact` `ExternalPayload` inline-string trigram blooms.
const MAX_PAYLOAD_INLINE_TRIGRAM_DENSITY: f64 = 0.72;

type PayloadPrefixCacheEntry = (usize, usize, Vec<(u16, u32)>);
type PayloadExactCacheEntry = (usize, Vec<(u16, u32)>);

pub(super) fn pack_mask_for_rows(rows: &[PayloadRefRow]) -> u64 {
    let mut mask = 0u64;
    for row in rows {
        if let PayloadRefRow::Chunks(refs) = row {
            for &(pack_idx, _) in refs {
                if pack_idx == L0_LOCAL_PACK_IDX {
                    continue;
                }
                if pack_idx < 63 {
                    mask |= 1u64 << pack_idx;
                } else {
                    mask |= 1u64 << 63;
                }
            }
        }
    }
    mask
}

pub(super) enum CoreWriteStep {
    Col(usize),
    HotShredded,
    OtherShredded,
}

/// Returns `true` iff every non-null row in `rows` references at least one external `.ctpk`
/// chunk and ZERO rows are `Inline` or reference `L0_LOCAL_PACK_IDX`.
#[inline]
pub(super) fn payload_ref_rows_all_external_or_null(rows: &[PayloadRefRow]) -> bool {
    rows.iter().all(|r| match r {
        PayloadRefRow::Null => true,
        PayloadRefRow::Inline(_) => false,
        PayloadRefRow::Chunks(refs) => {
            !refs.is_empty() && refs.iter().all(|&(pidx, _)| pidx != L0_LOCAL_PACK_IDX)
        }
    })
}

/// Appends `(pack_idx, cid, base_global_row + local_r)` for every external `.ctpk` chunk ref
/// (`pack_idx != L0_LOCAL_PACK_IDX`) into `cr01_entries[cidx]`.
pub(super) fn record_cr01_rows(
    cr01_entries: &mut HashMap<usize, Vec<(u16, u32, u32)>>,
    cidx: usize,
    base_global_row: u32,
    rows: &[PayloadRefRow],
) {
    let mut dst: Option<&mut Vec<(u16, u32, u32)>> = None;
    for (local_r, row) in rows.iter().enumerate() {
        if let PayloadRefRow::Chunks(refs) = row {
            let global_row = base_global_row + local_r as u32;
            for &(pack_idx, cid) in refs {
                if pack_idx != L0_LOCAL_PACK_IDX {
                    if dst.is_none() {
                        dst = Some(cr01_entries.entry(cidx).or_default());
                    }
                    if let Some(vec) = dst.as_deref_mut() {
                        vec.push((pack_idx, cid, global_row));
                    }
                }
            }
        }
    }
}

/// Returns the deterministic write ordering for `Core` columns and shredded map sub-columns.
///
/// - When `layout.core_col_tiers` is empty: preserves natural schema order for all
///   `LocalityGroup::Core` columns, followed by `HotShredded` and `OtherShredded`.
/// - Otherwise emits each configured tier in order (deduplicating across tiers in schema order),
///   inserting `HotShredded` immediately after `layout.hot_shredded_after_tier` (or immediately
///   before `OtherShredded` if `None` or out of bounds), then `OtherShredded`, then remaining `Core`
///   columns in schema order.
pub(super) fn core_column_plan(
    layout: &LayoutHints,
    fields: &[FormatField],
    logical_locality: &[LocalityGroup],
) -> Vec<CoreWriteStep> {
    let mut steps = Vec::with_capacity(fields.len() + 2);
    if layout.core_col_tiers.is_empty() {
        for (cidx, _) in fields.iter().enumerate() {
            if logical_locality[cidx] == LocalityGroup::Core {
                steps.push(CoreWriteStep::Col(cidx));
            }
        }
        steps.push(CoreWriteStep::HotShredded);
        steps.push(CoreWriteStep::OtherShredded);
        return steps;
    }

    let mut placed = vec![false; fields.len()];
    let mut hot_shredded_emitted = false;
    for (t, tier) in layout.core_col_tiers.iter().enumerate() {
        for (cidx, field) in fields.iter().enumerate() {
            if logical_locality[cidx] == LocalityGroup::Core
                && !placed[cidx]
                && tier.iter().any(|n| n == &field.name)
            {
                steps.push(CoreWriteStep::Col(cidx));
                placed[cidx] = true;
            }
        }
        if layout.hot_shredded_after_tier == Some(t) && !hot_shredded_emitted {
            steps.push(CoreWriteStep::HotShredded);
            hot_shredded_emitted = true;
        }
    }
    if !hot_shredded_emitted {
        steps.push(CoreWriteStep::HotShredded);
    }
    steps.push(CoreWriteStep::OtherShredded);
    for (cidx, _) in fields.iter().enumerate() {
        if logical_locality[cidx] == LocalityGroup::Core && !placed[cidx] {
            steps.push(CoreWriteStep::Col(cidx));
        }
    }
    steps
}

impl<'a, W: Write, PW: Write> CetraWriter<'a, W, PW> {
    pub(super) fn flush_rg_columns(
        &mut self,
        rg_cols: &[Arc<DecodedColumn>],
        base_row_off: usize,
        rg_rows: usize,
        mut prechunked: Option<PrechunkedRefs<'_>>,
    ) -> Result<(), FormatError> {
        if rg_rows == 0 {
            return Ok(());
        }
        if self.rg_entries.len() >= MAX_ROW_GROUPS {
            return Err(FormatError::BoundsExceeded {
                reason: "row group count exceeds MAX_ROW_GROUPS",
            });
        }
        let next_total = self.total_rows.saturating_add(rg_rows as u64);
        if next_total > MAX_ROWS_PER_FILE {
            return Err(FormatError::BoundsExceeded {
                reason: "total row count exceeds MAX_ROWS_PER_FILE",
            });
        }

        let first_row_u32 =
            u32::try_from(self.total_rows).map_err(|_| FormatError::BoundsExceeded {
                reason: "row_group first_row overflows u32",
            })?;

        let _exec_guard = enter_executor_scope(self.options.executor.as_ref());

        // Gate RG-level worker thread spawning on large RGs so tiny/1-row flushes stay 1T.
        let rg_threads = if rg_rows >= MIN_PARALLEL_RG_ROWS {
            self.options.write_threads
        } else {
            1
        };

        // RG0 initialization: promote ShreddedMap keys (L1Compact) & seed FileDicts
        // BEFORE building RG0 blooms so dict-encoded columns hash only unique dict entries.
        let is_rg0 = !self.rg0_initialized;
        if is_rg0 {
            if rg_threads > 1 {
                self.init_rg0_parallel(rg_cols, base_row_off, rg_rows)?;
            } else {
                self.init_rg0(rg_cols, base_row_off, rg_rows)?;
            }
            self.promote_generic_wide_utf8_cols(rg_cols, base_row_off, rg_rows)?;
            self.rg0_initialized = true;
        }

        // Build per-RG SBBF bloom filters immediately (never accumulate file-wide Vec<u64>).
        let mut bloom_indices: Vec<usize> = self.bloom_col_set.iter().copied().collect();
        bloom_indices.sort_unstable();
        if rg_threads > 1 && bloom_indices.len() > 1 {
            let profile = self.options.profile;
            let bloom_tasks: Vec<_> = bloom_indices
                .into_iter()
                .map(|cidx| {
                    let col_name = &self.schema.fields()[cidx].name;
                    let is_hot_bloom =
                        self.options.hot_bloom_col.as_deref() == Some(col_name.as_str());
                    let is_unique_bloom = self
                        .options
                        .layout
                        .unique_bloom_cols
                        .iter()
                        .any(|n| n == col_name);
                    let rg0_dict = if is_rg0 {
                        self.phys_col_meta[cidx].dict.clone()
                    } else {
                        None
                    };
                    (
                        cidx,
                        Arc::clone(&rg_cols[cidx]),
                        is_hot_bloom,
                        is_unique_bloom,
                        rg0_dict,
                    )
                })
                .collect();
            let results = parallel_map_in_order_static(
                bloom_tasks,
                rg_threads,
                move |(cidx, col, is_hot_bloom, is_unique_bloom, rg0_dict)| {
                    let (sbbf, had_any) = build_rg_sbbf(
                        &col,
                        base_row_off,
                        rg_rows,
                        profile,
                        is_hot_bloom,
                        is_unique_bloom,
                        rg0_dict.as_deref(),
                    )?;
                    Ok((cidx, sbbf, had_any))
                },
            )?;
            for (cidx, sbbf, had_any) in results {
                if had_any {
                    self.bloom_has_values.insert(cidx, true);
                }
                if let Some(rgs) = self.bloom_rgs.get_mut(&cidx) {
                    rgs.push(sbbf);
                }
            }
        } else {
            for cidx in bloom_indices {
                let col_name = &self.schema.fields()[cidx].name;
                let is_hot_bloom = self.options.hot_bloom_col.as_deref() == Some(col_name.as_str());
                let is_unique_bloom = self
                    .options
                    .layout
                    .unique_bloom_cols
                    .iter()
                    .any(|n| n == col_name);
                let rg0_dict = if is_rg0 {
                    self.phys_col_meta[cidx].dict.as_deref()
                } else {
                    None
                };
                let (sbbf, had_any) = build_rg_sbbf(
                    &rg_cols[cidx],
                    base_row_off,
                    rg_rows,
                    self.options.profile,
                    is_hot_bloom,
                    is_unique_bloom,
                    rg0_dict,
                )?;
                if had_any {
                    self.bloom_has_values.insert(cidx, true);
                }
                if let Some(rgs) = self.bloom_rgs.get_mut(&cidx) {
                    rgs.push(sbbf);
                }
            }
        }

        let zstd_level = self.options.zstd_level;
        let preferred_codec = match self.options.profile {
            WriteProfile::L0Fast => Codec::Lz4,
            WriteProfile::L1Compact => default_l1_codec(),
        };

        let mut core_buf = Vec::new();
        let mut wide_buf = Vec::new();
        let mut l0_local_builder = std::mem::replace(
            &mut self.pending_l0_local,
            LocalL0PayloadBuilder::new_with_threads(
                preferred_codec,
                zstd_level,
                self.options.write_threads,
            ),
        );

        let core_offset = self.cur_data_offset;
        let mb_size = self.options.mini_block_size;
        let schema = Arc::clone(&self.schema);
        let fields = schema.fields();
        let mut rg_pack_mask = 0u64;

        let (core_len, wide_offset) = if rg_threads > 1 {
            self.encode_rg_columns_parallel(
                rg_cols,
                base_row_off,
                rg_rows,
                first_row_u32,
                mb_size,
                core_offset,
                preferred_codec,
                zstd_level,
                prechunked,
                &mut core_buf,
                &mut wide_buf,
                &mut l0_local_builder,
                &mut rg_pack_mask,
            )?
        } else {
            let mut deferred_wide_residuals: Vec<(usize, Vec<EncodedMiniBlock>, Vec<u16>)> =
                Vec::new();
            let mut deferred_nested_payloads: Vec<DeferredNestedPayloadMb> = Vec::new();
            for step in core_column_plan(&self.options.layout, fields, &self.logical_locality) {
                match step {
                    CoreWriteStep::Col(cidx) => {
                        if let Some(&dir_idx) = self.logical_to_shredded_struct.get(&cidx) {
                            let dir = self.shredded_structs[dir_idx].clone();
                            let encoded = self.encode_shredded_struct_for_rg(
                                &dir,
                                &rg_cols[cidx],
                                base_row_off,
                                rg_rows,
                                first_row_u32,
                                mb_size,
                                zstd_level,
                                false,
                            )?;
                            commit_shredded_struct_result(
                                &mut self.phys_col_meta,
                                &mut self.phys_blocks,
                                &mut self.narrow_trigrams,
                                &mut deferred_nested_payloads,
                                encoded,
                                core_offset,
                                &mut core_buf,
                            )?;
                        } else {
                            self.encode_rg_scalar_or_nested_col(
                                cidx,
                                &rg_cols[cidx],
                                base_row_off,
                                rg_rows,
                                first_row_u32,
                                mb_size,
                                core_offset,
                                zstd_level,
                                &mut core_buf,
                            )?;
                        }
                    }
                    CoreWriteStep::HotShredded => {
                        self.encode_shredded_maps_group(
                            rg_cols,
                            base_row_off,
                            rg_rows,
                            first_row_u32,
                            mb_size,
                            core_offset,
                            zstd_level,
                            true,
                            &mut core_buf,
                            &mut deferred_wide_residuals,
                        )?;
                    }
                    CoreWriteStep::OtherShredded => {
                        self.encode_shredded_maps_group(
                            rg_cols,
                            base_row_off,
                            rg_rows,
                            first_row_u32,
                            mb_size,
                            core_offset,
                            zstd_level,
                            false,
                            &mut core_buf,
                            &mut deferred_wide_residuals,
                        )?;
                    }
                }
            }

            let core_len =
                u32::try_from(core_buf.len()).map_err(|_| FormatError::BoundsExceeded {
                    reason: "row group core_len overflows u32",
                })?;
            let wide_offset = core_offset.checked_add(u64::from(core_len)).ok_or(
                FormatError::BoundsExceeded {
                    reason: "wide_offset overflow",
                },
            )?;

            // Phase C: Write WideRow blocks (regular WideRow cols, deferred shredded residuals, and PayloadRefs).
            for (logical_col, mb_residuals, mb_row_counts) in deferred_wide_residuals {
                let mut cur_first = first_row_u32;
                for (enc, rc) in mb_residuals.iter().zip(mb_row_counts.iter()) {
                    let lz4_cap = if enc.raw_body.len() >= 8 * 1024 {
                        108
                    } else {
                        0
                    };
                    let entry = enc.write_framed_entry_adaptive(
                        cur_first,
                        *rc,
                        wide_offset,
                        zstd_level,
                        lz4_cap,
                        0,
                        &mut wide_buf,
                    )?;
                    self.phys_blocks[logical_col].push(entry);
                    cur_first += u32::from(*rc);
                }
            }

            for (cidx, rg_col) in rg_cols.iter().enumerate() {
                match self.logical_locality[cidx] {
                    LocalityGroup::Core => {}
                    LocalityGroup::WideRow => {
                        if self.logical_to_shredded.contains_key(&cidx) {
                            continue;
                        }
                        if let Some(&dir_idx) = self.logical_to_shredded_struct.get(&cidx) {
                            let dir = self.shredded_structs[dir_idx].clone();
                            let encoded = self.encode_shredded_struct_for_rg(
                                &dir,
                                rg_col,
                                base_row_off,
                                rg_rows,
                                first_row_u32,
                                mb_size,
                                zstd_level,
                                true,
                            )?;
                            commit_shredded_struct_result(
                                &mut self.phys_col_meta,
                                &mut self.phys_blocks,
                                &mut self.narrow_trigrams,
                                &mut deferred_nested_payloads,
                                encoded,
                                wide_offset,
                                &mut wide_buf,
                            )?;
                            continue;
                        }
                        self.encode_rg_scalar_or_nested_col(
                            cidx,
                            rg_col,
                            base_row_off,
                            rg_rows,
                            first_row_u32,
                            mb_size,
                            wide_offset,
                            zstd_level,
                            &mut wide_buf,
                        )?;
                    }
                    LocalityGroup::ExternalPayload => {
                        self.encode_rg_payload_col(
                            cidx,
                            rg_col,
                            base_row_off,
                            rg_rows,
                            first_row_u32,
                            mb_size,
                            wide_offset,
                            preferred_codec,
                            zstd_level,
                            prechunked.as_mut().map(|(m, l0)| (*m, l0.as_deref_mut())),
                            &mut wide_buf,
                            &mut l0_local_builder,
                            &mut rg_pack_mask,
                        )?;
                    }
                }
            }

            if !deferred_nested_payloads.is_empty() {
                self.encode_deferred_nested_payloads(
                    deferred_nested_payloads,
                    wide_offset,
                    preferred_codec,
                    zstd_level,
                    prechunked.as_mut().map(|(m, l0)| (*m, l0.as_deref_mut())),
                    &mut wide_buf,
                    &mut l0_local_builder,
                    &mut rg_pack_mask,
                )?;
            }
            (core_len, wide_offset)
        };

        if core_buf.len() > MAX_BATCH_DECODED_BYTES {
            return Err(FormatError::BoundsExceeded {
                reason: "row group core_len exceeds MAX_BATCH_DECODED_BYTES",
            });
        }
        if wide_buf.len() > MAX_BATCH_DECODED_BYTES {
            return Err(FormatError::BoundsExceeded {
                reason: "row group wide_len exceeds MAX_BATCH_DECODED_BYTES",
            });
        }
        let wide_len = u32::try_from(wide_buf.len()).map_err(|_| FormatError::BoundsExceeded {
            reason: "row group wide_len overflows u32",
        })?;
        let after_wide =
            wide_offset
                .checked_add(u64::from(wide_len))
                .ok_or(FormatError::BoundsExceeded {
                    reason: "after_wide offset overflow",
                })?;

        let l0_finalized = l0_local_builder.finalize()?;
        let (l0_payload_offset, l0_payload_len) = if l0_finalized.is_empty() {
            (0u64, 0u32)
        } else {
            (after_wide, l0_finalized.total_len())
        };

        self.rg_entries.push(RowGroupEntry {
            first_row: first_row_u32,
            row_count: rg_rows as u32,
            core_offset,
            core_len,
            wide_len,
            wide_offset,
            l0_payload_offset,
            l0_payload_len,
            rg_flags: 0,
            l0_dir_len: l0_finalized.dir_len(),
            pack_mask: rg_pack_mask,
        });

        if !core_buf.is_empty() {
            self.out.write_all(&core_buf)?;
        }
        if !wide_buf.is_empty() {
            self.out.write_all(&wide_buf)?;
        }
        if !l0_finalized.is_empty() {
            l0_finalized.write_into(&mut self.out)?;
        }

        self.cur_data_offset = after_wide.checked_add(u64::from(l0_payload_len)).ok_or(
            FormatError::BoundsExceeded {
                reason: "cur_data_offset overflow",
            },
        )?;
        self.total_rows = next_total;
        self.core_bytes = self.core_bytes.saturating_add(u64::from(core_len));
        self.wide_bytes = self.wide_bytes.saturating_add(u64::from(wide_len));
        self.l0_payload_bytes = self
            .l0_payload_bytes
            .saturating_add(u64::from(l0_payload_len));
        self.rg0_dict_codes.clear();

        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn encode_rg_columns_parallel(
        &mut self,
        rg_cols: &[Arc<DecodedColumn>],
        base_row_off: usize,
        rg_rows: usize,
        first_row_u32: u32,
        mb_size: usize,
        core_offset: u64,
        preferred_codec: Codec,
        zstd_level: i32,
        mut prechunked: Option<PrechunkedRefs<'_>>,
        core_buf: &mut Vec<u8>,
        wide_buf: &mut Vec<u8>,
        l0_local_builder: &mut LocalL0PayloadBuilder,
        rg_pack_mask: &mut u64,
    ) -> Result<(u32, u64), FormatError> {
        let num_logical = self.schema.len();
        let num_shredded = self.shredded_maps.len();
        let mut rg0_codes_map = std::mem::take(&mut self.rg0_dict_codes);

        enum RgEncodeTask {
            ShreddedMap {
                s_idx: usize,
                sm: ShreddedMapDir,
                is_hot: bool,
                col: Arc<DecodedColumn>,
            },
            ShreddedStruct {
                cidx: usize,
                dir: ShreddedStructDir,
                col: Arc<DecodedColumn>,
                dt: PhysicalType,
                is_wide_row: bool,
                leaf_dicts: HashMap<usize, Arc<FileDict>>,
                leaf_precomputed_rg0: HashMap<usize, (Vec<u32>, Option<Bitmap>)>,
                payload_leaves: HashSet<usize>,
                narrow_trigram_cols: HashSet<usize>,
            },
            ScalarOrNested {
                cidx: usize,
                col: Arc<DecodedColumn>,
                dt: PhysicalType,
                is_wide_row: bool,
                dict: Option<Arc<FileDict>>,
                track_trigram: bool,
                precomputed_rg0: Option<(Vec<u32>, Option<Bitmap>)>,
            },
        }

        enum RgEncodeResult {
            ShreddedMap(usize, EncodedShreddedMap),
            ShreddedStruct(usize, EncodedShreddedStruct),
            ScalarOrNested(usize, EncodedScalarCol),
        }

        // Schedule heaviest tasks (shredded maps + shredded structs + WideRow cols) before small Core cols.
        let mut tasks = Vec::with_capacity(num_shredded + num_logical);
        for s_idx in 0..num_shredded {
            let sm = self.shredded_maps[s_idx].clone();
            let logical_col = sm.logical_col_idx as usize;
            let col_name = &self.schema.fields()[logical_col].name;
            let is_hot = self
                .options
                .layout
                .hot_shredded_map_cols
                .iter()
                .any(|n| n == col_name);
            tasks.push(RgEncodeTask::ShreddedMap {
                s_idx,
                sm,
                is_hot,
                col: Arc::clone(&rg_cols[logical_col]),
            });
        }
        for (cidx, col) in rg_cols.iter().enumerate().take(num_logical) {
            if self.logical_locality[cidx] == LocalityGroup::WideRow
                && !self.logical_to_shredded.contains_key(&cidx)
            {
                if let Some(&dir_idx) = self.logical_to_shredded_struct.get(&cidx) {
                    let dir = self.shredded_structs[dir_idx].clone();
                    let mut leaf_dicts = HashMap::new();
                    let mut leaf_precomputed_rg0 = HashMap::new();
                    collect_struct_tree_dicts_and_codes(
                        &dir.children,
                        &self.phys_col_meta,
                        &mut rg0_codes_map,
                        &mut leaf_dicts,
                        &mut leaf_precomputed_rg0,
                    );
                    tasks.push(RgEncodeTask::ShreddedStruct {
                        cidx,
                        dir,
                        col: Arc::clone(col),
                        dt: self.schema.fields()[cidx].data_type.clone(),
                        is_wide_row: true,
                        leaf_dicts,
                        leaf_precomputed_rg0,
                        payload_leaves: self.shredded_payload_leaves.clone(),
                        narrow_trigram_cols: self.narrow_trigram_col_set.clone(),
                    });
                } else {
                    tasks.push(RgEncodeTask::ScalarOrNested {
                        cidx,
                        col: Arc::clone(col),
                        dt: self.schema.fields()[cidx].data_type.clone(),
                        is_wide_row: true,
                        dict: self.phys_col_meta[cidx].dict.clone(),
                        track_trigram: self.narrow_trigram_col_set.contains(&cidx),
                        precomputed_rg0: rg0_codes_map.remove(&cidx),
                    });
                }
            }
        }
        for (cidx, col) in rg_cols.iter().enumerate().take(num_logical) {
            if self.logical_locality[cidx] == LocalityGroup::Core {
                if let Some(&dir_idx) = self.logical_to_shredded_struct.get(&cidx) {
                    let dir = self.shredded_structs[dir_idx].clone();
                    let mut leaf_dicts = HashMap::new();
                    let mut leaf_precomputed_rg0 = HashMap::new();
                    collect_struct_tree_dicts_and_codes(
                        &dir.children,
                        &self.phys_col_meta,
                        &mut rg0_codes_map,
                        &mut leaf_dicts,
                        &mut leaf_precomputed_rg0,
                    );
                    tasks.push(RgEncodeTask::ShreddedStruct {
                        cidx,
                        dir,
                        col: Arc::clone(col),
                        dt: self.schema.fields()[cidx].data_type.clone(),
                        is_wide_row: false,
                        leaf_dicts,
                        leaf_precomputed_rg0,
                        payload_leaves: self.shredded_payload_leaves.clone(),
                        narrow_trigram_cols: self.narrow_trigram_col_set.clone(),
                    });
                } else {
                    tasks.push(RgEncodeTask::ScalarOrNested {
                        cidx,
                        col: Arc::clone(col),
                        dt: self.schema.fields()[cidx].data_type.clone(),
                        is_wide_row: false,
                        dict: self.phys_col_meta[cidx].dict.clone(),
                        track_trigram: self.narrow_trigram_col_set.contains(&cidx),
                        precomputed_rg0: rg0_codes_map.remove(&cidx),
                    });
                }
            }
        }

        let profile = self.options.profile;

        let encoded = parallel_map_in_order_static(
            tasks,
            self.options.write_threads,
            move |task| match task {
                RgEncodeTask::ShreddedMap {
                    s_idx,
                    sm,
                    is_hot,
                    col,
                } => {
                    let res = encode_shredded_map_to_local(
                        &sm,
                        is_hot,
                        &col,
                        base_row_off,
                        rg_rows,
                        first_row_u32,
                        mb_size,
                        profile,
                        zstd_level,
                    )?;
                    Ok(RgEncodeResult::ShreddedMap(s_idx, res))
                }
                RgEncodeTask::ShreddedStruct {
                    cidx,
                    dir,
                    col,
                    dt,
                    is_wide_row,
                    leaf_dicts,
                    leaf_precomputed_rg0,
                    payload_leaves,
                    narrow_trigram_cols,
                } => {
                    let res = encode_shredded_struct_to_local(
                        &dir,
                        &col,
                        &dt,
                        profile,
                        is_wide_row,
                        &leaf_dicts,
                        &leaf_precomputed_rg0,
                        &payload_leaves,
                        &narrow_trigram_cols,
                        base_row_off,
                        rg_rows,
                        first_row_u32,
                        mb_size,
                        zstd_level,
                    )?;
                    Ok(RgEncodeResult::ShreddedStruct(cidx, res))
                }
                RgEncodeTask::ScalarOrNested {
                    cidx,
                    col,
                    dt,
                    is_wide_row,
                    dict,
                    track_trigram,
                    precomputed_rg0,
                } => {
                    let mut local_buf = Vec::new();
                    let mut blocks = Vec::new();
                    let mut local_tris = Vec::new();
                    let (used_dict_encoding, has_non_dict_data_block, null_count_total) =
                        encode_scalar_or_nested_col_into(
                            &col,
                            &dt,
                            profile,
                            is_wide_row,
                            dict.as_deref(),
                            precomputed_rg0,
                            base_row_off,
                            rg_rows,
                            first_row_u32,
                            mb_size,
                            0,
                            zstd_level,
                            &mut local_buf,
                            &mut blocks,
                            track_trigram.then_some(&mut local_tris),
                        )?;
                    Ok(RgEncodeResult::ScalarOrNested(
                        cidx,
                        EncodedScalarCol {
                            local_buf,
                            blocks,
                            used_dict_encoding,
                            has_non_dict_data_block,
                            null_count_total,
                            narrow_trigrams: track_trigram.then_some(local_tris),
                        },
                    ))
                }
            },
        )?;

        let mut col_results: Vec<Option<EncodedScalarCol>> =
            (0..num_logical).map(|_| None).collect();
        let mut struct_results: Vec<Option<EncodedShreddedStruct>> =
            (0..num_logical).map(|_| None).collect();
        let mut shred_results: Vec<Option<EncodedShreddedMap>> =
            (0..num_shredded).map(|_| None).collect();
        for item in encoded {
            match item {
                RgEncodeResult::ScalarOrNested(cidx, res) => {
                    col_results[cidx] = Some(res);
                }
                RgEncodeResult::ShreddedStruct(cidx, res) => {
                    struct_results[cidx] = Some(res);
                }
                RgEncodeResult::ShreddedMap(s_idx, res) => {
                    shred_results[s_idx] = Some(res);
                }
            }
        }

        let schema = Arc::clone(&self.schema);
        let fields = schema.fields();

        let mut deferred_nested_payloads: Vec<DeferredNestedPayloadMb> = Vec::new();
        for step in core_column_plan(&self.options.layout, fields, &self.logical_locality) {
            match step {
                CoreWriteStep::Col(cidx) => {
                    if let Some(sres) = struct_results[cidx].take() {
                        commit_shredded_struct_result(
                            &mut self.phys_col_meta,
                            &mut self.phys_blocks,
                            &mut self.narrow_trigrams,
                            &mut deferred_nested_payloads,
                            sres,
                            core_offset,
                            core_buf,
                        )?;
                    } else if let Some(res) = col_results[cidx].take() {
                        commit_scalar_col_result(
                            &mut self.phys_col_meta,
                            &mut self.phys_blocks,
                            &mut self.narrow_trigrams,
                            cidx,
                            res,
                            core_offset,
                            core_buf,
                        )?;
                    }
                }
                CoreWriteStep::HotShredded => {
                    for (sm, slot) in self.shredded_maps.iter_mut().zip(shred_results.iter_mut()) {
                        if let Some(shred) = slot.as_mut()
                            && shred.is_hot
                        {
                            commit_shredded_subcols(
                                sm,
                                &mut self.phys_blocks,
                                shred,
                                core_offset,
                                core_buf,
                            )?;
                        }
                    }
                }
                CoreWriteStep::OtherShredded => {
                    for (sm, slot) in self.shredded_maps.iter_mut().zip(shred_results.iter_mut()) {
                        if let Some(shred) = slot.as_mut()
                            && !shred.is_hot
                        {
                            commit_shredded_subcols(
                                sm,
                                &mut self.phys_blocks,
                                shred,
                                core_offset,
                                core_buf,
                            )?;
                        }
                    }
                }
            }
        }

        let core_len = u32::try_from(core_buf.len()).map_err(|_| FormatError::BoundsExceeded {
            reason: "row group core_len overflows u32",
        })?;
        let wide_offset =
            core_offset
                .checked_add(u64::from(core_len))
                .ok_or(FormatError::BoundsExceeded {
                    reason: "wide_offset overflow",
                })?;

        // Phase C: Deferred shredded map residuals (B1 then B2), then WideRow & ExternalPayload in cidx order.
        for slot in &mut shred_results {
            if slot.as_ref().is_some_and(|s| s.is_hot)
                && let Some(shred) = slot.take()
            {
                self.phys_col_meta[shred.logical_col].null_count_total = self.phys_col_meta
                    [shred.logical_col]
                    .null_count_total
                    .saturating_add(shred.res_null_count_total);
                append_col_blocks(
                    wide_buf,
                    wide_offset,
                    &shred.local_wide_buf,
                    shred.residual_blocks,
                    &mut self.phys_blocks[shred.logical_col],
                )?;
            }
        }
        for slot in &mut shred_results {
            if let Some(shred) = slot.take() {
                self.phys_col_meta[shred.logical_col].null_count_total = self.phys_col_meta
                    [shred.logical_col]
                    .null_count_total
                    .saturating_add(shred.res_null_count_total);
                append_col_blocks(
                    wide_buf,
                    wide_offset,
                    &shred.local_wide_buf,
                    shred.residual_blocks,
                    &mut self.phys_blocks[shred.logical_col],
                )?;
            }
        }

        for (cidx, rg_col) in rg_cols.iter().enumerate() {
            match self.logical_locality[cidx] {
                LocalityGroup::Core => {}
                LocalityGroup::WideRow => {
                    if let Some(sres) = struct_results[cidx].take() {
                        commit_shredded_struct_result(
                            &mut self.phys_col_meta,
                            &mut self.phys_blocks,
                            &mut self.narrow_trigrams,
                            &mut deferred_nested_payloads,
                            sres,
                            wide_offset,
                            wide_buf,
                        )?;
                    } else if let Some(res) = col_results[cidx].take() {
                        commit_scalar_col_result(
                            &mut self.phys_col_meta,
                            &mut self.phys_blocks,
                            &mut self.narrow_trigrams,
                            cidx,
                            res,
                            wide_offset,
                            wide_buf,
                        )?;
                    }
                }
                LocalityGroup::ExternalPayload => {
                    self.encode_rg_payload_col(
                        cidx,
                        rg_col,
                        base_row_off,
                        rg_rows,
                        first_row_u32,
                        mb_size,
                        wide_offset,
                        preferred_codec,
                        zstd_level,
                        prechunked.as_mut().map(|(m, l0)| (*m, l0.as_deref_mut())),
                        wide_buf,
                        l0_local_builder,
                        rg_pack_mask,
                    )?;
                }
            }
        }

        if !deferred_nested_payloads.is_empty() {
            self.encode_deferred_nested_payloads(
                deferred_nested_payloads,
                wide_offset,
                preferred_codec,
                zstd_level,
                prechunked.as_mut().map(|(m, l0)| (*m, l0.as_deref_mut())),
                wide_buf,
                l0_local_builder,
                rg_pack_mask,
            )?;
        }

        Ok((core_len, wide_offset))
    }

    #[allow(clippy::too_many_arguments)]
    fn encode_shredded_maps_group(
        &mut self,
        rg_cols: &[Arc<DecodedColumn>],
        base_row_off: usize,
        rg_rows: usize,
        first_row_u32: u32,
        mb_size: usize,
        core_offset: u64,
        zstd_level: i32,
        want_hot: bool,
        core_buf: &mut Vec<u8>,
        deferred_wide_residuals: &mut Vec<(usize, Vec<EncodedMiniBlock>, Vec<u16>)>,
    ) -> Result<(), FormatError> {
        let num_shredded = self.shredded_maps.len();
        for s_idx in 0..num_shredded {
            let logical_col = self.shredded_maps[s_idx].logical_col_idx as usize;
            let col_name = &self.schema.fields()[logical_col].name;
            let is_hot = self
                .options
                .layout
                .hot_shredded_map_cols
                .iter()
                .any(|n| n == col_name);
            if is_hot != want_hot {
                continue;
            }
            let promoted_keys: Vec<String> = self.shredded_maps[s_idx]
                .keys
                .iter()
                .map(|k| k.key.clone())
                .collect();
            let sub_col_indices: Vec<usize> = self.shredded_maps[s_idx]
                .keys
                .iter()
                .map(|k| k.sub_col_idx as usize)
                .collect();

            let mut per_key_bufs: Vec<Vec<u8>> = vec![Vec::new(); sub_col_indices.len()];
            let mut per_key_blocks: Vec<Vec<BlockEntry>> = vec![Vec::new(); sub_col_indices.len()];
            let mut mb_residuals = Vec::new();
            let mut mb_row_counts = Vec::new();

            let mut row_off = 0usize;
            while row_off < rg_rows {
                let mb_len = (rg_rows - row_off).min(mb_size);
                let mb_first_row = first_row_u32 + row_off as u32;
                let abs_off = base_row_off + row_off;
                let sliced_owned;
                let sliced: &DecodedColumn = if abs_off == 0 && mb_len == rg_cols[logical_col].len()
                {
                    &rg_cols[logical_col]
                } else {
                    sliced_owned = rg_cols[logical_col].slice(abs_off, mb_len)?;
                    &sliced_owned
                };
                let flat = as_flat_cow(sliced)?;
                let shredded = shred_map(&flat, &promoted_keys)?;

                for k_idx in 0..sub_col_indices.len() {
                    self.shredded_maps[s_idx].keys[k_idx].residual_count =
                        self.shredded_maps[s_idx].keys[k_idx]
                            .residual_count
                            .saturating_add(shredded.residual_counts[k_idx]);

                    let entry = encode_and_frame_shredded_subcol_block(
                        &shredded.sub_cols[k_idx],
                        self.options.profile,
                        zstd_level,
                        mb_first_row,
                        mb_len,
                        &mut per_key_bufs[k_idx],
                    )?;
                    per_key_blocks[k_idx].push(entry);
                }

                let res_enc = crate::codec::encode_shredded_residual_block(
                    &shredded.residual,
                    self.options.profile,
                )?;
                self.phys_col_meta[logical_col].null_count_total = self.phys_col_meta[logical_col]
                    .null_count_total
                    .saturating_add(u32::from(res_enc.null_count));
                mb_residuals.push(res_enc);
                mb_row_counts.push(mb_len as u16);

                row_off += mb_len;
            }

            // Emit all mini-blocks of each shredded sub-column contiguously per key.
            for ((&sub_pidx, key_buf), key_blocks) in
                sub_col_indices.iter().zip(per_key_bufs).zip(per_key_blocks)
            {
                let key_base = core_offset.checked_add(core_buf.len() as u64).ok_or(
                    FormatError::BoundsExceeded {
                        reason: "shredded map sub-column offset overflow",
                    },
                )?;
                for mut blk in key_blocks {
                    if !matches!(blk.encoding, Encoding::ConstNull | Encoding::Const) {
                        blk.offset = blk.offset.checked_add(key_base).ok_or(
                            FormatError::BoundsExceeded {
                                reason: "shredded map sub-column offset overflow",
                            },
                        )?;
                    }
                    self.phys_blocks[sub_pidx].push(blk);
                }
                core_buf.extend_from_slice(&key_buf);
            }

            deferred_wide_residuals.push((logical_col, mb_residuals, mb_row_counts));
        }
        Ok(())
    }

    fn init_rg0(
        &mut self,
        rg_cols: &[Arc<DecodedColumn>],
        base_row_off: usize,
        rg_rows: usize,
    ) -> Result<(), FormatError> {
        let schema = Arc::clone(&self.schema);
        let fields = schema.fields();

        // 1. Shredded maps in L1Compact.
        if self.options.profile == WriteProfile::L1Compact {
            for (cidx, field) in fields.iter().enumerate() {
                if !field.data_type.is_map_utf8() {
                    continue;
                }
                let promoted = extract_rg0_shredded_keys(&rg_cols[cidx], base_row_off, rg_rows)?;
                if promoted.is_empty() {
                    continue;
                }
                self.register_shredded_map(cidx, promoted)?;
            }
        }

        // 2. Seed file-level dictionaries from RG0 on low-cardinality columns.
        for (cidx, field) in fields.iter().enumerate() {
            if !is_rg0_dict_candidate(
                field,
                self.logical_locality[cidx],
                self.options.profile,
                &self.options.layout,
            ) {
                continue;
            }
            let is_known_low_card = self
                .options
                .layout
                .dict_hint_cols
                .iter()
                .any(|n| n == &field.name);
            if let Some((dict, codes, nulls)) = eval_rg0_dict_candidate(
                &rg_cols[cidx],
                is_known_low_card,
                self.logical_locality[cidx],
                self.options.profile,
                base_row_off,
                rg_rows,
            )? {
                let dict_len = dict.len();
                self.phys_col_meta[cidx].dict = Some(Arc::new(dict));
                if dict_len >= 2 {
                    self.rg0_dict_codes.insert(cidx, (codes, nulls));
                }
            }
        }

        // 3. Seed file-level dictionaries from RG0 on shredded struct leaf columns.
        if !self.shredded_structs.is_empty() {
            let mut leaf_cols: HashMap<usize, DecodedColumn> = HashMap::new();
            for dir in &self.shredded_structs {
                let cidx = dir.logical_col_idx as usize;
                let col_slice_owned;
                let col_ref = if base_row_off == 0 && rg_rows == rg_cols[cidx].len() {
                    &rg_cols[cidx]
                } else {
                    col_slice_owned = rg_cols[cidx].slice(base_row_off, rg_rows)?;
                    &col_slice_owned
                };
                collect_shredded_leaf_cols(col_ref, dir.list_depth, &dir.children, &mut leaf_cols)?;
            }
            for leaf in &self.shredded_struct_leaves {
                let temp_field = FormatField::new(&leaf.dotted_path, leaf.data_type.clone(), true);
                if !is_rg0_dict_candidate(
                    &temp_field,
                    leaf.locality_group,
                    self.options.profile,
                    &self.options.layout,
                ) {
                    continue;
                }
                let Some(leaf_col) = leaf_cols.get(&leaf.phys_col_id) else {
                    continue;
                };
                if leaf_col.is_empty() {
                    continue;
                }
                let is_known_low_card = self
                    .options
                    .layout
                    .dict_hint_cols
                    .iter()
                    .any(|n| n == &leaf.dotted_path);
                if let Some((dict, codes, nulls)) = eval_rg0_dict_candidate(
                    leaf_col,
                    is_known_low_card,
                    leaf.locality_group,
                    self.options.profile,
                    0,
                    leaf_col.len(),
                )? {
                    let dict_len = dict.len();
                    self.phys_col_meta[leaf.phys_col_id].dict = Some(Arc::new(dict));
                    if !leaf.is_varlen_child && dict_len >= 2 {
                        self.rg0_dict_codes.insert(leaf.phys_col_id, (codes, nulls));
                    }
                }
            }
        }

        Ok(())
    }

    /// Freezes RG0 `WideRow` promotions once when `auto_promote_wide_utf8` is enabled: any non-dict
    /// `Core` `Utf8` column whose RG0 mean raw length exceeds `128 B` and whose RG0 raw bytes are
    /// `>= 256 KiB` is promoted to `LocalityGroup::WideRow` file-wide (identical across RG0 and all `rg_idx >= 1`).
    fn promote_generic_wide_utf8_cols(
        &mut self,
        rg_cols: &[Arc<DecodedColumn>],
        base_row_off: usize,
        rg_rows: usize,
    ) -> Result<(), FormatError> {
        if !self.options.layout.auto_promote_wide_utf8 || rg_rows == 0 {
            return Ok(());
        }
        let schema = Arc::clone(&self.schema);
        for (cidx, field) in schema.fields().iter().enumerate() {
            if self.logical_locality[cidx] != LocalityGroup::Core
                || field.data_type != PhysicalType::Utf8
                || self.phys_col_meta[cidx].dict.is_some()
            {
                continue;
            }
            let (raw_bytes, non_null) = match rg_cols[cidx].as_ref() {
                DecodedColumn::Flat(f) => {
                    let Some((offs, _)) = f.data().as_utf8_raw_parts() else {
                        continue;
                    };
                    let raw =
                        offs[base_row_off + rg_rows].saturating_sub(offs[base_row_off]) as usize;
                    let nn = match f.nulls() {
                        Some(bm) => bm.slice(base_row_off, rg_rows)?.count_ones(),
                        None => rg_rows,
                    };
                    (raw, nn)
                }
                other => {
                    let sliced = other.slice(base_row_off, rg_rows)?;
                    let flat = sliced.materialize()?;
                    let Some((_, bytes)) = flat.data().as_utf8_raw_parts() else {
                        continue;
                    };
                    let raw = bytes.len();
                    let nn = match flat.nulls() {
                        Some(bm) => bm.count_ones(),
                        None => rg_rows,
                    };
                    (raw, nn)
                }
            };
            if raw_bytes >= 256 * 1024 && non_null > 0 && raw_bytes > non_null.saturating_mul(128) {
                self.logical_locality[cidx] = LocalityGroup::WideRow;
                self.phys_col_meta[cidx].locality_group = LocalityGroup::WideRow;
            }
        }
        Ok(())
    }

    fn init_rg0_parallel(
        &mut self,
        rg_cols: &[Arc<DecodedColumn>],
        base_row_off: usize,
        rg_rows: usize,
    ) -> Result<(), FormatError> {
        enum Rg0InitTask {
            ShreddedMap(usize, Arc<DecodedColumn>),
            DictCandidate(usize, Arc<DecodedColumn>, bool, LocalityGroup),
        }

        enum Rg0InitResult {
            ShreddedMap(usize, Vec<String>),
            DictCandidate(usize, Option<Rg0DictResult>),
        }

        let schema = Arc::clone(&self.schema);
        let fields = schema.fields();
        let mut tasks = Vec::new();
        if self.options.profile == WriteProfile::L1Compact {
            for (cidx, field) in fields.iter().enumerate() {
                if field.data_type.is_map_utf8() {
                    tasks.push(Rg0InitTask::ShreddedMap(cidx, Arc::clone(&rg_cols[cidx])));
                }
            }
        }
        for (cidx, field) in fields.iter().enumerate() {
            if is_rg0_dict_candidate(
                field,
                self.logical_locality[cidx],
                self.options.profile,
                &self.options.layout,
            ) {
                let is_known_low_card = self
                    .options
                    .layout
                    .dict_hint_cols
                    .iter()
                    .any(|n| n == &field.name);
                tasks.push(Rg0InitTask::DictCandidate(
                    cidx,
                    Arc::clone(&rg_cols[cidx]),
                    is_known_low_card,
                    self.logical_locality[cidx],
                ));
            }
        }

        let profile = self.options.profile;
        let results = parallel_map_in_order_static(
            tasks,
            self.options.write_threads,
            move |task| match task {
                Rg0InitTask::ShreddedMap(cidx, col) => {
                    let promoted = extract_rg0_shredded_keys(&col, base_row_off, rg_rows)?;
                    Ok(Rg0InitResult::ShreddedMap(cidx, promoted))
                }
                Rg0InitTask::DictCandidate(cidx, col, is_known_low_card, locality) => {
                    let res = eval_rg0_dict_candidate(
                        &col,
                        is_known_low_card,
                        locality,
                        profile,
                        base_row_off,
                        rg_rows,
                    )?;
                    Ok(Rg0InitResult::DictCandidate(cidx, res))
                }
            },
        )?;

        for res in results {
            match res {
                Rg0InitResult::ShreddedMap(cidx, promoted) => {
                    if !promoted.is_empty() {
                        self.register_shredded_map(cidx, promoted)?;
                    }
                }
                Rg0InitResult::DictCandidate(cidx, Some((dict, codes, nulls))) => {
                    let dict_len = dict.len();
                    self.phys_col_meta[cidx].dict = Some(Arc::new(dict));
                    if dict_len >= 2 {
                        self.rg0_dict_codes.insert(cidx, (codes, nulls));
                    }
                }
                Rg0InitResult::DictCandidate(_, None) => {}
            }
        }

        // 3. Seed file-level dictionaries from RG0 on shredded struct leaf columns.
        if !self.shredded_structs.is_empty() {
            let mut leaf_cols: HashMap<usize, DecodedColumn> = HashMap::new();
            for dir in &self.shredded_structs {
                let cidx = dir.logical_col_idx as usize;
                let col_slice_owned;
                let col_ref = if base_row_off == 0 && rg_rows == rg_cols[cidx].len() {
                    &rg_cols[cidx]
                } else {
                    col_slice_owned = rg_cols[cidx].slice(base_row_off, rg_rows)?;
                    &col_slice_owned
                };
                collect_shredded_leaf_cols(col_ref, dir.list_depth, &dir.children, &mut leaf_cols)?;
            }
            let mut leaf_tasks = Vec::new();
            for leaf in &self.shredded_struct_leaves {
                let temp_field = FormatField::new(&leaf.dotted_path, leaf.data_type.clone(), true);
                if !is_rg0_dict_candidate(
                    &temp_field,
                    leaf.locality_group,
                    self.options.profile,
                    &self.options.layout,
                ) {
                    continue;
                }
                let Some(leaf_col) = leaf_cols.remove(&leaf.phys_col_id) else {
                    continue;
                };
                if leaf_col.is_empty() {
                    continue;
                }
                let is_known_low_card = self
                    .options
                    .layout
                    .dict_hint_cols
                    .iter()
                    .any(|n| n == &leaf.dotted_path);
                leaf_tasks.push((
                    leaf.phys_col_id,
                    leaf.is_varlen_child,
                    leaf_col,
                    is_known_low_card,
                    leaf.locality_group,
                ));
            }
            let leaf_results = parallel_map_in_order_static(
                leaf_tasks,
                self.options.write_threads,
                move |(pidx, is_varlen, col, is_known_low_card, locality)| {
                    let len = col.len();
                    let res = eval_rg0_dict_candidate(
                        &col,
                        is_known_low_card,
                        locality,
                        profile,
                        0,
                        len,
                    )?;
                    Ok((pidx, is_varlen, res))
                },
            )?;
            for (pidx, is_varlen, res) in leaf_results {
                if let Some((dict, codes, nulls)) = res {
                    let dict_len = dict.len();
                    self.phys_col_meta[pidx].dict = Some(Arc::new(dict));
                    if !is_varlen && dict_len >= 2 {
                        self.rg0_dict_codes.insert(pidx, (codes, nulls));
                    }
                }
            }
        }

        Ok(())
    }

    fn register_shredded_map(
        &mut self,
        cidx: usize,
        promoted: Vec<String>,
    ) -> Result<(), FormatError> {
        let mut key_entries = Vec::with_capacity(promoted.len());
        for key in promoted {
            let sub_idx = self.phys_col_meta.len();
            if sub_idx >= MAX_PHYSICAL_COLUMNS {
                return Err(FormatError::BoundsExceeded {
                    reason: "physical column count with shredded maps exceeds MAX_PHYSICAL_COLUMNS",
                });
            }
            let sub_u16 = sub_idx as u16;
            self.phys_col_types.push(PhysicalType::Utf8);
            self.phys_col_meta.push(PhysColWriteState {
                phys_col_id: sub_u16,
                logical_col_id: cidx as u16,
                locality_group: LocalityGroup::Core,
                is_shredded_subcol: true,
                is_payload_refs: false,
                is_varlen_child: false,
                dict: None,
                used_dict_encoding: false,
                has_non_dict_data_block: false,
                null_count_total: 0,
            });
            self.phys_blocks.push(Vec::new());
            key_entries.push(ShreddedMapKeyEntry {
                key,
                sub_col_idx: sub_u16,
                residual_count: 0,
            });
        }

        let sm_idx = self.shredded_maps.len();
        self.shredded_maps.push(ShreddedMapDir {
            logical_col_idx: cidx as u16,
            keys: key_entries,
        });
        self.logical_to_shredded.insert(cidx, sm_idx);
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn encode_shredded_struct_for_rg(
        &mut self,
        dir: &ShreddedStructDir,
        col: &DecodedColumn,
        base_row_off: usize,
        rg_rows: usize,
        first_row_u32: u32,
        mb_size: usize,
        zstd_level: i32,
        is_wide_row: bool,
    ) -> Result<EncodedShreddedStruct, FormatError> {
        let mut leaf_dicts = HashMap::new();
        let mut leaf_precomputed_rg0 = HashMap::new();
        collect_struct_tree_dicts_and_codes(
            &dir.children,
            &self.phys_col_meta,
            &mut self.rg0_dict_codes,
            &mut leaf_dicts,
            &mut leaf_precomputed_rg0,
        );
        let dt = &self.schema.fields()[dir.logical_col_idx as usize].data_type;
        encode_shredded_struct_to_local(
            dir,
            col,
            dt,
            self.options.profile,
            is_wide_row,
            &leaf_dicts,
            &leaf_precomputed_rg0,
            &self.shredded_payload_leaves,
            &self.narrow_trigram_col_set,
            base_row_off,
            rg_rows,
            first_row_u32,
            mb_size,
            zstd_level,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn encode_rg_scalar_or_nested_col(
        &mut self,
        cidx: usize,
        col: &DecodedColumn,
        base_row_off: usize,
        rg_rows: usize,
        first_row_u32: u32,
        mb_size: usize,
        base_offset: u64,
        zstd_level: i32,
        out_buf: &mut Vec<u8>,
    ) -> Result<(), FormatError> {
        let dt = self.schema.fields()[cidx].data_type.clone();
        let precomputed_rg0 = self.rg0_dict_codes.remove(&cidx);
        let dict_clone = self.phys_col_meta[cidx].dict.as_ref().map(Arc::clone);
        let is_wide_row = self.logical_locality[cidx] == LocalityGroup::WideRow;
        let out_trigrams = self.narrow_trigrams.get_mut(&cidx);
        let (used_dict, has_non_dict, null_total) = encode_scalar_or_nested_col_into(
            col,
            &dt,
            self.options.profile,
            is_wide_row,
            dict_clone.as_deref(),
            precomputed_rg0,
            base_row_off,
            rg_rows,
            first_row_u32,
            mb_size,
            base_offset,
            zstd_level,
            out_buf,
            &mut self.phys_blocks[cidx],
            out_trigrams,
        )?;
        if used_dict {
            self.phys_col_meta[cidx].used_dict_encoding = true;
        }
        if has_non_dict {
            self.phys_col_meta[cidx].has_non_dict_data_block = true;
        }
        self.phys_col_meta[cidx].null_count_total = self.phys_col_meta[cidx]
            .null_count_total
            .saturating_add(null_total);
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn encode_rg_payload_col(
        &mut self,
        cidx: usize,
        col: &DecodedColumn,
        base_row_off: usize,
        rg_rows: usize,
        first_row_u32: u32,
        mb_size: usize,
        base_offset: u64,
        preferred_codec: Codec,
        zstd_level: i32,
        mut prechunked: Option<PrechunkedRefs<'_>>,
        wide_buf: &mut Vec<u8>,
        l0_local: &mut LocalL0PayloadBuilder,
        rg_pack_mask: &mut u64,
    ) -> Result<(), FormatError> {
        let track_trigram = self.narrow_trigram_col_set.contains(&cidx);
        if prechunked.is_none()
            && (self.pending_l0_mbs.contains_key(&cidx)
                || self.pending_l0_partial.contains_key(&cidx))
        {
            let mut mbs = self.pending_l0_mbs.remove(&cidx).unwrap_or_default();
            if let Some(partial) = self.pending_l0_partial.remove(&cidx)
                && !partial.is_empty()
            {
                let mb_len = partial.len();
                let null_count_usize = partial
                    .iter()
                    .filter(|r| matches!(r, PayloadRefRow::Null))
                    .count();
                let null_count = u16::try_from(null_count_usize).unwrap_or(u16::MAX);
                let (extra_flags, encoded, inline_trigram) = if null_count_usize == mb_len {
                    (0u8, EncodedPayloadRefs::empty(), None)
                } else {
                    let enc = if self.options.profile == WriteProfile::L0Fast {
                        let mut v = Vec::new();
                        encode_payload_refs_l0_direct(&partial, &mut v)?;
                        EncodedPayloadRefs::Raw(v)
                    } else {
                        encode_payload_refs_adaptive(&partial, self.options.profile, true)?
                    };
                    let f = if payload_ref_rows_all_external_or_null(&partial) {
                        BLOCK_FLAG_NO_INLINE_PAYLOADS
                    } else {
                        0
                    };
                    let tri = if track_trigram
                        && self.options.profile != WriteProfile::L0Fast
                        && self.pack_builder.is_some()
                    {
                        build_payload_inline_trigram_for_mb(
                            &partial,
                            encoded_payload_refs_trigram_len(&enc),
                        )
                    } else {
                        None
                    };
                    (f, enc, tri)
                };
                let pack_mask = pack_mask_for_rows(&partial);
                mbs.push(PendingPayloadMb {
                    mb_len: mb_len as u16,
                    null_count,
                    extra_flags,
                    encoded,
                    inline_trigram,
                    pack_mask,
                });
            }

            let mut cur_first = first_row_u32;
            for mb in mbs {
                *rg_pack_mask |= mb.pack_mask;
                self.phys_col_meta[cidx].null_count_total = self.phys_col_meta[cidx]
                    .null_count_total
                    .saturating_add(u32::from(mb.null_count));
                if mb.null_count == mb.mb_len {
                    self.phys_blocks[cidx].push(BlockEntry {
                        first_row: cur_first,
                        row_count: mb.mb_len,
                        null_count: mb.null_count,
                        offset: 0,
                        stored_len: 0,
                        raw_len: 0,
                        encoding: Encoding::ConstNull,
                        codec: Codec::None,
                        block_flags: BLOCK_FLAG_ALL_NULL | BLOCK_FLAG_HAS_NULLS,
                        min_inline_len: 0,
                        max_inline_len: 0,
                        ext_flags: 0,
                        reserved: [0; 2],
                        min_inline: [0; 16],
                        max_inline: [0; 16],
                    });
                    if let Some(tris) = self.narrow_trigrams.get_mut(&cidx) {
                        tris.push(None);
                    }
                } else {
                    let blk_off = base_offset + wide_buf.len() as u64;
                    let info = write_encoded_payload_refs_block(
                        &mb.encoded,
                        preferred_codec,
                        zstd_level,
                        wide_buf,
                    )?;
                    let block_flags = if mb.null_count > 0 {
                        BLOCK_FLAG_HAS_NULLS
                    } else {
                        0
                    } | mb.extra_flags;
                    let min_inline = split_inline_min_inline(&mb.encoded);
                    self.phys_blocks[cidx].push(BlockEntry {
                        first_row: cur_first,
                        row_count: mb.mb_len,
                        null_count: mb.null_count,
                        offset: blk_off,
                        stored_len: info.stored_len,
                        raw_len: info.raw_len,
                        encoding: Encoding::PayloadRefs,
                        codec: info.codec,
                        block_flags,
                        min_inline_len: 0,
                        max_inline_len: 0,
                        ext_flags: 0,
                        reserved: [0; 2],
                        min_inline,
                        max_inline: [0; 16],
                    });
                    self.phys_col_meta[cidx].has_non_dict_data_block = true;
                    if let Some(tris) = self.narrow_trigrams.get_mut(&cidx) {
                        tris.push(mb.inline_trigram);
                    }
                }
                cur_first += u32::from(mb.mb_len);
            }
            return Ok(());
        }

        if prechunked.is_none()
            && (self.options.profile == WriteProfile::L0Fast || self.pack_builder.is_none())
        {
            if let DecodedColumn::Const { value, .. } = col
                && value.is_null()
            {
                let mut row_off = 0usize;
                while row_off < rg_rows {
                    let mb_len = (rg_rows - row_off).min(mb_size);
                    let mb_u16 = mb_len as u16;
                    self.phys_col_meta[cidx].null_count_total = self.phys_col_meta[cidx]
                        .null_count_total
                        .saturating_add(u32::from(mb_u16));
                    self.phys_blocks[cidx].push(BlockEntry {
                        first_row: first_row_u32 + row_off as u32,
                        row_count: mb_u16,
                        null_count: mb_u16,
                        offset: 0,
                        stored_len: 0,
                        raw_len: 0,
                        encoding: Encoding::ConstNull,
                        codec: Codec::None,
                        block_flags: BLOCK_FLAG_ALL_NULL | BLOCK_FLAG_HAS_NULLS,
                        min_inline_len: 0,
                        max_inline_len: 0,
                        ext_flags: 0,
                        reserved: [0; 2],
                        min_inline: [0; 16],
                        max_inline: [0; 16],
                    });
                    if let Some(tris) = self.narrow_trigrams.get_mut(&cidx) {
                        tris.push(None);
                    }
                    row_off += mb_len;
                }
                return Ok(());
            }

            let fc = as_flat_cow(col)?;
            let (offsets, all_bytes, is_binary): (&[u32], &[u8], bool) = match fc.data() {
                DecodedFlat::Utf8(u) => (u.offsets(), u.bytes().as_bytes(), false),
                DecodedFlat::Utf8Raw(u) => (u.offsets(), u.bytes(), false),
                DecodedFlat::Binary(b) => (b.offsets(), b.bytes(), true),
                _ => {
                    return Err(FormatError::SchemaMismatch {
                        reason: "ExternalPayload column must be PhysicalType::Utf8 or PhysicalType::Binary",
                    });
                }
            };
            let col_nulls = fc.nulls();
            let mut raw_body = Vec::new();
            let mut row_off = 0usize;
            while row_off < rg_rows {
                let mb_len = (rg_rows - row_off).min(mb_size);
                let mb_first_row = first_row_u32 + row_off as u32;
                raw_body.clear();
                let null_count_u32 = encode_payload_refs_l0_from_bytes(
                    offsets,
                    all_bytes,
                    col_nulls,
                    base_row_off + row_off,
                    mb_len,
                    INLINE_PAYLOAD_THRESHOLD,
                    L0_LOCAL_PACK_IDX,
                    |bytes, cids| {
                        if is_binary {
                            l0_local.add_blob_into(bytes, cids)
                        } else {
                            for slice in bytes.chunks(MAX_FRAME_RAW_BYTES) {
                                cids.push(l0_local.add_chunk(slice)?);
                            }
                            Ok(())
                        }
                    },
                    &mut raw_body,
                )?;
                let null_count = u16::try_from(null_count_u32).unwrap_or(u16::MAX);
                self.phys_col_meta[cidx].null_count_total = self.phys_col_meta[cidx]
                    .null_count_total
                    .saturating_add(null_count_u32);
                if null_count_u32 as usize == mb_len {
                    self.phys_blocks[cidx].push(BlockEntry {
                        first_row: mb_first_row,
                        row_count: mb_len as u16,
                        null_count,
                        offset: 0,
                        stored_len: 0,
                        raw_len: 0,
                        encoding: Encoding::ConstNull,
                        codec: Codec::None,
                        block_flags: BLOCK_FLAG_ALL_NULL | BLOCK_FLAG_HAS_NULLS,
                        min_inline_len: 0,
                        max_inline_len: 0,
                        ext_flags: 0,
                        reserved: [0; 2],
                        min_inline: [0; 16],
                        max_inline: [0; 16],
                    });
                    if let Some(tris) = self.narrow_trigrams.get_mut(&cidx) {
                        tris.push(None);
                    }
                } else {
                    let block_codec = payload_refs_block_codec(preferred_codec);
                    let blk_off = base_offset + wide_buf.len() as u64;
                    let info = write_framed_block(
                        Encoding::PayloadRefs,
                        &raw_body,
                        block_codec,
                        zstd_level,
                        wide_buf,
                    )?;
                    let block_flags = if null_count > 0 {
                        BLOCK_FLAG_HAS_NULLS
                    } else {
                        0
                    };
                    self.phys_blocks[cidx].push(BlockEntry {
                        first_row: mb_first_row,
                        row_count: mb_len as u16,
                        null_count,
                        offset: blk_off,
                        stored_len: info.stored_len,
                        raw_len: info.raw_len,
                        encoding: Encoding::PayloadRefs,
                        codec: info.codec,
                        block_flags,
                        min_inline_len: 0,
                        max_inline_len: 0,
                        ext_flags: 0,
                        reserved: [0; 2],
                        min_inline: [0; 16],
                        max_inline: [0; 16],
                    });
                    self.phys_col_meta[cidx].has_non_dict_data_block = true;
                    if let Some(tris) = self.narrow_trigrams.get_mut(&cidx) {
                        tris.push(None);
                    }
                }
                row_off += mb_len;
            }
            return Ok(());
        }

        let flat = if prechunked.is_some() {
            None
        } else {
            Some(as_flat_cow(col)?)
        };

        let mut row_off = 0usize;
        while row_off < rg_rows {
            let mb_len = (rg_rows - row_off).min(mb_size);
            let mb_first_row = first_row_u32 + row_off as u32;

            let ref_rows = if let Some((ref_map, ref mut local_source)) = prechunked {
                if let Some(rows) = ref_map.get(&cidx) {
                    let slice = &rows[row_off..row_off + mb_len];
                    let mut remapped = Vec::with_capacity(slice.len());
                    for row in slice {
                        match row {
                            PayloadRefRow::Null => remapped.push(PayloadRefRow::Null),
                            PayloadRefRow::Inline(b) => {
                                remapped.push(PayloadRefRow::Inline(b.clone()));
                            }
                            PayloadRefRow::Chunks(refs) => {
                                let mut out_refs = Vec::with_capacity(refs.len());
                                for &(pidx, cid) in refs {
                                    if pidx == L0_LOCAL_PACK_IDX {
                                        let l0_src = local_source.as_deref_mut().ok_or(
                                            FormatError::Corrupt {
                                                reason: "missing L0 local chunk during rewrite",
                                            },
                                        )?;
                                        let bytes = l0_src.read_chunk(cid)?;
                                        if self.phys_col_types[cidx] == PhysicalType::Binary {
                                            let new_cids = l0_local.add_blob(bytes)?;
                                            for new_cid in new_cids {
                                                out_refs.push((L0_LOCAL_PACK_IDX, new_cid));
                                            }
                                        } else {
                                            let new_cid = l0_local.add_chunk(bytes)?;
                                            out_refs.push((L0_LOCAL_PACK_IDX, new_cid));
                                        }
                                    } else {
                                        self.uses_external_pack = true;
                                        out_refs.push((pidx, cid));
                                    }
                                }
                                remapped.push(PayloadRefRow::Chunks(out_refs));
                            }
                        }
                    }
                    remapped
                } else {
                    vec![PayloadRefRow::Null; mb_len]
                }
            } else {
                let fc = flat.as_ref().ok_or(FormatError::Corrupt {
                    reason: "missing materialized payload column",
                })?;
                self.build_payload_ref_rows(cidx, fc, base_row_off + row_off, mb_len, l0_local)?
            };
            *rg_pack_mask |= pack_mask_for_rows(&ref_rows);
            if self.options.profile == WriteProfile::L1Compact {
                record_cr01_rows(&mut self.cr01_entries, cidx, mb_first_row, &ref_rows);
            }

            let null_count_usize = ref_rows
                .iter()
                .filter(|r| matches!(r, PayloadRefRow::Null))
                .count();
            let null_count = u16::try_from(null_count_usize).unwrap_or(u16::MAX);
            self.phys_col_meta[cidx].null_count_total = self.phys_col_meta[cidx]
                .null_count_total
                .saturating_add(u32::from(null_count));

            if null_count_usize == mb_len {
                self.phys_blocks[cidx].push(BlockEntry {
                    first_row: mb_first_row,
                    row_count: mb_len as u16,
                    null_count,
                    offset: 0,
                    stored_len: 0,
                    raw_len: 0,
                    encoding: Encoding::ConstNull,
                    codec: Codec::None,
                    block_flags: BLOCK_FLAG_ALL_NULL | BLOCK_FLAG_HAS_NULLS,
                    min_inline_len: 0,
                    max_inline_len: 0,
                    ext_flags: 0,
                    reserved: [0; 2],
                    min_inline: [0; 16],
                    max_inline: [0; 16],
                });
                if let Some(tris) = self.narrow_trigrams.get_mut(&cidx) {
                    tris.push(None);
                }
            } else {
                let encoded = if self.options.profile == WriteProfile::L0Fast {
                    let mut raw_body = Vec::new();
                    encode_payload_refs_l0_direct(&ref_rows, &mut raw_body)?;
                    EncodedPayloadRefs::Raw(raw_body)
                } else {
                    encode_payload_refs_adaptive(&ref_rows, self.options.profile, true)?
                };
                let blk_off = base_offset + wide_buf.len() as u64;
                let info = write_encoded_payload_refs_block(
                    &encoded,
                    preferred_codec,
                    zstd_level,
                    wide_buf,
                )?;
                let block_flags = if null_count > 0 {
                    BLOCK_FLAG_HAS_NULLS
                } else {
                    0
                } | if payload_ref_rows_all_external_or_null(&ref_rows) {
                    BLOCK_FLAG_NO_INLINE_PAYLOADS
                } else {
                    0
                };
                let min_inline = split_inline_min_inline(&encoded);
                self.phys_blocks[cidx].push(BlockEntry {
                    first_row: mb_first_row,
                    row_count: mb_len as u16,
                    null_count,
                    offset: blk_off,
                    stored_len: info.stored_len,
                    raw_len: info.raw_len,
                    encoding: Encoding::PayloadRefs,
                    codec: info.codec,
                    block_flags,
                    min_inline_len: 0,
                    max_inline_len: 0,
                    ext_flags: 0,
                    reserved: [0; 2],
                    min_inline,
                    max_inline: [0; 16],
                });
                self.phys_col_meta[cidx].has_non_dict_data_block = true;
                if let Some(tris) = self.narrow_trigrams.get_mut(&cidx) {
                    tris.push(build_payload_inline_trigram_for_mb(
                        &ref_rows,
                        encoded_payload_refs_trigram_len(&encoded),
                    ));
                }
            }

            row_off += mb_len;
        }
        Ok(())
    }

    pub(super) fn build_payload_ref_rows(
        &mut self,
        cidx: usize,
        flat: &DecodedFlatColumn,
        row_off: usize,
        mb_len: usize,
        l0_local: &mut LocalL0PayloadBuilder,
    ) -> Result<Vec<PayloadRefRow>, FormatError> {
        self.build_payload_ref_rows_masked(cidx, flat, row_off, mb_len, None, true, l0_local)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn build_payload_ref_rows_masked(
        &mut self,
        cidx: usize,
        flat: &DecodedFlatColumn,
        row_off: usize,
        mb_len: usize,
        active_mask: Option<&Bitmap>,
        nullable: bool,
        l0_local: &mut LocalL0PayloadBuilder,
    ) -> Result<Vec<PayloadRefRow>, FormatError> {
        let nulls = flat.nulls();
        if let DecodedFlat::Binary(b) = flat.data() {
            let mut out = Vec::with_capacity(mb_len);
            for r in row_off..row_off + mb_len {
                if active_mask.is_some_and(|am| !am.get(r - row_off)) {
                    out.push(if nullable {
                        PayloadRefRow::Null
                    } else {
                        PayloadRefRow::Inline(Vec::new())
                    });
                    continue;
                }
                if nulls.is_some_and(|bm| !bm.get(r)) {
                    out.push(PayloadRefRow::Null);
                    continue;
                }
                let bytes = b.get(r).unwrap_or(&[]);
                if bytes.len() > MAX_ROW_PAYLOAD_BYTES {
                    return Err(FormatError::BoundsExceeded {
                        reason: "row payload exceeds MAX_ROW_PAYLOAD_BYTES",
                    });
                }
                if bytes.len() <= INLINE_PAYLOAD_THRESHOLD {
                    out.push(PayloadRefRow::Inline(bytes.to_vec()));
                    continue;
                }
                if self.options.profile == WriteProfile::L1Compact
                    && let Some(pb) = self.pack_builder.as_mut()
                {
                    self.uses_external_pack = true;
                    let cids = pb.append_blob(bytes)?;
                    // Skip `mark_boundary_chunks`: Binary blobs never emit or use `EdgeTable`.
                    let refs = cids.into_iter().map(|cid| (0u16, cid)).collect();
                    out.push(PayloadRefRow::Chunks(refs));
                } else {
                    let cids = l0_local.add_blob(bytes)?;
                    let refs = cids
                        .into_iter()
                        .map(|cid| (L0_LOCAL_PACK_IDX, cid))
                        .collect();
                    out.push(PayloadRefRow::Chunks(refs));
                }
            }
            return Ok(out);
        }

        let Some((utf8_offs, utf8_bytes)) = flat.data().as_utf8_raw_parts() else {
            return Err(FormatError::SchemaMismatch {
                reason: "ExternalPayload column must be PhysicalType::Utf8 or PhysicalType::Binary",
            });
        };
        let mut out = Vec::with_capacity(mb_len);
        let mut chunk_scratch = Vec::new();
        let mut boundary_cids_scratch: Vec<u32> = Vec::new();
        let mut prefix_mru: Vec<PayloadPrefixCacheEntry> = Vec::with_capacity(2);
        let mut prefix_table: Vec<Option<PayloadPrefixCacheEntry>> = Vec::new();
        let mut exact_cache: [Option<PayloadExactCacheEntry>; 64] = std::array::from_fn(|_| None);

        for r in row_off..row_off + mb_len {
            if active_mask.is_some_and(|am| !am.get(r - row_off)) {
                out.push(if nullable {
                    PayloadRefRow::Null
                } else {
                    PayloadRefRow::Inline(Vec::new())
                });
                continue;
            }
            if nulls.is_some_and(|bm| !bm.get(r)) {
                out.push(PayloadRefRow::Null);
                continue;
            }
            let bytes = crate::codec::utf8_bytes_at(utf8_offs, utf8_bytes, r).unwrap_or(&[]);
            if bytes.len() > MAX_ROW_PAYLOAD_BYTES {
                return Err(FormatError::BoundsExceeded {
                    reason: "row payload exceeds MAX_ROW_PAYLOAD_BYTES",
                });
            }
            if bytes.len() <= INLINE_PAYLOAD_THRESHOLD {
                out.push(PayloadRefRow::Inline(bytes.to_vec()));
                continue;
            }

            if self.options.profile == WriteProfile::L1Compact
                && let Some(pb) = self.pack_builder.as_mut()
            {
                self.uses_external_pack = true;
                let bypassed = self
                    .bypass_detectors
                    .get(&cidx)
                    .is_some_and(DedupBypassDetector::should_bypass);
                let mut refs = Vec::new();

                if bypassed {
                    // W4 bypass: skip CDC hashing, dedup map, and trigrams; omit edge bytes for single-chunk payloads.
                    let bypass_chunk_max = MAX_FRAME_RAW_BYTES.min(512 * 1024);
                    let single_chunk = bytes.len() <= bypass_chunk_max;
                    for slice in bytes.chunks(bypass_chunk_max) {
                        let cid = pb.append_raw_bypass_with_edge(slice, !single_chunk)?;
                        refs.push((0u16, cid));
                    }
                } else {
                    let need_sample = !self
                        .bypass_detectors
                        .get(&cidx)
                        .is_some_and(DedupBypassDetector::is_decided);
                    let exact_slot = if !need_sample && bytes.len() >= 16 {
                        let mut h = (bytes.len() as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
                        let h0 = u64::from_le_bytes([
                            bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6],
                            bytes[7],
                        ]);
                        let h1 = u64::from_le_bytes([
                            bytes[8], bytes[9], bytes[10], bytes[11], bytes[12], bytes[13],
                            bytes[14], bytes[15],
                        ]);
                        let t0 = bytes.len() - 16;
                        let h2 = u64::from_le_bytes([
                            bytes[t0],
                            bytes[t0 + 1],
                            bytes[t0 + 2],
                            bytes[t0 + 3],
                            bytes[t0 + 4],
                            bytes[t0 + 5],
                            bytes[t0 + 6],
                            bytes[t0 + 7],
                        ]);
                        let t1 = bytes.len() - 8;
                        let h3 = u64::from_le_bytes([
                            bytes[t1],
                            bytes[t1 + 1],
                            bytes[t1 + 2],
                            bytes[t1 + 3],
                            bytes[t1 + 4],
                            bytes[t1 + 5],
                            bytes[t1 + 6],
                            bytes[t1 + 7],
                        ]);
                        h = (h ^ h0).wrapping_mul(0xbf58_476d_1ce4_e5b9);
                        h = (h ^ h1).wrapping_mul(0x94d0_49bb_1331_11eb);
                        h = (h ^ h2).wrapping_mul(0xbf58_476d_1ce4_e5b9);
                        h = (h ^ h3).wrapping_mul(0x94d0_49bb_1331_11eb);
                        h ^= h >> 31;
                        Some((h as usize) & 63)
                    } else {
                        None
                    };

                    if let Some(slot) = exact_slot
                        && let Some((prev_row, prev_refs)) = &exact_cache[slot]
                        && crate::codec::utf8_bytes_at(utf8_offs, utf8_bytes, *prev_row)
                            .unwrap_or(&[])
                            == bytes
                    {
                        out.push(PayloadRefRow::Chunks(prev_refs.clone()));
                        continue;
                    }

                    let mut cache_hit = false;
                    let mut mru_hit = false;
                    let prefix_slot = if !need_sample && bytes.len() >= 128 {
                        let mut h = 0x517c_c1b7_2722_0a95u64;
                        for &chunk in bytes[..128].as_chunks::<8>().0 {
                            let v = u64::from_le_bytes(chunk);
                            h = (h ^ v).wrapping_mul(0x9e37_79b9_7f4a_7c15);
                        }
                        h ^= h >> 31;
                        Some((h as usize) & 4095)
                    } else {
                        None
                    };

                    if !need_sample {
                        let table_hit = if !prefix_table.is_empty() {
                            prefix_slot.and_then(|slot| prefix_table[slot].as_ref())
                        } else {
                            None
                        };
                        for (idx_in_iter, (prev_row_idx, prefix_byte_len, prefix_refs)) in
                            prefix_mru.iter().rev().chain(table_hit).enumerate()
                        {
                            let prefix_len = *prefix_byte_len;
                            if bytes.len() > prefix_len + 1 && bytes[prefix_len] == b',' {
                                let prev_bytes = crate::codec::utf8_bytes_at(
                                    utf8_offs,
                                    utf8_bytes,
                                    *prev_row_idx,
                                )
                                .unwrap_or(&[]);
                                if prev_bytes.len() >= prefix_len {
                                    let edge = prefix_len.min(8);
                                    if bytes[..edge] == prev_bytes[..edge]
                                        && bytes[prefix_len - edge..prefix_len]
                                            == prev_bytes[prefix_len - edge..prefix_len]
                                        && bytes[..prefix_len] == prev_bytes[..prefix_len]
                                    {
                                        refs.extend_from_slice(prefix_refs);
                                        chunk_json_array_continuation(
                                            &bytes[prefix_len..],
                                            &mut chunk_scratch,
                                        );
                                        for &chunk in &chunk_scratch {
                                            let cid = pb.intern_chunk(chunk)?;
                                            refs.push((0u16, cid));
                                        }
                                        cache_hit = true;
                                        mru_hit = idx_in_iter < prefix_mru.len();
                                        break;
                                    }
                                }
                            }
                        }
                        if !cache_hit
                            && let Some((prefix_len, prefix_refs)) = pb.lookup_prefix(bytes)
                        {
                            refs.extend_from_slice(prefix_refs);
                            chunk_json_array_continuation(&bytes[prefix_len..], &mut chunk_scratch);
                            for &chunk in &chunk_scratch {
                                let cid = pb.intern_chunk(chunk)?;
                                refs.push((0u16, cid));
                            }
                            cache_hit = true;
                        }
                    }

                    if !cache_hit {
                        chunk_payload(bytes, &mut chunk_scratch);
                        let detector = self.bypass_detectors.entry(cidx).or_default();
                        let need_sample = !detector.is_decided();
                        for &chunk in &chunk_scratch {
                            let cid = pb.intern_chunk(chunk)?;
                            if need_sample {
                                let is_hit = match self.max_chunk_id_seen.get(&cidx).copied() {
                                    Some(max_cid) => cid <= max_cid,
                                    None => false,
                                };
                                let max_entry = self.max_chunk_id_seen.entry(cidx).or_insert(cid);
                                if cid > *max_entry {
                                    *max_entry = cid;
                                }
                                let stored_len = if chunk.len() > 32 {
                                    lz4_flex::block::compress(chunk).len().min(chunk.len())
                                } else {
                                    chunk.len()
                                };
                                detector.record(is_hit, chunk.len(), stored_len);
                            }
                            refs.push((0u16, cid));
                        }
                    }

                    if let Some(&last_chunk) = chunk_scratch.last()
                        && (last_chunk == b"]".as_slice() || last_chunk.starts_with(b","))
                        && refs.len() >= 2
                        && bytes.ends_with(b"]")
                        && bytes.len() > last_chunk.len()
                    {
                        if prefix_mru.len() == 2 {
                            prefix_mru.remove(0);
                        }
                        let prefix_byte_len = bytes.len() - last_chunk.len();
                        let prefix_refs = &refs[..refs.len() - 1];
                        if !mru_hit && !need_sample {
                            pb.insert_prefix(&bytes[..prefix_byte_len], prefix_refs);
                        }
                        let entry = (r, prefix_byte_len, prefix_refs.to_vec());
                        if let Some(slot) = prefix_slot {
                            if prefix_table.is_empty() {
                                prefix_table = vec![None; 4096];
                            }
                            prefix_table[slot] = Some(entry.clone());
                        }
                        prefix_mru.push(entry);
                    }
                    if let Some(slot) = exact_slot {
                        exact_cache[slot] = Some((r, refs.clone()));
                    }
                }
                if refs.len() > 1 {
                    boundary_cids_scratch.clear();
                    boundary_cids_scratch.extend(refs.iter().map(|&(_, cid)| cid));
                    pb.mark_boundary_chunks(&boundary_cids_scratch);
                }
                out.push(PayloadRefRow::Chunks(refs));
            } else {
                // L0Fast (or L1Compact with pack_builder == None): self-contained local frames.
                let mut refs = Vec::new();
                for slice in bytes.chunks(MAX_FRAME_RAW_BYTES) {
                    let cid = l0_local.add_chunk(slice)?;
                    refs.push((L0_LOCAL_PACK_IDX, cid));
                }
                out.push(PayloadRefRow::Chunks(refs));
            }
        }

        Ok(out)
    }

    pub(super) fn take_and_build_bloom_for_col(
        &mut self,
        cidx: usize,
    ) -> Result<Option<Vec<u8>>, FormatError> {
        let Some(rgs) = self.bloom_rgs.remove(&cidx) else {
            return Ok(None);
        };
        let has_any = self.bloom_has_values.remove(&cidx).unwrap_or(false);
        if !has_any || rgs.is_empty() {
            return Ok(None);
        }
        let bytes = BloomIndex::PerRowGroup(rgs).to_bytes();
        if bytes.len() > MAX_BLOOM_BYTES {
            return Ok(None);
        }
        Ok(Some(bytes))
    }

    pub(super) fn take_and_build_primary_bloom(
        &mut self,
        cidx: usize,
        avail_bytes: usize,
    ) -> Result<Option<(Vec<u8>, bool)>, FormatError> {
        let Some(rgs) = self.bloom_rgs.remove(&cidx) else {
            return Ok(None);
        };
        let has_any = self.bloom_has_values.remove(&cidx).unwrap_or(false);
        if !has_any || rgs.is_empty() {
            return Ok(None);
        }
        let bytes = BloomIndex::PerRowGroup(rgs).to_bytes();
        if bytes.len() > MAX_BLOOM_BYTES {
            return Ok(None);
        }
        let fits_hot = bytes.len() <= avail_bytes;
        Ok(Some((bytes, fits_hot)))
    }
}

#[inline]
fn bloom_fpp_for_col(is_hot_bloom: bool, ndv: usize) -> f64 {
    if ndv > 80_000 {
        0.04
    } else if is_hot_bloom {
        if ndv <= 16_000 {
            HOT_BLOOM_L0_FPP
        } else {
            HOT_BLOOM_FPP
        }
    } else {
        BLOOM_FPP
    }
}

fn build_rg_sbbf(
    col: &DecodedColumn,
    base_row_off: usize,
    rg_rows: usize,
    profile: WriteProfile,
    is_hot_bloom: bool,
    is_unique_bloom: bool,
    rg0_dict: Option<&FileDict>,
) -> Result<(Sbbf, bool), FormatError> {
    if rg_rows == 0 || col.is_empty() {
        return Ok((Sbbf::new_for_ndv(1, BLOOM_FPP), false));
    }

    // RG0 dict shortcut: hash only the unique dictionary entries directly.
    if let Some(dict) = rg0_dict {
        let dict_len = dict.len();
        if dict_len == 0 {
            return Ok((Sbbf::new_for_ndv(1, BLOOM_FPP), false));
        }
        let mut sbbf = Sbbf::new_for_ndv(dict_len, bloom_fpp_for_col(is_hot_bloom, dict_len));
        let mut had_any = false;
        let dict_vals = dict.values();
        for idx in 0..dict_len {
            if let Some(h) = flat_row_bloom_hash(dict_vals, idx) {
                sbbf.insert_hash(h);
                had_any = true;
            }
        }
        return Ok((sbbf, had_any));
    }

    // Fast path for L0Fast Flat columns and unique per-row columns (`unique_bloom_cols`):
    // estimate ndv = non-null count without sorting Vec<u64>.
    if (profile == WriteProfile::L0Fast || is_unique_bloom)
        && let DecodedColumn::Flat(f) = col
    {
        let end = base_row_off + rg_rows;
        let non_nulls = match f.nulls() {
            None => rg_rows,
            Some(bm) if base_row_off == 0 && rg_rows == f.len() => {
                rg_rows.saturating_sub(bm.count_zeros())
            }
            Some(bm) => (base_row_off..end).filter(|&r| bm.get(r)).count(),
        };
        if non_nulls == 0 {
            return Ok((Sbbf::new_for_ndv(1, BLOOM_FPP), false));
        }
        let mut sbbf = Sbbf::new_for_ndv(non_nulls, bloom_fpp_for_col(is_hot_bloom, non_nulls));
        let had_any = insert_flat_bloom_range(f, base_row_off, end, &mut sbbf);
        return Ok((sbbf, had_any));
    }

    let mut hashes = Vec::new();
    if base_row_off == 0 && rg_rows == col.len() {
        collect_column_bloom_hashes(col, &mut hashes)?;
    } else {
        let sliced = col.slice(base_row_off, rg_rows)?;
        collect_column_bloom_hashes(&sliced, &mut hashes)?;
    }
    if hashes.is_empty() {
        return Ok((Sbbf::new_for_ndv(1, BLOOM_FPP), false));
    }
    if profile == WriteProfile::L1Compact {
        hashes.sort_unstable();
        hashes.dedup();
    }
    let mut sbbf = Sbbf::new_for_ndv(hashes.len(), bloom_fpp_for_col(is_hot_bloom, hashes.len()));
    for h in hashes {
        sbbf.insert_hash(h);
    }
    Ok((sbbf, true))
}

struct EncodedScalarCol {
    local_buf: Vec<u8>,
    blocks: Vec<BlockEntry>,
    used_dict_encoding: bool,
    has_non_dict_data_block: bool,
    null_count_total: u32,
    narrow_trigrams: Option<Vec<Option<Vec<u8>>>>,
}

struct EncodedShreddedMap {
    logical_col: usize,
    is_hot: bool,
    local_core_buf: Vec<u8>,
    sub_col_indices: Vec<usize>,
    sub_blocks: Vec<Vec<BlockEntry>>,
    residual_counts: Vec<u32>,
    res_null_count_total: u32,
    local_wide_buf: Vec<u8>,
    residual_blocks: Vec<BlockEntry>,
}

pub(super) struct DeferredNestedPayloadMb {
    pub(super) pidx: usize,
    pub(super) is_varlen_child: bool,
    pub(super) nullable: bool,
    pub(super) mb_first_row: u32,
    pub(super) mb_len: usize,
    pub(super) col: DecodedColumn,
    pub(super) active_mask: Option<Bitmap>,
    pub(super) item_owners: Option<Vec<u32>>,
}

struct EncodedShreddedStructCol {
    phys_col_id: usize,
    blocks: Vec<BlockEntry>,
    used_dict_encoding: bool,
    has_non_dict_data_block: bool,
    null_count_total: u32,
    narrow_trigrams: Option<Vec<Option<Vec<u8>>>>,
}

struct EncodedShreddedStruct {
    local_buf: Vec<u8>,
    cols: Vec<EncodedShreddedStructCol>,
    deferred_payload_mbs: Vec<DeferredNestedPayloadMb>,
}

fn append_col_blocks(
    dst_buf: &mut Vec<u8>,
    group_base_offset: u64,
    local_buf: &[u8],
    blocks: Vec<BlockEntry>,
    dst_blocks: &mut Vec<BlockEntry>,
) -> Result<(), FormatError> {
    let col_rel_off = dst_buf.len() as u64;
    let abs_base =
        group_base_offset
            .checked_add(col_rel_off)
            .ok_or(FormatError::BoundsExceeded {
                reason: "column block offset overflow",
            })?;
    dst_buf.extend_from_slice(local_buf);
    for mut blk in blocks {
        let is_inline_zero = matches!(blk.encoding, Encoding::ConstNull | Encoding::Const)
            || (blk.encoding == Encoding::StructEncoded && blk.stored_len == 0 && blk.raw_len == 0);
        if !is_inline_zero {
            blk.offset = blk
                .offset
                .checked_add(abs_base)
                .ok_or(FormatError::BoundsExceeded {
                    reason: "block offset overflow",
                })?;
        }
        dst_blocks.push(blk);
    }
    Ok(())
}

fn commit_scalar_col_result(
    phys_col_meta: &mut [PhysColWriteState],
    phys_blocks: &mut [Vec<BlockEntry>],
    narrow_trigrams: &mut HashMap<usize, Vec<Option<Vec<u8>>>>,
    cidx: usize,
    res: EncodedScalarCol,
    group_base_offset: u64,
    dst_buf: &mut Vec<u8>,
) -> Result<(), FormatError> {
    if res.used_dict_encoding {
        phys_col_meta[cidx].used_dict_encoding = true;
    }
    if res.has_non_dict_data_block {
        phys_col_meta[cidx].has_non_dict_data_block = true;
    }
    phys_col_meta[cidx].null_count_total = phys_col_meta[cidx]
        .null_count_total
        .saturating_add(res.null_count_total);
    if let Some(tris) = res.narrow_trigrams
        && let Some(list) = narrow_trigrams.get_mut(&cidx)
    {
        list.extend(tris);
    }
    append_col_blocks(
        dst_buf,
        group_base_offset,
        &res.local_buf,
        res.blocks,
        &mut phys_blocks[cidx],
    )
}

fn commit_shredded_subcols(
    shredded_map: &mut ShreddedMapDir,
    phys_blocks: &mut [Vec<BlockEntry>],
    shred: &mut EncodedShreddedMap,
    core_offset: u64,
    core_buf: &mut Vec<u8>,
) -> Result<(), FormatError> {
    let col_rel_off = core_buf.len() as u64;
    let abs_base = core_offset
        .checked_add(col_rel_off)
        .ok_or(FormatError::BoundsExceeded {
            reason: "shredded subcol block offset overflow",
        })?;
    core_buf.extend_from_slice(&shred.local_core_buf);
    drop(std::mem::take(&mut shred.local_core_buf));
    for (k_idx, &sub_pidx) in shred.sub_col_indices.iter().enumerate() {
        shredded_map.keys[k_idx].residual_count = shredded_map.keys[k_idx]
            .residual_count
            .saturating_add(shred.residual_counts[k_idx]);
        for mut blk in std::mem::take(&mut shred.sub_blocks[k_idx]) {
            if !matches!(blk.encoding, Encoding::ConstNull | Encoding::Const) {
                blk.offset =
                    blk.offset
                        .checked_add(abs_base)
                        .ok_or(FormatError::BoundsExceeded {
                            reason: "block offset overflow",
                        })?;
            }
            phys_blocks[sub_pidx].push(blk);
        }
    }
    Ok(())
}

fn extract_rg0_shredded_keys(
    col: &DecodedColumn,
    base_row_off: usize,
    rg_rows: usize,
) -> Result<Vec<String>, FormatError> {
    let sliced_owned;
    let col_ref = if base_row_off == 0 && rg_rows == col.len() {
        col
    } else {
        sliced_owned = col.slice(base_row_off, rg_rows)?;
        &sliced_owned
    };
    let flat = as_flat_cow(col_ref)?;
    let DecodedFlat::MapUtf8(map) = flat.data() else {
        return Ok(Vec::new());
    };
    Ok(select_shredded_keys(map))
}

fn is_rg0_dict_candidate(
    field: &FormatField,
    locality: LocalityGroup,
    profile: WriteProfile,
    layout: &LayoutHints,
) -> bool {
    if locality == LocalityGroup::ExternalPayload {
        return false;
    }
    if DictValueKind::from_data_type(&field.data_type).is_none() {
        return false;
    }
    if layout
        .high_cardinality_cols
        .iter()
        .any(|n| n == &field.name)
    {
        return false;
    }
    if profile == WriteProfile::L0Fast
        && (!layout.dict_hint_cols.iter().any(|n| n == &field.name)
            || layout.l0_dict_exclude_cols.iter().any(|n| n == &field.name))
    {
        return false;
    }
    true
}

fn eval_rg0_dict_candidate(
    col: &DecodedColumn,
    is_known_low_card: bool,
    locality: LocalityGroup,
    profile: WriteProfile,
    base_row_off: usize,
    rg_rows: usize,
) -> Result<Option<Rg0DictResult>, FormatError> {
    let sliced_owned;
    let col_ref = if base_row_off == 0 && rg_rows == col.len() {
        col
    } else {
        sliced_owned = col.slice(base_row_off, rg_rows)?;
        &sliced_owned
    };
    let flat = as_flat_cow(col_ref)?;
    let is_core = locality == LocalityGroup::Core;
    let is_wide_non_known = locality == LocalityGroup::WideRow && !is_known_low_card;
    let max_entries = match profile {
        WriteProfile::L0Fast => 512,
        WriteProfile::L1Compact => {
            if is_known_low_card || is_core {
                16_384
            } else if is_wide_non_known {
                1_024
            } else {
                4_096
            }
        }
    };
    let builder = match profile {
        WriteProfile::L0Fast => DictBuilder::l0_with_max(max_entries),
        WriteProfile::L1Compact => DictBuilder::l1_with_max(max_entries),
    };
    let Some((dict, codes)) = builder.build(&flat)? else {
        return Ok(None);
    };
    if is_wide_non_known && (dict.len() > 1_024 || dict.memory_bytes() > DICT_PASSTHROUGH_MAX_BYTES)
    {
        return Ok(None);
    }
    let non_null_rows = flat
        .len()
        .saturating_sub(flat.nulls().map_or(0, |bm| bm.count_zeros()));
    let ratio_den = if dict.len() > 4_096 { 4 } else { 2 };
    let low_ndv = if is_known_low_card {
        dict.len() <= max_entries
            && (non_null_rows < 16 || dict.len() * ratio_den <= non_null_rows + 4)
    } else {
        dict.len() <= max_entries
            && ((non_null_rows >= 16 && dict.len() * ratio_den <= non_null_rows) || dict.len() <= 8)
    };
    if low_ndv {
        Ok(Some((dict, codes, flat.nulls().cloned())))
    } else {
        Ok(None)
    }
}

#[allow(clippy::too_many_arguments)]
fn encode_scalar_or_nested_col_into(
    col: &DecodedColumn,
    dt: &PhysicalType,
    profile: WriteProfile,
    is_wide_row: bool,
    dict: Option<&FileDict>,
    precomputed_rg0: Option<(Vec<u32>, Option<Bitmap>)>,
    base_row_off: usize,
    rg_rows: usize,
    first_row_u32: u32,
    mb_size: usize,
    base_offset: u64,
    zstd_level: i32,
    out_buf: &mut Vec<u8>,
    out_blocks: &mut Vec<BlockEntry>,
    mut out_trigrams: Option<&mut Vec<Option<Vec<u8>>>>,
) -> Result<(bool, bool, u32), FormatError> {
    let mut used_dict_encoding = false;
    let mut has_non_dict_data_block = false;
    let mut null_count_total = 0u32;

    let precomputed_rg_n = if precomputed_rg0.is_none()
        && rg_rows >= 256
        && let Some(d) = dict
    {
        let rg_slice_owned;
        let rg_slice = if base_row_off == 0 && rg_rows == col.len() {
            col
        } else {
            rg_slice_owned = col.slice(base_row_off, rg_rows)?;
            &rg_slice_owned
        };
        if let Ok(flat) = as_flat_cow(rg_slice)
            && let Some(codes) = d.try_map_column(&flat)?
        {
            Some((codes, flat.nulls().cloned()))
        } else {
            None
        }
    } else {
        None
    };

    if let Some((rg0_codes, rg0_nulls)) = precomputed_rg0.or(precomputed_rg_n) {
        let mut row_off = 0usize;
        while row_off < rg_rows {
            let mb_len = (rg_rows - row_off).min(mb_size);
            let mb_first_row = first_row_u32 + row_off as u32;
            let mb_nulls_owned;
            let mb_nulls = match &rg0_nulls {
                None => None,
                Some(bm) => {
                    let mut sub_bm = Bitmap::new_ones(mb_len);
                    let mut has_null = false;
                    for i in 0..mb_len {
                        if !bm.get(row_off + i) {
                            let _ = sub_bm.set(i, false);
                            has_null = true;
                        }
                    }
                    if has_null {
                        mb_nulls_owned = sub_bm;
                        Some(&mb_nulls_owned)
                    } else {
                        None
                    }
                }
            };
            let enc = encode_dict_codes_precomputed(
                &rg0_codes[row_off..row_off + mb_len],
                mb_nulls,
                profile,
                0,
            )?;
            if enc.encoding == Encoding::Dict {
                used_dict_encoding = true;
            }
            null_count_total = null_count_total.saturating_add(u32::from(enc.null_count));
            let (lz4_pct_cap, min_savings_pct) = if profile == WriteProfile::L1Compact {
                (112, 12)
            } else {
                (0, 0)
            };
            let entry = enc.write_framed_entry_adaptive(
                mb_first_row,
                mb_len as u16,
                base_offset,
                zstd_level,
                lz4_pct_cap,
                min_savings_pct,
                out_buf,
            )?;
            out_blocks.push(entry);
            if let Some(list) = out_trigrams.as_deref_mut() {
                list.push(None);
            }
            row_off += mb_len;
        }
        return Ok((
            used_dict_encoding,
            has_non_dict_data_block,
            null_count_total,
        ));
    }

    // O(1) mini-block fast path for `DecodedColumn::Const` (all-null or inline <=16B / empty collection).
    if let DecodedColumn::Const { value, .. } = col {
        if value.is_null() || matches!(dt, PhysicalType::Null) {
            let mut row_off = 0usize;
            while row_off < rg_rows {
                let mb_len = (rg_rows - row_off).min(mb_size);
                let mb_u16 = mb_len as u16;
                null_count_total = null_count_total.saturating_add(mb_len as u32);
                out_blocks.push(BlockEntry {
                    first_row: first_row_u32 + row_off as u32,
                    row_count: mb_u16,
                    null_count: mb_u16,
                    offset: 0,
                    stored_len: 0,
                    raw_len: 0,
                    encoding: Encoding::ConstNull,
                    codec: Codec::None,
                    block_flags: BLOCK_FLAG_ALL_NULL | BLOCK_FLAG_HAS_NULLS,
                    min_inline_len: 0,
                    max_inline_len: 0,
                    ext_flags: 0,
                    reserved: [0; 2],
                    min_inline: [0u8; 16],
                    max_inline: [0u8; 16],
                });
                if let Some(list) = out_trigrams.as_deref_mut() {
                    list.push(None);
                }
                row_off += mb_len;
            }
            return Ok((
                used_dict_encoding,
                has_non_dict_data_block,
                null_count_total,
            ));
        }

        let single = DecodedColumn::Const {
            value: value.clone(),
            len: 1,
        };
        let template = encode_mini_block_with_locality(&single, dt, profile, dict, is_wide_row)?;
        if template.encoding == Encoding::Const {
            let mut row_off = 0usize;
            while row_off < rg_rows {
                let mb_len = (rg_rows - row_off).min(mb_size);
                out_blocks.push(BlockEntry {
                    first_row: first_row_u32 + row_off as u32,
                    row_count: mb_len as u16,
                    null_count: 0,
                    offset: 0,
                    stored_len: 0,
                    raw_len: 0,
                    encoding: Encoding::Const,
                    codec: Codec::None,
                    block_flags: template.block_flags,
                    min_inline_len: template.min_inline_len,
                    max_inline_len: template.max_inline_len,
                    ext_flags: 0,
                    reserved: [0; 2],
                    min_inline: template.min_inline,
                    max_inline: template.max_inline,
                });
                if let Some(list) = out_trigrams.as_deref_mut() {
                    list.push(None);
                }
                row_off += mb_len;
            }
            return Ok((
                used_dict_encoding,
                has_non_dict_data_block,
                null_count_total,
            ));
        }
    }

    let mut row_off = 0usize;
    while row_off < rg_rows {
        let mb_len = (rg_rows - row_off).min(mb_size);
        let mb_first_row = first_row_u32 + row_off as u32;
        let abs_off = base_row_off + row_off;
        let sliced_owned;
        let sliced = if abs_off == 0 && mb_len == col.len() {
            col
        } else {
            sliced_owned = col.slice(abs_off, mb_len)?;
            &sliced_owned
        };
        let enc = encode_mini_block_with_locality(sliced, dt, profile, dict, is_wide_row)?;

        if enc.encoding == Encoding::Dict {
            used_dict_encoding = true;
        } else if enc.encoding != Encoding::ConstNull && enc.encoding != Encoding::Const {
            has_non_dict_data_block = true;
        }
        null_count_total = null_count_total.saturating_add(u32::from(enc.null_count));

        let (lz4_pct_cap, min_savings_pct) =
            adaptive_compression_params(profile, enc.encoding, dt, enc.raw_body.len());
        let entry = enc.write_framed_entry_adaptive(
            mb_first_row,
            mb_len as u16,
            base_offset,
            zstd_level,
            lz4_pct_cap,
            min_savings_pct,
            out_buf,
        )?;
        out_blocks.push(entry);

        if let Some(list) = out_trigrams.as_deref_mut() {
            let filter = if enc.encoding != Encoding::Dict
                && enc.encoding != Encoding::Const
                && enc.encoding != Encoding::ConstNull
            {
                build_narrow_trigram_for_mb(sliced, entry.stored_len as usize)
            } else {
                None
            };
            list.push(filter);
        }

        row_off += mb_len;
    }

    Ok((
        used_dict_encoding,
        has_non_dict_data_block,
        null_count_total,
    ))
}

fn adaptive_compression_params(
    profile: WriteProfile,
    encoding: Encoding,
    dt: &PhysicalType,
    raw_body_len: usize,
) -> (u16, u8) {
    if profile == WriteProfile::L1Compact {
        match encoding {
            Encoding::ForBitpack
            | Encoding::DeltaBitpack
            | Encoding::BitpackBool
            | Encoding::Dict => (112, 12),
            Encoding::ShreddedMap => (if raw_body_len >= 8 * 1024 { 108 } else { 0 }, 0),
            Encoding::ListEncoded
            | Encoding::FixedSizeListEncoded
            | Encoding::MapEncoded
            | Encoding::StructEncoded
            | Encoding::ShreddedListHeader => (108, 0),
            Encoding::Plain if dt.is_map_utf8() && raw_body_len >= 8 * 1024 => (108, 0),
            Encoding::Plain if is_fixed_width_plain_type(dt) => (0, 12),
            _ => (0, 0),
        }
    } else if matches!(encoding, Encoding::ForBitpack | Encoding::BitpackBool)
        || (encoding == Encoding::Plain && is_fixed_width_plain_type(dt))
    {
        (0, 12)
    } else {
        (0, 0)
    }
}

fn collect_struct_tree_dicts_and_codes(
    children: &[ShreddedStructField],
    phys_col_meta: &[PhysColWriteState],
    rg0_codes_map: &mut HashMap<usize, (Vec<u32>, Option<Bitmap>)>,
    out_dicts: &mut HashMap<usize, Arc<FileDict>>,
    out_rg0_codes: &mut HashMap<usize, (Vec<u32>, Option<Bitmap>)>,
) {
    for sf in children {
        let pidx = sf.phys_col_id as usize;
        if let Some(d) = &phys_col_meta[pidx].dict {
            out_dicts.insert(pidx, Arc::clone(d));
        }
        if let Some(rg0) = rg0_codes_map.remove(&pidx) {
            out_rg0_codes.insert(pidx, rg0);
        }
        if !sf.children.is_empty() {
            collect_struct_tree_dicts_and_codes(
                &sf.children,
                phys_col_meta,
                rg0_codes_map,
                out_dicts,
                out_rg0_codes,
            );
        }
    }
}

fn collect_struct_tree_pidxs(children: &[ShreddedStructField], out: &mut Vec<usize>) {
    for sf in children {
        out.push(sf.phys_col_id as usize);
        if !sf.children.is_empty() {
            collect_struct_tree_pidxs(&sf.children, out);
        }
    }
}

fn peel_list_type(mut dt: &PhysicalType, list_depth: u8) -> Result<&PhysicalType, FormatError> {
    for _ in 0..list_depth {
        match dt {
            PhysicalType::List(inner) => dt = inner.as_ref(),
            _ => {
                return Err(FormatError::SchemaMismatch {
                    reason: "shredded struct list_depth does not match List type",
                });
            }
        }
    }
    Ok(dt)
}

fn mask_col_with_parent_nulls(
    col: &DecodedColumn,
    parent_nulls: Option<&Bitmap>,
) -> Result<DecodedColumn, FormatError> {
    let Some(bm) = parent_nulls else {
        return Ok(col.clone());
    };
    if bm.len() != col.len() {
        return Err(FormatError::InvalidBatch {
            reason: "parent_nulls length mismatch",
        });
    }
    if bm.all_ones() {
        return Ok(col.clone());
    }
    if bm.count_ones() == 0 {
        return Ok(DecodedColumn::Const {
            value: ScalarValue::Null(col.data_type()),
            len: col.len(),
        });
    }
    if let DecodedColumn::Const { value, .. } = col
        && value.is_null()
    {
        return Ok(col.clone());
    }
    let flat = as_flat_cow(col)?;
    let new_nulls = match flat.nulls() {
        None => Some(bm.clone()),
        Some(orig) => {
            let mut combined = orig.clone();
            for r in 0..flat.len() {
                if !bm.get(r) {
                    let _ = combined.set(r, false);
                }
            }
            Some(combined)
        }
    };
    Ok(DecodedColumn::Flat(DecodedFlatColumn::try_new(
        flat.data().clone(),
        new_nulls,
    )?))
}

struct PeeledListLayers {
    outer_nulls: Option<Bitmap>,
    layer_counts: Vec<Vec<u32>>,
    layer_nulls: Vec<Option<Bitmap>>,
    elem_col: DecodedColumn,
}

fn peel_list_layers_for_shredding(
    col: &DecodedColumn,
    list_depth: u8,
) -> Result<PeeledListLayers, FormatError> {
    let depth = list_depth as usize;
    if depth == 0 {
        return Err(FormatError::InvalidBatch {
            reason: "peel_list_layers_for_shredding requires list_depth >= 1",
        });
    }
    let outer_dt = col.data_type();
    let elem_dt = peel_list_type(&outer_dt, list_depth)?.clone();
    let mut layer_counts = Vec::with_capacity(depth);
    let mut layer_nulls = Vec::with_capacity(depth.saturating_sub(1));
    let mut outer_nulls: Option<Bitmap> = None;

    let mut cur_col = col.clone();
    for d in 0..depth {
        let cur_len = cur_col.len();
        if cur_len == 0 {
            for rem_d in d..depth {
                layer_counts.push(Vec::new());
                if rem_d > 0 {
                    layer_nulls.push(None);
                }
            }
            cur_col = DecodedColumn::Flat(DecodedFlatColumn::empty(&elem_dt));
            break;
        }
        if let DecodedColumn::Const { value, len } = &cur_col {
            if value.is_null() {
                let n = Some(Bitmap::new_zeroed(*len));
                if d == 0 {
                    outer_nulls = n;
                } else {
                    layer_nulls.push(n);
                }
                layer_counts.push(vec![0u32; *len]);
                let next_dt = peel_list_type(&value.data_type(), 1)?.clone();
                cur_col = DecodedColumn::Flat(DecodedFlatColumn::empty(&next_dt));
                continue;
            }
            if let ScalarValue::List { values: items, .. } = value
                && items.is_empty()
            {
                if d > 0 {
                    layer_nulls.push(None);
                }
                layer_counts.push(vec![0u32; *len]);
                let next_dt = peel_list_type(&value.data_type(), 1)?.clone();
                cur_col = DecodedColumn::Flat(DecodedFlatColumn::empty(&next_dt));
                continue;
            }
        }
        let flat = as_flat_cow(&cur_col)?;
        let DecodedFlat::List(list) = flat.data() else {
            return Err(FormatError::SchemaMismatch {
                reason: "expected List data while peeling shredded struct layers",
            });
        };
        let offsets = &list.offsets;
        let values = &list.values;
        let this_nulls = flat.nulls().cloned();
        if d == 0 {
            outer_nulls = this_nulls.clone();
        } else {
            layer_nulls.push(this_nulls.clone());
        }

        let mut counts_d = Vec::with_capacity(cur_len);
        let mut contiguous_start: Option<usize> = None;
        let mut is_single_contiguous = true;
        let mut expected_next = 0usize;
        let mut has_any_items = false;
        for r in 0..cur_len {
            if this_nulls.as_ref().is_some_and(|bm| !bm.get(r)) {
                counts_d.push(0);
                continue;
            }
            let s = offsets[r] as usize;
            let e = offsets[r + 1] as usize;
            let cnt = e - s;
            counts_d.push(cnt as u32);
            if cnt > 0 {
                if !has_any_items {
                    contiguous_start = Some(s);
                    expected_next = e;
                    has_any_items = true;
                } else if s == expected_next {
                    expected_next = e;
                } else {
                    is_single_contiguous = false;
                }
            }
        }
        layer_counts.push(counts_d);
        if !has_any_items {
            cur_col = DecodedColumn::Flat(DecodedFlatColumn::empty(&values.data_type()));
        } else if is_single_contiguous {
            let s = contiguous_start.unwrap_or(0);
            cur_col = if s == 0 && expected_next == values.len() {
                (**values).clone()
            } else {
                values.slice(s, expected_next - s)?
            };
        } else {
            let mut keep_indices = Vec::new();
            for r in 0..cur_len {
                if this_nulls.as_ref().is_some_and(|bm| !bm.get(r)) {
                    continue;
                }
                let s = offsets[r];
                let e = offsets[r + 1];
                for idx in s..e {
                    keep_indices.push(idx);
                }
            }
            cur_col = values.take(&keep_indices, None)?;
        }
    }

    if cur_col.data_type() != elem_dt {
        return Err(FormatError::SchemaMismatch {
            reason: "peeled shredded element data_type mismatch",
        });
    }
    Ok(PeeledListLayers {
        outer_nulls,
        layer_counts,
        layer_nulls,
        elem_col: cur_col,
    })
}

fn decompose_struct_col(
    col: &DecodedColumn,
    struct_fields: &[FormatField],
) -> Result<(Option<Bitmap>, Vec<DecodedColumn>), FormatError> {
    let len = col.len();
    if len == 0 {
        let cols = struct_fields
            .iter()
            .map(|f| DecodedColumn::Flat(DecodedFlatColumn::empty(&f.data_type)))
            .collect();
        return Ok((None, cols));
    }
    if let DecodedColumn::Const { value, .. } = col {
        if value.is_null() {
            let cols = struct_fields
                .iter()
                .map(|f| DecodedColumn::Const {
                    value: ScalarValue::Null(f.data_type.clone()),
                    len,
                })
                .collect();
            return Ok((Some(Bitmap::new_zeroed(len)), cols));
        }
        if let ScalarValue::Struct { values, .. } = value {
            if values.len() != struct_fields.len() {
                return Err(FormatError::SchemaMismatch {
                    reason: "const Struct scalar field count mismatch",
                });
            }
            let cols = values
                .iter()
                .map(|v| DecodedColumn::Const {
                    value: v.clone(),
                    len,
                })
                .collect();
            return Ok((None, cols));
        }
        return Err(FormatError::SchemaMismatch {
            reason: "expected Struct scalar in Const struct column",
        });
    }
    let flat = as_flat_cow(col)?;
    let DecodedFlat::Struct(s) = flat.data() else {
        return Err(FormatError::SchemaMismatch {
            reason: "expected Struct column",
        });
    };
    if s.fields.len() != struct_fields.len() || s.columns.len() != struct_fields.len() {
        return Err(FormatError::SchemaMismatch {
            reason: "Struct field count mismatch",
        });
    }
    Ok((flat.nulls().cloned(), s.columns.clone()))
}

fn collect_shredded_leaf_cols(
    col: &DecodedColumn,
    list_depth: u8,
    children: &[ShreddedStructField],
    out: &mut HashMap<usize, DecodedColumn>,
) -> Result<(), FormatError> {
    let struct_col_owned;
    let struct_col = if list_depth > 0 {
        let peeled = peel_list_layers_for_shredding(col, list_depth)?;
        if peeled.elem_col.is_empty() {
            return Ok(());
        }
        struct_col_owned = peeled.elem_col;
        &struct_col_owned
    } else {
        if col.is_empty() {
            return Ok(());
        }
        col
    };
    let PhysicalType::Struct(struct_fields) = struct_col.data_type() else {
        return Err(FormatError::SchemaMismatch {
            reason: "collect_shredded_leaf_cols expected Struct inner type",
        });
    };
    let (struct_nulls, child_cols) = decompose_struct_col(struct_col, &struct_fields)?;
    for sf in children {
        let fidx = sf.field_idx as usize;
        let child_dt = &struct_fields[fidx].data_type;
        let masked = mask_col_with_parent_nulls(&child_cols[fidx], struct_nulls.as_ref())?;
        let is_struct_container = sf.list_depth > 0 || matches!(child_dt, PhysicalType::Struct(_));
        if is_struct_container {
            collect_shredded_leaf_cols(&masked, sf.list_depth, &sf.children, out)?;
        } else {
            out.insert(sf.phys_col_id as usize, masked);
        }
    }
    Ok(())
}

fn subtree_has_payload(children: &[ShreddedStructField], payload_leaves: &HashSet<usize>) -> bool {
    children.iter().any(|sf| {
        payload_leaves.contains(&(sf.phys_col_id as usize))
            || subtree_has_payload(&sf.children, payload_leaves)
    })
}

fn subtree_needs_special(
    children: &[ShreddedStructField],
    payload_leaves: &HashSet<usize>,
    narrow_trigram_cols: &HashSet<usize>,
) -> bool {
    children.iter().any(|sf| {
        let pidx = sf.phys_col_id as usize;
        payload_leaves.contains(&pidx)
            || narrow_trigram_cols.contains(&pidx)
            || subtree_needs_special(&sf.children, payload_leaves, narrow_trigram_cols)
    })
}

fn intersect_active_bitmaps(
    parent: Option<&Bitmap>,
    child_nulls: Option<&Bitmap>,
) -> Result<Option<Bitmap>, FormatError> {
    match (parent, child_nulls) {
        (None, None) => Ok(None),
        (Some(p), None) => Ok(Some(p.clone())),
        (None, Some(c)) => Ok(Some(c.clone())),
        (Some(p), Some(c)) => {
            if p.len() != c.len() {
                return Err(FormatError::InvalidBatch {
                    reason: "ancestor active bitmap length mismatch",
                });
            }
            let mut out = p.clone();
            for r in 0..p.len() {
                if !c.get(r) {
                    let _ = out.set(r, false);
                }
            }
            Ok(Some(out))
        }
    }
}

pub(super) fn count_shredded_leaf_items(
    col: &DecodedColumn,
    list_depth: u8,
    children: &[ShreddedStructField],
    out: &mut HashMap<usize, usize>,
) -> Result<(), FormatError> {
    let struct_col_owned;
    let struct_col = if list_depth > 0 {
        let peeled = peel_list_layers_for_shredding(col, list_depth)?;
        struct_col_owned = peeled.elem_col;
        &struct_col_owned
    } else {
        col
    };
    let PhysicalType::Struct(struct_fields) = struct_col.data_type() else {
        return Err(FormatError::SchemaMismatch {
            reason: "count_shredded_leaf_items expected Struct inner type",
        });
    };
    let (_, child_cols) = decompose_struct_col(struct_col, &struct_fields)?;
    for sf in children {
        let fidx = sf.field_idx as usize;
        let child_dt = &struct_fields[fidx].data_type;
        let is_struct_container = sf.list_depth > 0 || matches!(child_dt, PhysicalType::Struct(_));
        if is_struct_container {
            count_shredded_leaf_items(&child_cols[fidx], sf.list_depth, &sf.children, out)?;
        } else {
            *out.entry(sf.phys_col_id as usize).or_insert(0) += child_cols[fidx].len();
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn encode_shredded_struct_to_local(
    dir: &ShreddedStructDir,
    col: &DecodedColumn,
    dt: &PhysicalType,
    profile: WriteProfile,
    is_wide_row: bool,
    leaf_dicts: &HashMap<usize, Arc<FileDict>>,
    leaf_precomputed_rg0: &HashMap<usize, (Vec<u32>, Option<Bitmap>)>,
    payload_leaves: &HashSet<usize>,
    narrow_trigram_cols: &HashSet<usize>,
    base_row_off: usize,
    rg_rows: usize,
    first_row_u32: u32,
    mb_size: usize,
    zstd_level: i32,
) -> Result<EncodedShreddedStruct, FormatError> {
    let mut pidxs = Vec::new();
    pidxs.push(dir.logical_col_idx as usize);
    collect_struct_tree_pidxs(&dir.children, &mut pidxs);
    let mut pidx_to_slot = HashMap::with_capacity(pidxs.len());
    let mut cols = Vec::with_capacity(pidxs.len());
    for (slot, pidx) in pidxs.into_iter().enumerate() {
        pidx_to_slot.insert(pidx, slot);
        let track_narrow = narrow_trigram_cols.contains(&pidx) && !payload_leaves.contains(&pidx);
        cols.push(EncodedShreddedStructCol {
            phys_col_id: pidx,
            blocks: Vec::new(),
            used_dict_encoding: false,
            has_non_dict_data_block: false,
            null_count_total: 0,
            narrow_trigrams: track_narrow.then_some(Vec::new()),
        });
    }

    let need_owners =
        profile == WriteProfile::L1Compact && subtree_has_payload(&dir.children, payload_leaves);
    let mut local_buf = Vec::new();
    let mut deferred_payload_mbs = Vec::new();
    let mut row_off = 0usize;
    while row_off < rg_rows {
        let mb_len = (rg_rows - row_off).min(mb_size);
        let mb_first_row = first_row_u32 + row_off as u32;
        let mb_row_count_u16 = mb_len as u16;
        let abs_off = base_row_off + row_off;
        let sliced_owned;
        let sliced = if abs_off == 0 && mb_len == col.len() {
            col
        } else {
            sliced_owned = col.slice(abs_off, mb_len)?;
            &sliced_owned
        };
        let root_owners: Option<Vec<u32>> = if need_owners {
            Some((0..mb_len as u32).map(|r| mb_first_row + r).collect())
        } else {
            None
        };
        encode_shredded_struct_node(
            dir.logical_col_idx as usize,
            sliced,
            dt,
            dir.list_depth,
            &dir.children,
            false,
            true,
            profile,
            is_wide_row,
            zstd_level,
            mb_first_row,
            mb_row_count_u16,
            leaf_dicts,
            leaf_precomputed_rg0,
            payload_leaves,
            narrow_trigram_cols,
            None,
            root_owners.as_deref(),
            row_off,
            mb_len,
            &mut local_buf,
            &pidx_to_slot,
            &mut cols,
            &mut deferred_payload_mbs,
        )?;
        row_off += mb_len;
    }

    Ok(EncodedShreddedStruct {
        local_buf,
        cols,
        deferred_payload_mbs,
    })
}

#[allow(clippy::too_many_arguments)]
fn encode_shredded_struct_node(
    pidx: usize,
    col: &DecodedColumn,
    dt: &PhysicalType,
    list_depth: u8,
    children: &[ShreddedStructField],
    is_varlen_child: bool,
    node_nullable: bool,
    profile: WriteProfile,
    is_wide_row: bool,
    zstd_level: i32,
    mb_first_row: u32,
    mb_row_count_u16: u16,
    leaf_dicts: &HashMap<usize, Arc<FileDict>>,
    leaf_precomputed_rg0: &HashMap<usize, (Vec<u32>, Option<Bitmap>)>,
    payload_leaves: &HashSet<usize>,
    narrow_trigram_cols: &HashSet<usize>,
    parent_active: Option<&Bitmap>,
    parent_owners: Option<&[u32]>,
    mb_offset_in_rg: usize,
    mb_len: usize,
    local_buf: &mut Vec<u8>,
    pidx_to_slot: &HashMap<usize, usize>,
    col_states: &mut [EncodedShreddedStructCol],
    deferred_payload_mbs: &mut Vec<DeferredNestedPayloadMb>,
) -> Result<(), FormatError> {
    if list_depth >= 1 {
        let PhysicalType::Struct(struct_fields) = peel_list_type(dt, list_depth)? else {
            return Err(FormatError::SchemaMismatch {
                reason: "shredded struct list inner type must be Struct",
            });
        };
        let peeled = peel_list_layers_for_shredding(col, list_depth)?;
        let (elem_nulls, child_cols) = decompose_struct_col(&peeled.elem_col, struct_fields)?;
        let mut next_nulls = peeled.layer_nulls;
        next_nulls.push(elem_nulls.clone());
        let layers: Vec<(&[u32], Option<&Bitmap>)> = peeled
            .layer_counts
            .iter()
            .zip(next_nulls.iter())
            .map(|(c, n)| (c.as_slice(), n.as_ref()))
            .collect();
        let (enc, null_total_u32) = encode_shredded_list_header(
            col.len(),
            peeled.outer_nulls.as_ref(),
            &layers,
            profile,
            is_varlen_child,
        )?;
        let (lz4_pct_cap, min_savings_pct) =
            adaptive_compression_params(profile, enc.encoding, dt, enc.raw_body.len());
        let entry = enc.write_framed_entry_adaptive(
            mb_first_row,
            mb_row_count_u16,
            0,
            zstd_level,
            lz4_pct_cap,
            min_savings_pct,
            local_buf,
        )?;
        let slot = pidx_to_slot[&pidx];
        col_states[slot].null_count_total = col_states[slot]
            .null_count_total
            .saturating_add(null_total_u32);
        if !matches!(
            entry.encoding,
            Encoding::ConstNull | Encoding::Const | Encoding::Dict
        ) {
            col_states[slot].has_non_dict_data_block = true;
        }
        col_states[slot].blocks.push(entry);

        let need_special = subtree_needs_special(children, payload_leaves, narrow_trigram_cols);
        let (child_active, child_owners) = if need_special {
            let mut cur_active: Option<Bitmap> = parent_active.cloned();
            let mut cur_owners: Option<Vec<u32>> = parent_owners.map(|s| s.to_vec());
            for counts_d in &peeled.layer_counts {
                let total_items: usize = counts_d.iter().map(|&c| c as usize).sum();
                if let Some(bm) = cur_active.take() {
                    let mut next_bm = Bitmap::new_ones(total_items);
                    let mut has_zero = false;
                    let mut pos = 0usize;
                    for (r, &cnt) in counts_d.iter().enumerate() {
                        let c = cnt as usize;
                        if !bm.get(r) {
                            for k in 0..c {
                                let _ = next_bm.set(pos + k, false);
                                has_zero = true;
                            }
                        }
                        pos += c;
                    }
                    if has_zero {
                        cur_active = Some(next_bm);
                    }
                }
                if let Some(owners) = cur_owners.take() {
                    let mut next_owners = Vec::with_capacity(total_items);
                    for (r, &cnt) in counts_d.iter().enumerate() {
                        next_owners.resize(next_owners.len() + cnt as usize, owners[r]);
                    }
                    cur_owners = Some(next_owners);
                }
            }
            let next_active = intersect_active_bitmaps(cur_active.as_ref(), elem_nulls.as_ref())?;
            (next_active, cur_owners)
        } else {
            (None, None)
        };

        for sf in children {
            let fidx = sf.field_idx as usize;
            encode_shredded_struct_node(
                sf.phys_col_id as usize,
                &child_cols[fidx],
                &struct_fields[fidx].data_type,
                sf.list_depth,
                &sf.children,
                true,
                struct_fields[fidx].nullable,
                profile,
                is_wide_row,
                zstd_level,
                mb_first_row,
                mb_row_count_u16,
                leaf_dicts,
                leaf_precomputed_rg0,
                payload_leaves,
                narrow_trigram_cols,
                child_active.as_ref(),
                child_owners.as_deref(),
                mb_offset_in_rg,
                mb_len,
                local_buf,
                pidx_to_slot,
                col_states,
                deferred_payload_mbs,
            )?;
        }
        return Ok(());
    }

    if let PhysicalType::Struct(struct_fields) = dt {
        let (struct_nulls, child_cols) = decompose_struct_col(col, struct_fields)?;
        let (enc, null_total_u32) = encode_shredded_struct_header(
            struct_nulls.as_ref(),
            col.len(),
            profile,
            is_varlen_child,
        )?;
        let (lz4_pct_cap, min_savings_pct) =
            adaptive_compression_params(profile, enc.encoding, dt, enc.raw_body.len());
        let entry = enc.write_framed_entry_adaptive(
            mb_first_row,
            mb_row_count_u16,
            0,
            zstd_level,
            lz4_pct_cap,
            min_savings_pct,
            local_buf,
        )?;
        let slot = pidx_to_slot[&pidx];
        col_states[slot].null_count_total = col_states[slot]
            .null_count_total
            .saturating_add(null_total_u32);
        if !matches!(
            entry.encoding,
            Encoding::ConstNull | Encoding::Const | Encoding::Dict
        ) {
            col_states[slot].has_non_dict_data_block = true;
        }
        col_states[slot].blocks.push(entry);

        let child_active = if subtree_needs_special(children, payload_leaves, narrow_trigram_cols) {
            intersect_active_bitmaps(parent_active, struct_nulls.as_ref())?
        } else {
            None
        };

        for sf in children {
            let fidx = sf.field_idx as usize;
            encode_shredded_struct_node(
                sf.phys_col_id as usize,
                &child_cols[fidx],
                &struct_fields[fidx].data_type,
                sf.list_depth,
                &sf.children,
                is_varlen_child,
                struct_fields[fidx].nullable,
                profile,
                is_wide_row,
                zstd_level,
                mb_first_row,
                mb_row_count_u16,
                leaf_dicts,
                leaf_precomputed_rg0,
                payload_leaves,
                narrow_trigram_cols,
                child_active.as_ref(),
                parent_owners,
                mb_offset_in_rg,
                mb_len,
                local_buf,
                pidx_to_slot,
                col_states,
                deferred_payload_mbs,
            )?;
        }
        return Ok(());
    }

    // Leaf node.
    if payload_leaves.contains(&pidx) {
        deferred_payload_mbs.push(DeferredNestedPayloadMb {
            pidx,
            is_varlen_child,
            nullable: node_nullable,
            mb_first_row,
            mb_len,
            col: col.clone(),
            active_mask: parent_active.cloned(),
            item_owners: parent_owners.map(|s| s.to_vec()),
        });
        return Ok(());
    }

    let dict = leaf_dicts.get(&pidx).map(|d| d.as_ref());
    let (enc, null_total_u32) = if is_varlen_child {
        encode_varlen_child_block(col, dt, profile, dict, is_wide_row)?
    } else if let Some((rg0_codes, rg0_nulls)) = leaf_precomputed_rg0.get(&pidx) {
        let mb_nulls_owned;
        let mb_nulls = match rg0_nulls {
            None => None,
            Some(bm) => {
                let mut sub_bm = Bitmap::new_ones(mb_len);
                let mut has_null = false;
                for i in 0..mb_len {
                    if !bm.get(mb_offset_in_rg + i) {
                        let _ = sub_bm.set(i, false);
                        has_null = true;
                    }
                }
                if has_null {
                    mb_nulls_owned = sub_bm;
                    Some(&mb_nulls_owned)
                } else {
                    None
                }
            }
        };
        let enc = encode_dict_codes_precomputed(
            &rg0_codes[mb_offset_in_rg..mb_offset_in_rg + mb_len],
            mb_nulls,
            profile,
            0,
        )?;
        let n = u32::from(enc.null_count);
        (enc, n)
    } else {
        let enc = encode_mini_block_with_locality(col, dt, profile, dict, is_wide_row)?;
        let n = u32::from(enc.null_count);
        (enc, n)
    };

    let slot = pidx_to_slot[&pidx];
    if enc.encoding == Encoding::Dict {
        col_states[slot].used_dict_encoding = true;
    } else if !matches!(enc.encoding, Encoding::ConstNull | Encoding::Const) {
        col_states[slot].has_non_dict_data_block = true;
    }
    col_states[slot].null_count_total = col_states[slot]
        .null_count_total
        .saturating_add(null_total_u32);

    let (lz4_pct_cap, min_savings_pct) =
        adaptive_compression_params(profile, enc.encoding, dt, enc.raw_body.len());
    let entry = enc.write_framed_entry_adaptive(
        mb_first_row,
        mb_row_count_u16,
        0,
        zstd_level,
        lz4_pct_cap,
        min_savings_pct,
        local_buf,
    )?;
    let stored_len = entry.stored_len as usize;
    let is_trigram_eligible = !matches!(
        entry.encoding,
        Encoding::Dict | Encoding::Const | Encoding::ConstNull
    );
    col_states[slot].blocks.push(entry);
    if let Some(tris) = col_states[slot].narrow_trigrams.as_mut() {
        let filter = if is_trigram_eligible {
            let masked = mask_col_with_parent_nulls(col, parent_active)?;
            build_narrow_trigram_for_mb(&masked, stored_len)
        } else {
            None
        };
        tris.push(filter);
    }
    Ok(())
}

fn commit_shredded_struct_result(
    phys_col_meta: &mut [PhysColWriteState],
    phys_blocks: &mut [Vec<BlockEntry>],
    narrow_trigrams: &mut HashMap<usize, Vec<Option<Vec<u8>>>>,
    deferred_nested_payloads: &mut Vec<DeferredNestedPayloadMb>,
    encoded: EncodedShreddedStruct,
    group_base_offset: u64,
    dst_buf: &mut Vec<u8>,
) -> Result<(), FormatError> {
    let col_rel_off = dst_buf.len() as u64;
    let abs_base =
        group_base_offset
            .checked_add(col_rel_off)
            .ok_or(FormatError::BoundsExceeded {
                reason: "shredded struct block offset overflow",
            })?;
    dst_buf.extend_from_slice(&encoded.local_buf);
    for col_res in encoded.cols {
        let pidx = col_res.phys_col_id;
        if col_res.used_dict_encoding {
            phys_col_meta[pidx].used_dict_encoding = true;
        }
        if col_res.has_non_dict_data_block {
            phys_col_meta[pidx].has_non_dict_data_block = true;
        }
        phys_col_meta[pidx].null_count_total = phys_col_meta[pidx]
            .null_count_total
            .saturating_add(col_res.null_count_total);
        if let Some(tris) = col_res.narrow_trigrams
            && !tris.is_empty()
            && let Some(dst) = narrow_trigrams.get_mut(&pidx)
        {
            dst.extend(tris);
        }
        for mut blk in col_res.blocks {
            let is_inline_zero = matches!(blk.encoding, Encoding::ConstNull | Encoding::Const)
                || (blk.encoding == Encoding::StructEncoded
                    && blk.stored_len == 0
                    && blk.raw_len == 0);
            if !is_inline_zero {
                blk.offset =
                    blk.offset
                        .checked_add(abs_base)
                        .ok_or(FormatError::BoundsExceeded {
                            reason: "block offset overflow",
                        })?;
            }
            phys_blocks[pidx].push(blk);
        }
    }
    deferred_nested_payloads.extend(encoded.deferred_payload_mbs);
    Ok(())
}

impl<'a, W: Write, PW: Write> CetraWriter<'a, W, PW> {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn encode_deferred_nested_payloads(
        &mut self,
        deferred_mbs: Vec<DeferredNestedPayloadMb>,
        wide_offset: u64,
        preferred_codec: Codec,
        zstd_level: i32,
        mut prechunked: Option<PrechunkedRefs<'_>>,
        wide_buf: &mut Vec<u8>,
        l0_local: &mut LocalL0PayloadBuilder,
        rg_pack_mask: &mut u64,
    ) -> Result<(), FormatError> {
        let mut by_pidx: std::collections::BTreeMap<usize, Vec<DeferredNestedPayloadMb>> =
            std::collections::BTreeMap::new();
        for mb in deferred_mbs {
            by_pidx.entry(mb.pidx).or_default().push(mb);
        }

        for (pidx, mut mbs) in by_pidx {
            mbs.sort_by_key(|m| m.mb_first_row);
            let mut prechunked_cursor = 0usize;
            let is_binary = self.phys_col_types[pidx] == PhysicalType::Binary;

            for mb in mbs {
                let item_count = mb.col.len();
                let item_count_u32 =
                    u32::try_from(item_count).map_err(|_| FormatError::BoundsExceeded {
                        reason: "varlen nested payload item_count exceeds u32::MAX",
                    })?;
                let mb_row_count_u16 = mb.mb_len as u16;

                // Fast streaming path for unmasked L0Fast / packless writes (without prechunked).
                if prechunked.is_none()
                    && (self.options.profile == WriteProfile::L0Fast || self.pack_builder.is_none())
                    && mb.active_mask.is_none()
                {
                    if let DecodedColumn::Const { value, .. } = &mb.col
                        && value.is_null()
                    {
                        self.phys_col_meta[pidx].null_count_total = self.phys_col_meta[pidx]
                            .null_count_total
                            .saturating_add(item_count_u32);
                        let blk_null_count = if mb.is_varlen_child {
                            0
                        } else {
                            u16::try_from(mb.mb_len).unwrap_or(u16::MAX)
                        };
                        let block_flags = if item_count > 0 {
                            BLOCK_FLAG_ALL_NULL | BLOCK_FLAG_HAS_NULLS
                        } else {
                            BLOCK_FLAG_ALL_NULL
                        };
                        self.phys_blocks[pidx].push(BlockEntry {
                            first_row: mb.mb_first_row,
                            row_count: mb_row_count_u16,
                            null_count: blk_null_count,
                            offset: 0,
                            stored_len: 0,
                            raw_len: 0,
                            encoding: Encoding::ConstNull,
                            codec: Codec::None,
                            block_flags,
                            min_inline_len: 0,
                            max_inline_len: 0,
                            ext_flags: 0,
                            reserved: [0; 2],
                            min_inline: [0; 16],
                            max_inline: [0; 16],
                        });
                        if let Some(tris) = self.narrow_trigrams.get_mut(&pidx) {
                            tris.push(None);
                        }
                        continue;
                    }

                    let fc = as_flat_cow(&mb.col)?;
                    let (offsets, all_bytes): (&[u32], &[u8]) = match fc.data() {
                        DecodedFlat::Utf8(u) => (u.offsets(), u.bytes().as_bytes()),
                        DecodedFlat::Utf8Raw(u) => (u.offsets(), u.bytes()),
                        DecodedFlat::Binary(b) => (b.offsets(), b.bytes()),
                        _ => {
                            return Err(FormatError::SchemaMismatch {
                                reason: "ExternalPayload column must be PhysicalType::Utf8 or PhysicalType::Binary",
                            });
                        }
                    };
                    let mut raw_body = if mb.is_varlen_child {
                        vec![0u8; 8]
                    } else {
                        Vec::new()
                    };
                    let null_count_u32 = encode_payload_refs_l0_from_bytes(
                        offsets,
                        all_bytes,
                        fc.nulls(),
                        0,
                        item_count,
                        INLINE_PAYLOAD_THRESHOLD,
                        L0_LOCAL_PACK_IDX,
                        |bytes, cids| {
                            if is_binary {
                                l0_local.add_blob_into(bytes, cids)
                            } else {
                                for slice in bytes.chunks(MAX_FRAME_RAW_BYTES) {
                                    cids.push(l0_local.add_chunk(slice)?);
                                }
                                Ok(())
                            }
                        },
                        &mut raw_body,
                    )?;
                    self.phys_col_meta[pidx].null_count_total = self.phys_col_meta[pidx]
                        .null_count_total
                        .saturating_add(null_count_u32);
                    if item_count == 0 || null_count_u32 as usize == item_count {
                        let blk_null_count = if mb.is_varlen_child {
                            0
                        } else {
                            u16::try_from(null_count_u32).unwrap_or(u16::MAX)
                        };
                        let block_flags = if null_count_u32 > 0 {
                            BLOCK_FLAG_ALL_NULL | BLOCK_FLAG_HAS_NULLS
                        } else {
                            BLOCK_FLAG_ALL_NULL
                        };
                        self.phys_blocks[pidx].push(BlockEntry {
                            first_row: mb.mb_first_row,
                            row_count: mb_row_count_u16,
                            null_count: blk_null_count,
                            offset: 0,
                            stored_len: 0,
                            raw_len: 0,
                            encoding: Encoding::ConstNull,
                            codec: Codec::None,
                            block_flags,
                            min_inline_len: 0,
                            max_inline_len: 0,
                            ext_flags: 0,
                            reserved: [0; 2],
                            min_inline: [0; 16],
                            max_inline: [0; 16],
                        });
                        if let Some(tris) = self.narrow_trigrams.get_mut(&pidx) {
                            tris.push(None);
                        }
                    } else {
                        if mb.is_varlen_child {
                            raw_body[0..4].copy_from_slice(&item_count_u32.to_le_bytes());
                            raw_body[4..8].copy_from_slice(&null_count_u32.to_le_bytes());
                        }
                        let block_codec = payload_refs_block_codec(preferred_codec);
                        let blk_off = wide_offset + wide_buf.len() as u64;
                        let info = write_framed_block(
                            Encoding::PayloadRefs,
                            &raw_body,
                            block_codec,
                            zstd_level,
                            wide_buf,
                        )?;
                        let blk_null_count = if mb.is_varlen_child {
                            0
                        } else {
                            u16::try_from(null_count_u32).unwrap_or(u16::MAX)
                        };
                        let block_flags = if null_count_u32 > 0 {
                            BLOCK_FLAG_HAS_NULLS
                        } else {
                            0
                        };
                        self.phys_blocks[pidx].push(BlockEntry {
                            first_row: mb.mb_first_row,
                            row_count: mb_row_count_u16,
                            null_count: blk_null_count,
                            offset: blk_off,
                            stored_len: info.stored_len,
                            raw_len: info.raw_len,
                            encoding: Encoding::PayloadRefs,
                            codec: info.codec,
                            block_flags,
                            min_inline_len: 0,
                            max_inline_len: 0,
                            ext_flags: 0,
                            reserved: [0; 2],
                            min_inline: [0; 16],
                            max_inline: [0; 16],
                        });
                        self.phys_col_meta[pidx].has_non_dict_data_block = true;
                        if let Some(tris) = self.narrow_trigrams.get_mut(&pidx) {
                            tris.push(None);
                        }
                    }
                    continue;
                }

                let ref_rows = if let Some((ref_map, ref mut local_source)) = prechunked {
                    if let Some(rows) = ref_map.get(&pidx) {
                        let end = prechunked_cursor.checked_add(item_count).ok_or(
                            FormatError::BoundsExceeded {
                                reason: "prechunked nested ref slice overflow",
                            },
                        )?;
                        if end > rows.len() {
                            return Err(FormatError::Corrupt {
                                reason: "prechunked nested payload ref rows shorter than expected",
                            });
                        }
                        let slice = &rows[prechunked_cursor..end];
                        prechunked_cursor = end;
                        let mut remapped = Vec::with_capacity(slice.len());
                        for row in slice {
                            match row {
                                PayloadRefRow::Null => remapped.push(PayloadRefRow::Null),
                                PayloadRefRow::Inline(b) => {
                                    remapped.push(PayloadRefRow::Inline(b.clone()));
                                }
                                PayloadRefRow::Chunks(refs) => {
                                    let mut out_refs = Vec::with_capacity(refs.len());
                                    for &(pack_idx, cid) in refs {
                                        if pack_idx == L0_LOCAL_PACK_IDX {
                                            let l0_src = local_source.as_deref_mut().ok_or(
                                                FormatError::Corrupt {
                                                    reason: "missing L0 local chunk during rewrite",
                                                },
                                            )?;
                                            let bytes = l0_src.read_chunk(cid)?;
                                            if is_binary {
                                                let new_cids = l0_local.add_blob(bytes)?;
                                                for new_cid in new_cids {
                                                    out_refs.push((L0_LOCAL_PACK_IDX, new_cid));
                                                }
                                            } else {
                                                let new_cid = l0_local.add_chunk(bytes)?;
                                                out_refs.push((L0_LOCAL_PACK_IDX, new_cid));
                                            }
                                        } else {
                                            self.uses_external_pack = true;
                                            out_refs.push((pack_idx, cid));
                                        }
                                    }
                                    remapped.push(PayloadRefRow::Chunks(out_refs));
                                }
                            }
                        }
                        remapped
                    } else {
                        vec![PayloadRefRow::Null; item_count]
                    }
                } else if mb
                    .active_mask
                    .as_ref()
                    .is_some_and(|am| am.count_ones() == 0)
                    && mb.nullable
                {
                    vec![PayloadRefRow::Null; item_count]
                } else {
                    let fc = as_flat_cow(&mb.col)?;
                    self.build_payload_ref_rows_masked(
                        pidx,
                        &fc,
                        0,
                        item_count,
                        mb.active_mask.as_ref(),
                        mb.nullable,
                        l0_local,
                    )?
                };

                *rg_pack_mask |= pack_mask_for_rows(&ref_rows);
                if self.options.profile == WriteProfile::L1Compact {
                    if let Some(owners) = &mb.item_owners {
                        let mut cur_row: Option<u32> = None;
                        let mut seen_for_row: HashSet<(u16, u32)> = HashSet::new();
                        let mut dst: Option<&mut Vec<(u16, u32, u32)>> = None;
                        for (item_idx, row) in ref_rows.iter().enumerate() {
                            if let PayloadRefRow::Chunks(refs) = row {
                                let owner = owners[item_idx];
                                if cur_row != Some(owner) {
                                    cur_row = Some(owner);
                                    seen_for_row.clear();
                                }
                                for &(pack_idx, cid) in refs {
                                    if pack_idx != L0_LOCAL_PACK_IDX
                                        && seen_for_row.insert((pack_idx, cid))
                                    {
                                        if dst.is_none() {
                                            dst = Some(self.cr01_entries.entry(pidx).or_default());
                                        }
                                        if let Some(vec) = dst.as_deref_mut() {
                                            vec.push((pack_idx, cid, owner));
                                        }
                                    }
                                }
                            }
                        }
                    } else {
                        record_cr01_rows(&mut self.cr01_entries, pidx, mb.mb_first_row, &ref_rows);
                    }
                }

                let null_count_usize = ref_rows
                    .iter()
                    .filter(|r| matches!(r, PayloadRefRow::Null))
                    .count();
                let null_count_u32 =
                    u32::try_from(null_count_usize).map_err(|_| FormatError::BoundsExceeded {
                        reason: "nested payload null_count exceeds u32::MAX",
                    })?;
                self.phys_col_meta[pidx].null_count_total = self.phys_col_meta[pidx]
                    .null_count_total
                    .saturating_add(null_count_u32);

                if item_count == 0 || null_count_usize == item_count {
                    let blk_null_count = if mb.is_varlen_child {
                        0
                    } else {
                        u16::try_from(null_count_u32).unwrap_or(u16::MAX)
                    };
                    let block_flags = if null_count_usize > 0 {
                        BLOCK_FLAG_ALL_NULL | BLOCK_FLAG_HAS_NULLS
                    } else {
                        BLOCK_FLAG_ALL_NULL
                    };
                    self.phys_blocks[pidx].push(BlockEntry {
                        first_row: mb.mb_first_row,
                        row_count: mb_row_count_u16,
                        null_count: blk_null_count,
                        offset: 0,
                        stored_len: 0,
                        raw_len: 0,
                        encoding: Encoding::ConstNull,
                        codec: Codec::None,
                        block_flags,
                        min_inline_len: 0,
                        max_inline_len: 0,
                        ext_flags: 0,
                        reserved: [0; 2],
                        min_inline: [0; 16],
                        max_inline: [0; 16],
                    });
                    if let Some(tris) = self.narrow_trigrams.get_mut(&pidx) {
                        tris.push(None);
                    }
                } else {
                    let mut encoded = if self.options.profile == WriteProfile::L0Fast {
                        let mut raw_body = Vec::new();
                        encode_payload_refs_l0_direct(&ref_rows, &mut raw_body)?;
                        EncodedPayloadRefs::Raw(raw_body)
                    } else {
                        encode_payload_refs_adaptive(
                            &ref_rows,
                            self.options.profile,
                            !mb.is_varlen_child,
                        )?
                    };
                    let unprefixed_trigram_len = encoded_payload_refs_trigram_len(&encoded);
                    if mb.is_varlen_child {
                        let mut hdr = Vec::with_capacity(8 + unprefixed_trigram_len);
                        hdr.extend_from_slice(&item_count_u32.to_le_bytes());
                        hdr.extend_from_slice(&null_count_u32.to_le_bytes());
                        match &mut encoded {
                            EncodedPayloadRefs::Raw(b) | EncodedPayloadRefs::Subchunked(b) => {
                                hdr.append(b);
                                *b = hdr;
                            }
                            EncodedPayloadRefs::SplitInline { .. } => {
                                return Err(FormatError::Corrupt {
                                    reason: "varlen PayloadRefs cannot use SplitInline",
                                });
                            }
                        }
                    }
                    let blk_off = wide_offset + wide_buf.len() as u64;
                    let info = write_encoded_payload_refs_block(
                        &encoded,
                        preferred_codec,
                        zstd_level,
                        wide_buf,
                    )?;
                    let blk_null_count = if mb.is_varlen_child {
                        0
                    } else {
                        u16::try_from(null_count_u32).unwrap_or(u16::MAX)
                    };
                    let block_flags = if null_count_usize > 0 {
                        BLOCK_FLAG_HAS_NULLS
                    } else {
                        0
                    } | if payload_ref_rows_all_external_or_null(&ref_rows) {
                        BLOCK_FLAG_NO_INLINE_PAYLOADS
                    } else {
                        0
                    };
                    let min_inline = if mb.is_varlen_child {
                        [0u8; 16]
                    } else {
                        split_inline_min_inline(&encoded)
                    };
                    self.phys_blocks[pidx].push(BlockEntry {
                        first_row: mb.mb_first_row,
                        row_count: mb_row_count_u16,
                        null_count: blk_null_count,
                        offset: blk_off,
                        stored_len: info.stored_len,
                        raw_len: info.raw_len,
                        encoding: Encoding::PayloadRefs,
                        codec: info.codec,
                        block_flags,
                        min_inline_len: 0,
                        max_inline_len: 0,
                        ext_flags: 0,
                        reserved: [0; 2],
                        min_inline,
                        max_inline: [0; 16],
                    });
                    self.phys_col_meta[pidx].has_non_dict_data_block = true;
                    if let Some(tris) = self.narrow_trigrams.get_mut(&pidx) {
                        let filter = if self.options.profile != WriteProfile::L0Fast
                            && (self.pack_builder.is_some() || prechunked.is_some())
                        {
                            build_payload_inline_trigram_for_mb(&ref_rows, unprefixed_trigram_len)
                        } else {
                            None
                        };
                        tris.push(filter);
                    }
                }
            }
            if let Some((ref_map, _)) = prechunked
                && let Some(rows) = ref_map.get(&pidx)
                && prechunked_cursor != rows.len()
            {
                return Err(FormatError::Corrupt {
                    reason: "prechunked nested payload ref row count mismatch",
                });
            }
        }
        Ok(())
    }
}

/// Encodes and frames one shredded map sub-column mini-block into `out`,
/// returning its `BlockEntry` with `offset` relative to the start of `out`.
fn encode_and_frame_shredded_subcol_block(
    sub: &crate::codec::nested::ShreddedSubCol,
    profile: WriteProfile,
    zstd_level: i32,
    mb_first_row: u32,
    mb_len: usize,
    out: &mut Vec<u8>,
) -> Result<BlockEntry, FormatError> {
    let (sub_codec, sub_raw) = encode_shredded_subcol_with_codec(sub, profile)?;
    let blk_off = out.len() as u64;
    let info = if profile == WriteProfile::L1Compact && sub_codec == Codec::Zstd {
        write_framed_block_adaptive(
            Encoding::ShreddedMap,
            &sub_raw,
            sub_codec,
            zstd_level,
            114,
            0,
            out,
        )?
    } else {
        write_framed_block(Encoding::ShreddedMap, &sub_raw, sub_codec, zstd_level, out)?
    };
    let absent_count =
        u16::try_from(mb_len.saturating_sub(sub.in_map.count_ones())).unwrap_or(u16::MAX);
    Ok(BlockEntry {
        first_row: mb_first_row,
        row_count: mb_len as u16,
        null_count: absent_count,
        offset: blk_off,
        stored_len: info.stored_len,
        raw_len: info.raw_len,
        encoding: Encoding::ShreddedMap,
        codec: info.codec,
        block_flags: 0,
        min_inline_len: 0,
        max_inline_len: 0,
        ext_flags: 0,
        reserved: [0; 2],
        min_inline: [0; 16],
        max_inline: [0; 16],
    })
}

#[allow(clippy::too_many_arguments)]
fn encode_shredded_map_to_local(
    sm: &ShreddedMapDir,
    is_hot: bool,
    col: &DecodedColumn,
    base_row_off: usize,
    rg_rows: usize,
    first_row_u32: u32,
    mb_size: usize,
    profile: WriteProfile,
    zstd_level: i32,
) -> Result<EncodedShreddedMap, FormatError> {
    let logical_col = sm.logical_col_idx as usize;
    let promoted_keys: Vec<String> = sm.keys.iter().map(|k| k.key.clone()).collect();
    let sub_col_indices: Vec<usize> = sm.keys.iter().map(|k| k.sub_col_idx as usize).collect();

    let mut per_key_bufs: Vec<Vec<u8>> = vec![Vec::new(); sub_col_indices.len()];
    let mut sub_blocks = vec![Vec::new(); sub_col_indices.len()];
    let mut residual_counts = vec![0u32; sub_col_indices.len()];
    let mut res_null_count_total = 0u32;
    let mut local_wide_buf = Vec::new();
    let mut residual_blocks = Vec::new();

    let mut row_off = 0usize;
    while row_off < rg_rows {
        let mb_len = (rg_rows - row_off).min(mb_size);
        let mb_first_row = first_row_u32 + row_off as u32;
        let abs_off = base_row_off + row_off;
        let sliced_owned;
        let sliced = if abs_off == 0 && mb_len == col.len() {
            col
        } else {
            sliced_owned = col.slice(abs_off, mb_len)?;
            &sliced_owned
        };
        let flat = as_flat_cow(sliced)?;
        let shredded = shred_map(&flat, &promoted_keys)?;

        for k_idx in 0..sub_col_indices.len() {
            residual_counts[k_idx] =
                residual_counts[k_idx].saturating_add(shredded.residual_counts[k_idx]);
            let entry = encode_and_frame_shredded_subcol_block(
                &shredded.sub_cols[k_idx],
                profile,
                zstd_level,
                mb_first_row,
                mb_len,
                &mut per_key_bufs[k_idx],
            )?;
            sub_blocks[k_idx].push(entry);
        }

        let res_enc = crate::codec::encode_shredded_residual_block(&shredded.residual, profile)?;
        res_null_count_total = res_null_count_total.saturating_add(u32::from(res_enc.null_count));
        let res_lz4_cap =
            if profile == WriteProfile::L1Compact && res_enc.raw_body.len() >= 8 * 1024 {
                108
            } else {
                0
            };
        let res_entry = res_enc.write_framed_entry_adaptive(
            mb_first_row,
            mb_len as u16,
            0,
            zstd_level,
            res_lz4_cap,
            0,
            &mut local_wide_buf,
        )?;
        residual_blocks.push(res_entry);

        row_off += mb_len;
    }

    // Emit all mini-blocks of each shredded sub-column contiguously per key.
    let total_len: usize = per_key_bufs.iter().map(Vec::len).sum();
    let mut local_core_buf = Vec::with_capacity(total_len);
    for (k_idx, key_buf) in per_key_bufs.into_iter().enumerate() {
        let key_base = local_core_buf.len() as u64;
        for blk in &mut sub_blocks[k_idx] {
            if !matches!(blk.encoding, Encoding::ConstNull | Encoding::Const) {
                blk.offset =
                    blk.offset
                        .checked_add(key_base)
                        .ok_or(FormatError::BoundsExceeded {
                            reason: "shredded map sub-column offset overflow",
                        })?;
            }
        }
        local_core_buf.extend_from_slice(&key_buf);
    }

    Ok(EncodedShreddedMap {
        logical_col,
        is_hot,
        local_core_buf,
        sub_col_indices,
        sub_blocks,
        residual_counts,
        res_null_count_total,
        local_wide_buf,
        residual_blocks,
    })
}

#[inline]
fn payload_refs_block_codec(preferred_codec: Codec) -> Codec {
    if preferred_codec == Codec::None {
        Codec::None
    } else {
        Codec::Lz4
    }
}

fn collect_column_bloom_hashes(col: &DecodedColumn, out: &mut Vec<u64>) -> Result<(), FormatError> {
    let n = col.len();
    if n == 0 {
        return Ok(());
    }
    match col {
        DecodedColumn::Const { value, .. } => {
            if let Some(h) = scalar_bloom_hash(value) {
                out.push(h);
            }
        }
        DecodedColumn::Dict(d) => {
            let flat_vals = d.values();
            let mut seen = vec![false; flat_vals.len()];
            for (r, &c) in d.codes().iter().enumerate() {
                if !d.is_null(r)
                    && let Some(slot) = seen.get_mut(c as usize)
                    && !*slot
                {
                    *slot = true;
                    if let Some(h) = flat_row_bloom_hash(flat_vals, c as usize) {
                        out.push(h);
                    }
                }
            }
        }
        DecodedColumn::Rle(r) => {
            for run_idx in 0..r.values().len() {
                if let Some(h) = flat_row_bloom_hash(r.values(), run_idx) {
                    out.push(h);
                }
            }
        }
        DecodedColumn::Flat(f) => {
            let mut prev_h: Option<u64> = None;
            for row in 0..n {
                if let Some(h) = flat_row_bloom_hash(f, row)
                    && Some(h) != prev_h
                {
                    out.push(h);
                    prev_h = Some(h);
                }
            }
        }
    }
    Ok(())
}

#[inline]
fn is_fixed_width_plain_type(dt: &PhysicalType) -> bool {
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
    )
}

fn scalar_bloom_hash(val: &ScalarValue) -> Option<u64> {
    match val {
        ScalarValue::Null(_) => None,
        ScalarValue::FixedSizeBinary(b) => Some(cetra_bloom_hash(b)),
        ScalarValue::Utf8(s) => Some(cetra_bloom_hash(s.as_bytes())),
        ScalarValue::Binary(b) => Some(cetra_bloom_hash(b)),
        ScalarValue::Int8(v) => Some(cetra_bloom_hash(&[*v as u8])),
        ScalarValue::Int16(v) => Some(cetra_bloom_hash(&v.to_le_bytes())),
        ScalarValue::Int32(v) | ScalarValue::Date32(v) | ScalarValue::Time32 { value: v, .. } => {
            Some(cetra_bloom_hash(&v.to_le_bytes()))
        }
        ScalarValue::Int64(v)
        | ScalarValue::Date64(v)
        | ScalarValue::Time64 { value: v, .. }
        | ScalarValue::Timestamp { value: v, .. }
        | ScalarValue::Duration { value: v, .. } => Some(cetra_bloom_hash(&v.to_le_bytes())),
        ScalarValue::UInt8(v) => Some(cetra_bloom_hash(&[*v])),
        ScalarValue::UInt16(v) => Some(cetra_bloom_hash(&v.to_le_bytes())),
        ScalarValue::UInt32(v) => Some(cetra_bloom_hash(&v.to_le_bytes())),
        ScalarValue::UInt64(v) => Some(cetra_bloom_hash(&v.to_le_bytes())),
        ScalarValue::Decimal128 { value: v, .. } => Some(cetra_bloom_hash(&v.to_le_bytes())),
        _ => None,
    }
}

fn insert_bloom_le_slice<const N: usize>(
    start: usize,
    end: usize,
    nulls: Option<&Bitmap>,
    sbbf: &mut Sbbf,
    bytes_at: impl Fn(usize) -> [u8; N],
) -> bool {
    match nulls {
        None => {
            for i in start..end {
                sbbf.insert_hash(cetra_bloom_hash(&bytes_at(i)));
            }
            true
        }
        Some(bm) => {
            let mut had = false;
            for i in start..end {
                if bm.get(i) {
                    sbbf.insert_hash(cetra_bloom_hash(&bytes_at(i)));
                    had = true;
                }
            }
            had
        }
    }
}

fn insert_flat_bloom_range(
    flat: &DecodedFlatColumn,
    start: usize,
    end: usize,
    sbbf: &mut Sbbf,
) -> bool {
    if start >= end {
        return false;
    }
    let nulls = flat.nulls();
    match flat.data() {
        DecodedFlat::FixedSizeBinary(v) => {
            let w = v.width() as usize;
            let bytes = v.bytes();
            match nulls {
                None => {
                    for r in start..end {
                        let off = r * w;
                        sbbf.insert_hash(cetra_bloom_hash(&bytes[off..off + w]));
                    }
                    true
                }
                Some(bm) => {
                    let mut had = false;
                    for r in start..end {
                        if bm.get(r) {
                            let off = r * w;
                            sbbf.insert_hash(cetra_bloom_hash(&bytes[off..off + w]));
                            had = true;
                        }
                    }
                    had
                }
            }
        }
        DecodedFlat::Utf8(_) | DecodedFlat::Utf8Raw(_) => {
            let Some((offs, bytes)) = flat.data().as_utf8_raw_parts() else {
                unreachable!("Utf8 | Utf8Raw always yields raw parts");
            };
            match nulls {
                None => {
                    for r in start..end {
                        let s = offs[r] as usize;
                        let e = offs[r + 1] as usize;
                        sbbf.insert_hash(cetra_bloom_hash(&bytes[s..e]));
                    }
                    true
                }
                Some(bm) => {
                    let mut had = false;
                    for r in start..end {
                        if bm.get(r) {
                            let s = offs[r] as usize;
                            let e = offs[r + 1] as usize;
                            sbbf.insert_hash(cetra_bloom_hash(&bytes[s..e]));
                            had = true;
                        }
                    }
                    had
                }
            }
        }
        DecodedFlat::Binary(b) => {
            let offs = b.offsets();
            let bytes = b.bytes();
            match nulls {
                None => {
                    for r in start..end {
                        let s = offs[r] as usize;
                        let e = offs[r + 1] as usize;
                        sbbf.insert_hash(cetra_bloom_hash(&bytes[s..e]));
                    }
                    true
                }
                Some(bm) => {
                    let mut had = false;
                    for r in start..end {
                        if bm.get(r) {
                            let s = offs[r] as usize;
                            let e = offs[r + 1] as usize;
                            sbbf.insert_hash(cetra_bloom_hash(&bytes[s..e]));
                            had = true;
                        }
                    }
                    had
                }
            }
        }
        DecodedFlat::Int8(v) => insert_bloom_le_slice(start, end, nulls, sbbf, |i| [v[i] as u8]),
        DecodedFlat::UInt8(v) => insert_bloom_le_slice(start, end, nulls, sbbf, |i| [v[i]]),
        DecodedFlat::Int16(v) => {
            insert_bloom_le_slice(start, end, nulls, sbbf, |i| v[i].to_le_bytes())
        }
        DecodedFlat::UInt16(v) => {
            insert_bloom_le_slice(start, end, nulls, sbbf, |i| v[i].to_le_bytes())
        }
        DecodedFlat::Int32(v) | DecodedFlat::Date32(v) | DecodedFlat::Time32 { values: v, .. } => {
            insert_bloom_le_slice(start, end, nulls, sbbf, |i| v[i].to_le_bytes())
        }
        DecodedFlat::UInt32(v) => {
            insert_bloom_le_slice(start, end, nulls, sbbf, |i| v[i].to_le_bytes())
        }
        DecodedFlat::Int64(v)
        | DecodedFlat::Date64(v)
        | DecodedFlat::Time64 { values: v, .. }
        | DecodedFlat::Timestamp { values: v, .. }
        | DecodedFlat::Duration { values: v, .. } => {
            insert_bloom_le_slice(start, end, nulls, sbbf, |i| v[i].to_le_bytes())
        }
        DecodedFlat::UInt64(v) => {
            insert_bloom_le_slice(start, end, nulls, sbbf, |i| v[i].to_le_bytes())
        }
        DecodedFlat::Decimal128 { values, .. } => {
            insert_bloom_le_slice(start, end, nulls, sbbf, |i| values[i].to_le_bytes())
        }
        _ => false,
    }
}

fn flat_row_bloom_hash(flat: &DecodedFlatColumn, row: usize) -> Option<u64> {
    if flat.is_null(row) {
        return None;
    }
    match flat.data() {
        DecodedFlat::FixedSizeBinary(v) => v.get(row).map(cetra_bloom_hash),
        DecodedFlat::Utf8(_) | DecodedFlat::Utf8Raw(_) => flat
            .data()
            .as_utf8_raw_parts()
            .and_then(|(offs, bytes)| crate::codec::utf8_bytes_at(offs, bytes, row))
            .map(cetra_bloom_hash),
        DecodedFlat::Binary(b) => b.get(row).map(cetra_bloom_hash),
        DecodedFlat::Int8(v) => Some(cetra_bloom_hash(&[v[row] as u8])),
        DecodedFlat::UInt8(v) => Some(cetra_bloom_hash(&[v[row]])),
        DecodedFlat::Int16(v) => Some(cetra_bloom_hash(&v[row].to_le_bytes())),
        DecodedFlat::UInt16(v) => Some(cetra_bloom_hash(&v[row].to_le_bytes())),
        DecodedFlat::Int32(v) | DecodedFlat::Date32(v) | DecodedFlat::Time32 { values: v, .. } => {
            Some(cetra_bloom_hash(&v[row].to_le_bytes()))
        }
        DecodedFlat::UInt32(v) => Some(cetra_bloom_hash(&v[row].to_le_bytes())),
        DecodedFlat::Int64(v)
        | DecodedFlat::Date64(v)
        | DecodedFlat::Time64 { values: v, .. }
        | DecodedFlat::Timestamp { values: v, .. }
        | DecodedFlat::Duration { values: v, .. } => Some(cetra_bloom_hash(&v[row].to_le_bytes())),
        DecodedFlat::UInt64(v) => Some(cetra_bloom_hash(&v[row].to_le_bytes())),
        DecodedFlat::Decimal128 { values, .. } => {
            Some(cetra_bloom_hash(&values[row].to_le_bytes()))
        }
        _ => None,
    }
}

/// Hard cap for `NT01` narrow string trigram blooms (`16 KiB`).
const MAX_NARROW_TRIGRAM_BLOOM_BYTES: usize = 16_384;

fn build_narrow_trigram_for_mb(col: &DecodedColumn, stored_len: usize) -> Option<Vec<u8>> {
    if stored_len < MIN_NARROW_TRIGRAM_STORED_BYTES || col.is_empty() {
        return None;
    }
    let flat = as_flat_cow(col).ok()?;
    let (offs, all_bytes) = flat.data().as_utf8_raw_parts()?;

    let max_bytes = (stored_len / 10).min(MAX_NARROW_TRIGRAM_BLOOM_BYTES);
    if max_bytes < MIN_TRIGRAM_BLOOM_BYTES {
        return None;
    }
    let cap_pow2 = 1usize << (usize::BITS as usize - 1 - max_bytes.leading_zeros() as usize);

    let mut bloom = TrigramBloom::new(cap_pow2);
    let mut any_trigram = false;
    let nulls = flat.nulls();
    for r in 0..flat.len() {
        if nulls.is_none_or(|bm| bm.get(r))
            && let Some(b) = crate::codec::utf8_bytes_at(offs, all_bytes, r)
            && b.len() >= 3
        {
            any_trigram = true;
            bloom.insert_bytes_ilike_folded(b);
        }
    }
    if !any_trigram {
        return None;
    }

    while bloom.as_bytes().len() > MIN_TRIGRAM_BLOOM_BYTES && bloom.bit_density() < 0.25 {
        bloom = bloom.fold_half();
    }
    if bloom.bit_density() > MAX_NARROW_TRIGRAM_DENSITY {
        return None;
    }
    Some(bloom.as_bytes().to_vec())
}

fn split_inline_min_inline(encoded: &EncodedPayloadRefs) -> [u8; 16] {
    let mut min_inline = [0u8; 16];
    if let EncodedPayloadRefs::SplitInline {
        inline_prefix_len, ..
    } = encoded
    {
        min_inline[0..4].copy_from_slice(&inline_prefix_len.to_le_bytes());
    }
    min_inline
}

pub(super) fn encoded_payload_refs_trigram_len(encoded: &EncodedPayloadRefs) -> usize {
    match encoded {
        EncodedPayloadRefs::Raw(b) | EncodedPayloadRefs::Subchunked(b) => b.len(),
        EncodedPayloadRefs::SplitInline {
            uncompressed_len, ..
        } => *uncompressed_len,
    }
}

fn write_encoded_payload_refs_block(
    encoded: &EncodedPayloadRefs,
    preferred_codec: Codec,
    zstd_level: i32,
    out: &mut Vec<u8>,
) -> Result<FramedWriteInfo, FormatError> {
    match encoded {
        EncodedPayloadRefs::Subchunked(raw) | EncodedPayloadRefs::SplitInline { body: raw, .. } => {
            write_framed_block(Encoding::PayloadRefs, raw, Codec::None, zstd_level, out)
        }
        EncodedPayloadRefs::Raw(raw) => {
            let block_codec = payload_refs_block_codec(preferred_codec);
            write_framed_block(Encoding::PayloadRefs, raw, block_codec, zstd_level, out)
        }
    }
}

pub(super) fn build_payload_inline_trigram_for_mb(
    refs: &[PayloadRefRow],
    raw_body_len: usize,
) -> Option<Vec<u8>> {
    if raw_body_len < 512 {
        return None;
    }
    let max_bytes = (raw_body_len / 10).clamp(MIN_TRIGRAM_BLOOM_BYTES, MAX_TRIGRAM_BLOOM_BYTES);
    let cap_pow2 = 1usize << (usize::BITS as usize - 1 - max_bytes.leading_zeros() as usize);

    let mut bloom = TrigramBloom::new(cap_pow2);
    let mut any_inline_trigram = false;
    for row in refs {
        if let PayloadRefRow::Inline(bytes) = row
            && bytes.len() >= 3
        {
            any_inline_trigram = true;
            bloom.insert_bytes_ilike_folded(bytes);
        }
    }
    if !any_inline_trigram {
        return Some(
            TrigramBloom::new(MIN_TRIGRAM_BLOOM_BYTES)
                .as_bytes()
                .to_vec(),
        );
    }

    while bloom.as_bytes().len() > MIN_TRIGRAM_BLOOM_BYTES && bloom.bit_density() < 0.25 {
        bloom = bloom.fold_half();
    }
    if bloom.bit_density() > MAX_PAYLOAD_INLINE_TRIGRAM_DENSITY {
        return None;
    }
    Some(bloom.as_bytes().to_vec())
}

#[cfg(test)]
mod tests {
    use super::build_payload_inline_trigram_for_mb;
    use crate::payload::PayloadRefRow;

    #[test]
    fn payload_inline_trigram_high_diversity_mb_emits_32k_bloom() {
        // Generate >= 320 KiB of diverse inline UTF-8 payloads (~80k distinct trigrams) so the
        // old 8 KiB cap would saturate (> 0.72 density) and drop the bloom, while the 32 KiB
        // MAX_TRIGRAM_BLOOM_BYTES cap emits a 16 KiB or 32 KiB inline trigram bloom.
        const ALPHABET: &[u8] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz_-";
        let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut next_u64 = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };

        let mut refs = Vec::with_capacity(2_048);
        let mut raw_body_len = 0usize;
        for i in 0..2_048usize {
            let mut token = [0u8; 48];
            for slot in &mut token {
                let idx = (next_u64() as usize) % ALPHABET.len();
                *slot = ALPHABET[idx];
            }
            let tok = std::str::from_utf8(&token).unwrap();
            let s = format!(
                "{{\"id\":{i:04},\"nonce\":\"{tok}\",\"payload\":\"shared_template_padding_for_inline_bloom_size_0123456789abcdef0123456789abcdef\"}}"
            );
            raw_body_len += s.len();
            refs.push(PayloadRefRow::Inline(s.into_bytes()));
        }
        assert!(raw_body_len >= 320 * 1024);

        let bloom = build_payload_inline_trigram_for_mb(&refs, raw_body_len)
            .expect("high-diversity >=320 KiB MB must emit inline trigram bloom");
        assert!(
            bloom.len() == 16_384 || bloom.len() == 32_768,
            "expected 16 KiB or 32 KiB bloom, got {} bytes",
            bloom.len()
        );
    }
}
