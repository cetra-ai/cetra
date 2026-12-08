# Milestone M2 Plan — Conversion Funnel, Attribution & Contact Form

> **Amended by D-W-37 (2026-12-08):** the contact form no longer uses Cloudflare Email Routing's `send_email` binding, `cloudflare:email` or a hand-built MIME message. `website/scripts/contact.mjs` sends through Scaleway Transactional Email's HTTP API (`buildTemEmail`, `sendTemEmail`), and dry-runs when the `SCALEWAY_TEM_SECRET_KEY` secret is absent. The delivery steps below describe the first implementation.

Implements Milestone **M2** of `docs/website/01-seo-growth-design.md` on branch `seo-growth` (worktree `/home/sebastien/travaux/cetra/.claude/worktrees/seo-growth`). This plan wires consistent `?ref=<surface>` attribution into every Cloud sign-up URL, closes dead-end high-intent surfaces (`/benchmarks/` and `/docs/integrations/**`), ships the `/contact/` page and Worker-backed `POST /api/contact` endpoint (Cloudflare Email Routing `send_email` + Cloudflare Turnstile `siteverify` + Cloudflare Rate Limiting binding), removes the stray 30-day trial sentence from `/pricing/`, updates the footer copyright to `© 2026 cetra`, and adds sub-processor / DPA / `security.txt` disclosures.

## Prerequisites

- Milestones **M1a** and **M1b** merged on `seo-growth` (`pnpm --dir website run check` and `pnpm --dir website exec wrangler deploy --dry-run` green).
- Playwright Chromium installed locally (`pnpm --dir website exec playwright install chromium`) for Phase 3's `og:image` generation of `/og/contact.png`.

## Read first

- `docs/website/01-seo-growth-design.md` (§2.2 items 6, 8, 9; §3 D1, D3, D9; §5; §6 M2)
- `website/worker/index.mjs`, `website/wrangler.jsonc`, `website/scripts/docs-mcp.mjs`, `website/scripts/docs-mcp.test.mjs`
- `.github/workflows/docs-deploy.yml`
- `website/src/marketing/site.ts`, `website/src/marketing/routes.mjs`
- `website/src/components/Header.astro`, `website/src/components/Head.astro`, `website/src/components/PageTitle.astro`, `website/src/styles/custom.css`, `website/astro.config.mjs`
- `website/src/marketing/components/Header.astro`, `website/src/marketing/components/Footer.astro`, `website/src/marketing/components/LiveEmbed.astro`, `website/src/marketing/components/Button.astro`, `website/src/marketing/components/CopyCommand.astro`
- `website/src/marketing/home/Hero.astro`, `website/src/marketing/home/Chapters.astro`, `website/src/marketing/home/AgentEra.astro`, `website/src/marketing/home/ClosingCta.astro`, `website/src/marketing/home/CloudOrSelfHost.astro`
- `website/src/marketing/pricing/PlanCards.astro`, `website/src/marketing/pricing/Calculator.astro`
- `website/src/pages/index.astro`, `website/src/pages/pricing.astro`, `website/src/pages/benchmarks/index.astro`, `website/src/pages/integrations.astro`, `website/src/pages/self-hosting.astro`, `website/src/pages/security.astro`
- `website/scripts/og-image.mjs`, `website/scripts/llms-marketing.mjs`, `website/scripts/llms-marketing.test.mjs`

## What it is, and what it is not

**In scope (what works when M2 is done):**
- Every `app.cetra.sh/signup` link across marketing pages, pricing cards/calculator, live embeds, and the docs header preserves existing query params (`?plan=…&addons=…`) and carries `?ref=<surface>`.
- `/benchmarks/` has a mid-page CTA right after the visibility curve and a closing `<ClosingCta ref="benchmarks-bottom" />` at the bottom.
- `/docs/integrations/**` pages render a theme-aware, Pagefind-ignored contextual conversion bar via a Starlight `Footer` component override wrapping `@astrojs/starlight/components/Footer.astro` (keeping `.md` mirrors and `skills/cetra/references/` completely untouched).
- `POST /api/contact` runs on the `cetra-site` Worker alongside `/mcp` without `nodejs_compat`, enforcing method (`405`), origin allowlist, streaming bounded body read (`413`), strict JSON & email validation, honeypot + minimum elapsed time, Cloudflare Rate Limiting binding (`period: 60`), canonical Cloudflare Turnstile `siteverify` (`action === "contact"`, `hostname` in `TURNSTILE_HOSTNAMES`), header-injection-safe RFC 5322 / RFC 2047 MIME construction via injected `EmailMessage` (`cloudflare:email`), preview/dev dry-run when `send_email` is unbound, and zero PII logging.
- `/contact/` renders the contact form (pre-selecting `?topic=` when present, rendering the explicit Turnstile widget when `PUBLIC_TURNSTILE_SITE_KEY` is configured and resetting both widget and token after every submit, plus a copyable `hello@cetra.sh` fallback) with `/og/contact.png` and JSON-LD, replacing all sales/inquiry `mailto:` CTAs across Pricing, Self-hosting, Security, Calculator, and Footer.
- `" A 30-day trial is available."` is removed from `/pricing/`; Footer copyright reads `© 2026 cetra`; `/security/` documents confirmed sub-processors (`Hetzner`, `OVH`, `Cloudflare`, `Stripe`), DPA availability on request, and `security@cetra.sh`; `/.well-known/security.txt` is published.

**Out of scope:**
- Persisting incoming `?ref=` inside `cetra-control` (operator handoff in design §5).
- Competitor comparisons (`/compare/`, M3), engineering blog (M4), solution pages & new migration guides (M5).
- Updating `docs/website/00-design.md` and `docs/mvp-decisions.md` (done at track closeout).

## Decisions this plan relies on

| ID | Summary |
|---|---|
| `D-W-10` / Design D1 | No cookies or third-party trackers; Cloudflare Web Analytics (dashboard) + `?ref=` signup attribution. |
| `D-W-30` | Live embed toast keeps `"Try live demo →"` text and opens in a new tab. |
| `D-W-14` | No performance claims in `/docs/` prose (including the Starlight `Footer` override on `/docs/integrations/**`). |
| `D-AO-13` | `cetra-site` Worker stays free of `nodejs_compat`, keeps `observability: { enabled: false }`, and never logs PII. |
| Design D3 | General `/contact/` form with Cloudflare Email Routing (`send_email` -> `hello@cetra.sh`), Cloudflare Turnstile + canonical `siteverify`, Cloudflare Rate Limiting binding, and no 30-day trial promise. |
| Design D9 | Footer copyright `© 2026 cetra`; `/security/` lists Hetzner EU, OVH US, Cloudflare, Stripe + DPA on request; `/.well-known/security.txt` uses `security@cetra.sh`. |

