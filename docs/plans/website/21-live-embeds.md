# Website live embeds — real `web/` screens on the homepage

> **Amended by D-W-30 (2026-12-02).** The site no longer links to a standalone demo: no "Try the demo" button, no `Demo` nav item, no "Open in demo" link on the previews. The previews keep loading the mock UI from `demo.cetra.sh` with `?embed=1`, and offer "Start free". The real demo is the cloud demo org (D187), reached after sign-up. `demoPath`, `buildFullDemoUrl`, `[data-embed-demo-link]`, the hero's demo nudge and `EmbedHostHandle.origin` were removed; `LiveEmbed.astro` falls back to `DEFAULT_DEMO_ORIGIN`.

Replace the static homepage screenshots in the Hero and all six Product Showcase tabs (`Trace`, `Explore & SQL`, `Issues`, `Evaluate`, `Prompts`, `Alerts`) with live interactive embeds of the real `web/` React application served from `demo.cetra.sh`. The existing `web/` components, Tailwind tokens, and mock datasets run inside two persistent cross-origin iframes (one in the Hero, one lazy-loaded in the Product Showcase) driven by an in-memory MSW fetch dispatcher (no Service Worker registration) and a `postMessage` navigation bridge, while the existing WebP screenshots remain underneath as instant first-paint posters and narrow-mobile / no-JS / offline fallbacks.

## Prerequisites

