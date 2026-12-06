---
title: "Replacing seven containers with one Rust binary"
description: "How cetra stores 1M LLM spans in 870 MiB on disk and 86.7 MiB idle RAM using .cetra columnar files, .ctpk payload packs and cetra-query."
date: "2026-12-04"
category: "Architecture"
author: "cetra team"
ogTagline: "WAL to memtable to .cetra + .ctpk content-addressed packs, indexed for 13.5 ms search."
---

Self-hosting a modern LLM observability platform usually means running a miniature distributed system. In our [1M-span benchmark](/blog/1m-span-llm-observability-benchmark/) ([methodology and raw results](/benchmarks/)), Langfuse requires **7 containers** (web, worker, AI gateway, ClickHouse, PostgreSQL, Redis, MinIO), consuming `2.9 GiB` of RAM at idle and `10.7 GiB` on disk for 1 million spans. Laminar also requires **7 containers** (frontend, app server, ClickHouse, PostgreSQL, Quickwit, RabbitMQ, Valkey), settling at `24.0 GiB` on disk and `49.5 s` to restart with 1 million spans loaded.

`cetra` runs the entire platform (OTLP ingestion, normalization, write-ahead log, columnar storage, vectorized SQL engine, online evaluators, alert workers, web UI, and MCP server) inside **one Rust process on one data directory**. At cold start it uses `86.7 MiB` of RAM, settles 1 million spans into `870 MiB` on disk, and restarts in `0.5 s`.

Here is how the storage and query engine works, why getting there meant building a custom columnar layout instead of wrapping SQLite or Parquet, how we test it against power loss and S3 faults, and where the single-binary model draws the line.

## Why general-purpose databases struggle with LLM spans

An observability store has to serve three conflicting access patterns at once:

1. **Append-heavy OTLP bursts with immediate read-after-write.** Developers debugging an agent loop expect to see a trace seconds after a request finishes, not minutes later after a message broker drains.
2. **Narrow analytical scans.** Dashboards and SQL aggregations (`sum(cost_total)`, `approx_percentile_cont(duration_ms, 0.95)`, group by `model`) touch a handful of numeric and dictionary-encoded columns across millions of spans.
3. **Full-text search over huge, repetitive JSON payloads.** A single agentic trace often repeats the same `10 KiB` system prompt, `20` tool definitions, and growing conversation prefix across `30` turns, bloating both disk footprint and inverted indexes unless payloads are deduplicated.

Row stores like PostgreSQL choke on full-text search without specialized indexes and bloat rapidly on multi-kilobyte JSON columns. Conversely, gluing ClickHouse, Quickwit, RabbitMQ, Redis, and MinIO together solves each piece with a separate daemon, adding serialization hops, eventual-consistency visibility lag, and gigabytes of baseline memory.

## Ingest, WAL, and zero-lag live memory

Spans enter `cetra` over OTLP/HTTP (`:8080` or `:4318`) or OTLP/gRPC (`:4317`). Before touching disk, the normalizer (`cetra-otel`) maps incoming conventions into one canonical schema, extracts inline binary media (images, audio) to `media/<project_id>/<sha256>` in the object store, truncates attributes past `8 MiB`, and prices tokens against the built-in model catalog.

Accepted batches then enter an in-process LSM-style pipeline backed by `cetra-column` in-memory batches:

```text
OTLP batch ─▶ normalize ─▶ WAL (CBM1 + fdatasync) ─▶ Active Memtable ─▶ 200 OK
                                                            │
                                          (256 MiB or 120 s) ▼
                                                   L0 .cetra (LZ4)
                                                            │
                                           (compaction pass) ▼
                                     L1 .cetra (Zstd) + .ctpk pack
```

Every table (`spans` and `scores`) has a single WAL writer task performing **group commit**:

- It drains ready batches via `try_recv()` up to `storage.wal.group_max_wait` (default `2 ms`) or `storage.wal.group_max_bytes` (`8 MiB`), serializes each columnar batch as a `CBM1` frame (20-byte header, optional LZ4-block compression, CRC-32C checksum), writes via `write_vectored`, and calls `fdatasync` under default `storage.wal.sync = "always"`.
- In the exact same writer task, the batches are inserted into the active memtable in sequence order and published as a new atomic `Arc` read snapshot **before** `cetra` returns `200 OK`.

