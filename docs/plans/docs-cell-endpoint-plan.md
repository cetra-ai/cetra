# Implementation Plan: Cloud Cell Hint Cookie & Docs Endpoint Selector (`D200`)

## Summary

Automatically detect a signed-in cetra Cloud user's cell URL on `cetra.sh/docs` and let any docs reader switch raw OpenTelemetry / API `<CETRA_URL>` snippets between their Cloud cell (`https://<cell>.cetra.sh`), Self-hosted (`http://localhost:8080`), or the literal `<CETRA_URL>` placeholder. On Cloud cells (`entitlements.control_plane = true` with `public_url` matching `https://<cell>.cetra.sh`), `cetra-server` emits a non-`HttpOnly`, non-secret cross-subdomain hint cookie (`cetra_cell=<cell>; Domain=.cetra.sh; Path=/; SameSite=Lax; Secure; Max-Age=2592000`) alongside `cetra_session` on sign-in, session refresh, and backfill when absent (and leaves `cetra_cell` intact on logout). On docs pages whose Markdown contains `<CETRA_URL>` inside a fenced code block, `website/` renders a compact endpoint `<select>` in the `PageTitle` actions row, initializes it from `localStorage` override or the `cetra_cell` cookie (keeping `<CETRA_URL>` literal for anonymous visitors with no saved choice), substitutes `<CETRA_URL>` in rendered code blocks (including Shiki-split spans), updates Expressive Code copy-button payloads (`data-code` preserving `\x7f`), and substitutes `<CETRA_URL>` inside fenced code blocks when `"Copy page"` copies Markdown.

## Prerequisites

