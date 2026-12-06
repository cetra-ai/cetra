//! Airtight single-rewrite GDPR erasure protocol (`spec-v0.md` §5.4).

use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap};
use std::fmt;
use std::io::Write;
use std::sync::Arc;

use crate::FormatError;
use crate::bitmap::Bitmap;
use crate::codec::WriteProfile;
use crate::column::{DecodedBatch, DecodedColumn};
use crate::format::{
    COL_FLAG_IS_PAYLOAD_REFS, COL_FLAG_IS_SHREDDED_SUBCOL, COL_FLAG_IS_VARLEN_CHILD, ChunkLoc,
    Codec, Encoding, ExternalPackHint, FLAG_L1_COMPACT, LocalityGroup, MAX_BATCH_DECODED_BYTES,
    PACK_FLAG_HAS_DICT, PACK_FLAG_HAS_POSTING, PACK_FLAG_HAS_TRIGRAM, PACK_FLAG_TOC_LZ4,
    PACK_FLAG_TOC_ZSTD, PACK_FRAME_FLAG_USES_DICT,
};
use crate::hooks::CancelFlag;
use crate::io::{RangeReader, SubRangeReader};
use crate::payload::pack::{ChunkPackBuilder, ChunkPackReader, PackWriteOptions, PackWriteStats};
use crate::payload::posting::PackPostingGranularity;
use crate::payload::{
    PayloadRefRow, decode_payload_refs, decode_payload_refs_selected,
    parse_varlen_payload_refs_body,
};
use crate::reader::CetraReader;
use crate::reader::eval::{AncestorChainMap, decode_ancestor_chain_map};
use crate::types::PhysicalType;
use crate::writer::{
    CetraWriter, DEFAULT_EMBEDDED_PACK_SPILL_BYTES, L0_LOCAL_PACK_IDX, PackMode, SpillBuffer,
    WriteOptions, WriteStats,
};

/// One live `.cetra` file in a `(project_id, day)` partition passed to [`gdpr_rewrite_day`].
#[derive(Clone)]
pub struct GdprFileInput {
    /// Caller-assigned file identifier (opaque label, never logged with payload values).
    pub file_id: String,
    /// Range reader over the existing `.cetra` file.
    pub reader: Arc<dyn RangeReader>,
    /// Optional [`WriteOptions`] override for rewriting; derived from file metadata if `None`.
    pub write_options: Option<WriteOptions>,
}

impl fmt::Debug for GdprFileInput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GdprFileInput")
            .field("file_id", &self.file_id)
            .field("file_len", &self.reader.file_len())
            .finish()
    }
}

/// Newly rewritten `.cetra` file produced by [`gdpr_rewrite_day`].
#[derive(Clone)]
pub struct RewrittenCetraFile {
    /// Original file identifier from [`GdprFileInput`].
    pub file_id: String,
    /// Complete serialized bytes of the rewritten `.cetra` file.
    pub bytes: Vec<u8>,
    /// Writer statistics for the rewritten file.
    pub stats: WriteStats,
}

impl fmt::Debug for RewrittenCetraFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RewrittenCetraFile")
            .field("file_id", &self.file_id)
            .field("bytes_len", &self.bytes.len())
            .field("stats", &self.stats)
            .finish()
    }
}

/// Newly rewritten `.ctpk` pack file produced by [`gdpr_rewrite_day`].
#[derive(Clone)]
pub struct RewrittenPackFile {
    /// Retired pack ID replaced by `new_pack_id`.
    pub old_pack_id: [u8; 16],
    /// Newly generated pack ID.
    pub new_pack_id: [u8; 16],
    /// Complete serialized bytes of the rewritten `.ctpk` pack.
    pub bytes: Vec<u8>,
    /// Pack write statistics.
    pub stats: PackWriteStats,
}

impl fmt::Debug for RewrittenPackFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RewrittenPackFile")
            .field("bytes_len", &self.bytes.len())
            .field("stats", &self.stats)
            .finish()
    }
}

/// Summary counters emitted by [`gdpr_rewrite_day`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GdprRewriteStats {
    /// Number of `.cetra` files rewritten.
    pub files_rewritten: usize,
    /// Number of `.ctpk` packs rewritten (excluding 100%-dead packs dropped completely).
    pub packs_rewritten: usize,
    /// Number of 100%-live pack frames copied byte-for-byte without decompression.
    pub frames_copied_verbatim: usize,
    /// Number of mixed live/dead pack frames decompressed, purged, and recompressed.
    pub frames_rewritten: usize,
    /// Number of 0%-live pack frames dropped completely.
    pub frames_dropped: usize,
    /// Number of dead chunks purged across all packs.
    pub chunks_purged: usize,
    /// Total uncompressed bytes of purged chunks.
    pub bytes_purged: u64,
}

/// Output of [`gdpr_rewrite_day`].
#[derive(Debug, Clone)]
pub struct GdprRewriteResult {
    /// `.cetra` files that had erased rows or referenced a rewritten/retired pack (rewritten once).
    pub rewritten_files: Vec<RewrittenCetraFile>,
    /// New `.ctpk` packs replacing packs that had dead chunks.
    pub new_packs: Vec<RewrittenPackFile>,
    /// Old `.ctpk` pack IDs to evict from caches and physically delete.
    pub retired_pack_ids: Vec<[u8; 16]>,
    /// Exact rewrite and purge counters.
    pub stats: GdprRewriteStats,
}

/// Alias matching `spec-v0.md` §2.
pub type GdprRewriteReport = GdprRewriteResult;

/// Summary counters and writer stats emitted by [`gdpr_rewrite_single_file_streaming`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SingleFileGdprStats {
    /// Total rows in the input `.cetra` file.
    pub input_rows: u64,
    /// Rows retained in the rewritten `.cetra` file.
    pub surviving_rows: u64,
    /// Rows erased from the input `.cetra` file.
    pub erased_rows: u64,
    /// Writer statistics for the rewritten `.cetra` file (`None` when `surviving_rows == 0`).
    pub cetra_stats: Option<WriteStats>,
    /// Pack write statistics for the rewritten `.ctpk` file (`None` when no live external chunks remain).
    pub pack_stats: Option<PackWriteStats>,
    /// Pack ID written into the sibling `.ctpk` file (`None` when no live external chunks remain).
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
fn check_cancel(cancel: Option<&Arc<dyn CancelFlag>>) -> Result<(), FormatError> {
    if cancel.is_some_and(|c| c.is_cancelled()) {
        return Err(FormatError::Cancelled);
    }
    Ok(())
}

