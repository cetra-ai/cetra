//! Open-loop async OTLP/HTTP protobuf sender supporting unique per-batch encoding and
//! pre-encoded template pools.

use std::io::Write;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use flate2::Compression;
use flate2::write::GzEncoder;
use opentelemetry_proto::tonic::collector::trace::v1::ExportTraceServiceRequest;
use prost::Message;
use reqwest::header::{CONTENT_ENCODING, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue};
use serde::Serialize;
use tokio::sync::{Mutex, Semaphore, watch};
use tokio::task::JoinHandle;

use crate::error::BenchError;
use crate::template::TemplatePool;
use crate::workload::Workload;

#[derive(Debug, Clone)]
pub(crate) struct LoadConfig {
    pub(crate) endpoint: String,
    pub(crate) headers: HeaderMap,
    pub(crate) offset: u64,
    pub(crate) rate_spans_per_sec: f64,
    pub(crate) duration: Option<Duration>,
    pub(crate) target_spans: Option<u64>,
    pub(crate) batch_spans: usize,
    pub(crate) concurrency: usize,
    pub(crate) pool_batches: usize,
    pub(crate) gzip: bool,
    pub(crate) spread_hours: f64,
    pub(crate) timeout: Duration,
}

#[derive(Debug, Serialize)]
pub(crate) struct LatencySummary {
    pub(crate) p50_ms: f64,
    pub(crate) p95_ms: f64,
    pub(crate) p99_ms: f64,
    pub(crate) max_ms: f64,
}

#[derive(Debug, Serialize)]
pub(crate) struct LoadReport {
    pub(crate) sent_traces: u64,
    pub(crate) sent_spans: u64,
    pub(crate) accepted_traces: u64,
    pub(crate) accepted_spans: u64,
    pub(crate) rejected_spans: u64,
    pub(crate) http_2xx: u64,
    pub(crate) http_4xx: u64,
    pub(crate) http_5xx: u64,
    pub(crate) transport_errors: u64,
    pub(crate) bytes_sent: u64,
    pub(crate) elapsed_secs: f64,
    pub(crate) achieved_spans_per_sec: f64,
    pub(crate) latency: LatencySummary,
    pub(crate) last_trace_id: String,
    pub(crate) last_trace_sent_epoch_ms: u64,
    pub(crate) next_offset: u64,
    pub(crate) thirty_span_trace_ids: Vec<String>,
}

#[derive(Debug, Serialize)]
pub(crate) struct ProbeReport {
    pub(crate) trace_id: String,
    pub(crate) span_count: usize,
    pub(crate) sent_epoch_ms: u64,
    pub(crate) http_status: u16,
    pub(crate) send_latency_ms: f64,
    pub(crate) bytes_sent: usize,
}

pub(crate) fn parse_headers(raw: &[String]) -> Result<HeaderMap, BenchError> {
    let mut map = HeaderMap::new();
    for entry in raw {
        let Some((name, value)) = entry.split_once(':') else {
            return Err(BenchError::InvalidHeader(entry.clone()));
        };
        let header_name = HeaderName::from_bytes(name.trim().as_bytes())
            .map_err(|_| BenchError::InvalidHeader(entry.clone()))?;
        let header_val = HeaderValue::from_str(value.trim())
            .map_err(|_| BenchError::InvalidHeader(entry.clone()))?;
        map.insert(header_name, header_val);
    }
    Ok(map)
}

pub(crate) fn now_ns() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64)
}

pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

fn gzip_bytes(raw: &[u8]) -> Result<Vec<u8>, BenchError> {
    let mut encoder = GzEncoder::new(Vec::with_capacity(raw.len() / 2), Compression::fast());
    encoder.write_all(raw)?;
    Ok(encoder.finish()?)
}

fn encode_request(req: &ExportTraceServiceRequest, gzip: bool) -> Result<Vec<u8>, BenchError> {
    let raw = req.encode_to_vec();
    if !gzip {
        return Ok(raw);
    }
    gzip_bytes(&raw)
}

