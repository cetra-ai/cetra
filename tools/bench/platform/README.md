# Competitor Benchmark Harness (`tools/bench/platform`)

Reproducible OTLP/HTTP protobuf benchmark suite comparing **cetra** against **Langfuse**, **Laminar**, **Arize Phoenix**, **Opik**, **MLflow GenAI**, **LangWatch**, and **Helicone** on identical hardware, dataset, and self-hosted configurations.

## Components

- **`src/` (`cetra-bench-gen`)**: Deterministic Rust OTLP/HTTP protobuf load generator seeded from the pinned OpenAssistant `oasst2` corpus (`40%` single-span chat, `30%` 3-span RAG, `30%` 5–30-span agent traces, `10–50 KiB` per LLM span).
  - `--pool-batches 0` (default): encodes every batch fresh for unique preloads (`50k` / `1M` spans).
  - `--pool-batches N` (for example `512`): cycles pre-encoded batch templates while patching unique trace IDs, span IDs, and timestamps in place for sustained high-rate holds and live-visibility background traffic.
  - `--otlp-dialect <genai|openllmetry>` (default `genai`): emits OpenLLMetry prompt/completion/association attributes (`Helicone-Session-Id` patched in place in `--pool-batches` mode) for Helicone while keeping the same `oasst2` text and RNG draw order.
- **`setups/`**: Documented self-hosted setups with pinned container digests:
  - `cetra/small.toml`: Small-machine cetra configuration (`2–4 GiB` RAM profile).
  - `cetra-docker/`: Single-container cetra image + Compose definition.
  - `langfuse/docker-compose.yml`: Langfuse `4.86` (web, worker, AI gateway, ClickHouse, Postgres, Redis, MinIO).
  - `laminar/`: Laminar (app server, frontend, ClickHouse, Postgres, Quickwit, RabbitMQ, Valkey + ClickHouse XML configs).
  - `phoenix/docker-compose.yml`: Arize Phoenix `22.0.1` + PostgreSQL 17.
  - `opik/`: Comet Opik `2.4.7` (Java backend, Python backend, frontend, ClickHouse, MySQL, Redis, MinIO, ZooKeeper + ClickHouse XML & Nginx configs).
  - `mlflow/docker-compose.yml`: MLflow `3.18.0` (`--workers 4`) + PostgreSQL 17.
  - `langwatch/docker-compose.yml`: LangWatch (app, workers, Go NLP, LangEvals, ClickHouse with upstream 2g/1-CPU cap lifted, Postgres 16, Redis).
  - `helicone/docker-compose.yml`: Helicone `include-helicone` topology (Jawn API, web, ClickHouse, Postgres 17, MinIO, Redis, Mailhog + init containers).
- **`driver/`**: Python `3.12` benchmark runner (`uv` project, stdlib runtime only; `ruff` + `mypy --strict` dev tools):
  - `bench.py`: Single-tool `smoke`, `run`, `wow`, and `summarize` commands.
  - `run_equal_truemax_600s.py`: Suite 1 — 3-run `600 s` sustained ingest ceiling, half-rate live visibility, `50k`-span core queries, idle memory, and cold startup.
  - `run_equal_1m_suites.py`: Suites 2 & 3 — 3-run `1M`-span settled disk, mixed read+write load, 12-query `limit=500` search matrix, UI/API endpoints, and 4-user concurrency.
  - `run_visibility_sweep.py`: Equal-rate `120 s` burst visibility-lag sweep across `100` to `40,000` spans/s with no visibility timeout (`--timeout-secs 0`).
  - `extended_suite.py`: Standalone `1M`-span search matrix, UI endpoints, and 4-user concurrency runner.
  - `export_site.py`: Export raw Suite 1/2/3 and visibility-sweep JSON runs into validated `website/src/marketing/data/benchmarks.json`.

## Prerequisites

1. Download the pinned OpenAssistant `oasst2` corpus (verified by SHA-256 into `target/bench-corpus/`):

   ```bash
   just fetch-corpus
   ```

2. Build release binaries for `cetra` and `cetra-bench-gen`:

   ```bash
   cargo build --release -p cetra-cli -p cetra-bench-gen
   ```

3. Install Docker Engine with Compose plugin (`docker compose`) and [`uv`](https://docs.astral.sh/uv/).
4. Pull or build the setup images as needed (for the optional `cetra-docker` profile, copy `target/release/cetra` into `tools/bench/platform/setups/cetra-docker/` because its `Dockerfile` copies `cetra` from the build context, then build `cetra-bench:local` from `tools/bench/platform/setups/cetra-docker/`).

## Quick Smoke Check

```bash
uv --project tools/bench/platform/driver run python tools/bench/platform/driver/bench.py smoke cetra --spans 200
```

## Running the Suites

Run one product at a time on an otherwise idle machine.

### Single-Tool Runs (`bench.py`)

```bash
# Sustained ingest + 50k core suite
uv --project tools/bench/platform/driver run python tools/bench/platform/driver/bench.py run cetra \
  --out target/bench-results/run --runs 3

# 1M-span settled disk + search + mixed load (with reusable settled snapshot)
uv --project tools/bench/platform/driver run python tools/bench/platform/driver/bench.py wow cetra \
  --out target/bench-results/wow-1m --runs 3 \
  --snapshot-dir target/bench-snapshots
```

### Suite 1: 600s Sustained Ingest Ceiling & 50k Core Suite (3 runs)

```bash
uv --project tools/bench/platform/driver run python tools/bench/platform/driver/run_equal_truemax_600s.py \
  --tools cetra,langfuse,laminar,phoenix,opik,mlflow,langwatch,helicone \
  --runs 3 \
  --out target/bench-results/equal-truemax-600s
```

Pass `--skip-preload` for ultra-low-throughput platforms (such as Helicone at `~10 spans/s`) to skip the `50k`-span preload and core query phase while still running M1, M2, M5, M7, and M8.

### Suites 2 & 3: 1M-Span Settled, Mixed Load, Search Matrix & 4-User Concurrency (3 runs)

```bash
uv --project tools/bench/platform/driver run python tools/bench/platform/driver/run_equal_1m_suites.py \
  --tools cetra,langfuse,laminar,phoenix,opik,mlflow \
  --runs 3 \
  --snapshots-dir target/bench-snapshots \
  --wow-out target/bench-results/equal-wow-1m \
  --ext-out target/bench-results/equal-extended-1m \
  --limit 500
```

### Equal-Rate 120 s Burst Visibility Sweep (`100` to `40,000` spans/s)

```bash
uv --project tools/bench/platform/driver run python tools/bench/platform/driver/run_visibility_sweep.py \
  --tools cetra phoenix laminar langfuse opik mlflow langwatch helicone \
  --hold-secs 120 \
  --timeout-secs 0 \
  --out-dir target/bench-results/visibility-sweep-120s
```

## Pass / Fail Rules (600 s Hold)

A candidate rate passes the `600 s` sustained ingest hold only when all three hold:

- `0` rejected spans and `0` HTTP `4xx` / `5xx` or transport errors;
- achieved throughput `>= 95%` of the target rate;
- the final trace becomes visible in trace list/detail within `60 s` after the hold completes.

## Driver Checks

```bash
uv --project tools/bench/platform/driver run --frozen ruff check tools/bench/platform/driver
uv --directory tools/bench/platform/driver run --frozen mypy
```
