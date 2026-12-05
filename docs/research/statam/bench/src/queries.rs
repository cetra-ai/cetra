use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap, HashMap};
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use arrow::array::{
    Array, FixedSizeBinaryArray, Float64Array, Int64Array, MapArray, RecordBatch, StringArray,
    TimestampNanosecondArray,
};
use arrow::datatypes::SchemaRef;
use bytes::Bytes;
use cetra_format::{
    AsyncCetraReader, AsyncPackCache, AsyncPackResolver, AsyncRangeReader, Bitmap, CetraReader,
    CetraWriter, ChunkPackBuilder, ChunkPackReader, CoalesceMode, DecodedBatch, DecodedColumn,
    DecodedFlat, FormatError, IdLookup, InMemoryPackResolver, LayoutHints, MapReadMode,
    PackResolver, PackWriteOptions, Predicate, RangeReader, S3_CACHE_BLOCK_BYTES, ScalarValue,
    ScanRequest, Selection, SimulatedS3Config, SliceReader, SubstringQuery, TimeRange, TopKSpec,
    WriteOptions, WriteProfile, ZonePred, ZoneValue,
};
use parquet::arrow::ProjectionMask;
use parquet::arrow::arrow_reader::{
    ArrowReaderMetadata, ArrowReaderOptions, ParquetRecordBatchReaderBuilder,
};
use parquet::arrow::arrow_writer::ArrowWriter;
use vortex::session::VortexSession;

use crate::lance_bench::{
    open_lance_local_files, run_lance_query, run_lance_query_s3, write_lance_files,
};
use crate::real_s3::{BenchS3Reader, async_reader_mode, run_s3_adaptive, s3_only_mode};
use crate::report::{QueryBenchRow, WriteBenchRow};
use crate::s3_parquet::{
    PqFilter, execute_parquet_scan_async, open_parquet_async_builder,
    prune_parquet_rgs_and_pages_async,
};
use crate::schema::{
    BenchResult, ParquetVariant, ScoreRow, SpanRow, TableKindBench, arrow_scores_schema,
    arrow_spans_schema, parquet_writer_props, scores_to_arrow, scores_to_cetra_batch,
    spans_to_arrow, spans_to_cetra_batch,
};
use crate::strata_bench::{
    open_strata_local, run_strata_query, run_strata_query_s3, write_strata_files,
};
use crate::vortex_bench::{
    open_vortex_local, run_vortex_query, run_vortex_query_s3, write_vortex_files,
};
use crate::workloads::{ABSENT_NEEDLE, DAY_START, HOUR_NS, RARE_NEEDLE};

pub const ALL_FORMATS: [&str; 8] = [
    "pq_default",
    "pq_tuned",
    "pq_cetra",
    "vortex",
    "lance",
    "strata",
    "statam_l0",
    "statam_l1",
];

pub fn parse_enabled_formats() -> BenchResult<Vec<&'static str>> {
    let Ok(raw) = std::env::var("BENCH_FORMATS") else {
        return Ok(ALL_FORMATS.to_vec());
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(ALL_FORMATS.to_vec());
    }
    let requested: Vec<&str> = trimmed
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if requested.is_empty() {
        return Ok(ALL_FORMATS.to_vec());
    }
    for r in &requested {
        if !ALL_FORMATS.contains(r) {
            return Err(format!(
                "unknown format '{r}' in BENCH_FORMATS (expected subset of {:?})",
                ALL_FORMATS
            )
            .into());
        }
    }
    Ok(ALL_FORMATS
        .iter()
        .copied()
        .filter(|f| requested.contains(f))
        .collect())
}

pub const PACK_ID: [u8; 16] = *b"statam_bench_pk1";

#[derive(Clone)]
pub struct SimS3PackResolver {
    pack_id: [u8; 16],
    s3: Arc<BenchS3Reader>,
    opened: Arc<Mutex<Option<Arc<ChunkPackReader>>>>,
}

impl SimS3PackResolver {
    pub fn new(pack_id: [u8; 16], s3: Arc<BenchS3Reader>) -> Self {
        Self {
            pack_id,
            s3,
            opened: Arc::new(Mutex::new(None)),
        }
    }

    pub fn reset_opened(&self) {
        let mut guard = self.opened.lock().unwrap_or_else(|p| p.into_inner());
        *guard = None;
    }

    fn resolve_inner(
        &self,
        pack_id: [u8; 16],
        hint: Option<&cetra_format::ExternalPackHint>,
    ) -> Result<Arc<ChunkPackReader>, FormatError> {
        if pack_id != self.pack_id {
            return Err(FormatError::MissingPack { pack_id });
        }
        let mut guard = self.opened.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(p) = guard.as_ref() {
            return Ok(Arc::clone(p));
        }
        let reader: Arc<dyn RangeReader> = Arc::clone(&self.s3) as Arc<dyn RangeReader>;
        let pack = if let Some(h) = hint
            && self.s3.file_len() == h.file_len
            && let Some(toc) = cetra_format::PackToc::from_external_hint(pack_id, h)?
        {
            Arc::new(ChunkPackReader::open_with_toc(reader, toc)?)
        } else {
            Arc::new(ChunkPackReader::open(reader)?)
        };
        *guard = Some(Arc::clone(&pack));
        Ok(pack)
    }
}

impl PackResolver for SimS3PackResolver {
    fn resolve(&self, pack_id: [u8; 16]) -> Result<Arc<ChunkPackReader>, FormatError> {
        self.resolve_inner(pack_id, None)
    }

    fn resolve_with_hint(
        &self,
        pack_id: [u8; 16],
        hint: Option<&cetra_format::ExternalPackHint>,
    ) -> Result<Arc<ChunkPackReader>, FormatError> {
        self.resolve_inner(pack_id, hint)
    }
}

impl AsyncPackResolver for SimS3PackResolver {
    fn open_pack<'a>(
        &'a self,
        pack_id: [u8; 16],
        _relative_path: &'a str,
    ) -> cetra_format::BoxFuture<'a, Result<Arc<dyn AsyncRangeReader>, FormatError>> {
        let res = if pack_id == self.pack_id {
            Ok(Arc::clone(&self.s3) as Arc<dyn AsyncRangeReader>)
        } else {
            Err(FormatError::MissingPack { pack_id })
        };
        Box::pin(std::future::ready(res))
    }
}

pub struct EncodedWorkload {
    pub name: String,
    pub table: TableKindBench,
    pub pq_default: Vec<Bytes>,
    pub pq_tuned: Vec<Bytes>,
    pub pq_cetra: Vec<Bytes>,
    pub vortex: Vec<Bytes>,
    pub lance: Vec<Bytes>,
    pub strata: Vec<Bytes>,
    pub statam_l0: Vec<Bytes>,
    pub statam_l1: Vec<Bytes>,
    pub statam_l1_pack: Option<Bytes>,
    pub sample_trace_id: [u8; 16],
    pub write_rows: Vec<WriteBenchRow>,
}

fn spans_raw_bytes(slices: &[&[SpanRow]]) -> u64 {
    let mut sum = 0u64;
    for s in slices {
        for r in *s {
            sum += 128
                + r.project_id.len() as u64
                + r.name.len() as u64
                + r.input.as_ref().map_or(0, |x| x.len() as u64)
                + r.output.as_ref().map_or(0, |x| x.len() as u64)
                + r.system_instructions.as_ref().map_or(0, |x| x.len() as u64)
                + r.tool_definitions.as_ref().map_or(0, |x| x.len() as u64);
        }
    }
    sum
}

fn scores_raw_bytes(rows: &[ScoreRow]) -> u64 {
    rows.iter()
        .map(|r| {
            112 + r.project_id.len() as u64
                + r.score_id.len() as u64
                + r.name.len() as u64
                + r.reason.as_ref().map_or(0, |x| x.len() as u64)
        })
        .sum()
}

pub fn write_parquet_files(
    variant: ParquetVariant,
    table: TableKindBench,
    schema: &SchemaRef,
    batches: &[RecordBatch],
) -> BenchResult<(Vec<Bytes>, f64)> {
    let t0 = Instant::now();
    let mut out = Vec::with_capacity(batches.len());
    for b in batches {
        let props = parquet_writer_props(variant, table, schema, b.num_rows())?;
        let mut buf = Vec::new();
        {
            let mut w = ArrowWriter::try_new(&mut buf, Arc::clone(schema), Some(props))?;
            let max_rg_rows = if variant == ParquetVariant::Cetra {
                100_000
            } else {
                usize::MAX
            };
            for off in (0..b.num_rows()).step_by(8_192) {
                let len = 8_192.min(b.num_rows() - off);
                w.write(&b.slice(off, len))?;
                if variant == ParquetVariant::Cetra
                    && (w.in_progress_size() >= 64 << 20 || w.in_progress_rows() >= max_rg_rows)
                {
                    w.flush()?;
                }
            }
            w.close()?;
        }
        out.push(Bytes::from(buf));
    }
    Ok((out, t0.elapsed().as_secs_f64() * 1000.0))
}

fn bench_otel_layout_hints() -> LayoutHints {
    let to_owned_vec =
        |items: &[&str]| -> Vec<String> { items.iter().map(|&s| s.to_owned()).collect() };
    LayoutHints {
        core_col_tiers: vec![
            to_owned_vec(&[
                "status",
                "span_kind",
                "model",
                "name",
                "data_type",
                "value_num",
                "value_str",
            ]),
            to_owned_vec(&["start_time", "created_at"]),
            to_owned_vec(&["trace_id"]),
            to_owned_vec(&["cost_total", "total_tokens"]),
            to_owned_vec(&[
                "span_id",
                "score_id",
                "parent_span_id",
                "user_id",
                "session_id",
                "end_time",
                "ingest_time",
            ]),
            to_owned_vec(&[
                "duration_ns",
                "environment",
                "provider",
                "service_name",
                "release",
            ]),
        ],
        hot_shredded_map_cols: vec!["metadata".to_owned()],
        hot_shredded_after_tier: Some(1),
        wide_cols: to_owned_vec(&[
            "input_preview",
            "output_preview",
            "status_message",
            "request_params",
            "attributes",
            "resource_attributes",
            "metadata",
            "events",
            "links",
            "tags",
            "media_refs",
            "truncated",
            "conventions",
            "reason",
        ]),
        dict_hint_cols: to_owned_vec(&[
            "name",
            "kind",
            "status",
            "status_code",
            "target",
            "model",
            "request_model",
            "response_model",
            "provider",
            "operation",
            "finish_reason",
            "service_name",
            "span_kind",
            "environment",
            "release",
            "session_id",
            "user_id",
            "prompt_name",
            "prompt_version",
            "deployment",
            "framework",
            "sdk_name",
            "data_type",
            "source",
            "cost_source",
            "input_format",
            "output_format",
            "scope_name",
            "scope_version",
        ]),
        l0_dict_exclude_cols: to_owned_vec(&["session_id", "user_id"]),
        high_cardinality_cols: to_owned_vec(&["trace_id", "span_id", "parent_span_id", "score_id"]),
        unique_bloom_cols: to_owned_vec(&["span_id", "score_id"]),
        auto_promote_wide_utf8: false,
    }
}

