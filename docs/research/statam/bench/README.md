# Statam Benchmarking Guide & Reproduction Runbook

This directory (`docs/research/statam/bench/`) contains **`statam-bench7`**, the standalone cross-format benchmark suite for **Statam** (`crates/statam`), plus the reproduction methodology and regression-gating protocol used across Statam milestones.

- **Latest benchmark results & optimization history:** [`stage2-benchmark-report.md`](../stage2-benchmark-report.md)
- **Interactive visual summary:** [`bench-summary.html`](../bench-summary.html)
- **Format specification & design:** [`spec-v0.md`](../spec-v0.md)
- **Prior-art analysis:** [`prior-art.md`](../prior-art.md)

---

## 1. Why This Suite Exists & Harness Architecture

Statam targets a single-binary columnar engine that beats Apache Parquet, Vortex, and Lance across LLM observability payloads, wide sparse tables, semi-structured maps, binary blobs, and cloud object-store (S3) range reads. Measuring those trade-offs fairly requires running every format in the same process over identical data and an identical S3 I/O layer.

The repository ships **two complementary benchmark harnesses**:

| Harness | Location | Formats Compared | Dependencies | Purpose |
|---|---|---|---|---|
| **Standalone cross-format suite** (`statam-bench7`) | `docs/research/statam/bench/` | `pq_default`, `pq_tuned`, `pq_cetra`, `vortex`, `lance`, `strata`, `statam_l0`, `statam_l1` | Isolated `[workspace]` (Arrow `58`/`59`/`60`, Parquet `59.3`, Vortex `0.95.0`, Lance `14.0.3`, `object_store` `0.13`/`0.14.2`, sibling `strata-src`) | Full competitive benchmarking across 17 workloads (observability `W1`–`W4`, external Parquet/Vortex/JSONBench/LLM suites `A`–`F`, Lance/Vortex/F3 suites `G`–`L`, and process-wide peak memory), both local CPU and simulated/real S3. |
| **In-workspace regression test** (`statam_bench`) | `crates/statam/tests/statam_bench.rs` + `crates/statam/tests/statam_bench/` | `pq_default`, `pq_tuned`, `pq_cetra`, `statam_l0`, `statam_l1` | Root workspace crates only (no Vortex, Lance, or `strata-src`) | Self-contained 4-workload (`W1`–`W4`) Go/No-Go gate check (`[[test]] name = "statam_bench" test = false`, skipped by default `cargo test` unless explicitly selected). |

**Why `statam-bench7` is its own Cargo workspace:** Vortex `0.95.0` pins Arrow `60.1.0`, Lance `14.0.3` pins Arrow `58.0.0` and `object_store 0.14.2`, while Cetra/Parquet uses Arrow `59.3` and `object_store 0.13`. Isolating `docs/research/statam/bench/` with an empty `[workspace]` table prevents three Arrow majors and competitor dependencies from leaking into `crates/statam` or the root `Cargo.lock` (and keeps `just deny-policy` clean).

---

## 2. Design Principles & Fairness Methodology

Every benchmark in this suite follows strict apples-to-apples rules:

1. **Identical Input Data & Deterministic Seeds:**
   - All synthetic generators use fixed `SmallRng::seed_from_u64(...)` seeds so every format sees the exact same rows, null distributions, and sort order.
   - Real public corpora are pinned by SHA-256 (`~/statam-corpora/SHA256SUMS`) and normalized to identical row counts across formats.
   - Cross-major Arrow conversions (Arrow 59 → Arrow 60 IPC for Vortex, Arrow 59 → Arrow 58 IPC for Lance, Arrow 59 → `cetra_column::Batch` for Statam) are executed **outside** the write timer.

2. **Mandatory Cross-Format & Local/S3 Parity:**
   - Every query checks `check_parity` across all enabled formats. A single row-count discrepancy aborts the benchmark with an error.
   - Every format's S3 result must match its local warm CPU result (`s3_matched == local_matched`), and every measured iteration must match the warmup iteration.
   - Suite G (`blobs_2k`) additionally verifies exact retrieved blob payload byte-count parity across all formats.
   - Real-S3 multi-run loops reject non-deterministic row counts across repeated runs.