fn build_client(
    headers: &HeaderMap,
    timeout: Duration,
    max_idle: usize,
) -> Result<reqwest::Client, BenchError> {
    Ok(reqwest::Client::builder()
        .default_headers(headers.clone())
        .timeout(timeout)
        .pool_max_idle_per_host(max_idle.max(64))
        .tcp_nodelay(true)
        .build()?)
}

pub(crate) async fn send_probe(
    workload: &Workload,
    endpoint: &str,
    headers: &HeaderMap,
    index: u64,
    gzip: bool,
    timeout: Duration,
) -> Result<ProbeReport, BenchError> {
    let client = build_client(headers, timeout, 4)?;
    let trace = workload.build_trace(index, now_ns());
    let req = ExportTraceServiceRequest {
        resource_spans: vec![trace.resource_spans],
    };
    let body = encode_request(&req, gzip)?;
    let bytes_sent = body.len();
    let sent_epoch_ms = now_ms();
    let started = Instant::now();
    let mut builder = client
        .post(endpoint)
        .header(CONTENT_TYPE, "application/x-protobuf")
        .body(body);
    if gzip {
        builder = builder.header(CONTENT_ENCODING, "gzip");
    }
    let resp = builder.send().await?;
    let status = resp.status().as_u16();
    let _ = resp.bytes().await;
    Ok(ProbeReport {
        trace_id: trace.trace_id_hex,
        span_count: trace.span_count,
        sent_epoch_ms,
        http_status: status,
        send_latency_ms: started.elapsed().as_secs_f64() * 1000.0,
        bytes_sent,
    })
}

struct SharedCounters {
    next_batch_seq: AtomicU64,
    sent_traces: AtomicU64,
    sent_spans: AtomicU64,
    accepted_traces: AtomicU64,
    accepted_spans: AtomicU64,
    rejected_spans: AtomicU64,
    http_2xx: AtomicU64,
    http_4xx: AtomicU64,
    http_5xx: AtomicU64,
    transport_errors: AtomicU64,
    bytes_sent: AtomicU64,
    thirty_collected: AtomicU64,
}

impl SharedCounters {
    fn new() -> Self {
        Self {
            next_batch_seq: AtomicU64::new(0),
            sent_traces: AtomicU64::new(0),
            sent_spans: AtomicU64::new(0),
            accepted_traces: AtomicU64::new(0),
            accepted_spans: AtomicU64::new(0),
            rejected_spans: AtomicU64::new(0),
            http_2xx: AtomicU64::new(0),
            http_4xx: AtomicU64::new(0),
            http_5xx: AtomicU64::new(0),
            transport_errors: AtomicU64::new(0),
            bytes_sent: AtomicU64::new(0),
            thirty_collected: AtomicU64::new(0),
        }
    }
}

fn spawn_signal_watcher() -> (watch::Receiver<bool>, JoinHandle<()>) {
    // Graceful stop on SIGTERM / SIGINT so callers (e.g. M10 mixed load) can end
    // background load cleanly and still receive the complete JSON LoadReport.
    let (stop_tx, stop_rx) = watch::channel(false);
    let signal_task = tokio::spawn(async move {
        #[cfg(unix)]
        {
            if let Ok(mut sigterm) =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = sigterm.recv() => {}
                }
            } else {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
        #[cfg(not(unix))]
        {
            let _ = tokio::signal::ctrl_c().await;
        }
        let _ = stop_tx.send(true);
    });
    (stop_rx, signal_task)
}

fn compute_ts_ns(
    base_now_ns: u64,
    spread_ns: u64,
    spans_before: u64,
    target_spans: Option<u64>,
) -> u64 {
    if spread_ns == 0 {
        return now_ns();
    }
    let frac = if let Some(target) = target_spans {
        (spans_before as f64 / target.max(1) as f64).min(1.0)
    } else {
        0.5
    };
    base_now_ns
        .saturating_sub(spread_ns)
        .saturating_add((spread_ns as f64 * frac) as u64)
}

