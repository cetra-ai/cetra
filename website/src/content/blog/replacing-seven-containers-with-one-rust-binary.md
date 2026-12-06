---
title: "Replacing seven containers with one Rust binary"
description: "How cetra stores 1M LLM spans in 870 MiB on disk and 86.7 MiB idle RAM using .statam columnar files, .stpk payload packs and cetra-query."
date: "2026-12-04"
category: "Architecture"
author: "cetra team"
ogTagline: "WAL to memtable to .statam + .stpk content-addressed packs, indexed for 13.5 ms search."
---

Self-hosting a modern LLM observability platform usually means running a miniature distributed system. In our [1M-span benchmark](/benchmarks/), Langfuse requires **7 containers** (web, worker, AI gateway, ClickHouse, PostgreSQL, Redis, MinIO), consuming `2.9 GiB` of RAM at idle and `10.7 GiB` on disk for 1 million spans. Laminar also requires **7 containers** (frontend, app server, ClickHouse, PostgreSQL, Quickwit, RabbitMQ, Valkey), settling at `24.0 GiB` on disk and `49.5 s` to restart with 1 million spans loaded.

`cetra` runs the entire platform — OTLP ingestion, normalization, write-ahead log, columnar storage, vectorized SQL engine, online evaluators, alert workers, web UI, and MCP server — inside **one Rust process on one data directory**. At cold start it uses `86.7 MiB` of RAM, settles 1 million spans into `870 MiB` on disk, and restarts in `0.5 s`.

Here is how the storage and query engine works, and why getting there meant building a custom columnar layout instead of wrapping SQLite or general-purpose Parquet files.

## Why general-purpose databases struggle with LLM spans

An observability store has to serve three conflicting access patterns at once:

1. **Append-heavy OTLP bursts with immediate read-after-write.** Developers debugging an agent loop expect to see a trace seconds after a request finishes, not minutes later after a message broker drains.
2. **Narrow analytical scans.** Dashboards and SQL aggregations (`sum(cost_total)`, `approx_percentile_cont(duration_ms, 0.95)`, group by `model`) touch a handful of numeric and dictionary-encoded columns across millions of spans.
3. **Full-text search over huge, repetitive JSON payloads.** A single agentic trace often repeats the same `10 KiB` system prompt and `20` tool definitions across `30` turns, bloating both disk footprint and inverted indexes unless payloads are deduplicated.

Row stores like PostgreSQL choke on full-text search without specialized indexes and bloat rapidly on multi-kilobyte JSON columns. Conversely, gluing ClickHouse, Quickwit, RabbitMQ, Redis, and MinIO together solves each piece with a separate daemon, adding serialization hops, eventual-consistency visibility lag, and gigabytes of baseline memory.

## Ingest, WAL, and zero-lag live memory

Spans enter `cetra` over OTLP/HTTP (`:8080` or `:4318`) or OTLP/gRPC (`:4317`). Before touching disk, the normalizer (`cetra-otel`) maps incoming conventions into one canonical schema, extracts inline binary media (images, audio) to `media/<project_id>/<sha256>` in the object store, truncates attributes past `8 MiB`, and prices tokens against the built-in model catalog.

Accepted batches then enter an in-process LSM-style pipeline backed by `cetra-column` in-memory batches:

```text
OTLP batch ─▶ normalize ─▶ WAL (CBM1 + fdatasync) ─▶ Active Memtable ─▶ 200 OK
                                                            │
                                          (256 MiB or 120 s) ▼
                                                   L0 .statam (LZ4)
                                                            │
                                           (compaction pass) ▼
                                     L1 .statam (Zstd) + .stpk pack
```

Every table (`spans` and `scores`) has a single WAL writer task performing **group commit**:

- It drains ready batches via `try_recv()` up to `wal.group_max_wait` (default `2 ms`) or `wal.group_max_bytes` (`8 MiB`), serializes each `cetra-column` batch as a `CBM1` frame (20-byte header, optional LZ4-block compression, CRC-32C checksum), writes via `write_vectored`, and calls `fdatasync` under default `storage.wal.sync = "always"`.
- In the exact same writer task, the batches are inserted into the `active` memtable in `seq` order and published as a new atomic `ReadState` (`Arc` snapshot) **before** `cetra` sends `200 OK`.

Coupling the WAL group commit to the memtable publish gives crash durability and immediate queryability in one step. Even at `21,000 spans/s`, live visibility lag stays at `16.7 ms` (`p95` `29.2 ms`). If ingest ever outpaces flushing past `memtable.hard_limit` (`1 GiB` per table), `cetra` returns `503 Service Unavailable` with `Retry-After` so collectors apply backpressure instead of dropping spans silently.

## Inside `.statam` and `.stpk`: why not Parquet?

When an active memtable hits `256 MiB` (`flush.max_bytes`) or `120 s` (`flush.max_age`), a background flusher freezes it and streams **L0 `.statam`** files (local disk or S3), registering them atomically in `catalog.db` before rotating and deleting covered WAL segments. Background compaction later merges L0 files into **L1 `.statam`** files paired 1:1 with content-addressed **`.stpk` payload packs**.

`cetra` does **not** store live data in Apache Parquet. Parquet lacks native support for content-addressed payload packs, inline byte-trigram posting lists, and O(1)-frame GDPR erasure rewrites. Instead, Parquet is strictly an export format when users run `cetra query --format parquet` or request `Accept: application/vnd.apache.parquet` from the SQL API.

