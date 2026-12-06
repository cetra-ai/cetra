//! Offline `.statam` repacker for B1/B2 benchmark datasets.
//!
//! Recursively walks `--in-dir` for `*.statam` files and writes repacked files atomically
//! to `--out-dir`:
//! - L1 files (`l0_payload_len == 0` for all Row Groups) use
//!   `repack_l1_statam_preserving_packs`, preserving `.stpk` `pack_ids` and chunk refs verbatim.
//! - Legacy `L0P1` L0 files decompress `PF` frames via `read_framed_pack_frame`, reconstruct
//!   full `Batch`es, and write `L0P2` via `StatamWriter::write_batch`.
//! - Current `L0P2` L0 files read via `StatamReader::scan` and write via `StatamWriter::write_batch`.

#![allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::too_many_lines
)]

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::BufWriter;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Instant;

use cetra_format::format::{
    COL_FLAG_BLOOM_IN_HOT_TAIL, COL_FLAG_HAS_TRIGRAM_INDEX, ChunkLoc, FLAG_L1_COMPACT,
    LocalityGroup, MAX_FRAME_RAW_BYTES, PACK_FRAME_HEADER_LEN, POSTSCRIPT_LEN,
    read_framed_pack_frame,
};
use cetra_format::{
    BinaryBuffer, Bitmap, CetraFileMeta, CetraReader, CetraWriter, DecodedBatch, DecodedColumn,
    DecodedFlat, DecodedFlatColumn, FileReader, FormatError, L0_LOCAL_PACK_IDX, PayloadRefRow,
    PhysicalType, RangeReader, ScanRequest, Selection, Utf8Buffer, WriteOptions, WriteProfile,
    WriteStats, extract_rg_non_payload_and_refs, repack_l1_cetra_preserving_packs,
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
    for entry_res in fs::read_dir(dir)? {
        let entry = entry_res?;
        let path = entry.path();
        if path.is_dir() {
            collect_statam_files_recursive(root, &path, out)?;
        } else if path.is_file()
            && matches!(
                path.extension().and_then(|e| e.to_str()),
                Some("statam" | "cetra")
            )
        {
            let rel_path = path.strip_prefix(root)?.to_path_buf();
            out.push((rel_path, path));
        }
    }
    Ok(())
}