Coupling the WAL group commit to the memtable publish gives crash durability and immediate queryability in one step. Even at `21,000 spans/s`, live visibility lag stays at `16.7 ms` (`p95` `29.2 ms`). If ingest ever outpaces flushing past `storage.memtable.hard_limit` (`1 GiB` per table), `cetra` returns `503 Service Unavailable` with `Retry-After` so collectors apply backpressure instead of dropping spans silently.

## Inside `.cetra` and `.ctpk`: why not Parquet?

When an active memtable hits `256 MiB` (`storage.flush.max_bytes`) or `120 s` (`storage.flush.max_age`), a background flusher freezes it and streams **L0 `.cetra`** files (local disk or S3), registering them atomically in `catalog.db` before rotating and deleting covered WAL segments. Background compaction later merges L0 files into **L1 `.cetra`** files paired 1:1 with content-addressed **`.ctpk` payload packs**.

`cetra` does **not** store live data in Apache Parquet. Parquet is great for interchange, but it lacks native support for content-addressed cross-span payload packs, inline byte-trigram posting lists, and O(1)-frame GDPR erasure rewrites. Instead, Parquet is strictly an export format when users run `cetra query --format parquet` or request `Accept: application/vnd.apache.parquet` from the SQL API.

The native `.cetra` + `.ctpk` split solves the conflicting demands of LLM traces directly:

- **PAX row groups and mini-block zone maps (`.cetra`):** Columns are grouped into contiguous hot (`Core`) and wide (`WideRow`) locality groups inside row groups (target `131,072` rows or `64 MiB`), subdivided into `8,192`-row mini-blocks with per-mini-block min/max zone maps and CRC-32C checksums on every frame.
- **Hot Tail + 1-GET cold opens:** Schema metadata, row-group directories, shredded-map metadata, file-level dictionaries (`status`, `model`, `span_kind`, `provider`), and 8-lane SIMD Split-Block Bloom Filters (on `trace_id`, `session_id`, and `user_id`) live in one LZ4-compressed tail. On S3, a cold file opens in a single ranged GET (`192 KiB` default tail hint) without an extra `HEAD` round-trip.
- **Map shredding:** Frequent keys (up to `64` keys per map) in `metadata`, `attributes`, and `resource_attributes` are shredded during L1 compaction into typed sub-columns with presence bitmaps, so filtering on `metadata['repository']` or `metadata['customer']` avoids scanning cold JSON maps.
- **BLAKE3-128 content-addressed payload packs (`.ctpk`):** Standard row-group compression struggles with agentic traces because the same `10 KiB` system prompt and tool definitions repeat across non-adjacent spans and separate row groups. During L1 compaction, external payloads are split via structural JSON and FastCDC chunking, deduplicated by **BLAKE3-128** hash, and packed into `16 KiB`-capped Zstd frames with auto-trained Zstd dictionaries. Repeated instructions, tool schemas, and multi-turn prefixes are stored once per pack instead of once per span, which is the primary reason 1M spans settle into `864.3 MiB` of columnar objects versus `10.7 GiB` on Langfuse and `24.0 GiB` on Laminar.
- **Lazy bucketed UTF-8 byte-trigram indexes with chunk-edge postings (`.ctpk`):** Rather than running an external Quickwit cluster or tokenizing only whitespace-delimited English words, each `.ctpk` pack builds a lazy bucketed UTF-8 byte-trigram posting index over deduplicated chunks, plus explicit chunk-boundary edge postings so a search term split across two adjacent FastCDC chunks is never missed. Queries fetch only the trigram buckets matching the search string, enabling exact ASCII and unspaced CJK `ILIKE` substring search (`13.5 ms` for `"machine learning"`, `52.0 ms` for `"人工智能"`, and `6.4 ms` to prove a miss across 1M spans).

## Two sort orders, derived `traces`, and GDPR rewrites

Time-series dashboards want spans ordered by `start_time`, while opening a single trace in the UI wants all `30` spans of that `trace_id` sitting side by side. `cetra` satisfies both without duplicating payload data:

- **`spans` files** are sliced into contiguous `[min_time, max_time]` windows across files (so time-range scans prune whole files by timestamp) and **sorted by `(trace_id, start_time)` inside each file**. Opening one trace reads a single contiguous mini-block run (`4.3 ms` on 1M spans).
- **`traces` files** are derived deterministically from `spans` files in the same catalog commit (`file_sources` tracking) and **sorted by `(start_time, trace_id)`**, giving trace list pagination (`5.9 ms`) and time-series dashboards a compact pre-aggregated view with zero separate deletion logic.