3. **No Benchmark Cheating — Each Format Runs Its Best Fair Configuration:**
   - **`pq_default`** (`parquet 59.3`): Parquet v1.0, `ZSTD(3)`, 1,000,000-row row groups, 1 MiB / 20,000-row data pages, Page statistics + Offset Index, dictionary encoding enabled.
   - **`pq_tuned`** (`parquet 59.3`): Parquet v2.0, `ZSTD(3)`, smaller row groups (`128k` on `W1`–`W4`) and `64 KiB` / `8,192`-row pages, Split-Block Bloom Filters (SBBF, 1% FPP) on ID lookup columns, and dictionary disabled on wide/high-cardinality columns.
   - **`pq_cetra`** (`parquet 59.3`): Cetra's production Parquet configuration — Parquet v1.0, `ZSTD(3)`, explicit sorting columns (`trace_id, start_time` for Spans; `created_at` for Scores), 64 MiB / 100,000-row flush caps, targeted dictionary columns, and SBBF Bloom filters (1% FPP).
   - **Parquet read path:** Uses full RG min/max pruning, SBBF Bloom pruning, Page Index (`ColumnIndex` + `OffsetIndex`) `RowSelection` pruning, `RowFilter` predicate pushdown, and true async `AsyncFileReader::get_byte_ranges` on S3.
   - **`vortex`** (`vortex 0.95.0` / `vortex-io 0.95.0`): `BtrBlocksCompressorBuilder::with_compact()`, expression filter and column projection pushdown, `VortexReadAt` with concurrency `16`, and a cancel-safe `SimAsyncBatcher` so concurrent async range reads schedule into a single simulated S3 wave.
   - **`lance`** (`lance-file 14.0.3`): Lance V2.2 (`ConcreteFileVersion::V2_2`), native zero-IPC Arrow 58 query evaluation, two-phase `ReadBatchParams::Indices` random-access `take` for point lookups and Top-K, `CachedFileSize::new(file_len)` to avoid an extra `HEAD` round-trip on open, and `SchedulerConfig::max_bandwidth` on remote S3.
   - **`strata`** (PR #158 reference prototype via sibling `strata-src`): `Zstd(3)`, `point_gap = 256 KiB`, `key_filter_columns += ["trace_id"]` on Scores. Note that Strata's writer uses Rayon across all host CPUs by default, whereas Parquet and Statam default to 1 thread — use `--statam-write-threads` / `--statam-read-threads` for multi-core comparisons and `taskset -c 0` + `STATAM_BENCH_THREADS=1` + `RAYON_NUM_THREADS=1` for strict 1-core head-to-head runs.
   - **`statam_l0` / `statam_l1`**: `WriteProfile::L0Fast` (single self-contained `.statam` file with `L0P2` LZ4 local payload frames and per-frame trigram blooms) and `WriteProfile::L1Compact` (`.statam` + `.stpk` dedup chunk pack on payload workloads, honest `Zstd(3)`, defaulting to V11 `frame16` — 16 KiB Zstd frames with `TS03`/`PB02` postings, `EB01` lazy boundary edge postings, and `CR01` 1-RTT chunk-to-row index; configurable via `STATAM_PACK_POSTING_MODE`).

4. **Warm CPU vs. Cold S3 Separation:**
   - **Local warm CPU:** Files/metadata are opened once, 1 unmeasured warmup execution is run, followed by `N` timed executions reporting **median** and **p95** (`N = 10` at full scale, `5` at quick scale, `5` / `3` in `lance_suites_bench`, overridable via `STATAM_WARM_RUNS`).
   - **S3 (simulated or real):** `evict_all()` and `reset_counters()` run before every cold query so metadata open, index fetches, and data reads are all billed to the query (the one intentional exception is `DL_epoch_s3_cached`, which explicitly measures a 100-batch shuffled training epoch over a shared cache).

---

## 3. Prerequisites & Environment Setup

### Toolchain, System Tools & Build Profile

- **Rust toolchain:** Pinned in [`../../../../rust-toolchain.toml`](../../../../rust-toolchain.toml) (`1.99.1`, Rust edition `2024`).
- **Protobuf compiler (`protoc`):** Building `statam-bench7` requires `protoc` on `PATH` (for `lance-encoding` / `prost-build`), e.g. `sudo apt-get install -y protobuf-compiler` on Debian/Ubuntu or `brew install protobuf` on macOS.
- **Always benchmark in `--release`:** `docs/research/statam/bench/Cargo.toml` configures `[profile.release]` with `lto = "thin"`, `codegen-units = 16`, and `debug = 1` (preserving line tables for `perf record` / flamegraphs without sacrificing runtime speed).

### Sibling `strata-src` Path (Main Checkout vs. Git Worktree)

`docs/research/statam/bench/Cargo.toml` references the internal PR #158 Strata prototype checkout via a relative path:

```toml
strata = { path = "../../../../../strata-src" }
```

Pay attention to where `../../../../../strata-src` resolves depending on where you build:

- **In a git worktree** (`<repo>/.claude/worktrees/<worktree>/docs/research/statam/bench/`): resolves to **`<repo>/.claude/worktrees/strata-src`**.
- **In the main repo checkout** (`<repo>/docs/research/statam/bench/`): resolves to **`<parent-of-repo>/strata-src`** (a sibling directory next to `cetra/`).

Ensure `strata-src` exists (or is symlinked) at that resolved path before building `statam-bench7`. External contributors without the internal `strata-src` checkout (or anyone comparing Statam vs. Parquet only) can run the self-contained in-workspace `statam_bench` harness instead (see [Section 4.6](#46-in-workspace-statam_bench-statam-vs-parquet-only)).

### Unsetting `kache` Runner & Compiler Shims

On developer machines using `kache`, `CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER=kache test-runner` (or the `AARCH64` equivalent) and/or `RUSTC_WRAPPER` may be exported in the shell. Unset them before building or running benchmarks via `cargo run` / `cargo test`, or invoke the compiled binary directly under `./target/release/`:

```bash
# Option A: unset cargo runner / wrapper shims when invoking cargo run / cargo test
env -u CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER \
    -u CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUNNER \
    -u RUSTC_WRAPPER \
    cargo run --release --bin statam-bench7

# Option B: build once, then run the release binary directly (recommended for A/B & perf)
env -u RUSTC_WRAPPER cargo build --release
./target/release/statam-bench7
```

### External Corpora vs. Purely Synthetic Suites

You can run a large portion of the benchmark suite **with zero downloads**:

- **100% synthetic (no external files required):**
  - `statam-bench7` (`W3_spans`, `W3_scores`, `W4_adversarial`, `W4_1row_avg` are always synthetic; `W1_agents` and `W2_chat_4files` automatically fall back to deterministic synthetic generators when `STATAM_SWE_DIR` / `STATAM_OASST2` are unset).
  - `external_bench --suite row-filter` and `--suite random-access`.
  - `lance_suites_bench --suite blobs`, `--suite wide-1000`, `--suite nested`, and `--suite dataloader`.
  - `peak_mem_bench` (`W3_spans` always runs synthetically; `W1_agents` runs when `STATAM_SWE_DIR` is set).
  - In-workspace `statam_bench` (same synthetic fallback as `W1`–`W4`).

- **Real public corpora** (by default looked up under `~/statam-corpora/`; in `external_bench` and `lance_suites_bench`, any missing file causes only that suite to be cleanly skipped with a note in the report):

| Suite / Workload | Default Path | Env Var Override | CLI Flag Override | Source Dataset |
|---|---|---|---|---|
| `W1_agents` (`statam-bench7`, `peak_mem_bench`, `statam_bench`) | *(synthetic fallback if unset)* | `STATAM_SWE_DIR` (directory of `*.parquet`, e.g. `~/statam-corpora/swe`) | — | `nebius/SWE-agent-trajectories` (`train-00000-of-00012.parquet`, `train-00001-of-00012.parquet`) |
| `W2_chat_4files` (`statam-bench7`, `statam_bench`) | *(synthetic fallback if unset)* | `STATAM_OASST2` (e.g. `~/statam-corpora/oasst2-ready-messages.jsonl.gz`) | — | OpenAssistant `oasst2-ready-messages.jsonl.gz` (also accepts uncompressed `.jsonl`) |
| Suite A `clickbench` (`external_bench`) | `~/statam-corpora/hits_1.parquet` | `STATAM_HITS_PARQUET` | `--hits-parquet <path>` | ClickBench `hits_1.parquet` (first 100k rows × 105 cols) |
| Suite D `jsonbench` (`external_bench`) | `~/statam-corpora/bluesky_0001.json.gz` | `STATAM_BLUESKY_JSON` | `--bluesky-json <path>` | ClickHouse JSONBench Bluesky Jetstream (`bluesky_0001.json.gz`, 100k events) |
| Suite E `wildchat` (`external_bench`) | `~/statam-corpora/wildchat_00000.parquet` | `STATAM_WILDCHAT_PARQUET` | `--wildchat-parquet <path>` | `allenai/WildChat-1M` (`wildchat_00000.parquet`, 15k multilingual turns) |
| Suite F `hermes` (`external_bench`) | `~/statam-corpora/hermes_fc.parquet` | `STATAM_HERMES_PARQUET` | `--hermes-parquet <path>` | `NousResearch/hermes-function-calling-v1` (`hermes_fc.parquet`, 1,893 rows) |
| Suite I `fineweb` (`lance_suites_bench`) | `~/statam-corpora/fineweb_edu.parquet` | `STATAM_FINEWEB_PARQUET` | `--fineweb-parquet <path>` | `HuggingFaceFW/fineweb-edu` (`sample/10BT/000_00000.parquet`, 40k rows) |
| Suite K `tpch-bi` (`lance_suites_bench`) | `~/statam-corpora/lineitem.parquet` | `STATAM_LINEITEM_PARQUET` | `--lineitem-parquet <path>` | TPC-H SF1 `lineitem.parquet` (500k rows × 17 cols) |

#### Fetching Public Corpora

- **OpenAssistant `oasst2` (`W2_chat_4files`):** Fetch and SHA-256-verify the pinned corpus (`a9f240c4c77aa1378364f70d37e753c07ba284e247b019d700e1947a0e5da751`) via the root [`justfile`](../../../../justfile#L142-L146):
  ```bash
  # From repository root (downloads into target/bench-corpus/oasst2-ready-messages.jsonl.gz)
  just fetch-corpus
  mkdir -p ~/statam-corpora
  ln -sf "$(pwd)/target/bench-corpus/oasst2-ready-messages.jsonl.gz" ~/statam-corpora/oasst2-ready-messages.jsonl.gz
  ```
- **Other public corpora:** Download the shards listed in the table above from their upstream repositories — Hugging Face datasets (`nebius/SWE-agent-trajectories`, `allenai/WildChat-1M`, `NousResearch/hermes-function-calling-v1`, `HuggingFaceFW/fineweb-edu`), ClickBench (`hits_1.parquet`), ClickHouse JSONBench (`bluesky_0001.json.gz`), and TPC-H SF1 (`lineitem.parquet`) — into `~/statam-corpora/` (with SWE-agent Parquet shards under `~/statam-corpora/swe/`), or point the corresponding CLI flags / environment variables at your local paths. Record checksums in `~/statam-corpora/SHA256SUMS` to keep runs reproducible across machines.

---

## 4. Running the Benchmarks

All commands below assume you are inside `docs/research/statam/bench/` (unless running the in-workspace harness in Section 4.6). First build all release binaries (4 benchmark suites + 2 offline repacking utilities) once:

```bash
cd docs/research/statam/bench
cargo build --release
```

### 4.1 `statam-bench7` (`W1`–`W4` Observability & Go/No-Go Scorecard)

Binary: `./target/release/statam-bench7` (`src/main.rs`)

**CLI flags & format selection:**
- `--statam-write-threads <N>` (default: `1`)
- `--statam-read-threads <N>` (default: `1`)
- Format subset is controlled via `BENCH_FORMATS` (comma-separated subset of `pq_default,pq_tuned,pq_cetra,vortex,lance,strata,statam_l0,statam_l1`; default: all 8 formats).

**Workloads (`W1`–`W4`):**
- `W1_agents`: 20k full / 1.8k quick multi-turn agent spans (56 cols, heavy deduplicatable JSON payloads)
- `W2_chat_4files`: 4 files × 5k full / 450 quick multi-turn chat spans
- `W3_spans`: 250k full / 25k quick narrow telemetry spans (56 cols)
- `W3_scores`: 125k full / 12k quick evaluation scores (24 cols)
- `W4_adversarial`: 10k full / 1.5k quick high-entropy payloads, NaN/`±inf`/`-0.0` floats, 5,000-key dynamic maps
- `W4_1row_avg`: average of 20 single-row L0 flushes
- **Queries:** `cold_open_prune`, `point_lookup_narrow`, `point_lookup_full` (Spans), `filtered_count`, `time_bucket_agg` (Spans), `top_k_list` (Spans), `map_key_lookup`, `substring_rare` (`W1`/`W2`/`W4`), `substring_absent` (`W1`/`W2`/`W4`). Evaluates and prints the **5-Gate Go/No-Go Scorecard**.

### 4.2 `external_bench` (Suites A–F: ClickBench, Row-Filter, Random-Access, JSONBench, WildChat, Hermes)

Binary: `./target/release/external_bench` (`src/bin/external_bench.rs`)

**CLI flags:**
- `--suite <all|clickbench|row-filter|random-access|jsonbench|wildchat|hermes>` (default: `all`)
- `--formats <csv>` — subset of `pq_default,pq_tuned,pq_cetra,vortex,lance,strata,statam_l0,statam_l1` (default: all except `pq_cetra`)
- `--statam-write-threads <N>` (default: `1`), `--statam-read-threads <N>` (default: `1`)
- `--hits-parquet <path>`, `--bluesky-json <path>`, `--wildchat-parquet <path>`, `--hermes-parquet <path>`

**Suites & Queries:**
- **Suite A (`clickbench`):** `hits_1.parquet` (100k × 105 cols) — `CB_Q1`, `CB_Q10`, `CB_Q12`, `CB_Q20`, `CB_Q23_like`, `CB_Q24`, `CB_Q39_range`, `CB_wide_point`.
- **Suite B (`row-filter`):** Parquet's 6-pattern selectivity × clustering matrix (100k × 10 cols) — `RF_pt_0_001pct`, `RF_sel_1pct_unclustered`, `RF_mod_10pct_clustered`, `RF_mod_10pct_unclustered`, `RF_unsel_99pct_unclustered`, `RF_unsel_90pct_clustered`.
- **Suite C (`random-access`):** Vortex's scattered take (250k × 12 cols) — `RA_take_100`, `RA_take_1000`.
- **Suite D (`jsonbench`):** Bluesky Jetstream (100k × 10 cols, shredded `MapUtf8` + `.stpk`) — `JB_Q1_posts`, `JB_Q2_did_pt`, `JB_Q3_map_type`, `JB_Q4_text_like`, `JB_Q5_did_full`.
- **Suite E (`wildchat`):** WildChat-1M (15k × 8 cols, multilingual + Unicode `ILIKE`) — `WC_Q1_model_cnt`, `WC_Q2_lang_filter`, `WC_Q3_trace_full`, `WC_Q4_unicode_ilike`, `WC_Q5_input_absent`.
- **Suite F (`hermes`):** Hermes Function Calling (1,893 × 7 cols, cross-trace `tool_definitions` dedup) — `HF_Q1_cat_cnt`, `HF_Q2_pt_full`, `HF_Q3_tool_like`, `HF_Q4_out_absent`.

### 4.3 `lance_suites_bench` (Suites G–L: Blobs, Wide-1000, FineWeb, Nested, TPC-H, DataLoader)

Binary: `./target/release/lance_suites_bench` (`src/bin/lance_suites_bench.rs`)

**CLI flags:**
- `--suite <all|blobs|wide-1000|fineweb|nested|tpch-bi|dataloader>` (default: `all`)
- `--formats <csv>` — subset of `pq_default,pq_tuned,pq_cetra,vortex,lance,strata,statam_l0,statam_l1` (default: all except `pq_cetra`)
- `--statam-write-threads <N>` (default: `1`), `--statam-read-threads <N>` (default: `1`)
- `--fineweb-parquet <path>`, `--lineitem-parquet <path>`

**Suites & Queries:**
- **Suite G (`blobs`):** 2,000 rows × 6 cols (~362 MiB binary blobs, 50% incompressible / 50% compressible) — `BL_meta_scan`, `BL_take_1`, `BL_take_10`, `BL_take_50`.
- **Suite H (`wide-1000`):** 25,000 rows × 1,000 cols (95% NULL sparse features) — `WD_cold_open`, `WD_narrow_3col`, `WD_point_all_1000`, `WD_take_20_1000`.
- **Suite I (`fineweb`):** 40,000 rows × 10 cols real FineWeb-Edu prose — `FW_score_cnt`, `FW_take_100`, `FW_substr_rare`, `FW_substr_absent`.
- **Suite J (`nested`):** 100,000 rows × 7 cols (`List<i64>`, `List<List<i64>>`, `List<Utf8>`, `Map<Utf8, Utf8>`) — `NS_scan_full`, `NS_filter_map`, `NS_take_100`.
- **Suite K (`tpch-bi`):** 500,000 rows × 17 cols TPC-H `lineitem` (`Date32`, `Decimal128`/`Float64`) — `TP_Q6_filter`, `TP_Q1_scan`, `TP_take_100`.
- **Suite L (`dataloader`):** 100,000 rows × 12 cols, 100 × 256-row shuffled mini-batches — `DL_epoch_local`, `DL_epoch_s3_cached`.

### 4.4 `peak_mem_bench` (Process-Wide Peak Heap & Total Allocations)

Binary: `./target/release/peak_mem_bench` (`src/bin/peak_mem_bench.rs`)

Installs a process-wide atomic `TrackingAllocator` (`#[global_allocator]`) over `std::alloc::System` to accurately capture multi-threaded heap spikes (Peak Delta MiB, Peak Live MiB, Total Alloc MiB) across `W3_spans` (always) and `W1_agents` (when `STATAM_SWE_DIR` is set), covering Write (`1T` and `8T` for Statam) and Read (`full_scan`, `point_lookup`, `substring_search`).

**CLI flags:**
- `--formats <csv>` (default: `pq_cetra,vortex,strata,statam_l0,statam_l1`)

### 4.5 Offline Repacking Utilities (`stpk_repack` & `statam_repack`)

Two helper binaries repack existing benchmark snapshots in place without re-ingesting from OTLP (useful for A/B testing `.stpk` posting modes or upgrading legacy `L0P1`/L1 `.statam` snapshots):

- **`./target/release/stpk_repack`** (`src/bin/stpk_repack.rs`): Offline `.stpk` chunk-pack repacker (`TS02`/`TS03` → `TS03` + `PI01`/`PB02` + `EB01`). Reads `STATAM_PACK_POSTING_MODE` via `PackWriteOptions::default()`, walks `--in-dir` recursively for `*.stpk`, preserves `pack_id`, `chunk_count`, `0..chunk_count` chunk IDs, `EdgeTable` boundary markers, `ChunkHashTable`, and bypass/unindexed frames, and writes repacked `.stpk` files atomically to `--out-dir` (emitting one JSON stats line per pack on stdout).
- **`./target/release/statam_repack`** (`src/bin/statam_repack.rs`): Offline `.statam` repacker for benchmark datasets. Walks `--in-dir` recursively for `*.statam` and writes atomically to `--out-dir`: L1 files use `repack_l1_statam_preserving_packs` (preserving `.stpk` `pack_ids` and chunk refs verbatim), while legacy `L0P1` and current `L0P2` L0 files are rewritten to current `L0P2`.

**CLI flags (both binaries):**
- `--in-dir <dir>` (required)
- `--out-dir <dir>` (required)
- `--threads <N>` (optional, default: `8`)

```bash
# Example: repack a 1M-span snapshot's .stpk packs into frame16 (default) and compare with 64 KiB frame mode
STATAM_PACK_POSTING_MODE=frame16 ./target/release/stpk_repack --in-dir /data/orig --out-dir /data/frame16 --threads 8
STATAM_PACK_POSTING_MODE=frame   ./target/release/stpk_repack --in-dir /data/orig --out-dir /data/frame64k --threads 8
```

### 4.6 In-Workspace `statam_bench` (Statam vs. Parquet Only)

From the repository root (does not require `strata-src`, Vortex, or Lance):

```bash
env -u CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER \
    STATAM_BENCH_SCALE=quick \
    cargo test --release -p cetra-statam --test statam_bench -- --nocapture
```

Set `STATAM_BENCH_SCALE=full` (or unset it) plus `STATAM_SWE_DIR` and `STATAM_OASST2` to run the full real-corpus 4-workload gate check.

### 4.7 Complete Environment Variable Reference

| Variable | Applies To | Default | Effect |
|---|---|---|---|
| `STATAM_PACK_POSTING_MODE` | `statam-bench7`, `external_bench`, `lance_suites_bench`, `peak_mem_bench`, `stpk_repack`, `statam_bench` | `frame16` | Selects `.stpk` posting granularity and frame cap (`frame16`, `frame64`, `frame`, `block16`, `block16_16`, `hybrid`, `chunk`, `chunk16`; invalid/unset falls back to `frame16`). Printed as `Statam Pack Posting Mode` in every report. |
| `STATAM_BENCH_SCALE` | `statam-bench7`, `external_bench`, `peak_mem_bench`, `statam_bench` | `full` | `quick` scales down row counts and warm iterations for fast smoke checks; anything else runs full scale. |
| `BENCH_FORMATS` | The 4 benchmark binaries (`statam-bench7`, `external_bench`, `lance_suites_bench`, `peak_mem_bench`) | per-binary default | CSV list of enabled formats (overridden by `--formats` on `external_bench`, `lance_suites_bench`, and `peak_mem_bench`). |
| `STATAM_WARM_RUNS` | `external_bench`, `lance_suites_bench` | `10`/`5` (`external`), `5`/`3` (`lance`) | Override number of timed warm local CPU iterations. |
| `STATAM_ONLY_QUERY` | `external_bench` | *(unset)* | Run only the named query inside `clickbench`, `row-filter`, or `random-access` (useful for `perf` or A/B isolation). |
| `STATAM_DUMP_STATS` | `statam-bench7`, `external_bench` | *(unset)* | When set (any value), prints per-column/encoding/codec/`.stpk` layout breakdowns (including `posting=` KiB) to `stderr` for `statam_l1`. |
| `STATAM_BENCH_THREADS` | `lance_suites_bench` | Tokio default | Sets `tokio::runtime::Builder::worker_threads(N)` (set `1` with `taskset -c 0` for strict 1-core runs). |
| `STATAM_REAL_S3` | `statam-bench7`, `external_bench`, `lance_suites_bench` | *(unset → `sim`)* | `sim-direct`, `direct` (`raw`), or `readcache` (`read_cache`/`cache`/`1mib`). See [Section 5](#5-simulated-s3-vs-real-s3-benchmarking). |
| `STATAM_S3_PROFILE` | `statam-bench7`, `external_bench`, `lance_suites_bench` | `default` | `wan-garage` (`garage`) switches simulated S3 to the Garage WAN latency/bandwidth profile. |
| `STATAM_S3_ONLY` | `statam-bench7`, `external_bench`, `lance_suites_bench` | `0` | `1`/`true`/`yes` skips warm local CPU timing loops (reports `0.0` local ms) and runs only S3 queries. |
| `STATAM_S3_RUNS` | Real S3 mode | `3` | Max cold repetitions per real-S3 query (auto-capped to `1` when first run `>= 4,000 ms`). |
| `STATAM_S3_TRACE` | Real S3 mode | `0` | `1`/`true`/`yes` prints privacy-safe per-GET byte range & elapsed ms traces to `stderr`. |

### 4.8 Quick Smoke vs. Full-Scale & 1-Core Recipes

```bash
# 1. Quick synthetic smoke run (no external corpora required, ~10-20s)
STATAM_BENCH_SCALE=quick BENCH_FORMATS=pq_cetra,statam_l0,statam_l1 ./target/release/statam-bench7
STATAM_BENCH_SCALE=quick ./target/release/external_bench --suite row-filter --formats pq_tuned,statam_l1
./target/release/lance_suites_bench --suite wide-1000 --formats pq_default,lance,statam_l1

# 2. Full-scale real-corpora run (8W/8R for Statam)
STATAM_SWE_DIR=~/statam-corpora/swe \
STATAM_OASST2=~/statam-corpora/oasst2-ready-messages.jsonl.gz \
    ./target/release/statam-bench7 --statam-write-threads 8 --statam-read-threads 8

./target/release/external_bench --suite all --statam-write-threads 8 --statam-read-threads 8
./target/release/lance_suites_bench --suite all --statam-write-threads 8 --statam-read-threads 8
STATAM_SWE_DIR=~/statam-corpora/swe ./target/release/peak_mem_bench

# 3. Strict 1-core head-to-head (eliminates Tokio/Rayon thread-pool asymmetry across formats)
taskset -c 0 env STATAM_BENCH_THREADS=1 RAYON_NUM_THREADS=1 \
    ./target/release/lance_suites_bench --suite all --statam-write-threads 1 --statam-read-threads 1
```

---

## 5. Simulated S3 vs. Real S3 Benchmarking

Every format's S3 reads go through a single shared [`BenchS3Reader`](src/real_s3.rs) (adapted via `RangeReader` for Statam, `AsyncFileReader`/`ChunkReader` for Parquet, `VortexReadAt` for Vortex, `object_store 0.14` for Lance, and `object_store 0.13` for Strata).

### 5.1 Simulated S3 (`SimulatedS3Reader`)

Implemented in `crates/statam/src/io.rs`, `SimulatedS3Reader` models remote object storage deterministically in memory:

- **Modes:**
  - **1 MiB `ReadCache` (default, `STATAM_REAL_S3` unset):** Mirrors Cetra's production `ReadCache` — aligns every range to `1 MiB` (`S3_CACHE_BLOCK_BYTES = 1 << 20`) blocks in a 256-block LRU cache and coalesces contiguous missing blocks into single range GETs. Concurrent async callers (Vortex/Lance) are micro-batched via `SimAsyncBatcher` so parallel futures land in one wave.
  - **Simulated Direct (`STATAM_REAL_S3=sim-direct`):** Disables the 1 MiB block cache, issues exact HTTP Range GETs coalesced within a `64 KiB` gap (`DIRECT_COALESCE_GAP_BYTES`), and automatically selects the `wan-garage` profile.
- **Wave Latency Model (`simulate_wave_latency_ms`):**
  For each read wave with GET sizes `[L_1, ..., L_k]`, the simulator schedules requests across `C = min(max_concurrent_gets, k)` concurrent streams (with initial dispatch stagger `idx * per_get_overhead_ms` on the first `C` slots, greedy earliest-slot reuse thereafter) and bounds the wave duration below by `rtt + total_bytes / agg_bandwidth`:

  | Profile (`STATAM_S3_PROFILE`) | `rtt_ms` | Aggregate BW | Per-Stream BW | Per-GET Stagger | Max Concurrent GETs |
  |---|---:|---:|---:|---:|---:|
  | `default` *(unset)* | `25.0 ms` | `100 MiB/s` | `40 MiB/s` | `0.0 ms` | `16` |
  | `wan-garage` (`garage`) | `59.0 ms` | `80 MiB/s` | `55 MiB/s` | `7.0 ms` | `16` |

- **Why `s3_gets` and `s3_bytes` matter most:** While simulated latency predicts WAN wall-clock time accurately, `s3_gets` and `s3_bytes` are **100% deterministic integer counters** immune to host jitter. Any regression in coalescing, tail prefetching, or pruning immediately shows up as an exact delta in GETs or bytes.

### 5.2 Real S3 / Cloudflare R2 / Garage / MinIO

To validate against real TLS, TCP slow-start, HTTP keep-alive, and object-store server latency (such as **Cloudflare R2**, **Garage**, or **MinIO**), set `STATAM_REAL_S3` to `readcache` or `direct`:

- **`STATAM_REAL_S3=readcache`:** Real S3 behind a per-reader 1 MiB block-aligned LRU cache with `tokio::sync::watch` single-flight deduplication and up to `16` concurrent HTTP GETs.
- **`STATAM_REAL_S3=direct`:** Zero block cache; coalesces nearby ranges within `64 KiB` (up to `4 MiB` max span) and issues up to `16` concurrent raw HTTP Range GETs.

**Required & optional S3 environment variables:**

| Variable | Required | Default | Notes |
|---|---|---|---|
| `AWS_ENDPOINT_URL` | Yes | — | Path-style addressing is used; plain `http://` is automatically allowed for local MinIO/Garage endpoints. |
| `AWS_ACCESS_KEY_ID` | Yes | — | S3 access key. |
| `AWS_SECRET_ACCESS_KEY` | Yes | — | S3 secret key. |
| `AWS_REGION` | No | `us-east-1` | S3 region. |
| `STATAM_S3_BUCKET` | No | `$CETRA_TEST_S3_BUCKET` or `statam-bench` | Target bucket (must exist). |
| `STATAM_S3_PREFIX` | No | `v1` | Object key prefix (`<prefix>/<sha256-10B>-<len>.bin`). |

Encoded files are uploaded idempotently via SHA-256 content-addressed keys (`HEAD` check skips re-uploading existing matching objects; files `> 16 MiB` use `8 MiB` multipart uploads). Each query runs adaptively `1..=3` cold iterations (`STATAM_S3_RUNS`, dropping to `1` if the first run takes `>= 4,000 ms`) and reports the median wall-clock time.

```bash
# Example: real S3 (Garage / MinIO) in Direct mode, skipping local CPU loops
AWS_ENDPOINT_URL="https://s3.example.com:8443" \
AWS_REGION="garage" \
AWS_ACCESS_KEY_ID="..." \
AWS_SECRET_ACCESS_KEY="..." \
STATAM_S3_BUCKET="statam-bench" \
STATAM_REAL_S3="direct" \
STATAM_S3_ONLY="1" \
    ./target/release/external_bench --suite clickbench --formats pq_tuned,vortex,lance,statam_l1
```

Add `STATAM_S3_TRACE=1` to inspect every exact byte range and HTTP latency on `stderr`.

---

## 6. Per-Milestone Zero-Regression Gate & Back-to-Back A/B Protocol

Every Statam milestone and optimization pass is gated on two tiers of checks: **deterministic hard gates** (must never regress) and **interleaved back-to-back A/B latency verification** (eliminates host noise).

### 6.1 Deterministic Hard Gates

| Metric | Hard Gate Requirement |
|---|---|
| **Cold-open S3 GETs & Hot Tail** | **1 GET per file** on cold open, with Hot Tail `<= 192 KiB` (`DEFAULT_TAIL_HINT = 192 * 1024`; `.stpk` tail hint `256 KiB` `PACK_DEFAULT_TAIL_HINT`, or `384 KiB` `PACK_REMOTE_SMALL_TAIL_HINT` on remote packs `<= 4 MiB`) and cold-open tail `<= 1 MiB` (Gate 4). |
| **S3 GETs & S3 Bytes** | Zero unapproved GET or byte regressions across all workloads (`<= 2` point-lookup GETs/file and fewer S3 bytes than `pq_tuned`/`pq_cetra` in Gate 4). |
| **Stored File Sizes** | Gate 1: `statam_l1` strictly smaller than all 3 Parquet baselines on structured workloads (`W3_spans`, `W3_scores`, `W4_1row_avg`) and `<= +5%` on `W4_adversarial` (note that V11 `frame16` embeds `PB02`+`EB01`+`CR01` inverted search indexes inside `.stpk` on text-heavy workloads; compare `STATAM_PACK_POSTING_MODE=frame` vs `frame16` when measuring raw compression). For zero-wire-change optimization passes, stored bytes must remain **bit-identical (`+0.00%`)** across all workloads. |
| **Write Speed & Read Competitiveness** | Gate 2: `statam_l0` strictly faster than `pq_cetra` on `W1`–`W4`. Gate 3: `statam_l1` faster than Parquet baselines across `W1`–`W3`. |
| **Cross-Format Parity** | Gate 5: 100% row-count parity across every enabled format and between local and S3 runs (zero mismatches). |

### 6.2 Archiving Baseline Binaries & Interleaved Back-to-Back A/B Protocol

Comparing candidate wall-clock milliseconds against numbers recorded in an earlier session is unreliable: CPU frequency scaling, turbo boost thermals, and concurrent VM activity routinely introduce `±3–10%` drift.

Whenever a milestone or optimization pass touches hot paths, follow this protocol:

1. **Archive the baseline release binaries before or alongside your branch** (built from the base commit on the same machine). Tip: export a shared `CARGO_TARGET_DIR` (e.g., `/tmp/statam-bench-target`) across baseline and candidate worktrees so heavy dependencies (Arrow `58`/`59`/`60`, Parquet, Vortex, and Lance) are only compiled once:
   ```bash
   export CARGO_TARGET_DIR=/tmp/statam-bench-target
   BASE_SHA=$(git rev-parse --short HEAD)
   mkdir -p "/tmp/statam-bench-base-${BASE_SHA}"
   (cd docs/research/statam/bench && env -u RUSTC_WRAPPER cargo build --release)
   cp "${CARGO_TARGET_DIR}/release/"{statam-bench7,external_bench,lance_suites_bench,peak_mem_bench} \
      "/tmp/statam-bench-base-${BASE_SHA}/"
   ```

2. **Build and run the candidate release binaries** (reusing the same `CARGO_TARGET_DIR` so only `cetra-statam` and the benchmark binary recompile), checking all deterministic hard gates first (parity, file sizes, S3 GETs, S3 bytes, 1-GET cold open `<= 192 KiB`).

3. **Trigger interleaved A/B whenever any latency delta exceeds `+5%`:**
   If **any** read or write latency on any workload appears slower than the baseline by **`> +5%`**, do **not** dismiss it as host noise and do **not** chase a phantom regression before confirming it. Run the archived baseline binary (`A`) and the candidate binary (`B`) **interleaved back-to-back (`A, B, A, B, A, B`)** on the same quiet host, isolating the suite/query and pinning cores for 1-core queries:

   ```bash
   BASE_BIN="/tmp/statam-bench-base-${BASE_SHA}/external_bench"
   CAND_BIN="${CARGO_TARGET_DIR:-docs/research/statam/bench/target}/release/external_bench"

   for round in 1 2 3; do
     echo "=== Round ${round}: BASE (A) ==="
     taskset -c 0 env STATAM_ONLY_QUERY=CB_Q24 \
       "$BASE_BIN" --suite clickbench --formats statam_l1 --statam-write-threads 1 --statam-read-threads 1
     echo "=== Round ${round}: CAND (B) ==="
     taskset -c 0 env STATAM_ONLY_QUERY=CB_Q24 \
       "$CAND_BIN" --suite clickbench --formats statam_l1 --statam-write-threads 1 --statam-read-threads 1
   done
   ```

4. **Decision rule:**
   - Compute the median across the 3 `A` runs vs. the 3 `B` runs.
   - If the interleaved A/B delta is still **`> +5%`**, treat it as a real regression: profile with `perf record --call-graph dwarf` (symbols are already present via `debug = 1`) and fix it before merging, or explicitly document the intentional trade-off in the milestone report.
   - If the delta disappears under interleaved A/B, record the A/B numbers in your verification summary to prove the initial drift was host noise.
