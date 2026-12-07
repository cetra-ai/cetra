# Cell-Encoded API Keys — Implementation Plan

Embed the Cloud cell label (`<cell>`) in Cloud-minted API keys and personal access tokens (`sk-cetra-<cell>-<32 base62>`, `pk-cetra-<cell>-<24 base62>`, `pat-cetra-<cell>-<32 base62>`) so SDKs, CLI commands, and browser feedback resolve `https://<cell>.cetra.sh` locally without `CETRA_BASE_URL` or server config changes in `cetra-control`. Self-hosted keys (`<tag>-cetra-<tail>`) and SCIM tokens (`scim-cetra-<32 base62>`) remain unchanged, explicit URL arguments and env vars always override key-derived resolution, and the implementation lands in six phases across server, Rust CLI, SDKs, `node-cli`, web UI, and documentation.

## Prerequisites

- Base commit: `origin/main` (`9139e43`, clean worktree `.claude/worktrees/cell-encoded-api-keys` on branch `feat/cell-encoded-api-keys`).
- All product and architecture decisions below are approved by the user (`D199` when recorded in Phase 6).
- **Local stability constraint:** Cap Rust parallelism (`nice -n 10 cargo ... -j 4`) locally with `-j 4` placed before `--` on `cargo clippy`; offload full `website` build / Playwright checks (`pnpm --dir website check`) to `ubuntu@macbook-m4-vm` when heavy locally.

## Read first

- [AGENTS.md](../../AGENTS.md) — rules on zero compatibility shims, error handling, privacy (no secrets in errors/logs), crate graph, and generated docs.
- [docs/plans/cell-encoded-api-keys.md](cell-encoded-api-keys.md) — original design note.
- [docs/spec/04-metadata-db.md](../spec/04-metadata-db.md) (§ Keys & credentials).
- [docs/spec/08-auth.md](../spec/08-auth.md) (§ Bootstrapping, § SCIM, § API keys, § Device authorization).
- [docs/spec/09-api.md](../spec/09-api.md) (§ CLI (`cetra` binary)).
- [docs/spec/10-sdk.md](../spec/10-sdk.md) (§ Names, § Configuration, § Python API, § TypeScript API).
- [docs/spec/11-ui.md](../spec/11-ui.md) (§ Traces empty state / first screen / snippets).

## What it is, and what it is not

**When this plan is done:**
- Any server with `entitlements.control_plane = true` and `public_url` matching `https://<cell>.cetra.sh` (single lowercase `[a-z0-9]{1,63}` subdomain label) automatically mints `sk-cetra-<cell>-<32 base62>`, `pk-cetra-<cell>-<24 base62>`, and `pat-cetra-<cell>-<32 base62>` across project API key creation, PAT creation, device authorization grants (`Login` and `Init`), and `/setup` bootstrap.
- SCIM tokens (`scim-cetra-<32 base62>`) never carry `<cell>`. Self-hosted keys keep `<tag>-cetra-<tail>`.
- `[init]` bootstrap (`CETRA_INIT_SECRET_KEY`, `CETRA_INIT_READ_KEY`) accepts both self-hosted and cell-encoded `sk-cetra-…` keys of `KeyKind::Secret`.
- `display_prefix` returns `<tag>-cetra-<cell>-<first 6 chars of tail>` for Cloud keys and `<tag>-cetra-<first 6 chars of tail>` for self-hosted keys.
- `cetra-sdk` (Python), `@cetra-ai/sdk` (TypeScript), and `@cetra-ai/sdk/browser` (`feedback({ baseUrl?, publicKey, ... })`) resolve `https://<cell>.cetra.sh` when explicit URL option and `CETRA_BASE_URL` are unset; short test keys (e.g. `sk-cetra-test-key`) never match the Cloud regex and keep the `http://localhost:8080` default.
- Rust `cetra` CLI (`login`, `agents setup`, `query`, `traces`, `projects`) and Node `@cetra-ai/cli` (`init`, `login`, `query`) accept cell-encoded keys/tokens, derive `https://<cell>.cetra.sh` when `--url` / `CETRA_URL` are unset (overriding `credentials.toml`), and `@cetra-ai/cli init` omits `CETRA_BASE_URL` from `.env` when the active key resolves to the server's `grantServer`.
- Web UI onboarding and API-key dialogs omit `CETRA_BASE_URL` lines and comments from Python, TypeScript, and Vercel AI SDK snippets when either the key carries `<cell>` or `origin` matches `https://<cell>.cetra.sh` (keeping `CETRA_BASE_URL` for self-hosted and `OTEL_EXPORTER_OTLP_*` for raw OTel).
- Specs, `docs/mvp-decisions.md` (`D199`, amending `D78`, `D140`, `D-F-16`, `D-H-12`, `D-CA-10`, `D-AO-7`, and `D-FR-4`), `docs/roadmap.md`, website docs, and `skills/cetra/` reflect cell-encoded keys and simplified single-env-var Cloud SDK setup.

**What is out of scope:**
- Central `https://ingest.cetra.sh` stateless OTLP edge proxy (explicitly deferred follow-up enabled later by this format).
- `cetra-control` repository changes or cell migration/redirect infrastructure (`entitlements.control_plane` + `public_url` avoids control-plane config changes).
- Changing `AuthConfig` / OpenAPI JSON schemas (`web/` detects Cloud cell cleanly from key or `origin`).
- Simplifying the 10 coding-agent setup pages (`website/src/content/docs/docs/integrations/{claude-code,codex,copilot,gemini-cli,goose,oh-my-pi,openclaw,opencode,pi,qwen-code}.mdx`) or `website/src/pages/coding-agents.astro` to drop the `cetra login` prerequisite step (optional follow-up; the existing `cetra login` + `cetra agents setup` flow continues to work unchanged).

## Decisions and approved user answers

| ID / Source | Decision / Summary |
|---|---|
| Approved Q1 | All three user/project key types carry `<cell>` on Cloud (`sk-cetra-<cell>-<32 base62>`, `pk-cetra-<cell>-<24 base62>`, `pat-cetra-<cell>-<32 base62>`). `scim-cetra-` stays unchanged. Self-hosted keys stay `<tag>-cetra-<tail>` (zero hyphens in base62 tail). |
| Approved Q2 + A1 | Server derives `<cell>` automatically when `config.entitlements.control_plane == true` and `config.public_url.origin()` is `https://<cell>.cetra.sh` (`[a-z0-9]+`, non-empty, length `1..=63`). No `cloud.managed` config section is added. |
| Approved Q3 | Drop `CETRA_BASE_URL` everywhere possible for Cloud keys across Python SDK, TypeScript & browser SDKs, Rust CLI, `node-cli`, web snippets, specs, website docs, and `skills/cetra/`. Explicit `base_url` / `baseUrl` / `CETRA_BASE_URL` / `--url` / `CETRA_URL` always overrides key-derived resolution. |
| Answer A2 | Web UI detects Cloud cell when EITHER the key carries `<cell>` OR `origin` matches `https://<cell>.cetra.sh`, leaving `AuthConfig` OpenAPI schema unchanged and `PLACEHOLDER_KEY` as `"sk-cetra-…"`. |
| Answer A3 | `node-cli init` omits `CETRA_BASE_URL` in `.env` when active `sk-cetra-<cell>-…` resolves to `grantServer` (removing any stale `CETRA_BASE_URL` on overwrite, keeping it for self-hosted/custom `--url`), updates `agentPrompt`, and `node-cli query` derives `https://<cell>.cetra.sh` from a cell-encoded `CETRA_TOKEN` when `--url` / `CETRA_URL` are unset. |
| Answer A4 | `FeedbackOptions.baseUrl` becomes optional (`baseUrl?: string`) in `@cetra-ai/sdk/browser` when `publicKey` carries `<cell>` (returning `{ ok: false }` cleanly when omitted on a self-hosted key); in `cetra agents setup` and `cetra query/traces/projects`, key/token `<cell>` overrides `credentials.toml` when `--url`/`CETRA_URL` are unset; `display_prefix` stays `<type>-cetra-<cell>-<first 6 of tail>`; `[init]` continues accepting any valid key of `KeyKind::Secret`. |

## Versions

No new crates or npm/PyPI dependencies are added.

## Dependency graph and file ownership

```text
  Phase 1 (crates/server) ──▶ Phase 2 (crates/cli + cli.md) ──┐
  Phase 3 (sdks/python + sdks/typescript) ──────────────────────┼──▶ Phase 6 (docs/, website/, skills/)
  Phase 4 (node-cli) ───────────────────────────────────────────┤
  Phase 5 (web/) ───────────────────────────────────────────────┘
```

