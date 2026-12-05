//! Remote puts against a real S3-compatible server (D119).
//!
//! Skipped unless `CETRA_TEST_S3_ENDPOINT` is set. Also set
//! `CETRA_TEST_S3_BUCKET`, `AWS_ACCESS_KEY_ID` and `AWS_SECRET_ACCESS_KEY`.
//! The bucket must exist.
//!
//! Any S3-compatible server works. The `minio/minio` image is no longer
//! published; Versity Gateway serves a directory as S3. Start it (the
//! `--tmpfs` gives it a writable `/data`):
//!
//! ```text
//! docker run --rm --name cetra-s3 -p 7070:7070 --tmpfs /data:rw,mode=1777,size=2g -e ROOT_ACCESS_KEY=cetra -e ROOT_SECRET_KEY=cetra-secret -e VGW_BACKEND=posix -e VGW_BACKEND_ARGS=/data -e VGW_ARGS="--port :7070" versity/versitygw:v1.11.0
//! ```
//!
//! Create the bucket with curl's built-in request signing:
//!
//! ```text
//! curl --aws-sigv4 "aws:amz:us-east-1:s3" --user cetra:cetra-secret -X PUT http://127.0.0.1:7070/cetra-test
//! ```
//!
//! Then run:
//!
//! ```text
//! CETRA_TEST_S3_ENDPOINT=http://127.0.0.1:7070 CETRA_TEST_S3_BUCKET=cetra-test AWS_ACCESS_KEY_ID=cetra AWS_SECRET_ACCESS_KEY=cetra-secret cargo test -p cetra-storage --test it -- s3:: --nocapture
//! ```
//!
//! A remote provider needs its region and addressing style: `CETRA_TEST_S3_REGION` (default
//! `us-east-1`) and `CETRA_TEST_S3_PATH_STYLE` (default `true`; `false` for Hetzner, see
//! `https://cetra.sh/docs/self-hosting/configure/#s3-compatible-object-storage`).

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use bytesize::ByteSize;
use cetra_core::batch::spans_to_batch;
use cetra_core::enums::{SpanKind, SpanStatus};
use cetra_core::ids::{ProjectId, SpanId, TraceId};
use cetra_core::span::Span;
use cetra_storage::config::{
    FlushConfig, MemtableConfig, ObjectStoreUrl, QueryConfig, S3Config, StorageConfig, WalConfig,
};
use cetra_storage::{
    MetadataCacheStats, ProjectQuery, QueryContext, QueryOptions, SqlRequest, Storage,
};
use futures::TryStreamExt;
use object_store::aws::AmazonS3Builder;
use object_store::{ObjectStore, ObjectStoreExt};
use sqlx::ConnectOptions;
use sqlx::sqlite::SqliteConnectOptions;

const MULTIPART_MIN: i64 = 64 * 1024 * 1024;

fn project() -> ProjectId {
    "018f6b4e-7c1a-7c1a-8c1a-000000000001".parse().unwrap()
}

/// The region and addressing style of the server under test (`CETRA_TEST_S3_REGION`, default
/// `us-east-1`; `CETRA_TEST_S3_PATH_STYLE`, default `true`).
fn region_and_path_style() -> (String, bool) {
    let region = std::env::var("CETRA_TEST_S3_REGION").unwrap_or_else(|_| "us-east-1".to_owned());
    let path_style = !matches!(
        std::env::var("CETRA_TEST_S3_PATH_STYLE").as_deref(),
        Ok("false")
    );
    (region, path_style)
}

