# `cetra-format` & `cetra-storage` — Complete S3 & Local NVMe Benchmark Report (`M1`–`M7`)

> **Note:** This is a point-in-time snapshot (`2026-12-05`, commit `2c03cb5`); the current format benchmark harness lives at [`tools/bench/format/`](../../tools/bench/format/README.md).

- **Date:** 2026-12-05
- **Branch / Commit:** `perf/s3-format-opt` @ `2c03cb5` (49 linear commits on top of PR #349 `eb8cbdc`, covering Phase 1 `M1`–`M4b` + Phase 2 `M5`–`M7`)
- **Benchmark Host (`big-server-vm`):** Linux `x86_64`, Intel Core i7-8700 (6C/12T), 94 GiB RAM, `--release` (`STATAM_BENCH_SCALE=full`, `frame16` default pack posting mode)
- **Object Store:** Live **Cloudflare R2** (`STATAM_REAL_S3=direct` and `STATAM_REAL_S3=readcache`, `1 MiB` ReadCache)
- **Competitors Tested (Same-Window Head-to-Head, 0 Parity Mismatches Across All Queries):**
  1. `pq_default` — Apache Parquet `59.3` default writer (`ZSTD(3)`)
  2. `pq_tuned` — Apache Parquet `59.3` tuned writer (`ZSTD(3)`, smaller pages/RGs)
  3. `pq_cetra` — Cetra's production Parquet configuration (`ZSTD(3)`, sort key, dictionary + Bloom columns)
  4. `vortex` — Vortex `0.95.0`
  5. `lance` — Lance `14.0.3`
  6. `cetra` (`statam_l1` compacted `.cetra` + `.ctpk`; `statam_l0` live ingest)

---

## 1. Executive Summary

| Benchmark Suite | Cetra Result | vs Parquet (`default` / `tuned` / `cetra`) | vs Vortex `0.95.0` | vs Lance `14.0.3` | Win Rate |
|---|---|---|---|---|---|
| **Live R2 Direct (87q, 17 workloads)** | **131.6 ms** *(Async r1)* · **133.1 ms** *(r2)* · **816 GETs · 618 MiB** | **1.93×** / **2.66×** / **2.00× faster** (`2.57×` less egress vs default) | **2.02× faster** (`8.1×` fewer GETs, `2.17×` less egress) | **3.20× faster** (`43.7×` fewer GETs, `1.70×` less egress) | **17 / 17 workloads #1** · **69 / 87 queries #1** |
| **Live R2 ReadCache 1 MiB (87q, 17 workloads)** | **156.1 ms** · **398 GETs · 521 MiB** | **1.41×** / **1.69×** / **1.41× faster** (`2.20×` less egress vs default) | **1.39× faster** (`1.85×` fewer GETs, `2.12×` less egress) | **2.09× faster** (`2.20×` fewer GETs, `1.96×` less egress) | **14 / 17 workloads #1** · **49 / 87 queries #1** |
| **Local NVMe Warm CPU (85q, 17 workloads)** | **0.6257 ms** geomean (`statam_l1`) | **12.6×** / **10.5×** / **10.7× faster** | **12.2× faster** | **12.8× faster** | **15 / 17 workloads #1** · **76 / 85 queries #1** |
| **Stored Size (18 workloads)** | **422.85 MiB** *(incl. embedded trigram indexes)* | `+7.5%` / `+2.7%` / `+6.2%` (`-1.80%` vs `eb8cbdc`; `wide_1000` **−32% vs PQ**) | `+13.5%` (`wide_1000` **−21% vs Vortex**) | **−29.0% smaller** (`596.0 MiB`) | Smaller than `eb8cbdc` on all 18 workloads |
| **Write Speed (18 workloads, 1T)** | `L0` **5.39 s** · `L1` **10.70 s** | `L0` ~parity (`4.99–5.07 s`); `L1` −1.9% faster vs `eb8cbdc` | `L0` **3.1× faster** · `L1` **1.57× faster** (`16.78 s`) | `L0` `1.37×` (`3.93 s`) | Zero write regression vs `eb8cbdc` |
| **Peak Heap (`TrackingAllocator`, `W1_agents`)** | Write **117 MiB** · Pt **7.1 MiB** · Substr **1.4 MiB** | Pt **185× less RAM** · Substr **888× less RAM** vs `pq_cetra` | Write **8.4× less RAM** · Substr **355× less RAM** | — | Lowest read heap on LLM payloads |
| **Production `cetra-storage` Live R2 (`M7`)** | SQL substring: **323.3 ms cold → 159.4 ms warm** | — | — | — | **2.03×** warm-metadata speedup (`ReadCache` off) |
| **Production `cetra-storage` Local Benches** | `ingest_bench` **27.6k spans/s** (0 retries) · `trace_bench` **9/9 PASS** (`2.2–38.8 ms` p50) | — | — | — | 0 differing IDs across 100k traces (4.76 GB) |

---

## 2. Live Cloudflare R2 — Direct Mode (87 Queries, Same Window)

### 2.1 Overall Head-to-Head Summary

| Format | 87q Geomean | Ratio vs Cetra Async | Cetra Wins | `sb7` (38q) | `external` (30q) | `lance` (19q) | Total GETs | Total Egress |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| **Cetra `statam_l1` Async (`r1` / `r2`)** | **131.6 ms** / **133.1 ms** | **1.00×** | **69 / 87 #1** *(both runs)* | **113.1 ms** | **128.4 ms** | **193.4 ms** | **816** | **618.0 MiB** |
| **Cetra `statam_l1` Sync** | 152.5 ms | 1.16× | 64 / 87 #1 | 149.5 ms | 133.7 ms | 195.3 ms | 824 | 620.2 MiB |
| `pq_default` | 254.2 ms | **1.93× slower** | **77 / 87** | 224.2 ms | 178.7 ms | 569.9 ms | 1,153 | 1,588.3 MiB *(2.57×)* |
| `pq_cetra` | 262.6 ms | **2.00× slower** | **80 / 87** | 253.7 ms | 183.1 ms | 501.3 ms | 1,044 | 989.3 MiB *(1.60×)* |
| `vortex` | 266.0 ms | **2.02× slower** | **75 / 87** | 239.4 ms | 161.6 ms | 722.2 ms | 6,617 *(8.1×)* | 1,341.4 MiB *(2.17×)* |
| `pq_tuned` | 350.7 ms | **2.66× slower** | **82 / 87** | 262.0 ms | 312.2 ms | 754.6 ms | 1,340 | 966.1 MiB *(1.56×)* |
| `lance` | 420.9 ms | **3.20× slower** | **85 / 87** | 414.8 ms | 328.5 ms | 641.0 ms | 35,663 *(43.7×)* | 1,051.4 MiB *(1.70×)* |

### 2.2 Per-Workload Direct R2 Geomean (`ms`) — **17 / 17 Sweep**

| Workload | Q | **Cetra Async** | Cetra Sync | `pq_default` | `pq_tuned` | `pq_cetra` | `vortex` | `lance` | Speedup vs #2 |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `W1_agents` | 9 | **115.4** | 109.8 | 211.5 | 273.4 | 273.1 | 252.1 | 384.4 | **1.83×** |
| `W2_chat_4files` | 9 | **122.5** | 328.9 | 419.6 | 486.7 | 431.8 | 456.8 | 912.6 | **3.43×** |
| `W3_scores` | 4 | **95.3** | 87.6 | 121.1 | 134.4 | 173.2 | 136.8 | 312.0 | **1.27×** |
| `W3_spans` | 7 | **108.5** | 130.7 | 212.8 | 294.4 | 298.7 | 196.5 | 337.6 | **1.81×** |
| `W4_adversarial` | 9 | **110.2** | 130.4 | 173.7 | 166.1 | 153.0 | 178.0 | 271.1 | **1.39×** |
| `blobs_2k` | 4 | **106.8** | 94.3 | 1383.5 | 460.9 | 337.1 | 1576.0 | 177.4 | **1.66×** |
| `clickbench_100k` | 8 | **113.1** | 110.7 | 164.4 | 355.6 | 163.3 | 171.4 | 280.6 | **1.44×** |
| `dataloader_100k` | 1 | **10903.5** | 9624.7 | 12876.2 | 29847.2 | 14259.6 | 15171.7 | 32626.4 | **1.18×** |
| `fineweb_40k` | 4 | **327.7** | 350.3 | 959.5 | 1119.0 | 845.4 | 784.6 | 923.0 | **2.39×** |
| `hermes_fc` | 4 | **108.3** | 110.0 | 130.2 | 122.5 | 118.8 | 123.7 | 239.3 | **1.10×** |
| `jsonbench_100k` | 5 | **161.7** | 164.2 | 222.6 | 524.5 | 229.9 | 207.0 | 462.5 | **1.28×** |
| `nested_100k` | 3 | **136.4** | 160.2 | 218.0 | 555.1 | 267.7 | 220.2 | 437.3 | **1.60×** |
| `random_access_250k` | 2 | **221.9** | 220.2 | 420.4 | 757.8 | 454.9 | 269.3 | 661.1 | **1.21×** |
| `row_filter_100k` | 6 | **95.3** | 108.6 | 154.2 | 313.1 | 142.7 | 109.9 | 235.7 | **1.15×** |
| `tpch_lineitem_500k` | 3 | **179.6** | 207.1 | 315.4 | 1011.3 | 715.0 | 301.0 | 485.6 | **1.68×** |
| `wide_1000_25k` | 4 | **100.6** | 94.4 | 204.9 | 335.8 | 239.0 | 668.4 | 987.5 | **2.04×** |
| `wildchat_15k` | 5 | **151.8** | 181.3 | 179.1 | 223.2 | 200.4 | 183.8 | 435.7 | **1.18×** |

---

## 3. Live Cloudflare R2 — 1 MiB ReadCache Mode (All 87 Queries)

### 3.1 Overall ReadCache Summary

| Format | Shared Q | Geomean (ms) | Ratio vs Cetra | Cetra Wins | Total GETs | Total Egress |
|---|---:|---:|---:|---:|---:|---:|
| **Cetra `statam_l1`** | 87 | **156.1 ms** | **1.00×** | **49 / 87 #1 overall** | **398** | **521.3 MiB** |
| `vortex` | 87 | 217.7 ms | **1.39× slower** | **67 / 87** | 738 | 1,105.0 MiB *(2.12×)* |
| `pq_default` | 87 | 220.4 ms | **1.41× slower** | **61 / 87** | 699 | 1,144.3 MiB *(2.20×)* |
| `pq_cetra` *(sb7)* | 38 | 210.3 ms *(vs 149.5)* | **1.41× slower** | **28 / 38** | 170 *(vs 131)* | 178.2 *(vs 143.8)* |
| `pq_tuned` | 87 | 264.3 ms | **1.69× slower** | **72 / 87** | 555 | 727.9 MiB *(1.40×)* |
| `lance` | 87 | 325.9 ms | **2.09× slower** | **77 / 87** | 874 | 1,020.1 MiB *(1.96×)* |

### 3.2 Per-Workload ReadCache Geomean (`ms`) — **14 / 17 Workloads #1**

| Workload | Q | **Cetra RC** | `pq_default` | `pq_tuned` | `pq_cetra` | `vortex` | `lance` | Speedup vs #2 |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `W1_agents` | 9 | **119.6** | 189.1 | 281.9 | 196.1 | 210.8 | 284.5 | **1.58×** |
| `W2_chat_4files` | 9 | **228.5** | 275.5 | 291.8 | 276.1 | 279.5 | 567.3 | **1.21×** |
| `W3_scores` | 4 | 102.2 | **101.0** | 117.7 | 161.1 | 146.5 | 262.5 | 0.99× |
| `W3_spans` | 7 | **151.7** | 203.2 | 278.8 | 297.6 | 203.5 | 339.5 | **1.34×** |
| `W4_adversarial` | 9 | **143.0** | 165.0 | 156.5 | 147.5 | 183.1 | 199.0 | **1.03×** |
| `blobs_2k` | 4 | **199.9** | 1089.7 | 611.8 | — | 1221.9 | 296.0 | **1.48×** |
| `clickbench_100k` | 8 | **147.0** | 165.9 | 275.8 | — | 163.7 | 241.9 | **1.11×** |
| `dataloader_100k` | 1 | **739.8** | 1849.9 | 2068.5 | — | 1418.0 | 823.2 | **1.11×** |
| `fineweb_40k` | 4 | **532.2** | 832.0 | 1213.0 | — | 847.9 | 1377.5 | **1.56×** |
| `hermes_fc` | 4 | 103.3 | **95.7** | 103.2 | — | 115.5 | 159.4 | 0.93× |
| `jsonbench_100k` | 5 | **185.8** | 249.9 | 304.5 | — | 199.9 | 384.7 | **1.08×** |
| `nested_100k` | 3 | **143.9** | 233.3 | 311.3 | — | 165.4 | 206.9 | **1.15×** |
| `random_access_250k` | 2 | **267.7** | 322.4 | 707.8 | — | 318.9 | 574.3 | **1.19×** |
| `row_filter_100k` | 6 | **56.8** | 107.1 | 103.8 | — | 64.7 | 143.7 | **1.14×** |
| `tpch_lineitem_500k` | 3 | 309.4 | 328.8 | 649.8 | — | **287.0** | 575.7 | 0.93× |
| `wide_1000_25k` | 4 | **120.7** | 190.3 | 264.7 | — | 193.9 | 452.6 | **1.58×** |
| `wildchat_15k` | 5 | **146.7** | 203.7 | 168.4 | — | 202.7 | 438.4 | **1.15×** |

---

## 4. Local NVMe — Warm CPU, Storage Size & Write Speed (85 Queries / 18 Workloads)

### 4.1 Overall Local Summary

| Format | Warm CPU Geomean | Ratio vs `statam_l1` | `#1` Wins | Total Size (18 wls) | Total Write (18 wls, 1T) |
|---|---:|---:|---:|---:|---:|
| **Cetra `statam_l1`** *(compacted)* | **0.6257 ms** | **1.00×** | **76 / 85** | **422.85 MiB** | 10,699 ms |
| **Cetra `statam_l0`** *(live ingest)* | 0.7904 ms | 1.26× | — | 600.28 MiB | **5,393 ms** |
| `pq_tuned` | 6.5551 ms | **10.5× slower** | 1 / 85 | 411.74 MiB | 4,985 ms |
| `pq_cetra` | 6.6691 ms | **10.7× slower** | 0 / 85 | 398.12 MiB | 5,006 ms |
| `vortex` | 7.6337 ms | **12.2× slower** | 3 / 85 | 372.68 MiB | 16,780 ms |
| `pq_default` | 7.8601 ms | **12.6× slower** | 0 / 83 | 393.22 MiB | 5,069 ms |
| `lance` | 8.0340 ms | **12.8× slower** | 6 / 85 | 595.97 MiB | 3,928 ms |

### 4.2 Per-Workload Local NVMe Warm CPU Geomean (`ms`) — **15 / 17 Workloads #1**

| Workload | Q | **Cetra L1** | Cetra L0 | `pq_default` | `pq_tuned` | `pq_cetra` | `vortex` | `lance` | Speedup vs #2 |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `W1_agents` | 8 | **0.163** | 0.513 | 14.450 | 14.962 | 15.158 | 12.391 | 7.022 | **43.0×** |
| `W2_chat_4files` | 9 | **0.101** | 0.200 | 5.690 | 2.351 | 2.519 | 4.928 | 3.047 | **23.3×** |
| `W3_scores` | 4 | **0.099** | 0.117 | 5.584 | 0.968 | 1.091 | 1.992 | 2.456 | **9.8×** |
| `W3_spans` | 6 | **1.297** | 1.273 | 19.077 | 22.231 | 22.366 | 7.589 | 11.560 | **5.9×** |
| `W4_adversarial` | 8 | **0.636** | 0.301 | 3.096 | 3.214 | 2.882 | 3.950 | 2.364 | **3.7×** |
| `blobs_2k` | 4 | **0.229** | 0.238 | 2.558 | 3.084 | 2.640 | 60.292 | 0.932 | **4.1×** |
| `clickbench_100k` | 8 | **0.549** | 0.464 | 2.591 | 2.385 | 2.497 | 2.326 | 11.842 | **4.2×** |
| `dataloader_100k` | 1 | 832.609 | 1022.214 | 2299.304 | 2346.859 | 2267.850 | 1608.001 | **559.434** | 0.7× |
| `fineweb_40k` | 4 | **2.029** | 6.756 | 78.288 | 71.112 | 78.433 | 80.569 | 54.215 | **26.7×** |
| `hermes_fc` | 4 | **0.064** | 0.106 | 0.671 | 0.630 | 0.671 | 1.442 | 2.153 | **9.8×** |
| `jsonbench_100k` | 5 | **2.758** | 3.666 | 10.657 | 9.128 | 10.527 | 7.435 | 30.923 | **2.7×** |
| `nested_100k` | 3 | **5.770** | 8.643 | 30.018 | 30.633 | 28.604 | 9.753 | 20.539 | **1.7×** |
| `random_access_250k` | 2 | 8.111 | 17.411 | 38.354 | 39.075 | 41.149 | 25.496 | **5.948** | 0.7× |
| `row_filter_100k` | 6 | **0.559** | 0.369 | 2.751 | 2.492 | 2.571 | 1.979 | 7.789 | **3.5×** |
| `tpch_lineitem_500k` | 3 | **5.112** | 6.647 | 20.548 | 22.129 | 21.750 | 16.029 | 14.073 | **2.8×** |
| `wide_1000_25k` | 4 | **1.232** | 0.937 | 6.373 | 7.247 | 6.730 | 8.576 | 8.769 | **5.2×** |
| `wildchat_15k` | 5 | **0.397** | 0.658 | 6.713 | 6.163 | 6.716 | 9.101 | 27.052 | **15.5×** |

---

## 5. Peak Heap Memory (`peak_mem_bench`, `TrackingAllocator`, `scale=full`)

| Workload / Op | `statam_l1` (1T / 8T) | `pq_cetra` (1T) | `vortex` (1T) | `strata` (20T) |
|---|---:|---:|---:|---:|
| `W3_spans` Write Peak Delta | **108.9 / 109.3 MiB** (`399 / 122 ms`) | 32.7 MiB (`441 ms`) | 97.5 MiB (`249 ms`) | 71.9 MiB (`1,240 ms`) |
| `W1_agents` Write Peak Delta | **114.6 / 117.2 MiB** (`824 / 508 ms`) | 37.5 MiB (`629 ms`) | 983.4 MiB (`8,967 ms`) | 939.5 MiB (`474 ms`) |
| `W3_spans` Read `point_lookup` | **1.89 MiB** (`0.86 ms`) | 194.1 MiB (`194.5 ms`) | 7.20 MiB (`10.7 ms`) | 0.95 MiB (`1.43 ms`) |
| `W3_spans` Read `substring_search` | **0.00 MiB** (`0.007 ms`) | 5.36 MiB (`1.63 ms`) | 2.54 MiB (`5.19 ms`) | N/A |
| `W1_agents` Read `point_lookup` | **7.14 MiB** (`2.41 ms`) | 1,321.8 MiB (`546.2 ms`) | 18.50 MiB (`13.0 ms`) | 6.81 MiB (`4.84 ms`) |
| `W1_agents` Read `substring_search` | **1.43 MiB** (`1.70 ms`) | 1,269.4 MiB (`1,059 ms`) | 507.4 MiB (`910 ms`) | 6.99 MiB (`17.5 ms`) |

---

## 6. Production `cetra-storage` Benchmarks (`2c03cb5`)

1. **Live Cloudflare R2 Cold-vs-Warm SQL Substring (`M7`, `ReadCache` disabled):**
   - Cold: `323.29 ms` → Warm median: **`159.36 ms`** (**2.03× speedup**), `MetadataCacheStats { hits: 20, misses: 5, entries: 2, bytes: 20_203, evictions: 0 }`, 8/8 matched rows verified.
2. **Sustained Ingest & Compaction (`ingest_bench`, `--release`, 30 s, 8 writers, realistic `oasst2` traces):**
   - **832,415 spans in 30.2 s = `27,589 spans/s`** (`133.7 MiB/s` Arrow, `0` backpressure retries, `0.32 s` flush drain).
   - Compaction: 2 passes, 0 failed, **36.42×** Arrow/file compression on L1, write amplification `1.46`.
3. **End-to-End Query SLA (`trace_bench`, `--release`, 100,000 traces / 130 files / 4.76 GB on disk):**
   - **9 / 9 queries PASS** with **0 differing IDs**: `Q1` `2.2 ms` (target `200`), `Q2` `16.4 ms` (`2000`), `Q2r-2h` `16.1 ms` (`2000`), `Q2r-15h` `38.8 ms` (`2000`), `Q3` `2.2 ms` (`500`), `Q6` `3.7 ms` (`200`), `Q4a` `3.7 ms` (`100`), `Q4b` `3.9 ms` (`1000`), `Q5` SQL `36.5 ms` (`2000`).

---

## 7. Milestone Progression & Tradeoff Log (`eb8cbdc` → `2c03cb5`)

| Milestone | Scope | Decision | Direct Async R2 (87q GM) | Stored Size |
|---|---|---|---:|---:|
| **Baseline (`eb8cbdc`)** | PR #349 (`M1`–`M2d-2`) | — | `169.1 ms` *(Sync `207.4 ms`)* | `430.58 MiB` |
| **`M1`** | Direct concurrent `get_range`, `2 MiB` WAN split, 1-RTT suffix open, `AsyncPackCache` | **KEPT** | `170.1 ms` *(−20 MiB egress)* | `430.58 MiB` |
| **`M2a`** | Contiguous `ShreddedMap`, SoA+Zstd Hot Tail, inline `CR01`, `192 KiB` tail hint | **KEPT** | `173.2 ms` | `428.9 MiB` |
| **`M2b`** | `.ctpk` trailer reorder, SoA+Zstd TOC, 1:1 `ExternalPackHint`, 0-GET pack pruning | **KEPT** | `145.2 ms` *(−14.1%)* | `428.5 MiB` |
| **`M3`** | `PB02`/`EB01` sizing, high-entropy index omit, `Encoding::Sparse` (`wide_1000` −47%) | **KEPT** *(`adaptive`/`adaptive32` opt-in; `frame16` kept default after local warm A/B)* | `140.3 ms` *(−17.0%)* | `422.84 MiB` |
| **`M4a`** | Multi-target `ScanStep`, concurrent pack opens/reads, RG-wide payload batching | **KEPT** | `133.5 ms` *(−21.1%)* | `422.84 MiB` |
| **`M4b`** | `Point` payloads, generalized `top_k`, cross-RG remote waves, 1-wave lookahead | **KEPT** | `136.8 ms` *(−19.1%, 16/17 wls)* | `422.84 MiB` |
| **`M5` (Tier 1)** | `PB02+EB01` fusion, `ts03_len == 0` skip, cooperative `AsyncPackCache` + `open_many`/`scan_many`, empirical `CONC=64`, `Point=64K`/`Scan=192K`, `2 MiB` split | **KEPT** *(`1 MiB` split & `512 KiB` gap empirically rejected)* | `129.7–130.7 ms` | `422.84 MiB` |
| **`M6a` (Tier 2)** | Inline small unindexed `.ctpk` TOC in `ExternalPackHint` (`<= 32 KiB`, Hot Tail `<= 160 KiB`) | **KEPT** *(`BL_take_1` 3→2 RTTs, `+19 KiB` size)* | `131.6–133.1 ms` | `422.85 MiB` |
| **`M6b` (Tier 2)** | Small `.ctpk` embedding (`< 4–8 MiB`) | **REJECTED** *(regressed every `hermes_fc` & `W1_agents` query)* | — | — |
| **`M6c` (Tier 2)** | Uncompressed raw bypass on `append_raw_bypass*` | **SKIPPED** *(would fail `+1%` size gate and add `+33%` R2 egress on `W4`)* | — | — |
| **`M7` (Tier 3)** | `cetra-storage` tail-retained cold open, `MetadataCacheStats`, S3 concurrency `64`, `pack_id` verification | **KEPT** *(`2.03×` live R2 SQL speedup)* | **`131.6 ms` (17/17 wls #1)** | **`422.85 MiB`** |

---

## 8. Verification Gates Passed (`2c03cb5`)

- `cargo fmt --all -- --check`: **PASS**
- `just lint` (full workspace + `ingest_bench`, `trace_bench`, `s3_chaos`, `s3_probe`, `cetra_bench`, `-D warnings`): **PASS**
- `cargo nextest run -p cetra-format -p cetra-storage -p cetra-column -p cetra-core -p cetra-query --all-features` (including full `crates/storage/tests/it/` crash/model/concurrent/soak/S3 suite): **2,281 / 2,281 PASSED**
- `cargo test --doc` (all 5 crates): **PASS**
- `just check-format-wasm`, `just check-format-boundary`, `just check-format-msrv` (`1.88.0`): **PASS**
- `just check-ee`, `just deny-policy`: **PASS**
- `0` new external dependencies; `0` `unsafe` added; `0` `Elastic-2.0` headers in `crates/format/`.

---

## 9. 3-Way Regression Audit (`main` vs `#349` vs `s3-opt`) & Post-Audit Fixes

A full 3-way audit compared `main` (`4fcfad99`), PR `#349` (`eb8cbdce`), and `s3-opt` (`2c03cb5b`) across both the 18-workload format suite and the full `cetra.sh/benchmarks/` (`cetra serve`) suite (Suite 1: M7 startup, 600s M1 hold @ 42k/s, M2 @ 21k/s, 50k M3/M4; Suite 2: 1M WOW; Suite 3: 1M Extended 12-query multilingual search `limit=500`, 9 UI/API endpoints, 10-page pagination, 4-user concurrency).

PR `#349` showed **0 regressions** vs `main`. The audit uncovered two isolated regressions introduced on `perf/s3-format-opt`, both now fixed and re-verified:

1. **`PB02` stop-gram threshold (`M3`, `crates/format/src/payload/posting.rs`):** Lowering `Frame` / `frame_dense_threshold` from `90%` → `50%` (`Block16` `60%` → `50%`) promoted common English trigrams appearing in 50%–90% of frames to `PB02_TAG_ALL`, collapsing trigram intersection selectivity on common/phrase queries. **Fix:** Restored `Frame` `90%`, `Block16` `60%`, `Chunk` `35%` (`.max(64)`), and `frame_dense_threshold` `90%` (`.max(64)`), while keeping `EB01` boundary sizing and `MAX_AUTO_POSTING_BUCKETS = 128`.
2. **`ReadCache` contiguous miss-run cap (`M1`, `crates/storage/src/read_cache.rs` & `docs/research/statam/bench/src/real_s3.rs`):** Capping contiguous 1 MiB ReadCache miss runs at `2 MiB` (`MAX_RUN_BLOCKS = 2`) amplified R2 GET counts (`293 → 398` GETs) on 6–10 MiB contiguous reads. **Fix:** Raised `MAX_RUN_BLOCKS` / `MAX_READCACHE_RUN_BLOCKS` from `2` → `16` (16 MiB), keeping `2 MiB` WAN splitting only for Direct mode.

### Before vs After Post-Audit Verification (`main` vs `#349` vs `s3-opt` before fix vs `s3-opt` after fix)

| Suite / Metric | `main` (`4fcfad99`) | PR `#349` (`eb8cbdce`) | `s3-opt` (before fix) | `s3-opt` (after fix) | Delta vs `main` |
|---|---:|---:|---:|---:|---:|
| **Stored size (18 wls, `statam_l1`)** | `430.37 MiB` | `430.58 MiB` | `422.85 MiB` | **`425.44 MiB`** | **`-1.15%`** |
| **Local NVMe warm geomean (84q)** | `0.6949 ms` | `0.6625 ms` | `0.6614 ms` | **`0.6586 ms`** | **`-5.2%`** |
| **Local `FW_substr_rare`** | `102.6 ms` | `97.4 ms` | `167.7 ms` *(regressed)* | **`97.8 ms`** | **`-4.7%`** |
| **Local `WC_Q4_unicode_ilike`** | `1.41 ms` | `1.36 ms` | `1.73 ms` *(regressed)* | **`1.44 ms`** | `+2.7%` |
| **Live R2 Direct Async geomean (87q)** | `187.35 ms` *(sync)* | `169.1 ms` | `141.26 ms` *(815g)* | **`124.74 ms` *(817g)*** | **`-33.4%`** |
| **Live R2 ReadCache 1 MiB geomean (87q)** | `152.26 ms` *(293g)* | `147.44 ms` *(412g)* | `148.41 ms` *(398g)* | **`127.99 ms` *(288g)*** | **`-15.9%` (`-5g`)** |
| **R2 ReadCache `RA_take_100`** | `177.9 ms` *(2g)* | — | `395.9 ms` *(6g)* | **`151.9 ms` *(2g)*** | **`-14.6%`** |
| **R2 ReadCache `TP_take_100`** | `213.2 ms` *(2g)* | — | `444.8 ms` *(6g)* | **`185.4 ms` *(2g)*** | **`-13.0%`** |
| **R2 ReadCache `FW_substr_rare`** | `1427.5 ms` *(11g)* | — | `2479.8 ms` *(48g)* | **`1374.7 ms` *(13g)*** | **`-3.7%`** |
| **1M Server `common_error` (`limit=500`)** | `13.5 ms` | `13.0 ms` | `126.5 ms` *(9.4×)* | **`14.5 ms`** | `+7.6%` |
| **1M Server `multiword_phrase` (`limit=500`)** | `13.0 ms` | `16.9 ms` | `194.8 ms` *(15.0×)* | **`14.2 ms`** | `+9.5%` |
| **1M Server `long_phrase_75b`** | `145.6 ms` | `143.5 ms` | `268.5 ms` *(1.84×)* | **`148.7 ms`** | `+2.1%` |
| **1M Server 4-user concurrency** | `110.5 rps` | `113.0 rps` | `112.4 rps` | **`111.5 rps`** | **`+1.0%`** |

Post-fix `macbook-m4-vm` gate: `cargo fmt --all -- --check`, `cargo clippy -p cetra-format -p cetra-storage --all-targets --all-features -- -D warnings`, `just check-format-wasm`, `just check-format-boundary`, `just check-format-msrv` (`1.88.0`), `cargo nextest run -p cetra-format --all-features`, `cargo nextest run -p cetra-storage --all-features --lib` (894/894), and `cargo nextest run -p cetra-storage --test it` (42/42) all **PASS**.
