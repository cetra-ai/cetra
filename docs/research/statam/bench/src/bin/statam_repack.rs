//! Offline `.statam` repacker for bench/experiment datasets (`L1Compact` -> `CR01`, `L0Fast` -> `L0P2`).
//!
//! Walks `--in-dir` recursively for `*.statam`:
//! - For L1 files (`l0_payload_len == 0` on all RGs and `FLAG_L1_COMPACT` set), calls
//!   `repack_l1_statam_preserving_packs` (preserving `.stpk` `pack_ids` & chunk refs verbatim
//!   while emitting `CR01` lazy indexes).
//! - For L0 files, inspects each non-empty RG's `l0_payload_offset` magic:
//!   - `L0P1` (legacy snapshot): decodes `L0P1` frames via `read_framed_pack_frame` and
//!     re-encodes via `StatamWriter::write_batch` (emitting `L0P2` with per-frame blooms).
//!   - `L0P2` / inline-only: scans via `StatamReader::scan` and writes via `StatamWriter::write_batch`.

#![allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::too_many_lines
)]

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Instant;

use cetra_column::{Batch, BinaryData, Bitmap, Column, DataType, FlatColumn, FlatData, Utf8Data};
use cetra_statam::format::{
    CHUNK_LOC_LEN, COL_FLAG_BLOOM_IN_HOT_TAIL, COL_FLAG_HAS_TRIGRAM_INDEX, ChunkLoc,
    FLAG_L1_COMPACT, LocalityGroup, MAX_FRAME_RAW_BYTES, read_framed_pack_frame,
};
use cetra_statam::{
    FileReader, L0_LOCAL_PACK_IDX, PayloadRefRow, RangeReader, ScanRequest, StatamError,
    StatamFileMeta, StatamReader, StatamWriter, WriteOptions, WriteProfile,
    extract_rg_non_payload_and_refs, repack_l1_statam_preserving_packs,
};

type DynResult<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const DEFAULT_REPACK_THREADS: usize = 8;

struct CliArgs {
    in_dir: PathBuf,
    out_dir: PathBuf,
    threads: usize,
}

fn parse_positive_threads(flag: &str, val: &str) -> DynResult<usize> {
    let parsed = val
        .parse::<usize>()
        .map_err(|_| format!("invalid {flag} '{val}' (expected integer >= 1)"))?;
    if parsed == 0 {
        return Err(format!("{flag} must be >= 1").into());
    }
    Ok(parsed)
}

fn parse_cli_args() -> DynResult<CliArgs> {
    let mut in_dir: Option<PathBuf> = None;
    let mut out_dir: Option<PathBuf> = None;
    let mut threads = DEFAULT_REPACK_THREADS;

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if let Some(val) = arg.strip_prefix("--in-dir=") {
            in_dir = Some(PathBuf::from(val));
        } else if arg == "--in-dir" {
            let val = args.next().ok_or("--in-dir requires a path")?;
            in_dir = Some(PathBuf::from(val));
        } else if let Some(val) = arg.strip_prefix("--out-dir=") {
            out_dir = Some(PathBuf::from(val));
        } else if arg == "--out-dir" {
            let val = args.next().ok_or("--out-dir requires a path")?;
            out_dir = Some(PathBuf::from(val));
        } else if let Some(val) = arg.strip_prefix("--threads=") {
            threads = parse_positive_threads("--threads", val)?;
        } else if arg == "--threads" {
            let val = args.next().ok_or("--threads requires an integer")?;
            threads = parse_positive_threads("--threads", &val)?;
        } else {
            return Err(format!(
                "unknown argument '{arg}' (usage: statam_repack --in-dir <path> --out-dir <path> [--threads <n>])"
            )
            .into());
        }
    }

    let in_dir = in_dir.ok_or("missing required --in-dir <path>")?;
    let out_dir = out_dir.ok_or("missing required --out-dir <path>")?;
    Ok(CliArgs {
        in_dir,
        out_dir,
        threads,
    })
}