For GDPR erasure (`user_id` or `trace_id` deletion), pending deletions take effect in memory within seconds via a shared tombstone predicate evaluated during scans. In the background, the deletion rewriter processes L1 `.cetra` + `.ctpk` pairs in streaming `O(1)` row-group and `O(1)` frame memory: 100%-live non-dictionary frames copy verbatim without decompression, mixed frames recompress surviving chunks only, and 0%-live frames are dropped, immediately evicting retired blocks from the in-process read and metadata caches.

## Two SQLite databases and `cetra-query`

Everything in `<data_dir>` stays self-contained:

| Path | Role |
|---|---|
| `LOCK` | Exclusive `flock` ensuring one writer process per data directory |
| `wal/` | Per-table `LWAL` segments (`CBM1` frames) replayed at startup for crash recovery |
| `objects/` | `.cetra` and `.ctpk` files + `media/` blobs (or mirrored to `s3://bucket/prefix` with local 1 MiB CRC-checked `cache/`) |
| `catalog.db` | Storage catalog (`synchronous=FULL`, SQLite WAL): `data_files`, `file_sources`, `staged_objects`, `table_state` (`flushed_seq`), `deletions`, `retention_watermarks` |
| `meta.db` | Server metadata (SQLite): organizations, users, API keys, prompt versions, datasets, evaluators, alert rules |

On top of this sits `cetra-query`, a pure-Rust vectorized SQL and Filter DSL engine. Every read clones one atomic read snapshot and scans live memtables and flushed `.cetra`/`.ctpk` files together, so rows are never read twice or missed during a flush. Memory per query is bounded by a two-level admission controller (`storage.query.max_memory`, default `2 GiB`), spilling `CBM1` frames to `tmp/query/` if a sort or hash aggregation exceeds RAM.

## Testing a custom storage engine for crashes and S3 faults

Writing a custom WAL and columnar format carries an obvious skepticism tax: how do you know a power cut during compaction or a flaky S3 endpoint will not corrupt data?

Rather than relying only on happy-path unit tests, `crates/storage` and `crates/format` run four adversarial harnesses:

- **LazyFS crash-consistency tests:** Runs real ingest and crash-recovery children on a FUSE-backed LazyFS mount that drops unsynced page-cache writes on simulated crashes, catching missing `fsync`/`fdatasync` calls on both data files and parent directories.
- **Property-based model tests (local and S3):** Executes randomized sequences of ingest, flush, compaction, deletion, restart, and concurrent queries against both the real storage engine and a simple in-memory reference model, asserting identical query results after every operation and crash point.
- **S3 fault injection and Toxiproxy chaos tests:** Injects timeouts, mid-stream TCP resets, and partial-upload failures in front of an S3-compatible server to verify atomic catalog registration, orphan staging cleanup, and read-cache integrity.
- **Continuous fuzzing (`cargo-fuzz`):** Fuzzes WAL framing, `.cetra`/`.ctpk` decoders, OTLP normalization, and SQL/Filter DSL parsing; every regression input is committed and replayed on stable in CI.

## Trade-offs and where one binary stops

A single-writer binary is not magic. It makes deliberate trade-offs that you should weigh honestly:

- **Single writer per data directory:** The `LOCK` file enforces one writer process per `cetra` instance. High availability means fast crash recovery (`0.5 s` restart on 1M spans) and S3-backed object storage, not multi-master active-active writes across nodes.
- **Vertical scaling first:** One 6-core machine sustains `40,281 spans/s` (~3.4 billion spans/day) with `16.7 ms` live visibility, and pointing `storage.object_store` at S3 decouples cold retention from local SSD size. That covers the overwhelming majority of teams without distributed-systems ops overhead.
- **When you actually need a cluster:** If you require cross-region active-active write ingestion, multi-node horizontal write sharding above single-host CPU/network limits, or petabyte-scale multi-tenant warehouse federation, a distributed columnar cluster is the right architecture.

> **The design bet:** 95% of teams shipping AI products do not have a petabyte distributed-systems problem. They have a 10–10,000 spans/s observability problem that shouldn't require babysitting ClickHouse, ZooKeeper, Redis, RabbitMQ, and Quickwit.

You can deploy the binary on a single Linux or macOS host, or point `storage.object_store` at an S3-compatible bucket when you want durable object storage off-box. Explore the [self-hosting guide](/self-hosting/) or run the [SQL analytics](/docs/tracing/sql-analytics/) engine on your own traces to see the layout in action.