pub fn bench_write_options(table: TableKindBench, profile: WriteProfile) -> WriteOptions {
    let mut opts = WriteOptions::new(profile);
    opts.layout = bench_otel_layout_hints();
    opts.hot_bloom_col = Some("trace_id".to_owned());
    opts.bloom_cols = match (table, profile) {
        (TableKindBench::Spans, WriteProfile::L0Fast) => vec![
            "trace_id".to_owned(),
            "session_id".to_owned(),
            "user_id".to_owned(),
        ],
        (TableKindBench::Spans, WriteProfile::L1Compact) => vec![
            "trace_id".to_owned(),
            "span_id".to_owned(),
            "session_id".to_owned(),
            "user_id".to_owned(),
        ],
        (TableKindBench::Scores, _) => vec!["trace_id".to_owned(), "score_id".to_owned()],
    };
    opts.payload_cols = match table {
        TableKindBench::Spans => vec![
            "input".to_owned(),
            "output".to_owned(),
            "system_instructions".to_owned(),
            "tool_definitions".to_owned(),
        ],
        TableKindBench::Scores => Vec::new(),
    };
    opts.narrow_trigram_cols = match (table, profile) {
        (TableKindBench::Spans, WriteProfile::L1Compact) => vec![
            "name".to_owned(),
            "input".to_owned(),
            "output".to_owned(),
            "system_instructions".to_owned(),
        ],
        _ => Vec::new(),
    };
    opts
}

pub fn write_statam_files(
    profile: WriteProfile,
    table: TableKindBench,
    batches: &[DecodedBatch],
    use_pack: bool,
    write_threads: usize,
) -> BenchResult<(Vec<Bytes>, Option<Bytes>, f64)> {
    let t0 = Instant::now();
    let sort_cols = match table {
        TableKindBench::Spans => vec![1u16, 6u16], // trace_id, start_time
        TableKindBench::Scores => vec![20u16],     // created_at
    };

    let mut pack_opts = PackWriteOptions::default();
    if write_threads > 1 {
        pack_opts.write_threads = write_threads;
    }
    if use_pack && batches.len() == 1 {
        let b = &batches[0];
        let mut opts = bench_write_options(table, profile);
        opts.sort_cols = sort_cols;
        if write_threads > 1 {
            opts.write_threads = write_threads;
        }
        opts.pack_id = Some(PACK_ID);
        let mut buf = Vec::new();
        let pb = ChunkPackBuilder::new(PACK_ID, pack_opts);
        let mut w = CetraWriter::new_with_owned_pack(
            std::io::Cursor::new(&mut buf),
            Arc::clone(b.schema()),
            opts,
            Some(pb),
        )?;
        w.write_batch(b)?;
        let (_, _, pack_opt) = w.finish_into_inner()?;
        let pack_bytes = pack_opt.map(|(cur, _)| Bytes::from(cur.into_inner()));
        return Ok((
            vec![Bytes::from(buf)],
            pack_bytes,
            t0.elapsed().as_secs_f64() * 1000.0,
        ));
    }
    let mut pb = use_pack.then(|| ChunkPackBuilder::new(PACK_ID, pack_opts));
    let mut files = Vec::with_capacity(batches.len());
    for b in batches {
        let mut opts = bench_write_options(table, profile);
        opts.sort_cols = sort_cols.clone();
        if write_threads > 1 {
            opts.write_threads = write_threads;
        }
        if pb.is_some() {
            opts.pack_id = Some(PACK_ID);
        }
        let mut buf = Vec::new();
        let mut w = CetraWriter::new(
            std::io::Cursor::new(&mut buf),
            Arc::clone(b.schema()),
            opts,
            pb.as_mut(),
        )?;
        w.write_batch(b)?;
        w.finish()?;
        files.push(Bytes::from(buf));
    }
    let pack_bytes = if let Some(builder) = pb {
        let mut pbuf = Vec::new();
        builder.finish(&mut pbuf)?;
        Some(Bytes::from(pbuf))
    } else {
        None
    };
    Ok((files, pack_bytes, t0.elapsed().as_secs_f64() * 1000.0))
}

fn mk_write_row(
    workload: &str,
    fmt: &str,
    raw_bytes: u64,
    stored_bytes: u64,
    ms: f64,
) -> WriteBenchRow {
    let mib = raw_bytes as f64 / (1024.0 * 1024.0);
    WriteBenchRow {
        workload: workload.to_owned(),
        format: fmt.to_owned(),
        raw_bytes,
        stored_bytes,
        write_ms: ms,
        write_mib_s: if ms > 0.0 { mib / (ms / 1000.0) } else { 0.0 },
    }
}

fn sum_bytes(bs: &[Bytes]) -> u64 {
    bs.iter().map(|b| b.len() as u64).sum()
}

pub async fn encode_spans_workload(
    name: &str,
    slices: &[&[SpanRow]],
    enabled: &[&str],
    vortex_session: &VortexSession,
    write_threads: usize,
) -> BenchResult<EncodedWorkload> {
    let raw_bytes = spans_raw_bytes(slices);
    let arrow_schema = arrow_spans_schema();
    let mut arrow_batches = Vec::with_capacity(slices.len());
    let mut cetra_batches = Vec::with_capacity(slices.len());
    for s in slices {
        arrow_batches.push(spans_to_arrow(s)?);
        cetra_batches.push(spans_to_cetra_batch(s)?);
    }

    let sample_trace_id = slices
        .first()
        .and_then(|s| s.get(s.len() / 2))
        .map_or([1u8; 16], |r| r.trace_id);

    let wl = encode_workload_inner(
        name,
        TableKindBench::Spans,
        raw_bytes,
        sample_trace_id,
        &arrow_schema,
        &arrow_batches,
        &cetra_batches,
        true,
        enabled,
        vortex_session,
        write_threads,
    )
    .await?;
    if std::env::var_os("STATAM_DUMP_STATS").is_some() && !wl.statam_l1.is_empty() {
        dump_spans_statam_l1_stats(name, &wl.statam_l1, wl.statam_l1_pack.as_ref())?;
    }
    Ok(wl)
}

fn dump_spans_statam_l1_stats(
    name: &str,
    statam_files: &[Bytes],
    pack_bytes: Option<&Bytes>,
) -> BenchResult<()> {
    let mut total_statam_bytes = 0u64;
    let mut total_rows = 0u64;
    let mut total_rgs = 0u64;
    let mut total_blocks = 0u64;
    let mut total_hot_tail = 0u64;
    let mut total_hot_bloom = 0u64;
    let mut total_hot_dict = 0u64;
    let mut by_enc: BTreeMap<String, (usize, u64, u64)> = BTreeMap::new();
    let mut by_col_map: BTreeMap<String, (u64, u64, usize, u8, u8)> = BTreeMap::new();
    let mut lazy_by_kind: BTreeMap<String, u64> = BTreeMap::new();

    for statam_bytes in statam_files {
        total_statam_bytes += statam_bytes.len() as u64;
        let reader = CetraReader::open(Arc::new(SliceReader::new(statam_bytes.clone())), None)?;
        let meta = reader.meta();
        total_rows += meta.postscript.row_count;
        total_rgs += u64::from(meta.postscript.num_row_groups);
        total_blocks += u64::from(meta.postscript.total_blocks);
        total_hot_tail += meta.file_len.saturating_sub(meta.hot_tail_start);
        total_hot_bloom += meta.hot_bloom_bytes.len() as u64;
        total_hot_dict += meta.hot_dict_bytes.len() as u64;

        for c in &meta.col_dir {
            let col_name = meta
                .schema_meta
                .schema
                .fields()
                .get(usize::from(c.logical_col_id))
                .map_or_else(|| format!("phys_{}", c.phys_col_id), |f| f.name.clone());
            let key = format!("{col_name}(p{})", c.phys_col_id);
            let start = c.first_block_idx as usize;
            let end = start + c.num_blocks as usize;
            let mut col_stored = 0u64;
            let mut col_raw = 0u64;
            let mut blk_flags_or = 0u8;
            for b in &meta.block_dir[start..end] {
                let e = by_enc
                    .entry(format!("{:?}/{:?}", b.encoding, b.codec))
                    .or_insert((0, 0, 0));
                e.0 += 1;
                e.1 += u64::from(b.stored_len);
                e.2 += u64::from(b.raw_len);
                col_stored += u64::from(b.stored_len);
                col_raw += u64::from(b.raw_len);
                blk_flags_or |= b.block_flags;
            }
            let entry = by_col_map.entry(key).or_insert((0, 0, 0, 0, 0));
            entry.0 += col_stored;
            entry.1 += col_raw;
            entry.2 += c.num_blocks as usize;
            entry.3 |= blk_flags_or;
            entry.4 |= c.col_flags;
        }
        for le in &meta.lazy_dir {
            *lazy_by_kind.entry(format!("{:?}", le.kind)).or_insert(0) += u64::from(le.len);
        }
    }

    let mut by_col: Vec<(String, u64, u64, usize, u8, u8)> = by_col_map
        .into_iter()
        .map(|(k, (s, r, nb, bf, cf))| (k, s, r, nb, bf, cf))
        .collect();
    by_col.sort_by(|a, b| b.1.cmp(&a.1));

    eprintln!(
        "[STATAM_STATS:{name}] .statam={} KiB ({} files) | rows={total_rows} rgs={total_rgs} blocks={total_blocks} | hot_tail={} KiB (hot_bloom={} KiB, hot_dict={} KiB) | lazy={:?}",
        total_statam_bytes / 1024,
        statam_files.len(),
        total_hot_tail / 1024,
        total_hot_bloom / 1024,
        total_hot_dict / 1024,
        lazy_by_kind
            .iter()
            .map(|(k, v)| format!("{k}={}KiB", v / 1024))
            .collect::<Vec<_>>()
    );
    eprintln!(
        "[STATAM_STATS:{name}]   encodings: {:?}",
        by_enc
            .iter()
            .map(|(k, (n, s, r))| format!("{k}:{n}blk/{}KiB(raw {}KiB)", s / 1024, r / 1024))
            .collect::<Vec<_>>()
    );
    eprintln!(
        "[STATAM_STATS:{name}]   top_cols: {:?}",
        by_col
            .iter()
            .take(6)
            .map(|(n, s, r, nb, bf, cf)| {
                format!(
                    "{n}={}KiB(raw {}KiB,{nb}mb,bflags=0x{bf:02x},cflags=0x{cf:02x})",
                    s / 1024,
                    r / 1024
                )
            })
            .collect::<Vec<_>>()
    );
    if let Some(pb) = pack_bytes {
        let pack = ChunkPackReader::open(Arc::new(SliceReader::new(pb.clone())))?;
        let ps = pack.postscript();
        let frame_stored: u64 = pack
            .toc()
            .frames
            .iter()
            .map(|f| u64::from(f.stored_len))
            .sum();
        let frame_raw: u64 = pack.toc().frames.iter().map(|f| u64::from(f.raw_len)).sum();
        let hash_bytes = if ps.hash_table_off != 0 {
            u64::from(ps.chunk_count) * 16
        } else {
            0
        };
        eprintln!(
            "[STATAM_STATS:{name}] .stpk={} KiB | frames={} chunks={} | frame_data={} KiB (raw {} KiB) | hash_tbl={} KiB | edge_tbl={} KiB | trigram={} KiB | posting={} KiB | dict={} KiB | toc={} KiB",
            pb.len() / 1024,
            ps.frame_count,
            ps.chunk_count,
            frame_stored / 1024,
            frame_raw / 1024,
            hash_bytes / 1024,
            ps.edge_table_len / 1024,
            ps.trigram_len / 1024,
            ps.posting_len / 1024,
            ps.dict_len / 1024,
            ps.toc_stored_len / 1024,
        );
    }
    Ok(())
}

