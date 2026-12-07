---
title: "Benchmarking LLM observability at 1M spans"
description: "Reproducible 1M-span benchmark comparing cetra, Langfuse, Laminar and Phoenix across ingest throughput, search latency, disk and memory."
date: "2026-12-05"
category: "Benchmarks"
author: "cetra team"
ogTagline: "40,281 spans/s ingest, 13.5 ms 1M-span search, 870 MiB disk and 86.7 MiB idle RAM."
---

LLM traces do not behave like HTTP access logs. A single agent turn carries multi-kilobyte message arrays, tool schemas, reasoning traces, and repeated system prompts across dozens of spans. When an observability stack accepts spans over OTLP, buffers them through queues, writes them into ClickHouse or PostgreSQL, and updates a full-text index, ingest backpressure and search latency show up fast once you cross a few hundred spans per second or a million stored spans.

We ran a reproducible head-to-head benchmark on **2 December 2026** comparing [cetra](/benchmarks/) against [Langfuse](/compare/langfuse/), [Laminar](/compare/laminar/), and [Arize Phoenix](/compare/phoenix/) on the same 6-core machine and the same 1 million spans. Every configuration, harness script, and raw measurement lives in [`tools/bench/platform`](https://github.com/cetra-ai/cetra/tree/main/tools/bench/platform) on GitHub so you can inspect the methodology or rerun the suite yourself.

## Testbed, corpus, and pass criteria

Each product ran alone on an otherwise idle Linux x86_64 VM (`Intel Core i7-8700`, 6 cores / 12 threads, `94 GiB` RAM, virtio SSD) in its documented self-hosted setup. All numbers below are medians of three runs.

| Product | Version tested | Self-hosted deployment |
|---|---|---|
| `cetra` | `main` (`4888448`, tested `4bcb79d`), release | 1 process, no containers |
| Langfuse | `4.86` | 7 containers: web, worker, AI gateway, ClickHouse, Postgres, Redis, MinIO |
| Laminar | `2026-11-28` (`sha256:d2457055`) | 7 containers: app server, frontend, ClickHouse, Postgres, Quickwit, RabbitMQ, Valkey |
| Phoenix | `22.0.1` | 2 containers: Phoenix, Postgres 17 |

To avoid synthetic repetition bias while keeping span sizes realistic, `cetra-bench-gen` generates OTLP/HTTP protobuf payloads (50 spans per request) seeded with `42` from the **OpenAssistant `oasst2`** (Apache-2.0) corpus, averaging roughly `7.4 KiB` per span.

For sustained ingest, passing a candidate rate over a `600 s` hold required three conditions at once:

1. Zero rejected spans and zero HTTP/transport errors.
2. Achieved send rate at least `95%` of the target rate.
3. The final trace written during the hold became visible in the trace-list API within `60 s`.

## Sustained ingest and the 1,500 spans/s visibility cliff

Sustained ingest measures the highest rung each stack clears over `600 s` without dropping spans or falling behind on indexing:

| Metric | cetra | Langfuse | Laminar | Phoenix |
|---|---|---|---|---|
| Top sustained ingest (`600 s`) | `40,281 spans/s` | `1,000 spans/s` | `500 spans/s` | `150 spans/s` |
| Live visibility lag (at half top rate) | `16.7 ms` (`21,000/s`) | `1,111 ms` (`500/s`) | `522 ms` (`250/s`) | `326 ms` (`75/s`) |
| Post-hold final trace visibility | `94.2 ms` | `1,121 ms` | `1,180 ms` | `603 ms` |
| Failed next rung | `43,000 spans/s` (`92.3%`, 0 errors) | `1,250` & `1,500/s` (visibility > `60 s`) | `750` & `850/s` (visibility > `60 s`) | `200 spans/s` (`174` errors, > `60 s`) |

Because `cetra` appends accepted batches to its write-ahead log (`fdatasync`) and live memtable before returning `200 OK`, ingestion and visibility are coupled by design rather than decoupled behind an asynchronous broker. The `120 s` equal-rate visibility sweep (with visibility timeout disabled) shows where asynchronous queues diverge under burst load:

| Target rate (`120 s` hold) | cetra | Langfuse | Laminar | Phoenix |
|---|---|---|---|---|
| `500 spans/s` | `12.2 ms` (`0` err) | `994 ms` (`0` err) | `633 ms` (`0` err) | `114 s` (`22,549` err) |
| `1,000 spans/s` | `14.8 ms` (`0` err) | `1,149 ms` (`0` err) | `35.5 s` (`0` err) | `116 s` (`87,837` err) |
| `1,500 spans/s` | `13.6 ms` (`0` err) | `41.9 s` (`0` err) | `1m 54s` (`0` err) | Rejected (`146k` err) |
| `20,000 spans/s` | `24.0 ms` (`0` err) | `312 s` (`22,345` err) | `11m 03s` (`0` err) | Rejected (`188k` err) |
| `40,000 spans/s` | `28.7 ms` (`0` err) | `283 s` (`22,882` err) | `12m 58s` (`0` err) | Rejected (`208k` err) |

At `1,500 spans/s`, `cetra` surfaces new traces in `13.6 ms`, whereas Langfuse takes `41.9 s` to drain through Redis and its worker into ClickHouse, Laminar takes `1m 54s` through RabbitMQ, and Phoenix saturates with `145,838` (`146k`) errors at `305.4 spans/s` achieved. Even at `40,000 spans/s` (`38,340.8 spans/s` achieved), `cetra` stays at `28.7 ms` with zero errors.

## Browsing, concurrency, and full-text search on 1M spans

Once `1,000,000` spans are ingested and settled on disk, we benchmark single-client reads, a 4-user mixed workload (`15 s` of list, detail, search, and dashboard calls), and full-text queries capped at `500` results:

| Operation on 1M spans | cetra | Langfuse | Laminar | Phoenix |
|---|---|---|---|---|
| Trace list, first page | `5.9 ms` | `27.1 ms` | `271.6 ms` | `24.3 ms` |
| Trace detail (`30` spans) | `4.3 ms` | `152.7 ms` | `67.0 ms` | `24.1 ms` |
| Dashboard breakdown by model | `17.3 ms` | `51.8 ms` | `89.7 ms` | `1,053 ms` |
| 4-user concurrency throughput | `179 req/s` | `10.9 req/s` | `11.1 req/s` | `1.03 req/s` (`4` err/run) |
| 4-user peak stack memory | `1,132 MiB` | `4,096 MiB` | `2,393 MiB` | `885 MiB` (at `1.03 req/s`) |
| Search `"machine learning"` (`0.6%`) | `13.5 ms` (`500` hits) | `541 ms` (`500` hits) | `353 ms` (`500` hits) | Timed out (`> 120 s`) |
| Search `"photosynthesis"` (`0.04%`) | `37.0 ms` (`500` hits) | `591 ms` (`500` hits) | `412 ms` (`500` hits) | Timed out (`> 120 s`) |
| Search `"人工智能"` (Chinese) | `52.0 ms` (`299` hits) | `19.6 ms` (`0` hits) | `17.4 ms` (`0` hits) | Timed out (`> 120 s`) |
| Search missing word (`0` hits) | `6.4 ms` (`0` hits) | `20.9 ms` (`0` hits) | `16.4 ms` (`0` hits) | Timed out (`> 120 s`) |

Two search details stand out in the data:

- **Unspaced CJK queries:** Both ClickHouse's token index (Langfuse) and Quickwit's default tokenizer (Laminar) split on word boundaries and returned `0` hits for `"人工智能"` in `19.6 ms` and `17.4 ms`. Because `cetra` indexes raw UTF-8 byte trigrams inside its payload packs, it returned all `299` matching spans in `52.0 ms` (and ruled out a non-existent Chinese phrase in `6.4 ms`).
- **Concurrency scaling:** On the 4-user mixed workload, `cetra` handles `178.68 req/s` (`179 req/s`) in `1,131.5 MiB` peak memory, compared with `10.89 req/s` (`4.0 GiB` peak) on Langfuse and `11.14 req/s` (`2.3 GiB` peak) on Laminar. Phoenix averaged `1.03 req/s` with `4` search timeouts per run because PostgreSQL lacked a full-text index on span attributes.

## Disk, memory, and cold restart footprint

Separating hot analytical columns, content-addressed payload packs, and SQLite metadata inside one process removes the baseline memory overhead of running ClickHouse, JVM/Node runtimes, Redis/Valkey, RabbitMQ, and MinIO side by side:

| Footprint metric (1M spans) | cetra | Langfuse | Laminar | Phoenix |
|---|---|---|---|---|
| Idle memory (cold start) | `86.7 MiB` | `2.9 GiB` (`2,921 MiB`) | `835 MiB` | `525 MiB` |
| Settled memory (1M spans) | `151 MiB` | `2.8 GiB` (`2,888 MiB`) | `964 MiB` | `633 MiB` |
| Disk on 1M spans (settled) | `870 MiB` | `10.7 GiB` (`10,965 MiB`) | `24.0 GiB` (`24,542 MiB`) | `8.6 GiB` (`8,844 MiB`) |
| Cold start (empty) | `2.8 s` | `43.7 s` | `33.8 s` | `27.1 s` |
| Restart with 1M spans | `0.5 s` (`0.48 s`) | `47.3 s` | `49.5 s` | `31.9 s` |

On settled disk, `cetra` uses `869.8 MiB` total (`864.3 MiB` compressed columnar objects with embedded UTF-8 byte-trigram posting indexes and bloom filters, `3.3 MiB` `catalog.db`, `2.2 MiB` `meta.db`, `0.0 MiB` WAL). By comparison, Langfuse settles at `10,965.3 MiB` (`7,675.1 MiB` MinIO blobs + `3,161.2 MiB` ClickHouse data + `84.4 MiB` ClickHouse logs + `45.1 MiB` Postgres + `0.2 MiB` Redis), and Laminar settles at `24,541.9 MiB` (`17,500.0 MiB` Quickwit index + `3,535.8 MiB` Valkey dump + `3,110.6 MiB` ClickHouse data + `329.5 MiB` ClickHouse logs + `66.2 MiB` Postgres). See [replacing seven containers with one Rust binary](/blog/replacing-seven-containers-with-one-rust-binary/) and [how cetra's storage engine works](/docs/concepts/how-cetra-works/) for why those numbers diverge.

## Where other tools led and honest caveats

Benchmarks that omit inconvenient runs are useless for engineering decisions. Three caveats from our `2026-12-02` run are published directly alongside the headline numbers:

1. **Lower peak memory at low ingest rates:** During its `600 s` hold at `150 spans/s`, Phoenix peaked at `723 MiB` RAM (and `885 MiB` during the 4-user concurrency test at `1.03 req/s` with `4` search errors/run). `cetra` reached `5.3 GiB` peak RSS during its `40,281 spans/s` hold and `1.1 GiB` during 4-user concurrency at `179 req/s`. If you run tiny volumes on a memory-constrained box, tune `cetra`'s memtable and query budgets rather than leaving the `8 GiB` server defaults.
2. **Variance near the `42,000 spans/s` ceiling:** Two of three `600 s` runs for `cetra` passed at `40,281` and `40,753 spans/s` with zero errors, while the second run achieved `39,497 spans/s` (`94.0%`, just under the `95%` pass threshold, with zero errors). A `600 s` hold at the `40,000 spans/s` target passed cleanly (`38,879 spans/s`, `97.2%`, zero errors, `56.4 ms` visibility).
3. **User-ID filter matches:** `cetra-bench-gen` emits standard OpenTelemetry `enduser.id` on every trace. On the `filter-user` test over `1M` spans, neither Langfuse (`20.1 ms`, `0` matches) nor Laminar (`277.3 ms`, `0` matches) promoted `enduser.id` into their top-level user column over default OTLP ingest, whereas `cetra` returned all `7` matching traces in `77.2 ms`.

## Reproduce every number

To run the same benchmark on your own Linux host with Docker Compose, Rust, and `uv` installed:

```bash
# 1. Download the pinned OpenAssistant oasst2 corpus
just fetch-corpus

# 2. Build cetra and the OTLP/HTTP load generator in release mode
cargo build --release -p cetra-cli -p cetra-bench-gen

# 3. Suite 1: 600 s sustained ingest and visibility lag (3 runs)
uv --project tools/bench/platform/driver run python tools/bench/platform/driver/run_equal_truemax_600s.py \
  --tools cetra,langfuse,laminar,phoenix \
  --runs 3 \
  --out target/bench-results/equal-truemax-600s

# 4. Suites 2 and 3: 1M settled disk, mixed load, search and 4-user concurrency (3 runs)
uv --project tools/bench/platform/driver run python tools/bench/platform/driver/run_equal_1m_suites.py \
  --tools cetra,langfuse,laminar,phoenix \
  --runs 3 \
  --snapshots-dir target/bench-snapshots \
  --wow-out target/bench-results/equal-wow-1m \
  --ext-out target/bench-results/equal-extended-1m \
  --limit 500

# 5. Equal-rate 120 s burst visibility sweep (100 to 40,000 spans/s, no visibility timeout)
uv --project tools/bench/platform/driver run python tools/bench/platform/driver/run_visibility_sweep.py \
  --tools cetra phoenix laminar langfuse \
  --hold-secs 120 \
  --timeout-secs 0 \
  --out-dir target/bench-results/visibility-sweep-120s
```

Inspect the interactive charts, per-run min/max/p95 ranges, and visibility curve on the [benchmarks page](/benchmarks/).
