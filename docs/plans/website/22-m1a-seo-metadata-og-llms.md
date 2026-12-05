# M1a: Technical SEO, Metadata, Structured Data, OG Cards & `llms.txt`

This plan implements Milestone **M1a** of `docs/website/01-seo-growth-design.md`: replacing stale hardcoded benchmark/pricing/agent numbers with single-source derivations, expanding the homepage `<title>`, adding sentence-case SEO `<title>` tags and default Open Graph + JSON-LD to all Starlight docs via a `Head` override, adding JSON-LD structured data to all marketing pages, generating tailored per-route 1200×630 OG cards with CI existence checks, and extending `/llms.txt` and `/llms-full.txt` with live marketing summaries.

## Prerequisites

- Base branch: `seo-growth` in `.claude/worktrees/seo-growth` (branched from `origin/main` `9c8dbf2`, with `docs/website/01-seo-growth-design.md` committed).
- `pnpm --dir website run check` passes cleanly at baseline.
- Playwright Chromium is installed locally for Phase 3's offline OG image generation (`pnpm --dir website exec node scripts/og-image.mjs`).

## Read first

- `docs/website/01-seo-growth-design.md` (§2.2 items 1–4, 10; §6 M1a)
- `website/src/marketing/layouts/MarketingLayout.astro`
- `website/src/marketing/data/benchmarks.mjs` and `website/src/marketing/data/benchmarks.json`
- `website/src/marketing/data/pricing.mjs`
- `website/src/marketing/data/compare.mjs` (`textProblems`)
- `website/scripts/og-image.mjs`
- `website/scripts/check-marketing.mjs` and `website/scripts/check-marketing.test.mjs`
- `website/astro.config.mjs` and `website/package.json`

## What it is, and what it is not

- **In scope:** Single-source benchmark/pricing/FAQ derivations, `MarketingLayout` SEO/OG/JSON-LD props, `src/marketing/lib/seo.mjs` + tests, Starlight `src/components/Head.astro` override (integration SEO `<title>`, docs `og:image`, docs `TechArticle` + `BreadcrumbList` JSON-LD), per-route OG cards under `website/public/og/*.png` + `check-marketing.mjs` OG path check, and `scripts/llms-marketing.mjs` post-build extension.
- **Out of scope:** `<LiveEmbed>` SSR posters, custom 404, `workers_dev: false`, top-nav changes (M1b); `?ref=` attribution, `/contact/` form, `/benchmarks/` CTAs (M2); `/compare/*` (M3); `/blog/*` (M4); solution pages and migration guides (M5).

## Decisions this plan relies on

| ID | Summary |
|---|---|
| `01-seo-growth-design` D4 | SEO `<title>` tags for integration docs via Starlight `Head` override in sentence case; frontmatter `title` / `<h1>` / `.md` / `skills/cetra/references/` stay untouched |
| `01-seo-growth-design` D5 | Committed per-route OG cards generated offline via Playwright; CI verifies each page's actual `og:image` exists without downloading a browser |
| `D-W-14` / `D-W-29` | Marketing pages derive measured numbers strictly from `benchmarks.json`; `/docs/` prose keeps no performance claims |
| `D-W-19` / `D-AO-13` | Extend `/llms.txt` and `/llms-full.txt` post-build; keep `/llms-small.txt` compact and `/mcp` docs-only |

## Versions

No new npm or Cargo dependencies.

## Phase dependency graph

```
Phase 1 (Data-derived copy, FAQ data, MarketingLayout props)   ‖   Phase 4 (llms-marketing.mjs + package.json)
        │
        ▼
Phase 2 (seo.mjs + JSON-LD + Starlight Head.astro override)
        │
        ▼
Phase 3 (Per-route OG cards + check-marketing.mjs OG path check)
```

Phases 1 and 4 touch strictly disjoint files and run in parallel. Phase 2 depends on Phase 1 (`MarketingLayout.astro` props and `faq.mjs`). Phase 3 depends on Phase 2 (`Head.astro` and marketing pages).

---

## Phase 1: Data-derived headline numbers, shared FAQ data, and `MarketingLayout` SEO props

**Goal:** Derive all marketing benchmark/pricing/FAQ figures from single sources of truth, expand the homepage `<title>`, and add `ogImage`, `ogAlt`, and `jsonLd` props to `MarketingLayout`.