- **Parallel wave 1:** Phase 1, Phase 3, Phase 4, Phase 5 (disjoint **Edit** lists).
- **Wave 2:** Phase 2 starts after Phase 1 lands (`crates/cli` calls `cetra_server::api::keys`).
- **Wave 3:** Phase 6 starts after Phases 1–5 are verified (`website/scripts` checks env vars and generated `skills/cetra/references/` against shipped code).

| Phase | Owned files (exact **Edit** list) |
|---|---|
| 1 | `crates/server/src/admin.rs`, `crates/server/src/auth/mod.rs`, `crates/server/src/auth/secret.rs`, `crates/server/src/config.rs`, `crates/server/src/api/keys.rs`, `crates/server/src/routes/api_keys.rs`, `crates/server/src/routes/tokens.rs`, `crates/server/src/routes/device.rs`, `crates/server/src/ee/scim/settings.rs`, `crates/server/src/bootstrap.rs`, `crates/server/src/test_support/mod.rs` |
| 2 | `crates/cli/src/client.rs`, `crates/cli/src/login.rs`, `crates/cli/src/agents/mod.rs`, `crates/cli/src/agents/setup.rs`, `website/src/content/docs/docs/reference/cli.md` |
| 3 | `sdks/python/src/cetra/_config.py`, `sdks/python/src/cetra/_client.py`, `sdks/python/tests/test_config.py`, `sdks/python/README.md`, `sdks/typescript/src/web.ts`, `sdks/typescript/src/config.ts`, `sdks/typescript/src/browser.ts`, `sdks/typescript/src/config.test.ts`, `sdks/typescript/src/browser.test.ts`, `sdks/typescript/README.md` |
| 4 | `node-cli/src/device.ts`, `node-cli/src/envfile.ts`, `node-cli/src/init.ts`, `node-cli/src/prompt.ts`, `node-cli/src/query.ts`, `node-cli/src/device.test.ts`, `node-cli/src/envfile.test.ts`, `node-cli/src/init.test.ts`, `node-cli/src/prompt.test.ts`, `node-cli/src/query.test.ts` |
| 5 | `web/src/components/onboarding/snippets.ts`, `web/src/components/onboarding/snippet-tabs.tsx`, `web/src/components/onboarding/onboarding.test.ts`, `web/src/components/onboarding/first-screen.test.tsx`, `web/src/components/secret-dialog.test.tsx`, `web/src/routes/$org/$project/settings/api-keys.test.tsx`, `web/src/routes/account-tokens.test.tsx` |
| 6 | `CHANGELOG.md`, `docs/mvp-decisions.md`, `docs/roadmap.md`, `docs/plans/cell-encoded-api-keys.md`, `docs/spec/04-metadata-db.md`, `docs/spec/08-auth.md`, `docs/spec/09-api.md`, `docs/spec/10-sdk.md`, `docs/spec/11-ui.md`, `website/src/content/docs/docs/get-started/quickstart.mdx`, `website/src/content/docs/docs/get-started/instrument.mdx`, `website/src/content/docs/docs/evaluation/scores-and-annotation.mdx`, `website/src/content/docs/docs/platform/organizations-and-access.mdx`, `website/src/content/docs/docs/platform/troubleshooting-and-support.mdx`, `website/src/content/docs/docs/reference/cetra-cli.md`, `website/src/content/docs/docs/reference/python/index.mdx`, `website/src/content/docs/docs/reference/python/scores-datasets-experiments.mdx`, `website/src/content/docs/docs/reference/typescript/index.mdx`, `website/src/content/docs/docs/reference/typescript/api.mdx`, `website/src/content/docs/docs/reference/typescript/runtimes.mdx`, `website/src/content/docs/docs/reference/typescript/scores-datasets-experiments.mdx`, `website/src/content/docs/docs/integrations/openai.mdx`, `website/src/content/docs/docs/integrations/anthropic.mdx`, `website/src/content/docs/docs/integrations/langchain.mdx`, `website/src/content/docs/docs/integrations/vercel-ai-sdk.mdx`, `website/src/content/docs/docs/integrations/pydantic-ai.mdx`, `website/src/content/docs/docs/integrations/from-helicone.mdx`, `website/src/content/docs/docs/integrations/from-langsmith.mdx`, `website/src/content/docs/docs/integrations/from-braintrust.mdx`, `website/src/content/docs/docs/integrations/from-opik.mdx`, `skills/cetra/SKILL.md`, `skills/cetra/references/python.md`, `skills/cetra/references/typescript.md`, `skills/cetra/references/typescript-runtimes.md`, `skills/cetra/references/instrument.md`, `skills/cetra/references/openai.md`, `skills/cetra/references/anthropic.md`, `skills/cetra/references/langchain.md`, `skills/cetra/references/vercel-ai-sdk.md`, `skills/cetra/references/troubleshooting.md` |

---

## Phase 1: Server cell derivation, minting, parsing, and public helper

**Goal:** Derive `<cell>` automatically on Cloud cells (`entitlements.control_plane = true` and `https://<cell>.cetra.sh`), mint/parse Cloud cell-encoded keys (`sk`, `pk`, `pat` only), and expose public cell-URL/PAT helpers in `cetra_server::api::keys`.

**Edit:**
- `crates/server/src/admin.rs`
- `crates/server/src/auth/mod.rs`
- `crates/server/src/auth/secret.rs`
- `crates/server/src/config.rs`
- `crates/server/src/api/keys.rs`
- `crates/server/src/routes/api_keys.rs`
- `crates/server/src/routes/tokens.rs`
- `crates/server/src/routes/device.rs`
- `crates/server/src/ee/scim/settings.rs` *(test only)*
- `crates/server/src/bootstrap.rs`
- `crates/server/src/test_support/mod.rs`

**Contracts and delicate helpers:**

In `crates/server/src/auth/mod.rs`:
```rust
#[derive(Debug, thiserror::Error)]
pub(crate) enum AuthError {
    /// The OS random source failed.
    #[error("random number generator failed")]
    Rng,
    /// argon2 rejected the parameters or the hash operation failed.
    #[error("password hash failed")]
    PasswordHash,
    /// The Cloud cell label was empty, longer than 63 chars, not `[a-z0-9]+`,
    /// or passed for a key kind (`scim`) that cannot carry a cell.
    #[error("invalid cloud cell label")]
    InvalidCell,
}
```

In `crates/server/src/admin.rs` (`AdminError` + `map_auth` exhaustive match):
```rust
pub enum AdminError {
    // ... existing variants ...
    /// A Cloud cell label was invalid for key generation.
    #[error("invalid cloud cell label")]
    InvalidCell,
}

fn map_auth(error: &AuthError) -> AdminError {
    match error {
        AuthError::Rng => AdminError::Rng,
        AuthError::PasswordHash => AdminError::Hash,
        AuthError::InvalidCell => AdminError::InvalidCell,
    }
}
```

In `crates/server/src/auth/secret.rs`:
```rust
pub(crate) const CLOUD_DOMAIN: &str = "cetra.sh";
const MAX_CELL_LEN: usize = 63;

pub(crate) fn is_valid_cell(cell: &str) -> bool {
    !cell.is_empty()
        && cell.len() <= MAX_CELL_LEN
        && cell
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
}

pub(crate) fn new_key(kind: KeyKind) -> Result<NewKey, AuthError> {
    new_key_in_cell(kind, None)
}

pub(crate) fn new_key_in_cell(kind: KeyKind, cell: Option<&str>) -> Result<NewKey, AuthError>
pub(crate) fn parse_key(bearer: &str) -> Option<KeyKind>
pub(crate) fn parse_key_cell(bearer: &str) -> Option<(KeyKind, Option<&str>)>
pub(crate) fn cloud_cell_url(key: &str) -> Option<String>
```