fn collect_statam_files_recursive(
    root: &Path,
    dir: &Path,
    out: &mut Vec<(PathBuf, PathBuf)>,
) -> DynResult<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if entry.file_type()?.is_dir() {
            collect_statam_files_recursive(root, &path, out)?;
        } else if path.extension().and_then(|s| s.to_str()) == Some("statam") {
            let rel = path.strip_prefix(root)?.to_path_buf();
            out.push((rel, path));
        }
    }
    Ok(())
}

fn derive_write_options(meta: &StatamFileMeta, threads: usize) -> WriteOptions {
    let profile = if (meta.postscript.flags & FLAG_L1_COMPACT) != 0 {
        WriteProfile::L1Compact
    } else {
        WriteProfile::L0Fast
    };
    let fields = meta.schema().fields();
    let mut opts = WriteOptions::for_table(meta.schema_meta.table_kind, profile);
    opts.sort_cols = meta.schema_meta.sort_cols.clone();
    opts.payload_cols = fields
        .iter()
        .enumerate()
        .filter(|&(i, f)| {
            matches!(f.data_type, DataType::Utf8 | DataType::Binary)
                && meta.col_dir[i].locality_group == LocalityGroup::ExternalPayload
        })
        .map(|(_, f)| f.name.clone())
        .collect();

    let mut bloom_cols = Vec::new();
    let mut hot_bloom: Option<String> = None;
    let mut trigram_cols = Vec::new();
    for (i, f) in fields.iter().enumerate() {
        let cd = &meta.col_dir[i];
        if cd.bloom_len > 0 {
            bloom_cols.push(f.name.clone());
            if (cd.col_flags & COL_FLAG_BLOOM_IN_HOT_TAIL) != 0
                && (f.name == "trace_id" || hot_bloom.is_none())
            {
                hot_bloom = Some(f.name.clone());
            }
        }
        if (cd.col_flags & COL_FLAG_HAS_TRIGRAM_INDEX) != 0 {
            trigram_cols.push(f.name.clone());
        }
    }
    if hot_bloom.is_none() && bloom_cols.iter().any(|n| n == "trace_id") {
        hot_bloom = Some("trace_id".to_owned());
    }
    opts.bloom_cols = bloom_cols;
    opts.hot_bloom_col = hot_bloom;
    opts.narrow_trigram_cols = trigram_cols;
    opts.write_threads = threads.max(1);
    opts
}

struct LegacyL0P1 {
    frames: Vec<Vec<u8>>,
    chunks: Vec<ChunkLoc>,
}