fn derive_write_options_from_meta(meta: &CetraFileMeta, threads: usize) -> WriteOptions {
    let profile = if (meta.postscript.flags & FLAG_L1_COMPACT) != 0 {
        WriteProfile::L1Compact
    } else {
        WriteProfile::L0Fast
    };
    let fields = meta.schema().fields();
    let mut opts = WriteOptions::new(profile);
    opts.sort_cols = meta.schema_meta.sort_cols.clone();
    opts.payload_cols = fields
        .iter()
        .enumerate()
        .filter(|&(i, f)| {
            matches!(f.data_type, PhysicalType::Utf8 | PhysicalType::Binary)
                && meta.col_dir[i].locality_group == LocalityGroup::ExternalPayload
        })
        .map(|(_, f)| f.name.clone())
        .collect();
    opts.layout.wide_cols = fields
        .iter()
        .enumerate()
        .filter(|&(i, _)| meta.col_dir[i].locality_group == LocalityGroup::WideRow)
        .map(|(_, f)| f.name.clone())
        .collect();
    opts.layout.auto_promote_wide_utf8 = false;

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

struct LegacyL0Payload {
    chunks: Vec<ChunkLoc>,
    frames: Vec<Vec<u8>>,
}

impl LegacyL0Payload {
    fn parse(buf: &[u8]) -> Result<Self, FormatError> {
        if buf.len() < 12 {
            return Err(FormatError::Corrupt {
                reason: "truncated L0 payload header",
            });
        }
        let magic = &buf[0..4];
        let (hdr_len, bloom_bytes_per_frame) = if magic == b"L0P1" {
            (12usize, 0usize)
        } else if magic == b"L0P2" {
            if buf.len() < 16 {
                return Err(FormatError::Corrupt {
                    reason: "truncated L0P2 payload header",
                });
            }
            let b = u32::from_le_bytes([buf[12], buf[13], buf[14], buf[15]]) as usize;
            (16usize, b)
        } else {
            return Err(FormatError::Corrupt {
                reason: "unknown L0 payload directory magic",
            });
        };

        let frame_count = u32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]) as usize;
        let chunk_count = u32::from_le_bytes([buf[8], buf[9], buf[10], buf[11]]) as usize;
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
                .checked_mul(bloom_bytes_per_frame)
                .ok_or(FormatError::BoundsExceeded {
                    reason: "L0 payload bloom table overflow",
                })?;
        let dir_bytes = hdr_len
            .checked_add(frames_bytes)
            .and_then(|v| v.checked_add(chunks_bytes))
            .and_then(|v| v.checked_add(blooms_bytes))
            .ok_or(FormatError::BoundsExceeded {
                reason: "L0 payload directory size overflow",
            })?;
        if dir_bytes > buf.len() {
            return Err(FormatError::Corrupt {
                reason: "truncated L0 payload directory",
            });
        }

        let mut frame_metas = Vec::with_capacity(frame_count);
        let mut pos = hdr_len;
        for _ in 0..frame_count {
            let rel_off = u64::from_le_bytes([
                buf[pos],
                buf[pos + 1],
                buf[pos + 2],
                buf[pos + 3],
                buf[pos + 4],
                buf[pos + 5],
                buf[pos + 6],
                buf[pos + 7],
            ]);
            let stored_len =
                u32::from_le_bytes([buf[pos + 8], buf[pos + 9], buf[pos + 10], buf[pos + 11]]);
            let raw_len =
                u32::from_le_bytes([buf[pos + 12], buf[pos + 13], buf[pos + 14], buf[pos + 15]]);
            frame_metas.push((rel_off, stored_len, raw_len));
            pos += 16;
        }

        let mut chunks = Vec::with_capacity(chunk_count);
        for _ in 0..chunk_count {
            chunks.push(ChunkLoc::decode(&buf[pos..pos + 12])?);
            pos += 12;
        }

        let mut frames = Vec::with_capacity(frame_count);
        for (rel_off, stored_len, raw_len) in frame_metas {
            let start = usize::try_from(rel_off).map_err(|_| FormatError::BoundsExceeded {
                reason: "L0 frame offset overflow",
            })?;
            let total = PACK_FRAME_HEADER_LEN
                .checked_add(stored_len as usize)
                .ok_or(FormatError::BoundsExceeded {
                    reason: "L0 frame size overflow",
                })?;
            let end = start
                .checked_add(total)
                .ok_or(FormatError::BoundsExceeded {
                    reason: "L0 frame end overflow",
                })?;
            let slice = buf.get(start..end).ok_or(FormatError::Corrupt {
                reason: "L0 frame out of bounds",
            })?;
            let (_codec, _flags, decoded) = read_framed_pack_frame(slice, MAX_FRAME_RAW_BYTES)?;
            if decoded.len() != raw_len as usize {
                return Err(FormatError::Corrupt {
                    reason: "L0 frame decompressed raw_len mismatch",
                });
            }
            frames.push(decoded);
        }

        Ok(Self { chunks, frames })
    }

    fn chunk_slice(&self, cid: u32) -> Result<&[u8], FormatError> {
        let loc = self.chunks.get(cid as usize).ok_or(FormatError::Corrupt {
            reason: "L0 chunk_id out of bounds",
        })?;
        let frame = self
            .frames
            .get(loc.frame_id as usize)
            .ok_or(FormatError::Corrupt {
                reason: "L0 frame_id out of bounds",
            })?;
        let start = loc.offset_in_frame as usize;
        let end = start
            .checked_add(loc.raw_len as usize)
            .ok_or(FormatError::BoundsExceeded {
                reason: "L0 chunk slice overflow",
            })?;
        frame.get(start..end).ok_or(FormatError::Corrupt {
            reason: "L0 chunk slice out of frame bounds",
        })
    }
}

fn materialize_legacy_l0_batch(
    batch: &DecodedBatch,
    refs_map: &HashMap<usize, Vec<PayloadRefRow>>,
    l0: Option<&LegacyL0Payload>,
) -> DynResult<DecodedBatch> {
    let schema = batch.schema();
    let row_count = batch.raw_len();
    let mut cols = Vec::with_capacity(schema.len());

    for (cidx, field) in schema.fields().iter().enumerate() {
        let Some(rows) = refs_map.get(&cidx) else {
            cols.push(Arc::clone(&batch.columns()[cidx]));
            continue;
        };
        if rows.len() != row_count {
            return Err(format!(
                "column {} row count {} != batch row count {row_count}",
                field.name,
                rows.len()
            )
            .into());
        }

        let mut offsets = Vec::with_capacity(row_count + 1);
        offsets.push(0u32);
        let mut bytes = Vec::new();
        let mut nulls: Option<Bitmap> = None;

        for (r, row) in rows.iter().enumerate() {
            match row {
                PayloadRefRow::Null => {
                    let bm = nulls.get_or_insert_with(|| Bitmap::new_ones(row_count));
                    let _ = bm.set(r, false);
                }
                PayloadRefRow::Inline(b) => {
                    bytes.extend_from_slice(b);
                }
                PayloadRefRow::Chunks(refs) => {
                    for &(pidx, cid) in refs {
                        if pidx != L0_LOCAL_PACK_IDX {
                            return Err(format!(
                                "unexpected external pack_idx {pidx} in L0P1 file"
                            )
                            .into());
                        }
                        let l0_ref =
                            l0.ok_or("missing L0 payload region for L0 chunk reference")?;
                        bytes.extend_from_slice(l0_ref.chunk_slice(cid)?);
                    }
                }
            }
            let next_off = u32::try_from(bytes.len())
                .map_err(|_| "reconstructed L0 column bytes overflow u32 offsets")?;
            offsets.push(next_off);
        }

        let data = match field.data_type {
            PhysicalType::Utf8 => DecodedFlat::Utf8(Utf8Buffer::try_new(offsets, bytes)?),
            PhysicalType::Binary => DecodedFlat::Binary(BinaryBuffer::try_new(offsets, bytes)?),
            _ => {
                return Err(format!(
                    "unsupported ExternalPayload column type {:?}",
                    field.data_type
                )
                .into());
            }
        };
        let flat = DecodedFlatColumn::try_new(data, nulls)?;
        cols.push(Arc::new(DecodedColumn::Flat(flat)));
    }

    Ok(DecodedBatch::try_new_shared(
        Arc::clone(schema),
        cols,
        row_count,
        Selection::All,
    )?)
}

