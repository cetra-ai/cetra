# Track P: the Plan page sells the cloud plans

**Summary.** On a cloud cell, the org's Plan page (`/$org/settings/plan`) becomes the place where an org upgrades. The cell reads cetra-control's public plan list, caches it, and serves it with per-org checkout links. The page shows the current plan and the live usage, then the plan cards with a Recommended badge and what each card adds, the Teams add-on, usage credits, the comparison, and the org's own features and limits. Every button goes to cetra-control's start-checkout link in the same tab and comes back to this page. Every upgrade prompt elsewhere in the UI now leads to this page instead of opening a new tab. A self-hosted server, or a cell that cannot reach cetra-control, shows today's page. This reverses D-P-76's "the cell knows no prices" and "no direct Checkout link" (user, 2026-11-29; new D-P-77).

**Prerequisites.** cetra-control publishes the plan list and the start-checkout link of § Contract (Q, PR in `cetra-ai/cetra-control`). The cell side can be built and tested before that ships, against the contract and a test server.

**Read first.**
- `AGENTS.md`.
- `docs/mvp-decisions.md` § Track P: D-P-9, D-P-15, D-P-29, D-P-32, D-P-38, D-P-50, D-P-76, and D-P-77 (added by P5).
- `docs/spec/09-api.md` § Orgs (the entitlements row), `docs/spec/11-ui.md` § Settings, the **Plans** bullet, `docs/spec/12-operations.md` § Configuration, the `entitlements.*` rows.
- `crates/server/src/config.rs`: `EntitlementsConfig`, `validate_entitlements`, `validate_upgrade_url`.
- `crates/server/src/routes/entitlements.rs`, `crates/server/src/api/entitlements.rs`, `crates/server/src/entitlements/mod.rs` (`upgrade_url`).
- `crates/server/src/observability/heartbeat.rs`: `client()` (the outbound client pattern).
- `web/src/routes/$org/settings/plan.tsx` and its test, `web/src/components/plan/*`.

## What it is, and what it is not

When this plan is done, the owner of a Free org on us1 opens Settings → Plan and sees:
1. the current plan (Free), and a "Manage card and invoices" link to app.cetra.sh;
2. this month's units, "Counted live on this server.", with a warning and an Upgrade button at 80% and 100%;
3. the cards Free, Starter ($30/month) and Pro ($150/month, Recommended), each with cetra-control's feature lines, and on Starter and Pro a line "You gain: 2× the units, 120 days of data, …";
4. the Teams add-on ($300/month, on Pro), usage credits (price tiers, Buy credits), the comparison table, then today's Features and Limits;
5. "Upgrade to Pro" goes to `https://app.cetra.sh/orgs/<id>/checkout?plan=pro&return=…` in the same tab; after Stripe, the browser comes back to `/acme/settings/plan?checkout=done`, which says the plan updates in a moment and refreshes the entitlements until it does.

A member who is not an owner sees the same page with "Ask an owner to upgrade." instead of buttons. A locked feature in Features links to the card that unlocks it (a plain `<a href="#plan-pro">`; tests assert the `href` only).

