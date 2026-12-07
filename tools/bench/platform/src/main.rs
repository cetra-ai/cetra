mod corpus;
mod error;
mod rng;
mod sender;
mod template;
mod workload;

use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use clap::{Parser, Subcommand};
use serde::Serialize;

use crate::corpus::Corpus;
use crate::error::BenchError;
use crate::sender::{LoadConfig, now_ns, parse_headers, run_load, send_probe};
use crate::workload::{OtlpDialect, TraceShape, Workload, span_attr_bytes};

#[derive(Debug, Parser)]
#[command(
    name = "cetra-bench-gen",
    version,
    about = "Seeded OTLP/HTTP protobuf load generator for competitor benchmarks"
)]
struct Cli {
    /// Path to pinned oasst2 corpus (`just fetch-corpus`).
    #[arg(
        long,
        env = "CETRA_BENCH_CORPUS",
        default_value = "target/bench-corpus/oasst2-ready-messages.jsonl.gz"
    )]
    corpus: PathBuf,
    /// Deterministic workload seed.
    #[arg(long, default_value_t = 42)]
    seed: u64,
    /// Tokio runtime worker threads (default 2 to avoid stealing CPU from co-located targets).
    #[arg(long, default_value_t = 2)]
    threads: usize,
    /// OTLP attribute dialect (`genai` default; `openllmetry` for Helicone's OTLP parser).
    #[arg(long, value_enum, default_value_t = OtlpDialect::Genai)]
    otlp_dialect: OtlpDialect,
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Inspect generated workload statistics without sending network traffic.
    Inspect {
        #[arg(long, default_value_t = 100)]
        traces: u64,
    },
    /// Send a single trace immediately and print its trace_id and timestamp.
    Probe {
        #[arg(long)]
        endpoint: String,
        #[arg(long = "header")]
        headers: Vec<String>,
        #[arg(long, default_value_t = 0)]
        index: u64,
        #[arg(long, default_value_t = false)]
        gzip: bool,
        #[arg(long, default_value_t = 30)]
        timeout_secs: u64,
    },
    /// Drive OTLP/HTTP protobuf load at a target span rate or up to a target span count.
    Load {
        #[arg(long)]
        endpoint: String,
        #[arg(long = "header")]
        headers: Vec<String>,
        #[arg(long, default_value_t = 0)]
        offset: u64,
        /// Target spans/second. 0 = unthrottled (as fast as possible).
        #[arg(long, default_value_t = 100.0)]
        rate: f64,
        #[arg(long)]
        duration_secs: Option<u64>,
        #[arg(long)]
        target_spans: Option<u64>,
        #[arg(long, default_value_t = 50)]
        batch_spans: usize,
        #[arg(long, default_value_t = 16)]
        concurrency: usize,
        /// Number of pre-encoded protobuf batch templates to cycle through (`0` = unique per-batch encoding).
        #[arg(long, default_value_t = 0)]
        pool_batches: usize,
        #[arg(long, default_value_t = false)]
        gzip: bool,
        /// If > 0, spread trace timestamps across `[now - spread_hours, now]`.
        #[arg(long, default_value_t = 0.0)]
        spread_hours: f64,
        #[arg(long, default_value_t = 30)]
        timeout_secs: u64,
    },
}

#[derive(Debug, Serialize)]
struct InspectReport {
    traces: u64,
    total_spans: usize,
    avg_spans_per_trace: f64,
    chat_traces: u64,
    rag_traces: u64,
    agent_traces: u64,
    thirty_span_traces: u64,
    llm_min_bytes: usize,
    llm_max_bytes: usize,
    non_llm_max_bytes: usize,
}

fn write_json<T: Serialize>(value: &T) -> Result<(), BenchError> {
    let mut out = std::io::stdout().lock();
    serde_json::to_writer(&mut out, value)?;
    writeln!(&mut out)?;
    Ok(())
}

async fn run(cli: Cli) -> Result<(), BenchError> {
    let corpus = Corpus::load(&cli.corpus)?;
    let workload = Workload::new(corpus, cli.seed, cli.otlp_dialect);

    match cli.command {
        Command::Inspect { traces } => {
            let now = now_ns();
            let mut total_spans = 0;
            let mut chat = 0;
            let mut rag = 0;
            let mut agent = 0;
            let mut thirty = 0;
            let mut llm_min = usize::MAX;
            let mut llm_max = 0;
            let mut non_llm_max = 0;
            for i in 0..traces {
                let built = workload.build_trace(i, now);
                total_spans += built.span_count;
                match built.shape {
                    TraceShape::Chat => chat += 1,
                    TraceShape::Rag => rag += 1,
                    TraceShape::Agent => agent += 1,
                }
                if built.span_count == 30 {
                    thirty += 1;
                }
                for ss in &built.resource_spans.scope_spans {
                    for span in &ss.spans {
                        let bytes = span_attr_bytes(span);
                        if span.name == "chat" || span.name == "llm" {
                            llm_min = llm_min.min(bytes);
                            llm_max = llm_max.max(bytes);
                        } else {
                            non_llm_max = non_llm_max.max(bytes);
                        }
                    }
                }
            }
            let report = InspectReport {
                traces,
                total_spans,
                avg_spans_per_trace: total_spans as f64 / traces.max(1) as f64,
                chat_traces: chat,
                rag_traces: rag,
                agent_traces: agent,
                thirty_span_traces: thirty,
                llm_min_bytes: if llm_min == usize::MAX { 0 } else { llm_min },
                llm_max_bytes: llm_max,
                non_llm_max_bytes: non_llm_max,
            };
            write_json(&report)
        }
        Command::Probe {
            endpoint,
            headers,
            index,
            gzip,
            timeout_secs,
        } => {
            let header_map = parse_headers(&headers)?;
            let report = send_probe(
                &workload,
                &endpoint,
                &header_map,
                index,
                gzip,
                Duration::from_secs(timeout_secs),
            )
            .await?;
            write_json(&report)
        }
        Command::Load {
            endpoint,
            headers,
            offset,
            rate,
            duration_secs,
            target_spans,
            batch_spans,
            concurrency,
            pool_batches,
            gzip,
            spread_hours,
            timeout_secs,
        } => {
            if duration_secs.is_none() && target_spans.is_none() {
                return Err(BenchError::InvalidArg(
                    "specify at least one of --duration-secs or --target-spans".to_owned(),
                ));
            }
            let header_map = parse_headers(&headers)?;
            let cfg = LoadConfig {
                endpoint,
                headers: header_map,
                offset,
                rate_spans_per_sec: rate,
                duration: duration_secs.map(Duration::from_secs),
                target_spans,
                batch_spans: batch_spans.max(1),
                concurrency: concurrency.max(1),
                pool_batches,
                gzip,
                spread_hours,
                timeout: Duration::from_secs(timeout_secs),
            };
            let report = run_load(&workload, &cfg).await?;
            write_json(&report)
        }
    }
}

fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();

    let cli = Cli::parse();
    let threads = cli.threads.max(1);
    let rt = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(threads)
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            let _ = writeln!(std::io::stderr(), "error: failed to start runtime: {err}");
            return ExitCode::FAILURE;
        }
    };

    match rt.block_on(run(cli)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            let _ = writeln!(std::io::stderr(), "error: {err}");
            ExitCode::FAILURE
        }
    }
}