**Edit:**
- `website/src/marketing/layouts/MarketingLayout.astro`
- `website/src/marketing/data/faq.mjs` (new)
- `website/src/marketing/data/faq.test.mjs` (new)
- `website/src/pages/index.astro`
- `website/src/marketing/home/Hero.astro`
- `website/src/marketing/home/ProofStrip.astro`
- `website/src/marketing/home/Chapters.astro`
- `website/src/marketing/home/CloudOrSelfHost.astro`
- `website/src/marketing/home/Faq.astro`
- `website/src/marketing/pricing/PricingFaq.astro`
- `website/src/pages/benchmarks/index.astro`

**Contracts:**

In `website/src/marketing/layouts/MarketingLayout.astro`:
```ts
interface Props {
  /** The page title without the site name; the home page passes "cetra". */
  title: string;
  /** One sentence, at most 160 characters (checked by check-marketing.mjs). */
  description: string;
  /** The route with a trailing slash, e.g. "/pricing/". */
  route: string;
  /** Site-relative OG image path, e.g. "/og/benchmarks.png". Defaults to "/og.png". */
  ogImage?: string;
  /** Alt text for the OG image. Defaults to "cetra: LLM observability you run yourself." */
  ogAlt?: string;
  /** Optional JSON-LD object or array of objects emitted in <head>. */
  jsonLd?: Record<string, unknown> | Record<string, unknown>[];
}
```
- `ogImage` defaults to `"/og.png"`; `ogAlt` defaults to `"cetra: LLM observability you run yourself."`.
- Homepage `fullTitle`: `"cetra — open-source LLM and AI agent observability"` (50 chars) when `title === "cetra"`, else `` `${title} · cetra` ``.
- `ogImageUrl = new URL(ogImage, SITE_URL).href`.
- Emit `<meta property="og:image" content={ogImageUrl} />`, `<meta property="og:image:alt" content={ogAlt} />`, plus `<meta name="twitter:title" content={fullTitle} />`, `<meta name="twitter:description" content={description} />`, and `<meta name="twitter:image" content={ogImageUrl} />`.
- When `jsonLd` is defined, serialize safely (`JSON.stringify(jsonLd).replaceAll("<", "\\u003c")`) into `<script type="application/ld+json" is:inline set:html={serializedJsonLd} />`.

In `website/src/marketing/data/faq.mjs`:
```js
/**
 * @typedef {{ question: string, answerText: string, link?: { label: string, href: string } }} FaqItem
 */

/**
 * Returns the 7 homepage FAQ items with live benchmark figures interpolated.
 * @param {import("./benchmarks.mjs").Benchmarks} b
 * @returns {FaqItem[]}
 */
export function homeFaqItems(b) { ... }

/** @type {readonly FaqItem[]} */
export const PRICING_FAQ = [ ... ];
```
- `answerText` is clean plain text used for both JSON-LD (`FAQPage`) and the visible `<p class="muted">` paragraph; when `link` is present, the component renders `{" "}<a href={item.link.href}>{item.link.label}</a>` after `answerText`.
- For the coding-agents FAQ item in `homeFaqItems(b)`, list all 10 `cetra agents setup` agents accurately:
  `Yes. Claude Code, Codex, Gemini CLI, GitHub Copilot, Qwen Code, Pi, OpenClaw, OpenCode, Goose and Oh My Pi send their traces to cetra, and all 10 are supported by cetra agents setup (writing config or printing the setup lines; Codex also asks you to trust its hook once). You see API-equivalent cost per person, and per repository and branch where the agent reports them.` with link `{ label: "Set up Claude Code", href: "/docs/integrations/claude-code/" }`.

**Steps:**
1. Update `MarketingLayout.astro` with the props, expanded homepage `<title>`, explicit `twitter:*` tags, and XSS-safe JSON-LD emission.
2. Create `website/src/marketing/data/faq.mjs` containing `homeFaqItems(b)` and `PRICING_FAQ` (preserving the exact truthful wording of the existing 7 home FAQs and 5 pricing FAQs, with the coding-agent item updated as specified above).
3. Create `website/src/marketing/data/faq.test.mjs` reusing `textProblems` from `../data/compare.mjs` to assert 7 home items, 5 pricing items, non-empty `question`/`answerText`, zero `textProblems`, and all 10 coding-agent names present in the coding-agent FAQ.
4. Update `website/src/marketing/home/Faq.astro` and `website/src/marketing/pricing/PricingFaq.astro` to render from `homeFaqItems(b)` and `PRICING_FAQ`.
5. Update `website/src/pages/index.astro` to compute `description` from `loadBenchmarks()` with strict-TS guards:
   - `const ingestLead = lead(findResult(b, "ingest-rate")); if (!ingestLead) throw new Error("index: missing ingest lead");`
   - `const idle = findResult(b, "idle-memory");`
   - `` `Open-source LLM observability in one Rust binary. ${Math.floor(ingestLead.ratio)}× faster ingest, ${formatEntry(idle.values.cetra, idle.unit)} RAM, zero ClickHouse or Redis. Self-host free or use cetra Cloud.` `` (143 chars ≤ 160).
