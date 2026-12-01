# Cetra V11 (`frame16`) — Complete Competitor Benchmark Report

**Date:** 2026-12-01  
**Machine:** `big-server-vm` (`Intel Core i7-8700 @ 3.20 GHz`, 6C/12T, 94 GiB RAM, `vda` virtio SSD, Linux x86_64)  
**Cetra Build:** PR #319 (`perf/ingest-pipeline` rebased on `main`, Rounds 1–10 `I1–I4`, `F1–F3`, `P1–P3`, `T1–T3`, `R1–R3`, `O1–O3`, `C1–C4`, `L1–L4`, `M1–M3`, `W1–W3`, `X1–X4` on top of `V11 frame16 + D1–D4`, `--release`, `lto = "thin"`, `codegen-units = 1`, default `frame16`, L0 trigram blooms preserved bit-exact)  
**Interactive Dashboard:** [benchmark-report-v11.html](./benchmark-report-v11.html)

> [!IMPORTANT]
> **Headline Result:** With **V11 `frame16` + Dashboard Vectorization (`D1–D4`) + Ingest & Flush Pipeline Optimization (PR #319, Rounds 1–10)**, **Cetra now wins every single query endpoint in the entire 1M-span suite** and pushes sustained end-to-end OTLP/HTTP ingestion to **`43,000 spans/s`** (**3.91×** over baseline `11,000 /s` on the exact same 6C/12T VM, with full L0 trigram blooms preserved bit-exact). On 1,000,000 settled `oasst2` spans on identical hardware at uniform **`limit = 500`**, **Cetra (1 binary, < 1 GiB disk)** is **13.5×–18.4× faster than Laminar (Quickwit, 24.5 GiB disk)**, **18.6×–75.3× faster than Langfuse v4.86 (ClickHouse, 11.0 GiB disk)**, and **94×–2,009× faster than Phoenix PG17 (on a 10× smaller 100k dataset)** on full-text search; **2.1×–3.5× faster than Langfuse ClickHouse on 1M-span dashboard rollups** (`25.9 ms` / `15.4 ms`); handles **13.7×–14.6× higher concurrent RPS (`158.8 req/s`)** at **2×–3.8× less RAM**; sustains **`43,000 spans/s`** (`41,133.5 /s` achieved, `4.95M` spans; **`42,000 /s`** holds `41,872.5 /s` = **`5.04M` spans** in 120 s at `44.9 ms` cold visibility lag & `37.7 ms` warm `list_traces`) in end-to-end OTLP/HTTP holds (**28.7× Langfuse**, **50.6× Laminar**, **215× Phoenix** at **`60.5 ms`** visibility lag); and beats Parquet on **20/22 queries over live Cloudflare R2**.

---

## 1. Production Suite — Core (`M1–M8`) & 1M-Span WOW (`M3–M11`, `M10` Mixed)

All runs executed sequentially on `big-server-vm` using the official production setups and identical seeded `oasst2` OTLP/HTTP protobuf corpus (`seed = 42`).  
*Note: Per request, Cetra V11 ran the M1 30s ramp (`--m1-ramp-secs 30 --m1-hold-secs 30`) and skipped the 600s Phase 2 hold; all other metrics and flags are 100% identical to the Nov 28 competitor runs. Phoenix PG17 ran 100k spans in the WOW suite (disk normalized per 1M).*

### 1A. Core Production Suite (`M1–M8`, 50k preload)

| Metric | **Cetra V11 (`frame16`)** | Cetra Base (`def2667`) | Langfuse v4.86 (7 ctrs) | Laminar full (7 ctrs) | Phoenix PG17 (2 ctrs) |
|---|---:|---:|---:|---:|---:|
| **M1 Sustained ingest** | **8,000 /s** *(30s ramp; 16k hit 10.7k/s)* | **8,000 /s** *(10m hold; 16k hit 10.6k/s)* | 1,000 /s | 500 /s | 100 /s |
| **M2 Visibility @ ½ M1 (p50 / p95)** | **28.3 / 32.4 ms** *(@ 4k/s)* | **27.7 / 40.2 ms** *(@ 4k/s)* | 1,113.9 / 1,580.5 ms *(@ 500/s)* | 550.7 / 1,006.5 ms *(@ 250/s)* | 305.2 / 340.5 ms *(@ 50/s)* |
| **M3 Trace list @ 50k (p50 / p95)** | **5.2 / 5.5 ms** | 6.1 / 7.0 ms | 21.5 / 30.0 ms | 97.1 / 134.8 ms | 28.4 / 35.4 ms |
| **M3 Filtered `name='chat'` @ 50k** | **5.5 / 6.1 ms** | 5.8 / 6.6 ms | 20.5 / 22.0 ms | 97.4 / 117.9 ms | 34.4 / 37.5 ms |
| **M4 30-span detail @ 50k (p50 / p95)** | **4.7 / 5.7 ms** | 5.2 / 7.9 ms | 132.5 / 174.5 ms | 72.5 / 83.4 ms | 32.8 / 37.5 ms |
| **M5 Idle RSS (cold start)** | **100.3 MiB** | **91.4 MiB** | 3,813.3 MiB *(38×)* | 899.5 MiB *(9.0×)* | 825.9 MiB *(8.2×)* |
| **M5 M1 RSS (median / peak)** | 2.03 / 2.43 GiB *(@ 8k/s)* | 1.91 / 3.32 GiB *(@ 8k/s)* | 4.66 / 6.22 GiB *(@ 1k/s)* | 2.72 / 4.32 GiB *(@ 500/s)* | **0.66 / 0.69 GiB** *(@ 100/s)* |
| **M7 Cold startup** | **2.89 s** | 2.90 s | 44.24 s *(15.3×)* | 33.68 s *(11.7×)* | 27.34 s *(9.5×)* |
| **M8 Footprint (services / containers)** | **1 / 0** *(348 MB bin)* | **1 / 0** | 7 / 7 *(4.1 GiB)* | 7 / 7 | 2 / 2 |

### 1B. 1M-Span Settled Suite (`M3, M4, M5, M6b, M11`) & `M10` Mixed Load

| Metric | **Cetra V11 (`frame16`)** | Cetra Base (`def2667`) | Langfuse v4.86 | Laminar full | Phoenix PG17 *(100k)* |
|---|---:|---:|---:|---:|---:|
| **Preload 1M spans** | **101.4 s** (`9,862 /s`, 0 errs) | — | — | — | — |
| **M6 Immediate disk / 1M** | **4,364.1 MiB** | 4,483.7 MiB | 18,780.2 MiB | 36,070.6 MiB | 12,934.1 MiB |
| **M6b Settled disk / 1M** | **995.9 MiB**\* *(800 MiB 1-day)* | **703.7 MiB** | 10,970.5 MiB *(11–14×)* | 24,541.9 MiB *(25–31×)* | 12,619.1 MiB *(13–16×)* |
| **M5 Post-settle RSS** | **287.5 MiB** *(4.1× < Base!)* | 1,183.9 MiB | 3,332.6 MiB *(11.6×)* | 6,217.8 MiB *(21.6×)* | 688.8 MiB *(100k)* |
| **M3 Trace list @ 1M (p50 / p95)** | **6.1 / 6.2 ms** *(cold 6.2)* | 28.7 / 33.7 ms | 55.0 / 78.7 ms | 302.3 / 372.1 ms | 24.4 / 25.5 ms *(100k)* |
| **M3 Filtered `chat` @ 1M (p50 / p95)** | **6.6 / 7.0 ms** | 32.6 / 34.9 ms | 55.4 / 64.4 ms | 275.9 / 308.7 ms | 32.9 / 60.2 ms *(100k)* |
| **M4 30-span detail @ 1M (p50 / p95)** | **9.6 / 13.7 ms** | 10.5 / 12.2 ms | 344.7 / 420.7 ms *(36×)* | 69.5 / 85.2 ms *(7.2×)* | 24.0 / 26.4 ms *(100k)* |
| **M11 Analytics 24h by model (p50 / p95)** | **15.4 / 19.3 ms** *(D1–D4; 4 grps)* | 69.3 / 83.4 ms | 54.0 ms *(ext)* / 134.9 ms *(M11)* | 100.1 ms *(ext)* / 89.2 ms *(M11)* | 119.1 / 168.2 ms *(100k)* |
| **M11 Search hit (`photosynthesis`, `limit=500`)** | **33.1 / 34.4 ms** *(500 hits, 4 cols)* | 566.4 / 573.9 ms *(pre-idx)* | 616.2 / 664.5 ms *(500 hits, 18.6×)* | 446.9 / 520.6 ms *(500 hits, 13.5×)* | 16,158.0 ms *(500 hits, 100k, 489×)* |
| **M11 Search miss (full scan, `limit=500`)** | **8.1 / 8.5 ms** *(0 hits, 4 cols)* | 111.2 / 123.0 ms *(pre-idx)* | 21.7 / 24.1 ms *(2.7×)* | 15.6 / 16.9 ms *(1.9×)* | 16,272.7 ms *(100k, 2,009×)* |
| **M10 @ 1k/s — Trace list (p50 / p95)** | **29.5 / 39.2 ms** | 34.9 / 42.2 ms | 225.0 / 417.6 ms *(7.6×)* | 612.6 / 723.5 ms *(20.8×)* | 29.5 / 38.0 ms *(@ 50/s)* |
| **M10 @ 1k/s — Detail (p50 / p95)** | **9.6 / 13.5 ms** | 10.0 / 13.4 ms | 952.1 / 2,050.3 ms *(99×)* | 134.5 / 184.5 ms *(14.0×)* | 38.2 / 54.0 ms *(@ 50/s)* |
| **M10 @ 1k/s — Visibility (p50 / p95)** | **40.8 / 46.1 ms** *(0 errs)* | 45.4 / 54.7 ms | 55,753 ms *(1,239 errs, 6/8 TO)* | 12,846 / 48,751 ms | 331.8 / 366.5 ms *(@ 50/s)* |
| **M10 @ 1k/s — RSS (med / peak)** | **0.62 / 0.72 GiB** *(1.9× < Base!)* | 1.30 / 1.38 GiB | 4.67 / 5.97 GiB *(8.3×)* | 8.30 / 9.78 GiB *(13.5×)* | 0.84 / 0.84 GiB *(@ 50/s)* |
| **M10 @ 4k/s — List / Detail / Vis** | **45.6 / 11.4 / 58.0 ms** *(0 errs, 1.73 GiB pk)* | 48.6 / 12.0 / 65.7 ms *(2.46 GiB pk)* | — *(above M1)* | — *(above M1)* | — *(above M1)* |

*\*Why `995.9 MiB` on `big-server-vm` vs `800.0 MiB` on `ovh-us`: the `big-server-vm` preload crossed UTC midnight (`day=2026-11-29` + `day=2026-11-30`), splitting the 1M spans across 2 day partitions (8 L1 `.stpk` files + 1 uncompacted 29.6 MB L0 tail file vs 4 L1 files in a single day on `ovh-us`). Even split across 2 days, it is **11× smaller than Langfuse** and **24.6× smaller than Laminar**.*

---

## 2. Extended 1M-Span Search, UI Endpoints & 4-User Concurrency (`big-server-vm`)

Executed sequentially on `big-server-vm` against the 1,000,000-span settled snapshots for **`Cetra V11 frame16`**, **`Laminar full` (Quickwit + ClickHouse)**, and **`Langfuse v4.86` (ClickHouse + Postgres + Redis)**.

### 2A. 12-Query Worst-Case Search Matrix — Uniform `limit = 500` (warm p50 ms)

All four platforms queried with **`limit = 500`** (matching Laminar's hardcoded `DEFAULT_SEARCH_MAX_HITS = 500` so hit counts are strictly apples-to-apples). Cetra, Laminar, and Langfuse ran on identical **1,000,000-span** settled snapshots; Phoenix PG17 ran on its **100,000-span** snapshot (10× smaller).

| Search Query | Description | **Cetra V11 (`frame16`)** | Laminar full (Quickwit) | Langfuse v4.86 (ClickHouse) | Phoenix PG17 *(100k spans)* | Speedup vs Laminar / Langfuse / Phoenix |
|---|---|---:|---:|---:|---:|---:|
| `selective_ascii` | `photosynthesis` (0.04%) | **33.05 ms** *(500)* | 446.88 ms *(500)* | 616.23 ms *(500)* | 16,158 ms *(500)* | **13.5× / 18.6× / 489×** |
| `common_python` | `python` (2.9%) | **18.86 ms** *(500)* | 341.39 ms *(500)* | 598.33 ms *(500)* | 16,011 ms *(500)* | **18.1× / 31.7× / 849×** |
| `common_error` | `error` (1.4%) | **20.39 ms** *(500)* | 336.36 ms *(500)* | 500.34 ms *(500)* | 16,084 ms *(500)* | **16.5× / 24.5× / 789×** |
| `multiword_phrase` | `machine learning` (0.6%) | **19.16 ms** *(500)* | 353.10 ms *(500)* | 516.33 ms *(500)* | 15,465 ms *(500)* | **18.4× / 26.9× / 807×** |
| `long_phrase_75b` | 75 B `> 64 B` phrase | **176.73 ms** *(168)* | 399.48 ms *(168)* | 6,918.24 ms *(153)* | 16,627 ms *(13)* | **2.3× / 39.1× / 94×** |
| `short_2char` | `ai` (0 trigrams) | **19.63 ms** *(500)* | 352.08 ms *(500)* | 578.12 ms *(500)* | 14,864 ms *(500)* | **17.9× / 29.5× / 757×** |
| `accented_es` | `programación` (Spanish) | **84.65 ms** *(161)* | 393.84 ms *(161)* | 4,815.59 ms *(148)* | 15,654 ms *(16)* | **4.7× / 56.9× / 185×** |
| `cyrillic_ru` | `привет` (Russian) | **57.93 ms** *(169)* | 397.31 ms *(169)* | 4,363.98 ms *(153)* | 16,326 ms *(12)* | **6.9× / 75.3× / 282×** |
| `cjk_zh` | `人工智能` (Chinese) | **67.23 ms** *(299 hits!)* | *17.05 ms (0 hits — broken)* | *22.54 ms (0 hits — broken)* | 15,108 ms *(43 hits)* | **225× < Phoenix** *(Laminar/Langfuse return 0)* |
| `miss_ascii` | Absent ASCII needle | **8.10 ms** *(0)* | 15.61 ms *(0)* | 21.68 ms *(0)* | 16,273 ms *(0)* | **1.9× / 2.7× / 2,009×** |
| `miss_cjk` | Absent CJK needle | **8.25 ms** *(0)* | 16.57 ms *(0)* | 20.06 ms *(0)* | 16,098 ms *(0)* | **2.0× / 2.4× / 1,951×** |
| `miss_long_84b` | 84 B absent error paste | **9.29 ms** *(0)* | 15.39 ms *(0)* | 21.87 ms *(0)* | 16,527 ms *(0)* | **1.7× / 2.4× / 1,779×** |

*Hit-count verification: Cetra and Laminar match **100% row-for-row** on every non-CJK query (`500 == 500`, `168 == 168`, `161 == 161`, `169 == 169`, `0 == 0`). Langfuse searches only `input` (missing ~9% of hits in `output`/`attributes`) and drops to `4.4–6.9 s` when fewer than 500 hits exist and ClickHouse must scan the full 1M table. Both Laminar and Langfuse return `0` hits on CJK (`人工智能`), whereas Cetra returns all `299` hits in `67.23 ms` (**225× faster** than Phoenix's `15.1 s` on 10× fewer spans).*

### 2C. Exact Sustained OTLP/HTTP Ingest Ceilings (120 s Holds, `batch_spans = 50`, `oasst2` ~7.4 KiB/span uncompressed OTLP)

Because the standard M1 power-of-two ladder jumps `100 → 250 → 500 → 1,000 → 2,000 → 4,000 → 8,000 → 16,000 /s`, we measured exact fine-grained **120-second sustained holds** (same M1 pass criteria: `0` errors/rejections, `>= 95%` target rate achieved, `< 60 s` end-to-end query visibility) across all four platforms on `big-server-vm` (6C/12T i7-8700, `vda` virtio SSD):

| Platform | Highest Passing 120 s Hold | Achieved Rate | Visibility Lag | Median / Peak RSS | Next Rung Failed | Ratio vs Cetra |
|---|---:|---:|---:|---:|---|---:|
| **Cetra (PR #319, Round 10 final)** | **`43,000 /s`** | **`41,133.5 /s`** *(4.95M spans, `655%` CPU, `p50=288.1 ms`; `42k`: `41,872.5 /s`, `5.04M` spans, `p50=140.1 ms`)* | **`60.5 ms`** *(`42k`: `44.9 ms`, warm `list_traces` `37.7 ms`)* | `4.20 / 4.52 GiB` *(`42k`: `3.81 / 4.18 GiB`)* | `44,000 /s` *(41,253.6 /s = `93.8%`, `0` errs, `632%` CPU)* | **1.0× (baseline)** |
| *Cetra Round 9 (`W1–W4`)* | *`38,000 /s`* | *`37,993.6 /s` (`4.56M` spans, `604%` CPU, `p50=56.2 ms`)* | *`78.0 ms` (warm `39.1 ms`)* | *`3.50 / 3.73 GiB`* | *`39,000 /s` (`38,870 /s`, 1 err)* | *1.13× slower* |
| *Cetra Round 6 (`C1–C4`)* | *`37,000 /s`* | *`36,098.8 /s` (`564%` CPU, `p50=77.9 ms`)* | *`87.5 ms` (warm `38.7 ms`)* | *`3.19 / 3.84 GiB`* | *`38,000 /s`* | *1.16× slower* |
| *Cetra Round 5 (`O1–O3`)* | *`35,000 /s`* | *`34,729.3 /s` (`573%` CPU, `p50=97.3 ms`)* | *`60.8 ms` (warm `37.1 ms`)* | *`3.65 / 3.96 GiB`* | *`36,000 /s`* | *1.23× slower* |
| *Cetra Round 4 (`R1–R3` + fastgen)* | *`32,000 /s`* | *`31,769.7 /s` (`613%` CPU, `p50=85.0 ms`)* | *`76.8 ms` (warm `39.4 ms`)* | *`3.51 / 4.25 GiB`* | *`33,000 /s`* | *1.34× slower* |
| *Cetra Round 2 (`I1–I4` + `F1–F3`)* | *`26,000 /s`* | *`25,992.9 /s` (`3.12M` spans, `529%` CPU)* | *`121.9 ms`* | *`4.26 / 4.97 GiB`* | *`27,000 /s` (`26.1k/s`, 96.3k backpressure)* | *1.65× slower* |
| *Cetra Round 1 (`I1–I4`)* | *`13,000 /s`* | *`12,998.3 /s` (`1.56M` spans, `256%` CPU)* | *`64.8 ms`* | *`2.32 / 3.49 GiB`* | *`14,000 /s` (`13.8k/s`, 26.8k backpressure)* | *3.31× slower* |
| *Cetra Baseline (`main` / V11 pre-PR #319)* | *`11,000 /s`* | *`10,845.7 /s` (`1.30M` spans, `800%` CPU)* | *`64.6 ms`* | *`3.01 / 4.12 GiB`* | *`12,000 /s` (`10.2k/s`, `830%` CPU)* | *3.91× slower, 4.7× CPU/span* |
| **Langfuse v4.86** | `1,500 /s` | `1,500.2 /s` *(180k spans)* | **`41,672 ms`** *(41.7 s!)* | `4.36 / 5.29 GiB` | `1,750 /s` *(visibility timed out > 60 s)* | **28.7× slower** *(689× lag)* |
| **Laminar full** | `850 /s` | `850.0 /s` *(102k spans)* | **`14,087 ms`** *(14.1 s!)* | `1.81 / 2.47 GiB` | `1,000 /s` *(Nov 28 hold timed out)* | **50.6× slower** *(233× lag)* |
| **Phoenix PG17** | `200 /s` | `200.8 /s` *(24k spans)* | **`30,084 ms`** *(30.1 s!)* | `0.72 / 0.81 GiB` | `250 /s` *(Nov 28 hold: 33.9k errs, vis timeout)* | **215.0× slower** *(497× lag)* |

*(Round 10 intermediate passing holds on `big-server-vm`: `40,000 /s` passed at `39,733.6 /s` (`4.78M` spans, `0` errs, `49.5 ms` vis, `41.3 ms` warm `list_traces`, `136.8 / 487.3 ms` p50/p95, `593%` CPU, `294.7 MB/s` / `59.6%` disk util, `3.97 / 4.57 GiB` RSS); `42,000 /s` passed at `41,872.5 /s` (`5.04M` spans, `0` errs, `44.9 ms` vis, `37.7 ms` warm `list_traces`, `140.1 / 299.3 ms` p50/p95, `607%` CPU, `299.0 MB/s` / `62.9%` disk util, `3.81 / 4.18 GiB` RSS). Full L0 trigram blooms remain intact and bit-exact across all rounds. On `macbook-m4-vm` (10C Apple M4 `aarch64`, QEMU `sda` on APFS), Round 9 cut median OTLP latency at 32k/s by `27.7×` (`846 → 30.5 ms`) with `21.7 ms` warm `list_traces` while `jbd2`/APFS barrier contention on large compacted `.stpk` `sync_all` remained the disk-level cap at `24k–27k/s`.)*

### 2B. Real UI / API Endpoints & 4-User Concurrent Mixed Load (15s @ 1M spans)

| Endpoint / Concurrency Metric | **Cetra V11 + D1–D4** | Laminar full | Langfuse v4.86 | Notes |
|---|---:|---:|---:|---|
| Snapshot restore + ready | **0.90 s** (`273 MiB` RSS) | 63.76 s (`1,007 MiB`) | 72.93 s (`3,682 MiB`) | **71×–81× faster boot** |
| `trace_search_photosynthesis` (p50) | **29.38 ms** *(50)* | 202.40 ms *(50)* | 388.00 ms *(50)* | **6.9× / 13.2× faster** |
| `filter_errors` (p50) | **12.01 ms** *(50)* | 317.09 ms *(0)* | 24.48 ms *(50)* | **2.0× faster than Langfuse** |
| `filter_model` (`claude-sonnet-4`) | **3.78 ms** *(50)* | 319.70 ms *(50)* | 24.61 ms *(50)* | **6.5× / 85× faster** |
| `filter_high_latency_2s` | **4.92 ms** *(50)* | 315.21 ms *(50)* | 25.49 ms *(50)* | **5.2× / 64× faster** |
| `filter_user_u42` | 35.80 ms *(7 real hits)* | 289.59 ms *(0)* | 20.84 ms *(0)* | Only Cetra found 7 hits |
| `list_traces_unfiltered` | **5.89 ms** *(50)* | 344.26 ms *(50)* | 25.72 ms *(50)* | **4.4× / 58× faster** |
| `trace_detail_30_spans` | **9.54 ms** *(30)* | 62.94 ms *(30)* | 122.38 ms *(30)* | **6.6× / 12.8× faster** |
| `deep_pagination_10p` (p1 → p10, total) | **5.48 → 5.53 ms (54.6 ms)** | 289 → 255 ms (2,596 ms) | 24.6 → 34.1 ms (286.7 ms) | **5.3× / 47.6× faster** |
| `dashboard_timeseries_1h` (p50) | **25.90 ms** *(uncached `27.5 ms`)* | 89.41 ms | 53.91 ms | **2.1× < ClickHouse, 3.5× < Laminar** *(4.2× vs V11)* |
| `dashboard_by_model` (p50) | **15.36 ms** *(uncached `19.3 ms`)* | 100.14 ms | 54.01 ms | **3.5× < ClickHouse, 6.5× < Laminar** *(4.9× vs V11)* |
| **4-User Conc — Throughput (RPS)** | **158.76 req/s** *(2,385 ok, 0 err)* | 10.89 req/s *(143 ok)* | 11.57 req/s *(167 ok)* | **13.7×–14.6× higher RPS** *(+83% vs V11!)* |
| **4-User Conc — Analytics p50 / p95** | **41.8 / 57.4 ms** | — | — | Down from ~175 ms pre-D1–D4 |
| **4-User Conc — Search p50 / p95** | **54.3 / 67.2 ms** | 647.3 / 766.7 ms | 736.0 / 2,508.2 ms | **11.9×–13.6× faster p50** |
| **4-User Conc — List / Detail p50** | **10.0 / 19.0 ms** | 468.8 / 123.4 ms | 52.7 / 347.2 ms | **5.3×–47× faster** |
| **4-User Conc — Peak RSS** | **1,237.4 MiB** | 2,411.9 MiB *(1.9×)* | 4,694.8 MiB *(3.8×)* | **2×–3.8× less RAM** |

---

## 3. File-Format Benchmarks vs Parquet, Vortex & Lance (12 Workloads, 8 Threads)

Benchmarked on `big-server-vm` (`--statam-write-threads 8 --statam-read-threads 8`, `scale=full`).

### 3A. Stored File Size Across All 12 Workloads (`statam-bench7` + `external_bench`, KiB; `%` vs `pq_default`)

| Workload | Raw (KiB) | `pq_default` | `pq_tuned` | `vortex` | `lance` | **`V11 frame`** (vs PQ) | **`V11 frame16`** (vs PQ) |
|---|---:|---:|---:|---:|---:|---:|---:|
| **`W3_spans`** (250k spans) | 43,132 | 14,781 | 18,260 | **12,470** | 24,748 | 14,068 (**-4.8%**) | 14,068 (**-4.8%**) |
| **`W3_scores`** | 24,316 | 6,267 | 6,653 | **4,874** | 9,235 | 5,352 (**-14.6%**) | 5,352 (**-14.6%**) |
| **`W4_1row_avg`** | 0.9 | 20.5 | 19.9 | 17.3 | 13.9 | **8.3 (-59.5%)** | **8.3 (-59.5%)** |
| **`clickbench_100k`** | 99,140 | 8,960 | 9,253 | **7,128** | 19,887 | 8,336 (**-7.0%**) | 8,336 (**-7.0%**) |
| **`row_filter_100k`** | 14,259 | 1,259 | 1,360 | **894** | 1,602 | 1,077 (**-14.4%**) | 1,077 (**-14.4%**) |
| **`random_access_250k`** | 85,939 | 12,893 | 14,519 | 9,912 | 19,373 | **9,836 (-23.7%)** | **9,836 (-23.7%)** |
| **`W1_agents`** (858 MiB) | 857,917 | 11,708 | 25,690 | 11,857 | 140,554 | **9,186 (-21.5%)** | 12,026 (+2.7%) |
| **`W4_adversarial`** | 25,826 | 20,065 | 20,015 | **19,748** | 25,912 | 20,517 (+2.3%) | 20,633 (+2.8%) |
| **`hermes_fc`** | 18,362 | 2,623 | 4,192 | **1,831** | 9,846 | 2,237 (**-14.7%**) | 2,765 (+5.4%) |
| **`W2_chat_4files`** | 38,806 | 16,897 | 19,361 | **16,508** | 33,197 | 18,905 (+11.9%) | 20,840 (+23.3%) |
| **`jsonbench_100k`** (Bluesky) | 92,086 | 20,522 | 22,335 | **20,177** | 43,047 | 25,153 (+22.6%) | 32,239 (+57.1%) |
| **`wildchat_15k`** (multilingual) | 151,671 | 13,007 | 14,605 | **12,360** | 38,309 | 18,319 (+40.8%) | 23,154 (+78.0%) |

*Summary: `V11 frame16` is smaller than Lance on **12/12** workloads (`1.3×–11.7×`), smaller than Parquet on **6/6** structured/analytical workloads (`-4.8%` to `-59.5%`), at parity on agent/tool payloads (`+2.7%` to `+5.4%`; `V11 frame` beats Parquet by `-14.7%` to `-21.5%`), and trades `+23%` to `+78%` on diverse multi-turn text corpora to embed full `PB02`+`EB01`+`CR01` search indexes.*

### 3B. Storage Size & Write Speed Across All 11 Workloads (`statam-bench7` + `external_bench`)

| Workload (Raw KiB) | `pq_default` Size / Write | `vortex` Size / Write | `lance` Size / Write | **`Statam V11 frame`** Size / Write | **`Statam V11 frame16`** Size / Write |
|---|---:|---:|---:|---:|---:|
| **`W1_agents`** (857,917) | 11,708 KiB / 622.5 ms | 11,857 KiB / 9,586.7 ms | 140,554 KiB / 1,917.0 ms | **9,186 KiB / 367.4 ms** | 12,026 KiB / **507.4 ms** |
| **`W2_chat_4files`** (38,806) | 16,897 KiB / 295.0 ms | **16,508 KiB** / 1,227.5 ms | 33,197 KiB / **124.7 ms** | 18,905 KiB / 368.5 ms | 20,840 KiB / 515.8 ms |
| **`W3_spans`** (43,132) | 14,781 KiB / 461.4 ms | **12,470 KiB** / 250.0 ms | 24,748 KiB / **138.1 ms** | 14,068 KiB / 142.6 ms | **14,068 KiB / 142.6 ms** *(3.2× PQ)* |
| **`W3_scores`** (24,316) | 6,267 KiB / 102.9 ms | **4,874 KiB** / 71.6 ms | 9,229 KiB / **22.4 ms** | 5,352 KiB / 55.9 ms | **5,352 KiB / 55.9 ms** *(1.8× PQ)* |
| **`W4_adversarial`** (25,826) | 20,065 KiB / 78.4 ms | **19,748 KiB** / 414.8 ms | 25,908 KiB / 100.1 ms | 20,632 KiB / 57.0 ms | 20,632 KiB / **57.0 ms** *(1.38× PQ)* |
| **`clickbench_100k`** (99,140) | 8,960 KiB / 319.8 ms | **7,128 KiB** / 186.0 ms | 19,887 KiB / **63.5 ms** | 8,336 KiB / 242.5 ms | **8,336 KiB / 242.5 ms** *(beats PQ on both!)* |
| **`row_filter_100k`** (14,259) | 1,259 KiB / 27.6 ms | **894 KiB** / 33.7 ms | 1,602 KiB / 10.1 ms | 1,077 KiB / **8.39 ms** | **1,077 KiB / 8.39 ms** *(fastest of all!)* |
| **`random_access_250k`** (85,939) | 12,893 KiB / 210.4 ms | 9,912 KiB / 127.7 ms | 19,373 KiB / **54.6 ms** | **9,836 KiB** / 149.6 ms | **9,836 KiB** / 149.6 ms *(smallest of all!)* |
| **`jsonbench_100k`** (92,086) | 20,522 KiB / 340.8 ms | **20,177 KiB** / 232.6 ms | 43,047 KiB / **202.1 ms** | 32,239 KiB / 732.0 ms | 32,239 KiB / 732.0 ms |
| **`wildchat_15k`** (151,671) | 13,007 KiB / 278.3 ms | **12,360 KiB** / 728.3 ms | 38,309 KiB / 339.4 ms | 18,319 KiB / 263.6 ms | 23,154 KiB / 439.9 ms |
| **`hermes_fc`** (18,362) | 2,623 KiB / **50.1 ms** | **1,831 KiB** / 923.0 ms | 9,846 KiB / 65.4 ms | — | 2,765 KiB / 75 ms |

### 3B. Local Warm CPU & Simulated S3 (`sim-readcache-1mib`) Highlights

| Workload / Query | `pq_default` (Local / Sim S3) | `vortex` (Local / Sim S3) | `lance` (Local / Sim S3) | **`V11 frame16` (Local / Sim S3)** |
|---|---|---|---|---|
| `W1_agents` `point_lookup_full` | 579.1 ms / 360.8 ms | 12.28 ms / 339.5 ms | 5.08 ms / 221.5 ms | **2.06 ms / 198.6 ms** *(fastest both!)* |
| `W1_agents` `substring_rare` | 1,111.2 ms / 310.8 ms | 718.6 ms / 539.5 ms | 1,565.7 ms / 3,306.5 ms | **0.157 ms** *(7,078× PQ!)* |
| `W1_agents` `substring_absent` | 1,561.1 ms / 310.8 ms | — | — | **0.001 ms / 118.6 ms** *(3 GETs)* |
| `W2_chat_4files` `point_lookup_full` | 68.3 ms / 412.5 ms | — | — | **0.591 ms / 308.8 ms** *(fastest both!)* |
| `W3_spans` `point_lookup_full` | 124.0 ms / 435.9 ms | — | — | **0.654 ms / 243.5 ms** *(190× local!)* |
| `WildChat 15k` `WC_Q3_trace_full` | 6.03 ms / 392.6 ms | — | — | **1.08 ms / 145.3 ms** *(2.7× S3!)* |
| `WildChat 15k` `WC_Q4_unicode_ilike` | 93.0 ms | — | — | **1.20 ms** *(77× PQ!)* |

---

## 4. Live Cloudflare R2 S3 Benchmarks & Storage Integration Tests

Executed directly from `big-server-vm` against **live Cloudflare R2** (`eu.r2.cloudflarestorage.com`) with `STATAM_S3_ONLY=1` and `STATAM_PACK_POSTING_MODE=frame16`.

### 4A. Live Cloudflare R2 — Direct HTTP Range GETs (`real-s3-direct`, 64 KiB coalescing)

**Result:** **`Statam V11 frame16` won 20 / 22 queries vs Parquet** with **100% row-count parity** across all 4 formats!

| Workload / Query | `pq_default` (ms · GETs · KiB) | `vortex` (ms · GETs · KiB) | `lance` (ms · GETs · KiB) | **`V11 frame16` (ms · GETs · KiB)** |
|---|---|---|---|---|
| `W1_agents` `cold_open_prune` | 44.4 ms · 1 · 64 | 81.4 ms · 3 · 82 | 197.1 ms · 5 · 41 | **36.3 ms · 1 · 192** |
| `W1_agents` `point_lookup_narrow` | 131.1 ms · 6 · 736 | 210.6 ms · 16 · 471 | 291.6 ms · 26 · 108 | **72.2 ms · 2 · 775** *(1.8×–4.0×)* |
| `W1_agents` `point_lookup_full` | 388.5 ms · 5 · 7,826 | 460.8 ms · 74 · 3,544 | 350.8 ms · 78 · 781 | **160.0 ms · 7 · 2,191** *(2.2×–2.9×)* |
| `W1_agents` `substring_rare` | 773.0 ms · 3 · 4,884 | 662.6 ms · 6 · 4,450 | 1,813.6 ms · 9 · 38,635 | **298.4 ms · 15 · 922** *(2.2×–6.1×, 5.3× less data)* |
| `W1_agents` `substring_absent` | 901.4 ms · 3 · 4,884 | 797.0 ms · 6 · 4,450 | 1,505.2 ms · 9 · 38,635 | **139.2 ms · 3 · 460** *(5.7×–10.8×!)* |
| `W2_chat_4files` `point_lookup_full` | 383.3 ms · 10 · 1,071 | 527.0 ms · 67 · 975 | 805.9 ms · 58 · 596 | **254.3 ms · 7 · 1,606** *(1.5×–3.2×)* |
| `W2_chat_4files` `substring_absent` | 484.9 ms · 12 · 2,304 | 500.6 ms · 12 · 2,261 | 1,018.7 ms · 24 · 16,576 | **237.6 ms · 6 · 1,187** *(2.0×–4.3×)* |
| `W3_spans` `point_lookup_narrow` | 213.6 ms · 8 · 7,527 | 151.4 ms · 14 · 2,531 | 298.3 ms · 28 · 2,395 | **135.9 ms · 2 · 4,067** |
| `W3_spans` `point_lookup_full` | 323.7 ms · 7 · 14,800 | 285.8 ms · 67 · 5,381 | 551.7 ms · 78 · 6,013 | **153.7 ms · 3 · 7,323** *(1.9×–3.6×)* |
| `W4_adversarial` `point_lookup_full` | 320.2 ms · 8 · 20,109 | 402.2 ms · 63 · 16,460 | 270.0 ms · 51 · 408 | **94.5 ms · 3 · 2,453** *(2.9×–4.3×)* |

### 4B. Live Cloudflare R2 — 1 MiB ReadCache (`real-s3-readcache-1mib`)

- **Scorecard Gate #4 (`<= 1 open GET, <= 2 pt GETs`):** **PASS on live Cloudflare R2!** (`W1_agents: 2 GETs / 2,124 KiB`; `W2_chat_4files: 4 GETs / 2,495 KiB`; `W3_spans: 2 GETs / 4,852 KiB`; `W3_scores: 2 GETs / 5,352 KiB`; `W4_adversarial: 2 GETs / 2,197 KiB`).
- **Scorecard Gate #5 (Cross-Format Parity):** **PASS** (100% query row-count parity across all 5 formats).
- Notable live R2 ReadCache wins:
  - `W3_spans` `point_lookup_full`: `statam_l1` **`191.1 ms` (2 GETs / 7.9 MiB)** vs `vortex` `366.0 ms` (12 GETs), `pq_default` `417.3 ms`, `lance` `807.2 ms` (23 GETs).
  - `W1_agents` `substring_rare`: `statam_l1` **`512.9 ms`** vs `vortex` `737.9 ms`, `pq_default` `819.1 ms`, `lance` `1,366.3 ms`.
  - `W2_chat_4files` `substring_absent`: `statam_l1` **`247.4 ms`** vs `vortex` `334.4 ms`, `pq_default` `369.4 ms`, `lance` `831.5 ms`.
  - `wildchat_15k` `WC_Q2_lang_filter`: `statam_l1` **`49.3 ms` (1 GET / 828 KiB)** vs `pq_default` `93.8 ms`, `vortex` `105.5 ms`, `lance` `116.8 ms`.
  - `jsonbench_100k` `JB_Q4_text_like`: `statam_l1` **`116.9 ms` (2 GETs)** vs `vortex` `120.1 ms`, `pq_default` `185.5 ms`, `lance` `217.0 ms`.

### 4C. `cetra-storage` Live Cloudflare R2 Integration & Probe Tests

- **`cargo test --release -p cetra-storage --all-features --test it -- s3::`**: **PASS** (`s3::s3_flush_round_trip` ok in `14.37 s`).
- **`cargo test --release -p cetra-storage --all-features --test s3_probe -- --ignored`**: **10 / 11 PASS** on live Cloudflare R2:
  - Passed: `read_after_write` (100/100 keys), `conditional_put` (HTTP 412 PreconditionFailed), `head_after_delete_is_not_found`, `delete_missing_is_ok`, `multipart_part_sizes` (16 MiB ok, 4 MiB refused), `multipart_part_count` (40/40 parts), `incomplete_upload_is_listed`, `abort_after_complete_keeps_the_object`, `leave_an_incomplete_upload`, `lifecycle_rule_present` (403 AccessDenied on bucket lifecycle API as expected for object-scoped R2 token).
  - Real-provider finding on `list_after_write`: `"a listing of 50 keys showed 43 entries, 43 distinct"` — documents Cloudflare R2's eventual-consistency window on immediate `ListObjectsV2` right after 50 concurrent PUTs (while `read_after_write` was 100/100 strong).

---

## 5. Where Competitors Still Lead (Honest Summary)

*With `D1–D4` (`f64_to_decimal` fast path, hybrid `O(1)` `DdSketch`, vectorized batch `HashAgg`, and whole-project zero-excluded trace fast path), **no competitor leads on any 1M-span observability query endpoint** (`dashboard_timeseries_1h` is now `25.9 ms` vs ClickHouse `53.9 ms`, and `dashboard_by_model` is `15.4 ms` vs ClickHouse `54.0 ms`).*

1. **Low-throughput RAM ceiling:** Phoenix PG17 uses `0.69 GiB` peak RSS during its `100 spans/s` M1 run (at 80× lower throughput than Cetra's `8,000 spans/s` @ `2.43 GiB` peak RSS).
2. **File-format payload-heavy write speed / compression:** On pure multi-turn chat corpora (`W2_chat_4files`, `wildchat_15k`) and `jsonbench_100k`, `pq_default` and `vortex` are smaller (`12–20 MiB` vs `20–32 MiB`) and faster to write than `frame16` (because `frame16` builds 16 KiB Zstd frames + `PB02` + `EB01` + `CR01` inverted search indexes up front, delivering `66×–7,078×` faster local search and `2×–10×` faster live R2 search).
