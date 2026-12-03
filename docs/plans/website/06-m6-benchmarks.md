# M6: benchmarks

> **Amended 2026-12-02 (the user):** `/benchmarks/` is no longer in the header nav; it stays in the footer's Product column and is reached from the homepage Speed section. B2 step 5's `NAV` entry is history.

Status: planned 2026-12-01. Three phases, B1–B3, done in order, one commit each.

**Summary.** The site gets its benchmark numbers from the competitor run of 2026-12-01 (cetra against Langfuse, Laminar and Phoenix on one 6-core VM, `docs/research/benchmarks/full-competitor-benchmark-report.md`). One results file, `website/src/marketing/data/benchmarks.json`, holds every number. A loader validates it and formats the values. `/benchmarks/` shows five headline cards with bars, a table per group of results, and the setup with a link to the scripts. The homepage gets a Speed section with three of the cards, where the comparison section was. The FAQ's "Will one machine handle my traffic?" answer quotes two results from the file. Later, the harness writes the file; today it is copied by hand from the report, in the same format.

**Prerequisites**
- A branch cut from `origin/main` at `9207b30` or later, in a worktree under `.claude/worktrees/`.
- This plan's design commit (design §14, D-W-29) on that branch.
- **Before the PR merges, not before implementing:** the harness on main in `tools/bench/`, so the page's link to `https://github.com/cetra-ai/cetra/tree/main/tools/bench` works. Today it is uncommitted work in the `bench-statam` worktree. Landing it is not part of this plan (design §14, answer 3).

