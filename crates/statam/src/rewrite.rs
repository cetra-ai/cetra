//! Bounded-memory streaming row-exclusion rewrite for `.statam` files and sibling `.stpk` packs.

use std::collections::HashMap;
use std::io::{Seek, Write};
use std::sync::Arc;

use statam_column::{Batch, Bitmap, CancelToken, Column, DataType};

use crate::StatamError;
use crate::codec::WriteProfile;
use crate::format::{
    COL_FLAG_BLOOM_IN_HOT_TAIL, COL_FLAG_HAS_TRIGRAM_INDEX, ChunkLoc, Codec, Encoding,
    FLAG_HOT_TAIL_LZ4, FLAG_L1_COMPACT, LocalityGroup, MAX_BATCH_DECODED_BYTES,
    PACK_FLAG_HAS_TRIGRAM, PACK_FLAG_TOC_LZ4, PACK_FLAG_TOC_ZSTD, PACK_FRAME_FLAG_USES_DICT,
};
use crate::io::RangeReader;
use crate::payload::pack::{ChunkPackBuilder, ChunkPackReader, PackWriteOptions, PackWriteStats};
use crate::payload::{PayloadRefRow, decode_payload_refs_selected};
use crate::reader::StatamReader;
use crate::writer::{L0_LOCAL_PACK_IDX, StatamWriter, WriteOptions, WriteStats};

/// Summary counters and writer stats emitted by [`rewrite_excluding_streaming`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RewriteStats {
    /// Total rows in the input `.statam` file.
    pub input_rows: u64,
    /// Rows retained in the rewritten `.statam` file.
    pub surviving_rows: u64,
    /// Rows excluded from the input `.statam` file.
    pub excluded_rows: u64,
    /// Writer statistics for the rewritten `.statam` file (`None` when `surviving_rows == 0`).
    pub statam_stats: Option<WriteStats>,
    /// Pack write statistics for the rewritten `.stpk` file (`None` when no live external chunks remain).
    pub pack_stats: Option<PackWriteStats>,
    /// Pack ID written into the sibling `.stpk` file (`None` when no live external chunks remain).
    pub new_pack_id: Option<[u8; 16]>,
    /// Number of 100%-live pack frames copied verbatim without decompression.
    pub frames_copied_verbatim: usize,
    /// Number of mixed or legacy-dict pack frames decompressed, purged, and recompressed.
    pub frames_rewritten: usize,
    /// Number of 0%-live pack frames dropped completely.
    pub frames_dropped: usize,
    /// Number of dead chunks purged from the old pack.
    pub chunks_purged: usize,
}

#[inline]
fn check_cancel(cancel: Option<&CancelToken>) -> Result<(), StatamError> {
    if cancel.is_some_and(CancelToken::is_cancelled) {
        return Err(StatamError::Cancelled);
    }
    Ok(())
}