The native `.statam` + `.stpk` split solves the conflicting demands of LLM traces directly:

- **PAX row groups and mini-block zone maps (`.statam`):** Columns are grouped into contiguous `Core` + `WideRow` locality groups inside row groups (target `131,072` rows or `64 MiB`), subdivided into `8,192`-row mini-blocks with per-mini-block min/max zone maps and CRC-32C checksums on every frame.
- **Hot Tail + 1-GET cold opens:** Schema metadata, row-group directories, shredded-map metadata, file-level dictionaries (`DT01` for `status`, `model`, `span_kind`, `provider`, etc.), and 8-lane SIMD Split-Block Bloom Filters (`BF01`/`BF02` on `trace_id`, `session_id`, and `user_id`) live in an LZ4-compressed Hot Tail (`footer_size`). On S3, a cold file opens in a single ranged GET (`192 KiB` default tail hint) without an extra `HEAD` round-trip.
- **Map shredding:** Frequent keys (up to `64` keys per map) in `metadata`, `attributes`, and `resource_attributes` are shredded during `L1Compact` into typed sub-columns with presence bitmaps, so filtering on `metadata['repository']` or `metadata['customer']` avoids scanning cold JSON maps.
- **BLAKE3-128 payload deduplication (`.stpk`):** External payloads in L1 `spans` files are split via structural JSON / FastCDC chunking and deduplicated through a `ChunkHashTable` keyed by **BLAKE3-128** hashes, packed into `16 KiB`-capped Zstd frames (`frame16`) with auto-trained Zstd dictionaries. Repeated system instructions, tool schemas, and multi-turn conversation prefixes are stored once per pack instead of once per span — the primary reason `1M` spans settle into `864.3 MiB` of columnar objects versus `10.7 GiB` on Langfuse and `24.0 GiB` on Laminar.
- **Lazy bucketed UTF-8 byte-trigram indexes (`.stpk`):** Rather than maintaining an external Quickwit cluster or tokenizing only whitespace-delimited English words, each `.stpk` pack builds a lazy bucketed UTF-8 byte-trigram posting index (`TS03` + `PB02`) plus chunk-boundary edge postings (`EB01`). Queries only fetch the trigram buckets matching the search string, enabling exact ASCII and unspaced CJK `ILIKE` substring matching (`13.5 ms` for `"machine learning"`, `52.0 ms` for `"人工智能"`, and `6.4 ms` to prove a miss across 1M spans).

## Two sort orders, derived `traces`, and GDPR rewrites

Time-series dashboards want spans ordered by `start_time`, while opening a single trace in the UI wants all `30` spans of that `trace_id` sitting side by side. `cetra` satisfies both without duplicating payload data:

- **`spans` files** are sliced into contiguous `[min_time, max_time]` windows across files (so time-range scans prune whole files by `min_time`/`max_time`) and **sorted by `(trace_id, start_time)` inside each file**. Opening one trace reads a single contiguous mini-block run (`4.3 ms` on 1M spans).
- **`traces` files** are derived deterministically from `spans` files in the same catalog commit (`file_sources` tracking) and **sorted by `(start_time, trace_id)`**, giving trace list pagination (`5.9 ms`) and time-series dashboards a compact pre-aggregated view with zero separate deletion logic.

For GDPR erasure (`user_id` or `trace_id` deletion), pending deletions take effect in memory within seconds via a shared tombstone predicate (`covered_predicate`) evaluated during scans. In the background, the deletion rewriter processes L1 `.statam` + `.stpk` pairs in streaming `O(1)` row-group and `O(1)` frame memory: 100%-live non-dictionary frames copy verbatim without decompression, mixed frames recompress surviving chunks only, and 0%-live frames are dropped, immediately evicting retired blocks from `ReadCache` and `MetadataCache`.

## Two SQLite databases and `cetra-query`

Everything in `<data_dir>` stays self-contained:

| Path | Role |
|---|---|
| `LOCK` | Exclusive `flock` ensuring one writer process per data directory |
| `wal/` | Per-table `LWAL` segments (`CBM1` frames) replayed at startup for crash recovery |
| `objects/` | `.statam` and `.stpk` files + `media/` blobs (or mirrored to `s3://bucket/prefix` with local 1 MiB CRC-checked `cache/`) |
| `catalog.db` | Storage catalog (`synchronous=FULL`, SQLite WAL): `data_files`, `file_sources`, `staged_objects`, `table_state` (`flushed_seq`), `deletions`, `retention_watermarks` |
| `meta.db` | Server metadata (SQLite): organizations, users, API keys, prompt versions, datasets, evaluators, alert rules |

On top of this sits `cetra-query`, a pure-Rust vectorized SQL and Filter DSL engine. Every read clones one `ReadState` `Arc` snapshot and scans live memtables and flushed `.statam`/`.stpk` files together — so rows are never read twice or missed during a flush. Memory per query is bounded by a `GlobalPool` and `ScopedPool` admission controller (`query.max_memory`, default `2 GiB`), with `FairSpill` spilling `CBM1` frames to `tmp/query/` if an `ExternalSort` or `HashAgg` exceeds RAM.

You can deploy the resulting binary on a single Linux or macOS host, or point `storage.object_store` at an S3-compatible bucket when you want durable object storage off-box. Explore the [self-hosting guide](/self-hosting/) or run the [SQL analytics](/docs/tracing/sql-analytics/) engine on your own traces to see the layout in action.