fn repack_one_file(
    rel_path: &Path,
    in_path: &Path,
    out_path: &Path,
    threads: usize,
) -> DynResult<()> {
    let t0 = Instant::now();
    let old_bytes = fs::metadata(in_path)?.len();
    let file_reader = Arc::new(FileReader::open(in_path)?);
    let statam = CetraReader::open(Arc::clone(&file_reader) as Arc<dyn RangeReader>, None)?;
    let meta = statam.meta();
    let old_rows = meta.row_count();

    if let Some(parent) = out_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let file_name = out_path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or("invalid output filename")?;
    let tmp_path = out_path.with_file_name(format!(".{file_name}.repack.tmp"));
    let tmp_file = File::create(&tmp_path)?;

    let is_l1 = meta.rg_dir.iter().all(|rg| rg.l0_payload_len == 0);
    let stats: WriteStats = if is_l1 {
        drop(statam);
        repack_l1_cetra_preserving_packs(file_reader, BufWriter::new(tmp_file), threads)?
    } else {
        let first_l0_rg = meta
            .rg_dir
            .iter()
            .find(|rg| rg.l0_payload_len > 0)
            .ok_or("expected non-empty L0 payload RG")?;
        if first_l0_rg.l0_payload_len < 4 {
            return Err("L0 payload region smaller than 4-byte magic".into());
        }
        let magic = file_reader
            .read_range(first_l0_rg.l0_payload_offset..first_l0_rg.l0_payload_offset + 4)?;
        let write_opts = derive_write_options_from_meta(meta, threads);
        let mut writer = CetraWriter::new(
            BufWriter::new(tmp_file),
            Arc::clone(meta.schema()),
            write_opts,
            None,
        )?;
        if magic.as_ref() == b"L0P2" {
            let batches = statam.scan(&ScanRequest {
                read_threads: threads,
                ..ScanRequest::default()
            })?;
            for batch in &batches {
                writer.write_batch(batch)?;
            }
        } else if magic.as_ref() == b"L0P1" {
            for rg_idx in 0..meta.num_row_groups() {
                let rg = &meta.rg_dir[rg_idx];
                if rg.row_count == 0 {
                    continue;
                }
                let (non_payload_batch, refs_map) =
                    extract_rg_non_payload_and_refs(&statam, rg_idx)?;
                let l0 = if rg.l0_payload_len > 0 {
                    let end = rg.l0_payload_offset + u64::from(rg.l0_payload_len);
                    let bytes = file_reader.read_range(rg.l0_payload_offset..end)?;
                    Some(LegacyL0Payload::parse(&bytes)?)
                } else {
                    None
                };
                let full_batch =
                    materialize_legacy_l0_batch(&non_payload_batch, &refs_map, l0.as_ref())?;
                writer.write_batch(&full_batch)?;
            }
        } else {
            return Err(format!(
                "{}: unsupported L0 payload magic {:?}",
                rel_path.display(),
                magic.as_ref()
            )
            .into());
        }
        writer.finish()?
    };

    if stats.row_count != old_rows {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!(
            "{}: repacked row count {} != original {}",
            rel_path.display(),
            stats.row_count,
            old_rows
        )
        .into());
    }

    fs::rename(&tmp_path, out_path)?;
    let new_bytes = fs::metadata(out_path)?.len();
    let new_footer_bytes = u64::from(stats.hot_tail_bytes) + POSTSCRIPT_LEN as u64;
    let total_ms = t0.elapsed().as_secs_f64() * 1000.0;

    let line = serde_json::json!({
        "rel_path": rel_path.to_string_lossy(),
        "old_bytes": old_bytes,
        "new_bytes": new_bytes,
        "new_footer_bytes": new_footer_bytes,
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
