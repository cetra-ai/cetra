# Milestone M4 Plan — Engineering Blog & Distribution Engine (`/blog/` + `/rss.xml`)

Implements Milestone **M4** of `docs/website/01-seo-growth-design.md` on branch `seo-growth` (worktree `/home/sebastien/travaux/cetra/.claude/worktrees/seo-growth`). Introduces a standalone marketing blog in a dedicated Astro content collection (isolated from Starlight's `docs` collection and `NOT_RELEASED` banner), four deeply researched, factually grounded launch articles, a native zero-dependency RSS 2.0 XML feed (`/rss.xml`) with `<head>` discovery, `BlogPosting` + `BreadcrumbList` JSON-LD, 5 committed 1200×630 OG cards, dynamic route/sitemap/CI validation, footer discoverability, and `llms-marketing.mjs` coverage.

## Prerequisites

- Milestones **M1a**, **M1b**, **M2**, and **M3** merged and passing on `seo-growth`.
- Playwright Chromium installed locally for Phase 2's 5 OG cards (`public/og/blog*.png`).

## Read first

- `docs/website/01-seo-growth-design.md` (§2.2 items 6, 10, 12; §3 D5, D6; §6 M4)
- `website/astro.config.mjs`, `website/src/content.config.ts`
- `website/src/marketing/layouts/MarketingLayout.astro`, `website/src/marketing/components/Section.astro`
- `website/src/marketing/lib/seo.mjs`, `website/src/marketing/lib/seo.test.mjs`
- `website/src/marketing/routes.mjs`, `website/src/marketing/site.ts`
- `website/src/marketing/data/benchmarks.json`, `website/src/marketing/data/benchmarks.mjs`, `website/src/marketing/data/compare.mjs`, `website/src/marketing/data/pricing.mjs`
- `website/src/marketing/home/ClosingCta.astro`, `website/src/marketing/styles/tokens.css`
- `website/scripts/og-image.mjs`, `website/scripts/llms-marketing.mjs`, `website/scripts/llms-marketing.test.mjs`, `website/scripts/check-marketing.mjs`
- **Authoritative technical sources for the 4 launch articles (READ BEFORE WRITING):**
  - Article 1 (Benchmarks): `website/src/marketing/data/benchmarks.json`, `website/src/pages/benchmarks/index.astro`
  - Article 2 (Architecture): `website/src/content/docs/docs/concepts/how-cetra-works.mdx`, `docs/spec/03-storage.md` (note: live storage uses cetra's native columnar format **`.statam` + `.stpk`** content-addressed payload packs with BLAKE3-128 dedup, Zstd frames, and lazy bucketed trigram posting indexes — **NOT** Parquet! Parquet is used only for user-facing SQL `.parquet` exports.)
  - Article 3 (Coding agents): `website/src/content/docs/docs/reference/sql-schema.md`, `website/src/content/docs/docs/integrations/claude-code.mdx`, `codex.mdx`, `copilot.mdx`, `gemini-cli.mdx`, `website/src/content/docs/docs/reference/cli.md`
  - Article 4 (OpenTelemetry & migrations): `website/src/content/docs/docs/concepts/conventions.mdx`, `website/src/content/docs/docs/integrations/openinference.mdx`, `openllmetry.mdx`, `opentelemetry-genai.mdx`, `from-langfuse.mdx`, `from-laminar.mdx`

## What it is, and what it is not

**In scope (what works when M4 is done):**
- Dedicated `blog` Astro content collection (`website/src/content/blog/*.md`) configured in `website/src/content.config.ts` via `glob({ pattern: "*.md", base: "./src/content/blog" })`, completely isolated from Starlight's `docs` collection (zero `NOT_RELEASED` banner, zero docs sidebar).
- Pure Node blog helper (`website/src/marketing/data/blog.mjs` + `blog.test.mjs`) parsing frontmatter, computing reading time (`~220` words/min), validating every article (banned words outside code blocks/inline code, lowercase `cetra`, no `on-prem`, `title <= 90`, `description <= 160` chars, `ogTagline <= 120` chars, real calendar ISO dates, no `# H1` in body, no skipped heading levels starting from `h1`), and building valid RSS 2.0 XML (`buildRssXml`).
- Four high-craft, factually accurate engineering articles grounded in real repository work:
  1. `/blog/1m-span-llm-observability-benchmark/` — Reproducible 1M-span benchmark report (`cetra` vs Langfuse, Laminar, Phoenix).
  2. `/blog/replacing-seven-containers-with-one-rust-binary/` — Architecture deep-dive: replacing 7 containers with one single-binary Rust engine (`86.7 MiB` idle RAM, native `.statam`/`.stpk` columnar format, BLAKE3 dedup, trigram search).
  3. `/blog/tracking-coding-agent-spend-across-engineering-teams/` — Tracking Claude Code, Codex CLI, Gemini CLI, and GitHub Copilot spend across an engineering team.
  4. `/blog/opentelemetry-genai-openinference-openllmetry-guide/` — OpenTelemetry GenAI vs OpenInference vs OpenLLMetry (and migrating from Langfuse without rewriting SDK calls).
- `/blog/` index page and `/blog/<slug>/` article page using `MarketingLayout` (`data-theme="dark"` on `<html>`, `ogType="article"` on posts), reading time, sticky right table of contents (`overflow: clip` on the article section so `position: sticky` works), Expressive Code dark styling mapped via `--ec-*` tokens + `website/ec.config.mjs` `copy-button-aria-label` plugin (accessible copy buttons on both `/blog/` and `/docs/`, compatible with `starlight-openapi`'s `<Code>`), `starlightLinksValidator` excluding `MARKETING_ROUTES` & `/rss.xml`, `BlogPosting` + `BreadcrumbList` JSON-LD, contextual CTA (`signupUrl("blog-" + slug)`) + closing `<ClosingCta ref={"blog-" + slug + "-bottom"} />`, and related-post links.
- Native Astro RSS 2.0 endpoint at `website/src/pages/rss.xml.ts` (`/rss.xml`, zero new npm dependencies) + `<link rel="alternate" type="application/rss+xml" title="cetra blog" href="/rss.xml" />` in `MarketingLayout.astro` (never listed in `sitemap-0.xml` or `MARKETING_ROUTES`).
- Dynamic `/blog/` + `/blog/<slug>/` registration in `routes.mjs`, `Blog` link in `FOOTER` (`Developers` column, keeping top nav at the 6-link cap), 5 committed OG cards (`public/og/blog.png` + 4 `public/og/blog-<slug>.png`, with responsive `h1` sizing in `og-image.mjs` for longer blog titles), and blog summaries in `llms-marketing.mjs`.

**Out of scope:**
- Newsletter subscriptions, comments, or customer case studies (Design §1 Non-Goals).
- Solution landing pages and new migration guides (Milestone M5).

## Decisions this plan relies on

| ID | Summary |
|---|---|
| Design D5 | Committed per-route 1200×630 OG cards via Playwright offline generator (`--only blog`). |
| Design D6 | Standalone `/blog/` (+ `/rss.xml`) under `MarketingLayout`, separate from `/docs/`. |
| Design D8 | Top nav stays capped at 6 links; `Blog` lives in Footer and contextual links. |
| `D-W-29` | Every benchmark number cited in blog posts matches `benchmarks.json` exactly (including caveats from `whereOthersLead`). |

## Versions

No new npm, Cargo, or Python dependencies. Uses Astro 7's built-in `astro/loaders` (`glob`) and `astro:content` (`defineCollection`, `getCollection`, `render`).

## Phase dependency graph

```text
Phase 1 (4 Markdown articles + blog.mjs + blog.test.mjs + seo.mjs blogPostingSchema) ──▶ Phase 2 (ec.config.mjs EC a11y plugin, astro.config.mjs link exclusions, content.config.ts, /blog/, /blog/[slug]/, /rss.xml.ts, routes, Footer, 5 OG cards, llms-marketing)
```

---

## Phase 1 — Launch Articles, Blog Data/RSS Module & `blogPostingSchema`

**Goal:** Write the 4 factually grounded engineering blog articles, implement and test the pure blog frontmatter/reading-time/RSS XML module (`blog.mjs`), and add `blogPostingSchema` to `seo.mjs`.

**Edit:**
- `website/src/content/blog/1m-span-llm-observability-benchmark.md` (create)
- `website/src/content/blog/replacing-seven-containers-with-one-rust-binary.md` (create)
- `website/src/content/blog/tracking-coding-agent-spend-across-engineering-teams.md` (create)
- `website/src/content/blog/opentelemetry-genai-openinference-openllmetry-guide.md` (create)
- `website/src/marketing/data/blog.mjs` (create)
- `website/src/marketing/data/blog.test.mjs` (create)
- `website/src/marketing/lib/seo.mjs`
- `website/src/marketing/lib/seo.test.mjs`

### Contracts

1. Frontmatter contract for every file in `website/src/content/blog/<slug>.md`:
   ```yaml
   ---
   title: "Concise article title (<= 75 chars recommended, hard cap 90, lowercase cetra)"
   description: "One-sentence summary (<= 160 chars, zero banned words)"
   date: "2026-12-05"
   category: "Benchmarks" # one of "Benchmarks" | "Architecture" | "Engineering" | "OpenTelemetry"
   author: "cetra team"
   ogTagline: "Concise 1-line social card tagline (<= 120 chars)"
   ---
   ```
   - Never include an `# H1` inside the Markdown body (the page template renders `<h1>{entry.data.title}</h1>`, so body headings start at `## ` -> `###` with zero skipped levels).
   - Every fenced code block uses a clean language tag (`bash`, `sql`, `python`, `ts`, `yaml`, `json`, `text`).
   - **Article 1 (`1m-span-llm-observability-benchmark.md`):** Cite exact medians from `benchmarks.json` (`40,281 spans/s`, `13.6 ms` vs `41.9 s` Langfuse / `1m 54s` Laminar / Phoenix `146k` errors at `1,500 spans/s`, `13.5 ms` phrase search vs `541 ms` / `353 ms` / `> 120 s` timeout, `179 req/s` 4-user throughput, `870 MiB` disk vs `10.7 GiB` / `24.0 GiB` / `8.6 GiB`, `86.7 MiB` idle RAM vs `2.9 GiB` / `835 MiB` / `525 MiB`, `0.5 s` restart on 1M spans vs `47.3 s` / `49.5 s` / `31.9 s`), include honest caveats from `whereOthersLead`, and include the exact `tools/bench` reproduction commands.
   - **Article 2 (`replacing-seven-containers-with-one-rust-binary.md`):** Read `how-cetra-works.mdx` and `docs/spec/03-storage.md` first! Accurately describe cetra's native columnar engine (`cetra-column` + `.statam` columnar files + `.stpk` content-addressed payload packs with BLAKE3-128 dedup, Zstd frames, lazy bucketed UTF-8 byte-trigram posting indexes, bloom filters, WAL, SQLite `catalog.db` + `meta.db`, and pure-Rust vectorized SQL engine `cetra-query`, with Parquet strictly for user-facing SQL `.parquet` exports), contrasting against the 7-container Langfuse/Laminar stacks (`86.7 MiB` idle RAM, `870 MiB` settled disk on 1M spans, `0.5 s` restart).
   - **Article 3 (`tracking-coding-agent-spend-across-engineering-teams.md`):** Read `sql-schema.md` and `integrations/{claude-code,codex,copilot,gemini-cli}.mdx` first! Cite the exact 10 agents supported by `cetra agents setup` (`claude-code`, `codex`, `gemini-cli`, `copilot`, `qwen-code`, `pi`, `openclaw`, `opencode`, `goose`, `oh-my-pi`), accurate `metadata` keys (`coding_agent`, `repository`, `branch`), real SQL columns from `sql-schema.md`, API-equivalent token pricing vs subscription notes, spend alerts, and self-hosted vs Cloud privacy.
   - **Article 4 (`opentelemetry-genai-openinference-openllmetry-guide.md`):** Read `concepts/conventions.mdx` and `integrations/{openinference,openllmetry,opentelemetry-genai,from-langfuse,from-laminar}.mdx` first! Accurately compare OpenTelemetry GenAI (`gen_ai.*`), OpenInference (`llm.*`, `openinference.span.kind`), and OpenLLMetry (`gen_ai.*` / `llm.*` / `traceloop.*`), explain cetra's normalizer precedence, and walk through migrating from Langfuse or Laminar over OTLP without rewriting SDK calls.
   - Zero banned words (`seamless`, `blazing`, `effortless`, `powerful`, `simply`) in prose, lowercase `cetra` everywhere in prose, no `"on-prem"` / `"on-premise"`, British `"licence"` as common noun (proper SPDX names like `"Elastic License 2.0"` and `"MIT-licensed"` are fine).
   - Every internal link in Markdown bodies MUST point to an existing built route (`/benchmarks/`, `/pricing/`, `/self-hosting/`, `/compare/langfuse/`, `/compare/laminar/`, `/compare/phoenix/`, `/docs/integrations/from-langfuse/`, `/docs/integrations/from-laminar/`, `/docs/tracing/sql-analytics/`, `/docs/get-started/instrument/`, `/docs/concepts/how-cetra-works/`, `/docs/concepts/conventions/`, `/docs/platform/alerts/`).

2. `website/src/marketing/data/blog.mjs` exports:
   ```js
   import { existsSync, readdirSync, readFileSync } from "node:fs";
   import { dirname, join } from "node:path";
   import { fileURLToPath } from "node:url";
   import { SITE_URL } from "../site.ts";
   import { textProblems } from "./compare.mjs";

   /**
    * Resolves `src/content/blog/` reliably in BOTH direct Node runs (from repo root or website/)
    * and Vite-bundled Astro chunks (where `import.meta.url` points into `.astro/` or `dist/chunks/`).
    * @param {string} [dir]
    * @returns {string}
    */
   export function resolveBlogDir(dir = undefined) {
     if (dir) return dir;
     const fromModule = join(dirname(fileURLToPath(import.meta.url)), "../../content/blog");
     if (existsSync(fromModule)) return fromModule;
     return join(process.cwd(), "src/content/blog");
   }

   /**
    * @typedef {{
    *   slug: string,
    *   title: string,
    *   description: string,
    *   date: string,
    *   category: "Benchmarks" | "Architecture" | "Engineering" | "OpenTelemetry",
    *   author: string,
    *   ogTagline: string,
    *   body: string,
    *   readingMinutes: number,
    * }} BlogPostMeta
    */
   export const BLOG_CATEGORIES = ["Benchmarks", "Architecture", "Engineering", "OpenTelemetry"];

   /** @param {string} [dir] @returns {string[]} */
   export function listBlogSlugs(dir = undefined) { ... }

   /**
    * Parses simple flat YAML frontmatter (`--- ... ---`) + Markdown body without extra npm deps.
    * Handles optional UTF-8 BOM, CRLF/LF, splitting on the first `:` (`indexOf(":")`), and
    * unquoting double-quoted (`\"`, `\\`) and single-quoted (`''`) string values.
    * Throws an Error if frontmatter delimiters are missing or unclosed.
    * @param {string} raw
    * @returns {{ data: Record<string, string>, body: string }}
    */
   export function parseFrontmatter(raw) { ... }

   /**
    * Strips line-start fenced code blocks (3+ backticks or `~~~`, up to 3 leading spaces) and
    * single-/double-backtick inline code spans, replacing each with `" "` so adjacent words do not merge.
    * @param {string} markdown
    * @returns {string}
    */
   export function stripMarkdownCode(markdown) { ... }

   /**
    * Strips only fenced code blocks (preserving inline code and markdown lines) before scanning headings.
    * @param {string} markdown
    * @returns {string}
    */
   export function stripFencedCode(markdown) { ... }

   /** Estimates reading time in minutes (~220 wpm, minimum 1). @param {string} markdown @returns {number} */
   export function estimateReadingMinutes(markdown) { ... }

   /** Loads all posts sorted newest-first (then by slug ascending for ties). @param {string} [dir] @returns {BlogPostMeta[]} */
   export function loadBlogPosts(dir = undefined) { ... }

   /**
    * Validates one post:
    * - required non-empty strings: title, description, date, category, author, ogTagline
    * - valid real calendar date YYYY-MM-DD: `/^\d{4}-\d{2}-\d{2}$/.test(s) && !Number.isNaN(d.getTime()) && d.toISOString().slice(0, 10) === s` (mirrors `compare.mjs:120-124` so invalid strings like `"not-a-date"` never throw `RangeError`)
    * - category in BLOG_CATEGORIES
    * - `[...title].length <= 90`, `[...description].length <= 160`, `[...ogTagline].length <= 120`
    * - scans `stripFencedCode(body)` headings: zero `# H1` headings; heading levels starting from `prevLevel = 1` never skip (`level > prevLevel + 1`)
    * - `textProblems` (banned words, lowercase `cetra`) + `/\bon-prem(ise)?\b/i` check on title, description, ogTagline, and `stripMarkdownCode(body)`
    * @param {BlogPostMeta} post
    * @returns {string[]}
    */
   export function validateBlogPost(post) { ... }

   /** Escapes XML entities `&`, `<`, `>`, `"`, `'`. @param {string} text @returns {string} */
   export function escapeXml(text) { ... }

   /**
    * Builds valid RSS 2.0 XML (`<?xml version="1.0" encoding="UTF-8"?>`, `<rss version="2.0" xmlns:atom="http://www.w3.org/2005/Atom">`):
    * - `<channel>` with `<title>cetra blog</title>`, `<link>`, `<description>`, `<language>en</language>`,
    *   deterministic `<lastBuildDate>` from `posts[0].date` when `posts.length > 0` (never `new Date()`),
    *   and `<atom:link href="..." rel="self" type="application/rss+xml" />`
    * - `<item>` per post with `<title>`, `<link>`, `<guid isPermaLink="true">`, `<pubDate>` (`new Date(\`${post.date}T00:00:00Z\`).toUTCString()`),
    *   `<description>`, and `<category>`
    * - Uses `new URL(..., siteUrl).href` for all URLs so trailing slashes never create `//rss.xml`.
    * @param {readonly BlogPostMeta[]} posts
    * @param {string} [siteUrl]
    * @returns {string}
    */
   export function buildRssXml(posts, siteUrl = SITE_URL) { ... }
   ```

3. `website/src/marketing/lib/seo.mjs`:
   ```js
   /**
    * @param {{
    *   headline: string,
    *   description: string,
    *   path: string,
    *   datePublished: string,
    *   image: string,
    *   authorName?: string,
    * }} opts
    */
   export function blogPostingSchema({
     headline,
     description,
     path,
     datePublished,
     image,
     authorName = "cetra team",
   }) {
     return {
       "@context": "https://schema.org",
       "@type": "BlogPosting",
       headline,
       description,
       url: new URL(path, SITE_URL).href,
       image: new URL(image, SITE_URL).href,
       datePublished,
       dateModified: datePublished,
       author: { "@type": "Organization", name: authorName, url: SITE_URL },
       publisher: {
         "@type": "Organization",
         name: "cetra",
         url: SITE_URL,
         logo: { "@type": "ImageObject", url: `${SITE_URL}/apple-touch-icon.png` },
       },
       mainEntityOfPage: { "@type": "WebPage", "@id": new URL(path, SITE_URL).href },
     };
   }
   ```
   (Uses raster `/apple-touch-icon.png` 180×180 PNG for Google BlogPosting Rich Results compliance.)

### Tests

- `website/src/marketing/data/blog.test.mjs`:
  - `loadBlogPosts()` returns all 4 launch articles sorted deterministically.
  - Every post passes `validateBlogPost(post)` (frontmatter fields, `title <= 90`, `description <= 160`, `ogTagline <= 120`, valid calendar `YYYY-MM-DD`, zero `# H1` in body, no skipped heading levels from `h1`, zero banned words, lowercase `cetra`, zero `on-prem`, `readingMinutes >= 3`).
  - `parseFrontmatter` handles colons inside quoted strings, CRLF, escaped quotes, and throws on missing/unclosed delimiters.
  - `stripMarkdownCode` replaces fenced blocks and inline code spans with spaces (no word merging); `# comment` inside a bash/Python fence does NOT trigger an `# H1` error in `validateBlogPost`.
  - `validateBlogPost` catches banned words in prose, capitalized `Cetra`, `on-prem`, `# H1` in body, first heading `###` (`h1 -> h3`), skipped `## -> ####`, overlong description/title/ogTagline, invalid calendar date (`2026-02-30`), and invalid category.
  - `buildRssXml` produces well-formed RSS 2.0 XML with `<rss version="2.0"`, `atom:link rel="self"`, deterministic `<lastBuildDate>`, all 4 `<item>` entries, valid RFC 822 `<pubDate>`, properly escaped `<`, `>`, `&`, no `//rss.xml` when `siteUrl` has a trailing slash, and handles `posts = []` cleanly.
- `website/src/marketing/lib/seo.test.mjs`:
  - Add test for `blogPostingSchema` verifying `@type: "BlogPosting"`, absolute `url` and `image`, `publisher.logo.url === "https://cetra.sh/apple-touch-icon.png"`, `datePublished`, `dateModified`, and `mainEntityOfPage`.

### Done when

- `pnpm --dir website exec biome check src/marketing/data/blog.mjs src/marketing/data/blog.test.mjs src/marketing/lib/seo.mjs src/marketing/lib/seo.test.mjs`
- `pnpm --dir website exec node --test src/marketing/data/blog.test.mjs src/marketing/lib/seo.test.mjs`

**Commit:** `website: add 4 launch engineering blog posts, blog/RSS helpers and BlogPosting schema`

---

## Phase 2 — Blog Collection, Pages, RSS Endpoint, Expressive Code A11y, Routes, OG Cards & `llms-marketing`

**Goal:** Wire the `blog` Astro content collection, add the Expressive Code `copy-button-aria-label` plugin in `website/ec.config.mjs` and dynamic `MARKETING_ROUTES` link exclusions in `website/astro.config.mjs`, build `/blog/`, `/blog/<slug>/`, and `/rss.xml`, add RSS `<head>` discovery and Footer link, register dynamic routes, commit 5 OG cards (with responsive title sizing), and extend `llms-marketing.mjs`.

**Depends on:** Phase 1 committed.

**Edit:**
- `website/ec.config.mjs` (create)
- `website/astro.config.mjs`
- `website/src/content.config.ts`
- `website/src/marketing/layouts/MarketingLayout.astro`
- `website/src/marketing/site.ts`
- `website/src/marketing/routes.mjs`
- `website/src/pages/blog/index.astro` (create)
- `website/src/pages/blog/[slug].astro` (create)
- `website/src/pages/rss.xml.ts` (create)
- `website/scripts/og-image.mjs`
- `website/public/og/blog.png` (generated & committed)
- `website/public/og/blog-1m-span-llm-observability-benchmark.png` (generated & committed)
- `website/public/og/blog-replacing-seven-containers-with-one-rust-binary.png` (generated & committed)
- `website/public/og/blog-tracking-coding-agent-spend-across-engineering-teams.png` (generated & committed)
- `website/public/og/blog-opentelemetry-genai-openinference-openllmetry-guide.png` (generated & committed)
- `website/scripts/llms-marketing.mjs`
- `website/scripts/llms-marketing.test.mjs`

### Contracts & Steps

1. Create `website/ec.config.mjs` (MUST be a separate `ec.config.mjs` file rather than inline `expressiveCode.plugins` inside `astro.config.mjs`, because `starlight-openapi` uses `<Code>` from `@astrojs/starlight/components`, which requires JSON-serializable options in `astro.config.mjs` and automatically loads `./ec.config.mjs` via `virtual:astro-expressive-code/ec-config`):
   ```js
   // Expressive Code config loaded automatically by astro-expressive-code for Markdown and <Code>.
   export default {
     plugins: [
       {
         name: "copy-button-aria-label",
         hooks: {
           postprocessRenderedBlock({ renderData }) {
             const walk = (node) => {
               if (!node || typeof node !== "object") return;
               if (
                 node.tagName === "button" &&
                 node.properties?.title &&
                 !node.properties["aria-label"]
               ) {
                 node.properties["aria-label"] = String(node.properties.title);
               }
               if (Array.isArray(node.children)) {
                 for (const child of node.children) walk(child);
               }
             };
             walk(renderData.blockAst);
           },
         },
       },
     ],
   };
   ```
   And in `website/astro.config.mjs`: import `MARKETING_ROUTES` alongside `ALWAYS_NOINDEX` from `"./src/marketing/routes.mjs"` and configure `starlightLinksValidator` so links from `src/content/blog/*.md` (and docs pages in M5) to marketing `.astro` routes or `/rss.xml` pass Starlight's global link validator while keeping `/docs/**` and `#hash` validation active (`check-marketing.mjs` validates all marketing links independently):
   ```js
   starlightLinksValidator({
     exclude: ({ link }) => {
       const pathname = link.split(/[?#]/, 1)[0];
       return pathname === "/rss.xml" || MARKETING_ROUTES.includes(pathname);
     },
   }),
   ```
2. `website/src/content.config.ts`:
   - Import `{ glob } from "astro/loaders";`.
   - Add `blog` collection alongside `docs`:
     ```ts
     blog: defineCollection({
       loader: glob({ pattern: "*.md", base: "./src/content/blog" }),
       schema: z.object({
         title: z.string(),
         description: z.string(),
         date: z.string(),
         category: z.enum(["Benchmarks", "Architecture", "Engineering", "OpenTelemetry"]),
         author: z.string(),
         ogTagline: z.string(),
       }),
     }),
     ```
3. `website/src/marketing/layouts/MarketingLayout.astro`:
   - Set `<html lang="en" data-theme="dark">` (keeps Starlight's Expressive Code dark syntax theme locked even when a visitor's OS prefers light mode!).
   - Accept optional `ogType?: "website" | "article"` prop (default `"website"`) and emit `<meta property="og:type" content={ogType} />`.
   - Add `<link rel="alternate" type="application/rss+xml" title="cetra blog" href="/rss.xml" />` inside `<head>`.
4. `website/src/marketing/site.ts`:
   - Add `{ label: "Blog", href: "/blog/", route: "/blog/" }` to the `Developers` column of `FOOTER` (top `NAV` stays at 6 links per Design D8).
5. `website/src/marketing/routes.mjs`:
   - Import `{ listBlogSlugs }` from `"./data/blog.mjs"`.
   - Append `"/blog/"` and `...listBlogSlugs().map((slug) => \`/blog/${slug}/\`)` to `MARKETING_ROUTES` (total marketing routes: `18 + 5 = 23`).
6. Create `website/src/pages/rss.xml.ts`:
   ```ts
   import type { APIRoute } from "astro";
   import { buildRssXml, loadBlogPosts } from "../marketing/data/blog.mjs";

   export const GET: APIRoute = () => {
     const xml = buildRssXml(loadBlogPosts());
     return new Response(xml, {
       headers: { "Content-Type": "application/xml; charset=utf-8" },
     });
   };
   ```
7. Create `website/src/pages/blog/index.astro`:
   - Imports `loadBlogPosts` from `"../../marketing/data/blog.mjs"` and `formatDate` from `"../../marketing/data/compare.mjs"`.
   - Uses `MarketingLayout` (`title="Blog"`, `description="Engineering deep-dives, reproducible LLM observability benchmarks, OpenTelemetry guides and coding-agent cost tracking from the cetra team."` — 139 chars `<= 160`, `route="/blog/"`, `ogImage="/og/blog.png"`, `ogAlt`, `jsonLd: [webPageSchema({ name: "Blog · cetra", description, path: "/blog/" }), breadcrumbSchema([{ name: "Home", path: "/" }, { name: "Blog", path: "/blog/" }])]`).
   - Sections: Hero (`tone="ink"`, `h1`: `"Engineering blog."`, RSS feed link `<a href="/rss.xml">RSS feed</a>`), Article list (`tone="raised"`, `divider`, `<h2 id="blog-list-title" class="visually-hidden">All articles</h2>`, 2-column grid of rich editorial cards showing category pill, `formatDate(post.date)`, `${post.readingMinutes} min read`, `<h3><a href={\`/blog/${post.slug}/\`}>{post.title}</a></h3>`, description), and `<ClosingCta ref="blog-index-bottom" />` (`tone="ink"`).
8. Create `website/src/pages/blog/[slug].astro`:
   - Explicit `getStaticPaths()` using Astro 7 `entry.id` (NOT `entry.slug`):
     ```ts
     import { getCollection, render } from "astro:content";
     export async function getStaticPaths() {
       const entries = await getCollection("blog");
       return entries.map((entry) => ({
         params: { slug: entry.id },
         props: { entry },
       }));
     }
     ```
   - Imports `estimateReadingMinutes, loadBlogPosts` from `"../../marketing/data/blog.mjs"`, `formatDate` from `"../../marketing/data/compare.mjs"`, `signupUrl` from `"../../marketing/site"`, and `blogPostingSchema, breadcrumbSchema` from `"../../marketing/lib/seo.mjs"`.
   - Calls `const { Content, headings } = await render(entry);`, `const slug = entry.id;`, `const readingMinutes = estimateReadingMinutes(entry.body ?? "");`.
   - Uses `MarketingLayout` (`title={entry.data.title}`, `description={entry.data.description}`, `route={`/blog/${slug}/`}`, `ogType="article"`, `ogImage={`/og/blog-${slug}.png`}`, `ogAlt={\`${entry.data.title}: ${entry.data.ogTagline}\`}`, `jsonLd={[blogPostingSchema({ headline: entry.data.title, description: entry.data.description, path: \`/blog/${slug}/\`, datePublished: entry.data.date, image: \`/og/blog-${slug}.png\`, authorName: entry.data.author }), breadcrumbSchema([{ name: "Home", path: "/" }, { name: "Blog", path: "/blog/" }, { name: entry.data.title, path: \`/blog/${slug}/\` }])]}`).
   - Article layout & CSS traps solved explicitly:
     - Wrap the article section in `<div class="blog-article">` with `.blog-article :global(.section) { overflow: clip; }` so `position: sticky` works on the right TOC (since `Section.astro` defaults to `overflow: hidden`!).
     - Header: Back link (`← All articles` -> `/blog/`), category pill, `formatDate(entry.data.date)`, `${readingMinutes} min read`, `entry.data.author`, `<h1>{entry.data.title}</h1>`, lede (`entry.data.description`).
     - Desktop 2-column grid (main `.prose-article` + sticky right sidebar containing `<nav aria-label="On this page">` with `<p class="toc-title">On this page</p>` — MUST be `<p>`, NEVER `<h3>`/`<h4>` so heading hierarchy stays `h1 -> h2`! — listing `headings.filter((h) => h.depth === 2)` with `#${h.slug}` links, PLUS a compact contextual CTA card right below the TOC whose title is also `<p>` (never `<h3>`/`<h4>`) linking to `signupUrl(\`blog-${slug}\`)` `"Start free"` and `"/self-hosting/"` `"Self-host"`!).
     - Expressive Code dark styling on `.prose-article :global(.expressive-code)` mapping ALL 20 Starlight-dependent Expressive Code CSS variables directly to `tokens.css` (NOT dead `--astro-code-*` variables!):
       ```css
       .prose-article :global(.expressive-code) {
         margin-block: var(--space-5);
         --ec-codeBg: var(--c-ink-0);
         --ec-frm-edBg: var(--c-ink-0);
         --ec-frm-trmBg: var(--c-ink-0);
         --ec-frm-edTabBarBg: var(--c-ink-2);
         --ec-frm-edTabBarBrdCol: var(--line-strong);
         --ec-frm-edTabBarBrdBtmCol: var(--line);
         --ec-frm-edActTabBg: var(--c-ink-0);
         --ec-frm-edActTabFg: var(--fg);
         --ec-frm-edActTabIndTopCol: var(--accent);
         --ec-frm-trmTtbBg: var(--c-ink-2);
         --ec-frm-trmTtbFg: var(--fg-muted);
         --ec-frm-trmTtbDotsFg: var(--fg-muted);
         --ec-frm-trmTtbBrdBtmCol: var(--line);
         --ec-brdCol: var(--line-strong);
         --ec-brdRad: var(--radius);
         --ec-codeFontFml: var(--font-mono);
         --ec-codeFontSize: var(--text-sm);
         --ec-codeLineHt: 1.65;
         --ec-uiFontFml: var(--font-body);
         --ec-frm-inlBtnFg: var(--fg-muted);
         --ec-frm-inlBtnBg: var(--fg);
         --ec-frm-inlBtnBrd: var(--line-strong);
         --ec-frm-shdCol: transparent;
       }
       ```
     - Styled `.prose-article` typography, tables (`.prose-article :global(table)` with horizontal scroll safety), blockquotes, and inline `code`.
     - Related articles strip (`tone="raised"`, `divider`, `<h2 id="blog-more-title">More from the blog</h2>`) linking to the other 3 posts (with `<h3>` card titles) + `<a href="/rss.xml">Subscribe via RSS</a>`.
     - `<ClosingCta ref={`blog-${slug}-bottom`} />` (`tone="ink"`).
9. Update `website/scripts/og-image.mjs`:
   - Import `loadBlogPosts` from `"../src/marketing/data/blog.mjs"`.
   - In `renderCard`, adapt `h1` font size for longer blog titles so cards never overflow `1200×630` (`const h1Size = title.length > 68 ? 44 : title.length > 48 ? 52 : 66;`).
   - Append `public/og/blog.png` + `public/og/blog-${post.slug}.png` cards:
     - Hub card: `{ file: "public/og/blog.png", eyebrow: "ENGINEERING BLOG", title: "Engineering notes from cetra.", tagline: "Reproducible benchmarks, Rust columnar storage, coding-agent spend and OpenTelemetry.", domain: "cetra.sh/blog" }`.
     - Post cards: `{ file: \`public/og/blog-${post.slug}.png\`, eyebrow: \`BLOG · ${post.category.toUpperCase()}\`, title: post.title, tagline: post.ogTagline, domain: \`cetra.sh/blog/${post.slug}\` }`.
   - Run `pnpm --dir website exec node scripts/og-image.mjs --only blog` so ONLY the 5 `public/og/blog*.png` files are written (confirm zero diffs on existing PNGs).
10. Update `website/scripts/llms-marketing.mjs` & `llms-marketing.test.mjs`:
    - Add optional `posts = []` to `data` (populated in `main()` from `loadBlogPosts()`).
    - Add `- [Blog](${SITE_URL}/blog/): Engineering writeups on LLM observability benchmarks, single-binary Rust storage, coding-agent cost tracking and OpenTelemetry.` to `buildLlmsIndexBlock` (when `posts.length > 0`).
    - Add `### Blog (${SITE_URL}/blog/)` listing each post (`- [${p.title}](${SITE_URL}/blog/${p.slug}/) (${p.date}): ${p.description}`) to `buildLlmsFullBlock` (when `posts.length > 0`).
    - Update `llms-marketing.test.mjs` to include `posts` in `liveData()` and assert `/blog/` and all 4 post URLs.

### Done when

- `pnpm --dir website exec node scripts/og-image.mjs --only blog` writes all 5 `website/public/og/blog*.png` files (zero modifications to existing PNGs).
- `pnpm --dir website run check` passes completely (`check-marketing: 23 pages ok`, all internal links valid, every blog post under 350 KB, zero banned words, lowercase `cetra`, zero unnamed buttons).
- Verify `website/dist/rss.xml` exists, starts with `<?xml version="1.0" encoding="UTF-8"?>`, contains all 4 `/blog/<slug>/` links, and is NOT listed in `website/dist/sitemap-0.xml`.
- Verify `website/dist/blog/1m-span-llm-observability-benchmark/index.html` contains `BlogPosting`, `BreadcrumbList`, `og:type" content="article"`, `ref=blog-1m-span-llm-observability-benchmark`, `aria-label="Copy to clipboard"`, and does NOT contain `"cetra is not released yet"`.

**Commit:** `website: launch /blog/, /rss.xml feed, OG cards and llms.txt blog summaries`