/// Executes a bounded-memory streaming single-file GDPR rewrite for 1:1 `.cetra` + sibling `.ctpk`
/// ownership:
///
/// 1. **Pass A (RG-by-RG narrow + `PayloadRefs`):** Decodes non-payload columns per RG (filling
///    `ExternalPayload` columns with `Const` empty placeholders), evaluates `should_erase(&batch)`
///    returning an erase [`Bitmap`], stores the per-RG surviving mask, and scans ONLY `PayloadRefs`
///    on surviving rows to mark `live_chunks` and `boundary_utf8_chunks` (O(1 RG) RAM).
/// 2. **Early exit:** When `surviving_rows == 0`, returns immediately without writing outputs.
/// 3. **Streaming pack rewrite:** When `old_pack` is `Some` and live chunks remain, streams frames
///    one-by-one into `pack_out` via [`ChunkPackBuilder::new_streaming`] (copying 100%-live frames
///    verbatim, dropping 0%-live frames, recompressing mixed/dict frames, and unconditionally
///    discarding any old `DictSection`).
/// 4. **Pass B (RG-by-RG `.cetra` write):** Streams surviving rows into `cetra_out` via
///    [`CetraWriter`], calling `on_surviving_batch(&surviving_non_payload_batch)` per RG and
///    remapping `PayloadRefs` to `new_pack_id`.
#[allow(clippy::too_many_arguments)]
pub fn gdpr_rewrite_single_file_streaming<WS, WP, FErase, FSurv>(
    old_cetra: Arc<dyn RangeReader>,
    old_pack: Option<([u8; 16], Arc<dyn RangeReader>)>,
    new_pack_id: [u8; 16],
    cetra_out: WS,
    mut pack_out: Option<WP>,
    write_options: Option<WriteOptions>,
    cancel: Option<&Arc<dyn CancelFlag>>,
    should_erase: &mut FErase,
    on_surviving_batch: &mut FSurv,
) -> Result<(WS, Option<WP>, SingleFileGdprStats), FormatError>
where
    WS: Write,
    WP: Write,
    FErase: FnMut(&DecodedBatch) -> Result<Bitmap, FormatError>,
    FSurv: FnMut(&DecodedBatch) -> Result<(), FormatError>,
{
    check_cancel(cancel)?;
    let old_cetra_rr = Arc::clone(&old_cetra);
    let statam = CetraReader::open(old_cetra, None)?;
    let meta = statam.meta();
    let input_rows = meta.row_count();
    let embedded_span = meta.embedded_pack();

    let opened_pack: Option<ChunkPackReader> = if let Some((off, len)) = embedded_span {
        if old_pack.is_some() || pack_out.is_some() {
            return Err(FormatError::SchemaMismatch {
                reason: "old_pack and pack_out must be None for embedded-pack GDPR rewrite",
            });
        }
        let old_pack_id = meta.schema_meta.pack_ids[0];
        let sub = Arc::new(SubRangeReader::new(old_cetra_rr, off, len)?);
        let opened = ChunkPackReader::open(sub)?;
        if opened.pack_id() != old_pack_id {
            return Err(FormatError::Corrupt {
                reason: "single-file GDPR embedded pack_id header mismatch",
            });
        }
        Some(opened)
    } else {
        match old_pack {
            Some((old_pack_id, old_pack_rr)) => {
                if !meta.schema_meta.pack_ids.is_empty()
                    && meta.schema_meta.pack_ids.as_slice() != [old_pack_id]
                {
                    return Err(FormatError::Corrupt {
                        reason: "single-file GDPR cetra pack_ids mismatch",
                    });
                }
                let opened = ChunkPackReader::open(old_pack_rr)?;
                if opened.pack_id() != old_pack_id {
                    return Err(FormatError::Corrupt {
                        reason: "single-file GDPR pack_id header mismatch",
                    });
                }
                Some(opened)
            }
            None => {
                if let Some(&pack_id) = meta.schema_meta.pack_ids.first() {
                    return Err(FormatError::MissingPack { pack_id });
                }
                None
            }
        }
    };

    let num_rgs = meta.num_row_groups();
    let payload_cols = collect_payload_col_indices(meta);

    let mut rg_surviving_masks: Vec<Bitmap> = Vec::with_capacity(num_rgs);
    let mut rg_surviving_counts: Vec<usize> = Vec::with_capacity(num_rgs);
    let mut surviving_rows = 0u64;
    let mut erased_rows = 0u64;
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
        let erase_mask = should_erase(&batch)?;
        if erase_mask.len() != rg_rows {
            return Err(FormatError::SchemaMismatch {
                reason: "should_erase bitmap length does not match row group length",
            });
        }
        let surviving_mask = erase_mask.not();
        let surv_cnt = surviving_mask.count_ones();
        surviving_rows = surviving_rows.saturating_add(surv_cnt as u64);
        erased_rows = erased_rows.saturating_add((rg_rows - surv_cnt) as u64);

        if surv_cnt > 0
            && let (Some(live_bm), Some(boundary_bm)) =
                (live_chunks.as_mut(), boundary_utf8_chunks.as_mut())
        {
            for &cidx in &payload_cols {
                let is_utf8_col = meta.phys_col_types[cidx] == PhysicalType::Utf8;
                let is_varlen_child =
                    (meta.col_dir[cidx].col_flags & COL_FLAG_IS_VARLEN_CHILD) != 0;
                let ancestor_headers = meta
                    .ancestor_headers_for_pidx(cidx)
                    .map(|(h, _)| h)
                    .unwrap_or_default();
                let blks = meta.rg_blocks(cidx, rg_idx);
                let mut mb_row_start = 0usize;
                for (mb_idx, blk) in blks.iter().enumerate() {
                    let mb_rows = blk.row_count as usize;
                    if blk.encoding != Encoding::ConstNull {
                        let mb_surv_mask = surviving_mask.slice(mb_row_start, mb_rows)?;
                        if !mb_surv_mask.all_zeros() {
                            let anc = decode_gdpr_ancestors(
                                &statam,
                                meta,
                                rg_idx,
                                mb_idx,
                                mb_rows,
                                &ancestor_headers,
                            )?;
                            let (expected_items, active_mask) = match &anc {
                                Some(a) => (
                                    a.expected_item_count,
                                    a.expand_top_mask(&mb_surv_mask, true)?,
                                ),
                                None => (mb_rows, mb_surv_mask),
                            };
                            if !active_mask.all_zeros() {
                                let raw = statam.read_block_body(blk)?;
                                let body = if is_varlen_child {
                                    parse_varlen_payload_refs_body(&raw, expected_items)?.1
                                } else {
                                    &raw[..]
                                };
                                let selected = decode_payload_refs_selected(
                                    body,
                                    expected_items,
                                    &active_mask,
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
                                                return Err(FormatError::Corrupt {
                                                    reason: "single-file GDPR external pack_idx != 0",
                                                });
                                            }
                                            if (cid as usize) >= live_bm.len() {
                                                return Err(FormatError::Corrupt {
                                                    reason: "payload ref chunk_id out of pack bounds during GDPR",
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
                    }
                    mb_row_start += mb_rows;
                }
            }
        }

        rg_surviving_masks.push(surviving_mask);
        rg_surviving_counts.push(surv_cnt);
    }

    // Early exit when all rows are erased.
    if surviving_rows == 0 {
        let (frames_dropped, chunks_purged) = match &opened_pack {
            Some(pack) => (pack.toc().frames.len(), pack.toc().chunks.len()),
            None => (0, 0),
        };
        return Ok((
            cetra_out,
            pack_out,
            SingleFileGdprStats {
                input_rows,
                surviving_rows: 0,
                erased_rows,
                cetra_stats: None,
                pack_stats: None,
                new_pack_id: None,
                frames_copied_verbatim: 0,
                frames_rewritten: 0,
                frames_dropped,
                chunks_purged,
            },
        ));
    }

    // Streaming Pack Rewrite (when old_pack or embedded pack is Some).
    let mut frames_copied_verbatim = 0usize;
    let mut frames_rewritten = 0usize;
    let mut frames_dropped = 0usize;
    let mut chunks_purged = 0usize;
    let mut pack_stats: Option<PackWriteStats> = None;
    let mut written_pack_id: Option<[u8; 16]> = None;
    let mut chunk_remap: Vec<Option<u32>> = Vec::new();
    let mut embedded_spill: Option<SpillBuffer> = None;

    if let (Some(pack), Some(live), Some(boundary_utf8)) =
        (&opened_pack, &live_chunks, &boundary_utf8_chunks)
    {
        let toc = pack.toc();
        let total_chunks = live.len();
        let live_count = live.count_ones();

        if live_count == 0 {
            frames_dropped = toc.frames.len();
            chunks_purged = total_chunks;
        } else if embedded_span.is_some() {
            let (spill, p_stats, remap, counts) = rewrite_pack_frames_into_writer(
                pack,
                new_pack_id,
                live,
                boundary_utf8,
                SpillBuffer::new(DEFAULT_EMBEDDED_PACK_SPILL_BYTES),
                cancel,
            )?;
            frames_copied_verbatim = counts.frames_copied_verbatim;
            frames_rewritten = counts.frames_rewritten;
            frames_dropped = counts.frames_dropped;
            chunks_purged = counts.chunks_purged;
            chunk_remap = remap;
            pack_stats = Some(p_stats);
            written_pack_id = Some(new_pack_id);
            embedded_spill = Some(spill);
        } else {
            let wp = pack_out.take().ok_or(FormatError::SchemaMismatch {
                reason: "pack_out is required when live external pack chunks survive",
            })?;
            let (wp_done, p_stats, remap, counts) = rewrite_pack_frames_into_writer(
                pack,
                new_pack_id,
                live,
                boundary_utf8,
                wp,
                cancel,
            )?;
            frames_copied_verbatim = counts.frames_copied_verbatim;
            frames_rewritten = counts.frames_rewritten;
            frames_dropped = counts.frames_dropped;
            chunks_purged = counts.chunks_purged;
            chunk_remap = remap;
            pack_out = Some(wp_done);
            pack_stats = Some(p_stats);
            written_pack_id = Some(new_pack_id);
        }
    }

    // Pass B: RG-by-RG stream surviving rows into CetraWriter<WS>.
    let expected_payload_cols = collect_payload_col_paths(meta)?;
    let mut write_opts = match write_options {
        Some(mut opts) => {
            opts.pack_id = written_pack_id;
            opts.payload_cols = expected_payload_cols;
            if opts.sort_cols.is_empty() {
                opts.sort_cols = meta.schema_meta.sort_cols.clone();
            }
            if opts.arrow_schema_ipc.is_none() {
                opts.arrow_schema_ipc = meta.schema_meta.arrow_schema_ipc.clone();
            }
            opts
        }
        None => {
            let mut opts = derive_write_options_from_meta(meta);
            opts.pack_id = written_pack_id;
            opts
        }
    };
    normalize_gdpr_write_options(&mut write_opts);
    let mut writer = CetraWriter::new_with_owned_pack(
        cetra_out,
        Arc::clone(meta.schema()),
        write_opts,
        None::<ChunkPackBuilder>,
    )?;
    if embedded_span.is_some() {
        if let Some(spill) = embedded_spill {
            writer.set_prebuilt_embedded_pack(new_pack_id, spill)?;
        }
    } else {
        writer.set_pack_ids(written_pack_id.into_iter().collect());
        if let Some(ref stats) = pack_stats {
            writer.set_pack_hints(vec![ExternalPackHint::from_pack_stats(stats)]);
        }
    }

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
        let did_take = surviving_indices.len() < batch.raw_len();
        let surviving_batch = gather_surviving_non_payload_batch(&batch, &surviving_indices)?;
        on_surviving_batch(&surviving_batch)?;

        if payload_cols.is_empty() {
            writer.write_batch(&surviving_batch)?;
        } else {
            let mut has_l0_chunks = false;
            let mut remapped_refs: HashMap<usize, Vec<PayloadRefRow>> =
                HashMap::with_capacity(payload_cols.len());

            for &cidx in &payload_cols {
                let path = meta.phys_col_path(cidx).ok_or(FormatError::Corrupt {
                    reason: "ExternalPayload physical column missing path during GDPR",
                })?;
                let out_pidx = writer
                    .phys_col_id_for_path(&path)
                    .ok_or(FormatError::Corrupt {
                        reason: "ExternalPayload physical column missing in GDPR output writer",
                    })?;
                let is_varlen_child =
                    (meta.col_dir[cidx].col_flags & COL_FLAG_IS_VARLEN_CHILD) != 0;
                let nullable = phys_col_nullable(meta, cidx);
                let ancestor_headers = meta
                    .ancestor_headers_for_pidx(cidx)
                    .map(|(h, _)| h)
                    .unwrap_or_default();
                let mut out_rows = if is_varlen_child {
                    Vec::new()
                } else {
                    Vec::with_capacity(surv_cnt)
                };
                let blks = meta.rg_blocks(cidx, rg_idx);
                let mut mb_row_start = 0usize;
                for (mb_idx, blk) in blks.iter().enumerate() {
                    let mb_rows = blk.row_count as usize;
                    let mb_surv_mask = surviving_mask.slice(mb_row_start, mb_rows)?;
                    if !mb_surv_mask.all_zeros() {
                        let anc = decode_gdpr_ancestors(
                            &statam,
                            meta,
                            rg_idx,
                            mb_idx,
                            mb_rows,
                            &ancestor_headers,
                        )?;
                        let (expected_items, item_surv_mask) = match &anc {
                            Some(a) => (
                                a.expected_item_count,
                                a.expand_top_mask_for_gdpr(&mb_surv_mask, did_take)?,
                            ),
                            None => (mb_rows, mb_surv_mask),
                        };
                        let item_surv_cnt = item_surv_mask.count_ones();
                        if item_surv_cnt > 0 {
                            if blk.encoding == Encoding::ConstNull {
                                let fill = gdpr_inactive_payload_ref(nullable);
                                out_rows.resize(out_rows.len() + item_surv_cnt, fill);
                            } else {
                                let raw = statam.read_block_body(blk)?;
                                let body = if is_varlen_child {
                                    parse_varlen_payload_refs_body(&raw, expected_items)?.1
                                } else {
                                    &raw[..]
                                };
                                let selected = decode_payload_refs_selected(
                                    body,
                                    expected_items,
                                    &item_surv_mask,
                                    MAX_BATCH_DECODED_BYTES,
                                )?;
                                for (item_idx, row) in selected {
                                    if anc
                                        .as_ref()
                                        .and_then(|a| a.item_active.as_ref())
                                        .is_some_and(|act| !act.get(item_idx))
                                    {
                                        out_rows.push(gdpr_inactive_payload_ref(nullable));
                                        continue;
                                    }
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
                                                        return Err(FormatError::Corrupt {
                                                            reason: "single-file GDPR external pack_idx != 0",
                                                        });
                                                    }
                                                    let new_cid = chunk_remap
                                                        .get(old_cid as usize)
                                                        .and_then(|opt| *opt)
                                                        .ok_or(FormatError::Corrupt {
                                                            reason: "surviving chunk missing from single-file GDPR remap",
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
                    }
                    mb_row_start += mb_rows;
                }
                remapped_refs.insert(out_pidx, out_rows);
            }

            let mut l0_source = if has_l0_chunks {
                let src = statam
                    .open_l0_payload_for_rg(rg_idx)?
                    .ok_or(FormatError::Corrupt {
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

    let (statam_out_done, cetra_stats, _) = writer.finish_into_inner()?;

    Ok((
        statam_out_done,
        pack_out,
        SingleFileGdprStats {
            input_rows,
            surviving_rows,
            erased_rows,
            cetra_stats: Some(cetra_stats),
            pack_stats,
            new_pack_id: written_pack_id,
            frames_copied_verbatim,
            frames_rewritten,
            frames_dropped,
            chunks_purged,
        },
    ))
}

/// Extracts one Row Group's non-payload columns as a [`DecodedBatch`] alongside raw decoded
/// [`PayloadRefRow`] vectors for each `ExternalPayload` column (used by offline repack tools).
#[doc(hidden)]
pub fn extract_rg_non_payload_and_refs(
    reader: &CetraReader,
    rg_idx: usize,
) -> Result<(DecodedBatch, HashMap<usize, Vec<PayloadRefRow>>), FormatError> {
    let meta = reader.meta();
    let batch = reader.read_non_payload_rg_batch(rg_idx)?;
    let payload_cols = collect_payload_col_indices(meta);
    let mut refs_by_col: HashMap<usize, Vec<PayloadRefRow>> =
        HashMap::with_capacity(payload_cols.len());
    for cidx in payload_cols {
        let is_varlen_child = (meta.col_dir[cidx].col_flags & COL_FLAG_IS_VARLEN_CHILD) != 0;
        let nullable = phys_col_nullable(meta, cidx);
        let ancestor_headers = meta
            .ancestor_headers_for_pidx(cidx)
            .map(|(h, _)| h)
            .unwrap_or_default();
        let blks = meta.rg_blocks(cidx, rg_idx);
        let mut out_rows = if is_varlen_child {
            Vec::new()
        } else {
            Vec::with_capacity(batch.raw_len())
        };
        for (mb_idx, blk) in blks.iter().enumerate() {
            let mb_rows = blk.row_count as usize;
            let anc =
                decode_gdpr_ancestors(reader, meta, rg_idx, mb_idx, mb_rows, &ancestor_headers)?;
            let expected_items = anc.as_ref().map_or(mb_rows, |a| a.expected_item_count);
            if expected_items == 0 {
                continue;
            }
            if blk.encoding == Encoding::ConstNull {
                let fill = gdpr_inactive_payload_ref(nullable);
                out_rows.resize(out_rows.len() + expected_items, fill);
            } else {
                let raw = reader.read_block_body(blk)?;
                let body = if is_varlen_child {
                    parse_varlen_payload_refs_body(&raw, expected_items)?.1
                } else {
                    &raw[..]
                };
                let mut decoded =
                    decode_payload_refs(body, expected_items, MAX_BATCH_DECODED_BYTES)?;
                if let Some(act) = anc.as_ref().and_then(|a| a.item_active.as_ref()) {
                    for (idx, row) in decoded.iter_mut().enumerate() {
                        if !act.get(idx) {
                            *row = gdpr_inactive_payload_ref(nullable);
                        }
                    }
                }
                out_rows.extend(decoded);
            }
        }
        refs_by_col.insert(cidx, out_rows);
    }
    Ok((batch, refs_by_col))
}

/// Repacks an `L1Compact` `.cetra` file in-place-compatible format while preserving its
/// external `.ctpk` `pack_ids` and chunk references verbatim (generating `CR01` indexes).
#[doc(hidden)]
pub fn repack_l1_cetra_preserving_packs<W: Write>(
    reader: Arc<dyn RangeReader>,
    out: W,
    threads: usize,
) -> Result<WriteStats, FormatError> {
    let reader_for_emb = Arc::clone(&reader);
    let statam = CetraReader::open(reader, None)?;
    let meta = statam.meta();
    if meta.rg_dir.iter().any(|rg| rg.l0_payload_len != 0) {
        return Err(FormatError::Corrupt {
            reason: "repack_l1_cetra_preserving_packs requires L1 file without L0 payload",
        });
    }

    let mut write_opts = derive_write_options_from_meta(meta);
    write_opts.write_threads = threads.max(1);
    let mut writer = if let Some((off, len)) = meta.embedded_pack() {
        write_opts.pack_mode = PackMode::External;
        write_opts.pack_paths.clear();
        let spill = copy_range_to_spill(
            reader_for_emb.as_ref(),
            off,
            len,
            DEFAULT_EMBEDDED_PACK_SPILL_BYTES,
        )?;
        let mut w = CetraWriter::new_with_owned_pack(
            out,
            Arc::clone(meta.schema()),
            write_opts,
            None::<ChunkPackBuilder>,
        )?;
        w.set_prebuilt_embedded_pack(meta.schema_meta.pack_ids[0], spill)?;
        w
    } else {
        write_opts.pack_paths = meta.schema_meta.pack_paths.clone();
        let mut w = CetraWriter::new_with_owned_pack(
            out,
            Arc::clone(meta.schema()),
            write_opts,
            None::<ChunkPackBuilder>,
        )?;
        w.set_pack_ids(meta.schema_meta.pack_ids.clone());
        if !meta.schema_meta.pack_hints.is_empty() {
            w.set_pack_hints(meta.schema_meta.pack_hints.clone());
        }
        w
    };

    let payload_cols = collect_payload_col_indices(meta);

    for rg_idx in 0..meta.num_row_groups() {
        let (batch, refs_by_col) = extract_rg_non_payload_and_refs(&statam, rg_idx)?;
        if payload_cols.is_empty() || refs_by_col.is_empty() {
            writer.write_batch(&batch)?;
        } else {
            let mut remapped_refs: HashMap<usize, Vec<PayloadRefRow>> =
                HashMap::with_capacity(refs_by_col.len());
            for (old_cidx, rows) in refs_by_col {
                let path = meta.phys_col_path(old_cidx).ok_or(FormatError::Corrupt {
                    reason: "ExternalPayload physical column missing path during repack",
                })?;
                let out_pidx = writer
                    .phys_col_id_for_path(&path)
                    .ok_or(FormatError::Corrupt {
                        reason: "ExternalPayload physical column missing in repack output writer",
                    })?;
                remapped_refs.insert(out_pidx, rows);
            }
            writer.write_batch_with_prechunked_refs(&batch, &remapped_refs, None)?;
        }
    }

    let (_, stats, _) = writer.finish_into_inner()?;
    Ok(stats)
}

type PackRemapTable = HashMap<[u8; 16], ([u8; 16], Vec<Option<u32>>)>;

struct EmbeddedFilePlan {
    offset: u64,
    len: u64,
    old_pack_id: [u8; 16],
    pack: ChunkPackReader,
    live_chunks: Bitmap,
    boundary_utf8_chunks: Bitmap,
}

struct ScannedFilePlan {
    reader: CetraReader,
    has_erased: bool,
    rg_plans: Vec<RgSurvivingPlan>,
    embedded_pack: Option<EmbeddedFilePlan>,
}

struct RgSurvivingPlan {
    non_payload_batch: DecodedBatch,
    surviving_indices: Vec<u32>,
    /// Surviving `PayloadRefRow`s per `ExternalPayload` logical column index.
    payload_refs: HashMap<usize, Vec<PayloadRefRow>>,
}

/// Executes the **single-rewrite GDPR erasure protocol** (`spec-v0.md` §5.4) across
/// all live `.cetra` files and `.ctpk` packs in a `(project_id, day)` partition:
///
/// 1. Evaluates `should_erase(&batch, row)` across non-payload columns and scans ONLY
///    `PayloadRefs` blocks on surviving rows across ALL live files to build exact
///    `live_chunks: Bitmap` per pack (zero `.ctpk` payload decompression).
/// 2. Rewrites each pack with dead chunks (dropping 0%-live frames, copying 100%-live
///    frames verbatim byte-for-byte, and rewriting only mixed frames; unconditionally
///    discarding any old `DictSection`).
/// 3. Rewrites each affected or pack-referencing `.cetra` file **once** with surviving
///    rows and remapped `(new_pack_idx, new_chunk_id)`.
pub fn gdpr_rewrite_day(
    files: &[GdprFileInput],
    packs: &HashMap<[u8; 16], Arc<dyn RangeReader>>,
    should_erase: &dyn Fn(&DecodedBatch, usize) -> bool,
) -> Result<GdprRewriteResult, FormatError> {
    // Open all packs and initialize live-chunk and boundary-chunk bitmaps.
    let mut pack_readers: HashMap<[u8; 16], Arc<ChunkPackReader>> =
        HashMap::with_capacity(packs.len());
    let mut live_chunks: HashMap<[u8; 16], Bitmap> = HashMap::with_capacity(packs.len());
    let mut boundary_utf8_chunks: HashMap<[u8; 16], Bitmap> = HashMap::with_capacity(packs.len());
    for (&pack_id, pack_reader) in packs {
        let opened = Arc::new(ChunkPackReader::open(Arc::clone(pack_reader))?);
        let chunk_count = opened.toc().chunks.len();
        pack_readers.insert(pack_id, opened);
        live_chunks.insert(pack_id, Bitmap::new_zeroed(chunk_count));
        boundary_utf8_chunks.insert(pack_id, Bitmap::new_zeroed(chunk_count));
    }

    // Step 1: Identify surviving rows across all files & mark live chunks per pack.
    let mut file_plans = Vec::with_capacity(files.len());
    for input in files {
        let statam = CetraReader::open(Arc::clone(&input.reader), None)?;
        let meta = statam.meta();
        let mut embedded_plan = if let Some((off, len)) = meta.embedded_pack() {
            let old_pack_id = meta.schema_meta.pack_ids[0];
            let sub = Arc::new(SubRangeReader::new(Arc::clone(&input.reader), off, len)?);
            let opened = ChunkPackReader::open(sub)?;
            if opened.pack_id() != old_pack_id {
                return Err(FormatError::Corrupt {
                    reason: "embedded pack_id header mismatch during GDPR",
                });
            }
            let chunk_count = opened.toc().chunks.len();
            Some(EmbeddedFilePlan {
                offset: off,
                len,
                old_pack_id,
                pack: opened,
                live_chunks: Bitmap::new_zeroed(chunk_count),
                boundary_utf8_chunks: Bitmap::new_zeroed(chunk_count),
            })
        } else {
            for &pack_id in &meta.schema_meta.pack_ids {
                if !pack_readers.contains_key(&pack_id) {
                    return Err(FormatError::MissingPack { pack_id });
                }
            }
            None
        };
        let num_rgs = meta.num_row_groups();
        let payload_cols = collect_payload_col_indices(meta);

        let mut has_erased = false;
        let mut rg_plans = Vec::with_capacity(num_rgs);

        for rg_idx in 0..num_rgs {
            let batch = statam.read_non_payload_rg_batch(rg_idx)?;
            let rg_rows = batch.raw_len();
            let mut surviving_indices = Vec::with_capacity(rg_rows);
            let mut surviving_mask = Bitmap::new_zeroed(rg_rows);
            for r in 0..rg_rows {
                if should_erase(&batch, r) {
                    has_erased = true;
                } else {
                    surviving_indices.push(r as u32);
                    let _ = surviving_mask.set(r, true);
                }
            }

            let mut payload_refs: HashMap<usize, Vec<PayloadRefRow>> =
                HashMap::with_capacity(payload_cols.len());

            if !surviving_indices.is_empty() {
                let did_take = surviving_indices.len() < rg_rows;
                for &cidx in &payload_cols {
                    let is_utf8_col = meta.phys_col_types[cidx] == PhysicalType::Utf8;
                    let is_varlen_child =
                        (meta.col_dir[cidx].col_flags & COL_FLAG_IS_VARLEN_CHILD) != 0;
                    let nullable = phys_col_nullable(meta, cidx);
                    let ancestor_headers = meta
                        .ancestor_headers_for_pidx(cidx)
                        .map(|(h, _)| h)
                        .unwrap_or_default();
                    let blks = meta.rg_blocks(cidx, rg_idx);
                    let mut surviving_refs = if is_varlen_child {
                        Vec::new()
                    } else {
                        Vec::with_capacity(surviving_indices.len())
                    };
                    let mut mb_row_start = 0usize;
                    for (mb_idx, blk) in blks.iter().enumerate() {
                        let mb_rows = blk.row_count as usize;
                        let mb_surv_mask = surviving_mask.slice(mb_row_start, mb_rows)?;
                        if !mb_surv_mask.all_zeros() {
                            let anc = decode_gdpr_ancestors(
                                &statam,
                                meta,
                                rg_idx,
                                mb_idx,
                                mb_rows,
                                &ancestor_headers,
                            )?;
                            let (expected_items, item_surv_mask) = match &anc {
                                Some(a) => (
                                    a.expected_item_count,
                                    a.expand_top_mask_for_gdpr(&mb_surv_mask, did_take)?,
                                ),
                                None => (mb_rows, mb_surv_mask),
                            };
                            let item_surv_cnt = item_surv_mask.count_ones();
                            if item_surv_cnt > 0 {
                                if blk.encoding == Encoding::ConstNull {
                                    let fill = gdpr_inactive_payload_ref(nullable);
                                    surviving_refs
                                        .resize(surviving_refs.len() + item_surv_cnt, fill);
                                } else {
                                    let raw = statam.read_block_body(blk)?;
                                    let body = if is_varlen_child {
                                        parse_varlen_payload_refs_body(&raw, expected_items)?.1
                                    } else {
                                        &raw[..]
                                    };
                                    let selected = decode_payload_refs_selected(
                                        body,
                                        expected_items,
                                        &item_surv_mask,
                                        MAX_BATCH_DECODED_BYTES,
                                    )?;
                                    for (item_idx, row_ref) in selected {
                                        if anc
                                            .as_ref()
                                            .and_then(|a| a.item_active.as_ref())
                                            .is_some_and(|act| !act.get(item_idx))
                                        {
                                            surviving_refs
                                                .push(gdpr_inactive_payload_ref(nullable));
                                            continue;
                                        }
                                        if let PayloadRefRow::Chunks(ref refs) = row_ref {
                                            let is_multi_chunk_utf8 = is_utf8_col && refs.len() > 1;
                                            for &(pidx, cid) in refs {
                                                if pidx != L0_LOCAL_PACK_IDX {
                                                    if let Some(ref mut emb) = embedded_plan {
                                                        if pidx != 0 {
                                                            return Err(FormatError::Corrupt {
                                                                reason: "embedded payload ref pack_idx != 0 during GDPR",
                                                            });
                                                        }
                                                        if (cid as usize) >= emb.live_chunks.len() {
                                                            return Err(FormatError::Corrupt {
                                                                reason: "payload ref chunk_id out of embedded pack bounds during GDPR",
                                                            });
                                                        }
                                                        let _ =
                                                            emb.live_chunks.set(cid as usize, true);
                                                        if is_multi_chunk_utf8 {
                                                            let _ = emb
                                                                .boundary_utf8_chunks
                                                                .set(cid as usize, true);
                                                        }
                                                    } else {
                                                        let pack_id = *meta
                                                            .schema_meta
                                                            .pack_ids
                                                            .get(pidx as usize)
                                                            .ok_or(FormatError::Corrupt {
                                                                reason: "payload ref pack_idx out of bounds during GDPR",
                                                            })?;
                                                        let bm = live_chunks
                                                            .get_mut(&pack_id)
                                                            .ok_or(FormatError::MissingPack {
                                                                pack_id,
                                                            })?;
                                                        if (cid as usize) >= bm.len() {
                                                            return Err(FormatError::Corrupt {
                                                                reason: "payload ref chunk_id out of pack bounds during GDPR",
                                                            });
                                                        }
                                                        let _ = bm.set(cid as usize, true);
                                                        if is_multi_chunk_utf8
                                                            && let Some(b_bm) = boundary_utf8_chunks
                                                                .get_mut(&pack_id)
                                                        {
                                                            let _ = b_bm.set(cid as usize, true);
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                        surviving_refs.push(row_ref);
                                    }
                                }
                            }
                        }
                        mb_row_start += mb_rows;
                    }
                    payload_refs.insert(cidx, surviving_refs);
                }
            }

            rg_plans.push(RgSurvivingPlan {
                non_payload_batch: batch,
                surviving_indices,
                payload_refs,
            });
        }

        file_plans.push(ScannedFilePlan {
            reader: statam,
            has_erased,
            rg_plans,
            embedded_pack: embedded_plan,
        });
    }

    // Step 2: Rewrite any external pack that has dead chunks (or a legacy DictSection).
    let mut stats = GdprRewriteStats::default();
    let mut new_packs = Vec::new();
    let mut retired_pack_ids = Vec::new();
    let mut pack_remap: PackRemapTable = HashMap::new();
    let mut fully_dead_packs: BTreeSet<[u8; 16]> = BTreeSet::new();

    let mut sorted_pack_ids: Vec<[u8; 16]> = pack_readers.keys().copied().collect();
    sorted_pack_ids.sort_unstable();

    for old_pack_id in sorted_pack_ids {
        let pack = &pack_readers[&old_pack_id];
        let live = &live_chunks[&old_pack_id];
        let total_chunks = live.len();
        let live_count = live.count_ones();
        let has_legacy_dict = (pack.postscript().flags & PACK_FLAG_HAS_DICT) != 0;

        if live_count == total_chunks && !has_legacy_dict {
            continue;
        }

        let toc = pack.toc();
        if live_count == 0 {
            stats.frames_dropped += toc.frames.len();
            stats.chunks_purged += total_chunks;
            for loc in &toc.chunks {
                stats.bytes_purged = stats.bytes_purged.saturating_add(u64::from(loc.raw_len));
            }
            retired_pack_ids.push(old_pack_id);
            fully_dead_packs.insert(old_pack_id);
            continue;
        }

        stats.packs_rewritten += 1;
        let new_pack_id = derive_gdpr_pack_id(old_pack_id);
        let boundary_utf8 = &boundary_utf8_chunks[&old_pack_id];
        let (new_bytes, pack_stats, chunk_remap, counts) = rewrite_pack_frames_into_writer(
            pack,
            new_pack_id,
            live,
            boundary_utf8,
            Vec::new(),
            None,
        )?;
        stats.frames_copied_verbatim += counts.frames_copied_verbatim;
        stats.frames_rewritten += counts.frames_rewritten;
        stats.frames_dropped += counts.frames_dropped;
        stats.chunks_purged += counts.chunks_purged;
        stats.bytes_purged = stats.bytes_purged.saturating_add(counts.bytes_purged);
        new_packs.push(RewrittenPackFile {
            old_pack_id,
            new_pack_id,
            bytes: new_bytes,
            stats: pack_stats,
        });
        retired_pack_ids.push(old_pack_id);
        pack_remap.insert(old_pack_id, (new_pack_id, chunk_remap));
    }

    // Step 3: Rewrite each affected or pack-referencing .cetra file ONCE.
    let mut rewritten_files = Vec::new();
    for (input, plan) in files.iter().zip(file_plans) {
        let meta = plan.reader.meta();
        let touches_rewritten_pack = if plan.embedded_pack.is_some() {
            false
        } else {
            meta.schema_meta
                .pack_ids
                .iter()
                .any(|pid| pack_remap.contains_key(pid) || fully_dead_packs.contains(pid))
        };

        let embedded_needs_rewrite = plan.embedded_pack.as_ref().is_some_and(|emb| {
            let has_legacy_dict = (emb.pack.postscript().flags & PACK_FLAG_HAS_DICT) != 0;
            let live_count = emb.live_chunks.count_ones();
            has_legacy_dict || live_count < emb.live_chunks.len()
        });

        if !plan.has_erased && !touches_rewritten_pack && !embedded_needs_rewrite {
            continue;
        }

        stats.files_rewritten += 1;
        let expected_payload_cols = collect_payload_col_paths(meta)?;
        let mut write_opts = match &input.write_options {
            Some(opts) => {
                let mut cloned = opts.clone();
                cloned.payload_cols = expected_payload_cols;
                if cloned.arrow_schema_ipc.is_none() {
                    cloned.arrow_schema_ipc = meta.schema_meta.arrow_schema_ipc.clone();
                }
                cloned
            }
            None => derive_write_options_from_meta(meta),
        };
        normalize_gdpr_write_options(&mut write_opts);

        let mut new_bytes = Vec::new();
        if let Some(emb) = plan.embedded_pack {
            let total_chunks = emb.live_chunks.len();
            let live_count = emb.live_chunks.count_ones();
            let has_legacy_embedded_dict = (emb.pack.postscript().flags & PACK_FLAG_HAS_DICT) != 0;

            let (prebuilt_embedded, embedded_chunk_remap) = if live_count == 0 {
                let toc = emb.pack.toc();
                stats.frames_dropped += toc.frames.len();
                stats.chunks_purged += total_chunks;
                for loc in &toc.chunks {
                    stats.bytes_purged = stats.bytes_purged.saturating_add(u64::from(loc.raw_len));
                }
                (None, None)
            } else if live_count < total_chunks || has_legacy_embedded_dict {
                stats.packs_rewritten += 1;
                let new_pack_id = derive_gdpr_pack_id(emb.old_pack_id);
                let (spill, _, remap, counts) = rewrite_pack_frames_into_writer(
                    &emb.pack,
                    new_pack_id,
                    &emb.live_chunks,
                    &emb.boundary_utf8_chunks,
                    SpillBuffer::new(DEFAULT_EMBEDDED_PACK_SPILL_BYTES),
                    None,
                )?;
                stats.frames_copied_verbatim += counts.frames_copied_verbatim;
                stats.frames_rewritten += counts.frames_rewritten;
                stats.frames_dropped += counts.frames_dropped;
                stats.chunks_purged += counts.chunks_purged;
                stats.bytes_purged = stats.bytes_purged.saturating_add(counts.bytes_purged);
                (Some((new_pack_id, spill)), Some(remap))
            } else {
                let spill = copy_range_to_spill(
                    input.reader.as_ref(),
                    emb.offset,
                    emb.len,
                    DEFAULT_EMBEDDED_PACK_SPILL_BYTES,
                )?;
                (Some((emb.old_pack_id, spill)), None)
            };

            let mut writer = CetraWriter::new(
                std::io::Cursor::new(&mut new_bytes),
                Arc::clone(meta.schema()),
                write_opts,
                None,
            )?;
            if let Some((emb_pid, spill)) = prebuilt_embedded {
                writer.set_prebuilt_embedded_pack(emb_pid, spill)?;
            }

            for (rg_idx, rg_plan) in plan.rg_plans.into_iter().enumerate() {
                if rg_plan.surviving_indices.is_empty() {
                    continue;
                }

                let surviving_batch = gather_surviving_non_payload_batch(
                    &rg_plan.non_payload_batch,
                    &rg_plan.surviving_indices,
                )?;

                let mut has_l0_chunks = false;
                let mut remapped_refs: HashMap<usize, Vec<PayloadRefRow>> =
                    HashMap::with_capacity(rg_plan.payload_refs.len());

                for (cidx, rows) in rg_plan.payload_refs {
                    let path = meta.phys_col_path(cidx).ok_or(FormatError::Corrupt {
                        reason: "ExternalPayload physical column missing path during GDPR",
                    })?;
                    let out_pidx = writer.phys_col_id_for_path(&path).ok_or(FormatError::Corrupt {
                        reason: "ExternalPayload physical column missing in embedded GDPR writer",
                    })?;
                    let mut out_rows = Vec::with_capacity(rows.len());
                    for row in rows {
                        match row {
                            PayloadRefRow::Null => out_rows.push(PayloadRefRow::Null),
                            PayloadRefRow::Inline(b) => out_rows.push(PayloadRefRow::Inline(b)),
                            PayloadRefRow::Chunks(refs) => {
                                let mut new_refs = Vec::with_capacity(refs.len());
                                for (old_pidx, old_cid) in refs {
                                    if old_pidx == L0_LOCAL_PACK_IDX {
                                        has_l0_chunks = true;
                                        new_refs.push((L0_LOCAL_PACK_IDX, old_cid));
                                    } else {
                                        if old_pidx != 0 {
                                            return Err(FormatError::Corrupt {
                                                reason: "embedded payload ref pack_idx != 0 during GDPR remap",
                                            });
                                        }
                                        if let Some(ref remap) = embedded_chunk_remap {
                                            let new_cid = remap
                                                .get(old_cid as usize)
                                                .and_then(|opt| *opt)
                                                .ok_or(FormatError::Corrupt {
                                                    reason: "surviving chunk missing from embedded GDPR remap",
                                                })?;
                                            new_refs.push((0u16, new_cid));
                                        } else {
                                            new_refs.push((0u16, old_cid));
                                        }
                                    }
                                }
                                out_rows.push(PayloadRefRow::Chunks(new_refs));
                            }
                        }
                    }
                    remapped_refs.insert(out_pidx, out_rows);
                }

                let mut l0_source = if has_l0_chunks {
                    let src = plan.reader.open_l0_payload_for_rg(rg_idx)?.ok_or(
                        FormatError::Corrupt {
                            reason: "missing L0 payload region for L0 chunk reference",
                        },
                    )?;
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

            let write_stats = writer.finish()?;
            rewritten_files.push(RewrittenCetraFile {
                file_id: input.file_id.clone(),
                bytes: new_bytes,
                stats: write_stats,
            });
            continue;
        }

        // Build remapped pack_ids list strictly from packs actually referenced by surviving rows.
        let mut used_old_pidxs = BTreeSet::new();
        for rg_plan in &plan.rg_plans {
            if rg_plan.surviving_indices.is_empty() {
                continue;
            }
            for rows in rg_plan.payload_refs.values() {
                for row in rows {
                    if let PayloadRefRow::Chunks(refs) = row {
                        for &(pidx, _) in refs {
                            if pidx != L0_LOCAL_PACK_IDX {
                                used_old_pidxs.insert(pidx);
                            }
                        }
                    }
                }
            }
        }

        let mut new_pack_ids: Vec<[u8; 16]> = Vec::new();
        let mut pack_id_to_new_idx: HashMap<[u8; 16], u16> = HashMap::new();
        for old_pidx in used_old_pidxs {
            let old_pid =
                *meta
                    .schema_meta
                    .pack_ids
                    .get(old_pidx as usize)
                    .ok_or(FormatError::Corrupt {
                        reason: "surviving payload ref pack_idx out of bounds during GDPR",
                    })?;
            if fully_dead_packs.contains(&old_pid) {
                return Err(FormatError::Corrupt {
                    reason: "surviving row references retired 100%-dead pack",
                });
            }
            let target_pid = pack_remap
                .get(&old_pid)
                .map_or(old_pid, |(new_pid, _)| *new_pid);
            if let std::collections::hash_map::Entry::Vacant(e) =
                pack_id_to_new_idx.entry(target_pid)
            {
                let idx =
                    u16::try_from(new_pack_ids.len()).map_err(|_| FormatError::BoundsExceeded {
                        reason: "rewritten pack_ids exceeds u16::MAX",
                    })?;
                new_pack_ids.push(target_pid);
                e.insert(idx);
            }
        }

        let mut writer = CetraWriter::new(
            std::io::Cursor::new(&mut new_bytes),
            Arc::clone(meta.schema()),
            write_opts,
            None,
        )?;
        writer.set_pack_ids(new_pack_ids);

        for (rg_idx, rg_plan) in plan.rg_plans.into_iter().enumerate() {
            if rg_plan.surviving_indices.is_empty() {
                continue;
            }

            let surviving_batch = gather_surviving_non_payload_batch(
                &rg_plan.non_payload_batch,
                &rg_plan.surviving_indices,
            )?;

            let mut has_l0_chunks = false;
            let mut remapped_refs: HashMap<usize, Vec<PayloadRefRow>> =
                HashMap::with_capacity(rg_plan.payload_refs.len());

            for (cidx, rows) in rg_plan.payload_refs {
                let path = meta.phys_col_path(cidx).ok_or(FormatError::Corrupt {
                    reason: "ExternalPayload physical column missing path during GDPR",
                })?;
                let out_pidx = writer
                    .phys_col_id_for_path(&path)
                    .ok_or(FormatError::Corrupt {
                        reason: "ExternalPayload physical column missing in GDPR output writer",
                    })?;
                let mut out_rows = Vec::with_capacity(rows.len());
                for row in rows {
                    match row {
                        PayloadRefRow::Null => out_rows.push(PayloadRefRow::Null),
                        PayloadRefRow::Inline(b) => out_rows.push(PayloadRefRow::Inline(b)),
                        PayloadRefRow::Chunks(refs) => {
                            let mut new_refs = Vec::with_capacity(refs.len());
                            for (old_pidx, old_cid) in refs {
                                if old_pidx == L0_LOCAL_PACK_IDX {
                                    has_l0_chunks = true;
                                    new_refs.push((L0_LOCAL_PACK_IDX, old_cid));
                                } else {
                                    let old_pid = *meta
                                        .schema_meta
                                        .pack_ids
                                        .get(old_pidx as usize)
                                        .ok_or(FormatError::Corrupt {
                                            reason: "payload ref pack_idx out of bounds during GDPR remap",
                                        })?;
                                    if let Some((new_pid, remap)) = pack_remap.get(&old_pid) {
                                        let new_cid = remap
                                            .get(old_cid as usize)
                                            .and_then(|opt| *opt)
                                            .ok_or(FormatError::Corrupt {
                                                reason: "surviving chunk missing from GDPR remap",
                                            })?;
                                        let new_pidx = pack_id_to_new_idx[new_pid];
                                        new_refs.push((new_pidx, new_cid));
                                    } else {
                                        let new_pidx = pack_id_to_new_idx[&old_pid];
                                        new_refs.push((new_pidx, old_cid));
                                    }
                                }
                            }
                            out_rows.push(PayloadRefRow::Chunks(new_refs));
                        }
                    }
                }
                remapped_refs.insert(out_pidx, out_rows);
            }

            let mut l0_source = if has_l0_chunks {
                let src =
                    plan.reader
                        .open_l0_payload_for_rg(rg_idx)?
                        .ok_or(FormatError::Corrupt {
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

        let write_stats = writer.finish()?;
        rewritten_files.push(RewrittenCetraFile {
            file_id: input.file_id.clone(),
            bytes: new_bytes,
            stats: write_stats,
        });
    }

    Ok(GdprRewriteResult {
        rewritten_files,
        new_packs,
        retired_pack_ids,
        stats,
    })
}

#[derive(Default)]
struct PackFrameRewriteCounts {
    frames_copied_verbatim: usize,
    frames_rewritten: usize,
    frames_dropped: usize,
    chunks_purged: usize,
    bytes_purged: u64,
}

#[allow(clippy::type_complexity)]
fn rewrite_pack_frames_into_writer<W: Write>(
    pack: &ChunkPackReader,
    new_pack_id: [u8; 16],
    live: &Bitmap,
    boundary_utf8: &Bitmap,
    out: W,
    cancel: Option<&Arc<dyn CancelFlag>>,
) -> Result<(W, PackWriteStats, Vec<Option<u32>>, PackFrameRewriteCounts), FormatError> {
    let toc = pack.toc();
    let total_chunks = live.len();
    let enable_trigram_skip = (toc.postscript.flags & PACK_FLAG_HAS_TRIGRAM) != 0
        || toc.postscript.trigram_len > 0
        || (toc.postscript.flags & PACK_FLAG_HAS_POSTING) != 0
        || toc.postscript.posting_len > 0;
    let posting_granularity = pack
        .read_posting_meta()?
        .map(|m| m.granularity)
        .unwrap_or_else(PackPostingGranularity::from_env);
    let pack_opts = PackWriteOptions {
        codec: default_gdpr_pack_codec(),
        zstd_level: 3,
        target_frame_raw_bytes: 64 * 1024,
        enable_trigram_skip,
        posting_granularity,
        max_frame_raw_bytes_cap: None,
        compress_toc_lz4: (toc.postscript.flags & (PACK_FLAG_TOC_LZ4 | PACK_FLAG_TOC_ZSTD)) != 0,
        emit_hash_table: toc.postscript.hash_table_off != 0,
        write_threads: 1,
    };
    let mut builder = ChunkPackBuilder::new_streaming(new_pack_id, pack_opts, out)?;
    builder.enable_boundary_tracking();

    let hashes = pack.read_hash_table()?;
    let hashes_ok = !pack_opts.emit_hash_table || hashes.len() == total_chunks;
    let edges = pack.read_edge_table()?;
    let mut chunk_remap = vec![None; total_chunks];
    let mut counts = PackFrameRewriteCounts::default();

    if toc.frames_contiguous {
        for (fid, f_entry) in toc.frames.iter().enumerate() {
            check_cancel(cancel)?;
            let first_cid = f_entry.first_chunk_id as usize;
            let cnt = f_entry.chunk_count as usize;
            let live_in_frame = (first_cid..first_cid + cnt)
                .filter(|&c| live.get(c))
                .count();

            if live_in_frame == 0 {
                counts.frames_dropped += 1;
                counts.chunks_purged += cnt;
                for cid in first_cid..first_cid + cnt {
                    counts.bytes_purged = counts
                        .bytes_purged
                        .saturating_add(u64::from(toc.chunks[cid].raw_len));
                }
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
            // Disable verbatim frame copy whenever trigram/posting index is enabled so
            // surviving chunks are re-indexed cleanly without leaking erased trigrams.
            let trigram_verbatim_ok =
                !pack_opts.enable_trigram_skip && toc.postscript.posting_len == 0;

            if live_in_frame == cnt
                && frame_has_no_slack(&toc.chunks[first_cid..first_cid + cnt], f_entry.raw_len)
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
                    &[],
                    edge_slice,
                )?;
                for (offset, new_cid) in new_cids.into_iter().enumerate() {
                    let old_cid = first_cid + offset;
                    chunk_remap[old_cid] = Some(new_cid);
                    if boundary_utf8.get(old_cid) {
                        builder.mark_boundary_chunk(new_cid);
                    }
                }
                counts.frames_copied_verbatim += 1;
            } else {
                let decoded = pack.read_frame_decompressed(fid as u32)?;
                for (old_cid, slot) in chunk_remap.iter_mut().enumerate().skip(first_cid).take(cnt)
                {
                    let loc = toc.chunks[old_cid];
                    if live.get(old_cid) {
                        let start = loc.offset_in_frame as usize;
                        let end = start.checked_add(loc.raw_len as usize).ok_or(
                            FormatError::Corrupt {
                                reason: "chunk slice offset overflow during GDPR",
                            },
                        )?;
                        let slice = decoded.get(start..end).ok_or(FormatError::Corrupt {
                            reason: "chunk slice out of decompressed frame bounds during GDPR",
                        })?;
                        let new_cid = builder.intern_chunk(slice)?;
                        *slot = Some(new_cid);
                        if boundary_utf8.get(old_cid) {
                            builder.mark_boundary_chunk(new_cid);
                        }
                    } else {
                        counts.chunks_purged += 1;
                        counts.bytes_purged =
                            counts.bytes_purged.saturating_add(u64::from(loc.raw_len));
                    }
                }
                counts.frames_rewritten += 1;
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
                    counts.chunks_purged += 1;
                    counts.bytes_purged = counts
                        .bytes_purged
                        .saturating_add(u64::from(toc.chunks[old_cid].raw_len));
                }
            }
            if live_cids.is_empty() {
                counts.frames_dropped += 1;
                continue;
            }
            let decoded = pack.read_frame_decompressed(fid as u32)?;
            for old_cid in live_cids {
                let loc = toc.chunks[old_cid];
                let start = loc.offset_in_frame as usize;
                let end = start
                    .checked_add(loc.raw_len as usize)
                    .ok_or(FormatError::Corrupt {
                        reason: "chunk slice offset overflow during GDPR",
                    })?;
                let slice = decoded.get(start..end).ok_or(FormatError::Corrupt {
                    reason: "chunk slice out of decompressed frame bounds during GDPR",
                })?;
                let new_cid = builder.intern_chunk(slice)?;
                chunk_remap[old_cid] = Some(new_cid);
                if boundary_utf8.get(old_cid) {
                    builder.mark_boundary_chunk(new_cid);
                }
            }
            counts.frames_rewritten += 1;
        }
    }

    let (done_out, stats) = builder.finish_into_inner()?;
    Ok((done_out, stats, chunk_remap, counts))
}

fn copy_range_to_spill(
    reader: &dyn RangeReader,
    offset: u64,
    len: u64,
    spill_threshold_bytes: usize,
) -> Result<SpillBuffer, FormatError> {
    const CHUNK: u64 = 1024 * 1024;
    let mut spill = SpillBuffer::new(spill_threshold_bytes);
    let mut pos = 0u64;
    while pos < len {
        let take = (len - pos).min(CHUNK);
        let start = offset.checked_add(pos).ok_or(FormatError::BoundsExceeded {
            reason: "embedded pack copy offset overflow",
        })?;
        let end = start.checked_add(take).ok_or(FormatError::BoundsExceeded {
            reason: "embedded pack copy end overflow",
        })?;
        let bytes = reader.read_range(start..end)?;
        if bytes.len() as u64 != take {
            return Err(FormatError::Corrupt {
                reason: "short read while copying embedded pack verbatim",
            });
        }
        spill.write_all(&bytes)?;
        pos += take;
    }
    Ok(spill)
}

fn normalize_gdpr_write_options(opts: &mut WriteOptions) {
    opts.pack_mode = match opts.profile {
        WriteProfile::L0Fast => PackMode::LocalL0,
        WriteProfile::L1Compact => PackMode::External,
    };
    opts.pack_paths.clear();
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
    batch: &DecodedBatch,
    surviving_indices: &[u32],
) -> Result<DecodedBatch, FormatError> {
    if surviving_indices.len() == batch.raw_len() {
        return Ok(batch.clone());
    }
    let schema = batch.schema();
    let new_len = surviving_indices.len();
    let mut new_cols = Vec::with_capacity(schema.len());
    for col in batch.columns() {
        if let DecodedColumn::Const { value, .. } = col.as_ref() {
            new_cols.push(DecodedColumn::try_new_const(value.clone(), new_len)?);
        } else {
            new_cols.push(col.take(surviving_indices, None)?);
        }
    }
    DecodedBatch::try_new_all(Arc::clone(schema), new_cols, new_len)
}

fn collect_payload_col_indices(meta: &crate::reader::CetraFileMeta) -> Vec<usize> {
    (0..meta.col_dir.len())
        .filter(|&i| (meta.col_dir[i].col_flags & COL_FLAG_IS_PAYLOAD_REFS) != 0)
        .collect()
}

fn collect_payload_col_paths(
    meta: &crate::reader::CetraFileMeta,
) -> Result<Vec<String>, FormatError> {
    collect_payload_col_indices(meta)
        .into_iter()
        .map(|i| {
            meta.phys_col_path(i).ok_or(FormatError::Corrupt {
                reason: "ExternalPayload physical column missing path",
            })
        })
        .collect()
}

fn phys_col_nullable(meta: &crate::reader::CetraFileMeta, pidx: usize) -> bool {
    let fields = meta.schema().fields();
    if let Some(f) = fields.get(pidx) {
        return f.nullable;
    }
    fn find_in(
        dt: &PhysicalType,
        children: &[crate::format::ShreddedStructField],
        target: usize,
    ) -> Option<bool> {
        let mut cur = dt;
        while let PhysicalType::List(inner) = cur {
            cur = inner.as_ref();
        }
        let PhysicalType::Struct(sfields) = cur else {
            return None;
        };
        for sf in children {
            let f = &sfields[sf.field_idx as usize];
            if sf.phys_col_id as usize == target {
                return Some(f.nullable);
            }
            if !sf.children.is_empty()
                && let Some(n) = find_in(&f.data_type, &sf.children, target)
            {
                return Some(n);
            }
        }
        None
    }
    for dir in &meta.schema_meta.shredded_structs {
        if let Some(n) = find_in(
            &fields[dir.logical_col_idx as usize].data_type,
            &dir.children,
            pidx,
        ) {
            return n;
        }
    }
    true
}

#[inline]
fn gdpr_inactive_payload_ref(nullable: bool) -> PayloadRefRow {
    if nullable {
        PayloadRefRow::Null
    } else {
        PayloadRefRow::Inline(Vec::new())
    }
}

fn decode_gdpr_ancestors(
    reader: &CetraReader,
    meta: &crate::reader::CetraFileMeta,
    rg_idx: usize,
    mb_idx: usize,
    mb_rows: usize,
    ancestor_headers: &[usize],
) -> Result<Option<AncestorChainMap>, FormatError> {
    if ancestor_headers.is_empty() {
        return Ok(None);
    }
    let anc = decode_ancestor_chain_map(
        meta,
        rg_idx,
        mb_idx,
        mb_rows,
        ancestor_headers,
        &|hdr_blk| reader.read_block_body(hdr_blk).map(Cow::Owned),
    )?;
    Ok(Some(anc))
}

fn derive_write_options_from_meta(meta: &crate::reader::CetraFileMeta) -> WriteOptions {
    let profile = if (meta.postscript.flags & FLAG_L1_COMPACT) != 0 {
        WriteProfile::L1Compact
    } else {
        WriteProfile::L0Fast
    };
    let fields = meta.schema().fields();
    let mut opts = WriteOptions::new(profile);
    opts.sort_cols = meta.schema_meta.sort_cols.clone();
    opts.payload_cols = (0..meta.col_dir.len())
        .filter(|&i| {
            let cd = &meta.col_dir[i];
            (cd.col_flags & COL_FLAG_IS_SHREDDED_SUBCOL) == 0
                && (cd.col_flags & COL_FLAG_IS_PAYLOAD_REFS) != 0
        })
        .filter_map(|i| meta.phys_col_path(i))
        .collect();
    opts.layout.wide_cols = fields
        .iter()
        .enumerate()
        .filter(|&(i, _)| meta.col_dir[i].locality_group == LocalityGroup::WideRow)
        .map(|(_, f)| f.name.clone())
        .collect();
    let core_structs: Vec<String> = fields
        .iter()
        .enumerate()
        .filter(|&(i, f)| {
            matches!(f.data_type, PhysicalType::Struct(_))
                && meta.col_dir[i].locality_group == LocalityGroup::Core
        })
        .map(|(_, f)| f.name.clone())
        .collect();
    if !core_structs.is_empty() {
        opts.layout.core_col_tiers.push(core_structs);
    }
    opts.layout.auto_promote_wide_utf8 = false;

    let mut bloom_cols = Vec::new();
    let mut hot_bloom: Option<String> = None;
    let mut trigram_cols = Vec::new();
    for i in 0..meta.col_dir.len() {
        let cd = &meta.col_dir[i];
        if (cd.col_flags & COL_FLAG_IS_SHREDDED_SUBCOL) != 0 {
            continue;
        }
        if i < fields.len() && cd.bloom_len > 0 {
            let name = fields[i].name.clone();
            bloom_cols.push(name.clone());
            if (cd.col_flags & crate::format::COL_FLAG_BLOOM_IN_HOT_TAIL) != 0
                && hot_bloom.is_none()
            {
                hot_bloom = Some(name);
            }
        }
        if (cd.col_flags & crate::format::COL_FLAG_HAS_TRIGRAM_INDEX) != 0
            && let Some(path) = meta.phys_col_path(i)
        {
            trigram_cols.push(path);
        }
    }
    opts.bloom_cols = bloom_cols;
    opts.hot_bloom_col = hot_bloom;
    opts.narrow_trigram_cols = trigram_cols;
    opts.arrow_schema_ipc = meta.schema_meta.arrow_schema_ipc.clone();
    opts
}

fn derive_gdpr_pack_id(old_pack_id: [u8; 16]) -> [u8; 16] {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"cetra-gdpr-rewrite-v1:");
    hasher.update(&old_pack_id);
    let hash = hasher.finalize();
    let mut out = [0u8; 16];
    out.copy_from_slice(&hash.as_bytes()[..16]);
    if out == old_pack_id {
        out[0] ^= 0x01;
    }
    out
}

#[cfg(not(miri))]
fn default_gdpr_pack_codec() -> Codec {
    Codec::Zstd
}

#[cfg(miri)]
fn default_gdpr_pack_codec() -> Codec {
    Codec::Lz4
}

#[cfg(test)]
mod tests {
    use crate::column::{DecodedFlat, DecodedFlatColumn, FixedBinaryBuffer, Utf8Buffer};
    use crate::types::{FormatField, FormatSchema};
    use memchr::memmem;

    use super::*;
    use crate::format::{MAX_BLOCK_RAW_BYTES, read_framed_block};
    use crate::io::SliceReader;
    use crate::reader::{InMemoryPackResolver, PackResolver, ScanRequest};
    use crate::writer::test_spans_write_options;

    fn test_pack_opts() -> PackWriteOptions {
        PackWriteOptions {
            codec: default_gdpr_pack_codec(),
            zstd_level: 3,
            target_frame_raw_bytes: 16 * 1024,
            enable_trigram_skip: true,
            posting_granularity: PackPostingGranularity::Frame,
            max_frame_raw_bytes_cap: None,
            compress_toc_lz4: true,
            emit_hash_table: true,
            write_threads: 1,
        }
    }

    fn make_gdpr_schema() -> Arc<FormatSchema> {
        Arc::new(
            FormatSchema::try_new(vec![
                FormatField::new("user_id", PhysicalType::Utf8, false),
                FormatField::new("name", PhysicalType::Utf8, false),
                FormatField::new("input", PhysicalType::Utf8, true),
            ])
            .unwrap(),
        )
    }

    fn build_gdpr_batch(schema: &Arc<FormatSchema>, rows: &[(&str, &str, &str)]) -> DecodedBatch {
        let uids: Vec<&str> = rows.iter().map(|r| r.0).collect();
        let names: Vec<&str> = rows.iter().map(|r| r.1).collect();
        let inputs: Vec<&str> = rows.iter().map(|r| r.2).collect();
        DecodedBatch::try_new_all(
            Arc::clone(schema),
            vec![
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Utf8(Utf8Buffer::try_from_slices(uids).unwrap()),
                        None,
                    )
                    .unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Utf8(Utf8Buffer::try_from_slices(names).unwrap()),
                        None,
                    )
                    .unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Utf8(Utf8Buffer::try_from_slices(inputs).unwrap()),
                        None,
                    )
                    .unwrap(),
                ),
            ],
            rows.len(),
        )
        .unwrap()
    }

    #[test]
    fn gdpr_rewrite_day_leaves_zero_erased_bytes_raw_and_decompressed_and_copies_live_frames() {
        let schema = FormatSchema::try_new_arc(vec![
            FormatField::new("user_id", PhysicalType::Utf8, false),
            FormatField::new("name", PhysicalType::Utf8, false),
            FormatField::new("input", PhysicalType::Utf8, true),
        ])
        .unwrap();

        // Build a shared .ctpk pack with 3 distinct frame regimes (`target_frame_raw_bytes = 16 KiB`,
        // each chunk <= 8192 B so structural/CDC keeps it as 1 chunk):
        // - Frame 0: 100% dead (2 chunks belonging only to erased user `user_erased` -> dropped!)
        // - Frame 1: Mixed (1 erased + 1 surviving -> decompressed & purged!)
        // - Frame 2: 100% live (2 chunks belonging only to surviving users -> copied byte-for-byte verbatim!)
        let pack_id = [0x91u8; 16];
        let mut pb = ChunkPackBuilder::new(pack_id, test_pack_opts());

        let erased_secret_0a = format!("ERASED_PII_MARKER_ALPHA_{}", "x".repeat(8_000));
        let erased_secret_0b = format!("ERASED_PII_MARKER_GAMMA_{}", "w".repeat(8_168));
        let erased_secret_1 = format!("ERASED_PII_MARKER_BETA_{}", "y".repeat(8_000));
        let shared_keep = format!("SHARED_SURVIVING_SYSTEM_PROMPT_{}", "s".repeat(8_160));
        let live_frame2_a = format!("LIVE_VERBATIM_FRAME_A_{}", "z".repeat(4_000));
        let live_frame2_b = format!("LIVE_VERBATIM_FRAME_B_{}", "q".repeat(400));
        let inline_erased = "ERASED_INLINE_SECRET_999";

        let mut opts = test_spans_write_options(WriteProfile::L1Compact);
        opts.payload_cols = vec!["input".to_owned()];
        opts.pack_id = Some(pack_id);

        // File A (has erased rows + surviving rows)
        let batch_a = build_gdpr_batch(
            &schema,
            &[
                ("user_erased", "span_0", &erased_secret_0a),
                ("user_erased", "span_0b", &erased_secret_0b),
                ("user_erased", "span_1", &erased_secret_1),
                ("user_keep_1", "span_2", &shared_keep),
                ("user_erased", "span_3", inline_erased),
            ],
        );
        let mut file_a_bytes = Vec::new();
        {
            let mut wa = CetraWriter::new(
                std::io::Cursor::new(&mut file_a_bytes),
                Arc::clone(&schema),
                opts.clone(),
                Some(&mut pb),
            )
            .unwrap();
            wa.write_batch(&batch_a).unwrap();
            wa.finish().unwrap();
        }

        // File B (100% surviving rows, referencing pack Frame 2 -> untouched rows, BUT references rewritten pack!)
        // Use enough >256 B external chunks inside Frame 2 (< 16 KiB total) so the SoA Pack TOC
        // exceeds `compress_guarded`'s 16-byte savings floor in both source and rewritten packs.
        let live_frame2_extras: Vec<String> = (0..18)
            .map(|k| format!("LIVE_VERBATIM_FRAME_X_{k:02}_{}", "q".repeat(400)))
            .collect();
        let mut b_rows: Vec<(&str, &str, &str)> = vec![
            ("user_keep_2", "span_4", &live_frame2_a),
            ("user_keep_2", "span_4b", &live_frame2_b),
        ];
        let b_names: Vec<String> = (0..18).map(|k| format!("span_4x_{k:02}")).collect();
        for (name, val) in b_names.iter().zip(live_frame2_extras.iter()) {
            b_rows.push(("user_keep_2", name, val));
        }
        let batch_b = build_gdpr_batch(&schema, &b_rows);
        let mut file_b_bytes = Vec::new();
        {
            let mut wb = CetraWriter::new(
                std::io::Cursor::new(&mut file_b_bytes),
                Arc::clone(&schema),
                opts,
                Some(&mut pb),
            )
            .unwrap();
            wb.write_batch(&batch_b).unwrap();
            wb.finish().unwrap();
        }

        // File C (self-contained L0Fast with no erased rows -> must NOT be rewritten!)
        let mut opts_c = test_spans_write_options(WriteProfile::L0Fast);
        opts_c.payload_cols = vec!["input".to_owned()];
        let batch_c = build_gdpr_batch(&schema, &[("user_keep_3", "span_5", "clean_l0_payload")]);
        let mut file_c_bytes = Vec::new();
        {
            let mut wc = CetraWriter::new(
                std::io::Cursor::new(&mut file_c_bytes),
                Arc::clone(&schema),
                opts_c,
                None,
            )
            .unwrap();
            wc.write_batch(&batch_c).unwrap();
            wc.finish().unwrap();
        }

        let mut old_pack_bytes = Vec::new();
        pb.finish(&mut old_pack_bytes).unwrap();
        let old_pack_reader =
            ChunkPackReader::open(Arc::new(SliceReader::new(old_pack_bytes.clone()))).unwrap();
        assert_eq!(old_pack_reader.toc().frames.len(), 3);

        let inputs = vec![
            GdprFileInput {
                file_id: "file_a".to_owned(),
                reader: Arc::new(SliceReader::new(file_a_bytes)),
                write_options: None,
            },
            GdprFileInput {
                file_id: "file_b".to_owned(),
                reader: Arc::new(SliceReader::new(file_b_bytes)),
                write_options: None,
            },
            GdprFileInput {
                file_id: "file_c".to_owned(),
                reader: Arc::new(SliceReader::new(file_c_bytes)),
                write_options: None,
            },
        ];
        let mut packs: HashMap<[u8; 16], Arc<dyn RangeReader>> = HashMap::new();
        packs.insert(pack_id, Arc::new(SliceReader::new(old_pack_bytes)));

        let report = gdpr_rewrite_day(&inputs, &packs, &|batch, row| {
            matches!(
                batch.column_by_name("user_id").and_then(|c| c.get_scalar(row).ok()),
                Some(crate::types::ScalarValue::Utf8(ref u)) if u == "user_erased"
            )
        })
        .unwrap();

        assert_eq!(
            report.stats.files_rewritten, 2,
            "only file_a and file_b should be rewritten"
        );
        assert_eq!(report.stats.packs_rewritten, 1);
        assert_eq!(report.stats.frames_dropped, 1, "Frame 0 must be dropped");
        assert_eq!(
            report.stats.frames_rewritten, 2,
            "Frame 1 and Frame 2 must be rewritten when trigram/posting index is enabled"
        );
        assert_eq!(
            report.stats.frames_copied_verbatim, 0,
            "verbatim copy is disabled when trigram/posting index is enabled"
        );
        assert_eq!(report.stats.chunks_purged, 3);
        assert_eq!(report.retired_pack_ids, vec![pack_id]);
        assert_eq!(report.new_packs.len(), 1);

        let new_pack = &report.new_packs[0];
        let new_pack_reader =
            ChunkPackReader::open(Arc::new(SliceReader::new(new_pack.bytes.clone()))).unwrap();
        assert_ne!(
            old_pack_reader.postscript().flags & (PACK_FLAG_TOC_LZ4 | PACK_FLAG_TOC_ZSTD),
            0,
            "source pack must have compressed TOC"
        );
        assert_ne!(
            new_pack_reader.postscript().flags & (PACK_FLAG_TOC_LZ4 | PACK_FLAG_TOC_ZSTD),
            0,
            "rewritten pack must retain compressed TOC flag"
        );

        // Proof 2: ZERO erased bytes in raw AND decompressed bytes of ALL rewritten packs & files!
        let erased_needles: [&[u8]; 5] = [
            b"user_erased",
            b"ERASED_PII_MARKER_ALPHA",
            b"ERASED_PII_MARKER_BETA",
            b"ERASED_PII_MARKER_GAMMA",
            b"ERASED_INLINE_SECRET_999",
        ];

        // Check raw & decompressed pack frames
        for needle in erased_needles {
            assert!(
                memmem::find(&new_pack.bytes, needle).is_none(),
                "raw new_pack contained erased marker!"
            );
        }
        for fid in 0..new_pack_reader.toc().frames.len() as u32 {
            let dec = new_pack_reader.read_frame_decompressed(fid).unwrap();
            for needle in erased_needles {
                assert!(
                    memmem::find(&dec, needle).is_none(),
                    "decompressed pack frame {fid} contained erased marker!"
                );
            }
        }

        // Check raw & decompressed .cetra blocks + readable surviving data
        let mut resolver = InMemoryPackResolver::new();
        resolver.insert(new_pack.new_pack_id, Arc::new(new_pack_reader));
        let resolver: Arc<dyn PackResolver> = Arc::new(resolver);

        for rw in &report.rewritten_files {
            for needle in erased_needles {
                assert!(
                    memmem::find(&rw.bytes, needle).is_none(),
                    "raw rewritten file {} contained erased marker!",
                    rw.file_id
                );
            }
            let r = CetraReader::open(
                Arc::new(SliceReader::new(rw.bytes.clone())),
                Some(Arc::clone(&resolver)),
            )
            .unwrap();
            r.verify_full().unwrap();

            for blk in &r.meta().block_dir {
                if blk.stored_len > 0 {
                    let s = blk.offset as usize;
                    let e = s + crate::format::BLOCK_FRAME_HEADER_LEN + blk.stored_len as usize;
                    let (_, _, body) =
                        read_framed_block(&rw.bytes[s..e], MAX_BLOCK_RAW_BYTES).unwrap();
                    for needle in erased_needles {
                        assert!(
                            memmem::find(&body, needle).is_none(),
                            "decompressed block in {} contained erased marker!",
                            rw.file_id
                        );
                    }
                }
            }

            let batches = r.scan(&ScanRequest::default()).unwrap();
            assert_eq!(batches.len(), 1);
            if rw.file_id == "file_a" {
                assert_eq!(batches[0].num_rows(), 1);
                assert_eq!(
                    batches[0].column(2).unwrap().get_scalar(0).unwrap(),
                    crate::types::ScalarValue::Utf8(shared_keep.clone())
                );
            } else if rw.file_id == "file_b" {
                assert_eq!(batches[0].num_rows(), 20);
                assert_eq!(
                    batches[0].column(2).unwrap().get_scalar(0).unwrap(),
                    crate::types::ScalarValue::Utf8(live_frame2_a.clone())
                );
                assert_eq!(
                    batches[0].column(2).unwrap().get_scalar(1).unwrap(),
                    crate::types::ScalarValue::Utf8(live_frame2_b.clone())
                );
                for (k, extra) in live_frame2_extras.iter().enumerate() {
                    assert_eq!(
                        batches[0].column(2).unwrap().get_scalar(2 + k).unwrap(),
                        crate::types::ScalarValue::Utf8(extra.clone())
                    );
                }
            }
        }

        // Proof 1: Verbatim raw frame copy check for Frame 2 when `enable_trigram_skip: false`!
        let no_tri_pack_id = [0x92u8; 16];
        let no_tri_pack_opts = PackWriteOptions {
            enable_trigram_skip: false,
            ..test_pack_opts()
        };
        let mut pb_nt = ChunkPackBuilder::new(no_tri_pack_id, no_tri_pack_opts);
        let mut opts_nt = test_spans_write_options(WriteProfile::L1Compact);
        opts_nt.payload_cols = vec!["input".to_owned()];
        opts_nt.pack_id = Some(no_tri_pack_id);
        let mut file_a_nt = Vec::new();
        {
            let mut wa = CetraWriter::new(
                std::io::Cursor::new(&mut file_a_nt),
                Arc::clone(&schema),
                opts_nt.clone(),
                Some(&mut pb_nt),
            )
            .unwrap();
            wa.write_batch(&batch_a).unwrap();
            wa.finish().unwrap();
        }
        let mut file_b_nt = Vec::new();
        {
            let mut wb = CetraWriter::new(
                std::io::Cursor::new(&mut file_b_nt),
                Arc::clone(&schema),
                opts_nt,
                Some(&mut pb_nt),
            )
            .unwrap();
            wb.write_batch(&batch_b).unwrap();
            wb.finish().unwrap();
        }
        let mut old_pack_nt = Vec::new();
        pb_nt.finish(&mut old_pack_nt).unwrap();
        let old_pack_nt_reader =
            ChunkPackReader::open(Arc::new(SliceReader::new(old_pack_nt.clone()))).unwrap();
        let inputs_nt = vec![
            GdprFileInput {
                file_id: "file_a_nt".to_owned(),
                reader: Arc::new(SliceReader::new(file_a_nt)),
                write_options: None,
            },
            GdprFileInput {
                file_id: "file_b_nt".to_owned(),
                reader: Arc::new(SliceReader::new(file_b_nt)),
                write_options: None,
            },
        ];
        let mut packs_nt: HashMap<[u8; 16], Arc<dyn RangeReader>> = HashMap::new();
        packs_nt.insert(no_tri_pack_id, Arc::new(SliceReader::new(old_pack_nt)));
        let report_nt = gdpr_rewrite_day(&inputs_nt, &packs_nt, &|batch, row| {
            matches!(
                batch.column_by_name("user_id").and_then(|c| c.get_scalar(row).ok()),
                Some(crate::types::ScalarValue::Utf8(ref u)) if u == "user_erased"
            )
        })
        .unwrap();
        assert_eq!(report_nt.stats.frames_dropped, 1);
        assert_eq!(report_nt.stats.frames_rewritten, 1);
        assert_eq!(report_nt.stats.frames_copied_verbatim, 1);
        let new_pack_nt_reader = ChunkPackReader::open(Arc::new(SliceReader::new(
            report_nt.new_packs[0].bytes.clone(),
        )))
        .unwrap();
        assert_eq!(
            new_pack_nt_reader.read_frame_raw(1).unwrap(),
            old_pack_nt_reader.read_frame_raw(2).unwrap(),
            "100%-live frame must be copied byte-for-byte when enable_trigram_skip is false"
        );
    }

    #[test]
    fn gdpr_rewrite_purges_l0_local_payloads_and_handles_fully_erased_file() {
        let schema = FormatSchema::try_new_arc(vec![
            FormatField::new("user_id", PhysicalType::Utf8, false),
            FormatField::new("input", PhysicalType::Utf8, true),
        ])
        .unwrap();

        let mut opts = test_spans_write_options(WriteProfile::L0Fast);
        opts.payload_cols = vec!["input".to_owned()];

        let dead_l0 = format!("DEAD_L0_SECRET_{}", "d".repeat(600));
        let live_l0 = format!("LIVE_L0_KEEP_{}", "k".repeat(600));
        let batch = DecodedBatch::try_new_all(
            Arc::clone(&schema),
            vec![
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Utf8(
                            Utf8Buffer::try_from_slices(["u_dead", "u_live"]).unwrap(),
                        ),
                        None,
                    )
                    .unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Utf8(
                            Utf8Buffer::try_from_slices([dead_l0.as_str(), live_l0.as_str()])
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

        let mut l0_bytes = Vec::new();
        let mut w = CetraWriter::new(
            std::io::Cursor::new(&mut l0_bytes),
            Arc::clone(&schema),
            opts,
            None,
        )
        .unwrap();
        w.write_batch(&batch).unwrap();
        w.finish().unwrap();

        let inputs = vec![GdprFileInput {
            file_id: "l0_file".to_owned(),
            reader: Arc::new(SliceReader::new(l0_bytes)),
            write_options: None,
        }];
        let packs = HashMap::new();
        let report = gdpr_rewrite_day(&inputs, &packs, &|b, row| {
            matches!(
                b.column_by_name("user_id").and_then(|c| c.get_scalar(row).ok()),
                Some(crate::types::ScalarValue::Utf8(ref u)) if u == "u_dead"
            )
        })
        .unwrap();

        assert_eq!(report.rewritten_files.len(), 1);
        let rw = &report.rewritten_files[0];
        assert!(memmem::find(&rw.bytes, b"DEAD_L0_SECRET").is_none());
        assert!(memmem::find(&rw.bytes, b"u_dead").is_none());

        let r = CetraReader::open(Arc::new(SliceReader::new(rw.bytes.clone())), None).unwrap();
        r.verify_full().unwrap();
        let out = r.scan(&ScanRequest::default()).unwrap();
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].num_rows(), 1);
        assert_eq!(
            out[0].column(1).unwrap().get_scalar(0).unwrap(),
            crate::types::ScalarValue::Utf8(format!("LIVE_L0_KEEP_{}", "k".repeat(600)))
        );
    }

    #[test]
    fn gdpr_rewrite_handles_100_percent_erased_l1_and_l0_files() {
        let schema = FormatSchema::try_new_arc(vec![
            FormatField::new("user_id", PhysicalType::Utf8, false),
            FormatField::new("name", PhysicalType::Utf8, false),
            FormatField::new("input", PhysicalType::Utf8, true),
        ])
        .unwrap();

        let pack_id = [0x44u8; 16];
        let mut pb = ChunkPackBuilder::new(pack_id, test_pack_opts());
        let mut opts = test_spans_write_options(WriteProfile::L1Compact);
        opts.payload_cols = vec!["input".to_owned()];
        opts.pack_id = Some(pack_id);

        let secret = format!("ALL_ERASED_SECRET_{}", "z".repeat(1024));
        let batch = build_gdpr_batch(&schema, &[("u_all_dead", "op", &secret)]);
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

        let inputs = vec![GdprFileInput {
            file_id: "dead_l1".to_owned(),
            reader: Arc::new(SliceReader::new(file_bytes)),
            write_options: None,
        }];
        let mut packs: HashMap<[u8; 16], Arc<dyn RangeReader>> = HashMap::new();
        packs.insert(pack_id, Arc::new(SliceReader::new(pack_bytes)));

        // Erase 100% of rows!
        let report = gdpr_rewrite_day(&inputs, &packs, &|_, _| true).unwrap();
        assert_eq!(report.stats.files_rewritten, 1);
        assert_eq!(report.stats.packs_rewritten, 0);
        assert_eq!(report.retired_pack_ids, vec![pack_id]);
        assert!(report.new_packs.is_empty());

        let rw = &report.rewritten_files[0];
        assert_eq!(rw.stats.row_count, 0);
        assert!(rw.stats.pack_ids.is_empty());
        assert!(memmem::find(&rw.bytes, b"ALL_ERASED_SECRET").is_none());
        assert!(memmem::find(&rw.bytes, b"u_all_dead").is_none());

        let r = CetraReader::open(Arc::new(SliceReader::new(rw.bytes.clone())), None).unwrap();
        r.verify_full().unwrap();
        assert_eq!(r.meta().row_count(), 0);
        assert!(r.meta().schema_meta.pack_ids.is_empty());
        assert!(r.scan(&ScanRequest::default()).unwrap().is_empty());
    }

    #[test]
    fn gdpr_rewrite_multi_pack_prunes_unreferenced_packs_and_forces_payload_cols() {
        let schema = FormatSchema::try_new_arc(vec![
            FormatField::new("user_id", PhysicalType::Utf8, false),
            FormatField::new("name", PhysicalType::Utf8, false),
            FormatField::new("input", PhysicalType::Utf8, true),
        ])
        .unwrap();

        // Build two distinct packs: pack_a and pack_b.
        let pack_a_id = [0xA1u8; 16];
        let pack_b_id = [0xB2u8; 16];
        let mut pb_a = ChunkPackBuilder::new(pack_a_id, test_pack_opts());
        let mut pb_b = ChunkPackBuilder::new(pack_b_id, test_pack_opts());

        let keep_a_payload = format!("KEEP_PACK_A_{}", "a".repeat(600));
        let dead_b_payload = format!("ERASE_PACK_B_{}", "b".repeat(600));
        let other_b_payload = format!("OTHER_FILE_KEEP_B_{}", "c".repeat(600));

        let cid_a = pb_a.intern_chunk(keep_a_payload.as_bytes()).unwrap();
        let cid_b_dead = pb_b.intern_chunk(dead_b_payload.as_bytes()).unwrap();
        let cid_b_live = pb_b.intern_chunk(other_b_payload.as_bytes()).unwrap();

        let mut opts_multi = test_spans_write_options(WriteProfile::L1Compact);
        opts_multi.payload_cols = vec!["input".to_owned()];

        // File 1 references BOTH pack_a (row 0, surviving) and pack_b (row 1, erased!).
        let batch1 = build_gdpr_batch(&schema, &[("u_keep", "op0", ""), ("u_erase", "op1", "")]);
        let mut refs1 = HashMap::new();
        refs1.insert(
            2usize,
            vec![
                PayloadRefRow::Chunks(vec![(0u16, cid_a)]),
                PayloadRefRow::Chunks(vec![(1u16, cid_b_dead)]),
            ],
        );
        let mut file1_bytes = Vec::new();
        {
            let mut w1 = CetraWriter::new(
                std::io::Cursor::new(&mut file1_bytes),
                Arc::clone(&schema),
                opts_multi.clone(),
                None,
            )
            .unwrap();
            w1.set_pack_ids(vec![pack_a_id, pack_b_id]);
            w1.write_batch_with_prechunked_refs(&batch1, &refs1, None)
                .unwrap();
            w1.finish().unwrap();
        }

        // File 2 keeps cid_b_live alive in pack_b so pack_b is NOT 100%-dead (only rewritten).
        let batch2 = build_gdpr_batch(&schema, &[("u_other", "op2", "")]);
        let mut refs2 = HashMap::new();
        refs2.insert(
            2usize,
            vec![PayloadRefRow::Chunks(vec![(0u16, cid_b_live)])],
        );
        let mut file2_bytes = Vec::new();
        {
            let mut w2 = CetraWriter::new(
                std::io::Cursor::new(&mut file2_bytes),
                Arc::clone(&schema),
                opts_multi,
                None,
            )
            .unwrap();
            w2.set_pack_ids(vec![pack_b_id]);
            w2.write_batch_with_prechunked_refs(&batch2, &refs2, None)
                .unwrap();
            w2.finish().unwrap();
        }

        let mut pack_a_bytes = Vec::new();
        pb_a.finish(&mut pack_a_bytes).unwrap();
        let mut pack_b_bytes = Vec::new();
        pb_b.finish(&mut pack_b_bytes).unwrap();

        // Pass `WriteOptions::default()` (missing `payload_cols: ["input"]`) on file1 to prove
        // GDPR forces `payload_cols` to match input `meta`'s `ExternalPayload` columns!
        let inputs = vec![
            GdprFileInput {
                file_id: "file_multi".to_owned(),
                reader: Arc::new(SliceReader::new(file1_bytes)),
                write_options: Some(WriteOptions::default()),
            },
            GdprFileInput {
                file_id: "file_b_only".to_owned(),
                reader: Arc::new(SliceReader::new(file2_bytes)),
                write_options: None,
            },
        ];
        let mut packs: HashMap<[u8; 16], Arc<dyn RangeReader>> = HashMap::new();
        packs.insert(pack_a_id, Arc::new(SliceReader::new(pack_a_bytes.clone())));
        packs.insert(pack_b_id, Arc::new(SliceReader::new(pack_b_bytes)));

        let report = gdpr_rewrite_day(&inputs, &packs, &|b, row| {
            matches!(
                b.column_by_name("user_id").and_then(|c| c.get_scalar(row).ok()),
                Some(crate::types::ScalarValue::Utf8(ref u)) if u == "u_erase"
            )
        })
        .unwrap();

        let rw_multi = report
            .rewritten_files
            .iter()
            .find(|f| f.file_id == "file_multi")
            .unwrap();
        let rw_b = report
            .rewritten_files
            .iter()
            .find(|f| f.file_id == "file_b_only")
            .unwrap();

        // file_multi no longer references pack_b at all -> its `pack_ids` must ONLY contain pack_a!
        assert_eq!(rw_multi.stats.pack_ids, vec![pack_a_id]);
        assert!(memmem::find(&rw_multi.bytes, b"ERASE_PACK_B").is_none());

        let mut resolver = InMemoryPackResolver::new();
        resolver.insert_bytes(pack_a_id, pack_a_bytes).unwrap();
        for np in &report.new_packs {
            assert!(memmem::find(&np.bytes, b"ERASE_PACK_B").is_none());
            resolver
                .insert_bytes(np.new_pack_id, np.bytes.clone())
                .unwrap();
        }
        let resolver: Arc<dyn PackResolver> = Arc::new(resolver);

        let r1 = CetraReader::open(
            Arc::new(SliceReader::new(rw_multi.bytes.clone())),
            Some(Arc::clone(&resolver)),
        )
        .unwrap();
        r1.verify_full().unwrap();
        let out1 = r1.scan(&ScanRequest::default()).unwrap();
        assert_eq!(out1[0].num_rows(), 1);
        assert_eq!(
            out1[0].column(2).unwrap().get_scalar(0).unwrap(),
            crate::types::ScalarValue::Utf8(keep_a_payload)
        );

        let r2 = CetraReader::open(
            Arc::new(SliceReader::new(rw_b.bytes.clone())),
            Some(Arc::clone(&resolver)),
        )
        .unwrap();
        r2.verify_full().unwrap();
        let out2 = r2.scan(&ScanRequest::default()).unwrap();
        assert_eq!(out2[0].num_rows(), 1);
        assert_eq!(
            out2[0].column(2).unwrap().get_scalar(0).unwrap(),
            crate::types::ScalarValue::Utf8(other_b_payload)
        );
    }

    #[cfg(not(miri))]
    #[test]
    fn gdpr_rewrite_purges_dict_compressed_pack_and_strips_dict_section() {
        let schema = FormatSchema::try_new_arc(vec![
            FormatField::new("user_id", PhysicalType::Utf8, false),
            FormatField::new("name", PhysicalType::Utf8, false),
            FormatField::new("input", PhysicalType::Utf8, true),
        ])
        .unwrap();

        let pack_id = [0xD1u8; 16];
        let pack_opts = PackWriteOptions {
            codec: Codec::Zstd,
            zstd_level: 3,
            target_frame_raw_bytes: 256 * 1024,
            enable_trigram_skip: true,
            posting_granularity: PackPostingGranularity::Frame,
            max_frame_raw_bytes_cap: None,
            compress_toc_lz4: true,
            emit_hash_table: true,
            write_threads: 1,
        };
        let mut pb = ChunkPackBuilder::new_with_dict(pack_id, pack_opts);

        let mut opts = test_spans_write_options(WriteProfile::L1Compact);
        opts.payload_cols = vec!["input".to_owned()];
        opts.pack_id = Some(pack_id);

        // Write >= 2 MiB of unique payloads so Zstd dictionary training activates (PACK_FLAG_HAS_DICT).
        let mut rows: Vec<(String, String, String)> = Vec::new();
        let mut expected_survivors: Vec<String> = Vec::new();
        let pad = "structured_dict_gdpr_payload_".repeat(70); // ~2030 B
        for i in 0..1_200u32 {
            let is_erased = i % 5 == 0;
            let user_id = if is_erased {
                "user_erased".to_owned()
            } else {
                format!("user_keep_{}", i % 7)
            };
            let payload = if is_erased {
                format!(
                    "{{\"row\":{i:04},\"secret\":\"ERASED_DICT_PII_{i:04}\",\"pad\":\"{pad}\"}}"
                )
            } else {
                let p = format!(
                    "{{\"row\":{i:04},\"status\":\"KEEP_DICT_OK_{i:04}\",\"pad\":\"{pad}\"}}"
                );
                expected_survivors.push(p.clone());
                p
            };
            rows.push((user_id, format!("span_{i:04}"), payload));
        }

        let row_refs: Vec<(&str, &str, &str)> = rows
            .iter()
            .map(|(u, n, p)| (u.as_str(), n.as_str(), p.as_str()))
            .collect();
        let batch = build_gdpr_batch(&schema, &row_refs);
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

        let mut old_pack_bytes = Vec::new();
        pb.finish(&mut old_pack_bytes).unwrap();
        let old_pack_reader =
            ChunkPackReader::open(Arc::new(SliceReader::new(old_pack_bytes.clone()))).unwrap();
        assert_ne!(
            old_pack_reader.postscript().flags & PACK_FLAG_HAS_DICT,
            0,
            "source >= 2 MiB pack must trigger PACK_FLAG_HAS_DICT"
        );
        assert!(old_pack_reader.postscript().dict_len > 0);
        assert!(
            old_pack_reader
                .toc()
                .frames
                .iter()
                .any(|f| (f.flags & PACK_FRAME_FLAG_USES_DICT) != 0)
        );

        let inputs = vec![GdprFileInput {
            file_id: "dict_file".to_owned(),
            reader: Arc::new(SliceReader::new(file_bytes)),
            write_options: None,
        }];
        let mut packs: HashMap<[u8; 16], Arc<dyn RangeReader>> = HashMap::new();
        packs.insert(pack_id, Arc::new(SliceReader::new(old_pack_bytes)));

        let report = gdpr_rewrite_day(&inputs, &packs, &|b, row| {
            matches!(
                b.column_by_name("user_id").and_then(|c| c.get_scalar(row).ok()),
                Some(crate::types::ScalarValue::Utf8(ref u)) if u == "user_erased"
            )
        })
        .unwrap();

        assert_eq!(report.new_packs.len(), 1);
        assert_eq!(report.retired_pack_ids, vec![pack_id]);
        let new_pack = &report.new_packs[0];
        let new_pack_reader =
            ChunkPackReader::open(Arc::new(SliceReader::new(new_pack.bytes.clone()))).unwrap();
        assert_eq!(
            new_pack_reader.postscript().flags & PACK_FLAG_HAS_DICT,
            0,
            "rewritten pack must unconditionally strip PACK_FLAG_HAS_DICT"
        );
        assert_eq!(new_pack_reader.postscript().dict_len, 0);
        assert_eq!(new_pack_reader.postscript().dict_off, 0);
        assert!(
            new_pack_reader
                .toc()
                .frames
                .iter()
                .all(|f| (f.flags & PACK_FRAME_FLAG_USES_DICT) == 0)
        );

        // Zero erased bytes in raw and decompressed rewritten pack.
        assert!(memmem::find(&new_pack.bytes, b"ERASED_DICT_PII_").is_none());
        for fid in 0..new_pack_reader.toc().frames.len() as u32 {
            let dec = new_pack_reader.read_frame_decompressed(fid).unwrap();
            assert!(memmem::find(&dec, b"ERASED_DICT_PII_").is_none());
        }

        // Verify rewritten .cetra file has zero erased bytes and reads back all survivors bit-exact.
        assert_eq!(report.rewritten_files.len(), 1);
        let rw = &report.rewritten_files[0];
        assert!(memmem::find(&rw.bytes, b"user_erased").is_none());
        assert!(memmem::find(&rw.bytes, b"ERASED_DICT_PII_").is_none());

        let mut resolver = InMemoryPackResolver::new();
        resolver.insert(new_pack.new_pack_id, Arc::new(new_pack_reader));
        let reader = CetraReader::open(
            Arc::new(SliceReader::new(rw.bytes.clone())),
            Some(Arc::new(resolver)),
        )
        .unwrap();
        reader.verify_full().unwrap();

        let out = reader.scan(&ScanRequest::default()).unwrap();
        let mut actual_survivors = Vec::new();
        for b in &out {
            let col = b.column_by_name("input").unwrap();
            for r in 0..b.num_rows() {
                if let crate::types::ScalarValue::Utf8(s) = col.get_scalar(r).unwrap() {
                    actual_survivors.push(s);
                }
            }
        }
        assert_eq!(actual_survivors, expected_survivors);
    }

    fn build_custom_pack_bytes(
        pack_id: [u8; 16],
        frames_raw: &[Vec<u8>],
        frame_first_and_count: &[(u32, u32)],
        chunks: &[ChunkLoc],
        hashes: &[[u8; 16]],
    ) -> Vec<u8> {
        use crate::format::{
            FORMAT_VERSION, FrameEntry, PACK_HEADER_LEN, PACK_POSTSCRIPT_LEN, PackHeader,
            PackPostscript, encode_pack_toc_soa, write_framed_pack_frame,
        };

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

        let toc_raw = encode_pack_toc_soa(&frame_entries, chunks).unwrap();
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
            posting_len: 0,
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
    fn b1_gdpr_non_contiguous_pack_erases_pii_and_preserves_survivors() {
        let schema = make_gdpr_schema();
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
            &[erased_bytes.clone(), live_bytes.clone()],
            &[(0, 1), (1, 1)],
            &chunks,
            &[h0, h1],
        );
        let opened = ChunkPackReader::open(Arc::new(SliceReader::new(pack_bytes.clone()))).unwrap();
        assert!(!opened.toc().frames_contiguous);

        let batch = build_gdpr_batch(&schema, &[("u_keep", "op0", ""), ("u_erase", "op1", "")]);
        let mut refs = HashMap::new();
        refs.insert(
            2usize,
            vec![
                PayloadRefRow::Chunks(vec![(0, 0)]),
                PayloadRefRow::Chunks(vec![(0, 1)]),
            ],
        );
        let mut file_bytes = Vec::new();
        let mut opts = test_spans_write_options(WriteProfile::L1Compact);
        opts.payload_cols = vec!["input".to_owned()];
        {
            let mut w = CetraWriter::new(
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

        let mut packs: HashMap<[u8; 16], Arc<dyn RangeReader>> = HashMap::new();
        packs.insert(pack_id, Arc::new(SliceReader::new(pack_bytes)));
        let inputs = vec![GdprFileInput {
            file_id: "non_contig".to_owned(),
            reader: Arc::new(SliceReader::new(file_bytes)),
            write_options: None,
        }];

        let report = gdpr_rewrite_day(&inputs, &packs, &|b, r| {
            b.column_by_name("user_id").unwrap().get_scalar(r).unwrap()
                == crate::types::ScalarValue::Utf8("u_erase".to_owned())
        })
        .unwrap();

        assert_eq!(report.stats.frames_copied_verbatim, 0);
        assert_eq!(report.stats.frames_dropped, 1);
        assert_eq!(report.stats.frames_rewritten, 1);
        assert_eq!(report.stats.chunks_purged, 1);
        assert_eq!(report.stats.bytes_purged, erased_bytes.len() as u64);
        assert_eq!(report.new_packs.len(), 1);
        let new_pack = &report.new_packs[0];
        assert!(memmem::find(&new_pack.bytes, b"ERASED_NONCONTIG_PII").is_none());
        let new_pr =
            ChunkPackReader::open(Arc::new(SliceReader::new(new_pack.bytes.clone()))).unwrap();
        for fid in 0..new_pr.toc().frames.len() as u32 {
            let dec = new_pr.read_frame_decompressed(fid).unwrap();
            assert!(memmem::find(&dec, b"ERASED_NONCONTIG_PII").is_none());
        }

        let mut resolver = InMemoryPackResolver::new();
        resolver.insert(new_pack.new_pack_id, Arc::new(new_pr));
        let reader = CetraReader::open(
            Arc::new(SliceReader::new(report.rewritten_files[0].bytes.clone())),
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
            crate::types::ScalarValue::Utf8(String::from_utf8(live_bytes).unwrap())
        );
    }

    #[test]
    fn b1_gdpr_overlapping_chunk_slack_frame_purges_erased_bytes() {
        let schema = make_gdpr_schema();
        let pack_id = [0xB2u8; 16];
        let live_half = b"LIVE_CHUNK_BYTES_0123456789_LIVE_CHUNK_BYTES_01234".to_vec();
        assert_eq!(live_half.len(), 50);
        let erased_slack = b"ERASED_SLACK_PII_BYTES_MUST_NOT_SURVIVE_0123456789".to_vec();
        assert_eq!(erased_slack.len(), 50);
        let mut frame0_raw = Vec::with_capacity(100);
        frame0_raw.extend_from_slice(&live_half);
        frame0_raw.extend_from_slice(&erased_slack);
        let frame1_erased = b"ERASED_FRAME1_PAYLOAD_BYTES_1234567890".to_vec();

        // Contiguous pack where Frame 0 has overlapping [0..50], [0..50] leaving [50..100] as unreferenced slack.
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

        let batch = build_gdpr_batch(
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
        let mut opts = test_spans_write_options(WriteProfile::L1Compact);
        opts.payload_cols = vec!["input".to_owned()];
        {
            let mut w = CetraWriter::new(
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

        let mut packs: HashMap<[u8; 16], Arc<dyn RangeReader>> = HashMap::new();
        packs.insert(pack_id, Arc::new(SliceReader::new(pack_bytes)));
        let inputs = vec![GdprFileInput {
            file_id: "slack".to_owned(),
            reader: Arc::new(SliceReader::new(file_bytes)),
            write_options: None,
        }];

        let report = gdpr_rewrite_day(&inputs, &packs, &|b, r| {
            b.column_by_name("user_id").unwrap().get_scalar(r).unwrap()
                == crate::types::ScalarValue::Utf8("u_erase".to_owned())
        })
        .unwrap();

        assert_eq!(report.stats.frames_copied_verbatim, 0);
        assert_eq!(report.stats.frames_rewritten, 1);
        assert_eq!(report.stats.frames_dropped, 1);
        let new_pack = &report.new_packs[0];
        assert!(memmem::find(&new_pack.bytes, b"ERASED_SLACK_PII").is_none());
        let new_pr =
            ChunkPackReader::open(Arc::new(SliceReader::new(new_pack.bytes.clone()))).unwrap();
        for fid in 0..new_pr.toc().frames.len() as u32 {
            let dec = new_pr.read_frame_decompressed(fid).unwrap();
            assert!(memmem::find(&dec, b"ERASED_SLACK_PII").is_none());
        }

        let mut resolver = InMemoryPackResolver::new();
        resolver.insert(new_pack.new_pack_id, Arc::new(new_pr));
        let reader = CetraReader::open(
            Arc::new(SliceReader::new(report.rewritten_files[0].bytes.clone())),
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
                crate::types::ScalarValue::Utf8(expected_str.clone())
            );
        }
    }

    #[test]
    fn b2_gdpr_duplicate_chunk_across_single_and_multi_chunk_frames_preserves_boundary_search() {
        let schema = make_gdpr_schema();
        let pack_id = [0xB3u8; 16];
        let chunk_x = format!("{}BOUNDARY_", "x".repeat(300));
        let chunk_y = format!("SPAN_NEEDLE{}", "y".repeat(300));
        let chunk_z = format!("ERASED_DEAD_CHUNK_{}", "z".repeat(300));

        // Build pack: Frame 0 = [X] (single-chunk, empty edge via bypass), Frame 1 = [X, Y, Z] (mixed).
        let mut pb = ChunkPackBuilder::new(
            pack_id,
            PackWriteOptions {
                codec: default_gdpr_pack_codec(),
                target_frame_raw_bytes: 320,
                enable_trigram_skip: true,
                posting_granularity: PackPostingGranularity::Frame,
                max_frame_raw_bytes_cap: None,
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

        let batch = build_gdpr_batch(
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
        let mut opts = test_spans_write_options(WriteProfile::L1Compact);
        opts.payload_cols = vec!["input".to_owned()];
        {
            let mut w = CetraWriter::new(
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

        let mut packs: HashMap<[u8; 16], Arc<dyn RangeReader>> = HashMap::new();
        packs.insert(pack_id, Arc::new(SliceReader::new(pack_bytes)));
        let inputs = vec![GdprFileInput {
            file_id: "b2_dup".to_owned(),
            reader: Arc::new(SliceReader::new(file_bytes)),
            write_options: None,
        }];

        let report = gdpr_rewrite_day(&inputs, &packs, &|b, r| {
            b.column_by_name("user_id").unwrap().get_scalar(r).unwrap()
                == crate::types::ScalarValue::Utf8("u_erase".to_owned())
        })
        .unwrap();

        let new_pack = &report.new_packs[0];
        let mut resolver = InMemoryPackResolver::new();
        resolver
            .insert_bytes(new_pack.new_pack_id, new_pack.bytes.clone())
            .unwrap();
        let reader = CetraReader::open(
            Arc::new(SliceReader::new(report.rewritten_files[0].bytes.clone())),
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
            let matched: usize = hits.iter().map(DecodedBatch::num_rows).sum();
            assert_eq!(
                matched, 1,
                "cross-chunk LIKE/ILIKE (ci={ci}) must find X||Y"
            );
        }
    }

    #[test]
    fn m8_gdpr_rejects_missing_pack_referenced_only_by_erased_rows() {
        let schema = make_gdpr_schema();
        let pack_id = [0x88u8; 16];
        let mut pb = ChunkPackBuilder::new(pack_id, PackWriteOptions::default());
        let mut opts = test_spans_write_options(WriteProfile::L1Compact);
        opts.payload_cols = vec!["input".to_owned()];
        opts.pack_id = Some(pack_id);
        let big = "ERASED_ONLY_PACK_PAYLOAD_".repeat(20);
        let batch = build_gdpr_batch(&schema, &[("u_erase", "op0", &big)]);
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

        let inputs = vec![GdprFileInput {
            file_id: "all_erased".to_owned(),
            reader: Arc::new(SliceReader::new(file_bytes)),
            write_options: None,
        }];
        let empty_packs: HashMap<[u8; 16], Arc<dyn RangeReader>> = HashMap::new();
        let err = gdpr_rewrite_day(&inputs, &empty_packs, &|_, _| true).unwrap_err();
        assert!(matches!(err, FormatError::MissingPack { pack_id: pid } if pid == pack_id));
    }

    #[test]
    fn b7_gdpr_streams_multi_frame_l0_rewrite_bit_exact() {
        let schema = make_gdpr_schema();
        let mut opts = test_spans_write_options(WriteProfile::L0Fast);
        opts.payload_cols = vec!["input".to_owned()];

        // 12 rows x ~20 KiB = ~240 KiB -> spans multiple 64 KiB L0 frames in 1 RG.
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
        let batch = build_gdpr_batch(&schema, &rows_ref);
        let mut file_bytes = Vec::new();
        {
            let mut w = CetraWriter::new(
                std::io::Cursor::new(&mut file_bytes),
                Arc::clone(&schema),
                opts,
                None,
            )
            .unwrap();
            w.write_batch(&batch).unwrap();
            w.finish().unwrap();
        }

        let inputs = vec![GdprFileInput {
            file_id: "l0_multi_frame".to_owned(),
            reader: Arc::new(SliceReader::new(file_bytes)),
            write_options: None,
        }];
        let empty_packs = HashMap::new();
        let report = gdpr_rewrite_day(&inputs, &empty_packs, &|b, r| {
            matches!(
                b.column_by_name("user_id").unwrap().get_scalar(r).unwrap(),
                crate::types::ScalarValue::Utf8(s) if s.starts_with("u_erase_")
            )
        })
        .unwrap();

        assert_eq!(report.rewritten_files.len(), 1);
        let rw = &report.rewritten_files[0];
        assert!(memmem::find(&rw.bytes, b"ERASED_L0_STREAM_").is_none());
        let reader = CetraReader::open(Arc::new(SliceReader::new(rw.bytes.clone())), None).unwrap();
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
                if let crate::types::ScalarValue::Utf8(s) = col.get_scalar(r).unwrap() {
                    actual.push(s);
                }
            }
        }
        assert_eq!(actual, expected);
    }

    #[test]
    fn gdpr_single_file_streaming_verbatim_rewrite_drop_zero_byte_erasure() {
        let schema = FormatSchema::try_new_arc(vec![
            FormatField::new("start_time", PhysicalType::timestamp_utc(), false),
            FormatField::new("user_id", PhysicalType::Utf8, false),
            FormatField::new("input", PhysicalType::Utf8, true),
        ])
        .unwrap();

        // Build 3 distinct frames:
        // - Rows 0..10: all surviving (100%-live frame -> copied verbatim)
        // - Rows 10..20: mixed surviving + erased (mixed frame -> rewritten)
        // - Rows 20..30: all erased (0%-live frame -> dropped)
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

        let batch = DecodedBatch::try_new_all(
            Arc::clone(&schema),
            vec![
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Timestamp {
                            values: ts,
                            unit: crate::types::TimeUnit::Nanosecond,
                            tz: Some("UTC".to_owned()),
                        },
                        None,
                    )
                    .unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Utf8(
                            Utf8Buffer::try_from_slices(users.iter().map(String::as_str)).unwrap(),
                        ),
                        None,
                    )
                    .unwrap(),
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
        let mut w_opts = test_spans_write_options(WriteProfile::L1Compact);
        w_opts.sort_cols = vec![0];
        w_opts.row_group_size = 12;
        w_opts.mini_block_size = 6;
        let mut writer = CetraWriter::new_with_owned_pack(
            std::io::Cursor::new(Vec::new()),
            Arc::clone(&schema),
            w_opts,
            Some(pb),
        )
        .unwrap();
        writer.write_batch(&batch).unwrap();
        let (old_statam_cursor, _, owned_pack) = writer.finish_into_inner().unwrap();
        let (old_pack_cursor, _) = owned_pack.unwrap();
        let old_statam_bytes = old_statam_cursor.into_inner();
        let old_pack_bytes = old_pack_cursor.into_inner();

        let mut seen_surviving_rows = 0usize;
        let (new_statam_cursor, new_pack_cursor_opt, stats) = gdpr_rewrite_single_file_streaming(
            Arc::new(SliceReader::new(old_statam_bytes.clone())),
            Some((
                old_pack_id,
                Arc::new(SliceReader::new(old_pack_bytes.clone())),
            )),
            new_pack_id,
            std::io::Cursor::new(Vec::new()),
            Some(std::io::Cursor::new(Vec::new())),
            None,
            None,
            &mut |rg_batch| {
                let col = rg_batch.column_by_name("user_id").unwrap();
                let mut bm = Bitmap::new_zeroed(rg_batch.raw_len());
                for r in 0..rg_batch.raw_len() {
                    if let crate::types::ScalarValue::Utf8(u) = col.get_scalar(r).unwrap()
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
        assert_eq!(stats.erased_rows, 15);
        assert_eq!(seen_surviving_rows, 15);
        assert_eq!(stats.new_pack_id, Some(new_pack_id));
        assert!(stats.cetra_stats.is_some());
        assert!(stats.pack_stats.is_some());
        assert_eq!(stats.frames_copied_verbatim, 0);
        assert!(stats.frames_rewritten >= 2);
        assert!(stats.frames_dropped >= 1);
        assert!(stats.chunks_purged >= 15);

        let new_statam_bytes = new_statam_cursor.into_inner();
        let new_pack_bytes = new_pack_cursor_opt.unwrap().into_inner();

        // 0-byte erasure proof across BOTH rewritten files.
        assert!(memmem::find(&new_statam_bytes, b"SECRET_MIXED_ERASED_").is_none());
        assert!(memmem::find(&new_statam_bytes, b"SECRET_DEAD_FRAME_").is_none());
        assert!(memmem::find(&new_statam_bytes, b"erase_mix_").is_none());
        assert!(memmem::find(&new_statam_bytes, b"erase_dead_").is_none());
        assert!(memmem::find(&new_pack_bytes, b"SECRET_MIXED_ERASED_").is_none());
        assert!(memmem::find(&new_pack_bytes, b"SECRET_DEAD_FRAME_").is_none());

        // Whole-file + sibling pack integrity verification passes!
        let new_pr =
            Arc::new(ChunkPackReader::open(Arc::new(SliceReader::new(new_pack_bytes))).unwrap());
        let mut resolver = InMemoryPackResolver::new();
        resolver.insert(new_pack_id, Arc::clone(&new_pr));
        let new_reader = CetraReader::open(
            Arc::new(SliceReader::new(new_statam_bytes)),
            Some(Arc::new(resolver)),
        )
        .unwrap();
        new_reader
            .verify_full_with_pack(Some((new_pack_id, &new_pr)), 15, None)
            .unwrap();

        let scanned = new_reader.scan(&ScanRequest::default()).unwrap();
        let mut actual_inputs = Vec::new();
        for b in &scanned {
            let col = b.column_by_name("input").unwrap();
            for r in 0..b.num_rows() {
                if let crate::types::ScalarValue::Utf8(s) = col.get_scalar(r).unwrap() {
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
        let (_, _, zero_stats) = gdpr_rewrite_single_file_streaming(
            Arc::new(SliceReader::new(old_statam_bytes.clone())),
            Some((
                old_pack_id,
                Arc::new(SliceReader::new(old_pack_bytes.clone())),
            )),
            [0x33u8; 16],
            std::io::Cursor::new(Vec::new()),
            Some(std::io::Cursor::new(Vec::new())),
            None,
            None,
            &mut |rg_batch| Ok(Bitmap::new_ones(rg_batch.raw_len())),
            &mut |_| {
                cb_called = true;
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(zero_stats.surviving_rows, 0);
        assert_eq!(zero_stats.erased_rows, 30);
        assert!(zero_stats.cetra_stats.is_none());
        assert!(zero_stats.pack_stats.is_none());
        assert!(zero_stats.new_pack_id.is_none());
        assert!(!cb_called);

        // CancelFlag mid-rewrite returns Cancelled.
        let cancel_flag = Arc::new(crate::hooks::AtomicCancelFlag::new());
        let cancel: Arc<dyn CancelFlag> = Arc::clone(&cancel_flag) as Arc<dyn CancelFlag>;
        let mut seen_rgs = 0usize;
        let err = gdpr_rewrite_single_file_streaming(
            Arc::new(SliceReader::new(old_statam_bytes)),
            Some((old_pack_id, Arc::new(SliceReader::new(old_pack_bytes)))),
            [0x44u8; 16],
            std::io::Cursor::new(Vec::new()),
            Some(std::io::Cursor::new(Vec::new())),
            None,
            Some(&cancel),
            &mut |rg_batch| {
                seen_rgs += 1;
                if seen_rgs == 1 {
                    cancel_flag.cancel();
                }
                Ok(Bitmap::new_zeroed(rg_batch.raw_len()))
            },
            &mut |_| Ok(()),
        )
        .unwrap_err();
        assert!(matches!(err, FormatError::Cancelled));
    }

    #[test]
    fn gdpr_single_file_streaming_zero_live_chunks_drops_pack() {
        let schema = FormatSchema::try_new_arc(vec![
            FormatField::new("start_time", PhysicalType::timestamp_utc(), false),
            FormatField::new("user_id", PhysicalType::Utf8, false),
            FormatField::new("input", PhysicalType::Utf8, true),
        ])
        .unwrap();

        // Row 0 survives with an inline payload; Row 1 is erased with an external chunk payload.
        let batch = DecodedBatch::try_new_all(
            Arc::clone(&schema),
            vec![
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Timestamp {
                            values: vec![10, 20],
                            unit: crate::types::TimeUnit::Nanosecond,
                            tz: Some("UTC".to_owned()),
                        },
                        None,
                    )
                    .unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Utf8(Utf8Buffer::try_from_slices(["keep", "erase"]).unwrap()),
                        None,
                    )
                    .unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Utf8(
                            Utf8Buffer::try_from_slices(["tiny_inline", &"ERASE_EXT_".repeat(500)])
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
        let mut writer = CetraWriter::new_with_owned_pack(
            std::io::Cursor::new(Vec::new()),
            Arc::clone(&schema),
            test_spans_write_options(WriteProfile::L1Compact),
            Some(pb),
        )
        .unwrap();
        writer.write_batch(&batch).unwrap();
        let (old_statam_c, _, owned_pack) = writer.finish_into_inner().unwrap();
        let (old_pack_c, _) = owned_pack.unwrap();

        let (new_statam_c, _pack_out, stats) = gdpr_rewrite_single_file_streaming(
            Arc::new(SliceReader::new(old_statam_c.into_inner())),
            Some((
                old_pack_id,
                Arc::new(SliceReader::new(old_pack_c.into_inner())),
            )),
            [0x92u8; 16],
            std::io::Cursor::new(Vec::new()),
            Some(std::io::Cursor::new(Vec::new())),
            None,
            None,
            &mut |_| Ok(Bitmap::from_bools(&[false, true])),
            &mut |_| Ok(()),
        )
        .unwrap();

        assert_eq!(stats.surviving_rows, 1);
        assert_eq!(stats.erased_rows, 1);
        assert!(stats.pack_stats.is_none());
        assert!(stats.new_pack_id.is_none());
        assert!(stats.frames_dropped >= 1);
        assert!(stats.chunks_purged >= 1);

        let new_bytes = new_statam_c.into_inner();
        assert!(memmem::find(&new_bytes, b"ERASE_EXT_").is_none());
        let reader = CetraReader::open(Arc::new(SliceReader::new(new_bytes)), None).unwrap();
        assert!(reader.meta().schema_meta.pack_ids.is_empty());
        reader.verify_full_with_pack(None, 1, None).unwrap();
    }

    #[test]
    fn gdpr_streaming_discards_dict_and_rewrites_l0_without_pack() {
        // 1. L0Fast self-contained file (old_pack = None).
        let schema = FormatSchema::try_new_arc(vec![
            FormatField::new("trace_id", PhysicalType::fixed_bytes16(), false),
            FormatField::new("start_time", PhysicalType::timestamp_utc(), false),
            FormatField::new("user_id", PhysicalType::Utf8, true),
            FormatField::new("input", PhysicalType::Utf8, true),
        ])
        .unwrap();
        let l0_batch = DecodedBatch::try_new_all(
            Arc::clone(&schema),
            vec![
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::FixedSizeBinary(
                            FixedBinaryBuffer::try_new(
                                16,
                                (vec![[1u8; 16], [2u8; 16]]).into_flattened(),
                            )
                            .unwrap(),
                        ),
                        None,
                    )
                    .unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Timestamp {
                            values: vec![100, 200],
                            unit: crate::types::TimeUnit::Nanosecond,
                            tz: Some("UTC".to_owned()),
                        },
                        None,
                    )
                    .unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Utf8(
                            Utf8Buffer::try_from_slices(["keep_u", "erase_u"]).unwrap(),
                        ),
                        None,
                    )
                    .unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Utf8(
                            Utf8Buffer::try_from_slices([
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
        let mut l0_writer = CetraWriter::new_with_owned_pack(
            std::io::Cursor::new(Vec::new()),
            Arc::clone(&schema),
            test_spans_write_options(WriteProfile::L0Fast),
            None::<ChunkPackBuilder<std::io::Cursor<Vec<u8>>>>,
        )
        .unwrap();
        l0_writer.write_batch(&l0_batch).unwrap();
        let (l0_old_c, _, _) = l0_writer.finish_into_inner().unwrap();

        let (l0_new_c, l0_pack_out, l0_stats) =
            gdpr_rewrite_single_file_streaming::<_, std::io::Cursor<Vec<u8>>, _, _>(
                Arc::new(SliceReader::new(l0_old_c.into_inner())),
                None,
                [0xA1u8; 16],
                std::io::Cursor::new(Vec::new()),
                None,
                None,
                None,
                &mut |_| Ok(Bitmap::from_bools(&[false, true])),
                &mut |_| Ok(()),
            )
            .unwrap();
        assert!(l0_pack_out.is_none());
        assert_eq!(l0_stats.surviving_rows, 1);
        assert_eq!(l0_stats.erased_rows, 1);
        let l0_new_bytes = l0_new_c.into_inner();
        assert!(memmem::find(&l0_new_bytes, b"ERASE_L0_").is_none());
        let l0_reader = CetraReader::open(Arc::new(SliceReader::new(l0_new_bytes)), None).unwrap();
        l0_reader.verify_full_with_pack(None, 1, None).unwrap();

        // 2. Dict-trained L1 pack: dict section unconditionally discarded, 0 verbatim dict frames.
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
        let dict_batch = DecodedBatch::try_new_all(
            Arc::clone(&schema),
            vec![
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::FixedSizeBinary(
                            FixedBinaryBuffer::try_new(16, (tids).into_flattened()).unwrap(),
                        ),
                        None,
                    )
                    .unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Timestamp {
                            values: ts,
                            unit: crate::types::TimeUnit::Nanosecond,
                            tz: Some("UTC".to_owned()),
                        },
                        None,
                    )
                    .unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Utf8(
                            Utf8Buffer::try_from_slices(users.iter().map(String::as_str)).unwrap(),
                        ),
                        None,
                    )
                    .unwrap(),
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
            rows,
        )
        .unwrap();

        let old_pack_id = [0xD1u8; 16];
        let mut dict_pb = ChunkPackBuilder::new_with_dict(old_pack_id, test_pack_opts());
        let mut dict_opts = test_spans_write_options(WriteProfile::L1Compact);
        dict_opts.pack_id = Some(old_pack_id);
        let mut old_s = Vec::new();
        {
            let mut w = CetraWriter::new(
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

        let (new_s_c, new_p_opt, stats) = gdpr_rewrite_single_file_streaming(
            Arc::new(SliceReader::new(old_s)),
            Some((old_pack_id, Arc::new(SliceReader::new(old_p)))),
            [0xD2u8; 16],
            std::io::Cursor::new(Vec::new()),
            Some(std::io::Cursor::new(Vec::new())),
            None,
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
        assert_eq!(stats.erased_rows, 1);
        #[cfg(not(miri))]
        assert_eq!(stats.frames_copied_verbatim, 0);
        let new_p_bytes = new_p_opt.unwrap().into_inner();
        let new_pr =
            ChunkPackReader::open(Arc::new(SliceReader::new(new_p_bytes.clone()))).unwrap();
        assert_eq!(new_pr.postscript().dict_len, 0);
        assert!(memmem::find(&new_p_bytes, b"DICT_ERASE_SECRET_TOKEN").is_none());
        let new_sr =
            CetraReader::open(Arc::new(SliceReader::new(new_s_c.into_inner())), None).unwrap();
        new_sr
            .verify_full_with_pack(Some(([0xD2u8; 16], &new_pr)), (rows - 1) as u64, None)
            .unwrap();
    }

    #[test]
    fn pass26_gdpr_superframe_zero_trigram_leak_and_no_hash_table_verbatim_copy() {
        let schema = FormatSchema::try_new_arc(vec![
            FormatField::new("user_id", PhysicalType::Utf8, false),
            FormatField::new("input", PhysicalType::Utf8, true),
        ])
        .unwrap();

        // 1. Verbatim copy works when emit_hash_table == false (default) on single-frame groups!
        let old_pack_id = [0xE1u8; 16];
        let mut pb = ChunkPackBuilder::new(
            old_pack_id,
            PackWriteOptions {
                codec: Codec::Lz4,
                zstd_level: 1,
                target_frame_raw_bytes: 128 * 1024,
                enable_trigram_skip: true,
                posting_granularity: PackPostingGranularity::Frame,
                max_frame_raw_bytes_cap: None,
                compress_toc_lz4: true,
                write_threads: 1,
                emit_hash_table: false,
            },
        );
        let mut opts = test_spans_write_options(WriteProfile::L1Compact);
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
        let batch = DecodedBatch::try_new_all(
            Arc::clone(&schema),
            vec![
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Utf8(
                            Utf8Buffer::try_from_slices(users.iter().map(String::as_str)).unwrap(),
                        ),
                        None,
                    )
                    .unwrap(),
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
            n_rows,
        )
        .unwrap();

        let mut old_s = Vec::new();
        {
            let mut w = CetraWriter::new(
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

        let (new_s_c, new_p_opt, stats) = gdpr_rewrite_single_file_streaming(
            Arc::new(SliceReader::new(old_s)),
            Some((old_pack_id, Arc::new(SliceReader::new(old_p)))),
            [0xE2u8; 16],
            std::io::Cursor::new(Vec::new()),
            Some(std::io::Cursor::new(Vec::new())),
            None,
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
        assert_eq!(stats.erased_rows, 1);
        assert_eq!(
            stats.frames_copied_verbatim, 0,
            "verbatim copy is disabled when trigram/posting index is enabled"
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
            CetraReader::open(Arc::new(SliceReader::new(new_s_c.into_inner())), None).unwrap();
        new_sr
            .verify_full_with_pack(Some(([0xE2u8; 16], &new_pr)), (n_rows - 1) as u64, None)
            .unwrap();

        // When trigram/posting index is disabled and emit_hash_table == false, verbatim copy activates.
        let nt_pack_id = [0xE3u8; 16];
        let mut nt_pb = ChunkPackBuilder::new(
            nt_pack_id,
            PackWriteOptions {
                codec: Codec::Lz4,
                zstd_level: 1,
                target_frame_raw_bytes: 128 * 1024,
                enable_trigram_skip: false,
                posting_granularity: PackPostingGranularity::Frame,
                max_frame_raw_bytes_cap: None,
                compress_toc_lz4: true,
                write_threads: 1,
                emit_hash_table: false,
            },
        );
        let mut nt_opts = test_spans_write_options(WriteProfile::L1Compact);
        nt_opts.pack_id = Some(nt_pack_id);
        let mut nt_old_s = Vec::new();
        {
            let mut w = CetraWriter::new(
                std::io::Cursor::new(&mut nt_old_s),
                Arc::clone(&schema),
                nt_opts,
                Some(&mut nt_pb),
            )
            .unwrap();
            w.write_batch(&batch).unwrap();
            w.finish().unwrap();
        }
        let mut nt_old_p = Vec::new();
        nt_pb.finish(&mut nt_old_p).unwrap();
        let (_, _, nt_stats) = gdpr_rewrite_single_file_streaming(
            Arc::new(SliceReader::new(nt_old_s)),
            Some((nt_pack_id, Arc::new(SliceReader::new(nt_old_p)))),
            [0xE4u8; 16],
            std::io::Cursor::new(Vec::new()),
            Some(std::io::Cursor::new(Vec::new())),
            None,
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
        assert!(
            nt_stats.frames_copied_verbatim >= 1,
            "surviving frames must copy verbatim when emit_hash_table == false and trigrams disabled"
        );
    }

    #[test]
    fn gdpr_rewrite_no_trigram_or_posting_leak_all_modes() {
        use crate::payload::posting::posting_bucket_for_key;
        use crate::simd::trigram::trigram_key_u24;

        let schema = FormatSchema::try_new_arc(vec![
            FormatField::new("user_id", PhysicalType::Utf8, false),
            FormatField::new("input", PhysicalType::Utf8, true),
        ])
        .unwrap();

        let alpha = b"abcdefghijklmnoprstuvwy"; // excludes q, x, z so erased key "zxq" is disjoint
        let mut rng = 0xfeed_2626_aaaa_5555u64;
        let mut next_word = || -> String {
            let mut w = String::with_capacity(8);
            for _ in 0..8 {
                rng = rng
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                w.push(alpha[((rng >> 48) as usize) % alpha.len()] as char);
            }
            w
        };

        let n_rows = 80usize;
        let erased_row = 37usize;
        let users: Vec<String> = (0..n_rows)
            .map(|i| {
                if i == erased_row {
                    "u_dead".to_owned()
                } else {
                    "u_live".to_owned()
                }
            })
            .collect();
        let inputs: Vec<String> = (0..n_rows)
            .map(|i| {
                let mut doc = format!("LIVE_SURVIVING_TOKEN_{i:03}_");
                for _ in 0..60 {
                    doc.push_str(&next_word());
                    doc.push(' ');
                }
                if i == erased_row {
                    doc.push_str("ZXQ_ERASED_GDPR_SECRET_991");
                }
                doc
            })
            .collect();
        let batch = DecodedBatch::try_new_all(
            Arc::clone(&schema),
            vec![
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Utf8(
                            Utf8Buffer::try_from_slices(users.iter().map(String::as_str)).unwrap(),
                        ),
                        None,
                    )
                    .unwrap(),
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
            n_rows,
        )
        .unwrap();

        for (idx, granularity) in [
            PackPostingGranularity::Frame,
            PackPostingGranularity::Block16,
            PackPostingGranularity::Hybrid,
            PackPostingGranularity::Chunk,
        ]
        .into_iter()
        .enumerate()
        {
            let old_pack_id = [0xF0u8 + idx as u8; 16];
            let new_pack_id = [0xA0u8 + idx as u8; 16];
            let mut pb = ChunkPackBuilder::new(
                old_pack_id,
                PackWriteOptions {
                    codec: Codec::Lz4,
                    zstd_level: 1,
                    target_frame_raw_bytes: 8 * 1024,
                    enable_trigram_skip: true,
                    posting_granularity: granularity,
                    max_frame_raw_bytes_cap: None,
                    compress_toc_lz4: true,
                    write_threads: 1,
                    emit_hash_table: false,
                },
            );
            let mut opts = test_spans_write_options(WriteProfile::L1Compact);
            opts.pack_id = Some(old_pack_id);

            let mut old_s = Vec::new();
            {
                let mut w = CetraWriter::new(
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

            let (new_s, new_p_opt, stats) = gdpr_rewrite_single_file_streaming(
                Arc::new(SliceReader::new(old_s)),
                Some((old_pack_id, Arc::new(SliceReader::new(old_p)))),
                new_pack_id,
                std::io::Cursor::new(Vec::new()),
                Some(std::io::Cursor::new(Vec::new())),
                None,
                None,
                &mut |b| {
                    let mut bm = Bitmap::new_zeroed(b.raw_len());
                    for r in 0..b.raw_len() {
                        if matches!(
                            b.column(0).and_then(|c| c.get_scalar(r).ok()),
                            Some(crate::types::ScalarValue::Utf8(ref u)) if u == "u_dead"
                        ) {
                            let _ = bm.set(r, true);
                        }
                    }
                    Ok(bm)
                },
                &mut |_| Ok(()),
            )
            .unwrap();
            assert_eq!(stats.erased_rows, 1);

            let new_p_bytes = new_p_opt.unwrap().into_inner();
            assert!(
                memmem::find(&new_p_bytes, b"ZXQ_ERASED_GDPR_SECRET_991").is_none(),
                "raw pack bytes leaked erased secret in {granularity:?}"
            );
            let new_pr =
                Arc::new(ChunkPackReader::open(Arc::new(SliceReader::new(new_p_bytes))).unwrap());
            let meta = new_pr.read_posting_meta().unwrap().expect("posting meta");
            assert_eq!(meta.granularity, granularity);

            // 1. Pack bloom must short-circuit erased token (zero leak in pack_bloom).
            assert!(
                crate::payload::search::pack_short_circuits_all(
                    &new_pr,
                    b"ZXQ_ERASED_GDPR_SECRET_991",
                    false
                )
                .unwrap(),
                "pack_bloom leaked erased trigram in {granularity:?}"
            );

            // 2. PB02 bucket must not contain the erased trigram key "zxq" (zero leak in PB02).
            let key = trigram_key_u24(b'z', b'x', b'q');
            let bid = posting_bucket_for_key(key, meta.num_buckets);
            let buckets = new_pr.load_posting_buckets(&[bid]).unwrap();
            assert!(
                buckets[0].lookup(key, granularity).unwrap().is_none(),
                "PB02 posting bucket leaked erased trigram key in {granularity:?}"
            );

            // 3. Surviving search and full verification pass.
            let mut resolver = InMemoryPackResolver::new();
            resolver.insert(new_pack_id, Arc::clone(&new_pr));
            let new_sr = CetraReader::open(
                Arc::new(SliceReader::new(new_s.into_inner())),
                Some(Arc::new(resolver)),
            )
            .unwrap();
            new_sr
                .verify_full_with_pack(Some((new_pack_id, &new_pr)), (n_rows - 1) as u64, None)
                .unwrap();
            let hits = new_sr
                .scan(&ScanRequest {
                    substrings: vec![vec![crate::reader::SubstringQuery::like(
                        "input",
                        "LIVE_SURVIVING_TOKEN_040_",
                    )]],
                    ..ScanRequest::default()
                })
                .unwrap();
            assert_eq!(hits.iter().map(DecodedBatch::num_rows).sum::<usize>(), 1);
        }
    }

    #[test]
    fn streaming_rewrite_preserves_caller_write_options_and_hot_bloom_without_trace_id() {
        let schema = FormatSchema::try_new_arc(vec![
            FormatField::new("id", PhysicalType::Int64, false),
            FormatField::new("tenant_key", PhysicalType::Utf8, false),
            FormatField::new("user_id", PhysicalType::Utf8, false),
            FormatField::new("wide_msg", PhysicalType::Utf8, true),
            FormatField::new("body", PhysicalType::Utf8, true),
        ])
        .unwrap();

        let n = 6usize;
        let ids: Vec<i64> = (0..n as i64).collect();
        let tenants = vec!["t0", "t1", "t2", "t3", "t4", "t5"];
        let users = vec!["keep_0", "erase_1", "keep_2", "erase_3", "keep_4", "keep_5"];
        let wides = vec!["w0", "w1", "w2", "w3", "w4", "w5"];
        let bodies: Vec<String> = (0..n)
            .map(|i| {
                if users[i].starts_with("erase_") {
                    format!("ERASED_BODY_{i}_{}", "e".repeat(2048))
                } else {
                    format!("LIVE_BODY_{i}_{}", "k".repeat(2048))
                }
            })
            .collect();

        let batch = DecodedBatch::try_new_all(
            Arc::clone(&schema),
            vec![
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(DecodedFlat::Int64(ids), None).unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Utf8(Utf8Buffer::try_from_slices(tenants).unwrap()),
                        None,
                    )
                    .unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Utf8(Utf8Buffer::try_from_slices(users).unwrap()),
                        None,
                    )
                    .unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Utf8(Utf8Buffer::try_from_slices(wides).unwrap()),
                        None,
                    )
                    .unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Utf8(
                            Utf8Buffer::try_from_slices(
                                bodies.iter().map(String::as_str).collect::<Vec<_>>(),
                            )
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

        let old_pack_id = [0xF1u8; 16];
        let mut init_opts = WriteOptions::new(WriteProfile::L1Compact);
        init_opts.sort_cols = vec![0];
        init_opts.bloom_cols = vec!["tenant_key".to_owned(), "user_id".to_owned()];
        init_opts.hot_bloom_col = Some("tenant_key".to_owned());
        init_opts.payload_cols = vec!["body".to_owned()];
        init_opts.layout.wide_cols = vec!["wide_msg".to_owned()];
        init_opts.layout.core_col_tiers =
            vec![vec!["tenant_key".to_owned()], vec!["id".to_owned()]];
        init_opts.layout.auto_promote_wide_utf8 = false;
        init_opts.pack_id = Some(old_pack_id);

        let mut pb = ChunkPackBuilder::new(old_pack_id, test_pack_opts());
        let mut old_cetra = Vec::new();
        {
            let mut w = CetraWriter::new(
                std::io::Cursor::new(&mut old_cetra),
                Arc::clone(&schema),
                init_opts,
                Some(&mut pb),
            )
            .unwrap();
            w.write_batch(&batch).unwrap();
            w.finish().unwrap();
        }
        let mut old_pack = Vec::new();
        pb.finish(&mut old_pack).unwrap();

        // 1. `write_options: None` derives hot_bloom_col ("tenant_key", NOT "trace_id"),
        //    reconstructs `wide_cols` (`wide_msg`), and sets `auto_promote_wide_utf8 = false`.
        let old_reader =
            CetraReader::open(Arc::new(SliceReader::new(old_cetra.clone())), None).unwrap();
        let derived = derive_write_options_from_meta(old_reader.meta());
        assert_eq!(derived.hot_bloom_col.as_deref(), Some("tenant_key"));
        assert_eq!(derived.layout.wide_cols, vec!["wide_msg".to_owned()]);
        assert!(!derived.layout.auto_promote_wide_utf8);
        assert_eq!(derived.payload_cols, vec!["body".to_owned()]);

        let new_pack_id_a = [0xF2u8; 16];
        let (out_a, pack_a, stats_a) = gdpr_rewrite_single_file_streaming(
            Arc::new(SliceReader::new(old_cetra.clone())),
            Some((old_pack_id, Arc::new(SliceReader::new(old_pack.clone())))),
            new_pack_id_a,
            std::io::Cursor::new(Vec::new()),
            Some(std::io::Cursor::new(Vec::new())),
            None,
            None,
            &mut |b| {
                let col = b.column_by_name("user_id").unwrap();
                let mut bm = Bitmap::new_zeroed(b.raw_len());
                for r in 0..b.raw_len() {
                    if let crate::types::ScalarValue::Utf8(u) = col.get_scalar(r).unwrap()
                        && u.starts_with("erase_")
                    {
                        bm.set(r, true).unwrap();
                    }
                }
                Ok(bm)
            },
            &mut |_| Ok(()),
        )
        .unwrap();
        assert_eq!(stats_a.surviving_rows, 4);
        let new_pr_a =
            ChunkPackReader::open(Arc::new(SliceReader::new(pack_a.unwrap().into_inner())))
                .unwrap();
        let new_r_a =
            CetraReader::open(Arc::new(SliceReader::new(out_a.into_inner())), None).unwrap();
        new_r_a
            .verify_full_with_pack(Some((new_pack_id_a, &new_pr_a)), 4, Some(&schema))
            .unwrap();
        assert_ne!(
            new_r_a.meta().col_dir[1].col_flags & crate::format::COL_FLAG_BLOOM_IN_HOT_TAIL,
            0
        );
        assert_eq!(
            new_r_a.meta().col_dir[3].locality_group,
            LocalityGroup::WideRow
        );

        // 2. `write_options: Some(caller_opts)` preserves caller tiers/hot bloom while overriding
        //    `pack_id` and `payload_cols` from input file, and preserving `sort_cols` if empty.
        let mut caller_opts = WriteOptions::new(WriteProfile::L1Compact);
        caller_opts.bloom_cols = vec!["tenant_key".to_owned()];
        caller_opts.hot_bloom_col = Some("tenant_key".to_owned());
        caller_opts.layout.wide_cols = vec!["wide_msg".to_owned()];
        caller_opts.layout.core_col_tiers =
            vec![vec!["tenant_key".to_owned()], vec!["id".to_owned()]];
        caller_opts.layout.auto_promote_wide_utf8 = false;
        caller_opts.payload_cols = Vec::new(); // intentionally empty: must be overridden!
        caller_opts.sort_cols = Vec::new(); // intentionally empty: must inherit `[0]`!
        caller_opts.pack_id = Some([0xFFu8; 16]); // intentionally wrong: must be overridden!

        let new_pack_id_b = [0xF3u8; 16];
        let (out_b, pack_b, stats_b) = gdpr_rewrite_single_file_streaming(
            Arc::new(SliceReader::new(old_cetra)),
            Some((old_pack_id, Arc::new(SliceReader::new(old_pack)))),
            new_pack_id_b,
            std::io::Cursor::new(Vec::new()),
            Some(std::io::Cursor::new(Vec::new())),
            Some(caller_opts),
            None,
            &mut |b| {
                let col = b.column_by_name("user_id").unwrap();
                let mut bm = Bitmap::new_zeroed(b.raw_len());
                for r in 0..b.raw_len() {
                    if let crate::types::ScalarValue::Utf8(u) = col.get_scalar(r).unwrap()
                        && u.starts_with("erase_")
                    {
                        bm.set(r, true).unwrap();
                    }
                }
                Ok(bm)
            },
            &mut |_| Ok(()),
        )
        .unwrap();
        assert_eq!(stats_b.surviving_rows, 4);
        assert_eq!(stats_b.new_pack_id, Some(new_pack_id_b));
        let new_pr_b = Arc::new(
            ChunkPackReader::open(Arc::new(SliceReader::new(pack_b.unwrap().into_inner())))
                .unwrap(),
        );
        let mut res_b = InMemoryPackResolver::new();
        res_b.insert(new_pack_id_b, Arc::clone(&new_pr_b));
        let new_r_b = CetraReader::open(
            Arc::new(SliceReader::new(out_b.into_inner())),
            Some(Arc::new(res_b)),
        )
        .unwrap();
        new_r_b
            .verify_full_with_pack(Some((new_pack_id_b, &new_pr_b)), 4, Some(&schema))
            .unwrap();
        assert_eq!(new_r_b.meta().schema_meta.sort_cols, vec![0]);
        assert_eq!(
            new_r_b.meta().col_dir[4].locality_group,
            LocalityGroup::ExternalPayload
        );
        // Tier 0 placed `tenant_key` (col 1) before `id` (col 0) in RG0.
        assert!(
            new_r_b.meta().rg_blocks(1, 0)[0].offset < new_r_b.meta().rg_blocks(0, 0)[0].offset
                || new_r_b.meta().rg_blocks(1, 0)[0].stored_len == 0
        );
        assert_ne!(
            new_r_b.meta().col_dir[1].col_flags & crate::format::COL_FLAG_BLOOM_IN_HOT_TAIL,
            0
        );
        let scanned = new_r_b.scan(&ScanRequest::default()).unwrap();
        assert_eq!(scanned.iter().map(DecodedBatch::num_rows).sum::<usize>(), 4);
    }

    #[test]
    fn embedded_pack_single_file_and_day_rewrite_purges_erased_bytes_self_contained() {
        use crate::reader::SubstringQuery;
        use crate::writer::{EmbeddedPackOptions, PackMode};

        let schema = FormatSchema::try_new_arc(vec![
            FormatField::new("id", PhysicalType::Int64, false),
            FormatField::new("user_id", PhysicalType::Utf8, false),
            FormatField::new("input", PhysicalType::Utf8, true),
        ])
        .unwrap();

        let make_file = |rows: &[(i64, &str, Option<&str>)],
                         pack_id: Option<[u8; 16]>,
                         ipc: Option<Vec<u8>>|
         -> (Vec<u8>, WriteStats) {
            let ids: Vec<i64> = rows.iter().map(|&(id, _, _)| id).collect();
            let users: Vec<&str> = rows.iter().map(|&(_, u, _)| u).collect();
            let mut inputs: Vec<&str> = Vec::with_capacity(rows.len());
            let mut input_bm = Bitmap::new_ones(rows.len());
            for (idx, &(_, _, inp)) in rows.iter().enumerate() {
                match inp {
                    Some(s) => inputs.push(s),
                    None => {
                        inputs.push("");
                        input_bm.set(idx, false).unwrap();
                    }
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
                            DecodedFlat::Utf8(Utf8Buffer::try_from_slices(users).unwrap()),
                            None,
                        )
                        .unwrap(),
                    ),
                    DecodedColumn::Flat(
                        DecodedFlatColumn::try_new(
                            DecodedFlat::Utf8(Utf8Buffer::try_from_slices(inputs).unwrap()),
                            Some(input_bm),
                        )
                        .unwrap(),
                    ),
                ],
                rows.len(),
            )
            .unwrap();

            let mut opts = WriteOptions::new(WriteProfile::L1Compact);
            opts.payload_cols = vec!["input".to_owned()];
            opts.narrow_trigram_cols = vec!["input".to_owned()];
            opts.pack_id = pack_id;
            opts.arrow_schema_ipc = ipc;
            opts.pack_mode = PackMode::Embedded(EmbeddedPackOptions {
                pack_options: test_pack_opts(),
                spill_threshold_bytes: 32 * 1024 * 1024,
            });
            let mut out = Vec::new();
            let mut w = CetraWriter::new(
                std::io::Cursor::new(&mut out),
                Arc::clone(&schema),
                opts,
                None,
            )
            .unwrap();
            w.write_batch(&batch).unwrap();
            let (_, stats, _) = w.finish_into_inner().unwrap();
            (out, stats)
        };

        let secret_a = format!("ERASED_EMBEDDED_SECRET_AAA_{}", "s".repeat(450));
        let keep_a = format!("KEEP_EMBEDDED_PAYLOAD_AAA_{}", "k".repeat(450));
        let ipc_meta = vec![0xCA, 0xFE, 0xBA, 0xBE];
        let (emb_a, stats_a) = make_file(
            &[
                (1, "erase_u1", Some(secret_a.as_str())),
                (2, "keep_u1", Some(keep_a.as_str())),
                (3, "erase_u2", Some(secret_a.as_str())),
                (4, "keep_u2", Some("inline_short")),
            ],
            None,
            Some(ipc_meta.clone()),
        );
        assert!(stats_a.embedded_pack_bytes > 0);

        // 1. Single-file streaming rejects old_pack / pack_out when input has embedded pack.
        let new_pid = [0x91u8; 16];
        let dummy_pack = {
            let mut pb = ChunkPackBuilder::new([0x12; 16], test_pack_opts());
            pb.intern_chunk(b"dummy").unwrap();
            let mut buf = Vec::new();
            pb.finish(&mut buf).unwrap();
            buf
        };
        assert!(matches!(
            gdpr_rewrite_single_file_streaming(
                Arc::new(SliceReader::new(emb_a.clone())),
                Some(([0x12; 16], Arc::new(SliceReader::new(dummy_pack)))),
                new_pid,
                std::io::Cursor::new(Vec::new()),
                None::<std::io::Cursor<Vec<u8>>>,
                None,
                None,
                &mut |b| Ok(Bitmap::new_zeroed(b.raw_len())),
                &mut |_| Ok(()),
            ),
            Err(FormatError::SchemaMismatch { .. })
        ));
        assert!(matches!(
            gdpr_rewrite_single_file_streaming(
                Arc::new(SliceReader::new(emb_a.clone())),
                None,
                new_pid,
                std::io::Cursor::new(Vec::new()),
                Some(std::io::Cursor::new(Vec::new())),
                None,
                None,
                &mut |b| Ok(Bitmap::new_zeroed(b.raw_len())),
                &mut |_| Ok(()),
            ),
            Err(FormatError::SchemaMismatch { .. })
        ));

        // 2. Single-file streaming rewrite produces self-contained embedded `.cetra`, preserves
        //    `arrow_schema_ipc`, purges erased secret bytes, and passes `verify_full`.
        let mut caller_bad_opts = WriteOptions::new(WriteProfile::L1Compact);
        caller_bad_opts.pack_mode = PackMode::Embedded(EmbeddedPackOptions::default());
        caller_bad_opts.pack_paths = vec!["stale/path.ctpk".to_owned()];
        let (out_single, pack_out_single, gdpr_stats_single) = gdpr_rewrite_single_file_streaming(
            Arc::new(SliceReader::new(emb_a.clone())),
            None,
            new_pid,
            std::io::Cursor::new(Vec::new()),
            None::<std::io::Cursor<Vec<u8>>>,
            Some(caller_bad_opts),
            None,
            &mut |b| {
                let col = b.column_by_name("user_id").unwrap();
                let mut bm = Bitmap::new_zeroed(b.raw_len());
                for r in 0..b.raw_len() {
                    if let crate::types::ScalarValue::Utf8(u) = col.get_scalar(r).unwrap()
                        && u.starts_with("erase_")
                    {
                        bm.set(r, true).unwrap();
                    }
                }
                Ok(bm)
            },
            &mut |_| Ok(()),
        )
        .unwrap();
        assert!(pack_out_single.is_none());
        assert_eq!(gdpr_stats_single.surviving_rows, 2);
        assert_eq!(gdpr_stats_single.erased_rows, 2);
        assert_eq!(gdpr_stats_single.new_pack_id, Some(new_pid));
        assert!(gdpr_stats_single.pack_stats.is_some());
        assert!(
            gdpr_stats_single
                .cetra_stats
                .as_ref()
                .unwrap()
                .embedded_pack_bytes
                > 0
        );
        let rewritten_single_bytes = out_single.into_inner();
        assert!(memmem::find(&rewritten_single_bytes, b"ERASED_EMBEDDED_SECRET_AAA").is_none());
        let r_single =
            CetraReader::open(Arc::new(SliceReader::new(rewritten_single_bytes)), None).unwrap();
        assert!(r_single.meta().has_embedded_pack());
        assert_eq!(
            r_single.meta().schema_meta.arrow_schema_ipc.as_deref(),
            Some(ipc_meta.as_slice())
        );
        r_single.verify_full().unwrap();
        let hits_single = r_single
            .scan(&ScanRequest {
                projection: Some(vec![0, 2]),
                substrings: vec![vec![SubstringQuery {
                    column: "input".to_owned(),
                    needle: b"keep_embedded_payload_aaa".to_vec(),
                    case_insensitive: true,
                }]],
                ..ScanRequest::default()
            })
            .unwrap();
        assert_eq!(
            hits_single
                .iter()
                .map(DecodedBatch::num_rows)
                .sum::<usize>(),
            1
        );
        let hit_single_batch = hits_single[0].compact().unwrap();
        assert_eq!(
            hit_single_batch.column(0).unwrap().get_scalar(0).unwrap(),
            crate::types::ScalarValue::Int64(2)
        );

        // 3. Single-file streaming rewrite when only inline/null rows survive (`live_count == 0`)
        //    omits embedded pack cleanly.
        let (out_no_live, _, stats_no_live) = gdpr_rewrite_single_file_streaming(
            Arc::new(SliceReader::new(emb_a.clone())),
            None,
            new_pid,
            std::io::Cursor::new(Vec::new()),
            None::<std::io::Cursor<Vec<u8>>>,
            None,
            None,
            &mut |b| {
                let col = b.column_by_name("id").unwrap();
                let mut bm = Bitmap::new_zeroed(b.raw_len());
                for r in 0..b.raw_len() {
                    if let crate::types::ScalarValue::Int64(id) = col.get_scalar(r).unwrap()
                        && id != 4
                    {
                        bm.set(r, true).unwrap();
                    }
                }
                Ok(bm)
            },
            &mut |_| Ok(()),
        )
        .unwrap();
        assert_eq!(stats_no_live.surviving_rows, 1);
        assert_eq!(stats_no_live.new_pack_id, None);
        assert!(stats_no_live.pack_stats.is_none());
        let r_no_live =
            CetraReader::open(Arc::new(SliceReader::new(out_no_live.into_inner())), None).unwrap();
        assert!(!r_no_live.meta().has_embedded_pack());
        assert!(r_no_live.meta().schema_meta.pack_ids.is_empty());
        r_no_live.verify_full().unwrap();

        // 4. `gdpr_rewrite_day` across:
        //    - file_a: embedded with dead chunks (Case B rewrite)
        //    - file_b: embedded with erased inline row & 100% live chunks (Case C verbatim copy)
        //    - file_c: embedded with 0 erased rows & colliding external UUID in `packs` (untouched!)
        //    - file_d: embedded where surviving rows have 0 live chunks (Case A omit pack)
        //    - file_e: external-pack file sharing the same day (coexistence check)
        let secret_b = format!("ERASED_DAY_SECRET_BBB_{}", "b".repeat(450));
        let keep_b = format!("KEEP_DAY_PAYLOAD_BBB_{}", "m".repeat(450));
        let (emb_b, _) = make_file(
            &[
                (10, "erase_b1", Some("inline_dead")),
                (11, "keep_b1", Some(keep_b.as_str())),
            ],
            Some([0xB1; 16]),
            Some(ipc_meta.clone()),
        );
        let colliding_id = [0xC1; 16];
        let (emb_c, _) = make_file(
            &[(20, "keep_c1", Some(keep_b.as_str()))],
            Some(colliding_id),
            None,
        );
        let (emb_d, _) = make_file(
            &[
                (30, "erase_d1", Some(secret_b.as_str())),
                (31, "keep_d1", Some("inline_surv_d")),
            ],
            None,
            None,
        );

        let ext_id = [0xE1; 16];
        let mut ext_pb = ChunkPackBuilder::new(ext_id, test_pack_opts());
        let mut ext_opts = WriteOptions::new(WriteProfile::L1Compact);
        ext_opts.payload_cols = vec!["input".to_owned()];
        ext_opts.pack_id = Some(ext_id);
        let ext_batch = DecodedBatch::try_new_all(
            Arc::clone(&schema),
            vec![
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(DecodedFlat::Int64(vec![40, 41]), None).unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Utf8(
                            Utf8Buffer::try_from_slices(["erase_e1", "keep_e1"]).unwrap(),
                        ),
                        None,
                    )
                    .unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Utf8(
                            Utf8Buffer::try_from_slices([secret_b.as_str(), keep_b.as_str()])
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
        let mut ext_bytes = Vec::new();
        {
            let mut w = CetraWriter::new(
                std::io::Cursor::new(&mut ext_bytes),
                Arc::clone(&schema),
                ext_opts,
                Some(&mut ext_pb),
            )
            .unwrap();
            w.write_batch(&ext_batch).unwrap();
            w.finish().unwrap();
        }
        let mut ext_pack_bytes = Vec::new();
        ext_pb.finish(&mut ext_pack_bytes).unwrap();

        // Also place a colliding UUID external pack in `packs` (with dead chunk) to verify
        // it never triggers `touches_rewritten_pack` on `emb_c`.
        let mut coll_pb = ChunkPackBuilder::new(colliding_id, test_pack_opts());
        coll_pb.intern_chunk(&vec![b'Q'; 400]).unwrap();
        let mut coll_pack_bytes = Vec::new();
        coll_pb.finish(&mut coll_pack_bytes).unwrap();

        let mut day_packs: HashMap<[u8; 16], Arc<dyn RangeReader>> = HashMap::new();
        day_packs.insert(ext_id, Arc::new(SliceReader::new(ext_pack_bytes)));
        day_packs.insert(colliding_id, Arc::new(SliceReader::new(coll_pack_bytes)));

        let day_inputs = vec![
            GdprFileInput {
                file_id: "emb_a".to_owned(),
                reader: Arc::new(SliceReader::new(emb_a)),
                write_options: None,
            },
            GdprFileInput {
                file_id: "emb_b".to_owned(),
                reader: Arc::new(SliceReader::new(emb_b)),
                write_options: None,
            },
            GdprFileInput {
                file_id: "emb_c".to_owned(),
                reader: Arc::new(SliceReader::new(emb_c)),
                write_options: None,
            },
            GdprFileInput {
                file_id: "emb_d".to_owned(),
                reader: Arc::new(SliceReader::new(emb_d)),
                write_options: None,
            },
            GdprFileInput {
                file_id: "ext_e".to_owned(),
                reader: Arc::new(SliceReader::new(ext_bytes)),
                write_options: None,
            },
        ];

        let day_res = gdpr_rewrite_day(&day_inputs, &day_packs, &|batch, row| {
            let col = batch.column_by_name("user_id").unwrap();
            matches!(col.get_scalar(row).unwrap(), crate::types::ScalarValue::Utf8(u) if u.starts_with("erase_"))
        })
        .unwrap();

        let rewritten_ids: Vec<&str> = day_res
            .rewritten_files
            .iter()
            .map(|f| f.file_id.as_str())
            .collect();
        assert_eq!(rewritten_ids, vec!["emb_a", "emb_b", "emb_d", "ext_e"]);
        // Embedded pack IDs must NEVER appear in `new_packs` or `retired_pack_ids`.
        assert_eq!(day_res.retired_pack_ids, vec![colliding_id, ext_id]);
        assert_eq!(day_res.new_packs.len(), 1);
        assert_eq!(day_res.new_packs[0].old_pack_id, ext_id);

        for f in &day_res.rewritten_files {
            assert!(memmem::find(&f.bytes, b"ERASED_EMBEDDED_SECRET_AAA").is_none());
            assert!(memmem::find(&f.bytes, b"ERASED_DAY_SECRET_BBB").is_none());
            let r = CetraReader::open(Arc::new(SliceReader::new(f.bytes.clone())), None).unwrap();
            match f.file_id.as_str() {
                "emb_a" => {
                    assert!(r.meta().has_embedded_pack());
                    assert_eq!(
                        r.meta().schema_meta.arrow_schema_ipc.as_deref(),
                        Some(ipc_meta.as_slice())
                    );
                    r.verify_full().unwrap();
                }
                "emb_b" => {
                    assert!(r.meta().has_embedded_pack());
                    assert_eq!(r.meta().schema_meta.pack_ids, vec![[0xB1; 16]]);
                    assert_eq!(
                        r.meta().schema_meta.arrow_schema_ipc.as_deref(),
                        Some(ipc_meta.as_slice())
                    );
                    r.verify_full().unwrap();
                }
                "emb_d" => {
                    assert!(!r.meta().has_embedded_pack());
                    assert!(r.meta().schema_meta.pack_ids.is_empty());
                    r.verify_full().unwrap();
                }
                "ext_e" => {
                    assert!(!r.meta().has_embedded_pack());
                    let new_ext_pr = Arc::new(
                        ChunkPackReader::open(Arc::new(SliceReader::new(
                            day_res.new_packs[0].bytes.clone(),
                        )))
                        .unwrap(),
                    );
                    r.verify_full_with_pack(
                        Some((day_res.new_packs[0].new_pack_id, &new_ext_pr)),
                        1,
                        Some(&schema),
                    )
                    .unwrap();
                }
                other => panic!("unexpected rewritten file {other}"),
            }
        }
    }

    #[test]
    fn nested_external_payload_erasure_purges_child_chunks_zero_bytes_remaining() {
        use crate::column::{DecodedFlat, DecodedFlatColumn, Utf8Buffer};
        use crate::reader::{ScanRequest, SubstringQuery};
        use crate::types::{FormatField, FormatSchema, ScalarValue};
        use crate::writer::{EmbeddedPackOptions, PackMode};

        let msg_fields = vec![
            FormatField::new("role", PhysicalType::Utf8, false),
            FormatField::new("content", PhysicalType::Utf8, true),
        ];
        let msg_struct_dt = PhysicalType::Struct(msg_fields.clone());
        let meta_fields = vec![FormatField::new("note", PhysicalType::Utf8, true)];
        let schema = FormatSchema::try_new_arc(vec![
            FormatField::new("id", PhysicalType::Int64, false),
            FormatField::new("user_id", PhysicalType::Utf8, false),
            FormatField::new(
                "messages",
                PhysicalType::List(Box::new(msg_struct_dt.clone())),
                true,
            ),
            FormatField::new("meta", PhysicalType::Struct(meta_fields.clone()), true),
        ])
        .unwrap();

        let secret_msg = format!("SECRET_NESTED_MSG_ERASE_{}", "e".repeat(600));
        let secret_note = format!("SECRET_META_NOTE_ERASE_{}", "n".repeat(600));
        let keep_msg = format!("KEEP_NESTED_MSG_SURVIVE_{}", "k".repeat(600));
        let keep_note = format!("KEEP_META_NOTE_SURVIVE_{}", "m".repeat(600));

        // 4 rows:
        // - row 0: erase_u1 -> nested secret_msg + secret_note
        // - row 1: keep_u1 -> keep_msg + keep_note
        // - row 2: keep_u2 -> empty list `[]`, NULL `meta`
        // - row 3: erase_u2 -> secret_msg, inline note
        let make_batch = || {
            let mut meta_nulls = Bitmap::new_ones(4);
            meta_nulls.set(2, false).unwrap();
            DecodedBatch::try_new_all(
                Arc::clone(&schema),
                vec![
                    DecodedColumn::Flat(
                        DecodedFlatColumn::try_new(DecodedFlat::Int64(vec![10, 20, 30, 40]), None)
                            .unwrap(),
                    ),
                    DecodedColumn::Flat(
                        DecodedFlatColumn::try_new(
                            DecodedFlat::Utf8(
                                Utf8Buffer::try_from_slices([
                                    "erase_u1", "keep_u1", "keep_u2", "erase_u2",
                                ])
                                .unwrap(),
                            ),
                            None,
                        )
                        .unwrap(),
                    ),
                    DecodedColumn::Flat(
                        DecodedFlatColumn::try_new(
                            DecodedFlat::List(Box::new(crate::column::DecodedList {
                                item_type: msg_struct_dt.clone(),
                                offsets: vec![0, 1, 2, 2, 3],
                                values: Box::new(DecodedColumn::Flat(
                                    DecodedFlatColumn::try_new(
                                        DecodedFlat::Struct(Box::new(
                                            crate::column::DecodedStruct {
                                                fields: msg_fields.clone(),
                                                columns: vec![
                                                    DecodedColumn::Flat(
                                                        DecodedFlatColumn::try_new(
                                                            DecodedFlat::Utf8(
                                                                Utf8Buffer::try_from_slices([
                                                                    "user",
                                                                    "assistant",
                                                                    "user",
                                                                ])
                                                                .unwrap(),
                                                            ),
                                                            None,
                                                        )
                                                        .unwrap(),
                                                    ),
                                                    DecodedColumn::Flat(
                                                        DecodedFlatColumn::try_new(
                                                            DecodedFlat::Utf8(
                                                                Utf8Buffer::try_from_slices([
                                                                    secret_msg.as_str(),
                                                                    keep_msg.as_str(),
                                                                    secret_msg.as_str(),
                                                                ])
                                                                .unwrap(),
                                                            ),
                                                            None,
                                                        )
                                                        .unwrap(),
                                                    ),
                                                ],
                                                row_count: 3,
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
                    DecodedColumn::Flat(
                        DecodedFlatColumn::try_new(
                            DecodedFlat::Struct(Box::new(crate::column::DecodedStruct {
                                fields: meta_fields.clone(),
                                columns: vec![DecodedColumn::Flat(
                                    DecodedFlatColumn::try_new(
                                        DecodedFlat::Utf8(
                                            Utf8Buffer::try_from_slices([
                                                secret_note.as_str(),
                                                keep_note.as_str(),
                                                "placeholder_under_null_meta",
                                                "inline_dead_note",
                                            ])
                                            .unwrap(),
                                        ),
                                        None,
                                    )
                                    .unwrap(),
                                )],
                                row_count: 4,
                            })),
                            Some(meta_nulls),
                        )
                        .unwrap(),
                    ),
                ],
                4,
            )
            .unwrap()
        };

        // 1. External pack single-file streaming GDPR erasure.
        let old_pack_id = [0xD1; 16];
        let new_pack_id = [0xD2; 16];
        let mut pb = ChunkPackBuilder::new(old_pack_id, test_pack_opts());
        let mut ext_opts = WriteOptions::new(WriteProfile::L1Compact);
        ext_opts.pack_id = Some(old_pack_id);
        ext_opts.payload_cols = vec!["messages.content".to_owned(), "meta.note".to_owned()];
        ext_opts.narrow_trigram_cols = vec!["messages.content".to_owned()];
        ext_opts.mini_block_size = 2;
        ext_opts.row_group_size = 2;

        let mut old_cetra_bytes = Vec::new();
        {
            let mut w = CetraWriter::new(
                std::io::Cursor::new(&mut old_cetra_bytes),
                Arc::clone(&schema),
                ext_opts,
                Some(&mut pb),
            )
            .unwrap();
            w.write_batch(&make_batch()).unwrap();
            w.finish().unwrap();
        }
        let mut old_pack_bytes = Vec::new();
        pb.finish(&mut old_pack_bytes).unwrap();

        let (out_cetra, out_pack, single_stats) = gdpr_rewrite_single_file_streaming(
            Arc::new(SliceReader::new(old_cetra_bytes.clone())),
            Some((
                old_pack_id,
                Arc::new(SliceReader::new(old_pack_bytes.clone())),
            )),
            new_pack_id,
            std::io::Cursor::new(Vec::new()),
            Some(std::io::Cursor::new(Vec::new())),
            None,
            None,
            &mut |b| {
                let col = b.column_by_name("user_id").unwrap();
                let mut bm = Bitmap::new_zeroed(b.raw_len());
                for r in 0..b.raw_len() {
                    if let ScalarValue::Utf8(u) = col.get_scalar(r).unwrap()
                        && u.starts_with("erase_")
                    {
                        bm.set(r, true).unwrap();
                    }
                }
                Ok(bm)
            },
            &mut |_| Ok(()),
        )
        .unwrap();

        assert_eq!(single_stats.surviving_rows, 2);
        assert_eq!(single_stats.erased_rows, 2);
        let new_cetra_bytes = out_cetra.into_inner();
        let new_pack_bytes = out_pack.unwrap().into_inner();
        assert!(memmem::find(&new_cetra_bytes, b"SECRET_NESTED_MSG_ERASE").is_none());
        assert!(memmem::find(&new_cetra_bytes, b"SECRET_META_NOTE_ERASE").is_none());
        assert!(memmem::find(&new_pack_bytes, b"SECRET_NESTED_MSG_ERASE").is_none());
        assert!(memmem::find(&new_pack_bytes, b"SECRET_META_NOTE_ERASE").is_none());

        let new_pr =
            Arc::new(ChunkPackReader::open(Arc::new(SliceReader::new(new_pack_bytes))).unwrap());
        let mut resolver = InMemoryPackResolver::new();
        resolver.insert(new_pack_id, Arc::clone(&new_pr));
        let r_ext = CetraReader::open(
            Arc::new(SliceReader::new(new_cetra_bytes)),
            Some(Arc::new(resolver)),
        )
        .unwrap();
        r_ext
            .verify_full_with_pack(Some((new_pack_id, &new_pr)), 2, Some(&schema))
            .unwrap();

        let dead_hits = r_ext
            .scan(&ScanRequest {
                projection: Some(vec![0]),
                substrings: vec![vec![SubstringQuery::like(
                    "messages.content",
                    "SECRET_NESTED_MSG_ERASE",
                )]],
                ..ScanRequest::default()
            })
            .unwrap();
        assert_eq!(
            dead_hits.iter().map(DecodedBatch::num_rows).sum::<usize>(),
            0
        );

        let live_hits = r_ext
            .scan(&ScanRequest {
                projection: Some(vec![0, 2, 3]),
                substrings: vec![vec![SubstringQuery::like(
                    "messages.content",
                    "KEEP_NESTED_MSG_SURVIVE",
                )]],
                ..ScanRequest::default()
            })
            .unwrap();
        assert_eq!(
            live_hits.iter().map(DecodedBatch::num_rows).sum::<usize>(),
            1
        );
        let b0 = live_hits[0].compact().unwrap();
        assert_eq!(
            b0.column(0).unwrap().get_scalar(0).unwrap(),
            ScalarValue::Int64(20)
        );

        // 2. Embedded-pack `gdpr_rewrite_day` erasure.
        let mut emb_opts = WriteOptions::new(WriteProfile::L1Compact);
        emb_opts.pack_id = Some([0xE9; 16]);
        emb_opts.payload_cols = vec!["messages.content".to_owned(), "meta.note".to_owned()];
        emb_opts.pack_mode = PackMode::Embedded(EmbeddedPackOptions {
            pack_options: test_pack_opts(),
            spill_threshold_bytes: 8 * 1024 * 1024,
        });
        let mut emb_bytes = Vec::new();
        {
            let mut w = CetraWriter::new(
                std::io::Cursor::new(&mut emb_bytes),
                Arc::clone(&schema),
                emb_opts,
                None,
            )
            .unwrap();
            w.write_batch(&make_batch()).unwrap();
            w.finish().unwrap();
        }
        let day_res = gdpr_rewrite_day(
            &[GdprFileInput {
                file_id: "nested_emb".to_owned(),
                reader: Arc::new(SliceReader::new(emb_bytes)),
                write_options: None,
            }],
            &HashMap::new(),
            &|batch, row| {
                let col = batch.column_by_name("user_id").unwrap();
                matches!(col.get_scalar(row).unwrap(), ScalarValue::Utf8(u) if u.starts_with("erase_"))
            },
        )
        .unwrap();
        assert_eq!(day_res.rewritten_files.len(), 1);
        let emb_out = &day_res.rewritten_files[0].bytes;
        assert!(memmem::find(emb_out, b"SECRET_NESTED_MSG_ERASE").is_none());
        assert!(memmem::find(emb_out, b"SECRET_META_NOTE_ERASE").is_none());
        let r_emb = CetraReader::open(Arc::new(SliceReader::new(emb_out.clone())), None).unwrap();
        r_emb.verify_full().unwrap();
        let all_emb = r_emb.scan(&ScanRequest::default()).unwrap();
        assert_eq!(all_emb.iter().map(DecodedBatch::num_rows).sum::<usize>(), 2);
    }

    #[test]
    fn nested_external_payload_erasure_with_nullable_struct_wrapping_list_placeholder_items() {
        use crate::column::{DecodedFlat, DecodedFlatColumn, Utf8Buffer};
        use crate::reader::ScanRequest;
        use crate::types::{FormatField, FormatSchema, ScalarValue};
        use crate::writer::{EmbeddedPackOptions, PackMode};

        let item_fields = vec![FormatField::new("content", PhysicalType::Utf8, true)];
        let item_struct_dt = PhysicalType::Struct(item_fields.clone());
        let items_list_dt = PhysicalType::List(Box::new(item_struct_dt.clone()));
        let s_fields = vec![FormatField::new("items", items_list_dt, false)];
        let s_dt = PhysicalType::Struct(s_fields.clone());
        let schema = FormatSchema::try_new_arc(vec![
            FormatField::new("id", PhysicalType::Int64, false),
            FormatField::new("user_id", PhysicalType::Utf8, false),
            FormatField::new("s", s_dt.clone(), true),
        ])
        .unwrap();

        let keep_before_0 = format!("KEEP_BEFORE_0_{}", "a".repeat(600));
        let keep_before_1 = format!("KEEP_BEFORE_1_{}", "b".repeat(600));
        let erase_secret = format!("ERASE_SECRET_PAYLOAD_{}", "e".repeat(600));
        let placeholder_0 = format!("PLACEHOLDER_NULL_S_0_{}", "p".repeat(600));
        let placeholder_1 = format!("PLACEHOLDER_NULL_S_1_{}", "q".repeat(600));
        let keep_after_0 = format!("KEEP_AFTER_0_{}", "z".repeat(600));

        // 4 rows in one RG/MB:
        // - row 0 (keep_before): non-null `s`, 2 items
        // - row 1 (erase_me): non-null `s`, 1 item (erased by GDPR)
        // - row 2 (keep_null_s): NULL `s` with 2 non-empty placeholder items in input batch
        // - row 3 (keep_after): non-null `s`, 1 item
        let make_batch = || {
            let mut s_nulls = Bitmap::new_ones(4);
            s_nulls.set(2, false).unwrap();

            let items_col = DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::List(Box::new(crate::column::DecodedList {
                        item_type: item_struct_dt.clone(),
                        offsets: vec![0, 2, 3, 5, 6],
                        values: Box::new(DecodedColumn::Flat(
                            DecodedFlatColumn::try_new(
                                DecodedFlat::Struct(Box::new(crate::column::DecodedStruct {
                                    fields: item_fields.clone(),
                                    columns: vec![DecodedColumn::Flat(
                                        DecodedFlatColumn::try_new(
                                            DecodedFlat::Utf8(
                                                Utf8Buffer::try_from_slices([
                                                    keep_before_0.as_str(),
                                                    keep_before_1.as_str(),
                                                    erase_secret.as_str(),
                                                    placeholder_0.as_str(),
                                                    placeholder_1.as_str(),
                                                    keep_after_0.as_str(),
                                                ])
                                                .unwrap(),
                                            ),
                                            None,
                                        )
                                        .unwrap(),
                                    )],
                                    row_count: 6,
                                })),
                                None,
                            )
                            .unwrap(),
                        )),
                    })),
                    None,
                )
                .unwrap(),
            );

            DecodedBatch::try_new_all(
                Arc::clone(&schema),
                vec![
                    DecodedColumn::Flat(
                        DecodedFlatColumn::try_new(DecodedFlat::Int64(vec![10, 20, 30, 40]), None)
                            .unwrap(),
                    ),
                    DecodedColumn::Flat(
                        DecodedFlatColumn::try_new(
                            DecodedFlat::Utf8(
                                Utf8Buffer::try_from_slices([
                                    "keep_before",
                                    "erase_me",
                                    "keep_null_s",
                                    "keep_after",
                                ])
                                .unwrap(),
                            ),
                            None,
                        )
                        .unwrap(),
                    ),
                    DecodedColumn::Flat(
                        DecodedFlatColumn::try_new(
                            DecodedFlat::Struct(Box::new(crate::column::DecodedStruct {
                                fields: s_fields.clone(),
                                columns: vec![items_col],
                                row_count: 4,
                            })),
                            Some(s_nulls),
                        )
                        .unwrap(),
                    ),
                ],
                4,
            )
            .unwrap()
        };

        let assert_surviving_rows = |reader: &CetraReader| {
            let batches = reader.scan(&ScanRequest::default()).unwrap();
            assert_eq!(batches.iter().map(DecodedBatch::num_rows).sum::<usize>(), 3);
            let mut ids = Vec::new();
            let mut s_vals = Vec::new();
            for b in batches {
                let c = b.compact().unwrap();
                let id_col = c.column(0).unwrap();
                let s_col = c.column(2).unwrap();
                for r in 0..c.num_rows() {
                    ids.push(id_col.get_scalar(r).unwrap());
                    s_vals.push(s_col.get_scalar(r).unwrap());
                }
            }
            assert_eq!(
                ids,
                vec![
                    ScalarValue::Int64(10),
                    ScalarValue::Int64(30),
                    ScalarValue::Int64(40),
                ]
            );
            let make_s = |contents: &[&str]| ScalarValue::Struct {
                fields: s_fields.clone(),
                values: vec![ScalarValue::List {
                    item_type: item_struct_dt.clone(),
                    values: contents
                        .iter()
                        .map(|c| ScalarValue::Struct {
                            fields: item_fields.clone(),
                            values: vec![ScalarValue::Utf8((*c).to_owned())],
                        })
                        .collect(),
                }],
            };
            assert_eq!(
                s_vals[0],
                make_s(&[keep_before_0.as_str(), keep_before_1.as_str()])
            );
            assert_eq!(s_vals[1], ScalarValue::Null(s_dt.clone()));
            assert_eq!(s_vals[2], make_s(&[keep_after_0.as_str()]));
        };

        // 1. Single-file streaming GDPR with external pack.
        let old_pack_id = [0xE1; 16];
        let new_pack_id = [0xE2; 16];
        let mut pb = ChunkPackBuilder::new(old_pack_id, test_pack_opts());
        let mut ext_opts = WriteOptions::new(WriteProfile::L1Compact);
        ext_opts.pack_id = Some(old_pack_id);
        ext_opts.payload_cols = vec!["s.items.content".to_owned()];
        ext_opts.mini_block_size = 16;
        ext_opts.row_group_size = 16;

        let mut old_cetra_bytes = Vec::new();
        {
            let mut w = CetraWriter::new(
                std::io::Cursor::new(&mut old_cetra_bytes),
                Arc::clone(&schema),
                ext_opts,
                Some(&mut pb),
            )
            .unwrap();
            w.write_batch(&make_batch()).unwrap();
            w.finish().unwrap();
        }
        let mut old_pack_bytes = Vec::new();
        pb.finish(&mut old_pack_bytes).unwrap();

        let (out_cetra, out_pack, single_stats) = gdpr_rewrite_single_file_streaming(
            Arc::new(SliceReader::new(old_cetra_bytes)),
            Some((old_pack_id, Arc::new(SliceReader::new(old_pack_bytes)))),
            new_pack_id,
            std::io::Cursor::new(Vec::new()),
            Some(std::io::Cursor::new(Vec::new())),
            None,
            None,
            &mut |b| {
                let col = b.column_by_name("user_id").unwrap();
                let mut bm = Bitmap::new_zeroed(b.raw_len());
                for r in 0..b.raw_len() {
                    if let ScalarValue::Utf8(u) = col.get_scalar(r).unwrap()
                        && u == "erase_me"
                    {
                        bm.set(r, true).unwrap();
                    }
                }
                Ok(bm)
            },
            &mut |_| Ok(()),
        )
        .unwrap();

        assert_eq!(single_stats.surviving_rows, 3);
        assert_eq!(single_stats.erased_rows, 1);
        let new_cetra_bytes = out_cetra.into_inner();
        let new_pack_bytes = out_pack.unwrap().into_inner();
        assert!(memmem::find(&new_cetra_bytes, b"ERASE_SECRET_PAYLOAD").is_none());
        assert!(memmem::find(&new_pack_bytes, b"ERASE_SECRET_PAYLOAD").is_none());

        let new_pr =
            Arc::new(ChunkPackReader::open(Arc::new(SliceReader::new(new_pack_bytes))).unwrap());
        let mut resolver = InMemoryPackResolver::new();
        resolver.insert(new_pack_id, Arc::clone(&new_pr));
        let r_ext = CetraReader::open(
            Arc::new(SliceReader::new(new_cetra_bytes)),
            Some(Arc::new(resolver)),
        )
        .unwrap();
        r_ext
            .verify_full_with_pack(Some((new_pack_id, &new_pr)), 3, Some(&schema))
            .unwrap();
        assert_surviving_rows(&r_ext);

        // 2. Embedded-pack `gdpr_rewrite_day`.
        let mut emb_opts = WriteOptions::new(WriteProfile::L1Compact);
        emb_opts.pack_id = Some([0xE3; 16]);
        emb_opts.payload_cols = vec!["s.items.content".to_owned()];
        emb_opts.mini_block_size = 16;
        emb_opts.row_group_size = 16;
        emb_opts.pack_mode = PackMode::Embedded(EmbeddedPackOptions {
            pack_options: test_pack_opts(),
            spill_threshold_bytes: 8 * 1024 * 1024,
        });
        let mut emb_bytes = Vec::new();
        {
            let mut w = CetraWriter::new(
                std::io::Cursor::new(&mut emb_bytes),
                Arc::clone(&schema),
                emb_opts,
                None,
            )
            .unwrap();
            w.write_batch(&make_batch()).unwrap();
            w.finish().unwrap();
        }
        let day_res = gdpr_rewrite_day(
            &[GdprFileInput {
                file_id: "nullable_struct_list_placeholder".to_owned(),
                reader: Arc::new(SliceReader::new(emb_bytes)),
                write_options: None,
            }],
            &HashMap::new(),
            &|batch, row| {
                let col = batch.column_by_name("user_id").unwrap();
                matches!(col.get_scalar(row).unwrap(), ScalarValue::Utf8(u) if u == "erase_me")
            },
        )
        .unwrap();
        assert_eq!(day_res.rewritten_files.len(), 1);
        let emb_out = &day_res.rewritten_files[0].bytes;
        assert!(memmem::find(emb_out, b"ERASE_SECRET_PAYLOAD").is_none());
        let r_emb = CetraReader::open(Arc::new(SliceReader::new(emb_out.clone())), None).unwrap();
        r_emb.verify_full().unwrap();
        assert_surviving_rows(&r_emb);
    }
}
