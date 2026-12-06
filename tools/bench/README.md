# Cetra Benchmark Harnesses (`tools/bench/`)

Cetra's benchmarks are organized into three layers under `tools/bench/` (plus `cetra-storage` integration benchmarks in `crates/storage/tests/`):

| Layer | Location | Purpose |
|---|---|---|
| **Platform** | [`platform/`](platform/README.md) | End-to-end `cetra serve` vs Langfuse, Laminar, and Arize Phoenix (`cetra-bench-gen` load generator, Docker Compose `setups/`, Python 3.12 `driver/` suites, and `export_site.py` site JSON exporter). |
| **Format** | [`format/`](format/README.md) | Standalone Cargo workspace (`cetra-format-bench`) comparing `cetra-format` against Parquet, Vortex, and Lance across local NVMe, simulated/real S3 (`core_bench`, `external_bench`, `lance_suites_bench`), and peak heap (`peak_mem_bench`). |
| **Compare** | [`compare.py`](compare.py) | Reusable multi-ref comparison & regression harness: builds each ref in an isolated git worktree + `CARGO_TARGET_DIR`, verifies distinct binary SHA-256 digests, runs under `MemoryMax`, and emits `comparison.json` + `comparison.md`. |

## Quick Commands (`just`)

```bash
# 1. Fetch the pinned OpenAssistant oasst2 corpus into target/bench-corpus/
just fetch-corpus

# 2. Columnar format benchmarks (suite: core|external|lance|peak_mem|all; mode: local|r2-direct|r2-cache)
just bench-format core local

# 3. Storage engine benchmarks (which: ingest|trace|all)
just bench-storage all

# 4. Fast local cetra serve benchmark smoke test
just bench-platform-smoke 200

# 5. Compare two git refs across benchmark suites (isolated worktrees + target dirs)
just bench-compare origin/main HEAD format-local,storage

# 6. Lint, type-check, and unit-test benchmark tooling (manual, outside `just check`)
just check-bench
```

Living benchmark reports live in [`docs/benchmarks/`](../../docs/benchmarks/README.md).