## Versions

No new npm, Cargo, or Python dependencies. Uses existing `astro@7.4.13`, `@astrojs/starlight@0.43.1`, `wrangler@4.166.0`, `playwright@1.65.1`, and Cloudflare Workers runtime built-ins (`cloudflare:email`, Rate Limiting binding).

## Phase dependency graph

```text
Phase 1 (Worker POST /api/contact + wrangler.jsonc + deploy workflow) ──┐
                                                                        ├──▶ Phase 3 (/contact/ page, /og/contact.png, mailto->/contact, llms-marketing)
Phase 2 (?ref= attribution, dead-end CTAs, security/trust polish) ──────┘
```

- **Phase 1** and **Phase 2** have completely disjoint **Edit** lists and run in parallel in separate worktrees branched from `seo-growth`.
- **Phase 3** runs on `seo-growth` after Phase 1 and Phase 2 are merged.

---

## Phase 1 — Contact Worker Endpoint, Wrangler Config & Deploy Workflow

**Goal:** Implement the testable, Web-Standard `POST /api/contact` handler, wire it into `website/worker/index.mjs` and `website/wrangler.jsonc`, and forward `PUBLIC_TURNSTILE_SITE_KEY` in `.github/workflows/docs-deploy.yml`.

**Edit:**
- `website/scripts/contact.mjs` (create)
- `website/scripts/contact.test.mjs` (create)
- `website/worker/index.mjs`
- `website/wrangler.jsonc`
- `.github/workflows/docs-deploy.yml`

### Contracts

`website/scripts/contact.mjs` must import **zero** Node built-ins and **zero** `cloudflare:*` modules so it runs both inside the Cloudflare Worker (without `nodejs_compat`) and under `node --test`.

```js
export const CONTACT_TOPICS = /** @type {const} */ ([
  "self-hosted-licence",
  "cloud-enterprise",
  "security-review",
  "general",
]);
export const MAX_BODY_BYTES = 16_384;
export const MIN_ELAPSED_MS = 1_500;
export const TURNSTILE_ACTION = "contact";
export const TURNSTILE_VERIFY_URL =
  "https://challenges.cloudflare.com/turnstile/v0/siteverify";
export const DEFAULT_FROM = "contact@cetra.sh";
export const DEFAULT_TO = "hello@cetra.sh";

/**
 * Strips ASCII control chars (0x00-0x1f, 0x7f) without a control-char regex
 * (Biome lint/suspicious/noControlCharactersInRegex is an error).
 * @param {string} value
 * @returns {string}
 */
export function sanitizeHeader(value) {
  let out = "";
  for (const ch of value) {
    const code = ch.charCodeAt(0);
    if (code >= 0x20 && code !== 0x7f) out += ch;
  }
  return out.trim();
}

/**
 * Encodes a Uint8Array as Base64 using pure Web Standards (zero Node built-ins).
 * @param {Uint8Array} bytes
 * @returns {string}
 */
function bytesToBase64(bytes) {
  let binary = "";
  for (const b of bytes) binary += String.fromCharCode(b);
  return btoa(binary);
}

/**
 * RFC 2047 UTF-8 Base64 header encoder: returns plain ASCII unchanged; when non-ASCII
 * characters are present, chunks on Unicode code-point boundaries so each chunk is
 * <= 45 UTF-8 bytes (<= 60 Base64 chars -> <= 72 chars per `=?UTF-8?B?...?=` token,
 * strictly within RFC 2047 §2's 75-char limit) and joins with `\r\n `.
 * @param {string} value
 * @returns {string}
 */
export function encodeHeaderWord(value) {
  let ascii = true;
  for (let i = 0; i < value.length; i++) {
    if (value.charCodeAt(i) > 0x7e) {
      ascii = false;
      break;
    }
  }
  if (ascii) return value;
  const encoder = new TextEncoder();
  const words = [];
  /** @type {number[]} */
  let chunk = [];
  for (const cp of value) {
    const encoded = encoder.encode(cp);
    if (chunk.length > 0 && chunk.length + encoded.length > 45) {
      words.push(`=?UTF-8?B?${bytesToBase64(new Uint8Array(chunk))}?=`);
      chunk = [];
    }
    for (const b of encoded) chunk.push(b);
  }
  if (chunk.length > 0) {
    words.push(`=?UTF-8?B?${bytesToBase64(new Uint8Array(chunk))}?=`);
  }
  return words.join("\r\n ");
}

/** @param {string | null} origin @param {string} requestHost @returns {boolean} */
export function isAllowedOrigin(origin, requestHost) { ... }

/**
 * Reads `request.body` incrementally and aborts as soon as bytes exceed `maxBytes`
 * so arbitrarily large bodies cannot exhaust the 128 MB Worker isolate.
 * @param {Request} request
 * @param {number} [maxBytes]
 * @returns {Promise<{ ok: true, text: string } | { ok: false, status: 413, error: string }>}
 */
export async function readBodyBounded(request, maxBytes = MAX_BODY_BYTES) { ... }

/**
 * @param {string} rawText
 * @param {number} [nowMs]
 * @returns
 *   | { ok: true, honeypot: true }
 *   | { ok: true, honeypot: false, value: { name: string, email: string, company: string, topic: string, message: string, turnstileToken: string } }
 *   | { ok: false, status: number, error: string }
 */
export function parsePayload(rawText, nowMs = Date.now()) { ... }

/**
 * @param {{ from: string, to: string, replyTo: string, name: string, company: string, topic: string, message: string, date?: Date, messageId?: string }} opts
 * @returns {string}
 */
export function buildMimeMessage(opts) { ... }

/**
 * @param {{ secret: string, token: string, remoteIp?: string | null, allowedHostnames: readonly string[], fetchImpl?: typeof fetch }} opts
 * @returns {Promise<{ ok: true } | { ok: false, reason: string }>}
 */
export async function verifyTurnstile(opts) { ... }

/**
 * @param {Request} request
 * @param {Record<string, any>} env
 * @param {{ createEmailMessage?: (from: string, to: string, raw: string) => unknown, fetchImpl?: typeof fetch, now?: () => number }} [deps]
 * @returns {Promise<Response>}
 */
export async function handleContact(request, env, deps = {}) { ... }
```