impl LegacyL0P1 {
    fn parse(buf: &[u8]) -> Result<Self, StatamError> {
        if buf.len() < 12 || &buf[0..4] != b"L0P1" {
            return Err(StatamError::Corrupt {
                reason: "invalid L0P1 header",
            });
        }
        let frame_count = u32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]) as usize;
        let chunk_count = u32::from_le_bytes([buf[8], buf[9], buf[10], buf[11]]) as usize;
        let frames_bytes = frame_count * 16;
        let chunks_bytes = chunk_count * CHUNK_LOC_LEN;
        let data_start = 12 + frames_bytes + chunks_bytes;
        if data_start > buf.len() {
            return Err(StatamError::Corrupt {
                reason: "truncated L0P1 directory",
            });
        }
        let mut frames = Vec::with_capacity(frame_count);
        for fid in 0..frame_count {
            let p = 12 + fid * 16;
            let rel_off = u64::from_le_bytes([
                buf[p],
                buf[p + 1],
                buf[p + 2],
                buf[p + 3],
                buf[p + 4],
                buf[p + 5],
                buf[p + 6],
                buf[p + 7],
            ]) as usize;
            let stored_len =
                u32::from_le_bytes([buf[p + 8], buf[p + 9], buf[p + 10], buf[p + 11]]) as usize;
            let raw_len =
                u32::from_le_bytes([buf[p + 12], buf[p + 13], buf[p + 14], buf[p + 15]]) as usize;
            if rel_off < data_start {
                return Err(StatamError::Corrupt {
                    reason: "L0P1 frame offset overlaps directory",
                });
            }
            let end = rel_off.checked_add(stored_len).ok_or(StatamError::Corrupt {
                reason: "L0P1 frame offset overflow",
            })?;
            let frame_slice = buf.get(rel_off..end).ok_or(StatamError::Corrupt {
                reason: "L0P1 frame slice out of bounds",
            })?;
            let (_, _, decompressed) = read_framed_pack_frame(frame_slice, MAX_FRAME_RAW_BYTES)?;
            if decompressed.len() != raw_len {
                return Err(StatamError::Corrupt {
                    reason: "L0P1 frame raw_len mismatch",
                });
            }
            frames.push(decompressed);
        }

        let mut chunks = Vec::with_capacity(chunk_count);
        for cid in 0..chunk_count {
            let p = 12 + frames_bytes + cid * CHUNK_LOC_LEN;
            chunks.push(ChunkLoc::decode(&buf[p..p + CHUNK_LOC_LEN])?);
        }
        Ok(Self { frames, chunks })
    }

    fn read_chunk(&self, cid: u32) -> Result<&[u8], StatamError> {
        let loc = self.chunks.get(cid as usize).ok_or(StatamError::Corrupt {
            reason: "L0P1 chunk_id out of bounds",
        })?;
        let frame = self
            .frames
            .get(loc.frame_id as usize)
            .ok_or(StatamError::Corrupt {
                reason: "L0P1 frame_id out of bounds",
            })?;
        let s = loc.offset_in_frame as usize;
        let e = s + loc.raw_len as usize;
        frame.get(s..e).ok_or(StatamError::Corrupt {
            reason: "L0P1 chunk slice out of frame bounds",
        })
    }
}

fn rebuild_payload_column(
    dt: &DataType,
    rows: &[PayloadRefRow],
    l0p1: Option<&LegacyL0P1>,
) -> DynResult<Column> {
    let mut nulls = Bitmap::new_ones(rows.len());
    let mut offsets: Vec<u32> = Vec::with_capacity(rows.len() + 1);
    offsets.push(0);
    let mut data = Vec::new();
    let mut any_null = false;

    for (idx, row) in rows.iter().enumerate() {
        match row {
            PayloadRefRow::Null => {
                any_null = true;
                let _ = nulls.set(idx, false);
                offsets.push(u32::try_from(data.len())?);
            }
            PayloadRefRow::Inline(bytes) => {
                data.extend_from_slice(bytes);
                offsets.push(u32::try_from(data.len())?);
            }
            PayloadRefRow::Chunks(refs) => {
                let l0 = l0p1.ok_or("missing L0P1 region for L0_LOCAL_PACK_IDX chunk ref")?;
                for &(pidx, cid) in refs {
                    if pidx != L0_LOCAL_PACK_IDX {
                        return Err(format!(
                            "unexpected external pack_idx {pidx} in L0 payload column"
                        )
                        .into());
                    }
                    data.extend_from_slice(l0.read_chunk(cid)?);
                }
                offsets.push(u32::try_from(data.len())?);
            }
        }
    }

    let flat_data = match dt {
        DataType::Utf8 => FlatData::Utf8(Utf8Data::try_new(offsets, data)?),
        DataType::Binary => FlatData::Binary(BinaryData::try_new(offsets, data)?),
        other => return Err(format!("unsupported ExternalPayload data type: {other:?}").into()),
    };
    let null_bm = any_null.then_some(nulls);
    Ok(Column::Flat(FlatColumn::try_new(flat_data, null_bm)?))
}

