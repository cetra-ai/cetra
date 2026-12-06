//! Offline `.stpk` chunk-pack repacker (`TS02` or `TS03` -> `TS03` + `PI01`/`PB02`).
//!
//! Reads `STATAM_PACK_POSTING_MODE` via `PackWriteOptions::default()`, walks `--in-dir`
//! recursively for `*.stpk`, preserves `pack_id`, `chunk_count`, `0..chunk_count` chunk IDs,
//! `EdgeTable` boundary markers, `ChunkHashTable`, and bypass/unindexed frames, and writes
//! repacked `.stpk` files atomically to `--out-dir` with one JSON stats line per pack on stdout.

#![allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::too_many_lines
)]

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{BufWriter, Seek, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use cetra_format::format::{
    PACK_FLAG_HAS_TRIGRAM, PACK_HEADER_LEN, PACK_POSTSCRIPT_LEN, PACK_POSTSCRIPT_MAGIC, PackHeader,
    PackPostscript,
};
use cetra_format::payload::pack::FlatEdgeTable;
use cetra_format::{
    ChunkPackBuilder, ChunkPackReader, FileReader, FormatError, PackPostingGranularity,
    PackWriteOptions, RangeReader,
};

type DynResult<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const DEFAULT_REPACK_THREADS: usize = 8;
const NON_CONTIGUOUS_BATCH_CHUNK_BYTES: usize = 64 * 1024 * 1024;
const NON_CONTIGUOUS_BATCH_FRAME_BYTES: usize = 128 * 1024 * 1024;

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
                "unknown argument '{arg}' (usage: stpk_repack --in-dir <path> --out-dir <path> [--threads <n>])"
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

#[inline]
fn read_u16_le(buf: &[u8], off: usize) -> Result<u16, FormatError> {
    let slice = buf.get(off..off + 2).ok_or(FormatError::Corrupt {
        reason: "truncated u16 in pack postscript",
    })?;
    let arr: [u8; 2] = slice.try_into().map_err(|_| FormatError::Corrupt {
        reason: "invalid u16 slice in pack postscript",
    })?;
    Ok(u16::from_le_bytes(arr))
}

#[inline]
fn read_u32_le(buf: &[u8], off: usize) -> Result<u32, FormatError> {
    let slice = buf.get(off..off + 4).ok_or(FormatError::Corrupt {
        reason: "truncated u32 in pack postscript",
    })?;
    let arr: [u8; 4] = slice.try_into().map_err(|_| FormatError::Corrupt {
        reason: "invalid u32 slice in pack postscript",
    })?;
    Ok(u32::from_le_bytes(arr))
}

#[inline]
fn read_u64_le(buf: &[u8], off: usize) -> Result<u64, FormatError> {
    let slice = buf.get(off..off + 8).ok_or(FormatError::Corrupt {
        reason: "truncated u64 in pack postscript",
    })?;
    let arr: [u8; 8] = slice.try_into().map_err(|_| FormatError::Corrupt {
        reason: "invalid u64 slice in pack postscript",
    })?;
    Ok(u64::from_le_bytes(arr))
}

/// Bench-only [`RangeReader`] adapter that masks legacy `TS02` trigram metadata in `PackHeader`
/// `[0..48]` and `PackPostscript` `[file_len - 112..file_len]` so `ChunkPackReader` opens `TS02`
/// packs cleanly without keeping `TS02` compatibility inside `cetra-statam`.
struct Ts02MaskedReader {
    inner: Arc<dyn RangeReader>,
    file_len: u64,
    ps_off: u64,
    patched_hdr: [u8; PACK_HEADER_LEN],
    patched_ps: [u8; PACK_POSTSCRIPT_LEN],
}

impl Ts02MaskedReader {
    fn new(
        inner: Arc<dyn RangeReader>,
        raw_hdr: &[u8],
        raw_ps: &[u8],
    ) -> Result<Self, FormatError> {
        let file_len = inner.file_len();
        let min_len = (PACK_HEADER_LEN + PACK_POSTSCRIPT_LEN) as u64;
        if file_len < min_len {
            return Err(FormatError::Corrupt {
                reason: "TS02 pack file smaller than header + postscript",
            });
        }
        if raw_hdr.len() != PACK_HEADER_LEN || raw_ps.len() != PACK_POSTSCRIPT_LEN {
            return Err(FormatError::Corrupt {
                reason: "invalid TS02 header or postscript slice length",
            });
        }
        if raw_ps[108..112] != PACK_POSTSCRIPT_MAGIC {
            return Err(FormatError::Corrupt {
                reason: "invalid TS02 pack postscript magic",
            });
        }

        let mut hdr = PackHeader::decode(raw_hdr)?;
        hdr.flags &= !PACK_FLAG_HAS_TRIGRAM;
        let patched_hdr = hdr.encode();

        let mut pack_id = [0u8; 16];
        pack_id.copy_from_slice(&raw_ps[16..32]);
        let raw_flags = read_u16_le(raw_ps, 10)?;
        let patched_ps_struct = PackPostscript {
            toc_stored_len: read_u32_le(raw_ps, 0)?,
            toc_raw_len: read_u32_le(raw_ps, 4)?,
            format_version: read_u16_le(raw_ps, 8)?,
            flags: raw_flags & !PACK_FLAG_HAS_TRIGRAM,
            required_features: read_u32_le(raw_ps, 12)?,
            pack_id,
            frame_count: read_u32_le(raw_ps, 32)?,
            chunk_count: read_u32_le(raw_ps, 36)?,
            hash_table_off: read_u64_le(raw_ps, 40)?,
            trigram_off: 0,
            trigram_len: 0,
            edge_table_len: read_u32_le(raw_ps, 60)?,
            edge_table_off: read_u64_le(raw_ps, 64)?,
            dict_off: read_u64_le(raw_ps, 72)?,
            dict_len: read_u32_le(raw_ps, 80)?,
            enc_envelope_offset: read_u64_le(raw_ps, 84)?,
            enc_envelope_len: read_u32_le(raw_ps, 92)?,
            posting_len: 0,
            toc_crc32c: read_u32_le(raw_ps, 100)?,
        };
        let patched_ps = patched_ps_struct.encode();

        Ok(Self {
            inner,
            file_len,
            ps_off: file_len - PACK_POSTSCRIPT_LEN as u64,
            patched_hdr,
            patched_ps,
        })
    }
}

impl RangeReader for Ts02MaskedReader {
    fn file_len(&self) -> u64 {
        self.file_len
    }

    fn is_remote(&self) -> bool {
        self.inner.is_remote()
    }

    fn supports_parallel_local_reads(&self) -> bool {
        self.inner.supports_parallel_local_reads()
    }

    fn read_range(&self, range: Range<u64>) -> Result<Bytes, FormatError> {
        let bytes = self.inner.read_range(range.clone())?;
        if range.is_empty() {
            return Ok(bytes);
        }

        let hdr_end = PACK_HEADER_LEN as u64;
        let overlaps_hdr = range.start < hdr_end;
        let overlaps_ps = range.end > self.ps_off;
        if !overlaps_hdr && !overlaps_ps {
            return Ok(bytes);
        }

        let expected_len =
            usize::try_from(range.end - range.start).map_err(|_| FormatError::BoundsExceeded {
                reason: "masked read range exceeds usize",
            })?;
        if bytes.len() != expected_len {
            return Err(FormatError::Corrupt {
                reason: "short read in Ts02MaskedReader",
            });
        }

        let mut buf = bytes.to_vec();
        if overlaps_hdr {
            let ov_start = range.start;
            let ov_end = range.end.min(hdr_end);
            let dst_s = (ov_start - range.start) as usize;
            let dst_e = (ov_end - range.start) as usize;
            let src_s = ov_start as usize;
            let src_e = ov_end as usize;
            buf[dst_s..dst_e].copy_from_slice(&self.patched_hdr[src_s..src_e]);
        }
        if overlaps_ps {
            let ov_start = range.start.max(self.ps_off);
            let ov_end = range.end.min(self.file_len);
            if ov_start < ov_end {
                let dst_s = (ov_start - range.start) as usize;
                let dst_e = (ov_end - range.start) as usize;
                let src_s = (ov_start - self.ps_off) as usize;
                let src_e = (ov_end - self.ps_off) as usize;
                buf[dst_s..dst_e].copy_from_slice(&self.patched_ps[src_s..src_e]);
            }
        }
        Ok(Bytes::from(buf))
    }
}

fn collect_stpk_files_recursive(
    root: &Path,
    dir: &Path,
    out: &mut Vec<(PathBuf, PathBuf)>,
) -> DynResult<()> {
    for entry_res in fs::read_dir(dir)? {
        let entry = entry_res?;
        let path = entry.path();
        if path.is_dir() {
            collect_stpk_files_recursive(root, &path, out)?;
        } else if path.is_file()
            && matches!(
                path.extension().and_then(|e| e.to_str()),
                Some("stpk" | "ctpk")
            )
        {
            let rel_path = path.strip_prefix(root)?.to_path_buf();
            out.push((rel_path, path));
        }
    }
    Ok(())
}

fn replay_chunk<W: Write + Seek>(
    builder: &mut ChunkPackBuilder<W>,
    cid: u32,
    fid: u32,
    chunk_bytes: &[u8],
    unindexed: &HashSet<u32>,
    edge_table: Option<&FlatEdgeTable>,
) -> DynResult<()> {
    let has_head = edge_table.is_some_and(|et| !et.head(cid).is_empty());
    let has_tail = edge_table.is_some_and(|et| !et.tail(cid).is_empty());
    let is_boundary = has_head || has_tail;
    let new_cid = if unindexed.contains(&fid) {
        builder.append_raw_bypass_with_edge(chunk_bytes, is_boundary)?
    } else {
        builder.append_indexed_chunk_no_dedup(chunk_bytes)?
    };
    if new_cid != cid {
        return Err(
            format!("chunk_id mismatch during repack: expected {cid}, got {new_cid}").into(),
        );
    }
    if is_boundary {
        builder.mark_boundary_chunk_edges(new_cid, has_head, has_tail);
    }
    Ok(())
}

fn repack_one_file(
    rel_path: &Path,
    in_path: &Path,
    out_path: &Path,
    threads: usize,
    mode_label: &str,
) -> DynResult<()> {
    let total_t0 = Instant::now();
    let mut decode_dur = Duration::ZERO;
    let mut encode_dur = Duration::ZERO;

    let old_bytes = fs::metadata(in_path)?.len();
    if old_bytes < (PACK_HEADER_LEN + PACK_POSTSCRIPT_LEN) as u64 {
        return Err(format!(
            "{}: file length {old_bytes} smaller than header + postscript",
            rel_path.display()
        )
        .into());
    }

    let t_open = Instant::now();
    let file_reader = Arc::new(FileReader::open(in_path)?);
    let raw_hdr = file_reader.read_range(0..PACK_HEADER_LEN as u64)?;
    let raw_ps = file_reader.read_range(old_bytes - PACK_POSTSCRIPT_LEN as u64..old_bytes)?;
    if raw_ps.len() != PACK_POSTSCRIPT_LEN || raw_ps[108..112] != PACK_POSTSCRIPT_MAGIC {
        return Err(format!("{}: invalid pack postscript magic", rel_path.display()).into());
    }
    let raw_tri_len = read_u32_le(&raw_ps, 56)?;
    let raw_post_len = read_u32_le(&raw_ps, 96)?;

    let (reader, enable_trigram_skip, unindexed): (ChunkPackReader, bool, HashSet<u32>) =
        if raw_tri_len > 0 && raw_post_len == 0 {
            let masked = Arc::new(Ts02MaskedReader::new(file_reader, &raw_hdr, &raw_ps)?);
            (ChunkPackReader::open(masked)?, true, HashSet::new())
        } else if raw_tri_len == 0 && raw_post_len == 0 {
            (ChunkPackReader::open(file_reader)?, false, HashSet::new())
        } else {
            let reader = ChunkPackReader::open(file_reader)?;
            let unindexed: HashSet<u32> = reader.unindexed_frame_ids()?.into_iter().collect();
            (reader, true, unindexed)
        };

    let old_ps = *reader.postscript();
    let edge_table = if old_ps.edge_table_len > 0 {
        Some(reader.read_edge_table_flat()?)
    } else {
        None
    };
    decode_dur += t_open.elapsed();

    if let Some(parent) = out_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut tmp_os = out_path.as_os_str().to_os_string();
    tmp_os.push(".tmp");
    let tmp_path = PathBuf::from(tmp_os);

    let mut opts = PackWriteOptions::default();
    opts.emit_hash_table = old_ps.hash_table_off != 0;
    opts.write_threads = threads;
    opts.enable_trigram_skip = enable_trigram_skip;

    let writer = BufWriter::new(File::create(&tmp_path)?);
    let mut builder = ChunkPackBuilder::new_streaming(old_ps.pack_id, opts, writer)?;
    builder.enable_boundary_tracking();

    if reader.toc().frames_contiguous() {
        for (fid, entry) in reader.toc().frames.iter().enumerate() {
            let fid_u32 = u32::try_from(fid).map_err(|_| FormatError::BoundsExceeded {
                reason: "frame_id overflows u32",
            })?;
            let t_dec = Instant::now();
            let frame_raw = reader.read_frame_decompressed(fid_u32)?;
            decode_dur += t_dec.elapsed();

            let t_enc = Instant::now();
            for local_idx in 0..entry.chunk_count {
                let cid = entry.first_chunk_id.checked_add(local_idx).ok_or(
                    FormatError::BoundsExceeded {
                        reason: "chunk_id overflows u32",
                    },
                )?;
                let loc = reader
                    .toc()
                    .chunks
                    .get(cid as usize)
                    .ok_or(FormatError::Corrupt {
                        reason: "contiguous frame chunk_id out of bounds",
                    })?;
                let start = loc.offset_in_frame as usize;
                let end =
                    start
                        .checked_add(loc.raw_len as usize)
                        .ok_or(FormatError::BoundsExceeded {
                            reason: "chunk end offset overflows usize",
                        })?;
                let chunk_bytes = frame_raw.get(start..end).ok_or(FormatError::Corrupt {
                    reason: "chunk slice out of decoded frame bounds",
                })?;
                replay_chunk(
                    &mut builder,
                    cid,
                    fid_u32,
                    chunk_bytes,
                    &unindexed,
                    edge_table.as_deref(),
                )?;
            }
            encode_dur += t_enc.elapsed();
        }
    } else {
        let total_chunks = reader.toc().chunks.len();
        let mut start_cid = 0usize;
        while start_cid < total_chunks {
            let mut batch_cids = Vec::new();
            let mut cum_chunk_bytes = 0usize;
            let mut cum_frame_bytes = 0usize;
            let mut seen_frames = HashSet::new();
            while start_cid < total_chunks {
                let cid = u32::try_from(start_cid).map_err(|_| FormatError::BoundsExceeded {
                    reason: "chunk_id overflows u32",
                })?;
                let loc = reader.toc().chunks[start_cid];
                let chunk_bytes = loc.raw_len as usize;
                let frame_extra = if seen_frames.contains(&loc.frame_id) {
                    0usize
                } else {
                    reader
                        .toc()
                        .frames
                        .get(loc.frame_id as usize)
                        .ok_or(FormatError::Corrupt {
                            reason: "chunk frame_id out of bounds",
                        })?
                        .raw_len as usize
                };
                if !batch_cids.is_empty()
                    && (cum_chunk_bytes.saturating_add(chunk_bytes)
                        > NON_CONTIGUOUS_BATCH_CHUNK_BYTES
                        || cum_frame_bytes.saturating_add(frame_extra)
                            > NON_CONTIGUOUS_BATCH_FRAME_BYTES)
                {
                    break;
                }
                seen_frames.insert(loc.frame_id);
                cum_chunk_bytes = cum_chunk_bytes.saturating_add(chunk_bytes);
                cum_frame_bytes = cum_frame_bytes.saturating_add(frame_extra);
                batch_cids.push(cid);
                start_cid += 1;
            }

            let t_dec = Instant::now();
            let decoded = reader.read_chunks(&batch_cids)?;
            decode_dur += t_dec.elapsed();

            let t_enc = Instant::now();
            for &cid in &batch_cids {
                let chunk_bytes = decoded.get(&cid).ok_or_else(|| {
                    format!("missing decoded chunk {cid} in non-contiguous repack batch")
                })?;
                let fid = reader.toc().chunks[cid as usize].frame_id;
                replay_chunk(
                    &mut builder,
                    cid,
                    fid,
                    chunk_bytes,
                    &unindexed,
                    edge_table.as_deref(),
                )?;
            }
            encode_dur += t_enc.elapsed();
        }
    }

    let t_fin = Instant::now();
    let (mut writer, _stats) = builder.finish_into_inner()?;
    writer.flush()?;
    drop(writer);
    encode_dur += t_fin.elapsed();

    fs::rename(&tmp_path, out_path)?;

    let new_bytes = fs::metadata(out_path)?.len();
    let new_reader = ChunkPackReader::open(Arc::new(FileReader::open(out_path)?))?;
    let new_ps = new_reader.postscript();
    if new_ps.pack_id != old_ps.pack_id || new_ps.chunk_count != old_ps.chunk_count {
        return Err(format!(
            "repack verification failed for {}: pack_id or chunk_count mismatch",
            rel_path.display()
        )
        .into());
    }

    let total_ms = total_t0.elapsed().as_secs_f64() * 1000.0;
    let line = serde_json::json!({
        "rel_path": rel_path.to_string_lossy(),
        "mode": mode_label,
        "old_bytes": old_bytes,
        "new_bytes": new_bytes,
        "new_toc_bytes": new_ps.toc_stored_len,
        "trigram_bytes": new_ps.trigram_len,
        "posting_bytes": new_ps.posting_len,
        "frames": new_ps.frame_count,
        "chunks": new_ps.chunk_count,
        "decode_ms": decode_dur.as_secs_f64() * 1000.0,
        "encode_ms": encode_dur.as_secs_f64() * 1000.0,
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
    collect_stpk_files_recursive(&cli.in_dir, &cli.in_dir, &mut files)?;
    files.sort_by(|a, b| a.0.cmp(&b.0));

    let mode_label = PackPostingGranularity::env_mode_label();
    for (rel_path, in_path) in &files {
        let out_path = cli.out_dir.join(rel_path);
        repack_one_file(rel_path, in_path, &out_path, cli.threads, mode_label)?;
    }
    Ok(())
}

fn main() -> ExitCode {
    if let Err(err) = run() {
        eprintln!("stpk_repack failed: {err}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