async fn send_batch_http(
    client: &reqwest::Client,
    endpoint: &str,
    gzip: bool,
    body: Vec<u8>,
    batch_traces: u64,
    batch_spans: u64,
    counters: &SharedCounters,
) -> Option<f64> {
    let body_len = body.len() as u64;
    let req_start = Instant::now();
    let mut builder = client
        .post(endpoint)
        .header(CONTENT_TYPE, "application/x-protobuf")
        .body(body);
    if gzip {
        builder = builder.header(CONTENT_ENCODING, "gzip");
    }
    match builder.send().await {
        Ok(resp) => {
            let status = resp.status().as_u16();
            let _ = resp.bytes().await;
            let ms = req_start.elapsed().as_secs_f64() * 1000.0;
            counters.bytes_sent.fetch_add(body_len, Ordering::Relaxed);
            if (200..300).contains(&status) {
                counters.http_2xx.fetch_add(1, Ordering::Relaxed);
                counters
                    .accepted_traces
                    .fetch_add(batch_traces, Ordering::Relaxed);
                counters
                    .accepted_spans
                    .fetch_add(batch_spans, Ordering::Relaxed);
            } else if (400..500).contains(&status) {
                counters.http_4xx.fetch_add(1, Ordering::Relaxed);
                counters
                    .rejected_spans
                    .fetch_add(batch_spans, Ordering::Relaxed);
            } else {
                counters.http_5xx.fetch_add(1, Ordering::Relaxed);
                counters
                    .rejected_spans
                    .fetch_add(batch_spans, Ordering::Relaxed);
            }
            Some(ms)
        }
        Err(_) => {
            counters.transport_errors.fetch_add(1, Ordering::Relaxed);
            counters
                .rejected_spans
                .fetch_add(batch_spans, Ordering::Relaxed);
            None
        }
    }
}

fn summarize_latencies(lats: &mut [f64]) -> LatencySummary {
    lats.sort_by(|a, b| a.total_cmp(b));
    let pct = |p: f64| -> f64 {
        if lats.is_empty() {
            return 0.0;
        }
        let idx = ((lats.len() as f64 - 1.0) * p).round() as usize;
        lats[idx.min(lats.len() - 1)]
    };
    LatencySummary {
        p50_ms: pct(0.50),
        p95_ms: pct(0.95),
        p99_ms: pct(0.99),
        max_ms: lats.last().copied().unwrap_or(0.0),
    }
}

pub(crate) async fn run_load(
    workload: &Workload,
    cfg: &LoadConfig,
) -> Result<LoadReport, BenchError> {
    if cfg.pool_batches > 0 {
        run_load_templated(workload, cfg).await
    } else {
        run_load_unique(workload, cfg).await
    }
}