`split_tail`, `new_key_in_cell`, and `parse_key_cell` exact logic in `crates/server/src/auth/secret.rs`:
```rust
fn split_tail(bearer: &str) -> Option<(KeyKind, Option<&str>, &str)> {
    let (kind, rest) = [
        (KeyKind::Scim, "scim-"),
        (KeyKind::Personal, "pat-"),
        (KeyKind::Secret, "sk-"),
        (KeyKind::Public, "pk-"),
    ]
    .into_iter()
    .find_map(|(kind, prefix)| bearer.strip_prefix(prefix).map(|rest| (kind, rest)))?;
    let rest = rest.strip_prefix(NAME)?.strip_prefix('-')?;
    if kind != KeyKind::Scim
        && let Some((cell, tail)) = rest.split_once('-')
    {
        return is_valid_cell(cell).then_some((kind, Some(cell), tail));
    }
    Some((kind, None, rest))
}
```
Invariants of `secret.rs`:
- `new_key_in_cell(kind, cell)`: when `cell` is `Some(c)`, return `Err(AuthError::InvalidCell)` if `matches!(kind, KeyKind::Scim)` or `!is_valid_cell(c)`. Otherwise draw `tail_len(kind)` base62 characters, allocate `prefix_len(kind) + cell.map_or(0, |c| c.len() + 1) + tail.len()`, append `tag(kind)`, `'-'`, `NAME`, `'-'`, optional `<c>-`, and `&tail`, compute `display_prefix(&plaintext)` and `hash_token(&plaintext)`, and return `Ok(NewKey { plaintext, hash, prefix })`.
- `parse_key_cell(bearer)`: calls `split_tail(bearer)?`, checks `tail.len() == tail_len(kind)` and constant-scan base62 `[0-9A-Za-z]` on every byte of `tail` (which also rejects any extra `'-'` inside `tail`), returning `Some((kind, cell))`.
- `parse_key(bearer)`: `parse_key_cell(bearer).map(|(kind, _)| kind)`.
- `display_prefix(plaintext)`: calls `let Some((_, _, tail)) = split_tail(plaintext) else { return String::new(); };`, keeps `&plaintext[..plaintext.len() - tail.len()]`, and extends `tail.chars().take(6)` (yielding `"sk-cetra-eu1-a1B2c3"` for Cloud and `"sk-cetra-a1B2c3"` for self-hosted, including `"sk-cetra-a1B2c3…"`).
- `cloud_cell_url(key)`: `parse_key_cell(key).and_then(|(_, cell)| cell).map(|c| format!("https://{c}.{CLOUD_DOMAIN}"))`.

In `crates/server/src/config.rs`:
```rust
impl ServerConfig {
    /// Cloud cell label (e.g. `"eu1"`) derived when `entitlements.control_plane` is true
    /// and `public_url` has origin `https://<cell>.cetra.sh`.
    pub(crate) fn cloud_cell(&self) -> Option<&str> {
        self.entitlements
            .control_plane
            .then(|| parse_cloud_cell(self.public_url.origin()))
            .flatten()
    }
}

fn parse_cloud_cell(origin: &str) -> Option<&str> {
    let host = origin.strip_prefix("https://")?;
    let cell = host
        .strip_suffix(crate::auth::secret::CLOUD_DOMAIN)?
        .strip_suffix('.')?;
    crate::auth::secret::is_valid_cell(cell).then_some(cell)
}
```

In `crates/server/src/api/keys.rs`:
```rust
/// Cloud base URL (`https://<cell>.cetra.sh`) encoded in a key or token, if any.
///
/// Only full-format Cloud keys (`sk-cetra-<cell>-<32 base62>`, `pk-cetra-<cell>-<24 base62>`,
/// `pat-cetra-<cell>-<32 base62>` with `[a-z0-9]+` cell) return `Some`.
#[must_use]
pub fn cloud_cell_url(key: &str) -> Option<String> {
    crate::auth::secret::cloud_cell_url(key)
}

/// Whether `token` matches the format of a personal access token (`pat-cetra-(<cell>-)?<32 base62>`).
#[must_use]
pub fn is_personal_token(token: &str) -> bool {
    crate::auth::secret::parse_key(token) == Some(crate::auth::secret::KeyKind::Personal)
}
```

**Steps:**
1. Add `AuthError::InvalidCell` in `crates/server/src/auth/mod.rs`, and add `AdminError::InvalidCell` plus the `AuthError::InvalidCell => AdminError::InvalidCell` arm in `map_auth` (`crates/server/src/admin.rs:803-808`).
2. Update `crates/server/src/auth/secret.rs` with `CLOUD_DOMAIN`, `is_valid_cell`, `new_key_in_cell`, `parse_key_cell`, `cloud_cell_url`, updated `split_tail`, `parse_key`, `display_prefix`, and `new_key`. Keep logging/error privacy (no secrets in `AuthError`).
3. Add `ServerConfig::cloud_cell` and `parse_cloud_cell` in `crates/server/src/config.rs`.
4. Add `pub fn cloud_cell_url` and `pub fn is_personal_token` in `crates/server/src/api/keys.rs`.
5. Update all user/project key minting call sites to pass `state.config.cloud_cell()`:
   - `crates/server/src/routes/api_keys.rs` (`create_api_key`) -> `secret::new_key_in_cell(kind, state.config.cloud_cell())`
   - `crates/server/src/routes/tokens.rs` (`create_token`) -> `secret::new_key_in_cell(KeyKind::Personal, state.config.cloud_cell())`
   - `crates/server/src/routes/device.rs` (`mint`, both `Purpose::Login` and `Purpose::Init`) -> `secret::new_key_in_cell(..., state.config.cloud_cell())`
   - `crates/server/src/bootstrap.rs`: update non-test import on line 16 from `new_key` to `new_key_in_cell`, and update `create_setup` (line 399) to call `new_key_in_cell(KeyKind::Secret, state.config.cloud_cell())?`.
   - Leave `crates/server/src/ee/scim/settings.rs` (`secret::new_key(KeyKind::Scim)`) and `bootstrap::provided_key` (`parse_key(plaintext) != Some(KeyKind::Secret)`) intact.
6. Update `TestApp::seed`, `TestApp::add_project`, `TestApp::personal_token`, and `TestApp::write_key` in `crates/server/src/test_support/mod.rs` to call `secret::new_key_in_cell(..., self.state.config.cloud_cell())` (no-op under default `http://localhost:8080`, mints cell keys when tests configure a Cloud `public_url`).

**Tests:**
- `auth::secret::tests`:
  - Cell round-trip for `Secret`, `Public`, `Personal` (`sk-cetra-eu1-…`, `pk-cetra-us1-…`, `pat-cetra-eu1-…`): length, `parse_key`, `parse_key_cell`, `display_prefix` (`sk-cetra-eu1-abcdef`), `cloud_cell_url`.
  - Rejections: uppercase cell (`EU1`), underscore (`eu_1`), empty cell (`sk-cetra--…`), >63 char cell, extra dash inside tail, wrong tail length (`pk` with 32 chars / `sk` with 24 chars), `new_key_in_cell(KeyKind::Scim, Some("eu1"))` returns `Err(AuthError::InvalidCell)`, `parse_key("scim-cetra-eu1-…")` returns `None`, `cloud_cell_url` returns `None` for plain keys, short test keys (`sk-cetra-test`), and SCIM tokens.
- `config::tests`:
  - `cloud_cell` returns `Some("eu1")` iff `entitlements.control_plane == true` and `public_url == "https://eu1.cetra.sh"`, and `None` when `control_plane == false`, `http://eu1.cetra.sh`, `https://eu1.cetra.sh:8443`, `https://a.b.cetra.sh`, `https://eu-1.cetra.sh`, or `https://cetra.sh`.
- `api::keys::tests`:
  - `cloud_cell_url` returns `Some("https://eu1.cetra.sh")` for valid Cloud `sk-cetra-eu1-<32 base62>`, `pk-cetra-eu1-<24 base62>`, and `pat-cetra-eu1-<32 base62>`, and `None` for self-hosted keys (`<tag>-cetra-<tail>`), short test keys (`sk-cetra-test`), uppercase/dash/underscore cells, wrong tail lengths, and `scim-cetra-…` (with or without `eu1-`).
  - `is_personal_token` returns `true` for self-hosted `pat-cetra-<32 base62>` and Cloud `pat-cetra-eu1-<32 base62>`, and `false` for `sk-cetra-…`, `pat-cetra-EU1-…`, and `pat-cetra-eu1-<24 base62>`.
- `routes::api_keys::tests`, `routes::tokens::tests`, `routes::device::tests`, `ee::scim::settings::tests`, `bootstrap::tests`:
  - Configure `TestApp::with_config` with `c.entitlements.control_plane = true; c.public_url = serde_json::from_value(json!("https://eu1.cetra.sh")).unwrap();`:
    - In `routes::api_keys::tests`: assert minted `sk` starts with `sk-cetra-eu1-` and authenticates `GET /api/v1/projects/current` (`200`), and minted `pk` starts with `pk-cetra-eu1-` (`403` on `/api/v1/projects/current`, and `POST /api/public/feedback` with an invalid JSON payload `{}` + `Content-Type: application/json` returns `400` rather than `401`, keeping plain single-threaded `#[tokio::test]`).
    - In `routes::tokens::tests` and `routes::device::tests`: assert minted PAT and device grant (`Login` + `Init`) carry `eu1` and PAT authenticates `GET /api/auth/me` (`200`).
    - In `ee::scim::settings::tests`: also set `c.license_key = Some(crate::config::Secret::new(crate::test_support::license_key(&["scim"])));`, create a SCIM token on the `https://eu1.cetra.sh` Cloud cell, and assert `created.secret` still starts with `scim-cetra-` with no `eu1-` segment.
    - In `bootstrap::tests` (import `create_setup` at line 429): assert `create_setup` mints a `sk-cetra-eu1-…` secret key/prefix and `[init]` (`apply_init`) accepts cell-encoded `init.secret_key` and `init.read_key`.