- Base branch: `feat/home-option-a` (`dcad694`, PR #331). Rebase onto `main` before merging if PR #331 merges first.
- Dedicated git worktree: `.claude/worktrees/live-embeds` on branch `feat/website-live-embeds`.
- Workspace dependencies installed from the worktree root before running checks:
  - `pnpm install --frozen-lockfile` (installs the pnpm workspace, including root `@biomejs/biome`, `web/`, and `website/`)
- `web/` production build (`web/dist/`) must stay 100% free of mock and embed-runtime code (`web/scripts/check-dist.mjs`).

## Read first

- `docs/mvp-decisions.md` — `D-C-22` (Web demo on mocks), `D-W-12` (Screenshots), `D-W-24` (Hero scenarios), `D-W-25` (Story switcher).
- `web/src/main.tsx`, `web/src/mocks/browser.ts`, `web/src/mocks/projects.ts`, `web/src/mocks/generated/handlers.ts` (lines 140–225).
- `web/src/routes/$org/route.tsx`, `web/src/routes/$org/$project/route.tsx`, `web/src/routes/$org/$project/traces/$traceId.tsx`, `web/src/routes/$org/$project/traces/index.tsx` (lines 415–445), `web/src/routes/$org/$project/issues/$issueId.tsx`, `web/src/routes/$org/$project/experiments/compare.tsx`, `web/src/routes/$org/$project/playground/index.tsx` (lines 55–125, 325–365, 480–640, 740–780, 1100–1125).
- `web/src/components/assistant/assistant-panel.tsx` (lines 112–165, 310–355), `web/src/lib/assistant/panel.ts`, `web/src/lib/assistant/context.ts` (lines 175–210).
- `web/src/components/theme-provider.tsx`, `web/src/components/page-toolbar.tsx`, `web/src/components/payload/format-switch.tsx`, `web/src/components/trace/trace-view.tsx` (lines 90–160), `web/src/components/trace/span-detail.tsx` (lines 40–60, 140–167), `web/src/components/session/session-view.tsx` (lines 160–215), `web/src/components/facets/facet-panel.tsx` (lines 50–60), `web/src/lib/list-layout.ts`, `web/src/lib/search/traces.ts` (lines 80–90).
- `web/scripts/check-dist.mjs`, `web/src/test/type-scale.test.ts`.
- `website/src/marketing/home/Hero.astro`, `website/src/marketing/home/Chapters.astro`, `website/src/marketing/data/stories.mjs`, `website/src/marketing/data/stories.test.mjs`, `website/src/marketing/components/Frame.astro`, `website/src/marketing/components/Tabs.astro`, `website/src/marketing/lib/tabs.ts`, `website/src/marketing/site.ts`, `website/scripts/check-marketing.mjs`.

## What it is, and what it is not

**What works when done:**
- `web/` supports a compile-time-gated chromeless embed mode (`?embed=1`) in `demo` and `dev` builds only (`web/dist/` production builds compile it out completely).
- In embed mode, `web/` intercepts same-origin `/api/` `fetch()` calls in-memory via MSW's `getResponse` with lazy per-project dataset creation (zero Service Worker registration, avoiding third-party SW blocking in Safari/private browsing and cutting initial boot time).
- All 7 homepage screens render live using the exact `web/` React/Tailwind components:
  1. **Hero Trace** (`support`, `coding`, `voice`, `extraction`): `/acme/<slug>/traces/<hero-id>?mode=timeline`
  2. **Showcase — Trace** (`support`: session `sess-0142`; `coding`: transcript wide; `voice`: audio turn with playable WAV waveforms; `extraction`: filtered 200-invoice batch table)
  3. **Showcase — Explore & SQL**: standalone `/acme/support-bot/embed/assistant?conversation=01900000-0000-7000-8000-000000570801` with interactive chat & SQL transcript
  4. **Showcase — Issues**: `/acme/support-bot/issues/01900000-0000-7000-8000-000000570105`
  5. **Showcase — Evaluate**: `/acme/invoice-pipeline/experiments/compare?ids=01900000-0000-7000-8000-000000570931,01900000-0000-7000-8000-000000570932`
  6. **Showcase — Prompts**: `/acme/support-bot/playground?prompt=support-reply&version=2&compare=3&vars=...&autorun=1` (pre-filled variables + live streaming v2 vs v3 side by side)
  7. **Showcase — Alerts**: `/acme/support-bot/alerts?rule=01900000-0000-7000-8000-000000570205`
- The homepage mounts at most **2 iframes** (Hero immediate, Showcase lazy via `IntersectionObserver`), never reparents either iframe, switches stories and tabs instantaneously via `postMessage` (`cetra:navigate`), and fades each iframe in over its crisp WebP poster once `cetra:embed-ready` arrives.
- Phones (`< 768px`), no-JS clients, and offline/blocked-demo clients display the existing scrollable WebP screenshots cleanly.
- Local testing works with `?demo=http://127.0.0.1:<port>` on `localhost` / `127.0.0.1` (and build-time `PUBLIC_DEMO_URL`), rejected on non-localhost hosts.

**What is out of scope:**
- Hand-coded HTML/CSS replicas of `web/` components (rejected by user).
- Embedding `AgentEra.astro`'s static `marketing-coding-cost` card (stays a `Frame` image; only Hero + the 6 Product Showcase tabs are live embeds).
- Changing `cetra-web-demo` Worker headers or custom domain setup (`web/wrangler.jsonc` already serves static assets without `X-Frame-Options` or `frame-ancestors`).
- Re-capturing `website/src/assets/screenshots/*.png` or changing `website/src/marketing/data/stories.mjs` captions/entries (kept intact as instant first-paint posters and fallbacks).
- Updating `docs/mvp-decisions.md` or merging PR #331 (separate PR; merge only when user asks).

## Decisions this plan relies on

| ID | Summary |
|---|---|
| `D-C-22` | `web/` deploys its mock-backed demo (`pnpm --dir web build:demo` → `web/dist-demo/`) to `cetra-web-demo` (`https://demo.cetra.sh`); `web/dist/` production builds must remain mock-free (`check-dist.mjs`). |
| `D-W-12` | Existing `marketing-*.png` screenshots remain committed under `website/src/assets/screenshots/` and checked by `check-screenshots.mjs`. |
| `D-W-24` | Hero offers four stories in fixed order: `support`, `coding`, `voice`, `extraction`. |
| `D-W-25` | Hero and Showcase story pickers stay synchronized via `?story=` and switch both pickers together. |
| User (2026-12-01) | Reuse exact `web/` code via iframe embed (Option A), cover both Hero and all 6 Product Showcase tabs, and deliver on a new PR separate from PR #331. |

## Versions

No new dependencies are added to `web/package.json`, `website/package.json`, or `Cargo.toml`.

Existing packages relied upon (already pinned in lockfiles):
- `web/`: `msw@3.0.7` (exports `getResponse`, `http`, `HttpResponse`, `type HttpHandler`), `@tanstack/react-router@1.170.46`, `vitest@5.1.1`.
- `website/`: `astro@7.4.13`, `@astrojs/check@0.9.12`.

## Dependency graph

```
Phase 1 (web: embed detection + in-memory MSW fetch)
   │
   ▼
Phase 2 (web: chromeless layouts + /embed/assistant + postMessage bridge)
   │
   ▼
Phase 3 (web: embed-safe defaults across views + main.tsx wiring + check-dist)
   │
   │                         Phase 4 (website: embeds.mjs + embed-host.ts + LiveEmbed.astro)
   │                            │
   └──────────────┬─────────────┘
                  ▼
Phase 5 (website: wire Hero.astro & Chapters.astro + story-sync + end-to-end browser check)
```

**Parallelizability:**
- Phase 4 (`website/` only) touches zero files in `web/` and can run in parallel with Phases 1–3 (`web/` only).
- Phases 1 → 2 → 3 are strictly sequential in `web/`.
- Phase 5 depends on Phase 3 (for live end-to-end verification against `web/` demo build) and Phase 4 (for `LiveEmbed.astro` and `embeds.mjs`).

**Files touched per phase:**
- **Phase 1:** `web/src/lib/embed.ts`, `web/src/lib/embed.test.ts`, `web/src/mocks/browser-handlers.ts`, `web/src/mocks/browser.ts`, `web/src/mocks/embed-fetch.ts`, `web/src/mocks/embed-fetch.test.ts`
- **Phase 2:** `web/src/lib/embed-bridge.ts`, `web/src/lib/embed-bridge.test.ts`, `web/src/lib/assistant/panel.ts`, `web/src/components/assistant/assistant-panel.tsx`, `web/src/routes/$org/route.tsx`, `web/src/routes/$org/$project/route.tsx`, `web/src/routes/$org/$project/embed/assistant.tsx`, `web/src/routes/$org/$project/embed/assistant.test.tsx` (`web/src/routeTree.gen.ts` is regenerated by `pnpm --dir web gen:routes`, git-ignored and not committed)
- **Phase 3:** `web/src/components/theme-provider.tsx`, `web/src/components/theme-provider.test.tsx`, `web/src/components/page-toolbar.tsx`, `web/src/components/payload/format-switch.tsx`, `web/src/components/trace/trace-view.tsx`, `web/src/components/trace/span-detail.tsx`, `web/src/components/session/session-view.tsx`, `web/src/components/facets/facet-panel.tsx`, `web/src/lib/list-layout.ts`, `web/src/lib/search/traces.ts`, `web/src/routes/$org/$project/traces/$traceId.tsx`, `web/src/routes/$org/$project/issues/$issueId.tsx`, `web/src/routes/$org/$project/experiments/compare.tsx`, `web/src/routes/$org/$project/playground/index.tsx`, `web/src/routes/$org/$project/playground/index.test.tsx`, `web/src/lib/analytics-catalog.test.ts`, `web/src/main.tsx`, `web/scripts/check-dist.mjs`
- **Phase 4:** `website/src/marketing/data/embeds.mjs`, `website/src/marketing/data/embeds.test.mjs`, `website/src/marketing/lib/embed-host.ts`, `website/src/marketing/components/LiveEmbed.astro`
- **Phase 5:** `website/src/marketing/lib/tabs.ts`, `website/src/marketing/lib/story-sync.ts`, `website/src/marketing/home/Hero.astro`, `website/src/marketing/home/Chapters.astro`, `website/src/marketing/data/stories.mjs` (comment only), `website/src/marketing/components/StoryPicture.astro` (deleted)

---

## Phase 1 — Embed mode detection & in-memory MSW fetch dispatcher (`web/`)

**Goal:** Add compile-time-gated embed mode detection (`?embed=1`) and an in-memory MSW `fetch` dispatcher with lazy per-project dataset creation, sharing handlers with `browser.ts`.

**Edit:**
- `web/src/lib/embed.ts` (create)
- `web/src/lib/embed.test.ts` (create)
- `web/src/mocks/browser-handlers.ts` (create)
- `web/src/mocks/browser.ts` (modify)
- `web/src/mocks/embed-fetch.ts` (create)
- `web/src/mocks/embed-fetch.test.ts` (create)

**Contracts:**

`web/src/lib/embed.ts`:
```ts
/** Message posted by the parent marketing site to navigate the embedded router in-place. */
export const EMBED_NAVIGATE_EVENT = "cetra:navigate" as const;

/** Message posted by the embedded app after its router resolves a location. */
export const EMBED_READY_EVENT = "cetra:embed-ready" as const;

export type EmbedParentMessage = {
  type: typeof EMBED_NAVIGATE_EVENT;
  to: string;
};

export type EmbedChildMessage = {
  type: typeof EMBED_READY_EVENT;
  href: string;
};

/**
 * Compile-time guard: true only in `demo` builds and local dev/test runs (`MODE !== "server"`).
 * Statically `false` in `vite build` (`MODE === "production"`), so Vite dead-code-eliminates
 * embed-only branches from `web/dist/`.
 */
export const EMBED_ALLOWED: boolean =
  import.meta.env.MODE === "demo" ||
  (import.meta.env.DEV && import.meta.env.MODE !== "server");

export function isEmbedMode(): boolean;
export function resetEmbedModeForTests(override?: boolean): void;
export function isSafeEmbedTarget(to: unknown): to is string;
```

`web/src/mocks/browser-handlers.ts`:
```ts
import type { HttpHandler } from "msw";

/** The base browser mock handlers shared by the Service Worker (`browser.ts`) and embed fetch (`embed-fetch.ts`). */
export function createBaseBrowserHandlers(): HttpHandler[];
```

`web/src/mocks/embed-fetch.ts`:
```ts
export type EmbedFetchOptions = {
  /** Base timestamp (ms since epoch) passed to `createDataset`. Defaults to `Date.now()`. */
  now?: number;
  /** Override base fetch implementation (primarily for tests). Defaults to `globalThis.fetch`. */
  baseFetch?: typeof fetch;
};

/**
 * Replaces `globalThis.fetch` with an in-memory MSW dispatcher for same-origin `/api/` requests,
 * lazily building each story project's large dataset on its first request. Returns a cleanup
 * function that restores the original `globalThis.fetch`.
 */
export function installEmbedFetch(options?: EmbedFetchOptions): () => void;
```

**Steps:**
1. Create `web/src/lib/embed.ts`:
   - Latch embed mode on first call to `isEmbedMode()` (module variable `let latched: boolean | undefined`):
     - If `!EMBED_ALLOWED`, always return `false` immediately without reading `window.location`.
     - Otherwise, if `latched === undefined`, compute `typeof window !== "undefined" && new URLSearchParams(window.location.search).get("embed") === "1"` and store in `latched`.
   - Implement `resetEmbedModeForTests(override?: boolean)`: sets `latched = override`.
   - Implement `isSafeEmbedTarget(to: unknown): to is string` mirroring `safeRedirect` in `web/src/lib/redirect.ts:19-27`:
     - Must satisfy `typeof to === "string"`, `to.length > 0`, `to.length <= 2048`, `to.startsWith("/")`, `!to.startsWith("//")`, and `!to.startsWith("/\\")` (blocks WHATWG backslash origin escape).
     - Loop `for (let i = 0; i < to.length; i += 1)` checking `const code = to.charCodeAt(i); if (code < 0x20 || code === 0x7f) return false;` (avoids Biome `suspicious/noControlCharactersInRegex`).
2. Create `web/src/mocks/browser-handlers.ts`:
   - Move the handler list currently passed to `setupWorker(...)` in `web/src/mocks/browser.ts` into `createBaseBrowserHandlers(): HttpHandler[]` preserving the exact handler order:
     1. `...(import.meta.env.DEV ? planScenarioHandlers() : [])`
     2. `...fixtureStreamHandlers()`
     3. `...playgroundHandlers`
     4. `...savedViewHandlers(seedSavedViews())`
     5. `...dashboardHandlers([...seedDashboards(), ...storyDashboards()])`
     6. `...sqlHandlers`
     7. `...assistantHandlers()`
     8. `...writeHandlers`
     9. `...storyPromptHandlers`
     10. `...storyConnectionHandlers`
     11. `...fallbackHandlers`
     12. `...handlers`
3. Update `web/src/mocks/browser.ts`:
   - Call `setupWorker(...createBaseBrowserHandlers())` so `browser.ts` has zero duplicated handler wiring.
4. Create `web/src/mocks/embed-fetch.ts`:
   - Define `STORY_TRACE_COUNTS: Record<StoryId, number>` = `{ support: 5_000, coding: 8_000, voice: 2_000, extraction: 2_000 }` and `STORY_PROFILES` mapping each `StoryId` to `SUPPORT_STORY_PROFILE`, `CODING_STORY_PROFILE`, `VOICE_STORY_PROFILE`, `EXTRACTION_STORY_PROFILE` (matching `web/src/main.tsx` exactly).
   - Extract project ref from pathname via helper `projectRefFromPath(pathname: string): string | undefined`:
     - If `!pathname.startsWith("/api/v1/projects/")`, return `undefined`.
     - Take the segment between `"/api/v1/projects/"` and the next `"/"` (or end of string).
     - `try { return decodeURIComponent(segment); } catch { return undefined; }`.
   - Inside `installEmbedFetch(options)`:
     - Capture `const originalFetch = options?.baseFetch ?? globalThis.fetch.bind(globalThis);` and `const previousGlobalFetch = globalThis.fetch;`.
     - Capture `const now = options?.now ?? Date.now();`.
     - Build `const baseHandlers = [...projectHandlers, ...createBaseBrowserHandlers()];`.
     - Maintain `const projectCache = new Map<StoryId, HttpHandler[]>();`.
     - Helper `handlersFor(pathname: string): HttpHandler[]`:
       - Look up `const ref = projectRefFromPath(pathname);` and `const storyProject = projectOfRef(ref);`.
       - If `!storyProject`, return `baseHandlers`.
       - Look up `let cached = projectCache.get(storyProject.story);`. If `cached === undefined`, create `createDataset({ seed: 1, now, traces: STORY_TRACE_COUNTS[storyProject.story], profile: STORY_PROFILES[storyProject.story] })`, assign `cached = largeHandlers(dataset, { project: storyProject.ref, datasets: storyProject.story === "support" })`, and store `projectCache.set(storyProject.story, cached)` (no `!` non-null assertion).
       - Return `[...cached, ...baseHandlers]`.
     - Helper `withAbortableBody(response: Response, signal: AbortSignal | undefined): Response`:
       - If `!signal || response.body === null`, return `response`.
       - Capture `const reader = response.body.getReader();` and track `let settled = false;`.
       - Construct `new ReadableStream<Uint8Array>({ start(controller) { ... }, cancel() { ... } })`:
         - `onAbort`: if `settled` return; set `settled = true`; `signal.removeEventListener("abort", onAbort)`; `void reader.cancel().catch(() => {})`; `controller.error(signal.reason ?? new DOMException("The operation was aborted.", "AbortError"))`.
         - If `signal.aborted` is already true, call `onAbort()` and `return` immediately without starting the pump loop; otherwise register `signal.addEventListener("abort", onAbort, { once: true })`.
         - Async pump loop reading `await reader.read()`: on `done`, if `!settled`, set `settled = true`, remove `"abort"` listener, and `controller.close()`; otherwise if `!settled`, `controller.enqueue(value)`. In `catch (error)`, if `!settled`, set `settled = true`, remove `"abort"` listener, and `controller.error(error)`.
         - In `cancel()`: set `settled = true`, remove `"abort"` listener, and `return reader.cancel().catch(() => {})`.
       - Return `new Response(stream, { status: response.status, statusText: response.statusText, headers: response.headers })`. This guarantees clicking **Stop**, cancelling a reader directly, or switching tabs mid-stream cancels Playground and Assistant SSE streams cleanly with no unhandled rejections or leaked timers.
     - Assign `globalThis.fetch = async (input, init) => { ... }`:
       - Extract URL **without constructing `new Request(...)` yet** (so non-API POST/PATCH `Request` bodies are never consumed before passthrough, and relative URL strings work in Node/Undici under Vitest):
         ```ts
         const rawUrl =
           typeof input === "string"
             ? input
             : input instanceof URL
               ? input.href
               : input.url;
         const url = new URL(rawUrl, window.location.href);
         if (url.origin !== window.location.origin || !url.pathname.startsWith("/api/")) {
           return originalFetch(input, init);
         }
         ```
       - Check abort signal before dispatching:
         ```ts
         const signal = init?.signal ?? (input instanceof Request ? input.signal : undefined);
         if (signal?.aborted) {
           throw signal.reason ?? new DOMException("The operation was aborted.", "AbortError");
         }
         ```
       - Build the `Request` with an absolute URL (`url.href` when `input` is a string or `URL`, or `init === undefined ? input : new Request(input, init)` when `input instanceof Request`):
         ```ts
         const request =
           input instanceof Request
             ? init === undefined
               ? input
               : new Request(input, init)
             : new Request(url.href, init);
         ```
       - Call `const response = await getResponse(handlersFor(url.pathname), request, { baseUrl: window.location.origin, quiet: true });`.
       - If `response !== undefined`:
         - Re-check `if (signal?.aborted)` immediately after `await getResponse(...)` (handles aborts that occurred while an async handler such as `playgroundHandlers` was awaiting `request.json()`): call `void response.body?.cancel()` and `throw signal.reason ?? new DOMException("The operation was aborted.", "AbortError")`.
         - Otherwise return `withAbortableBody(response, signal)`.
       - Otherwise return `originalFetch(request)` (passing the constructed `request` rather than the potentially consumed `input`).
     - Return cleanup `() => { globalThis.fetch = previousGlobalFetch; }`.
5. Write `web/src/lib/embed.test.ts` (calling `resetEmbedModeForTests()` in `afterEach`) and `web/src/mocks/embed-fetch.test.ts` (restoring `installEmbedFetch` cleanup in `afterEach`).

**Tests:**
- `web/src/lib/embed.test.ts`:
  - `returns false when embed query param is absent or not "1"`
  - `returns true when ?embed=1 is present and stays latched after URL changes`
  - `isSafeEmbedTarget accepts relative paths and rejects protocol-relative URLs, backslash origin escapes (/\evil.com), absolute URLs, empty strings, and control characters`
- `web/src/mocks/embed-fetch.test.ts`:
  - `serves /api/auth/me and /api/v1/orgs/acme/projects without invoking baseFetch`
  - `lazily serves support hero trace a0000000000000000000000000000003 and caches the project handlers`
  - `serves extraction experiment compare and voice audio trace on demand`
  - `passes non-/api/ and cross-origin requests (including POST Request with body) through to baseFetch without consuming the body`
  - `streams playground POST SSE responses via postEventStream-compatible ReadableStream`
  - `aborts an in-flight streaming SSE response mid-stream with AbortError when signal aborts`
  - `rejects with AbortError when signal is already aborted`
  - `restores globalThis.fetch when cleanup is called`

**Done when:**
- `pnpm --dir web exec vitest run src/lib/embed.test.ts src/mocks/embed-fetch.test.ts` passes
- `pnpm --dir web run check:static` passes (Biome, typecheck, `vite build`, `check-dist.mjs`)

**Commit:** `Add embed mode detection and in-memory MSW fetch dispatcher`

---

## Phase 2 — Chromeless embed layouts, `/embed/assistant` route, and `postMessage` bridge (`web/`)

**Goal:** Strip navigation chrome in embed mode, add the `/$org/$project/embed/assistant` route for the standalone Explore showcase, and implement the `postMessage` navigation bridge.

**Edit:**
- `web/src/lib/embed-bridge.ts` (create)
- `web/src/lib/embed-bridge.test.ts` (create)
- `web/src/lib/assistant/panel.ts` (modify)
- `web/src/components/assistant/assistant-panel.tsx` (modify)
- `web/src/routes/$org/route.tsx` (modify)
- `web/src/routes/$org/$project/route.tsx` (modify)
- `web/src/routes/$org/$project/embed/assistant.tsx` (create)
- `web/src/routes/$org/$project/embed/assistant.test.tsx` (create)
- (`web/src/routeTree.gen.ts` is regenerated via `pnpm --dir web gen:routes`; it is git-ignored and not committed)

**Contracts:**

`web/src/lib/embed-bridge.ts`:
```ts
import type { AppRouter } from "@/router";

export type EmbedBridgeOptions = {
  /** Override parent window (defaults to `window.parent`). */
  parentWindow?: Window | null;
};

/**
 * Connects an embedded router to its parent page:
 * - Posts `{ type: "cetra:embed-ready", href }` once the current route resolves and after each resolved navigation.
 * - Listens for `{ type: "cetra:navigate", to }` from `parentWindow` and calls `router.navigate({ href: to, replace: true })`.
 * Returns a cleanup function that removes the listener and unsubscribes from router events.
 */
export function installEmbedBridge(router: AppRouter, options?: EmbedBridgeOptions): () => void;
```

`web/src/components/assistant/assistant-panel.tsx`:
```ts
/** Where the panel is shown: in a window over the page, in a narrow sheet, or full-bleed inside an embed. */
export type PanelLayout = "floating" | "sheet" | "embed";
```

`web/src/routes/$org/$project/embed/assistant.tsx`:
```ts
type EmbedAssistantSearch = {
  conversation?: string;
};
```

**Steps:**
1. Create `web/src/lib/embed-bridge.ts`:
   - Read `const parentWindow = options?.parentWindow === undefined ? window.parent : options.parentWindow;`.
   - Define `postReady(href: string)`: if `parentWindow && parentWindow !== window`, call `parentWindow.postMessage({ type: EMBED_READY_EVENT, href } satisfies EmbedChildMessage, "*")`.
   - Listen to `window.addEventListener("message", onMessage)`:
     - Ignore unless `parentWindow && event.source === parentWindow`.
     - Ignore unless `typeof event.data === "object" && event.data !== null`.
     - Bind `const data = event.data as { type?: unknown; to?: unknown };`.
     - If `data.type === EMBED_NAVIGATE_EVENT && isSafeEmbedTarget(data.to)`:
       - If `router.state.resolvedLocation?.href === data.to`, call `postReady(data.to)` immediately (prevents a parent that queued a round-trip back to the current route from waiting forever for an `onResolved` that does not fire on a same-location no-op).
       - Otherwise call `void router.navigate({ href: data.to, replace: true })`.
   - Subscribe `const unsubscribe = router.subscribe("onResolved", (event) => { postReady(event.toLocation.href); })`.
   - If `router.state.resolvedLocation !== undefined`, call `postReady(router.state.resolvedLocation.href)` immediately.
   - Return cleanup removing the `"message"` listener and calling `unsubscribe()`.
2. Update `web/src/lib/assistant/panel.ts`:
   - Import `isEmbedMode` from `@/lib/embed`.
   - In `readItem`, `writeItem`, and `removeItem`: when `isEmbedMode()` is `true`, read/write/delete exclusively in the module's `memory` `Map` without touching `localStorage` (prevents `SecurityError` in third-party iframes and keeps `demo.cetra.sh`'s saved chat state untouched).
