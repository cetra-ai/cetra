// Structured per-competitor editorial narratives (Layer 2, design §2.2 item 11).
// Every cetra price comes from ./pricing.mjs and every measured benchmark figure comes
// from ./benchmarks.json via ./benchmarks.mjs. Every vendor claim stays faithful to
// ./compare/<slug>.json.
import {
  findResult,
  formatCompactCount,
  formatEntry,
  formatRatio,
  formatSweepDuration,
  loadBenchmarks,
} from "./benchmarks.mjs";
import { COMPETITORS, textProblems } from "./compare.mjs";
import { formatMoney, formatUnits, monthlyPrice, OVERAGE_PER_100K, PLANS } from "./pricing.mjs";

/**
 * @typedef {{ label: string, cetra: string, them: string }} Wedge
 * @typedef {{ tier: string, cetra: string, them: string, delta: string }} CostRow
 * @typedef {{ title: string, body: string }} SwitchReason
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
 *   switchReasons: readonly SwitchReason[],
 *   faqs: readonly CompareFaqItem[],
 * }} CompetitorEditorial
 */

/** @type {readonly ("langfuse" | "laminar" | "phoenix" | "opik" | "mlflow" | "langwatch" | "helicone")[]} */
export const MEASURED_COMPETITORS = [
  "langfuse",
  "laminar",
  "phoenix",
  "opik",
  "mlflow",
  "langwatch",
  "helicone",
];

/**
 * Type guard narrowing a competitor slug to the 7 measured benchmark rivals
 * (needed under strict TS in `[slug].astro` when passing `slug` to `HeadToHeadBench.astro`).
 * @param {string} slug
 * @returns {slug is "langfuse" | "laminar" | "phoenix" | "opik" | "mlflow" | "langwatch" | "helicone"}
 */
export function isMeasuredCompetitor(slug) {
  return MEASURED_COMPETITORS.includes(/** @type {any} */ (slug));
}

const [freePlan, starterPlan, proPlan] = PLANS;

/**
 * Computes live benchmark comparison strings for one measured competitor.
 * @param {import("./benchmarks.mjs").Benchmarks} b
 * @param {"langfuse" | "laminar" | "phoenix" | "opik" | "mlflow" | "langwatch" | "helicone"} id
 */
function benchMetrics(b, id) {
  const ingest = findResult(b, "ingest-rate");
  const search = findResult(b, "search-phrase");
  const conc = findResult(b, "concurrent-throughput");
  const disk = findResult(b, "disk");
  const idle = findResult(b, "idle-memory");
  const coldStart = findResult(b, "cold-start");
  const restore = findResult(b, "restore");
  const services = findResult(b, "services");
  const loadVis = findResult(b, "load-visibility");
  const defaultRate = b.visibilitySweep.defaultRate;
  const cetraLagPt = b.visibilitySweep.series.cetra.find((p) => p.rate === defaultRate);
  const themLagPt = b.visibilitySweep.series[id].find((p) => p.rate === defaultRate);
  if (!cetraLagPt || !themLagPt) {
    throw new Error(`benchmarks.json: missing visibilitySweep point at ${defaultRate} for ${id}`);
  }

  const cetraIngest = /** @type {number} */ (ingest.values.cetra.value);
  const themIngest = /** @type {number} */ (ingest.values[id].value);
  const cetraSearch = /** @type {number} */ (search.values.cetra.value);
  const themSearchVal = search.values[id];
  const cetraConc = /** @type {number} */ (conc.values.cetra.value);
  const themConcVal = conc.values[id];
  const cetraDisk = /** @type {number} */ (disk.values.cetra.value);
  const themDiskVal = disk.values[id];
  const cetraIdle = /** @type {number} */ (idle.values.cetra.value);
  const themIdle = /** @type {number} */ (idle.values[id].value);
  const cetraStart = /** @type {number} */ (coldStart.values.cetra.value);
  const themStart = /** @type {number} */ (coldStart.values[id].value);
  const cetraRestore = /** @type {number} */ (restore.values.cetra.value);
  const themRestoreVal = restore.values[id];
  const themLoadVisVal = loadVis.values[id];

  return {
    ingestCetra: formatEntry(ingest.values.cetra, ingest.unit),
    ingestThem: formatEntry(ingest.values[id], ingest.unit),
    ingestRatio: formatRatio(cetraIngest / themIngest),
    lagRate: formatUnits(defaultRate),
    lagCetra: formatSweepDuration(/** @type {number} */ (cetraLagPt.ms)),
    lagThem:
      themLagPt.rejected && themLagPt.errors === 0
        ? "Timed out (> 30m)"
        : themLagPt.rejected
          ? `Rejected (${formatCompactCount(themLagPt.errors)} errors)`
          : formatSweepDuration(/** @type {number} */ (themLagPt.ms)),
    lagThemErrors: themLagPt.errors,
    searchCetra: formatEntry(search.values.cetra, search.unit),
    searchThem: themSearchVal ? formatEntry(themSearchVal, search.unit) : null,
    searchRatio:
      themSearchVal?.value !== undefined ? formatRatio(themSearchVal.value / cetraSearch) : null,
    concCetra: formatEntry(conc.values.cetra, conc.unit),
    concThem: themConcVal ? formatEntry(themConcVal, conc.unit) : null,
    concRatio: themConcVal?.value !== undefined ? formatRatio(cetraConc / themConcVal.value) : null,
    concThemNote: themConcVal?.note ?? null,
    diskCetra: formatEntry(disk.values.cetra, disk.unit),
    diskThem: themDiskVal ? formatEntry(themDiskVal, disk.unit) : null,
    diskRatio: themDiskVal?.value !== undefined ? formatRatio(themDiskVal.value / cetraDisk) : null,
    idleCetra: formatEntry(idle.values.cetra, idle.unit),
    idleThem: formatEntry(idle.values[id], idle.unit),
    idleRatio: formatRatio(themIdle / cetraIdle),
    coldStartCetra: formatEntry(coldStart.values.cetra, coldStart.unit),
    coldStartThem: formatEntry(coldStart.values[id], coldStart.unit),
    coldStartRatio: formatRatio(themStart / cetraStart),
    restoreCetra: formatEntry(restore.values.cetra, restore.unit),
    restoreThem: themRestoreVal ? formatEntry(themRestoreVal, restore.unit) : null,
    restoreRatio:
      themRestoreVal?.value !== undefined ? formatRatio(themRestoreVal.value / cetraRestore) : null,
    servicesCetra: formatEntry(services.values.cetra, services.unit),
    servicesThem: formatEntry(services.values[id], services.unit),
    loadVisThem: themLoadVisVal ? formatEntry(themLoadVisVal, loadVis.unit) : null,
    loadVisThemNote: themLoadVisVal?.note ?? null,
  };
}

/**
 * Builds the 9 validated editorial records from live pricing and benchmark data.
 * @returns {Record<string, CompetitorEditorial>}
 */