- Stacked on branch `feat/cell-encoded-api-keys` (PR #398, commit `e73f731`), which introduces `ServerConfig::cloud_cell()`, `crate::auth::secret::CLOUD_DOMAIN`, and `crate::auth::secret::is_valid_cell`.
- Worktree: `.claude/worktrees/docs-cell-endpoint` on branch `feat/docs-cell-endpoint`.
- No new Rust or JS dependencies.

## Read first

- `AGENTS.md` (no compatibility layers, no unnecessary abstractions, privacy rules, testing rules)
- `crates/server/src/auth/secret.rs` (`CLOUD_DOMAIN`, `is_valid_cell`)
- `crates/server/src/config.rs` (`ServerConfig::cloud_cell`)
- `crates/server/src/auth/session.rs` (`SESSION_COOKIE`, `LIFETIME`, `start_session`, `clear_cookie`, `set_cookie`, `session_values`)
- `crates/server/src/auth/principal.rs` (`authenticate` middleware)
- `crates/server/src/routes/auth.rs` (`setup`, `login`, `logout`, `signup`, `json_cookie`)
- `crates/server/src/routes/oauth.rs` (`callback`, `redirect`)
- `crates/server/src/ee/org_sso/saml.rs` (`acs`)
- `website/src/components/PageTitle.astro`
- `website/package.json` (`test:scripts`)
- `docs/spec/08-auth.md` (§ Web sessions)
- `docs/mvp-decisions.md` (`D199`)
- `CHANGELOG.md` (`## [Unreleased]`)

## What it is, and what it is not

**In scope:**
- `crates/server`: non-`HttpOnly` `cetra_cell` hint cookie emitted only when `state.config.cloud_cell()` is `Some(cell)`, on session start (`setup`, `login`, `signup`, OAuth `callback`, SAML `acs`), session sliding refresh, and authenticated session requests missing a matching `cetra_cell` cookie.
- `website/`: pure JSDoc-typed JS helper module `website/src/docs/endpoint.mjs` + unit tests `website/src/docs/endpoint.test.mjs`, wired into `website/package.json` (`test:scripts`) and `website/src/components/PageTitle.astro`.
- `docs/spec/08-auth.md`, `docs/mvp-decisions.md` (`D200`), and `CHANGELOG.md`.

**Out of scope:**
- Central ingest proxy (`ingest.cetra.sh`) — rejected in favor of direct cell endpoints.
- Replacing `<CETRA_URL>` in prose paragraphs or inline `` `<CETRA_URL>` `` (prose explains what `<CETRA_URL>` means, e.g. `Replace <CETRA_URL> with…`; only code blocks and fenced code blocks in copied Markdown are substituted).
- Substituting `<CETRA_URL>` on blog posts (`src/content/blog/`) or generated OpenAPI reference pages (except `/docs/reference/api/overview/`, which is an `.mdx` docs page and gets the selector automatically).
- Clearing `cetra_cell` on logout (explicitly kept per user decision).
- Changes to `cetra-control` (`app.cetra.sh`).

## Decisions this plan relies on

| ID | Summary |
|---|---|
| D199 | `ServerConfig::cloud_cell()` derives `Option<&str>` (`[a-z0-9]{1,63}`) when `entitlements.control_plane = true` and `public_url` has origin `https://<cell>.cetra.sh`. |
| D-AO-12 | `PageTitle.astro` renders `Copy page` and `View as Markdown` actions on non-generated `/docs/` pages using the Markdown built by `scripts/md-pages.mjs`. |
| D200 (added in Phase 3) | Cloud cells set a non-`HttpOnly`, non-secret cross-subdomain hint cookie `cetra_cell=<cell>; Domain=.cetra.sh; Path=/; SameSite=Lax; Secure; Max-Age=2592000` alongside `cetra_session` (kept on logout); `cetra.sh/docs` reads it to pre-select a docs endpoint switcher on pages with `<CETRA_URL>` code blocks, keeping `<CETRA_URL>` literal for anonymous visitors with no saved preference. |

**Confirmed user answers:**
1. Separate stacked PR branched from `feat/cell-encoded-api-keys`.
2. Compact `<select>` in `PageTitle.astro` next to `Copy page` / `View as Markdown`, rendered only on docs pages containing `<CETRA_URL>` in a fenced code block.
3. Keep `<CETRA_URL>` literal when neither `localStorage` preference nor `cetra_cell` cookie is present.
4. Keep `cetra_cell` on logout (do not expire it), and substitute `<CETRA_URL>` in `"Copy page"` Markdown (fenced code blocks only) when an endpoint is active.

## Versions

No new dependencies are added.

## Dependency graph

```
Phase 1 (crates/server)  ─┐
                          ├─► Phase 3 (docs/spec, docs/mvp-decisions.md, CHANGELOG.md)
Phase 2 (website/)       ─┘
```

- Phase 1 and Phase 2 have disjoint **Edit** lists and can run sequentially or in parallel.
- Phase 3 documents the shipped contracts and runs after Phases 1 and 2 (or updates `docs/` + `CHANGELOG.md` cleanly at the end).

| Phase | Files edited |
|---|---|
| Phase 1 | `crates/server/src/auth/session.rs`, `crates/server/src/auth/principal.rs`, `crates/server/src/routes/auth.rs`, `crates/server/src/routes/oauth.rs`, `crates/server/src/ee/org_sso/saml.rs` |
| Phase 2 | `website/src/docs/endpoint.mjs`, `website/src/docs/endpoint.test.mjs`, `website/src/components/PageTitle.astro`, `website/package.json` |
| Phase 3 | `docs/spec/08-auth.md`, `docs/mvp-decisions.md`, `CHANGELOG.md` |

---

## Phase 1: Server `cetra_cell` hint cookie on Cloud cells

**Goal:** Emit the non-`HttpOnly` cross-subdomain `cetra_cell=<cell>` hint cookie on Cloud cells whenever a web session is started, refreshed, or validated without a matching `cetra_cell` cookie, while leaving self-hosted instances and logout behavior unchanged.

**Edit:**
- `crates/server/src/auth/session.rs`
- `crates/server/src/auth/principal.rs`
- `crates/server/src/routes/auth.rs`
- `crates/server/src/routes/oauth.rs`
- `crates/server/src/ee/org_sso/saml.rs`

### Contracts

In `crates/server/src/auth/session.rs`:

```rust
/// Non-secret, non-`HttpOnly` cross-subdomain hint cookie (`cetra_cell`) set on Cloud cells so
/// `cetra.sh/docs` can pre-fill `<CETRA_URL>` snippets (D200).
pub(crate) const CELL_HINT_COOKIE: &str = cetra_core::cetra_name!("_cell");

/// Builds `Set-Cookie` for [`CELL_HINT_COOKIE`] on a Cloud cell, or `None` outside Cloud.
///
/// Emits `cetra_cell=<cell>; Domain=.cetra.sh; Path=/; SameSite=Lax; Secure; Max-Age=2592000`.
/// Intentionally omits `HttpOnly` so client-side code on `cetra.sh/docs` can read it.
pub(crate) fn cell_hint_cookie(state: &AppState) -> Option<HeaderValue> {
    let cell = state.config.cloud_cell()?;
    let text = format!(
        "{CELL_HINT_COOKIE}={cell}; Domain=.{}; Path=/; SameSite=Lax; Secure; Max-Age={}",
        super::secret::CLOUD_DOMAIN,
        LIFETIME.as_secs()
    );
    Some(header_value(&text))
}

/// Appends `session` (always first) and, on a Cloud cell, [`cell_hint_cookie`] to `headers`.
pub(crate) fn append_session_cookies(
    headers: &mut HeaderMap,
    state: &AppState,
    session: HeaderValue,
) {
    headers.append(header::SET_COOKIE, session);
    if let Some(cell) = cell_hint_cookie(state) {
        headers.append(header::SET_COOKIE, cell);
    }
}

/// Whether `headers` already carries a `cetra_cell` cookie equal to `expected_cell`.
pub(crate) fn has_cell_hint(headers: &HeaderMap, expected_cell: &str) -> bool {
    cookie_values(headers, CELL_HINT_COOKIE)
        .into_iter()
        .any(|value| value == expected_cell)
}

/// Whether `headers` already carries a `Set-Cookie` header for [`CELL_HINT_COOKIE`].
pub(crate) fn sets_cell_hint(headers: &HeaderMap) -> bool {
    let prefix = format!("{CELL_HINT_COOKIE}=");
    headers
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .any(|value| value.starts_with(&prefix))
}
```

### Steps

1. In `crates/server/src/auth/session.rs`:
   - Extract `cookie_values(headers: &HeaderMap, name: &str) -> Vec<String>` from the existing `session_values(headers)` helper so `session_values(headers)` calls `cookie_values(headers, SESSION_COOKIE)` and `has_cell_hint(headers, expected_cell)` reuses `cookie_values(headers, CELL_HINT_COOKIE)` (no duplicated `Cookie::parse_encoded` loop).
   - Add `CELL_HINT_COOKIE`, `cell_hint_cookie`, `append_session_cookies`, `has_cell_hint`, and `sets_cell_hint` matching the exact contract above.
   - Keep `start_session(...) -> Result<HeaderValue, ApiError>` and `clear_cookie(state) -> HeaderValue` signatures and behavior unchanged (`clear_cookie` clears only `cetra_session`, never `cetra_cell`).
2. In `crates/server/src/auth/principal.rs`:
   - Extend the existing import `use crate::auth::session::resolve_cookie_header;` to `use crate::auth::session::{cell_hint_cookie, has_cell_hint, resolve_cookie_header, sets_cell_hint};`.
   - In `authenticate(...)`, before `request.extensions_mut().insert(principal);`, compute:
     ```rust
     let needs_cell_hint = principal.is_some()
         && state
             .config
             .cloud_cell()
             .is_some_and(|cell| refresh.is_some() || !has_cell_hint(request.headers(), cell));
     ```
   - After `let mut response = next.run(request).await;`, append `refresh` if `Some`, and if `needs_cell_hint && !sets_cell_hint(response.headers())`, append `cell_hint_cookie(&state)` (`if let Some(cell) = cell_hint_cookie(&state) { response.headers_mut().append(axum::http::header::SET_COOKIE, cell); }`). Checking `!sets_cell_hint(response.headers())` prevents a duplicate `Set-Cookie: cetra_cell=...` when an already-signed-in user missing `cetra_cell` hits a sign-in route (`login`, `oauth::callback`, `saml::acs`).
   - Do not emit `cetra_cell` on bearer-authenticated requests or unauthenticated requests (`principal.is_none()`).
3. In `crates/server/src/routes/auth.rs`:
   - Import `append_session_cookies` from `crate::auth::session`.
   - In `setup(...)`, replace `http.headers_mut().insert(axum::http::header::SET_COOKIE, cookie);` with `append_session_cookies(http.headers_mut(), &state, cookie);`.
   - Update `json_cookie` to take `state: &AppState` as an additional parameter:
     ```rust
     fn json_cookie(
         state: &AppState,
         status: StatusCode,
         body: &impl serde::Serialize,
         cookie: axum::http::HeaderValue,
     ) -> Response {
         let mut response = (status, error::Json(body)).into_response();
         append_session_cookies(response.headers_mut(), state, cookie);
         response
     }
     ```
   - Update the three `json_cookie` call sites in `routes/auth.rs` (`login`, invited `signup`, regular `signup`) to pass `&state`.
   - Leave `logout` untouched (`clear_cookie(&state)` clears only `cetra_session`, keeping `cetra_cell`).
4. In `crates/server/src/routes/oauth.rs`:
   - Import `cell_hint_cookie` from `crate::auth::session`.
   - In `callback(...)` on `Ok(logged_in)`, build `let mut cookies = vec![clear, session]; if let Some(cell) = cell_hint_cookie(&state) { cookies.push(cell); } redirect(&logged_in.redirect, cookies)`.
5. In `crates/server/src/ee/org_sso/saml.rs`:
   - Import `cell_hint_cookie` from `crate::auth::session`.
   - In `acs(...)` after `start_session`, build `let mut cookies = vec![clear(SAML_COOKIE), clear(SAML_RESTART_COOKIE), session]; if let Some(cell) = cell_hint_cookie(&state) { cookies.push(cell); } redirect(&logged_in.redirect, cookies)`.

### Tests

Add unit and route tests covering every path:
- In `crates/server/src/auth/session.rs`:
  - `cell_hint_cookie_emits_cross_subdomain_cookie_only_on_cloud_cells`:
    - `control_plane = true` + `public_url = "https://eu1.cetra.sh"` -> `Some("cetra_cell=eu1; Domain=.cetra.sh; Path=/; SameSite=Lax; Secure; Max-Age=2592000")` (explicitly assert `!text.contains("HttpOnly")`).
    - `control_plane = true` + `public_url = "https://us1.cetra.sh"` -> `Some("cetra_cell=us1; ...")`.
    - `control_plane = false` + `public_url = "https://eu1.cetra.sh"` -> `None`.
    - `control_plane = true` + `public_url = "https://custom.example"` -> `None`.
    - Default `TestApp` (`http://localhost:8080`) -> `None`.
  - `has_cell_hint_matches_exact_cell_value`:
    - Matches `cetra_cell=eu1` (including alongside `cetra_session=...` or multiple `Cookie` headers).
    - Returns `false` when absent, for a different cell (`cetra_cell=us1`), or for partial prefix (`cetra_cell=eu10`).
- In `crates/server/src/routes/auth.rs`:
  - `cloud_login_sets_cell_hint_cookie_and_logout_keeps_it`:
    - On a Cloud cell `TestApp` (`control_plane = true`, `public_url = "https://eu1.cetra.sh"`):
      - `POST /api/auth/login` sets both `cetra_session=...` (first) and `cetra_cell=eu1; Domain=.cetra.sh; Path=/; SameSite=Lax; Secure; Max-Age=2592000`.
      - `GET /api/auth/me` (assert `StatusCode::OK`) with only `Cookie: cetra_session=<tok>` (no `cetra_cell`) backfills `Set-Cookie: cetra_cell=eu1; ...`.
      - `GET /api/auth/me` (assert `StatusCode::OK`) with `Cookie: cetra_session=<tok>; cetra_cell=eu1` does **not** emit a redundant `Set-Cookie: cetra_cell=...` (when not yet due for sliding refresh).
      - `GET /api/auth/me` (assert `StatusCode::OK`) with `Cookie: cetra_session=<tok>; cetra_cell=us1` (stale cell) overwrites with `Set-Cookie: cetra_cell=eu1; ...`.
      - After advancing the clock past `REFRESH_AFTER`, `GET /api/auth/me` (assert `StatusCode::OK`) with `Cookie: cetra_session=<tok>; cetra_cell=eu1` refreshes both `cetra_session` and `cetra_cell=eu1`.
      - `POST /api/auth/logout` with `Origin: https://eu1.cetra.sh` and `Cookie: cetra_session=<tok>; cetra_cell=eu1` clears only `cetra_session` (`Max-Age=0`) and does **not** clear `cetra_cell` (no `cetra_cell=` with `Max-Age=0`).
  - `cloud_setup_and_signup_set_cell_hint_cookie`:
    - On a Cloud cell `TestApp` (`control_plane = true`, `public_url = "https://eu1.cetra.sh"`, open signup enabled for the signup case):
      - `POST /api/auth/setup` emits both `cetra_session=...` and `cetra_cell=eu1; ...`.
      - `POST /api/auth/signup` emits both `cetra_session=...` and `cetra_cell=eu1; ...`.
      - Re-logging in (`POST /api/auth/login`) while already sending `Cookie: cetra_session=<tok>` without `cetra_cell` emits exactly one `Set-Cookie: cetra_cell=eu1; ...` (no duplicate from `authenticate`).
  - `cloud_bearer_and_unauthenticated_requests_omit_cell_hint_cookie`:
    - On a Cloud cell `TestApp` (`control_plane = true`, `public_url = "https://eu1.cetra.sh"`):
      - Unauthenticated `GET /api/auth/config` (`StatusCode::OK`) and `GET /api/auth/me` (`StatusCode::UNAUTHORIZED`) emit no `Set-Cookie: cetra_cell=...`.
      - Bearer PAT `GET /api/auth/me` (`StatusCode::OK`) — both standalone and with `Cookie: cetra_session=<tok>` also sent (D140 bearer-wins) — emits no `Set-Cookie: cetra_cell=...`.
  - `self_hosted_login_never_sets_cell_hint_cookie`:
    - Default `TestApp` `POST /api/auth/login` sets only `cetra_session` (1 `Set-Cookie` header, none starting with `cetra_cell=`).
- In `crates/server/src/routes/oauth.rs`:
  - `cloud_oauth_callback_sets_cell_hint_cookie`:
    - Cloud cell `TestApp` (`control_plane = true`, `public_url = "https://us1.cetra.sh"`), complete OAuth callback, assert `Set-Cookie` headers include `cetra_session=...` and `cetra_cell=us1; Domain=.cetra.sh; Path=/; SameSite=Lax; Secure; Max-Age=2592000`.
- In `crates/server/src/ee/org_sso/saml.rs`:
  - `cloud_saml_acs_sets_cell_hint_cookie`:
    - Cloud cell `TestApp` (`control_plane = true`, `public_url = "https://eu1.cetra.sh"`), complete SAML ACS sign-in, assert `Set-Cookie` headers include `cetra_session=...` and `cetra_cell=eu1; Domain=.cetra.sh; Path=/; SameSite=Lax; Secure; Max-Age=2592000`.

### Done when

- `nice -n 10 cargo clippy -p cetra-server --all-targets -j 4 -- -D warnings`
- `nice -n 10 cargo nextest run -p cetra-server --build-jobs 4 --test-threads 4 -E 'test(/session::|principal::|routes::auth::|routes::oauth::|ee::org_sso::saml::/)'`
- `cargo fmt --check`

**Commit:** `server: emit cross-subdomain cetra_cell hint cookie on cloud cells`

---

## Phase 2: Docs endpoint selector and `<CETRA_URL>` substitution

**Goal:** Show a compact endpoint `<select>` in `PageTitle.astro` on docs pages containing `<CETRA_URL>` in a fenced code block, pre-selected from `localStorage` or the `cetra_cell` cookie (keeping `<CETRA_URL>` literal otherwise), and substitute `<CETRA_URL>` in rendered code blocks, Expressive Code copy buttons, and `"Copy page"` Markdown.

**Edit:**
- `website/src/docs/endpoint.mjs` (new)
- `website/src/docs/endpoint.test.mjs` (new)
- `website/src/components/PageTitle.astro`
- `website/package.json`

### Contracts

In `website/src/docs/endpoint.mjs` (pure ESM with JSDoc types, zero runtime dependencies):

```js
export const PLACEHOLDER = "<CETRA_URL>";
export const COOKIE_NAME = "cetra_cell";
export const STORAGE_KEY = "cetra_docs_endpoint";
export const CLOUD_DOMAIN = "cetra.sh";
export const SELF_HOSTED_URL = "http://localhost:8080";

/**
 * Built-in options for the docs endpoint selector.
 * Empty `value` means keep `<CETRA_URL>` literal.
 */
export const PRESETS = [
  { value: "", label: "Endpoint: <CETRA_URL>" },
  { value: "https://eu1.cetra.sh", label: "Cloud EU (eu1.cetra.sh)" },
  { value: "https://us1.cetra.sh", label: "Cloud US (us1.cetra.sh)" },
  { value: SELF_HOSTED_URL, label: "Self-hosted (localhost:8080)" },
];

/** @param {unknown} value @returns {boolean} */
export function isValidCell(value) { ... }

/** @param {string} cell @returns {string | null} */
export function cellUrl(cell) { ... }

/**
 * Whether `value` is safe to substitute for `<CETRA_URL>`:
 * `""`, `SELF_HOSTED_URL`, or `https://<valid-cell>.cetra.sh`.
 * @param {unknown} value
 * @returns {boolean}
 */
export function isAllowedEndpoint(value) { ... }

/**
 * Extracts a valid cell label from a `document.cookie` string, or `null`.
 * Handles multiple cookies, whitespace around `;`, URL-decoding, and ignores invalid labels.
 * @param {string} cookieHeader
 * @returns {string | null}
 */
export function parseCellCookie(cookieHeader) { ... }

/**
 * Resolves the active endpoint URL (or `""` for literal `<CETRA_URL>`).
 * Precedence:
 * 1. Valid `storedValue` (including `""` when the user explicitly chose placeholder).
 * 2. `cetra_cell` cookie -> `https://<cell>.cetra.sh`.
 * 3. `""` (literal `<CETRA_URL>`).
 * @param {{ cookieHeader: string, storedValue: string | null }} input
 * @returns {string}
 */
export function resolveEndpoint(input) { ... }

/**
 * Returns the option list to render for the selector, inserting a dynamic
 * `Cloud (<cell>.cetra.sh)` option before Self-hosted for each distinct valid
 * Cloud cell URL in `[activeEndpoint, detectedEndpoint]` not already in `PRESETS`
 * (e.g. `https://eu2.cetra.sh`), so a user on a non-preset cell can switch away
 * to Self-hosted or `<CETRA_URL>` and still switch back on later page loads.
 * @param {string} activeEndpoint
 * @param {string} [detectedEndpoint=""]
 * @returns {Array<{ value: string, label: string }>}
 */
export function optionsForEndpoint(activeEndpoint, detectedEndpoint = "") { ... }

/**
 * Whether Markdown source contains `<CETRA_URL>` inside a CommonMark fenced code block.
 * Supports backtick (```) and tilde (~~~) fences indented up to 3 spaces, with closing
 * fence matching character and length >= opening fence.
 * @param {string} markdown
 * @returns {boolean}
 */
export function hasPlaceholderInCodeFence(markdown) { ... }

/**
 * Replaces `<CETRA_URL>` inside CommonMark fenced code blocks with `endpoint`,
 * leaving prose lines (such as "Replace `<CETRA_URL>` with…") untouched.
 * When `endpoint` is `""` or disallowed, returns `markdown` unchanged.
 * @param {string} markdown
 * @param {string} endpoint
 * @returns {string}
 */
export function replacePlaceholderInMarkdown(markdown, endpoint) { ... }

/**
 * Normalizes any `<CETRA_URL>` split across multiple sibling `Text` nodes inside a single
 * code line into one `Text` node, then returns mutable `{ node, template }` entries for
 * every `Text` node containing `<CETRA_URL>`.
 *
 * Works with any array of `{ nodeValue: string | null }` text-node objects so it can be
 * unit-tested in plain Node without a DOM.
 * @param {Array<{ nodeValue: string | null }>} textNodes
 * @returns {Array<{ node: { nodeValue: string | null }, template: string }>}
 */
export function collectLineTargets(textNodes) { ... }

/**
 * Applies `endpoint` (or restores `PLACEHOLDER` when `endpoint === ""`) to collected
 * text-node targets and copy-button targets (`{ dataset: Record<string, string | undefined>, template: string }`).
 * Preserves Expressive Code's `\u007f` newline encoding in `dataset.code`.
 * @param {{
 *   textTargets: Array<{ node: { nodeValue: string | null }, template: string }>,
 *   copyTargets: Array<{ dataset: Record<string, string | undefined>, template: string }>,
 * }} targets
 * @param {string} endpoint
 */
export function applyEndpoint(targets, endpoint) { ... }
```

### Steps

1. Create `website/src/docs/endpoint.mjs` implementing all exported constants and functions above:
   - `CELL_RE = /^[a-z0-9]{1,63}$/` (matches Rust `is_valid_cell`).
   - `parseCellCookie(cookieHeader)`: splits on `;`, finds `COOKIE_NAME` (`cetra_cell`), decodes via `decodeURIComponent` inside `try/catch`, returns the value only if `isValidCell(value)` is `true` (if multiple `cetra_cell` cookies exist, returns the first valid one).
   - `isAllowedEndpoint(value)`: returns `true` iff `typeof value === "string"` and (`value === ""` || `value === SELF_HOSTED_URL` || (`value.startsWith("https://")` && `value.endsWith("." + CLOUD_DOMAIN)` && `isValidCell(value.slice("https://".length, -("." + CLOUD_DOMAIN).length))`)).
   - `optionsForEndpoint(activeEndpoint, detectedEndpoint = "")`: collects any distinct valid Cloud cell URLs from `[activeEndpoint, detectedEndpoint]` that are not already in `PRESETS`, formats each as `{ value: url, label: \`Cloud (${cell}.${CLOUD_DOMAIN})\` }`, and inserts them immediately before the `Self-hosted` preset (returns `[...PRESETS]` when none need inserting).
   - CommonMark fence scanner (shared helper `scanMarkdownFences(markdown, onFenceLine)` used by both `hasPlaceholderInCodeFence` and `replacePlaceholderInMarkdown` — no duplication):
     - Split on `"\n"` and strip a trailing `"\r"` only for fence detection so original `\r\n` vs `\n` line endings are preserved verbatim on rejoin.
     - Opening fence: `/^ {0,3}(`{3,}|~{3,})/` (for backtick fences, info string after the backticks cannot contain `` ` ``).
     - Closing fence: `/^ {0,3}(`{N,}|~{N,})[ \t]*$/` with the same fence character and length `>=` opening fence length.
   - `collectLineTargets(textNodes)`:
     - Builds offset table `[{ node, start: nodeStart, end: nodeEnd }]` over `textNodes` (`text = textNodes.map(n => n.nodeValue ?? "").join("")`).
     - If `!text.includes(PLACEHOLDER)`, returns `[]`.
     - Finds all non-overlapping `[start, end)` indices of `PLACEHOLDER` in `text`.
     - Processes matches **right-to-left** so earlier character offsets remain valid:
       - Locate `firstIdx` as the entry where `nodeStart <= start && start < nodeEnd` (`firstOff = start - nodeStart`) and `lastIdx` as the entry where `nodeStart < end && end <= nodeEnd` (`lastOff = end - nodeStart`). Using strict inequalities on the matching side guarantees empty `{ nodeValue: "" }` nodes are skipped and exact node-boundary `end` stays on the owning node rather than advancing to `(nextIdx, 0)`.
       - If `firstIdx !== lastIdx` (placeholder was split across multiple Shiki spans, e.g. `["<", "CETRA_URL", ">"]` or `["endpoint=", "<", "CETRA_URL", ">/v1"]`):
         - Choose a target node index to hold `PLACEHOLDER`: if a middle node (`firstIdx < k < lastIdx`) has non-empty text (like `"CETRA_URL"` in bash/YAML), keep `PLACEHOLDER` in that middle node (so it inherits the identifier/value token color instead of the `<` punctuation color), setting `firstNode` to its prefix before `firstOff`, other middle nodes to `""`, and `lastNode` to its suffix after `lastOff`; otherwise (only 2 non-empty boundary nodes), append `PLACEHOLDER` onto `firstNode`'s prefix (`prefix + PLACEHOLDER`), clear any empty middle nodes, and set `lastNode` to its suffix after `lastOff`.
     - After normalizing all split matches, returns every `{ node, template: node.nodeValue }` for nodes whose `nodeValue` includes `PLACEHOLDER`.
   - `applyEndpoint(targets, endpoint)`:
     - Validates `const replacement = endpoint && isAllowedEndpoint(endpoint) ? endpoint : PLACEHOLDER;`.
     - Updates every `textTarget.node.nodeValue = textTarget.template.replaceAll(PLACEHOLDER, replacement)`.
     - Updates every `copyTarget.dataset.code = copyTarget.template.replaceAll(PLACEHOLDER, replacement)`.
2. Update `website/package.json`:
   - Change `"test:scripts"` from `"node --test scripts/ src/marketing/"` to `"node --test scripts/ src/marketing/ src/docs/"`.
3. Update `website/src/components/PageTitle.astro`:
   - Import `{ hasPlaceholderInCodeFence, PRESETS }` from `../docs/endpoint.mjs` in the frontmatter.
   - Read `const body = Astro.locals.starlightRoute.entry.body;` and compute:
     `const hasEndpointPlaceholder = !generated && path.startsWith("/docs/") && typeof body === "string" && hasPlaceholderInCodeFence(body);`
   - Inside `.page-actions` (before `Copy page` and `View as Markdown`), when `hasEndpointPlaceholder` is `true`, render:
     ```astro
     {hasEndpointPlaceholder && (
       <select
         class="page-action endpoint-select"
         data-endpoint-select
         aria-label="cetra endpoint"
       >
         {PRESETS.map((preset) => (
           <option value={preset.value}>{preset.label}</option>
         ))}
       </select>
     )}
     ```
   - In the client `<script>` block of `PageTitle.astro` (note `website/tsconfig.json` extends `astro/tsconfigs/strict`, so every DOM query and mutable ref must be strictly typed):
     - Import `{ applyEndpoint, cellUrl, collectLineTargets, optionsForEndpoint, parseCellCookie, PLACEHOLDER, replacePlaceholderInMarkdown, resolveEndpoint, STORAGE_KEY }` from `../docs/endpoint.mjs`.
     - Write `safeGetStorage(key: string): string | null` and `safeSetStorage(key: string, value: string): void` wrapping `localStorage.getItem`/`setItem` in `try/catch` for private-browsing/blocked storage safety.
     - Compute `const detectedEndpoint = (): string => { const cell = parseCellCookie(document.cookie); return cell ? (cellUrl(cell) ?? "") : ""; };` and `let activeEndpoint = resolveEndpoint({ cookieHeader: document.cookie, storedValue: safeGetStorage(STORAGE_KEY) });` in module scope (shared with the `Copy page` click handler).
     - Write `collectDomTargets()` returning `{ textTargets, copyTargets }`:
       - For each `pre` in `document.querySelectorAll(".sl-markdown-content pre")`, scan `pre.querySelectorAll(".ec-line")` (or `[pre]` if no `.ec-line` children); for each line whose `line.textContent?.includes(PLACEHOLDER)`, walk its `Text` nodes via `document.createTreeWalker(line, NodeFilter.SHOW_TEXT)` into `const nodes: Node[] = []` and push `...collectLineTargets(nodes)`.
       - For each `button` in `document.querySelectorAll<HTMLButtonElement>(".sl-markdown-content .expressive-code .copy button[data-code]")`, read `const code = button.dataset.code; if (code?.includes(PLACEHOLDER))` and push `{ dataset: button.dataset, template: code }`.
     - Keep lazy cache `let targets: ReturnType<typeof collectDomTargets> | null = null;` and `const ensureTargets = () => { if (!targets) targets = collectDomTargets(); return targets; };` so anonymous visitors with `activeEndpoint === ""` pay zero DOM mutations on load.
     - Write `syncSelectOptions(select: HTMLSelectElement, options: Array<{ value: string; label: string }>): void` that replaces `select.options` only when the list of option values differs from `options` (e.g. a non-preset cell like `eu2` is present).
     - Query `const select = document.querySelector<HTMLSelectElement>("[data-endpoint-select]");`. When `select` is non-null:
       - Define `applySelectState(endpoint: string, mutateDom: boolean): void` that calls `syncSelectOptions(select, optionsForEndpoint(endpoint, detectedEndpoint()))`, sets `select.value = endpoint`, sets `select.dataset.endpointActive = endpoint ? "true" : "false"`, and when `mutateDom` is `true`, calls `applyEndpoint(ensureTargets(), endpoint)`.
       - On initial load, call `applySelectState(activeEndpoint, activeEndpoint !== "")`.
       - Listen to `select.addEventListener("change", () => { activeEndpoint = select.value; safeSetStorage(STORAGE_KEY, activeEndpoint); applySelectState(activeEndpoint, true); });`.
       - Listen to `window.addEventListener("storage", (event) => { if (event.key !== STORAGE_KEY && event.key !== null) return; activeEndpoint = resolveEndpoint({ cookieHeader: document.cookie, storedValue: event.key === null ? null : event.newValue }); applySelectState(activeEndpoint, true); });` so changing or clearing `localStorage` in another open docs tab updates options, selection, and code blocks immediately.
     - In the existing `Copy page` button handler:
       - After `const markdown = await response.text();`, compute `const text = activeEndpoint ? replacePlaceholderInMarkdown(markdown, activeEndpoint) : markdown;` and write `text` to `navigator.clipboard.writeText(text)`.
   - Update `<style>` in `PageTitle.astro`:
     - Add `flex-wrap: wrap; align-items: center;` to `.page-actions` so the three controls wrap cleanly on mobile.
     - Style `.endpoint-select` to match `.page-action` visually, with `font-family: inherit; line-height: 1.4;` and a subtle highlight when `[data-endpoint-active="true"]` (`border-color: var(--sl-color-accent); color: var(--sl-color-white);`).
4. Create `website/src/docs/endpoint.test.mjs` using `node:test` and `node:assert/strict`.

### Tests

In `website/src/docs/endpoint.test.mjs`:
- `isValidCell` & `cellUrl`: accepts `eu1`, `us1`, `a`, 63-char `[a-z0-9]`; rejects `""`, uppercase `EU1`, hyphen `eu-1`, dot `eu.1`, slash `eu1/x`, 64-char label.
- `isAllowedEndpoint`: accepts `""`, `http://localhost:8080`, `https://eu1.cetra.sh`, `https://eu2.cetra.sh`; rejects `http://eu1.cetra.sh`, `https://evil.example`, `https://eu1.cetra.sh:8443`, `https://a.b.cetra.sh`, `javascript:alert(1)`.
- `parseCellCookie`:
  - parses `cetra_cell=eu1` alone and alongside other cookies (`a=1; cetra_cell=us1; b=2`);
  - URL-decodes percent-encoded valid values (`cetra_cell=eu%31` -> `"eu1"`) and handles malformed percent-encoding without throwing (`cetra_cell=%E0%A4%A` -> `null`);
  - returns `null` when absent, empty, or invalid (`cetra_cell=EU-1`, `cetra_cell=https://evil.com`);
  - skips an invalid first `cetra_cell` and returns a later valid `cetra_cell` if repeated.
