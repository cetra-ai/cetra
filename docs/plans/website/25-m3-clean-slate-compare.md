# Milestone M3 Plan — Clean-Slate Competitor Comparisons (All 9 Competitors)

Implements Milestone **M3** of `docs/website/01-seo-growth-design.md` on branch `seo-growth` (worktree `/home/sebastien/travaux/cetra/.claude/worktrees/seo-growth`). Replaces the disabled `_compare/` templates with a clean-slate, high-craft `/compare/` hub and 9 deep `/compare/<slug>/` pages (`langfuse`, `phoenix`, `langsmith`, `braintrust`, `helicone`, `opik`, `langwatch`, `laminar`, `mlflow`), backed by a two-layer content model (re-verified sourced fact sheets reconciled with `benchmarks.json` + structured per-competitor editorial narratives), embedded live head-to-head benchmark visuals for the 3 measured rivals (`langfuse`, `laminar`, `phoenix`), vendor-accurate pricing breakdowns, open-by-default sourced capability tables, comparison FAQs (`FAQPage` JSON-LD), 10 committed OG cards, dynamic route/nav/sitemap registration (reaching the 6-link top-nav cap), homepage/benchmarks cross-links, and `llms-marketing` coverage.

## Prerequisites

- Milestones **M1a**, **M1b**, and **M2** merged and passing on `seo-growth` (`signupUrl`, `/contact/`, `og-image.mjs --only`, `llms-marketing.mjs`, `seo.mjs`).
- Playwright Chromium installed locally for Phase 2's 10 OG cards (`public/og/compare*.png`).

## Read first

- `docs/website/01-seo-growth-design.md` (§2.2 items 6, 10, 11; §3 D2, D5, D8; §6 M3)
- `website/src/marketing/data/compare.mjs`, `website/src/marketing/data/compare.test.mjs`
- `website/src/marketing/data/compare/*.json` (all 10 files: `cetra` + 9 competitors)
- `website/src/marketing/data/benchmarks.mjs`, `website/src/marketing/data/benchmarks.json`
- `website/src/marketing/data/pricing.mjs`
- `website/src/marketing/compare/FactTable.astro`, `website/src/marketing/compare/StatusMark.astro`
- `website/src/marketing/pricing/PricingFaq.astro`
- `website/src/marketing/lib/seo.mjs`
- `website/src/marketing/routes.mjs`, `website/src/marketing/site.ts`
- `website/src/marketing/home/Speed.astro`, `website/src/pages/benchmarks/index.astro`
- `website/scripts/og-image.mjs`, `website/scripts/llms-marketing.mjs`, `website/scripts/llms-marketing.test.mjs`

## What it is, and what it is not

**In scope (what works when M3 is done):**
- `website/src/pages/_compare/`, `website/src/marketing/compare/CheckTable.astro`, and `website/src/marketing/compare/Strengths.astro` are deleted (no dead components or disabled routes).
- All 10 `website/src/marketing/data/compare/*.json` fact sheets are refreshed (`checkedOn: "2026-12-05"`), with `langfuse.json` and `laminar.json` container counts reconciled to match `benchmarks.json` (`7` containers each) and enforced by a new test in `compare.test.mjs`.
- `website/src/marketing/data/compare-editorial.mjs` + `compare-editorial.test.mjs` provide deeply researched, sharp, zero-fluff editorial positioning, architecture/day-2 ops diffs, vendor-accurate cost tables (explicitly noting the `7.4 KiB/span` benchmark corpus size for GB-priced rivals and never fabricating missing cloud pricing for MLflow or Phoenix Cloud), 3–4 competitor-specific FAQs, and OG taglines for all 9 competitors—deriving benchmark figures live from `benchmarks.json` for `langfuse`, `laminar`, and `phoenix`.
- `/compare/` renders a high-craft comparison hub (quick-scan comparison matrix across all 9 rivals + detailed cards + `<ClosingCta ref="compare-hub-bottom" />`) with `WebPage` + `BreadcrumbList` JSON-LD and `/og/compare.png`.
- `/compare/<slug>/` renders all 9 deep comparison pages with:
  1. Hero with keyword-rich eyebrow (`<Name> alternative`), `h1` (`cetra vs <Name>`), wedge tagline, primary Cloud CTA (`signupUrl("compare-" + slug)`), migration/OTLP CTA, and `/contact/` CTA.
  2. Positioning verdict + 3 side-by-side wedge cards.
  3. **Head-to-Head Benchmarks** (`HeadToHeadBench.astro`, live from `benchmarks.json`) for `langfuse`, `laminar`, and `phoenix`.
  4. **Architecture & Day-2 Operations** (`ArchitectureDiff.astro`) contrasting 1 binary vs N services.
  5. **Pricing & Total Cost** (`CostBreakdown.astro`) with vendor-accurate cost table and calculator link (`/pricing/#calc-title`).
  6. **Full Capability Comparison, with Sources** (`FactTable.astro` upgraded with `StatusMark`, **open by default**, zero collapsed `<details>`).
  7. **When to Choose Them vs When to Choose cetra** (honest two-column guide).
  8. **Switch to cetra** (`hasGuide` detects `from-<slug>.mdx` automatically, linking to the migration guide or `/docs/get-started/instrument/`, plus `signupUrl("compare-" + slug + "-bottom")` and `/contact/?topic=general`).
  9. **Competitor FAQ** (`CompareFaq.astro`) matching emitted `FAQPage` JSON-LD.
  10. **Compare other alternatives** internal linking strip to the other 8 `/compare/<other>/` pages.
- `website/src/marketing/routes.mjs` dynamically enumerates `"/compare/"` and all 9 `"/compare/<slug>/"` routes from `COMPETITORS`, activating `Compare` in `NAV` (6 links total: `Product · Pricing · Integrations · Benchmarks · Compare · Docs`) and `FOOTER`, adding all 10 routes to `sitemap-0.xml`, and validating all 18 marketing pages in `check-marketing.mjs`.
- 10 committed 1200×630 OG cards (`website/public/og/compare.png` + `website/public/og/compare-<slug>.png`) generated via `og-image.mjs --only compare`.
- Homepage `Speed.astro` and `/benchmarks/index.astro` link contextually to `/compare/langfuse/`, `/compare/laminar/`, `/compare/phoenix/`, and `/compare/`.
- `llms-marketing.mjs` appends `/compare/` and 9 competitor comparison summaries to `dist/llms.txt` and `dist/llms-full.txt`.