Out of scope:
- a shared React component with app.cetra.sh (a later step, user 2026-11-29);
- the org's credit balance (§ Contract, item 3: cetra-control has no way to tell the cell yet; the credits card links to app.cetra.sh for the balance);
- cetra-control's side (Q owns it);
- self-hosted licence purchase (the Plan page keeps today's licence view).

## Decisions this plan relies on

| ID | Summary |
|---|---|
| D-P-9 | Plans and prices live in the control plane; a cell holds no plan table. Still true: the cell caches what the control plane publishes. |
| D-P-15 | `entitlements.upgrade_url` decides whether upgrade prompts show at all. Kept. |
| D-P-29 | The org id on the cell is the control plane's org id. |
| D-P-50 | `entitlements.control_plane = true` marks a cloud cell. |
| D-P-76 | Wording of the banner and the `plan_limit` prompt, kept. Its last two sentences ("Every button goes to `entitlements.upgrade_url` … with no direct Checkout link", "The cell shows no prices") are replaced by D-P-77. |
| D-P-77 (new) | Text below. |

**D-P-77 text** (P5 adds it to `docs/mvp-decisions.md` § Track P and edits D-P-76):

> Plan page offers (user, 2026-11-29). On a cloud cell the Plan page sells: cetra-control is the single source of plans and prices and publishes them at a public endpoint; the cell (`entitlements.control_plane = true` and `entitlements.control_plane_url` set) fetches it on demand, caches it 10 minutes (a failed fetch is retried after 1 minute, and the last good copy is served meanwhile), and serves it at `GET /api/v1/orgs/{org}/offers` with the org's checkout links. The page shows plan cards with cetra-control's feature lines, a Recommended badge (cetra-control's choice, on a plan above the current one), and "You gain: …", every limit that grows and every feature added, against the org's current limits (user). It shows the Teams add-on, the credit price tiers, cetra-control's comparison rows, then the org's own features and limits; a locked feature links to the cheapest card or add-on that unlocks it. Buttons go to cetra-control's start-checkout link in the same tab, returning to the Plan page; only owners get them, others read "Ask an owner to upgrade." (user). Every upgrade prompt elsewhere (banner, `plan_limit`, locked features, the data window) leads to the Plan page in the same tab, cloud and self-hosted alike (user); the Plan page alone links out. The usage shown is the cell's live count, and the page says so. Without the plan list (self-hosted, restore mode, or cetra-control unreachable since start) the page is the D-P-32 view with the outbound Upgrade button; the offers endpoint answers 404 when the cell has no plan list source (self-hosted, restore mode: the page falls back, rather than D-N-26's 503) and 503 while the list cannot be read. The fetch uses the heartbeat's plain client, not the SSRF-guarded egress client: the URL is the operator's configuration, as the telemetry endpoint is. `entitlements.control_plane_url` requires `entitlements.upgrade_url`, so the prompts elsewhere (gated on it, D-P-15) always show where the Plan page sells. On the Plan page the usage card carries the D-P-76 usage message with its button, for every member, and the org layout's banner is not shown there. Alternatives rejected (user): plans written into the cell (two sources), an iframe of app.cetra.sh, a shared component now.

**User answers (2026-11-29).**
- Gains line: every limit that grows, and every feature added.
- Prompts go to the Plan page everywhere, self-hosted included.
- Non-owners: the cards without buttons, "Ask an owner to upgrade.".

## Contract with cetra-control

Agreed with the Q session on 2026-11-29. Q's copy is `llmobs-control` `docs/19-plan-page/00-design.md` § Contract (branch `claude/plan-page`, commit `a432ce0`). Q's endpoint and page are not deployed yet, so the fallback matters.

1. **Plan list.** `GET {control_plane_url}/api/public/v1/plans`, no auth, JSON, `Cache-Control: public, max-age=300`, no CORS (server-side fetch only). Shape: § P2's `PlanList` (the wire types), with `"version": 1`; within version 1 Q only adds fields. `null` limits are unlimited. Free comes first; `comparison` has one cell per plan, in `plans` order. `credits` is `null` while billing or credits are off (the endpoint still answers 200). `points`, `comparison` and `credits.rows` are Q's texts, built from the catalog, which app.cetra.sh's billing page also draws. Unknown fields are ignored; unknown feature names are dropped; a missing field makes the answer unusable (the last good copy, or the fallback).
2. **Start-checkout link.** `GET {control_plane_url}/orgs/{org_id}/checkout` in the browser (a page of Q's web app), same tab, with exactly one of `plan=<plan id>`, `add_on=<add-on id>` or `credits=` (empty: Q's amount picker), and `return=<absolute URL>` without a `checkout` parameter. Q signs the user in if needed (a second sign-in can happen: Q's session is separate and lasts 30 days from the last visit to Q), checks the owner (else its billing page with the reason), goes to Stripe Checkout (Free + plan) or its preview and confirm (paid + plan or add-on; Free + add-on or credits gets the plan choice first), then redirects to `return` with `checkout=done` or `checkout=cancelled` appended. `return` must have exactly the origin of the org's own cell's `public_url` and be ASCII and at most 180 characters (it is encoded twice in Q's sign-in redirect), else it is ignored. When Q refuses (not an owner, past-due or cancelling plan, blocked credits, add-on not allowed), its page shows the reason with Back to `return` (`checkout=cancelled`). The list also carries `usage: {tiers, rows}` (the usage price table); the cell ignores it. `done` means Stripe accepted the payment, not that the cell has the plan: the entitlements push follows within seconds.
3. **Ids and meaning.** Plan ids equal the org token's `plan.id` (`OrgPlan.id`) and add-on ids its `add_ons` strings (Q's catalog ids: `free`, `starter`, `pro`, `teams`). Free is the one plan with `paid: false`, has id `free` and `price_cents: 0`, and comes first; every other plan has `paid: true` and `price_cents > 0`. `price_cents` is USD cents a month, tax excluded (Q's catalog is in cents: the cell keeps cents rather than AGENTS.md's f64 dollars, since it only displays them). `cents_per_1000` is the usage price per 1,000 units beyond the included units. Every text (`name`, `points`, `label`, `text`, `range`, `price`) is plain text, rendered escaped. The cell ignores `Cache-Control` (its own 10 minutes apply) and needs no `Content-Type` check beyond decoding JSON.
4. **Credit balance.** Not in this plan (Q, option (c)): "Buy credits" and "See your balance" on app.cetra.sh. A balance push is a later change if the user wants it.

## Versions

No new dependency. The server uses `reqwest`, `url` and `serde_json` already in its `Cargo.toml`.

## Phases and dependency graph

```
P1 (config key) ─► P2 (offers endpoint, OpenAPI, fixture) ─► P3 (prompts lead to the Plan page) ─► P4 (Plan page) ─► P5 (spec, decisions, docs, changelog)
```

The phases run one after another in one worktree: P2 and P3 share `schema.gen.ts`, P3 and P4 share `upgrade-button.tsx` and `plan.tsx`.

Rules for every phase:
- Prefix shell commands with `export PATH=$HOME/.local/share/nvm/v26.13.0/bin:$PATH;`.
- Rust phases: `cargo test -p cetra-server <filter>` for the touched tests only, then `cargo clippy -p cetra-server --all-targets -- -D warnings` and `cargo fmt --all` once before the commit.
- Web phases: `cd web && pnpm exec vitest run <paths> --maxWorkers=8`, `cd web && pnpm typecheck`, and `pnpm exec biome check <paths>` from the repo root.
- Never `just check` (the main session runs it once at the end, on another machine).
- Web tests render with `renderApp` from `@/test/render` and override endpoints with `server.use(http.get(...))` from `@/mocks/node`.

---

### P1: `entitlements.control_plane_url`

**Goal:** a cloud cell's configuration names cetra-control's base URL.

**Edit:**
- `crates/server/src/config.rs`
- `crates/server/src/observability/config_view.rs`
- `website/src/content/docs/docs/self-hosting/configuration-reference.md`
- `docs/spec/12-operations.md`

**Steps:**
1. In `EntitlementsConfig`, after `control_plane`, add:
   ```rust
   /// cetra-control's base URL, e.g. `https://app.cetra.sh` (D-P-77): where the cell reads the
   /// public plan list and where the Plan page's checkout links go. Only with `control_plane`.
   pub control_plane_url: Option<String>,
   ```
   Default `None`.
2. In `validate_entitlements`, after the `upgrade_url` check: when `control_plane_url` is `Some(raw)`:
   1. `let trimmed = raw.trim().trim_end_matches('/')`;
   2. it must parse with `url::Url::parse`, have scheme `http` or `https`, a host, no query, no fragment, no user info; otherwise `ConfigError::Invalid { key: "entitlements.control_plane_url", reason: "must be an http or https URL with no query or fragment" }`;
   3. `control_plane` must be true; otherwise `ConfigError::Invalid { key: "entitlements.control_plane_url", reason: "needs entitlements.control_plane = true" }`;
   4. `upgrade_url` must be set; otherwise `ConfigError::Invalid { key: "entitlements.control_plane_url", reason: "needs entitlements.upgrade_url" }` (D-P-77: the prompts are gated on it);
   5. store `Some(trimmed.to_owned())`.
3. `config_view.rs`: add `"entitlements.control_plane_url"` after `"entitlements.control_plane"` in the key list (`drop_query_and_fragment` already strips every URL value).
4. Configuration reference: a row after `entitlements.control_plane`: `` | `entitlements.control_plane_url` | | URL | unset | Set on a cloud cell only, with `entitlements.control_plane`: the control plane's base URL. The Plan page then shows its plans and checkout links. | ``. Check how the table writes the environment column for neighbouring keys (empty for them); write it the same way (empty).
5. Spec 12: a row after `entitlements.control_plane`: `` | `entitlements.control_plane_url` | | unset; on a cloud cell, with `entitlements.control_plane`: cetra-control's base URL, where the cell reads the plan list and the checkout links go (D-P-77) | ``.

**Tests** (`config.rs` tests module, next to `control_plane_parses_true`):
- `control_plane_url_defaults_to_unset`;
- `control_plane_url_is_trimmed`: `"https://app.cetra.sh/ "` with `control_plane = true` → `Some("https://app.cetra.sh")`;
- `control_plane_url_needs_the_control_plane`: set without `control_plane` → the `needs entitlements.control_plane = true` error;
- `control_plane_url_needs_an_upgrade_url`: set with `control_plane` but no `upgrade_url` → the `needs entitlements.upgrade_url` error (every other valid case of these tests sets `upgrade_url`);
- `control_plane_url_refuses_bad_urls`: `"ftp://x"`, `"https://x/?a=1"`, `"https://x/#f"`, `"not a url"`, `"https://u:p@x"` → the URL error;
- `control_plane_url_from_env`: `CETRA_ENTITLEMENTS__CONTROL_PLANE_URL` with `CETRA_ENTITLEMENTS__CONTROL_PLANE=true`;
- `config::tests::the_configuration_reference_matches_the_loader` passes;
- config_view: extend the planted-URL test with `entitlements.control_plane_url` = `"https://cp.example/?k=PLANTED"` → `"https://cp.example/"`.

**Done when:** `cargo test -p cetra-server config::` and `cargo test -p cetra-server config_view` pass; clippy and fmt clean.

**Commit:** `Add entitlements.control_plane_url`

---

### P2: the offers endpoint

**Goal:** `GET /api/v1/orgs/{org}/offers` serves cetra-control's cached plan list with the org's checkout links.

**Edit:**
- `crates/server/src/entitlements/offers.rs` (new)
- `crates/server/src/entitlements/mod.rs` (`pub(crate) mod offers;`)
- `crates/server/src/api/entitlements.rs` (the API types below)
- `crates/server/src/routes/entitlements.rs` (the route)
- `crates/server/src/http/mod.rs` (an `offers: crate::entitlements::offers::Offers` field on `AppInner`)
- `crates/server/src/serve.rs` and `crates/server/src/test_support/mod.rs` (the two `AppInner { … }` literals: build `let offers = Offers::new(&config);` before the literal, which moves `config`, and add `offers`)
- `crates/server/src/api/openapi.rs`
- `crates/server/src/api_examples.rs`
- `crates/server/tests/api_examples.rs` (a round-trip arm `"get_org_offers" => roundtrip::<OrgOffers>(&example.file)`, as `get_org_sso`'s)
- `crates/server/tests/openapi.rs` (`("get", "/api/v1/orgs/{org}/offers", "get_org_offers")` in `OPERATIONS`, next to `get_org_entitlements`)
- `fixtures/api/static/org-offers.json` (new), `fixtures/api/manifest.json` (regenerated by `just api-examples`)
- `crates/server/openapi.json`, `web/src/api/schema.gen.ts` (regenerated by `just openapi`)

**Steps:**

1. Wire types, in `offers.rs` (private to the cell, deserialized from cetra-control):
   ```rust
   /// cetra-control's `GET /api/public/v1/plans` (D-P-77). Unknown fields are ignored.
   #[derive(Debug, Clone, Deserialize)]
   pub(crate) struct PlanList {
       /// Must be 1.
       pub(crate) version: u32,
       pub(crate) plans: Vec<WirePlan>,
       #[serde(default)]
       pub(crate) recommended_plan: Option<String>,
       #[serde(default)]
       pub(crate) add_ons: Vec<WireAddOn>,
       #[serde(default)]
       pub(crate) credits: Option<WireCredits>,
       #[serde(default)]
       pub(crate) comparison: Vec<WireRow>,
   }
   #[derive(Debug, Clone, Deserialize)]
   pub(crate) struct WirePlan {
       pub(crate) id: String,
       pub(crate) name: String,
       pub(crate) price_cents: u64,
       pub(crate) paid: bool,
       pub(crate) limits: WireLimits,
       #[serde(default)]
       pub(crate) features: Vec<String>,
       #[serde(default)]
       pub(crate) points: Vec<String>,
   }
   /// `null` (or absent) = unlimited.
   #[derive(Debug, Clone, Default, Deserialize)]
   pub(crate) struct WireLimits {
       #[serde(default)] pub(crate) units_included: Option<u64>,
       #[serde(default)] pub(crate) units_cap: Option<u64>,
       #[serde(default)] pub(crate) ingest_spans_per_sec: Option<u64>,
       #[serde(default)] pub(crate) data_access_days: Option<u64>,
       #[serde(default)] pub(crate) max_seats: Option<u64>,
       #[serde(default)] pub(crate) max_projects: Option<u64>,
       #[serde(default)] pub(crate) max_alert_rules: Option<u64>,
       #[serde(default)] pub(crate) max_active_online_rules: Option<u64>,
       #[serde(default)] pub(crate) max_active_issue_sources: Option<u64>,
       #[serde(default)] pub(crate) max_annotation_queues: Option<u64>,
   }
   #[derive(Debug, Clone, Deserialize)]
   pub(crate) struct WireAddOn {
       pub(crate) id: String,
       pub(crate) name: String,
       pub(crate) price_cents: u64,
       pub(crate) plans: Vec<String>,
       #[serde(default)]
       pub(crate) features: Vec<String>,
       #[serde(default)]
       pub(crate) points: Vec<String>,
   }
   #[derive(Debug, Clone, Deserialize)]
   pub(crate) struct WireCredits {
       pub(crate) tiers: Vec<WireTier>,
       /// Q's texts of the tiers, drawn as they are.
       pub(crate) rows: Vec<WireTierRow>,
       pub(crate) min_dollars: u64,
       pub(crate) max_dollars: u64,
   }
   #[derive(Debug, Clone, Deserialize)]
   pub(crate) struct WireTier {
       #[serde(default)]
       pub(crate) up_to: Option<u64>,
       pub(crate) cents_per_1000: f64,
   }
   #[derive(Debug, Clone, Deserialize)]
   pub(crate) struct WireTierRow {
       pub(crate) range: String,
       pub(crate) price: String,
   }
   #[derive(Debug, Clone, Deserialize)]
   pub(crate) struct WireRow {
       pub(crate) key: String,
       pub(crate) label: String,
       pub(crate) cells: Vec<WireCell>,
   }
   #[derive(Debug, Clone, Deserialize)]
   pub(crate) struct WireCell {
       pub(crate) plan: String,
       pub(crate) text: String,
   }
   ```

2. Validation, `fn validate(list: &PlanList) -> Result<(), OffersError>`, every rule an `OffersError::Invalid(&'static str)` naming the rule (never the content):
   - `version == 1`;
   - 1 to 8 plans; the first has id `free`, `paid: false` and `price_cents: 0`; every other plan has `paid: true` and `1 <= price_cents <= 100_000_000`;
   - add-on `price_cents` in `1..=100_000_000`; an add-on's `plans` has no repeated id;
   - a whole list is refused for any broken rule (Q guarantees them; a partial page would mislead); ids match `^[a-z0-9_-]{1,32}$` and are unique;
   - at most 4 add-ons, same id rule, unique; each `plans` entry names a plan of the list;
   - `recommended_plan`, when set, names a plan of the list;
   - at most 40 comparison rows; each row has exactly one cell per plan, in the plans' order (`cell.plan == plans[i].id`);
   - every name, label, point and cell text is 1 to 200 characters; at most 20 points per plan or add-on;
   - credits: 1 to 8 tiers, every `up_to` but the last is `Some` and strictly increasing, the last is `None`; `cents_per_1000` finite and `>= 0`; `rows` has one entry per tier, every `range` and `price` 1 to 200 characters; `1 <= min_dollars <= max_dollars`.

3. Errors:
   ```rust
   #[derive(Debug, thiserror::Error)]
   pub(crate) enum OffersError {
       #[error("plan list request failed")]
       Request(#[source] reqwest::Error),
       #[error("plan list answered {0}")]
       Status(u16),
       #[error("plan list is larger than 256 KiB")]
       TooLarge,
       #[error("plan list is not valid JSON of the expected shape")]
       Decode,
       #[error("plan list is invalid: {0}")]
       Invalid(&'static str),
   }
   ```
   `Decode` drops the serde error (it can quote content).

4. Constants: `MAX_BODY_BYTES: usize = 256 * 1024`, `FRESH: Duration = 10 min`, `RETRY_AFTER: Duration = 60 s`, `REQUEST_TIMEOUT: Duration = 5 s`.

5. The cache:
   ```rust
   /// The cell's copy of cetra-control's plan list (D-P-77).
   pub(crate) struct Offers {
       /// `None` when the cell has no `control_plane_url` (self-hosted), or in restore mode.
       source: Option<Source>,
       cache: tokio::sync::Mutex<Cache>,
   }
   struct Source {
       client: reqwest::Client,
       /// `control_plane_url`, no trailing slash.
       base: String,
       /// `{base}/api/public/v1/plans`.
       url: String,
   }
   #[derive(Default)]
   struct Cache {
       list: Option<Arc<PlanList>>,
       /// Clock time of the last successful fetch, ns.
       fetched_at: Option<i64>,
       /// Clock time of the last attempt, ns.
       tried_at: Option<i64>,
   }
   impl Offers {
       pub(crate) fn new(config: &ServerConfig) -> Self;
       /// The control plane's base URL; `None` without a source.
       pub(crate) fn base(&self) -> Option<&str>;
       /// The plan list, fetched when stale. `None`: no source, or no fetch has succeeded yet.
       pub(crate) async fn get(&self, now_ns: i64) -> Option<Arc<PlanList>>;
   }
   ```
   - `new`: `source` is `Some` only when `config.entitlements.control_plane` and `control_plane_url` is `Some` and `!config.restore_mode`; `url = format!("{base}/api/public/v1/plans")`. The client is `crate::observability::heartbeat::client(REQUEST_TIMEOUT)` (call it; it already sets no redirects, the timeout, the `cetra/<version>` user agent and `no_proxy()` in tests); on `Err`, log `tracing::warn!("plan list: no HTTP client")` and use `source: None`.
   - "within `FRESH` of `now_ns`" means `0 <= now_ns - fetched_at < FRESH` in ns; a `fetched_at` after `now_ns` (the clock went back) counts as stale. Same rule for `tried_at` and `RETRY_AFTER`.
   - `get`, in order:
     1. no source → `None`;
     2. lock the cache (one fetch at a time; others wait and read its result);
     3. if `fetched_at` is within `FRESH` of `now_ns` → return `list`;
     4. if `tried_at` is within `RETRY_AFTER` of `now_ns` → return `list` (stale or `None`);
     5. set `tried_at = now_ns`; `fetch()`; on `Ok(list)` store it and `fetched_at = now_ns`; on `Err(e)` `tracing::warn!(error = %e, "plan list: fetch failed")` and keep the old list;
     6. return `list`.
   - `fetch`: GET with `Accept: application/json`; a non-2xx is `Status`; reject a `Content-Length` above `MAX_BODY_BYTES` with `TooLarge`; read the body chunk by chunk (`response.chunk()`), `TooLarge` past the limit; `serde_json::from_slice` → `Decode`; then `validate`.

6. API types, in `api/entitlements.rs` (cell → web). Limits follow the cell convention: omitted = unlimited.
   ```rust
   /// `GET /api/v1/orgs/{org}/offers` (D-P-77): cetra-control's plans, for the Plan page.
   #[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
   pub struct OrgOffers {
       /// Free first, then the plans on sale, in display order.
       pub plans: Vec<PlanOffer>,
       /// The plan cetra-control marks Recommended. Omitted for none.
       #[serde(default, skip_serializing_if = "Option::is_none")]
       pub recommended_plan: Option<String>,
       pub add_ons: Vec<AddOnOffer>,
       /// Omitted while cetra-control sells no credits.
       #[serde(default, skip_serializing_if = "Option::is_none")]
       pub credits: Option<CreditsOffer>,
       /// cetra-control's comparison rows, one cell per plan in `plans` order.
       pub comparison: Vec<ComparisonRow>,
       /// The org's billing page on cetra-control: card, invoices, credit balance.
       pub billing_url: String,
       /// Whether the caller may buy (an org owner). The checkout links are omitted otherwise.
       pub can_buy: bool,
   }
   #[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
   pub struct PlanOffer {
       pub id: String,
       pub name: String,
       /// USD cents a month, tax excluded; 0 for Free.
       pub price_cents: u64,
       /// False for Free.
       pub paid: bool,
       pub limits: OfferLimits,
       /// The cell features the plan grants; names the cell does not know are dropped.
       pub features: Vec<Feature>,
       /// cetra-control's feature lines.
       pub points: Vec<String>,
       /// Omitted for Free and when `can_buy` is false.
       #[serde(default, skip_serializing_if = "Option::is_none")]
       pub checkout_url: Option<String>,
   }
   /// A plan's limits. An omitted limit is unlimited. The ten limits Q publishes: not
   /// `ingest_burst` nor `audit_retention_days` (deliberately: the cards do not show them).
   #[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
   pub struct OfferLimits {
       #[serde(default, skip_serializing_if = "Option::is_none")] pub units_included: Option<u64>,
       #[serde(default, skip_serializing_if = "Option::is_none")] pub units_cap: Option<u64>,
       #[serde(default, skip_serializing_if = "Option::is_none")] pub ingest_spans_per_sec: Option<u64>,
       #[serde(default, skip_serializing_if = "Option::is_none")] pub data_access_days: Option<u64>,
       #[serde(default, skip_serializing_if = "Option::is_none")] pub max_seats: Option<u64>,
       #[serde(default, skip_serializing_if = "Option::is_none")] pub max_projects: Option<u64>,
       #[serde(default, skip_serializing_if = "Option::is_none")] pub max_alert_rules: Option<u64>,
       #[serde(default, skip_serializing_if = "Option::is_none")] pub max_active_online_rules: Option<u64>,
       #[serde(default, skip_serializing_if = "Option::is_none")] pub max_active_issue_sources: Option<u64>,
       #[serde(default, skip_serializing_if = "Option::is_none")] pub max_annotation_queues: Option<u64>,
   }
   #[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
   pub struct AddOnOffer {
       pub id: String,
       pub name: String,
       pub price_cents: u64,
       /// The plan ids it can be added to.
       pub plans: Vec<String>,
       pub features: Vec<Feature>,
       pub points: Vec<String>,
       /// Omitted when `can_buy` is false.
       #[serde(default, skip_serializing_if = "Option::is_none")]
       pub checkout_url: Option<String>,
   }
   #[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
   pub struct CreditsOffer {
       /// The usage price's tiers above the included units, in order; the last has no `up_to`.
       pub tiers: Vec<CreditTier>,
       /// Q's texts of `tiers`, one per tier.
       pub rows: Vec<CreditTierRow>,
       pub min_dollars: u64,
       pub max_dollars: u64,
       /// Omitted when `can_buy` is false.
       #[serde(default, skip_serializing_if = "Option::is_none")]
       pub buy_url: Option<String>,
   }
   #[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
   pub struct CreditTier {
       /// The month's total units this tier ends at. Omitted: no end.
       #[serde(default, skip_serializing_if = "Option::is_none")]
       pub up_to: Option<u64>,
       /// US cents per 1,000 units.
       pub cents_per_1000: f64,
   }
   #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
   pub struct CreditTierRow {
       /// "Up to 10M".
       pub range: String,
       /// "$0.04 per 1,000".
       pub price: String,
   }
   #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
   pub struct ComparisonRow {
       pub key: String,
       pub label: String,
       pub cells: Vec<ComparisonCell>,
   }
   #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
   pub struct ComparisonCell {
       pub plan: String,
       pub text: String,
   }
   ```
   `Feature` is the existing enum; map a wire name with `Feature::from_name`, dropping `None`.

7. Links, `pub(crate) fn org_offers(list: &PlanList, base: &str, public_url: &PublicUrl, org: &OrgRow, owner: bool) -> OrgOffers` in `offers.rs` (`PublicUrl` is `crate::config::PublicUrl`):
   - `return_url = public_url.join(&format!("/{}/settings/plan", org.slug))` (a `String`; slugs are `[a-z0-9-]`);
   - a `Url::parse_with_params` failure cannot happen for a validated `base` and a UUID; still map it to `None` for that link (no `unwrap`);
   - `checkout(pairs)` = `Url::parse_with_params(&format!("{base}/orgs/{org_id}/checkout"), pairs + [("return", return_url)])`;
   - a plan's `checkout_url` = `checkout([("plan", id)])` when `owner && paid`;
   - an add-on's = `checkout([("add_on", id)])` when `owner`;
   - credits' `buy_url` = `checkout([("credits", "")])` when `owner` (`credits=`: Q's amount picker);
   - the `return` URL carries no query (Q appends `checkout=…`) and is ASCII and at most 180 characters (Q's limit); when longer or not ASCII (an extreme `public_url`), the links are built without the `return` pair, so the user stays on Q after Checkout; test `a_return_over_180_characters_is_left_out`;
   - `billing_url = format!("{base}/orgs/{org_id}/billing")`;
   - `can_buy = owner`.

8. Route in `routes/entitlements.rs`, `GET /api/v1/orgs/{org}/offers`, `Access::Org { perm: OrgPerm::View, session_only: false }`, `documented: true`. Handler: `let now = state.clock.now_ns();` then `let Some(base) = state.offers.base() else { return Err(ApiError::NotFound) };` then `state.offers.get(now)`; `None` → `ApiError::Unavailable { detail: "The plan list is not available right now." }`; else `org_offers(&list, base, &state.config.public_url, &access.org, access.role == OrgRole::Owner)`.

9. OpenAPI: operation `get_org_offers`, tag `orgs`, summary "Read the plans the org can buy", description "On a cloud cell, cetra-control's plans, add-ons and credit prices, with the org's checkout links (D-P-77). 404 on a server without a control plane; 503 while the plan list cannot be read. Any org member.", path param `org` "Org UUID or slug.", 200 `OrgOffers`, errors the literal slice `&[401, 403, 404, 429, 503]` (check `AUTH_ERRORS`'s value and use it plus 503, written out). Register the new schemas next to `OrgEntitlements`.

10. Fixture `fixtures/api/static/org-offers.json`: an owner's answer for `acme` (id `01900000-0000-7000-8000-000000000010`, base `https://app.example.com`, public URL as the other fixtures), with cetra-control's real catalog: Free (100,000 units, cap 100,000, 200 spans/s, 30 days, 1 seat, 1 project, 1 of each rule), Starter ($30: 200,000 units, 2,000 spans/s, 120 days, unlimited seats and projects, 20 alert rules, 10 online rules, 3 issue sources, 3 queues), Pro ($150: 400,000 units, 20,000 spans/s, 1,825 days, everything unlimited, `retention_management`), `recommended_plan: "pro"`, Teams ($300, plans `["pro"]`, features `["project_roles"]`, points `["Project roles", "Single sign-on"]`), credits (tiers 10,000,000 @ 4, 50,000,000 @ 3, none @ 2; rows "Up to 10M" / "$0.04 per 1,000", "10M to 50M" / "$0.03 per 1,000", "Above 50M" / "$0.02 per 1,000"; $50 to $10,000), and the comparison rows Price, Units included, Data access, Ingest rate, Seats, Projects, Alert rules, Online evaluation rules, Issue sources, Annotation queues, Retention management, Teams. Points as app.cetra.sh's `planPoints` writes them today. The example is static (no handler runs): add `example("get_org_offers", params(&[("org", "acme")]), BTreeMap::new(), "static/org-offers.json", "application/json")` next to `get_org_entitlements` in `api_examples.rs`. The round-trip test (`tests/api_examples.rs`, `roundtrip`) deserializes the file as `OrgOffers` and requires it byte-canonical: `serde_json::to_string_pretty` of the value, fields in struct order, f64 written `4.0`, no `null`s (omit `None`s), and a trailing newline. Write it by hand, then make it canonical by running the round-trip test once and copying the expected text it prints, or with a throwaway test that prints `to_string_pretty` (not committed); `just api-examples` does not rewrite static files.

11. `just openapi`, then `just api-examples` (rewrites `fixtures/api/manifest.json`).

**Tests** (`offers.rs` and `routes/entitlements.rs`, with a local axum stub for cetra-control on 127.0.0.1, as `heartbeat.rs` tests do; `Offers` unit tests call `Offers::new(&config)` and `get(now)` with chosen `now` values; route tests use `TestApp::with_config(|c| { c.entitlements.control_plane = true; c.entitlements.upgrade_url = Some(…); c.entitlements.control_plane_url = Some(stub_base) })` and move time with `app.state.clock.advance(…)`; logs with `crate::test_support::capture_logs`):
- `validate_accepts_the_fixture_list`;
- `validate_refuses_version_2`;
- `validate_refuses_a_list_without_free_first`, `validate_refuses_paid_free_or_free_paid` (a second `paid: false` plan; a paid plan at 0 cents);
- `a_clock_that_went_back_refetches`;
- `validate_refuses` — one case per rule of step 2 (no plans, 9 plans, bad id, duplicate id, add-on on an unknown plan, unknown recommended plan, row with a missing cell, row cells out of order, empty point, 201-char label, 21 points, tiers not increasing, last tier with an end, NaN price, rows not one per tier, min > max);
- `unknown_fields_and_features_are_ignored`;
- `get_fetches_once_while_fresh` (two calls 9 min apart → one request);
- `get_refetches_after_ten_minutes`;
- `a_failed_fetch_serves_the_last_good_copy`;
- `a_failed_fetch_is_retried_after_a_minute_not_before`;
- `a_body_over_256_kib_is_refused` (with and without `Content-Length`);
- `a_redirect_is_not_followed`;
- `no_source_without_control_plane_url`, `no_source_in_restore_mode`;
- `the_fetch_error_logs_no_content` (capture logs, stub answers a body with a planted string → absent);
- `offers_route_answers_404_on_self_hosted`;
- `offers_route_answers_503_while_unreachable`;
- `offers_route_gives_owners_checkout_links`: the plan link is `https://<stub>/orgs/<id>/checkout?plan=pro&return=<public_url>/acme/settings/plan` (decode and compare);
- `offers_route_gives_admins_no_links` (`can_buy` false, no `checkout_url`, no `buy_url`, `billing_url` present);
- `free_has_no_checkout_link`;
- `api_examples::examples_are_up_to_date` passes.

**Done when:** `cargo test -p cetra-server offers`, `cargo test -p cetra-server --test api_examples`, `cargo test -p cetra-server --test openapi` and `cargo test -p cetra-server api_examples` pass; `just openapi` and `just api-examples` leave no diff after a second run; clippy and fmt clean; `cd web && pnpm typecheck`.

**Commit:** `Serve cetra-control's plan list to the Plan page`

---

### P3: upgrade prompts lead to the Plan page

**Goal:** every upgrade button outside the Plan page is a same-tab link to `/$org/settings/plan`.

**Edit:**
- `web/src/components/plan/upgrade-button.tsx`
- `web/src/components/plan/locked-feature.tsx`, `locked-feature.test.tsx`
- `web/src/components/plan/plan-limit-prompt.tsx`, `plan-limit-prompt.test.tsx`
- `web/src/components/plan/usage-banner.tsx`, `usage-banner.test.tsx`
- `web/src/components/time-range/time-range-picker.tsx` (and its test if it asserts the link)
- `web/src/routes/$org/$project/settings/general.tsx`, `web/src/routes/$org/$project/settings/members.tsx`
- `web/src/ee/org-sso/org-sso-settings.tsx`, `web/src/ee/org-sso/provider-section.tsx`, `web/src/ee/project-roles/member-access-panel.tsx`, `web/src/ee/scim/provisioning-settings.tsx`
- `web/src/routes/$org/settings/audit-log.tsx`
- `web/src/routes/$org/settings/plan.tsx`: replace its `UpgradeButton` use by a local `OutboundUpgradeButton({ url, label })` holding the pre-P3 markup verbatim (`url === undefined` → `null`; `<Button asChild size="sm" variant="outline"><a href={url} target="_blank" rel="noopener noreferrer">{label}<ExternalLink aria-hidden="true" /></a></Button>`), called as before with `upgradeUrl` and `upgradeLabel(plan)`; P4 keeps it for the fallback
- `web/src/components/annotation-queues/queue-dialog.test.tsx` and any other test that renders a `PlanLimitPrompt`, `LockedFeature` or `UpgradeButton` without `renderApp` (find them: `rg -l "render\(" $(rg -l "Upgrade for more|Upgrade" web/src --glob '*.test.tsx')` and check each for `renderApp`)
- tests that assert the Upgrade link's `href` or `target`: find them with `rg -l "upgrade_url|Upgrade" web/src --glob '*.test.tsx'`, and edit only those whose assertions on the link change (most assert `entitlementsFixture.upgrade_url` as the `href`)

**Steps:**
1. `UpgradeButton` becomes:
   ```tsx
   /**
    * Leads to the org's Plan page in the same tab (D-P-77). Renders nothing when the instance
    * sets no `entitlements.upgrade_url` (D-P-15): there is nothing to upgrade to.
    */
   export function UpgradeButton({ org, label = "Upgrade" }: { org: string; label?: string })
   ```
   It calls `useOrgEntitlements(org)` and returns `null` when `upgradeUrl === undefined`; otherwise `<Button asChild size="sm" variant="outline"><Link to="/$org/settings/plan" params={{ org }}>{label}</Link></Button>` (TanStack `Link`), no icon, no `target`.
2. `LockedFeature({ feature, org })`: drop `upgradeUrl`, pass `org` to `UpgradeButton`.
3. `PlanLimitPrompt`, `UsageBanner`, `WindowNote` in `time-range-picker.tsx`, `general.tsx`: pass `org` instead of `url`; remove the `upgradeUrl` props and variables that no longer have a use (`members.tsx` → `member-access-panel.tsx`, `org-sso-settings.tsx` → `provider-section.tsx` thread `upgradeUrl` only for `LockedFeature`: replace with `org`, which they have or receive).
4. Every test asserting `href` = the fixture's `upgrade_url` now asserts `href` = `/acme/settings/plan` (or the test's org) and no `target`.
5. `locked-feature.test.tsx`, `plan-limit-prompt.test.tsx`, `queue-dialog.test.tsx` and every other test found by the Edit list's search render without `renderApp`, so they now need a router and a query client: render inside a `RouterProvider` whose router has one root route rendering the component, with `createMemoryHistory({ initialEntries: ["/"] })`, inside a `QueryClientProvider` (retry off), as `web/src/components/home/project-card.test.tsx` does (its `createRootRoute` / `createRouter` setup); `await router.load()` before asserting. A `Link` to `/$org/settings/plan` needs no matching route to render its `href` (TanStack builds it from the path); verify the `href` in the first test, and if it renders without one, add a second route with path `/$org/settings/plan` to the test router. The entitlements come from the default MSW handlers (the `acme` fixture, `upgrade_url` set); the no-URL case overrides `GET /api/v1/orgs/:org/entitlements` with `server.use`.

**Tests:**
- `upgrade-button` behaviour through `locked-feature.test.tsx`: the link goes to `/acme/settings/plan`, same tab; no link when `upgrade_url` is absent;
- `plan-limit-prompt.test.tsx`: "Upgrade for more" goes to the Plan page;
- `usage-banner.test.tsx`: "Upgrade" / "Manage plan" go to the Plan page;
- the touched callers' tests still pass.

**Done when:** vitest on every edited test file and `web/src/components/plan/`, typecheck, biome pass.

**Commit:** `Send upgrade prompts to the Plan page`

---

### P4: the Plan page sells

**Goal:** with offers, the Plan page shows the cards, gains, add-on, credits and comparison; without, today's view.

**Edit:**
- `web/src/routes/$org/settings/plan.tsx`, `plan.test.tsx`
- `web/src/components/plan/offers.ts` (new), `offers.test.ts` (new)
- `web/src/components/plan/plan-cards.tsx` (new)
- `web/src/components/plan/feature-label.ts` (`FEATURE_NAMES` moves here)
- `web/src/components/plan/usage-banner.tsx`, `usage-banner.test.tsx` (export `usageMessage`; no banner on the Plan page)
- `web/src/api/queries-settings.ts` (`orgOffersQuery`)
- `web/src/mocks/plan-scenario.ts`, `plan-scenario.test.ts` (scenario limits = Q's catalog)

**Steps:**
1. `queries-settings.ts`: `export function orgOffersQuery(org: string) { return { ...$api.queryOptions("get", "/api/v1/orgs/{org}/offers", orgInit(org)), retry: false, staleTime: 5 * 60_000 }; }`.
2. `offers.ts`, pure functions:
   ```ts
   type Offers = Schema<"OrgOffers">;
   type PlanOffer = Schema<"PlanOffer">;
   type Limits = Schema<"OrgLimits">; // the org's current limits, omitted = unlimited
   /** "$30", "$150", "$0". */
   export function formatPrice(cents: number): string;
   /** The org's current plan among the offers: `plan.id`, or "free" when absent. */
   export function currentPlanId(plan: Schema<"OrgPlan">): string;
   /** The cards above the current plan: price higher than the current card's (all paid cards when the current id is not listed). */
   export function isUpgrade(offers: Offers, card: PlanOffer, currentId: string): boolean;
   /** "You gain" items for `card` against the org's `limits` and `features` (D-P-77). */
   export function gains(card: PlanOffer, limits: Limits, features: Schema<"Feature">[]): string[];
   /** The anchor of the cheapest upgrade card, else add-on, that grants `feature`: "plan-pro", "add-on-teams"; undefined for none. */
   export function unlockAnchor(offers: Offers, feature: Schema<"Feature">, currentId: string): { anchor: string; name: string } | undefined;
   ```
   `gains` rules, in this order, each limit included only when the current value is finite and the card's is unlimited or larger:
   | Limit | Text when the card's is unlimited | Otherwise |
   |---|---|---|
   | `units_included` | "unlimited units" | `${r}× the units` when `r = card / current` is an integer ≥ 2, else `${n} units` |
   | `data_access_days` | "unlimited data access" | `${d / 365} years of data` when divisible by 365 (`1 year` for 365), else `${n} days of data` |
   | `ingest_spans_per_sec` | "unlimited ingest" | `${r}× the ingest rate` (integer ≥ 2), else `${n} spans/s ingest` |
   | `max_seats` | "unlimited seats" | `${n} seats` |
   | `max_projects` | "unlimited projects" | `${n} projects` |
   | `max_alert_rules` | "unlimited alert rules" | `${n} alert rules` |
   | `max_active_online_rules` | "unlimited online evaluation rules" | `${n} online evaluation rules` |
   | `max_active_issue_sources` | "unlimited issue sources" | `${n} issue sources` |
   | `max_annotation_queues` | "unlimited annotation queues" | `${n} annotation queues` |
   then one item per card feature not in `features`, its name from `FEATURE_NAMES` (move that map from `plan.tsx` into `feature-label.ts` and export it). Numbers use `numbers.format`. A current value of 0 counts as finite, and a ratio over 0 falls back to the number.
3. `plan-cards.tsx`: `PlanCards({ org, offers, entitlements })`, `AddOnCards`, `CreditsCard`, `Comparison`:
   - each plan card is an `<article id={`plan-${id}`} aria-labelledby>` with name, `formatPrice` + "/month" (Free: "$0"), badge "Current plan" (current) or "Recommended" (`recommended_plan`, not current, `isUpgrade`), the points with check icons, then `You gain: <items joined by ", ">.` when `isUpgrade` and items exist;
   - footer: current → "Your current plan" (aria-hidden); `checkout_url` set and `isUpgrade` → `<Button asChild><a href={checkout_url}>Upgrade to {name}</a></Button>` (primary when recommended, else outline); `checkout_url` set and a paid card below → "Switch to {name}" outline; not `can_buy` and `isUpgrade` → "Ask an owner to upgrade." muted text; Free card when not current → nothing;
   - add-on card `id={`add-on-${id}`}`: name, price "/month", points, "Available on <plan names joined>.", badge "Included" when `entitlements.plan.add_ons` has it; button "Add {name}" when `checkout_url` set and the current plan is in `plans` and not included; else when the current plan is not in `plans`, a link "See {first plan name}" to `#plan-<id>`;
   - credits card (when `offers.credits`): title "Usage credits", text "Prepaid usage beyond your plan's units, from $<min> to $<max>.", a table of `credits.rows` (columns "Units this month" and "Price"), a "Buy credits" button to `buy_url` when set and the current plan is paid, and a link "See your balance" to `billing_url` (same tab);
   - comparison: a table `aria-label="Compare plans"`, header the plan names, rows `offers.comparison` (row label as `th scope="row"`).
4. `plan.tsx`:
   1. read `useQuery(orgOffersQuery(org))` beside the entitlements. Three states: **pending** → the plan card renders without its action, and one `Skeleton` (`h-64 w-full`) stands where the plans, add-ons, credits and comparison go; the Features and Limits are not shown yet, and no outbound Upgrade button renders; **error** (any status) → the fallback (step 4); **success** → the selling layout (step 3). Never throw on an offers error.
   2. route `validateSearch: (search: Record<string, unknown>): { checkout?: "done" | "cancelled" } => ({ checkout: search.checkout === "done" || search.checkout === "cancelled" ? search.checkout : undefined })`; the field is optional, so existing `<Link to="/$org/settings/plan">` callers need no `search`.
   3. order with offers: plan card (title the plan name; actions: a link "Manage card and invoices" to `billing_url`, same tab), usage section, `PlanCards` (section heading "Plans", `id="plans"`), add-ons, credits, comparison, then today's two cards "Features" and "Limits", unchanged in name (so their `region` names stay).
   4. without offers: today's page, with the outbound upgrade button kept local to `plan.tsx` (`target="_blank"`, `ExternalLink` icon, `upgrade_url`, label `upgradeLabel(plan)`), as `UpgradeButton` was before P3.
   5. usage section: under the meter, "Counted live on this server." (muted; both layouts). At `usage.notice` `warning` or `reached`, a `role="alert"` line with `usageMessage(entitlements)` (exported from `usage-banner.tsx`, D-P-76's wording) and, with offers, a link button labelled `upgradeLabel(plan)` to `#plans`; without offers, no button (the plan card's outbound button is there). This shows for every member. `UsageBanner` returns `null` on the Plan page: `useMatchRoute()({ to: "/$org/settings/plan", params: { org } })` truthy → `null`, so an owner never sees the message twice.
   6. features list: a locked feature with `unlockAnchor` shows "Available on Pro" / "Available with the Teams add-on" as a link to `#<anchor>`; without one, today's `featureOffer` text.
   7. `checkout=done`: a `role="status"` notice "Thanks. Your new plan applies as soon as the payment is confirmed." While it waits, `plan.tsx` reads the entitlements with its own `useQuery({ ...orgEntitlementsQuery(org), refetchInterval })` (same key as the hook, so the page and every prompt update together), where:
      - `const planKey = (e) => [e.plan.id ?? "free", ...e.plan.add_ons].join("+")`;
      - `const initial = useRef<string | undefined>(undefined)`: set to `planKey(data)` the first time data is present;
      - `const [startedAt] = useState(() => Date.now())`;
      - `refetchInterval: (q) => checkout === "done" && q.state.data !== undefined && planKey(q.state.data) === initial.current && Date.now() - startedAt < 60_000 ? 2000 : false`.
      When `planKey` changes, the notice reads "Your plan is now <name and add-ons, as the plan card's title>."; after 60 s unchanged it reads "Payment received. If the plan above has not changed yet, reload this page in a minute."; a credits purchase changes neither, so it ends on that text. `checkout=cancelled`: "Checkout was cancelled. Nothing changed." The notice stays until the user leaves the page.
5. `plan-scenario.ts`: the offers need no handler (the static fixture is served through `fixtures/api/manifest.json` for `acme`; `handlers.ts` is unchanged). Set `LIMITS` to Q's catalog so the gains read right: free `{units_included: 100000, units_cap: 100000, ingest_spans_per_sec: 200, ingest_burst: 5000, data_access_days: 30, max_seats: 1, max_projects: 1, max_alert_rules: 1, max_active_online_rules: 1, max_annotation_queues: 1, max_active_issue_sources: 1}`; starter `{units_included: 200000, ingest_spans_per_sec: 2000, ingest_burst: 20000, data_access_days: 120, max_alert_rules: 20, max_active_online_rules: 10, max_annotation_queues: 3, max_active_issue_sources: 3}`; pro `{units_included: 400000, ingest_spans_per_sec: 20000, ingest_burst: 100000, data_access_days: 1825}` and `features: ["retention_management"]` for pro; capped = starter plus `units_cap: 200000`. Fix any `plan-scenario.test.ts` assertion on the old values.

**Tests:**
`offers.test.ts` (cards from `fixtures/api/static/org-offers.json`; current limits written literally in the test: Free = `{units_included: 100000, units_cap: 100000, ingest_spans_per_sec: 200, data_access_days: 30, max_seats: 1, max_projects: 1, max_alert_rules: 1, max_active_online_rules: 1, max_active_issue_sources: 1, max_annotation_queues: 1}`, Starter = the Starter values of step 5; `units_cap` is never a gain):
- `gains` Free → Starter: `["2× the units", "120 days of data", "10× the ingest rate", "unlimited seats", "unlimited projects", "20 alert rules", "10 online evaluation rules", "3 issue sources", "3 annotation queues"]`;
- Free → Pro: starts `["4× the units", "5 years of data", "100× the ingest rate", …]` and ends with `"Retention management"`;
- Starter → Pro: `["2× the units", "5 years of data", "10× the ingest rate", "unlimited alert rules", …, "Retention management"]`, no seats or projects;
- a non-integer ratio writes the number ("300,000 units");
- an unlimited current limit adds nothing; a current 0 writes the number;
- 365 days → "1 year of data";
- a feature already held adds nothing;
- `unlockAnchor`: `retention_management` on Free → `plan-pro`; `project_roles` on Starter → `add-on-teams`; `saml` → undefined;
- `isUpgrade` with an unknown current id;
- `formatPrice(3000)` "$30", `formatPrice(0)` "$0", `formatPrice(2550)` "$25.50".

`plan.test.tsx`. The default handlers now answer the offers, so today's tests split:
- add a helper `withoutOffers(status: 404 | 503 = 404)` = `server.use(http.get("/api/v1/orgs/:org/offers", () => problemResponse(status, status === 404 ? "not_found" : "busy")))` (`problemResponse(status, code, options?)` from `@/test/problem`; the codes are the server's `ProblemCode` names for `NotFound` and `Unavailable`; check them in `crates/server/src/http/error.rs`);
- tests that read the Limits or Features region right after awaiting the heading (the audit retention and audit log ones) use `await screen.findByRole("region", { name: "Limits" })` (the regions appear only once the offers settle);
- every existing test that asserts an Upgrade or "Manage plan" link, or counts `"unlimited"`, calls `withoutOffers()` first and keeps its assertions (they describe the fallback);
- the usage, chart, totals, grace and Features/Limits tests run with the offers as they are, and must still pass (the "Features" and "Limits" regions keep their names);
- if an existing test fails for another reason, stop and report instead of changing its assertion.
Add:
- **shows the cards with prices, points and the recommended badge** (owner, entitlements of a Free org);
- **shows what each upgrade adds** ("You gain: 4× the units, …" on Pro);
- **upgrade buttons go to the checkout link in the same tab** (`href` = the fixture's `checkout_url`, no `target`);
- **a member who is not an owner reads "Ask an owner to upgrade."** (offers with `can_buy: false` and no links);
- **the current plan's card says so and has no button**;
- **locked features link to the card that unlocks them** (`href="#plan-pro"`);
- **the Teams card offers the add-on on Pro and points to Pro on Starter**;
- **credits show Q's tier rows, Buy credits and See your balance**;
- **the comparison table lists cetra-control's rows**;
- **Manage card and invoices goes to the billing page**;
- **usage says it is counted live, and warns at 80% and 100% with D-P-76's message and a link to `#plans`**;
- **shows no outbound Upgrade button while the offers load** (the offers handler awaits a promise the test resolves after asserting);
- **falls back to today's page when the offers answer 404** (and 503): no cards, the outbound Upgrade button with `target="_blank"`;
- **after checkout, says the plan updates and shows the new plan**: an entitlements handler with a call counter answers the Free fixture first and Starter from the second call; `renderApp("/acme/settings/plan?checkout=done")`; assert the waiting text, then `await screen.findByText("Your plan is now Starter.", {}, { timeout: 5000 })` (real timers: the 2 s interval runs once);
- **the org banner is not shown on the Plan page** (owner at 85%: one usage message, not two) — in `usage-banner.test.tsx` or here;
- **after a cancelled checkout, says nothing changed**.
`plan-scenario.test.ts`: a scenario answers the offers.

**Done when:** vitest on `web/src/routes/$org/settings/plan.test.tsx`, `web/src/components/plan/`, `web/src/mocks/plan-scenario.test.ts` passes; typecheck; biome. By hand: `just web-dev`, open `/acme/settings/plan` and `?plan=free-85`.

**Commit:** `Sell the cloud plans on the Plan page`

---

### P5: spec, decisions, docs, changelog

**Goal:** the spec, the decisions, the user docs and the changelog say what P1–P4 did.

**Edit:**
- `docs/mvp-decisions.md` (D-P-77 after D-P-76; D-P-76's last two sentences replaced by "Superseded for the buttons and prices by D-P-77."; D-P-32's "read-only Plan page" gains "(on a cloud cell it also sells the plans, D-P-77)")
- `docs/spec/11-ui.md` (the **Plans** bullet, including its "read-only Plan page" wording)
- `docs/spec/09-api.md` (the orgs table: the offers row)
- `docs/spec/12-operations.md` (the `restore_mode` row: the plan-list fetch is off too)
- `docs/roadmap.md` (track P's row: this plan, its PR)
- `website/src/content/docs/docs/platform/plans-and-licence.mdx` (§ Usage)
- `CHANGELOG.md` (`[Unreleased]` → `Added` and `Changed`)

**Steps:**
1. D-P-77: the text above.
2. Spec 11, Plans bullet: replace "Every … Upgrade button to `entitlements.upgrade_url`" wording for prompts with "lead to the Plan page" and add the cloud Plan page (sections in order, owner-only buttons, gains, unlock links, checkout return notice, live usage, fallback), citing D-P-77.
3. Spec 12, `restore_mode` row: add "the plan-list fetch (D-P-77)" to what is off.
4. Spec 09: next to the entitlements row: `GET /api/v1/orgs/{org}/offers` (any member): cetra-control's plan list cached 10 minutes, with the org's checkout links for owners; 404 without a control plane, 503 while the list cannot be read (D-P-77).
4. Docs § Usage: the banner, errors and locked features lead to the Plan page; on cetra Cloud the Plan page lists the plans and buys them through Stripe Checkout; self-hosted keeps its upgrade link. Keep `website/STYLE.md`; `just check-docs` terms.
5. CHANGELOG: Added "On cetra Cloud, the Plan page lists the plans, the Teams add-on and usage credits, and starts Checkout." Added "`entitlements.control_plane_url`." Changed "Upgrade buttons lead to the Plan page in the same tab instead of opening the upgrade URL."

**Tests:** none beyond `just check-docs` (main session, at the end).

**Done when:** `cd website && node scripts/check-terms.mjs` passes (the full `just check-docs` runs at the end, on the VM).

**Commit:** `Document the selling Plan page (D-P-77)`