/// Executes a bounded-memory streaming single-file rewrite excluding rows selected by
/// `should_exclude`, for 1:1 `.statam` + optional sibling `.stpk` pack ownership:
///
/// 1. **Pass A (RG-by-RG narrow + `PayloadRefs`):** Decodes non-payload columns per RG (filling
///    `ExternalPayload` columns with `Const` empty placeholders), evaluates `should_exclude(&batch)`
///    returning an exclusion [`Bitmap`], stores the per-RG surviving mask, and scans ONLY
///    `PayloadRefs` on surviving rows to mark `live_chunks` and `boundary_utf8_chunks` (O(1 RG) RAM).
/// 2. **Early exit:** When `surviving_rows == 0`, returns immediately without writing outputs.
/// 3. **Streaming pack rewrite:** When `old_pack` is `Some` and live chunks remain, streams frames
///    one-by-one into `pack_out` via [`ChunkPackBuilder::new_streaming`] (copying 100%-live frames
///    verbatim, dropping 0%-live frames, recompressing mixed/dict frames, and unconditionally
///    discarding any old `DictSection`).
/// 4. **Pass B (RG-by-RG `.statam` write):** Streams surviving rows into `statam_out` via
///    [`StatamWriter`], calling `on_surviving_batch(&surviving_non_payload_batch)` per RG and
///    remapping `PayloadRefs` to `new_pack_id`.
#[allow(clippy::too_many_arguments)]
pub fn rewrite_excluding_streaming<WS, WP, FExclude, FSurv>(
    statam_reader: Arc<dyn RangeReader>,
    old_pack: Option<([u8; 16], Arc<dyn RangeReader>)>,
    new_pack_id: [u8; 16],
    write_options: Option<WriteOptions>,
    statam_out: WS,
    mut pack_out: Option<WP>,
    cancel: Option<&CancelToken>,
    should_exclude: &mut FExclude,
    on_surviving_batch: &mut FSurv,
) -> Result<(WS, Option<WP>, RewriteStats), StatamError>
where
    WS: Write + Seek,
    WP: Write + Seek,
    FExclude: FnMut(&Batch) -> Result<Bitmap, StatamError>,
    FSurv: FnMut(&Batch) -> Result<(), StatamError>,
{
    check_cancel(cancel)?;
    let statam = StatamReader::open(statam_reader, None)?;
    let meta = statam.meta();
    let input_rows = meta.row_count();

    let opened_pack: Option<ChunkPackReader> = match old_pack {
        Some((old_pack_id, old_pack_rr)) => {
            if !meta.schema_meta.pack_ids.is_empty()
                && meta.schema_meta.pack_ids.as_slice() != [old_pack_id]
            {
                return Err(StatamError::Corrupt {
                    reason: "single-file rewrite statam pack_ids mismatch",
                });
            }
            let opened = ChunkPackReader::open(old_pack_rr)?;
            if opened.pack_id() != old_pack_id {
                return Err(StatamError::Corrupt {
                    reason: "single-file rewrite pack_id header mismatch",
                });
            }
            Some(opened)
        }
        None => {
            if let Some(&pack_id) = meta.schema_meta.pack_ids.first() {
                return Err(StatamError::MissingPack { pack_id });
            }
            None
        }
    };

    let num_rgs = meta.num_row_groups();
    let payload_cols: Vec<usize> = (0..meta.schema().len())
        .filter(|&i| meta.col_dir[i].locality_group == LocalityGroup::ExternalPayload)
        .collect();

    let mut rg_surviving_masks: Vec<Bitmap> = Vec::with_capacity(num_rgs);
    let mut rg_surviving_counts: Vec<usize> = Vec::with_capacity(num_rgs);
    let mut surviving_rows = 0u64;
    let mut excluded_rows = 0u64;
    let mut live_chunks = opened_pack
        .as_ref()
        .map(|p| Bitmap::new_zeroed(p.toc().chunks.len()));
    let mut boundary_utf8_chunks = opened_pack
        .as_ref()
        .map(|p| Bitmap::new_zeroed(p.toc().chunks.len()));

    // Pass A: RG-by-RG narrow + PayloadRefs scan.
    for rg_idx in 0..num_rgs {
        check_cancel(cancel)?;
        let batch = statam.read_non_payload_rg_batch(rg_idx)?;
        let rg_rows = batch.raw_len();
        let exclude_mask = should_exclude(&batch)?;
        if exclude_mask.len() != rg_rows {
            return Err(StatamError::SchemaMismatch {
                reason: "should_exclude bitmap length does not match row group length",
            });
        }
        let surviving_mask = exclude_mask.not();
        let surv_cnt = surviving_mask.count_ones();
        surviving_rows = surviving_rows.saturating_add(surv_cnt as u64);
        excluded_rows = excluded_rows.saturating_add((rg_rows - surv_cnt) as u64);

        if surv_cnt > 0
            && let (Some(live_bm), Some(boundary_bm)) =
                (live_chunks.as_mut(), boundary_utf8_chunks.as_mut())
        {
            for &cidx in &payload_cols {
                let is_utf8_col = meta.schema().fields()[cidx].data_type == DataType::Utf8;
                let blks = meta.rg_blocks(cidx, rg_idx);
                let mut mb_row_start = 0usize;
                for blk in blks {
                    let mb_rows = blk.row_count as usize;
                    if blk.encoding != Encoding::ConstNull {
                        let mb_surv_mask = surviving_mask.slice(mb_row_start, mb_rows)?;
                        if !mb_surv_mask.all_zeros() {
                            let raw = statam.read_block_body(blk)?;
                            let selected = decode_payload_refs_selected(
                                &raw,
                                mb_rows,
                                &mb_surv_mask,
                                MAX_BATCH_DECODED_BYTES,
                            )?;
                            for (_, row_ref) in selected {
                                if let PayloadRefRow::Chunks(refs) = row_ref {
                                    let is_multi_chunk_utf8 = is_utf8_col && refs.len() > 1;
                                    for (pidx, cid) in refs {
                                        if pidx == L0_LOCAL_PACK_IDX {
                                            continue;
                                        }
                                        if pidx != 0 {
                                            return Err(StatamError::Corrupt {
                                                reason: "single-file rewrite external pack_idx != 0",
                                            });
                                        }
                                        if (cid as usize) >= live_bm.len() {
                                            return Err(StatamError::Corrupt {
                                                reason: "payload ref chunk_id out of pack bounds during rewrite",
                                            });
                                        }
                                        let _ = live_bm.set(cid as usize, true);
                                        if is_multi_chunk_utf8 {
                                            let _ = boundary_bm.set(cid as usize, true);
                                        }
                                    }
                                }
                            }
                        }
                    }
                    mb_row_start += mb_rows;
                }
            }
        }

        rg_surviving_masks.push(surviving_mask);
        rg_surviving_counts.push(surv_cnt);
    }

    // Early exit when all rows are excluded.
    if surviving_rows == 0 {
        let (frames_dropped, chunks_purged) = match &opened_pack {
            Some(pack) => (pack.toc().frames.len(), pack.toc().chunks.len()),
            None => (0, 0),
        };
        return Ok((
            statam_out,
            pack_out,
            RewriteStats {
                input_rows,
                surviving_rows: 0,
                excluded_rows,
                statam_stats: None,
                pack_stats: None,
                new_pack_id: None,
                frames_copied_verbatim: 0,
                frames_rewritten: 0,
                frames_dropped,
                chunks_purged,
            },
        ));
    }

    // Streaming Pack Rewrite (when old_pack is Some).
    let mut frames_copied_verbatim = 0usize;
    let mut frames_rewritten = 0usize;
    let mut frames_dropped = 0usize;
    let mut chunks_purged = 0usize;
    let mut pack_stats: Option<PackWriteStats> = None;
    let mut written_pack_id: Option<[u8; 16]> = None;
    let mut chunk_remap: Vec<Option<u32>> = Vec::new();

    if let (Some(pack), Some(live), Some(boundary_utf8)) =
        (&opened_pack, &live_chunks, &boundary_utf8_chunks)
    {
        let toc = pack.toc();
        let total_chunks = live.len();
        let live_count = live.count_ones();

        if live_count == 0 {
            frames_dropped = toc.frames.len();
            chunks_purged = total_chunks;
        } else {
            let wp = pack_out.take().ok_or(StatamError::SchemaMismatch {
                reason: "pack_out is required when live external pack chunks survive",
            })?;
            let pack_opts = PackWriteOptions {
                codec: default_rewrite_pack_codec(),
                zstd_level: 3,
                target_frame_raw_bytes: 64 * 1024,
                enable_trigram_skip: (toc.postscript.flags & PACK_FLAG_HAS_TRIGRAM) != 0
                    || toc.postscript.trigram_len > 0,
                compress_toc_lz4: (toc.postscript.flags & (PACK_FLAG_TOC_LZ4 | PACK_FLAG_TOC_ZSTD))
                    != 0,
                emit_hash_table: toc.postscript.hash_table_off != 0,
                write_threads: 1,
            };
            let mut builder = ChunkPackBuilder::new_streaming(new_pack_id, pack_opts, wp)?;
            builder.enable_boundary_tracking();

            let hashes = pack.read_hash_table()?;
            let hashes_ok = !pack_opts.emit_hash_table || hashes.len() == total_chunks;
            let trigrams = pack.trigram_section_cached()?;
            let edges = pack.read_edge_table()?;
            chunk_remap = vec![None; total_chunks];

            if toc.frames_contiguous {
                for (fid, f_entry) in toc.frames.iter().enumerate() {
                    check_cancel(cancel)?;
                    let first_cid = f_entry.first_chunk_id as usize;
                    let cnt = f_entry.chunk_count as usize;
                    let live_in_frame = (first_cid..first_cid + cnt)
                        .filter(|&c| live.get(c))
                        .count();

                    if live_in_frame == 0 {
                        frames_dropped += 1;
                        chunks_purged += cnt;
                        continue;
                    }

                    let has_utf8_boundary_in_frame =
                        (first_cid..first_cid + cnt).any(|cid| boundary_utf8.get(cid));
                    let edges_ok = if edges.is_empty() {
                        !has_utf8_boundary_in_frame
                    } else {
                        edges.len() == total_chunks
                            && (first_cid..first_cid + cnt).all(|cid| {
                                let loc = toc.chunks[cid];
                                !(boundary_utf8.get(cid)
                                    && loc.raw_len > 0
                                    && (edges[cid].0.is_empty() || edges[cid].1.is_empty()))
                            })
                    };
                    // Never copy a super-frame (`frame_span > 1`) bloom verbatim: prevents both
                    // trigram leaks from dead sibling frames and 8x bloom duplication.
                    let trigram_verbatim_ok =
                        !pack_opts.enable_trigram_skip || trigrams.group_frame_span(fid) == 1;

                    if live_in_frame == cnt
                        && frame_has_no_slack(
                            &toc.chunks[first_cid..first_cid + cnt],
                            f_entry.raw_len,
                        )
                        && (f_entry.flags & PACK_FRAME_FLAG_USES_DICT) == 0
                        && hashes_ok
                        && edges_ok
                        && trigram_verbatim_ok
                    {
                        let raw_frame = pack.read_frame_raw(fid as u32)?;
                        let chunk_meta: Vec<(u32, u32)> = (first_cid..first_cid + cnt)
                            .map(|cid| {
                                let loc = toc.chunks[cid];
                                (loc.offset_in_frame, loc.raw_len)
                            })
                            .collect();
                        let frame_hashes = if hashes.len() == total_chunks {
                            Some(&hashes[first_cid..first_cid + cnt])
                        } else {
                            None
                        };
                        let filter_slice = trigrams
                            .frame_bloom(fid)
                            .map(|b| b.as_bytes())
                            .unwrap_or(&[]);
                        let empty_edges: Vec<(Vec<u8>, Vec<u8>)>;
                        let edge_slice = if edges.is_empty() {
                            empty_edges = vec![(Vec::new(), Vec::new()); cnt];
                            &empty_edges[..]
                        } else {
                            &edges[first_cid..first_cid + cnt]
                        };

                        let new_cids = builder.append_raw_frame(
                            &raw_frame,
                            *f_entry,
                            &chunk_meta,
                            frame_hashes,
                            filter_slice,
                            edge_slice,
                        )?;
                        for (offset, new_cid) in new_cids.into_iter().enumerate() {
                            let old_cid = first_cid + offset;
                            chunk_remap[old_cid] = Some(new_cid);
                            if boundary_utf8.get(old_cid) {
                                builder.mark_boundary_chunk(new_cid);
                            }
                        }
                        frames_copied_verbatim += 1;
                    } else {
                        let decoded = pack.read_frame_decompressed(fid as u32)?;
                        for (old_cid, slot) in
                            chunk_remap.iter_mut().enumerate().skip(first_cid).take(cnt)
                        {
                            let loc = toc.chunks[old_cid];
                            if live.get(old_cid) {
                                let start = loc.offset_in_frame as usize;
                                let end = start.checked_add(loc.raw_len as usize).ok_or(
                                    StatamError::Corrupt {
                                        reason: "chunk slice offset overflow during rewrite",
                                    },
                                )?;
                                let slice = decoded.get(start..end).ok_or(StatamError::Corrupt {
                                    reason: "chunk slice out of decompressed frame bounds during rewrite",
                                })?;
                                let new_cid = builder.intern_chunk(slice)?;
                                *slot = Some(new_cid);
                                if boundary_utf8.get(old_cid) {
                                    builder.mark_boundary_chunk(new_cid);
                                }
                            } else {
                                chunks_purged += 1;
                            }
                        }
                        frames_rewritten += 1;
                    }
                }
            } else {
                let mut chunks_by_frame: Vec<Vec<usize>> = vec![Vec::new(); toc.frames.len()];
                for (old_cid, loc) in toc.chunks.iter().enumerate() {
                    chunks_by_frame[loc.frame_id as usize].push(old_cid);
                }
                for (fid, frame_cids) in chunks_by_frame.into_iter().enumerate() {
                    check_cancel(cancel)?;
                    let mut live_cids = Vec::new();
                    for old_cid in frame_cids {
                        if live.get(old_cid) {
                            live_cids.push(old_cid);
                        } else {
                            chunks_purged += 1;
                        }
                    }
                    if live_cids.is_empty() {
                        frames_dropped += 1;
                        continue;
                    }
                    let decoded = pack.read_frame_decompressed(fid as u32)?;
                    for old_cid in live_cids {
                        let loc = toc.chunks[old_cid];
                        let start = loc.offset_in_frame as usize;
                        let end = start.checked_add(loc.raw_len as usize).ok_or(
                            StatamError::Corrupt {
                                reason: "chunk slice offset overflow during rewrite",
                            },
                        )?;
                        let slice = decoded.get(start..end).ok_or(StatamError::Corrupt {
                            reason: "chunk slice out of decompressed frame bounds during rewrite",
                        })?;
                        let new_cid = builder.intern_chunk(slice)?;
                        chunk_remap[old_cid] = Some(new_cid);
                        if boundary_utf8.get(old_cid) {
                            builder.mark_boundary_chunk(new_cid);
                        }
                    }
                    frames_rewritten += 1;
                }
            }

            let (wp_done, p_stats) = builder.finish_into_inner()?;
            pack_out = Some(wp_done);
            pack_stats = Some(p_stats);
            written_pack_id = Some(new_pack_id);
        }
    }

    // Pass B: RG-by-RG stream surviving rows into StatamWriter<WS>.
    // Always force `payload_cols` to the source file's `ExternalPayload` columns so
    // caller `WriteOptions` can never silently re-inline or drop external payloads.
    let expected_payload_cols: Vec<String> = payload_cols
        .iter()
        .map(|&i| meta.schema().fields()[i].name.clone())
        .collect();
    let mut write_opts = match write_options {
        Some(mut opts) => {
            opts.payload_cols = expected_payload_cols;
            opts.locality_overrides
                .retain(|_, lg| *lg != LocalityGroup::ExternalPayload);
            opts
        }
        None => derive_write_options_from_meta(meta),
    };
    write_opts.pack_id = written_pack_id;

    let mut writer = StatamWriter::new_with_owned_pack(
        statam_out,
        Arc::clone(meta.schema()),
        write_opts,
        None::<ChunkPackBuilder>,
    )?;
    writer.set_pack_ids(written_pack_id.into_iter().collect());

    for (rg_idx, (surviving_mask, surv_cnt)) in rg_surviving_masks
        .into_iter()
        .zip(rg_surviving_counts)
        .enumerate()
    {
        if surv_cnt == 0 {
            continue;
        }
        check_cancel(cancel)?;

        let batch = statam.read_non_payload_rg_batch(rg_idx)?;
        let surviving_indices: Vec<u32> = surviving_mask.iter_ones().map(|i| i as u32).collect();
        let surviving_batch = gather_surviving_non_payload_batch(&batch, &surviving_indices)?;
        on_surviving_batch(&surviving_batch)?;

        if payload_cols.is_empty() {
            writer.write_batch(&surviving_batch)?;
        } else {
            let mut has_l0_chunks = false;
            let mut remapped_refs: HashMap<usize, Vec<PayloadRefRow>> =
                HashMap::with_capacity(payload_cols.len());

            for &cidx in &payload_cols {
                let mut out_rows = Vec::with_capacity(surv_cnt);
                let blks = meta.rg_blocks(cidx, rg_idx);
                let mut mb_row_start = 0usize;
                for blk in blks {
                    let mb_rows = blk.row_count as usize;
                    let mb_surv_mask = surviving_mask.slice(mb_row_start, mb_rows)?;
                    let mb_surv_cnt = mb_surv_mask.count_ones();
                    if mb_surv_cnt > 0 {
                        if blk.encoding == Encoding::ConstNull {
                            out_rows.resize(out_rows.len() + mb_surv_cnt, PayloadRefRow::Null);
                        } else {
                            let raw = statam.read_block_body(blk)?;
                            let selected = decode_payload_refs_selected(
                                &raw,
                                mb_rows,
                                &mb_surv_mask,
                                MAX_BATCH_DECODED_BYTES,
                            )?;
                            for (_, row) in selected {
                                match row {
                                    PayloadRefRow::Null => out_rows.push(PayloadRefRow::Null),
                                    PayloadRefRow::Inline(b) => {
                                        out_rows.push(PayloadRefRow::Inline(b));
                                    }
                                    PayloadRefRow::Chunks(refs) => {
                                        let mut new_refs = Vec::with_capacity(refs.len());
                                        for (old_pidx, old_cid) in refs {
                                            if old_pidx == L0_LOCAL_PACK_IDX {
                                                has_l0_chunks = true;
                                                new_refs.push((L0_LOCAL_PACK_IDX, old_cid));
                                            } else {
                                                if old_pidx != 0 {
                                                    return Err(StatamError::Corrupt {
                                                        reason: "single-file rewrite external pack_idx != 0",
                                                    });
                                                }
                                                let new_cid = chunk_remap
                                                    .get(old_cid as usize)
                                                    .and_then(|opt| *opt)
                                                    .ok_or(StatamError::Corrupt {
                                                        reason: "surviving chunk missing from single-file rewrite remap",
                                                    })?;
                                                new_refs.push((0u16, new_cid));
                                            }
                                        }
                                        out_rows.push(PayloadRefRow::Chunks(new_refs));
                                    }
                                }
                            }
                        }
                    }
                    mb_row_start += mb_rows;
                }
                remapped_refs.insert(cidx, out_rows);
            }

            let mut l0_source = if has_l0_chunks {
                let src = statam
                    .open_l0_payload_for_rg(rg_idx)?
                    .ok_or(StatamError::Corrupt {
                        reason: "missing L0 payload region for L0 chunk reference",
                    })?;
                Some(src)
            } else {
                None
            };

            writer.write_batch_with_prechunked_refs(
                &surviving_batch,
                &remapped_refs,
                l0_source.as_mut(),
            )?;
        }
    }

    let (statam_out_done, statam_stats, _) = writer.finish_into_inner()?;

    Ok((
        statam_out_done,
        pack_out,
        RewriteStats {
            input_rows,
            surviving_rows,
            excluded_rows,
            statam_stats: Some(statam_stats),
            pack_stats,
            new_pack_id: written_pack_id,
            frames_copied_verbatim,
            frames_rewritten,
            frames_dropped,
            chunks_purged,
        },
    ))
}

