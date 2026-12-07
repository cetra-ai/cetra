# Milestone M5 Plan — High-Intent Solution Pages & Expanded Migration Guides

Implements Milestone **M5** of `docs/website/01-seo-growth-design.md` on branch `seo-growth` (worktree `/home/sebastien/travaux/cetra/.claude/worktrees/seo-growth`). Ships four dedicated commercial solution landing pages (`/coding-agents/`, `/opentelemetry/`, `/llm-evaluation/`, `/mcp-server/` — deliberately avoiding `/mcp/`, which is the live docs MCP Worker endpoint `D-AO-13`), five new migration guides (`from-langsmith`, `from-phoenix`, `from-helicone`, `from-braintrust`, `from-opik`) with bidirectional cross-links to `/compare/<slug>/`, broadened migration messaging on `/integrations/` and `/compare/[slug]/`, updated integration & SEO unit tests, regenerated agent-skill references (`skills/cetra/references/`), 4 committed OG cards, Footer `Solutions` column, homepage cross-link, and `llms-marketing.mjs` coverage.

## Prerequisites

- Milestones **M1a**, **M1b**, **M2**, **M3**, and **M4** merged and passing on `seo-growth` (note: M4 already ships `/blog/...` articles and configures `starlightLinksValidator` in `astro.config.mjs` to exclude `MARKETING_ROUTES` and `/rss.xml` dynamically!).
- Playwright Chromium installed locally for Phase 1's 4 solution OG cards (`public/og/solution-*.png`).

## Read first

- `docs/website/01-seo-growth-design.md` (§2.2 items 1, 6, 10, 12; §3 D5, D6, D8; §6 M5)
- `website/astro.config.mjs` (sidebar `Migrating` section and `starlightLinksValidator`)
- `website/src/content/docs/docs/integrations/index.mdx`, `from-langfuse.mdx`, `from-laminar.mdx`, `helicone.mdx`, `langchain.mdx`
- `website/src/content/docs/docs/reference/otlp.mdx`, `reference/python/index.mdx`, `reference/typescript/index.mdx`, `reference/typescript/tracing.mdx`, `reference/sql-schema.md`
- `website/src/content/docs/docs/platform/ai-and-mcp.mdx`, `website/src/content/docs/docs/evaluation/index.mdx`, `website/src/content/docs/docs/concepts/conventions.mdx`
- `website/src/marketing/data/compare/{langsmith,phoenix,helicone,braintrust,opik}.json`
- `website/src/marketing/data/integrations.mjs`, `website/src/marketing/data/integrations.test.mjs`, `website/src/marketing/lib/seo.mjs`, `website/src/marketing/lib/seo.test.mjs`, `website/src/marketing/data/pricing.mjs`, `website/src/marketing/data/benchmarks.mjs`
- `website/src/marketing/routes.mjs`, `website/src/marketing/site.ts`, `website/src/marketing/components/Footer.astro`, `website/src/marketing/components/CopyCommand.astro`
- `website/src/marketing/compare/CompareFaq.astro`, `website/src/marketing/home/ClosingCta.astro`, `website/src/marketing/home/AgentEra.astro`, `website/src/pages/integrations.astro`, `website/src/pages/compare/[slug].astro`
- `website/scripts/check-terms.mjs`, `website/scripts/check-samples.mjs`, `website/scripts/check-env-vars.mjs`, `website/scripts/check-integrations.mjs`, `website/scripts/skill-references.mjs`, `website/scripts/og-image.mjs`, `website/scripts/llms-marketing.mjs`, `website/scripts/llms-marketing.test.mjs`

## What it is, and what it is not

**In scope (what works when M5 is done):**
- **4 high-intent solution landing pages** using `MarketingLayout`, tailored visuals/snippets, FAQ accordions (`CompareFaq.astro` + `FAQPage` JSON-LD), `WebPage` + `BreadcrumbList` JSON-LD, attributed CTAs (`signupUrl("solution-<slug>")` + `<ClosingCta ref="solution-<slug>-bottom" />`), and 4 committed 1200×630 OG cards (`public/og/solution-*.png`):
  1. `/coding-agents/` — Claude Code, Codex CLI, Gemini CLI, GitHub Copilot and 10 total `cetra agents setup` agents + all 14 coding-agent integration doc links (11 featured directory cards + 3 table-only integrations), team spend SQL using `cost_total` / `metadata['coding_agent']` / `metadata['repository']`, spend alerts, and self-hosted privacy.
  2. `/opentelemetry/` — OTLP HTTP (`/v1/traces`, `:4318`) & gRPC (`:4317`), OpenTelemetry GenAI + OpenInference + OpenLLMetry + Langfuse/Laminar attribute normalization, accurate OTLP base-URL env-var setup (`<Tabs>` + `<Code>`), live `benchmarks.json` speed figures, dynamic integration count, and zero SDK lock-in.
  3. `/llm-evaluation/` — Online rules with sampling & USD spend caps, deterministic checks + MiniJinja LLM judges + signed webhooks, zero-LLM error fingerprinting + topic clustering issues, annotation queues with reviewer leases, versioned prompts + 4-model playground, and versioned datasets + SDK `evaluate()` experiments.
  4. `/mcp-server/` — Streamable HTTP read-only MCP (`POST <host>/mcp`, PAT-only auth, 10 exact tools, 60 req/min rate limit, SHA-256 SQL audit logging), in-app AI Assistant (`⌘I`, off by default, BYO LLM), and public AI docs (`https://cetra.sh/mcp`, `/llms.txt`, `npx @cetra-ai/cli init`).