fn repack_one_file(
    rel_path: &Path,
    in_path: &Path,
    out_path: &Path,
    threads: usize,
) -> DynResult<()> {
    let t0 = Instant::now();
    let old_bytes = fs::metadata(in_path)?.len();
    if let Some(parent) = out_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp_path = out_path.with_extension("statam.tmp");

    let file_reader: Arc<dyn RangeReader> = Arc::new(FileReader::open(in_path)?);
    let statam = StatamReader::open(Arc::clone(&file_reader), None)?;
    let meta = statam.meta();
    let is_l1 = (meta.postscript.flags & FLAG_L1_COMPACT) != 0
        && meta.rg_dir.iter().all(|rg| rg.l0_payload_len == 0);

    let write_stats = if is_l1 {
        let out_file = BufWriter::new(File::create(&tmp_path)?);
        let stats = repack_l1_statam_preserving_packs(Arc::clone(&file_reader), out_file, threads)?;
        stats
    } else {
        let mut has_l0p1 = false;
        for rg in &meta.rg_dir {
            if rg.l0_payload_len >= 4 {
                let magic =
                    file_reader.read_range(rg.l0_payload_offset..rg.l0_payload_offset + 4)?;
                if &magic[..] == b"L0P1" {
                    has_l0p1 = true;
                    break;
                }
            }
        }

        let write_opts = derive_write_options(meta, threads);
        let schema = Arc::clone(meta.schema());
        let out_file = BufWriter::new(File::create(&tmp_path)?);
        let mut writer = StatamWriter::new(out_file, Arc::clone(&schema), write_opts, None)?;

        if has_l0p1 {
            for rg_idx in 0..meta.num_row_groups() {
                let rg = &meta.rg_dir[rg_idx];
                let l0p1 = if rg.l0_payload_len > 0 {
                    let end = rg.l0_payload_offset + u64::from(rg.l0_payload_len);
                    let raw_l0 = file_reader.read_range(rg.l0_payload_offset..end)?;
                    Some(LegacyL0P1::parse(&raw_l0)?)
                } else {
                    None
                };
                let (batch, refs_map): (Batch, HashMap<usize, Vec<PayloadRefRow>>) =
                    extract_rg_non_payload_and_refs(&statam, rg_idx)?;
                let mut cols: Vec<Column> = batch.columns().iter().map(|c| (**c).clone()).collect();
                for (cidx, rows) in refs_map {
                    cols[cidx] = rebuild_payload_column(
                        &schema.fields()[cidx].data_type,
                        &rows,
                        l0p1.as_ref(),
                    )?;
                }
                let full_batch = Batch::try_new_all(Arc::clone(&schema), cols, batch.raw_len())?;
                writer.write_batch(&full_batch)?;
            }
        } else {
            let batches = statam.scan(&ScanRequest {
                read_threads: threads.max(1),
                ..ScanRequest::default()
            })?;
            for batch in batches {
                writer.write_batch(&batch)?;
            }
        }
        let (mut out_w, stats, _) = writer.finish_into_inner()?;
        out_w.flush()?;
        stats
    };

    fs::rename(&tmp_path, out_path)?;
    let new_bytes = fs::metadata(out_path)?.len();
    let total_ms = t0.elapsed().as_secs_f64() * 1000.0;

    let line = serde_json::json!({
        "rel_path": rel_path.to_string_lossy(),
        "old_bytes": old_bytes,
        "new_bytes": new_bytes,
        "new_footer_bytes": write_stats.hot_tail_bytes,
        "total_ms": total_ms,
    });
    println!("{line}");
    Ok(())
}

fn run() -> DynResult<()> {
    let cli = parse_cli_args()?;
    if !cli.in_dir.is_dir() {
        return Err(format!("--in-dir '{}' is not a directory", cli.in_dir.display()).into());
    }

    let mut files = Vec::new();
    collect_statam_files_recursive(&cli.in_dir, &cli.in_dir, &mut files)?;
    files.sort_by(|a, b| a.0.cmp(&b.0));

    for (rel_path, in_path) in &files {
        let out_path = cli.out_dir.join(rel_path);
        repack_one_file(rel_path, in_path, &out_path, cli.threads)?;
    }
    Ok(())
}

fn main() -> ExitCode {
    if let Err(err) = run() {
        eprintln!("statam_repack failed: {err}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