/// Returns `true` iff `chunks` cover `0..raw_len` completely with zero unreferenced slack bytes.
fn frame_has_no_slack(chunks: &[ChunkLoc], raw_len: u32) -> bool {
    let mut cursor = 0u32;
    let mut fast_ok = true;
    for loc in chunks {
        if loc.offset_in_frame != cursor {
            fast_ok = false;
            break;
        }
        let Some(next) = cursor.checked_add(loc.raw_len) else {
            return false;
        };
        cursor = next;
    }
    if fast_ok {
        return cursor == raw_len;
    }

    let mut intervals: Vec<(u32, u32)> = Vec::with_capacity(chunks.len());
    for loc in chunks {
        let Some(end) = loc.offset_in_frame.checked_add(loc.raw_len) else {
            return false;
        };
        if end > raw_len {
            return false;
        }
        if loc.raw_len > 0 {
            intervals.push((loc.offset_in_frame, end));
        }
    }
    intervals.sort_unstable_by_key(|&(start, _)| start);
    let mut covered_end = 0u32;
    for (start, end) in intervals {
        if start > covered_end {
            return false;
        }
        if end > covered_end {
            covered_end = end;
        }
    }
    covered_end == raw_len
}

fn gather_surviving_non_payload_batch(
    batch: &Batch,
    surviving_indices: &[u32],
) -> Result<Batch, StatamError> {
    if surviving_indices.len() == batch.raw_len() {
        return Ok(batch.clone());
    }
    let schema = batch.schema();
    let new_len = surviving_indices.len();
    let mut new_cols = Vec::with_capacity(schema.len());
    for col in batch.columns() {
        if let Column::Const { value, .. } = col.as_ref() {
            new_cols.push(Column::try_new_const(value.clone(), new_len)?);
        } else {
            let flat = col.take(surviving_indices, None)?;
            new_cols.push(Column::Flat(flat));
        }
    }
    Ok(Batch::try_new_all(Arc::clone(schema), new_cols, new_len)?)
}

fn derive_write_options_from_meta(meta: &crate::reader::StatamFileMeta) -> WriteOptions {
    let profile = if (meta.postscript.flags & FLAG_L1_COMPACT) != 0 {
        WriteProfile::L1Compact
    } else {
        WriteProfile::L0Fast
    };
    let fields = meta.schema().fields();
    let mut opts = WriteOptions::with_profile(profile);
    opts.sort_cols = meta.schema_meta.sort_cols.clone();
    opts.compress_hot_tail_lz4 = (meta.postscript.flags & FLAG_HOT_TAIL_LZ4) != 0;
    opts.file_metadata = meta.schema_meta.schema.metadata().clone();

    let mut payload_cols = Vec::new();
    let mut bloom_cols = Vec::new();
    let mut hot_blooms: Vec<(u64, String)> = Vec::new();
    let mut trigram_cols = Vec::new();

    for (i, f) in fields.iter().enumerate() {
        let cd = &meta.col_dir[i];
        let lg = meta
            .schema_meta
            .locality_groups
            .get(i)
            .copied()
            .unwrap_or(cd.locality_group);
        if lg == LocalityGroup::ExternalPayload {
            if matches!(f.data_type, DataType::Utf8 | DataType::Binary) {
                payload_cols.push(f.name.clone());
            }
        } else {
            opts.locality_overrides.insert(f.name.clone(), lg);
        }
        if cd.bloom_len > 0 {
            bloom_cols.push(f.name.clone());
            if (cd.col_flags & COL_FLAG_BLOOM_IN_HOT_TAIL) != 0 {
                hot_blooms.push((cd.bloom_offset, f.name.clone()));
            }
        }
        if (cd.col_flags & COL_FLAG_HAS_TRIGRAM_INDEX) != 0 {
            trigram_cols.push(f.name.clone());
        }
    }
    hot_blooms.sort_by_key(|(off, _)| *off);

    opts.payload_cols = payload_cols;
    opts.bloom_cols = bloom_cols;
    opts.hot_bloom_cols = hot_blooms.into_iter().map(|(_, name)| name).collect();
    opts.narrow_trigram_cols = trigram_cols;
    opts
}

#[cfg(not(miri))]
fn default_rewrite_pack_codec() -> Codec {
    Codec::Zstd
}

#[cfg(miri)]
fn default_rewrite_pack_codec() -> Codec {
    Codec::Lz4
}

#[cfg(test)]
mod tests {
    use memchr::memmem;
    use statam_column::{Field, FlatColumn, FlatData, Schema, Utf8Data};

    use super::*;
    use crate::format::{
        BLOCK_FRAME_HEADER_LEN, MAX_BLOCK_RAW_BYTES, PACK_FLAG_HAS_DICT, PACK_HEADER_LEN,
        PACK_POSTSCRIPT_LEN, PackHeader, PackPostscript, read_framed_block,
    };
    use crate::io::SliceReader;
    use crate::reader::{InMemoryPackResolver, ScanRequest};
    use crate::writer::{CoreLayoutItem, test_spans_options};

    fn test_pack_opts() -> PackWriteOptions {
        PackWriteOptions {
            codec: default_rewrite_pack_codec(),
            zstd_level: 3,
            target_frame_raw_bytes: 16 * 1024,
            enable_trigram_skip: true,
            compress_toc_lz4: true,
            emit_hash_table: true,
            write_threads: 1,
        }
    }

    fn make_rewrite_schema() -> Arc<Schema> {
        Arc::new(
            Schema::try_new(vec![
                Field::new("user_id", DataType::Utf8, false),
                Field::new("name", DataType::Utf8, false),
                Field::new("input", DataType::Utf8, true),
            ])
            .unwrap(),
        )
    }

    fn build_rewrite_batch(schema: &Arc<Schema>, rows: &[(&str, &str, &str)]) -> Batch {
        let uids: Vec<&str> = rows.iter().map(|r| r.0).collect();
        let names: Vec<&str> = rows.iter().map(|r| r.1).collect();
        let inputs: Vec<&str> = rows.iter().map(|r| r.2).collect();
        Batch::try_new_all(
            Arc::clone(schema),
            vec![
                Column::Flat(
                    FlatColumn::try_new(
                        FlatData::Utf8(Utf8Data::try_from_slices(uids).unwrap()),
                        None,
                    )
                    .unwrap(),
                ),
                Column::Flat(
                    FlatColumn::try_new(
                        FlatData::Utf8(Utf8Data::try_from_slices(names).unwrap()),
                        None,
                    )
                    .unwrap(),
                ),
                Column::Flat(
                    FlatColumn::try_new(
                        FlatData::Utf8(Utf8Data::try_from_slices(inputs).unwrap()),
                        None,
                    )
                    .unwrap(),
                ),
            ],
            rows.len(),
        )
        .unwrap()
    }

    fn build_custom_pack_bytes(
        pack_id: [u8; 16],
        frames_raw: &[Vec<u8>],
        frame_first_and_count: &[(u32, u32)],
        chunks: &[ChunkLoc],
        hashes: &[[u8; 16]],
    ) -> Vec<u8> {
        use crate::format::{FORMAT_VERSION, FrameEntry, write_framed_pack_frame};

        let mut buf = vec![0u8; PACK_HEADER_LEN];
        let mut frame_entries = Vec::with_capacity(frames_raw.len());
        for (raw, &(first_cid, cnt)) in frames_raw.iter().zip(frame_first_and_count.iter()) {
            let offset = buf.len() as u64;
            let mut framed = Vec::new();
            let info = write_framed_pack_frame(raw, Codec::None, 0, 3, &mut framed).unwrap();
            buf.extend_from_slice(&framed);
            frame_entries.push(FrameEntry {
                offset,
                stored_len: info.stored_len,
                raw_len: info.raw_len,
                codec: info.codec,
                flags: 0,
                dict_id: 0,
                first_chunk_id: first_cid,
                chunk_count: cnt,
                filter_off: 0,
                filter_len: 0,
                crc32c: info.crc32c,
            });
        }

        let hash_table_off = if hashes.is_empty() {
            0
        } else {
            let off = buf.len() as u64;
            let start = buf.len();
            for h in hashes {
                buf.extend_from_slice(h);
            }
            let crc = crc32c::crc32c(&buf[start..]);
            buf.extend_from_slice(&crc.to_le_bytes());
            off
        };

        let mut toc_raw = Vec::new();
        for f in &frame_entries {
            toc_raw.extend_from_slice(&f.encode());
        }
        for c in chunks {
            toc_raw.extend_from_slice(&c.encode());
        }
        let toc_crc32c = crc32c::crc32c(&toc_raw);
        let toc_stored_len = (toc_raw.len() + PACK_POSTSCRIPT_LEN) as u32;
        buf.extend_from_slice(&toc_raw);

        let ps = PackPostscript {
            toc_stored_len,
            toc_raw_len: toc_raw.len() as u32,
            format_version: FORMAT_VERSION,
            flags: 0,
            required_features: 0,
            pack_id,
            frame_count: frame_entries.len() as u32,
            chunk_count: chunks.len() as u32,
            hash_table_off,
            trigram_off: 0,
            trigram_len: 0,
            edge_table_len: 0,
            edge_table_off: 0,
            dict_off: 0,
            dict_len: 0,
            enc_envelope_offset: 0,
            enc_envelope_len: 0,
            reserved: 0,
            toc_crc32c,
        };
        let header = PackHeader {
            format_version: FORMAT_VERSION,
            flags: 0,
            required_features: 0,
            pack_id,
            enc_envelope_offset: 0,
            enc_envelope_len: 0,
            reserved: 0,
        };
        buf[0..PACK_HEADER_LEN].copy_from_slice(&header.encode());
        buf.extend_from_slice(&ps.encode());
        buf
    }