6. Update `website/src/marketing/home/Hero.astro` line 32 to import `formatUnits, PLANS` from `../data/pricing.mjs` and render `${formatUnits(PLANS[0].includedUnits)} free spans and scores a month · No credit card`.
7. Update `website/src/marketing/home/ProofStrip.astro` line 11 from `"Sub-30 ms search, automatic issue grouping, and LLM judges."` to `"Sub-20 ms search, automatic issue grouping, and LLM judges."`.
8. Update `website/src/marketing/home/Chapters.astro`:
   - Import `findResult, formatEntry, loadBenchmarks` from `../data/benchmarks.mjs`.
   - Compute `const searchMs = formatEntry(findResult(b, "search-python").values.cetra, "ms");` (→ `13.9 ms`).
   - Replace hardcoded `19 ms` on line 23 with `` `Search 1M spans in ${searchMs}, write SQL, or ask.` `` and line 84 `"sub-30 ms search"` with `"sub-20 ms search"`.
9. Update `website/src/marketing/home/CloudOrSelfHost.astro` lines 45–46 to import `formatMoney, formatUnits, PLANS` from `../data/pricing.mjs` and render `${formatUnits(PLANS[0].includedUnits)} free spans and scores a month` and `Paid plans from ${formatMoney(PLANS[1].priceMonthly)} a month`.
10. Update `website/src/pages/benchmarks/index.astro`:
    - Keep the existing H1 wording style while deriving its factor: `` `One binary, ${Math.floor(ingestLead.ratio)}× the ingest of the usual stack.` `` (narrowing `ingestLead` with a throw guard).
    - Derive `HERO_PROFILES` (`all`, `langfuse`, `laminar`, `phoenix`) dynamically from `loadBenchmarks()` using exact result IDs:
      - `"ingest-rate"` (cetra vs langfuse/laminar/phoenix)
      - `b.visibilitySweep` at `b.visibilitySweep.defaultRate` (1,500 spans/s; cetra vs langfuse/laminar)
      - `"search-phrase"` (the `"machine learning"` 1M-span phrase search; cetra vs langfuse/laminar, noting Phoenix timed out)
      - `"disk"` (settled disk on 1M spans)
      - `"concurrent-throughput"` (4-user throughput; cetra vs phoenix)
      - `"restore"` (1M-span cold restart; cetra vs phoenix)
    - Narrow every `Value.value` and sweep point `ms` via a small local helper (`mustVal(result, id): number`, `mustSweepMs(id): number`) so `astro check` (`strict: true`) passes with zero errors.
    - Formatting rule: use `formatRatio(ratio)` for single-competitor profile ratios (e.g. `40.3×`, `80.6×`, `268×`, `3,079×`, `8,411×`), `Math.floor(minRatio)`–`Math.round(maxRatio)` for the `all` profile integer ranges (e.g. `40× – 268×`, `26× – 40×`, `10× – 28×`), and `formatValue` / `formatSweepDuration` for the detail text.

**Tests:**
- `pnpm --dir website exec node --test src/marketing/data/faq.test.mjs`
- `pnpm --dir website run check`

**Done when:**
- `pnpm --dir website exec biome check .`
- `pnpm --dir website run check`

**Commit:** `website: derive marketing metrics from data and add layout SEO props`

---

## Phase 4 (parallel with Phase 1): Extended `llms.txt` & `llms-full.txt` marketing summaries (GEO)

**Goal:** Append concise, live-data Markdown summaries of cetra's pricing, benchmarks, self-hosting, security, and integrations to `dist/llms.txt` and `dist/llms-full.txt` after build.

**Edit:**
- `website/scripts/llms-marketing.mjs` (new)
- `website/scripts/llms-marketing.test.mjs` (new)
- `website/package.json`

**Contracts:**