**Done when:**
- `nice -n 10 cargo clippy -p cetra-server -j 4 --all-targets -- -D warnings` passes.
- `nice -n 10 cargo test -p cetra-server -j 4` passes.

**Commit:** `server: derive cloud cell keys from control_plane and public_url`

---

## Phase 2: Rust CLI (`cetra`) and CLI reference docs

**Goal:** Accept cell-encoded PATs and ingest keys across `cetra login`, `cetra agents setup`, `cetra query`, `cetra traces`, and `cetra projects`, resolve `https://<cell>.cetra.sh` when `--url`/`CETRA_URL` are unset (overriding `credentials.toml`), and regenerate `website/src/content/docs/docs/reference/cli.md`.

**Depends on:** Phase 1.

**Edit:**
- `crates/cli/src/client.rs`
- `crates/cli/src/login.rs`
- `crates/cli/src/agents/mod.rs`
- `crates/cli/src/agents/setup.rs`
- `website/src/content/docs/docs/reference/cli.md`

**Steps:**
1. In `crates/cli/src/login.rs`:
   - Delete the local `fn is_personal_token` (`lines 298-306`) and import `use cetra_server::api::keys::is_personal_token;` directly so `login` and `login::tests` share Phase 1's parser with zero wrapper.
2. In `crates/cli/src/client.rs`:
   - Update `resolve_target(args: &ConnectionArgs, credentials)` so `(None, Some(token))` checks `cetra_server::api::keys::cloud_cell_url(token.expose())`:
     - If `Some(server)`, return `Ok(Target { server, token: token.clone() })` (never reads `credentials.toml` — key cell overrides `credentials.toml`, while explicit `--url`/`CETRA_URL` still takes `(Some(url), Some(token))` first).
     - If `None`, keep `bail!("--token needs --url (or CETRA_URL)")`.
   - Update `ConnectionArgs::url` help comment in `crates/cli/src/client.rs:45` (keeping backticks so `cli.md` renders inline code spans rather than autolinks):
     ```rust
     /// Server URL. Defaults to the Cloud cell encoded in `--token` / `CETRA_TOKEN`, or the only server saved by `cetra login`.
     ```
3. In `crates/cli/src/agents/setup.rs` and `crates/cli/src/agents/mod.rs`:
   - Update `SetupArgs::url` help comment in `crates/cli/src/agents/mod.rs:110` (keeping backticks around example URLs so `cli.md` does not emit live external autolinks under `lychee`):
     ```rust
     /// cetra server URL, for example `https://eu1.cetra.sh` or `http://localhost:8080`. Defaults to the Cloud cell encoded in `--key` / `CETRA_INGEST_KEY`, or the server saved by `cetra login`.
     ```
   - In `setup(args, paths, out)`: check `!is_ingest_key(key)` before `resolve_url`, and pass `key` to `resolve_url(args.url.as_deref(), key, paths)?`.
   - Update `resolve_url`'s doc comment (`crates/cli/src/agents/setup.rs:105`) and implementation (`resolve_url(raw: Option<&str>, key: &str, paths: &Paths) -> anyhow::Result<String>`):
     1. `if let Some(url) = raw { return credentials::server_url(url); }`
     2. `if let Some(server) = cetra_server::api::keys::cloud_cell_url(key) { return Ok(server); }`
     3. Else load `let file = credentials::load(&paths.credentials_file())?;`, preserve `if file.servers.is_empty() { anyhow::bail!("no saved server; pass --url <URL> (or set CETRA_URL), or run `cetra login` first"); }`, and then call `credentials::chosen_server(None, &file)`.
4. Regenerate `website/src/content/docs/docs/reference/cli.md` by running `CETRA_DOCS_WRITE=1 cargo test -p cetra-cli -j 4 cli_reference_is_up_to_date` so it matches `ConnectionArgs` / `SetupArgs` help text.

**Tests:**
- `login::tests`: cell-encoded PAT `pat-cetra-eu1-<32 base62>` accepted by `is_personal_token`, `pat-cetra-EU1-<32 base62>` and `pat-cetra-eu1-<24 base62>` rejected; existing `a_personal_token_has_the_pat_shape` stays green.
- `client::tests`:
  - `--token pat-cetra-eu1-<32 base62>` with `--url None` resolves `Target { server: "https://eu1.cetra.sh", token }` even with no credentials file OR when `credentials.toml` has a different server (`http://localhost:8080` or multiple servers).
  - Explicit `--url https://staging.example` with `--token pat-cetra-eu1-<32 base62>` uses `https://staging.example` (explicit override).
  - Non-cell `--token pat-x` or `pat-cetra-<32 base62>` without `--url` still fails with `"--token needs --url (or CETRA_URL)"` and error never contains the token value.
- `agents::setup::tests` (annotate the new success tests with `#[cfg(unix)]`, matching lines 1523–1633):
  - `setup` with `args.url = None`, `args.key = sk-cetra-eu1-<32 base62>`, and empty `credentials.toml` resolves `https://eu1.cetra.sh`.
  - `setup` with `args.url = None`, `args.key = sk-cetra-us1-<32 base62>`, and `credentials.toml` saving `https://eu1.cetra.sh` (or multiple servers) uses `https://us1.cetra.sh` (key overrides `credentials.toml`).
  - `setup` with explicit `args.url = Some("https://explicit.example.com")` and `sk-cetra-eu1-...` uses `https://explicit.example.com`.
  - Existing refusal tests (`setup_refuses_missing_url_without_saved_server`, `setup_refuses_missing_url_with_multiple_saved_servers`, `setup_refuses_a_non_sk_key`, `setup_refuses_a_bad_url`) pass untouched.

**Done when:**
- `CETRA_DOCS_WRITE=1 nice -n 10 cargo test -p cetra-cli -j 4 cli_reference_is_up_to_date` updates `cli.md`, then `nice -n 10 cargo test -p cetra-cli -j 4` passes cleanly without `CETRA_DOCS_WRITE`.
- `nice -n 10 cargo clippy -p cetra-cli -j 4 --all-targets -- -D warnings` passes.

**Commit:** `cli: resolve cloud cell URLs from keys and personal tokens`

---

## Phase 3: Python and TypeScript SDKs + Browser SDK

**Goal:** Derive `https://<cell>.cetra.sh` from cell-encoded `api_key` / `apiKey` / `publicKey` when explicit URL and `CETRA_BASE_URL` are unset, make `FeedbackOptions.baseUrl` optional on Cloud public keys, and keep `browser.ts` importing only `./web.js`.

**Edit:**
- `sdks/python/src/cetra/_config.py`
- `sdks/python/src/cetra/_client.py`
- `sdks/python/tests/test_config.py`
- `sdks/python/README.md`
- `sdks/typescript/src/web.ts`
- `sdks/typescript/src/config.ts`
- `sdks/typescript/src/browser.ts`
- `sdks/typescript/src/config.test.ts`
- `sdks/typescript/src/browser.test.ts`
- `sdks/typescript/README.md`

**Contracts and delicate helpers:**

Python (`sdks/python/src/cetra/_config.py`):
```python
_CLOUD_DOMAIN = "cetra.sh"
_CELL_SECRET_KEY = re.compile(r"^sk-cetra-([a-z0-9]{1,63})-[0-9A-Za-z]{32}$")


def _cloud_cell_url(api_key: str) -> str | None:
    match = _CELL_SECRET_KEY.fullmatch(api_key)
    if match is None:
        return None
    return f"https://{match.group(1)}.{_CLOUD_DOMAIN}"


def _resolve_base_url(value: object, source: Mapping[str, str], api_key: str) -> str:
    if value is not None:
        return _check_base_url(value, "base_url")
    raw = _read_env(source, ENV_BASE_URL)
    if raw is not None:
        return _check_base_url(raw, ENV_BASE_URL)
    return _cloud_cell_url(api_key) or _DEFAULT_BASE_URL
```