- Footer adds a dedicated **Solutions** column (`Footer.astro` grid expanded cleanly from 3 to 4 link columns while top `NAV` remains capped at 6 links per D8), `routes.mjs` registers all 4 routes (total marketing routes: `23 + 4 = 27`), `AgentEra.astro` links to `/mcp-server/`, and `llms-marketing.mjs` summarizes all 4 solution pages.
- **5 new migration guides** in `website/src/content/docs/docs/integrations/`:
  - `from-langsmith.mdx` (`Migrating from LangSmith`)
  - `from-phoenix.mdx` (`Migrating from Arize Phoenix`)
  - `from-helicone.mdx` (`Migrating from Helicone` — moving off Helicone inline proxy or redirecting `@helicone/async` OpenLLMetry OTLP spans)
  - `from-braintrust.mdx` (`Migrating from Braintrust`)
  - `from-opik.mdx` (`Migrating from Opik`)
- All 5 new guides added to `integrations/index.mdx` (single-line table rows + single-line `<LinkCard>`s under `## Migrating`) and `astro.config.mjs` sidebar (`Migrating`, 7 total guides), with all 7 migration guides cross-linking back to `/compare/<slug>/` (already allowed by M4's dynamic `starlightLinksValidator` `MARKETING_ROUTES` exclusion).
- `integrations.astro` migration copy and `compare/[slug].astro` `hasGuide` copy generalized so they accurately cover both OTLP-export and SDK migrations (including Helicone).
- `website/src/marketing/data/integrations.test.mjs` and `website/src/marketing/lib/seo.test.mjs` updated for the 5 new migration entries (`141` integration/migration rows, last item `"From Opik"`).
- `skills/cetra/references/` regenerated cleanly via `CETRA_DOCS_WRITE=1 pnpm --dir website exec node scripts/skill-references.mjs`.

**Out of scope:**
- New Rust normalizers in `cetra-otel` for non-OTLP proprietary protocols.
- Updating `docs/website/00-design.md` and `docs/mvp-decisions.md` (done in final track closeout right after M5 code review).

## Decisions this plan relies on

| ID | Summary |
|---|---|
| `D-AO-13` / Design D8 | Solution page is routed at `/mcp-server/` (NEVER `/mcp/`, which is the live docs MCP Worker endpoint); top nav remains capped at 6 links. |
| `D-W-6` / `D-W-14` / `D-W-15` | Every `python`/`ts`/`js` fence in `/docs/**/*.mdx` carries `{/* untested: <reason> */}`; zero performance claims in `/docs/` prose; zero banned terms (`otel` outside backticks, `on-prem`, `Cetra`, marketing fluff); `description <= 160` chars. |
| `D-AO-8` | Modifying `integrations/index.mdx`, `from-langfuse.mdx`, or `from-laminar.mdx` requires regenerating `skills/cetra/references/`. |
| Design D5 / D6 | 4 committed OG cards (`public/og/solution-*.png`) generated offline via `og-image.mjs --only solution-`. |

## Versions

No new npm, Cargo, or Python dependencies.

## Phase dependency graph

```text
Phase 1 (4 solution pages, routes, Footer, AgentEra, 4 OG cards, llms-marketing) ──┐
                                                                                    ├──▶ merge into seo-growth & run full check
Phase 2 (5 new migration guides, from-langfuse/laminar links, index.mdx,           │
         astro.config.mjs sidebar, integrations.astro, compare/[slug].astro,        │
         integrations.test.mjs, seo.test.mjs, skills/cetra/references/) ───────────┘
```

- **Phase 1** and **Phase 2** have **100% disjoint Edit lists** and **zero cross-phase internal links**, so both run in parallel in separate worktrees branched from `seo-growth` (after M4 is merged) and each passes `pnpm --dir website run check` independently before merging!

---

## Phase 1 — Four Commercial Solution Pages, Footer Solutions Column, OG Cards & `llms-marketing`

**Goal:** Build `/coding-agents/`, `/opentelemetry/`, `/llm-evaluation/`, and `/mcp-server/`, register them in `routes.mjs` and the Footer `Solutions` column, cross-link `/mcp-server/` from `AgentEra.astro`, commit 4 OG cards (`public/og/solution-*.png`), and add solution summaries to `llms-marketing.mjs`.

**Edit:**
- `website/src/pages/coding-agents.astro` (create)
- `website/src/pages/opentelemetry.astro` (create)
- `website/src/pages/llm-evaluation.astro` (create)
- `website/src/pages/mcp-server.astro` (create)
- `website/src/marketing/routes.mjs`
- `website/src/marketing/site.ts`
- `website/src/marketing/components/Footer.astro`
- `website/src/marketing/home/AgentEra.astro`
- `website/scripts/og-image.mjs`
- `website/public/og/solution-coding-agents.png` (generated & committed)
- `website/public/og/solution-opentelemetry.png` (generated & committed)
- `website/public/og/solution-llm-evaluation.png` (generated & committed)
- `website/public/og/solution-mcp-server.png` (generated & committed)
- `website/scripts/llms-marketing.mjs`
- `website/scripts/llms-marketing.test.mjs`

### Contracts & Steps

1. `website/src/marketing/routes.mjs`:
   - Add `"/coding-agents/"`, `"/opentelemetry/"`, `"/llm-evaluation/"`, `"/mcp-server/"` to `MARKETING_ROUTES` (`23 + 4 = 27` marketing pages).
2. `website/src/marketing/site.ts` & `website/src/marketing/components/Footer.astro`:
   - Add a 4th column `{ title: "Solutions", links: [{ label: "Coding agents", href: "/coding-agents/", route: "/coding-agents/" }, { label: "OpenTelemetry", href: "/opentelemetry/", route: "/opentelemetry/" }, { label: "LLM evaluation", href: "/llm-evaluation/", route: "/llm-evaluation/" }, { label: "MCP server", href: "/mcp-server/", route: "/mcp-server/" }] }` to `FOOTER` (between `Product` and `Developers`). Top `NAV` stays untouched at 6 links.
   - Update `Footer.astro`: change `.grid` desktop columns from `1.4fr repeat(3, 1fr)` to `1.4fr repeat(4, 1fr)` and replace the existing `@media (max-width: 859px)` breakpoint with `@media (max-width: 960px)` (`repeat(2, 1fr)`) while keeping `@media (max-width: 519px)` (`1fr`).
3. Create the 4 solution pages:
   - Common contract for all 4 pages:
     - Import `breadcrumbSchema, faqPageSchema, webPageSchema` from `"../marketing/lib/seo.mjs"`.
     - Import `signupUrl` from `"../marketing/site"`.
     - Derive every benchmark figure dynamically via `loadBenchmarks, findResult, formatEntry, formatSweepDuration` from `"../marketing/data/benchmarks.mjs"` — NEVER hardcode benchmark literals!
     - Use `<CopyCommand>` **ONLY** for single-line shell commands (`cetra agents setup ...`, `claude mcp add ...`); use `<Tabs>` + Astro `<Code code={...} lang={...} theme="css-variables" />` (matching `website/src/pages/integrations.astro:191-214, 554-565`) for multi-line env-var exports, SQL queries, and JSON config blocks (never pass JSON or multi-line blocks to `<CopyCommand>`, which prepends `$ `).
     - Alternating tones ending on `raised` (`CompareFaq`) before `<ClosingCta ref="solution-<slug>-bottom" />` (`tone="ink"`, never reusing `id="cta-title"`).
     - Strict `h1 -> h2 -> h3` hierarchy, zero banned words, lowercase `cetra`, British `"licence"`, page weight `< 350 KB`.
   - **`website/src/pages/coding-agents.astro`** (`route="/coding-agents/"`, `ogImage="/og/solution-coding-agents.png"`):
     - `title="Coding agent observability"`
     - `description="Track Claude Code, Codex CLI, Gemini CLI and GitHub Copilot spend, tool calls and sessions across your team in one MIT Rust binary or cetra Cloud."` (146 chars `<= 160`)
     - Hero (`tone="ink"`, `h1`: `"Track coding-agent spend and tool calls across your team."`), primary CTA `signupUrl("solution-coding-agents")`, secondary `/docs/integrations/claude-code/`, `<CopyCommand id="ca-setup" />` with single-line tabs for `cetra agents setup claude-code`, `cetra agents setup codex`, `cetra agents setup gemini-cli`, `cetra agents setup copilot`.
     - Supported agents band (`tone="raised"`, `h2`): highlights the **10** agents configured by `cetra agents setup` (`claude-code`, `codex`, `gemini-cli`, `copilot`, `qwen-code`, `pi`, `openclaw`, `opencode`, `goose`, `oh-my-pi`), renders the **11** featured coding-agent cards from `loadIntegrations().filter((i) => i.group === "Coding agents")` PLUS the **3** additional coding-agent docs (`/docs/integrations/augment-code/`, `/docs/integrations/devin-sdk/`, `/docs/integrations/omnigent/`) so all **14** coding-agent docs are linked cleanly!
     - Team visibility & SQL band (`tone="ink"`, `h2`): 3 capability cards (Per-engineer & per-repo spend, Tool-call & session trees, Spend-window alerts) + a real SQL snippet rendered with `<Code lang="sql" theme="css-variables" />` using verified columns from `sql-schema.md`: `metadata['coding_agent']`, `metadata['repository']`, and **`cost_total`** (NOT `total_cost`!).
     - Self-hosted privacy callout (`tone="teal"`, `h2`): prompts and code stay on your server with one Rust binary (idle RAM derived live via `formatEntry(findResult(b, "idle-memory").values.cetra, "MiB")`), linking to `/self-hosting/` and `/blog/tracking-coding-agent-spend-across-engineering-teams/`.
     - FAQ (`CompareFaq`, `tone="raised"`, `id="ca-faq-title"`): 3 questions (API-equivalent token pricing vs subscription billing, self-hosting so source code never leaves your network, one-command setup for 10 agents).
     - `<ClosingCta ref="solution-coding-agents-bottom" />` (`tone="ink"`).
   - **`website/src/pages/opentelemetry.astro`** (`route="/opentelemetry/"`, `ogImage="/og/solution-opentelemetry.png"`):
     - `title="OpenTelemetry LLM observability"`
     - `description="Native OTLP HTTP and gRPC backend for LLMs and agents. Normalizes OpenTelemetry GenAI, OpenInference and OpenLLMetry with zero SDK lock-in."` (139 chars `<= 160`)
     - Hero (`tone="ink"`, `h1`: `"OpenTelemetry-native LLM observability. Zero SDK lock-in."`), primary CTA `signupUrl("solution-opentelemetry")`, secondary `/docs/get-started/instrument/`, `<Tabs>` + `<Code lang="shellscript" theme="css-variables" />` showing accurate OTLP base-URL env vars:
       - Tab 1 (`OTLP/HTTP`): `export OTEL_EXPORTER_OTLP_ENDPOINT=http://localhost:8080` (base URL; SDK appends `/v1/traces`) + `export OTEL_EXPORTER_OTLP_HEADERS="Authorization=Bearer sk-cetra-…"`
       - Tab 2 (`OTLP/gRPC`): `export OTEL_EXPORTER_OTLP_ENDPOINT=http://localhost:4317` + `export OTEL_EXPORTER_OTLP_PROTOCOL=grpc` + `export OTEL_EXPORTER_OTLP_HEADERS="Authorization=Bearer sk-cetra-…"`
     - Conventions band (`tone="raised"`, `h2`): 3 cards comparing OpenTelemetry GenAI (`gen_ai.*`), OpenInference (`llm.*`), and OpenLLMetry (`traceloop.*`) — cetra normalizes all three plus Langfuse/Laminar SDK spans into one unified span tree, tokens, and cost model.
     - Speed & stack proof (`tone="ink"`, `h2`): live `benchmarks.json` highlights (`ingest-rate`, `visibilitySweep` at `defaultRate`, `search-phrase`, `disk` — all derived live via `benchmarks.mjs`), linking to `/benchmarks/` and `/compare/`.
     - Ecosystem & migrations (`tone="teal"`, `h2`): dynamic integration count from `loadIntegrations().filter((i) => i.group !== MIGRATING_GROUP).length`, linking to `/integrations/`, `/docs/integrations/from-langfuse/`, `/docs/integrations/from-laminar/`, and `/blog/opentelemetry-genai-openinference-openllmetry-guide/`.
     - FAQ (`CompareFaq`, `tone="raised"`, `id="otel-faq-title"`): 3 questions (HTTP vs gRPC OTLP ports and `OTEL_EXPORTER_OTLP_ENDPOINT` base URL, mixing OpenInference + GenAI in one project, switching from Langfuse/Laminar without rewriting instrumentation).
     - `<ClosingCta ref="solution-opentelemetry-bottom" />` (`tone="ink"`).
   - **`website/src/pages/llm-evaluation.astro`** (`route="/llm-evaluation/"`, `ogImage="/og/solution-llm-evaluation.png"`):
     - `title="LLM evaluation and online judges"`
     - `description="Score live LLM traffic with budgeted judges and deterministic checks, cluster recurring issues, manage versioned prompts and run dataset experiments."` (148 chars `<= 160`)
     - Hero (`tone="ink"`, `h1`: `"Score live LLM traffic. Ship prompt changes with proof."`), primary CTA `signupUrl("solution-llm-evaluation")`, secondary `/docs/evaluation/`.
     - Closed quality loop (`tone="raised"`, `h2`): 6 capability cards directly grounded in `docs/evaluation/index.mdx` (Online rules with sampling & USD spend caps, Deterministic checks & MiniJinja LLM judges, Automatic issue fingerprinting & topic clustering, Human annotation queues with reviewer leases, Versioned prompts & 4-model Playground, Versioned datasets & SDK `evaluate()` experiments).
     - Budgeted judges & self-hosted freedom (`tone="ink"`, `h2`): contrasts cetra's MIT binary (online LLM judges, deterministic checks, signed webhooks, and alerts included free with hard USD spend caps) against competitors that gate online evaluation or alerts behind commercial licences or separate cloud products, linking to `/compare/phoenix/`, `/compare/helicone/`, `/compare/laminar/`.
     - FAQ (`CompareFaq`, `tone="raised"`, `id="eval-faq-title"`): 3 questions (preventing runaway LLM judge spend with sampling & USD caps, running deterministic checks without LLM calls, turning production issues into regression datasets).
     - `<ClosingCta ref="solution-llm-evaluation-bottom" />` (`tone="ink"`).
   - **`website/src/pages/mcp-server.astro`** (`route="/mcp-server/"`, `ogImage="/og/solution-mcp-server.png"` — NEVER `/mcp/`!):
     - `title="MCP server for production LLM traces"`
     - `description="Give Claude Code, Cursor and Codex read-only Streamable HTTP MCP access to production traces, SQL analytics, prompts and issues with PAT auth."` (142 chars `<= 160`)
     - Hero (`tone="ink"`, `h1`: `"Let Claude Code and Cursor debug production traces over MCP."`), primary CTA `signupUrl("solution-mcp-server")`, secondary `/docs/platform/ai-and-mcp/`, plus `<Tabs>` + `<Code theme="css-variables" />` (NOT `<CopyCommand>`, because Cursor uses multi-line JSON!) with tabs for Claude Code (`shellscript`: `claude mcp add --transport http cetra https://<YOUR_HOST>/mcp --header "Authorization: Bearer pat-cetra-<YOUR_TOKEN>"`), Cursor (`json`: `.cursor/mcp.json`), and Docs MCP (`shellscript`: `claude mcp add --transport http cetra-docs https://cetra.sh/mcp`).
     - 10 read-only tools & security model (`tone="raised"`, `h2`): lists all 10 exact tools from `ai-and-mcp.mdx` (`list_projects`, `get_schema`, `search_traces`, `get_trace`, `get_span`, `query_sql`, `list_saved_views`, `list_prompts`, `get_prompt`, `list_issues`), noting PAT-only auth (`pat-cetra-…`), project-scoped read access, 60 req/min rate limiting, and SHA-256 SQL audit logging.
     - In-app AI Assistant & AI docs (`tone="ink"`, `h2`): two cards covering `⌘I` Assistant (off by default, BYO LLM connection, drafts filters/SQL/dashboards/evaluators with Apply approval) and public AI docs (`https://cetra.sh/mcp`, `/llms.txt`, `npx @cetra-ai/cli init`).
     - FAQ (`CompareFaq`, `tone="raised"`, `id="mcp-faq-title"`): 3 questions (strictly read-only MCP guarantee, PAT auth & SHA-256 audit logging, public Docs MCP at `cetra.sh/mcp` vs your server's `/mcp` endpoint).
     - `<ClosingCta ref="solution-mcp-server-bottom" />` (`tone="ink"`).
4. `website/src/marketing/home/AgentEra.astro`:
   - In the right MCP card's `.card-links`, add `<Button href="/mcp-server/" variant="ghost">Explore MCP server →</Button>` alongside the existing docs links.
5. `website/scripts/og-image.mjs`:
   - Append the 4 solution cards to `CARDS` using `public/og/solution-<slug>.png` filenames:
     - `public/og/solution-coding-agents.png` (`eyebrow: "SOLUTION · CODING AGENTS"`, `title: "Coding-agent cost & trace tracking."`, `tagline: "Track Claude Code, Codex CLI, Gemini CLI and Copilot spend across your team."`, `domain: "cetra.sh/coding-agents"`)
     - `public/og/solution-opentelemetry.png` (`eyebrow: "SOLUTION · OPENTELEMETRY"`, `title: "OpenTelemetry-native LLM tracing."`, `tagline: "OTLP over HTTP & gRPC. GenAI, OpenInference and OpenLLMetry with zero lock-in."`, `domain: "cetra.sh/opentelemetry"`)
     - `public/og/solution-llm-evaluation.png` (`eyebrow: "SOLUTION · EVALUATION"`, `title: "Online LLM judges & experiments."`, `tagline: "Score live traffic with spend caps, cluster issues, test prompts and gate CI."`, `domain: "cetra.sh/llm-evaluation"`)
     - `public/og/solution-mcp-server.png` (`eyebrow: "SOLUTION · MCP SERVER"`, `title: "Debug production traces over MCP."`, `tagline: "Read-only Streamable HTTP MCP with SQL, trace search and issues for coding agents."`, `domain: "cetra.sh/mcp-server"`)
   - Run `pnpm --dir website exec node scripts/og-image.mjs --only solution-` so ONLY those 4 PNGs are written.
6. `website/scripts/llms-marketing.mjs` & `website/scripts/llms-marketing.test.mjs`:
   - Add a `Solutions` bullet to `buildLlmsIndexBlock` linking `/coding-agents/`, `/opentelemetry/`, `/llm-evaluation/`, and `/mcp-server/`, and a `### Solutions` subsection to `buildLlmsFullBlock` summarizing all 4 solution pages.
   - Update `llms-marketing.test.mjs` to assert all 4 solution URLs and pass `textProblems`.

### Tests

- `website/scripts/llms-marketing.test.mjs` verifies all 4 solution URLs in `buildLlmsIndexBlock` & `buildLlmsFullBlock` and passes `textProblems`.
- `website/scripts/check-marketing.mjs` validates all 4 solution pages (canonical, description `<= 160`, single `<h1>`, heading hierarchy, `/og/solution-*.png` built, zero banned words, lowercase `cetra`, `< 350 KB`, sitemap inclusion).

### Done when

- `pnpm --dir website exec node scripts/og-image.mjs --only solution-` writes all 4 `website/public/og/solution-*.png` files with zero modifications to existing PNGs.
- `pnpm --dir website run check` passes completely (`check-marketing: 27 pages ok`, `All internal links are valid.`, `llms-marketing.test.mjs` green).
- Verify `website/dist/mcp-server/index.html` exists and `website/dist/mcp/index.html` does NOT exist (zero collision with Worker `/mcp`).
- Verify `website/dist/coding-agents/index.html` contains `cost_total` (not `total_cost`) and links to all 14 coding-agent docs pages.

**Commit:** `website: add 4 solution landing pages, Footer column, OG cards and llms.txt entries`

---

## Phase 2 — Five New Migration Guides, Docs Cross-Links & Skill Reference Regeneration

**Goal:** Author 5 accurate, `D-W-6`/`D-W-14`/`D-W-15`-compliant migration guides (`from-langsmith`, `from-phoenix`, `from-helicone`, `from-braintrust`, `from-opik`), register them in `integrations/index.mdx` and `astro.config.mjs` sidebar, cross-link all 7 migration guides back to `/compare/<slug>/`, broaden `/integrations/` and `/compare/[slug]/` migration copy, update integration/SEO tests, and regenerate `skills/cetra/references/`.

**Edit:**
- `website/src/content/docs/docs/integrations/from-langsmith.mdx` (create)
- `website/src/content/docs/docs/integrations/from-phoenix.mdx` (create)
- `website/src/content/docs/docs/integrations/from-helicone.mdx` (create)
- `website/src/content/docs/docs/integrations/from-braintrust.mdx` (create)
- `website/src/content/docs/docs/integrations/from-opik.mdx` (create)
- `website/src/content/docs/docs/integrations/from-langfuse.mdx` (add `/compare/langfuse/` link under `## Next`)
- `website/src/content/docs/docs/integrations/from-laminar.mdx` (add `/compare/laminar/` link under `## Next`)
- `website/src/content/docs/docs/integrations/index.mdx` (add 5 single-line rows + 5 single-line `<LinkCard>`s under `## Migrating`)
- `website/astro.config.mjs` (add 5 sidebar items under `Migrating` — note: M4 already configured `starlightLinksValidator` to exclude `MARKETING_ROUTES` dynamically!)
- `website/src/pages/integrations.astro` (broaden lines 386, 435, and 437 so migration copy covers both OTLP-export and SDK migrations)
- `website/src/pages/compare/[slug].astro` (generalize `hasGuide` copy on lines 195–199 so `/compare/helicone/` and SDK migration guides read accurately)
- `website/src/marketing/data/integrations.test.mjs` (update line 55 `items.at(-1).title` from `"From Langfuse"` to `"From Opik"`)
- `website/src/marketing/lib/seo.test.mjs` (update `groups.size` from `136` to `141` and assert `from-phoenix` -> `"Migrate from Arize Phoenix to cetra"` and `from-langsmith`)
- `skills/cetra/references/integrations.md` (regenerated via `CETRA_DOCS_WRITE=1`)
- `skills/cetra/references/from-langfuse.md` (regenerated via `CETRA_DOCS_WRITE=1`)
- `skills/cetra/references/from-laminar.md` (regenerated via `CETRA_DOCS_WRITE=1`)

### Contracts & Strict Docs Rules

1. **Every new `.mdx` file MUST satisfy all docs checks:**
   - Frontmatter: `title: Migrating from <Name>` and `description: "..."` (`<= 160` chars!).
   - Every `python`, `py`, `ts`, `typescript`, `tsx`, `js`, or `javascript` code fence MUST have `{/* untested: <reason> */}` on the line directly above it (`check-samples.mjs`!). `bash` fences do not require a marker.
   - Zero banned terms per `check-terms.mjs`: NO `llmobs`, NO `Cetra`/`CETRA`, NO `seamless`/`blazing`/`effortless`/`powerful`/`simply`, NO bare lowercase `otel` outside backticks (write `OpenTelemetry`, `OTel`, or `OTLP`, and wrap URL segments like `` `/otel/v1/traces` `` and `` `/api/v1/private/otel` `` in backticks!), NO `on-prem`/`on-premise` (write `self-hosted`).
   - Zero performance claims (`D-W-14`!).
   - **Exact SDK env vars and imports:**
     - SDK env vars: `CETRA_API_KEY` and **`CETRA_BASE_URL`** (NOT `CETRA_URL`, which is CLI-only!). Use `<CETRA_URL>` only as a placeholder inside URL strings (matching `from-langfuse.mdx:24`).
     - OTLP env vars: `OTEL_EXPORTER_OTLP_ENDPOINT="<CETRA_URL>"` takes the **base URL** (e.g. `https://eu1.cetra.sh` or `http://localhost:8080`; OTLP/HTTP SDKs append `/v1/traces` automatically!). Only `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT` or explicit exporter constructors (`OTLPSpanExporter(endpoint="<CETRA_URL>/v1/traces")`) include `/v1/traces`!
     - Python SDK: `import cetra`, `cetra.init(instrument=[...])`, `@cetra.observe`.
     - TypeScript SDK: `import { init, observe, withSpan } from "@cetra-ai/sdk"` (there is NO `trace()` function!), `import { openai } from "@cetra-ai/sdk/openai"` (`openai(OpenAI)`), `import { langchain } from "@cetra-ai/sdk/langchain"` (`langchain(callbacksManager)`).
   - Only standard Markdown + Starlight `<Tabs>`/`<TabItem>` (supported by `scripts/markdown.mjs`).
   - End each guide's `## Next` section with a link to `/compare/<slug>/` (e.g., `[Compare cetra vs LangSmith](/compare/langsmith/): architecture, pricing and feature comparison.`) plus `/docs/tracing/inspecting-traces/` and `/docs/evaluation/online-evaluation-and-issues/`.

2. **Accurate technical migration paths for the 5 new guides:**
   - **`from-langsmith.mdx` (`Migrating from LangSmith`):**
     - Path A: Replace `LANGSMITH_TRACING` / `LANGCHAIN_TRACING_V2` with `cetra.init(instrument=["langchain"])` (Python) or `@cetra-ai/sdk` + `import { langchain } from "@cetra-ai/sdk/langchain"` (TypeScript) configured with `CETRA_API_KEY` and `CETRA_BASE_URL`.
     - Path B (existing OTel): If already using `LANGSMITH_OTEL_ENABLED=true`, set `OTEL_EXPORTER_OTLP_ENDPOINT="<CETRA_URL>"` (base URL) and `OTEL_EXPORTER_OTLP_HEADERS="Authorization=Bearer <SK_CETRA_KEY>"`.
     - Cover `## What carries over` and `## What changes` (datasets, evaluators, prompts, feedback scores).
   - **`from-phoenix.mdx` (`Migrating from Arize Phoenix`):**
     - Phoenix uses OpenInference over OTLP, which cetra normalizes natively!
     - Keep existing `openinference-instrumentation-*` packages and repoint `OTEL_EXPORTER_OTLP_ENDPOINT="<CETRA_URL>"` (base URL; or `OTLPSpanExporter(endpoint="<CETRA_URL>/v1/traces")` for HTTP / `:4317` for gRPC) with `Authorization: Bearer <SK_CETRA_KEY>`.
     - Cover `## What carries over` (OpenInference `llm.*`, `tool.*`, `retrieval.*`, sessions/users) and `## What changes`.
   - **`from-helicone.mdx` (`Migrating from Helicone`):**
     - Strictly aligned with `compare/helicone.json` and `helicone.mdx`: Helicone logs via an inline proxy (`oai.helicone.ai` / `ai-gateway.helicone.ai`) or `@helicone/async` (OpenLLMetry-based), and has no direct OTLP export of its own.
     - Path A (drop the proxy): Remove `base_url="https://oai.helicone.ai/v1"` and `Helicone-Auth` headers so calls go straight to the model provider, and add `cetra.init(instrument=["openai"])` (Python) or `@cetra-ai/sdk` + `import { openai } from "@cetra-ai/sdk/openai"` (TypeScript).
     - Path B (migrating off `@helicone/async` / OpenLLMetry): Point OpenLLMetry's OTLP/HTTP exporter at `OTEL_EXPORTER_OTLP_ENDPOINT="<CETRA_URL>"` (or `OTLPSpanExporter(endpoint="<CETRA_URL>/v1/traces")`) with `Authorization: Bearer <SK_CETRA_KEY>`.
     - Note that teams keeping Helicone's AI Gateway for routing/fallbacks can still observe calls in cetra via [Helicone gateway integration](/docs/integrations/helicone/).
   - **`from-braintrust.mdx` (`Migrating from Braintrust`):**
     - Path A (existing OTLP): If sending OpenTelemetry to Braintrust's `` `/otel/v1/traces` ``, set `OTEL_EXPORTER_OTLP_ENDPOINT="<CETRA_URL>"` (or `OTLPSpanExporter(endpoint="<CETRA_URL>/v1/traces")`) and `OTEL_EXPORTER_OTLP_HEADERS="Authorization=Bearer <SK_CETRA_KEY>"`.
     - Path B (Braintrust SDK): Replace `wrap_openai` / `init_logger` with `cetra.init(instrument=["openai"])` + `@cetra.observe` (Python) or `init(...)` + `openai(OpenAI)` + `observe()` / `withSpan()` from `@cetra-ai/sdk` (TypeScript).
     - Cover `## What carries over` and `## What changes` (BTQL -> SQL console/API/MCP, datasets, scorers, prompt environments).
   - **`from-opik.mdx` (`Migrating from Opik`):**
     - Path A (existing OTLP): If sending OpenTelemetry to Opik's `` `/api/v1/private/otel` ``, set `OTEL_EXPORTER_OTLP_ENDPOINT="<CETRA_URL>"` (or `OTLPSpanExporter(endpoint="<CETRA_URL>/v1/traces")` / gRPC `:4317`) with `Authorization=Bearer <SK_CETRA_KEY>`.
     - Path B (Opik SDK): Replace `track_openai` / `@opik.track` with `cetra.init(instrument=["openai"])` + `@cetra.observe` (Python) or `init(...)` + `openai(OpenAI)` + `observe()` / `withSpan()` from `@cetra-ai/sdk` (TypeScript).
     - Cover `## What carries over` and `## What changes` (OQL -> SQL, datasets, online rules, prompt library).

3. **`website/astro.config.mjs` sidebar update:**
   - Under `Migrating` sidebar items (alphabetical):
     - `{ label: "From Arize Phoenix", link: "/docs/integrations/from-phoenix/" }`
     - `{ label: "From Braintrust", link: "/docs/integrations/from-braintrust/" }`
     - `{ label: "From Helicone", link: "/docs/integrations/from-helicone/" }`
     - `{ label: "From Laminar", link: "/docs/integrations/from-laminar/" }`
     - `{ label: "From Langfuse", link: "/docs/integrations/from-langfuse/" }`
     - `{ label: "From LangSmith", link: "/docs/integrations/from-langsmith/" }`
     - `{ label: "From Opik", link: "/docs/integrations/from-opik/" }`
4. **`website/src/content/docs/docs/integrations/index.mdx`:**
   - Add all 5 single-line table rows (`| [From <Name>](/docs/integrations/from-<slug>/) | ✓ | ✓ | ... |`) and all 5 **single-line** `<LinkCard title="From <Name>" description="..." href="/docs/integrations/from-<slug>/" />` tags (attributes in exact `title`, `description`, `href` order on one line per `integrations.mjs:36-38`!) under `## Migrating` in alphabetical order (`From Arize Phoenix` through `From Opik`).
5. **`website/src/pages/integrations.astro` & `website/src/pages/compare/[slug].astro`:**
   - `integrations.astro`:
     - Line 386: `"Move traces from another observability tool to cetra over OpenTelemetry or the cetra SDK."`
     - Line 435: `title="Switching from another observability tool?"`
     - Line 437: `lede="Point your OpenTelemetry exporter at cetra or swap in the cetra SDK. Each guide covers what carries over and what changes."`
   - `compare/[slug].astro` (lines 195–199):
     - Generalize `hasGuide` copy to: `"Follow the migration guide to move your traces over OpenTelemetry or the cetra SDK, including what carries over and what changes."` (accurate for Helicone as well as OTLP-export tools!).
6. **Update tests & regenerate skill references:**
   - Update `website/src/marketing/data/integrations.test.mjs:55` -> `assert.equal(items.at(-1).title, "From Opik");`.
   - Update `website/src/marketing/lib/seo.test.mjs:146` -> `assert.equal(groups.size, 141);` and assert `from-phoenix` -> `"Migrate from Arize Phoenix to cetra"` and `from-langsmith` -> `"Migrate from LangSmith to cetra"`.
   - Run `CETRA_DOCS_WRITE=1 pnpm --dir website exec node scripts/skill-references.mjs` so `skills/cetra/references/{integrations,from-langfuse,from-laminar}.md` match the updated docs.

### Tests

- `website/src/marketing/data/integrations.test.mjs` verifies all 7 migration guides parse cleanly from `integrations/index.mdx`.
- `website/src/marketing/lib/seo.test.mjs` verifies `groups.size === 141` and sentence-case SEO titles on the new migration guides.
- `pnpm --dir website run check:content` runs `check-terms`, `check-samples`, `check-env-vars`, `check-integrations`, `check-screenshots`, `skill-references`, and `check-skill`.

### Done when

- `CETRA_DOCS_WRITE=1 pnpm --dir website exec node scripts/skill-references.mjs` runs cleanly.
- `pnpm --dir website run check` passes completely (`All internal links are valid.`, `skill-references` & `check-skill` green, all unit tests passing, `check-marketing` green).
- Verify `website/dist/compare/{langsmith,phoenix,helicone,braintrust,opik}/index.html` ALL automatically link to `/docs/integrations/from-<slug>/`!
- Verify `website/dist/docs/integrations/from-phoenix/index.html` contains `<title>Migrate from Arize Phoenix to cetra | cetra</title>` and links to `/compare/phoenix/`.

**Commit:** `website: add 5 migration guides, docs-to-compare links and regenerate skill references`