In `website/scripts/llms-marketing.mjs`:
```js
export const MARKER = "<!-- cetra:marketing-summary -->";

/**
 * Builds the concise index section appended to dist/llms.txt (links + key facts).
 * @param {{ benchmarks: any, plans: any[], teamsAddon: any, selfHosted: any, overagePer100k: number, integrationCount: number }} data
 * @returns {string}
 */
export function buildLlmsIndexBlock(data) { ... }

/**
 * Builds the detailed Markdown section appended to dist/llms-full.txt (full pricing table,
 * headline benchmark medians with date/machine/reproduce URL, self-hosting & security facts).
 * @param {{ benchmarks: any, plans: any[], teamsAddon: any, selfHosted: any, overagePer100k: number, integrationCount: number }} data
 * @returns {string}
 */
export function buildLlmsFullBlock(data) { ... }

/**
 * Appends `block` after `MARKER` to `content`, replacing any prior marked block so re-runs are idempotent.
 * @param {string} content
 * @param {string} block
 * @returns {string}
 */
export function appendOrReplace(content, block) { ... }
```
- `integrationCount` MUST exclude `MIGRATING_GROUP`: `loadIntegrations().filter((i) => i.group !== MIGRATING_GROUP).length` (80, matching `/` and `/integrations/`).
- Updates `dist/llms.txt` and `dist/llms-full.txt` in place; leaves `dist/llms-small.txt` untouched.
- Reuse `textProblems` from `../src/marketing/data/compare.mjs` in tests to assert zero banned marketing words and lowercase `cetra`.

**Steps:**
1. Create `website/scripts/llms-marketing.mjs` implementing `buildLlmsIndexBlock`, `buildLlmsFullBlock`, `appendOrReplace`, and `main()` (exits 1 if `dist/llms.txt` or `dist/llms-full.txt` is missing), guarded with `if (import.meta.main) { process.exitCode = main(); }` so importing it from tests never executes `main()`.
2. Create `website/scripts/llms-marketing.test.mjs` testing:
   - `appendOrReplace` appends cleanly when marker absent and replaces idempotently on repeated calls.
   - `buildLlmsIndexBlock` includes links to `/pricing/`, `/benchmarks/`, `/self-hosting/`, `/security/`, `/integrations/` and `80` integrations.
   - `buildLlmsFullBlock` includes all Cloud plans (`Free`, `Starter`, `Pro`, `Teams add-on`), self-hosted MIT details, headline benchmark numbers from `loadBenchmarks()`, and produces `[]` from `textProblems`.
3. Update `website/package.json` `build` and `check` scripts to run `&& node scripts/llms-marketing.mjs` right after `node scripts/docs-index.mjs` (and before `node scripts/check-marketing.mjs` in `check`).

**Tests:**
- `pnpm --dir website exec node --test scripts/llms-marketing.test.mjs`
- `pnpm --dir website run check`

**Done when:**
- `pnpm --dir website exec biome check .`
- `pnpm --dir website run check`
- Verify `dist/llms.txt` and `dist/llms-full.txt` contain `<!-- cetra:marketing-summary -->` and live benchmark/pricing sections while `dist/llms-small.txt` is unchanged.

**Commit:** `website: append live pricing and benchmark summaries to llms.txt`

---

## Phase 2 (depends on Phase 1): JSON-LD structured data & Starlight `Head.astro` SEO override

**Goal:** Add JSON-LD structured data to all marketing and docs pages, add default Open Graph image metadata to all `/docs/` pages, and generate sentence-case search-intent `<title>` tags for `/docs/integrations/*` via a Starlight `Head` override.

**Edit:**
- `website/src/marketing/lib/seo.mjs` (new)
- `website/src/marketing/lib/seo.test.mjs` (new)
- `website/src/components/Head.astro` (new)
- `website/astro.config.mjs`
- `website/src/pages/index.astro`
- `website/src/pages/pricing.astro`
- `website/src/pages/benchmarks/index.astro`
- `website/src/pages/self-hosting.astro`
- `website/src/pages/security.astro`
- `website/src/pages/integrations.astro`

**Contracts:**

In `website/src/marketing/lib/seo.mjs` (constants: `SITE_URL = "https://cetra.sh"`, `GITHUB_URL = "https://github.com/cetra-ai/cetra"`, `LICENSE_URL = "https://github.com/cetra-ai/cetra/blob/main/LICENSE"`):