TypeScript (`sdks/typescript/src/web.ts`, imported by both `config.ts` and `browser.ts` so `browser.test.ts`'s `expect(specifiers).toEqual(["./web.js"])` invariant stays intact!):
```ts
const CLOUD_DOMAIN = "cetra.sh";
const CELL_SECRET_KEY = /^sk-cetra-([a-z0-9]{1,63})-[0-9A-Za-z]{32}$/;
const CELL_PUBLIC_KEY = /^pk-cetra-([a-z0-9]{1,63})-[0-9A-Za-z]{24}$/;

/** Cloud base URL encoded in a full Cloud key (`sk` or `pk`), or `undefined`. */
export function cloudCellUrl(key: string, kind: "secret" | "public"): string | undefined {
  const pattern = kind === "secret" ? CELL_SECRET_KEY : CELL_PUBLIC_KEY;
  const match = pattern.exec(key);
  return match?.[1] === undefined ? undefined : `https://${match[1]}.${CLOUD_DOMAIN}`;
}
```

In `sdks/typescript/src/browser.ts`:
```ts
export interface FeedbackOptions {
  /** Base URL of the cetra server (`http://` or `https://`). Optional for Cloud `pk-cetra-<cell>-…` keys; required for self-hosted keys. */
  baseUrl?: string;
  publicKey: string;
  traceId: string;
  spanId?: string;
  name?: string;
  value: number | boolean | string;
  comment?: string;
  fetch?: FetchLike;
}
```
And inside `prepare(options: FeedbackOptions): PreparedRequest | undefined` (`sdks/typescript/src/browser.ts:50-98`):
- Validate `publicKey` (`typeof publicKey === "string" && publicKey.startsWith(PUBLIC_KEY_PREFIX)`).
- Resolve `targetUrl: string | undefined`:
  ```ts
  let targetUrl: string | undefined;
  if (baseUrl !== undefined) {
    if (
      typeof baseUrl !== "string" ||
      !hasHttpAuthority(baseUrl) ||
      baseUrl.includes("?") ||
      baseUrl.includes("#")
    ) {
      return undefined;
    }
    targetUrl = baseUrl;
  } else {
    targetUrl = cloudCellUrl(publicKey, "public");
    if (targetUrl === undefined) {
      return undefined;
    }
  }
  ```
- Keep trace/span/value/JSON/byte-cap validation identical, and update line 97 to return `{ url: \`${targetUrl.replace(/\/+$/, "")}${FEEDBACK_PATH}\`, body: json }` and update `feedback`'s JSDoc on line 101 (`Post one end-user feedback score to {baseUrl}/api/public/feedback (resolved from publicKey when baseUrl is omitted on Cloud)`).

**Steps:**
1. Update `sdks/python/src/cetra/_config.py` (`_CLOUD_DOMAIN`, `_CELL_SECRET_KEY`, `_cloud_cell_url` using `.fullmatch`, pass `api_key` into `_resolve_base_url`). Update `Client`'s docstring in `sdks/python/src/cetra/_client.py:75-76` to note Cloud cell URL inference from `api_key` / `CETRA_API_KEY` before falling back to `http://localhost:8080`.
2. Add `cloudCellUrl` to `sdks/typescript/src/web.ts` (zero external imports).
3. Update `sdks/typescript/src/config.ts` (`resolveBaseUrl(value, source, apiKey)` calling `cloudCellUrl(apiKey, "secret") ?? DEFAULT_BASE_URL`).
4. Update `sdks/typescript/src/browser.ts` (`FeedbackOptions.baseUrl?: string`, `prepare` + `targetUrl`, `feedback` JSDoc).
5. Update `sdks/python/README.md` (add a short sentence right after the `<!-- test -->` quick-start note around lines 78–85) and `sdks/typescript/README.md` (add a short sentence in Quick start around lines 39–43) explaining Cloud keys infer the URL from `CETRA_API_KEY` automatically while `CETRA_BASE_URL` / `baseUrl` is only needed for self-hosted or custom URLs. Do **not** alter `<!-- test -->` in `sdks/python/README.md:55-76` or `<!-- example:quick-start -->` in `sdks/typescript/README.md:28-37` (`examples.test.ts` checks byte-for-byte parity with `examples.test-helpers.ts`).

**Tests:**
- Python `sdks/python/tests/test_config.py`:
  - `api_key = "sk-cetra-eu1-" + "A"*32` without `base_url` / `CETRA_BASE_URL` resolves `"https://eu1.cetra.sh"`.
  - Same via `env={"CETRA_API_KEY": ...}` resolves `"https://eu1.cetra.sh"`.
  - Explicit `base_url="http://localhost:8080"` or `env={"CETRA_BASE_URL": "https://staging.example"}` overrides key cell.
  - Self-hosted full key (`"sk-cetra-" + "A"*32`), trailing-newline argument `api_key="sk-cetra-eu1-" + "A"*32 + "\n"` (explicitly testing `api_key=`, since env vars strip whitespace), and short/invalid keys (`"sk-cetra-test"`, `"sk-cetra-super-secret-key-42"`, `"sk-cetra-eu1-short"`, `"sk-cetra-EU1-" + "A"*32`, `"sk-cetra-eu_1-" + "A"*32`, `"sk-cetra-" + "a"*64 + "-" + "A"*32`) still resolve to `"http://localhost:8080"`.
- TypeScript `sdks/typescript/src/config.test.ts`:
  - Mirror every Python test case (`apiKey` / `CETRA_API_KEY` with `eu1` + 32 base62, explicit `baseUrl` and `CETRA_BASE_URL` overrides, self-hosted key, trailing-newline `apiKey: "sk-cetra-eu1-" + "A".repeat(32) + "\n"`, and `"sk-cetra-test"` / `"sk-cetra-super-secret-key-42"` / invalid cell fallback to `"http://localhost:8080"`).
- TypeScript `sdks/typescript/src/browser.test.ts`:
  - `feedback({ publicKey: "pk-cetra-eu1-" + "A".repeat(24), traceId, value: 5, fetch })` (omitting `baseUrl`) POSTs to `"https://eu1.cetra.sh/api/public/feedback"` and returns `{ ok: true }`.
  - Explicit `baseUrl: "https://custom.example"` overrides `pk-cetra-eu1-…`.
  - Omitting `baseUrl` with self-hosted/non-cell `"pk-cetra-" + "A".repeat(24)` or `"pk-cetra-public"` or uppercase `"pk-cetra-EU1-" + "A".repeat(24)` does not call `fetch` and returns `{ ok: false }`.
  - Explicit invalid `baseUrl` (`"ftp://example.com"`, `"http://host/?q=1"`) still fails even with a cell-encoded `publicKey`.
  - Existing `"imports only ./web.js"` test passes unchanged.

**Done when:**
- `cd sdks/python && uv run ruff format --check . && uv run ruff check . && uv run mypy src tests && uv run pytest` passes.
- `pnpm --dir sdks/typescript check` passes.

**Commit:** `sdks: derive cloud base URL from cell-encoded keys`

---

## Phase 4: Node CLI (`@cetra-ai/cli`)

**Goal:** Support cell-encoded keys and PATs in `node-cli` device flow, omit `CETRA_BASE_URL` from `.env` when `init` uses a Cloud key whose cell matches `grantServer`, update `agentPrompt`, and let `query` resolve Cloud cell URLs from `CETRA_TOKEN`.

**Edit:**
- `node-cli/src/device.ts`
- `node-cli/src/envfile.ts`
- `node-cli/src/init.ts`
- `node-cli/src/prompt.ts`
- `node-cli/src/query.ts`
- `node-cli/src/device.test.ts`
- `node-cli/src/envfile.test.ts`
- `node-cli/src/init.test.ts`
- `node-cli/src/prompt.test.ts`
- `node-cli/src/query.test.ts`

**Contracts and delicate helpers:**

In `node-cli/src/device.ts`:
```ts
const PAT_KEY = /^pat-cetra-(?:[a-z0-9]{1,63}-)?[A-Za-z0-9]{32}$/;
const SECRET_KEY = /^sk-cetra-(?:[a-z0-9]{1,63}-)?[A-Za-z0-9]{32}$/;
const CELL_PAT_KEY = /^pat-cetra-([a-z0-9]{1,63})-[A-Za-z0-9]{32}$/;
const CELL_SECRET_KEY = /^sk-cetra-([a-z0-9]{1,63})-[A-Za-z0-9]{32}$/;

export function isPersonalToken(text: string): boolean {
  return PAT_KEY.test(text);
}

export function isSecretKey(text: string): boolean {
  return SECRET_KEY.test(text);
}

/** Cloud base URL encoded in a cell-encoded key or PAT, or `undefined`. */
export function cloudCellUrl(text: string): string | undefined {
  const match = CELL_SECRET_KEY.exec(text) ?? CELL_PAT_KEY.exec(text);
  return match?.[1] === undefined ? undefined : `https://${match[1]}.cetra.sh`;
}
```

In `node-cli/src/envfile.ts`:
```ts
export function setVariables(
  text: string | undefined,
  values: Record<string, string | undefined>,
): string
```
Exact rules for `setVariables`:
1. Validate every defined value (`value !== undefined && !VALUE.test(value)`) first and throw `CliError(\`invalid value for ${name}\`, Exit.Write)`.
2. Compute `defined = Object.entries(values).filter((entry): entry is [string, string] => entry[1] !== undefined)`.
3. When `text === undefined`: if `defined.length === 0`, return `""`; else return `[HEADER, ...defined.map(([name, value]) => \`${name}=${value}\`), ""].join("\n")`.
4. When `text !== undefined`: iterate lines:
   - If a line assigns `name` and `Object.hasOwn(values, name)`: `found.add(name)`, push `${prefix}${name}=${values[name]}${cr}` when `values[name] !== undefined`, and drop (skip pushing) the line when `values[name] === undefined`.
   - Else push `line` unchanged.
5. Append `${name}=${value}${eolSuffix}` in `Object.entries(values)` insertion order for each entry with `value !== undefined && !found.has(name)`.

**Steps:**
1. Update `isPersonalToken`, `isSecretKey`, and add `cloudCellUrl` in `node-cli/src/device.ts`.
2. Update `setVariables` in `node-cli/src/envfile.ts` per the contract above.
3. Update `node-cli/src/init.ts`:
   - Resolve the replace/keep decision first into `newKey: string | undefined` (without constructing `assignments` yet).
   - Compute `activeKey = newKey ?? (existing === undefined ? undefined : readVariable(existing, "CETRA_API_KEY"))` and `omitBaseUrl = activeKey !== undefined && cloudCellUrl(activeKey) === signedIn.grantServer`.
   - Build `assignments` with **`CETRA_BASE_URL` before `CETRA_API_KEY`** so self-hosted `.env` ordering stays identical to `init.test.ts`:
     ```ts
     const assignments: Record<string, string | undefined> = {
       CETRA_BASE_URL: omitBaseUrl ? undefined : signedIn.grantServer,
       ...(newKey !== undefined ? { CETRA_API_KEY: newKey } : {}),
     };
     ```
   - Pass `baseUrlInEnv: !omitBaseUrl` to `agentPrompt`.
   - Keep `checkEnvValue(server)` before sign-in unchanged.
4. Update `agentPrompt` in `node-cli/src/prompt.ts` to require `baseUrlInEnv: boolean` in its `values` parameter:
   - `true`: `"The API key and URL are CETRA_API_KEY and CETRA_BASE_URL in ${values.envFile}"`
   - `false`: `"The API key is CETRA_API_KEY in ${values.envFile}"`
   - Update `node-cli/src/prompt.test.ts`: add `baseUrlInEnv: true` to `VALUES` (`lines 6-9`) and add a test covering `baseUrlInEnv: false`.
5. Update `node-cli/src/query.ts`:
   - Update `LINES` option description (`line 16`) for `--url <URL>`: `"The server. Defaults to CETRA_URL, the CETRA_TOKEN cell, the project link, or the saved server"`.
   - Resolve `envToken = nonEmpty(io.env.CETRA_TOKEN)` and `envTokenCellUrl = envToken === undefined ? undefined : cloudCellUrl(envToken)`.
   - Guard `findLink` (`line 72`) so the link is read only when needed:
     `const link = (flagServer === undefined && envTokenCellUrl === undefined) || flagProject === undefined ? await findLink(io.cwd) : undefined;`
   - Server precedence when executing `query`:
     1. `flagServer !== undefined`: `server = serverUrl(flagServer)` (`--url` or `CETRA_URL`), `token = envToken ?? saved.get(server)`.
     2. `flagServer === undefined && envTokenCellUrl !== undefined`: `server = envTokenCellUrl` (`https://<cell>.cetra.sh`), `token = envToken` (key `<cell>` overrides `.cetra/project.json` server and `credentials.toml`, while `link` is still read for `project` when `--project`/`CETRA_PROJECT` are unset; never sends non-cell `CETRA_TOKEN` to `link` or `credentials.toml`).
     3. `flagServer === undefined && envTokenCellUrl === undefined && link !== undefined`: `server = linkServer(link)`, `token = saved.get(server)` (`CETRA_TOKEN` never sent).
     4. Else: single saved server in `credentials.toml`, `token = saved.get(server)` (`CETRA_TOKEN` never sent).

**Tests:**
- `node-cli/src/device.test.ts`: cell-encoded `pat-cetra-eu1-<32>`, `sk-cetra-eu1-<32>`, invalid cell cases (`EU1`, `eu_1`, empty, 64 chars), `cloudCellUrl`.
- `node-cli/src/envfile.test.ts`: `setVariables` with `CETRA_BASE_URL: undefined` removes existing `CETRA_BASE_URL` / `export CETRA_BASE_URL=...` while preserving comments and other vars, returns `""` when `text === undefined` and all values are `undefined`, and leaves missing vars alone.
- `node-cli/src/prompt.test.ts`: `baseUrlInEnv: true` keeps exact string, `baseUrlInEnv: false` says `"The API key is CETRA_API_KEY in /work/app/.env"`.
- `node-cli/src/init.test.ts`:
  - Cell-encoded grant (`grantServer = "https://eu1.cetra.sh"`, `ingest_key = "sk-cetra-eu1-" + "B".repeat(32)`, `token = "pat-cetra-eu1-" + "A".repeat(32)`) writes `.env` containing only `CETRA_API_KEY=sk-cetra-eu1-…` (no `CETRA_BASE_URL`), returns prompt referencing `CETRA_API_KEY` only, and on overwrite strips stale `CETRA_BASE_URL=http://localhost:8080`.
  - Cell-encoded key returned from a mock/tunnel server whose `grantServer` does NOT match `https://eu1.cetra.sh` (e.g. `https://eu1.cetra.test`) STILL writes `CETRA_BASE_URL`.
  - Keeping an existing cell-encoded key matching `grantServer` when `.env` has no `CETRA_BASE_URL` does not add `CETRA_BASE_URL`.
  - Existing tests (plain keys `sk-cetra-BBB…` with `GRANT_SERVER = "https://eu1.cetra.test"`) keep writing `CETRA_BASE_URL`.
- `node-cli/src/query.test.ts`:
  - Stub `globalThis.fetch` (e.g. `vi.spyOn(globalThis, "fetch")`, restored in `afterEach`) for the Cloud `https://eu1.cetra.sh` cases below so no network request leaves the test process:
  - `CETRA_TOKEN=pat-cetra-eu1-<32>` without `--url` / `CETRA_URL` resolves `https://eu1.cetra.sh` (and still uses `.cetra/project.json`'s `project` when `--project` omitted, without sending `CETRA_TOKEN` to `link.server`!).
  - `CETRA_TOKEN=pat-cetra-eu1-<32>` with `--project acme/demo` succeeds without reading or failing on an invalid `.cetra/project.json` in `cwd`.
  - Non-cell `CETRA_TOKEN=pat-cetra-CCC...` still never sends to `link` or `credentials.toml` (existing security tests stay green).

**Done when:**
- `pnpm --dir node-cli check` passes.

**Commit:** `node-cli: support cell-encoded keys and omit redundant CETRA_BASE_URL`

---

## Phase 5: Web UI onboarding and API-key snippets

**Goal:** Omit `export CETRA_BASE_URL=…` lines and comments from Python, TypeScript, and Vercel AI SDK snippets in the web UI when either the key carries `<cell>` or `origin` matches `https://<cell>.cetra.sh`, while preserving `CETRA_BASE_URL` for self-hosted installs and `OTEL_EXPORTER_OTLP_*` endpoints for raw OTel.

**Edit:**
- `web/src/components/onboarding/snippets.ts`
- `web/src/components/onboarding/snippet-tabs.tsx`
- `web/src/components/onboarding/onboarding.test.ts`
- `web/src/components/onboarding/first-screen.test.tsx`
- `web/src/components/secret-dialog.test.tsx`
- `web/src/routes/$org/$project/settings/api-keys.test.tsx`
- `web/src/routes/account-tokens.test.tsx`

**Contracts:**
In `web/src/components/onboarding/snippets.ts`:
```ts
export const PLACEHOLDER_KEY = "sk-cetra-…";

const CELL_ORIGIN = /^https:\/\/[a-z0-9]{1,63}\.cetra\.sh$/;
const CELL_SECRET_KEY = /^sk-cetra-[a-z0-9]{1,63}-[0-9A-Za-z]{32}$/;

/** Whether the SDK resolves `CETRA_BASE_URL` automatically from the key on a Cloud cell. */
export function sdkInfersBaseUrl(origin: string, key?: string): boolean {
  return CELL_ORIGIN.test(origin) || (key !== undefined && CELL_SECRET_KEY.test(key));
}

export function envSnippet(origin: string, key: string = PLACEHOLDER_KEY): string {
  if (sdkInfersBaseUrl(origin, key)) {
    return `export CETRA_API_KEY=${key}`;
  }
  return [`export CETRA_API_KEY=${key}`, `export CETRA_BASE_URL=${origin}`].join("\n");
}

export function pythonSnippet(cloud: boolean = false): string
export function typescriptSnippet(cloud: boolean = false): string
export function vercelSnippet(cloud: boolean = false): string
```
When `cloud === true`, the code comments say `# reads CETRA_API_KEY` / `// reads CETRA_API_KEY` instead of `and CETRA_BASE_URL`. `otelSnippet(origin, key)` is unchanged (always shows `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT=${origin}/v1/traces` because raw OTel does not read `sk-cetra-<cell>`).

**Steps:**
1. Update `web/src/components/onboarding/snippets.ts` with `sdkInfersBaseUrl`, updated `envSnippet`, and `cloud: boolean = false` parameter on `pythonSnippet`, `typescriptSnippet`, `vercelSnippet`.
2. Update `web/src/components/onboarding/snippet-tabs.tsx`: compute `const cloud = sdkInfersBaseUrl(origin, apiKey);` and pass `cloud` to `tab.code(cloud)`.
3. Verify callers `web/src/components/onboarding/first-screen.tsx` and `web/src/components/secret-dialog.tsx`: both already pass `origin` and `apiKey` to `<SnippetTabs />` with no other `CETRA_BASE_URL` references, so neither file needs edits.
4. Add unit & component tests covering both Cloud (`https://eu1.cetra.sh` origin and `sk-cetra-eu1-<32 base62>` key) and self-hosted (`https://cetra.example` / `http://localhost:8080` + plain key), plus `sk-cetra-eu1-EXAMPL…` prefix rendering in `api-keys.test.tsx` and `pat-cetra-eu1-EXAMPL` prefix rendering in `account-tokens.test.tsx`.

**Tests:**
- `web/src/components/onboarding/onboarding.test.ts`:
  - Self-hosted origin + plain/placeholder key keeps `export CETRA_BASE_URL=${ORIGIN}` and `"CETRA_BASE_URL"` comments in `pythonSnippet()`, `typescriptSnippet()`, `vercelSnippet()`.
  - Cloud origin (`"https://eu1.cetra.sh"`) with placeholder `sk-cetra-…` OR self-hosted origin with cell-encoded key (`"sk-cetra-eu1-" + "A".repeat(32)`) omits `CETRA_BASE_URL` in `envSnippet` and emits `"reads CETRA_API_KEY"` in `pythonSnippet(true)`, `typescriptSnippet(true)`, `vercelSnippet(true)`.
  - `otelSnippet("https://eu1.cetra.sh", cloudKey)` STILL contains `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT=https://eu1.cetra.sh/v1/traces`.
- `web/src/components/onboarding/first-screen.test.tsx`: renders `FirstScreen` with `origin="https://eu1.cetra.sh"` -> Python tab shows `CETRA_API_KEY` without `CETRA_BASE_URL`, OTel tab keeps `https://eu1.cetra.sh/v1/traces`.
- `web/src/components/secret-dialog.test.tsx`: renders `SecretDialog` with `secret={"sk-cetra-eu1-" + "A".repeat(32)}` and `showSnippets` -> Python tab omits `CETRA_BASE_URL`.
- `web/src/routes/$org/$project/settings/api-keys.test.tsx` and `web/src/routes/account-tokens.test.tsx`: cell-encoded key/token prefixes (`sk-cetra-eu1-EXAMPL…`, `pat-cetra-eu1-EXAMPL`) render cleanly.

**Done when:**
- `pnpm --dir web typecheck` passes (also generates `web/src/routeTree.gen.ts` needed by route/component Vitest suites).
- `pnpm --dir web exec biome check src/components/onboarding/snippets.ts src/components/onboarding/snippet-tabs.tsx src/components/onboarding/onboarding.test.ts src/components/onboarding/first-screen.test.tsx src/components/secret-dialog.test.tsx 'src/routes/$org/$project/settings/api-keys.test.tsx' src/routes/account-tokens.test.tsx` passes.
- `pnpm --dir web exec vitest run src/components/onboarding/onboarding.test.ts src/components/onboarding/first-screen.test.tsx src/components/secret-dialog.test.tsx 'src/routes/$org/$project/settings/api-keys.test.tsx' src/routes/account-tokens.test.tsx 'src/routes/$org/$project/traces/index.test.tsx' --maxWorkers=4` passes.

**Commit:** `web: omit CETRA_BASE_URL from SDK snippets on cloud cells`

---

## Phase 6: Decisions, roadmap, specs, user documentation, and skill references

**Goal:** Record decision `D199`, update `docs/roadmap.md`, `docs/plans/cell-encoded-api-keys.md`, affected specs (`04-metadata-db.md`, `08-auth.md`, `09-api.md`, `10-sdk.md`, `11-ui.md`), website documentation pages, and regenerate `skills/cetra/references/`.

**Depends on:** Phases 1–5.

**Edit:**
- `CHANGELOG.md`
- `docs/mvp-decisions.md`
- `docs/roadmap.md`
- `docs/plans/cell-encoded-api-keys.md`
- `docs/spec/04-metadata-db.md`
- `docs/spec/08-auth.md`
- `docs/spec/09-api.md`
- `docs/spec/10-sdk.md`
- `docs/spec/11-ui.md`
- `website/src/content/docs/docs/get-started/quickstart.mdx`
- `website/src/content/docs/docs/get-started/instrument.mdx`
- `website/src/content/docs/docs/evaluation/scores-and-annotation.mdx`
- `website/src/content/docs/docs/platform/organizations-and-access.mdx`
- `website/src/content/docs/docs/platform/troubleshooting-and-support.mdx`
- `website/src/content/docs/docs/reference/cetra-cli.md`
- `website/src/content/docs/docs/reference/python/index.mdx`
- `website/src/content/docs/docs/reference/python/scores-datasets-experiments.mdx`
- `website/src/content/docs/docs/reference/typescript/index.mdx`
- `website/src/content/docs/docs/reference/typescript/api.mdx`
- `website/src/content/docs/docs/reference/typescript/runtimes.mdx`
- `website/src/content/docs/docs/reference/typescript/scores-datasets-experiments.mdx`
- `website/src/content/docs/docs/integrations/openai.mdx`
- `website/src/content/docs/docs/integrations/anthropic.mdx`
- `website/src/content/docs/docs/integrations/langchain.mdx`
- `website/src/content/docs/docs/integrations/vercel-ai-sdk.mdx`
- `website/src/content/docs/docs/integrations/pydantic-ai.mdx`
- `website/src/content/docs/docs/integrations/from-helicone.mdx`
- `website/src/content/docs/docs/integrations/from-langsmith.mdx`
- `website/src/content/docs/docs/integrations/from-braintrust.mdx`
- `website/src/content/docs/docs/integrations/from-opik.mdx`
- `skills/cetra/SKILL.md`
- Regenerated `skills/cetra/references/{python,typescript,typescript-runtimes,instrument,openai,anthropic,langchain,vercel-ai-sdk,troubleshooting}.md`

**Steps:**
1. Record decision **`D199`** ("Cell-encoded Cloud API keys") in `docs/mvp-decisions.md` covering `sk`/`pk`/`pat` formats, `scim` exclusion, `entitlements.control_plane` + `https://<cell>.cetra.sh` derivation, explicit URL override, `FeedbackOptions.baseUrl` optional on Cloud keys, CLI precedence, Web/Node `.env` omission, and `[init]` accepting any valid `KeyKind::Secret`. Note `D199` amends **`D78`**, **`D140`**, **`D-F-16`**, **`D-H-12`**, **`D-CA-10`**, **`D-AO-7`**, and **`D-FR-4`**, and add inline `*(Amended by D199.)*` cross-references on each of those existing rows in `docs/mvp-decisions.md`. Remove the deferred bullet in `docs/roadmap.md` § After the MVP, update `docs/plans/cell-encoded-api-keys.md` (remove `(deferred)` from the heading, mark Status: Implemented, link this plan, and note `entitlements.control_plane` + `public_url` derivation and `pat-cetra-`/CLI/web scope vs the original proposal), and add concise `[Unreleased]` entries in `CHANGELOG.md` (`### Added` / `### Changed` per `AGENTS.md`).
2. Update specs (keeping `docs/spec/` and code in strict agreement):
   - `docs/spec/04-metadata-db.md` (§ Keys & credentials, `lines 114, 124`): update `prefix` column comments to include optional Cloud `<cell>-` (`sk-cetra-eu1-a1B2c3`, `pat-cetra-eu1-a1B2c3`).
   - `docs/spec/08-auth.md`: § Bootstrapping (`sk-cetra-(<cell>-)?<32 base62>`), § SCIM (`line 115`: note SCIM tokens never carry `<cell>`), § API keys (table showing Cloud `sk-cetra-<cell>-…`, `pk-cetra-<cell>-…`, `pat-cetra-<cell>-…`, SCIM exclusion, automatic derivation from `entitlements.control_plane` + `public_url`, `display_prefix`), § Device authorization (device grant mints cell-encoded keys/tokens on Cloud cells).
   - `docs/spec/09-api.md` (§ CLI (`cetra` binary), `lines 394, 402`): note `cetra agents setup` and remote commands (`query`, `traces`, `projects`) also resolve `https://<cell>.cetra.sh` from `--key`/`CETRA_INGEST_KEY` and `--token`/`CETRA_TOKEN` (overriding `credentials.toml`) when `--url`/`CETRA_URL` are unset.
   - `docs/spec/10-sdk.md`: § Names (`line 71`: `<baseUrl>` omitted/resolved from `publicKey` on Cloud), § Configuration (`base_url` / `baseUrl` resolves `https://<cell>.cetra.sh` when `api_key`/`apiKey` carries `<cell>`, else `http://localhost:8080`; explicit overrides key cell), § Python API (`line 184`: clarify `base_url="https://cetra.acme.com"` as self-hosted/override), § TypeScript API (`line 340` + `line 383` `FeedbackOptions` optional `baseUrl?` with Cloud `pk-cetra-<cell>-…`).
   - `docs/spec/11-ui.md` (`line 113`): update Manual-setup/Settings snippet summary to note Python/TypeScript/Vercel tabs omit `CETRA_BASE_URL` on Cloud cells or cell-encoded keys while keeping it for self-hosted and raw OTel.
3. Update user documentation (following `AGENTS.md` user-doc prose guidelines and `website/scripts/check-terms.mjs`, keeping `{/* test */}` / `{/* example:... */}` / `{/* untested: ... */}` sample markers valid):
   - **Preserve tested/verbatim blocks and anchors:**
     - Keep `quickstart.mdx:66-75` (`Or start from the app` text block) verbatim (`web/src/components/onboarding/agent-prompt.test.ts:35-46` asserts exact equality).
     - Keep `quickstart.mdx:146` heading (`### 2. Trace an LLM call`) and `instrument.mdx:207` heading (`## Sending plain OpenTelemetry`) untouched (`sdks/python/tests/test_examples.py:155-158` checks `"quickstart-2-trace-an-llm-call"` and `"instrument-sending-plain-opentelemetry"`).
     - Keep `{/* example:quickstart-nested */}` (`quickstart.mdx:254-288`) and `{/* example:quick-start */}` (`reference/typescript/index.mdx:39-50`) verbatim (`sdks/typescript/src/examples.test.ts:281` requires byte-for-byte equality with `examples.test-helpers.ts`).
   - `quickstart.mdx`:
     - On `line 54` (the pasted `init` prompt example), replace only the middle sentence `"The API key and URL are CETRA_API_KEY and CETRA_BASE_URL in .env: load that file the way the app loads its settings."` with `"The API key is CETRA_API_KEY in .env (plus CETRA_BASE_URL when self-hosting): load that file the way the app loads its settings."`, keeping the surrounding step 2 text (`2. Find the app's language...` and `Never paste the key into code or chat.`) intact.
     - Update `line 84` (`What init writes` `.env` row) to note `CETRA_API_KEY` (and `CETRA_BASE_URL` when self-hosting).
     - Update `lines 104-114` (`cetra Cloud` Manual setup) to require only `export CETRA_API_KEY=sk-cetra-…` (noting `CETRA_BASE_URL` is inferred automatically from the Cloud key's cell).
     - Update `line 309` (`Wrong target URL` troubleshooting bullet) to explain Cloud keys infer `https://<cell>.cetra.sh` while self-hosted keys default to `http://localhost:8080` and use `CETRA_BASE_URL`.
     - Keep `CETRA_BASE_URL` in raw OTel / `curl` / third-party exporters (`devin-sdk.mdx`, `otlp.mdx`, `opentelemetry-genai.mdx`, `sql-analytics.mdx`, `mastra.mdx`, etc., where the cetra SDK does not handle routing).
   - `instrument.mdx`: clarify `CETRA_BASE_URL` is needed when self-hosting (`http://localhost:8080` default for plain keys; optional override on Cloud).
   - `platform/organizations-and-access.mdx`: mention Cloud keys embed the cell/region (`sk-cetra-<cell>-…`, `pk-cetra-<cell>-…`, `pat-cetra-<cell>-…`) so SDKs and CLIs route automatically.
   - `platform/troubleshooting-and-support.mdx`: update "Wrong URL" item (`sk-cetra-<cell>-…` routes to `https://<cell>.cetra.sh`; self-hosted keys default to `http://localhost:8080`, override with `CETRA_BASE_URL`).
   - `evaluation/scores-and-annotation.mdx` and `reference/typescript/runtimes.mdx`: update browser `feedback()` snippets to omit `baseUrl` on Cloud `pk-cetra-eu1-…` (noting `baseUrl` is required when self-hosting), keeping the existing `{/* untested: ... */}` markers with their reasons intact.
   - `reference/cetra-cli.md`: update `cetra-cli query` description, `cetra-cli init` `.env` table row (`line 93`), and `CETRA_TOKEN` row (`line 115` in `## Environment variables`) to document Cloud cell resolution from `CETRA_TOKEN` and omitting `CETRA_BASE_URL` in `.env` on Cloud.
   - `reference/python/index.mdx` (`line 59` `{/* test */}` snippet `base_url="http://localhost:8080",  # only needed when self-hosting; Cloud keys infer the URL`, `line 77` precedence sentence, and `line 82` config table), `reference/python/scores-datasets-experiments.mdx`, `reference/typescript/index.mdx` (`line 56` precedence sentence and `line 61` config table), `reference/typescript/api.mdx` (`FeedbackOptions.baseUrl?: string`), `reference/typescript/scores-datasets-experiments.mdx`: update comments, precedence prose, and tables cleanly.
   - `integrations/{openai,anthropic,langchain,vercel-ai-sdk,pydantic-ai,from-helicone,from-langsmith,from-braintrust,from-opik}.mdx`: simplify setup sentences so Cloud users only need `CETRA_API_KEY` (noting `CETRA_BASE_URL` is only needed when self-hosting).
4. Update `skills/cetra/SKILL.md` (`lines 18, 21, 23, 60, 82, 88`):
   - Update line 18 (not unconditionally "two environment variables"), line 21 (`CETRA_BASE_URL` only needed when self-hosting or overriding Cloud cell routing), and line 23 (`npx @cetra-ai/cli init` writes `CETRA_API_KEY` on Cloud, and both when self-hosting).
   - Update line 60 (`Leave api_key and base_url out: the SDK infers the Cloud URL from CETRA_API_KEY, or reads CETRA_BASE_URL when set`).
   - Update line 82 (`a key or server URL` wording cleanly) and line 88 (`read the server URL from .cetra/project.json's server field or CETRA_BASE_URL` instead of `<CETRA_BASE_URL>/<org>/<project>/traces`).
   - Keep `CHECK_QUERY` (`line 76` / step 5) untouched (`node-cli/src/prompt.test.ts` checks it verbatim).
5. Regenerate skill references from `website/`:
   - Run `CETRA_DOCS_WRITE=1 node scripts/skill-references.mjs` inside `website/` and verify only the 9 touched files in `skills/cetra/references/` changed.

**Done when:**
- `pnpm --dir website exec biome check . && pnpm --dir website test:scripts && pnpm --dir website check:content` passes.
- `pnpm --dir website gen:openapi && pnpm --dir website gen:changelog && pnpm --dir website exec astro check` passes.
- `pnpm --dir website check` passes (run on `ubuntu@macbook-m4-vm` when offloading heavy JS/Playwright builds; verifies `astro build`, `starlight-links-validator`, and marketing checks).
- `pnpm --dir node-cli check` passes (rebuilds `node-cli/dist/skills/cetra/` so `skill.test.ts` compares updated `skills/cetra/`).
- `cd sdks/python && uv run pytest tests/test_examples.py` passes.
- `pnpm --dir sdks/typescript test` passes.
- `pnpm --dir web exec vitest run src/components/onboarding/agent-prompt.test.ts --maxWorkers=4` passes.

**Commit:** `docs: document cell-encoded API keys and remove Cloud CETRA_BASE_URL`