async fn run_load_unique(workload: &Workload, cfg: &LoadConfig) -> Result<LoadReport, BenchError> {
    let concurrency = cfg.concurrency.max(1);
    let client = build_client(&cfg.headers, cfg.timeout, concurrency)?;
    let sem = Arc::new(Semaphore::new(concurrency));
    let counters = Arc::new(SharedCounters::new());
    let latencies_ms: Arc<Mutex<Vec<f64>>> = Arc::new(Mutex::new(Vec::with_capacity(4096)));

    let start = Instant::now();
    let deadline = cfg.duration.map(|d| start + d);
    let base_now_ns = now_ns();
    let spread_ns = (cfg.spread_hours.max(0.0) * 3600.0 * 1e9) as u64;
    let endpoint: Arc<str> = Arc::from(cfg.endpoint.as_str());

    let mut next_index = cfg.offset;
    let mut sent_traces: u64 = 0;
    let mut sent_spans: u64 = 0;
    let mut last_trace_id = String::new();
    let mut last_trace_sent_epoch_ms = now_ms();
    let mut thirty_span_trace_ids: Vec<String> = Vec::new();
    let mut handles = Vec::new();

    let (mut stop_rx, signal_task) = spawn_signal_watcher();

    loop {
        if *stop_rx.borrow() {
            break;
        }
        if let Some(dl) = deadline
            && Instant::now() >= dl
        {
            break;
        }
        if let Some(target) = cfg.target_spans
            && sent_spans >= target
        {
            break;
        }

        // Open-loop rate pacing based on total spans sent vs elapsed time.
        if cfg.rate_spans_per_sec > 0.0 && sent_spans > 0 {
            let expected_elapsed =
                Duration::from_secs_f64(sent_spans as f64 / cfg.rate_spans_per_sec);
            let actual_elapsed = start.elapsed();
            if expected_elapsed > actual_elapsed {
                let mut wait = expected_elapsed - actual_elapsed;
                if let Some(dl) = deadline {
                    let rem = dl.saturating_duration_since(Instant::now());
                    if rem.is_zero() {
                        break;
                    }
                    wait = wait.min(rem);
                }
                tokio::select! {
                    () = tokio::time::sleep(wait) => {}
                    _ = stop_rx.changed() => {
                        if *stop_rx.borrow() {
                            break;
                        }
                    }
                }
            }
        }

        if *stop_rx.borrow() {
            break;
        }

        // Build one batch of traces up to `batch_spans`.
        let mut batch_rs = Vec::new();
        let mut batch_traces: u64 = 0;
        let mut batch_spans: u64 = 0;

        while batch_spans < cfg.batch_spans as u64 {
            if let Some(target) = cfg.target_spans
                && sent_spans + batch_spans >= target
            {
                break;
            }
            let ts_ns = compute_ts_ns(
                base_now_ns,
                spread_ns,
                sent_spans + batch_spans,
                cfg.target_spans,
            );
            let built = workload.build_trace(next_index, ts_ns);
            next_index = next_index.wrapping_add(1);
            if built.span_count == 30 && thirty_span_trace_ids.len() < 1000 {
                thirty_span_trace_ids.push(built.trace_id_hex.clone());
            }
            last_trace_id = built.trace_id_hex;
            batch_spans += built.span_count as u64;
            batch_traces += 1;
            batch_rs.push(built.resource_spans);
        }

        if batch_rs.is_empty() {
            break;
        }

        let req = ExportTraceServiceRequest {
            resource_spans: batch_rs,
        };
        let body = encode_request(&req, cfg.gzip)?;

        let permit = tokio::select! {
            res = Arc::clone(&sem).acquire_owned() => match res {
                Ok(p) => p,
                Err(_) => break,
            },
            _ = stop_rx.changed() => {
                if *stop_rx.borrow() {
                    break;
                }
                continue;
            }
        };

        last_trace_sent_epoch_ms = now_ms();
        sent_traces += batch_traces;
        sent_spans += batch_spans;

        let client = client.clone();
        let endpoint = Arc::clone(&endpoint);
        let gzip = cfg.gzip;
        let counters = Arc::clone(&counters);
        let latencies_ms = Arc::clone(&latencies_ms);

        handles.push(tokio::spawn(async move {
            let _permit = permit;
            if let Some(ms) = send_batch_http(
                &client,
                endpoint.as_ref(),
                gzip,
                body,
                batch_traces,
                batch_spans,
                &counters,
            )
            .await
            {
                let mut guard = latencies_ms.lock().await;
                if guard.len() < 200_000 {
                    guard.push(ms);
                }
            }
        }));
    }

    signal_task.abort();
    for handle in handles {
        let _ = handle.await;
    }

    let elapsed_secs = start.elapsed().as_secs_f64().max(1e-6);
    let acc_spans = counters.accepted_spans.load(Ordering::Relaxed);
    let mut lats = latencies_ms.lock().await.clone();
    let latency = summarize_latencies(&mut lats);

    Ok(LoadReport {
        sent_traces,
        sent_spans,
        accepted_traces: counters.accepted_traces.load(Ordering::Relaxed),
        accepted_spans: acc_spans,
        rejected_spans: counters.rejected_spans.load(Ordering::Relaxed),
        http_2xx: counters.http_2xx.load(Ordering::Relaxed),
        http_4xx: counters.http_4xx.load(Ordering::Relaxed),
        http_5xx: counters.http_5xx.load(Ordering::Relaxed),
        transport_errors: counters.transport_errors.load(Ordering::Relaxed),
        bytes_sent: counters.bytes_sent.load(Ordering::Relaxed),
        elapsed_secs,
        achieved_spans_per_sec: acc_spans as f64 / elapsed_secs,
        latency,
        last_trace_id,
        last_trace_sent_epoch_ms,
        next_offset: next_index,
        thirty_span_trace_ids,
    })
}