fn config(
    dir: &std::path::Path,
    bucket: &str,
    prefix: &str,
    endpoint: &str,
    region: &str,
    path_style: bool,
) -> StorageConfig {
    StorageConfig {
        delete_objects: true,
        data_dir: dir.to_path_buf(),
        min_free_bytes: ByteSize::b(0),
        object_store: Some(ObjectStoreUrl::S3 {
            bucket: bucket.to_owned(),
            prefix: prefix.to_owned(),
        }),
        s3: S3Config {
            region: Some(region.to_owned()),
            endpoint: Some(endpoint.to_owned()),
            force_path_style: path_style,
            allow_http: endpoint.starts_with("http://"),
        },
        wal: WalConfig::default(),
        flush: FlushConfig {
            max_bytes: ByteSize::mib(512),
            max_age: Duration::from_secs(60 * 60),
            upload_concurrency: 2,
        },
        memtable: MemtableConfig {
            hard_limit: ByteSize::gib(1),
        },
        query: QueryConfig::default(),
        anchor: Default::default(),
        gc: Default::default(),
        compaction: Default::default(),
        deletion: Default::default(),
    }
}

fn spans(rows: usize, payload: usize) -> cetra_column::Batch {
    spans_with(0, rows, 1_000, |row| {
        (payload > 0).then(|| filler(row, payload))
    })
}

fn spans_with(
    start_row: usize,
    rows: usize,
    base_start_ns: i64,
    mut build_output: impl FnMut(usize) -> Option<String>,
) -> cetra_column::Batch {
    let project_id = project();
    let trace_id = "4bf92f3577b34da6a3ce929d0e0e4736"
        .parse::<TraceId>()
        .unwrap();
    let spans: Vec<Span> = (start_row..start_row + rows)
        .map(|row| {
            let mut bytes = (u64::try_from(row).unwrap_or(0).saturating_add(1)).to_be_bytes();
            if bytes == [0; 8] {
                bytes[7] = 1;
            }
            let start = base_start_ns + i64::try_from(row).unwrap_or(0);
            Span {
                project_id,
                trace_id,
                span_id: SpanId::from_bytes(bytes).unwrap(),
                parent_span_id: None,
                name: format!("s3/{row}"),
                span_kind: SpanKind::Span,
                start_time: start,
                end_time: start + 100,
                status: SpanStatus::Ok,
                status_message: None,
                service_name: None,
                session_id: None,
                user_id: None,
                environment: None,
                release: None,
                tags: Vec::new(),
                metadata: BTreeMap::new(),
                provider: None,
                request_model: None,
                response_model: None,
                prompt_name: None,
                prompt_version: None,
                operation: None,
                input_tokens: None,
                output_tokens: None,
                cache_read_tokens: None,
                cache_write_tokens: None,
                reasoning_tokens: None,
                total_tokens: None,
                cost_input: None,
                cost_output: None,
                cost_total: None,
                cost_source: None,
                ttft_ns: None,
                request_params: None,
                input: None,
                input_format: None,
                output: build_output(row),
                output_format: None,
                input_preview: None,
                output_preview: None,
                system_instructions: None,
                tool_definitions: None,
                attributes: BTreeMap::new(),
                resource_attributes: BTreeMap::new(),
                scope_name: None,
                scope_version: None,
                events: Vec::new(),
                links: Vec::new(),
                media_refs: Vec::new(),
                truncated: Vec::new(),
                conventions: Vec::new(),
                ingest_time: start + 200,
                schema_version: 1,
            }
        })
        .collect();
    spans_to_batch(&spans).unwrap()
}

fn filler(row: usize, len: usize) -> String {
    let mut state = u64::try_from(row)
        .unwrap_or(1)
        .wrapping_mul(0x9E37_79B9_7F4A_7C15);
    let mut out = String::with_capacity(len);
    while out.len() < len {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        for byte in state.to_le_bytes() {
            out.push(char::from(b'!' + (byte % 94)));
            if out.len() == len {
                break;
            }
        }
    }
    out
}

async fn span_count(query: &ProjectQuery) -> usize {
    query
        .collect_raw_spans()
        .await
        .unwrap()
        .iter()
        .map(cetra_column::Batch::num_rows)
        .sum()
}

