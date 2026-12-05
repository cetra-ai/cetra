# M1b: Core Web Vitals (`LiveEmbed` Posters), Site Hygiene & Host Lockdown

This plan implements Milestone **M1b** of `docs/website/01-seo-growth-design.md`: adding SSR static poster screenshots and origin preconnect underneath all three homepage `<LiveEmbed>` instances, adding a custom branded 404 page (disabling Starlight's default `/404`), validating `dist/404.html` and ignoring `<code>` blocks in `check-marketing.mjs`, generating PNG/Apple touch icons, promoting `Benchmarks` into the top navigation, deduplicating hidden links on `/integrations/`, deleting the unused legacy `Compare.astro`, and locking down production `workers_dev: false` with `just docs-deploy main`.

## Prerequisites

- Base branch: `seo-growth` in `.claude/worktrees/seo-growth` (after M1a commits `40bcc61`).
- Playwright Chromium is installed locally for generating `apple-touch-icon.png` and `favicon-48x48.png`.

## Read first

- `docs/website/01-seo-growth-design.md` (§2.2 items 1, 5, 6, 7; §6 M1b)
- `website/src/marketing/components/LiveEmbed.astro` and `website/src/marketing/lib/embed-host.ts`
- `website/src/marketing/home/Hero.astro`, `Chapters.astro`, `AgentEra.astro`
- `website/src/marketing/layouts/MarketingLayout.astro`, `website/src/marketing/site.ts`
- `website/src/pages/integrations.astro`
- `website/scripts/check-marketing.mjs` and `website/scripts/check-marketing.test.mjs`
- `website/wrangler.jsonc`, `justfile` (lines 440–458), `website/README.md`

## What it is, and what it is not

- **In scope:** SSR poster screenshots for all 3 homepage `<LiveEmbed>` instances (`Hero`, `Chapters`, `AgentEra`) + demo preconnect; custom `404.astro` + `disable404Route: true` + `check-marketing.mjs` validation of `dist/404.html` and `<code>` exclusion in banned-word scans; PNG favicons (`apple-touch-icon.png`, `favicon-48x48.png`); `Benchmarks` in `NAV`; deduplicated `any-language` DOM in `integrations.astro`; removal of unused `Compare.astro`; `workers_dev: false` + `just docs-deploy main` custom-domain URL output.
- **Out of scope:** `?ref=` signup attribution, `/contact/` form, `/benchmarks/` CTAs, `/security/` updates (M2); `/compare/*` (M3); `/blog/*` (M4); solution pages and migration guides (M5).

## Decisions this plan relies on

| ID | Summary |
|---|---|
| `01-seo-growth-design` D7 | SSR poster screenshots underneath all 3 homepage `<LiveEmbed>` instances with aspect-safe cover framing (`object-fit: cover; object-position: top`) |
| `01-seo-growth-design` D8 | `workers_dev: false` + `just docs-deploy main` emits `https://cetra.sh/`; top nav stays ≤ 6 links (`Benchmarks` makes 5 visible now, 6 after M3 adds `Compare`) |
| `01-seo-growth-design` §2.2 item 1 | `dist/404.html` validated as a `noindex`, non-sitemap page (never listed in `sitemap-0.xml`) |

## Versions

No new npm or Cargo dependencies.

## Phase dependency graph

```
Phase 1 (LiveEmbed SSR posters + preconnect)
Phase 2 (Custom 404, check-marketing upgrades, PNG icons, nav, integrations dedup, delete Compare.astro)
Phase 3 (workers_dev: false + just docs-deploy main + README)
```

All three phases touch strictly disjoint files and run in **parallel** in separate worktrees cut from the same base commit on `seo-growth`.

---

## Phase 1: SSR poster screenshots & origin preconnect for `<LiveEmbed>`

**Goal:** Render Astro-optimized static poster screenshots underneath all three homepage `<LiveEmbed>` instances with high-priority hero loading, demo origin preconnect, and tab-switch poster fallback before iframe readiness.

**Edit:**
- `website/src/marketing/components/LiveEmbed.astro`
- `website/src/marketing/lib/embed-host.ts`
- `website/src/marketing/home/Hero.astro`
- `website/src/marketing/home/Chapters.astro`
- `website/src/marketing/home/AgentEra.astro`
- `website/src/pages/index.astro`

**Contracts:**

In `website/src/marketing/components/LiveEmbed.astro`:
```ts
import type { ImageMetadata } from "astro";
import { Image } from "astro:assets";

interface Props {
  id: string;
  iframeTitle: string;
  label: string;
  caption?: string;
  height?: number;
  mobileHeight?: number;
  mobileMinWidth?: number;
  captionAlign?: "center" | "start";
  alert?: { rule: string; channel: string };
  /** Static SSR fallback screenshot rendered underneath the iframe until data-embed-ready="true". */
  poster?: ImageMetadata;
  /** Accessible alt text for the poster screenshot (required whenever poster is passed). */
  posterAlt?: string;
  /** True for the above-the-fold Hero embed (loading="eager", fetchpriority="high"). */
  posterPriority?: boolean;
  /** Optional map of EmbedTarget.key -> { src, alt } for swapping poster on tab switches before ready. */
  posterMap?: Record<string, { src: string; alt: string }>;
}
```
- Render `<Image>` inside `.embed-stage` right before `<iframe class="embed-iframe">` when `poster` is provided:
  - `class="embed-poster"`, `data-embed-poster`, `alt={posterAlt ?? iframeTitle}`, `width={1200}`, `format="webp"`, `loading={posterPriority ? "eager" : "lazy"}`, `fetchpriority={posterPriority ? "high" : undefined}`, `decoding={posterPriority ? "sync" : "async"}`.
  - Render `.embed-loader` ONLY when `!poster`: `{!poster && <div class="embed-loader" aria-hidden="true"><span class="embed-pulse"></span></div>}` so the SSR poster stays crisp and unobstructed while the iframe boots.
  - Base CSS:
    - `.embed-poster { position: absolute; inset: 0; width: 100%; height: 100%; object-fit: cover; object-position: top left; transition: opacity 0.22s ease, visibility 0.22s ease; pointer-events: none; z-index: 0; }`
    - `.live-embed[data-embed-ready="true"] .embed-poster { opacity: 0; visibility: hidden; }`
    - Add `z-index: 1;` to the base `.embed-iframe` rule (stacking order: `poster: 0 < iframe: 1 < loader: 2 < alert: 15 < toast: 20`).
    - Add `.embed-poster` to `@media (prefers-reduced-motion: reduce)` alongside `.embed-iframe` (`transition: none;`).
  - Mobile CSS (`@media (width < 768px)`): add `.live-embed:not([data-embed-ready="true"]) .embed-stage { overflow-x: hidden; }` so the hidden 760 px iframe cannot create horizontal scroll past the poster before readiness.
  - When `posterMap` is provided, emit `<script type="application/json" data-embed-posters is:inline set:html={JSON.stringify(posterMap).replaceAll("<", "\\u003c")} />`.

In `website/src/marketing/lib/embed-host.ts`:
- Read optional `posterImg = root.querySelector<HTMLImageElement>("[data-embed-poster]")` and parse optional `root.querySelector<HTMLScriptElement>("[data-embed-posters]")?.textContent` inside a `try/catch` into `posterMap: Record<string, { src: string; alt: string }> | null`.
- Inside `applyMeta(target)`: if `!ready && posterImg && posterMap?.[target.key]`, let `next = posterMap[target.key]`; if `posterImg.getAttribute("src") !== next.src`, set `posterImg.src = next.src` and `posterImg.removeAttribute("srcset")`; set `posterImg.alt = next.alt`.

Exact poster mappings:
- `website/src/marketing/home/Hero.astro`:
  - Import `heroPoster from "../../assets/screenshots/marketing-trace-view.png"`.
  - Pass `poster={heroPoster}`, `posterAlt={initialHero.alt}`, `posterPriority={true}`.
- `website/src/marketing/home/Chapters.astro`:
  - Import:
    - `traceCodingPoster from "../../assets/screenshots/marketing-trace-page-coding.png"`
    - `traceVoicePoster from "../../assets/screenshots/marketing-trace-page-voice.png"`
    - `traceSupportPoster from "../../assets/screenshots/marketing-trace-page.png"`
    - `exploreAskPoster from "../../assets/screenshots/marketing-assistant.png"`
    - `exploreSqlPoster from "../../assets/screenshots/sql-console.png"`
    - `exploreSearchPoster from "../../assets/screenshots/traces-filters.png"`
    - `issuesPoster from "../../assets/screenshots/marketing-issue.png"`
    - `evaluatePoster from "../../assets/screenshots/marketing-evaluate.png"`
    - `promptsPoster from "../../assets/screenshots/marketing-playground.png"`
    - `alertPoster from "../../assets/screenshots/marketing-alerts.png"`
  - Use `getImage({ src, width: 1200, format: "webp" })` from `"astro:assets"` in frontmatter to build `posterMap` keyed by exact `Chapters.astro` `EmbedTarget.key` values: `"trace:coding"`, `"trace:voice"`, `"trace:support"`, `"explore:ask"`, `"explore:sql"`, `"explore:search"`, `"issues"`, `"evaluate"`, `"prompts"`, `"alert"`. Use `panel.alt` from `panelsOf(...)` for the 8 story/shared keys, and these exact alt strings for the 2 SQL/Search explore examples:
    - `"explore:sql"`: `"The cetra SQL console running a query over traces grouped by release, showing correctness and cost per answer."`
    - `"explore:search"`: `"The cetra trace list filtered by full-text search for password, showing matching prompts and outputs."`
  - Pass `poster={traceCodingPoster}`, `posterAlt={initialShowcase.alt}`, `posterMap={posterMap}` to `<LiveEmbed id="showcase-embed" ... />`.
- `website/src/marketing/home/AgentEra.astro`:
  - Import `costPoster from "../../assets/screenshots/dashboard-custom.png"`.
  - Pass `poster={costPoster}`, `posterAlt="cetra custom dashboard showing LLM cost by feature and cost by model over the last 7 days."`.
- `website/src/pages/index.astro`:
  - Import `DEFAULT_DEMO_ORIGIN` from `"../marketing/data/embeds.mjs"` and `CLOUD` from `"../marketing/site"`.
  - Compute `const demoOrigin = import.meta.env.PUBLIC_DEMO_URL || DEFAULT_DEMO_ORIGIN;`.
  - Pass `<link rel="preconnect" href={demoOrigin} slot="head" />` (no `crossorigin`, so the non-CORS `<iframe>` reuses the connection) and `<link rel="dns-prefetch" href={new URL(CLOUD.signup).origin} slot="head" />` inside `<MarketingLayout>`.

**Steps:**
1. Update `LiveEmbed.astro` with poster props, Astro `<Image>`, CSS layering/cross-fade, and optional `posterMap` JSON script.
2. Update `embed-host.ts` to swap poster `src`/`alt` when `select()` runs before `ready`.
3. Wire posters in `Hero.astro`, `Chapters.astro`, and `AgentEra.astro`.
4. Add `preconnect` / `dns-prefetch` links in `index.astro` via `slot="head"`.

**Tests:**
- Run `pnpm --dir website exec astro check` (0 errors).
- Run `pnpm --dir website run check` and verify `website/dist/index.html` contains `fetchpriority="high"`, 3 `<img ... data-embed-poster` elements with non-empty `alt` text, `rel="preconnect" href="https://demo.cetra.sh"`, and passes `check-marketing.mjs` within the 350 KB page-weight cap.

**Done when:**
- `pnpm --dir website exec biome check .`
- `pnpm --dir website run check`

**Commit:** `website: add SSR poster screenshots and preconnect to homepage live embeds`

---

## Phase 2 (parallel with Phases 1 & 3): Custom 404, `check-marketing.mjs` upgrades, PNG icons, nav promotion, `integrations.astro` dedup & dead-file cleanup

**Goal:** Add a branded custom 404 page, validate `404.html` and ignore `<code>` blocks in `check-marketing.mjs`, generate PNG/Apple touch icons, promote `Benchmarks` to top nav, deduplicate hidden `any-language` links in `integrations.astro`, and remove unused `Compare.astro`.

**Edit:**
- `website/src/pages/404.astro` (new)
- `website/astro.config.mjs`
- `website/src/marketing/layouts/MarketingLayout.astro`
- `website/scripts/check-marketing.mjs`
- `website/scripts/check-marketing.test.mjs`
- `website/scripts/og-image.mjs`
- `website/public/apple-touch-icon.png` (new)
- `website/public/favicon-48x48.png` (new)
- `website/src/marketing/site.ts`
- `website/src/pages/integrations.astro`
- `website/src/marketing/home/Compare.astro` (delete)

**Contracts:**

1. **`MarketingLayout.astro` optional `noindex` & `omitCanonical` props:**
   ```ts
   interface Props {
     title: string;
     description: string;
     route: string;
     ogImage?: string;
     ogAlt?: string;
     jsonLd?: Record<string, unknown> | readonly Record<string, unknown>[];
     /** Force noindex regardless of routes.mjs (used by 404.astro). */
     noindex?: boolean;
     /** Omit <link rel="canonical"> (used by 404.astro). */
     omitCanonical?: boolean;
   }
   ```
   - Also emit PNG icon tags in `<head>` alongside `favicon.svg`:
     ```html
     <link rel="icon" href="/favicon.svg" type="image/svg+xml" />
     <link rel="icon" href="/favicon-48x48.png" type="image/png" sizes="48x48" />
     <link rel="apple-touch-icon" href="/apple-touch-icon.png" sizes="180x180" />
     ```
   - Also add those two `<link>` tags to `starlight({ head: [...] })` in `website/astro.config.mjs`, and set `disable404Route: true` in `starlight({ ... })`.

2. **`website/src/pages/404.astro`:**
   - Uses `<MarketingLayout title="Page not found" description="The page you asked for is not here. Browse the docs, benchmarks, pricing, or integrations." route="/404/" noindex omitCanonical>`.
   - Single `<h1>` (`"Page not found."`), short muted message, quick links (`Home`, `Docs`, `Benchmarks`, `Pricing`, `Integrations`), and a compact `CopyCommand` for quick self-host install (`INSTALL_COMMANDS`).

3. **`website/scripts/check-marketing.mjs` upgrades:**
   - Add exported helper `stripCodeTags(html)` that removes `/<code\b[^>]*>[\s\S]*?<\/code>/gi` blocks before `BANNED_WORD` / `CETRA_CAPS` scanning on `bodyHtml` (leaving headings, links, alt, aria-label, title, and description scanning unchanged).
   - Update `checkPage(route, html, { noindex, distFiles, launched, checkCanonical = true })`: when `checkCanonical` is `true` (default), enforce `canonical?.get("href") === expectedCanonical`; when `checkCanonical` is `false`, assert `if (canonical) findings.push("canonical not allowed");`.
   - In `checkSitemap(xml, launched)`, also reject `"/404/"` and `"/404.html"` with `sitemap lists noindex page /404/` (or `/404.html`).
   - In `run()`, validate `dist/404.html`:
     - Verify `distFiles.has("/404.html")` (else push `"/404.html: page not built"`).
     - Call `checkPage("/404/", readFileSync(join(DIST, "404.html"), "utf8"), { noindex: true, distFiles, checkCanonical: false })`.

4. **PNG icons in `website/scripts/og-image.mjs`:**
   - Add rendering of `website/public/favicon-48x48.png` (48×48, `omitBackground: true`) and `website/public/apple-touch-icon.png` (180×180, solid `#0f766e` background so iOS squircle masking has no black corners) from `website/public/favicon.svg`, supporting an optional `--icons-only` CLI flag so running `pnpm --dir website exec node scripts/og-image.mjs --icons-only` writes only the two icon PNGs without touching existing `og*.png` files.

5. **Top nav in `website/src/marketing/site.ts`:**
   - Add `{ label: "Benchmarks", href: "/benchmarks/", route: "/benchmarks/" }` between `Integrations` and `Compare` in `NAV` (5 visible items now; 6 when `Compare` re-enables in M3).

6. **Deduplicate `any-language` in `website/src/pages/integrations.astro`:**
   - Remove the pre-rendered duplicate `anyLanguageItems.map(...)` tiles inside `<div class="any-language" data-any-language hidden>`, leaving `<ul class="tiles" role="list" aria-labelledby="any-language-title" data-any-language-list></ul>` empty in SSR HTML, change `<span class="group-count" data-any-count>{anyLanguageItems.length}</span>` (line 415) to `0`, and drop the now-unused `anyLanguageItems` constant (line 143).
   - In the client `<script>`, drop `stripTiles` and `shownAny` (avoiding Biome `noUnusedVariables`), query `anyList = strip.querySelector<HTMLElement>("[data-any-language-list]")`, and build `tileByIndex = new Map<number, HTMLElement>()` from `groupBlocks`. Inside `render()`, call `anyList?.replaceChildren()`, and for each `idx` in `anyLanguage`, look up `const src = tileByIndex.get(idx); if (!src) continue; const clone = src.cloneNode(true) as HTMLElement; clone.hidden = false; anyList?.append(clone);`.

7. **Delete unused `website/src/marketing/home/Compare.astro`:**
   - Verify zero imports remain (`grep` confirms none) and delete the file.

**Steps:**
1. Update `og-image.mjs` to also generate `favicon-48x48.png` and `apple-touch-icon.png` and run it.
2. Update `MarketingLayout.astro` (`noindex`, `omitCanonical`, `readonly` `jsonLd`, PNG icon `<link>`s) and `astro.config.mjs` (`disable404Route: true`, PNG icon `<link>`s in `head`).
3. Create `website/src/pages/404.astro`.
4. Update `check-marketing.mjs` and `check-marketing.test.mjs` (`stripCodeTags`, `checkCanonical = false` for `404.html`, `/404/` forbidden in `checkSitemap`, `run()` checking `dist/404.html`).
5. Add `Benchmarks` to `NAV` in `website/src/marketing/site.ts`.
6. Deduplicate `any-language` tiles in `website/src/pages/integrations.astro`.
7. Delete `website/src/marketing/home/Compare.astro`.

**Tests:**
- `website/scripts/check-marketing.test.mjs`:
  - `stripCodeTags` ignores banned words (`powerful`, `simply`) and `Cetra` inside `<code>...</code>` while still catching them in prose outside `<code>`.
  - `checkPage("/404/", ..., { noindex: true, distFiles, checkCanonical: false })` passes without `<link rel="canonical">` and fails if `noindex` is missing.
  - `checkSitemap` fails if `/404/` appears in `sitemap-0.xml`.
- Verify `dist/integrations/index.html` contains each language-agnostic integration href only once in the directory section (plus at most once in `Popular integrations`), and `dist/404.html` exists with `noindex`, no canonical, and branded content.

**Done when:**
- `pnpm --dir website exec biome check .`
- `pnpm --dir website run check`

**Commit:** `website: add custom 404, PNG icons, Benchmarks nav link, and deduplicate integrations DOM`

---

## Phase 3 (parallel with Phases 1 & 2): Production `workers_dev: false` & `just docs-deploy main`

**Goal:** Disable the duplicate `workers.dev` production host in `wrangler.jsonc` and update `just docs-deploy main` so production deploys emit `https://cetra.sh/` while PR previews keep `workers.dev`.

**Edit:**
- `website/wrangler.jsonc`
- `justfile`
- `website/README.md`

**Contracts:**
- `website/wrangler.jsonc`: set `"workers_dev": false` and keep `"preview_urls": true`.
- `justfile` (`docs-deploy` recipe, lines 451–457):
  ```bash
    if [ "{{branch}}" = main ]; then
      url="https://cetra.sh"
    else
      url="$(grep -oE 'https://{{branch}}-cetra-site\.[a-z0-9-]+\.workers\.dev' <<<"$out" | head -n1)"
      test -n "$url" || { echo "no workers.dev URL in the wrangler output" >&2; exit 1; }
    fi
    echo "url=$url/"
  ```
- `website/README.md`: update Deployment bullet for `main` to document `https://cetra.sh/` (`workers_dev: false`), keeping `pr-<number>` preview URL notes intact.

**Steps:**
1. Set `"workers_dev": false` in `website/wrangler.jsonc` and update its comment.
2. Update `docs-deploy` in `justfile` to output `url=https://cetra.sh/` on `main` and keep `workers.dev` extraction on `pr-*`.
3. Update `website/README.md` Deployment section.

**Tests:**
- Validate `website/wrangler.jsonc` parses cleanly with `pnpm --dir website exec wrangler deploy --dry-run` (or JSONC check + `biome check .`).
- Verify `just --summary` parses `justfile` with zero syntax errors.
- Verify `pnpm --dir website run check` passes.

**Done when:**
- `just --summary >/dev/null`
- `pnpm --dir website exec biome check .`
- `pnpm --dir website run check`

**Commit:** `website: disable production workers.dev host and emit cetra.sh in docs-deploy`