```js
/** Escapes "<" so serialized JSON-LD can never prematurely close a <script> tag. */
export function serializeJsonLd(data) {
  return JSON.stringify(data).replaceAll("<", "\\u003c");
}

export function organizationSchema() {
  return {
    "@context": "https://schema.org",
    "@type": "Organization",
    name: "cetra",
    url: SITE_URL,
    logo: `${SITE_URL}/favicon.svg`,
    sameAs: [GITHUB_URL],
  };
}

export function websiteSchema() {
  return {
    "@context": "https://schema.org",
    "@type": "WebSite",
    name: "cetra",
    url: SITE_URL,
  };
}

/**
 * SoftwareApplication with Cloud offers from `plans` plus the free Self-hosted MIT offer.
 * @param {{ plans: readonly { name: string, priceMonthly: number }[] }} opts
 */
export function softwareApplicationSchema({ plans }) {
  return {
    "@context": "https://schema.org",
    "@type": "SoftwareApplication",
    name: "cetra",
    applicationCategory: "DeveloperApplication",
    operatingSystem: "Linux, macOS",
    url: SITE_URL,
    license: LICENSE_URL,
    offers: [
      ...plans.map((p) => ({
        "@type": "Offer",
        name: `cetra Cloud ${p.name}`,
        price: String(p.priceMonthly),
        priceCurrency: "USD",
        url: `${SITE_URL}/pricing/`,
      })),
      {
        "@type": "Offer",
        name: "Self-hosted (MIT)",
        price: "0",
        priceCurrency: "USD",
        url: `${SITE_URL}/self-hosting/`,
      },
    ],
  };
}

/** @param {readonly { question: string, answerText: string }[]} items */
export function faqPageSchema(items) {
  return {
    "@context": "https://schema.org",
    "@type": "FAQPage",
    mainEntity: items.map((item) => ({
      "@type": "Question",
      name: item.question,
      acceptedAnswer: { "@type": "Answer", text: item.answerText },
    })),
  };
}

/** @param {readonly { name: string, path: string }[]} crumbs */
export function breadcrumbSchema(crumbs) {
  return {
    "@context": "https://schema.org",
    "@type": "BreadcrumbList",
    itemListElement: crumbs.map((c, i) => ({
      "@type": "ListItem",
      position: i + 1,
      name: c.name,
      item: new URL(c.path, SITE_URL).href,
    })),
  };
}

/** @param {{ name: string, description: string, path: string }} opts */
export function webPageSchema({ name, description, path }) {
  return {
    "@context": "https://schema.org",
    "@type": "WebPage",
    name,
    description,
    url: new URL(path, SITE_URL).href,
  };
}

/** @param {{ headline: string, description: string, path: string }} opts */
export function techArticleSchema({ headline, description, path }) {
  return {
    "@context": "https://schema.org",
    "@type": "TechArticle",
    headline,
    description,
    url: new URL(path, SITE_URL).href,
    publisher: { "@type": "Organization", name: "cetra", url: SITE_URL },
  };
}

/**
 * Valid indexable parent routes under /docs/ (non-existent folder prefixes like /docs/tracing/
 * are intentionally omitted so BreadcrumbList never emits 404 URLs).
 */
export const DOCS_PARENT_LABELS = {
  "/docs/": "Docs",
  "/docs/evaluation/": "Evaluation",
  "/docs/integrations/": "Integrations",
  "/docs/reference/": "Reference",
  "/docs/reference/python/": "Python SDK",
  "/docs/reference/typescript/": "TypeScript SDK",
  "/docs/reference/api/": "REST API",
};

/**
 * Builds valid BreadcrumbList entries for any /docs/... pathname (trailing slash normalized).
 * - Always starts with { name: "Home", path: "/" }.
 * - Includes each strictly-shorter ancestor prefix present in DOCS_PARENT_LABELS, in depth order.
 * - Ends with the current page: for "/docs/", ends at { name: "Docs", path: "/docs/" } (no duplicate "Overview");
 *   for any other valid DOCS_PARENT_LABELS exact match, uses its label; otherwise uses { name: pageTitle, path: normalized }.
 * @param {string} pathname
 * @param {string} pageTitle
 * @returns {{ name: string, path: string }[]}
 */
export function docsBreadcrumbs(pathname, pageTitle) { ... }

/**
 * Maps an integration docs page pathname + raw title + group to a sentence-case SEO title
 * (without " | cetra"). Returns null if pathname is not an integration subpage or group is absent.
 * - group === "Coding agents" -> `${rawTitle} cost tracking and tracing`
 * - group === "Migrating" -> `Migrate ${rawTitle.replace(/^Migrating\s+/i, "")} to cetra`
 * - all other groups -> `${rawTitle} tracing and observability`
 * @param {string} pathname
 * @param {string} rawTitle
 * @param {string | undefined} group
 * @returns {string | null}
 */
export function integrationSeoTitle(pathname, rawTitle, group) { ... }

/**
 * Parses `website/src/content/docs/docs/integrations/index.mdx` table rows under `## <Group>`
 * headings into a Map<href, group> covering all 136 integration/migration pages.
 * @param {string} mdx
 * @returns {Map<string, string>}
 */