Exact `website/wrangler.jsonc` updates (also update the top-of-file comment lines 1–2 so it reflects both `/mcp` and `/api/contact`, keep all existing keys, and update `"run_worker_first"`):
```jsonc
  "assets": {
    "directory": "./dist",
    "binding": "ASSETS",
    // Only /mcp and /api/contact reach the script; the rest is served from `dist/` without it.
    "run_worker_first": ["/mcp", "/api/contact"],
    // Astro writes `dist/404.html`; Starlight's pages end in a slash (trailingSlash: "always").
    "not_found_handling": "404-page",
    "html_handling": "auto-trailing-slash"
  },
  "vars": {
    "TURNSTILE_HOSTNAMES": "cetra.sh"
  },
  "send_email": [
    {
      "name": "CONTACT_MAIL",
      "destination_address": "hello@cetra.sh"
    }
  ],
  "ratelimits": [
    {
      "name": "CONTACT_RATE_LIMIT",
      "namespace_id": "1001",
      "simple": {
        "limit": 5,
        "period": 60
      }
    }
  ],
```
Note: `"previews": {}` does **not** inherit top-level `vars`, `send_email`, or `ratelimits` in Wrangler, so PR previews never fail on missing production email bindings and safely take the dry-run path.

Exact `website/worker/index.mjs`:
```js
// The cetra-site Worker (D-W-3, D-AO-13): /mcp is the docs MCP server and /api/contact handles
// contact form submissions; every other path is a static asset (assets.run_worker_first).
import { EmailMessage } from "cloudflare:email";
import { handleContact } from "../scripts/contact.mjs";
import { handle as handleMcp } from "../scripts/docs-mcp.mjs";

export default {
  async fetch(request, env) {
    const url = new URL(request.url);
    if (url.pathname === "/mcp") return handleMcp(request, env.ASSETS);
    if (url.pathname === "/api/contact") {
      return handleContact(request, env, {
        createEmailMessage: (from, to, raw) => new EmailMessage(from, to, raw),
      });
    }
    return env.ASSETS.fetch(request);
  },
};
```

### Steps

