# cetra.sh SEO, Comparison, Content & Conversion Design

Status: **Approved with user answers (2026-12-05).** Based on `origin/main` (`9c8dbf2`).

This design covers the SEO, AI-search (GEO), Core Web Vitals, clean-slate competitor comparison, editorial content, and customer conversion upgrade of `cetra.sh` (`website/`). Each milestone (§6) gets its own step-by-step plan in `docs/plans/website/` right before it starts.

It builds on and updates the existing marketing site design (`docs/website/00-design.md`) and website decisions (`D-W-1` through `D-W-30`).

---

## 1. Goals and Non-Goals

### Goals

1. **Capture high-intent organic search and AI-search traffic.** Rank for commercial comparison queries (`"<competitor> alternative"`, `"cetra vs <competitor>"`), integration/framework queries (`"<tool> tracing and observability"`, `"<coding agent> cost tracking"`), and architectural/benchmark queries, while ensuring AI search engines (ChatGPT, Claude, Perplexity, AI Overviews) retrieve accurate pricing, benchmarks, and comparisons directly from `cetra.sh`.
2. **Sell decisively against all 9 competitors.** Replace the disabled, generic comparison templates with deep, high-craft pages for all 9 competitors—leading with real operational differences, measured head-to-head benchmarks where we ran them, transparent cost breakdowns, and clear migration paths—while staying 100% factual, sourced, and faithful to cetra's direct, zero-fluff voice (`check-terms.mjs`, `check-marketing.mjs`, `AGENTS.md`).
3. **Convert visitors into Cloud signups, self-hosted installs, and enterprise conversations.** Eliminate dead-end high-intent surfaces (`/benchmarks/`, integration docs), provide a frictionless `/contact/` form backed by the site Worker with Cloudflare Email Routing and Cloudflare Turnstile, and attribute Cloud signups back to the marketing or docs surface that drove them.
4. **Protect Core Web Vitals and engineering hygiene.** Eliminate blank above-the-fold frames on interactive product embeds via SSR poster fallbacks, disable production `workers_dev` to prevent duplicate-host indexing, and derive every marketing benchmark, pricing, and integration number from single sources of truth verified in CI.
5. **Build a compounding content engine.** Introduce an engineering blog with RSS and four dedicated commercial solution pages for cetra's strongest differentiators.

### Non-Goals

- **No cookies, consent banners, or third-party marketing trackers on `cetra.sh`.** Analytics remains Cloudflare Web Analytics (dashboard-enabled, per `D-W-10`) plus clean `?ref=` attribution parameters on Cloud sign-up URLs. We do not expose the internal Tailnet PostHog instance (`D-TL-14`) to the public web.
- **No self-serve licence trial generator or 30-day trial promises.** Enterprise and self-hosted licence inquiries go through a general `/contact/` form; the stray `"A 30-day trial is available."` copy on `/pricing/` is removed.
- **No unmeasured head-to-head benchmark fabrication.** Head-to-head benchmark visuals on comparison pages cover only the three competitors actually measured in the reproducible harness (`langfuse`, `laminar`, `phoenix`, consistent with `D-W-29`). Comparisons against the remaining six competitors contrast architecture, stack complexity, capabilities, and documented pricing honestly without invented benchmark ratios.
- **No newsletter subscription system, customer case studies, or multi-language localization.** Customer stories wait until post-launch customers exist; the site remains English-only.
- **No changes to `cetra-server`, `cetra-storage`, `cetra-otel` normalizers, or `cetra-control` runtime code in this track.** Where `?ref=` signup attribution needs persistence inside `cetra-control`, we define the URL contract here and record the follow-up handoff separately.

---

## 2. Architecture & Contracts

All work lives inside the existing Astro + Starlight + Cloudflare Worker project (`website/`), plus targeted deploy/CI updates in `justfile`, `.github/workflows/docs-deploy.yml`, and regenerated agent-skill references in `skills/cetra/references/` (via `just docs-gen`), preserving the strict separation between the dark marketing design system and the Starlight documentation theme.

### 2.1 System Components