export function parseIntegrationGroups(mdx) { ... }
```

In `website/src/components/Head.astro`:
- Loads `integrationGroups` once at module top-level from `src/content/docs/docs/integrations/index.mdx` using `parseIntegrationGroups`.
- Normalizes `const normalizedPath = Astro.url.pathname.endsWith("/") ? Astro.url.pathname : `${Astro.url.pathname}/`;`.
- Reads `const { head, entry } = Astro.locals.starlightRoute;`.
- Computes `const seoTitle = integrationSeoTitle(normalizedPath, entry.data.title, integrationGroups.get(normalizedPath));`.
- Transforms `head`: if `seoTitle` is non-null, replaces the `<title>` item's `content` with `${seoTitle} | cetra` and the `<meta property="og:title">` item's `attrs.content` with `seoTitle`.
- Resolves `description` with strict-TS narrowing (so OpenAPI pages where `entry.data.description` is `undefined` still get a valid `string`):
  ```ts
  const metaDesc = head.find(
    (item) => item.tag === "meta" && item.attrs?.name === "description",
  )?.attrs?.content;
  const resolvedDescription =
    entry.data.description ?? (typeof metaDesc === "string" ? metaDesc : "");
  ```
- Renders all entries in the transformed `head` array (`<Tag {...attrs} set:html={content} />`).
- Checks if `og:image` is already in `head`; if not, emits:
  - `<meta property="og:image" content="https://cetra.sh/og.png" />` (Phase 3 upgrades to `/og/docs.png`)
  - `<meta property="og:image:width" content="1200" />`
  - `<meta property="og:image:height" content="630" />`
  - `<meta property="og:image:alt" content="cetra documentation: open-source LLM observability and evaluation." />`
  - `<meta name="twitter:image" content="https://cetra.sh/og.png" />`
- When `entry.id !== "404" && normalizedPath.startsWith("/docs/")`, emits `<script type="application/ld+json" is:inline set:html={serializeJsonLd([techArticleSchema({ headline: seoTitle ?? entry.data.title, description: resolvedDescription, path: normalizedPath }), breadcrumbSchema(docsBreadcrumbs(normalizedPath, entry.data.title))])} />`.

**Steps:**
1. Create `website/src/marketing/lib/seo.mjs` and `website/src/marketing/lib/seo.test.mjs`.
2. Create `website/src/components/Head.astro` and register `Head: "./src/components/Head.astro"` in `website/astro.config.mjs`.
3. Wire `jsonLd` props on all 6 marketing pages with exact schema mappings (reusing each page's `description` constant):
   - `website/src/pages/index.astro`: `[organizationSchema(), websiteSchema(), softwareApplicationSchema({ plans: PLANS }), faqPageSchema(homeFaqItems(b))]`
   - `website/src/pages/pricing.astro`: `[softwareApplicationSchema({ plans: PLANS }), faqPageSchema(PRICING_FAQ), breadcrumbSchema([{ name: "Home", path: "/" }, { name: "Pricing", path: "/pricing/" }])]`
   - `website/src/pages/benchmarks/index.astro`: `[webPageSchema({ name: "Benchmarks · cetra", description, path: "/benchmarks/" }), breadcrumbSchema([{ name: "Home", path: "/" }, { name: "Benchmarks", path: "/benchmarks/" }])]`
   - `website/src/pages/self-hosting.astro`: `[webPageSchema({ name: "Self-hosting · cetra", description, path: "/self-hosting/" }), breadcrumbSchema([{ name: "Home", path: "/" }, { name: "Self-hosting", path: "/self-hosting/" }])]`
   - `website/src/pages/security.astro`: `[webPageSchema({ name: "Security · cetra", description, path: "/security/" }), breadcrumbSchema([{ name: "Home", path: "/" }, { name: "Security", path: "/security/" }])]`
   - `website/src/pages/integrations.astro`: `[webPageSchema({ name: "Integrations · cetra", description, path: "/integrations/" }), breadcrumbSchema([{ name: "Home", path: "/" }, { name: "Integrations", path: "/integrations/" }])]`

**Tests:**
- `website/src/marketing/lib/seo.test.mjs`:
  - `serializeJsonLd` escapes `<` (`</script>` cannot break out).
  - `organizationSchema` uses `https://cetra.sh/favicon.svg`, `websiteSchema`, `softwareApplicationSchema` emits Free `$0`, Starter `$30`, Pro `$150`, and Self-hosted `$0` offers.
  - `faqPageSchema`, `webPageSchema`, `techArticleSchema`, `breadcrumbSchema` emit expected schema.org shapes.
  - `parseIntegrationGroups` on real `src/content/docs/docs/integrations/index.mdx` returns all 136 routes with exact groups.
  - `integrationSeoTitle` formats Providers/Frameworks/Gateways/Apps/Instrumentation, Coding agents, Migrating, and returns `null` for `/docs/integrations/` index or non-integration routes.
  - `docsBreadcrumbs` tests `/docs/` (`[Home, Docs]`), `/docs/tracing/sql-analytics/` (`[Home, Docs, SQL analytics]` — skipping non-existent `/docs/tracing/`), `/docs/integrations/openai/` (`[Home, Docs, Integrations, OpenAI]`), and `/docs/reference/python/tracing/` (`[Home, Docs, Reference, Python SDK, Tracing]`).