- `resolveEndpoint`:
  - no storage, no cookie -> `""`;
  - no storage, valid cookie `cetra_cell=eu1` -> `"https://eu1.cetra.sh"`;
  - no storage, custom cell cookie `cetra_cell=ap1` -> `"https://ap1.cetra.sh"`;
  - stored `"http://localhost:8080"` overrides cookie `cetra_cell=eu1`;
  - stored `""` (explicit placeholder choice) overrides cookie `cetra_cell=eu1`;
  - invalid stored value (e.g. `"https://evil.example"`) is ignored and falls back to cookie (or `""`).
- `optionsForEndpoint`:
  - returns built-in 4 presets unchanged for `""`, `https://eu1.cetra.sh`, `https://us1.cetra.sh`, `http://localhost:8080`;
  - inserts `{ value: "https://eu2.cetra.sh", label: "Cloud (eu2.cetra.sh)" }` before `Self-hosted` when `activeEndpoint` is `"https://eu2.cetra.sh"`;
  - keeps `{ value: "https://eu2.cetra.sh", label: "Cloud (eu2.cetra.sh)" }` in the list when `activeEndpoint === SELF_HOSTED_URL` and `detectedEndpoint === "https://eu2.cetra.sh"` (so a user on `eu2` can switch back after picking Self-hosted).