    #[test]
    fn b1_rewrite_non_contiguous_pack_erases_pii_and_preserves_survivors() {
        let schema = make_rewrite_schema();
        let pack_id = [0xB1u8; 16];
        let erased_bytes = b"ERASED_NONCONTIG_PII_SECRET_VALUE".repeat(12);
        let live_bytes = b"SURVIVING_NONCONTIG_CLEAN_PAYLOAD".repeat(12);

        // Frame 0 holds erased cid 1; Frame 1 holds live cid 0 -> toc.frames_contiguous == false!
        let chunks = vec![
            ChunkLoc {
                frame_id: 1,
                offset_in_frame: 0,
                raw_len: live_bytes.len() as u32,
            },
            ChunkLoc {
                frame_id: 0,
                offset_in_frame: 0,
                raw_len: erased_bytes.len() as u32,
            },
        ];
        let h0: [u8; 16] = blake3::hash(&live_bytes).as_bytes()[..16]
            .try_into()
            .unwrap();
        let h1: [u8; 16] = blake3::hash(&erased_bytes).as_bytes()[..16]
            .try_into()
            .unwrap();
        let pack_bytes = build_custom_pack_bytes(
            pack_id,
            &[erased_bytes, live_bytes.clone()],
            &[(0, 1), (1, 1)],
            &chunks,
            &[h0, h1],
        );
        let opened = ChunkPackReader::open(Arc::new(SliceReader::new(pack_bytes.clone()))).unwrap();
        assert!(!opened.toc().frames_contiguous);

        let batch = build_rewrite_batch(&schema, &[("u_keep", "op0", ""), ("u_erase", "op1", "")]);
        let mut refs = HashMap::new();
        refs.insert(
            2usize,
            vec![
                PayloadRefRow::Chunks(vec![(0, 0)]),
                PayloadRefRow::Chunks(vec![(0, 1)]),
            ],
        );
        let mut file_bytes = Vec::new();
        let mut opts = test_spans_options(WriteProfile::L1Compact);
        opts.payload_cols = vec!["input".to_owned()];
        {
            let mut w = StatamWriter::new(
                std::io::Cursor::new(&mut file_bytes),
                Arc::clone(&schema),
                opts,
                None,
            )
            .unwrap();
            w.set_pack_ids(vec![pack_id]);
            w.write_batch_with_prechunked_refs(&batch, &refs, None)
                .unwrap();
            w.finish().unwrap();
        }

        let (new_s_c, new_p_opt, stats) = rewrite_excluding_streaming(
            Arc::new(SliceReader::new(file_bytes)),
            Some((pack_id, Arc::new(SliceReader::new(pack_bytes)))),
            [0xB9u8; 16],
            None,
            std::io::Cursor::new(Vec::new()),
            Some(std::io::Cursor::new(Vec::new())),
            None,
            &mut |b| {
                let mut bm = Bitmap::new_zeroed(b.raw_len());
                for r in 0..b.raw_len() {
                    if b.column_by_name("user_id").unwrap().get_scalar(r).unwrap()
                        == statam_column::ScalarValue::Utf8("u_erase".to_owned())
                    {
                        let _ = bm.set(r, true);
                    }
                }
                Ok(bm)
            },
            &mut |_| Ok(()),
        )
        .unwrap();

        assert_eq!(stats.frames_copied_verbatim, 0);
        assert_eq!(stats.frames_dropped, 1);
        assert_eq!(stats.frames_rewritten, 1);
        assert_eq!(stats.chunks_purged, 1);
        let new_pack_bytes = new_p_opt.unwrap().into_inner();
        assert!(memmem::find(&new_pack_bytes, b"ERASED_NONCONTIG_PII").is_none());
        let new_pr = ChunkPackReader::open(Arc::new(SliceReader::new(new_pack_bytes))).unwrap();
        for fid in 0..new_pr.toc().frames.len() as u32 {
            let dec = new_pr.read_frame_decompressed(fid).unwrap();
            assert!(memmem::find(&dec, b"ERASED_NONCONTIG_PII").is_none());
        }

        let mut resolver = InMemoryPackResolver::new();
        resolver.insert([0xB9u8; 16], Arc::new(new_pr));
        let reader = StatamReader::open(
            Arc::new(SliceReader::new(new_s_c.into_inner())),
            Some(Arc::new(resolver)),
        )
        .unwrap();
        let out = reader.scan(&ScanRequest::default()).unwrap();
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].num_rows(), 1);
        assert_eq!(
            out[0]
                .column_by_name("input")
                .unwrap()
                .get_scalar(0)
                .unwrap(),
            statam_column::ScalarValue::Utf8(String::from_utf8(live_bytes).unwrap())
        );
    }

    #[test]
    fn b1_rewrite_overlapping_chunk_slack_frame_purges_erased_bytes() {
        let schema = make_rewrite_schema();
        let pack_id = [0xB2u8; 16];
        let live_half = b"LIVE_CHUNK_BYTES_0123456789_LIVE_CHUNK_BYTES_01234".to_vec();
        assert_eq!(live_half.len(), 50);
        let erased_slack = b"ERASED_SLACK_PII_BYTES_MUST_NOT_SURVIVE_0123456789".to_vec();
        assert_eq!(erased_slack.len(), 50);
        let mut frame0_raw = Vec::with_capacity(100);
        frame0_raw.extend_from_slice(&live_half);
        frame0_raw.extend_from_slice(&erased_slack);
        let frame1_erased = b"ERASED_FRAME1_PAYLOAD_BYTES_1234567890".to_vec();

        let chunks = vec![
            ChunkLoc {
                frame_id: 0,
                offset_in_frame: 0,
                raw_len: 50,
            },
            ChunkLoc {
                frame_id: 0,
                offset_in_frame: 0,
                raw_len: 50,
            },
            ChunkLoc {
                frame_id: 1,
                offset_in_frame: 0,
                raw_len: frame1_erased.len() as u32,
            },
        ];
        let h_live: [u8; 16] = blake3::hash(&live_half).as_bytes()[..16]
            .try_into()
            .unwrap();
        let h_dead: [u8; 16] = blake3::hash(&frame1_erased).as_bytes()[..16]
            .try_into()
            .unwrap();
        let pack_bytes = build_custom_pack_bytes(
            pack_id,
            &[frame0_raw, frame1_erased],
            &[(0, 2), (2, 1)],
            &chunks,
            &[h_live, h_live, h_dead],
        );
        let opened = ChunkPackReader::open(Arc::new(SliceReader::new(pack_bytes.clone()))).unwrap();
        assert!(opened.toc().frames_contiguous);

        let batch = build_rewrite_batch(
            &schema,
            &[
                ("u_keep0", "op0", ""),
                ("u_keep1", "op1", ""),
                ("u_erase", "op2", ""),
            ],
        );
        let mut refs = HashMap::new();
        refs.insert(
            2usize,
            vec![
                PayloadRefRow::Chunks(vec![(0, 0)]),
                PayloadRefRow::Chunks(vec![(0, 1)]),
                PayloadRefRow::Chunks(vec![(0, 2)]),
            ],
        );
        let mut file_bytes = Vec::new();
        let mut opts = test_spans_options(WriteProfile::L1Compact);
        opts.payload_cols = vec!["input".to_owned()];
        {
            let mut w = StatamWriter::new(
                std::io::Cursor::new(&mut file_bytes),
                Arc::clone(&schema),
                opts,
                None,
            )
            .unwrap();
            w.set_pack_ids(vec![pack_id]);
            w.write_batch_with_prechunked_refs(&batch, &refs, None)
                .unwrap();
            w.finish().unwrap();
        }

        let (new_s_c, new_p_opt, stats) = rewrite_excluding_streaming(
            Arc::new(SliceReader::new(file_bytes)),
            Some((pack_id, Arc::new(SliceReader::new(pack_bytes)))),
            [0xBAu8; 16],
            None,
            std::io::Cursor::new(Vec::new()),
            Some(std::io::Cursor::new(Vec::new())),
            None,
            &mut |b| {
                let mut bm = Bitmap::new_zeroed(b.raw_len());
                for r in 0..b.raw_len() {
                    if b.column_by_name("user_id").unwrap().get_scalar(r).unwrap()
                        == statam_column::ScalarValue::Utf8("u_erase".to_owned())
                    {
                        let _ = bm.set(r, true);
                    }
                }
                Ok(bm)
            },
            &mut |_| Ok(()),
        )
        .unwrap();

        assert_eq!(stats.frames_copied_verbatim, 0);
        assert_eq!(stats.frames_rewritten, 1);
        assert_eq!(stats.frames_dropped, 1);
        let new_pack_bytes = new_p_opt.unwrap().into_inner();
        assert!(memmem::find(&new_pack_bytes, b"ERASED_SLACK_PII").is_none());
        let new_pr = ChunkPackReader::open(Arc::new(SliceReader::new(new_pack_bytes))).unwrap();
        for fid in 0..new_pr.toc().frames.len() as u32 {
            let dec = new_pr.read_frame_decompressed(fid).unwrap();
            assert!(memmem::find(&dec, b"ERASED_SLACK_PII").is_none());
        }

        let mut resolver = InMemoryPackResolver::new();
        resolver.insert([0xBAu8; 16], Arc::new(new_pr));
        let reader = StatamReader::open(
            Arc::new(SliceReader::new(new_s_c.into_inner())),
            Some(Arc::new(resolver)),
        )
        .unwrap();
        let out = reader.scan(&ScanRequest::default()).unwrap();
        assert_eq!(out[0].num_rows(), 2);
        let expected_str = String::from_utf8(live_half).unwrap();
        for row in 0..2 {
            assert_eq!(
                out[0]
                    .column_by_name("input")
                    .unwrap()
                    .get_scalar(row)
                    .unwrap(),
                statam_column::ScalarValue::Utf8(expected_str.clone())
            );
        }
    }

    #[test]
    fn b2_rewrite_duplicate_chunk_across_single_and_multi_chunk_frames_preserves_boundary_search() {
        let schema = make_rewrite_schema();
        let pack_id = [0xB3u8; 16];
        let chunk_x = format!("{}BOUNDARY_", "x".repeat(300));
        let chunk_y = format!("SPAN_NEEDLE{}", "y".repeat(300));
        let chunk_z = format!("ERASED_DEAD_CHUNK_{}", "z".repeat(300));

        let mut pb = ChunkPackBuilder::new(
            pack_id,
            PackWriteOptions {
                codec: default_rewrite_pack_codec(),
                target_frame_raw_bytes: 320,
                enable_trigram_skip: true,
                compress_toc_lz4: false,
                emit_hash_table: true,
                write_threads: 1,
                zstd_level: 3,
            },
        );
        let cid_x_single = pb
            .append_raw_bypass_with_edge(chunk_x.as_bytes(), false)
            .unwrap();
        let cid_x_multi = pb
            .append_raw_bypass_with_edge(chunk_x.as_bytes(), true)
            .unwrap();
        let cid_y = pb
            .append_raw_bypass_with_edge(chunk_y.as_bytes(), true)
            .unwrap();
        let cid_z_dead = pb
            .append_raw_bypass_with_edge(chunk_z.as_bytes(), false)
            .unwrap();
        let mut pack_bytes = Vec::new();
        pb.finish(&mut pack_bytes).unwrap();

        let batch = build_rewrite_batch(
            &schema,
            &[
                ("u_keep_single", "op0", ""),
                ("u_keep_multi", "op1", ""),
                ("u_erase", "op2", ""),
            ],
        );
        let mut refs = HashMap::new();
        refs.insert(
            2usize,
            vec![
                PayloadRefRow::Chunks(vec![(0, cid_x_single)]),
                PayloadRefRow::Chunks(vec![(0, cid_x_multi), (0, cid_y)]),
                PayloadRefRow::Chunks(vec![(0, cid_z_dead)]),
            ],
        );
        let mut file_bytes = Vec::new();
        let mut opts = test_spans_options(WriteProfile::L1Compact);
        opts.payload_cols = vec!["input".to_owned()];
        {
            let mut w = StatamWriter::new(
                std::io::Cursor::new(&mut file_bytes),
                Arc::clone(&schema),
                opts,
                None,
            )
            .unwrap();
            w.set_pack_ids(vec![pack_id]);
            w.write_batch_with_prechunked_refs(&batch, &refs, None)
                .unwrap();
            w.finish().unwrap();
        }

        let (new_s_c, new_p_opt, _) = rewrite_excluding_streaming(
            Arc::new(SliceReader::new(file_bytes)),
            Some((pack_id, Arc::new(SliceReader::new(pack_bytes)))),
            [0xBBu8; 16],
            None,
            std::io::Cursor::new(Vec::new()),
            Some(std::io::Cursor::new(Vec::new())),
            None,
            &mut |b| {
                let mut bm = Bitmap::new_zeroed(b.raw_len());
                for r in 0..b.raw_len() {
                    if b.column_by_name("user_id").unwrap().get_scalar(r).unwrap()
                        == statam_column::ScalarValue::Utf8("u_erase".to_owned())
                    {
                        let _ = bm.set(r, true);
                    }
                }
                Ok(bm)
            },
            &mut |_| Ok(()),
        )
        .unwrap();

        let mut resolver = InMemoryPackResolver::new();
        resolver
            .insert_bytes([0xBBu8; 16], new_p_opt.unwrap().into_inner())
            .unwrap();
        let reader = StatamReader::open(
            Arc::new(SliceReader::new(new_s_c.into_inner())),
            Some(Arc::new(resolver)),
        )
        .unwrap();

        for ci in [false, true] {
            let needle = if ci {
                b"boundary_span_needle".to_vec()
            } else {
                b"BOUNDARY_SPAN_NEEDLE".to_vec()
            };
            let hits = reader
                .scan(&ScanRequest {
                    substrings: vec![vec![crate::reader::SubstringQuery {
                        column: "input".to_owned(),
                        needle,
                        case_insensitive: ci,
                    }]],
                    ..ScanRequest::default()
                })
                .unwrap();
            let matched: usize = hits.iter().map(Batch::num_rows).sum();
            assert_eq!(
                matched, 1,
                "cross-chunk LIKE/ILIKE (ci={ci}) must find X||Y"
            );
        }
    }

    #[test]
    fn m8_rewrite_rejects_missing_pack_referenced_only_by_excluded_rows() {
        let schema = make_rewrite_schema();
        let pack_id = [0x88u8; 16];
        let mut pb = ChunkPackBuilder::new(pack_id, PackWriteOptions::default());
        let mut opts = test_spans_options(WriteProfile::L1Compact);
        opts.payload_cols = vec!["input".to_owned()];
        opts.pack_id = Some(pack_id);
        let big = "ERASED_ONLY_PACK_PAYLOAD_".repeat(20);
        let batch = build_rewrite_batch(&schema, &[("u_erase", "op0", &big)]);
        let mut file_bytes = Vec::new();
        {
            let mut w = StatamWriter::new(
                std::io::Cursor::new(&mut file_bytes),
                Arc::clone(&schema),
                opts,
                Some(&mut pb),
            )
            .unwrap();
            w.write_batch(&batch).unwrap();
            w.finish().unwrap();
        }

        let err = rewrite_excluding_streaming::<_, std::io::Cursor<Vec<u8>>, _, _>(
            Arc::new(SliceReader::new(file_bytes)),
            None,
            [0x89u8; 16],
            None,
            std::io::Cursor::new(Vec::new()),
            None,
            None,
            &mut |b| Ok(Bitmap::new_ones(b.raw_len())),
            &mut |_| Ok(()),
        )
        .unwrap_err();
        assert!(matches!(err, StatamError::MissingPack { pack_id: pid } if pid == pack_id));
    }

    #[test]
    fn b7_rewrite_streams_multi_frame_l0_bit_exact() {
        let schema = make_rewrite_schema();
        let mut opts = test_spans_options(WriteProfile::L0Fast);
        opts.payload_cols = vec!["input".to_owned()];

        let mut owned = Vec::new();
        for i in 0..12usize {
            let uid = if i % 3 == 0 {
                format!("u_erase_{i}")
            } else {
                format!("u_keep_{i}")
            };
            let payload = if i % 3 == 0 {
                format!("ERASED_L0_STREAM_{i:02}_").repeat(900)
            } else {
                format!("SURVIVING_L0_STREAM_{i:02}_").repeat(900)
            };
            owned.push((uid, format!("op_{i}"), payload));
        }
        let rows_ref: Vec<(&str, &str, &str)> = owned
            .iter()
            .map(|(u, o, p)| (u.as_str(), o.as_str(), p.as_str()))
            .collect();
        let batch = build_rewrite_batch(&schema, &rows_ref);
        let mut file_bytes = Vec::new();
        {
            let mut w = StatamWriter::new(
                std::io::Cursor::new(&mut file_bytes),
                Arc::clone(&schema),
                opts,
                None,
            )
            .unwrap();
            w.write_batch(&batch).unwrap();
            w.finish().unwrap();
        }

        let (new_s_c, pack_out, stats) =
            rewrite_excluding_streaming::<_, std::io::Cursor<Vec<u8>>, _, _>(
                Arc::new(SliceReader::new(file_bytes)),
                None,
                [0xB7u8; 16],
                None,
                std::io::Cursor::new(Vec::new()),
                None,
                None,
                &mut |b| {
                    let mut bm = Bitmap::new_zeroed(b.raw_len());
                    for r in 0..b.raw_len() {
                        if matches!(
                            b.column_by_name("user_id").unwrap().get_scalar(r).unwrap(),
                            statam_column::ScalarValue::Utf8(s) if s.starts_with("u_erase_")
                        ) {
                            let _ = bm.set(r, true);
                        }
                    }
                    Ok(bm)
                },
                &mut |_| Ok(()),
            )
            .unwrap();

        assert!(pack_out.is_none());
        assert_eq!(stats.excluded_rows, 4);
        let new_bytes = new_s_c.into_inner();
        assert!(memmem::find(&new_bytes, b"ERASED_L0_STREAM_").is_none());
        let reader = StatamReader::open(Arc::new(SliceReader::new(new_bytes)), None).unwrap();
        reader.verify_full().unwrap();
        let out = reader.scan(&ScanRequest::default()).unwrap();
        let expected: Vec<String> = owned
            .iter()
            .filter(|(u, _, _)| !u.starts_with("u_erase_"))
            .map(|(_, _, p)| p.clone())
            .collect();
        let mut actual = Vec::new();
        for b in &out {
            let col = b.column_by_name("input").unwrap();
            for r in 0..b.num_rows() {
                if let statam_column::ScalarValue::Utf8(s) = col.get_scalar(r).unwrap() {
                    actual.push(s);
                }
            }
        }
        assert_eq!(actual, expected);
    }

    #[test]
    fn rewrite_streaming_verbatim_rewrite_drop_zero_byte_erasure() {
        let schema = Schema::try_new_arc(vec![
            Field::new("start_time", DataType::TimestampNs { utc: true }, false),
            Field::new("user_id", DataType::Utf8, false),
            Field::new("input", DataType::Utf8, true),
        ])
        .unwrap();

        let n = 30usize;
        let mut ts = Vec::with_capacity(n);
        let mut users = Vec::with_capacity(n);
        let mut inputs = Vec::with_capacity(n);
        for i in 0..n {
            ts.push(1000 + i as i64 * 10);
            if i < 10 {
                users.push(format!("keep_only_{i}"));
                inputs.push(format!(
                    "KEEP_FRAME0_ROW_{i:02}_{}",
                    "alpha_beta_gamma_".repeat(120)
                ));
            } else if i < 20 {
                if i % 2 == 0 {
                    users.push(format!("erase_mix_{i}"));
                    inputs.push(format!(
                        "SECRET_MIXED_ERASED_{i:02}_{}",
                        "secret_pii_payload_".repeat(120)
                    ));
                } else {
                    users.push(format!("keep_mix_{i}"));
                    inputs.push(format!(
                        "KEEP_MIXED_ROW_{i:02}_{}",
                        "survivor_text_".repeat(120)
                    ));
                }
            } else {
                users.push(format!("erase_dead_{i}"));
                inputs.push(format!(
                    "SECRET_DEAD_FRAME_{i:02}_{}",
                    "dead_frame_secret_".repeat(120)
                ));
            }
        }

        let batch = Batch::try_new_all(
            Arc::clone(&schema),
            vec![
                Column::Flat(
                    FlatColumn::try_new(
                        FlatData::TimestampNs {
                            values: ts,
                            utc: true,
                        },
                        None,
                    )
                    .unwrap(),
                ),
                Column::Flat(
                    FlatColumn::try_new(
                        FlatData::Utf8(
                            Utf8Data::try_from_slices(users.iter().map(String::as_str)).unwrap(),
                        ),
                        None,
                    )
                    .unwrap(),
                ),
                Column::Flat(
                    FlatColumn::try_new(
                        FlatData::Utf8(
                            Utf8Data::try_from_slices(inputs.iter().map(String::as_str)).unwrap(),
                        ),
                        None,
                    )
                    .unwrap(),
                ),
            ],
            n,
        )
        .unwrap();

        let old_pack_id = [0x11u8; 16];
        let new_pack_id = [0x22u8; 16];
        let pack_opts = PackWriteOptions {
            target_frame_raw_bytes: 16 * 1024,
            ..test_pack_opts()
        };
        let pb = ChunkPackBuilder::new_streaming(
            old_pack_id,
            pack_opts,
            std::io::Cursor::new(Vec::new()),
        )
        .unwrap();
        let mut w_opts = test_spans_options(WriteProfile::L1Compact);
        w_opts.sort_cols = vec![0];
        w_opts.row_group_size = 12;
        w_opts.mini_block_size = 6;
        let mut writer = StatamWriter::new_with_owned_pack(
            std::io::Cursor::new(Vec::new()),
            Arc::clone(&schema),
            w_opts,
            Some(pb),
        )
        .unwrap();
        writer.write_batch(&batch).unwrap();
        let (old_statam_cursor, _, owned_pack) = writer.finish_into_inner().unwrap();
        let (old_pack_cursor, _) = owned_pack.unwrap().finish_into_inner().unwrap();
        let old_statam_bytes = old_statam_cursor.into_inner();
        let old_pack_bytes = old_pack_cursor.into_inner();

        let mut seen_surviving_rows = 0usize;
        let (new_statam_cursor, new_pack_cursor_opt, stats) = rewrite_excluding_streaming(
            Arc::new(SliceReader::new(old_statam_bytes.clone())),
            Some((
                old_pack_id,
                Arc::new(SliceReader::new(old_pack_bytes.clone())),
            )),
            new_pack_id,
            None,
            std::io::Cursor::new(Vec::new()),
            Some(std::io::Cursor::new(Vec::new())),
            None,
            &mut |rg_batch| {
                let col = rg_batch.column_by_name("user_id").unwrap();
                let mut bm = Bitmap::new_zeroed(rg_batch.raw_len());
                for r in 0..rg_batch.raw_len() {
                    if let statam_column::ScalarValue::Utf8(u) = col.get_scalar(r).unwrap()
                        && u.starts_with("erase_")
                    {
                        bm.set(r, true).unwrap();
                    }
                }
                Ok(bm)
            },
            &mut |surv_batch| {
                seen_surviving_rows += surv_batch.num_rows();
                Ok(())
            },
        )
        .unwrap();

        assert_eq!(stats.input_rows, 30);
        assert_eq!(stats.surviving_rows, 15);
        assert_eq!(stats.excluded_rows, 15);
        assert_eq!(seen_surviving_rows, 15);
        assert_eq!(stats.new_pack_id, Some(new_pack_id));
        assert!(stats.statam_stats.is_some());
        assert!(stats.pack_stats.is_some());
        assert!(stats.frames_copied_verbatim >= 1);
        assert!(stats.frames_rewritten >= 1);
        assert!(stats.frames_dropped >= 1);
        assert!(stats.chunks_purged >= 15);

        let new_statam_bytes = new_statam_cursor.into_inner();
        let new_pack_bytes = new_pack_cursor_opt.unwrap().into_inner();

        // 0-byte erasure proof across BOTH raw files.
        let erased_needles: [&[u8]; 4] = [
            b"SECRET_MIXED_ERASED_",
            b"SECRET_DEAD_FRAME_",
            b"erase_mix_",
            b"erase_dead_",
        ];
        for needle in erased_needles {
            assert!(memmem::find(&new_statam_bytes, needle).is_none());
            assert!(memmem::find(&new_pack_bytes, needle).is_none());
        }

        // Whole-file + sibling pack integrity verification + decompressed frame/block scan.
        let new_pr =
            Arc::new(ChunkPackReader::open(Arc::new(SliceReader::new(new_pack_bytes))).unwrap());
        assert_ne!(
            new_pr.postscript().flags & (PACK_FLAG_TOC_LZ4 | PACK_FLAG_TOC_ZSTD),
            0,
            "rewritten pack must retain compressed TOC flag"
        );
        for fid in 0..new_pr.toc().frames.len() as u32 {
            let dec = new_pr.read_frame_decompressed(fid).unwrap();
            for needle in erased_needles {
                assert!(memmem::find(&dec, needle).is_none());
            }
        }
        let mut resolver = InMemoryPackResolver::new();
        resolver.insert(new_pack_id, Arc::clone(&new_pr));
        let new_reader = StatamReader::open(
            Arc::new(SliceReader::new(new_statam_bytes.clone())),
            Some(Arc::new(resolver)),
        )
        .unwrap();
        new_reader
            .verify_full_with_pack(Some((new_pack_id, &new_pr)), 15)
            .unwrap();
        for blk in &new_reader.meta().block_dir {
            if blk.stored_len > 0 {
                let s = blk.offset as usize;
                let e = s + BLOCK_FRAME_HEADER_LEN + blk.stored_len as usize;
                let (_, _, body) =
                    read_framed_block(&new_statam_bytes[s..e], MAX_BLOCK_RAW_BYTES).unwrap();
                for needle in erased_needles {
                    assert!(memmem::find(&body, needle).is_none());
                }
            }
        }

        let scanned = new_reader.scan(&ScanRequest::default()).unwrap();
        let mut actual_inputs = Vec::new();
        for b in &scanned {
            let col = b.column_by_name("input").unwrap();
            for r in 0..b.num_rows() {
                if let statam_column::ScalarValue::Utf8(s) = col.get_scalar(r).unwrap() {
                    actual_inputs.push(s);
                }
            }
        }
        let expected_inputs: Vec<String> = users
            .iter()
            .zip(inputs.iter())
            .filter(|(u, _)| !u.starts_with("erase_"))
            .map(|(_, inp)| inp.clone())
            .collect();
        assert_eq!(actual_inputs, expected_inputs);

        // Early exit when surviving_rows == 0.
        let mut cb_called = false;
        let (_, _, zero_stats) = rewrite_excluding_streaming(
            Arc::new(SliceReader::new(old_statam_bytes.clone())),
            Some((
                old_pack_id,
                Arc::new(SliceReader::new(old_pack_bytes.clone())),
            )),
            [0x33u8; 16],
            None,
            std::io::Cursor::new(Vec::new()),
            Some(std::io::Cursor::new(Vec::new())),
            None,
            &mut |rg_batch| Ok(Bitmap::new_ones(rg_batch.raw_len())),
            &mut |_| {
                cb_called = true;
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(zero_stats.surviving_rows, 0);
        assert_eq!(zero_stats.excluded_rows, 30);
        assert!(zero_stats.statam_stats.is_none());
        assert!(zero_stats.pack_stats.is_none());
        assert!(zero_stats.new_pack_id.is_none());
        assert!(!cb_called);

        // CancelToken mid-rewrite returns Cancelled.
        let cancel = CancelToken::new();
        let mut seen_rgs = 0usize;
        let err = rewrite_excluding_streaming(
            Arc::new(SliceReader::new(old_statam_bytes)),
            Some((old_pack_id, Arc::new(SliceReader::new(old_pack_bytes)))),
            [0x44u8; 16],
            None,
            std::io::Cursor::new(Vec::new()),
            Some(std::io::Cursor::new(Vec::new())),
            Some(&cancel),
            &mut |rg_batch| {
                seen_rgs += 1;
                if seen_rgs == 1 {
                    cancel.cancel();
                }
                Ok(Bitmap::new_zeroed(rg_batch.raw_len()))
            },
            &mut |_| Ok(()),
        )
        .unwrap_err();
        assert!(matches!(err, StatamError::Cancelled));
    }

    #[test]
    fn rewrite_streaming_zero_live_chunks_drops_pack() {
        let schema = Schema::try_new_arc(vec![
            Field::new("start_time", DataType::TimestampNs { utc: true }, false),
            Field::new("user_id", DataType::Utf8, false),
            Field::new("input", DataType::Utf8, true),
        ])
        .unwrap();

        let batch = Batch::try_new_all(
            Arc::clone(&schema),
            vec![
                Column::Flat(
                    FlatColumn::try_new(
                        FlatData::TimestampNs {
                            values: vec![10, 20],
                            utc: true,
                        },
                        None,
                    )
                    .unwrap(),
                ),
                Column::Flat(
                    FlatColumn::try_new(
                        FlatData::Utf8(Utf8Data::try_from_slices(["keep", "erase"]).unwrap()),
                        None,
                    )
                    .unwrap(),
                ),
                Column::Flat(
                    FlatColumn::try_new(
                        FlatData::Utf8(
                            Utf8Data::try_from_slices(["tiny_inline", &"ERASE_EXT_".repeat(500)])
                                .unwrap(),
                        ),
                        None,
                    )
                    .unwrap(),
                ),
            ],
            2,
        )
        .unwrap();

        let old_pack_id = [0x91u8; 16];
        let pb = ChunkPackBuilder::new_streaming(
            old_pack_id,
            test_pack_opts(),
            std::io::Cursor::new(Vec::new()),
        )
        .unwrap();
        let mut writer = StatamWriter::new_with_owned_pack(
            std::io::Cursor::new(Vec::new()),
            Arc::clone(&schema),
            test_spans_options(WriteProfile::L1Compact),
            Some(pb),
        )
        .unwrap();
        writer.write_batch(&batch).unwrap();
        let (old_statam_c, _, owned_pack) = writer.finish_into_inner().unwrap();
        let (old_pack_c, _) = owned_pack.unwrap().finish_into_inner().unwrap();

        let (new_statam_c, _pack_out, stats) = rewrite_excluding_streaming(
            Arc::new(SliceReader::new(old_statam_c.into_inner())),
            Some((
                old_pack_id,
                Arc::new(SliceReader::new(old_pack_c.into_inner())),
            )),
            [0x92u8; 16],
            None,
            std::io::Cursor::new(Vec::new()),
            Some(std::io::Cursor::new(Vec::new())),
            None,
            &mut |_| Ok(Bitmap::from_bools(&[false, true])),
            &mut |_| Ok(()),
        )
        .unwrap();

        assert_eq!(stats.surviving_rows, 1);
        assert_eq!(stats.excluded_rows, 1);
        assert!(stats.pack_stats.is_none());
        assert!(stats.new_pack_id.is_none());
        assert!(stats.frames_dropped >= 1);
        assert!(stats.chunks_purged >= 1);

        let new_bytes = new_statam_c.into_inner();
        assert!(memmem::find(&new_bytes, b"ERASE_EXT_").is_none());
        let reader = StatamReader::open(Arc::new(SliceReader::new(new_bytes)), None).unwrap();
        assert!(reader.meta().schema_meta.pack_ids.is_empty());
        reader.verify_full_with_pack(None, 1).unwrap();
    }

    #[test]
    fn rewrite_streaming_discards_dict_and_rewrites_l0_without_pack() {
        let schema = Schema::try_new_arc(vec![
            Field::new("trace_id", DataType::FixedBytes16, false),
            Field::new("start_time", DataType::TimestampNs { utc: true }, false),
            Field::new("user_id", DataType::Utf8, true),
            Field::new("input", DataType::Utf8, true),
        ])
        .unwrap();
        let l0_batch = Batch::try_new_all(
            Arc::clone(&schema),
            vec![
                Column::Flat(
                    FlatColumn::try_new(FlatData::FixedBytes16(vec![[1u8; 16], [2u8; 16]]), None)
                        .unwrap(),
                ),
                Column::Flat(
                    FlatColumn::try_new(
                        FlatData::TimestampNs {
                            values: vec![100, 200],
                            utc: true,
                        },
                        None,
                    )
                    .unwrap(),
                ),
                Column::Flat(
                    FlatColumn::try_new(
                        FlatData::Utf8(Utf8Data::try_from_slices(["keep_u", "erase_u"]).unwrap()),
                        None,
                    )
                    .unwrap(),
                ),
                Column::Flat(
                    FlatColumn::try_new(
                        FlatData::Utf8(
                            Utf8Data::try_from_slices([
                                format!("KEEP_L0_{}", "k".repeat(4096)).as_str(),
                                format!("ERASE_L0_{}", "e".repeat(4096)).as_str(),
                            ])
                            .unwrap(),
                        ),
                        None,
                    )
                    .unwrap(),
                ),
            ],
            2,
        )
        .unwrap();
        let mut l0_writer = StatamWriter::new_with_owned_pack(
            std::io::Cursor::new(Vec::new()),
            Arc::clone(&schema),
            test_spans_options(WriteProfile::L0Fast),
            None::<ChunkPackBuilder<std::io::Cursor<Vec<u8>>>>,
        )
        .unwrap();
        l0_writer.write_batch(&l0_batch).unwrap();
        let (l0_old_c, _, _) = l0_writer.finish_into_inner().unwrap();

        let (l0_new_c, l0_pack_out, l0_stats) =
            rewrite_excluding_streaming::<_, std::io::Cursor<Vec<u8>>, _, _>(
                Arc::new(SliceReader::new(l0_old_c.into_inner())),
                None,
                [0xA1u8; 16],
                None,
                std::io::Cursor::new(Vec::new()),
                None,
                None,
                &mut |_| Ok(Bitmap::from_bools(&[false, true])),
                &mut |_| Ok(()),
            )
            .unwrap();
        assert!(l0_pack_out.is_none());
        assert_eq!(l0_stats.surviving_rows, 1);
        assert_eq!(l0_stats.excluded_rows, 1);
        let l0_new_bytes = l0_new_c.into_inner();
        assert!(memmem::find(&l0_new_bytes, b"ERASE_L0_").is_none());
        let l0_reader = StatamReader::open(Arc::new(SliceReader::new(l0_new_bytes)), None).unwrap();
        l0_reader.verify_full_with_pack(None, 1).unwrap();

        // Dict-trained L1 pack: dict section unconditionally discarded, 0 verbatim dict frames.
        let rows = 300usize;
        let tids: Vec<[u8; 16]> = (0..rows)
            .map(|i| {
                let mut b = [0u8; 16];
                b[..8].copy_from_slice(&(i as u64).to_le_bytes());
                b
            })
            .collect();
        let ts: Vec<i64> = (0..rows).map(|i| 1_000_000 + i as i64).collect();
        let users: Vec<String> = (0..rows)
            .map(|i| if i == 0 { "erase_dict" } else { "keep_dict" }.to_owned())
            .collect();
        let inputs: Vec<String> = (0..rows)
            .map(|i| {
                let marker = if i == 0 {
                    "DICT_ERASE_SECRET_TOKEN"
                } else {
                    "DICT_KEEP_COMMON_PREFIX"
                };
                format!(
                    "{{\"role\":\"user\",\"idx\":{i},\"tag\":\"{marker}\",\"body\":\"{}\"}}",
                    "abcdefghij".repeat(800)
                )
            })
            .collect();
        let dict_batch = Batch::try_new_all(
            Arc::clone(&schema),
            vec![
                Column::Flat(FlatColumn::try_new(FlatData::FixedBytes16(tids), None).unwrap()),
                Column::Flat(
                    FlatColumn::try_new(
                        FlatData::TimestampNs {
                            values: ts,
                            utc: true,
                        },
                        None,
                    )
                    .unwrap(),
                ),
                Column::Flat(
                    FlatColumn::try_new(
                        FlatData::Utf8(
                            Utf8Data::try_from_slices(users.iter().map(String::as_str)).unwrap(),
                        ),
                        None,
                    )
                    .unwrap(),
                ),
                Column::Flat(
                    FlatColumn::try_new(
                        FlatData::Utf8(
                            Utf8Data::try_from_slices(inputs.iter().map(String::as_str)).unwrap(),
                        ),
                        None,
                    )
                    .unwrap(),
                ),
            ],
            rows,
        )
        .unwrap();

        let old_pack_id = [0xD1u8; 16];
        let mut dict_pb = ChunkPackBuilder::new_with_dict(old_pack_id, test_pack_opts());
        let mut dict_opts = test_spans_options(WriteProfile::L1Compact);
        dict_opts.pack_id = Some(old_pack_id);
        let mut old_s = Vec::new();
        {
            let mut w = StatamWriter::new(
                std::io::Cursor::new(&mut old_s),
                Arc::clone(&schema),
                dict_opts,
                Some(&mut dict_pb),
            )
            .unwrap();
            w.write_batch(&dict_batch).unwrap();
            w.finish().unwrap();
        }
        let mut old_p = Vec::new();
        dict_pb.finish(&mut old_p).unwrap();
        let old_pr = ChunkPackReader::open(Arc::new(SliceReader::new(old_p.clone()))).unwrap();
        #[cfg(not(miri))]
        assert!(old_pr.postscript().dict_len > 0);

        let (new_s_c, new_p_opt, stats) = rewrite_excluding_streaming(
            Arc::new(SliceReader::new(old_s)),
            Some((old_pack_id, Arc::new(SliceReader::new(old_p)))),
            [0xD2u8; 16],
            None,
            std::io::Cursor::new(Vec::new()),
            Some(std::io::Cursor::new(Vec::new())),
            None,
            &mut |b| {
                let mut bm = Bitmap::new_zeroed(b.raw_len());
                if b.raw_len() > 0 {
                    let _ = bm.set(0, true);
                }
                Ok(bm)
            },
            &mut |_| Ok(()),
        )
        .unwrap();
        assert_eq!(stats.surviving_rows, (rows - 1) as u64);
        assert_eq!(stats.excluded_rows, 1);
        #[cfg(not(miri))]
        assert_eq!(stats.frames_copied_verbatim, 0);
        let new_p_bytes = new_p_opt.unwrap().into_inner();
        let new_pr =
            ChunkPackReader::open(Arc::new(SliceReader::new(new_p_bytes.clone()))).unwrap();
        assert_eq!(new_pr.postscript().flags & PACK_FLAG_HAS_DICT, 0);
        assert_eq!(new_pr.postscript().dict_len, 0);
        assert_eq!(new_pr.postscript().dict_off, 0);
        assert!(
            new_pr
                .toc()
                .frames
                .iter()
                .all(|f| (f.flags & PACK_FRAME_FLAG_USES_DICT) == 0)
        );
        assert!(memmem::find(&new_p_bytes, b"DICT_ERASE_SECRET_TOKEN").is_none());
        for fid in 0..new_pr.toc().frames.len() as u32 {
            let dec = new_pr.read_frame_decompressed(fid).unwrap();
            assert!(memmem::find(&dec, b"DICT_ERASE_SECRET_TOKEN").is_none());
        }
        let new_sr =
            StatamReader::open(Arc::new(SliceReader::new(new_s_c.into_inner())), None).unwrap();
        new_sr
            .verify_full_with_pack(Some(([0xD2u8; 16], &new_pr)), (rows - 1) as u64)
            .unwrap();
    }

    #[test]
    fn pass26_rewrite_superframe_zero_trigram_leak_and_no_hash_table_verbatim_copy() {
        let schema = Schema::try_new_arc(vec![
            Field::new("user_id", DataType::Utf8, false),
            Field::new("input", DataType::Utf8, true),
        ])
        .unwrap();

        let old_pack_id = [0xE1u8; 16];
        let mut pb = ChunkPackBuilder::new(
            old_pack_id,
            PackWriteOptions {
                codec: Codec::Lz4,
                zstd_level: 1,
                target_frame_raw_bytes: 128 * 1024,
                enable_trigram_skip: true,
                compress_toc_lz4: true,
                write_threads: 1,
                emit_hash_table: false,
            },
        );
        let mut opts = test_spans_options(WriteProfile::L1Compact);
        opts.pack_id = Some(old_pack_id);

        let n_rows = 240usize;
        let users: Vec<String> = (0..n_rows)
            .map(|i| {
                if i == 0 {
                    "u_dead".to_owned()
                } else {
                    "u_live".to_owned()
                }
            })
            .collect();
        let mut rng_h = 0x1111_2222_3333_4444u64;
        let words_h = [
            "alpha", "bravo", "charlie", "delta", "echo", "foxtrot", "golf", "hotel", "india",
            "juliet", "kilo", "lima", "mike", "november", "oscar", "papa", "quebec", "romeo",
            "sierra", "tango", "uniform", "victor", "whiskey", "yankee",
        ];
        let mut word_tail = |count: usize| -> String {
            let mut s = String::with_capacity(count * 8);
            for _ in 0..count {
                rng_h = rng_h
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                s.push_str(words_h[((rng_h >> 48) as usize) % words_h.len()]);
                s.push(' ');
            }
            s
        };
        let inputs: Vec<String> = (0..n_rows)
            .map(|i| {
                if i == 0 {
                    format!("ERASED_HASHLESS_SECRET_{i:04}_{}", word_tail(280))
                } else {
                    format!("LIVE_HASHLESS_PAYLOAD_{i:04}_{}", word_tail(280))
                }
            })
            .collect();
        let batch = Batch::try_new_all(
            Arc::clone(&schema),
            vec![
                Column::Flat(
                    FlatColumn::try_new(
                        FlatData::Utf8(
                            Utf8Data::try_from_slices(users.iter().map(String::as_str)).unwrap(),
                        ),
                        None,
                    )
                    .unwrap(),
                ),
                Column::Flat(
                    FlatColumn::try_new(
                        FlatData::Utf8(
                            Utf8Data::try_from_slices(inputs.iter().map(String::as_str)).unwrap(),
                        ),
                        None,
                    )
                    .unwrap(),
                ),
            ],
            n_rows,
        )
        .unwrap();

        let mut old_s = Vec::new();
        {
            let mut w = StatamWriter::new(
                std::io::Cursor::new(&mut old_s),
                Arc::clone(&schema),
                opts,
                Some(&mut pb),
            )
            .unwrap();
            w.write_batch(&batch).unwrap();
            w.finish().unwrap();
        }
        let mut old_p = Vec::new();
        pb.finish(&mut old_p).unwrap();
        let old_pr = ChunkPackReader::open(Arc::new(SliceReader::new(old_p.clone()))).unwrap();
        assert_eq!(old_pr.postscript().hash_table_off, 0);
        assert!(old_pr.toc().frames.len() >= 3);

        let (new_s_c, new_p_opt, stats) = rewrite_excluding_streaming(
            Arc::new(SliceReader::new(old_s)),
            Some((old_pack_id, Arc::new(SliceReader::new(old_p)))),
            [0xE2u8; 16],
            None,
            std::io::Cursor::new(Vec::new()),
            Some(std::io::Cursor::new(Vec::new())),
            None,
            &mut |b| {
                let mut bm = Bitmap::new_zeroed(b.raw_len());
                if b.raw_len() > 0 {
                    let _ = bm.set(0, true);
                }
                Ok(bm)
            },
            &mut |_| Ok(()),
        )
        .unwrap();
        assert_eq!(stats.excluded_rows, 1);
        assert!(
            stats.frames_copied_verbatim >= 1,
            "surviving single-frame groups must still copy verbatim when emit_hash_table == false"
        );
        let new_p_bytes = new_p_opt.unwrap().into_inner();
        assert!(memmem::find(&new_p_bytes, b"ERASED_HASHLESS_SECRET").is_none());
        let new_pr = ChunkPackReader::open(Arc::new(SliceReader::new(new_p_bytes))).unwrap();
        assert!(
            crate::payload::search::pack_short_circuits_all(
                &new_pr,
                b"ERASED_HASHLESS_SECRET",
                false
            )
            .unwrap()
        );
        let new_sr =
            StatamReader::open(Arc::new(SliceReader::new(new_s_c.into_inner())), None).unwrap();
        new_sr
            .verify_full_with_pack(Some(([0xE2u8; 16], &new_pr)), (n_rows - 1) as u64)
            .unwrap();

        // 2. Super-frame (`frame_span = 4`) zero-trigram-leak.
        let mut rng = 0xfeed_2626_aaaa_5555u64;
        let alpha = b"abcdefghijklmnoprstuvwy";
        let vocab: Vec<String> = (0..1_800)
            .map(|_| {
                let mut w = String::with_capacity(10);
                for _ in 0..10 {
                    rng = rng
                        .wrapping_mul(6364136223846793005)
                        .wrapping_add(1442695040888963407);
                    w.push(alpha[((rng >> 48) as usize) % alpha.len()] as char);
                }
                w
            })
            .collect();
        let mut next_word = || -> &str {
            rng = rng
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            &vocab[((rng >> 48) as usize) % vocab.len()]
        };

        let sf_old_id = [0xE3u8; 16];
        let mut sf_pb = ChunkPackBuilder::new(
            sf_old_id,
            PackWriteOptions {
                codec: Codec::Lz4,
                zstd_level: 1,
                target_frame_raw_bytes: crate::payload::pack::DEFAULT_TARGET_FRAME_RAW_BYTES,
                enable_trigram_skip: true,
                compress_toc_lz4: true,
                write_threads: 1,
                emit_hash_table: false,
            },
        );
        let sf_rows = 950usize;
        let erased_row = 780usize;
        let sf_users: Vec<String> = (0..sf_rows)
            .map(|i| {
                if i == erased_row {
                    "u_sf_dead".to_owned()
                } else {
                    "u_sf_live".to_owned()
                }
            })
            .collect();
        let common = [
            "the ", "and ", "that ", "with ", "from ", "this ", "have ", "were ", "into ", "over ",
            "also ", "some ",
        ];
        let sf_inputs: Vec<String> = (0..sf_rows)
            .map(|i| {
                let mut doc = String::with_capacity(3_600);
                for j in 0..240usize {
                    doc.push_str(common[(i + j) % common.len()]);
                    doc.push_str(next_word());
                    doc.push(' ');
                }
                if i == erased_row {
                    doc.push_str("ZXQ_ERASED_SUPERFRAME_SECRET_991");
                }
                doc
            })
            .collect();
        let sf_batch = Batch::try_new_all(
            Arc::clone(&schema),
            vec![
                Column::Flat(
                    FlatColumn::try_new(
                        FlatData::Utf8(
                            Utf8Data::try_from_slices(sf_users.iter().map(String::as_str)).unwrap(),
                        ),
                        None,
                    )
                    .unwrap(),
                ),
                Column::Flat(
                    FlatColumn::try_new(
                        FlatData::Utf8(
                            Utf8Data::try_from_slices(sf_inputs.iter().map(String::as_str))
                                .unwrap(),
                        ),
                        None,
                    )
                    .unwrap(),
                ),
            ],
            sf_rows,
        )
        .unwrap();

        let mut sf_opts = test_spans_options(WriteProfile::L1Compact);
        sf_opts.pack_id = Some(sf_old_id);
        let mut sf_old_s = Vec::new();
        {
            let mut w = StatamWriter::new(
                std::io::Cursor::new(&mut sf_old_s),
                Arc::clone(&schema),
                sf_opts,
                Some(&mut sf_pb),
            )
            .unwrap();
            w.write_batch(&sf_batch).unwrap();
            w.finish().unwrap();
        }
        let mut sf_old_p_raw = Vec::new();
        sf_pb.finish(&mut sf_old_p_raw).unwrap();
        let sf_old_p = crate::payload::pack::tests::rewrite_pack_ts02_with_frame_span_for_test(
            &sf_old_p_raw,
            4,
        );

        let sf_old_pr =
            ChunkPackReader::open(Arc::new(SliceReader::new(sf_old_p.clone()))).unwrap();
        let sf_old_ts = sf_old_pr.trigram_section_cached().unwrap();
        assert!(sf_old_ts.group_frame_spans.contains(&4));
        let all_cids: Vec<u32> = (0..sf_old_pr.toc().chunks.len() as u32).collect();
        let all_chunks = sf_old_pr.read_chunks(&all_cids).unwrap();
        let erased_cid = all_chunks
            .iter()
            .find_map(|(&cid, bytes)| {
                memmem::find(bytes, b"ZXQ_ERASED_SUPERFRAME_SECRET_991").map(|_| cid)
            })
            .expect("erased secret chunk must exist in original pack");
        let erased_fid = sf_old_pr.toc().chunks[erased_cid as usize].frame_id;
        assert!(sf_old_ts.group_frame_span(erased_fid as usize) > 1);
        assert!(
            !crate::payload::search::pack_short_circuits_all(
                &sf_old_pr,
                b"ZXQ_ERASED_SUPERFRAME_SECRET_991",
                false
            )
            .unwrap()
        );

        let (sf_new_s, sf_new_p_opt, sf_stats) = rewrite_excluding_streaming(
            Arc::new(SliceReader::new(sf_old_s)),
            Some((sf_old_id, Arc::new(SliceReader::new(sf_old_p)))),
            [0xE4u8; 16],
            None,
            std::io::Cursor::new(Vec::new()),
            Some(std::io::Cursor::new(Vec::new())),
            None,
            &mut |b| {
                let mut bm = Bitmap::new_zeroed(b.raw_len());
                for r in 0..b.raw_len() {
                    if matches!(
                        b.column(0).and_then(|c| c.get_scalar(r).ok()),
                        Some(statam_column::ScalarValue::Utf8(ref u)) if u == "u_sf_dead"
                    ) {
                        let _ = bm.set(r, true);
                    }
                }
                Ok(bm)
            },
            &mut |_| Ok(()),
        )
        .unwrap();
        assert_eq!(sf_stats.excluded_rows, 1);
        let sf_new_p_bytes = sf_new_p_opt.unwrap().into_inner();
        assert!(memmem::find(&sf_new_p_bytes, b"ZXQ_ERASED_SUPERFRAME_SECRET_991").is_none());
        let sf_new_pr = ChunkPackReader::open(Arc::new(SliceReader::new(sf_new_p_bytes))).unwrap();
        assert!(
            crate::payload::search::pack_short_circuits_all(
                &sf_new_pr,
                b"ZXQ_ERASED_SUPERFRAME_SECRET_991",
                false
            )
            .unwrap(),
            "rewrite must NEVER leak erased super-frame trigrams through surviving sibling frames"
        );
        let sf_new_sr =
            StatamReader::open(Arc::new(SliceReader::new(sf_new_s.into_inner())), None).unwrap();
        sf_new_sr
            .verify_full_with_pack(Some(([0xE4u8; 16], &sf_new_pr)), (sf_rows - 1) as u64)
            .unwrap();
    }

    #[test]
    fn m1_rewrite_excluding_streaming_preserves_caller_write_options_and_metadata() {
        let schema = Schema::try_new_arc(vec![
            Field::new("custom_key", DataType::Utf8, false),
            Field::new("hot_col", DataType::I64, false),
            Field::new("cold_col", DataType::I64, false),
            Field::new("blob_col", DataType::Utf8, true),
        ])
        .unwrap();

        let n = 12usize;
        let keys: Vec<String> = (0..n)
            .map(|i| {
                if i < 6 {
                    format!("live_k_{i}")
                } else {
                    format!("dead_k_{i}")
                }
            })
            .collect();
        let hot: Vec<i64> = (0..n as i64).collect();
        let cold: Vec<i64> = (0..n as i64).map(|i| i * 100).collect();
        let blobs: Vec<String> = (0..n)
            .map(|i| {
                if i < 6 {
                    format!("LIVE_BLOB_{i:02}_{}", "a".repeat(5_000))
                } else {
                    format!("EXCLUDED_BLOB_{i:02}_{}", "z".repeat(5_000))
                }
            })
            .collect();

        let batch = Batch::try_new_all(
            Arc::clone(&schema),
            vec![
                Column::Flat(
                    FlatColumn::try_new(
                        FlatData::Utf8(
                            Utf8Data::try_from_slices(keys.iter().map(String::as_str)).unwrap(),
                        ),
                        None,
                    )
                    .unwrap(),
                ),
                Column::Flat(FlatColumn::try_new(FlatData::I64(hot), None).unwrap()),
                Column::Flat(FlatColumn::try_new(FlatData::I64(cold), None).unwrap()),
                Column::Flat(
                    FlatColumn::try_new(
                        FlatData::Utf8(
                            Utf8Data::try_from_slices(blobs.iter().map(String::as_str)).unwrap(),
                        ),
                        None,
                    )
                    .unwrap(),
                ),
            ],
            n,
        )
        .unwrap();

        let old_pack_id = [0xC1u8; 16];
        let mut pb = ChunkPackBuilder::new(old_pack_id, test_pack_opts());
        let mut init_opts = WriteOptions::with_profile(WriteProfile::L1Compact);
        init_opts.payload_cols = vec!["blob_col".to_owned()];
        init_opts.bloom_cols = vec!["custom_key".to_owned(), "cold_col".to_owned()];
        // Non-"trace_id" hot bloom priority: `custom_key` is primary (offset 0), `cold_col` is secondary.
        init_opts.hot_bloom_cols = vec!["custom_key".to_owned(), "cold_col".to_owned()];
        init_opts.core_layout = vec![
            CoreLayoutItem::Column("cold_col".to_owned()),
            CoreLayoutItem::Column("hot_col".to_owned()),
        ];
        init_opts
            .file_metadata
            .insert("tenant.kind".to_owned(), "custom_events".to_owned());
        init_opts.pack_id = Some(old_pack_id);

        let mut old_s = Vec::new();
        {
            let mut w = StatamWriter::new(
                std::io::Cursor::new(&mut old_s),
                Arc::clone(&schema),
                init_opts.clone(),
                Some(&mut pb),
            )
            .unwrap();
            w.write_batch(&batch).unwrap();
            w.finish().unwrap();
        }
        let mut old_p = Vec::new();
        pb.finish(&mut old_p).unwrap();

        // 1. Caller passes `Some(opts)` WITHOUT `payload_cols` (intentionally omitted!) but with
        //    custom `core_layout` and `file_metadata`: `rewrite_excluding_streaming` MUST force
        //    `payload_cols` to `["blob_col"]` AND preserve `core_layout` / `file_metadata`.
        let mut caller_opts = WriteOptions::with_profile(WriteProfile::L1Compact);
        caller_opts.core_layout = vec![
            CoreLayoutItem::Column("cold_col".to_owned()),
            CoreLayoutItem::Column("hot_col".to_owned()),
        ];
        caller_opts
            .file_metadata
            .insert("tenant.kind".to_owned(), "custom_events".to_owned());
        caller_opts.hot_bloom_cols = vec!["custom_key".to_owned()];
        caller_opts
            .locality_overrides
            .insert("custom_key".to_owned(), LocalityGroup::ExternalPayload);

        let (new_s_c, new_p_opt, stats) = rewrite_excluding_streaming(
            Arc::new(SliceReader::new(old_s.clone())),
            Some((old_pack_id, Arc::new(SliceReader::new(old_p.clone())))),
            [0xC2u8; 16],
            Some(caller_opts),
            std::io::Cursor::new(Vec::new()),
            Some(std::io::Cursor::new(Vec::new())),
            None,
            &mut |b| {
                let mut bm = Bitmap::new_zeroed(b.raw_len());
                for r in 0..b.raw_len() {
                    if matches!(
                        b.column_by_name("custom_key").unwrap().get_scalar(r).unwrap(),
                        statam_column::ScalarValue::Utf8(ref k) if k.starts_with("dead_k_")
                    ) {
                        let _ = bm.set(r, true);
                    }
                }
                Ok(bm)
            },
            &mut |_| Ok(()),
        )
        .unwrap();

        assert_eq!(stats.surviving_rows, 6);
        assert_eq!(stats.excluded_rows, 6);
        assert!(stats.frames_copied_verbatim >= 1);
        let new_s_bytes = new_s_c.into_inner();
        let new_p_bytes = new_p_opt.unwrap().into_inner();
        assert!(memmem::find(&new_s_bytes, b"EXCLUDED_BLOB_").is_none());
        assert!(memmem::find(&new_s_bytes, b"dead_k_").is_none());
        assert!(memmem::find(&new_p_bytes, b"EXCLUDED_BLOB_").is_none());

        let new_pr =
            Arc::new(ChunkPackReader::open(Arc::new(SliceReader::new(new_p_bytes))).unwrap());
        let mut resolver = InMemoryPackResolver::new();
        resolver.insert([0xC2u8; 16], Arc::clone(&new_pr));
        let new_sr = StatamReader::open(
            Arc::new(SliceReader::new(new_s_bytes)),
            Some(Arc::new(resolver)),
        )
        .unwrap();
        let new_meta = new_sr.meta();
        assert_eq!(
            new_meta.col_dir[0].locality_group,
            LocalityGroup::Core,
            "caller locality_overrides trying to promote non-payload column to ExternalPayload must be stripped"
        );
        assert_eq!(
            new_meta.col_dir[3].locality_group,
            LocalityGroup::ExternalPayload,
            "caller write_options missing payload_cols must still preserve ExternalPayload"
        );
        new_sr
            .verify_full_with_pack(Some(([0xC2u8; 16], &new_pr)), 6)
            .unwrap();
        assert_eq!(
            new_meta
                .schema_meta
                .schema
                .metadata()
                .get("tenant.kind")
                .map(String::as_str),
            Some("custom_events")
        );
        // `core_layout` put `cold_col` (col 2) before `hot_col` (col 1) before `custom_key` (col 0).
        let off_cold = new_meta.rg_blocks(2, 0)[0].offset;
        let off_hot = new_meta.rg_blocks(1, 0)[0].offset;
        let off_key = new_meta.rg_blocks(0, 0)[0].offset;
        assert!(off_cold < off_hot && off_hot < off_key);

        // 2. `write_options: None` derives `hot_bloom_cols` from `COL_FLAG_BLOOM_IN_HOT_TAIL`
        //    sorted by `bloom_offset` ascending (zero `"trace_id"` hardcoding) and preserves `file_metadata`.
        let old_reader =
            StatamReader::open(Arc::new(SliceReader::new(old_s.clone())), None).unwrap();
        let derived = derive_write_options_from_meta(old_reader.meta());
        assert_eq!(derived.hot_bloom_cols, vec!["custom_key", "cold_col"]);
        assert_eq!(
            derived.file_metadata.get("tenant.kind").map(String::as_str),
            Some("custom_events")
        );
        assert_eq!(derived.payload_cols, vec!["blob_col"]);

        let (none_s_c, none_p_opt, none_stats) = rewrite_excluding_streaming(
            Arc::new(SliceReader::new(old_s)),
            Some((old_pack_id, Arc::new(SliceReader::new(old_p)))),
            [0xC3u8; 16],
            None,
            std::io::Cursor::new(Vec::new()),
            Some(std::io::Cursor::new(Vec::new())),
            None,
            &mut |b| {
                let mut bm = Bitmap::new_zeroed(b.raw_len());
                for r in 0..b.raw_len() {
                    if matches!(
                        b.column_by_name("custom_key").unwrap().get_scalar(r).unwrap(),
                        statam_column::ScalarValue::Utf8(ref k) if k.starts_with("dead_k_")
                    ) {
                        let _ = bm.set(r, true);
                    }
                }
                Ok(bm)
            },
            &mut |_| Ok(()),
        )
        .unwrap();
        assert_eq!(none_stats.surviving_rows, 6);
        let none_pr = Arc::new(
            ChunkPackReader::open(Arc::new(SliceReader::new(none_p_opt.unwrap().into_inner())))
                .unwrap(),
        );
        let none_sr =
            StatamReader::open(Arc::new(SliceReader::new(none_s_c.into_inner())), None).unwrap();
        none_sr
            .verify_full_with_pack(Some(([0xC3u8; 16], &none_pr)), 6)
            .unwrap();
        assert_eq!(
            none_sr
                .meta()
                .schema_meta
                .schema
                .metadata()
                .get("tenant.kind")
                .map(String::as_str),
            Some("custom_events")
        );
        assert_ne!(
            none_sr.meta().col_dir[0].col_flags & COL_FLAG_BLOOM_IN_HOT_TAIL,
            0
        );
        assert_eq!(none_sr.meta().col_dir[0].bloom_offset, 0);
        assert_ne!(
            none_sr.meta().col_dir[2].col_flags & COL_FLAG_BLOOM_IN_HOT_TAIL,
            0
        );
        assert!(none_sr.meta().col_dir[2].bloom_offset > 0);
    }
}