- Verify in built `dist/docs/integrations/openai/index.html`, `dist/docs/integrations/claude-code/index.html`, and `dist/docs/reference/api/index.html` that `<title>`, `og:image`, and `application/ld+json` are valid and `<h1>` is unchanged.

**Done when:**
- `pnpm --dir website exec biome check .`
- `pnpm --dir website run check`

**Commit:** `website: add JSON-LD structured data and Starlight Head SEO override`

---

## Phase 3 (depends on Phase 2): Per-route OG social cards & CI verification

**Goal:** Generate tailored 1200×630 OG PNG cards for each main marketing route and docs, wire them into pages, and verify in `check-marketing.mjs` that every page's actual `og:image` file exists in `dist/`.

**Edit:**
- `website/scripts/og-image.mjs`
- `website/public/og.png` (regenerated)
- `website/public/og/benchmarks.png` (new)
- `website/public/og/pricing.png` (new)
- `website/public/og/self-hosting.png` (new)
- `website/public/og/security.png` (new)
- `website/public/og/integrations.png` (new)
- `website/public/og/docs.png` (new)
- `website/scripts/check-marketing.mjs`
- `website/scripts/check-marketing.test.mjs`
- `website/src/pages/benchmarks/index.astro`
- `website/src/pages/pricing.astro`
- `website/src/pages/self-hosting.astro`
- `website/src/pages/security.astro`
- `website/src/pages/integrations.astro`
- `website/src/components/Head.astro`

**Contracts:**

In `website/scripts/og-image.mjs`:
- Reads `loadBenchmarks()`, `PLANS`, `formatMoney`, `formatUnits`, and `loadIntegrations().filter((i) => i.group !== MIGRATING_GROUP)` (80 integrations).
- Computes:
  - `ingestLead = Math.floor(lead(findResult(b, "ingest-rate")).ratio)` (`40`)
  - `idleRam = formatEntry(findResult(b, "idle-memory").values.cetra, "MiB")` (`86.7 MiB`)
  - `searchMs = formatEntry(findResult(b, "search-phrase").values.cetra, "ms")` (`13.5 ms`)
  - `diskSize = formatEntry(findResult(b, "disk").values.cetra, "MiB")` (`870 MiB`)