- `hasPlaceholderInCodeFence` & `replacePlaceholderInMarkdown`:
  - detects `<CETRA_URL>` inside ```` ```bash ```` and `~~~yaml` fences (including indented fences inside `<TabItem>` up to 3 spaces);
  - ignores `<CETRA_URL>` that appears only in prose (including inline backticks `` `<CETRA_URL>` ``);
  - `replacePlaceholderInMarkdown` replaces `<CETRA_URL>` inside fenced code blocks (preserving `/v1/traces` suffixes and multiple occurrences per line) while leaving prose lines like ``Replace `<CETRA_URL>` with your cetra URL`` untouched;
  - `replacePlaceholderInMarkdown` leaves markdown untouched when `endpoint === ""` or disallowed;
  - handles CRLF line endings cleanly.
- `collectLineTargets` & `applyEndpoint`:
  - single text node (`'export OTEL_EXPORTER_OTLP_ENDPOINT="<CETRA_URL>"'`): switches `""` -> `eu1` -> `us1` -> `localhost` -> `""` cleanly and reversibly;
  - Shiki-split 3-node token (`["export FOO=", "<", "CETRA_URL", ">"]`) and with an interleaved empty text node (`["<", "", "CETRA_URL", ">"]`): collapses placeholder cleanly into the `"CETRA_URL"` middle node, substitutes `https://eu1.cetra.sh`, then restores `<CETRA_URL>` accurately when switched back to `""`;
  - Shiki-split 2-node token (`["<CETRA_", "URL>/v1/traces"]`): merges and substitutes reversibly while preserving `"/v1/traces"`;
  - two `<CETRA_URL>` placeholders on the same line (including split across nodes): both replaced and restored accurately;
  - Expressive Code copy button `dataset.code` containing `\u007f` newline delimiters: substitutes `<CETRA_URL>` while preserving every `\u007f` character intact, and restores `<CETRA_URL>` when switched back to `""`.