1. Create `website/scripts/contact.mjs`:
   - Implement `sanitizeHeader` and `encodeHeaderWord` exactly as specified in the contract above (zero control-char regexes).
   - `isAllowedOrigin(origin, requestHost)`:
     - Reject missing/empty `origin` or unparseable URLs (`return false`).
     - Accept `originUrl.origin === "https://cetra.sh"` when `requestHost === "cetra.sh"`.
     - Accept local dev origins (`http:` or `https:` with `originUrl.hostname === "localhost" || originUrl.hostname === "127.0.0.1"`) ONLY when `/^(localhost|127\.0\.0\.1)(:\d+)?$/.test(requestHost)` (never `startsWith`, so `localhost.evil.com` is rejected).
     - Accept Cloudflare PR preview origins (`originUrl.protocol === "https:"` and `/^pr-\d+-cetra-site\.[a-z0-9-]+\.workers\.dev$/.test(originUrl.hostname)` and `originUrl.host === requestHost`).
     - Reject everything else.
   - `readBodyBounded(request, maxBytes = MAX_BODY_BYTES)`:
     - Check `Content-Length` header first: if present and parsed integer `> maxBytes`, return `{ ok: false, status: 413, error: "Message is too large." }`.
     - If `!request.body`, return `{ ok: true, text: "" }`.
     - Read chunks via `const reader = request.body.getReader()`; store `Uint8Array` chunks and accumulate `total += chunk.byteLength`; if `total > maxBytes`, call `await reader.cancel().catch(() => {})` and return `{ ok: false, status: 413, error: "Message is too large." }`.
     - Combine chunks into a single `new Uint8Array(total)` (preventing multi-byte UTF-8 corruption across chunk boundaries), decode with `new TextDecoder().decode(combined)`, and return `{ ok: true, text }`.
   - `parsePayload(rawText, nowMs = Date.now())`:
     - Keep byte-length check (`new TextEncoder().encode(rawText).byteLength > MAX_BODY_BYTES` -> `{ ok: false, status: 413, error: "Message is too large." }`) for direct callers/unit tests.
     - Parse JSON inside `try/catch`; require non-null non-array object, else `{ ok: false, status: 400, error: "Invalid request body." }`.
     - Honeypot check first: if `typeof data.website === "string" && data.website.trim() !== ""` -> `{ ok: true, honeypot: true }`.
     - Timing check: require `typeof data.startedAt === "number" && Number.isFinite(data.startedAt)` and `nowMs - data.startedAt >= MIN_ELAPSED_MS`, else `{ ok: false, status: 400, error: "Please wait a moment before sending." }`.
     - Strict type & bounds checks on every field (return `400` on wrong type or out-of-range length — never throw `TypeError`):
       - `name`: `typeof === "string"`, trimmed 1..120 code points (`Array.from(name).length`).
       - `email`: `typeof === "string"`, trimmed 3..254 chars, strict ASCII `addr-spec` regex `` /^[a-zA-Z0-9.!#$%&'*+/=?^_`{|}~-]+@[a-zA-Z0-9-]+(?:\.[a-zA-Z0-9-]+)+$/ `` (rejects commas, quotes, angle brackets, spaces, CR/LF, and non-ASCII).
       - `company`: `undefined` -> `""`; otherwise must be `typeof === "string"`, trimmed 0..120 code points.
       - `topic`: `typeof === "string"` and included in `CONTACT_TOPICS`.
       - `message`: `typeof === "string"`, trimmed 10..4000 code points.
       - `rawToken = data["cf-turnstile-response"] ?? data.turnstileToken`: `undefined` -> `""`; otherwise must be `typeof === "string"`, trimmed 0..2048 chars.
   - `buildMimeMessage({ from, to, replyTo, name, company, topic, message, date = new Date(), messageId })`:
     - Sanitize `from`, `to`, `replyTo`, `name`, `company`, `topic` with `sanitizeHeader`.
     - Build raw subject `` `[cetra contact - ${topic}] ${name}${company ? ` (${company})` : ""}` ``, truncate safely by code points (`Array.from(rawSubject).slice(0, 160).join("")`), and encode with `encodeHeaderWord(...)` so non-ASCII names/companies are RFC 2047 UTF-8 Base64 encoded.
     - Build `id = sanitizeHeader(messageId ?? `<${crypto.randomUUID()}@cetra.sh>`)`.
     - Normalize `message` line endings (`\r\n` / `\r` -> `\n`, then join with `\r\n`), format plain UTF-8 body with `Topic`, `Name`, `Email`, `Company` (if present), blank line, and `message`, then Base64-encode the UTF-8 body (`bytesToBase64(new TextEncoder().encode(plainBody))`) and wrap into 76-character lines joined by `\r\n` (strictly satisfying RFC 5322 §2.1.1's 998-octet line limit for arbitrary paragraphs).
     - Return RFC 5322 headers (`From`, `To`, `Reply-To`, `Subject`, `Date: date.toUTCString()`, `Message-ID`, `MIME-Version: 1.0`, `Content-Type: text/plain; charset=utf-8`, `Content-Transfer-Encoding: base64`) separated from the wrapped Base64 body by `\r\n\r\n`.
   - `verifyTurnstile({ secret, token, remoteIp, allowedHostnames, fetchImpl = fetch })`:
     - If `!token` return `{ ok: false, reason: "missing-token" }`.
     - Build `URLSearchParams({ secret, response: token })` (add `remoteip` if non-empty).
     - `POST` to `TURNSTILE_VERIFY_URL` with `signal: AbortSignal.timeout(10_000)`. Catch fetch/JSON errors and fail closed (`{ ok: false, reason: "verify-error" }`).
     - Check `response.ok`, `data?.success === true`, `data?.action === TURNSTILE_ACTION`, and `typeof data?.hostname === "string" && allowedHostnames.includes(data.hostname)`. Return `{ ok: true }` or `{ ok: false, reason }`.
   - `handleContact(request, env, deps = {})`:
     - Helper `json(status, body)` returns `Response` with `"Content-Type": "application/json; charset=utf-8"` and `"Cache-Control": "no-store"`.
     - `const now = deps.now ?? (() => Date.now());`
     - If `request.method !== "POST"` return `new Response(null, { status: 405, headers: { Allow: "POST" } })`.
     - Validate `Origin` against `new URL(request.url).host` using `isAllowedOrigin`; on failure return `json(403, { ok: false, error: "Origin not allowed." })`.
     - Require `(request.headers.get("Content-Type") ?? "").toLowerCase().startsWith("application/json")`, else `json(415, { ok: false, error: "Expected JSON body." })`.
     - If `env?.CONTACT_RATE_LIMIT?.limit`: call `const { success } = await env.CONTACT_RATE_LIMIT.limit({ key: `contact:${request.headers.get("CF-Connecting-IP") || "unknown"}` })`; if `!success`, return `json(429, { ok: false, error: "Too many requests. Please wait a minute and try again." })`.
     - Read body via `const body = await readBodyBounded(request, MAX_BODY_BYTES)`; if `!body.ok`, return `json(body.status, { ok: false, error: body.error })`.
     - Call `const parsed = parsePayload(body.text, now())`.
     - If `!parsed.ok`, return `json(parsed.status, { ok: false, error: parsed.error })`.
     - If `parsed.honeypot`, return `json(200, { ok: true })` without calling Turnstile or sending email.
     - If `env?.TURNSTILE_SECRET`:
       - Split `const allowedHostnames = (env.TURNSTILE_HOSTNAMES ?? "").split(",").map((h) => h.trim()).filter(Boolean);`
       - If `allowedHostnames.length === 0`, return `json(500, { ok: false, error: "Verification is misconfigured. Email hello@cetra.sh directly." })`.
       - Call:
         ```js
         const res = await verifyTurnstile({
           secret: env.TURNSTILE_SECRET,
           token: parsed.value.turnstileToken,
           remoteIp: request.headers.get("CF-Connecting-IP"),
           allowedHostnames,
           fetchImpl: deps.fetchImpl,
         });
         ```
       - If `!res.ok`, return `json(400, { ok: false, error: "Verification failed. Please retry the check." })`.
     - Build MIME message using `from = env?.CONTACT_FROM || DEFAULT_FROM`, `to = env?.CONTACT_TO || DEFAULT_TO`, `replyTo = parsed.value.email`.
     - If `env?.CONTACT_MAIL?.send && deps.createEmailMessage`:
       - Try `await env.CONTACT_MAIL.send(deps.createEmailMessage(from, to, rawMime))`; on throw return `json(502, { ok: false, error: "Could not deliver your message. Email hello@cetra.sh directly." })` (never log PII or error details containing payloads).
       - Return `json(200, { ok: true })`.
     - Otherwise (preview or local dev without `CONTACT_MAIL` binding): return `json(200, { ok: true, dryRun: true })`.
2. Update `website/worker/index.mjs` per the contract above.
3. Update `website/wrangler.jsonc` per the contract above.
4. Update `.github/workflows/docs-deploy.yml`: in the `Deploy` step `env:` block, add `PUBLIC_TURNSTILE_SITE_KEY: ${{ vars.PUBLIC_TURNSTILE_SITE_KEY }}`.
5. Write `website/scripts/contact.test.mjs` covering all cases below.

### Tests (`website/scripts/contact.test.mjs`)

- `GET /api/contact` returns `405` with `Allow: POST` and empty body.
- `isAllowedOrigin` accepts `https://cetra.sh` on `cetra.sh`, `http://localhost:4321` on `localhost:4321`, `https://pr-42-cetra-site.abc.workers.dev` on matching host; rejects missing origin, `https://evil.example`, `http://localhost:4321` against `cetra.sh`, `http://localhost:4321` against `localhost.evil.com`, `http://127.0.0.1:4321` against `127.0.0.1.evil.com`, and mismatched preview hosts.
- Rejects non-JSON `Content-Type` with `415`.
- Rejects payloads exceeding `MAX_BODY_BYTES` via both `Content-Length` and streamed body chunks (`readBodyBounded`) with `413`; rejects invalid JSON with `400`.
- Rejects too-fast submission (`now - startedAt < MIN_ELAPSED_MS`), future `startedAt`, missing/invalid `name`, spoofed/invalid `email` (`a,b@c.com`, `"Spoof"<a@b.com>`, `é@c.com`), non-string `company` or non-string `cf-turnstile-response` (`123`), invalid `topic`, and too-short `message` with `400`.
- Honeypot (`website: "https://spam.example"`) returns `200 { ok: true }` without calling Turnstile or `CONTACT_MAIL.send`.
- Rate limiter returning `{ success: false }` triggers `429` before parsing/sending.
- Turnstile `siteverify`:
  - Succeeds when `success === true`, `action === "contact"`, and `hostname` is in `TURNSTILE_HOSTNAMES`, forwarding `remoteip` from `CF-Connecting-IP`.
  - Fails (`400`) when token is missing, `success === false`, `action` mismatches (`"login"`), `hostname` mismatches (`"evil.example"`), or `fetch` rejects / returns non-200.
  - Fails closed (`500`) when `TURNSTILE_SECRET` is set but `TURNSTILE_HOSTNAMES` is empty.
- `buildMimeMessage` strips `\r`, `\n`, and control characters from `name`, `company`, `replyTo`, and `topic` (header-injection test); `encodeHeaderWord` chunks long non-ASCII subjects (Latin accents + CJK/emoji) on code-point boundaries so every `=?UTF-8?B?...?=` token is `<= 75` characters and decodes back to the original UTF-8 text; emits fixed `From: contact@cetra.sh`, `To: hello@cetra.sh`, `Reply-To: <user>`, `MIME-Version: 1.0`, `Content-Transfer-Encoding: base64`; wraps the Base64 body at `<= 76` characters per line even for a 2,000-character single-line paragraph and round-trips UTF-8 cleanly when decoded.
- When `CONTACT_MAIL` binding is present, sends constructed `EmailMessage` and returns `200 { ok: true }`; when `send` throws, returns `502` with fallback message.
- When `CONTACT_MAIL` binding is absent (preview/dev), returns `200 { ok: true, dryRun: true }`.

### Done when

- `pnpm --dir website exec biome check scripts/contact.mjs scripts/contact.test.mjs worker/index.mjs wrangler.jsonc`
- `node --test website/scripts/contact.test.mjs website/scripts/docs-mcp.test.mjs`
- `pnpm --dir website run build && pnpm --dir website exec wrangler deploy --dry-run` (build ensures `website/dist` exists in a fresh worktree; dry-run verifies `cloudflare:email` bundle, `send_email`, `ratelimits`, and `vars` schema)
- `just check-workflows` (if `actionlint`/`zizmor` are installed; otherwise verify YAML syntax cleanly)

**Commit:** `website: add contact form Worker endpoint, Turnstile verify and wrangler bindings`

---

## Phase 2 — Signup Attribution (`?ref=`), Dead-End CTAs, Security & Trust Polish

**Goal:** Route every Cloud sign-up link through a tested `signupUrl(ref, extraQuery?)` helper, add conversion CTAs to `/benchmarks/` and `/docs/integrations/**`, remove the stray 30-day trial sentence, update footer copyright to `cetra`, and add sub-processor / DPA / `security.txt` disclosures.

**Edit:**
- `website/src/marketing/site.ts`
- `website/src/marketing/site.test.mjs` (create)
- `website/src/marketing/components/Header.astro`
- `website/src/components/Header.astro`
- `website/src/components/Footer.astro` (create)
- `website/astro.config.mjs`
- `website/src/marketing/components/LiveEmbed.astro`
- `website/src/marketing/home/Hero.astro`
- `website/src/marketing/home/Chapters.astro`
- `website/src/marketing/home/AgentEra.astro`
- `website/src/marketing/home/ClosingCta.astro`
- `website/src/marketing/home/CloudOrSelfHost.astro`
- `website/src/marketing/pricing/PlanCards.astro`
- `website/src/marketing/pricing/Calculator.astro`
- `website/src/pages/index.astro`
- `website/src/pages/integrations.astro`
- `website/src/pages/pricing.astro`
- `website/src/pages/benchmarks/index.astro`
- `website/src/marketing/components/Footer.astro`
- `website/src/pages/security.astro`
- `website/public/.well-known/security.txt` (create)

### Contracts

In `website/src/marketing/site.ts`:
```ts
export const SECURITY_EMAIL = "security@cetra.sh";

/**
 * Builds an attributed cetra Cloud sign-up URL, preserving any plan/addon query
 * string (e.g. `?plan=pro&addons=teams`) and appending `ref=<surface>`.
 */
export function signupUrl(ref: string, extraQuery = ""): string {
  const url = new URL(CLOUD.signup);
  if (extraQuery) {
    const cleaned = extraQuery.startsWith("?") ? extraQuery.slice(1) : extraQuery;
    for (const [key, value] of new URLSearchParams(cleaned)) {
      url.searchParams.set(key, value);
    }
  }
  url.searchParams.set("ref", ref);
  return url.href;
}
```
Also in `website/src/marketing/site.ts`, add `{ label: "Contact", href: "/contact/", route: "/contact/" }` as the first entry of the `Company` column in `FOOTER` (automatically filtered out by `Footer.astro` until Phase 3 adds `"/contact/"` to `MARKETING_ROUTES`).

Exact `ref` surface values (and remove unused `CLOUD` imports wherever `CLOUD` is no longer referenced, keeping `CLOUD` only in `marketing/components/Header.astro`, `components/Header.astro`, and `pages/index.astro`):
- `website/src/marketing/components/Header.astro` -> `signupUrl("header")`
- `website/src/components/Header.astro` -> `signupUrl("docs-header")`
- `website/src/marketing/home/Hero.astro` -> primary CTA `signupUrl("hero")`; `<LiveEmbed ... ref="hero-embed" />` (remove unused `CLOUD` import)
- `website/src/marketing/home/Chapters.astro` -> `<LiveEmbed ... ref="showcase-embed" />`
- `website/src/marketing/home/AgentEra.astro` -> `<LiveEmbed ... ref="cost-embed" />`
- `website/src/marketing/components/LiveEmbed.astro` -> accept optional `ref?: string` prop (default `"live-embed"`), use `href={signupUrl(ref)}` on `.embed-toast-cta` while keeping `"Try live demo →"`, `target="_blank"`, `rel="noopener noreferrer"` (`D-W-30`), remove unused `CLOUD` import
- `website/src/marketing/home/CloudOrSelfHost.astro` -> `signupUrl("home-deploy")` (remove unused `CLOUD` import)
- `website/src/marketing/home/ClosingCta.astro` -> accept optional `ref?: string` prop (default `"closing-cta"`), use `href={signupUrl(ref)}` (remove unused `CLOUD` import)
- `website/src/pages/index.astro` -> `<ClosingCta ref="home-bottom" />`
- `website/src/pages/pricing.astro` -> `<ClosingCta ref="pricing-bottom" />`
- `website/src/pages/integrations.astro` -> `<ClosingCta ref="integrations-bottom" />`
- `website/src/marketing/pricing/PlanCards.astro` -> `signupUrl("pricing-card", plan.signupQuery)` and `signupUrl("pricing-teams", TEAMS_ADDON.signupQuery)` (remove unused `CLOUD` import)
- `website/src/marketing/pricing/Calculator.astro` -> `signupUrl("pricing-calc", plan.signupQuery)` (remove unused `CLOUD` import)
- `website/src/pages/benchmarks/index.astro` -> mid-page CTA `signupUrl("benchmarks-mid")` + closing `<ClosingCta ref="benchmarks-bottom" />`
- `website/src/components/Footer.astro` -> `signupUrl("docs-integration")`

`website/src/components/Footer.astro` contract (wrapping Starlight's `Default` just like `website/src/components/PageTitle.astro`):
```astro
---
import Default from "@astrojs/starlight/components/Footer.astro";
import { formatUnits, PLANS } from "../marketing/data/pricing.mjs";
import { signupUrl } from "../marketing/site";

const normalizedPath = Astro.url.pathname.endsWith("/")
  ? Astro.url.pathname
  : `${Astro.url.pathname}/`;
const { entry } = Astro.locals.starlightRoute;
const showCta =
  entry.id !== "404" && normalizedPath.startsWith("/docs/integrations/");
const isIndex = normalizedPath === "/docs/integrations/";
const isMigration = normalizedPath.startsWith("/docs/integrations/from-");
const heading = isIndex
  ? "Ready to send traces to cetra?"
  : isMigration
    ? `${entry.data.title.replace(/^Migrating\s+/i, "Migrate ")} to cetra.`
    : `Trace ${entry.data.title} in cetra.`;
const freeUnits = formatUnits(PLANS[0].includedUnits);
---
{showCta && (
  <aside class="docs-cta" aria-label="Get started with cetra" data-pagefind-ignore>
    <div class="docs-cta-copy">
      <p class="docs-cta-title">{heading}</p>
      <p class="docs-cta-body">
        Start free with {freeUnits} spans and scores a month on cetra Cloud, or self-host the MIT single binary.
      </p>
    </div>
    <div class="docs-cta-actions">
      <a class="docs-cta-primary" href={signupUrl("docs-integration")} target="_blank" rel="noopener noreferrer">
        Start free
      </a>
      <a class="docs-cta-secondary" href="/docs/self-hosting/deploy/">Self-host guide</a>
    </div>
  </aside>
)}
<Default {...Astro.props} />
```
Styling contract for `.docs-cta` in `website/src/components/Footer.astro` (WCAG AAA contrast in both dark and light Starlight themes per `website/src/styles/custom.css`):
- Card: `background: var(--sl-color-bg-nav); border: 1px solid var(--sl-color-hairline-light); border-radius: 0.625rem; padding: 1.25rem 1.5rem; margin-top: 2.5rem;`
- Title: `color: var(--sl-color-white); font-family: var(--cetra-font-display); font-weight: 600;`
- Body: `color: var(--sl-color-gray-2); font-size: var(--sl-text-sm);`
- Primary button (`.docs-cta-primary`): `background: var(--sl-color-text-accent); color: var(--sl-color-black);` (dark: `#111111` on `#2dd4bf` = 10.6:1; light: `#fafaf9` on `#115e59` = 7.4:1).
- Secondary button (`.docs-cta-secondary`): `background: transparent; color: var(--sl-color-white); border: 1px solid var(--sl-color-hairline-light);`

`website/public/.well-known/security.txt` (RFC 9116):
```text
Contact: mailto:security@cetra.sh
Expires: 2027-12-31T23:59:59.000Z
Preferred-Languages: en
Canonical: https://cetra.sh/.well-known/security.txt
Policy: https://cetra.sh/security/
```

### Steps

1. Update `website/src/marketing/site.ts` with `SECURITY_EMAIL`, `signupUrl`, and the `Contact` entry in `FOOTER`. Create `website/src/marketing/site.test.mjs` (importing from `"./site.ts"` with the `.ts` extension).
2. Wire `signupUrl(...)` across every Cloud sign-up surface listed in the contract above and remove unused `CLOUD` imports so Biome `noUnusedImports` passes cleanly.
3. Update `website/src/pages/benchmarks/index.astro`:
   - Import `ClosingCta` and `signupUrl`.
   - Add a compact mid-page CTA strip inside the `visibility-sweep` section right after `<VisibilityCurve ... />` (so band tone alternation for `b.groups` and `setupTone` stays untouched): `<div class="mid-cta">` with `<p class="mid-cta-title">See these numbers on your own traces.</p>`, `<p class="muted">Start free on cetra Cloud or run the single binary on your machine.</p>`, `<Button href={signupUrl("benchmarks-mid")} external>Start free</Button>`, and `<Button href="/self-hosting/" variant="secondary">Self-host in 60s</Button>`. (Use `<p>`, never `<h3>`/`<h4>`, so no heading level is skipped.)
   - Render `<ClosingCta ref="benchmarks-bottom" />` right after the `bench-setup-title` section inside `<MarketingLayout>`.
4. Create `website/src/components/Footer.astro` matching the contract above and register `Footer: "./src/components/Footer.astro"` in `website/astro.config.mjs` under `starlight({ components: { ... } })`.
5. In `website/src/pages/pricing.astro`: remove `" A 30-day trial is available."` on line 130 so the line reads `<p class="muted licence-note">Priced for your company.</p>`.
6. In `website/src/marketing/components/Footer.astro`: change `© {new Date().getFullYear()} sebastiencs.` to `© {new Date().getFullYear()} cetra.`.
7. In `website/src/pages/security.astro`:
   - Import `SECURITY_EMAIL` from `../marketing/site`.
   - Keep tone alternation clean (`ink` Hero -> `raised` Where -> `ink` Protect -> `raised` Company -> `teal` Deletion -> `ink` Sub-processors and DPA -> `raised` Compliance and vulnerability disclosure):
   - Add `<Section tone="ink" divider labelledby="sec-subprocessors-title">` with `<SectionHeading title="Sub-processors and DPA" id="sec-subprocessors-title" />`, a scrollable wrapper (`<div class="table-wrap" tabindex="0" role="region" aria-label="cetra Cloud sub-processors">` with `overflow-x: auto;`) around `<table class="fact-table">` (`<th scope="col">Sub-processor</th>`, `<th scope="col">Role</th>`, `<th scope="col">Location</th>`; rows using `<th scope="row">`):
     - `Hetzner` | `EU Cloud compute and object storage (eu1)` | `European Union`
     - `OVH` | `US Cloud compute and object storage (us1)` | `United States (Virginia)`
     - `Cloudflare` | `DNS, CDN, and cetra.sh site hosting` | `Global`
     - `Stripe` | `Cloud billing and invoicing` | `United States / Global`
   - Below the table, add `<div class="prose">` stating that self-hosted cetra uses none of these sub-processors, and that a **Data Processing Agreement (DPA)** is available on request for cetra Cloud customers.
   - Change the Compliance section to `<Section tone="raised" divider labelledby="sec-compliance-title">` and add a paragraph for vulnerability disclosure pointing to `<a href={`mailto:${SECURITY_EMAIL}`}>{SECURITY_EMAIL}</a>` and `<a href="/.well-known/security.txt">/.well-known/security.txt</a>`.
8. Create `website/public/.well-known/security.txt` with the exact RFC 9116 content above.

### Tests (`website/src/marketing/site.test.mjs`)

- `signupUrl("hero")` returns `"https://app.cetra.sh/signup?ref=hero"`.
- `signupUrl("pricing-card", "?plan=pro")` returns `"https://app.cetra.sh/signup?plan=pro&ref=pricing-card"`.
- `signupUrl("pricing-teams", "?plan=pro&addons=teams")` returns `"https://app.cetra.sh/signup?plan=pro&addons=teams&ref=pricing-teams"`.
- `signupUrl("pricing-card", "plan=starter")` (without leading `?`) preserves `plan=starter` and sets `ref=pricing-card`.
- `signupUrl("override", "?plan=pro&ref=old")` replaces `ref` with `override`.

### Done when

- `pnpm --dir website run check` passes completely (`biome check .`, `test:scripts`, `astro check`, `check:content`, `astro build`, `check-marketing.mjs`).
- Verify `dist/docs/integrations/openai/index.html` contains `https://app.cetra.sh/signup?ref=docs-integration` and `data-pagefind-ignore`, `dist/docs/integrations/from-langfuse/index.html` contains `Migrate from Langfuse to cetra.`, and `dist/docs/integrations/openai/index.md` does NOT contain `Start free`.
- Verify `dist/benchmarks/index.html` contains `ref=benchmarks-mid` and `ref=benchmarks-bottom`.
- Verify `dist/pricing/index.html` does NOT contain `30-day trial`.
- Verify `dist/.well-known/security.txt` exists and contains `mailto:security@cetra.sh`.

**Commit:** `website: add signup attribution, benchmarks/docs CTAs, and security disclosures`

---

## Phase 3 — `/contact/` Page, Turnstile Client Widget, OG Card, CTA Routing & `llms-marketing`

**Goal:** Build `/contact/` with explicit Turnstile widget support and copyable `hello@cetra.sh` fallback, commit `/og/contact.png`, route all sales/inquiry `mailto:` CTAs to `/contact/?topic=…`, and update `llms-marketing.mjs`.

**Depends on:** Phase 1 and Phase 2 merged.

**Edit:**
- `website/src/pages/contact.astro` (create)
- `website/src/marketing/routes.mjs`
- `website/scripts/og-image.mjs`
- `website/public/og/contact.png` (generated & committed)
- `website/src/pages/pricing.astro`
- `website/src/marketing/pricing/PlanCards.astro`
- `website/src/marketing/pricing/Calculator.astro`
- `website/src/marketing/home/CloudOrSelfHost.astro`
- `website/src/pages/self-hosting.astro`
- `website/src/pages/security.astro`
- `website/src/marketing/components/Footer.astro`
- `website/scripts/llms-marketing.mjs`
- `website/scripts/llms-marketing.test.mjs`

### Contracts

- Route `/contact/` added to `MARKETING_ROUTES` in `website/src/marketing/routes.mjs`.
- `website/scripts/og-image.mjs`:
  - Add optional `--only <path-substring>` CLI flag (e.g., `node scripts/og-image.mjs --only contact.png`) so generating one new card does NOT rewrite unrelated existing PNGs or favicons.
  - Add card entry:
    ```js
    {
      file: "public/og/contact.png",
      eyebrow: "CONTACT",
      title: "Talk to the cetra team.",
      tagline: "Self-hosted commercial licences, Cloud Enterprise, volume pricing and security reviews.",
      domain: "cetra.sh/contact",
    }
    ```
- Topic query values matching `CONTACT_TOPICS` from `website/scripts/contact.mjs`:
  - `self-hosted-licence` — `"Self-hosted commercial licence"`
  - `cloud-enterprise` — `"cetra Cloud Enterprise or volume pricing"`
  - `security-review` — `"Security review or DPA request"`
  - `general` — `"General question"`
- `mailto:` replacements (removing unused `CONTACT_EMAIL` imports everywhere it is no longer used):
  - `website/src/pages/pricing.astro` (Self-hosted commercial licence `"Talk to us"`) -> `/contact/?topic=self-hosted-licence`
  - `website/src/marketing/pricing/PlanCards.astro` (Enterprise `"Talk to us"`) -> `/contact/?topic=cloud-enterprise`
  - `website/src/marketing/pricing/Calculator.astro` (`"Above 25M units/month? Talk to us"`) -> `/contact/?topic=cloud-enterprise`
  - `website/src/marketing/home/CloudOrSelfHost.astro` (Self-hosted `"Talk to us"`) -> `/contact/?topic=self-hosted-licence`
  - `website/src/pages/self-hosting.astro` (For companies `"Talk to us"`) -> `/contact/?topic=self-hosted-licence`
  - `website/src/pages/security.astro` (`"Talk to us"` -> `/contact/?topic=security-review`, `"available on request"` in the DPA paragraph -> `/contact/?topic=security-review`, `"write to us"` -> `/contact/?topic=security-review`; keep `mailto:security@cetra.sh` for vulnerability disclosure!)
  - `website/src/marketing/components/Footer.astro` (`.legal` right-side link -> `<a href="/contact/">Contact us</a>`)

- Client Turnstile typing in `website/src/pages/contact.astro` (no `any` — Biome `suspicious/noExplicitAny` is enabled):
  ```ts
  interface TurnstileRenderOptions {
    sitekey: string;
    action: string;
    theme: "dark" | "light" | "auto";
    callback: (token: string) => void;
    "expired-callback": () => void;
    "error-callback": () => void;
  }
  interface TurnstileApi {
    render: (container: HTMLElement, options: TurnstileRenderOptions) => string;
    reset: (widgetId?: string) => void;
  }
  type WindowWithTurnstile = Window & { turnstile?: TurnstileApi };
  ```

### Steps

1. Create `website/src/pages/contact.astro`:
   - Uses `MarketingLayout` (`title="Contact"`, `description="Contact the cetra team for self-hosted licences, cetra Cloud Enterprise, volume pricing, security reviews or DPAs."`, `route="/contact/"`, `ogImage="/og/contact.png"`, `ogAlt="Contact the cetra team for licences, Cloud Enterprise, security reviews and general questions."`, `jsonLd` with `webPageSchema` + `breadcrumbSchema`).
   - Reads `const turnstileSiteKey = typeof import.meta.env.PUBLIC_TURNSTILE_SITE_KEY === "string" ? import.meta.env.PUBLIC_TURNSTILE_SITE_KEY.trim() : "";`
   - When `turnstileSiteKey !== ""`, emits `<script src="https://challenges.cloudflare.com/turnstile/v0/api.js?render=explicit" async defer is:inline slot="head"></script>`.
   - Page structure:
     - `<Section tone="ink" pad="md" labelledby="contact-title">` containing `<SectionHeading level={1} eyebrow="Contact" title="Talk to us." id="contact-title" lede="Ask about a self-hosted commercial licence, cetra Cloud Enterprise, volume pricing, a security review or a DPA." />` AND `.contact-grid` directly below inside the same hero section (keeps everything above the fold on desktop, single `<h1>`, `<h2>` for sidebar heading, no extra section `labelledby` needed).
     - Left column: `.contact-card` containing `<form id="contact-form" data-site-key={turnstileSiteKey} novalidate>`:
       - Explicit `<label for="...">` for every input: `contact-topic` (`<select name="topic">`), `contact-name` (`text`, `required`, `maxlength="120"`, `autocomplete="name"`), `contact-email` (`email`, `required`, `maxlength="254"`, `autocomplete="email"`), `contact-company` (`text`, optional, `maxlength="120"`, `autocomplete="organization"`), `contact-message` (`textarea`, `required`, `minlength="10"`, `maxlength="4000"`, `rows="6"`).
       - Hidden honeypot `<div class="visually-hidden" aria-hidden="true"><label for="contact-website">Website</label><input id="contact-website" name="website" type="text" tabindex="-1" autocomplete="off" /></div>`.
       - Turnstile container `<div id="turnstile-widget" class="turnstile-wrap"></div>` (rendered only when `turnstileSiteKey !== ""`).
       - Explicit scoped button styles in `<style>` (do NOT rely on `Button.astro`'s scoped `.btn` class): `.submit-btn` styled with `background: var(--accent); color: var(--accent-fg); font-weight: 600; border: 1px solid transparent; border-radius: var(--radius); padding: 0.75rem 1.25rem; cursor: pointer;` plus `:hover`, `:focus-visible`, and `:disabled` (`opacity: 0.6; cursor: not-allowed;`), and `.copy-btn` styled consistently with `CopyCommand.astro` (`background: var(--surface-2); border: 1px solid var(--line-strong); color: var(--fg); border-radius: var(--radius-sm); padding: 0.35rem 0.75rem; font-family: var(--font-mono); font-size: var(--text-xs);`).
       - `<p class="form-status" role="status" aria-live="polite" data-contact-status></p>`.
     - Right column: `.info-card` with `<h2>Direct email</h2>`, copyable `hello@cetra.sh` (`<code>{CONTACT_EMAIL}</code>` + `<button type="button" class="copy-btn" data-copy-email={CONTACT_EMAIL} aria-label="Copy hello@cetra.sh">Copy</button>` + `<a href={`mailto:${CONTACT_EMAIL}`}>Open in mail app</a>`), vulnerability disclosure note pointing to `security@cetra.sh`, and links to `/pricing/`, `/self-hosting/`, and `/security/`.
   - Client `<script>`:
     - Pre-selects `topic` from `new URLSearchParams(window.location.search).get("topic")` if it matches an `<option>` value.
     - Records `const startedAt = Date.now();`.
     - Wires copy button (`navigator.clipboard.writeText`, temporary `"Copied"` label).
     - When `siteKey !== ""`: tracks `let turnstileToken = ""` and `let widgetId: string | undefined`; waits for `(window as WindowWithTurnstile).turnstile?.render` (polling up to 10 s; if Turnstile still hasn't loaded after 10 s, e.g. blocked by a content blocker, displays `"Verification widget could not load. Please disable content blockers or email hello@cetra.sh directly."`), renders explicit widget with `action: "contact"`, `theme: "dark"`, setting `turnstileToken` in `callback` and clearing `turnstileToken = ""` in `"expired-callback"` and `"error-callback"`.
     - On `submit`:
       - Validates `name`, `email`, `topic`, `message` client-side (focusing the first invalid field and setting status text).
       - If `siteKey !== ""` and `!turnstileToken`: sets status text `"Please complete the verification check first."` and returns without posting.
       - Disables submit button (`submitBtn.disabled = true`) and wraps the request in `try / catch / finally`:
         - `POST /api/contact` with `headers: { "Content-Type": "application/json" }` and `body: JSON.stringify({ name, email, company, topic, message, website, startedAt, "cf-turnstile-response": turnstileToken })`.
         - Parses response safely via `const data = await res.json().catch(() => null)`.
         - On `res.ok && data?.ok`: shows success confirmation (`"Message sent. We will reply by email."`), resets form fields (`form.reset()`).
         - On non-OK / `!data?.ok`: computes `const err = typeof data?.error === "string" ? data.error : "Could not send your message.";` and appends `" You can also email hello@cetra.sh directly."` ONLY if `!err.includes("hello@cetra.sh")` (avoiding duplicate fallback sentences on `500`/`502` responses).
         - In `catch`: shows `"Network error while sending. You can also email hello@cetra.sh directly."`.
         - In `finally`: re-enables submit button; if `widgetId !== undefined`, clears `turnstileToken = ""` and calls `(window as WindowWithTurnstile).turnstile?.reset(widgetId)`.
   - Check prose carefully: zero banned words, lowercase `cetra`, single `<h1>`, no skipped heading levels, every button and link has an accessible name.
2. Add `"/contact/"` to `MARKETING_ROUTES` in `website/src/marketing/routes.mjs`.
3. Update `website/scripts/og-image.mjs` to support `--only <filter>` (skipping icons and non-matching cards when `--only` is passed) and add `public/og/contact.png`, then run `pnpm --dir website exec node scripts/og-image.mjs --only contact.png` so ONLY `website/public/og/contact.png` is written.
4. Replace the `mailto:` CTAs across `pricing.astro`, `PlanCards.astro`, `Calculator.astro`, `CloudOrSelfHost.astro`, `self-hosting.astro`, `security.astro`, and `Footer.astro` per the contract above (removing unused `CONTACT_EMAIL` imports).
5. Update `website/scripts/llms-marketing.mjs` and `website/scripts/llms-marketing.test.mjs`:
   - In `buildLlmsIndexBlock`: add `- [Contact](${SITE_URL}/contact/): Self-hosted commercial licences, cetra Cloud Enterprise, volume pricing, security reviews and DPAs (or email hello@cetra.sh).`
   - In `buildLlmsFullBlock`: update the Security section to include confirmed Cloud sub-processors (`Hetzner` EU, `OVH` US, `Cloudflare`, `Stripe`), DPA availability on request, `${SITE_URL}/contact/` for security questionnaires, and `security@cetra.sh` (`/.well-known/security.txt`) for vulnerability disclosure.
   - Update unit tests in `website/scripts/llms-marketing.test.mjs` to assert the Contact link, sub-processors, DPA, and `security@cetra.sh`.

### Tests

- `website/scripts/llms-marketing.test.mjs` verifies Contact index link and updated Security/DPA/sub-processor facts.
- `website/scripts/check-marketing.mjs` automatically validates `/contact/` (canonical, description ≤ 160 chars, single `<h1>`, heading hierarchy, named links/buttons, `/og/contact.png` exists in `dist/`, no banned words, lowercase `cetra`, < 350 KB weight, sitemap inclusion) and validates every `/contact/?topic=…` internal link across all marketing pages.

### Done when

- `pnpm --dir website run check` passes cleanly (`check-marketing: 8 pages ok`, `llms-marketing.test.mjs` green, zero broken internal links).
- `pnpm --dir website exec wrangler deploy --dry-run` passes cleanly.
- Verify `website/public/og/contact.png` exists (1200×630 PNG) and `git status` shows no unrelated PNG modifications.

**Commit:** `website: add /contact/ page, Turnstile widget, OG card and route inquiry CTAs`