3. Update `web/src/components/assistant/assistant-panel.tsx`:
   - Change `export type PanelLayout = "floating" | "sheet" | "embed";`.
   - In `contextNow()` (around lines 148–160): when `layout === "embed"`, instead of calling `pageContext(...)` on `/embed/assistant` (which returns `{ page: "other", path: "/embed/assistant" }` and leaks `path /embed/assistant` into Composer chips), build a clean base context `const full: PageContext = { page: "traces", range: "7d" };` (matching the support story conversation and `marketing-assistant.png`) and still apply `removed.keys` so the visitor can dismiss chips interactively.
   - In the header (around lines 316–324), render the `Close the assistant` `<HeaderButton>` only when `layout !== "embed"`.
   - Check any `layout === "floating"` vs `layout === "sheet"` branches in the file and ensure `"embed"` gets full-bleed non-floating styles (`h-full min-h-0 flex-1`).
4. Update `web/src/routes/$org/route.tsx`:
   - Import `isEmbedMode` from `@/lib/embed`.
   - In `OrgLayout`, keep `Route.useParams()` and `useQuery(meQuery)` at the top of the component **before** branching on `isEmbedMode()` (required by Biome's `useHookAtTopLevel` rule). Then, if `isEmbedMode()` is `true`, return:
     ```tsx
     <div className="flex h-dvh w-screen flex-col overflow-hidden bg-background text-foreground">
       <Outlet />
     </div>
     ```
   - Otherwise keep the existing `<TopBarLayout><DemoBanner /><UsageBanner /><Outlet /></TopBarLayout>` unchanged.
5. Update `web/src/routes/$org/$project/route.tsx`:
   - Import `isEmbedMode` from `@/lib/embed`.
   - In `ProjectLayout`: declare `const embed = isEmbedMode();` at the top of the component (it is a plain function, not a hook; keep every hook unconditional before any early `return`).
   - In the `useEffect` calling `rememberLastProject`, guard with `if (!embed)` and include `embed` in the dependency array (`[embed, org, project, data.name]`).
   - In `useShortcut("assistant", ...)`, guard with `if (!embed && canAssistant)`.
   - After all hooks, if `embed` is `true`, return:
     ```tsx
     <ProjectProvider value={{ org, project, ref, data }}>
       <ScoreDefinitionsProvider>
         <div className="relative flex min-h-0 flex-1 overflow-hidden">
           <main className="relative flex min-h-0 w-full flex-1 flex-col overflow-hidden bg-background">
             <Outlet />
           </main>
         </div>
       </ScoreDefinitionsProvider>
     </ProjectProvider>
     ```
   - Otherwise keep the existing full shell unchanged.
6. Create `web/src/routes/$org/$project/embed/assistant.tsx`:
   - `validateSearch`: accept `conversation` when `typeof search.conversation === "string" && search.conversation.length > 0 && search.conversation.length <= 100`.
   - `beforeLoad({ params, search })`:
     - If `!isEmbedMode()`, `throw notFound()`.
     - If `search.conversation !== undefined`, call `setCurrentConversation(projectRef(params.org, params.project), search.conversation)`.
   - Component `EmbedAssistantPage`:
     - Read `const { ref } = useProject();` and `const { conversation } = Route.useSearch();`.
     - In `useEffect`, if `conversation !== undefined`, call `setCurrentConversation(ref, conversation)` (handles in-place search param updates when already on the route).
     - Render `<div className="flex h-full min-h-0 w-full flex-col"><AssistantPanel key={ref} layout="embed" /></div>`.
   - Reminder: respect `web/src/test/type-scale.test.ts` (never use `text-xs`, `text-sm`, etc.).
7. Run `pnpm --dir web gen:routes` to regenerate `web/src/routeTree.gen.ts`.
8. Write `web/src/lib/embed-bridge.test.ts` and `web/src/routes/$org/$project/embed/assistant.test.tsx`. In `assistant.test.tsx`, install `server.use(...assistantHandlers())` for the story conversation ID `01900000-0000-7000-8000-000000570801`, and in `afterEach` call both `setCurrentConversation("acme/support-bot", undefined)` (clearing `panel.ts`'s in-memory map) and `resetEmbedModeForTests()`.

**Tests:**
- `web/src/lib/embed-bridge.test.ts`:
  - `posts cetra:embed-ready immediately when router already resolved and on subsequent onResolved events`
  - `navigates with replace: true when parentWindow posts a safe cetra:navigate message`
  - `re-posts cetra:embed-ready immediately when cetra:navigate targets the already-resolved href`
  - `ignores messages from other windows or with unsafe target URLs (e.g. https://evil.test, //evil.test)`
  - `stops listening and unsubscribes on cleanup`
- `web/src/routes/$org/$project/embed/assistant.test.tsx`:
  - `throws notFound when isEmbedMode() is false`
  - `renders AssistantPanel with layout="embed", hides the Close button, selects the conversation from ?conversation=, and shows Traces 7d context rather than /embed/assistant`
  - `does not render TopBar, DemoBanner, or ProjectSidebar in embed mode`

**Done when:**
- `pnpm --dir web exec vitest run src/lib/embed-bridge.test.ts src/routes/\$org/\$project/embed/assistant.test.tsx` passes
- `pnpm --dir web run check:static` passes

**Commit:** `Add chromeless embed shell, assistant embed route, and postMessage bridge`

---

## Phase 3 — Embed-safe defaults across embedded views & `main.tsx` wiring (`web/`)

**Goal:** Make every embedded screen render cleanly in dark GitHub compact mode without blocked-`localStorage` errors, dangling back links, or live `EventSource` sockets, add `?vars=` / `?autorun=1` support to the Playground for auto-streaming embed comparison, and wire `main.tsx` + `check-dist.mjs`.

**Edit:**
- `web/src/components/theme-provider.tsx` (modify)
- `web/src/components/theme-provider.test.tsx` (modify)
- `web/src/components/page-toolbar.tsx` (modify)
- `web/src/components/payload/format-switch.tsx` (modify)
- `web/src/components/trace/trace-view.tsx` (modify)
- `web/src/components/trace/span-detail.tsx` (modify)
- `web/src/components/session/session-view.tsx` (modify)
- `web/src/components/facets/facet-panel.tsx` (modify)
- `web/src/lib/list-layout.ts` (modify)
- `web/src/lib/search/traces.ts` (modify)
- `web/src/routes/$org/$project/traces/$traceId.tsx` (modify)
- `web/src/routes/$org/$project/issues/$issueId.tsx` (modify)
- `web/src/routes/$org/$project/experiments/compare.tsx` (modify)
- `web/src/routes/$org/$project/playground/index.tsx` (modify)
- `web/src/routes/$org/$project/playground/index.test.tsx` (modify)
- `web/src/lib/analytics-catalog.test.ts` (modify)
- `web/src/main.tsx` (modify)
- `web/scripts/check-dist.mjs` (modify)

**Contracts:**

`web/src/components/page-toolbar.tsx`:
```tsx
export function PageToolbarTitle({
  back,
  label,
  children,
}: {
  /** Back link shown before a slash. Omit to render only the title (e.g. in embed mode). */
  back?: ReactNode;
  label: string;
  children: ReactNode;
});
```

`web/src/routes/$org/$project/playground/index.tsx` search params extension:
```ts
type PlaygroundSearch = {
  prompt?: string;
  version?: number;
  compare?: number;
  trace?: string;
  span?: string;
  run?: string;
  /** Optional JSON-encoded Record<string, string> pre-filling template variables (<= 10 keys, each <= 200 chars). */
  vars?: Record<string, string>;
  /** Embed-mode only: when 1, triggers `runAll()` once all columns finish loading. */
  autorun?: 1;
};
```

`web/scripts/check-dist.mjs` additions to `needles`:
```js
  "cetra:embed-ready",
  "installEmbedFetch",
```

**Steps:**
1. `web/src/components/theme-provider.tsx`:
   - Import `isEmbedMode` from `@/lib/embed`.
   - In `readStoredTheme()`: if `isEmbedMode()`, return `"dark"`.
   - In `readStoredPalette()`: if `isEmbedMode()`, return `"github"`.
   - In `readStoredDensity()`: if `isEmbedMode()`, return `"compact"`.
   - In `writeStoredTheme`, `writeStoredPalette`, `writeStoredDensity`: return early without writing `localStorage` when `isEmbedMode()` is `true`.
2. `web/src/components/payload/format-switch.tsx`:
   - Import `isEmbedMode` from `@/lib/embed`.
   - Add module-level `let memoryMode: PayloadMode = "pretty";`.
   - In `readPayloadMode()`: when `isEmbedMode()` is `true`, return `memoryMode`; otherwise wrap `localStorage.getItem(PAYLOAD_FORMAT_KEY)` in `try/catch` (returning `memoryMode` on error).
   - In `update(next)`: set `memoryMode = next`, and when `!isEmbedMode()`, wrap `localStorage.setItem(PAYLOAD_FORMAT_KEY, next)` in `try/catch`. Still call `setMode(next)` and notify `listeners` so switching Pretty / JSON / Raw works interactively in embed mode without throwing when third-party storage is blocked.
3. `web/src/components/trace/trace-view.tsx`:
   - Import `isEmbedMode` from `@/lib/embed`.
   - Initialize `wide`:
     ```ts
     const [wide, setWide] = useState(() => {
       if (isEmbedMode()) return true;
       try {
         return localStorage.getItem(WIDE_KEY) === "1";
       } catch {
         return false;
       }
     });
     ```
   - Guard `localStorage.setItem` / `removeItem` in `chooseWide` with `if (!isEmbedMode()) { try { ... } catch {} }`.
   - Disable live SSE follow in embed mode:
     ```ts
     const follow =
       !isEmbedMode() &&
       detail !== undefined &&
       !previous &&
       !stopped &&
       (listLive || traceIsRecent(detail.trace.end_time, Date.now()));
     ```
4. `web/src/components/trace/span-detail.tsx`:
   - Import `isEmbedMode` from `@/lib/embed`.
   - In `readStoredTab()`: if `isEmbedMode()`, return `null`; wrap `localStorage.getItem(TAB_KEY)` in `try/catch` returning `null` on error.
   - In `select(value)`: skip `localStorage.setItem` when `isEmbedMode()`, and wrap in `try/catch`.
5. `web/src/lib/search/traces.ts`:
   - Import `isEmbedMode` from `@/lib/embed`.
   - At the start of `traceLiveReason(search)`: if `isEmbedMode()`, return `"Live updates are unavailable in embedded preview"` (disables `<LiveToggle>` and forces `liveOn = false` in `TracesPage`, preventing `new EventSource(...)` from firing in the Extraction showcase).
6. Hide dangling back links and orphan `/` separators in embed mode:
   - `web/src/components/page-toolbar.tsx`: make `back?: ReactNode` optional in `PageToolbarTitle`, and render `{back ? (<>{back}<span aria-hidden="true" className="text-muted-foreground/60">/</span></>) : null}` before `{children}`.
   - `web/src/routes/$org/$project/traces/$traceId.tsx`: pass `backLink={isEmbedMode() ? undefined : (<>...</>)}`.
   - `web/src/components/session/session-view.tsx`: in `SessionHeader`, render `<BackLink ... />` and the following `<span aria-hidden="true">/</span>` only when `!isEmbedMode()`.
   - `web/src/routes/$org/$project/issues/$issueId.tsx`: pass `back={isEmbedMode() ? undefined : (<BackLink ... />)}` to `<PageToolbarTitle>`.
   - `web/src/routes/$org/$project/experiments/compare.tsx`: render `{isEmbedMode() ? null : backLink}` in `CompareView`'s header bar.
7. `web/src/components/facets/facet-panel.tsx`:
   - Import `isEmbedMode` from `@/lib/embed`.
   - In `useFacetsOpen()`: initialize `open` to `isEmbedMode() ? false : readStored(OPEN_KEY) !== "0"`, and skip `writeStored` when `isEmbedMode()` is `true`.
8. `web/src/lib/list-layout.ts`:
   - Import `isEmbedMode` from `@/lib/embed`.
   - In `readStored()`: when `isEmbedMode()` is `true`, return `fallback ?? "bottom"` (without reading `localStorage`, so `AlertsPage` shows the full-width rules table with sparklines above and full-width rule panel below, never colliding with `demo.cetra.sh`'s stored preference).
   - In `setListLayout(next)`: skip `localStorage.setItem` when `isEmbedMode()` is `true` (keep `fallback = next` + `emit()` so the user can still switch layouts interactively inside the embed).
9. `web/src/routes/$org/$project/playground/index.tsx`:
   - Import `isEmbedMode` from `@/lib/embed`.
   - Add `const FORBIDDEN_VAR_KEYS = new Set(["__proto__", "constructor", "prototype"]);` and `parseSearchVars(value: unknown): Record<string, string> | undefined`:
     - Accepts either a plain object (already parsed by TanStack Router's JSON search parser) or a JSON string; parses if string (catch returns `undefined`).
     - Must be a non-null non-array object with at most 10 entries; skips keys in `FORBIDDEN_VAR_KEYS`; keeps entries where key is non-empty `<= 100` chars and value is a string `<= 200` chars. Returns `undefined` if no valid entries remain.
   - Extend `parsePlaygroundSearch` with `vars: parseSearchVars(search.vars)` and `autorun: isEmbedMode() && (search.autorun === 1 || search.autorun === "1") ? 1 : undefined`.
   - In `initialDraft`: when `isEmbedMode()`, return `emptyDraft(firstId)` without calling `loadDraft(key)`.
   - In `flush`: when `isEmbedMode()`, clear `pendingSave.current` without calling `saveDraft`.
   - In `applyLoaded`: when `isEmbedMode()` or `isBlankDraft(draftRef.current)`, call `replaceWith(loaded)` directly (never open the "Replace your draft?" confirmation dialog in embed mode).
   - Destructure `vars: searchVars, autorun: searchAutorun` alongside `prompt: searchPrompt, version: promptVersion, compare: compareVersion, trace: traceId, span: spanId` at lines 554–560, and include `searchVars` and `searchAutorun` in the loader `useEffect`'s dependency array (lines 612–625) so Biome `useExhaustiveDependencies` passes.
   - When `loadPrompt` completes in the `useEffect` (lines 562–625), if `searchVars` is defined, merge `{ ...loaded.draft.variables, ...searchVars }` into `loaded.draft.variables` before calling `applyLoaded`.
   - Strip `vars: undefined, autorun: undefined` alongside `prompt`/`version`/`compare` in the `.finally()` `navigate(...)`.
   - Track `const [autoRunPending, setAutoRunPending] = useState(false);` and `const runAllRef = useRef<() => void>(() => {});`:
     - When `isEmbedMode() && searchAutorun === 1` and a prompt load completes into `applyLoaded`, call `setAutoRunPending(true)`. (Using state rather than a ref ensures the effect still triggers even on cached revisits where `allColumnsReady` stays `true` without transitioning `false → true`.)
     - Update `runAllRef.current = runAll;` during render (after `runAll` is defined).
     - Compute `const allColumnsReady = opening === undefined && draft.columns.length > 0 && reasons.every((reason) => reason === undefined);`.
     - Place the autorun `useEffect` **after** `runAll` (below line 486 where `useEffect(() => { draftRef.current = draft; }, [draft])` runs, so `draftRef.current` is always synced before `startRun` reads it): `useEffect(() => { if (autoRunPending && allColumnsReady) { setAutoRunPending(false); runAllRef.current(); } }, [autoRunPending, allColumnsReady]);` (clean dependency array, passes Biome `useExhaustiveDependencies`).
10. `web/src/main.tsx`:
    - Import `isEmbedMode` from `@/lib/embed`.
    - Keep **both** dynamic imports (`./mocks/embed-fetch` and `./lib/embed-bridge`) directly inside an inline compile-time `import.meta.env` check so Vite/Rolldown dead-code-eliminates them completely from `web/dist/`:
      ```ts
      const isMockBuild =
        import.meta.env.MODE === "demo" ||
        (import.meta.env.DEV && import.meta.env.MODE !== "server");
      const embed = isMockBuild && isEmbedMode();

      if (
        import.meta.env.MODE === "demo" ||
        (import.meta.env.DEV && import.meta.env.MODE !== "server")
      ) {
        if (embed) {
          const { installEmbedFetch } = await import("./mocks/embed-fetch");
          installEmbedFetch();
        } else {
          // existing setupWorker + STORY_PROJECTS logic unchanged
        }
      }
      ```
    - After `const router = createAppRouter({ queryClient });`:
      ```ts
      if (
        (import.meta.env.MODE === "demo" ||
          (import.meta.env.DEV && import.meta.env.MODE !== "server")) &&
        embed
      ) {
        const { installEmbedBridge } = await import("./lib/embed-bridge");
        installEmbedBridge(router);
      } else {
        void installAnalytics(router, queryClient);
      }
      ```
11. `web/scripts/check-dist.mjs`:
    - Add `"cetra:embed-ready"` and `"installEmbedFetch"` to `needles`.
12. `web/src/lib/analytics-catalog.test.ts`:
    - Exclude embed-only routes (`const EMBED_ROUTE_IDS = ["/$org/$project/embed/assistant"];`, since `installAnalytics` never runs in embed mode and the route 404s in production) alongside `PUBLIC_ROUTE_IDS` in `page routes match the router`.
13. Add unit tests (calling `resetEmbedModeForTests()` in `afterEach`).

**Tests:**
- `web/src/components/theme-provider.test.tsx`:
  - `forces dark/github/compact in embed mode even when localStorage has light/nord/comfortable`
- `web/src/routes/$org/$project/playground/index.test.tsx`:
  - `pre-fills variables from ?vars= and replaces without confirmation in embed mode`
  - `auto-runs all columns once when ?autorun=1 is passed in embed mode and ignores ?autorun=1 outside embed mode`
- Full `web/` test suite + `check-dist.mjs` + `pnpm --dir web build:demo`.

**Done when:**
- `pnpm --dir web run check` passes (Biome, typecheck, `vite build`, `check-dist.mjs`, full Vitest suite)
- `pnpm --dir web run build:demo` succeeds and emits `web/dist-demo/`

**Commit:** `Wire embed-safe view defaults and in-memory mock boot in web`

---

## Phase 4 — `website/` embed manifest, host controller, and `LiveEmbed.astro`

**Goal:** Create the tested homepage embed route manifest (`embeds.mjs`), `postMessage` host controller (`embed-host.ts`), and reusable `LiveEmbed.astro` component with instant WebP poster fallback, responsive mobile poster handling, and zero-reload single-iframe switching.

**Edit:**
- `website/src/marketing/data/embeds.mjs` (create)
- `website/src/marketing/data/embeds.test.mjs` (create)
- `website/src/marketing/lib/embed-host.ts` (create)
- `website/src/marketing/components/LiveEmbed.astro` (create)

**Contracts:**

`website/src/marketing/data/embeds.mjs` (include JSDoc `@param` / `@returns` on every export for `astro/tsconfigs/strict`):
```js
export const DEFAULT_DEMO_ORIGIN = "https://demo.cetra.sh";
export const EMBED_NAVIGATE_EVENT = "cetra:navigate";
export const EMBED_READY_EVENT = "cetra:embed-ready";

/** @typedef {{ path: string, demoPath: string }} EmbedRoute */

/** @type {Record<"support" | "coding" | "voice" | "extraction", EmbedRoute>} */
export const HERO_EMBED_ROUTES = {
  support: {
    path: "/acme/support-bot/traces/a0000000000000000000000000000003?mode=timeline",
    demoPath: "/acme/support-bot/traces/a0000000000000000000000000000003?mode=timeline",
  },
  coding: {
    path: "/acme/code-agent/traces/a0000000000000000000000000000004?mode=timeline",
    demoPath: "/acme/code-agent/traces/a0000000000000000000000000000004?mode=timeline",
  },
  voice: {
    path: "/acme/voice-desk/traces/a0000000000000000000000000000005?mode=timeline",
    demoPath: "/acme/voice-desk/traces/a0000000000000000000000000000005?mode=timeline",
  },
  extraction: {
    path: "/acme/invoice-pipeline/traces/a0000000000000000000000000000006?mode=timeline",
    demoPath: "/acme/invoice-pipeline/traces/a0000000000000000000000000000006?mode=timeline",
  },
};

const PLAYGROUND_VARS = encodeURIComponent(
  JSON.stringify({
    product: "cetra",
    language: "English",
    question: "Can I schedule it every week?",
  }),
);

/**
 * Showcase routes keyed by chapter id (matching `PICTURES` in `stories.mjs`).
 * `trace` varies by active story; the other five chapters are shared across stories.
 */
export const SHOWCASE_EMBED_ROUTES = {
  trace: {
    support: {
      path: "/acme/support-bot/sessions/sess-0142?trace=a0000000000000000000000000000009",
      demoPath: "/acme/support-bot/sessions/sess-0142?trace=a0000000000000000000000000000009",
    },
    coding: {
      path: "/acme/code-agent/traces/a0000000000000000000000000000004?mode=transcript",
      demoPath: "/acme/code-agent/traces/a0000000000000000000000000000004?mode=transcript",
    },
    voice: {
      path: "/acme/voice-desk/traces/a000000000000000000000000000006e?span=0000006e00000008",
      demoPath: "/acme/voice-desk/traces/a000000000000000000000000000006e?span=0000006e00000008",
    },
    extraction: {
      path: "/acme/invoice-pipeline/traces?filter=tags+%40%3E+%5B%27batch-1119%27%5D&cols=status,input,output",
      demoPath:
        "/acme/invoice-pipeline/traces?filter=tags+%40%3E+%5B%27batch-1119%27%5D&cols=status,input,output",
    },
  },
  explore: {
    path: "/acme/support-bot/embed/assistant?conversation=01900000-0000-7000-8000-000000570801",
    demoPath: "/acme/support-bot/traces?range=7d",
  },
  issues: {
    path: "/acme/support-bot/issues/01900000-0000-7000-8000-000000570105",
    demoPath: "/acme/support-bot/issues/01900000-0000-7000-8000-000000570105",
  },
  evaluate: {
    path: "/acme/invoice-pipeline/experiments/compare?ids=01900000-0000-7000-8000-000000570931,01900000-0000-7000-8000-000000570932",
    demoPath:
      "/acme/invoice-pipeline/experiments/compare?ids=01900000-0000-7000-8000-000000570931,01900000-0000-7000-8000-000000570932",
  },
  prompts: {
    path: `/acme/support-bot/playground?prompt=support-reply&version=2&compare=3&vars=${PLAYGROUND_VARS}&autorun=1`,
    demoPath: "/acme/support-bot/playground?prompt=support-reply&version=2&compare=3",
  },
  alert: {
    path: "/acme/support-bot/alerts?rule=01900000-0000-7000-8000-000000570205",
    demoPath: "/acme/support-bot/alerts?rule=01900000-0000-7000-8000-000000570205",
  },
};

/**
 * Resolves the demo origin (`parsed.origin`, never a trailing slash or path) for an embed host.
 * Allows `?demo=<origin>` override ONLY when `pageUrl` is served on `localhost` or `127.0.0.1`
 * and the override parses as an `http:` or `https:` URL. Otherwise returns `parsed.origin` of
 * `buildDefault` (if valid `http:`/`https:`) or `DEFAULT_DEMO_ORIGIN`.
 * @param {string} pageUrl
 * @param {string} [buildDefault]
 * @returns {string}
 */
export function resolveDemoOrigin(pageUrl, buildDefault = DEFAULT_DEMO_ORIGIN);

/**
 * Appends `embed=1` to `origin + path` cleanly without clobbering existing search params.
 * @param {string} origin
 * @param {string} path
 * @returns {string}
 */
export function buildEmbedSrc(origin, path);

/**
 * Returns the full non-embed demo URL (`origin + demoPath`).
 * @param {string} origin
 * @param {string} demoPath
 * @returns {string}
 */
export function buildFullDemoUrl(origin, demoPath);
```

`website/src/marketing/lib/embed-host.ts`:
```ts
export interface EmbedTarget {
  key: string;
  path: string;
  demoPath: string;
  label: string;
  caption: string;
}

export interface EmbedHostHandle {
  /** Switches title bar, poster, caption, external demo link, and navigates the iframe via postMessage. */
  select(target: EmbedTarget): void;
  /** Returns the resolved demo origin in use. */
  origin: string;
}

/**
 * Hydrates a `[data-live-embed]` element: syncs initial metadata (`applyMeta(initial)`), mounts
 * its iframe (immediately or via IntersectionObserver), listens for `cetra:embed-ready`, and
 * exposes `select()` for zero-reload postMessage switches.
 * On viewports narrower than 768px (`!matchMedia("(min-width: 768px)").matches`), skips booting
 * the iframe so phones keep the crisp scrollable screenshot poster.
 */
export function mountEmbedHost(root: HTMLElement, initial: EmbedTarget): EmbedHostHandle;
```

`website/src/marketing/components/LiveEmbed.astro` props:
```ts
export interface EmbedPoster {
  key: string;
  shot: string; // name in website/src/assets/screenshots/<shot>.png
  alt: string;
  label: string;
  caption: string;
  demoPath: string;
}

interface Props {
  id: string;
  iframeTitle: string;
  posters: EmbedPoster[];
  initialKey: string;
  /** True for below-the-fold embeds (Showcase); false for Hero. */
  lazy?: boolean;
  /** Eagerly load the initial poster image (Hero only). */
  eagerPoster?: boolean;
  /** Desktop viewport height in CSS px (default 560). */
  height?: number;
  /** Caption alignment on wide screens ("center" | "start"). */
  captionAlign?: "center" | "start";
}
```

**Steps:**
1. Create `website/src/marketing/data/embeds.mjs` implementing `HERO_EMBED_ROUTES`, `SHOWCASE_EMBED_ROUTES`, `resolveDemoOrigin` (always returning `parsed.origin` so trailing slashes/paths never break `event.origin === origin`), `buildEmbedSrc` (using `new URL(path, origin)` + `searchParams.set("embed", "1")`), and `buildFullDemoUrl` (using `new URL(demoPath, origin).toString()` so a trailing slash in `origin` never produces `//acme/...`) with complete JSDoc annotations.
2. Create `website/src/marketing/data/embeds.test.mjs` testing every route and helper function.
3. Create `website/src/marketing/lib/embed-host.ts`:
   - Resolve `origin = resolveDemoOrigin(window.location.href, root.dataset.demoOrigin || undefined)`.
   - Locate `[data-embed-iframe]`, `[data-embed-label]`, `[data-embed-demo-link]`, `[data-embed-caption]`, and all `[data-embed-poster]` elements inside `root`.
   - Track `current = initial`, `started = false`, `ready = false`, `pendingPath: string | null = null`.
   - Helper `applyMeta(target: EmbedTarget)`:
     - Sets `[data-embed-label]` `textContent` to `target.label`.
     - Sets `[data-embed-caption]` `textContent` to `target.caption`.
     - Sets `[data-embed-demo-link]` `href` to `buildFullDemoUrl(origin, target.demoPath)`.
     - Toggles `hidden` on each `[data-embed-poster]` so only `el.dataset.embedPoster === target.key` is visible.
   - Immediately call `applyMeta(initial)` during `mountEmbedHost` so initial `?story=`, `#ch-*`, or `?demo=` values update the poster, label, caption, and demo link on mount (including on mobile `< 768px`).
   - Helper `bootIframe()`:
     - Guard: if `started` or `!window.matchMedia("(min-width: 768px)").matches`, return.
     - Set `started = true` and `iframe.src = buildEmbedSrc(origin, current.path)`.
   - Listen to `window.addEventListener("message", ...)`:
     - Verify `event.source === iframe.contentWindow && event.origin === origin`.
     - Helper `stripEmbedParam(href: unknown): string`: if `typeof href !== "string"`, return `""`; parse `new URL(href, origin)`, `url.searchParams.delete("embed")`, return `${url.pathname}${url.search}${url.hash}`.
     - If `event.data?.type === EMBED_READY_EVENT`:
       - If `pendingPath !== null`:
         - If `stripEmbedParam(event.data.href) === stripEmbedParam(pendingPath)`, clear `pendingPath = null` and fall through to reveal the iframe immediately (prevents a round-trip switch A → B → A before initial ready from hanging or doing an extra round-trip).
         - Otherwise flush the queued navigation before revealing the iframe so the old screen never flashes:
           ```ts
           const next = pendingPath;
           pendingPath = null;
           iframe.contentWindow?.postMessage({ type: EMBED_NAVIGATE_EVENT, to: next }, origin);
           return;
           ```
       - Set `ready = true` and `root.dataset.embedReady = "true"`.
   - Start behavior:
     - If `root.dataset.embedLazy === "true"` and `"IntersectionObserver" in window`: observe `root` with `{ rootMargin: "400px 0px" }`; on first intersection, disconnect and call `bootIframe()`.
     - Otherwise call `bootIframe()` immediately.
   - `select(target: EmbedTarget)`:
     - If `target.key === current.key`, return (avoids re-posting `cetra:navigate` or restarting Playground `autorun` on redundant clicks).
     - Update `current = target` and call `applyMeta(target)`.
     - If `ready && iframe.contentWindow`: call `iframe.contentWindow.postMessage({ type: EMBED_NAVIGATE_EVENT, to: target.path }, origin)` and `pendingPath = null`.
     - Else if `started`: set `pendingPath = target.path`.
4. Create `website/src/marketing/components/LiveEmbed.astro`:
   - Import screenshots via `import.meta.glob<ImageMetadata>("../../assets/screenshots/marketing-*.png", { eager: true, import: "default" })` (same pattern as `StoryPicture.astro`).
   - Read build-time default origin strictly typed as `string`:
     ```ts
     const envDemoUrl = import.meta.env.PUBLIC_DEMO_URL;
     const demoOrigin = typeof envDemoUrl === "string" && envDemoUrl !== "" ? envDemoUrl : DEMO_URL;
     const initial = posters.find((p) => p.key === initialKey);
     if (!initial) throw new Error(`LiveEmbed: unknown initialKey "${initialKey}"`);
     ```
   - For each poster in `posters`, resolve `const image = shotOf(poster.shot);` and compute `const cssWidth = Math.round(image.width / 2);` per poster (matching `Frame.astro:22`, since screenshots are 2× and vary in dimensions across shots).
   - Render `<div class="live-embed" id={id} data-live-embed data-demo-origin={demoOrigin} data-embed-lazy={lazy ? "true" : "false"} style={\`--embed-height: \${height}px\`}>`:
     - `<figure class="embed-frame">`:
       - `<div class="bar">`:
         - 3 macOS dots (`aria-hidden="true"`), `<span class="label" data-embed-label>{initial.label}</span>`, spacer, subtle `<span class="live-pill" aria-hidden="true"><span class="live-dot"></span>Interactive</span>` (hidden until `[data-embed-ready="true"]`), and `<a class="bar-link" data-embed-demo-link href={buildFullDemoUrl(demoOrigin, initial.demoPath)} rel="noopener">Open in demo ↗</a>`.
       - `<div class="embed-stage">`:
         - Poster layer: for each poster, `<div class="embed-poster" data-embed-poster={poster.key} style={\`--shot-width: \${cssWidth}px\`} hidden={poster.key !== initialKey}><Image src={image} alt={poster.alt} widths={[cssWidth, cssWidth * 2]} sizes="(min-width: 1200px) 1140px, 100vw" priority={eagerPoster && poster.key === initialKey} /></div>`.
         - Iframe layer: `<iframe class="embed-iframe" data-embed-iframe title={iframeTitle} allow="clipboard-write"></iframe>` (no `src` in SSR HTML).
     - `<p class:list={["embed-caption", captionAlign === "start" && "embed-caption--start"]} data-embed-caption>{initial.caption}</p>`.
   - Exact layout CSS in `LiveEmbed.astro`:
     - `.embed-frame`: `width: 100%; border: 1px solid var(--line-strong); border-radius: var(--radius-lg); background: oklch(0.176 0.014 258.4); box-shadow: var(--shadow-panel), 0 0 0 1px rgb(45 212 191 / 0.06); overflow: hidden; margin: 0;`
     - `.bar`: flex row with `.label { min-width: 0; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }` and `.bar-link { white-space: nowrap; flex-shrink: 0; }` so narrow headers never wrap or overflow.
     - `.embed-stage` (desktop `>= 768px`): `position: relative; width: 100%; height: var(--embed-height, 560px); background: oklch(0.176 0.014 258.4); overflow: hidden;`
     - `.embed-poster`: `position: absolute; inset: 0; display: flex; align-items: flex-start; justify-content: center; overflow: hidden;`, with `.embed-poster[hidden] { display: none; }` (specificity `(0, 2, 0)` so hidden posters stay hidden across desktop and mobile media queries). `.embed-poster :global(img)`: `display: block; max-width: 100%; max-height: 100%; width: auto; height: auto; object-fit: contain; object-position: top center;`.
     - `.embed-iframe`: `position: absolute; inset: 0; width: 100%; height: 100%; border: 0; background: oklch(0.176 0.014 258.4); opacity: 0; pointer-events: none; transition: opacity 0.22s ease;`.
     - `.live-embed[data-embed-ready="true"] .embed-iframe`: `opacity: 1; pointer-events: auto;`.
     - `.live-embed[data-embed-ready="true"] .live-pill`: `opacity: 1;`. (Default `.live-pill`: `opacity: 0; transition: opacity 0.2s ease;`).
     - `@media (max-width: 767px)`:
       - `.live-pill`: `display: none;` (do not reserve horizontal space in `.bar` on 390 px phones).
       - `.embed-stage`: `height: auto;`
       - `.embed-iframe`: `display: none;`
       - `.embed-poster`: `position: static; display: block; overflow-x: auto; max-height: 460px; overflow-y: auto;` (keep `.embed-poster[hidden] { display: none; }` overriding `display: block`)
       - `.embed-poster :global(img)`: `width: var(--shot-width); max-width: none; max-height: none; height: auto;` (matching `Frame.astro:112-121`'s scrollable crop on phones!).
   - Ensure copy rules pass `check-marketing.mjs`: lowercase `cetra`, no banned words (`seamless`, `blazing`, `effortless`, `powerful`, `simply`), accessible link names, and total homepage weight stays well under `350_000` bytes.

**Tests:**
- `website/src/marketing/data/embeds.test.mjs`:
  - `every story has a valid hero embed route and trace showcase route`
  - `every shared showcase chapter has a valid embed path and non-embed demoPath`
  - `buildEmbedSrc appends embed=1 while preserving existing query parameters`
  - `buildFullDemoUrl combines origin and demoPath without embed=1`
  - `resolveDemoOrigin honors ?demo= on localhost and 127.0.0.1, normalizes trailing slashes/paths to origin, and ignores ?demo= on cetra.sh`
  - `resolveDemoOrigin normalizes buildDefault and rejects non-http/https schemes such as javascript:`

**Done when:**
- `pnpm --dir website test:scripts` passes
- `pnpm --dir website exec biome check .` and `pnpm --dir website exec astro check` pass

**Commit:** `Add website live embed manifest, host bridge, and LiveEmbed component`

---

## Phase 5 — Wire `LiveEmbed.astro` into `Hero.astro` and `Chapters.astro` & end-to-end verification

**Goal:** Wire `LiveEmbed.astro` into the Hero (1 iframe, 4 stories) and Product Showcase (1 lazy persistent iframe across all 6 tabs + 4 Trace stories), synchronize both story pickers via `story-sync.ts`, extend `wireTabs` with `onSelect` for keyboard support, remove superseded `StoryPicture.astro`, and verify all live interactive views end-to-end in a real browser.

**Edit:**
- `website/src/marketing/lib/tabs.ts` (modify)
- `website/src/marketing/lib/story-sync.ts` (create)
- `website/src/marketing/home/Hero.astro` (modify)
- `website/src/marketing/home/Chapters.astro` (modify)
- `website/src/marketing/data/stories.mjs` (modify comment on line 3 only; keep all exports/data intact)
- `website/src/marketing/components/StoryPicture.astro` (delete)

**Contracts:**

`website/src/marketing/lib/tabs.ts`:
```ts
export function wireTabs(
  tabs: HTMLElement[],
  panels: HTMLElement[],
  onSelect?: (index: number) => void,
): void;
```

`website/src/marketing/lib/story-sync.ts`:
```ts
export const STORY_CHANGE_EVENT = "cetra:story-change" as const;

export type StoryId = "support" | "coding" | "voice" | "extraction";

/**
 * Synchronizes all `[data-story-picker]` tablists on the page (click, ArrowLeft/ArrowRight/Home/End,
 * and `?story=` on load), updates `?story=` via `history.replaceState` while preserving existing
 * query parameters (`?demo=`) and `#hash`, and dispatches
 * `CustomEvent<{ story: StoryId }>("cetra:story-change")` on `document`.
 * Safe to call multiple times (idempotent initialization guard).
 */
export function initStorySync(): StoryId;
```

**Steps:**
1. Update `website/src/marketing/lib/tabs.ts`:
   - Add optional third parameter `onSelect?: (index: number) => void` to `wireTabs`.
   - Inside `select(index)`, call `onSelect?.(index);` after updating `aria-selected`, `tabIndex`, and `panel.hidden` so both clicks and keyboard navigation (`ArrowRight`, `ArrowLeft`, `Home`, `End`) invoke the callback.
2. Create `website/src/marketing/lib/story-sync.ts`:
   - Idempotent module flag `let initialized = false; let currentStory: StoryId = "support";`.
   - Find all `[data-story-picker]` elements; each contains `[role="tab"][data-story]` buttons (one per story in `STORIES` order).
   - Wire click + keyboard (`ArrowRight`, `ArrowLeft`, `Home`, `End`, wrapping around and moving focus) on every picker's tabs.
   - Helper `applyStory(story: StoryId, updateUrl: boolean)`:
     - Guard `if (story === currentStory) return;`.
     - Update `currentStory = story`, update `aria-selected` and `tabIndex` (`0` / `-1`) on all pickers, horizontally scroll any narrow picker's tablist so the chosen chip stays in view.
     - If `updateUrl`: `const url = new URL(window.location.href); url.searchParams.set("story", story); history.replaceState(null, "", url);` (preserves `?demo=` and `#ch-*`).
     - Dispatch `document.dispatchEvent(new CustomEvent(STORY_CHANGE_EVENT, { detail: { story } }))`.
   - On initialization, read `new URLSearchParams(window.location.search).get("story")`; if it is one of the 4 valid story IDs, call `applyStory(wanted, false)` so all pickers match without rewriting the URL.
   - Return `currentStory`.
3. Update `website/src/marketing/home/Hero.astro`:
   - Replace `StoryPicture` with a `[data-story-picker]` tablist (`id="story-hero"`, `class="tablist story-tablist"`, `role="tablist"`, `aria-label="Story: Trace view"`), rendering 4 `<button type="button" role="tab" data-story={story.id} aria-selected={i === 0 ? "true" : "false"} tabindex={i === 0 ? 0 : -1}>` chips + `<LiveEmbed id="hero-embed" iframeTitle="Interactive cetra trace view" posters={heroPosters} initialKey="support" lazy={false} eagerPoster={true} height={560} />`.
   - Style `.story-tablist` with `justify-content: safe center; border-bottom: 0; margin-bottom: var(--space-4); overflow-x: auto; max-width: 100%;` (matching `StoryPicture.astro` + `Tabs.astro`'s mobile overflow scroll since `base.css` does not set `overflow-x: auto`).
   - Update `.visual :global(.frame)` CSS rule to `.visual :global(.embed-frame)` so the Hero teal border accent and deep shadow apply to `LiveEmbed`'s frame.
   - Build `heroPosters` directly from `panelsOf("hero")` + `HERO_EMBED_ROUTES` (narrowing `panel.story as StoryId` for `astro/tsconfigs/strict`) so alt text, labels, captions, and PNGs come from `stories.mjs` (zero duplicated strings).
   - Derive `const envDemoUrl = import.meta.env.PUBLIC_DEMO_URL; const demoOrigin = typeof envDemoUrl === "string" && envDemoUrl !== "" ? envDemoUrl : DEMO_URL;`, and keep the `.demo-nudge` link below the embed (`Open this trace in the live demo →`), setting its SSR `href` to `buildFullDemoUrl(demoOrigin, HERO_EMBED_ROUTES.support.demoPath)` so no-JS visitors land directly on the initial hero trace.
   - In `<script>`:
     - Call `const initialStory = initStorySync()`.
     - Call `const host = mountEmbedHost(root, targets[initialStory])`.
     - Immediately update `.demo-nudge a` `href` to `buildFullDemoUrl(host.origin, targets[initialStory].demoPath)` (ensures initial `?story=` and `?demo=` match on load!).
     - Listen to `document.addEventListener(STORY_CHANGE_EVENT, ...)` to call `host.select(targets[story])` and update `.demo-nudge a` `href`.
4. Update `website/src/marketing/home/Chapters.astro`:
   - Remove the `<Tabs>` import and `<Tabs>` wrapper (wiring the 6 showcase tabs directly with `wireTabs` in `<script>` avoids `Tabs.astro`'s `:scope > [data-tab-panel]` error and duplicate handlers).
   - Render the 6 pill tab buttons inside `<div class="tablist showcase-tablist" role="tablist" aria-label="Product capabilities">` with `id={panel.id}` (`#ch-trace` … `#ch-alert`), `aria-controls={\`product-showcase-panel-\${i}\`}`, `aria-selected={i === 0 ? "true" : "false"}`, and `tabindex={i === 0 ? 0 : -1}`. Style `.showcase-tablist` with `overflow-x: auto; max-width: 100%;` alongside the existing pill-bar styling (migrated from `.showcase :global(.showcase-tabs > .tablist)`).
   - Use ONE consistent `.showcase-card` layout for all 6 tabs:
     - Top region: the 6 `[role="tabpanel"]` metadata bars (`id="product-showcase-panel-0"` … `-5`, `aria-labelledby="ch-trace"` … `"ch-alert"`, `hidden={i !== 0}`), each showing `title`, `lede`, `chips`; and inside the `Trace` panel, the synced 4-story `[data-story-picker]` `<div class="tablist story-tablist" role="tablist" aria-label="Story: Trace">` with SSR `aria-selected={j === 0 ? "true" : "false"}`, `tabindex={j === 0 ? 0 : -1}`, and `overflow-x: auto; max-width: 100%; border-bottom: 0;`.
     - Bottom region (persistent sibling outside `[role="tabpanel"]`, NEVER moved in the DOM): ONE `<LiveEmbed id="showcase-embed" iframeTitle="Interactive cetra product showcase" posters={showcasePosters} initialKey="trace:support" lazy={true} eagerPoster={false} height={580} captionAlign="start" />`.
   - Build `showcasePosters` from `panelsOf("trace")` (narrowing `panel.story as StoryId` to look up `SHOWCASE_EMBED_ROUTES.trace`, keys `"trace:support"`, `"trace:coding"`, `"trace:voice"`, `"trace:extraction"`) plus `panelsOf("explore")`, `panelsOf("issues")`, `panelsOf("evaluate")`, `panelsOf("prompts")`, `panelsOf("alert")` (keys `"explore"`, `"issues"`, `"evaluate"`, `"prompts"`, `"alert"`).
   - In `<script>`:
     - Determine initial tab index from `window.location.hash.slice(1)` (`#ch-trace` … `#ch-alert`, default `0`).
     - Initialize `let currentStory = initStorySync();` and `let activeTab = PANELS[initialIndex].picture;`.
     - Mount `const host = mountEmbedHost(embedRoot, resolveTarget(activeTab, currentStory));`.
     - Wire tabs via `wireTabs(tabs, metaPanels, (index) => { ... })`: inside `onSelect(index)`, update `activeTab = PANELS[index].picture`, update the URL hash via `const url = new URL(window.location.href); url.hash = PANELS[index].id; history.replaceState(null, "", url);` (preserving `?story=` and `?demo=`), and call `host.select(resolveTarget(activeTab, currentStory))`.
     - If `initialIndex > 0`, apply initial tab selection (`tabs[initialIndex].click()` or update `aria-selected`/`tabIndex`/`hidden` before mounting so `initialIndex` is reflected cleanly).
     - Listen to `STORY_CHANGE_EVENT`: update `currentStory`, and if `activeTab === "trace"`, call `host.select(resolveTarget("trace", currentStory))`.
5. Update `website/src/marketing/data/stories.mjs` comment on line 3 (`StoryPicture.astro` → `LiveEmbed.astro`), keeping all exported constants and functions untouched so `stories.test.mjs` passes unchanged.
6. Delete `website/src/marketing/components/StoryPicture.astro`.
7. Run full checks on both `web/` and `website/` and verify interactively in a real browser.

**Tests & Verification:**
- Automated:
  - `pnpm --dir web run check`
  - `pnpm --dir web run build:demo`
  - `pnpm --dir website run check` (runs Biome, `node --test scripts/ src/marketing/` including `stories.test.mjs` and `embeds.test.mjs`, `astro check`, all content/screenshot/skill checks, Astro build + `starlight-links-validator`, and `check-marketing.mjs` including `MAX_PAGE_BYTES = 350_000`)
- Manual / browser verification (serving `web/dist-demo` on `http://127.0.0.1:4173` and `website/dist` on `http://127.0.0.1:4321`, visiting `http://127.0.0.1:4321/?demo=http://127.0.0.1:4173`):
  1. Hero boots chromeless dark `TraceView` for `Support agent`, clicks a span row, switches tabs (`Coding agent`, `Voice agent`, `Document extraction`) without iframe reload, verifies URL `?story=` updates and both `Open in demo ↗` and `Open this trace in the live demo →` update.
  2. Scroll to Product Showcase: lazy iframe boots cleanly on `Trace`, stays synced with active story (`support` session, `coding` transcript, `voice` audio turn with waveform, `extraction` 200-invoice batch table with `Live` toggle cleanly disabled).
  3. Switch through `Explore & SQL` (Assistant pre-opened to `"Which of our prompts got worse this week?"`, no Close button, clean `Traces 7d` context chip), `Issues` (14-day chart + examples, no Back link or orphan `/`), `Evaluate` (experiment comparison table), `Prompts` (pre-filled variables + v2 & v3 streaming live side by side), and `Alerts` (rules + firing rule trend).
  4. Verify deep-link URLs (`/?story=voice&demo=...`, `/#ch-evaluate&demo=...` / `/?demo=...#ch-evaluate`) sync poster, title, link, and iframe route on initial load, and keyboard arrow keys switch both Hero story tabs and Showcase tabs.
  5. Verify zero console errors, zero failed network requests, zero `EventSource` errors, and no horizontal overflow at `1440×900` and `390×844` (where mobile `< 768px` cleanly shows the scrollable static WebP poster without booting an iframe).

**Done when:**
- `pnpm --dir web run check` passes
- `pnpm --dir web run build:demo` passes
- `pnpm --dir website run check` passes
- Browser verification confirms all 4 Hero stories and all 6 Showcase tabs render and interact cleanly with 0 console errors.

**Commit:** `Wire live web embeds into homepage Hero and Product Showcase`