### Done when

- `pnpm --dir website exec biome check src/docs/ src/components/PageTitle.astro package.json`
- `pnpm --dir website test:scripts`
- `pnpm --dir website gen:openapi && pnpm --dir website gen:changelog && pnpm --dir website exec astro check`
- `pnpm --dir website check:content`
- `pnpm --dir website exec astro build` (verifies SSR rendering of `PageTitle.astro` across docs and generated API pages, plus `starlight-links-validator`)

**Commit:** `website: add docs endpoint selector powered by cetra_cell cookie`

---

## Phase 3: Spec, decision log, and changelog

**Goal:** Document `cetra_cell` in `docs/spec/08-auth.md`, record `D200` in `docs/mvp-decisions.md`, and add the user-visible entry to `CHANGELOG.md`.

**Edit:**
- `docs/spec/08-auth.md`
- `docs/mvp-decisions.md`
- `CHANGELOG.md`

### Steps

1. In `docs/spec/08-auth.md` (§ Web sessions, right after the `cetra_session` bullet points):
   - Add one concise bullet documenting the Cloud cell hint cookie:
     - **Cloud cell hint cookie (D200):** when `entitlements.control_plane` is true and `public_url` has origin `https://<cell>.cetra.sh`, the server also sets `cetra_cell=<cell>` (`Domain=.cetra.sh`, `Path=/`, `SameSite=Lax`, `Secure`, `Max-Age=2592000`, **not** `HttpOnly`) alongside `cetra_session` on sign-in, session refresh, and authenticated session requests that lack a matching `cetra_cell` cookie. It carries no secret and is left in place on logout so `cetra.sh/docs` can pre-fill `<CETRA_URL>` snippets with the user's cell. Self-hosted instances never emit it.