**Read first**
- `docs/website/00-design.md` §7 (checks), §6 (homepage sections, item 4b), §14 (the whole section).
- `docs/research/benchmarks/full-competitor-benchmark-report.md` §1A, §1B, §2A, §2B, §2C: the source of every number in B1's JSON.
- `website/src/marketing/data/compare.mjs`: `loadProduct` (how a data file is found from `process.cwd()`), `validate`, `textProblems`, `formatDate`. `compare.test.mjs`, first 60 lines (test style).
- `website/src/marketing/home/Compare.astro` (a paper-band homepage section with a table) and `website/src/pages/security.astro` (a marketing page's structure).
- `website/src/marketing/components/Section.astro`, `SectionHeading.astro`, `Button.astro`, `Card.astro`.
- `website/src/marketing/styles/base.css` (`.fact-table`, `.eyebrow`, `.muted`, `.visually-hidden`) and `tokens.css` (`--accent`, `--fg-muted`, `--line`, `--surface`, `--space-*`, `--text-*`, `--font-*`, `--radius-lg`).
- `website/src/marketing/routes.mjs`, `website/src/marketing/site.ts` (`NAV`, `FOOTER`).
- `website/scripts/check-marketing.mjs` `checkPage`: one `h1`, no skipped heading level, a name on every link, the 350 kB cap.
- `docs/plans/website/README.md` § "Conventions for every phase". **One change for this plan:** the rule "No performance numbers anywhere" is lifted for numbers read from `benchmarks.json`. No phase types a benchmark number anywhere else (copy, alt text, tests excepted).

## What it is, and what it is not

When M6 is done:
- `website/src/marketing/data/benchmarks.json` holds the run's numbers, and `benchmarks.mjs` rejects a malformed file at build time.
- `/benchmarks/` exists and is listed in the header nav and the footer.
- The homepage shows a Speed section after "Nothing else to run.", with three cards and a link to `/benchmarks/`.
- The FAQ's first answer quotes the sustained ingest rate and the time until a new span shows, from the file, and links to `/benchmarks/`.

Out of scope:
- The harness, and making it write the file (design §14, answers 2 and 3).
- A tradeoffs or caveats section (design §14, answers 1 and 8).
- Competitors that were not measured (answer 4), and the storage file-format results (answer 7).
- A per-page Open Graph image: the page uses the site's `og.png` like every other page.

## Decisions this plan relies on

| ID | Summary |
|---|---|
| Design §7 | Benchmark figures come only from the results file, with its machine, version and date |
| D-W-29, design §14 | The 2026-12-01 run is published now, from one file the harness will write; no caveats; only measured competitors; no file-format results; no tradeoffs section |
| Design §14 answer 1 | A value measured under other conditions than its row's carries a short `note` in its cell |
| Design §14 answer 8 | A result is included only where cetra leads, or ties, every value comparable to it; B1's validation enforces this |
| Design §6 item 4b | The homepage Speed section names the competitors and follows the Stack section |

The user's answers of 2026-12-01: publish today's numbers with no gaps stated (1); the harness writes the JSON (2B); the harness lives in `tools/bench/` (3B); only the measured competitors, others not mentioned (4); one page with headline results and tables (5A); a homepage section, the proof strip unchanged (6B); file-format results off the site (7A); no tradeoffs section.

## Versions

No new dependency.

## Phases

```
B1 (data, loader, tests) ──► B2 (card, table, /benchmarks/, nav) ──► B3 (homepage section, FAQ, status)
```

| Phase | Files |
|---|---|
| B1 | new `website/src/marketing/data/benchmarks.json`, new `website/src/marketing/data/benchmarks.mjs`, new `website/src/marketing/data/benchmarks.test.mjs`, `website/src/marketing/data/compare.mjs` (one `export` keyword) |
| B2 | new `website/src/marketing/components/BenchmarkCard.astro`, new `website/src/marketing/components/BenchmarkTable.astro`, new `website/src/pages/benchmarks.astro`, `website/src/marketing/routes.mjs`, `website/src/marketing/site.ts` |
| B3 | new `website/src/marketing/home/Speed.astro`, `website/src/pages/index.astro`, `website/src/marketing/home/Faq.astro`, `docs/plans/website/README.md` |

**Checks while iterating** (machine load rule): only the touched tests, `astro check` and Biome. No `astro build`, no `just check-docs` in a phase; the coordinator runs the build, `just check-docs` and the page screenshots once at the end.

Node is not on the default PATH: run `export PATH=$HOME/.local/share/nvm/v26.13.0/bin:$PATH` first.

---

## B1: the results file and its loader

**Goal:** `benchmarks.json` holds the run's numbers, and `benchmarks.mjs` loads, validates and formats them, with tests.

**Edit:**
- new `website/src/marketing/data/benchmarks.json`
- new `website/src/marketing/data/benchmarks.mjs`
- new `website/src/marketing/data/benchmarks.test.mjs`
- `website/src/marketing/data/compare.mjs`: only add `export` before `function textProblems(field, text)`.

**Steps**

1. In `compare.mjs`, change `function textProblems(field, text) {` to `export function textProblems(field, text) {`. Nothing else in that file changes.

2. Create `benchmarks.json` with exactly this content (values copied from the report; GiB values in the report are converted to MiB by ×1024 and rounded to one decimal):

```json
{
  "date": "2026-12-01",
  "machine": "Intel Core i7-8700 (6 cores, 12 threads), 94 GiB RAM, virtio SSD, Linux x86_64 VM; one product at a time",
  "dataset": "OpenAssistant oasst2 (Apache-2.0) as span text, seed 42, about 7.4 KiB per span, sent over OTLP/HTTP protobuf",
  "reproduce": "https://github.com/cetra-ai/cetra/tree/main/tools/bench",
  "products": [
    { "id": "cetra", "name": "cetra", "version": "main at 30c26fc, release build (codegen-units = 1)", "setup": "1 process, no containers" },
    { "id": "langfuse", "name": "Langfuse", "version": "4.86", "setup": "7 containers: web, worker, AI gateway, ClickHouse, Postgres, Redis, MinIO" },
    { "id": "laminar", "name": "Laminar", "version": "latest images of 2026-11-28 (app server sha256:d2457055)", "setup": "7 containers: app server, frontend, ClickHouse, Postgres, Quickwit, RabbitMQ, Valkey" },
    { "id": "phoenix", "name": "Phoenix", "version": "22.0.1", "setup": "2 containers: Phoenix, Postgres 17" }
  ],
  "groups": [
    { "id": "ingest", "title": "Ingest", "lede": "For each product, the highest send rate it held for 120 seconds with no rejected span, while achieving at least 95% of that rate and showing new spans in the trace list within 60 seconds. The rate shown is the one it achieved." },
    { "id": "browse", "title": "Browsing 1 million spans", "lede": "On 1 million stored spans: median latency, or total time where the test says so." },
    { "id": "concurrency", "title": "Four users at once", "lede": "Four clients mixing list, detail, search and dashboard calls for 15 seconds, on 1 million stored spans." },
    { "id": "search", "title": "Full-text search over 1 million spans", "lede": "Each product's own full-text search on 1 million stored spans, up to 500 results, median latency. Under each time, the number of results it returned." },
    { "id": "load", "title": "Under load", "lede": "Reads and memory while 1,000 spans per second arrive, on 1 million stored spans. Latencies are medians." },
    { "id": "resources", "title": "What it takes to run", "lede": "Memory, disk, start-up and services, each product in its own documented self-hosted setup." }
  ],
  "results": [
    { "id": "ingest-rate", "group": "ingest", "label": "Sustained ingest", "method": "Spans per second achieved over a 120 s hold at the highest rate that passed, 50 spans per request.", "unit": "spans/s", "better": "higher",
      "values": { "cetra": { "value": 41133.5 }, "langfuse": { "value": 1500.2 }, "laminar": { "value": 850 }, "phoenix": { "value": 200.8 } } },
    { "id": "visibility-lag", "group": "ingest", "label": "Time until a new span shows, at its top rate", "method": "Time from sending a span to finding it through the trace-list API, during the hold above.", "unit": "ms", "better": "lower",
      "values": { "cetra": { "value": 60.5 }, "langfuse": { "value": 41672 }, "laminar": { "value": 14087 }, "phoenix": { "value": 30084 } } },

    { "id": "trace-list", "group": "browse", "label": "Trace list, first page", "method": "The trace-list API, first page.", "unit": "ms", "better": "lower",
      "values": { "cetra": { "value": 6.1 }, "langfuse": { "value": 55.0 }, "laminar": { "value": 302.3 }, "phoenix": { "value": 24.4, "note": "on 100k spans" } } },
    { "id": "trace-list-filtered", "group": "browse", "label": "Trace list filtered by name", "method": "The same call filtered by span name.", "unit": "ms", "better": "lower",
      "values": { "cetra": { "value": 6.6 }, "langfuse": { "value": 55.4 }, "laminar": { "value": 275.9 }, "phoenix": { "value": 32.9, "note": "on 100k spans" } } },
    { "id": "trace-detail", "group": "browse", "label": "One trace of 30 spans", "method": "The trace API for one trace of 30 spans.", "unit": "ms", "better": "lower",
      "values": { "cetra": { "value": 9.6 }, "langfuse": { "value": 344.7 }, "laminar": { "value": 69.5 }, "phoenix": { "value": 24.0, "note": "on 100k spans" } } },
    { "id": "filter-errors", "group": "browse", "label": "Traces with errors", "method": "The trace list with an error filter, first page.", "unit": "ms", "better": "lower",
      "values": { "cetra": { "value": 12.01, "hits": 50 }, "langfuse": { "value": 24.48, "hits": 50 }, "laminar": { "value": 317.09, "hits": 0 } } },
    { "id": "filter-model", "group": "browse", "label": "Traces of one model", "method": "The trace list filtered by model, first page.", "unit": "ms", "better": "lower",
      "values": { "cetra": { "value": 3.78, "hits": 50 }, "langfuse": { "value": 24.61, "hits": 50 }, "laminar": { "value": 319.70, "hits": 50 } } },
    { "id": "filter-slow", "group": "browse", "label": "Traces slower than 2 s", "method": "The trace list filtered by latency, first page.", "unit": "ms", "better": "lower",
      "values": { "cetra": { "value": 4.92, "hits": 50 }, "langfuse": { "value": 25.49, "hits": 50 }, "laminar": { "value": 315.21, "hits": 50 } } },
    { "id": "filter-user", "group": "browse", "label": "Traces of one user", "method": "The trace list filtered by user id, first page.", "unit": "ms", "better": "lower",
      "values": { "cetra": { "value": 35.80, "hits": 7 }, "langfuse": { "value": 20.84, "hits": 0 }, "laminar": { "value": 289.59, "hits": 0 } } },
    { "id": "pagination", "group": "browse", "label": "Ten pages of the trace list", "method": "Pages 1 to 10, one after the other, total time.", "unit": "ms", "better": "lower",
      "values": { "cetra": { "value": 54.6 }, "langfuse": { "value": 286.7 }, "laminar": { "value": 2596 } } },
    { "id": "dashboard-timeseries", "group": "browse", "label": "Dashboard time series, last hour", "method": "The dashboard's time-series query.", "unit": "ms", "better": "lower",
      "values": { "cetra": { "value": 25.9 }, "langfuse": { "value": 53.91 }, "laminar": { "value": 89.41 } } },
    { "id": "dashboard-by-model", "group": "browse", "label": "Dashboard breakdown by model", "method": "The dashboard's group-by-model query.", "unit": "ms", "better": "lower",
      "values": { "cetra": { "value": 15.36 }, "langfuse": { "value": 54.01 }, "laminar": { "value": 100.14 } } },
    { "id": "concurrent-throughput", "group": "concurrency", "label": "Requests per second, 4 users at once", "method": "Requests answered per second, all calls together.", "unit": "req/s", "better": "higher",
      "values": { "cetra": { "value": 158.76 }, "langfuse": { "value": 11.57 }, "laminar": { "value": 10.89 } } },
    { "id": "concurrent-memory", "group": "concurrency", "label": "Peak memory, 4 users at once", "method": "Peak memory of the whole stack during those 15 s.", "unit": "MiB", "better": "lower",
      "values": { "cetra": { "value": 1237.4 }, "langfuse": { "value": 4694.8 }, "laminar": { "value": 2411.9 } } },

    { "id": "search-rare", "group": "search", "label": "“photosynthesis”, a rare word", "method": "In 0.04% of spans.", "unit": "ms", "better": "lower",
      "values": { "cetra": { "value": 33.05, "hits": 500 }, "langfuse": { "value": 616.23, "hits": 500 }, "laminar": { "value": 446.88, "hits": 500 }, "phoenix": { "value": 16158, "hits": 500, "note": "on 100k spans" } } },
    { "id": "search-python", "group": "search", "label": "“python”, a common word", "method": "In 2.9% of spans.", "unit": "ms", "better": "lower",
      "values": { "cetra": { "value": 18.86, "hits": 500 }, "langfuse": { "value": 598.33, "hits": 500 }, "laminar": { "value": 341.39, "hits": 500 }, "phoenix": { "value": 16011, "hits": 500, "note": "on 100k spans" } } },
    { "id": "search-error", "group": "search", "label": "“error”", "method": "In 1.4% of spans.", "unit": "ms", "better": "lower",
      "values": { "cetra": { "value": 20.39, "hits": 500 }, "langfuse": { "value": 500.34, "hits": 500 }, "laminar": { "value": 336.36, "hits": 500 }, "phoenix": { "value": 16084, "hits": 500, "note": "on 100k spans" } } },
    { "id": "search-phrase", "group": "search", "label": "“machine learning”, two words", "method": "In 0.6% of spans.", "unit": "ms", "better": "lower",
      "values": { "cetra": { "value": 19.16, "hits": 500 }, "langfuse": { "value": 516.33, "hits": 500 }, "laminar": { "value": 353.10, "hits": 500 }, "phoenix": { "value": 15465, "hits": 500, "note": "on 100k spans" } } },
    { "id": "search-long", "group": "search", "label": "A 75-byte phrase", "method": "A sentence longer than 64 bytes.", "unit": "ms", "better": "lower",
      "values": { "cetra": { "value": 176.73, "hits": 168 }, "langfuse": { "value": 6918.24, "hits": 153 }, "laminar": { "value": 399.48, "hits": 168 }, "phoenix": { "value": 16627, "hits": 13, "note": "on 100k spans" } } },
    { "id": "search-short", "group": "search", "label": "“ai”, two letters", "method": "A word too short for a trigram index.", "unit": "ms", "better": "lower",
      "values": { "cetra": { "value": 19.63, "hits": 500 }, "langfuse": { "value": 578.12, "hits": 500 }, "laminar": { "value": 352.08, "hits": 500 }, "phoenix": { "value": 14864, "hits": 500, "note": "on 100k spans" } } },
    { "id": "search-spanish", "group": "search", "label": "“programación”, Spanish", "method": "A word with an accent.", "unit": "ms", "better": "lower",
      "values": { "cetra": { "value": 84.65, "hits": 161 }, "langfuse": { "value": 4815.59, "hits": 148 }, "laminar": { "value": 393.84, "hits": 161 }, "phoenix": { "value": 15654, "hits": 16, "note": "on 100k spans" } } },
    { "id": "search-russian", "group": "search", "label": "“привет”, Russian", "method": "A word in Cyrillic.", "unit": "ms", "better": "lower",
      "values": { "cetra": { "value": 57.93, "hits": 169 }, "langfuse": { "value": 4363.98, "hits": 153 }, "laminar": { "value": 397.31, "hits": 169 }, "phoenix": { "value": 16326, "hits": 12, "note": "on 100k spans" } } },
    { "id": "search-chinese", "group": "search", "label": "“人工智能”, Chinese", "method": "Four characters with no spaces.", "unit": "ms", "better": "lower",
      "values": { "cetra": { "value": 67.23, "hits": 299 }, "langfuse": { "value": 22.54, "hits": 0 }, "laminar": { "value": 17.05, "hits": 0 }, "phoenix": { "value": 15108, "hits": 43, "note": "on 100k spans" } } },
    { "id": "search-miss", "group": "search", "label": "A word in no span", "method": "Every span must be ruled out.", "unit": "ms", "better": "lower",
      "values": { "cetra": { "value": 8.10, "hits": 0 }, "langfuse": { "value": 21.68, "hits": 0 }, "laminar": { "value": 15.61, "hits": 0 }, "phoenix": { "value": 16273, "hits": 0, "note": "on 100k spans" } } },
    { "id": "search-miss-chinese", "group": "search", "label": "Chinese text in no span", "method": "Every span must be ruled out.", "unit": "ms", "better": "lower",
      "values": { "cetra": { "value": 8.25, "hits": 0 }, "langfuse": { "value": 20.06, "hits": 0 }, "laminar": { "value": 16.57, "hits": 0 }, "phoenix": { "value": 16098, "hits": 0, "note": "on 100k spans" } } },
    { "id": "search-miss-long", "group": "search", "label": "An 84-byte error message in no span", "method": "Every span must be ruled out.", "unit": "ms", "better": "lower",
      "values": { "cetra": { "value": 9.29, "hits": 0 }, "langfuse": { "value": 21.87, "hits": 0 }, "laminar": { "value": 15.39, "hits": 0 }, "phoenix": { "value": 16527, "hits": 0, "note": "on 100k spans" } } },

    { "id": "load-list", "group": "load", "label": "Trace list", "method": "The trace-list call, during the load.", "unit": "ms", "better": "lower",
      "values": { "cetra": { "value": 29.5 }, "langfuse": { "value": 225.0 }, "laminar": { "value": 612.6 }, "phoenix": { "value": 29.5, "note": "on 100k spans, at 50 spans/s" } } },
    { "id": "load-detail", "group": "load", "label": "One trace of 30 spans", "method": "The trace-detail call, during the load.", "unit": "ms", "better": "lower",
      "values": { "cetra": { "value": 9.6 }, "langfuse": { "value": 952.1 }, "laminar": { "value": 134.5 }, "phoenix": { "value": 38.2, "note": "on 100k spans, at 50 spans/s" } } },
    { "id": "load-visibility", "group": "load", "label": "Time until a new span shows", "method": "From sending a span to finding it in the trace list, during the load.", "unit": "ms", "better": "lower",
      "values": { "cetra": { "value": 40.8 }, "langfuse": { "value": 55753, "note": "1,239 errors" }, "laminar": { "value": 12846 }, "phoenix": { "value": 331.8, "note": "on 100k spans, at 50 spans/s" } } },
    { "id": "load-memory", "group": "load", "label": "Memory", "method": "Median memory of the whole stack during the load.", "unit": "MiB", "better": "lower",
      "values": { "cetra": { "value": 634.9 }, "langfuse": { "value": 4782.1 }, "laminar": { "value": 8499.2 }, "phoenix": { "value": 860.2, "note": "on 100k spans, at 50 spans/s" } } },

    { "id": "idle-memory", "group": "resources", "label": "Memory after start, idle", "method": "Memory of the whole stack after a cold start.", "unit": "MiB", "better": "lower",
      "values": { "cetra": { "value": 100.3 }, "langfuse": { "value": 3813.3 }, "laminar": { "value": 899.5 }, "phoenix": { "value": 825.9 } } },
    { "id": "settled-memory", "group": "resources", "label": "Memory with 1 million spans stored", "method": "Memory of the whole stack once the data has settled.", "unit": "MiB", "better": "lower",
      "values": { "cetra": { "value": 287.5 }, "langfuse": { "value": 3332.6 }, "laminar": { "value": 6217.8 }, "phoenix": { "value": 688.8, "note": "on 100k spans" } } },
    { "id": "disk", "group": "resources", "label": "Disk per million spans", "method": "Bytes on disk once compaction and merges have settled.", "unit": "MiB", "better": "lower",
      "values": { "cetra": { "value": 995.9 }, "langfuse": { "value": 10970.5 }, "laminar": { "value": 24541.9 }, "phoenix": { "value": 12619.1, "note": "on 100k spans, scaled to 1M" } } },
    { "id": "cold-start", "group": "resources", "label": "Start-up", "method": "From the start command to the first successful call.", "unit": "s", "better": "lower",
      "values": { "cetra": { "value": 2.89 }, "langfuse": { "value": 44.24 }, "laminar": { "value": 33.68 }, "phoenix": { "value": 27.34 } } },
    { "id": "restore", "group": "resources", "label": "Restart with 1 million spans stored", "method": "From the start command to ready, on a restored snapshot.", "unit": "s", "better": "lower",
      "values": { "cetra": { "value": 0.90 }, "langfuse": { "value": 72.93 }, "laminar": { "value": 63.76 } } },
    { "id": "services", "group": "resources", "label": "Services to run", "method": "Processes or containers in the documented setup.", "unit": "services", "better": "lower",
      "values": { "cetra": { "value": 1 }, "langfuse": { "value": 7 }, "laminar": { "value": 7 }, "phoenix": { "value": 2 } } }
  ],
  "headline": ["ingest-rate", "visibility-lag", "search-rare", "disk", "idle-memory"],
  "home": ["ingest-rate", "visibility-lag", "disk"]
}
```

   Biome may reformat the file; values and key order stay.

3. Create `benchmarks.mjs` with these exports. The typedefs, constants, `formatValue`, `formatRatio`, `barPercent`, `comparable` and `lead` are written exactly as here; `validate` follows the numbered rules in step 4.

```js
// The benchmark results (design §7, §14; D-W-29). One file, ./benchmarks.json, written by the
// harness in tools/bench/ (copied by hand from docs/research/benchmarks/ until it does).
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { textProblems } from "./compare.mjs";

/**
 * @typedef {{ value: number, hits?: number, note?: string }} Value
 * @typedef {{ id: string, name: string, version: string, setup: string }} Product
 * @typedef {{ id: string, title: string, lede: string }} Group
 * @typedef {{ id: string, group: string, label: string, method: string, unit: Unit,
 *   better: "higher" | "lower", values: Record<string, Value> }} Result
 * @typedef {"spans/s" | "req/s" | "ms" | "s" | "MiB" | "services"} Unit
 * @typedef {{ date: string, machine: string, dataset: string, reproduce: string,
 *   products: Product[], groups: Group[], results: Result[], headline: string[], home: string[] }} Benchmarks
 */

export const UNITS = ["spans/s", "req/s", "ms", "s", "MiB", "services"];
export const HEADLINE_COUNT = 5;
export const HOME_COUNT = 3;
export const LABEL_MAX = 60;
export const METHOD_MAX = 120;
export const NOTE_MAX = 60;
export const REPRODUCE_PREFIX = "https://github.com/cetra-ai/cetra/";

// Both `astro build` and `node --test` run with the cwd at website/ (as compare.mjs).
const FILE = join(process.cwd(), "src/marketing/data/benchmarks.json");

const fmt = (n, digits) =>
  new Intl.NumberFormat("en-US", {
    minimumFractionDigits: digits,
    maximumFractionDigits: digits,
  }).format(n);

/** One decimal under 100, none from 100 up. */
const num = (n) => fmt(n, n >= 100 ? 0 : 1);

/** "41672", "ms" -> "41.7 s"; "10970.5", "MiB" -> "10.7 GiB". @param {number} value @param {Unit} unit */
export function formatValue(value, unit) {
  switch (unit) {
    case "ms":
      return value >= 1000 ? `${num(value / 1000)} s` : `${num(value)} ms`;
    case "s":
      return `${num(value)} s`;
    case "MiB":
      return value >= 1024 ? `${num(value / 1024)} GiB` : `${num(value)} MiB`;
    case "services":
      return `${fmt(value, 0)} ${value === 1 ? "service" : "services"}`;
    default:
      return `${num(value)} ${unit}`;
  }
}

/** 28.67 -> "28.7×", 11.02 -> "11×", 232.8 -> "233×". @param {number} ratio */
export function formatRatio(ratio) {
  const text = ratio >= 100 ? fmt(ratio, 0) : fmt(ratio, 1).replace(/\.0$/, "");
  return `${text}×`;
}

/** The words after a ratio, by unit: "27.4× more than", "233× faster than". @param {Unit} unit */
export function leadWords(unit) {
  switch (unit) {
    case "ms":
    case "s":
      return "faster than";
    case "MiB":
      return "less than";
    case "services":
      return "fewer than";
    default:
      return "more than";
  }
}

/** The competitors' names, "Langfuse, Laminar and Phoenix". @param {Benchmarks} b */
export function competitorNames(b) {
  const names = b.products.slice(1).map((p) => p.name);
  return names.length > 1 ? `${names.slice(0, -1).join(", ")} and ${names.at(-1)}` : (names[0] ?? "");
}

/** A bar's width in percent of the longest; at least 1 for a non-zero value. */
export function barPercent(value, max) {
  if (value === 0 || max === 0) return 0;
  return Math.max(1, Math.round((value / max) * 1000) / 10);
}

/**
 * Whether a competitor's value can be compared with cetra's: it has no note, and when cetra's
 * value counts results, it found the same number.
 * @param {Value} own @param {Value} other
 */
export function comparable(own, other) {
  return other.note === undefined && (own.hits === undefined || other.hits === own.hits);
}

/**
 * The best competitor value comparable with cetra's, and cetra's lead over it (above 1 when
 * cetra is ahead, 1 on a tie); null when no value is comparable.
 * @param {Result} result
 * @returns {{ id: string, value: number, ratio: number } | null}
 */
export function lead(result) {
  const own = result.values.cetra;
  const rivals = Object.entries(result.values).filter(
    ([id, v]) => id !== "cetra" && comparable(own, v),
  );
  if (rivals.length === 0) return null;
  const higher = result.better === "higher";
  const [id, best] = rivals.reduce((a, b) =>
    higher ? (b[1].value > a[1].value ? b : a) : b[1].value < a[1].value ? b : a,
  );
  const ratio = higher ? own.value / best.value : best.value / own.value;
  return { id, value: best.value, ratio };
}

/** @param {Benchmarks} b @param {string} id @returns {Result} */
export function findResult(b, id) {
  const result = b.results.find((r) => r.id === id);
  if (!result) throw new Error(`benchmarks.json: no result ${id}`);
  return result;
}

/** Reads and validates the file; throws with every problem. @returns {Benchmarks} */
export function loadBenchmarks() {
  const b = JSON.parse(readFileSync(FILE, "utf8"));
  const problems = validate(b, new Date());
  if (problems.length > 0) throw new Error(`benchmarks.json: ${problems.join("; ")}`);
  return b;
}
```

4. `export function validate(b, now)` returns an array of problem strings, empty when valid. It never throws on a malformed object (a wrong type is a problem). It checks, in this order, pushing exactly these messages:
   0. `validate` never throws, for any input (a test feeds it `null`, `{}` and wrong types). Every rule below that needs a field of the wrong type skips its checks after pushing its own message.
   1. `b` is not an object → return `["file is not a JSON object"]` at once.
   2. `date`: matches `^\d{4}-\d{2}-\d{2}$` and is a real date (same test as `compare.mjs`'s `checkedOn`), else `date must be YYYY-MM-DD`; more than one day after `now` → `date is in the future`. There is no age limit.
   3. `machine`, `dataset`: non-empty strings, else `machine and dataset are required` (once).
   4. `reproduce`: a string starting with `REPRODUCE_PREFIX`, else `reproduce must be a link into ${REPRODUCE_PREFIX}`.
   5. `products`: an array of at least two, else `products must list cetra and at least one competitor`; when it is not an array, the product id set is empty for the rules below. The first product's id is `cetra`, else `the first product must be cetra`. Each product: a non-null object, else `product ${index}: bad id` (and its other checks are skipped); `id` matches `^[a-z0-9-]+$`, else `product ${index}: bad id`; `name`, `version`, `setup` non-empty strings, else `product ${id}: name, version and setup are required`; ids unique, else `duplicate product ${id}`.
   6. `groups`: a non-empty array, else `groups must be a non-empty array` (the group id set is then empty); each has `id` (`^[a-z0-9-]+$`), non-empty `title` and `lede`, else `group ${index}: id, title and lede are required`; ids unique, else `duplicate group ${id}`; `textProblems(\`${id}.lede\`, lede)` and `textProblems(\`${id}.title\`, title)` are pushed.
   7. `results`: a non-empty array, else `results must be a non-empty array` and rules 7–9 that read results are skipped. Each group has at least one result, else `group ${id} has no result`. For each result `r` (call its id `id`, or `result ${index}` when it has none):
      - `id` matches `^[a-z0-9-]+$` and is unique, else `${id}: bad or duplicate id`;
      - `group` is a group id, else `${id}: unknown group ${r.group}`;
      - `label` non-empty and at most `LABEL_MAX` characters (count with `[...s].length`), else `${id}: label must be 1 to ${LABEL_MAX} characters`; `method` likewise with `METHOD_MAX`, message `${id}: method must be 1 to ${METHOD_MAX} characters`; `textProblems(\`${id}.label\`, …)` and `textProblems(\`${id}.method\`, …)` are pushed;
      - `unit` is in `UNITS`, else `${id}: unit must be one of ${UNITS.join(", ")}`;
      - `better` is `higher` or `lower`, else `${id}: better must be higher or lower`;
      - `values` is a non-null object, else `${id}: values must be an object` (and the value checks below are skipped); its keys are all product ids, else `${id}: unknown product ${key}`, and it has `cetra`, else `${id}: no value for cetra`;
      - each value `v` under key `p`: `v` is a non-null object, else `${id}.${p}: value must be a number above 0`; `v.value` is a finite number > 0, else `${id}.${p}: value must be a number above 0` (a zero would make a ratio infinite); `hits`, when present, an integer ≥ 0, else `${id}.${p}: hits must be a whole number`; `note`, when present, a string of 1 to `NOTE_MAX` characters, else `${id}.${p}: note must be 1 to ${NOTE_MAX} characters`, and `textProblems(\`${id}.${p}.note\`, note)`;
      - if cetra's value has `hits`, every value without a note has `hits` too, else `${id}.${p}: hits missing`;
      - `textProblems` findings don't count as failed checks here. When every other check above passed for this result (so `values.cetra` exists and every value is a positive number), and `lead(r)` is not null with `ratio < 1`: `${id}: cetra does not lead (${lead.id} is better)` (design §14 answer 8).
   8. `headline`: an array of exactly `HEADLINE_COUNT` distinct result ids, else `headline must list ${HEADLINE_COUNT} different results`; for each id that names a result that passed every check of rule 7, `lead` is not null and its `ratio > 1`, else `headline ${id}: no comparable value cetra beats`; an id naming a result that failed rule 7, or any id when `results` was skipped, gets no rule-8 message beyond the count check; an id that names no result at all gets `headline ${id}: no such result` (added in review). A lead must be at least `MIN_HEADLINE_LEAD` (1.05), so it never reads "1×", else `headline ${id}: no comparable value cetra beats`.
   9. `home`: an array of exactly `HOME_COUNT` distinct ids, each in `headline`, else `home must list ${HOME_COUNT} different headline results`.

5. In `benchmarks.test.mjs` (`node:test`, `node:assert/strict`, as `compare.test.mjs`), add a helper `const data = () => structuredClone(loadBenchmarks());` and `const today = () => new Date("2026-12-01T00:00:00Z");`, and these tests:

**Tests**
- `the file is valid`: `validate(loadBenchmarks(), new Date())` is `[]`.
- `every product id in the file is used in some result, and cetra has a value in every result`.
- `formatValue formats each unit`: `(60.5,"ms")→"60.5 ms"`, `(41672,"ms")→"41.7 s"`, `(446.88,"ms")→"447 ms"`, `(2596,"ms")→"2.6 s"`, `(43000,"spans/s")→"43,000 spans/s"`, `(41133.5,"spans/s")→"41,134 spans/s"`, `(850,"spans/s")→"850 spans/s"`, `(158.76,"req/s")→"159 req/s"`, `(10.89,"req/s")→"10.9 req/s"`, `(995.9,"MiB")→"996 MiB"`, `(10970.5,"MiB")→"10.7 GiB"`, `(100.3,"MiB")→"100 MiB"`, `(2.89,"s")→"2.9 s"`, `(0.9,"s")→"0.9 s"`, `(55,"ms")→"55.0 ms"`, `(1,"services")→"1 service"`, `(7,"services")→"7 services"`.
- `formatRatio`: `28.666→"28.7×"`, `11.016→"11×"`, `8.234→"8.2×"`, `232.8→"233×"`, `1→"1×"`.
- `barPercent`: `(0,10)→0`, `(10,0)→0`, `(60.5,41672)→1` (floor of 1), `(10,40)→25`, `(40,40)→100`.
- `leadWords`: `ms`, `s` → `faster than`; `MiB` → `less than`; `services` → `fewer than`; `spans/s`, `req/s` → `more than`.
- `competitorNames`: on the file → `"Langfuse, Laminar and Phoenix"`; with one competitor → its name.
- `lead picks the best comparable competitor` (assert `id` and `formatRatio(ratio)` only): on the file, `ingest-rate` → `langfuse`, `"27.4×"`; `visibility-lag` → `laminar`, `"233×"`; `search-rare` → `laminar`, `"13.5×"`; `disk` → `langfuse`, `"11×"` (Phoenix has a note); `idle-memory` → `phoenix`, `"8.2×"`.
- `lead ignores values with another hit count, and returns null when none is left`: `search-chinese` → `null`; `search-long` → `laminar`; and with `search-long`'s `langfuse.value` set to `1` (its 153 results are not cetra's 168), `validate` still returns `[]`.
- `lead ignores values with a note`: `load-visibility` → `laminar`.
- `findResult throws on an unknown id`.
- `a result where a comparable competitor is better is rejected`: set `trace-list`'s `langfuse.value` to `1` → the problems include `trace-list: cetra does not lead (langfuse is better)`.
- `a tie is accepted`: set `trace-list`'s `langfuse.value` to cetra's → `[]`.
- `a better competitor value with a note is accepted`: set `trace-list`'s `phoenix.value` to `1` (it has a note) → `[]`.
- `a headline result with no comparable value is rejected`: replace `headline[2]` with `search-chinese` → includes `headline search-chinese: no comparable value cetra beats`.
- `home must be headline results`: set `home[0]` to `trace-list` → includes `home must list 3 different headline results`.
- `headline must have five different results`: duplicate an id → includes `headline must list 5 different results`.
- `unknown product, missing cetra value, bad unit, bad better`: one test each on `trace-list` (add `values.helicone`; delete `values.cetra`; set `unit` to `"ns"`; set `better` to `"up"`), each asserting its exact message is among the problems, and none throwing; deleting `values.cetra` of `ingest-rate`, a headline result, does not throw either.
- `null shapes do not throw`: `trace-list`'s `values` set to `null` → includes `trace-list: values must be an object`; `trace-list`'s `values.langfuse` set to `null` → includes `trace-list.langfuse: value must be a number above 0`; `products[1]` set to `null` → includes `product 1: bad id`; none throws.
- `a zero value is rejected`: `trace-list`'s `langfuse.value` set to `0` → `trace-list.langfuse: value must be a number above 0`.
- `groups need results, products need a competitor`: remove every `load` result → includes `group load has no result`; keep only the first product → includes `products must list cetra and at least one competitor`.
- `a note too long`: 61 characters → `${id}.${p}: note must be 1 to 60 characters`.
- `hits missing when cetra counts hits`: delete `search-rare`'s `laminar.hits` → `search-rare.laminar: hits missing`.
- `a banned word in a label is reported`: `label` "A powerful search" → the `textProblems` message for `trace-list.label`.
- `the date`: `"2026-13-01"` → `date must be YYYY-MM-DD`; `"2026-12-05"` with `today()` → `date is in the future`; `"2026-12-02"` with `today()` → `[]`.
- `the first product must be cetra`: swap products 0 and 1 → includes `the first product must be cetra`.
- `reproduce must be a cetra GitHub link`: `"https://example.com/x"` → the message.
- `not an object`: `validate(null, today())` → `["file is not a JSON object"]`; `validate({}, today())` and `validate({ products: 3, groups: "x", results: {} }, today())` do not throw.

**Done when**
- `pnpm --dir website exec node --test src/marketing/data/benchmarks.test.mjs src/marketing/data/compare.test.mjs` passes.
- `pnpm --dir website exec biome check --write src/marketing/data/benchmarks.mjs src/marketing/data/benchmarks.test.mjs src/marketing/data/benchmarks.json src/marketing/data/compare.mjs` has no error.

**Commit:** `Add the benchmark results file and its loader`

---

## B2: the /benchmarks/ page

**Goal:** `/benchmarks/` renders the file: a hero, five headline cards with bars, a table per group, and the setup with the scripts link; the page is in the nav and footer.

**Edit:**
- new `website/src/marketing/components/BenchmarkCard.astro`
- new `website/src/marketing/components/BenchmarkTable.astro`
- new `website/src/pages/benchmarks.astro`
- `website/src/marketing/routes.mjs`
- `website/src/marketing/site.ts`

**Steps**

1. `BenchmarkCard.astro`. Props:

```ts
import { barPercent, formatRatio, formatValue, lead, leadWords, type loadBenchmarks } from "../data/benchmarks.mjs";

type Benchmarks = ReturnType<typeof loadBenchmarks>;
type Result = Benchmarks["results"][number];
interface Props {
  result: Result;
  products: Benchmarks["products"];
}
```
   (The same pattern as `compare/FactTable.astro`, which types its props from `type loadProduct`.)
   Markup, in this order, inside `<article class="bench-card">`:
   1. `<h3 class="label">{result.label}</h3>`: the card's heading names what is measured, so a screen reader's heading list reads the subjects.
   2. `<p class="figure">{formatValue(cetra.value, result.unit)}</p>`, where `cetra = result.values.cetra`.
   3. `const best = lead(result)`. When not null, `<p class="lead">`: `{formatRatio(best.ratio)} {leadWords(result.unit)} {name of best.id} ({formatValue(best.value, result.unit)})`, e.g. "27.4× more than Langfuse (1,500 spans/s)". Product names come from `products`.
   4. `<ul class="bars" role="list">`: one `<li>` per product in `products` order that has a value in `result.values`. Each `li` has class `bar-row` plus `bar-row--ours` for cetra, and holds `<span class="name">{product.name}</span>`, `<span class="track" aria-hidden="true"><span class="fill" style={`width: ${barPercent(v.value, max)}%`}></span></span>`, and `<span class="value">{formatValue(v.value, result.unit)}</span>`; when `v.note` is defined, a fourth child `<span class="note">{v.note}</span>`, which sits on its own line under the bar (`grid-column: 2 / -1`), so a long note never squeezes the bar. `max` is the largest value of the result.
   5. `<p class="muted direction">{result.better === "higher" ? "Higher is better" : "Lower is better"}</p>`.

   Styles (scoped): card padding `var(--space-6)`, `border: 1px solid var(--line)`, `border-radius: var(--radius-lg)`, `background: var(--surface)`; `.label` `font-family: var(--font-mono); font-size: var(--text-xs); text-transform: uppercase; letter-spacing: var(--tracking-label); color: var(--fg-muted); font-weight: 400`; `.figure` `font-family: var(--font-display)`, `font-size: var(--text-2xl)`, `margin-top: var(--space-2)`; `.lead` `color: var(--accent)`, `margin-top: var(--space-2)`; `.bars` `list-style: none; margin: var(--space-5) 0 0; padding: 0; display: grid; grid-template-columns: 6.5rem minmax(0, 1fr) auto; column-gap: var(--space-3); row-gap: var(--space-2)`; `.bar-row` `display: grid; grid-column: 1 / -1; grid-template-columns: subgrid; align-items: center; font-size: var(--text-sm)` (the columns live on `.bars`, so every row's track has the same length whatever its value text); `.track` `height: 0.5rem; background: var(--line); border-radius: 999px; overflow: hidden`; `.fill` `display: block; height: 100%; background: var(--fg-muted)`; `.bar-row--ours .fill` `background: var(--accent)`; `.bar-row--ours .name, .bar-row--ours .value` `color: var(--accent); font-weight: 600`; `.value` `font-family: var(--font-mono); font-size: var(--text-xs); text-align: right`; `.note` `grid-column: 2 / -1; color: var(--fg-muted); font-size: var(--text-xs); margin-top: calc(-1 * var(--space-1))`; `.direction` `font-size: var(--text-xs); margin-top: var(--space-3)`. At `max-width: 480px` `.bars` becomes `grid-template-columns: 5rem minmax(0, 1fr)` and `.value` and `.note` span both columns (`grid-column: 1 / -1; text-align: left`).

2. `BenchmarkTable.astro`. Types as in step 1 (`type Benchmarks = ReturnType<typeof loadBenchmarks>`); props `group: Benchmarks["groups"][number]`, `results: Benchmarks["results"]` (that group's, in file order), `products: Benchmarks["products"]`. Markup:
   - `<div class="table-wrap" tabindex="0" role="region" aria-label={group.title}>` holding `<table class="fact-table">`.
   - `<thead><tr>`: `<th scope="col">Test</th>`, then one `<th scope="col">` per product with its name; cetra's `th` has class `ours`.
   - One `<tr>` per result: `<th scope="row">{label}<span class="method muted">{method}</span></th>`, then one `<td>` per product (cetra's with class `ours`): when the result has a value, `formatValue(v.value, unit)`; then, when `v.hits` is defined, `<span class="sub muted">{v.hits} returned</span>`; then, when `v.note` is defined, `<span class="sub muted">{v.note}</span>`. With no value: `<span aria-hidden="true">—</span><span class="visually-hidden">not in this test</span>`.
   - Styles: `.table-wrap { overflow-x: auto; margin-top: var(--space-6); }`, `table { min-width: 640px; }`, `.method, .sub { display: block; font-weight: 400; font-size: var(--text-xs); margin-top: var(--space-1); }`, `td { font-family: var(--font-mono); font-size: var(--text-xs); white-space: nowrap; }`, `.ours { color: var(--accent); font-weight: 600; }`.

3. `website/src/pages/benchmarks.astro`. Imports: `MarketingLayout`, `Section`, `SectionHeading`, `Button`, `BenchmarkCard`, `BenchmarkTable` (relative paths as in `security.astro`), `loadBenchmarks`, `findResult`, `competitorNames` from `../marketing/data/benchmarks.mjs`, and `formatDate` from `../marketing/data/compare.mjs`. Frontmatter: `const b = loadBenchmarks();`, `const names = competitorNames(b)`, `const headline = b.headline.map((id) => findResult(b, id))`. Layout:

```astro
<MarketingLayout
  title="Benchmarks"
  description="cetra against Langfuse, Laminar and Phoenix on the same machine with the same traces: ingest, search, browsing, memory, disk and start-up."
  route="/benchmarks/"
>
```
   The description names the products by hand; the coordinator checks it against the file (Done when). Sections, in order:
   1. `<Section tone="ink" labelledby="bench-hero-title">` with `<SectionHeading level={1} eyebrow="Benchmarks" title="One binary, ahead of the stacks." id="bench-hero-title" lede={\`cetra against ${names}, on the same machine with the same traces.\`} />`, then `<p class="muted run">Results as of {formatDate(b.date)} · {b.machine}</p>`.
   2. `<Section tone="raised" divider labelledby="bench-headline-title">`: `<SectionHeading title="The headline numbers" id="bench-headline-title" />`, then `<div class="cards">` with one `<BenchmarkCard result={r} products={b.products} />` per `headline` result.
   3. For each group in `b.groups`, alternating `tone="ink"` and `tone="raised"` starting with `ink`, each `divider`: `<SectionHeading title={group.title} lede={group.lede} id={\`bench-${group.id}-title\`} />` and `<BenchmarkTable group={group} results={b.results.filter((r) => r.group === group.id)} products={b.products} />`; `labelledby` is that id.
   4. `<Section tone={the next tone in the alternation} divider labelledby="bench-setup-title">`: `<SectionHeading title="How it was run" id="bench-setup-title" lede="Each product ran alone on the same machine, from its own documented self-hosted setup, with the same seeded traces." />`, then a `<dl class="setup">` with `Date` → `formatDate(b.date)`, `Machine` → `b.machine`, `Traces` → `b.dataset`; then a `<table class="fact-table">` with columns `Product`, `Version`, `What runs` and one row per product (`th scope="row"` for the name); then `<p>The load generator, the setups and the exact commands are in the repository.</p>` and `<div class="actions"><Button href={b.reproduce} variant="secondary" external>The scripts on GitHub</Button></div>`. (`Button.astro`'s `external` prop adds `rel="noopener"`.)
   Page styles: `.cards { display: grid; grid-template-columns: repeat(3, minmax(0, 1fr)); gap: var(--space-5); margin-top: var(--space-7); }`, two columns at `max-width: 1200px`, one at `max-width: 640px`; `.run { margin-top: var(--space-5); font-size: var(--text-sm); }`; `.setup` a two-column grid (`8rem 1fr`, gap `var(--space-2) var(--space-5)`, `margin-top: var(--space-6)`), one column at `max-width: 640px`; `.setup dt` `color: var(--fg-muted)`; `.setup dd` `margin: 0`; the products table gets class `fact-table products` and `.products { margin-top: var(--space-6); }`, and its `td`s use the default `.fact-table` styles; `.actions { margin-top: var(--space-5); }`.

4. `routes.mjs`: add `"/benchmarks/"` to `MARKETING_ROUTES` after `"/integrations/"`.

5. `site.ts`: in `NAV`, add `{ label: "Benchmarks", href: "/benchmarks/", route: "/benchmarks/" }` after `Integrations`; in `FOOTER`'s `Product` column, add the same entry after `Integrations`.

**Tests**
- `check-marketing` covers the page once the coordinator builds (one `h1`; headings h1 → h2 → h3 with no skip; every link named; under 350 kB).
- Existing `check-marketing.test.mjs` still passes with the new route.

**Done when**
- `pnpm --dir website exec astro check` has no error.
- `pnpm --dir website exec node --test scripts/check-marketing.test.mjs src/marketing/data/benchmarks.test.mjs` passes.
- `pnpm --dir website exec biome check --write` on the five files leaves no error.
- By hand (coordinator, after the build): the page's description names exactly the file's competitors; the marketing header fits at 900, 1,000 and 1,440 px, and the docs header at 1,200 px with its search (both have the same number of links as when Compare was on).

**Commit:** `Add the benchmarks page`

---

## B3: the homepage Speed section and the FAQ

**Goal:** the homepage shows three benchmark cards before the FAQ, and the FAQ's first answer quotes the file.

**Edit:**
- new `website/src/marketing/home/Speed.astro`
- `website/src/pages/index.astro`
- `website/src/marketing/home/Faq.astro`
- `docs/plans/website/README.md`

**Steps**

1. `Speed.astro`: imports `Section`, `SectionHeading`, `Button`, `BenchmarkCard` (from `../components/`), `loadBenchmarks`, `findResult`, `competitorNames` (from `../data/benchmarks.mjs`), `formatDate` (from `../data/compare.mjs`); frontmatter `const b = loadBenchmarks();`, `const names = competitorNames(b);`, `const shown = b.home.map((id) => findResult(b, id))`. Markup:

```astro
<Section tone="teal" divider labelledby="speed-title">
  <SectionHeading
    eyebrow="Benchmarks"
    title="Faster than the stacks it replaces."
    id="speed-title"
    lede={`One binary against ${names}, on the same machine with the same traces.`}
  />
  <div class="cards">
    {shown.map((r) => <BenchmarkCard result={r} products={b.products} />)}
  </div>
  <p class="muted run">Results as of {formatDate(b.date)} · {b.machine} · versions and method on the benchmarks page</p>
  <div class="more">
    <Button href="/benchmarks/" variant="secondary">See every benchmark</Button>
  </div>
</Section>
```
   Styles: `.cards` three columns (`repeat(3, minmax(0, 1fr))`, gap `var(--space-5)`, `margin-top: var(--space-7)`), one column at `max-width: 1200px`; `.run { margin-top: var(--space-5); font-size: var(--text-sm); }`; `.more { margin-top: var(--space-6); }`. The teal band sits between the ink Stack section and the raised first product chapter (the user moved the section there on 2026-12-01); the page has no light band while the comparison section is off. No new colour token.

2. `index.astro`: import `Speed` and render `<Speed />` between `<Stack />` and `<Chapters />`.

3. `Faq.astro`: import `loadBenchmarks`, `findResult`, `formatValue` from `../data/benchmarks.mjs`; in the frontmatter, `const b = loadBenchmarks(); const ingest = findResult(b, "ingest-rate"); const lag = findResult(b, "visibility-lag");`. Replace the first answer's last sentence, `We will publish benchmarks with their method.`, with:

```astro
On the benchmark machine it took in {formatValue(ingest.values.cetra.value, ingest.unit)} with no rejected span, and new spans showed in the trace list after about {formatValue(lag.values.cetra.value, lag.unit)}. <a href="/benchmarks/">See the benchmarks</a>
```
   The rest of the FAQ is unchanged.

4. `docs/plans/website/README.md`: the intro sentence "It has twenty milestones, M1–M20 … M6 (benchmarks) waits for the benchmark and is not planned yet." becomes "It has twenty milestones, M1–M20, each with its own plan written just before it starts."; the M6 row becomes `| M6 Benchmarks | [\`06-m6-benchmarks.md\`](06-m6-benchmarks.md) | done (B1–B3) |`; in "Conventions for every phase", the last bullet's "No performance numbers anywhere (design §1, §9.2)." becomes "No performance numbers anywhere, except those read from `src/marketing/data/benchmarks.json` (design §7, §14)."

**Tests**
- `check-marketing` (coordinator's build) covers the homepage: headings stay h1 → h2 → h3 (the cards' `h3` sit under the section's `h2`), weight under 350 kB.
- `the file is valid` (B1) guards the FAQ's two ids through `findResult`, which throws at build if either is missing.

**Done when**
- `pnpm --dir website exec astro check` has no error.
- `pnpm --dir website exec biome check --write` on the three website files leaves no error.
- `pnpm --dir website exec node --test src/marketing/data/benchmarks.test.mjs` passes.

**Commit:** `Show the benchmarks on the homepage`

---

## After the last phase (coordinator)

1. `pnpm --dir website exec astro build`, then `just check-docs`.
2. Look at `/` and `/benchmarks/` in the browser pane (`astro preview`) at 1440, 1250, 1000, 900 and 390 px: no horizontal overflow, bars legible, cetra's bars in teal, the raised band's cards readable, long notes on their own line.
3. Re-check every number of `benchmarks.json` against the report (a Sonnet agent, cell by cell).
4. A Sonnet code review of B1–B3.
5. Before merge: the harness is on main at `tools/bench/` (design §14 answer 3), so the scripts link works.
