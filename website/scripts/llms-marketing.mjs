// Appends live-data marketing summaries (pricing, benchmarks, self-hosting, security,
// integrations) to dist/llms.txt and dist/llms-full.txt after `astro build` (D-W-19 / D-AO-13).
import { existsSync, readFileSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import {
  findResult,
  formatEntry,
  lead,
  loadBenchmarks,
} from "../src/marketing/data/benchmarks.mjs";
import { loadBlogPosts } from "../src/marketing/data/blog.mjs";
import { COMPETITORS, loadProduct } from "../src/marketing/data/compare.mjs";
import { editorialFor } from "../src/marketing/data/compare-editorial.mjs";
import { loadIntegrations, MIGRATING_GROUP } from "../src/marketing/data/integrations.mjs";
import {
  formatMoney,
  formatUnits,
  OVERAGE_PER_100K,
  PLANS,
  SELF_HOSTED,
  TEAMS_ADDON,
} from "../src/marketing/data/pricing.mjs";
import { SITE_URL } from "../src/marketing/site.ts";

export const MARKER = "<!-- cetra:marketing-summary -->";

const DIST = join(dirname(fileURLToPath(import.meta.url)), "..", "dist");

/**
 * Picks a result by ID and formats cetra's value; throws if missing.
 * @param {any} benchmarks
 * @param {string} id
 */
function cetraResult(benchmarks, id) {
  const result = findResult(benchmarks, id);
  const val = result.values?.cetra;
  if (!val) throw new Error(`llms-marketing: missing cetra value for ${id}`);
  return { result, formatted: formatEntry(val, result.unit) };
}

/**
 * Builds the concise index section appended to dist/llms.txt (links + key facts).
 * @param {{ benchmarks: any, plans: any[], teamsAddon: any, selfHosted: any, overagePer100k: number, integrationCount: number, comparisons?: readonly { slug: string, name: string, hubSummary: string }[], posts?: readonly { slug: string, title: string, date: string, description: string }[] }} data
 * @returns {string}
 */
export function buildLlmsIndexBlock(data) {
  const {
    benchmarks,
    plans,
    teamsAddon,
    selfHosted,
    overagePer100k,
    integrationCount,
    comparisons = [],
    posts = [],
  } = data;
  const free = plans.find((p) => p.id === "free") ?? plans[0];
  const starter = plans.find((p) => p.id === "starter") ?? plans[1];
  const pro = plans.find((p) => p.id === "pro") ?? plans[2];

  const ingest = cetraResult(benchmarks, "ingest-rate");
  const ingestLead = lead(ingest.result);
  if (!ingestLead) throw new Error("llms-marketing: missing ingest lead");
  const search = cetraResult(benchmarks, "search-phrase");
  const idle = cetraResult(benchmarks, "idle-memory");
  const disk = cetraResult(benchmarks, "disk");

  const lines = [
    "## Product, Pricing & Benchmarks",
    "",
    `- [Pricing](${SITE_URL}/pricing/): Free Cloud tier (${formatUnits(free.includedUnits)} spans and scores/month, ${free.dataAccess} retention, ${free.seats}); paid Cloud plans from ${formatMoney(starter.priceMonthly)}/month (${starter.name} ${formatMoney(starter.priceMonthly)}/mo, ${pro.name} ${formatMoney(pro.priceMonthly)}/mo, ${teamsAddon.name} +${formatMoney(teamsAddon.priceMonthly)}/mo; ${formatMoney(overagePer100k)} per 100,000 extra units); self-hosted MIT core is free (${formatMoney(selfHosted.priceYearly)}/year) with no volume, seat or retention limits.`,
    `- [Benchmarks](${SITE_URL}/benchmarks/): Reproducible 1M-span medians (${benchmarks.runs} runs, ${benchmarks.date}) against Langfuse, Laminar and Phoenix: ${ingest.formatted} sustained ingest (${Math.floor(ingestLead.ratio)}× faster than closest measured rival), ${search.formatted} phrase search, ${idle.formatted} idle RAM, ${disk.formatted} disk per 1M spans.`,
    `- [Self-hosting](${SITE_URL}/self-hosting/): One Rust binary on one machine (binary, Docker, docker-compose or Helm), optional S3-compatible object storage, ports 8080 (UI/API) and 4317/4318 (OTLP).`,
    `- [Security](${SITE_URL}/security/): EU (eu1, Hetzner) and US (us1, OVH Virginia) Cloud cells, Argon2id passwords, SHA-256 API keys, encrypted stored LLM keys and webhook secrets, OIDC/SAML 2.0 SSO, SCIM 2.0 and audit log with SIEM streaming.`,
    `- [Integrations](${SITE_URL}/integrations/): ${integrationCount} integrations with setup guides across LLM providers, frameworks, gateways, coding agents and instrumentation libraries, plus any OpenTelemetry OTLP exporter.`,
    `- [Solutions](${SITE_URL}/ai-agents/): Dedicated pages for [AI agent observability](${SITE_URL}/ai-agents/), [coding-agent observability](${SITE_URL}/coding-agents/), [OpenTelemetry OTLP ingestion](${SITE_URL}/opentelemetry/), [LLM evaluation and online judges](${SITE_URL}/llm-evaluation/), and the [read-only MCP server](${SITE_URL}/mcp-server/).`,
    `- [Contact](${SITE_URL}/contact/): Self-hosted commercial licences, cetra Cloud Enterprise, volume pricing, security reviews and DPAs (or email hello@cetra.sh).`,
  ];

  if (comparisons.length > 0) {
    const names =
      comparisons.length > 1
        ? `${comparisons
            .slice(0, -1)
            .map((c) => c.name)
            .join(", ")} and ${comparisons[comparisons.length - 1].name}`
        : comparisons[0].name;
    lines.push(
      `- [Compare](${SITE_URL}/compare/): Head-to-head comparisons of cetra against ${names} (architecture, benchmarks, pricing and capabilities).`,
    );
  }

  if (posts.length > 0) {
    lines.push(
      `- [Blog](${SITE_URL}/blog/): Engineering writeups on LLM observability benchmarks, single-binary Rust storage, coding-agent cost tracking and OpenTelemetry.`,
    );
  }

  return lines.join("\n");
}

/**
 * Builds the detailed Markdown section appended to dist/llms-full.txt (full pricing table,
 * headline benchmark medians with date/machine/reproduce URL, self-hosting & security facts).
 * @param {{ benchmarks: any, plans: any[], teamsAddon: any, selfHosted: any, overagePer100k: number, integrationCount: number, comparisons?: readonly { slug: string, name: string, hubSummary: string }[], posts?: readonly { slug: string, title: string, date: string, description: string }[] }} data
 * @returns {string}
 */
export function buildLlmsFullBlock(data) {
  const {
    benchmarks,
    plans,
    teamsAddon,
    selfHosted,
    overagePer100k,
    integrationCount,
    comparisons = [],
    posts = [],
  } = data;
  const products = benchmarks.products ?? [];
  const headlineResults = (benchmarks.headline ?? []).map((id) => findResult(benchmarks, id));
  const ingest = cetraResult(benchmarks, "ingest-rate");

  const lines = [
    "## Product, Pricing & Benchmarks",
    "",
    `### Pricing (${SITE_URL}/pricing/)`,
    "",
    "cetra Cloud bills by monthly spans and scores, with unlimited seats on paid plans and a hard spend cap.",
    "",
    "| Plan | Monthly price | Included spans & scores | Overage | Data access | Seats | Rules | Support |",
    "|---|---|---|---|---|---|---|---|",
    ...plans.map((plan) => {
      const overageText = plan.overage
        ? `${formatMoney(overagePer100k)} per 100,000 units`
        : "Not available";
      return `| ${plan.name} | ${formatMoney(plan.priceMonthly)} | ${formatUnits(plan.includedUnits)}/month | ${overageText} | ${plan.dataAccess} | ${plan.seats} | ${plan.rules} | ${plan.support ?? "—"} |`;
    }),
    "",
    `- **${teamsAddon.name}** (+${formatMoney(teamsAddon.priceMonthly)}/month, requires ${teamsAddon.requires}): ${teamsAddon.features.join("; ")}.`,
    "- **Enterprise**: dedicated Cloud cell (eu1 or us1), self-hosted licence, audit logs, SCIM provisioning and service level agreements.",
    `- **${selfHosted.name} (MIT core)** (${formatMoney(selfHosted.priceYearly)} forever): ${selfHosted.features.join("; ")}.`,
    `- **${selfHosted.licence.name}** (custom yearly pricing, offline-verified key): ${selfHosted.licence.features.join("; ")}; ${selfHosted.licence.support}.`,
    "",
    `### Benchmarks (${SITE_URL}/benchmarks/)`,
    "",
    `- **Date:** ${benchmarks.date} (medians of ${benchmarks.runs} runs)`,
    `- **Machine:** ${benchmarks.machine}`,
    `- **Dataset:** ${benchmarks.dataset}`,
    `- **Reproduce:** ${benchmarks.reproduce}`,
    "",
    "Products measured:",
    "",
    ...products.map((p) => `- **${p.name}** (${p.version}): ${p.setup}`),
    "",
    "Headline benchmark medians:",
    "",
    `| Metric | ${products.map((p) => p.name).join(" | ")} |`,
    `|---|${products.map(() => "---").join("|")}|`,
    ...headlineResults.map((r) => {
      const cells = products.map((p) => {
        const val = r.values[p.id];
        return val ? formatEntry(val, r.unit) : "—";
      });
      return `| ${r.label} | ${cells.join(" | ")} |`;
    }),
    "",
    `### Self-hosting (${SITE_URL}/self-hosting/)`,
    "",
    "- Single Rust binary with one data folder; no external database server, queue or cache required.",
    "- Deployment options: install script or tarball (Linux and macOS on Apple silicon), multi-arch non-root Docker image, `docker-compose` and Kubernetes Helm chart.",
    "- Sizing: 8 GiB RAM with default settings (2 to 4 GiB with small-machine settings), local SSD or NVMe for the data folder, optional S3-compatible object storage for columnar storage files (`.statam`/`.stpk`) and media.",
    "- Ports: `8080` for UI and API, `4317` for OTLP/gRPC and `4318` for OTLP/HTTP.",
    "- Operations: in-place upgrades with automatic database migrations, live one-command backup, health/readiness endpoints and Prometheus metrics.",
    "",
    `### Security (${SITE_URL}/security/)`,
    "",
    "- **Self-hosted residency:** traces stay on your infrastructure; optional anonymous daily heartbeat can be turned off, and commercial licence keys verify offline.",
    "- **cetra Cloud residency:** EU (`eu1`, Hetzner EU) and US (`us1`, OVH Virginia) cells, with backups kept in the same region.",
    "- **Controls:** Argon2id password hashing, SHA-256 hashed API keys with optional expiry, write-only public keys for browser feedback, RBAC roles (`owner`, `admin`, `member`, `viewer`), encrypted stored LLM keys and webhook secrets, default SSRF protection blocking private network addresses for LLM judges and webhooks, and privacy-safe logs (IDs and sizes only, never prompts, outputs or secrets).",
    "- **Sub-processors & DPA:** cetra Cloud uses Hetzner (EU Cloud compute and object storage, `eu1`), OVH (US Cloud compute and object storage, `us1` Virginia), Cloudflare (DNS, CDN and `cetra.sh` site hosting) and Stripe (Cloud billing and invoicing). Self-hosted cetra uses none of these sub-processors. A Data Processing Agreement (DPA) is available on request for cetra Cloud customers.",
    `- **Enterprise & compliance:** OIDC and SAML 2.0 SSO with DNS domain verification, SCIM 2.0 provisioning (Okta, Entra ID), audit logs (CSV/NDJSON export and signed HTTPS SIEM streaming), deletion by user/trace/filter/project/org and per-project retention. cetra is not SOC 2 or ISO 27001 certified yet; security questionnaires and DPA requests are handled via ${SITE_URL}/contact/ (or \`hello@cetra.sh\`), and vulnerabilities can be reported to \`security@cetra.sh\` (\`${SITE_URL}/.well-known/security.txt\`).`,
    "",
    `### Integrations (${SITE_URL}/integrations/)`,
    "",
    `- ${integrationCount} integrations with dedicated setup guides across LLM providers, frameworks, coding agents, gateways, apps and tools, and instrumentation libraries (OpenInference, OpenLLMetry, OpenTelemetry GenAI).`,
    "- Standard OTLP ingestion (`HTTP /v1/traces` on port 4318 and `gRPC` on port 4317) works with any OpenTelemetry SDK or collector.",
    "",
    "### Solutions",
    "",
    `- [AI agent observability](${SITE_URL}/ai-agents/): Production observability for multi-step AI agents (support bots, voice agents, extraction pipelines) with nested agent/LLM/tool/retriever timelines, multi-turn session replay, per-feature SQL cost attribution, budgeted online judges and rolling alerts in one MIT Rust binary or cetra Cloud.`,
    `- [Coding-agent observability](${SITE_URL}/coding-agents/): One-command \`cetra agents setup\` for 10 coding agents (Claude Code, Codex CLI, Gemini CLI, GitHub Copilot, Qwen Code, Pi, OpenClaw, OpenCode, Goose, Oh My Pi) plus Hermes Agent, Augment Code, Devin SDK and Omnigent; API-equivalent \`cost_total\` SQL by repo, branch and person, rolling spend alerts, and \`--no-content\` or self-hosted privacy.`,
    `- [OpenTelemetry LLM observability](${SITE_URL}/opentelemetry/): Native OTLP/HTTP (\`/v1/traces\` on ports 8080 and 4318) and OTLP/gRPC (port 4317) ingestion normalizing OpenTelemetry GenAI (\`gen_ai.*\`), OpenInference (\`llm.*\`), OpenLLMetry (\`traceloop.*\`), Langfuse and Laminar spans into one schema at ${ingest.formatted} sustained ingest with zero SDK lock-in.`,
    `- [LLM evaluation and online judges](${SITE_URL}/llm-evaluation/): Online rules with sampling and USD spend caps, deterministic checks, MiniJinja LLM judges, signed webhooks, automatic issue fingerprinting and topic clustering, annotation queues with reviewer leases, versioned prompts with a 4-model Playground, and SDK \`evaluate()\` experiments.`,
    `- [MCP server for production LLM traces](${SITE_URL}/mcp-server/): Read-only Streamable HTTP MCP endpoint (\`POST <host>/mcp\`) with PAT-only auth (\`pat-cetra-…\`), 10 read-only tools (\`list_projects\`, \`get_schema\`, \`search_traces\`, \`get_trace\`, \`get_span\`, \`query_sql\`, \`list_saved_views\`, \`list_prompts\`, \`get_prompt\`, \`list_issues\`), 60 req/min rate limit, SHA-256 SQL audit logging, in-app AI Assistant (\`⌘I\`), and public Docs MCP at \`https://cetra.sh/mcp\`.`,
  ];

  if (comparisons.length > 0) {
    lines.push(
      "",
      `### Comparisons (${SITE_URL}/compare/)`,
      "",
      ...comparisons.map(
        (c) => `- [cetra vs ${c.name}](${SITE_URL}/compare/${c.slug}/): ${c.hubSummary}`,
      ),
    );
  }

  if (posts.length > 0) {
    lines.push(
      "",
      `### Blog (${SITE_URL}/blog/)`,
      "",
      ...posts.map(
        (p) => `- [${p.title}](${SITE_URL}/blog/${p.slug}/) (${p.date}): ${p.description}`,
      ),
    );
  }

  return lines.join("\n");
}

/**
 * Appends `block` after `MARKER` to `content`, replacing any prior marked block so re-runs are idempotent.
 * @param {string} content
 * @param {string} block
 * @returns {string}
 */
export function appendOrReplace(content, block) {
  const index = content.indexOf(MARKER);
  const head = (index >= 0 ? content.slice(0, index) : content).trimEnd();
  const body = block.trim();
  return head ? `${head}\n\n${MARKER}\n\n${body}\n` : `${MARKER}\n\n${body}\n`;
}

/**
 * Updates dist/llms.txt and dist/llms-full.txt in place; leaves dist/llms-small.txt untouched.
 * Returns 0 on success, 1 when either target file is missing.
 * @param {string} [distDir]
 * @returns {number}
 */
export function main(distDir = DIST) {
  const indexPath = join(distDir, "llms.txt");
  const fullPath = join(distDir, "llms-full.txt");
  if (!existsSync(indexPath) || !existsSync(fullPath)) {
    console.error(
      "llms-marketing: dist/llms.txt or dist/llms-full.txt is missing: run astro build first",
    );
    return 1;
  }

  const data = {
    benchmarks: loadBenchmarks(),
    plans: PLANS,
    teamsAddon: TEAMS_ADDON,
    selfHosted: SELF_HOSTED,
    overagePer100k: OVERAGE_PER_100K,
    integrationCount: loadIntegrations().filter((i) => i.group !== MIGRATING_GROUP).length,
    comparisons: COMPETITORS.map((slug) => ({
      slug,
      name: loadProduct(slug).name,
      hubSummary: editorialFor(slug).hubSummary,
    })),
    posts: loadBlogPosts(),
  };

  const indexContent = readFileSync(indexPath, "utf8");
  const fullContent = readFileSync(fullPath, "utf8");

  writeFileSync(indexPath, appendOrReplace(indexContent, buildLlmsIndexBlock(data)));
  writeFileSync(fullPath, appendOrReplace(fullContent, buildLlmsFullBlock(data)));

  console.log(`updated ${indexPath} and ${fullPath} (${data.integrationCount} integrations)`);
  return 0;
}

if (import.meta.main) {
  process.exitCode = main();
}
