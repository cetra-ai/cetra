# Cetra Benchmark Reports

Living benchmark reports for Cetra's platform, columnar format, and storage engine.

| Report | Scope | Harness |
|---|---|---|
| [`platform.md`](platform.md) | End-to-end competitor benchmarks (`cetra serve` vs Langfuse, Laminar, Arize Phoenix across 600 s true-max ingest, 1M-span WOW, 12-query search matrix, UI endpoints, and 4-user concurrency) | [`tools/bench/platform/`](../../tools/bench/platform/README.md) |
| [`format.md`](format.md) | `cetra-format` & `cetra-storage` S3 (Cloudflare R2 Direct + 1 MiB ReadCache) and local NVMe benchmarks vs Parquet, Vortex, and Lance across 17 workloads, plus `peak_mem_bench`, `ingest_bench`, and `trace_bench` | [`tools/bench/format/`](../../tools/bench/format/README.md) |

## Reproducing & Comparing

- **Format benchmarks:** `just bench-format [suite] [mode]` (e.g., `just bench-format core local` or `just bench-format all r2-direct`)
- **Storage benchmarks:** `just bench-storage [ingest|trace|all]` (`crates/storage/tests/{ingest_bench,trace_bench}.rs`)
- **Platform smoke check:** `just bench-platform-smoke [spans]` (full suites documented in [`tools/bench/platform/README.md`](../../tools/bench/platform/README.md))
- **Branch A/B comparison:** `just bench-compare <base> <head> [suites]` (`tools/bench/compare.py`)

See [`tools/bench/README.md`](../../tools/bench/README.md) for the full 3-layer harness overview. Historical research notes remain under [`docs/research/file-format/`](../research/file-format/) and [`docs/research/statam/`](../research/statam/).