function buildEditorials() {
  const b = loadBenchmarks();
  const lf = benchMetrics(b, "langfuse");
  const lm = benchMetrics(b, "laminar");
  const ph = benchMetrics(b, "phoenix");
  const op = benchMetrics(b, "opik");
  const ml = benchMetrics(b, "mlflow");
  const lw = benchMetrics(b, "langwatch");
  const hc = benchMetrics(b, "helicone");

  const freePrice = formatMoney(freePlan.priceMonthly);
  const freeUnits = formatUnits(freePlan.includedUnits);
  const starterUnits = formatUnits(starterPlan.includedUnits);
  const starterBaseNum = starterPlan.priceMonthly;
  const starterBase = formatMoney(starterBaseNum);
  const starter1MNum = /** @type {number} */ (monthlyPrice(starterPlan, 1_000_000));
  const starter1M = formatMoney(starter1MNum);
  const starter105MNum = /** @type {number} */ (monthlyPrice(starterPlan, 1_050_000));
  const starter105M = formatMoney(starter105MNum);
  const starter5MNum = /** @type {number} */ (monthlyPrice(starterPlan, 5_000_000));
  const starter5M = formatMoney(starter5MNum);
  const proUnits = formatUnits(proPlan.includedUnits);
  const proBase = formatMoney(proPlan.priceMonthly);
  const pro5M = formatMoney(/** @type {number} */ (monthlyPrice(proPlan, 5_000_000)));
  const overageRate = `$${OVERAGE_PER_100K} per 100,000`;

  // Competitor list-price arithmetic derived from vendor pricing pages.
  const langfuse200kNum = 29 + 8;
  const langfuse1MNum = 29 + 9 * 8;
  const langfuse5MNum = 29 + 49 * 8;
  const langfuse200k = formatMoney(langfuse200kNum);
  const langfuse1M = formatMoney(langfuse1MNum);
  const langfuse5M = formatMoney(langfuse5MNum);

  const opik200kNum = 19 + 5;
  const opik1MNum = 19 + 9 * 5;
  const opik5MNum = 19 + 49 * 5;
  const opik200k = formatMoney(opik200kNum);
  const opik1M = formatMoney(opik1MNum);
  const opik5M = formatMoney(opik5MNum);

  const braintrustProBase = 249;
  const braintrust1M50kNum = 249 + 2.4 * 3;
  const braintrust1M50k = formatMoney(Math.floor(braintrust1M50kNum));

  return {
    langfuse: {
      eyebrow: "Langfuse alternative",
      metaTitle: "cetra vs Langfuse: Langfuse alternative",
      metaDescription: `Compare cetra and Langfuse: 1 binary vs 7 containers, ${lf.ingestRatio} faster ingest, ${lf.searchRatio} faster 1M-span search, full SQL, OTLP gRPC and lower Cloud rates.`,
      tagline: `One MIT-licensed Rust binary replacing 7 containers, delivering ${lf.ingestRatio} higher sustained ingest, ${lf.searchRatio} faster 1M-span search, full SQL, and lower Cloud overages.`,
      hubSummary: `1 Rust binary vs 7 containers incl. ClickHouse: ${lf.ingestRatio} higher ingest, ${lf.diskRatio} less disk, full UI/API/MCP SQL, and ${starter1M}/mo vs ${langfuse1M}/mo at 1M units.`,
      ogTagline: `1 binary vs 7 containers, ${lf.ingestRatio} faster ingest, ${lf.diskRatio} less disk, and built-in SQL.`,
      measuredInBenchmarks: true,
      verdict: {
        headline: "One columnar Rust binary instead of a seven-container stack",
        summary: `Both cetra and Langfuse offer MIT-licensed cores, online LLM judges, prompts, annotation queues and MCP. The gap shows up when you operate or scale them: cetra replaces Langfuse's 7-container ClickHouse, PostgreSQL, Redis and MinIO stack with one static binary that takes in ${lf.ingestCetra} (${lf.ingestRatio} more), searches 1M spans in ${lf.searchCetra} (${lf.searchRatio} faster), exposes SQL in the UI, API and MCP, and costs half as much per overage unit on Cloud.`,
        wedges: [
          {
            label: "Deployment & footprint",
            cetra: `1 static binary (${lf.idleCetra} idle RAM, ${lf.diskCetra} on 1M spans)`,
            them: `${lf.servicesThem}: Web, Worker, AI gateway, Postgres, ClickHouse, Redis/Valkey, MinIO (${lf.idleThem} idle RAM, ${lf.diskThem} disk)`,
          },
          {
            label: "Ingest, search & SQL",
            cetra: `${lf.ingestCetra} sustained, ${lf.lagCetra} lag at ${lf.lagRate}/s, UI/API/MCP SQL, OTLP HTTP + gRPC`,
            them: `${lf.ingestThem} sustained, ${lf.lagThem} lag at ${lf.lagRate}/s, Metrics API only (no SQL documented), OTLP HTTP only`,
          },
          {
            label: "Cloud entry & overages",
            cetra: `${freeUnits} free units/mo; ${starterBase}/mo for ${starterUnits} units, then ${overageRate}`,
            them: "50,000 free units/mo; $29/mo for 100,000 units, then $8 per 100,000",
          },
        ],
      },
      architecture: {
        title: "1 static binary vs 7 containers",
        summary:
          "cetra compiles its OTLP receiver, columnar WAL and cetra-format (.cetra/.ctpk) storage, trigram text index, query engine, evaluator worker and React UI into one executable. Langfuse distributes those responsibilities across seven services and multiple backing stores.",
        cetraPoints: [
          "Single binary and single data directory (optional S3 for tiered storage); zero external databases required.",
          `Cold restart on 1M stored spans completes in ${lf.restoreCetra}, using ${lf.idleCetra} RAM idle and ${lf.diskCetra} on disk.`,
          "Accepts OTLP over both HTTP/protobuf and gRPC on standard ports, plus built-in SQL across UI, REST API and MCP.",
          "Issue detection (instant error fingerprinting + topic clustering) and email alerts ship in the MIT core.",
        ],
        themPoints: [
          "Requires 7 containers in its default self-hosted setup: web, worker, AI gateway, PostgreSQL, ClickHouse, Redis/Valkey and MinIO/S3.",
          `Cold restart on 1M stored spans took ${lf.restoreThem}, with ${lf.idleThem} idle RAM and ${lf.diskThem} settled disk.`,
          "OTLP endpoint (/api/public/otel) accepts HTTP only with no gRPC; queries go through a JSON Metrics API rather than SQL.",
          "ee/ features (org creators, instance management API, UI customization) sit under a commercial licence; email alerts are not listed.",
        ],
        day2Ops: `Running Langfuse yourself means coordinating backups, upgrades and schema migrations across PostgreSQL, ClickHouse, Redis and MinIO, and tuning ClickHouse merges under load. cetra backs up one folder (or S3 prefix), upgrades by replacing one binary, and holds ${lf.lagCetra} visibility during ${lf.lagRate} spans/s bursts without queue backpressure.`,
      },
      cost: {
        title: "Half the overage rate on Cloud, zero database tax self-hosted",
        summary: `cetra Cloud includes double the free units (${freeUnits} vs 50,000), double the Starter included units (${starterUnits} vs 100,000), and half the list overage price (${overageRate} vs $8 per 100,000).`,
        rows: [
          {
            tier: "Free tier",
            cetra: `${freePrice}/mo (${freeUnits} spans & scores, ${freePlan.dataAccess}, ${freePlan.seats})`,
            them: "$0/mo Hobby (50k units, 30 days, 2 users, 2 alerts)",
            delta: "2× monthly units on cetra",
          },
          {
            tier: "200k units / mo",
            cetra: `${starterBase}/mo (Starter: ${starterUnits} incl., ${starterPlan.dataAccess} history, ${starterPlan.seats.toLowerCase()})`,
            them: `${langfuse200k}/mo (Core $29 + $8 overage)`,
            delta: `${formatMoney(langfuse200kNum - starterBaseNum)}/mo less on cetra`,
          },
          {
            tier: "1M units / mo",
            cetra: `${starter1M}/mo (Starter: ${starterBase} + ${formatMoney(starter1MNum - starterBaseNum)} overage)`,
            them: `${langfuse1M}/mo (Core $29 + $72 overage)`,
            delta: `${formatMoney(langfuse1MNum - starter1MNum)}/mo less on cetra`,
          },
          {
            tier: "5M units / mo",
            cetra: `${starter5M}/mo (Starter: ${starterBase} + ${formatMoney(starter5MNum - starterBaseNum)} overage)`,
            them: `${langfuse5M}/mo (Core $29 + $392 overage)`,
            delta: `${formatMoney(langfuse5MNum - starter5MNum)}/mo less on cetra`,
          },
          {
            tier: "Self-hosted",
            cetra: "$0 MIT binary (1 process, 1 data folder)",
            them: "$0 MIT core across 7 containers (ee/ commercial)",
            delta: "Same core licence, 6 fewer services",
          },
        ],
        footnote: `Langfuse counts traces, observations and scores as units; cetra counts spans and ingested/rule scores (judge LLM calls are not billed as extra units). On cetra Pro (${proPlan.dataAccess} history), 5M units/mo is ${pro5M}/mo. Langfuse also offers higher Cloud tiers and custom enterprise volume rates.`,
      },
      switchReasons: [
        {
          title: `${lf.ingestRatio} faster ingest & ${lf.searchRatio} faster search`,
          body: `${lf.ingestCetra} vs ${lf.ingestThem} sustained ingest, ${lf.searchCetra} vs ${lf.searchThem} phrase search, and ${lf.lagCetra} vs ${lf.lagThem} live visibility on the same 6-core host.`,
        },
        {
          title: "1 binary instead of 7 containers",
          body: `Drop ClickHouse, PostgreSQL, Redis/Valkey, MinIO, AI gateway and worker; use ${lf.idleCetra} idle RAM vs ${lf.idleThem} and ${lf.diskRatio} less disk.`,
        },
        {
          title: "Half the Cloud overage rate",
          body: `${overageRate} vs $8 per 100k units, double the free tier (${freeUnits} vs 50k), and ${starter5M}/mo vs ${langfuse5M}/mo at 5M units/mo.`,
        },
        {
          title: "Keep your Langfuse SDK calls",
          body: "Attach an OTLPSpanExporter to Langfuse's OpenTelemetry tracer provider pointing at cetra and unlock full SQL in the UI, API and MCP without rewriting @observe decorators.",
        },
      ],
      faqs: [
        {
          question: "Can I migrate from the Langfuse Python SDK without rewriting my code?",
          answerText:
            "Yes. The Langfuse Python SDK is built on OpenTelemetry, so you can attach an OTLP HTTP exporter to its tracer provider pointing at cetra. Sessions, user IDs, tags, metadata, model parameters, token usage (including cached and reasoning tokens) and reported costs carry over automatically, as documented in our Migrating from Langfuse guide.",
        },
        {
          question: `Why is cetra ${lf.ingestRatio} faster than Langfuse in the 1M-span benchmarks?`,
          answerText: `Langfuse routes writes through Node.js workers, Redis and MinIO before ClickHouse merges settle, which stretched visibility lag to ${lf.lagThem} at ${lf.lagRate} spans/s. cetra ingests directly into an in-process Rust memtable backed by a write-ahead log and embedded columnar files with a trigram index, sustaining ${lf.ingestCetra} and returning 1M-span phrase searches in ${lf.searchCetra} vs ${lf.searchThem}.`,
        },
        {
          question: "What operational work disappears when switching from self-hosted Langfuse?",
          answerText: `You remove six extra containers (PostgreSQL, ClickHouse, Redis/Valkey, MinIO, the separate worker and the AI gateway container), cutting idle memory from ${lf.idleThem} to ${lf.idleCetra} and 1M-span disk usage from ${lf.diskThem} to ${lf.diskCetra}. Backups become a single-directory or S3 snapshot instead of coordinated multi-store dumps.`,
        },
        {
          question: "How do SQL and OpenTelemetry gRPC compare between cetra and Langfuse?",
          answerText:
            "cetra accepts OTLP over both HTTP/protobuf and gRPC and gives every user a full SQL console in the UI alongside SQL over the REST API and MCP server. Langfuse documents OTLP over HTTP only (no gRPC) and exposes a JSON Metrics API and SDK queries rather than a user-facing SQL engine.",
        },
      ],
    },

    laminar: {
      eyebrow: "Laminar alternative",
      metaTitle: "cetra vs Laminar: Laminar alternative",
      metaDescription: `Compare cetra and Laminar: 1 binary vs 7 containers, ${lm.ingestRatio} faster ingest, ${lm.diskRatio} less disk, and free MIT alerts and online evals without a licence key.`,
      tagline: `One MIT binary with online LLM judges, error clustering and alerts included, delivering ${lm.ingestRatio} higher ingest and ${lm.diskRatio} less disk than Laminar's 7-container stack.`,
      hubSummary: `1 Rust binary vs 7 containers incl. ClickHouse + Quickwit: ${lm.ingestRatio} higher ingest, ${lm.diskRatio} less disk, and alerts + online evals free in MIT self-hosting.`,
      ogTagline: `1 binary vs 7 containers, ${lm.ingestRatio} faster ingest, ${lm.diskRatio} less disk, and MIT alerts.`,
      measuredInBenchmarks: true,
      verdict: {
        headline: "MIT self-hosted alerts and online evals without a 7-container footprint",
        summary: `Laminar brings SQL, OTLP gRPC and LLM failure signals, but self-hosting it requires seven containers (including ClickHouse, Quickwit, RabbitMQ and Valkey) using ${lm.diskThem} per million spans, and gates Signals, clusters, email and Slack alerts behind an enterprise licence key. cetra ships online LLM judges, error fingerprinting, topic clustering and Slack/email/webhook alerts in one free MIT binary with ${lm.diskRatio} less disk.`,
        wedges: [
          {
            label: "Self-hosted licence gates",
            cetra:
              "Online LLM judges, issue clusters & Slack/email/webhook alerts in free MIT core",
            them: "Apache 2.0 core, but Signals, clusters, email and Slack alerts need an enterprise licence key",
          },
          {
            label: "Ingest & disk footprint",
            cetra: `${lm.ingestCetra} sustained, ${lm.lagCetra} lag at ${lm.lagRate}/s, ${lm.diskCetra} disk on 1M spans`,
            them: `${lm.ingestThem} sustained, ${lm.lagThem} lag at ${lm.lagRate}/s, ${lm.diskThem} disk (${lm.diskRatio} more)`,
          },
          {
            label: "Stack & restart speed",
            cetra: `1 static binary (${lm.idleCetra} idle RAM, ${lm.restoreCetra} 1M-span restart)`,
            them: `${lm.servicesThem}: App server, Frontend, Postgres, ClickHouse, Quickwit, RabbitMQ, Valkey (${lm.restoreThem} restart)`,
          },
        ],
      },
      architecture: {
        title: "1 binary vs 7 containers across ClickHouse, Quickwit and RabbitMQ",
        summary:
          "Laminar pairs ClickHouse for analytics with Quickwit for full-text search, RabbitMQ for queues, Valkey for state and PostgreSQL for metadata. cetra stores columnar batches and trigram full-text indexes together inside one Rust process.",
        cetraPoints: [
          `Sustains ${lm.ingestCetra} (${lm.ingestRatio} higher than Laminar's ${lm.ingestThem}) and keeps ${lm.lagRate}/s visibility lag at ${lm.lagCetra}.`,
          `Uses ${lm.diskCetra} on disk for 1M spans and restarts in ${lm.restoreCetra}, vs ${lm.diskThem} and ${lm.restoreThem} on Laminar.`,
          `Handles 4 concurrent readers at ${lm.concCetra} (${lm.concRatio} faster than Laminar's ${lm.concThem}) and searches 1M spans in ${lm.searchCetra} vs ${lm.searchThem} (${lm.searchRatio} faster).`,
          "Includes prompt versioning with labels and a playground, plus online LLM judges, error fingerprints and alerts without a licence key.",
        ],
        themPoints: [
          `Runs ${lm.servicesThem} in its full self-hosted setup: app server, frontend, PostgreSQL, ClickHouse, Quickwit, RabbitMQ and Valkey.`,
          `During the 1,000 spans/s load test on 1M spans, visibility stretched to ${lm.loadVisThem} (${lm.loadVisThemNote}).`,
          `Quickwit indexes plus Valkey and ClickHouse expand 1M spans (~7.4 GB raw) to ${lm.diskThem} on disk.`,
          "Self-hosted Signals, clusters, email and Slack alerts require an enterprise licence key.",
        ],
        day2Ops:
          "Operating Laminar yourself means keeping ClickHouse, Quickwit, PostgreSQL, RabbitMQ and Valkey healthy together while paying an enterprise licence if you want automated alerts or Signals. cetra runs everything in one binary with no licence key required for evaluation rules, clustering or alerts.",
      },
      cost: {
        title: "Honest pricing trade-off: raw GB billing vs included MIT features",
        summary:
          "Laminar Cloud bills storage by GB while charging extra per token for Signals. cetra bills per span/score unit on Cloud and unlocks every evaluation and alerting feature for $0 when self-hosted.",
        basisNote:
          "GB-to-span equivalence uses our OpenAssistant oasst2 benchmark corpus payload (~7.4 KiB per span, so 1M spans ≈ 7.4 GB).",
        rows: [
          {
            tier: "Free Cloud",
            cetra: `${freePrice}/mo (${freeUnits} spans & scores, ${freePlan.dataAccess}, ${freePlan.seats})`,
            them: "$0/mo (1 GB data, 7-day retention, 1 project, 1 seat)",
            delta: "4× longer history on cetra (30d vs 7d)",
          },
          {
            tier: "Entry Cloud / 1M spans",
            cetra: `${starterBase}/mo (${starterUnits} spans, ${starterPlan.dataAccess}) · ${starter1M}/mo at 1M spans`,
            them: "$30/mo Pro (3 GB incl., 3-mo retention) · ~$39/mo storage at 7.4 GB before Signals token fees",
            delta: `Laminar cheaper on raw GB at 1M; cetra avoids Signals token fees & holds ${starterPlan.dataAccess}`,
          },
          {
            tier: "Self-hosted alerts & online evals",
            cetra: `$0 MIT binary (1 process, ${lm.diskCetra} / 1M spans)`,
            them: `Enterprise licence key required + 7 containers (${lm.diskThem} / 1M spans)`,
            delta: `$0 + ${lm.diskRatio} less disk on cetra`,
          },
        ],
        footnote: `Laminar's Pro tier ($30/mo, 3 GB included, $2/GB extra) can cost less for raw Cloud storage on heavy payloads (~7.4 KiB/span), excluding Signals token charges and with 3-month vs cetra Starter's ${starterPlan.dataAccess} history. Self-hosted Laminar requires an enterprise key for Signals, clusters, email and Slack alerts.`,
      },
      switchReasons: [
        {
          title: `${lm.ingestRatio} faster ingest & ${lm.diskRatio} less disk`,
          body: `${lm.ingestCetra} vs ${lm.ingestThem} sustained ingest, ${lm.diskCetra} vs ${lm.diskThem} on 1M spans, and ${lm.lagCetra} vs ${lm.lagThem} live visibility on the same hardware.`,
        },
        {
          title: "MIT self-hosting with alerts & online evals free",
          body: "No Enterprise licence key required to self-host, no 7-container ClickHouse + Quickwit + RabbitMQ stack, and zero Signals token fees.",
        },
        {
          title: "4× longer free retention",
          body: `${freePlan.dataAccess} free history vs 7 days, and ${starterPlan.dataAccess} on ${starterBase}/mo Starter with built-in spend, latency and score alerts.`,
        },
        {
          title: "Drop-in Laminar OTLP migration",
          body: "Redirect Laminar SDK OTLP export straight to cetra and keep your trace structure with zero instrumentation rewrite.",
        },
      ],
      faqs: [
        {
          question: "How easy is it to switch from the Laminar Python SDK to cetra?",
          answerText:
            "Laminar's Python SDK exports standard OpenTelemetry. Pointing Laminar.initialize at your cetra URL with a cetra API key sends @observe chain spans, LLM spans, tool spans, session IDs, user IDs, tags, metadata, streamed completions and token counts directly to cetra, as shown in our Migrating from Laminar guide.",
        },
        {
          question: "Which features require an enterprise licence in self-hosted Laminar vs cetra?",
          answerText:
            "Laminar's Apache 2.0 repo gates Signals, failure clusters, email alerts and Slack alerts behind an enterprise licence key when self-hosted. cetra includes online LLM judges, programmatic checks, automatic error fingerprinting, topic clustering and Slack, email and signed webhook alerts in its free MIT core, reserving its commercial licence for SSO, project roles, audit logs and SCIM.",
        },
        {
          question: `Why does Laminar use ${lm.diskRatio} more disk and ${lm.idleRatio} more idle memory than cetra?`,
          answerText: `Laminar splits trace storage and search across ClickHouse, Quickwit, PostgreSQL, RabbitMQ and Valkey, reaching ${lm.diskThem} on disk for 1M spans and ${lm.idleThem} idle RAM. cetra writes compressed columnar files and compact trigram indexes in one process, keeping the same 1M spans in ${lm.diskCetra} and starting in ${lm.idleCetra} RAM.`,
        },
        {
          question: "Does Laminar have prompt management like cetra?",
          answerText:
            "Prompt management is not documented in Laminar's official docs index (which lists Playground and LLM Profiles pages rather than a versioned prompt registry). cetra ships versioned prompts with environment labels, SDK caching with fallbacks and a side-by-side prompt playground on every plan and in the MIT binary.",
        },
      ],
    },

    phoenix: {
      eyebrow: "Arize Phoenix alternative",
      metaTitle: "cetra vs Arize Phoenix: Phoenix alternative",
      metaDescription: `Compare cetra and Arize Phoenix: MIT core vs Elastic License 2.0, ${ph.ingestRatio} higher ingest, ${ph.searchCetra} vs timeout on 1M-span search, plus built-in SQL and alerts.`,
      tagline: `An MIT-licensed Rust engine with built-in online evals, alerting and SQL, delivering ${ph.ingestRatio} higher ingest and ${ph.searchCetra} 1M-span search where Phoenix timed out.`,
      hubSummary: `MIT core vs Elastic License 2.0: ${ph.ingestRatio} faster ingest, ${ph.searchCetra} vs >120 s timeout on 1M-span search, plus built-in SQL, alerts and online evals without Arize AX.`,
      ogTagline: `MIT vs Elastic 2.0, ${ph.ingestRatio} faster ingest, ${ph.searchCetra} 1M-span search vs timeout, plus SQL & alerts.`,
      measuredInBenchmarks: true,
      verdict: {
        headline: "True MIT open source built to scale past SQLite and B-trees",
        summary: `Arize Phoenix is quick to spin up for small experiments, but it runs a Python server over SQLite or PostgreSQL B-trees under the source-available Elastic License 2.0, and defers alerts and continuous online evals to a separate commercial product (Arize AX). Under 1M spans, Phoenix's full-text search timed out (${ph.searchThem}) and ${ph.lagRate}/s bursts hit ${formatCompactCount(ph.lagThemErrors)} errors. cetra speaks the exact same OpenInference and OpenTelemetry attributes in a compiled MIT Rust binary with ${ph.ingestRatio} higher ingest, ${ph.searchCetra} search, SQL and built-in alerts.`,
        wedges: [
          {
            label: "Scale & search at 1M spans",
            cetra: `${ph.ingestCetra} ingest, ${ph.searchCetra} phrase search, ${ph.concCetra} (4 users, 0 errors)`,
            them: `${ph.ingestThem} ingest, ${ph.searchThem} phrase search, ${ph.concThem} (${ph.concThemNote})`,
          },
          {
            label: "Licence & open-source scope",
            cetra:
              "MIT core including continuous online LLM judges, alerts, issue detection and SQL",
            them: "Elastic License 2.0 (not OSI open source); continuous online evals & alerts live in Arize AX",
          },
          {
            label: "Disk, RAM & restart",
            cetra: `${ph.diskCetra} disk (${ph.diskRatio} less), ${ph.idleCetra} idle RAM, ${ph.restoreCetra} restart`,
            them: `${ph.diskThem} disk, ${ph.idleThem} idle RAM, ${ph.restoreThem} restart`,
          },
        ],
      },
      architecture: {
        title: "Columnar Rust + trigram indexes vs Python + Postgres B-trees",
        summary:
          "Both cetra and Phoenix avoid heavy multi-database clusters (running 1 process vs 2 containers), but their storage engines behave very differently once traces hit production volume.",
        cetraPoints: [
          `Sustains ${ph.ingestCetra} (${ph.ingestRatio} higher than Phoenix's ${ph.ingestThem}) and holds ${ph.lagCetra} live visibility at ${ph.lagRate}/s with zero errors.`,
          `Answers 1M-span full-text phrase searches in ${ph.searchCetra} and serves 4 concurrent users at ${ph.concCetra} (${ph.concRatio} faster).`,
          `Stores 1M spans in ${ph.diskCetra} of compressed columnar files + trigram indexes and restarts in ${ph.restoreCetra}.`,
          "Includes SQL console (UI, API, MCP), continuous online LLM judges, error fingerprinting and Slack/email/webhook alerts in the MIT binary.",
        ],
        themPoints: [
          `Runs a Python server backed by SQLite by default or PostgreSQL 14+ in production (${ph.servicesThem} in its benchmarked setup).`,
          `Rejected incoming spans at ${ph.lagRate}/s (${ph.lagThem}) and timed out (${ph.searchThem}) on all 1M-span full-text search benchmarks.`,
          `Used ${ph.diskThem} on disk for 1M spans (${ph.diskRatio} more than cetra) and took ${ph.restoreThem} to restart.`,
          "Licensed under Elastic License 2.0; SQL, automatic alerting and continuous online monitoring are documented as Arize AX features rather than Phoenix core.",
        ],
        day2Ops:
          "Teams often adopt Phoenix with OpenInference for local prototyping, then hit a wall when full-text search stalls on Postgres or when they need alerting and continuous online evals, forcing a jump to Arize AX. Because cetra natively reads OpenInference attributes over OTLP HTTP and gRPC, you can keep your OpenInference instrumentation and scale to millions of spans in one MIT binary.",
      },
      cost: {
        title: "Transparent MIT & Cloud pricing vs separate Arize AX tiers",
        summary:
          "Phoenix Cloud offers a free account whose limits are not published in Arize docs, while paid hosted features move to Arize AX ($50/mo Pro for 50k spans). cetra uses one consistent product across MIT self-hosting and transparent Cloud tiers.",
        rows: [
          {
            tier: "Free Cloud",
            cetra: `${freePrice}/mo (${freeUnits} spans & scores, ${freePlan.dataAccess}, ${freePlan.seats})`,
            them: "Phoenix Cloud free (limits undocumented); Arize AX Free (25k spans, 1 GB, 15 days)",
            delta: "4× more spans & 2× longer history vs AX Free",
          },
          {
            tier: "Entry paid Cloud",
            cetra: `${starterBase}/mo Starter (${starterUnits} spans, ${starterPlan.dataAccess}, ${starterPlan.seats.toLowerCase()})`,
            them: "Arize AX Pro $50/mo (50k spans + 10 GB, 30-day retention; separate product)",
            delta: `${formatMoney(50 - starterBaseNum)}/mo cheaper, 4× spans & 4× history on cetra`,
          },
          {
            tier: "Self-hosted alerts & online evals",
            cetra: "$0 MIT binary (online LLM judges, alerts, SQL, issue detection included)",
            them: "$0 Elastic License 2.0 (monitors/alerts & continuous online evals in Arize AX)",
            delta: "OSI-approved MIT + built-in alerting on cetra",
          },
        ],
        footnote:
          "Phoenix Cloud's exact free-tier quotas are not published in Arize documentation; paid Cloud comparison uses Arize's documented Arize AX Free and Pro ($50/mo) tiers. Self-hosted Phoenix states it has no feature gates on its own features, while alerting and continuous online monitors live in Arize AX.",
      },
      switchReasons: [
        {
          title: `${ph.ingestRatio} faster ingest & real 1M-span search`,
          body: `${ph.ingestCetra} vs ${ph.ingestThem} sustained ingest, ${ph.searchCetra} phrase search where Phoenix timed out (${ph.searchThem}), and ${ph.diskRatio} less disk.`,
        },
        {
          title: "True MIT open source, not Elastic License 2.0",
          body: "Self-host online LLM judges, alerts, SQL and issue detection free in one MIT binary without upgrading to Arize AX.",
        },
        {
          title: "Built-in SQL, alerts & issue clustering",
          body: "Query traces with full SQL across UI, API and MCP and alert on spend, latency, errors or judge scores out of the box.",
        },
        {
          title: "Zero-rewrite OpenInference migration",
          body: "Keep your existing openinference-instrumentation-* packages and point OTEL_EXPORTER_OTLP_ENDPOINT at cetra.",
        },
      ],
      faqs: [
        {
          question: "Does cetra work with existing OpenInference instrumentation?",
          answerText:
            "Yes. cetra natively maps both OpenInference and OpenTelemetry GenAI semantic conventions over OTLP HTTP and gRPC, so applications already instrumented with OpenInference auto-instrumentors can point their OTLP exporter at cetra with no SDK rewrite.",
        },
        {
          question: "Why did Arize Phoenix time out on 1M-span full-text search?",
          answerText: `Phoenix stores spans in SQLite or PostgreSQL without an embedded inverted or trigram search index, so substring queries across 1M spans (~7.4 KiB each) timed out (${ph.searchThem}) and 4-user concurrency dropped to ${ph.concThem} (${ph.concThemNote}). cetra maintains embedded trigram indexes alongside its columnar trace files, answering the same phrase search in ${ph.searchCetra}.`,
        },
        {
          question: "What is the practical difference between MIT and Elastic License 2.0?",
          answerText:
            "MIT is an OSI-approved open-source licence allowing unrestricted use, modification and hosted offering. Elastic License 2.0 is source-available rather than OSI open source, restricting managed service offerings and derivative hosting rights. cetra keeps its core, storage engine, online evals, SQL and alerts under MIT.",
        },
        {
          question: "Can I get alerts and continuous online evaluations without Arize AX?",
          answerText:
            "In Arize's ecosystem, monitors, alerting and continuous online evaluations are documented under the separate commercial Arize AX platform. In cetra, online LLM judges (with sampling and spend caps), programmatic checks, error fingerprinting and Slack/email/webhook alerts ship inside the single MIT binary and on every Cloud tier including Free.",
        },
      ],
    },

    langsmith: {
      eyebrow: "LangSmith alternative",
      metaTitle: "cetra vs LangSmith: LangSmith alternative",
      metaDescription: `Compare cetra and LangSmith: free MIT self-hosting without Enterprise, ${starterBase}/mo unlimited seats vs $39/seat/mo Plus, built-in SQL console, and OTLP gRPC.`,
      tagline: `Open-source MIT self-hosting without an Enterprise contract, unlimited team seats from ${starterBase}/month instead of $39/seat, full SQL over traces, and OTLP over HTTP and gRPC.`,
      hubSummary: `MIT open source vs proprietary Enterprise-only self-hosting: unlimited seats from ${starterBase}/mo vs $39/seat/mo, full SQL console, and OTLP gRPC + HTTP.`,
      ogTagline: `Free MIT self-hosting, unlimited seats from ${starterBase}/mo vs $39/seat, full SQL, and OTLP gRPC.`,
      measuredInBenchmarks: false,
      verdict: {
        headline: "Escape proprietary lock-in and $39/seat pricing with one MIT binary",
        summary:
          "LangSmith is tightly paired with LangChain and LangGraph, but its backend is closed source, self-hosting requires an Enterprise plan with Kubernetes and five backing stores, and Cloud Plus charges $39 per seat every month before overages. cetra gives LangChain, LangGraph and framework-agnostic teams free MIT self-hosting in one binary, unlimited seats on every paid Cloud tier, OTLP HTTP + gRPC ingestion and a full SQL console.",
        wedges: [
          {
            label: "Self-hosting & licence",
            cetra: "Free MIT single binary; runs anywhere with 1 process and 1 folder",
            them: "Proprietary; self-hosting is an Enterprise add-on needing Kubernetes/Helm & 5 stores",
          },
          {
            label: "Team seat pricing",
            cetra: `${starterBase}/mo Starter (${starterPlan.seats.toLowerCase()}, ${starterUnits} units, ${starterPlan.dataAccess})`,
            them: "$39/seat/month Plus (10k base traces/mo, then pay-as-you-go)",
          },
          {
            label: "OpenTelemetry & SQL",
            cetra: "OTLP HTTP + gRPC; SQL console in UI, REST API and MCP",
            them: "OTLP HTTP only (no gRPC documented); trace filter query syntax, no SQL",
          },
        ],
      },
      architecture: {
        title: "One MIT binary vs a proprietary Enterprise Kubernetes stack",
        summary:
          "LangSmith gives Cloud users zero infra to manage, but self-hosting forces an Enterprise contract and a five-store Kubernetes deployment. cetra runs identically on your laptop, a single VM or Cloud.",
        cetraPoints: [
          "MIT-licensed Rust binary with embedded columnar storage, UI, SQL console, MCP server, online judges and alerts in one executable.",
          "Ingests OpenTelemetry over both HTTP/protobuf and gRPC, mapping GenAI, OpenInference, OpenLLMetry and LangChain spans cleanly.",
          "Instant error fingerprinting and topic clustering on your own LLM connection, plus built-in Slack, email and signed webhook alerts.",
          "Zero vendor lock-in: standard OTLP instrumentation and local or S3 columnar storage you own (with Parquet SQL export).",
        ],
        themPoints: [
          "Closed-source platform; self-hosting requires an Enterprise plan, a licence key and Kubernetes/Helm.",
          "Self-hosted stack spans app services, ClickHouse (or SmithDB), PostgreSQL, Redis/Valkey and blob storage.",
          "OTLP endpoint accepts HTTP only (no gRPC documented); trace search uses a custom filter syntax rather than SQL.",
          "Built-in email alerts are not native (docs describe email via a webhook recipe); Insights clustering starts on Plus and up.",
        ],
        day2Ops:
          "With LangSmith, moving from SaaS to your own VPC means negotiating an Enterprise contract and operating ClickHouse, PostgreSQL, Redis and blob storage on Kubernetes. With cetra, the exact same binary you test locally deploys to production in minutes with no licence key required for core observability, evals or alerts.",
      },
      cost: {
        title: "Unlimited team seats vs $39/seat/month Plus tax",
        summary: `LangSmith bills $39 per seat every month on Plus before trace overages, and locks self-hosting behind Enterprise. cetra gives unlimited seats on Starter (${starterBase}/mo) and Pro (${proBase}/mo).`,
        rows: [
          {
            tier: "Free Cloud",
            cetra: `${freePrice}/mo (${freeUnits} units/mo, ${freePlan.dataAccess} history, ${freePlan.seats})`,
            them: "$0/mo Developer (5k base traces/mo, 14-day retention, 1 seat)",
            delta: "20× more units & 2× longer history on cetra",
          },
          {
            tier: "5-seat team",
            cetra: `${starterBase}/mo Starter (${starterPlan.seats.toLowerCase()}, ${starterUnits} units, ${starterPlan.dataAccess})`,
            them: "$195/mo Plus seat fees alone (5 × $39) before trace overages",
            delta: `${formatMoney(195 - starterBaseNum)}/mo less before trace usage on cetra`,
          },
          {
            tier: "10-seat team",
            cetra: `${proBase}/mo Pro (${proPlan.seats.toLowerCase()}, ${proUnits} units, ${proPlan.dataAccess}) · or ${starterBase}/mo Starter`,
            them: "$390/mo Plus seat fees alone (10 × $39) before trace overages",
            delta: `Up to ${formatMoney(390 - starterBaseNum)}/mo less in seat fees on cetra`,
          },
          {
            tier: "Self-hosted",
            cetra: "$0 MIT binary (1 process, zero seat limits)",
            them: "Proprietary Enterprise plan + licence key required",
            delta: "Free MIT vs Enterprise contract",
          },
        ],
        footnote: `LangSmith Plus charges $39/seat/month with 10k base traces/month included and pay-as-you-go trace overages (base retention 14 days, extended 180 days); Enterprise self-hosting is custom-quoted. cetra Starter (${starterBase}/mo, ${starterUnits} units, ${starterPlan.dataAccess}) and Pro (${proBase}/mo, ${proUnits} units, ${proPlan.dataAccess}) both include unlimited seats and ${overageRate} extra units.`,
      },
      switchReasons: [
        {
          title: "Zero per-seat tax",
          body: `Pay ${starterBase}/mo flat for unlimited seats on cetra Starter instead of $39/seat/mo ($195–$390/mo in seat fees alone for 5–10 engineers).`,
        },
        {
          title: "Free MIT single-binary self-hosting",
          body: "Run everything on your own server for $0 without an Enterprise contract, licence key, or 5-store Kubernetes cluster.",
        },
        {
          title: "20× larger free tier & full SQL",
          body: `${freeUnits} free spans/mo (30-day history) vs 5k traces (14 days), plus full SQL analytics in UI, API and MCP.`,
        },
        {
          title: "Zero vendor SDK lock-in",
          body: "Standard OTLP HTTP & gRPC ingestion plus first-class LangChain/LangGraph instrumentation so you stay portable across frameworks.",
        },
      ],
      faqs: [
        {
          question: "Can I trace LangChain and LangGraph apps in cetra without LangSmith?",
          answerText:
            "Yes. Send OpenTelemetry traces from your LangChain or LangGraph application using OpenLLMetry, OpenInference or standard OTel instrumentation over HTTP or gRPC. cetra renders nested chains, tool calls, LLM generations, token counts, costs and streaming latency without proprietary SDK lock-in.",
        },
        {
          question: "How does cetra pricing compare for a growing engineering team?",
          answerText: `LangSmith Plus charges $39 per seat per month, so a 10-engineer team pays $390/month in seat fees alone before counting trace overages. cetra Starter costs ${starterBase}/month and cetra Pro costs ${proBase}/month with unlimited seats included, so adding engineers, PMs or reviewers never increases your bill.`,
        },
        {
          question: "Can I self-host LangSmith for free like cetra?",
          answerText:
            "No. LangSmith is proprietary software and restricts self-hosting to paid Enterprise customers with a licence key running Kubernetes/Helm across ClickHouse, PostgreSQL, Redis and blob storage. cetra's core binary is MIT-licensed and free to self-host on any server or container.",
        },
        {
          question: "Does cetra support SQL queries that LangSmith's filter syntax cannot express?",
          answerText:
            "Yes. While LangSmith documents a custom trace filter language and API export, cetra includes a native SQL engine accessible from the UI SQL console, the HTTP API and the built-in MCP server, letting you run aggregations, percentiles, group-bys and custom joins across traces, spans and scores.",
        },
      ],
    },

    braintrust: {
      eyebrow: "Braintrust alternative",
      metaTitle: "cetra vs Braintrust: Braintrust alternative",
      metaDescription: `Compare cetra and Braintrust: truly self-hosted MIT binary vs vendor-hosted control plane, ${starterBase}/mo Starter vs $249/mo Pro (${formatRatio(braintrustProBase / starterBaseNum)} lower entry), and OTLP gRPC.`,
      tagline: `Truly self-hostable MIT single binary with no vendor-hosted control plane, an ${formatRatio(braintrustProBase / starterBaseNum)} lower Cloud entry tier (${starterBase}/mo vs $249/mo), and native OTLP over HTTP and gRPC.`,
      hubSummary: `MIT full self-hosting vs proprietary hybrid control plane: ${starterBase}/mo Starter vs $249/mo Pro (${formatRatio(braintrustProBase / starterBaseNum)} lower entry), plus OTLP gRPC and instant error fingerprinting.`,
      ogTagline: `MIT full self-hosting vs vendor control plane, ${starterBase}/mo vs $249/mo Pro, and OTLP gRPC.`,
      measuredInBenchmarks: false,
      verdict: {
        headline: `Full MIT self-hosting and an ${formatRatio(braintrustProBase / starterBaseNum)} lower Cloud entry price`,
        summary: `Braintrust combines evals, SQL (BTQL) and an AI assistant, but its platform is closed source, starts paid Cloud at $249/month, and keeps the UI, auth and metadata control plane hosted by Braintrust even when you run a self-hosted data plane. cetra gives you the complete platform (UI, storage, auth, SQL, online judges and alerts) in one $0 MIT binary, and starts Cloud at ${starterBase}/month.`,
        wedges: [
          {
            label: "Self-hosting sovereignty",
            cetra: "100% self-hosted MIT binary: UI, auth, storage, SQL & evals all on your host",
            them: "Proprietary platform; self-hosted/BYOC data plane still relies on Braintrust-hosted control plane",
          },
          {
            label: "Entry Cloud tier",
            cetra: `${starterBase}/mo Starter (${starterUnits} units, ${starterPlan.dataAccess} history, ${starterPlan.seats.toLowerCase()})`,
            them: "$249/mo Pro (5 GB data, 50k scores, 30-day retention, then $3/GB & $1.50/1k scores)",
          },
          {
            label: "OTLP & error clustering",
            cetra:
              "OTLP HTTP + gRPC; instant error fingerprinting + topic clustering on your LLM key",
            them: "OTLP HTTP only (gRPC not mentioned); daily Topics clustering calling Braintrust-hosted models",
          },
        ],
      },
      architecture: {
        title: "Complete self-hosted binary vs hybrid proprietary control plane",
        summary:
          "Braintrust's self-hosting documentation keeps the control plane (UI, auth, metadata) on Braintrust servers while running API, PostgreSQL, Redis, object storage and Brainstore in your environment. cetra ships the entire control and data plane in one open-source binary.",
        cetraPoints: [
          "Zero external control plane: UI, API, SQLite metadata, columnar storage and evaluator engine run completely inside your network.",
          "MIT-licensed core with no source-code opacity; commercial licence applies only to enterprise SSO, project roles, audit logs and SCIM.",
          "Full SQL parity across the UI console, API and MCP, paired with OTLP over both HTTP/protobuf and gRPC.",
          "Instant error fingerprinting groups failures immediately as traces arrive, with optional topic clustering using your own model connection.",
        ],
        themPoints: [
          "Platform source is proprietary; only data-plane Terraform/Helm repos, SDKs and proxy are open source.",
          "Even self-hosted data planes (API, PostgreSQL, Redis, object storage, Brainstore) connect to Braintrust's hosted control plane; BYOC requires Enterprise.",
          "OTLP endpoint (/otel/v1/traces) documents HTTP only without gRPC.",
          "Topics classification regenerates daily and BYOC calls Braintrust-hosted models.",
        ],
        day2Ops:
          "If compliance requires zero trace metadata or auth dependencies leaving your VPC, Braintrust's hybrid control plane leaves a hosted link in place and pushes you toward Enterprise BYOC. cetra runs completely air-gapped or inside a single private subnet with one binary and optional S3.",
      },
      cost: {
        title: `${starterBase}/month Starter vs Braintrust's $249/month Pro cliff`,
        summary: `Braintrust jumps straight from a 14-day free Starter tier to $249/month Pro. cetra Starter starts at ${starterBase}/month with ${starterPlan.dataAccess} of history and scales predictably at ${overageRate} units.`,
        basisNote:
          "GB-to-span comparison uses our OpenAssistant oasst2 benchmark corpus payload (~7.4 KiB per span, so 1M spans ≈ 7.4 GB).",
        rows: [
          {
            tier: "Free tier",
            cetra: `${freePrice}/mo (${freeUnits} spans & scores, ${freePlan.dataAccess}, ${freePlan.seats})`,
            them: "$0/mo Starter (1 GB data, 10k scores, 14-day retention, unlimited users)",
            delta: "2× longer retention on cetra (30d vs 14d)",
          },
          {
            tier: "Entry paid Cloud",
            cetra: `${starterBase}/mo Starter (${starterUnits} spans & scores, ${starterPlan.dataAccess})`,
            them: "$249/mo Pro (5 GB data, 50k scores, 30-day retention)",
            delta: `${formatRatio(braintrustProBase / starterBaseNum)} lower entry price (${formatMoney(braintrustProBase - starterBaseNum)}/mo saved) & 4× history`,
          },
          {
            tier: "1M spans + 50k scores",
            cetra: `${starter105M}/mo Starter (${starterBase} + ${formatMoney(starter105MNum - starterBaseNum)} overage for 1,050,000 units)`,
            them: `~${braintrust1M50k}/mo Pro ($249 base + ~$7 for extra 2.4 GB at 7.4 GB total)`,
            delta: `${formatMoney(Math.floor(braintrust1M50kNum) - starter105MNum)}/mo (${formatRatio(Math.floor(braintrust1M50kNum) / starter105MNum)}) less on cetra`,
          },
          {
            tier: "Self-hosted",
            cetra: "$0 full MIT control + data plane (1 binary)",
            them: "Hybrid proprietary control plane; BYOC requires Enterprise",
            delta: "Full sovereignty & $0 cost on cetra",
          },
        ],
        footnote: `Braintrust Pro includes 5 GB data and 50k scores for $249/mo, then $3/GB and $1.50 per 1k scores. At 1M spans (~7.4 GB using our 7.4 KiB/span corpus) plus 50k scores, cetra Starter is ${starter105M}/mo vs ~${braintrust1M50k}/mo on Braintrust Pro.`,
      },
      switchReasons: [
        {
          title: "Truly self-hosted: control plane & data plane",
          body: "Run UI, auth, metadata, columnar storage and evals inside your own VPC in one $0 MIT binary with zero hosted vendor dependency.",
        },
        {
          title: `${formatRatio(braintrustProBase / starterBaseNum)} lower Cloud entry price`,
          body: `Start at ${starterBase}/mo Starter (${starterPlan.dataAccess} history) instead of jumping straight to $249/mo Pro (30-day retention), saving ${formatMoney(Math.floor(braintrust1M50kNum) - starter105MNum)}/mo at 1M spans + 50k scores.`,
        },
        {
          title: "Native OTLP HTTP & gRPC + SQL + MCP",
          body: "Full SQL console, API and MCP plus OTLP gRPC and instant zero-LLM error fingerprinting in one binary.",
        },
        {
          title: "Fast OTLP or SDK switch",
          body: 'Repoint Braintrust OTLP spans directly to cetra or swap wrap_openai for cetra.init(instrument=["openai"]).',
        },
      ],
      faqs: [
        {
          question: "Does self-hosted Braintrust keep everything inside my infrastructure?",
          answerText:
            "Not completely. Braintrust's self-hosting architecture keeps the control plane (UI, authentication and metadata) hosted by Braintrust while your VPC runs the data plane (API, PostgreSQL, Redis, object storage and Brainstore), and BYOC requires an Enterprise plan. cetra runs the entire control and data plane in one MIT binary on your host.",
        },
        {
          question: `Why is cetra Cloud ${starterBase}/month when Braintrust Pro starts at $249/month?`,
          answerText: `Braintrust targets larger organizations with a $249/month entry tier after its 14-day free tier. cetra Cloud uses a usage-aligned ladder: ${freePrice} Free (${freeUnits} units, ${freePlan.dataAccess}), ${starterBase}/month Starter (${starterUnits} units, ${starterPlan.dataAccess}, unlimited seats), and ${proBase}/month Pro (${proUnits} units, ${proPlan.dataAccess}). Smaller and mid-sized teams do not overpay for capacity they do not use.`,
        },
        {
          question: "Do both platforms offer SQL over traces?",
          answerText:
            "Yes. Braintrust offers BTQL/SQL in the UI, API and CLI, and cetra provides standard SQL in its UI console, HTTP API and MCP server without requiring a separate Brainstore cluster.",
        },
        {
          question: "How does OpenTelemetry support compare?",
          answerText:
            "cetra is built natively on OpenTelemetry and accepts OTLP over both HTTP/protobuf and gRPC, mapping OpenTelemetry GenAI and OpenInference conventions. Braintrust documents OTLP ingestion over HTTP only without mentioning gRPC.",
        },
      ],
    },

    helicone: {
      eyebrow: "Helicone alternative",
      metaTitle: "cetra vs Helicone: Helicone alternative",
      metaDescription:
        "Compare cetra and Helicone: out-of-band OTLP HTTP/gRPC vs inline proxy, built-in online LLM judges and experiments, and 1 binary vs 8 services incl. Kafka.",
      tagline:
        "Standard OpenTelemetry without an inline proxy in your critical path, plus built-in online LLM judges, datasets, experiments and 1 binary instead of 8 services.",
      hubSummary:
        "Out-of-band OTLP + built-in online evals/experiments vs proxy-first logging (no eval runner): 1 Rust binary vs 8 services incl. Kafka and ClickHouse.",
      ogTagline:
        "Out-of-band OTLP, built-in online evals & experiments, and 1 binary vs 8 services.",
      measuredInBenchmarks: true,
      verdict: {
        headline: "Full observability and evaluations without a proxy bottleneck",
        summary: `Helicone started as an LLM proxy gateway, and it shows in its architecture: on the same machine it sustained ${hc.ingestThem} vs cetra's ${hc.ingestCetra} (${hc.ingestRatio} faster, with ${hc.lagThem} and ${formatCompactCount(hc.lagThemErrors)} errors at ${hc.lagRate}/s), uses ${hc.idleThem} idle RAM vs cetra's ${hc.idleCetra} (${hc.coldStartThem} vs ${hc.coldStartCetra} startup), does not run evaluations, and splits self-hosting across 7 containers. cetra takes out-of-band OpenTelemetry over HTTP and gRPC into one binary with built-in online LLM judges, experiments, prompts and issue detection.`,
        wedges: [
          {
            label: "Instrumentation & critical path",
            cetra: "Out-of-band OTLP HTTP + gRPC; zero proxy latency or outage risk on LLM calls",
            them: "Inline AI Gateway proxy or async OpenLLMetry SDK; no direct OTLP endpoint documented",
          },
          {
            label: "Evaluations & experiments",
            cetra:
              "Built-in online LLM judges, programmatic checks, versioned datasets & experiments",
            them: "Does not run evaluations (scores via API only); Experiments deprecated Sept 2025",
          },
          {
            label: "Self-hosted stack",
            cetra: "1 MIT binary and 1 data folder; all features included",
            them: "8 services incl. Kafka, ClickHouse, MinIO, Redis & Worker proxies (Helm Enterprise-only)",
          },
        ],
      },
      architecture: {
        title: "1 out-of-band Rust binary vs an 8-service Kafka proxy stack",
        summary:
          "Routing production LLM traffic through a gateway couples uptime to your observability stack. cetra decouples ingestion over standard OTLP and eliminates Kafka, ClickHouse, Redis and MinIO when self-hosting.",
        cetraPoints: [
          "Native OTLP/HTTP and OTLP/gRPC receiver captures full multi-step agent traces (tools, retrieval, sub-agents), not just single proxy hops.",
          "Built-in evaluator runner executes LLM judges and checks continuously on live traces with sampling and spend caps.",
          "Versioned datasets, SDK experiments, prompt management, annotation queues, error fingerprinting and topic clustering all run in the same single binary.",
          "Open-source MIT core includes Helm and Docker deployments without gating Helm behind Enterprise.",
        ],
        themPoints: [
          "Full Compose stack runs 8 services: Web, Jawn API, Postgres, ClickHouse, MinIO, Redis, Kafka and Cloudflare Worker proxies.",
          "Docs note the all-in-one self-host image excludes LLM proxying and an email service, and production Helm charts require Enterprise.",
          "HQL SQL access is restricted to selected workspaces; MCP server lists only 2 read-only query tools.",
          "Does not run evaluators; Experiments feature was deprecated and scheduled for removal Sept 1, 2025.",
        ],
        day2Ops:
          "Maintaining Kafka, ClickHouse, Redis, MinIO, PostgreSQL and Cloudflare Worker proxies just to log model requests creates real operational drag, and Helicone's own all-in-one image drops proxying altogether. cetra removes the proxy from your request path and replaces eight moving parts with one binary.",
      },
      cost: {
        title: `${starterBase}/month Starter with evals included vs $79/month proxy logging`,
        summary: `cetra Cloud starts at ${starterBase}/month (compared to Helicone's $79/month Pro tier) and gives you 10× more free monthly volume with 4× longer free retention, plus built-in online evaluations.`,
        rows: [
          {
            tier: "Free Cloud",
            cetra: `${freePrice}/mo (${freeUnits} spans & scores, ${freePlan.dataAccess}, ${freePlan.seats})`,
            them: "$0/mo Hobby (10k requests, 1 GB, 7-day retention, 1 seat)",
            delta: "10× higher unit limit & 4× longer history on cetra",
          },
          {
            tier: "Entry paid Cloud",
            cetra: `${starterBase}/mo Starter (${starterUnits} units, ${starterPlan.dataAccess}, ${starterPlan.seats.toLowerCase()})`,
            them: "$79/mo Pro plus usage-based pricing",
            delta: `${formatMoney(79 - starterBaseNum)}/mo lower base price on cetra`,
          },
          {
            tier: "Online evals & experiments",
            cetra: "Included on every Cloud tier & MIT core",
            them: "No built-in eval runner; Experiments deprecated",
            delta: "Complete eval loop vs API-only score storage",
          },
          {
            tier: "Self-hosted",
            cetra: "$0 MIT binary + public Docker & Helm charts",
            them: "Apache-2.0 across 8 services; production Helm Enterprise-only",
            delta: "7 fewer services & public Helm on cetra",
          },
        ],
        footnote: `Helicone Pro is priced at $79/mo plus usage-based charges (7-day trial). cetra Starter is ${starterBase}/mo including ${starterUnits} units and ${starterPlan.dataAccess} of history, with extra units at ${overageRate}.`,
      },
      switchReasons: [
        {
          title: "Zero proxy in your LLM request path",
          body: "Send spans asynchronously over OpenTelemetry or SDK hooks so model calls go straight to OpenAI or Anthropic with no proxy hop.",
        },
        {
          title: "Built-in online evaluation & experiments",
          body: "Run budgeted LLM judges, deterministic checks, annotation queues and dataset experiments instead of API-only score logging.",
        },
        {
          title: "1 binary instead of 8 services",
          body: `Self-host with zero Kafka, ClickHouse, Postgres or Enterprise-gated Helm charts, and start Cloud at ${starterBase}/mo vs $79/mo Pro.`,
        },
        {
          title: "Full SQL & 10× larger free tier",
          body: `${freeUnits} free spans/mo (${freePlan.dataAccess}) vs 10k requests (7 days), with full SQL across UI, API and MCP.`,
        },
      ],
      faqs: [
        {
          question: "How do I trace LLM and agent apps without routing through an inline proxy?",
          answerText:
            "With cetra, your application keeps calling OpenAI, Anthropic or Bedrock directly and exports OpenTelemetry spans asynchronously over HTTP or gRPC. You capture nested agent workflows, tool calls and RAG retrieval without adding a network hop or single point of failure to inference.",
        },
        {
          question: "Can cetra run evaluations and experiments that Helicone leaves out?",
          answerText:
            "Yes. Helicone documents that it does not run evaluations (scores must be computed externally and posted to the API) and deprecated its Experiments feature in September 2025. cetra includes online LLM-as-a-judge rules, deterministic checks, versioned datasets and SDK-driven experiments on every plan and in the MIT binary.",
        },
        {
          question: "How can I move off Helicone's proxy or @helicone/async?",
          answerText:
            "If you use @helicone/async (which is built on OpenLLMetry), you can redirect its OpenTelemetry HTTP exporter straight to cetra's /v1/traces endpoint. If you route through Helicone's gateway URL, revert your provider base URL and add a standard OpenTelemetry or cetra SDK instrumentor.",
        },
        {
          question: "When does keeping an AI gateway like Helicone still make sense?",
          answerText:
            "If your primary requirement is a single OpenAI-compatible proxy endpoint with provider fallbacks across 100+ model hosts and virtual gateway keys, Helicone provides that gateway layer whereas cetra intentionally focuses on observability and evaluation without an inline proxy.",
        },
      ],
    },

    opik: {
      eyebrow: "Opik alternative",
      metaTitle: "cetra vs Opik: Opik alternative",
      metaDescription:
        "Compare cetra and Opik: 1 Rust binary vs 8 services incl. ZooKeeper and MySQL, built-in self-hosted users and RBAC, full SQL console, and OTLP gRPC.",
      tagline:
        "One static Rust binary with built-in users and RBAC when self-hosted, full UI/API/MCP SQL, and OTLP gRPC, replacing Opik's 8-container Java, Python, ClickHouse and ZooKeeper stack.",
      hubSummary:
        "1 Rust binary with self-hosted users/RBAC vs 8 services (Java, Python, ClickHouse, MySQL, ZooKeeper) with no self-hosted user management; full SQL vs OQL.",
      ogTagline:
        "1 binary with self-hosted users & RBAC vs 8 containers (Java, ClickHouse, ZooKeeper), plus SQL.",
      measuredInBenchmarks: true,
      verdict: {
        headline: "One binary with real self-hosted auth instead of eight services",
        summary: `Opik packs Apache-2.0 evaluation and agent optimization features, but self-hosting it means running eight services with zero user management. On the same hardware cetra sustained ${op.ingestCetra} vs Opik's ${op.ingestThem} (${op.ingestRatio} faster; Opik rejected ${formatCompactCount(op.lagThemErrors)} spans at ${op.lagRate}/s), stored 1M spans in ${op.diskCetra} vs ${op.diskThem} (${op.diskRatio} less disk), searched 1M spans ${op.searchRatio} faster (${op.searchCetra} vs ${op.searchThem}), and used ${op.idleCetra} vs ${op.idleThem} idle RAM (${op.restoreCetra} vs ${op.restoreThem} restart).`,
        wedges: [
          {
            label: "Self-hosted stack",
            cetra: "1 static Rust binary + 1 data folder",
            them: "8 services: Java backend, Python backend, Frontend, ClickHouse, MySQL, Redis, MinIO, ZooKeeper",
          },
          {
            label: "Self-hosted access control",
            cetra:
              "Built-in user management, orgs, projects, API keys & instance-level OIDC in MIT core",
            them: "Opik docs explicitly state self-hosted has no user management features",
          },
          {
            label: "Querying & OpenTelemetry",
            cetra: "Full SQL in UI, API and MCP; OTLP HTTP + gRPC",
            them: "OQL filter syntax only (no SQL documented); OTLP HTTP only (gRPC unsupported)",
          },
        ],
      },
      architecture: {
        title: "1 Rust binary vs Java + Python + ClickHouse + MySQL + ZooKeeper",
        summary:
          "Opik mixes Java and Python application backends with four stateful infrastructure systems. cetra eliminates every external coordinator and database while adding multi-user access control to self-hosted deployments.",
        cetraPoints: [
          "Single static Rust executable handles ingestion, query execution, UI, MCP, online evals and alerting.",
          "Self-hosted deployments include built-in user accounts, instance-level OIDC login and project separation in the MIT core (with SAML, project-level roles, audit logs and SCIM via the commercial licence).",
          "Full SQL analytics across UI, API and MCP, plus OTLP over both HTTP and gRPC.",
          "Automatic error fingerprinting and topic clustering documented and built in.",
        ],
        themPoints: [
          "Polyglot 8-container architecture combining Java backend, Python backend, Frontend, ClickHouse, MySQL, Redis, MinIO and ZooKeeper.",
          "Self-hosted overview states there are no user management features when running Opik yourself.",
          "OTLP endpoint (/api/v1/private/otel) supports HTTP only (gRPC unsupported); queries use OQL filter syntax rather than SQL.",
          "Gateway is marked beta for dev/test only; automatic issue detection is not documented in Opik's docs.",
        ],
        day2Ops:
          "Coordinating ZooKeeper, ClickHouse, MySQL, Redis and MinIO alongside both a Java and Python runtime creates a heavy maintenance burden for any team, and lacking self-hosted user accounts leaves internal deployments without access boundaries. cetra runs in one process with real user management from day one.",
      },
      cost: {
        title: "Transparent unit pricing: honest where Opik starts lower, cheaper at scale",
        summary: `Opik Pro starts lower at $19/month for 100k spans (${opik200k} at 200k), while cetra gives 4× more free monthly spans and beats Opik's list overage rate (${overageRate} vs $5 per 100k) from 1M spans upward.`,
        rows: [
          {
            tier: "Free Cloud",
            cetra: `${freePrice}/mo (${freeUnits} spans & scores, ${freePlan.dataAccess}, ${freePlan.seats})`,
            them: "$0/mo Free Cloud (25k spans, 60-day retention, 10 members)",
            delta: "4× more spans on cetra; 2× retention on Opik",
          },
          {
            tier: "200k spans / mo",
            cetra: `${starterBase}/mo Starter (${starterUnits} incl., ${starterPlan.dataAccess} history)`,
            them: `${opik200k}/mo Pro ($19 base + $5 for 100k extra)`,
            delta: `${formatMoney(starterBaseNum - opik200kNum)}/mo lower on Opik at 200k spans`,
          },
          {
            tier: "1M spans / mo",
            cetra: `${starter1M}/mo Starter (${starterBase} + ${formatMoney(starter1MNum - starterBaseNum)} overage)`,
            them: `${opik1M}/mo Pro ($19 + $45 overage at $5/100k)`,
            delta: `${formatMoney(opik1MNum - starter1MNum)}/mo lower on cetra from 1M upward`,
          },
          {
            tier: "5M spans / mo",
            cetra: `${starter5M}/mo Starter (${starterBase} + ${formatMoney(starter5MNum - starterBaseNum)} overage)`,
            them: `${opik5M}/mo Pro ($19 + $245 overage at $5/100k)`,
            delta: `${formatMoney(opik5MNum - starter5MNum)}/mo less on cetra Starter`,
          },
          {
            tier: "Self-hosted",
            cetra: "$0 MIT binary with built-in users & orgs (1 process)",
            them: "$0 Apache-2.0 across 8 services with no user management",
            delta: "Multi-user auth + 7 fewer services on cetra",
          },
        ],
        footnote: `Opik Pro charges $19/mo for 100k spans and $5 per 100k extra; cetra Starter is ${starterBase}/mo for ${starterUnits} units and ${overageRate} extra (cetra Pro is ${pro5M}/mo at 5M for ${proPlan.dataAccess} history).`,
      },
      switchReasons: [
        {
          title: "Real self-hosted auth in one binary",
          body: "Built-in user accounts, orgs, projects, API keys and instance-level OIDC out of the box; Opik's 8-service self-host has no user management.",
        },
        {
          title: "1 executable vs 8 services",
          body: "Skip managing Java, Python, ClickHouse, MySQL, Redis, MinIO and ZooKeeper just to inspect LLM traces.",
        },
        {
          title: "Full SQL & OTLP gRPC",
          body: "Query spans, traces and scores with standard SQL in UI, API and MCP (instead of OQL filters) and ingest over OTLP HTTP or gRPC.",
        },
        {
          title: "Lower bills at scale & 4× free tier",
          body: `${freeUnits} free spans/mo vs 25k, and ${formatMoney(opik5MNum - starter5MNum)}/mo less at 5M spans/mo on cetra Starter.`,
        },
      ],
      faqs: [
        {
          question: "Why does cetra eliminate ZooKeeper, MySQL, ClickHouse and Java?",
          answerText:
            "Opik evolved on a JVM backend paired with ClickHouse, MySQL, Redis, MinIO, ZooKeeper and a separate Python service. cetra was built from scratch in Rust around an embedded WAL, memtable and columnar storage engine, so all ingestion, indexing, SQL and UI work run inside one binary.",
        },
        {
          question: "How does self-hosted user management differ between Opik and cetra?",
          answerText:
            "Opik's documentation states that its self-hosted deployment has no user management features. cetra includes user accounts, API keys, organizations, projects and OpenID Connect sign-in in its free MIT binary, and adds SAML 2.0, project-level roles, audit logs and SCIM with a commercial licence.",
        },
        {
          question: "What can cetra's SQL console do that Opik's OQL cannot?",
          answerText:
            "Opik documents OQL as a SQL-like filter syntax for SDK search methods rather than an analytical query engine. cetra provides full SQL in the UI console, HTTP API and MCP server for aggregations, percentile latency breakdowns, cost group-bys and joined score queries.",
        },
        {
          question: "Does cetra support OTLP over gRPC unlike Opik?",
          answerText:
            "Yes. Opik's OpenTelemetry endpoint supports OTLP over HTTP only (gRPC is unsupported). cetra accepts both OTLP/HTTP and OTLP/gRPC out of the box.",
        },
      ],
    },

    langwatch: {
      eyebrow: "LangWatch alternative",
      metaTitle: "cetra vs LangWatch: LangWatch alternative",
      metaDescription: `Compare cetra and LangWatch: unlimited seats from ${starterBase}/mo vs €29/core-seat/mo Growth, 1 binary vs 8 services, OTLP gRPC, and instant error fingerprinting.`,
      tagline: `Unlimited Cloud seats from ${starterBase}/month instead of €29 per core-seat, 1 Rust binary instead of 8 services, native OTLP gRPC, and instant error fingerprinting.`,
      hubSummary: `Unlimited seats from ${starterBase}/mo vs €29/core-seat/mo: 1 Rust binary vs 8 services (ClickHouse, Postgres, Redis, NLP, LangEvals), plus OTLP gRPC and UI SQL console.`,
      ogTagline: `Unlimited seats from ${starterBase}/mo vs €29/seat, 1 binary vs 8 services, and OTLP gRPC.`,
      measuredInBenchmarks: true,
      verdict: {
        headline: "Unlimited team seats and one binary instead of €29/seat and seven services",
        summary: `LangWatch combines tracing, evaluations, agent scenario simulations and an AI gateway, but Growth pricing bills €29 per core-seat every month, OTLP is HTTP-only, and self-hosting coordinates seven containers. On the same machine cetra sustained ${lw.ingestCetra} vs LangWatch's ${lw.ingestThem} (${lw.ingestRatio} faster; LangWatch hit the > 30m drain cap at ${lw.lagRate}/s), used ${lw.idleCetra} vs ${lw.idleThem} idle RAM, and started in ${lw.coldStartCetra} vs ${lw.coldStartThem}.`,
        wedges: [
          {
            label: "Cloud team pricing",
            cetra: `${starterBase}/mo Starter (${starterPlan.seats.toLowerCase()}, ${starterUnits} units, ${starterPlan.dataAccess})`,
            them: "€29/core-seat/month Growth (200k events incl., then €5/100k, 30-day retention)",
          },
          {
            label: "Self-hosted architecture",
            cetra: "1 Rust binary + optional S3 (MIT core)",
            them: "8 services: App, Workers, NLP, LangEvals, ClickHouse, Postgres, Redis, Object storage",
          },
          {
            label: "OTLP, SQL & issue grouping",
            cetra:
              "OTLP HTTP + gRPC; SQL in UI, API & MCP; instant error fingerprints + topic clusters",
            them: "OTLP HTTP only; LangWatchQL SQL via CLI/API/MCP (no UI editor documented); daily topic clustering",
          },
        ],
      },
      architecture: {
        title: "1 Rust binary vs 8 services across ClickHouse, NLP and LangEvals",
        summary:
          "Both platforms keep SSO, RBAC, SCIM and audit logs as commercial self-hosted features, but cetra compresses LangWatch's eight-container polyglot topology into a single executable.",
        cetraPoints: [
          "Single binary with embedded columnar storage replaces ClickHouse, PostgreSQL, Redis and separate NLP/eval worker services.",
          "Ingests standard OpenTelemetry over both HTTP/protobuf and gRPC.",
          "Includes a built-in SQL console right in the web UI alongside API and MCP SQL access.",
          "Groups trace errors immediately by fingerprint in addition to topic clustering on bad scores and feedback.",
        ],
        themPoints: [
          "Self-hosting coordinates App, Workers, NLP, LangEvals, ClickHouse, PostgreSQL, Redis and object storage for older data.",
          "OTLP endpoint (/api/otel/v1/traces) accepts HTTP only; OTLP/gRPC is not supported.",
          "LangWatchQL exposes SQL over CLI, REST API and MCP, with no SQL editor documented in the UI.",
          "Topic clustering groups user conversations daily rather than instant failure fingerprinting.",
        ],
        day2Ops:
          "Running eight distinct services (including dedicated NLP and LangEvals workers alongside ClickHouse, PostgreSQL and Redis) adds memory overhead and multi-store failure modes. cetra lets one engineer operate the entire stack from one binary while keeping OTLP gRPC and a built-in UI SQL console.",
      },
      cost: {
        title: "Flat team-wide Cloud pricing vs €29/core-seat/month",
        summary: `LangWatch Growth multiplies every core-seat by €29/month before €5 per 100k event overages. cetra includes unlimited seats on Starter (${starterBase}/mo) and Pro (${proBase}/mo) with 4× longer Starter history.`,
        rows: [
          {
            tier: "Free Cloud",
            cetra: `${freePrice}/mo (${freeUnits} units/mo, ${freePlan.dataAccess} history, ${freePlan.seats})`,
            them: "€0/mo Developer (50k events/mo, 14-day access, 2 users)",
            delta: "2× monthly units & 2× longer history on cetra",
          },
          {
            tier: "5-seat team",
            cetra: `${starterBase}/mo Starter (${starterPlan.seats.toLowerCase()}, ${starterUnits} units, ${starterPlan.dataAccess})`,
            them: "€145/mo Growth core-seats alone (5 × €29) before €5/100k event overage",
            delta: `Flat ${starterBase}/mo vs €145/mo+ on LangWatch`,
          },
          {
            tier: "10-seat team",
            cetra: `${proBase}/mo Pro (${proPlan.seats.toLowerCase()}, ${proUnits} units, ${proPlan.dataAccess}) · or ${starterBase}/mo Starter`,
            them: "€290/mo Growth core-seats alone (10 × €29) before event overage",
            delta: `Unlimited seats & ${proPlan.dataAccess} history on Pro`,
          },
          {
            tier: "Self-hosted",
            cetra: "$0 MIT binary (1 process); commercial licence for SSO/roles/audit/SCIM",
            them: "Apache 2.0 core across 8 services; commercial enterprise/ licence for SSO/RBAC/SCIM/audit",
            delta: "7 fewer services on cetra",
          },
        ],
        footnote: `LangWatch Growth is billed in EUR (€29 per core-seat/month incl. 200k events, then €5 per 100k, 30-day retention). cetra Starter (${starterBase}/mo) and Pro (${proBase}/mo) bill in USD with unlimited seats and ${overageRate} extra units.`,
      },
      switchReasons: [
        {
          title: `Unlimited seats from ${starterBase}/mo`,
          body: `Eliminate €29/core-seat/mo billing (€145–€290/mo before overages for 5–10 engineers) and double the free tier (${freeUnits} vs 50k events).`,
        },
        {
          title: "1 Rust binary vs 8 services",
          body: "Replace ClickHouse, PostgreSQL, Redis, object storage, Workers, NLP and LangEvals services with a single static binary.",
        },
        {
          title: "SQL console in the UI + OTLP gRPC",
          body: "Run interactive SQL directly in the browser (not just CLI/API/MCP) and stream traces over OTLP gRPC as well as HTTP.",
        },
        {
          title: "Zero-LLM issue detection & coding agents",
          body: "Fingerprint production errors automatically and track 10 coding agents with one CLI command.",
        },
      ],
      faqs: [
        {
          question: "How does cetra's Cloud pricing differ from LangWatch's per-seat model?",
          answerText: `LangWatch Growth charges €29 per core-seat per month (200k events included, then €5 per 100k), so a 5-person team pays €145/month before overages and gets 30-day retention. cetra Starter costs ${starterBase}/month flat for unlimited seats, ${starterUnits} units, ${overageRate} extra and ${starterPlan.dataAccess} of history.`,
        },
        {
          question: "What infrastructure does cetra save compared to self-hosting LangWatch?",
          answerText:
            "LangWatch's self-hosted stack runs eight components: App, Workers, NLP, LangEvals, ClickHouse, PostgreSQL, Redis and object storage. cetra compiles the web UI, API, SQL engine, evaluation runner and columnar storage into one Rust binary with one data directory.",
        },
        {
          question: "How do OTLP gRPC and SQL UI support compare?",
          answerText:
            "cetra accepts OpenTelemetry over both HTTP and gRPC and includes a SQL console directly in the UI alongside API and MCP SQL access. LangWatch documents HTTP-only OTLP ingestion (no gRPC) and exposes LangWatchQL via CLI, REST API and MCP with no UI SQL editor documented.",
        },
        {
          question: "When might LangWatch be a better fit than cetra?",
          answerText:
            "If you want built-in user-simulator scenario testing (Scenarios) or an integrated AI gateway with virtual keys and budgets in the same tool, LangWatch builds those directly into its platform, whereas cetra focuses on observability, evaluations, prompts, SQL and alerts without an inline gateway.",
        },
      ],
    },

    mlflow: {
      eyebrow: "MLflow alternative",
      metaTitle: "cetra vs MLflow: MLflow alternative",
      metaDescription:
        "Compare cetra and MLflow: columnar Rust LLM observability with managed Cloud, built-in trace alerting, full SQL console, standalone online evals and OTLP gRPC.",
      tagline:
        "Purpose-built columnar LLM observability with managed Cloud outside Databricks, full SQL, built-in trace alerting and standalone online LLM judges without an AI Gateway.",
      hubSummary:
        "Columnar Rust LLM observability + managed Cloud vs classic ML server: zero external SQL DB, built-in trace alerts, full SQL console, and online judges without an AI Gateway.",
      ogTagline:
        "Managed Cloud outside Databricks, zero external DB, trace alerts, SQL & standalone online evals.",
      measuredInBenchmarks: true,
      verdict: {
        headline: "Purpose-built LLM observability without Databricks lock-in or an external DB",
        summary: `MLflow added GenAI tracing on top of its classic ML tracking server backed by PostgreSQL, with no hosted tier on mlflow.org outside Databricks and no trace alerting or full SQL. On the same machine cetra sustained ${ml.ingestCetra} vs MLflow's ${ml.ingestThem} (${ml.ingestRatio} faster; ${ml.lagCetra} vs ${ml.lagThem} at ${ml.lagRate}/s), stored 1M spans in ${ml.diskCetra} vs ${ml.diskThem} (${ml.diskRatio} less disk), searched 1M spans ${ml.searchRatio} faster (${ml.searchCetra} vs ${ml.searchThem}), and used ${ml.idleCetra} vs ${ml.idleThem} idle RAM (${ml.restoreCetra} vs ${ml.restoreThem} restart).`,
        wedges: [
          {
            label: "Managed Cloud & stack",
            cetra: `Managed Cloud from ${freePrice} (${freeUnits}/mo) & 1 self-hosted binary with zero external DB`,
            them: "No hosted tier on mlflow.org (points to Databricks); self-hosted needs FastAPI + SQL DB + S3",
          },
          {
            label: "Trace alerting & SQL",
            cetra:
              "Built-in Slack/email/webhook alerts on errors, cost, latency & scores; full UI/API/MCP SQL",
            them: "Gateway budget webhooks only (trace alerts not documented); SQL-like filter with no OR",
          },
          {
            label: "Online evaluations & OTLP",
            cetra:
              "Standalone online LLM judges + programmatic checks on any OTLP trace (HTTP + gRPC)",
            them: "Automatic evals need an AI Gateway endpoint (LLM judges only); OTLP HTTP only (no gRPC)",
          },
        ],
      },
      architecture: {
        title: "Embedded columnar Rust engine vs FastAPI tracking server + SQL DB",
        summary:
          "MLflow stores traces through a Python FastAPI server backed by PostgreSQL or MySQL and an artifact store, and requires its AI Gateway for automatic online evals. cetra runs a dedicated columnar query and evaluation engine in one binary.",
        cetraPoints: [
          "Zero external database: embedded WAL, memtable, columnar storage and trigram text index ship inside one static Rust binary.",
          "Runs online LLM judges and deterministic checks directly on arriving OTLP traces, with no AI Gateway proxy required.",
          "Full SQL analytics across UI, API and MCP (joins, GROUP BY, OR filters, percentiles) plus native OTLP HTTP and gRPC.",
          "Built-in alerting triggers on error rate, cost, latency, evaluation scores and issue occurrences to Slack, email or signed webhooks.",
        ],
        themPoints: [
          "Self-hosting requires a FastAPI tracking server, an external SQL backend (PostgreSQL, MySQL, SQLite or MSSQL) and an artifact store (such as S3).",
          "Automatic online evaluation supports LLM judges only and requires routing through an MLflow AI Gateway endpoint.",
          "OTLP ingestion (/v1/traces) requires a SQL backend and supports HTTP only (gRPC unsupported); trace search uses a SQL-like filter without OR.",
          "Alerts are limited to gateway budget and registry webhooks; trace-level alerting is not documented, and review queues are experimental.",
        ],
        day2Ops:
          "Teams using MLflow solely for LLM tracing end up provisioning PostgreSQL, managing S3 artifact buckets, wiring an AI Gateway just to trigger online judges, and building custom scripts for trace alerts. cetra gives you the complete LLM observability loop out of the box, self-hosted in one binary or managed on cetra Cloud.",
      },
      cost: {
        title: "Clear self-serve Cloud pricing vs Databricks-gated hosting",
        summary: `mlflow.org publishes no hosted pricing and directs managed users to Databricks. cetra gives you both an MIT single binary and transparent self-serve Cloud tiers starting at ${freePrice}.`,
        rows: [
          {
            tier: "Cloud Free",
            cetra: `${freePrice}/mo (${freeUnits} spans & scores, ${freePlan.dataAccess}, ${freePlan.seats})`,
            them: "No hosted tier on mlflow.org (points to Databricks free trial)",
            delta: "Self-serve free Cloud on cetra",
          },
          {
            tier: "Cloud Paid",
            cetra: `${starterBase}/mo Starter (${starterUnits} units, ${starterPlan.dataAccess}, ${starterPlan.seats.toLowerCase()})`,
            them: "No published price on mlflow.org; managed MLflow sold by Databricks",
            delta: `Transparent ${starterBase}/mo entry without Databricks`,
          },
          {
            tier: "Self-hosted",
            cetra: "$0 MIT single binary (zero external DB; S3 optional)",
            them: "$0 Apache-2.0 (FastAPI server + SQL backend + artifact store + gateway for auto-evals)",
            delta: "Zero external DB & standalone evals on cetra",
          },
        ],
        footnote:
          "mlflow.org publishes no managed Cloud pricing and directs visitors to Databricks for hosted MLflow. Both cetra's MIT core and MLflow's Apache-2.0 OSS server are free to self-host.",
      },
      switchReasons: [
        {
          title: "Purpose-built for LLM agents, zero external DB",
          body: `Skip FastAPI, SQL backends and artifact stores; get native columnar storage, ${lf.searchCetra} full-text search and ${lf.idleCetra} idle RAM in one binary.`,
        },
        {
          title: "Self-serve Cloud without Databricks",
          body: `Start free (${freeUnits} spans/mo) or ${starterBase}/mo Starter with transparent public pricing, or self-host the exact same MIT binary.`,
        },
        {
          title: "Built-in trace alerts & standalone online judges",
          body: "Alert on spend, latency, error rate and scores and run budgeted LLM judges without deploying an MLflow AI Gateway.",
        },
        {
          title: "Full SQL console, MCP & coding-agent tracking",
          body: "Query traces with SQL, let Claude Code and Cursor debug via /mcp, and track team coding-agent spend out of the box.",
        },
      ],
      faqs: [
        {
          question: "How is cetra different from MLflow for LLM observability?",
          answerText:
            "MLflow added GenAI tracing alongside its classic ML experiment tracker, storing traces in a SQL backend via FastAPI. cetra is built specifically for LLM traces and evaluations in Rust, using native columnar storage, trigram full-text search, built-in trace alerting, full SQL and standalone online judges.",
        },
        {
          question: "What SQL and alerting features does cetra have that MLflow lacks?",
          answerText:
            "MLflow documents a SQL-like trace filter without OR support, and only documents webhook alerts for AI Gateway budgets and the model registry. cetra ships a full SQL console in the UI, API and MCP, plus native alerts on error rate, cost, latency, evaluation scores and issue occurrences to Slack, email and signed webhooks.",
        },
        {
          question: "Can I use managed cetra Cloud without a Databricks account?",
          answerText: `Yes. mlflow.org has no hosted tier of its own and points users to Databricks for managed MLflow. cetra Cloud runs independently with a free tier (${freeUnits} units/month, ${freePlan.dataAccess} history), Starter at ${starterBase}/month and Pro at ${proBase}/month.`,
        },
        {
          question: "Does cetra support OTLP gRPC and online evals without an AI gateway?",
          answerText:
            "Yes. MLflow documents HTTP-only OTLP ingestion (requiring a SQL backend) and requires an MLflow AI Gateway endpoint to run automatic online LLM judges. cetra ingests OTLP over both HTTP and gRPC and runs both LLM judges and deterministic checks directly on arriving traces without a gateway.",
        },
      ],
    },
  };
}