struct WorkerResult {
    latencies_ms: Vec<f64>,
    last_trace_id: Option<[u8; 16]>,
    last_trace_sent_epoch_ms: u64,
    max_trace_end: u64,
    thirty_ids: Vec<[u8; 16]>,
}

async fn run_load_templated(
    workload: &Workload,
    cfg: &LoadConfig,
) -> Result<LoadReport, BenchError> {
    let pool_count = if let Some(target) = cfg.target_spans {
        let needed = (target as usize).div_ceil(cfg.batch_spans.max(1));
        needed.clamp(1, cfg.pool_batches.max(1))
    } else {
        cfg.pool_batches.max(1)
    };
    let pool = Arc::new(TemplatePool::build(
        workload,
        cfg.offset,
        cfg.batch_spans,
        pool_count,
    )?);

    let concurrency = cfg.concurrency.max(1);
    let client = build_client(&cfg.headers, cfg.timeout, concurrency)?;
    let counters = Arc::new(SharedCounters::new());
    let seed = workload.seed();

    let (stop_rx, signal_task) = spawn_signal_watcher();

    // Start timing AFTER template pre-encoding finishes.
    let start = Instant::now();
    let deadline = cfg.duration.map(|d| start + d);
    let base_now_ns = now_ns();
    let spread_ns = (cfg.spread_hours.max(0.0) * 3600.0 * 1e9) as u64;
    let endpoint: Arc<str> = Arc::from(cfg.endpoint.as_str());
    let max_lats_per_worker = (200_000 / concurrency).max(512);

    let mut handles = Vec::with_capacity(concurrency);
    for _ in 0..concurrency {
        let pool = Arc::clone(&pool);
        let counters = Arc::clone(&counters);
        let client = client.clone();
        let endpoint = Arc::clone(&endpoint);
        let mut stop_rx = stop_rx.clone();
        let rate = cfg.rate_spans_per_sec;
        let target_spans = cfg.target_spans;
        let offset = cfg.offset;
        let gzip = cfg.gzip;

        handles.push(tokio::spawn(async move {
            let mut lats = Vec::with_capacity(max_lats_per_worker.min(4096));
            let mut last_tid = None;
            let mut last_sent_ms = 0_u64;
            let mut max_trace_end = offset;
            let mut thirty_ids = Vec::new();

            loop {
                if *stop_rx.borrow() {
                    break;
                }
                if let Some(dl) = deadline
                    && Instant::now() >= dl
                {
                    break;
                }

                let batch_seq = counters.next_batch_seq.fetch_add(1, Ordering::Relaxed);
                let (slot, spans_before, traces_before) = pool.slot_for(batch_seq);

                if let Some(target) = target_spans
                    && spans_before >= target
                {
                    break;
                }

                // Open-loop rate pacing: wait until this batch's scheduled send instant.
                if rate > 0.0 && spans_before > 0 {
                    let target_instant =
                        start + Duration::from_secs_f64(spans_before as f64 / rate);
                    if let Some(dl) = deadline
                        && target_instant >= dl
                    {
                        break;
                    }
                    let now = Instant::now();
                    if target_instant > now + Duration::from_micros(200) {
                        tokio::select! {
                            () = tokio::time::sleep_until(tokio::time::Instant::from_std(target_instant)) => {}
                            _ = stop_rx.changed() => {
                                if *stop_rx.borrow() {
                                    break;
                                }
                            }
                        }
                    }
                }

                if *stop_rx.borrow() {
                    break;
                }
                if let Some(dl) = deadline
                    && Instant::now() >= dl
                {
                    break;
                }

                let tpl = &pool.batches[slot];
                let ts_ns = compute_ts_ns(base_now_ns, spread_ns, spans_before, target_spans);

                let first_trace_idx = offset.wrapping_add(traces_before);
                let collect_thirty = counters.thirty_collected.load(Ordering::Relaxed) < 1000;
                let (mut body, tid, thirty) =
                    tpl.instantiate(seed, first_trace_idx, ts_ns, collect_thirty);
                if !thirty.is_empty() {
                    let prev = counters
                        .thirty_collected
                        .fetch_add(thirty.len() as u64, Ordering::Relaxed);
                    if prev < 1000 {
                        thirty_ids.extend(thirty);
                    }
                }
                if gzip {
                    match gzip_bytes(&body) {
                        Ok(gz) => body = gz,
                        Err(_) => {
                            counters.transport_errors.fetch_add(1, Ordering::Relaxed);
                            counters
                                .rejected_spans
                                .fetch_add(tpl.batch_spans, Ordering::Relaxed);
                            continue;
                        }
                    }
                }

                last_tid = Some(tid);
                last_sent_ms = now_ms();
                let trace_end = first_trace_idx.wrapping_add(tpl.batch_traces);
                if trace_end > max_trace_end {
                    max_trace_end = trace_end;
                }
                counters
                    .sent_traces
                    .fetch_add(tpl.batch_traces, Ordering::Relaxed);
                counters
                    .sent_spans
                    .fetch_add(tpl.batch_spans, Ordering::Relaxed);

                if let Some(ms) = send_batch_http(
                    &client,
                    endpoint.as_ref(),
                    gzip,
                    body,
                    tpl.batch_traces,
                    tpl.batch_spans,
                    &counters,
                )
                .await
                    && lats.len() < max_lats_per_worker
                {
                    lats.push(ms);
                }
            }

            WorkerResult {
                latencies_ms: lats,
                last_trace_id: last_tid,
                last_trace_sent_epoch_ms: last_sent_ms,
                max_trace_end,
                thirty_ids,
            }
        }));
    }

    let mut all_lats = Vec::new();
    let mut last_trace_id = String::new();
    let mut last_trace_sent_epoch_ms = now_ms();
    let mut next_offset = cfg.offset;
    let mut thirty_span_trace_ids = Vec::new();

    for handle in handles {
        if let Ok(res) = handle.await {
            all_lats.extend(res.latencies_ms);
            if res.last_trace_sent_epoch_ms >= last_trace_sent_epoch_ms
                && let Some(tid) = res.last_trace_id
            {
                last_trace_sent_epoch_ms = res.last_trace_sent_epoch_ms;
                last_trace_id = hex::encode(tid);
            } else if last_trace_id.is_empty()
                && let Some(tid) = res.last_trace_id
            {
                last_trace_sent_epoch_ms = res.last_trace_sent_epoch_ms;
                last_trace_id = hex::encode(tid);
            }
            if res.max_trace_end > next_offset {
                next_offset = res.max_trace_end;
            }
            for tid in res.thirty_ids {
                if thirty_span_trace_ids.len() < 1000 {
                    thirty_span_trace_ids.push(hex::encode(tid));
                }
            }
        }
    }
    signal_task.abort();

    let elapsed_secs = start.elapsed().as_secs_f64().max(1e-6);
    let acc_spans = counters.accepted_spans.load(Ordering::Relaxed);
    let latency = summarize_latencies(&mut all_lats);

    Ok(LoadReport {
        sent_traces: counters.sent_traces.load(Ordering::Relaxed),
        sent_spans: counters.sent_spans.load(Ordering::Relaxed),
        accepted_traces: counters.accepted_traces.load(Ordering::Relaxed),
        accepted_spans: acc_spans,
        rejected_spans: counters.rejected_spans.load(Ordering::Relaxed),
        http_2xx: counters.http_2xx.load(Ordering::Relaxed),
        http_4xx: counters.http_4xx.load(Ordering::Relaxed),
        http_5xx: counters.http_5xx.load(Ordering::Relaxed),
        transport_errors: counters.transport_errors.load(Ordering::Relaxed),
        bytes_sent: counters.bytes_sent.load(Ordering::Relaxed),
        elapsed_secs,
        achieved_spans_per_sec: acc_spans as f64 / elapsed_secs,
        latency,
        last_trace_id,
        last_trace_sent_epoch_ms,
        next_offset,
        thirty_span_trace_ids,
    })
}
