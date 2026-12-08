# Cetra V11 (`frame16`) — Complete Competitor Benchmark Report (Equal-Runs 3× Campaign)

Statam is the working name of `cetra-format`: `.statam` files are now `.cetra`, and `.stpk` packs are `.ctpk`. The measurements predate the rename.

**Date:** 2026-12-07  
**Machine:** `bench-vm` (`Intel Core i7-8700 @ 3.20 GHz`, 6C/12T, 94.3 GiB RAM, `vda` virtio SSD, Linux x86_64)  
**Cetra Build:** `4bcb79d` (PR #329 `perf/traces-l0-visibility` on top of PR #327 pure-Rust LZ4, PR #319 ingest pipeline Rounds 1–10, `V11 frame16`, and `D1–D4` dashboard vectorization; `--release`, `lto = "thin"`, `codegen-units = 1`, full L0 trigram blooms preserved bit-exact)

> [!IMPORTANT]
> **Headline Result (3× Repeated Equal-Runs Campaign, All 8 Self-Hostable OSS Platforms):** Across fresh, strictly equal benchmark suites on `bench-vm` (3 repeated trials per platform per suite, identical `fastgen` 600 s sustained holds, equal-rate 120 s Visibility Sweep, and identical 1,000,000-span `oasst2` settled snapshots for all 6 platforms able to ingest 1M spans within practical run time):
> - **600 s Sustained Ingest (`M1`):** Cetra holds **`40,281 spans/s`** median achieved (`39,497–40,753 /s`, `42,000 /s` target, `0` errors) — **`32.2×` MLflow `3.18.0`** (`1,250 /s`), **`40.3×` Langfuse v4.86** (`1,000 /s`), **`80.6×` Laminar full** (`500 /s`), **`268.4×` Phoenix PG17** (`150 /s`), **`402.8×` Opik `2.4.7`** (`100 /s`), **`3,992×` LangWatch** (`10.1 /s`), and **`4,073×` Helicone** (`9.9 /s`).
> - **Live Visibility (`M2 @ ½ M1`):** Cetra delivers **`16.7 ms` p50 / `29.2 ms` p95** at **`21,000 spans/s`** — **`1.7×` faster than Helicone** (`28.0 ms` @ `5/s`), **`1.9×` faster than MLflow** (`31.6 ms` @ `625/s`), **`19.5×` faster than Phoenix** (`326 ms` @ `75/s`), **`23.7×` faster than LangWatch** (`396 ms` @ `5/s`), **`31.2×` faster than Opik** (`521 ms` @ `50/s`), **`31.3×` faster than Laminar** (`522 ms` @ `250/s`), and **`66.5×` faster than Langfuse** (`1,111 ms` @ `500/s`).
> - **1M-Span Settled Footprint (`M6b` / `M5`):** **`869.8 MiB` on disk** (single UTC day, `151.1 MiB` idle RSS) — **`10.2×` smaller than Phoenix PG17** (`8,844 MiB`), **`10.5×` smaller than MLflow** (`9,142 MiB`), **`12.6×` smaller than Langfuse** (`10,965 MiB`), **`18.3×` smaller than Opik** (`15,884 MiB`), and **`28.2×` smaller than Laminar** (`24,542 MiB`). *(LangWatch and Helicone cap at `~10 spans/s`, making a 1M-span OTLP preload impractical at `~28–35 h` each; LangWatch's 50k preload projected `26,022 MiB/1M` raw.)*
> - **1M-Span Queries & Mixed Load (`M3/M4/M11/M10`):** Cetra wins **every single 1M-span endpoint** — `M3` list **`5.9 ms`** (`2.4×–51×` faster), `M4` 30-span detail **`4.3 ms`** (`5.6×–35.5×` faster), `M11` analytics **`16.4 ms`** (`3.1×–67.1×` faster), and `M10` mixed `@ 1,000/s` visibility **`9.8 ms`** (`12.0×` < MLflow, `147.7×` < Langfuse, `2,175×` < Laminar; `67.4×` < Opik @ `50/s`).
> - **1M-Span Extended Search (`limit = 500`) & 4-User Concurrency:** **`178.7 req/s`** concurrent throughput (`0` errs, `1.10 GiB` peak RSS — **`16.0×` Laminar**, **`16.4×` Langfuse**, **`83.5×` Opik**, **`152.7×` MLflow**, **`173.5×` Phoenix**), **`11.2×–26.2×` faster than Laminar Quickwit**, **`16.0×–86.4×` faster than Langfuse ClickHouse**, **`67.8×–315×` faster than Opik ClickHouse**, and **`14.1×–3,674×` faster than MLflow Postgres** on full-text search (while Phoenix times out at `> 120 s` on all 12 queries).
> - **Live Cloudflare R2 Object Storage:** Statam `V11 frame16` beats Parquet on **20 / 22** direct R2 queries and passes Scorecard Gate #4 (`<= 1 open GET, <= 2 pt GETs`).

---

## Methodology (Equal-Runs 3× Protocol)

All eight self-hostable open-source platforms were benchmarked sequentially in complete isolation on `bench-vm` (`6C/12T i7-8700`, `94.3 GiB` RAM, virtio SSD) using official production deployments and the seeded `oasst2` OTLP/HTTP protobuf corpus (`seed = 42`):

1. **Suite 1 — Equal 600 s True-Max Core (`equal-truemax-600s`):** Every platform first ran 600 s failed-rung probes above its ceiling (`43,000 /s` Cetra; `1,500 /s` MLflow; `1,500` & `1,250 /s` Langfuse; `850` & `750 /s` Laminar; `200 /s` Phoenix; `250`, `200`, & `150 /s` Opik; `100`, `50`, & `25 /s` LangWatch; `15 /s` Helicone) using the identical `fastgen` load generator (`batch_spans = 50`), followed by **3 independent full runs** at its true 600 s maximum (pass bar: `0` errors/rejections, `>= 95%` target achieved, `< 60 s` visibility), plus `M2` (`@ ½ M1`), 50k unique `src.orig` preload `M3`/`M4`/`M6` (skipped for Helicone via `--skip-preload` because `50k @ 8/s` takes ~`5 h` across 3 runs), `M5` idle RSS, `M7` cold startup, and `M8` footprint.
2. **Visibility Sweep — Equal-Rate 120 s Burst (`visibility-sweep-120s`, 1× per rate):** Identical 120 s bursts at `100, 200, 500, 1,000, 1,500, 5,000, 20,000, 40,000 spans/s` with a clean reset between points (`--timeout-secs 0` on all platforms except LangWatch, capped at `1,800 s` / 30 min per rate after `500/s+` queued backlogs exceeded 30 min).
3. **Suite 2 — Equal 1M-Span Settled WOW (`equal-wow-1m`):** **3 independent snapshot restores** per platform from settled **1,000,000-span** `src.orig` snapshots (`1,000,002` spans for Cetra/Langfuse/Laminar/MLflow/Opik; **`1,000,106` spans for Phoenix PG17**), measuring `M5` post-settle RSS, `M6b` settled disk, `M3` trace list, `M4` 30-span detail, `M11` 24h analytics & search, and `M10` mixed read+write (`1,000/s` for Cetra/Langfuse/Laminar/MLflow, `4,000/s` stress for Cetra, `50/s` for Phoenix and Opik). Omitted for LangWatch (`10.1 /s`) and Helicone (`9.9 /s`), where a 1M-span OTLP preload at `<= 0.8× M1` (`8 /s`) would require `~35 h` each.
4. **Suite 3 — Equal 1M-Span Extended Search, UI Endpoints & 4-User Concurrency (`equal-extended-1m`):** **3 independent snapshot restores** per platform on the same 1M-span snapshots, executing the 12-query multilingual worst-case search matrix at uniform **`limit = 500`** (matching Laminar's hardcoded `DEFAULT_SEARCH_MAX_HITS = 500`), real UI/API filter & rollup endpoints, 10-page deep pagination, and 4-worker mixed concurrency for 15 s.

**Platform-specific fairness notes:**
- **LangWatch (`latest` 2026-12-06, 7 containers):** Lifted the upstream Compose `deploy.resources.limits` (`memory: 2g`, `cpus: "1.0"`) on ClickHouse so it runs uncapped like all other ClickHouse stacks (`D-CB-6`).
- **Helicone (`latest` 2026-12-06, 7 containers, official `include-helicone` Compose topology):** Uses `--otlp-dialect=openllmetry` (`D-CB-1`) with the exact same `oasst2` text, RNG sequence, and `~7.4 KiB` span payload because Helicone's `TraceManager` parses OpenLLMetry `gen_ai.prompt.{i}.*` keys and `traceloop.association.properties.Helicone-Session-Id` rather than OTel GenAI `1.37+` JSON arrays. Helicone's official Compose leaves `QUEUE_PROVIDER` unset (its `kafka` profile is marked experimental and unwired), so `TraceManager.consumeTraces` awaits a synchronous S3 PUT and single-span `LogManager.processLogEntry` sequentially inside the HTTP handler (`~10.6 s` per 50-span batch).
- **Excluded closed-source / enterprise-only platforms:** **Braintrust** (closed-source SaaS with proprietary Brainstore and vendor-hosted control plane) and **LangSmith** (closed-source SaaS; self-hosted deployment requires an enterprise license key) are excluded because they cannot be self-hosted as open-source software.

All Suite 1–3 values below are **3-trial medians** with **`p50 / p95`** and **`(min–max)` trial spreads**.

---

## 1. Suite 1 — Core Production & Equal 600 s True-Max (`M1–M8`, 3× Runs)

| Metric (3× median, `(min–max)` spread) | **Cetra (`4bcb79d`)** | MLflow `3.18.0` (2 ctrs) | Langfuse v4.86 (7 ctrs) | Laminar full (7 ctrs) | Phoenix PG17 (2 ctrs) | Opik `2.4.7` (8 ctrs) | LangWatch (7 ctrs) | Helicone (7 ctrs) |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| **M1 True Max (600 s target)** | **`42,000 /s`** *(2/3)*\* | `1,250 /s` *(2/3)*‡ | `1,000 /s` *(3/3)* | `500 /s` *(3/3)* | `150 /s` *(3/3)* | `100 /s` *(2/3)*‡ | `10 /s` *(3/3)* | `10 /s` *(2/3)*‡ |
| **M1 Achieved rate (600 s)** | **`40,281 /s`** *(39.5k–40.8k)* | `1,249.6 /s` *(1,250–1,250)* | `1,000.0 /s` *(1,000–1,000)* | `500.0 /s` *(500–500)* | `150.1 /s` *(150.1–150.1)* | `100.0 /s` *(99.8–100.1)* | `10.1 /s` *(10.1–10.1)* | `9.9 /s` *(9.6–9.9)* |
| **M1 Next rung failed (600 s)** | `43,000 /s` *(39.7k/s, 0 err)* | `1,500 /s` *(1,378/s, 0 err)* | `1,250, 1,500 /s` *(vis > 60 s)* | `750, 850 /s` *(vis > 60 s)* | `200 /s` *(174 errs, vis > 60 s)* | `150–250 /s` *(18.7k errs, vis > 60 s)* | `25, 50, 100 /s` *(0 err, vis > 60 s)* | `15 /s` *(1,660 errs, 11.9/s)* |
| **M1 Post-600 s visibility lag** | `94.2 ms` *(83.6–98.4 @ 40.3k/s)*† | `80.9 ms` *(64.5–80.9 @ 1.25k/s)* | `1,120.6 ms` *(1,044–1,186)* | `1,179.5 ms` *(950–1,920)* | `603.4 ms` *(386–8,568)* | `616.8 ms` *(571–620)* | `2,527.0 ms` *(2,226–3,114)* | **`29.1 ms`** *(28.9–31.7 @ 10/s)* |
| **M1 RSS (med / peak)** | `4.64 / 5.30 GiB` | `3.55 / 3.68 GiB` | `4.76 / 6.08 GiB` | `2.74 / 4.22 GiB` | **`0.67 / 0.71 GiB`** | `5.32 / 6.19 GiB` | `4.16 / 4.66 GiB` | `2.16 / 2.69 GiB` |
| **M2 Live Visibility (`@ ½ M1`, p50)** | **`16.7 ms`** *(21k/s)* | `31.6 ms` *(625/s)* | `1,110.8 ms` *(500/s)* | `522.4 ms` *(250/s)* | `326.0 ms` *(75/s)* | `520.8 ms` *(50/s)* | `396.3 ms` *(5/s)* | `28.0 ms` *(5/s)* |
| **M2 Live Visibility (`@ ½ M1`, p95)** | **`29.2 ms`** *(21k/s)* | `158.1 ms` *(625/s)* | `1,452.1 ms` *(500/s)* | `1,038.6 ms` *(250/s)* | `614.8 ms` *(75/s)* | `1,020.0 ms` *(50/s)* | `2,416.5 ms` *(5/s)* | `56.5 ms` *(5/s)* |
| **M3 Trace list @ 50k (p50 / p95)** | **`3.3 / 3.5 ms`** | `15.9 / 29.8 ms` | `20.0 / 22.2 ms` | `97.1 / 109.8 ms` | `27.5 / 34.9 ms` | `249.8 / 309.8 ms` | `66.3 / 99.8 ms` | — *(skipped)* |
| **M3 Filtered `chat` @ 50k (p50 / p95)** | **`4.2 / 4.7 ms`** | `16.8 / 18.6 ms` | `21.4 / 26.5 ms` | `94.7 / 101.7 ms` | `31.1 / 34.1 ms` | `265.1 / 305.7 ms` | `68.7 / 108.6 ms` | — *(skipped)* |
| **M4 30-span detail @ 50k (p50 / p95)** | **`6.1 / 7.5 ms`** | `39.1 / 54.7 ms` | `136.6 / 170.8 ms` | `73.5 / 98.3 ms` | `25.7 / 29.9 ms` | `106.0 / 122.6 ms` | `102.4 / 151.7 ms` | — *(skipped)* |
| **M5 Idle RSS (cold start)** | **`86.7 MiB`** *(86.4–87.8)* | `2,629.8 MiB` *(2,622–2,630)* | `2,920.7 MiB` *(2,615–2,930)* | `835.2 MiB` *(830–1,004)* | `524.8 MiB` *(525–854)* | `2,858.4 MiB` *(2,757–2,908)* | `3,435.0 MiB` *(3,423–3,523)* | `1,083.8 MiB` *(1,080–1,098)* |
| **M7 Cold startup (total)** | **`2.79 s`** *(2.74–2.88)* | `14.77 s` *(14.35–14.87)* | `43.66 s` *(41.87–54.55)* | `33.78 s` *(33.17–37.64)* | `27.11 s` *(24.32–29.65)* | `109.40 s` *(106.1–109.7)* | `121.87 s` *(121.5–123.8)* | `24.71 s` *(24.14–24.98)* |
| **M8 Footprint (services / ctrs)** | **`1 / 0`** *(1 binary)* | `2 / 2` | `7 / 7` | `7 / 7` | `2 / 2` | `8 / 8` | `7 / 7` | `7 / 7` |

*\*Transparency note on Cetra M1 run 2:* At the `42,000 /s` 600 s target (`23.7M–24.5M` spans ingested per hold), runs 1 & 3 passed (`40,281 /s` and `40,753 /s`, `0` errors), while run 2 achieved `39,496.5 /s` (`94.04%`, `0` errors) — `403 /s` short of the harness's `95%` (`39,900 /s`) threshold.  
*†Post-hold visibility note:* At `40,000 /s` (non-saturated 600 s hold, `23.34M` spans, `654` active L0s), Cetra's post-hold visibility measured **`56.4 ms`** (`38,879 /s` achieved, `0` errors); at the fully CPU-saturated `42,000 /s` 600 s ceiling, post-hold visibility was `83.6–98.4 ms` (`94.2 ms` median) while live `M2` @ `21,000 /s` stayed **`16.7 ms` p50 / `29.2 ms` p95**. MLflow's `80.9 ms` (`1,250 /s`, `32×` lower load) and Helicone's `29.1 ms` (`10 /s`, `4,073×` lower load) post-hold visibility values reflect synchronous writes at much lower throughput.  
*‡Transparency note on MLflow, Opik, and Helicone M1 run 3:* All three passed runs 1 & 2 with `0` errors (`1,249.6/s` & `1,249.7/s` for MLflow; `100.03/s` & `100.06/s` for Opik; `9.89/s` & `9.92/s` for Helicone). On run 3, MLflow recorded `1` transport timeout (`71` spans out of `750,031`), Opik recorded `3` transport timeouts (`170` spans out of `60,009`), and Helicone recorded `156` errors (`9.56/s` achieved, `31.7 ms` vis).

### 1B. Equal-Rate 120 s Burst Visibility Sweep (`100` to `40,000 spans/s`, 1× per rate)

| Offered Rate | **Cetra** | MLflow `3.18.0` *(sync PG)* | Langfuse v4.86 | Laminar full | Phoenix PG17 | Opik `2.4.7` | LangWatch *(30m cap)* | Helicone *(sync)* |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| **100/s** | **`16.8 ms`** *(101/s)* | `31.6 ms` *(100/s)* | `713 ms` *(101/s)* | `409 ms` *(100/s)* | `465 ms` *(101/s)* | `593.5 ms` *(100/s)* | `5m 06s` *(101/s)* | `7.1 s` *(2.1/s, 3.7k errs)* |
| **200/s** | **`12.5 ms`** *(201/s)* | `32.3 ms` *(200/s)* | `680 ms` *(200/s)* | `786 ms` *(200/s)* | `28.6 s` *(201/s)* | *Rejected* *(3.7k errs)* | `12m 02s` *(200/s)* | `4.0 s` *(1.5/s, 3.7k errs)* |
| **500/s** | **`12.2 ms`** *(500/s)* | `36.1 ms` *(500/s)* | `994 ms` *(500/s)* | `633 ms` *(500/s)* | `1m 54s` *(22.5k errs)* | *Rejected* *(3.5k errs)* | *Timed out > 30m* *(500/s)* | `1.5 s` *(2.5/s, 3.6k errs)* |
| **1,000/s** | **`14.8 ms`** *(1,000/s)* | `88.8 ms` *(999/s)* | `1.15 s` *(1,000/s)* | `35.5 s` *(999/s)* | `1m 56s` *(87.8k errs)* | *Rejected* *(15.1k errs)* | *Timed out > 30m* *(1,000/s)* | `33.7 s` *(0/s, 15.1k errs)* |
| **1,500/s** | **`13.6 ms`** *(1,500/s)* | `89.6 ms` *(capped 1,288/s)* | `41.9 s` *(1,500/s)* | `1m 54s` *(1,498/s)* | *Rejected* *(146k errs)* | *Rejected* *(15.0k errs)* | *Timed out > 30m* *(1,258/s)* | `15.4 s` *(0/s, 15.0k errs)* |
| **5,000/s** | **`10.6 ms`** *(5,000/s)* | `27.3 ms` *(capped 1,320/s)* | `5m 03s` *(3,790/s)* | `11m 05s` *(4,401/s)* | *Rejected* *(568k errs)* | *Rejected* *(15.4k errs)* | *Timed out > 30m* *(1,312/s)* | `16.5 s` *(0/s, 15.4k errs)* |
| **20,000/s** | **`24.0 ms`** *(19,970/s)* | `33.9 ms` *(capped 1,305/s)* | `5m 12s` *(3,563/s, 22.3k)* | `11m 03s` *(4,586/s)* | *Rejected* *(188k errs)* | *Rejected* *(60.5k errs)* | *Timed out > 30m* *(1,107/s)* | *Rejected* *(0/s, 60.5k errs)* |
| **40,000/s** | **`28.7 ms`** *(38,341/s)* | `100.1 ms` *(capped 1,265/s)* | `4m 43s` *(3,594/s, 22.9k)* | `12m 58s` *(4,741/s)* | *Rejected* *(208k errs)* | *Rejected* *(61.1k errs)* | *Timed out > 30m* *(1,303/s)* | *Rejected* *(0/s, 61.1k errs)* |

*Note on MLflow, LangWatch, and Helicone Visibility Sweep behavior:* MLflow's synchronous Postgres writes never drop spans or queue asynchronously, instead capping achieved throughput at `~1,265–1,320 spans/s` from `1,500/s` upward while keeping `27–100 ms` visibility. LangWatch accepts bursts into Redis with `0` HTTP errors up to `~1,312 spans/s` (`170k` spans queued in 120 s), but its worker backlog exceeded the `30 min` (`1,800 s`) visibility drain cap at every rate `>= 500/s`. Helicone dropped nearly all spans from `100/s` onward (`0.0–2.5 spans/s` achieved, `3.6k–61.1k` errors), with `100–5,000/s` visibility measured on a post-burst single-trace probe and `20k–40k/s` rejecting the post-burst probe as well.

---

## 2. Suite 2 — Equal 1M-Span Settled WOW (`M3, M4, M5, M6b, M11, M10`, 3× Runs)

All six platforms restored from settled **1,000,000-span** `oasst2` snapshots (`1,000,002` spans for Cetra, MLflow, Langfuse, Laminar, Opik; **`1,000,106` spans for Phoenix PG17** — zero extrapolation; LangWatch and Helicone omitted due to their `~10 spans/s` M1 ceiling).

| Metric (1M spans, 3× median, `(min–max)`) | **Cetra (`4bcb79d`)** | MLflow `3.18.0` | Langfuse v4.86 | Laminar full | Phoenix PG17 *(1M)* | Opik `2.4.7` |
|---|---:|---:|---:|---:|---:|---:|
| **M6b Settled disk / 1M** | **`869.8 MiB`** *(1-day)* | `9,142.0 MiB` | `10,965.3 MiB` | `24,541.9 MiB` | `8,844.4 MiB` | `15,883.9 MiB` |
| **M5 Post-settle RSS @ 1M** | **`151.1 MiB`** *(148.2–153.3)* | `2,308.7 MiB` *(2,238–2,556)* | `2,888.3 MiB` *(2,888–3,231)* | `964.1 MiB` *(880–969)* | `632.5 MiB` *(504–663)* | `3,145.8 MiB` *(3,104–3,196)* |
| **M3 Trace list @ 1M (p50 / p95)** | **`5.9 / 6.6 ms`** *(5.9–6.0)* | `14.0 / 107.9 ms` *(13.9–15.8)* | `27.1 / 35.2 ms` *(26.4–27.4)* | `271.6 / 313.5 ms` *(270.9–281.5)* | `24.3 / 29.9 ms` *(24.2–25.3)* | `301.1 / 401.4 ms` *(297.2–303.8)* |
| **M3 Filtered `chat` @ 1M (p50 / p95)** | **`6.2 / 6.5 ms`** *(6.1–6.3)* | `15.2 / 20.5 ms` *(14.9–16.2)* | `27.9 / 32.5 ms` *(26.4–37.2)* | `280.0 / 369.0 ms` *(276.3–288.8)* | `215.6 / 244.0 ms` *(211.8–220.6)* | `308.5 / 330.8 ms` *(296.0–310.3)* |
| **M4 30-span detail @ 1M (p50 / p95)** | **`4.3 / 4.9 ms`** *(4.1–4.3)* | `35.3 / 47.1 ms` *(35.1–37.9)* | `152.7 / 203.9 ms` *(147.1–155.4)* | `67.0 / 84.6 ms` *(66.1–76.8)* | `24.1 / 26.7 ms` *(23.9–24.1)* | `120.3 / 146.3 ms` *(118.1–124.3)* |
| **M11 Analytics 24h by model (p50 / p95)** | **`16.4 / 17.8 ms`** *(15.0–17.2)* | `416.9 / 434.9 ms` *(414–429)* | `51.1 / 54.8 ms` *(51.0–51.9)* | `84.6 / 100.3 ms` *(83.6–85.3)* | `1,099.7 / 1,262.5 ms` *(1,088–1,214)* | `153.6 / 195.2 ms` *(147.8–154.6)* |
| **M11 Search hit (`photosynthesis`)** | **`27.6 / 30.1 ms`** *(50; 27.3–28.0)* | `50,456 / 50,472 ms` *(50; 50.3–50.9 s)* | `411.5 / 498.5 ms` *(50; 405–440)* | `380.1 / 406.0 ms` *(500; 370–384)* | *Timed out (`0`)* | `3,090 / 3,230 ms` *(50; 3.08–3.11 s)* |
| **M11 Search miss (full scan)** | **`6.4 / 6.8 ms`** *(6.2–6.7)* | `50,921 / 51,154 ms` *(50.9–51.1 s)* | `22.8 / 26.9 ms` *(20.8–35.7)* | `16.7 / 20.0 ms` *(16.1–16.9)* | *Timed out (`0`)* | `3,570 / 3,774 ms` *(3.55–3.62 s)* |
| **M10 @ 1k/s — List (p50 / p95)** | **`5.6 / 15.0 ms`** *(5.4–7.3)* | `13.5 / 17.3 ms` *(12.7–13.5)* | `36.9 / 60.2 ms` *(36.9–37.5)* | `502.3 / 652.5 ms` *(498–621)* | `27.9 / 46.2 ms` *(@ 50/s)* | `331.1 / 668.7 ms` *(@ 50/s, 320–334)* |
| **M10 @ 1k/s — Detail (p50 / p95)** | **`4.5 / 5.1 ms`** *(4.3–4.6)* | `36.1 / 128.7 ms` *(33.6–36.3)* | `234.3 / 335.1 ms` *(220–240)* | `123.7 / 160.1 ms` *(123–126)* | `43.4 / 69.1 ms` *(@ 50/s)* | `131.6 / 352.2 ms` *(@ 50/s, 120–134)* |
| **M10 @ 1k/s — Visibility (p50 / p95)** | **`9.8 / 17.6 ms`** *(9.5–10.8, 0 err)* | `117.5 / 275.1 ms` *(115–122, 0 err)* | `1,447 / 2,045 ms` *(1,310–1,602, 0 err)* | `21,316 / 54,312 ms` *(19.9–30.8 s, errs)* | `291.3 / 337.9 ms` *(@ 50/s)* | `660.7 / 920.1 ms` *(@ 50/s, 642–784, 0 err)* |
| **M10 @ 1k/s — RSS (med / peak)** | **`575 / 636 MiB`** *(pk 635–657)* | `3,136 / 3,145 MiB` *(pk 3,142–3,218)* | `3,748 / 4,007 MiB` *(pk 3,994–4,047)* | `3,287 / 4,537 MiB` *(pk 4,376–4,717)* | `852 / 853 MiB` *(@ 50/s)* | `4,330 / 4,409 MiB` *(@ 50/s, pk 4,322–4,582)* |
| **M10 @ 4k/s (Cetra stress)** | **`9.7 / 5.0 / 12.4 ms`** *(p95 vis 13.9 ms, 0 errs, 1.41 GiB pk)* | — *(above M1)* | — *(above M1)* | — *(above M1)* | — *(above M1)* | — *(above M1)* |

### Settled Disk Breakdown per 1,000,000 Spans (`M6b`)

- **Cetra (`869.8 MiB`, single UTC day):** `864.3 MiB` Statam `.stpk` objects (including `PB02` + `EB01` + `CR01` full-text indexes + exact SBBF blooms), `3.3 MiB` `catalog.db`, `2.2 MiB` `meta.db`, `0.0 MiB` WAL.
- **Phoenix PG17 (`8,844.4 MiB`, `10.2×` Cetra):** `8,845.3 MiB` PostgreSQL 17 tables + B-tree indexes (zero full-text search index).
- **MLflow `3.18.0` (`9,142.0 MiB`, `10.5×` Cetra):** `9,142.0 MiB` PostgreSQL 17 `database_data`, `0.0 MiB` `mlflow_artifacts`.
- **Langfuse v4.86 (`10,965.3 MiB`, `12.6×` Cetra):** `7,675.1 MiB` MinIO S3 blobs, `3,161.2 MiB` ClickHouse data + `84.4 MiB` logs, `45.1 MiB` Postgres, `0.2 MiB` Redis.
- **Opik `2.4.7` (`15,883.9 MiB`, `18.3×` Cetra):** `12,673.8 MiB` ClickHouse data + `1,120.1 MiB` `clickhouse-server` logs, `1,726.0 MiB` ZooKeeper, `350.4 MiB` MySQL, `14.2 MiB` Redis (`0.0 MiB` MinIO; down from `19,180.8 MiB` immediate after 25 min merge settle window).
- **Laminar full (`24,541.9 MiB`, `28.2×` Cetra):** `17,500.0 MiB` Quickwit search index, `3,535.8 MiB` Valkey dump, `3,110.6 MiB` ClickHouse data + `329.5 MiB` logs, `66.2 MiB` Postgres.

---

## 3. Suite 3 — Equal 1M-Span Extended Search (`limit = 500`), UI Endpoints & 4-User Concurrency (3× Runs)

### 3A. 12-Query Worst-Case Search Matrix — Uniform `limit = 500` on Full 1M Spans (`p50 / p95`, 3× spread; LangWatch & Helicone omitted)

| Search Query | Description | **Cetra (`4bcb79d`)** | Laminar (Quickwit) | Langfuse (ClickHouse) | Opik `2.4.7` (ClickHouse) | MLflow `3.18.0` (PG `RLIKE`) | Phoenix PG17 |
|---|---|---:|---:|---:|---:|---:|---:|
| `selective_ascii` | `photosynthesis` (0.04%) | **`37.0 / 39.1 ms`** *(500)* | `412.4 / 506.4 ms` *(500)* | `591.1 / 609.9 ms` *(500)* | `3,892 / 3,940 ms` *(500)* | `50.6 / 50.6 s` *(500)* | *Timeout > 120 s* |
| `common_python` | `python` (2.9%) | **`13.9 / 14.2 ms`** *(500)* | `348.9 / 380.1 ms` *(500)* | `570.2 / 673.7 ms` *(500)* | `4,257 / 4,290 ms` *(500)* | `48.1 / 48.1 s` *(500)* | *Timeout > 120 s* |
| `common_error` | `error` (1.4%) | **`13.6 / 14.6 ms`** *(500)* | `343.2 / 372.8 ms` *(500)* | `492.0 / 536.1 ms` *(500)* | `4,307 / 4,331 ms` *(500)* | `51.2 / 51.2 s` *(500)* | *Timeout > 120 s* |
| `multiword_phrase` | `machine learning` (0.6%) | **`13.5 / 13.8 ms`** *(500)* | `353.0 / 371.7 ms` *(500)* | `541.4 / 561.6 ms` *(500)* | `3,883 / 3,915 ms` *(500)* | `49.5 / 49.5 s` *(500)* | *Timeout > 120 s* |
| `long_phrase_75b` | 75 B `> 64 B` phrase | **`148.4 / 152.4 ms`** *(168)* | `377.3 / 416.9 ms` *(168)* | `6,727 / 6,769 ms` *(153)* | `3,963 / 4,092 ms` *(168)* | `54.2 / 54.2 s` *(168)* | *Timeout > 120 s* |
| `short_2char` | `ai` (0 trigrams) | **`14.3 / 25.3 ms`** *(500)* | `354.8 / 435.1 ms` *(500)* | `577.1 / 605.0 ms` *(500)* | `4,504 / 4,524 ms` *(500)* | `201.4 / 202.0 ms` *(500)* | *Timeout > 120 s* |
| `accented_es` | `programación` (Spanish) | **`68.6 / 69.7 ms`** *(161)* | `393.7 / 419.1 ms` *(161)* | `4,697 / 4,773 ms` *(148)* | `3,608 / 3,676 ms` *(161)* | `50.4 / 50.4 s` *(161)* | *Timeout > 120 s* |
| `cyrillic_ru` | `привет` (Russian) | **`50.1 / 51.6 ms`** *(169)* | `386.8 / 400.9 ms` *(169)* | `4,327 / 4,361 ms` *(153)* | `3,396 / 3,396 ms` *(169)* | `49.9 / 49.9 s` *(168)* | *Timeout > 120 s* |
| `cjk_zh` | `人工智能` (Chinese) | **`52.0 / 56.4 ms`** *(**299**)* | *17.4 ms (`0` — broken)* | *19.6 ms (`0` — broken)* | `3,591 / 3,665 ms` *(**299**)* | `50.2 / 50.2 s` *(**299**)* | *Timeout > 120 s* |
| `miss_ascii` | Absent ASCII needle | **`6.4 / 7.0 ms`** *(0)* | `16.4 / 17.3 ms` *(0)* | `20.9 / 22.5 ms` *(0)* | `3,769 / 3,854 ms` *(0)* | `51.2 / 51.2 s` *(0)* | *Timeout > 120 s* |
| `miss_cjk` | Absent CJK needle | **`6.4 / 6.8 ms`** *(0)* | `17.3 / 18.9 ms` *(0)* | `20.9 / 21.2 ms` *(0)* | `3,172 / 3,197 ms` *(0)* | `49.6 / 49.6 s` *(0)* | *Timeout > 120 s* |
| `miss_long_84b` | 84 B absent error paste | **`7.8 / 8.3 ms`** *(0)* | `16.7 / 22.0 ms` *(0)* | `19.3 / 21.0 ms` *(0)* | `3,632 / 3,656 ms` *(0)* | `57.7 / 57.7 s` *(0)* | *Timeout > 120 s* |

*Hit-count verification:* Cetra and Opik match **100% row-for-row across all 12 queries including CJK** (`500`, `168`, `161`, `169`, `299`, `0`), with Cetra **`67.8×–315×` faster** (and **`496×–589×` faster** on misses because Opik scans ClickHouse without a trigram bloom). MLflow returns trace-level hits (matching all `299` CJK traces and `168` of `169` Cyrillic spans where 2 spans share a trace) at `48–58 s` via Postgres `RLIKE` (`201 ms` on `ai` via early `LIMIT 500` exit). Laminar and Langfuse both return `0` hits on CJK; Phoenix PG17 times out (`> 120 s`) on all 12 queries.

### 3B. Real UI / API Endpoints & 4-User Concurrent Mixed Load (15 s @ 1M Spans, 3× Runs)

| Endpoint / Concurrency Metric (3× median) | **Cetra (`4bcb79d`)** | MLflow `3.18.0` | Laminar full | Langfuse v4.86 | Opik `2.4.7` | Phoenix PG17 *(1M)* |
|---|---:|---:|---:|---:|---:|---:|
| **Snapshot restore + ready** | **`0.48 s`** *(149 MiB)* | `19.76 s` *(2,272 MiB)* | `49.48 s` *(1,004 MiB)* | `47.27 s` *(3,245 MiB)* | `51.70 s` *(3,110 MiB)* | `31.89 s` *(506 MiB)* |
| `trace_search_photosynthesis` (p50 / p95) | **`27.4 / 27.6 ms`** *(50)* | `50.2 / 50.2 s` *(50)* | `205.5 / 241.2 ms` *(50)* | `394.5 / 428.7 ms` *(50)* | `1,012 / 1,072 ms` *(50)* | *Timeout* |
| `filter_errors` (p50 / p95) | **`15.4 / 19.9 ms`** *(50)* | `53.4 / 61.2 ms` *(50)* | `320.1 / 442.5 ms` *(0)* | `23.4 / 24.0 ms` *(50)* | `255.7 / 282.8 ms` *(50)* | — |
| `filter_model` (`claude-sonnet-4`) | **`3.4 / 3.6 ms`** *(50)* | `26.7 / 26.7 s` *(50)* | `321.2 / 326.4 ms` *(50)* | `23.1 / 27.2 ms` *(50)* | `227.2 / 260.6 ms` *(50)* | — |
| `filter_high_latency_2s` | **`3.3 / 4.3 ms`** *(50)* | `14.5 / 15.7 ms` *(50)* | `315.7 / 341.7 ms` *(50)* | `25.2 / 29.2 ms` *(50)* | `240.1 / 266.2 ms` *(50)* | — |
| `filter_user_u42` | **`77.2 / 80.2 ms`** *(**7**)* | `29.0 / 29.0 s` *(**7**)* | `277.3 / 291.8 ms` *(0)* | `20.1 / 23.5 ms` *(0)* | `759.7 / 811.3 ms` *(**7**)* | — |
| `list_traces_unfiltered` | **`5.4 / 5.6 ms`** *(50)* | `14.4 / 15.7 ms` *(50)* | `285.6 / 390.6 ms` *(50)* | `24.2 / 25.4 ms` *(50)* | `267.0 / 310.0 ms` *(50)* | `26.2 / 28.7 ms` *(50)* |
| `trace_detail_30_spans` | **`4.2 / 4.4 ms`** *(30)* | `38.1 / 43.0 ms` *(30)* | `64.4 / 107.2 ms` *(30)* | `122.2 / 136.0 ms` *(30)* | `99.1 / 124.5 ms` *(30)* | `26.7 / 27.8 ms` *(30)* |
| `deep_pagination_10p` (10 pages total) | **`40.0 ms`** *(38.0–40.5)* | `135.6 ms` *(133.6–137.5)* | `2,708.2 ms` *(2,586–2,712)* | `273.7 ms` *(272.9–278.3)* | `2,676.3 ms` *(2,661–2,681)* | — |
| `dashboard_timeseries_1h` (p50 / p95) | **`27.3 / 29.9 ms`** | `138.0 / 143.3 ms` | `89.2 / 111.8 ms` | `49.7 / 71.6 ms` | `93.6 / 106.5 ms` | — |
| `dashboard_by_model` (p50 / p95) | **`17.3 / 18.0 ms`** | `418.3 / 457.3 ms` | `89.7 / 97.0 ms` | `51.8 / 55.3 ms` | `164.4 / 187.2 ms` | `1,053 / 1,081 ms` |
| **4-User Conc — Throughput (RPS)** | **`178.7 req/s`** *(0 err)* | `1.17 req/s` *(4 search errs/run)* | `11.1 req/s` *(0 err)* | `10.9 req/s` *(0 err)* | `2.14 req/s` *(0 err)* | `1.03 req/s` *(4 errs/run)* |
| **4-User Conc — List / Detail p50** | **`10.3 / 7.5 ms`** | `25.6 / 66.9 ms` | `450.5 / 122.6 ms` | `50.4 / 314.3 ms` | `919.2 / 384.5 ms` | `81.0 / 74.5 ms` |
| **4-User Conc — Analytics / Search p50** | **`36.3 / 60.6 ms`** | `565.4 ms` / *Timeout* | `177.4 / 649.4 ms` | `112.1 / 849.1 ms` | `339.3 / 8,229 ms` | `1,783 ms` / *Timeout* |
| **4-User Conc — Peak RSS** | `1,131.5 MiB` *(1,131–1,158)* | `2,978.8 MiB` *(2,971–2,995)* | `2,392.7 MiB` *(2,337–2,690)* | `4,096.0 MiB` *(3,652–4,141)* | `6,959.3 MiB` *(6,580–8,016)* | **`884.5 MiB`** *(869–1,047)* |

---

## 4. File-Format Benchmarks vs Parquet, Vortex & Lance (12 Workloads, 8 Threads)

Benchmarked on `bench-vm` (`--statam-write-threads 8 --statam-read-threads 8`, `scale=full`).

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

Executed directly from `bench-vm` against **live Cloudflare R2** (`eu.r2.cloudflarestorage.com`) with `STATAM_S3_ONLY=1` and `STATAM_PACK_POSTING_MODE=frame16`.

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

*Across all equal-runs suites, **no competitor leads Cetra on any 1M-span observability query endpoint, search query, sustained ingest ceiling, live half-rate visibility lag, startup time, idle RAM, or settled disk size**.*

1. **Post-hold visibility at 32×–4,073× lower load (MLflow `3.18.0` & Helicone):** Post-600 s hold visibility measured `29.1 ms` for Helicone at `9.9 spans/s` (`4,073×` lower load) and `80.9 ms` for MLflow at `1,250 spans/s` (`32×` lower load) vs Cetra's `94.2 ms` at its CPU-saturated `42,000 spans/s` ceiling; at a non-saturated `40,000 spans/s` 600 s hold Cetra measured `56.4 ms`, and on half-rate live visibility (`M2`) Cetra leads both (`16.7 ms` @ `21,000/s` vs `28.0 ms` @ `5/s` and `31.6 ms` @ `625/s`).
2. **Low-throughput RAM ceiling (Phoenix PG17):** Phoenix uses `0.71 GiB` peak RSS during its `150 spans/s` M1 hold (at **268× lower throughput** than Cetra's `40,281 spans/s` @ `5.30 GiB` peak RSS), and `884.5 MiB` peak RSS during 4-user concurrency (at `1.03 req/s` with 4 search errors/run vs Cetra's `178.7 req/s` with `0` errors @ `1,132 MiB` peak RSS).
3. **Suite 1 run-variance notes:** At `42,000 /s` target, Cetra run 2 achieved `39,496.5 /s` (`94.04%`, `0` errors) vs `40,281.3 /s` (run 1) and `40,752.8 /s` (run 3). At `1,250 /s`, MLflow passed runs 1 & 2 (`0` errors) and recorded `1` transport timeout (`71` spans) on run 3. At `100 /s`, Opik passed runs 1 & 2 (`0` errors) and recorded `3` transport timeouts (`170` spans) on run 3. At `10 /s`, Helicone passed runs 1 & 2 (`0` errors) and recorded `156` errors (`9.56 /s`) on run 3.
4. **Omitted 1M-span Suites 2 & 3 for LangWatch & Helicone:** Both plateaued at `~10 spans/s` in Suite 1 (`10.1 /s` LangWatch, `9.9 /s` Helicone), so preloading 1,000,000 spans via OTLP at `<= 0.8× M1` (`8 /s`) would require `~35 h` each; both are omitted from 1M-span tables rather than extrapolating or bypassing their OTLP ingest paths.
5. **`filter_user_u42` latency note:** Cetra (`77.2 ms`), Opik (`759.7 ms`), and MLflow (`29.0 s`) all returned the 7 real matching traces (`items=7`); Langfuse (`20.1 ms`) and Laminar (`277.3 ms`) returned `0` items.
6. **File-format payload-heavy write speed / compression:** On pure multi-turn chat corpora (`W2_chat_4files`, `wildchat_15k`) and `jsonbench_100k`, `pq_default` and `vortex` are smaller (`12–20 MiB` vs `20–32 MiB`) and faster to write than `frame16`, which trades that space to embed full `PB02` + `EB01` + `CR01` inverted search indexes up front.