2. In `docs/mvp-decisions.md` (Decision log table, right after `D199`):
   - Add row `D200` recording the Cloud cell hint cookie + docs endpoint selector decision, the exact precedence (`localStorage` override > `cetra_cell` cookie > literal `<CETRA_URL>`), code-block-only substitution (plus fenced code blocks in `"Copy page"` Markdown), keeping `cetra_cell` on logout, and why central ingest proxying (`ingest.cetra.sh`) was rejected (extra hop, regional data residency routing complexity, single point of failure).
3. In `CHANGELOG.md` (`## [Unreleased]` → `### Added`):
   - Add a bullet noting that Cloud cells emit the `cetra_cell` hint cookie and the docs site adds a synced endpoint selector on pages with `` `<CETRA_URL>` `` code blocks to pre-fill and copy the user's Cloud cell or self-hosted URL (`D200`). Wrap `` `<CETRA_URL>` `` in backticks and keep `cetra` lowercase so `website/scripts/check-terms.mjs` passes on the generated changelog page.

### Tests

- `pnpm --dir website gen:changelog && pnpm --dir website check:content` (verifies `CHANGELOG.md` converts cleanly and all docs content checks pass).

### Done when

- `git diff --check`
- `pnpm --dir website gen:changelog && pnpm --dir website check:content`

**Commit:** `docs: document cetra_cell hint cookie and docs endpoint selector (D200)`