pub async fn encode_scores_workload(
    name: &str,
    rows: &[ScoreRow],
    enabled: &[&str],
    vortex_session: &VortexSession,
    write_threads: usize,
) -> BenchResult<EncodedWorkload> {
    let raw_bytes = scores_raw_bytes(rows);
    let arrow_schema = arrow_scores_schema();
    let arrow_batches = vec![scores_to_arrow(rows)?];
    let cetra_batches = vec![scores_to_cetra_batch(rows)?];
    let sample_trace_id = rows.iter().find_map(|r| r.trace_id).unwrap_or([1u8; 16]);

    encode_workload_inner(
        name,
        TableKindBench::Scores,
        raw_bytes,
        sample_trace_id,
        &arrow_schema,
        &arrow_batches,
        &cetra_batches,
        false,
        enabled,
        vortex_session,
        write_threads,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn encode_workload_inner(
    name: &str,
    table: TableKindBench,
    raw_bytes: u64,
    sample_trace_id: [u8; 16],
    arrow_schema: &SchemaRef,
    arrow_batches: &[RecordBatch],
    cetra_batches: &[DecodedBatch],
    l1_use_pack: bool,
    enabled: &[&str],
    vortex_session: &VortexSession,
    write_threads: usize,
) -> BenchResult<EncodedWorkload> {
    let mut write_rows = Vec::new();

    let pq_default = if enabled.contains(&"pq_default") {
        let (files, ms) =
            write_parquet_files(ParquetVariant::Default, table, arrow_schema, arrow_batches)?;
        write_rows.push(mk_write_row(
            name,
            "pq_default",
            raw_bytes,
            sum_bytes(&files),
            ms,
        ));
        files
    } else {
        Vec::new()
    };

    let pq_tuned = if enabled.contains(&"pq_tuned") {
        let (files, ms) =
            write_parquet_files(ParquetVariant::Tuned, table, arrow_schema, arrow_batches)?;
        write_rows.push(mk_write_row(
            name,
            "pq_tuned",
            raw_bytes,
            sum_bytes(&files),
            ms,
        ));
        files
    } else {
        Vec::new()
    };

    let pq_cetra = if enabled.contains(&"pq_cetra") {
        let (files, ms) =
            write_parquet_files(ParquetVariant::Cetra, table, arrow_schema, arrow_batches)?;
        write_rows.push(mk_write_row(
            name,
            "pq_cetra",
            raw_bytes,
            sum_bytes(&files),
            ms,
        ));
        files
    } else {
        Vec::new()
    };

    let vortex = if enabled.contains(&"vortex") {
        let (files, ms) = write_vortex_files(vortex_session, arrow_batches).await?;
        write_rows.push(mk_write_row(
            name,
            "vortex",
            raw_bytes,
            sum_bytes(&files),
            ms,
        ));
        files
    } else {
        Vec::new()
    };

    let lance = if enabled.contains(&"lance") {
        let (files, ms) = write_lance_files(arrow_batches).await?;
        write_rows.push(mk_write_row(
            name,
            "lance",
            raw_bytes,
            sum_bytes(&files),
            ms,
        ));
        files
    } else {
        Vec::new()
    };

    let strata = if enabled.contains(&"strata") {
        let (files, ms) = write_strata_files(table, arrow_batches)?;
        write_rows.push(mk_write_row(
            name,
            "strata",
            raw_bytes,
            sum_bytes(&files),
            ms,
        ));
        files
    } else {
        Vec::new()
    };

    let statam_l0 = if enabled.contains(&"statam_l0") {
        let (files, _, ms) = write_statam_files(
            WriteProfile::L0Fast,
            table,
            cetra_batches,
            false,
            write_threads,
        )?;
        write_rows.push(mk_write_row(
            name,
            "statam_l0",
            raw_bytes,
            sum_bytes(&files),
            ms,
        ));
        files
    } else {
        Vec::new()
    };

    let (statam_l1, statam_l1_pack) = if enabled.contains(&"statam_l1") {
        let (files, pack, ms) = write_statam_files(
            WriteProfile::L1Compact,
            table,
            cetra_batches,
            l1_use_pack,
            write_threads,
        )?;
        let total = sum_bytes(&files) + pack.as_ref().map_or(0, |p| p.len() as u64);
        write_rows.push(mk_write_row(name, "statam_l1", raw_bytes, total, ms));
        (files, pack)
    } else {
        (Vec::new(), None)
    };

    Ok(EncodedWorkload {
        name: name.to_owned(),
        table,
        pq_default,
        pq_tuned,
        pq_cetra,
        vortex,
        lance,
        strata,
        statam_l0,
        statam_l1,
        statam_l1_pack,
        sample_trace_id,
        write_rows,
    })
}

pub async fn bench_tiny_flushes(
    flushes: &[Vec<SpanRow>],
    enabled: &[&str],
    vortex_session: &VortexSession,
    write_threads: usize,
) -> BenchResult<Vec<WriteBenchRow>> {
    let n = flushes.len() as u64;
    let mut raw_sum = 0u64;
    let mut sz = [0u64; 8];
    let mut ms = [0.0f64; 8];
    let arrow_schema = arrow_spans_schema();

    for rows in flushes {
        raw_sum += spans_raw_bytes(&[rows.as_slice()]);
        let ab = [spans_to_arrow(rows)?];
        let cb = [spans_to_cetra_batch(rows)?];

        if enabled.contains(&"pq_default") {
            let (d, d_ms) = write_parquet_files(
                ParquetVariant::Default,
                TableKindBench::Spans,
                &arrow_schema,
                &ab,
            )?;
            sz[0] += d[0].len() as u64;
            ms[0] += d_ms;
        }
        if enabled.contains(&"pq_tuned") {
            let (t, t_ms) = write_parquet_files(
                ParquetVariant::Tuned,
                TableKindBench::Spans,
                &arrow_schema,
                &ab,
            )?;
            sz[1] += t[0].len() as u64;
            ms[1] += t_ms;
        }
        if enabled.contains(&"pq_cetra") {
            let (c, c_ms) = write_parquet_files(
                ParquetVariant::Cetra,
                TableKindBench::Spans,
                &arrow_schema,
                &ab,
            )?;
            sz[2] += c[0].len() as u64;
            ms[2] += c_ms;
        }
        if enabled.contains(&"vortex") {
            let (v, v_ms) = write_vortex_files(vortex_session, &ab).await?;
            sz[3] += v[0].len() as u64;
            ms[3] += v_ms;
        }
        if enabled.contains(&"lance") {
            let (la, la_ms) = write_lance_files(&ab).await?;
            sz[4] += la[0].len() as u64;
            ms[4] += la_ms;
        }
        if enabled.contains(&"strata") {
            let (st, st_ms) = write_strata_files(TableKindBench::Spans, &ab)?;
            sz[5] += st[0].len() as u64;
            ms[5] += st_ms;
        }
        if enabled.contains(&"statam_l0") {
            let (l0, _, l0_ms) = write_statam_files(
                WriteProfile::L0Fast,
                TableKindBench::Spans,
                &cb,
                false,
                write_threads,
            )?;
            sz[6] += l0[0].len() as u64;
            ms[6] += l0_ms;
        }
        if enabled.contains(&"statam_l1") {
            let (l1, p1, l1_ms) = write_statam_files(
                WriteProfile::L1Compact,
                TableKindBench::Spans,
                &cb,
                true,
                write_threads,
            )?;
            sz[7] += l1[0].len() as u64 + p1.map_or(0, |p| p.len() as u64);
            ms[7] += l1_ms;
        }
    }

    let raw_avg = raw_sum / n;
    let mib_avg = raw_avg as f64 / (1024.0 * 1024.0);
    let mut out = Vec::new();
    for (i, &fmt) in ALL_FORMATS.iter().enumerate() {
        if !enabled.contains(&fmt) {
            continue;
        }
        let avg_ms = ms[i] / n as f64;
        out.push(WriteBenchRow {
            workload: "W4_1row_avg".to_owned(),
            format: fmt.to_owned(),
            raw_bytes: raw_avg,
            stored_bytes: sz[i] / n,
            write_ms: avg_ms,
            write_mib_s: if avg_ms > 0.0 {
                mib_avg / (avg_ms / 1000.0)
            } else {
                0.0
            },
        });
    }
    Ok(out)
}

pub async fn run_all_queries(
    wl: &EncodedWorkload,
    include_substrings: bool,
    enabled: &[&str],
    warm_runs: usize,
    vortex_session: &VortexSession,
    read_threads: usize,
) -> BenchResult<Vec<QueryBenchRow>> {
    let mut rows = Vec::new();
    let queries: &[(&str, bool)] = match wl.table {
        TableKindBench::Spans => {
            if include_substrings {
                &[
                    ("cold_open_prune", true),
                    ("point_lookup_narrow", false),
                    ("point_lookup_full", false),
                    ("filtered_count", false),
                    ("time_bucket_agg", false),
                    ("top_k_list", false),
                    ("map_key_lookup", false),
                    ("substring_rare", false),
                    ("substring_absent", false),
                ]
            } else {
                &[
                    ("cold_open_prune", true),
                    ("point_lookup_narrow", false),
                    ("point_lookup_full", false),
                    ("filtered_count", false),
                    ("time_bucket_agg", false),
                    ("top_k_list", false),
                    ("map_key_lookup", false),
                ]
            }
        }
        TableKindBench::Scores => &[
            ("cold_open_prune", true),
            ("point_lookup_narrow", false),
            ("filtered_count", false),
            ("map_key_lookup", false),
        ],
    };

    for &(qname, is_cold_open) in queries {
        rows.extend(
            run_query_across_formats(
                wl,
                qname,
                is_cold_open,
                enabled,
                warm_runs,
                vortex_session,
                read_threads,
            )
            .await?,
        );
    }
    Ok(rows)
}

pub fn summarize_timings(times: &mut [f64]) -> (f64, f64) {
    times.sort_by(|a, b| a.total_cmp(b));
    let median = times[times.len() / 2];
    let p95_idx = ((times.len() as f64) * 0.95).ceil().max(1.0) as usize - 1;
    let p95 = times[p95_idx.min(times.len() - 1)];
    (median, p95)
}

pub fn measure_local_ms<F: FnMut() -> BenchResult<usize>>(
    mut f: F,
    runs: usize,
) -> BenchResult<(usize, f64, f64)> {
    let expected = f()?; // 1 warmup
    let mut times = Vec::with_capacity(runs);
    for _ in 0..runs {
        let t0 = Instant::now();
        let got = f()?;
        times.push(t0.elapsed().as_secs_f64() * 1000.0);
        if got != expected {
            return Err(format!("inconsistent warmup vs run count: {got} != {expected}").into());
        }
    }
    let (med, p95) = summarize_timings(&mut times);
    Ok((expected, med, p95))
}

pub async fn measure_local_async_ms<F, Fut>(mut f: F, runs: usize) -> BenchResult<(usize, f64, f64)>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = BenchResult<usize>>,
{
    let expected = f().await?; // 1 warmup
    let mut times = Vec::with_capacity(runs);
    for _ in 0..runs {
        let t0 = Instant::now();
        let got = f().await?;
        times.push(t0.elapsed().as_secs_f64() * 1000.0);
        if got != expected {
            return Err(format!("inconsistent warmup vs run count: {got} != {expected}").into());
        }
    }
    let (med, p95) = summarize_timings(&mut times);
    Ok((expected, med, p95))
}

pub fn check_parity(
    expected_matches: &mut Option<usize>,
    wl_name: &str,
    qname: &str,
    fmt: &str,
    matched: usize,
) -> BenchResult<()> {
    match *expected_matches {
        None => {
            *expected_matches = Some(matched);
            Ok(())
        }
        Some(exp) if exp != matched => Err(format!(
            "parity mismatch on {wl_name} {qname} ({fmt}): got {matched}, expected {exp}"
        )
        .into()),
        _ => Ok(()),
    }
}

async fn run_query_across_formats(
    wl: &EncodedWorkload,
    qname: &str,
    is_cold_open: bool,
    enabled: &[&str],
    warm_runs: usize,
    vortex_session: &VortexSession,
    read_threads: usize,
) -> BenchResult<Vec<QueryBenchRow>> {
    let s3_cfg = SimulatedS3Config::default();
    let s3_only = s3_only_mode();
    let mut results = Vec::with_capacity(enabled.len());
    let mut expected_matches: Option<usize> = None;

    // 1..=3: Parquet formats
    for (fmt, files, with_pi) in [
        ("pq_default", &wl.pq_default, false),
        ("pq_tuned", &wl.pq_tuned, true),
        ("pq_cetra", &wl.pq_cetra, true),
    ] {
        if !enabled.contains(&fmt) {
            continue;
        }
        let (local_matched_opt, local_ms, local_p95_ms) = if s3_only {
            (None, 0.0, 0.0)
        } else {
            let warm_metas: Vec<ArrowReaderMetadata> = files
                .iter()
                .map(|b| {
                    let opts = ArrowReaderOptions::new().with_page_index_policy(if with_pi {
                        parquet::file::metadata::PageIndexPolicy::Optional
                    } else {
                        parquet::file::metadata::PageIndexPolicy::Skip
                    });
                    ArrowReaderMetadata::load(b, opts)
                })
                .collect::<Result<_, _>>()?;
            let (m, med, p95) = measure_local_ms(
                || run_pq_query_local(files, &warm_metas, wl.table, qname, wl.sample_trace_id),
                warm_runs,
            )?;
            (Some(m), med, p95)
        };

        let s3_readers: Vec<Arc<BenchS3Reader>> = files
            .iter()
            .map(|b| BenchS3Reader::from_bytes(b.clone(), s3_cfg))
            .collect();
        let (s3_matched, gets, bytes, s3_ms) = run_s3_adaptive(|| {
            let s3_readers = s3_readers.clone();
            async move {
                for r in &s3_readers {
                    r.evict_all();
                    r.reset_counters();
                }
                let matched =
                    run_pq_query_s3(&s3_readers, with_pi, wl.table, qname, wl.sample_trace_id)
                        .await?;
                let gets: u64 = s3_readers.iter().map(|r| r.counters().gets).sum();
                let bytes: u64 = s3_readers.iter().map(|r| r.counters().bytes_from_s3).sum();
                let s3_ms: f64 = s3_readers.iter().map(|r| r.simulated_latency_ms()).sum();
                Ok((matched, gets, bytes, s3_ms))
            }
        })
        .await?;
        if let Some(lm) = local_matched_opt
            && s3_matched != lm
        {
            return Err(format!("{fmt} {qname}: s3 {s3_matched} != local {lm}").into());
        }
        let matched = s3_matched;

        check_parity(&mut expected_matches, &wl.name, qname, fmt, matched)?;

        results.push(QueryBenchRow {
            workload: wl.name.clone(),
            query: qname.to_owned(),
            format: fmt.to_owned(),
            rows_matched: matched,
            local_ms,
            local_p95_ms,
            s3_ms,
            s3_gets: gets,
            s3_bytes: bytes,
            cold_open_gets: is_cold_open.then_some(gets),
            cold_open_tail_bytes: is_cold_open.then_some(bytes),
        });
    }

    // 4: Vortex
    if enabled.contains(&"vortex") {
        let (local_matched_opt, local_ms, local_p95_ms) = if s3_only {
            (None, 0.0, 0.0)
        } else {
            let warm_files = open_vortex_local(vortex_session, &wl.vortex).await?;
            let (m, med, p95) = measure_local_async_ms(
                || {
                    run_vortex_query(
                        vortex_session,
                        &warm_files,
                        wl.table,
                        qname,
                        wl.sample_trace_id,
                    )
                },
                warm_runs,
            )
            .await?;
            (Some(m), med, p95)
        };

        let (s3_matched, gets, bytes, s3_ms) = run_vortex_query_s3(
            vortex_session,
            &wl.vortex,
            s3_cfg,
            wl.table,
            qname,
            wl.sample_trace_id,
        )
        .await?;
        if let Some(lm) = local_matched_opt
            && s3_matched != lm
        {
            return Err(format!("vortex {qname}: s3 {s3_matched} != local {lm}").into());
        }
        let matched = s3_matched;
        check_parity(&mut expected_matches, &wl.name, qname, "vortex", matched)?;

        results.push(QueryBenchRow {
            workload: wl.name.clone(),
            query: qname.to_owned(),
            format: "vortex".to_owned(),
            rows_matched: matched,
            local_ms,
            local_p95_ms,
            s3_ms,
            s3_gets: gets,
            s3_bytes: bytes,
            cold_open_gets: is_cold_open.then_some(gets),
            cold_open_tail_bytes: is_cold_open.then_some(bytes),
        });
    }

    // 4b: Lance V2.2
    if enabled.contains(&"lance") {
        let (local_matched_opt, local_ms, local_p95_ms) = if s3_only {
            (None, 0.0, 0.0)
        } else {
            let warm_files = open_lance_local_files(&wl.lance).await?;
            let (m, med, p95) = measure_local_async_ms(
                || run_lance_query(&warm_files, wl.table, qname, wl.sample_trace_id),
                warm_runs,
            )
            .await?;
            (Some(m), med, p95)
        };

        let (s3_matched, gets, bytes, s3_ms) =
            run_lance_query_s3(&wl.lance, s3_cfg, wl.table, qname, wl.sample_trace_id).await?;
        if let Some(lm) = local_matched_opt
            && s3_matched != lm
        {
            return Err(format!("lance {qname}: s3 {s3_matched} != local {lm}").into());
        }
        let matched = s3_matched;
        check_parity(&mut expected_matches, &wl.name, qname, "lance", matched)?;

        results.push(QueryBenchRow {
            workload: wl.name.clone(),
            query: qname.to_owned(),
            format: "lance".to_owned(),
            rows_matched: matched,
            local_ms,
            local_p95_ms,
            s3_ms,
            s3_gets: gets,
            s3_bytes: bytes,
            cold_open_gets: is_cold_open.then_some(gets),
            cold_open_tail_bytes: is_cold_open.then_some(bytes),
        });
    }

    // 5: Strata
    if enabled.contains(&"strata") {
        let (local_matched_opt, local_ms, local_p95_ms) = if s3_only {
            (None, 0.0, 0.0)
        } else {
            let warm_files = open_strata_local(&wl.strata).await?;
            let (m, med, p95) = measure_local_async_ms(
                || run_strata_query(&warm_files, wl.table, qname, wl.sample_trace_id),
                warm_runs,
            )
            .await?;
            (Some(m), med, p95)
        };

        let (s3_matched, gets, bytes, s3_ms) =
            run_strata_query_s3(&wl.strata, s3_cfg, wl.table, qname, wl.sample_trace_id).await?;
        if let Some(lm) = local_matched_opt
            && s3_matched != lm
        {
            return Err(format!("strata {qname}: s3 {s3_matched} != local {lm}").into());
        }
        let matched = s3_matched;
        check_parity(&mut expected_matches, &wl.name, qname, "strata", matched)?;

        results.push(QueryBenchRow {
            workload: wl.name.clone(),
            query: qname.to_owned(),
            format: "strata".to_owned(),
            rows_matched: matched,
            local_ms,
            local_p95_ms,
            s3_ms,
            s3_gets: gets,
            s3_bytes: bytes,
            cold_open_gets: is_cold_open.then_some(gets),
            cold_open_tail_bytes: is_cold_open.then_some(bytes),
        });
    }

    // 6..=7: Statam L0Fast & L1Compact
    for (fmt, files, pack_opt) in [
        ("statam_l0", &wl.statam_l0, None),
        ("statam_l1", &wl.statam_l1, wl.statam_l1_pack.as_ref()),
    ] {
        if !enabled.contains(&fmt) {
            continue;
        }
        let (local_matched_opt, local_ms, local_p95_ms) = if s3_only {
            (None, 0.0, 0.0)
        } else {
            let warm_pack_resolver: Option<Arc<dyn PackResolver>> = if let Some(pb) = pack_opt {
                let mut res = InMemoryPackResolver::new();
                res.insert_bytes(PACK_ID, pb.clone())?;
                Some(Arc::new(res))
            } else {
                None
            };
            let warm_readers: Vec<CetraReader> = files
                .iter()
                .map(|b| {
                    CetraReader::open(
                        Arc::new(SliceReader::new(b.clone())),
                        warm_pack_resolver.clone(),
                    )
                })
                .collect::<Result<_, _>>()?;
            let (m, med, p95) = measure_local_ms(
                || {
                    run_statam_query(
                        &warm_readers,
                        wl.table,
                        qname,
                        wl.sample_trace_id,
                        read_threads,
                    )
                },
                warm_runs,
            )?;
            (Some(m), med, p95)
        };

        let s3_files: Vec<Arc<BenchS3Reader>> = files
            .iter()
            .map(|b| BenchS3Reader::from_bytes(b.clone(), s3_cfg))
            .collect();
        let s3_pack = pack_opt.map(|pb| BenchS3Reader::from_bytes(pb.clone(), s3_cfg));
        let s3_resolver = s3_pack
            .as_ref()
            .map(|ps3| Arc::new(SimS3PackResolver::new(PACK_ID, Arc::clone(ps3))));
        let tail_bytes_cell = Arc::new(AtomicU64::new(0));
        let use_async = async_reader_mode();

        let (s3_matched, gets, bytes, s3_ms) = run_s3_adaptive(|| {
            let s3_files = s3_files.clone();
            let s3_pack = s3_pack.clone();
            let s3_resolver = s3_resolver.clone();
            let tail_bytes_cell = Arc::clone(&tail_bytes_cell);
            async move {
                for f in &s3_files {
                    f.evict_all();
                    f.reset_counters();
                }
                if let Some(ps3) = &s3_pack {
                    ps3.evict_all();
                    ps3.reset_counters();
                }
                if let Some(res) = &s3_resolver {
                    res.reset_opened();
                }

                let matched = if use_async {
                    let pack_dyn = s3_resolver
                        .as_ref()
                        .map(|r| Arc::clone(r) as Arc<dyn AsyncPackResolver>);
                    let pack_cache = Arc::new(AsyncPackCache::new());
                    let readers_in: Vec<Arc<dyn AsyncRangeReader>> = s3_files
                        .iter()
                        .map(|f| Arc::clone(f) as Arc<dyn AsyncRangeReader>)
                        .collect();
                    let async_readers = AsyncCetraReader::open_many_with_pack_cache(
                        readers_in,
                        pack_dyn,
                        None,
                        pack_cache,
                        s3_files.len().max(1),
                        None,
                    )
                    .await?;
                    let m = run_statam_query_async(
                        &async_readers,
                        wl.table,
                        qname,
                        wl.sample_trace_id,
                        read_threads,
                    )
                    .await?;
                    if is_cold_open {
                        let tb = async_readers
                            .iter()
                            .map(|r| {
                                u64::from(r.meta().postscript.hot_tail_len)
                                    .min(S3_CACHE_BLOCK_BYTES)
                            })
                            .max()
                            .unwrap_or(0);
                        tail_bytes_cell.store(tb, Ordering::Relaxed);
                    }
                    m
                } else {
                    let pack_dyn = s3_resolver
                        .as_ref()
                        .map(|r| Arc::clone(r) as Arc<dyn PackResolver>);
                    let s3_statam_readers: Vec<CetraReader> = s3_files
                        .iter()
                        .map(|f| {
                            CetraReader::open(
                                Arc::clone(f) as Arc<dyn RangeReader>,
                                pack_dyn.clone(),
                            )
                        })
                        .collect::<Result<_, _>>()?;

                    let m = run_statam_query(
                        &s3_statam_readers,
                        wl.table,
                        qname,
                        wl.sample_trace_id,
                        read_threads,
                    )?;

                    if is_cold_open {
                        let tb = s3_statam_readers
                            .iter()
                            .map(|r| {
                                u64::from(r.meta().postscript.hot_tail_len)
                                    .min(S3_CACHE_BLOCK_BYTES)
                            })
                            .max()
                            .unwrap_or(0);
                        tail_bytes_cell.store(tb, Ordering::Relaxed);
                    }
                    m
                };

                let mut gets: u64 = s3_files.iter().map(|f| f.counters().gets).sum();
                let mut bytes: u64 = s3_files.iter().map(|f| f.counters().bytes_from_s3).sum();
                let mut s3_ms: f64 = s3_files.iter().map(|f| f.simulated_latency_ms()).sum();
                if let Some(ps3) = &s3_pack {
                    gets += ps3.counters().gets;
                    bytes += ps3.counters().bytes_from_s3;
                    s3_ms += ps3.simulated_latency_ms();
                }
                Ok((matched, gets, bytes, s3_ms))
            }
        })
        .await?;
        if let Some(lm) = local_matched_opt
            && s3_matched != lm
        {
            return Err(format!("{fmt} {qname}: s3 {s3_matched} != local {lm}").into());
        }
        let matched = s3_matched;
        let tail_bytes: Option<u64> = is_cold_open.then(|| tail_bytes_cell.load(Ordering::Relaxed));

        check_parity(&mut expected_matches, &wl.name, qname, fmt, matched)?;

        results.push(QueryBenchRow {
            workload: wl.name.clone(),
            query: qname.to_owned(),
            format: fmt.to_owned(),
            rows_matched: matched,
            local_ms,
            local_p95_ms,
            s3_ms,
            s3_gets: gets,
            s3_bytes: bytes,
            cold_open_gets: is_cold_open.then_some(gets),
            cold_open_tail_bytes: tail_bytes,
        });
    }

    Ok(results)
}

pub fn run_pq_query_local(
    files: &[Bytes],
    metas: &[ArrowReaderMetadata],
    table: TableKindBench,
    qname: &str,
    sample_tid: [u8; 16],
) -> BenchResult<usize> {
    if qname == "cold_open_prune" {
        let absent = [0xAAu8; 16];
        let mut hits = 0usize;
        for (b, m) in files.iter().zip(metas) {
            let descr = m.metadata().file_metadata().schema_descr();
            if let Some(leaf) = descr
                .columns()
                .iter()
                .position(|c| c.path().parts().len() == 1 && c.path().parts()[0] == "trace_id")
            {
                for rg_idx in 0..m.metadata().num_row_groups() {
                    let chunk = m.metadata().row_group(rg_idx).column(leaf);
                    if let Some(sbbf) =
                        parquet::bloom_filter::Sbbf::read_from_column_chunk(chunk, b)?
                        && sbbf.check(absent.as_slice())
                    {
                        hits += 1;
                    }
                }
            }
        }
        let _ = hits;
        return Ok(0);
    }

    let mut total = 0usize;
    let mut agg: BTreeMap<(i64, String), (usize, f64, i64)> = BTreeMap::new();
    let mut topk: BinaryHeap<Reverse<(i64, usize)>> = BinaryHeap::new();

    for (b, m) in files.iter().zip(metas) {
        let mut builder = ParquetRecordBatchReaderBuilder::new_with_metadata(b.clone(), m.clone());
        let pq_schema = builder.parquet_schema().clone();
        let proj = pq_projection(table, qname);
        if let Some(cols) = proj {
            builder = builder.with_projection(ProjectionMask::roots(&pq_schema, cols));
        }
        let batches: Vec<RecordBatch> = builder
            .with_batch_size(16_384)
            .build()?
            .collect::<Result<_, _>>()?;
        total += eval_pq_batches(table, qname, sample_tid, &batches, &mut agg, &mut topk)?;
    }

    if qname == "time_bucket_agg" {
        return Ok(agg.values().map(|v| v.0).sum());
    }
    if qname == "top_k_list" {
        return Ok(topk.len());
    }
    Ok(total)
}

async fn run_pq_query_s3(
    readers: &[Arc<BenchS3Reader>],
    with_pi: bool,
    table: TableKindBench,
    qname: &str,
    sample_tid: [u8; 16],
) -> BenchResult<usize> {
    if qname == "cold_open_prune" {
        let absent = [0xAAu8; 16];
        let filters = [PqFilter::EqBytes {
            col: "trace_id".to_owned(),
            val: absent.to_vec(),
        }];
        for r in readers {
            let mut builder = open_parquet_async_builder(r, with_pi).await?;
            let _ = prune_parquet_rgs_and_pages_async(&mut builder, &filters).await?;
        }
        return Ok(0);
    }

    let mut total = 0usize;
    let mut agg: BTreeMap<(i64, String), (usize, f64, i64)> = BTreeMap::new();
    let mut topk: BinaryHeap<Reverse<(i64, usize)>> = BinaryHeap::new();

    let (t_lo, t_hi) = (DAY_START + 8 * HOUR_NS, DAY_START + 14 * HOUR_NS);
    let (top_lo, top_hi) = (DAY_START + 6 * HOUR_NS, DAY_START + 18 * HOUR_NS);

    for r in readers {
        let (proj, filters): (Vec<usize>, Vec<PqFilter>) = match (table, qname) {
            (TableKindBench::Spans, "point_lookup_narrow") => (
                vec![1, 2, 3, 4, 6, 7, 9, 21, 30, 33],
                vec![PqFilter::EqBytes {
                    col: "trace_id".to_owned(),
                    val: sample_tid.to_vec(),
                }],
            ),
            (TableKindBench::Spans, "point_lookup_full") => (
                (0..56).collect(),
                vec![PqFilter::EqBytes {
                    col: "trace_id".to_owned(),
                    val: sample_tid.to_vec(),
                }],
            ),
            (TableKindBench::Scores, "point_lookup_narrow") => (
                vec![1, 3, 7, 9, 10, 20],
                vec![PqFilter::EqBytes {
                    col: "trace_id".to_owned(),
                    val: sample_tid.to_vec(),
                }],
            ),
            (TableKindBench::Spans, "filtered_count") => (
                vec![],
                vec![
                    PqFilter::I64Between {
                        col: "start_time".to_owned(),
                        lo: t_lo,
                        hi: t_hi,
                    },
                    PqFilter::EqStr {
                        col: "status".to_owned(),
                        val: "error".to_owned(),
                    },
                ],
            ),
            (TableKindBench::Scores, "filtered_count") => (
                vec![],
                vec![
                    PqFilter::I64Between {
                        col: "created_at".to_owned(),
                        lo: t_lo,
                        hi: t_hi,
                    },
                    PqFilter::EqStr {
                        col: "name".to_owned(),
                        val: "faithfulness".to_owned(),
                    },
                ],
            ),
            (TableKindBench::Spans, "time_bucket_agg") => (
                vec![6, 21, 30, 33],
                vec![PqFilter::EqStr {
                    col: "span_kind".to_owned(),
                    val: "llm".to_owned(),
                }],
            ),
            (TableKindBench::Spans, "top_k_list") => (
                vec![1, 2, 4, 6, 8, 9, 21, 30, 33, 41],
                vec![
                    PqFilter::I64Between {
                        col: "start_time".to_owned(),
                        lo: top_lo,
                        hi: top_hi,
                    },
                    PqFilter::EqStr {
                        col: "span_kind".to_owned(),
                        val: "llm".to_owned(),
                    },
                ],
            ),
            (TableKindBench::Spans, "map_key_lookup") => (vec![1, 6, 17], vec![]),
            (TableKindBench::Scores, "map_key_lookup") => (vec![1, 19, 20], vec![]),
            (TableKindBench::Spans, "substring_rare" | "substring_absent") => (vec![1, 37], vec![]),
            _ => ((0..56).collect(), vec![]),
        };

        let batches = execute_parquet_scan_async(r, with_pi, &proj, &filters, 16_384).await?;
        if !filters.is_empty()
            && matches!(
                qname,
                "point_lookup_narrow" | "point_lookup_full" | "filtered_count"
            )
        {
            total += batches.iter().map(RecordBatch::num_rows).sum::<usize>();
        } else if qname == "time_bucket_agg" {
            for b in &batches {
                agg_pq_filtered_batch(b, &mut agg)?;
            }
        } else if qname == "top_k_list" {
            for b in &batches {
                topk_pq_filtered_batch(b, &mut topk)?;
            }
        } else {
            total += eval_pq_batches(table, qname, sample_tid, &batches, &mut agg, &mut topk)?;
        }
    }

    if qname == "time_bucket_agg" {
        return Ok(agg.values().map(|v| v.0).sum());
    }
    if qname == "top_k_list" {
        return Ok(topk.len());
    }
    Ok(total)
}

fn pq_projection(table: TableKindBench, qname: &str) -> Option<Vec<usize>> {
    match (table, qname) {
        (TableKindBench::Spans, "point_lookup_narrow") => {
            Some(vec![1, 2, 3, 4, 6, 7, 9, 21, 30, 33])
        }
        (TableKindBench::Spans, "point_lookup_full") => None,
        (TableKindBench::Spans, "filtered_count") => Some(vec![6, 9]),
        (TableKindBench::Spans, "time_bucket_agg") => Some(vec![5, 6, 21, 30, 33]),
        (TableKindBench::Spans, "top_k_list") => Some(vec![1, 2, 4, 5, 6, 8, 9, 21, 30, 33, 41]),
        (TableKindBench::Spans, "map_key_lookup") => Some(vec![1, 6, 17]),
        (TableKindBench::Spans, "substring_rare" | "substring_absent") => Some(vec![1, 37]),
        (TableKindBench::Scores, "point_lookup_narrow") => Some(vec![1, 3, 7, 9, 10, 20]),
        (TableKindBench::Scores, "filtered_count") => Some(vec![7, 20]),
        (TableKindBench::Scores, "map_key_lookup") => Some(vec![1, 19, 20]),
        _ => None,
    }
}

fn eval_pq_batches(
    table: TableKindBench,
    qname: &str,
    sample_tid: [u8; 16],
    batches: &[RecordBatch],
    agg: &mut BTreeMap<(i64, String), (usize, f64, i64)>,
    topk: &mut BinaryHeap<Reverse<(i64, usize)>>,
) -> BenchResult<usize> {
    let mut matched = 0usize;
    let (t_lo, t_hi) = (DAY_START + 8 * HOUR_NS, DAY_START + 14 * HOUR_NS);
    let (top_lo, top_hi) = (DAY_START + 6 * HOUR_NS, DAY_START + 18 * HOUR_NS);

    for b in batches {
        match (table, qname) {
            (_, "point_lookup_narrow" | "point_lookup_full") => {
                let tid_col = b
                    .column_by_name("trace_id")
                    .and_then(|c| c.as_any().downcast_ref::<FixedSizeBinaryArray>());
                if let Some(arr) = tid_col {
                    for i in 0..arr.len() {
                        if !arr.is_null(i) && arr.value(i) == sample_tid.as_slice() {
                            matched += 1;
                        }
                    }
                }
            }
            (TableKindBench::Spans, "filtered_count") => {
                let ts = b
                    .column_by_name("start_time")
                    .and_then(|c| c.as_any().downcast_ref::<TimestampNanosecondArray>());
                let st = b
                    .column_by_name("status")
                    .and_then(|c| c.as_any().downcast_ref::<StringArray>());
                if let (Some(ts), Some(st)) = (ts, st) {
                    for i in 0..b.num_rows() {
                        let t = ts.value(i);
                        if t >= t_lo && t <= t_hi && st.value(i) == "error" {
                            matched += 1;
                        }
                    }
                }
            }
            (TableKindBench::Scores, "filtered_count") => {
                let ts = b
                    .column_by_name("created_at")
                    .and_then(|c| c.as_any().downcast_ref::<TimestampNanosecondArray>());
                let nm = b
                    .column_by_name("name")
                    .and_then(|c| c.as_any().downcast_ref::<StringArray>());
                if let (Some(ts), Some(nm)) = (ts, nm) {
                    for i in 0..b.num_rows() {
                        let t = ts.value(i);
                        if t >= t_lo && t <= t_hi && nm.value(i) == "faithfulness" {
                            matched += 1;
                        }
                    }
                }
            }
            (TableKindBench::Spans, "time_bucket_agg") => {
                let sk = b
                    .column_by_name("span_kind")
                    .and_then(|c| c.as_any().downcast_ref::<StringArray>());
                let ts = b
                    .column_by_name("start_time")
                    .and_then(|c| c.as_any().downcast_ref::<TimestampNanosecondArray>());
                let md = b
                    .column_by_name("model")
                    .and_then(|c| c.as_any().downcast_ref::<StringArray>());
                let tok = b
                    .column_by_name("total_tokens")
                    .and_then(|c| c.as_any().downcast_ref::<Int64Array>());
                let cost = b
                    .column_by_name("cost_total")
                    .and_then(|c| c.as_any().downcast_ref::<Float64Array>());
                if let (Some(sk), Some(ts), Some(md), Some(tok), Some(cost)) =
                    (sk, ts, md, tok, cost)
                {
                    for i in 0..b.num_rows() {
                        if sk.value(i) != "llm" {
                            continue;
                        }
                        let bucket = ts.value(i) / HOUR_NS;
                        let model = if md.is_null(i) {
                            "unknown"
                        } else {
                            md.value(i)
                        };
                        let entry = agg.entry((bucket, model.to_owned())).or_insert((0, 0.0, 0));
                        entry.0 += 1;
                        if !cost.is_null(i) {
                            let c = cost.value(i);
                            if !c.is_nan() {
                                entry.1 += c;
                            }
                        }
                        if !tok.is_null(i) {
                            entry.2 += tok.value(i);
                        }
                    }
                }
            }
            (TableKindBench::Spans, "top_k_list") => {
                let sk = b
                    .column_by_name("span_kind")
                    .and_then(|c| c.as_any().downcast_ref::<StringArray>());
                let ts = b
                    .column_by_name("start_time")
                    .and_then(|c| c.as_any().downcast_ref::<TimestampNanosecondArray>());
                if let (Some(sk), Some(ts)) = (sk, ts) {
                    for i in 0..b.num_rows() {
                        let t = ts.value(i);
                        if sk.value(i) == "llm" && t >= top_lo && t <= top_hi {
                            push_topk(topk, t, i);
                        }
                    }
                }
            }
            (_, "map_key_lookup") => {
                let map_col = b
                    .column_by_name("metadata")
                    .and_then(|c| c.as_any().downcast_ref::<MapArray>());
                if let Some(ma) = map_col {
                    let keys = ma.keys().as_any().downcast_ref::<StringArray>();
                    let vals = ma.values().as_any().downcast_ref::<StringArray>();
                    if let (Some(ks), Some(vs)) = (keys, vals) {
                        let offsets = ma.value_offsets();
                        for r in 0..ma.len() {
                            if ma.is_null(r) {
                                continue;
                            }
                            let s = offsets[r] as usize;
                            let e = offsets[r + 1] as usize;
                            for j in s..e {
                                if ks.value(j) == "customer_id"
                                    && !vs.is_null(j)
                                    && vs.value(j) == "cust-42"
                                {
                                    matched += 1;
                                    break;
                                }
                            }
                        }
                    }
                }
            }
            (TableKindBench::Spans, "substring_rare" | "substring_absent") => {
                let needle = if qname == "substring_rare" {
                    RARE_NEEDLE.as_bytes()
                } else {
                    ABSENT_NEEDLE.as_bytes()
                };
                let inp = b
                    .column_by_name("input")
                    .and_then(|c| c.as_any().downcast_ref::<StringArray>());
                if let Some(arr) = inp {
                    for i in 0..arr.len() {
                        if !arr.is_null(i) && contains_ascii_ci(arr.value(i).as_bytes(), needle) {
                            matched += 1;
                        }
                    }
                }
            }
            _ => {}
        }
    }
    Ok(matched)
}

pub fn agg_pq_filtered_batch(
    b: &RecordBatch,
    agg: &mut BTreeMap<(i64, String), (usize, f64, i64)>,
) -> BenchResult<()> {
    let ts = b
        .column_by_name("start_time")
        .and_then(|c| c.as_any().downcast_ref::<TimestampNanosecondArray>());
    let md = b
        .column_by_name("model")
        .and_then(|c| c.as_any().downcast_ref::<StringArray>());
    let tok = b
        .column_by_name("total_tokens")
        .and_then(|c| c.as_any().downcast_ref::<Int64Array>());
    let cost = b
        .column_by_name("cost_total")
        .and_then(|c| c.as_any().downcast_ref::<Float64Array>());
    if let (Some(ts), Some(md), Some(tok), Some(cost)) = (ts, md, tok, cost) {
        for i in 0..b.num_rows() {
            let bucket = ts.value(i) / HOUR_NS;
            let model = if md.is_null(i) {
                "unknown"
            } else {
                md.value(i)
            };
            let entry = agg.entry((bucket, model.to_owned())).or_insert((0, 0.0, 0));
            entry.0 += 1;
            if !cost.is_null(i) {
                let c = cost.value(i);
                if !c.is_nan() {
                    entry.1 += c;
                }
            }
            if !tok.is_null(i) {
                entry.2 += tok.value(i);
            }
        }
    }
    Ok(())
}

fn topk_pq_filtered_batch(
    b: &RecordBatch,
    topk: &mut BinaryHeap<Reverse<(i64, usize)>>,
) -> BenchResult<()> {
    if let Some(ts) = b
        .column_by_name("start_time")
        .and_then(|c| c.as_any().downcast_ref::<TimestampNanosecondArray>())
    {
        for i in 0..b.num_rows() {
            push_topk(topk, ts.value(i), i);
        }
    }
    Ok(())
}

pub fn push_topk(heap: &mut BinaryHeap<Reverse<(i64, usize)>>, ts: i64, row_id: usize) {
    if heap.len() < 50 {
        heap.push(Reverse((ts, row_id)));
    } else if let Some(&Reverse((min_ts, _))) = heap.peek()
        && ts > min_ts
    {
        heap.pop();
        heap.push(Reverse((ts, row_id)));
    }
}

pub fn contains_ascii_ci(haystack: &[u8], needle_lower: &[u8]) -> bool {
    if needle_lower.is_empty() {
        return true;
    }
    if haystack.len() < needle_lower.len() {
        return false;
    }
    let first = needle_lower[0];
    let limit = haystack.len() - needle_lower.len();
    for i in 0..=limit {
        if haystack[i].to_ascii_lowercase() == first
            && haystack[i..i + needle_lower.len()].eq_ignore_ascii_case(needle_lower)
        {
            return true;
        }
    }
    false
}

fn build_statam_scan_request(
    table: TableKindBench,
    qname: &str,
    sample_tid: [u8; 16],
    read_threads: usize,
) -> ScanRequest {
    let (t_lo, t_hi) = (DAY_START + 8 * HOUR_NS, DAY_START + 14 * HOUR_NS);
    let (top_lo, top_hi) = (DAY_START + 6 * HOUR_NS, DAY_START + 18 * HOUR_NS);

    let mut req = match (table, qname) {
        (_, "cold_open_prune") => ScanRequest {
            projection: Some(vec![]),
            id_lookups: vec![IdLookup::eq("trace_id", [0xAAu8; 16])],
            coalesce_mode: CoalesceMode::Point,
            ..ScanRequest::default()
        },
        (TableKindBench::Spans, "point_lookup_narrow") => ScanRequest {
            projection: Some(vec![1, 2, 3, 4, 6, 7, 9, 21, 30, 33]),
            id_lookups: vec![IdLookup::eq("trace_id", sample_tid)],
            coalesce_mode: CoalesceMode::Point,
            ..ScanRequest::default()
        },
        (TableKindBench::Spans, "point_lookup_full") => ScanRequest {
            projection: None,
            id_lookups: vec![IdLookup::eq("trace_id", sample_tid)],
            coalesce_mode: CoalesceMode::Point,
            ..ScanRequest::default()
        },
        (TableKindBench::Scores, "point_lookup_narrow") => ScanRequest {
            projection: Some(vec![1, 3, 7, 9, 10, 20]),
            id_lookups: vec![IdLookup::eq("trace_id", sample_tid)],
            coalesce_mode: CoalesceMode::Point,
            ..ScanRequest::default()
        },
        (TableKindBench::Spans, "filtered_count") => ScanRequest {
            projection: Some(vec![]),
            time_range: TimeRange::new("start_time", Some(t_lo), Some(t_hi)),
            predicates: vec![Predicate::new(
                "status",
                ZonePred::Eq(ZoneValue::Bytes(b"error".to_vec())),
            )],
            ..ScanRequest::default()
        },
        (TableKindBench::Scores, "filtered_count") => ScanRequest {
            projection: Some(vec![]),
            time_range: TimeRange::new("created_at", Some(t_lo), Some(t_hi)),
            predicates: vec![Predicate::new(
                "name",
                ZonePred::Eq(ZoneValue::Bytes(b"faithfulness".to_vec())),
            )],
            ..ScanRequest::default()
        },
        (TableKindBench::Spans, "time_bucket_agg") => ScanRequest {
            projection: Some(vec![6, 21, 30, 33]),
            predicates: vec![Predicate::new(
                "span_kind",
                ZonePred::Eq(ZoneValue::Bytes(b"llm".to_vec())),
            )],
            ..ScanRequest::default()
        },
        (TableKindBench::Spans, "top_k_list") => ScanRequest {
            projection: Some(vec![1, 2, 4, 6, 8, 9, 21, 30, 33, 41]),
            time_range: TimeRange::new("start_time", Some(top_lo), Some(top_hi)),
            predicates: vec![Predicate::new(
                "span_kind",
                ZonePred::Eq(ZoneValue::Bytes(b"llm".to_vec())),
            )],
            top_k: Some(TopKSpec::desc(6, 50)),
            ..ScanRequest::default()
        },
        (TableKindBench::Spans, "map_key_lookup") => ScanRequest {
            projection: Some(vec![1, 6]),
            map_projections: HashMap::from([(
                "metadata".to_owned(),
                MapReadMode::Keys(vec!["customer_id".to_owned()]),
            )]),
            predicates: vec![Predicate::map_key(
                "metadata",
                "customer_id",
                ZonePred::Eq(ZoneValue::Bytes(b"cust-42".to_vec())),
            )],
            ..ScanRequest::default()
        },
        (TableKindBench::Scores, "map_key_lookup") => ScanRequest {
            projection: Some(vec![1, 20]),
            map_projections: HashMap::from([(
                "metadata".to_owned(),
                MapReadMode::Keys(vec!["customer_id".to_owned()]),
            )]),
            predicates: vec![Predicate::map_key(
                "metadata",
                "customer_id",
                ZonePred::Eq(ZoneValue::Bytes(b"cust-42".to_vec())),
            )],
            ..ScanRequest::default()
        },
        (TableKindBench::Spans, "substring_rare") => ScanRequest {
            projection: Some(vec![1]),
            substrings: vec![vec![SubstringQuery::ilike("input", RARE_NEEDLE)]],
            ..ScanRequest::default()
        },
        (TableKindBench::Spans, "substring_absent") => ScanRequest {
            projection: Some(vec![1]),
            substrings: vec![vec![SubstringQuery::ilike("input", ABSENT_NEEDLE)]],
            ..ScanRequest::default()
        },
        _ => ScanRequest::default(),
    };
    req.read_threads = read_threads;
    req
}

pub fn run_statam_query(
    readers: &[CetraReader],
    table: TableKindBench,
    qname: &str,
    sample_tid: [u8; 16],
    read_threads: usize,
) -> BenchResult<usize> {
    let req = build_statam_scan_request(table, qname, sample_tid, read_threads);

    let mut total = 0usize;
    let mut agg: BTreeMap<(i64, String), (usize, f64, i64)> = BTreeMap::new();
    let mut topk: BinaryHeap<Reverse<(i64, usize)>> = BinaryHeap::new();

    if qname == "top_k_list" {
        let reader_refs: Vec<&CetraReader> = readers.iter().collect();
        let batches = CetraReader::scan_top_k_files(&reader_refs, &req)?;
        for b in &batches {
            topk_statam_batch(b, &mut topk);
        }
        return Ok(topk.len());
    }

    for r in readers {
        let batches = r.scan(&req)?;
        if qname == "time_bucket_agg" {
            for b in &batches {
                agg_statam_batch(b, &mut agg);
            }
        } else {
            total += batches.iter().map(DecodedBatch::num_rows).sum::<usize>();
        }
    }

    if qname == "time_bucket_agg" {
        return Ok(agg.values().map(|v| v.0).sum());
    }
    Ok(total)
}

pub async fn run_statam_query_async(
    readers: &[AsyncCetraReader],
    table: TableKindBench,
    qname: &str,
    sample_tid: [u8; 16],
    read_threads: usize,
) -> BenchResult<usize> {
    let req = build_statam_scan_request(table, qname, sample_tid, read_threads);

    let mut total = 0usize;
    let mut agg: BTreeMap<(i64, String), (usize, f64, i64)> = BTreeMap::new();
    let mut topk: BinaryHeap<Reverse<(i64, usize)>> = BinaryHeap::new();

    let all_batches = AsyncCetraReader::scan_many(readers, req, readers.len().max(1), None).await?;
    for batches in all_batches {
        if qname == "top_k_list" {
            for b in &batches {
                topk_statam_batch(b, &mut topk);
            }
        } else if qname == "time_bucket_agg" {
            for b in &batches {
                agg_statam_batch(b, &mut agg);
            }
        } else {
            total += batches.iter().map(DecodedBatch::num_rows).sum::<usize>();
        }
    }

    if qname == "top_k_list" {
        return Ok(topk.len());
    }
    if qname == "time_bucket_agg" {
        return Ok(agg.values().map(|v| v.0).sum());
    }
    Ok(total)
}

enum I64ColView<'a> {
    Const(Option<i64>),
    FlatNonNull(&'a [i64]),
    FlatNull(&'a [i64], &'a Bitmap),
    Other(&'a DecodedColumn),
}

impl<'a> I64ColView<'a> {
    fn from_col(col: &'a DecodedColumn) -> Self {
        match col {
            DecodedColumn::Const { value, .. } => match value {
                ScalarValue::Int64(v) => Self::Const(Some(*v)),
                ScalarValue::Timestamp { value, .. } => Self::Const(Some(*value)),
                _ => Self::Const(None),
            },
            DecodedColumn::Flat(f) => {
                let vals = match f.data() {
                    DecodedFlat::Int64(v) | DecodedFlat::Timestamp { values: v, .. } => {
                        v.as_slice()
                    }
                    _ => return Self::Other(col),
                };
                match f.nulls() {
                    None => Self::FlatNonNull(vals),
                    Some(bm) => Self::FlatNull(vals, bm),
                }
            }
            _ => Self::Other(col),
        }
    }

    #[inline]
    fn get_or_zero(&self, row: usize) -> i64 {
        match self {
            Self::Const(v) => v.unwrap_or(0),
            Self::FlatNonNull(v) => v[row],
            Self::FlatNull(v, bm) => {
                if bm.get(row) {
                    v[row]
                } else {
                    0
                }
            }
            Self::Other(c) => read_i64_at(c, row).unwrap_or(0),
        }
    }
}

enum F64ColView<'a> {
    Const(f64),
    FlatNonNull(&'a [f64]),
    FlatNull(&'a [f64], &'a Bitmap),
    Other(&'a DecodedColumn),
}

impl<'a> F64ColView<'a> {
    fn from_col(col: &'a DecodedColumn) -> Self {
        match col {
            DecodedColumn::Const { value, .. } => match value {
                ScalarValue::Float64(v) if !v.is_nan() => Self::Const(*v),
                _ => Self::Const(0.0),
            },
            DecodedColumn::Flat(f) => {
                let DecodedFlat::Float64(vals) = f.data() else {
                    return Self::Other(col);
                };
                match f.nulls() {
                    None => Self::FlatNonNull(vals.as_slice()),
                    Some(bm) => Self::FlatNull(vals.as_slice(), bm),
                }
            }
            _ => Self::Other(col),
        }
    }

    #[inline]
    fn get_valid_or_zero(&self, row: usize) -> f64 {
        match self {
            Self::Const(v) => *v,
            Self::FlatNonNull(v) => {
                let c = v[row];
                if c.is_nan() { 0.0 } else { c }
            }
            Self::FlatNull(v, bm) => {
                if bm.get(row) {
                    let c = v[row];
                    if c.is_nan() { 0.0 } else { c }
                } else {
                    0.0
                }
            }
            Self::Other(c) => read_f64_at(c, row).filter(|v| !v.is_nan()).unwrap_or(0.0),
        }
    }
}

fn agg_statam_batch(b: &DecodedBatch, agg: &mut BTreeMap<(i64, String), (usize, f64, i64)>) {
    let ts_view = I64ColView::from_col(&b.columns()[0]);
    let model_col: &DecodedColumn = &b.columns()[1];
    let tok_view = I64ColView::from_col(&b.columns()[2]);
    let cost_view = F64ColView::from_col(&b.columns()[3]);

    match model_col {
        DecodedColumn::Dict(d) => {
            if let Some((dict_offs, dict_bytes)) = d.values().data().as_utf8_raw_parts() {
                let dict_len = dict_offs.len().saturating_sub(1);
                let codes = d.codes();
                let nulls = d.nulls();
                let mut local: HashMap<(i64, u32), (usize, f64, i64)> = HashMap::new();
                for_each_active_row(b.selection(), b.raw_len(), |row| {
                    let bucket = ts_view.get_or_zero(row) / HOUR_NS;
                    let code = if nulls.is_some_and(|bm| !bm.get(row)) {
                        u32::MAX
                    } else {
                        codes[row]
                    };
                    let tok = tok_view.get_or_zero(row);
                    let cost = cost_view.get_valid_or_zero(row);
                    let entry = local.entry((bucket, code)).or_insert((0, 0.0, 0));
                    entry.0 += 1;
                    entry.1 += cost;
                    entry.2 += tok;
                });

                let mut resolved_names: Vec<Option<String>> = vec![None; dict_len];
                for ((bucket, code), (cnt, cost_sum, tok_sum)) in local {
                    let model_name = if code == u32::MAX {
                        "unknown".to_owned()
                    } else {
                        let idx = code as usize;
                        if let Some(slot) = resolved_names.get_mut(idx) {
                            if let Some(cached) = slot {
                                cached.clone()
                            } else {
                                let s = dict_offs
                                    .get(idx)
                                    .zip(dict_offs.get(idx + 1))
                                    .and_then(|(&a, &b)| dict_bytes.get(a as usize..b as usize))
                                    .and_then(|sl| std::str::from_utf8(sl).ok())
                                    .unwrap_or("unknown")
                                    .to_owned();
                                *slot = Some(s.clone());
                                s
                            }
                        } else {
                            "unknown".to_owned()
                        }
                    };
                    let entry = agg.entry((bucket, model_name)).or_insert((0, 0.0, 0));
                    entry.0 += cnt;
                    entry.1 += cost_sum;
                    entry.2 += tok_sum;
                }
                return;
            }
        }
        DecodedColumn::Const { value, .. } => {
            let model_str = match value {
                ScalarValue::Utf8(s) => s.as_str(),
                _ => "unknown",
            };
            let mut local: HashMap<i64, (usize, f64, i64)> = HashMap::new();
            for_each_active_row(b.selection(), b.raw_len(), |row| {
                let bucket = ts_view.get_or_zero(row) / HOUR_NS;
                let tok = tok_view.get_or_zero(row);
                let cost = cost_view.get_valid_or_zero(row);
                let entry = local.entry(bucket).or_insert((0, 0.0, 0));
                entry.0 += 1;
                entry.1 += cost;
                entry.2 += tok;
            });
            for (bucket, (cnt, cost_sum, tok_sum)) in local {
                let entry = agg
                    .entry((bucket, model_str.to_owned()))
                    .or_insert((0, 0.0, 0));
                entry.0 += cnt;
                entry.1 += cost_sum;
                entry.2 += tok_sum;
            }
            return;
        }
        _ => {}
    }

    let mut local: HashMap<(i64, &str), (usize, f64, i64)> = HashMap::new();
    for_each_active_row(b.selection(), b.raw_len(), |row| {
        let bucket = ts_view.get_or_zero(row) / HOUR_NS;
        let model = read_str_at(model_col, row).unwrap_or("unknown");
        let tok = tok_view.get_or_zero(row);
        let cost = cost_view.get_valid_or_zero(row);
        let entry = local.entry((bucket, model)).or_insert((0, 0.0, 0));
        entry.0 += 1;
        entry.1 += cost;
        entry.2 += tok;
    });
    for ((bucket, model), (cnt, cost_sum, tok_sum)) in local {
        let entry = agg.entry((bucket, model.to_owned())).or_insert((0, 0.0, 0));
        entry.0 += cnt;
        entry.1 += cost_sum;
        entry.2 += tok_sum;
    }
}

fn topk_statam_batch(b: &DecodedBatch, topk: &mut BinaryHeap<Reverse<(i64, usize)>>) {
    let ts_col = &b.columns()[3];
    for_each_active_row(b.selection(), b.raw_len(), |row| {
        if let Some(ts) = read_i64_at(ts_col, row) {
            push_topk(topk, ts, row);
        }
    });
}

fn for_each_active_row<F: FnMut(usize)>(sel: &Selection, raw_len: usize, mut f: F) {
    match sel {
        Selection::All => {
            for r in 0..raw_len {
                f(r);
            }
        }
        Selection::Mask(bm) => {
            for r in bm.iter_ones() {
                f(r);
            }
        }
        Selection::Indices(idx) => {
            for &r in idx {
                f(r as usize);
            }
        }
    }
}

fn read_i64_at(col: &DecodedColumn, row: usize) -> Option<i64> {
    match col {
        DecodedColumn::Const { value, .. } => match value {
            ScalarValue::Int64(v) => Some(*v),
            ScalarValue::Timestamp { value, .. } => Some(*value),
            _ => None,
        },
        DecodedColumn::Flat(f) => {
            if f.is_null(row) {
                return None;
            }
            match f.data() {
                DecodedFlat::Int64(v) => Some(v[row]),
                DecodedFlat::Timestamp { values, .. } => Some(values[row]),
                _ => None,
            }
        }
        DecodedColumn::Dict(d) => {
            if d.is_null(row) {
                return None;
            }
            let code = d.codes()[row] as usize;
            match d.values().data() {
                DecodedFlat::Int64(v) => Some(v[code]),
                DecodedFlat::Timestamp { values, .. } => Some(values[code]),
                _ => None,
            }
        }
        DecodedColumn::Rle(r) => {
            let run_idx = r.run_ends().partition_point(|&end| (end as usize) <= row);
            if r.values().is_null(run_idx) {
                return None;
            }
            match r.values().data() {
                DecodedFlat::Int64(v) => Some(v[run_idx]),
                DecodedFlat::Timestamp { values, .. } => Some(values[run_idx]),
                _ => None,
            }
        }
    }
}

fn read_f64_at(col: &DecodedColumn, row: usize) -> Option<f64> {
    match col {
        DecodedColumn::Const { value, .. } => match value {
            ScalarValue::Float64(v) => Some(*v),
            _ => None,
        },
        DecodedColumn::Flat(f) => {
            if f.is_null(row) {
                return None;
            }
            match f.data() {
                DecodedFlat::Float64(v) => Some(v[row]),
                _ => None,
            }
        }
        DecodedColumn::Dict(d) => {
            if d.is_null(row) {
                return None;
            }
            let code = d.codes()[row] as usize;
            match d.values().data() {
                DecodedFlat::Float64(v) => Some(v[code]),
                _ => None,
            }
        }
        DecodedColumn::Rle(r) => {
            let run_idx = r.run_ends().partition_point(|&end| (end as usize) <= row);
            if r.values().is_null(run_idx) {
                return None;
            }
            match r.values().data() {
                DecodedFlat::Float64(v) => Some(v[run_idx]),
                _ => None,
            }
        }
    }
}

fn read_str_at(col: &DecodedColumn, row: usize) -> Option<&str> {
    match col {
        DecodedColumn::Const { value, .. } => match value {
            ScalarValue::Utf8(s) => Some(s.as_str()),
            _ => None,
        },
        DecodedColumn::Flat(f) => {
            if f.is_null(row) {
                return None;
            }
            match f.data() {
                DecodedFlat::Utf8(u) => u.get(row),
                DecodedFlat::Utf8Raw(u) => {
                    u.get_bytes(row).and_then(|b| std::str::from_utf8(b).ok())
                }
                _ => None,
            }
        }
        DecodedColumn::Dict(d) => {
            if d.is_null(row) {
                return None;
            }
            let code = d.codes()[row] as usize;
            match d.values().data() {
                DecodedFlat::Utf8(u) => u.get(code),
                DecodedFlat::Utf8Raw(u) => {
                    u.get_bytes(code).and_then(|b| std::str::from_utf8(b).ok())
                }
                _ => None,
            }
        }
        DecodedColumn::Rle(r) => {
            let run_idx = r.run_ends().partition_point(|&end| (end as usize) <= row);
            if r.values().is_null(run_idx) {
                return None;
            }
            match r.values().data() {
                DecodedFlat::Utf8(u) => u.get(run_idx),
                DecodedFlat::Utf8Raw(u) => u
                    .get_bytes(run_idx)
                    .and_then(|b| std::str::from_utf8(b).ok()),
                _ => None,
            }
        }
    }
}