- Generates 7 deterministic 1200×630 PNGs in one Chromium session:
  1. `public/og.png` — eyebrow `OPEN-SOURCE · MIT CORE · SINGLE RUST BINARY`, title `Open-source LLM observability.`, tagline `${ingestLead}× faster ingest · ${idleRam} RAM · One binary or cetra Cloud.`, domain `cetra.sh`
  2. `public/og/benchmarks.png` — eyebrow `BENCHMARKS · 1 MILLION SPANS`, title `One binary, ${ingestLead}× the ingest.`, tagline `${searchMs} search · ${diskSize} disk · ${idleRam} RAM · Reproducible on GitHub.`, domain `cetra.sh/benchmarks`
  3. `public/og/pricing.png` — eyebrow `PRICING`, title `Free to start. Free to self-host.`, tagline `${formatUnits(PLANS[0].includedUnits)} free units/mo on Cloud · Paid from ${formatMoney(PLANS[1].priceMonthly)}/mo · MIT self-hosted with no limits.`, domain `cetra.sh/pricing`
  4. `public/og/self-hosting.png` — eyebrow `SELF-HOSTING`, title `One binary on one machine.`, tagline `No ClickHouse, Postgres, Redis or MinIO. Binary, Docker or Helm.`, domain `cetra.sh/self-hosting`
  5. `public/og/security.png` — eyebrow `SECURITY`, title `Your data, where you decide.`, tagline `Self-hosted or EU/US Cloud · OIDC & SAML SSO · SCIM · Audit log.`, domain `cetra.sh/security`
  6. `public/og/integrations.png` — eyebrow `INTEGRATIONS`, title `Works with your stack.`, tagline `${integrationCount} integrations over OpenTelemetry HTTP and gRPC.`, domain `cetra.sh/integrations`
  7. `public/og/docs.png` — eyebrow `DOCUMENTATION`, title `cetra documentation.`, tagline `Quickstart, OpenTelemetry integrations, evaluation, SQL analytics and self-hosting.`, domain `cetra.sh/docs`

In `website/scripts/check-marketing.mjs`:
- Export `checkOgImage(html, distFiles)`:
  ```js
  export function checkOgImage(html, distFiles) {
    const metas = tags(stripBlocks(html), "meta");
    const ogMeta = metas.find(
      (m) => m.get("property") === "og:image" && (m.get("content") ?? "").startsWith(`${SITE_URL}/`),
    );
    if (!ogMeta) return ["og:image missing"];
    const ogPath = new URL(ogMeta.get("content")).pathname;
    return distFiles.has(ogPath) ? [] : [`og image ${ogPath} not built`];
  }
  ```
- Call `checkOgImage(html, distFiles)` inside `checkPage()` (replacing the hardcoded `/og.png` check) AND inside the `/docs/` HTML loop in `run()`.

Exact `ogImage` & `ogAlt` props to wire in Step 4:
- `benchmarks/index.astro`: `ogImage="/og/benchmarks.png"`, `ogAlt="cetra benchmarks: head-to-head against Langfuse, Laminar and Phoenix on 1 million spans."`
- `pricing.astro`: `ogImage="/og/pricing.png"`, `ogAlt="cetra pricing: free Cloud tier, usage-based plans, and free MIT self-hosting."`
- `self-hosting.astro`: `ogImage="/og/self-hosting.png"`, `ogAlt="Self-host cetra: one Rust binary on one machine, Docker or Helm."`
- `security.astro`: `ogImage="/og/security.png"`, `ogAlt="cetra security: data residency, encryption, SSO, SCIM and audit logs."`
- `integrations.astro`: `ogImage="/og/integrations.png"`, `ogAlt="cetra integrations: OpenTelemetry tracing across LLM providers, frameworks and coding agents."`
- `Head.astro`: default docs `og:image` and `twitter:image` set to `https://cetra.sh/og/docs.png`.

**Steps:**
1. Update `website/scripts/og-image.mjs` to create parent directories (`mkdirSync(dirname(outPath), { recursive: true })`) and render all 7 cards cleanly with dark ink background, subtle teal accent glow, brand SVG logo, eyebrow, Space Grotesk heading, tagline, and mono route domain.
2. Run `pnpm --dir website exec node scripts/og-image.mjs` to generate `website/public/og.png` and `website/public/og/*.png`.
3. Update `website/scripts/check-marketing.mjs` and `website/scripts/check-marketing.test.mjs` with `checkOgImage(html, distFiles)` and verify both marketing and `/docs/` pages.
4. Wire `ogImage` and `ogAlt` props on the 5 marketing pages and update `Head.astro` to `/og/docs.png`.

**Tests:**
- `website/scripts/check-marketing.test.mjs`: `checkOgImage` passes for `/og/benchmarks.png` when present in `distFiles`, fails with `og image /og/benchmarks.png not built` when absent, and preserves all existing `/og.png` test assertions.
- `pnpm --dir website run check` passes.

**Done when:**
- `pnpm --dir website exec biome check .`
- `pnpm --dir website run check`
- All 7 OG PNGs exist under `website/public/` and `website/public/og/` with non-zero size.

**Commit:** `website: add per-route OG social cards and verify og:image paths in CI`
