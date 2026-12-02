# Cetra V11 (`frame16`) — Complete Competitor Benchmark Report (Equal-Runs 3× Campaign)

**Date:** 2026-12-02  
**Machine:** `big-server-vm` (`Intel Core i7-8700 @ 3.20 GHz`, 6C/12T, 94.3 GiB RAM, `vda` virtio SSD, Linux x86_64)  
**Cetra Build:** `4bcb79d` (PR #329 `perf/traces-l0-visibility` on top of PR #327 pure-Rust LZ4, PR #319 ingest pipeline Rounds 1–10, `V11 frame16`, and `D1–D4` dashboard vectorization; `--release`, `lto = "thin"`, `codegen-units = 1`, full L0 trigram blooms preserved bit-exact)  
**Interactive Dashboard:** [benchmark-report-v11.html](./benchmark-report-v11.html)

> [!IMPORTANT]
> **Headline Result (3× Repeated Equal-Runs Campaign, All 4 Platforms at Full 1M Spans):** Across three fresh, strictly equal benchmark suites on `big-server-vm` (3 repeated trials per platform per suite, identical `fastgen` 600 s sustained holds, identical 1,000,000-span `oasst2` settled snapshots — including **Phoenix PG17 at full 1,000,106 spans**):
> - **600 s Sustained Ingest (`M1`):** Cetra holds **`40,281 spans/s`** median achieved (`39,497–40,753 /s`, `42,000 /s` target, `0` errors) — **`40.3×` Langfuse v4.86** (`1,000 /s`), **`80.6×` Laminar full** (`500 /s`), and **`268.4×` Phoenix PG17** (`150 /s`).
> - **Live Visibility (`M2 @ ½ M1`):** Cetra delivers **`16.7 ms` p50 / `29.2 ms` p95** at **`21,000 spans/s`** — **`66.5×` faster than Langfuse** (`1,111 ms` @ `500/s`), **`31.3×` faster than Laminar** (`522 ms` @ `250/s`), and **`19.5×` faster than Phoenix** (`326 ms` @ `75/s`).
> - **1M-Span Settled Footprint (`M6b` / `M5`):** **`869.8 MiB` on disk** (single UTC day, `151.1 MiB` idle RSS) — **`10.2×` smaller than Phoenix PG17** (`8,844 MiB`), **`12.6×` smaller than Langfuse** (`10,965 MiB`), and **`28.2×` smaller than Laminar** (`24,542 MiB`).
> - **1M-Span Queries & Mixed Load (`M3/M4/M11/M10`):** Cetra wins **every single endpoint** — `M3` list **`5.9 ms`**, `M4` 30-span detail **`4.3 ms`** (**`35.5×` < Langfuse**, **`15.6×` < Laminar**, **`5.6×` < Phoenix**), `M11` analytics **`16.4 ms`** (**`3.1×` < ClickHouse**, **`67.1×` < Phoenix**), and `M10` mixed `@ 1,000/s` visibility **`9.8 ms`** (**`147.7×` < Langfuse**, **`2,175×` < Laminar**).
> - **1M-Span Extended Search (`limit = 500`) & 4-User Concurrency:** **`178.7 req/s`** concurrent throughput (`0` errs, `1.10 GiB` peak RSS — **`16.4×` Langfuse**, **`16.0×` Laminar**, **`173.5×` Phoenix**), **`11.2×–26.2×` faster than Laminar Quickwit** and **`16.0×–86.4×` faster than Langfuse ClickHouse** on full-text search (while Phoenix times out at `> 120 s` on all 12 queries and both Laminar & Langfuse return `0` hits on CJK).
> - **Live Cloudflare R2 Object Storage:** Statam `V11 frame16` beats Parquet on **20 / 22** direct R2 queries and passes Scorecard Gate #4 (`<= 1 open GET, <= 2 pt GETs`).

---

## Methodology (Equal-Runs 3× Protocol)

All four platforms were benchmarked sequentially in complete isolation on `big-server-vm` (`6C/12T i7-8700`, `94.3 GiB` RAM, virtio SSD) using official production deployments and the seeded `oasst2` OTLP/HTTP protobuf corpus (`seed = 42`):

1. **Suite 1 — Equal 600 s True-Max Core (`2026-12-01-equal-truemax-600s`):** Every platform first ran 600 s failed-rung probes above its ceiling (`43,000 /s` Cetra; `1,500` & `1,250 /s` Langfuse; `850` & `750 /s` Laminar; `200 /s` Phoenix) using the identical `fastgen` load generator (`batch_spans = 50`), followed by **3 independent full runs** at its true 600 s maximum (pass bar: `0` errors/rejections, `>= 95%` target achieved, `< 60 s` visibility), plus `M2` (`@ ½ M1`), 50k unique `src.orig` preload `M3`/`M4`/`M6`, `M5` idle RSS, `M7` cold startup, and `M8` footprint.
2. **Suite 2 — Equal 1M-Span Settled WOW (`2026-12-01-equal-wow-1m`):** **3 independent snapshot restores** per platform from settled **1,000,000-span** `src.orig` snapshots (`1,000,002` spans for Cetra/Langfuse/Laminar; **`1,000,106` spans for Phoenix PG17**), measuring `M5` post-settle RSS, `M6b` settled disk, `M3` trace list, `M4` 30-span detail, `M11` 24h analytics & search, and `M10` mixed read+write (`1,000/s` for Cetra/Langfuse/Laminar, `4,000/s` stress for Cetra, `50/s` for Phoenix).
3. **Suite 3 — Equal 1M-Span Extended Search, UI Endpoints & 4-User Concurrency (`2026-12-01-equal-extended-1m`):** **3 independent snapshot restores** per platform on the same 1M-span snapshots, executing the 12-query multilingual worst-case search matrix at uniform **`limit = 500`** (matching Laminar's hardcoded `DEFAULT_SEARCH_MAX_HITS = 500`), real UI/API filter & rollup endpoints, 10-page deep pagination, and 4-worker mixed concurrency for 15 s.

All values below are **3-trial medians** with **`p50 / p95`** and **`(min–max)` trial spreads**.

---

## 1. Suite 1 — Core Production & Equal 600 s True-Max (`M1–M8`, 3× Runs)

| Metric (3× median, `(min–max)` spread) | **Cetra (`4bcb79d`)** | Langfuse v4.86 (7 ctrs) | Laminar full (7 ctrs) | Phoenix PG17 (2 ctrs) | Ratio vs Cetra |
|---|---:|---:|---:|---:|---|
| **M1 True Max (600 s target)** | **`42,000 /s`** *(2/3 passed)*\* | `1,000 /s` *(3/3)* | `500 /s` *(3/3)* | `150 /s` *(3/3)* | **42× / 84× / 280×** |
| **M1 Achieved rate (600 s)** | **`40,281 /s`** *(39,497–40,753, `0` errs)* | `1,000.0 /s` *(1,000–1,000)* | `500.0 /s` *(500–500)* | `150.1 /s` *(150.1–150.1)* | **40.3× / 80.6× / 268.4×** |
| **M1 Next rung failed (600 s)** | `43,000 /s` *(39,693/s, `0` errs, `82.8 ms` vis)* | `1,250 /s` & `1,500 /s` *(vis > 60 s)* | `750 /s` & `850 /s` *(vis > 60 s)* | `200 /s` *(174 errs, vis > 60 s)* | — |
| **M1 Post-600 s visibility lag** | **`94.2 ms`** *(83.6–98.4)*† | `1,120.6 ms` *(1,044–1,186)* | `1,179.5 ms` *(950–1,920)* | `603.4 ms` *(386–8,568)* | **11.9× / 12.5× / 6.4×** |
| **M1 RSS (med / peak)** | `4.64 / 5.30 GiB` *(5.23–5.31 GiB pk)* | `4.76 / 6.08 GiB` *(5.94–6.21)* | `2.74 / 4.22 GiB` *(4.11–4.70)* | **`0.67 / 0.71 GiB`** *(0.70–0.82)* | Phoenix @ 268× lower rate |
| **M2 Live Visibility (`@ ½ M1`, p50)** | **`16.7 ms`** *(16.0–17.4 @ 21k/s)* | `1,110.8 ms` *(1,004–1,368 @ 500/s)* | `522.4 ms` *(521–990 @ 250/s)* | `326.0 ms` *(301–366 @ 75/s)* | **66.5× / 31.3× / 19.5×** |
| **M2 Live Visibility (`@ ½ M1`, p95)** | **`29.2 ms`** *(20.6–57.4 @ 21k/s)* | `1,452.1 ms` *(1,241–1,575)* | `1,038.6 ms` *(972–1,283)* | `614.8 ms` *(577–873)* | **49.7× / 35.6× / 21.1×** |
| **M3 Trace list @ 50k (p50 / p95)** | **`3.3 / 3.5 ms`** *(p50 2.8–8.2)* | `20.0 / 22.2 ms` *(19.7–20.5)* | `97.1 / 109.8 ms` *(97.1–101.4)* | `27.5 / 34.9 ms` *(26.8–36.8)* | **6.1× / 29.4× / 8.3×** |
| **M3 Filtered `chat` @ 50k (p50 / p95)** | **`4.2 / 4.7 ms`** *(p50 4.0–4.4)* | `21.4 / 26.5 ms` *(19.9–21.4)* | `94.7 / 101.7 ms` *(93.5–95.1)* | `31.1 / 34.1 ms` *(30.4–48.1)* | **5.1× / 22.5× / 7.4×** |
| **M4 30-span detail @ 50k (p50 / p95)** | **`6.1 / 7.5 ms`** *(p50 5.9–6.2)* | `136.6 / 170.8 ms` *(133.7–137.8)* | `73.5 / 98.3 ms` *(72.6–83.7)* | `25.7 / 29.9 ms` *(25.7–38.6)* | **22.4× / 12.0× / 4.2×** |
| **M5 Idle RSS (cold start)** | **`86.7 MiB`** *(86.4–87.8)* | `2,920.7 MiB` *(2,615–2,930)* | `835.2 MiB` *(830–1,004)* | `524.8 MiB` *(525–854)* | **33.7× / 9.6× / 6.1×** |
| **M7 Cold startup (total)** | **`2.79 s`** *(2.74–2.88 s)* | `43.66 s` *(41.87–54.55 s)* | `33.78 s` *(33.17–37.64 s)* | `27.11 s` *(24.32–29.65 s)* | **15.7× / 12.1× / 9.7×** |
| **M8 Footprint (services / ctrs)** | **`1 / 0`** *(1 binary)* | `7 / 7` | `7 / 7` | `2 / 2` | **Single binary** |

*\*Transparency note on Cetra M1 run 2:* At the `42,000 /s` 600 s target (`23.7M–24.5M` spans ingested per hold), runs 1 & 3 passed (`40,281 /s` and `40,753 /s`, `0` errors), while run 2 achieved `39,496.5 /s` (`94.04%`, `0` errors) — `403 /s` short of the harness's `95%` (`39,900 /s`) threshold.  
*†Post-hold visibility note:* At `40,000 /s` (non-saturated 600 s hold, `23.34M` spans, `654` active L0s), Cetra's post-hold visibility measured **`56.4 ms`** (`38,879 /s` achieved, `0` errors, down from `154–266 ms` prior to PR #329); at the fully CPU-saturated `42,000 /s` 600 s ceiling, post-hold visibility was `83.6–98.4 ms` (`94.2 ms` median) while live `M2` @ `21,000 /s` stayed **`16.7 ms` p50 / `29.2 ms` p95** across all 3 runs (`< 60 ms` on every single run).

---

## 2. Suite 2 — Equal 1M-Span Settled WOW (`M3, M4, M5, M6b, M11, M10`, 3× Runs)

All four platforms restored from settled **1,000,000-span** `oasst2` snapshots (`1,000,002` spans for Cetra, Langfuse, Laminar; **`1,000,106` spans for Phoenix PG17** — zero extrapolation).

| Metric (1M spans, 3× median, `(min–max)`) | **Cetra (`4bcb79d`)** | Langfuse v4.86 | Laminar full | Phoenix PG17 *(full 1M!)* | Ratio vs Cetra |
|---|---:|---:|---:|---:|---|
| **M6b Settled disk / 1M** | **`869.8 MiB`** *(1-day)* | `10,965.3 MiB` | `24,541.9 MiB` | `8,844.4 MiB` | **12.6× / 28.2× / 10.2×** |
| **M5 Post-settle RSS @ 1M** | **`151.1 MiB`** *(148.2–153.3)* | `2,888.3 MiB` *(2,888–3,231)* | `964.1 MiB` *(880–969)* | `632.5 MiB` *(504–663)* | **19.1× / 6.4× / 4.2×** |
| **M3 Trace list @ 1M (p50 / p95)** | **`5.9 / 6.6 ms`** *(p50 5.9–6.0, cold 7.1)* | `27.1 / 35.2 ms` *(26.4–27.4)* | `271.6 / 313.5 ms` *(270.9–281.5)* | `24.3 / 29.9 ms` *(24.2–25.3)* | **4.6× / 46.0× / 4.1×** |
| **M3 Filtered `chat` @ 1M (p50 / p95)** | **`6.2 / 6.5 ms`** *(p50 6.1–6.3)* | `27.9 / 32.5 ms` *(26.4–37.2)* | `280.0 / 369.0 ms` *(276.3–288.8)* | `215.6 / 244.0 ms` *(211.8–220.6)* | **4.5× / 45.2× / 34.8×** |
| **M4 30-span detail @ 1M (p50 / p95)** | **`4.3 / 4.9 ms`** *(p50 4.1–4.3)* | `152.7 / 203.9 ms` *(147.1–155.4)* | `67.0 / 84.6 ms` *(66.1–76.8)* | `24.1 / 26.7 ms` *(23.9–24.1)* | **35.5× / 15.6× / 5.6×** |
| **M11 Analytics 24h by model (p50 / p95)** | **`16.4 / 17.8 ms`** *(p50 15.0–17.2)* | `51.1 / 54.8 ms` *(51.0–51.9)* | `84.6 / 100.3 ms` *(83.6–85.3)* | `1,099.7 / 1,262.5 ms` *(1,088–1,214)* | **3.1× / 5.2× / 67.1×** |
| **M11 Search hit (`photosynthesis`)** | **`27.6 / 30.1 ms`** *(50 hits, 27.3–28.0)* | `411.5 / 498.5 ms` *(50 hits, 405–440)* | `380.1 / 406.0 ms` *(500 hits, 370–384)* | *Timed out (`0` items)* | **14.9× / 13.8× / Timeout** |
| **M11 Search miss (full scan)** | **`6.4 / 6.8 ms`** *(6.2–6.7)* | `22.8 / 26.9 ms` *(20.8–35.7)* | `16.7 / 20.0 ms` *(16.1–16.9)* | *Timed out (`0` items)* | **3.6× / 2.6× / Timeout** |
| **M10 @ 1k/s — List (p50 / p95)** | **`5.6 / 15.0 ms`** *(p50 5.4–7.3)* | `36.9 / 60.2 ms` *(36.9–37.5)* | `502.3 / 652.5 ms` *(498–621)* | `27.9 / 46.2 ms` *(@ 50/s, 26.7–38.5)* | **6.6× / 89.7× / 5.0×** |
| **M10 @ 1k/s — Detail (p50 / p95)** | **`4.5 / 5.1 ms`** *(p50 4.3–4.6)* | `234.3 / 335.1 ms` *(220–240)* | `123.7 / 160.1 ms` *(123–126)* | `43.4 / 69.1 ms` *(@ 50/s, 42.5–43.6)* | **52.1× / 27.5× / 9.6×** |
| **M10 @ 1k/s — Visibility (p50 / p95)** | **`9.8 / 17.6 ms`** *(9.5–10.8, 0 err/TO)* | `1,447 / 2,045 ms` *(1,310–1,602, 0 err)* | `21,316 / 54,312 ms` *(19.9–30.8 s, 51 err r1, 2 TO r2)* | `291.3 / 337.9 ms` *(@ 50/s, 289–298)* | **147.7× / 2,175× / 29.7×** |
| **M10 @ 1k/s — RSS (med / peak)** | **`575 / 636 MiB`** *(pk 635–657)* | `3,748 / 4,007 MiB` *(3,994–4,047)* | `3,287 / 4,537 MiB` *(4,376–4,717)* | `852 / 853 MiB` *(@ 50/s, 720–1,007)* | **6.3× / 7.1× / 1.3×** |
| **M10 @ 4k/s (Cetra stress)** | **`9.7 / 5.0 / 12.4 ms`** *(p95 vis 13.9 ms, 0 errs, 1.41 GiB pk)* | — *(above M1)* | — *(above M1)* | — *(above M1)* | **4× M1 of Langfuse** |

### Settled Disk Breakdown per 1,000,000 Spans (`M6b`)

- **Cetra (`869.8 MiB`, single UTC day):** `864.3 MiB` Statam `.stpk` objects (including `PB02` + `EB01` + `CR01` full-text indexes + exact SBBF blooms), `3.3 MiB` `catalog.db`, `2.2 MiB` `meta.db`, `0.0 MiB` WAL.
- **Phoenix PG17 (`8,844.4 MiB`, `10.2×` Cetra):** `8,845.3 MiB` PostgreSQL 17 tables + B-tree indexes (zero full-text search index).
- **Langfuse v4.86 (`10,965.3 MiB`, `12.6×` Cetra):** `7,675.1 MiB` MinIO S3 blobs, `3,161.2 MiB` ClickHouse data + `84.4 MiB` logs, `45.1 MiB` Postgres, `0.2 MiB` Redis.
- **Laminar full (`24,541.9 MiB`, `28.2×` Cetra):** `17,500.0 MiB` Quickwit search index, `3,535.8 MiB` Valkey dump, `3,110.6 MiB` ClickHouse data + `329.5 MiB` logs, `66.2 MiB` Postgres.

---

## 3. Suite 3 — Equal 1M-Span Extended Search (`limit = 500`), UI Endpoints & 4-User Concurrency (3× Runs)

### 3A. 12-Query Worst-Case Search Matrix — Uniform `limit = 500` on Full 1M Spans (`p50 / p95`, 3× spread)

| Search Query | Description | **Cetra (`4bcb79d`)** | Laminar full (Quickwit) | Langfuse v4.86 (ClickHouse) | Phoenix PG17 *(1M spans)* | Speedup vs Laminar / Langfuse |
|---|---|---:|---:|---:|---:|---:|
| `selective_ascii` | `photosynthesis` (0.04%) | **`37.0 / 39.1 ms`** *(500; 36.0–37.4)* | `412.4 / 506.4 ms` *(500; 390–421)* | `591.1 / 609.9 ms` *(500; 590–593)* | *Timeout > 120 s (3/3)* | **11.2× / 16.0×** |
| `common_python` | `python` (2.9%) | **`13.9 / 14.2 ms`** *(500; 13.1–14.3)* | `348.9 / 380.1 ms` *(500; 340–364)* | `570.2 / 673.7 ms` *(500; 562–592)* | *Timeout > 120 s (3/3)* | **25.2× / 41.2×** |
| `common_error` | `error` (1.4%) | **`13.6 / 14.6 ms`** *(500; 13.4–14.5)* | `343.2 / 372.8 ms` *(500; 339–344)* | `492.0 / 536.1 ms` *(500; 492–498)* | *Timeout > 120 s (3/3)* | **25.3× / 36.3×** |
| `multiword_phrase` | `machine learning` (0.6%) | **`13.5 / 13.8 ms`** *(500; 13.2–14.1)* | `353.0 / 371.7 ms` *(500; 353–354)* | `541.4 / 561.6 ms` *(500; 526–555)* | *Timeout > 120 s (3/3)* | **26.2× / 40.2×** |
| `long_phrase_75b` | 75 B `> 64 B` phrase | **`148.4 / 152.4 ms`** *(168; 145.6–152.5)* | `377.3 / 416.9 ms` *(168; 373–402)* | `6,726.8 / 6,768.6 ms` *(153; 6.72–6.74 s)* | *Timeout > 120 s (3/3)* | **2.5× / 45.3×** |
| `short_2char` | `ai` (0 trigrams) | **`14.3 / 25.3 ms`** *(500; 14.0–14.4)* | `354.8 / 435.1 ms` *(500; 350–359)* | `577.1 / 605.0 ms` *(500; 571–587)* | *Timeout > 120 s (3/3)* | **24.8× / 40.4×** |
| `accented_es` | `programación` (Spanish) | **`68.6 / 69.7 ms`** *(161; 66.1–71.7)* | `393.7 / 419.1 ms` *(161; 388–399)* | `4,697.0 / 4,773.4 ms` *(148; 4.67–4.73 s)* | *Timeout > 120 s (3/3)* | **5.7× / 68.4×** |
| `cyrillic_ru` | `привет` (Russian) | **`50.1 / 51.6 ms`** *(169; 50.1–52.3)* | `386.8 / 400.9 ms` *(169; 371–394)* | `4,326.9 / 4,360.8 ms` *(153; 4.26–4.33 s)* | *Timeout > 120 s (3/3)* | **7.7× / 86.4×** |
| `cjk_zh` | `人工智能` (Chinese) | **`52.0 / 56.4 ms`** *(**299 hits!** 51.2–54.0)* | *17.4 ms (`0` hits — broken)* | *19.6 ms (`0` hits — broken)* | *Timeout > 120 s (3/3)* | **Only working CJK** |
| `miss_ascii` | Absent ASCII needle | **`6.4 / 7.0 ms`** *(0; 6.2–6.7)* | `16.4 / 17.3 ms` *(0; 15.9–17.8)* | `20.9 / 22.5 ms` *(0; 20.0–21.6)* | *Timeout > 120 s (3/3)* | **2.6× / 3.3×** |
| `miss_cjk` | Absent CJK needle | **`6.4 / 6.8 ms`** *(0; 6.4–6.5)* | `17.3 / 18.9 ms` *(0; 17.2–17.4)* | `20.9 / 21.2 ms` *(0; 19.6–24.2)* | *Timeout > 120 s (3/3)* | **2.7× / 3.3×** |
| `miss_long_84b` | 84 B absent error paste | **`7.8 / 8.3 ms`** *(0; 7.8–8.7)* | `16.7 / 22.0 ms` *(0; 15.9–17.3)* | `19.3 / 21.0 ms` *(0; 19.1–19.8)* | *Timeout > 120 s (3/3)* | **2.1× / 2.5×** |

*Hit-count verification:* Cetra and Laminar match **100% row-for-row** on every non-CJK query (`500`, `168`, `161`, `169`, `0`). Langfuse searches only `input` (missing ~9% of hits in `output`/`attributes`) and drops to `4.3–6.7 s` when `< 500` hits force a full ClickHouse scan. Both Laminar and Langfuse return `0` hits on CJK (`人工智能`), whereas Cetra returns all `299` hits in `52.0 ms`. On full 1M spans, Phoenix PG17's unindexed JSONB substring scan times out (`> 120 s`) on all 12 queries across all 3 runs.

### 3B. Real UI / API Endpoints & 4-User Concurrent Mixed Load (15 s @ 1M Spans, 3× Runs)

| Endpoint / Concurrency Metric (3× median, `(min–max)`) | **Cetra (`4bcb79d`)** | Laminar full | Langfuse v4.86 | Phoenix PG17 *(1M)* | Ratio vs Cetra |
|---|---:|---:|---:|---:|---|
| **Snapshot restore + ready** | **`0.48 s`** *(0.41–0.48; 149 MiB)* | `49.48 s` *(47.1–54.1; 1,004 MiB)* | `47.27 s` *(46.8–65.6; 3,245 MiB)* | `31.89 s` *(30.4–36.6; 506 MiB)* | **66×–103× faster** |
| `trace_search_photosynthesis` (p50 / p95) | **`27.4 / 27.6 ms`** *(50; 27.1–27.6)* | `205.5 / 241.2 ms` *(50; 203–216)* | `394.5 / 428.7 ms` *(50; 386–406)* | *Timeout* | **7.5× / 14.4×** |
| `filter_errors` (p50 / p95) | **`15.4 / 19.9 ms`** *(50; 14.6–15.6)* | `320.1 / 442.5 ms` *(0; 312–332)* | `23.4 / 24.0 ms` *(50; 23.3–23.8)* | — | **1.5× / 20.7×** |
| `filter_model` (`claude-sonnet-4`) | **`3.4 / 3.6 ms`** *(50; 3.2–3.6)* | `321.2 / 326.4 ms` *(50; 302–322)* | `23.1 / 27.2 ms` *(50; 23.0–23.9)* | — | **6.7× / 93.4×** |
| `filter_high_latency_2s` | **`3.3 / 4.3 ms`** *(50; 3.3–3.4)* | `315.7 / 341.7 ms` *(50; 314–325)* | `25.2 / 29.2 ms` *(50; 23.5–28.3)* | — | **7.6× / 95.1×** |
| `filter_user_u42` | `77.2 / 80.2 ms` *(**7 real hits**; 76.5–77.9)* | `277.3 / 291.8 ms` *(0 hits)* | `20.1 / 23.5 ms` *(0 hits)* | — | Only Cetra found 7 hits |
| `list_traces_unfiltered` | **`5.4 / 5.6 ms`** *(50; 5.3–6.3)* | `285.6 / 390.6 ms` *(50; 285–289)* | `24.2 / 25.4 ms` *(50; 24.1–25.2)* | `26.2 / 28.7 ms` *(50; 24.8–27.6)* | **4.5× / 52.9× / 4.9×** |
| `trace_detail_30_spans` | **`4.2 / 4.4 ms`** *(30; 4.1–4.3)* | `64.4 / 107.2 ms` *(30; 62.5–80.3)* | `122.2 / 136.0 ms` *(30; 121–123)* | `26.7 / 27.8 ms` *(30; 25.8–27.1)* | **15.4× / 29.3× / 6.4×** |
| `deep_pagination_10p` (10 pages total) | **`40.0 ms`** *(38.0–40.5; p1 5.6 → p10 3.7)* | `2,708.2 ms` *(2,586–2,712)* | `273.7 ms` *(272.9–278.3)* | — | **6.8× / 67.7×** |
| `dashboard_timeseries_1h` (p50 / p95) | **`27.3 / 29.9 ms`** *(26.0–28.0)* | `89.2 / 111.8 ms` *(88.7–90.8)* | `49.7 / 71.6 ms` *(49.6–55.5)* | — | **1.8× / 3.3×** |
| `dashboard_by_model` (p50 / p95) | **`17.3 / 18.0 ms`** *(16.4–17.6)* | `89.7 / 97.0 ms` *(82.9–93.4)* | `51.8 / 55.3 ms` *(51.8–54.4)* | `1,053.1 / 1,081.4 ms` *(1,052–1,068)* | **3.0× / 5.2× / 61.1×** |
| **4-User Conc — Throughput (RPS)** | **`178.7 req/s`** *(177.7–178.8; 2,668–2,690 ok, `0` err)* | `11.1 req/s` *(11.0–11.2; `0` err)* | `10.9 req/s` *(10.6–11.4; `0` err)* | `1.03 req/s` *(38 ok, `4` err/run)* | **16.0× / 16.4× / 173.5×** |
| **4-User Conc — List / Detail p50** | **`10.3 / 7.5 ms`** *(p95 18.1 / 15.9)* | `450.5 / 122.6 ms` | `50.4 / 314.3 ms` | `81.0 / 74.5 ms` | **4.9×–44× / 10×–42×** |
| **4-User Conc — Analytics / Search p50** | **`36.3 / 60.6 ms`** *(p95 49.6 / 74.9)* | `177.4 / 649.4 ms` | `112.1 / 849.1 ms` | `1,782.9 ms` / *Timeout* | **3.1×–49× / 10.7×–14.0×** |
| **4-User Conc — Peak RSS** | **`1,131.5 MiB`** *(1,131–1,158)* | `2,392.7 MiB` *(2,337–2,690)* | `4,096.0 MiB` *(3,652–4,141)* | **`884.5 MiB`** *(869–1,047)* | **2.1×–3.6× < Lam/LF** |

---

## 4. File-Format Benchmarks vs Parquet, Vortex & Lance (12 Workloads, 8 Threads)

Benchmarked on `big-server-vm` (`--statam-write-threads 8 --statam-read-threads 8`, `scale=full`).

### 4A. Stored File Size Across All 12 Workloads (`statam-bench7` + `external_bench`, KiB; `%` vs `pq_default`)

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

### 4B. Storage Size & Write Speed Across All 11 Workloads (`statam-bench7` + `external_bench`)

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

### 4C. Local Warm CPU & Simulated S3 (`sim-readcache-1mib`) Highlights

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

## 5. Live Cloudflare R2 S3 Benchmarks & Storage Integration Tests

Executed directly from `big-server-vm` against **live Cloudflare R2** (`eu.r2.cloudflarestorage.com`) with `STATAM_S3_ONLY=1` and `STATAM_PACK_POSTING_MODE=frame16`.

### 5A. Live Cloudflare R2 — Direct HTTP Range GETs (`real-s3-direct`, 64 KiB coalescing)

**Result:** **`Statam V11 frame16` won 20 / 22 queries vs Parquet** with **100% row-count parity** across all 4 formats.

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

### 5B. Live Cloudflare R2 — 1 MiB ReadCache (`real-s3-readcache-1mib`) & Storage Tests

- **Scorecard Gate #4 (`<= 1 open GET, <= 2 pt GETs`):** **PASS on live Cloudflare R2** (`W1_agents: 2 GETs / 2,124 KiB`; `W2_chat_4files: 4 GETs / 2,495 KiB`; `W3_spans: 2 GETs / 4,852 KiB`; `W3_scores: 2 GETs / 5,352 KiB`; `W4_adversarial: 2 GETs / 2,197 KiB`).
- **Scorecard Gate #5 (Cross-Format Parity):** **PASS** (100% query row-count parity across all 5 formats).
- **`cargo test --release -p cetra-storage --all-features --test it -- s3::`:** **PASS** (`s3::s3_flush_round_trip` ok in `14.37 s`).
- **`cargo test --release -p cetra-storage --all-features --test s3_probe -- --ignored`:** **10 / 11 PASS** on live Cloudflare R2 (`read_after_write` 100/100 strong; `list_after_write` documented Cloudflare R2's eventual `ListObjectsV2` consistency window: 43/50 keys immediately after 50 concurrent PUTs).

---

## 6. Where Competitors Still Lead & Transparency Notes

*Across all three equal-runs suites, **no competitor leads Cetra on any 1M-span observability query endpoint, search query, sustained ingest ceiling, visibility lag, startup time, idle RAM, or settled disk size**.*

1. **Low-throughput RAM ceiling (Phoenix PG17):** Phoenix uses `0.71 GiB` peak RSS during its `150 spans/s` M1 hold (at **268× lower throughput** than Cetra's `40,281 spans/s` @ `5.30 GiB` peak RSS), and `884.5 MiB` peak RSS during 4-user concurrency (at `1.03 req/s` with 4 search errors/run vs Cetra's `178.7 req/s` with `0` errors @ `1,132 MiB` peak RSS).
2. **Cetra M1 600 s run 2 variance:** At `42,000 /s` target, run 2 achieved `39,496.5 /s` (`94.04%`, `0` errors) vs `40,281.3 /s` (run 1) and `40,752.8 /s` (run 3). At `40,000 /s` non-saturated 600 s holds, Cetra achieves `38,879 /s` (`0` errors) with `56.4 ms` post-hold visibility.
3. **`filter_user_u42` latency note:** Cetra's `77.2 ms` vs Langfuse's `20.1 ms` is because only Cetra matched the 7 real user traces (`items=7`); Langfuse and Laminar returned `0` items.
4. **File-format payload-heavy write speed / compression:** On pure multi-turn chat corpora (`W2_chat_4files`, `wildchat_15k`) and `jsonbench_100k`, `pq_default` and `vortex` are smaller (`12–20 MiB` vs `20–32 MiB`) and faster to write than `frame16`, which trades that space to embed full `PB02` + `EB01` + `CR01` inverted search indexes up front.