async fn largest_object(dir: &std::path::Path) -> Result<i64, String> {
    let mut connection = SqliteConnectOptions::new()
        .filename(dir.join("catalog.db"))
        .read_only(true)
        .busy_timeout(Duration::from_secs(5))
        .connect()
        .await
        .map_err(|error| error.to_string())?;
    let size: Option<i64> = sqlx::query_scalar("SELECT MAX(size_bytes) FROM data_files")
        .fetch_one(&mut connection)
        .await
        .map_err(|error| error.to_string())?;
    size.ok_or_else(|| "catalog has no files".to_owned())
}

async fn delete_prefix(
    endpoint: &str,
    bucket: &str,
    prefix: &str,
    region: &str,
    path_style: bool,
) -> Result<(), String> {
    let http = endpoint.starts_with("http://");
    let store = AmazonS3Builder::from_env()
        .with_bucket_name(bucket)
        .with_endpoint(endpoint)
        .with_region(region)
        .with_virtual_hosted_style_request(!path_style)
        .with_allow_http(http)
        .build()
        .map_err(|error| error.to_string())?;
    let root = object_store::path::Path::from(prefix);
    let locations: Vec<object_store::path::Path> = store
        .list(Some(&root))
        .map_ok(|meta| meta.location)
        .try_collect()
        .await
        .map_err(|error| error.to_string())?;
    for location in locations {
        store
            .delete(&location)
            .await
            .map_err(|error| error.to_string())?;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn s3_flush_round_trip() {
    let Ok(endpoint) = std::env::var("CETRA_TEST_S3_ENDPOINT") else {
        println!("skipped: CETRA_TEST_S3_ENDPOINT is not set");
        return;
    };
    let bucket = std::env::var("CETRA_TEST_S3_BUCKET").expect("CETRA_TEST_S3_BUCKET");
    let (region, path_style) = region_and_path_style();
    let prefix = format!("m29-{}", now_ms());
    let dir = tempfile::tempdir().unwrap();
    let config = config(dir.path(), &bucket, &prefix, &endpoint, &region, path_style);
    let outcome = round_trip(&config).await;
    let deleted = delete_prefix(&endpoint, &bucket, &prefix, &region, path_style).await;
    outcome.unwrap();
    deleted.unwrap();
}

async fn round_trip(config: &StorageConfig) -> Result<(), String> {
    let storage = Storage::open(config.clone())
        .await
        .map_err(|error| error.to_string())?;
    storage
        .append_spans(project(), spans(4, 0))
        .await
        .map_err(|error| error.to_string())?;
    storage
        .shutdown()
        .await
        .map_err(|error| error.to_string())?;
    let count = span_count(
        &storage
            .query(project(), QueryOptions::new(None, None))
            .await
            .map_err(|error| error.to_string())?,
    )
    .await;
    if count != 4 {
        return Err(format!("rows after the first flush: {count}"));
    }
    drop(storage);

    let storage = Storage::open(config.clone())
        .await
        .map_err(|error| error.to_string())?;
    let count = span_count(
        &storage
            .query(project(), QueryOptions::new(None, None))
            .await
            .map_err(|error| error.to_string())?,
    )
    .await;
    if count != 4 {
        return Err(format!("rows after reopen: {count}"));
    }
    // 12_000 rows of 8 KiB do not compress under the 64 MiB multipart cutoff.
    storage
        .append_spans(project(), spans(12_000, 8 * 1024))
        .await
        .map_err(|error| error.to_string())?;
    storage
        .shutdown()
        .await
        .map_err(|error| error.to_string())?;
    let count = span_count(
        &storage
            .query(project(), QueryOptions::new(None, None))
            .await
            .map_err(|error| error.to_string())?,
    )
    .await;
    if count != 12_004 {
        return Err(format!("rows after the multipart flush: {count}"));
    }
    drop(storage);
    let size = largest_object(&config.data_dir).await?;
    if size <= MULTIPART_MIN {
        return Err(format!(
            "largest object is {size} bytes, multipart starts above {MULTIPART_MIN}"
        ));
    }
    Ok(())
}

fn now_ms() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or(0)
}

struct ColdVsWarmSummary {
    compaction_jobs: u64,
    compaction_output_files: u64,
    matched_rows: usize,
    cold_ms: f64,
    warm_median_ms: f64,
    cold_stats: MetadataCacheStats,
    warm_stats: MetadataCacheStats,
}

fn prose_spans(start_row: usize, rows: usize, needle_every: usize) -> cetra_column::Batch {
    // Same UTC partition day (`2023-11-14`) and >1 KiB low-entropy prose so L1 compaction
    // produces an external `.ctpk` pack alongside the `.cetra` file.
    const BASE_NS: i64 = 1_700_000_000_000_000_000;
    const PROSE: &str =
        "The quick brown fox jumps over the lazy dog while serving LLM observability queries. ";
    spans_with(start_row, rows, BASE_NS, |row| {
        let mut out = PROSE.repeat(24);
        if row.is_multiple_of(needle_every) {
            out.push_str("M7_META_CACHE_NEEDLE");
        }
        Some(out)
    })
}

fn sorted_names(rows: &[serde_json::Map<String, serde_json::Value>]) -> Vec<String> {
    let mut names: Vec<String> = rows
        .iter()
        .map(|row| {
            row.get("name")
                .and_then(|value| value.as_str())
                .unwrap_or_default()
                .to_owned()
        })
        .collect();
    names.sort();
    names
}

async fn run_cold_vs_warm_benchmark(config: &StorageConfig) -> Result<ColdVsWarmSummary, String> {
    let mut writer_config = config.clone();
    writer_config.compaction.l0_files = 2;
    writer_config.compaction.interval = Duration::from_secs(3_600);
    let storage = Storage::open(writer_config)
        .await
        .map_err(|error| error.to_string())?;

    storage
        .append_spans(project(), prose_spans(0, 64, 16))
        .await
        .map_err(|error| error.to_string())?;
    storage
        .flush_now(Duration::from_secs(30))
        .await
        .map_err(|error| error.to_string())?;

    storage
        .append_spans(project(), prose_spans(64, 64, 16))
        .await
        .map_err(|error| error.to_string())?;
    storage
        .flush_now(Duration::from_secs(30))
        .await
        .map_err(|error| error.to_string())?;

    let now = i64::try_from(now_ms())
        .unwrap_or(0)
        .saturating_mul(1_000_000);
    let report = storage
        .compact(now)
        .await
        .map_err(|error| error.to_string())?;
    if report.jobs == 0 || report.output_files == 0 {
        return Err(format!(
            "expected compaction jobs and output_files > 0, got {report:?}"
        ));
    }
    storage
        .shutdown()
        .await
        .map_err(|error| error.to_string())?;
    drop(storage);

    let mut reader_config = config.clone();
    reader_config.compaction.l0_files = 2;
    reader_config.compaction.interval = Duration::from_secs(3_600);
    reader_config.query.read_cache_bytes = Some(ByteSize::b(0));
    let storage = Storage::open(reader_config)
        .await
        .map_err(|error| error.to_string())?;

    let params = serde_json::Map::new();
    let ctx = QueryContext::new(
        storage
            .query(project(), QueryOptions::new(None, None))
            .await
            .map_err(|error| error.to_string())?,
        None,
    )
    .map_err(|error| error.to_string())?;

    let run_query = || async {
        ctx.sql_json(SqlRequest {
            query: "SELECT name FROM spans WHERE output LIKE '%M7_META_CACHE_NEEDLE%'",
            params: &params,
            limit: 100,
            timeout: Duration::from_secs(30),
        })
        .await
        .map_err(|error| error.to_string())
    };

    let cold_start = Instant::now();
    let cold_res = run_query().await?;
    let cold_ms = cold_start.elapsed().as_secs_f64() * 1000.0;
    let cold_stats = storage.metadata_cache_stats();
    if cold_res.rows.is_empty() {
        return Err("cold run matched 0 rows".to_owned());
    }
    if cold_stats.misses == 0 {
        return Err(format!("expected cold misses > 0, got {cold_stats:?}"));
    }
    let expected_names = sorted_names(&cold_res.rows);

    let mut warm_ms_samples = Vec::with_capacity(5);
    for run in 0..5 {
        let warm_start = Instant::now();
        let warm_res = run_query().await?;
        warm_ms_samples.push(warm_start.elapsed().as_secs_f64() * 1000.0);
        let warm_names = sorted_names(&warm_res.rows);
        if warm_names != expected_names {
            return Err(format!(
                "warm run {run} row parity mismatch: expected {expected_names:?}, got {warm_names:?}"
            ));
        }
    }
    warm_ms_samples.sort_by(f64::total_cmp);
    let warm_median_ms = warm_ms_samples[warm_ms_samples.len() / 2];
    let warm_stats = storage.metadata_cache_stats();
    if warm_stats.hits == 0 {
        return Err(format!("expected warm hits > 0, got {warm_stats:?}"));
    }
    storage
        .shutdown()
        .await
        .map_err(|error| error.to_string())?;

    Ok(ColdVsWarmSummary {
        compaction_jobs: report.jobs,
        compaction_output_files: report.output_files,
        matched_rows: cold_res.rows.len(),
        cold_ms,
        warm_median_ms,
        cold_stats,
        warm_stats,
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore]
async fn s3_cold_vs_warm_metadata_cache_benchmark() {
    let Ok(endpoint) = std::env::var("CETRA_TEST_S3_ENDPOINT") else {
        println!("skipped: CETRA_TEST_S3_ENDPOINT is not set");
        return;
    };
    let bucket = std::env::var("CETRA_TEST_S3_BUCKET").expect("CETRA_TEST_S3_BUCKET");
    let (region, path_style) = region_and_path_style();
    let prefix = format!("m7-meta-bench-{}", now_ms());
    let dir = tempfile::tempdir().unwrap();
    let config = config(dir.path(), &bucket, &prefix, &endpoint, &region, path_style);
    let outcome = run_cold_vs_warm_benchmark(&config).await;
    let deleted = delete_prefix(&endpoint, &bucket, &prefix, &region, path_style).await;
    let summary = outcome.unwrap();
    deleted.unwrap();

    println!("## M7 S3 Cold-vs-Warm MetadataCache Benchmark");
    println!("| Metric | Value |");
    println!("|---|---|");
    println!(
        "| Compaction jobs / output files | {} / {} |",
        summary.compaction_jobs, summary.compaction_output_files
    );
    println!("| Matched rows | {} |", summary.matched_rows);
    println!("| Cold latency (ms) | {:.2} |", summary.cold_ms);
    println!(
        "| Warm median latency (ms) | {:.2} |",
        summary.warm_median_ms
    );
    println!(
        "| Cold MetadataCacheStats | hits={}, misses={}, entries={}, bytes={}, max_bytes={}, evictions={} |",
        summary.cold_stats.hits,
        summary.cold_stats.misses,
        summary.cold_stats.entries,
        summary.cold_stats.bytes,
        summary.cold_stats.max_bytes,
        summary.cold_stats.evictions,
    );
    println!(
        "| Warm MetadataCacheStats | hits={}, misses={}, entries={}, bytes={}, max_bytes={}, evictions={} |",
        summary.warm_stats.hits,
        summary.warm_stats.misses,
        summary.warm_stats.entries,
        summary.warm_stats.bytes,
        summary.warm_stats.max_bytes,
        summary.warm_stats.evictions,
    );
}