/**
 * Validates one editorial entry:
 * - banned words & lowercase `cetra` (`textProblems`) across EVERY text field:
 *   `eyebrow`, `metaTitle`, `metaDescription`, `tagline`, `hubSummary`, `ogTagline`,
 *   `verdict.{headline,summary,wedges[].{label,cetra,them}}`,
 *   `architecture.{title,summary,cetraPoints[],themPoints[],day2Ops}`,
 *   `cost.{title,summary,basisNote?,rows[].{tier,cetra,them,delta},footnote}`,
 *   `switchReasons[].{title,body}`,
 *   `faqs[].{question,answerText}`
 * - `[...entry.metaDescription].length <= 160`
 * - `!entry.metaTitle.includes("· cetra")`
 * - `[...entry.ogTagline].length <= 120` (fits inside the 1200×630 OG card without overflow)
 * - `verdict.wedges.length === 3`, `cost.rows.length >= 3`, `switchReasons.length === 4`,
 *   `faqs.length >= 3 && faqs.length <= 4`
 * @param {string} slug
 * @param {CompetitorEditorial} entry
 * @returns {string[]}
 */
export function validateEditorial(slug, entry) {
  /** @type {string[]} */
  const problems = [];
  if (!entry || typeof entry !== "object") {
    return [`${slug}: editorial entry must be an object`];
  }

  /**
   * @param {string} field
   * @param {unknown} value
   */
  const checkText = (field, value) => {
    if (typeof value !== "string" || value.trim() === "") {
      problems.push(`${slug}.${field}: must be a non-empty string`);
      return;
    }
    problems.push(...textProblems(`${slug}.${field}`, value));
  };

  checkText("eyebrow", entry.eyebrow);
  checkText("metaTitle", entry.metaTitle);
  checkText("metaDescription", entry.metaDescription);
  checkText("tagline", entry.tagline);
  checkText("hubSummary", entry.hubSummary);
  checkText("ogTagline", entry.ogTagline);

  if (typeof entry.metaDescription === "string" && [...entry.metaDescription].length > 160) {
    problems.push(
      `${slug}.metaDescription: ${[...entry.metaDescription].length} characters, limit is 160`,
    );
  }
  if (typeof entry.metaTitle === "string" && entry.metaTitle.includes("· cetra")) {
    problems.push(`${slug}.metaTitle: must not include "· cetra"`);
  }
  if (typeof entry.ogTagline === "string" && [...entry.ogTagline].length > 120) {
    problems.push(`${slug}.ogTagline: ${[...entry.ogTagline].length} characters, limit is 120`);
  }
  if (entry.measuredInBenchmarks !== isMeasuredCompetitor(slug)) {
    problems.push(`${slug}.measuredInBenchmarks: must equal isMeasuredCompetitor("${slug}")`);
  }

  if (!entry.verdict || typeof entry.verdict !== "object") {
    problems.push(`${slug}.verdict: must be an object`);
  } else {
    checkText("verdict.headline", entry.verdict.headline);
    checkText("verdict.summary", entry.verdict.summary);
    if (!Array.isArray(entry.verdict.wedges) || entry.verdict.wedges.length !== 3) {
      problems.push(`${slug}.verdict.wedges: must have exactly 3 wedges`);
    } else {
      entry.verdict.wedges.forEach((w, i) => {
        checkText(`verdict.wedges[${i}].label`, w?.label);
        checkText(`verdict.wedges[${i}].cetra`, w?.cetra);
        checkText(`verdict.wedges[${i}].them`, w?.them);
      });
    }
  }

  if (!entry.architecture || typeof entry.architecture !== "object") {
    problems.push(`${slug}.architecture: must be an object`);
  } else {
    checkText("architecture.title", entry.architecture.title);
    checkText("architecture.summary", entry.architecture.summary);
    checkText("architecture.day2Ops", entry.architecture.day2Ops);
    if (
      !Array.isArray(entry.architecture.cetraPoints) ||
      entry.architecture.cetraPoints.length === 0
    ) {
      problems.push(`${slug}.architecture.cetraPoints: must be a non-empty array`);
    } else {
      entry.architecture.cetraPoints.forEach((p, i) => {
        checkText(`architecture.cetraPoints[${i}]`, p);
      });
    }
    if (
      !Array.isArray(entry.architecture.themPoints) ||
      entry.architecture.themPoints.length === 0
    ) {
      problems.push(`${slug}.architecture.themPoints: must be a non-empty array`);
    } else {
      entry.architecture.themPoints.forEach((p, i) => {
        checkText(`architecture.themPoints[${i}]`, p);
      });
    }
  }

  if (!entry.cost || typeof entry.cost !== "object") {
    problems.push(`${slug}.cost: must be an object`);
  } else {
    checkText("cost.title", entry.cost.title);
    checkText("cost.summary", entry.cost.summary);
    if (entry.cost.basisNote !== undefined) {
      checkText("cost.basisNote", entry.cost.basisNote);
    }
    checkText("cost.footnote", entry.cost.footnote);
    if (!Array.isArray(entry.cost.rows) || entry.cost.rows.length < 3) {
      problems.push(`${slug}.cost.rows: must have at least 3 rows`);
    } else {
      entry.cost.rows.forEach((r, i) => {
        checkText(`cost.rows[${i}].tier`, r?.tier);
        checkText(`cost.rows[${i}].cetra`, r?.cetra);
        checkText(`cost.rows[${i}].them`, r?.them);
        checkText(`cost.rows[${i}].delta`, r?.delta);
      });
    }
  }

  if (!Array.isArray(entry.switchReasons) || entry.switchReasons.length !== 4) {
    problems.push(`${slug}.switchReasons: must have exactly 4 items`);
  } else {
    entry.switchReasons.forEach((r, i) => {
      checkText(`switchReasons[${i}].title`, r?.title);
      checkText(`switchReasons[${i}].body`, r?.body);
    });
  }

  if (!Array.isArray(entry.faqs) || entry.faqs.length < 3 || entry.faqs.length > 4) {
    problems.push(`${slug}.faqs: must have 3 or 4 items`);
  } else {
    entry.faqs.forEach((f, i) => {
      checkText(`faqs[${i}].question`, f?.question);
      checkText(`faqs[${i}].answerText`, f?.answerText);
    });
  }

  return problems;
}

/**
 * Returns the validated editorial record for one competitor slug, with live
 * benchmark ratios and pricing values computed from benchmarks.json and pricing.mjs.
 * @param {string} slug
 * @returns {CompetitorEditorial}
 */
export function editorialFor(slug) {
  if (!COMPETITORS.includes(slug)) {
    throw new Error(`Unknown competitor slug: ${slug}`);
  }
  const entry = buildEditorials()[slug];
  const problems = validateEditorial(slug, entry);
  if (problems.length > 0) {
    throw new Error(`compare-editorial.mjs (${slug}): ${problems.join("; ")}`);
  }
  return entry;
}

/**
 * Returns a Record<string, CompetitorEditorial> for all 9 COMPETITORS.
 * @returns {Record<string, CompetitorEditorial>}
 */
export function loadAllEditorials() {
  const all = buildEditorials();
  /** @type {Record<string, CompetitorEditorial>} */
  const out = {};
  for (const slug of COMPETITORS) {
    const entry = all[slug];
    const problems = validateEditorial(slug, entry);
    if (problems.length > 0) {
      throw new Error(`compare-editorial.mjs (${slug}): ${problems.join("; ")}`);
    }
    out[slug] = entry;
  }
  return out;
}