```
┌─────────────────────────────────────────────────────────────────────────┐
│                          cetra.sh (Cloudflare)                          │
│                                                                         │
│  Static Assets (Astro build)               Worker Script (no node_compat│
│  ├── Marketing pages (MarketingLayout)     ├── /mcp (docs MCP, D-AO-13) │
│  │   ├── / , /pricing/, /benchmarks/       └── POST /api/contact        │
│  │   ├── /self-hosting/, /security/            (validate, Turnstile     │
│  │   ├── /integrations/, /contact/, 404         siteverify, honeypot,   │
│  │   ├── /compare/ + 9 × /compare/<slug>/       CF rate-limit binding,  │
│  │   ├── /blog/ + /blog/<slug>/ + /rss.xml      send_email -> hello@)   │
│  │   └── /coding-agents/, /opentelemetry/,                              │
│  │       /llm-evaluation/, /mcp-server/                                 │
│  ├── Docs (Starlight, /docs/**)                                         │
│  │   ├── Head override (SEO <title>, OG, JSON-LD)                       │
│  │   ├── Footer override (contextual CTA bar on integration/migration)  │
│  │   └── Integration & migration docs (existing 136 + 5 new guides)     │
│  └── Machine-readable surface                                           │
│      ├── /sitemap-index.xml (excludes noindex)                          │
│      ├── /llms.txt & /llms-full.txt (docs + marketing summaries)        │
│      ├── /og/*.png (committed per-route social cards)                   │
│      └── /.well-known/security.txt                                      │
└─────────────────────────────────────────────────────────────────────────┘
            │                                        │
            ▼ (?ref=<surface>)                       ▼ (Cloudflare dashboard)
   app.cetra.sh/signup                    Cloudflare Web Analytics
   (existing control plane                (pageviews, referrers,
    + Tailnet PostHog)                     real-user LCP/INP/CLS)
```

### 2.2 Key Contracts