**Out of scope:**
- Running new live benchmark suites for the 6 unmeasured competitors (Design §1 Non-Goals, `D-W-29`).
- Adding the 5 new migration guides (`from-langsmith`, `from-phoenix`, `from-helicone`, `from-braintrust`, `from-opik` — Milestone M5; `[slug].astro`'s `existsSync` check automatically picks them up when M5 lands).

## Decisions this plan relies on

| ID | Summary |
|---|---|
| `D-W-29` / Design D2 | Clean-slate two-layer redesign for all 9 competitors; integrate real `benchmarks.json` head-to-head visuals strictly for measured rivals (`langfuse`, `laminar`, `phoenix`). |
| Design D5 | Committed per-route 1200×630 OG cards via Playwright offline generator (`--only` filter). |
| Design D8 | Top nav capped at 6 links (`Product · Pricing · Integrations · Benchmarks · Compare · Docs`). |
| `AGENTS.md` | No dead components/unused routes; zero banned marketing words (`seamless`, `blazing`, `effortless`, `powerful`, `simply`); lowercase `cetra`; British `"licence"` (noun). |

## Versions

No new npm, Cargo, or Python dependencies.

## Phase dependency graph

```text
Phase 1A (Layer 1: 10 compare/*.json + compare.test.mjs) ───┐
                                                            ├──▶ Phase 2 (Components, /compare/ + /compare/[slug]/, routes.mjs, 10 OG cards) ──▶ Phase 3 (Speed & benchmarks cross-links + llms-marketing)
Phase 1B (Layer 2: compare-editorial.mjs + tests) ──────────┘
```

- **Phase 1A** and **Phase 1B** have 100% disjoint **Edit** lists and run in parallel in separate worktrees branched from `seo-growth`.
- **Phase 2** runs after Phase 1A and Phase 1B merge into `seo-growth`.
- **Phase 3** runs after Phase 2 completes.

---

## Phase 1A — Re-Verified Fact Sheets (Layer 1) & Benchmark Sync Tests

**Goal:** Refresh `checkedOn` to `"2026-12-05"` across all 10 `compare/*.json` files, reconcile Langfuse and Laminar stack arrays and `selfHostStack` facts with `benchmarks.json` (`7` containers each), and enforce stack-count consistency in `compare.test.mjs`.

**Edit:**
- `website/src/marketing/data/compare/cetra.json`
- `website/src/marketing/data/compare/langfuse.json`
- `website/src/marketing/data/compare/laminar.json`
- `website/src/marketing/data/compare/phoenix.json`
- `website/src/marketing/data/compare/langsmith.json`
- `website/src/marketing/data/compare/braintrust.json`
- `website/src/marketing/data/compare/helicone.json`
- `website/src/marketing/data/compare/opik.json`
- `website/src/marketing/data/compare/langwatch.json`
- `website/src/marketing/data/compare/mlflow.json`
- `website/src/marketing/data/compare.test.mjs`

### Contracts & Exact Updates

1. Update `"checkedOn": "2026-12-05"` in all 10 JSON files.
2. Reconcile `langfuse.json` with `benchmarks.json` (`"7 containers: web, worker, AI gateway, ClickHouse, Postgres, Redis, MinIO"`):
   - `"stack": ["Web", "Worker", "AI gateway", "PostgreSQL", "ClickHouse", "Redis/Valkey", "MinIO / S3"]` (7 items, each `<= 24` chars).
   - `facts.selfHostStack.value`: `"7 containers: web, worker, AI gateway, PostgreSQL, ClickHouse, Redis/Valkey and S3-compatible storage"` (101 chars `<= 120`).
   - `facts.selfHostStack.short`: `"7 containers incl. ClickHouse"` (29 chars `<= 36`).
3. Reconcile `laminar.json` with `benchmarks.json` (`"7 containers: app server, frontend, ClickHouse, Postgres, Quickwit, RabbitMQ, Valkey"`):
   - `"stack": ["Frontend", "App server", "PostgreSQL", "ClickHouse", "Quickwit", "RabbitMQ", "Valkey"]` (7 items, each `<= 24` chars).
   - `facts.selfHostStack.value`: `"7 containers: frontend, app server, PostgreSQL, ClickHouse, Quickwit, RabbitMQ and Valkey"` (89 chars `<= 120`).
   - `facts.selfHostStack.short`: `"7 containers incl. ClickHouse"` (29 chars `<= 36`).
4. Confirm `phoenix.json` already has 2 items in `"stack"` (`["Phoenix container", "SQLite or PostgreSQL"]`), matching `benchmarks.json`'s `services` value of `2`, and `cetra.json` has `["cetra"]` (`1`).
5. Add a test in `website/src/marketing/data/compare.test.mjs`:
   - Import `findResult, loadBenchmarks` from `"./benchmarks.mjs"`.
   - Test `"measured competitors' stack counts match benchmarks.json services"`: for every `product` in `loadBenchmarks().products`, assert `loadProduct(product.id).stack.length === findResult(benchmarks, "services").values[product.id].value`.

### Done when

- `pnpm --dir website exec biome check src/marketing/data/compare/ src/marketing/data/compare.test.mjs`
- `pnpm --dir website exec node --test src/marketing/data/compare.test.mjs` (must run with `cwd === website/` because `compare.mjs` and `benchmarks.mjs` read paths relative to `process.cwd()`)

**Commit:** `website: refresh compare fact sheets and reconcile stack counts with benchmarks`

---

## Phase 1B — Structured Per-Competitor Editorial Narratives (Layer 2)

**Goal:** Author `website/src/marketing/data/compare-editorial.mjs` and its validation suite `compare-editorial.test.mjs` covering all 9 competitors with sharp, factual positioning, live benchmark numbers for measured rivals, architecture/day-2 ops diffs, vendor-accurate cost tables, and competitor FAQs.

**Edit:**
- `website/src/marketing/data/compare-editorial.mjs` (create)
- `website/src/marketing/data/compare-editorial.test.mjs` (create)

### Contracts

`website/src/marketing/data/compare-editorial.mjs` exports:
```js
/**
 * @typedef {{ label: string, cetra: string, them: string }} Wedge
 * @typedef {{ tier: string, cetra: string, them: string, delta: string }} CostRow
 * @typedef {{ question: string, answerText: string }} CompareFaqItem
 * @typedef {{
 *   eyebrow: string,
 *   metaTitle: string,
 *   metaDescription: string,
 *   tagline: string,
 *   hubSummary: string,
 *   ogTagline: string,
 *   measuredInBenchmarks: boolean,
 *   verdict: {
 *     headline: string,
 *     summary: string,
 *     wedges: readonly Wedge[],
 *   },
 *   architecture: {
 *     title: string,
 *     summary: string,
 *     cetraPoints: readonly string[],
 *     themPoints: readonly string[],
 *     day2Ops: string,
 *   },
 *   cost: {
 *     title: string,
 *     summary: string,
 *     basisNote?: string,
 *     rows: readonly CostRow[],
 *     footnote: string,
 *   },
 *   faqs: readonly CompareFaqItem[],
 * }} CompetitorEditorial
 */

/** @type {readonly ("langfuse" | "laminar" | "phoenix")[]} */
export const MEASURED_COMPETITORS = ["langfuse", "laminar", "phoenix"];

/**
 * Type guard narrowing a competitor slug to the 3 measured benchmark rivals
 * (needed under strict TS in `[slug].astro` when passing `slug` to `HeadToHeadBench.astro`).
 * @param {string} slug
 * @returns {slug is "langfuse" | "laminar" | "phoenix"}
 */
export function isMeasuredCompetitor(slug) {
  return MEASURED_COMPETITORS.includes(/** @type {any} */ (slug));
}

/**
 * Returns the validated editorial record for one competitor slug, with live
 * benchmark ratios and pricing values computed from benchmarks.json and pricing.mjs.
 * @param {string} slug
 * @returns {CompetitorEditorial}
 */
export function editorialFor(slug) { ... }

/**
 * Returns a Record<string, CompetitorEditorial> for all 9 COMPETITORS.
 * @returns {Record<string, CompetitorEditorial>}
 */
export function loadAllEditorials() { ... }

/**
 * Validates one editorial entry:
 * - banned words & lowercase `cetra` (`textProblems`) across EVERY text field:
 *   `eyebrow`, `metaTitle`, `metaDescription`, `tagline`, `hubSummary`, `ogTagline`,
 *   `verdict.{headline,summary,wedges[].{label,cetra,them}}`,
 *   `architecture.{title,summary,cetraPoints[],themPoints[],day2Ops}`,
 *   `cost.{title,summary,basisNote?,rows[].{tier,cetra,them,delta},footnote}`,
 *   `faqs[].{question,answerText}`
 * - `[...entry.metaDescription].length <= 160`
 * - `!entry.metaTitle.includes("· cetra")`
 * - `[...entry.ogTagline].length <= 120` (fits inside the 1200×630 OG card without overflow)
 * - `verdict.wedges.length === 3`, `cost.rows.length >= 3`, `faqs.length >= 3 && faqs.length <= 4`
 * @param {string} slug
 * @param {CompetitorEditorial} entry
 * @returns {string[]}
 */
export function validateEditorial(slug, entry) { ... }
```

### Content Requirements Per Competitor (All 9 Required)

All figures for cetra MUST come from `pricing.mjs` (`PLANS`, `OVERAGE_PER_100K`, `monthlyPrice`, `formatMoney`, `formatUnits` — do NOT import unused `TEAMS_ADDON`) and `benchmarks.json` (`loadBenchmarks`, `findResult`, `formatEntry`, `formatRatio`, `formatSweepDuration`). Every vendor claim MUST stay strictly faithful to `website/src/marketing/data/compare/<slug>.json`. Zero banned words (`seamless`, `blazing`, `effortless`, `powerful`, `simply`), lowercase `cetra` everywhere, British `"licence"` (noun), `metaDescription` `<= 160` chars, `ogTagline` `<= 120` chars, `metaTitle` without `" · cetra"` (since `MarketingLayout` appends `" · cetra"`).

Note on `benchmarks.mjs` formatting: `formatEntry(val, "s")` rounds to 1 decimal (`0.48` s -> `"0.5 s"`), and `formatRatio()` keeps 1 decimal below 100 (`40.3×`, `40.2×`, `80.6×`, `26.2×`, `12.6×`, `28.2×`, `10.2×`, `268×`, `173×`). Always interpolate the live return values of `formatEntry`, `formatRatio`, and `formatSweepDuration` so editorial copy and `HeadToHeadBench.astro` match exactly.

1. **`langfuse`** (`measuredInBenchmarks: true`):
   - Eyebrow: `"Langfuse alternative"`; `metaTitle`: `"cetra vs Langfuse — Langfuse alternative"`.
   - Derive live from `benchmarks.json`: sustained ingest (`formatRatio` -> `40.3×`), visibility lag at 1,500 spans/s (`13.6 ms` vs `41.9 s`), 1M-span phrase search (`13.5 ms` vs `541 ms`, `40.2×`), disk (`870 MiB` vs `10.7 GiB`, `12.6×`), idle RAM (`86.7 MiB` vs `2.9 GiB`, `33.7×`), 1M-span restart (`0.5 s` vs `47.3 s`).
   - Architecture: 1 Rust binary + 1 data folder vs 7 containers (web, worker, AI gateway, PostgreSQL, ClickHouse, Redis/Valkey, MinIO/S3). Day-2 ops: no ClickHouse merges/compaction tuning, no Redis/MinIO backup coordination, no HTTP-only OTLP limit.
   - Cost rows (computed live from `monthlyPrice` + `pricing.mjs` + `langfuse.json`): Free tier (`100k` spans & scores/mo vs `50k` units/mo Hobby), `200k` units/mo (`$30/mo` Starter vs `$29 + $8 = $37/mo` Core), `1M` units/mo (`$62/mo` Starter vs `$29 + $72 = $101/mo` Core list rate), `5M` units/mo (`formatMoney(monthlyPrice(starter, 5_000_000))` = `$222/mo` Starter vs `$29 + $392 = $421/mo` Core list rate; footnote notes cetra Pro is `$334/mo` at 5M for 5-year history and Langfuse also offers higher Cloud tiers and custom enterprise volume rates), Self-hosted (`$0` MIT single binary vs `$0` MIT core across 7 containers).
   - 4 FAQs (drop-in OTLP migration via `from-langfuse`, benchmark speed difference, ClickHouse-free self-hosting, SQL/OTLP gRPC differences).

2. **`laminar`** (`measuredInBenchmarks: true`):
   - Eyebrow: `"Laminar alternative"`; `metaTitle`: `"cetra vs Laminar — Laminar alternative"`.
   - Derive live from `benchmarks.json`: sustained ingest (`40,281` vs `500 spans/s`, `80.6×`), visibility lag at 1,500 spans/s (`13.6 ms` vs `1m 54s`), 1M-span search (`13.5 ms` vs `353 ms`, `26.2×`), disk (`870 MiB` vs `24.0 GiB`, `28.2×`—Quickwit index + Valkey dump + ClickHouse), idle RAM (`86.7 MiB` vs `835 MiB`), 1M-span restart (`0.5 s` vs `49.5 s`).
   - Architecture: 1 Rust binary vs 7 containers (frontend, app server, PostgreSQL, ClickHouse, Quickwit, RabbitMQ, Valkey). Day-2 ops: alerts, online LLM judges, and issue detection included in cetra's free MIT binary (Laminar gates Signals, clusters, and Slack/email alerts behind an enterprise licence key when self-hosted).
   - Cost rows: include `basisNote` stating Laminar bills Cloud storage by GB (`$30/mo` Pro incl. `3 GB`, then `$2/GB`, plus Signals billed per token) and using the `7.4 KiB/span` OpenAssistant benchmark corpus payload (`1M spans ≈ 7.4 GB`): Free (`100k` units, 30d vs `1 GB`, 7d), `1M` spans (`$62/mo` Starter vs `~$39/mo` storage at `7.4 GB` before Signals token fees — be honest!), Self-hosted alerts & online evals (`$0` MIT binary vs Enterprise key required + 7 containers / `24.0 GiB` disk per 1M spans).
   - 4 FAQs (migrating from Laminar OTLP, self-hosted Signals/alerts licensing, disk/RAM footprint vs Quickwit+ClickHouse, prompt management — hedged accurately as *"not documented in Laminar's docs index"* per `laminar.json` rather than asserting absence).

3. **`phoenix`** (`measuredInBenchmarks: true`):
   - Eyebrow: `"Arize Phoenix alternative"`; `metaTitle`: `"cetra vs Arize Phoenix — Phoenix alternative"`.
   - Derive live from `benchmarks.json`: sustained ingest (`40,281` vs `150 spans/s`, `268×`), 4-user concurrency (`179 req/s` vs `1.0 req/s`, `173×` with 4 search errors/run), 1M-span search (`13.5 ms` vs timed out `> 120 s`), disk (`870 MiB` vs `8.6 GiB`, `10.2×`), idle RAM (`86.7 MiB` vs `525 MiB`), 1M-span restart (`0.5 s` vs `31.9 s`).
   - Architecture: Purpose-built columnar Rust engine with embedded trigram search vs Python server over SQLite/PostgreSQL 17 B-trees (no full-text search index). MIT core vs Elastic License 2.0 (source-available, not OSI open source); continuous online evals and alerting live in cetra's open-source binary rather than a separate commercial product (Arize AX).
   - Cost rows: Free (`100k` spans/mo, 30d on cetra Cloud vs Phoenix Cloud free account with undocumented limits; Arize AX Free `25k` spans / `1 GB`, 15d), Entry paid (`$30/mo` Starter incl. `200k` spans, 120d vs Arize AX Pro `$50/mo` incl. `50k` spans + `10 GB`, 30d — separate commercial product), Self-hosted (`$0` MIT core with online LLM judges, alerts & SQL vs `$0` Elastic 2.0 without built-in alerting or continuous online evals). Footnote explicitly notes Phoenix Cloud's own tier limits are not published in Arize docs.
   - 4 FAQs (OpenInference OTLP compatibility, why Phoenix timed out on 1M-span search, MIT vs Elastic 2.0, online evals & alerts without Arize AX).

4. **`langsmith`** (`measuredInBenchmarks: false`):
   - Eyebrow: `"LangSmith alternative"`; `metaTitle`: `"cetra vs LangSmith — LangSmith alternative"`.
   - Sharp wedges: Free MIT self-hosting (LangSmith self-hosting is proprietary Enterprise-only requiring Kubernetes/Helm + 5 stores), Zero per-seat tax (`$30/mo` Starter unlimited seats vs `$39/seat/mo` Plus), Built-in SQL console/API/MCP + OTLP/gRPC (LangSmith has HTTP-only OTLP and no SQL).
   - Architecture: 1 MIT Rust binary on any server vs vendor-locked SaaS or proprietary Enterprise Kubernetes deployment (app services, ClickHouse/SmithDB, PostgreSQL, Redis/Valkey, blob storage).
   - Cost rows: Free (`100k` spans, 30d vs `5k` base traces, 14d), 5-seat team (`$30/mo` Starter unlimited seats vs `$195/mo` Plus seat fees alone before trace overages), 10-seat team (`$150/mo` Pro unlimited seats vs `$390/mo` Plus seats alone), Self-hosted (`$0` MIT binary vs proprietary Enterprise plan + licence key).
   - 3–4 FAQs (LangChain/LangGraph OTLP tracing without vendor lock-in, seat pricing vs usage pricing, self-hosting without Enterprise, SQL over traces).

5. **`braintrust`** (`measuredInBenchmarks: false`):
   - Eyebrow: `"Braintrust alternative"`; `metaTitle`: `"cetra vs Braintrust — Braintrust alternative"`.
   - Sharp wedges: Truly self-hostable MIT binary (Braintrust platform is proprietary; even self-hosted/BYOC keeps the control plane hosted by Braintrust), `$30/mo` Starter vs `$249/mo` Braintrust Pro entry tier (`8.3×` lower entry price), OTLP over both HTTP & gRPC + instant error fingerprinting without vendor-hosted models.
   - Architecture: 1 open-source binary (UI, auth, storage, SQL, evals all on your host) vs proprietary hosted control plane + multi-service data plane (API, PostgreSQL, Redis, object storage, Brainstore).
   - Cost rows (include `basisNote` citing `7.4 KiB/span` -> `1M spans ≈ 7.4 GB` for GB-based Pro comparison): Free (`100k` spans & scores, 30d vs `1 GB`, `10k` scores, 14d), Entry paid (`$30/mo` Starter, 120d vs `$249/mo` Pro incl. `5 GB`, `50k` scores, 30d), `1M` spans + `50k` scores (`formatMoney(monthlyPrice(starter, 1_050_000))` = `$64/mo` Starter vs `~$256/mo` Pro at `7.4 GB` + `50k` scores), Self-hosted (`$0` full MIT stack vs hybrid proprietary control plane; BYOC requires Enterprise — avoid `"on-prem"`, use `"self-hosted"` per `check-terms.mjs`).
   - 3–4 FAQs (full self-hosting vs hybrid control plane, `$30` vs `$249` pricing gap, SQL parity, OpenTelemetry support).

6. **`helicone`** (`measuredInBenchmarks: false`):
   - Eyebrow: `"Helicone alternative"`; `metaTitle`: `"cetra vs Helicone — Helicone alternative"`.
   - Sharp wedges: Standard OTLP tracing with no proxy in your critical path (Helicone relies on a gateway proxy or async OpenLLMetry SDK with no direct OTLP endpoint), Full built-in online LLM judges, datasets & experiments (Helicone does not run evals and deprecated Experiments in Sept 2025), 1 binary vs 8 services incl. Kafka + ClickHouse + MinIO + Worker proxies.
   - Architecture: Out-of-band OTLP HTTP/gRPC to 1 Rust binary vs inline proxy gateway + 8-service self-host stack (Web, Jawn API, Postgres, ClickHouse, MinIO, Redis, Kafka, Worker proxies; all-in-one image excludes proxying).
   - Cost rows: Free (`100k` spans, 30d vs `10k` requests, `1 GB`, 7d), Entry paid (`$30/mo` Starter vs `$79/mo` Pro + usage), Built-in evaluations & experiments (Included on every plan & MIT core vs no built-in eval runner; Experiments deprecated), Self-hosted (`$0` MIT 1 binary vs Apache-2.0 across 8 services; production Helm chart Enterprise-only).
   - 3–4 FAQs (tracing without an inline proxy, online evaluations & experiments, migrating off Helicone proxy / `@helicone/async`, when to keep a gateway).

7. **`opik`** (`measuredInBenchmarks: false`):
   - Eyebrow: `"Opik alternative"`; `metaTitle`: `"cetra vs Opik — Opik alternative"`.
   - Sharp wedges: 1 Rust binary instead of 8 services (Opik requires Java backend, Python backend, frontend, ClickHouse, MySQL, Redis, MinIO, ZooKeeper), Built-in users & RBAC roles when self-hosted (Opik docs state self-hosted has no user management), Full SQL console/API/MCP + OTLP/gRPC (Opik has OQL filter syntax only and HTTP-only OTLP).
   - Architecture: Single static Rust binary with embedded columnar storage and built-in auth/RBAC vs polyglot 8-container stack (Java + Python + ClickHouse + MySQL + Redis + MinIO + ZooKeeper).
   - Cost rows: Free (`100k` spans, 30d vs `25k` spans, 60d, 10 seats), `200k` spans (`$30/mo` Starter vs `$24/mo` Pro `$19 + $5` — honest where Opik is cheaper at small paid scale!), `1M` spans (`formatMoney(monthlyPrice(starter, 1_000_000))` = `$62/mo` Starter vs `$64/mo` Pro), `5M` spans (`formatMoney(monthlyPrice(starter, 5_000_000))` = `$222/mo` Starter vs `$264/mo` Pro list overage at `$5/100k`; footnote notes cetra Pro is `$334/mo` at 5M for 5-year history), Self-hosted (`$0` MIT binary with users/roles vs Apache-2.0 across 8 services with no user management).
   - 3–4 FAQs (self-hosted stack & ZooKeeper/MySQL/ClickHouse removal, user management when self-hosted, SQL vs OQL, OTLP gRPC).

8. **`langwatch`** (`measuredInBenchmarks: false`):
   - Eyebrow: `"LangWatch alternative"`; `metaTitle`: `"cetra vs LangWatch — LangWatch alternative"`.
   - Sharp wedges: Unlimited seats on paid Cloud (`$30/mo` flat Starter vs `€29/core-seat/mo` Growth), 1 binary instead of 8 services (App, Workers, NLP, LangEvals, ClickHouse, PostgreSQL, Redis, object storage), UI SQL console + OTLP/gRPC + instant error fingerprinting (LangWatch documents HTTP-only OTLP, CLI/API/MCP SQL with no UI SQL editor documented, and daily topic clustering — keep SQL UI hedged per `langwatch.json`!).
   - Architecture: 1 Rust binary + optional S3 vs 8-service stack combining ClickHouse, PostgreSQL, Redis, NLP, and LangEvals workers.
   - Cost rows: Free (`100k` spans, 30d vs `50k` events, 14d), 5-seat team (`$30/mo` Starter unlimited seats vs `€145/mo` Growth core-seats alone before `€5/100k` event overage), 10-seat team (`$150/mo` Pro unlimited seats vs `€290/mo` Growth seats alone), Self-hosted (`$0` MIT 1 binary vs Apache 2.0 core across 8 services; commercial `enterprise/` licence for SSO/RBAC/SCIM/audit).
   - 3–4 FAQs (per-seat EUR pricing vs flat usage pricing, 1 binary vs 8 services, OTLP gRPC & UI SQL console, when LangWatch's scenario simulations or gateway fit better).

9. **`mlflow`** (`measuredInBenchmarks: false`):
   - Eyebrow: `"MLflow alternative"`; `metaTitle`: `"cetra vs MLflow — MLflow alternative"`.
   - Sharp wedges: Purpose-built columnar LLM observability engine with managed Cloud (mlflow.org has no hosted tier outside Databricks), Built-in trace alerting on error rate/cost/latency/scores + full SQL console + OTLP/gRPC (MLflow has HTTP-only OTLP, SQL-like filter with no `OR`, and gateway-budget webhook alerts only), Standalone online LLM judges without requiring an AI Gateway endpoint.
   - Architecture: 1 Rust binary with embedded columnar storage and built-in UI/API/OTLP vs Python FastAPI tracking server + external SQL DB (PostgreSQL/MySQL) + artifact store (S3) + optional AI Gateway for online evals.
   - Cost rows: Cloud Free (`$0` for `100k` spans/mo, 30d vs no hosted tier on mlflow.org; points to Databricks free trial), Cloud Paid (`$30/mo` Starter vs no published price on mlflow.org; managed MLflow sold by Databricks), Self-hosted (`$0` MIT 1 binary, zero external DB vs `$0` Apache-2.0 requiring SQL backend + artifact store + gateway for auto-evals). Footnote explicitly notes mlflow.org publishes no managed Cloud pricing and points users to Databricks.
   - 3–4 FAQs (LLM-native observability vs classic ML tracking, SQL & alerting gaps in MLflow, managed Cloud without Databricks, OTLP gRPC).

### Tests (`website/src/marketing/data/compare-editorial.test.mjs`)

- Every slug in `COMPETITORS` has a valid editorial record passing `validateEditorial`.
- `Object.keys(loadAllEditorials()).sort()` equals `[...COMPETITORS].sort()`.
- Every `metaDescription` is `<= 160` characters and contains no banned words or capitalized `Cetra`/`CETRA`.
- Every `verdict`, `architecture`, `cost`, `faqs`, `tagline`, `hubSummary`, and `ogTagline` string passes `textProblems` (zero banned words, lowercase `cetra`).
- `MEASURED_COMPETITORS` (`langfuse`, `laminar`, `phoenix`) have `measuredInBenchmarks === true` and the other 6 have `measuredInBenchmarks === false`.
- `editorialFor("langfuse")` and `editorialFor("laminar")` reflect live `benchmarks.json` numbers (e.g., ingest ratio and disk ratio match computed `benchmarks.json` values).
- `editorialFor("nonexistent")` throws an error.

### Done when

- `pnpm --dir website exec biome check src/marketing/data/compare-editorial.mjs src/marketing/data/compare-editorial.test.mjs`
- `pnpm --dir website exec node --test src/marketing/data/compare-editorial.test.mjs` (must run with `cwd === website/`)

**Commit:** `website: add structured editorial comparison data and tests for all 9 competitors`

---

## Phase 2 — Clean-Slate Comparison Components, Pages, Routes & OG Cards

**Goal:** Delete the disabled `_compare/` templates and redundant legacy components, build the new comparison visual components, `/compare/` hub, and `/compare/[slug]/` pages, register all 10 routes dynamically in `routes.mjs` (activating `Compare` in top nav & sitemap), and commit 10 tailored OG cards.

**Depends on:** Phase 1A and Phase 1B merged into `seo-growth`.

**Edit:**
- `website/src/pages/_compare/index.astro` (delete)
- `website/src/pages/_compare/[slug].astro` (delete)
- `website/src/marketing/compare/CheckTable.astro` (delete)
- `website/src/marketing/compare/Strengths.astro` (delete)
- `website/src/marketing/compare/HeadToHeadBench.astro` (create)
- `website/src/marketing/compare/ArchitectureDiff.astro` (create)
- `website/src/marketing/compare/CostBreakdown.astro` (create)
- `website/src/marketing/compare/CompareFaq.astro` (create)
- `website/src/marketing/compare/FactTable.astro` (upgrade with `StatusMark` & open-by-default presentation)
- `website/src/pages/compare/index.astro` (create)
- `website/src/pages/compare/[slug].astro` (create)
- `website/src/marketing/routes.mjs`
- `website/scripts/og-image.mjs`
- `website/public/og/compare.png` (generated & committed)
- `website/public/og/compare-langfuse.png` (generated & committed)
- `website/public/og/compare-phoenix.png` (generated & committed)
- `website/public/og/compare-langsmith.png` (generated & committed)
- `website/public/og/compare-braintrust.png` (generated & committed)
- `website/public/og/compare-helicone.png` (generated & committed)
- `website/public/og/compare-opik.png` (generated & committed)
- `website/public/og/compare-langwatch.png` (generated & committed)
- `website/public/og/compare-laminar.png` (generated & committed)
- `website/public/og/compare-mlflow.png` (generated & committed)

### Contracts

1. `website/src/marketing/routes.mjs`:
   ```js
   import { COMPETITORS } from "./data/compare.mjs";

   export const MARKETING_ROUTES = [
     "/",
     "/styleguide/",
     "/pricing/",
     "/self-hosting/",
     "/security/",
     "/integrations/",
     "/benchmarks/",
     "/contact/",
     "/compare/",
     ...COMPETITORS.map((slug) => `/compare/${slug}/`),
   ];
   ```
   Confirm `NAV` in `site.ts` now shows all 6 links (`Product · Pricing · Integrations · Benchmarks · Compare · Docs`).

2. `website/src/marketing/compare/HeadToHeadBench.astro`:
   - Props: `{ slug: "langfuse" | "laminar" | "phoenix", themName: string }`.
   - Imports `barPercent, findResult, formatCompactCount, formatEntry, formatRatio, formatSweepDuration, loadBenchmarks` from `"../data/benchmarks.mjs"` and `formatDate` from `"../data/compare.mjs"`.
   - Builds 6 visual comparison cards (computing ratios directly from `cetraVal` / `themVal` rather than `behind()`, so Phoenix's noted `concurrent-throughput` still gets a ratio while rendering its mandatory `D-W-29` caveat note!):
     1. **Sustained ingest (600 s hold)** (`ingest-rate`, higher is better; bars via `barPercent(val, max)`; badge `${formatRatio(cetra / them)} faster`)
     2. **Live visibility at 1,500 spans/s (120 s burst)** (`visibilitySweep.series[id]` at `defaultRate`): when `themPt.rejected` (Phoenix), render competitor value as `` `Rejected (${formatCompactCount(themPt.errors)} errors)` ``, badge `"Zero errors vs rejected"`, cetra bar at `barPercent(cetraPt.ms, 1000)` (tiny green bar ~`2%`), competitor bar at `100%` in muted/error tint; otherwise normal `barPercent` + `${formatRatio(themPt.ms / cetraPt.ms)} faster`.
     3. **1M-span phrase search** (`search-phrase`): when `themVal.timeoutSecs !== undefined` (Phoenix), render competitor value via `formatEntry(themVal, "ms")` (`"Timed out (> 120 s)"`), badge `` `${formatEntry(cetraVal, "ms")} vs timeout` ``, cetra bar at `2%`, competitor bar at `100%` in muted/error tint; otherwise normal `barPercent` + `${formatRatio(themVal.value / cetraVal.value)} faster`.
     4. **4-user concurrency** (`concurrent-throughput`, higher is better; badge `${formatRatio(cetra / them)} throughput`; MUST display `themVal.note` — e.g. `"4 search errors per run"` for Phoenix — directly inside the card per `D-W-29`!)
     5. **Settled disk on 1M spans** (`disk`, lower is better; badge `${formatRatio(them / cetra)} less disk`)
     6. **Idle RAM & 1M-span restart** (`idle-memory` bar with `${formatRatio(them / cetra)} less RAM` + `restore` sub-line `` `1M-span restart: ${formatEntry(cetraRestore, "s")} vs ${formatEntry(themRestore, "s")}` ``)
   - Footer notes `Medians of ${b.runs} runs (visibility burst: ${b.visibilitySweep.runs} run, ${b.visibilitySweep.holdSecs} s) · ${formatDate(b.date)} · ${b.machine}` with links to `/benchmarks/` and `b.reproduce`.

3. `website/src/marketing/compare/ArchitectureDiff.astro`:
   - Props: `{ them: Product, architecture: CompetitorEditorial["architecture"] }`.
   - Two-column visual card layout:
     - Left (`cetra`): single accented chip `cetra` (`1 binary, 1 folder`) + `architecture.cetraPoints` bullet list.
     - Right (`them.name`): chip list of `them.stack` services + subtitle `${them.facts.selfHostStack.short}` (so LangSmith's `"Enterprise add-on, 5 stores"` and Braintrust's `"Hybrid: vendor-hosted control plane"` are immediately clear alongside the 5 service chips!) + `architecture.themPoints` bullet list.
   - Full-width Day-2 operations callout box below (`architecture.day2Ops`).

4. `website/src/marketing/compare/CostBreakdown.astro`:
   - Props: `{ themName: string, cost: CompetitorEditorial["cost"] }`.
   - Optional `cost.basisNote` pill/callout above the table.
   - Horizontally scrollable wrapper (`tabindex="0" role="region" aria-label={\`cetra and ${themName} pricing compared\`}`) containing `<table class="fact-table">` with `<th scope="col">Tier / scenario</th>`, `<th scope="col">cetra</th>`, `<th scope="col">{themName}</th>`, `<th scope="col">Difference</th>` and `<th scope="row">` for each row.
   - Footnote (`cost.footnote`) + CTA link to `/pricing/#calc-title` (`Estimate your exact cost →`).

5. `website/src/marketing/compare/FactTable.astro`:
   - Keep existing props `{ them: Product, cetra: Product }`.
   - Add `status: fact.status` to `cell(fact)` and add `position: relative;` to `.table-wrap` (required so `StatusMark.astro`'s absolutely positioned `.visually-hidden` span scrolls inside `.table-wrap` instead of widening the page!).
   - Inside each `<td>`, wrap `<div class="cell-inner"><StatusMark status={c.status} /><span>{c.text}{c.links.map(...)}</span></div>` (keeping `{c.text}` and `{c.links}` inside a single `<span>` beside `<StatusMark />` so `<sup>` citations stay inline instead of becoming flex items!).
   - Rendered **open by default** (never wrapped in `<details>`!). Keep `<h3 class="eyebrow sources-title">Sources</h3>` and `<ol class="sources">` below the table.

6. `website/src/marketing/compare/CompareFaq.astro`:
   - Props: `{ title: string, id: string, eyebrow?: string, tone?: "ink" | "raised", faqs: readonly CompareFaqItem[] }`.
   - Renders `<Section tone={tone} width="narrow" divider labelledby={id}>` + `<SectionHeading eyebrow={eyebrow} title={title} id={id} />` (matching `PricingFaq.astro:7-8` and ensuring `id` exists for `check-marketing.mjs`'s `aria-labelledby` check) + `<details><summary><span class="question">...</span></summary><p class="muted">...</p></details>`.

7. `website/src/pages/compare/index.astro`:
   - Uses `MarketingLayout` (`title="Compare"`, `description="Compare cetra with Langfuse, Arize Phoenix, LangSmith, Braintrust, Helicone, Opik, LangWatch, Laminar and MLflow on benchmarks, stack, SQL and pricing."` — 151 chars `<= 160`, `route="/compare/"`, `ogImage="/og/compare.png"`, `ogAlt`, `jsonLd: [webPageSchema({ name: "Compare · cetra", description, path: "/compare/" }), breadcrumbSchema([{ name: "Home", path: "/" }, { name: "Compare", path: "/compare/" }])]`).
   - Exact tone & heading hierarchy (alternating cleanly into `<ClosingCta />`, which uses `tone="ink"` and `id="cta-title"`):
     - Section 1 (`tone="teal"`): Hero `<SectionHeading level={1} eyebrow="Compare" title="How cetra compares." id="compare-title" ... />`.
     - Section 2 (`tone="ink"`, `divider`): `<SectionHeading title="At a glance" id="compare-matrix-title" />` (`h2`) + 9-row scannable matrix table (Product, Self-host stack, Free Cloud tier, Paid from, SQL, OTLP, Benchmarks badge linking to `/compare/<slug>/`).
     - Section 3 (`tone="raised"`, `divider`): `<SectionHeading title="All 9 comparisons" id="compare-cards-title" />` (`h2`, above `Card.astro`'s `<h3>` titles so no heading level is skipped) + 3-column grid of rich competitor cards with `hubSummary`, benchmark pill for measured rivals, and `checkedOn` date.
     - Section 4: `<ClosingCta ref="compare-hub-bottom" />` (`tone="ink"`, never reusing `id="cta-title"` elsewhere).

8. `website/src/pages/compare/[slug].astro`:
   - `getStaticPaths()` builds all 9 `COMPETITORS`.
   - Loads `cetra = loadProduct("cetra")`, `editorial = editorialFor(slug)`, runs `strengthProblems(them, cetra)` assertion, checks `hasGuide` (`from-${slug}.mdx` / `.md` via `existsSync`), and narrows `const benchSlug = isMeasuredCompetitor(slug) ? slug : null;` for strict TS!
   - Uses `MarketingLayout` (`title={editorial.metaTitle}`, `description={editorial.metaDescription}`, `route={`/compare/${slug}/`}`, `ogImage={`/og/compare-${slug}.png`}`, `ogAlt={\`cetra vs ${them.name}: ${editorial.ogTagline}\`}`, `jsonLd={[webPageSchema({ name: \`${editorial.metaTitle} · cetra\`, description: editorial.metaDescription, path: \`/compare/${slug}/\` }), breadcrumbSchema([{ name: "Home", path: "/" }, { name: "Compare", path: "/compare/" }, { name: \`cetra vs ${them.name}\`, path: \`/compare/${slug}/\` }]), faqPageSchema(editorial.faqs)]}`).
   - Exact section order & strictly alternating tones (works cleanly whether `benchSlug` is present or null, and keeps `h1 -> h2 -> h3` with zero skipped levels!):
     1. Hero (`tone="ink"`, `h1`) — keyword eyebrow, `cetra vs {them.name}`, wedge tagline, CTAs (`signupUrl(\`compare-${slug}\`)`, migration guide or `/docs/get-started/instrument/`, `/contact/?topic=general`), checked-on date + `/contact/?topic=general` error-report link.
     2. Verdict (`tone="raised"`, `h2`) — `editorial.verdict.headline`, summary, 3 side-by-side wedge cards.
     3. *(Conditional: `{benchSlug && ...}`)* Head-to-Head Benchmarks (`tone="teal"`, `h2`) — `<HeadToHeadBench slug={benchSlug} themName={them.name} />`.
     4. Architecture & Day-2 Operations (`tone="ink"`, `h2`) — `<ArchitectureDiff them={them} architecture={editorial.architecture} />`.
     5. Pricing & Total Cost (`tone="raised"`, `h2`) — `<CostBreakdown themName={them.name} cost={editorial.cost} />`.
     6. Full Capability Comparison, with Sources (`tone="ink"`, `h2`) — open-by-default `<FactTable them={them} cetra={cetra} />` (zero collapsed `<details>`!).
     7. When to Choose Them vs When to Choose cetra (`tone="raised"`, two `h2` columns).
     8. Switch to cetra (`tone="teal"`, `h2`) — language-neutral copy (do NOT copy `_compare/[slug].astro`'s Python-only sentence!): when `hasGuide`, *"Keep your existing instrumentation and point its OTLP export at cetra. The migration guide covers what carries over and what changes."* linking to `/docs/integrations/from-${slug}/`; otherwise *"cetra ingests standard OpenTelemetry over HTTP and gRPC. Point your existing exporter at cetra or use the Python or TypeScript SDK."* linking to `/docs/get-started/instrument/`. Plus `signupUrl(\`compare-${slug}-bottom\`)` and `/contact/?topic=general`.
     9. Competitor FAQ (`tone="ink"`, `h2`) — `<CompareFaq id="compare-faq-title" eyebrow="Questions" title={\`Questions about switching from ${them.name}\`} tone="ink" faqs={editorial.faqs} />`.
     10. Compare other alternatives (`tone="raised"`, `h2`) — compact link grid to the other 8 `/compare/<other>/` pages + `/compare/`.

9. `website/scripts/og-image.mjs`:
   - Import `COMPETITORS, loadProduct` from `"../src/marketing/data/compare.mjs"` and `editorialFor` from `"../src/marketing/data/compare-editorial.mjs"`.
   - Append the hub card + 9 competitor cards to `CARDS`:
     - Hub card:
       ```js
       {
         file: "public/og/compare.png",
         eyebrow: "COMPARE · 9 ALTERNATIVES",
         title: "How cetra compares.",
         tagline: "One Rust binary vs Langfuse, Phoenix, LangSmith, Braintrust, Laminar and more.",
         domain: "cetra.sh/compare",
       }
       ```
     - Competitor cards (for each `slug` of `COMPETITORS`):
       ```js
       {
         file: `public/og/compare-${slug}.png`,
         eyebrow: editorial.eyebrow.toUpperCase(),
         title: `cetra vs ${product.name}.`,
         tagline: editorial.ogTagline,
         domain: `cetra.sh/compare/${slug}`,
       }
       ```
   - Run `pnpm --dir website exec node scripts/og-image.mjs --only compare` so ONLY the 10 `public/og/compare*.png` files are written (zero diffs on existing PNGs).

### Done when

- `pnpm --dir website exec node scripts/og-image.mjs --only compare` writes all 10 `website/public/og/compare*.png` files (1200×630 PNGs) with zero modifications to existing OG cards/icons.
- `pnpm --dir website run check` passes completely (`check-marketing: 18 pages ok`, all internal links valid, every `/compare/<slug>/` under 350 KB, zero banned words, lowercase `cetra`, all 10 OG cards verified in `dist/`, all 10 routes in `sitemap-0.xml`).
- Verify `dist/compare/langfuse/index.html` contains `FAQPage`, `40,281 spans/s` (or live `benchmarks.json` formatted ingest value), `ref=compare-langfuse`, and open capability table (not wrapped in `<details>`).
- Verify `dist/compare/langsmith/index.html` does NOT render `HeadToHeadBench` and contains `FAQPage` + `ref=compare-langsmith`.

**Commit:** `website: launch redesigned /compare/ hub and 9 competitor comparison pages`

---

## Phase 3 — Homepage/Benchmarks Cross-Links & `llms-marketing` Comparison Coverage

**Goal:** Add contextual `/compare/` cross-links from `Speed.astro` and `/benchmarks/index.astro`, and extend `llms-marketing.mjs` (and its tests) with comparison summaries for AI search engines.

**Depends on:** Phase 2 merged.

**Edit:**
- `website/src/marketing/home/Speed.astro`
- `website/src/pages/benchmarks/index.astro`
- `website/scripts/llms-marketing.mjs`
- `website/scripts/llms-marketing.test.mjs`

### Steps

1. In `website/src/marketing/home/Speed.astro`:
   - Below `.run` (or integrated cleanly beside `.run`), add a compact comparison link row: `"Detailed comparisons:"` linking to `<a href="/compare/langfuse/">cetra vs Langfuse</a>`, `<a href="/compare/laminar/">cetra vs Laminar</a>`, `<a href="/compare/phoenix/">cetra vs Phoenix</a>`, and `<a href="/compare/">all 9 competitors →</a>`.
2. In `website/src/pages/benchmarks/index.astro`:
   - In the hero or right below the `bench-setup-title` table actions, add contextual links to `<a href="/compare/langfuse/">cetra vs Langfuse</a>`, `<a href="/compare/laminar/">cetra vs Laminar</a>`, `<a href="/compare/phoenix/">cetra vs Arize Phoenix</a>`, and `<a href="/compare/">all 9 comparisons</a>` (keeping every link cleanly named and styled).
3. In `website/scripts/llms-marketing.mjs`:
   - Import `COMPETITORS, loadProduct` from `"../src/marketing/data/compare.mjs"` and `editorialFor` from `"../src/marketing/data/compare-editorial.mjs"`.
   - Extend `data` with optional `comparisons` (`readonly { slug: string, name: string, hubSummary: string }[]`, defaulting to `[]` in `buildLlmsIndexBlock` and `buildLlmsFullBlock` so direct unit callers don't crash, and populated in `main()` from `COMPETITORS.map((slug) => ({ slug, name: loadProduct(slug).name, hubSummary: editorialFor(slug).hubSummary }))`).
   - In `buildLlmsIndexBlock`: when `comparisons.length > 0`, format `const names = comparisons.length > 1 ? \`${comparisons.slice(0, -1).map((c) => c.name).join(", ")} and ${comparisons.at(-1).name}\` : comparisons[0].name;` and add `- [Compare](${SITE_URL}/compare/): Head-to-head comparisons of cetra against ${names} (architecture, benchmarks, pricing and capabilities).`
   - In `buildLlmsFullBlock`: when `comparisons.length > 0`, add a `### Comparisons (${SITE_URL}/compare/)` subsection listing all entries (`- [cetra vs ${c.name}](${SITE_URL}/compare/${c.slug}/): ${c.hubSummary}`).
4. Update `website/scripts/llms-marketing.test.mjs`: include `comparisons` in `liveData()` (from `COMPETITORS`, `loadProduct`, `editorialFor`), assert the `/compare/` index entry and all 9 `/compare/<slug>/` entries in `buildLlmsFullBlock`, and verify `textProblems` passes on both blocks.

### Done when

- `pnpm --dir website run check` passes cleanly (`check-marketing: 18 pages ok`, `llms-marketing.test.mjs` green, zero broken internal links).
- Verify `dist/llms.txt` and `dist/llms-full.txt` contain `https://cetra.sh/compare/langfuse/` through `https://cetra.sh/compare/mlflow/`.

**Commit:** `website: cross-link competitor comparisons from homepage, benchmarks and llms.txt`