1. **Single Sources of Truth & Automated CI Gates**
   - Every benchmark figure across marketing metadata, homepage sections, `/benchmarks/`, and `/compare/*` derives from the single benchmark dataset (`benchmarks.json`) so headline numbers never drift (including the homepage meta description, search latency callouts, total benchmark count, and competitor ratios).
   - Pricing callouts (such as the free tier's included spans and scores) derive from the single pricing data module.
   - Coding-agent counts remain factually accurate across surfaces: **10** agents supported by `cetra agents setup`, **11** directory cards, and **14** total coding-agent docs pages.
   - Every indexable marketing route—including dynamically generated `/compare/<slug>/` and `/blog/<slug>/` pages, `/contact/`, and solution pages—is enumerated and validated by the post-build marketing check (canonical URL, `<meta description>` ≤ 160 chars, single `<h1>`, heading hierarchy, lowercase `cetra`, banned marketing words outside `<code>` blocks, valid internal links, existence of each page's declared `og:image` in built output, 350 KB page-weight budget, dark-mode opt-out, and sitemap inclusion). The custom `404.html` is validated separately at `dist/404.html` as a `noindex`, non-sitemap page.

2. **Search-Intent `<title>` Tags & Metadata Without Polluting Docs Content**
   - Integration docs pages keep short sidebar labels, concise `<h1>` headings, clean `.md` mirrors, clean MCP search titles, and untouched agent skill references (`skills/cetra/references/`).
   - A Starlight `Head` component override generates sentence-case, search-intent `<title>` tags for `/docs/integrations/*` (for example, `OpenAI tracing and observability | cetra`, `Claude Code cost tracking and tracing | cetra`, `Migrate from Langfuse to cetra | cetra`) while leaving frontmatter `title` and visible `<h1>` unchanged.
   - The homepage `<title>` expands to ~50 characters with primary commercial keywords (`cetra — open-source LLM and AI agent observability`).

3. **Structured Data (JSON-LD) Contract**
   - Marketing pages accept an optional typed JSON-LD payload in `MarketingLayout` matching visible content:
     - `/` → `Organization`, `WebSite`, `SoftwareApplication`, `FAQPage`.
     - `/pricing/` → `SoftwareApplication` with `Offer`s, `FAQPage`.
     - `/blog/<slug>/` → `BlogPosting` + `BreadcrumbList`.
     - `/compare/<slug>/`, `/benchmarks/`, solution pages → `WebPage` + `BreadcrumbList` (+ `FAQPage` where an FAQ exists).
   - Docs pages emit `TechArticle` + `BreadcrumbList` via the Starlight `Head` override.

4. **Open Graph & Per-Route Social Cards (Browser-Free CI)**
   - Starlight `Head` adds default Open Graph and Twitter Card tags (`summary_large_image`, dimensions, site name, alt text) to every `/docs/` page.
   - The offline Playwright OG-card generator script produces deterministic 1200×630 PNG social cards committed under `website/public/og/` for key marketing routes (homepage, benchmarks, pricing, self-hosting, security, integrations, contact, solution pages, each competitor comparison page, and each blog post). CI never downloads a browser and verifies that every page's declared `og:image` path exists in built output.

5. **Interactive Embed Progressive Enhancement (All 3 Homepage Embeds)**
   - Every live product embed on `/` (Hero trace view, Product Showcase, and Cost by feature card) renders an Astro-optimized static poster screenshot underneath the iframe with descriptive `alt` text (`marketing-trace-view.png`, `marketing-trace-page-coding.png` + showcase chapter shots, and `dashboard-custom.png` for Cost by feature).
   - Poster framing explicitly handles container aspect ratios (`object-fit: cover; object-position: top` inside the fixed-height stage, noting `dashboard-custom.png` shows the dashboard header and top panels as a zero-new-shot fallback before cross-fading to the single widget) so there is zero distortion or layout shift; showcase tab switches update the poster fallback while the iframe is not yet ready.
   - The above-the-fold Hero poster uses high fetch priority (`loading="eager"`, `fetchpriority="high"`) paired with `<link rel="preconnect">` to the demo origin; below-the-fold embeds lazy-load their poster. Once the iframe signals ready, it cross-fades cleanly over the poster.

6. **Top Navigation & Docs Cross-Link Contract**
   - Primary top navigation stays capped at **6 links** (`Product · Pricing · Integrations · Benchmarks · Compare · Docs`) so the shared docs header does not crowd Starlight's search bar at 1200–1360 px. `Blog`, `Self-hosting`, `Security`, `Contact`, and solution pages live in the Footer and contextual links across the homepage and docs.
   - Contextual conversion bars on `/docs/integrations/*` render through a Starlight component override (not MDX JSX components), keeping `.md` page mirrors and `skills/cetra/references/` completely free of marketing markup.
   - Any docs Markdown links pointing to marketing pages (such as migration guides linking back to `/compare/<slug>/` or `/contact/`) are explicitly allowed via `starlight-links-validator`'s `exclude` config.

7. **Production Host Lockdown & Deploy Contract**
   - `https://cetra.sh` is attached as a custom domain in Cloudflare, so production sets `workers_dev: false` (preventing duplicate-host indexing on `cetra-site.*.workers.dev`) while keeping `preview_urls: true` (where Cloudflare injects `X-Robots-Tag: noindex`).
   - The deploy recipe (`just docs-deploy`) is updated in lockstep so `main` deploys report `https://cetra.sh/` rather than failing on a missing `workers.dev` URL, while `pr-*` previews keep extracting their `workers.dev` preview URL.

8. **Signup Attribution Contract (`?ref=`)**
   - Every Cloud sign-up link across marketing pages, pricing cards/calculator, live embeds, and the docs header flows through a single URL helper that preserves existing query parameters (`?plan=pro&addons=teams`) and appends `ref=<surface>` (e.g., `hero`, `header`, `benchmarks-bottom`, `pricing-calc`, `compare-langfuse`, `docs-header`, `docs-integration`, `blog-<slug>`).
   - Live embed toast text preserves `D-W-30` (`"Try live demo →"`, opening in a new tab).

9. **Contact Form Endpoint Contract (`POST /api/contact`)**
   - Mounted in the `cetra-site` Cloudflare Worker alongside `/mcp` (only `/mcp` and `/api/contact` invoke the Worker; all other paths remain pure static assets). Keeps the Worker free of `nodejs_compat`.
   - Non-`POST` requests return `405 Method Not Allowed` with `Allow: POST`.
   - Accepts bounded JSON (`name`, `email`, optional `company`, `topic`: `self-hosted-licence` | `cloud-enterprise` | `security-review` | `general`, `message`, optional `cf-turnstile-response` token, plus hidden honeypot and submit-elapsed-ms check).
   - Enforces origin checks (`https://cetra.sh` in production; `localhost`/`127.0.0.1` in local dev; `pr-*-cetra-site.*.workers.dev` in PR previews) and per-IP rate limiting via a **Cloudflare Workers Rate Limiting binding** (`period: 60`, gracefully bypassed when unbound in unit tests/local dev).
   - **Canonical Cloudflare Turnstile verification:** On `/contact/`, renders the Turnstile managed widget (`data-action="contact"`) when `PUBLIC_TURNSTILE_SITE_KEY` is configured (forwarded in `.github/workflows/docs-deploy.yml` from the `docs-production` environment vars), retaining widget ID and resetting via `window.turnstile.reset(widgetId)` after each submission attempt. Server-side, when `env.TURNSTILE_SECRET` is set, calls `https://challenges.cloudflare.com/turnstile/v0/siteverify` (10 s timeout, fail-closed) verifying `success === true`, `action === "contact"`, and `hostname` in `env.TURNSTILE_HOSTNAMES` (declared as `"vars": { "TURNSTILE_HOSTNAMES": "cetra.sh" }` in `website/wrangler.jsonc` top-level config, which `previews: {}` does not inherit; production allowlist never contains `localhost`/`127.0.0.1`). When `TURNSTILE_SECRET` is unset (local dev/unconfigured preview), relies on honeypot + timing + origin check so local/preview testing still functions without blocking deploys; production requires `TURNSTILE_SECRET` configured via Wrangler secrets.
   - **Delivery:** Sends through Scaleway Transactional Email's HTTP API from `no-reply@cetra.sh` to `hello@cetra.sh`, with the submitter's address in `Reply-To` only and CR/LF stripped from every header value (D-W-37 replaced the first Cloudflare Email Routing `send_email` design, which cannot work while `cetra.sh`'s MX is Fastmail's). Without the `SCALEWAY_TEM_SECRET_KEY` secret (previews, local dev) it answers a dry run. Never logs email addresses, message payloads or keys. UI always displays copyable `hello@cetra.sh` as a fallback.

10. **GEO (`llms.txt` & `llms-full.txt`) Contract**
    - A post-build step (running in both `build` and `check`) appends concise, factual Markdown summaries of pricing, benchmarks, competitor comparisons, solution pages, and blog posts to `/llms.txt` and `/llms-full.txt`.
    - `/llms-small.txt` remains the compact docs index, and `/mcp` (`D-AO-13`) remains focused on documentation search.

11. **Clean-Slate Competitor Comparison Architecture (`/compare/` & `/compare/<slug>/`)**
    - Replaces the disabled single-template JSON rendering with a **two-layer content model** across all 9 competitors (`langfuse`, `phoenix`, `langsmith`, `braintrust`, `helicone`, `opik`, `langwatch`, `laminar`, `mlflow`):
      - **Layer 1 — Verified Fact Sheets:** Structured, sourced, dated JSON records checked in CI for staleness (`checkedOn`), required source URLs, and consistency with `benchmarks.json` (reconciling container counts such as Langfuse's 7 containers including AI gateway and Laminar's 7 containers including RabbitMQ and Valkey).
      - **Layer 2 — Per-Competitor Editorial Narrative:** Structured per-competitor narrative module validated by banned-word, lowercase-`cetra`, and freshness gates providing:
        1. A sharp, concrete positioning verdict highlighting the real architectural and operational trade-off.
        2. **Head-to-head benchmark visuals** pulled live from `benchmarks.json` for the 3 measured rivals (`langfuse`, `laminar`, `phoenix`)—covering sustained ingest, live visibility lag, 1M-span search, settled disk, idle memory, and cold restart—linked to reproduction scripts.
        3. **Architecture & Day-2 Operations diff** (containers, databases, upgrades, backups, memory/disk footprint).
        4. **Transparent Cost Comparison** using each vendor's actual documented billing model (span/unit tiers, per-seat + trace models, GB-based tiers with explicit 7.4 KiB/span payload-size note, request-based tiers, or self-hosted-only notes where no public cloud pricing exists, such as MLflow or undocumented Phoenix Cloud tiers—never fabricating missing vendor rates).
        5. **Open-by-default sourced capability table** (never buried in a collapsed `<details>`), honest "When to choose them / When to choose cetra", migration path CTA, and competitor-specific FAQ with `FAQPage` JSON-LD.
    - Links to `/compare/langfuse/`, `/compare/laminar/`, and `/compare/phoenix/` also appear contextually from the homepage `Speed` section and `/benchmarks/`.

12. **Blog, Solution Pages & Migration Guides Contract**
    - Blog posts live in a dedicated Astro content collection separate from Starlight's `docs` collection (so Starlight's `NOT_RELEASED` banner and docs sidebar never leak onto blog posts), rendered with `MarketingLayout`, syntax highlighting, reading time, TOC, `BlogPosting` + `BreadcrumbList` JSON-LD, tailored per-post OG cards, and an Astro XML RSS endpoint (`/rss.xml`, zero extra dependencies). Blog prose is validated for banned words and lowercase `cetra` (skipping code blocks).
    - Solution pages (`/coding-agents/`, `/opentelemetry/`, `/llm-evaluation/`, `/mcp-server/`) reuse the marketing design system and data sources; `/mcp-server/` intentionally avoids colliding with the Worker's `/mcp` endpoint.
    - New migration guides in `/docs/integrations/` (`from-langsmith`, `from-phoenix`, `from-helicone`, `from-braintrust`, `from-opik`) each have one row and LinkCard in `integrations/index.mdx` (passing `check-integrations.mjs` and `integrations.mjs`, with `just docs-gen` run to regenerate `skills/cetra/references/`), accurately documenting real OTLP/OpenInference/OpenLLMetry switch paths (`from-helicone` documents moving off the Helicone proxy / redirecting `@helicone/async` OpenLLMetry OTLP spans, consistent with `compare/helicone.json` and `helicone.mdx`).

---

## 3. Decisions and Trade-Offs (Settled with User)

| # | Decision | Rationale | Rejected Alternatives & Why |
|---|---|---|---|
| **D1** | **Cloudflare Web Analytics + `?ref=` signup attribution** (reaffirms `D-W-10`) | Zero cookies, zero GDPR banner, free real-user Core Web Vitals (LCP/INP/CLS), and keeps Tailnet PostHog (`D-TL-14`) private. | *Exposing PostHog publicly / adding `posthog-js`*: new public infra, client bundle overhead, violates `D-W-10` & `D-TL-14`. |
| **D2** | **Clean-slate two-layer redesign for all 9 competitors, integrating real benchmarks where measured** | Captures the full `"alternative"` / `"vs"` commercial search market with sharp positioning backed by architecture, cost, and benchmark proof. | *Re-enabling old `_compare/` as-is*: generic, hides facts in `<details>`, omits benchmarks. *Doing only 4–5 rivals*: leaves search traffic uncaptured. |
| **D3** | **General `/contact/` form via Worker (`send_email` to `hello@cetra.sh`, Turnstile + `siteverify`, CF Rate Limiting), no trial format** | Removes `mailto:` friction for B2B buyers, matches no-trial decision (and removes stray 30-day trial sentence from `/pricing/`), stays cookie-free and static for all other routes. | *Raw `mailto:` only*: broken UX on Linux/webmail. *In-memory rate limit*: resets per isolate. *Third-party form SaaS*: external scripts/cookies. |
| **D4** | **SEO `<title>` tags for integration docs via Starlight `Head` override (sentence case)** | Captures search intent (`"OpenAI tracing and observability"`) across all 136+ integration/migration docs without mutating `<h1>`, `.md` mirrors, MCP titles, or `skills/cetra/references/`. | *Editing frontmatter `title:` across 136 MDX files*: bloats visible `<h1>`s, pollutes MCP/skill titles, high maintenance churn. |
| **D5** | **Committed per-route OG cards generated offline via Playwright** | Tailored 1200×630 previews for all marketing routes with zero new npm dependencies and zero browser downloads in CI. | *Build-time Satori + Resvg*: new dependencies and CSS parity burden. *Single `/og.png`*: weak social CTR on benchmarks/comparisons. |
| **D6** | **Introduce `/blog/` (+ `/rss.xml`) and 4 solution pages under marketing layout** | Supersedes `00-design.md` §1's initial non-goal on blogs. Engineering writeups drive backlinks and HN/Reddit traffic; solution pages convert commercial intent. | *Putting articles inside `/docs/`*: mixes storytelling with reference docs and strips marketing layout. |
| **D7** | **SSR poster screenshots underneath all 3 homepage `<LiveEmbed>` instances** | Fixes LCP, ensures crawlers/bots/adblockers see real product UI, and reuses maintained screenshots without losing inline interactivity. | *Iframe-only*: blank hero box during boot, poor LCP, invisible to bots. *Static images only*: loses interactive demo value. |
| **D8** | **Disable `workers_dev` now + update `just docs-deploy main`; cap top nav at 6 links; `/mcp-server/` route** | Prevents duplicate-host indexing now that `cetra.sh` custom domain is attached; prevents docs header crowding at 1200–1360 px; preserves `/mcp` Worker endpoint (`D-AO-13`). | *Leaving `workers_dev: true`*: risks `.workers.dev` indexing. *7+ nav links*: crowds docs header. |
| **D9** | **Brand & security details** | Footer updated to `© 2026 cetra`; `D-W-30` `"Try live demo →"` toast preserved; `/security/` lists Hetzner EU, OVH US, Cloudflare, and Stripe with DPA on request; `/.well-known/security.txt` uses `security@cetra.sh` (matching `troubleshooting-and-support.mdx`). | *Leaving personal handle in footer*: looks less commercial for enterprise SSO/SCIM buyers. |

---

## 4. Amendments to Existing Docs & Decisions

When implemented, this design updates:
- `docs/website/00-design.md` §1 (supersedes the "no blog" and "no forms on cetra.sh" non-goals; updates comparison architecture and top-nav budget).
- `docs/mvp-decisions.md` (adds track-W decisions for clean-slate comparisons, contact form with Turnstile + Email Routing, blog, solution pages, integration `<title>` strategy, and `llms.txt` marketing coverage; preserves `D-W-10`, `D-W-29`, and `D-W-30`; clarifies `D-W-14` stays in force for `/docs/` while marketing, `/compare/*`, and `/blog/*` may cite `benchmarks.json` per `D-W-29`).

---

## 5. Operator Deployment Notes (Post-Merge)

When deploying the finished branch to Cloudflare production:
1. Set the `cetra-site` Worker secrets `SCALEWAY_TEM_SECRET_KEY` (a Scaleway IAM key limited to `TransactionalEmailEmailApiCreate` on the TEM project) and `SCALEWAY_TEM_PROJECT_ID` with `wrangler secret put`, with `cetra.sh` a verified Transactional Email domain (D-W-37).
2. Create a Managed Cloudflare Turnstile widget for `cetra.sh` (plus `localhost`/`127.0.0.1` for local dev), set `PUBLIC_TURNSTILE_SITE_KEY` in the GitHub `docs-production` environment vars (already forwarded by `.github/workflows/docs-deploy.yml`), and store `TURNSTILE_SECRET` via `wrangler secret put TURNSTILE_SECRET` (`TURNSTILE_HOSTNAMES=cetra.sh` is declared in `website/wrangler.jsonc`).
3. Confirm Cloudflare Web Analytics is enabled for `cetra.sh` in the Cloudflare dashboard (`D-W-10`).
4. In `cetra-control`, persist incoming `?ref=` query parameters on `/signup` into PostHog org-creation events.

---

## 6. Milestones

Each milestone is sized to one cohesive capability (~3–6 phases when planned). Execute M1a → M1b → M2 → M3; M4 and M5 can run in parallel once M3 completes (or M4 alongside M3 where non-overlapping, merged sequentially).

### M1a — Technical SEO, Metadata, Structured Data, OG Cards & `llms.txt`
- **Delivers:**
  - Data-derived headline numbers across homepage meta description, `Chapters`, `ProofStrip`, `Hero`, `CloudOrSelfHost`, `Faq`, and `/benchmarks/` (fixing stale `27×`, `100 MiB`, `19 ms` figures, reconciling `Faq`'s coding-agent one-command setup list with all 10 `cetra agents setup` agents, and deriving counts/prices from `benchmarks.json` and `pricing.mjs`).
  - Expanded homepage `<title>` and sentence-case search-intent `<title>` tags for all integration/migration docs via a Starlight `Head` override (without touching visible `<h1>`s or `skills/cetra/references/`).
  - Default Open Graph and Twitter Card tags across all `/docs/` pages, plus a Playwright-based offline generator committing tailored 1200×630 OG cards for the primary marketing routes and CI verification that every route's declared `og:image` exists.
  - JSON-LD structured data on marketing pages (`Organization`, `WebSite`, `SoftwareApplication`, `Offer`, `FAQPage`, `BreadcrumbList`) and docs pages (`TechArticle`, `BreadcrumbList`).
  - Post-build extension of `/llms.txt` and `/llms-full.txt` (running in both `build` and `check`) with concise marketing summaries of pricing, benchmarks, and product capabilities.
- **Depends on:** Current `origin/main` (`9c8dbf2`).
- **Leaves out:** `<LiveEmbed>` posters and site hygiene (M1b), attribution/contact form (M2), comparisons (M3), blog (M4), solution pages (M5).

### M1b — Core Web Vitals (`LiveEmbed` Posters), Site Hygiene & Host Lockdown
- **Delivers:**
  - SSR static poster screenshots with explicit `alt` text and aspect-safe framing underneath all three homepage `<LiveEmbed>` instances (high-priority hero poster + demo origin preconnect; lazy below-the-fold posters; tab-switch poster fallback on the product showcase; `dashboard-custom.png` for the Cost by feature card).
  - Custom branded 404 page (disabling Starlight's default `/404` route and validating `dist/404.html` as a `noindex`, non-sitemap page in the marketing check).
  - Site hygiene: `Benchmarks` promoted to top navigation (within the 6-link budget), deduplication of hidden links on `/integrations/`, PNG/Apple touch icons, removal of the unused legacy `Compare.astro` component, and marketing banned-word scanning updated to ignore `<code>` blocks.
  - Production `workers_dev: false` lockdown + `just docs-deploy main` custom-domain URL output update (keeping `pr-*` preview URL parsing intact).
- **Depends on:** M1a.
- **Leaves out:** Conversion CTAs and contact form (M2), comparisons (M3), blog (M4), solution pages (M5).

### M2 — Conversion Funnel, Attribution & Contact Form
- **Delivers:**
  - Unified `?ref=<surface>` attribution helper applied to every Cloud sign-up link across marketing pages, pricing cards/calculator, live embeds, and the docs header.
  - Conversion CTAs on dead-end surfaces: closing and mid-page CTAs on `/benchmarks/`, and a Starlight component-override conversion bar on `/docs/integrations/*` (keeping `.md` mirrors and skill references clean).
  - Dedicated `/contact/` page (with Cloudflare Turnstile widget support + copyable `hello@cetra.sh`), `.github/workflows/docs-deploy.yml` env forwarding for `PUBLIC_TURNSTILE_SITE_KEY`, `website/wrangler.jsonc` top-level `"vars": { "TURNSTILE_HOSTNAMES": "cetra.sh" }`, and Worker-backed `POST /api/contact` endpoint (with canonical Turnstile `siteverify`, honeypot + timing, Cloudflare Rate Limiting binding, origin checks for prod/dev/preview, `405` handling, privacy-safe logging, and Cloudflare Email Routing `send_email` delivery with preview dry-run behavior) replacing raw `mailto:` CTAs across Pricing, Self-hosting, Security, Calculator, and Footer.
  - Removal of `"A 30-day trial is available."` on `/pricing/`, updated footer copyright (`© 2026 cetra`), `/security/` sub-processors (Hetzner EU, OVH US, Cloudflare, Stripe) + DPA on request, and `/.well-known/security.txt` using `security@cetra.sh`.
- **Depends on:** M1a and M1b.
- **Leaves out:** Persisting `?ref=` inside `cetra-control`, comparisons (M3), blog (M4), solution pages (M5).

### M3 — Clean-Slate Competitor Comparisons (All 9 Competitors)
- **Delivers:**
  - Completely redesigned `/compare/` hub and 9 deep, high-craft `/compare/<slug>/` pages (`langfuse`, `phoenix`, `langsmith`, `braintrust`, `helicone`, `opik`, `langwatch`, `laminar`, `mlflow`), dynamically registered in routes, sitemap, top nav (reaching the 6-link cap), benchmark/homepage cross-links, and `llms.txt`.
  - Two-layer content model (re-verified sourced fact sheets reconciled with `benchmarks.json` container counts + structured per-competitor editorial narratives) featuring: sharp positioning verdicts, embedded head-to-head benchmark visuals from `benchmarks.json` for Langfuse/Laminar/Phoenix, architecture & day-2 ops diffs, vendor-accurate cost comparisons, open-by-default sourced capability tables, honest decision criteria, migration CTAs, comparison FAQs (`FAQPage` JSON-LD), and tailored per-competitor OG cards.
- **Depends on:** M1a, M1b, and M2.
- **Leaves out:** Running new live benchmark suites for the 6 unmeasured competitors; the 5 new migration guides (M5).

### M4 — Engineering Blog & Distribution Engine
- **Delivers:**
  - Marketing `/blog/` index and `/blog/<slug>/` article system in a dedicated Astro content collection (isolated from Starlight's `docs` collection and `NOT_RELEASED` banner), with reading time, TOC, syntax highlighting, `BlogPosting` + `BreadcrumbList` JSON-LD, tailored per-post OG cards, conversion CTAs, dynamic route/sitemap/CI validation, and `/llms.txt` integration.
  - Native Astro XML RSS feed (`/rss.xml`) with `<head>` discovery.
  - Four launch engineering/SEO articles grounded in real repository work:
    1. Reproducible 1M-span benchmark report (cetra vs Langfuse, Laminar, Phoenix).
    2. Architecture deep-dive: replacing 7 containers with one single-binary Rust engine (86.7 MiB idle RAM, custom columnar storage, trigram search).
    3. Tracking Claude Code, Codex CLI, and Copilot spend across an engineering team.
    4. OpenTelemetry GenAI vs OpenInference vs OpenLLMetry (and migrating from Langfuse without rewriting SDK calls).
- **Depends on:** M1a, M1b, and M2.
- **Leaves out:** Newsletter signups, commenting, or customer stories.

### M5 — High-Intent Solution Pages & Expanded Migration Guides
- **Delivers:**
  - Four commercial solution landing pages (`/coding-agents/`, `/opentelemetry/`, `/llm-evaluation/`, `/mcp-server/`) with tailored visuals/proof, JSON-LD, per-route OG cards, conversion CTAs, footer/cross-page links, and `llms.txt` summaries.
  - Five new migration guides in `/docs/integrations/` (`from-langsmith`, `from-phoenix`, `from-helicone` covering proxy/`@helicone/async` OpenLLMetry migration, `from-braintrust`, `from-opik`), registered in `integrations/index.mdx` and `astro.config.mjs` sidebar (broadening `/integrations/`'s migration heading), regenerated in `skills/cetra/references/` via `just docs-gen`, allowed via `starlight-links-validator` exclusions where linking back to `/compare/<slug>/`, and cross-linked bidirectionally from M3's comparison pages.
- **Depends on:** M1a, M1b, M2, and M3.
- **Leaves out:** New Rust normalizer code for non-OTLP proprietary protocols.
