# Track FR — M1: the first project with the org (plan)

Every way of creating an org on a cell creates exactly one first project with it, in the same `meta.db` transaction (D-FR-1). The control plane's provisioning call (`POST /api/internal/v1/orgs`) never fails on a taken slug: it tries the derived slug, then random suffixes, then answers 503 `slug_unavailable` (D-FR-2). `POST /api/v1/orgs` takes an optional project name and answers a new `CreatedOrg` schema with the project; `/setup/workspace` makes one call instead of two, and the "New organization" dialog lands on the new project's traces page. The internal membership lookup returns each org's name (D-FR-10).

**Prerequisites:** the branch is cut from `claude/onboarding-design` (design PR cetra-ai/cetra#350). Nothing else.

**Read first:**
- `docs/plans/first-run/README.md` (whole file; D-FR-1, D-FR-2, D-FR-10 and § M1).
- `AGENTS.md` (rules: no compatibility layers, errors, privacy of logs, tests).
- `crates/server/src/meta/orgs.rs` (slug derivation, `fit`, `slug_candidates`, `insert_org_with_derived_slug`).
- `crates/server/src/meta/projects.rs` lines 1–130 (`insert_project`, `insert_project_with_derived_slug`).
- `crates/server/src/routes/internal_orgs.rs` (`create_org`, its tests).
- `crates/server/src/routes/orgs.rs` (`create_org`, `trimmed_name`, `field_error`, the tests).
- `crates/server/src/routes/projects.rs` lines 130–210 and 360–385 (`create_project`, `project_json`, `api_role`).
- `crates/server/src/routes/internal_members.rs` lines 45–90 (`lookup`).
- `crates/server/src/api/account.rs` (`OrgMembership`, `Project`, `CreateOrgRequest`), `crates/server/src/api/internal.rs` (`MembershipOrg`).
- `crates/server/src/api/common.rs` lines 140–280 (`ProblemCode`, `status`, `reason_phrase`), `crates/server/src/http/error.rs` lines 25–130 and 180–360 (`ApiError`, `problem`, `to_response`).
- `crates/server/src/api/openapi.rs`: `post_org` (≈ line 2426), `post_internal_org` (≈ 2586), the membership lookup (≈ 2735), the schema registration list (≈ 340–360), the 503 description (≈ 6806).
- `crates/server/src/api_examples.rs` (≈ 780–1010) and `crates/server/tests/api_examples.rs` (`static_files_match_their_types`).
- `web/src/routes/setup/workspace.tsx` and its test, `web/src/components/settings/new-org-dialog.tsx`, `web/src/components/org-switcher.test.tsx`, `web/src/mocks/writes.ts` (`post_org`) and `web/src/mocks/writes.test.ts` (`post_org names the org`).

## What it is, and what it is not

**When it is done:**
- `POST /api/internal/v1/orgs` creates the org, its owner membership and a project "Default" / `default` in one transaction, recording `org.created` then `project.created` (actor `control_plane`); no analytics event (there is no user). An idempotent retry (same id) creates nothing.
- Its slug is the derived slug, else (taken, or the `org` fallback) `<derived>-<6 random [a-z0-9]>`, five random candidates at most; when all are taken it answers **503** with problem code `slug_unavailable` and `Retry-After: 1`. Never 409 for a slug.
- `POST /api/v1/orgs` accepts `project_name` (optional, trimmed, 1–100 characters; field error key `project_name`). It creates the org and its project (named `project_name` with a derived slug, else "Default" / `default`), records `org.created` and `project.created`, sends the `org.created` and `project.created` analytics events, and answers 201 `CreatedOrg` = the `OrgMembership` fields plus `project: Project`. Its derived org slug keeps the numbered variants (`-2` … `-99`); an explicit org slug is never varied.
- The password setup and `[init]` are unchanged (they already create a project and keep their single audit record).
- `POST /api/internal/v1/memberships/lookup` answers `orgs: [{org_id, slug, name, role}]`.
- `/setup/workspace` makes one `POST /api/v1/orgs` with both names, then creates the key. The "New organization" dialog navigates to `/$org/$project/traces` of the created project.
- Specs 04, 09, 11, `docs/mvp-decisions.md` (D-P-29 and D-L-3 amended, § Track FR with D-FR-1, D-FR-2, D-FR-10), the roadmap row, `CHANGELOG.md`, the UI tour page, `fixtures/api`, `openapi.json` and `web/src/api/schema.gen.ts` follow.

**Out of scope:** the first screen's content (M3), project slug change and `slug_changeable` (M2, a sibling branch), analytics catalog changes (none needed: `org.created` and `project.created` exist), orgs that already have no project (left as they are, D-FR-1).

## Decisions this plan relies on

| ID | Summary |
|---|---|
| D-FR-1 | Every org creation creates exactly one first project in the same transaction; "Default"/`default` unless a name is given; `POST /api/v1/orgs` takes an optional project name and returns the project in its own schema; `/setup/workspace` sends the name there; not counted against `max_projects`; audit record and analytics event like any project creation, except the provisioning call has no analytics event and setup/`[init]` keep their single record. |
| D-FR-2 | Provisioning: derived slug; when taken or `org`, a random suffix at once; a few candidates, then 503 `slug_unavailable`, never 409. Form and setup keep the numbered variants. Accent handling unchanged. |
| D-FR-10 | The internal membership lookup returns each org's `name`. |
| D-P-29 | Internal org creation (amended here: it now creates the first project, and a slug it cannot find is 503). |
| D-L-3 | First run setup screens (amended here: `/setup/workspace` makes one org call that creates the project). |
| D-C-33 | The org home redirects an opening visit to a project (unchanged; it now always has one for new orgs). |

Plan-level choices (detail, not design; the design doc leaves them open):
- The `org` fallback is detected from the name, as D-FR-2 words it: `!name.chars().any(|ch| ch.is_ascii_alphanumeric())` (no ASCII letter or digit). A name "Org" derives `org` and tries it first like any other name.
- Random suffix: 6 characters of `[a-z0-9]` (36⁶ ≈ 2.2·10⁹), 5 candidates. The candidates are drawn **before** the write transaction with `rand::rng()`, so the future passed to `meta.write` holds no RNG (`ThreadRng` is not `Send`), and the meta function takes a plain list (testable without randomness).
- `CreatedOrg` lists the four `OrgMembership` fields explicitly plus `project` (no `#[serde(flatten)]`, so the OpenAPI schema is a plain object).
- The project in `CreatedOrg` carries `role: "admin"`, as `POST /orgs/{org}/projects` answers today (`project_json(&project, Some(Role::Admin))`; `Role` has no owner).
- The `slug_unavailable` problem: `status` 503, title "Service Unavailable", detail `"no free slug was found for the organization; retry"`, header `Retry-After: 1`.

## Versions

No new dependency. `rand` is already a dependency of `cetra-server` (`rand.workspace = true`, root requirement `0.10.3`, `Cargo.lock` resolves 0.10.4); the suffix uses `rand::RngExt::random_range` as `crates/server/src/ee/scim/filter.rs` tests do. The implementer confirms the trait name compiles with the pinned version and reports it.

## Phases and dependency graph

```
P1 (server: provisioning slug + 503 + lookup name)
 └─▶ P2 (server: first project on every org creation, CreatedOrg, fixtures, openapi, web mock)
      └─▶ P3 (web: /setup/workspace one call, New organization lands on traces)
           └─▶ P4 (docs: specs, decisions, roadmap, changelog, UI tour)
```

All phases are sequential: P1 and P2 both edit `routes/internal_orgs.rs`, `api/openapi.rs` and the generated files; P3 consumes P2's regenerated schema; P4 documents the final behaviour.

| Phase | Files |
|---|---|
| P1 | `crates/server/src/meta/orgs.rs`, `crates/server/src/api/common.rs`, `crates/server/src/http/error.rs`, `crates/server/src/routes/internal_orgs.rs`, `crates/server/src/api/internal.rs`, `crates/server/src/routes/internal_members.rs`, `crates/server/src/api/openapi.rs`, `crates/server/openapi.json`, `web/src/api/schema.gen.ts` |
| P2 | `crates/server/src/api/account.rs`, `crates/server/src/routes/orgs.rs`, `crates/server/src/routes/projects.rs`, `crates/server/src/meta/projects.rs`, `crates/server/src/routes/internal_orgs.rs`, `crates/server/src/api/openapi.rs`, `crates/server/src/api_examples.rs`, `crates/server/tests/api_examples.rs`, `fixtures/api/static/org-created.json` (new), `fixtures/api/manifest.json`, `fixtures/api/README.md`, `crates/server/openapi.json`, `web/src/api/schema.gen.ts`, `web/src/mocks/writes.ts`, `web/src/mocks/writes.test.ts`, the test module of `crates/server/src/routes/analytics.rs`, and the **test modules only** of the files listed in P2 § Test fallout |
| P3 | `web/src/routes/setup/workspace.tsx`, `web/src/routes/setup/workspace.test.tsx`, `web/src/components/settings/new-org-dialog.tsx`, `web/src/components/org-switcher.test.tsx` |
| P4 | `docs/spec/04-metadata-db.md`, `docs/spec/09-api.md`, `docs/spec/11-ui.md`, `docs/mvp-decisions.md`, `docs/roadmap.md`, `docs/plans/ea-enterprise-admin/README.md`, `CHANGELOG.md`, `website/src/content/docs/docs/get-started/ui-tour.mdx`, `website/src/content/docs/docs/reference/api/overview.mdx` |

**Machine load rule (every phase):** while iterating, run only the touched tests (`cargo nextest run -p cetra-server <filter>`, `pnpm --dir web exec vitest run <paths> --maxWorkers=8`). Compile and run the Rust tests of the phase once, right before the commit. The full `just check` runs once at the end of the plan, on the coordinating session's heavy host, not in a phase.

---

## P1 — Provisioning slug fallback, `slug_unavailable`, and the org name in the lookup

**Goal:** the provisioning call picks a free slug with random suffixes and answers 503 `slug_unavailable` when it cannot; the membership lookup returns each org's name.

**Edit:** `crates/server/src/meta/orgs.rs`, `crates/server/src/api/common.rs`, `crates/server/src/http/error.rs`, `crates/server/src/routes/internal_orgs.rs`, `crates/server/src/api/internal.rs`, `crates/server/src/routes/internal_members.rs`, `crates/server/src/api/openapi.rs`, `crates/server/openapi.json`, `web/src/api/schema.gen.ts` (the last two regenerated by `just openapi`, never by hand).

### Contracts

`crates/server/src/meta/orgs.rs`:

```rust
/// Random candidates the provisioning call tries after the derived slug (D-FR-2).
pub(crate) const PROVISIONING_RANDOM_SLUGS: usize = 5;

/// Length of a random slug suffix: `[a-z0-9]`, 36^6 values.
const RANDOM_SUFFIX_LEN: usize = 6;

const RANDOM_SUFFIX_CHARS: &[u8; 36] = b"abcdefghijklmnopqrstuvwxyz0123456789";

/// The provisioning call's slug candidates for `name` (D-FR-2): the derived slug, unless it
/// is the `org` fallback, then [`PROVISIONING_RANDOM_SLUGS`] slugs `<derived>-<suffix>`, each
/// cut to 48 characters like [`slug_candidates`]. The derived slug is left out when the name has no
/// ASCII letter or digit (the `org` fallback). Never the numbered variants.
pub(crate) fn provisioning_slug_candidates<R: rand::Rng + ?Sized>(
    name: &str,
    rng: &mut R,
) -> Vec<String>;

/// Inserts the org with the first free slug of `candidates`, in this transaction. `None`
/// when every candidate is taken. Callers with a chosen id check [`org_by_id_tx`] first, so
/// a conflict here is a slug conflict.
///
/// # Errors
///
/// Returns [`MetaError`] when an insert fails for another reason than a taken slug.
pub(crate) async fn insert_org_with_slug_candidates(
    conn: &mut SqliteConnection,
    id: OrgId,
    name: &str,
    candidates: &[String],
    now: i64,
) -> Result<Option<OrgRow>, MetaError>;
```

`fit` changes signature to take the suffix text, so both the numbered and random variants share it (update its two callers, `slug_candidates` and `derive_slug`):

```rust
/// `base` cut so that `base` + `suffix` is at most 48 characters, without a trailing `-`,
/// then `suffix`. `suffix` is empty or starts with `-`.
fn fit(base: &str, suffix: &str) -> String
```

(`slug_candidates` calls `fit(base, "")` then `fit(base, &format!("-{n}"))`; `derive_slug` calls `fit(&slug, "")`.)

`crates/server/src/api/common.rs` — new `ProblemCode` variant, placed after `RestoreMode`:

```rust
    /// The control plane's org creation found no free slug (D-FR-2). Retry.
    SlugUnavailable,
```

serialized `slug_unavailable` (the enum is `rename_all = "snake_case"`; check), `status()` 503, `reason_phrase()` `"Service Unavailable"` (add it to the `Self::Busy | Self::RestoreMode` arms).

`crates/server/src/http/error.rs` — new `ApiError` variant, placed after `OwnerNotAllowed`:

```rust
    /// The control plane's org creation found no free slug (503, D-FR-2). Problem
    /// `slug_unavailable`; the control plane retries.
    #[error("slug unavailable")]
    SlugUnavailable,
```

`problem()`: `Problem::new(ProblemCode::SlugUnavailable, Some("no free slug was found for the organization; retry".to_owned()))`. `to_response()`: add `Self::SlugUnavailable` to the arm that inserts `Retry-After: 1` (the `Self::Unavailable { .. } | …` arm).

`crates/server/src/api/internal.rs` — `MembershipOrg` gains `name`, between `slug` and `role`:

```rust
    /// The org's display name (D-FR-10).
    pub name: String,
```

### Steps

1. In `meta/orgs.rs`, change `fit` as above and update `slug_candidates` and `derive_slug`. Behaviour of both stays byte-identical (the existing test `slugs_match_the_shape_and_the_reserved_list` and `derived_slugs_skip_taken_values` must pass unchanged).
2. Add the constants and `provisioning_slug_candidates`:
   1. `base = slug_from_name(name)`.
   2. Start the list with `base` unless the name has no ASCII letter or digit (`!name.chars().any(|ch| ch.is_ascii_alphanumeric())`, which is when `slug_from_name` falls back to `org`, short of rare Unicode letters that lowercase to ASCII).
   3. Push `PROVISIONING_RANDOM_SLUGS` entries `fit(&base, &format!("-{suffix}"))`, where `suffix` is `RANDOM_SUFFIX_LEN` characters drawn as `RANDOM_SUFFIX_CHARS[rng.random_range(0..36)]` (add `use rand::RngExt;` at the top of `meta/orgs.rs`; the tests add `use rand::SeedableRng; use rand::rngs::StdRng;`, as `ee/scim/filter.rs`'s tests do).
   4. No dedup is needed (a duplicate only costs one more insert attempt).
3. Add `insert_org_with_slug_candidates`: for each candidate, `insert_org(conn, id, name, slug, now)`; `Ok(row)` → `Ok(Some(row))`; `Err(MetaError::Conflict(_))` → next; other error → return it. After the loop → `Ok(None)`. Same loop shape as `insert_org_with_derived_slug`.
4. Add `ProblemCode::SlugUnavailable` and `ApiError::SlugUnavailable` as in the contracts.
5. In `routes/internal_orgs.rs::create_org`:
   1. After `let id = …`, before `let now`, compute `let candidates = orgs::provisioning_slug_candidates(&name, &mut rand::rng());`.
   2. Add `Outcome::SlugUnavailable` (doc: "Every slug candidate is taken; nothing was written.").
   3. Reorder the transaction body so that an early `Ok(Outcome::…)` return never commits a partial creation (an `Ok` return commits the transaction; today the user writes come before the org insert, which could not fail before this change). The new order, all inside the same `meta.write` closure:
      - (a) the `org_by_id_tx` / `org_drop_exists_tx` checks, unchanged.
      - (b) `let existing = user_by_email_tx(conn, &email).await?;` and, when it is `Some(user)` with `user.disabled_at.is_some() || user.is_instance_admin`, `return Ok(Outcome::OwnerNotAllowed)` (nothing written yet).
      - (c) `let Some(org) = orgs::insert_org_with_slug_candidates(conn, id, &name, &candidates, now).await? else { return Ok(Outcome::SlugUnavailable); };` (nothing written yet: every failed insert wrote no row).
      - (d) the owner: when `existing` is `Some(user)`, the D148 defence exactly as today (only when `!user.email_proven()`: `delete_user_sessions`, `revoke_user_tokens` into `revoked`, `set_password_hash(None)`, `set_email_verified(…, ControlPlane)`); when `None`, `insert_user` exactly as today.
      - (e) `add_org_member`, then the `org.created` audit record, as today.
   4. Map `Outcome::SlugUnavailable` to `Err(ApiError::SlugUnavailable)`.
   5. Remove `insert_org_with_derived_slug` from this file's imports only if unused here (it stays in `meta/orgs.rs`: `routes/orgs.rs` and `bootstrap.rs` use it).
   6. Update the module's `create_org` doc comment: "… 409 when the id is being or was deleted, 503 `slug_unavailable` when no free slug is found."
6. In `routes/internal_members.rs::lookup`, set `name: org.name` in the `MembershipOrg` mapping (move `org.slug` and `org.name` out of `org`).
7. In `api/openapi.rs`:
   1. `post_internal_org`: append to the description: "The slug is derived from the name; when it is taken, or the name gives no ASCII letters or digits, a random suffix is added. When no free slug is found the call answers 503 `slug_unavailable`, which may be retried; 409 means only an id that is being or was deleted." Add `503` to the error list `&[400, 401, 403, 409, 422, 429]` → `&[400, 401, 403, 409, 422, 429, 503]`.
   2. Membership lookup description: replace the sentence "Lists the user's active orgs sorted by slug." with "Lists the user's active orgs sorted by slug, each with its id, slug, name and the user's role."
   (The shared 503 description at ≈ line 6806 stays as it is: `slug_unavailable` is internal and documented on `post_internal_org` only.)
8. Run `just openapi` to regenerate `crates/server/openapi.json` and `web/src/api/schema.gen.ts`.

### Tests

In `meta/orgs.rs` tests:
Shape checks below use a local test helper `fn has_random_suffix(slug: &str, base: &str) -> bool` (`slug` is `base`, `-`, then 6 characters of `[a-z0-9]`); no `regex` dependency.

- `provisioning_candidates_start_with_the_derived_slug`: with `StdRng::seed_from_u64(7)`, `provisioning_slug_candidates("Acme, Inc.", …)` has 6 entries; `[0] == "acme-inc"`; each of `[1..]` satisfies `has_random_suffix(_, "acme-inc")` and passes `validate_slug`.
- `provisioning_candidates_skip_the_org_fallback`: for `"!!!"` and `"日本"` → 5 entries, none equal to `"org"`, each satisfies `has_random_suffix(_, "org")`.
- `provisioning_candidates_fit_48_characters`: a 60-letter name → every candidate ≤ 48 characters, valid per `validate_slug`, ends with the 6-character suffix; no `--`.
- `a_name_that_derives_org_tries_it_first`: `"Org"` → `[0] == "org"`, 6 entries.
- `provisioning_candidates_keep_accent_handling`: `"José's org"` → `[0] == "jos-s-org"`.
- `slug_candidate_inserts_skip_taken_and_report_exhaustion`: in a test DB, insert orgs with slugs `a1`, `a2`; `insert_org_with_slug_candidates(["a1","a2","a3"])` → `Some` with slug `a3`; then `["a1","a2","a3"]` again with a new id → `None`, and no org row with that id exists.

In `api/common.rs` tests (the existing status test, ≈ line 521): `assert_eq!(ProblemCode::SlugUnavailable.status(), 503);` and its serialized form is `"slug_unavailable"`.

In `http/error.rs` tests: `slug_unavailable_is_503_with_retry_after`: `ApiError::SlugUnavailable.to_response()` → status 503, header `retry-after: 1`, body `code == "slug_unavailable"`.

In `routes/internal_orgs.rs` tests:
- The existing `slug_collision_gets_a_suffix` (≈ line 594) expects the numbered variant `…-2`: change its assertion to the random form (`acme-cloud-` plus 6 characters of `[a-z0-9]`, checked by hand) (keep its name). This is the only existing test P1 changes in this module.
- `a_name_without_letters_gets_a_random_slug`: name `"!!!"` → 201, slug is `org-` plus 6 characters of `[a-z0-9]` (checked by hand, no regex).
- The exhaustion path (503) cannot be forced through the route's randomness; it is covered by the meta test `slug_candidate_inserts_skip_taken_and_report_exhaustion` (no row written) and by `slug_unavailable_is_503_with_retry_after` (the response). Do not add an RNG seam to `AppState` for it.
- The existing `refuses_disabled_and_admin_owners` (≈ line 483) already checks that no org is written after the 422; it must keep passing after the reorder.
- The existing D148 test (an unproven existing account becomes the owner: its sessions, tokens and password go) keeps passing unchanged after the reorder; do not add a new one.
- The existing idempotency, dropping and dropped tests keep passing unchanged.

In `routes/internal_members.rs` tests: the existing `lookup_by_subject_lists_active_orgs_by_slug` (≈ line 268) compares the whole JSON answer: add each org's `name` to its expected JSON. New `lookup_returns_the_current_org_name`: rename one org with `orgs::rename_org` inside `app.state.meta.write` (this module has no signed-in session), then the next lookup returns the new name.

### Done when

```
cargo nextest run -p cetra-server meta::orgs routes::internal_orgs routes::internal_members api::common http::error
cargo test -p cetra-server --test openapi
just openapi   # leaves openapi.json and schema.gen.ts consistent; git diff shows only the `post_internal_org` text and 503, the new problem code, the lookup description and `MembershipOrg.name`
cargo clippy -p cetra-server --all-targets -- -D warnings
```

**Commit:** `Pick a random org slug on provisioning and return org names to the control plane`

---

## P2 — The first project on every org creation

**Goal:** `POST /api/internal/v1/orgs` and `POST /api/v1/orgs` create the org's first project in the same transaction; `POST /api/v1/orgs` takes `project_name` and answers `CreatedOrg`.

**Edit:** `crates/server/src/api/account.rs`, `crates/server/src/routes/orgs.rs`, `crates/server/src/routes/projects.rs`, `crates/server/src/meta/projects.rs`, `crates/server/src/routes/internal_orgs.rs`, `crates/server/src/api/openapi.rs`, `crates/server/src/api_examples.rs`, `crates/server/tests/api_examples.rs`, `fixtures/api/static/org-created.json` (new), `fixtures/api/manifest.json` (by `just api-examples`), `fixtures/api/README.md`, `crates/server/openapi.json` and `web/src/api/schema.gen.ts` (by `just openapi`), `web/src/mocks/writes.ts`, `web/src/mocks/writes.test.ts`, the `#[cfg(test)]` module of `crates/server/src/routes/analytics.rs`, and the `#[cfg(test)]` modules of the files in § Test fallout.

### Contracts

`crates/server/src/meta/projects.rs`:

```rust
/// Name of an org's first project when none is given (D-FR-1).
pub(crate) const FIRST_PROJECT_NAME: &str = "Default";
/// Slug of an org's first project when no name is given (D-FR-1).
pub(crate) const FIRST_PROJECT_SLUG: &str = "default";
```

`crates/server/src/api/account.rs` — `CreateOrgRequest` gains, after `slug`:

```rust
    /// Name of the org's first project. Trimmed to 1–100 characters; its slug is derived from
    /// it. Absent names it "Default", slug `default` (D-FR-1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_name: Option<String>,
```

and a new response type, after `OrgMembership`:

```rust
/// `POST /api/v1/orgs`: the new org, the caller's role (owner) and its first project (D-FR-1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct CreatedOrg {
    /// Org id.
    pub id: OrgId,
    /// URL slug.
    pub slug: String,
    /// Display name.
    pub name: String,
    /// The caller's role: always `owner`.
    pub role: OrgRole,
    /// The org's first project.
    pub project: Project,
}
```

`crates/server/src/routes/projects.rs`: `fn project_json` becomes `pub(crate) fn project_json` (no other change).

`fixtures/api/static/org-created.json` (canonical, 2-space JSON like the neighbours; `created_at` is the RFC 3339 form `Project` serializes):

```json
{
  "id": "01900000-0000-7000-8000-000000000010",
  "slug": "acme",
  "name": "Acme",
  "role": "owner",
  "project": {
    "id": "01900000-0000-7000-8000-000000000003",
    "org_id": "01900000-0000-7000-8000-000000000010",
    "slug": "default",
    "name": "Default",
    "trace_completion_timeout_s": 60,
    "role": "admin",
    "created_at": "2026-01-01T09:00:00.000000000Z"
  }
}
```

(Project id `…0003` is new; add it to `fixtures/api/README.md` § Fixed identifiers: "First project | `01900000-0000-7000-8000-000000000003`, slug `default`, name `Default`. `org-created.json` uses it; it is not in the dataset".)

### Steps

Imports each file will need (add exactly what the code uses; clippy rejects unused ones): `routes/internal_orgs.rs` — `crate::audit::catalog::ProjectAction`, `crate::meta::projects::{self, FIRST_PROJECT_NAME, FIRST_PROJECT_SLUG}`; `routes/orgs.rs` — `crate::api::account::CreatedOrg`, `crate::audit::catalog::ProjectAction`, `crate::auth::roles::Role`, `crate::meta::projects::{self, FIRST_PROJECT_NAME, FIRST_PROJECT_SLUG}`, `crate::routes::projects::project_json`; `api/openapi.rs` — `CreatedOrg` in its existing `super::account::{…}` import (≈ line 28).

1. Add the two constants in `meta/projects.rs`.
2. `routes/internal_orgs.rs::create_org`: right after `add_org_member` (and before the `org.created` audit record), insert the project with `projects::insert_project(conn, org.id, FIRST_PROJECT_NAME, FIRST_PROJECT_SLUG, None, now).await?`. After the `org.created` record, record `Event::new(ProjectAction::Created).org(id).project(project.id).target(TargetKind::Project, project.id)` with the same `ctx`. No analytics call. The 200 retry path (`Outcome::Existing`) creates nothing. The response body (`InternalOrg {id, slug}`) is unchanged.
3. `routes/orgs.rs::create_org`:
   1. After the slug validation, validate the project name: `let project_name = body.project_name.as_deref().map(|value| trimmed_name(value).map_err(|_| field_error("project_name", "must be 1 to 100 characters"))).transpose()?;`.
   2. In the transaction, after `add_org_member`: `let project = match &project_name { Some(name) => projects::insert_project_with_derived_slug(conn, org.id, name, None, now).await?, None => projects::insert_project(conn, org.id, FIRST_PROJECT_NAME, FIRST_PROJECT_SLUG, None, now).await? };`. No `max_projects` check (D-FR-1).
   3. After the `org.created` audit record, record `project.created` exactly as `routes/projects.rs::create_project` does (`.org(org.id).project(project.id).target(TargetKind::Project, project.id)`). The transaction returns `(org, project)`.
   4. After the commit: keep `record(&state, &CatalogEvent::OrgCreated, &Actor::principal(&principal))`, then add `record(&state, &CatalogEvent::ProjectCreated, &Actor { org_id: Some(org.id), org_role: Some(OrgRole::Owner), ..Actor::principal(&principal) })` — the same fields `Actor::org` sets for `create_project` (`Actor::org_role` is `crate::auth::roles::OrgRole`, a re-export of `crate::api::account::OrgRole`: one type).
   5. Answer `201` with `CreatedOrg { id, slug, name, role: OrgRole::Owner, project: project_json(&project, Some(Role::Admin)) }` (import `crate::auth::roles::Role` and `crate::routes::projects::project_json`). The handler's return type stays `Response`.
   6. Update the module's doc line if it describes `POST` (it does not today; leave it).
4. `api/openapi.rs`:
   1. Register `CreatedOrg` next to `OrgMembership` in the schema list (≈ line 353) and import it.
   2. `post_org`: response `json_of::<CreatedOrg>("The new organization, with its first project. The caller is its owner.")`; add a description: "Creates the org and its first project in one transaction: named `project_name`, else \"Default\" with slug `default`. A derived org slug takes the first free of `<slug>`, `<slug>-2` … `<slug>-99`; an explicit slug that is taken answers 409."
   3. `post_internal_org` description: add "The org is created with its first project, \"Default\" (slug `default`)."
5. `api_examples.rs`: add `example_status("post_org", "static/org-created.json", 201)` next to the other org examples; `tests/api_examples.rs::static_files_match_their_types`: add `roundtrip::<CreatedOrg>("static/org-created.json");` (import it). Write `fixtures/api/static/org-created.json` as above; run `just api-examples` to update `manifest.json`; update `fixtures/api/README.md`.
6. Run `just openapi`.
7. `web/src/mocks/writes.ts`: import `orgCreatedDocument from "../../../fixtures/api/static/org-created.json"`; `post_org` answers `{ ...orgCreatedDocument, name: trimmed(body.name) ?? orgCreatedDocument.name, project: { ...projectDocument, name: trimmed(body.project_name) ?? projectDocument.name } }` with status 201, where `projectDocument` is `fixtures/api/static/project.json` (`support-bot`; import it if `writes.ts` does not already): the mocks serve that project's pages, so "New organization" in `just web-dev` opens a page that exists. `writes.test.ts` "post_org names the org": also send `project_name: "Bot"` and assert `json.project.name === "Bot"` and `json.project.slug === "support-bot"`; add a case without `project_name` asserting `json.project.name === "Support bot"`. (Use whatever accessor helpers the file uses for nested objects, e.g. `part(json, "project")`.)
8. Fix the test fallout (below).

### Test fallout

Creating a first project changes what existing tests see after `POST /api/v1/orgs` or `POST /api/internal/v1/orgs`. Run the server's tests once after step 3 and fix every failing test **inside its `#[cfg(test)]` module only**, keeping each test's intent. Any failing test module under `crates/server/src/` may be changed under these rules, even if it is not in the list below (the list is what the grep found; an audit or analytics count assertion can live elsewhere). Expected places (from `grep -rn '"/api/v1/orgs")' crates/server/src` and `'internal/v1/orgs")'`): `routes/projects.rs` (project lists and the `max_projects: 1`/`2` limit tests now start with one project), `routes/orgs.rs`, `routes/internal_orgs.rs`, `routes/tokens.rs`, `routes/admin.rs`, `routes/api_keys.rs`, `routes/connections.rs`, `routes/evaluators.rs`, `routes/internal_users.rs`, `routes/invites.rs`, `routes/members.rs`, `routes/model_prices.rs`, `routes/playground.rs`, `ee/project_roles.rs`, `http/access_suite.rs`, `auth/principal.rs`, and any analytics or audit count assertion that now sees one more `project.created`. Allowed fixes: expect the extra `default` project in a list or count, raise a `max_projects` by one or assert the limit with the first project counted, use another slug where a test creates a project named `default`. Not allowed: changing non-test code to make a test pass, deleting a test, or `#[ignore]`. Report each changed test by name and why. If a failure points at a real bug, stop and report.

### Tests

New, in `routes/orgs.rs` tests:
- `a_new_org_comes_with_a_default_project`: `POST /api/v1/orgs {"name":"Widgets"}` → 201 `CreatedOrg` with `project.slug == "default"`, `project.name == "Default"`, `project.org_id == org.id`, `project.role == Some(OrgRole::Admin)`; `GET /api/v1/orgs/widgets/projects` lists exactly that project.
- `the_project_name_names_the_first_project`: `{"name":"Widgets","project_name":"  Support bot  "}` → `project.name == "Support bot"`, `project.slug == "support-bot"`; `{"name":"Gadgets","project_name":"Settings"}` → slug `settings-1`.
- `a_bad_project_name_is_a_field_error_and_creates_nothing`: `project_name: "   "` and a 101-character name → 400 with `errors[0].field == "project_name"`; `GET /api/v1/orgs` stays empty (no org was created).
- `org_and_project_creation_are_recorded`: after one create, audit rows `org.created` (target org) and `project.created` (target project) exist once each, details `{}` (the module's `audit_rows` helper returns target and details; check `org_id` of the `project.created` row with its own `SELECT org_id FROM audit_events WHERE action = 'project.created'`); no log line contains the org name, project name or email (extend `ada_creates_orgs_and_lists_only_hers`'s `capture_logs` checks to the project name).
- `the_first_project_counts_toward_max_projects_afterwards`: create an org, give it `max_projects: 1` with the same helper the `max_projects` tests in `routes/projects.rs` use (≈ line 614), then `POST /api/v1/orgs/{org}/projects` answers the plan limit (403 `plan_limit`): the first project was created without a limit check and is counted from then on.
New, in `routes/analytics.rs` tests (its `#[cfg(test)]` module is in P2's Edit list), next to `a_handler_event_reaches_posthog` and with the same helpers (`Receiver::start`, `posthog_app`, `wait_for_named`):
- `creating_an_org_sends_org_and_project_created`: a signed-in user (`app.seed()`'s cookie) `POST /api/v1/orgs {"name":"Widgets"}` → 201; `wait_for_named(&receiver, "org.created", 1, 2s) == 1` and `wait_for_named(&receiver, "project.created", 1, 2s) == 1`.

New, in `routes/internal_orgs.rs` tests:
- The existing `creates_org_and_new_owner` asserts `project_count_for(&app, id) == 0` (≈ line 342): change it to `1`, and widen its audit query (today filtered on `action = 'org.created'`) to `action IN ('org.created', 'project.created')` ordered by `seq`, expecting `org.created` then `project.created`, both actor `control_plane`, the second with target the project id.
- `provisioning_creates_the_default_project`: after 201, `crate::meta::projects::projects_of_org(app.state.meta.reader(), OrgId::from_uuid(id))` lists exactly one project, slug `default`, name "Default"; audit `project.created` exists once with actor kind `control_plane`.
- `a_retry_creates_no_second_project`: the same request again → 200, `project_count_for == 1` and one `project.created`.
- `a_refused_owner_creates_no_project`: the 422 path → `project_count_for == 0`.

`tests/api_examples.rs`: the new roundtrip. `writes.test.ts`: the cases above.

### Done when

```
cargo nextest run -p cetra-server
cargo test -p cetra-server --test openapi --test api_examples
just api-examples && just openapi   # no diff after the run
cargo clippy -p cetra-server --all-targets -- -D warnings
pnpm --dir web exec vitest run src/mocks/writes.test.ts --maxWorkers=8
pnpm --dir web run typecheck
```

(`typecheck` (`gen:routes && tsc -b`) may report errors in `web/src/routes/setup/workspace.tsx` or `new-org-dialog.tsx` if the generated types break them; P3 fixes those files. Report any such error; do not edit them here.)

**Commit:** `Create the first project with every new org`

---

## P3 — `/setup/workspace` in one call, and "New organization" lands on the traces

**Goal:** the web uses `POST /api/v1/orgs`'s project: the setup page makes one org call then the key, and the dialog opens the new project's traces page.

**Edit:** `web/src/routes/setup/workspace.tsx`, `web/src/routes/setup/workspace.test.tsx`, `web/src/components/settings/new-org-dialog.tsx`, `web/src/components/org-switcher.test.tsx`.

### Steps

1. `workspace.tsx`:
   1. `type Step = "org" | "key";` and remove the `createProject` mutation and the `project` state.
   2. Keep `org` state as `Schema<"CreatedOrg"> | undefined`.
   3. `orgError = step === "org" && problem?.status === 400 ? fields.name : undefined;` and `projectError = step === "org" && problem?.status === 400 ? fields.project_name : undefined;`. `workspaceFormError`'s `underField` is `orgError !== undefined || projectError !== undefined` as today.
   4. `onSubmit`: client checks unchanged, except the project name is required only while `org` is undefined (the project comes with the org). When `org` is undefined: `setStep("org")`, `currentOrg = await createOrg.mutateAsync({ body: { name: orgName.trim(), project_name: projectName.trim() } })`, `setOrg(currentOrg)`, refresh `me` exactly as today. Then `setStep("key")` and create the key on `projectRef(currentOrg.slug, currentOrg.project.slug)` with the same body as today (`{ kind: "secret", name: "Default" }`). `setCreated({ org: currentOrg.slug, project: currentOrg.project.slug, projectName: currentOrg.project.name, secret })`.
   5. The project field shows `org ? org.project.name : projectName`, is disabled when `pending || org !== undefined`, and its description is `"Created."` when `org` is set (same as the org field). Error: `clientErrors.project_name ?? projectError`.
2. `new-org-dialog.tsx` `onSuccess`: after the `me` refetch and `onDone()`, `navigate({ to: "/$org/$project/traces", params: { org: data.slug, project: data.project.slug } })`. Nothing else changes (the dialog has no project field: the first project is "Default", D-FR-1).
3. Tests (`workspace.test.tsx`), exact changes:
   1. Imports: replace `orgFixture` (`org.json`) with `orgCreated from "../../../../fixtures/api/static/org-created.json"`; keep `projectFixture`. Add `const created = { ...orgCreated, project: projectFixture };` (project slug `support-bot`, so the key path `acme/support-bot` and every `/acme/support-bot/traces` expectation stay as they are).
   2. `handlers(options: { org?: () => Response; key?: () => Response } = {})`: drop the `project` option, the `projectCalls` array and the `POST /api/v1/orgs/:org/projects` handler; the default org answer is `HttpResponse.json(created, { status: 201 })`; return `{ orgBodies, keyCalls }`.
   3. "creates the org, the project and a secret key, then shows the key" → rename "creates the org with its project and a secret key, then shows the key"; `expect(calls.orgBodies).toEqual([{ name: "Acme", project_name: "Support bot" }]);`; delete the `projectCalls` assertion; the rest unchanged.
   4. "does not create the org again when the project fails": delete it (there is no project step; "retries only the key when the key fails" covers the retry).
   5. "opens the new project after creating it": its `org` override answers `HttpResponse.json(created, { status: 201 })` instead of `orgFixture`; the rest unchanged.
   6. "shows an invalid project name under its field": `handlers({ org: () => problemResponse(400, "bad_request", { errors: [{ field: "project_name", message: "must be 1 to 100 characters" }] }) })`; expect the message, `Project name` has `aria-invalid="true"`, `Organization name` is **not** disabled and has no `aria-invalid`, and `queryByText("Created.")` is null (nothing was created).
   7. "retries only the key when the key fails": delete the `projectCalls` assertion; after the first failure add `expect(screen.getByLabelText("Organization name")).toBeDisabled(); expect(screen.getByLabelText("Project name")).toBeDisabled(); expect(screen.getAllByText("Created.")).toHaveLength(2);`.
   8. "shows an unlisted failure": `handlers({ key: () => problemResponse(503, "busy") })`; same expectation ("Service Unavailable").
   9. "shows a fallback when the request never reached the server": `handlers({ org: () => HttpResponse.error() })`; same expectation.
   10. The other tests are unchanged.

4. Tests (`org-switcher.test.tsx`): "creates an organization and opens it" answers the `CreatedOrg` shape and asserts the router lands on the new project's traces path (`/beta/default/traces` or whatever the test's org and project slugs are); mock what that page loads exactly as other tests that render a project page do (look for an existing test that renders `/$org/$project/traces` and reuse its handlers); if the test only checks the location, assert the location.

### Tests

`workspace.test.tsx` (rename/replace as stated):
- The cases of step 3: one `POST /api/v1/orgs` with `{ name: "Acme", project_name: "Support bot" }`, then one key `POST` on `acme/support-bot`.
- "shows an invalid organization name under its field": unchanged behaviour, the error comes from the same call.
- "requires both names", "retries only the key when the key fails", "explains rate limiting at any step", "keeps going when me cannot be refreshed", "opens the new project after creating it", and the others: kept, adapted to one org call.

`org-switcher.test.tsx`:
- "creates an organization and opens it": its `POST /api/v1/orgs` handler answers `{ ...orgCreated, id: "01900000-0000-7000-8000-000000000011", slug: "beta", name: "Beta", project: { ...orgCreated.project, org_id: "01900000-0000-7000-8000-000000000011" } }` (with `orgCreated` the imported `fixtures/api/static/org-created.json`, project slug `default`; the id differs from Acme's so the switcher's keys stay unique), and pushes the four org fields (without `project`) to `orgs`, as today. The test asserts `body` equals `{ name: "Beta" }` and `await waitFor(() => expect(router.state.location.pathname).toBe("/beta/default/traces"))`; delete the old `/beta` pathname and `"Beta"` heading assertions and the `GET /api/v1/orgs/beta/projects` handler (the org home is no longer visited). The test checks the navigation only, not what the traces page renders.
- The slug, reserved, generic failure and name error cases: unchanged expectations, handlers return the new shape on success.

### Done when

```
pnpm --dir web exec vitest run src/routes/setup/workspace.test.tsx src/components/org-switcher.test.tsx src/mocks/writes.test.ts --maxWorkers=8
pnpm --dir web run typecheck
pnpm --dir web exec biome check src/routes/setup src/components/settings src/components/org-switcher.test.tsx
```

**Commit:** `Create the workspace in one call and open a new org on its traces`

---

## P4 — Specs, decisions and docs

**Goal:** the specs, decisions, roadmap, changelog and user docs describe M1's behaviour.

**Edit:** `docs/spec/04-metadata-db.md`, `docs/spec/09-api.md`, `docs/spec/11-ui.md`, `docs/mvp-decisions.md`, `docs/roadmap.md`, `docs/plans/ea-enterprise-admin/README.md`, `CHANGELOG.md`, `website/src/content/docs/docs/get-started/ui-tour.mdx`, `website/src/content/docs/docs/reference/api/overview.mdx`.

### Steps

1. **Spec 04** § Identity & tenancy, after the SQL block's following paragraph about invites (≈ line 101): add "Every new org is created with its first project in the same transaction (D-FR-1): the control plane's provisioning call, `POST /api/v1/orgs`, the password setup and `[init]`. Its name is the one given (`POST /api/v1/orgs`'s `project_name`, the setup form, `init.project`), else \"Default\" with slug `default`. It is created before entitlements apply and never counts against `max_projects` at creation. Orgs created before this change may have no project."
2. **Spec 09**:
   1. Line 33 (error codes): add `slug_unavailable` to the code list and the sentence "`slug_unavailable` is 503: the control plane's org creation found no free slug (D-FR-2), and the call may be retried."
   2. Line 64 (orgs row): after `GET/POST /api/v1/orgs`, describe the POST: "`POST` takes `{name, slug?, project_name?}` and answers `CreatedOrg`, the org with `role: owner` and its first `project` (D-FR-1); a derived slug takes the first free of `<slug>`, `<slug>-2` … `<slug>-99`, a taken explicit slug is 409".
   3. Line 78 (internal endpoints): `POST /api/internal/v1/orgs` "creates an org with the control plane's id, its owner and its first project \"Default\" (`default`), D-P-29, D-FR-1; the slug is derived from the name, with a random 6-character suffix when it is taken or the name has no ASCII letters or digits, and 503 `slug_unavailable` when five random candidates are taken (D-FR-2); 409 only for an id that is being or was deleted"; the membership lookup "answers `{user_id?, orgs: [{org_id, slug, name, role}]}`" (D-FR-10).
3. **Spec 11** line 10: "`/setup/workspace` … first run: one form, then the \"Send your first trace\" screen (D-L-3); `/setup/workspace` creates the org with its project in one call, then the key (D-FR-1)". § Settings → Org (line 254): replace the sentence "\"New organization\" is in the org switcher and \"New project\" on the org home." with "\"New organization\" is in the org switcher; the new org comes with its first project, whose traces page it opens (D-FR-1). \"New project\" is on the org home."
4. **`docs/mvp-decisions.md`**:
   1. D-P-29: replace "no default project." with "it creates the org's first project \"Default\" (`default`) in the same transaction (amended by D-FR-1); a slug it cannot find answers 503 `slug_unavailable`, never 409 (D-FR-2)."
   2. D-L-3: replace "That page creates the org, the project and a secret key with three calls" with "That page creates the org with its project in one call, then a secret key (amended by D-FR-1)".
   3. If `docs/mvp-decisions.md` already has a `## Track FR` section (the design PR may add it), amend its D-FR-1, D-FR-2 and D-FR-10 rows instead of adding a section. Otherwise add a section `## Track FR — First run` at the end of the track sections (after the last `## Track …` section, before any non-track section that follows), with a table whose header is copied from the neighbouring track tables (`| ID | Topic | Decision |`) holding D-FR-1, D-FR-2 and D-FR-10, each a summary of the design doc's row with its rejected alternatives, ending with "(design: `docs/plans/first-run/README.md`)". M2 adds D-FR-6 to the same section.
5. **`docs/roadmap.md`** row FR: status `**Design** in review` → `**M1** in review`; the plans cell becomes "design README (M1–M3b), `m1-plan.md` and `first-trace.md` (M4)".
6. **`docs/plans/ea-enterprise-admin/README.md`** § Audit log, "Orgs and projects." bullet: append "An org's creation, by a user or by the control plane, also records its first project's `project.created` in the org's log (D-FR-1)."
7. **`CHANGELOG.md`** § `[Unreleased]`:
   - `### Added`: "Every new organization comes with its first project, named Default unless you name it, so it opens on that project's traces."
   - `### Changed`: "`POST /api/v1/orgs` accepts `project_name` and answers the new org with its first `project`." and "The control plane's org creation adds a random suffix to a taken slug and answers 503 `slug_unavailable` when it finds none; the membership lookup returns each org's name."
8. **`ui-tour.mdx`** § Where you land: replace "An organization without projects opens on its home page." with "A new organization comes with its first project, so it opens on that project's traces. An organization without projects opens on its home page." Check the sentence with `website/STYLE.md` (no banned terms).
9. **`reference/api/overview.mdx`** error-code table: add, after the `restore_mode` row, `| \`slug_unavailable\` | 503 | An organization creation by the control plane found no free slug; retry. |`. Check the sentence with `website/STYLE.md` (no banned terms; `just check-docs` runs `check-terms.mjs`).

### Tests

Docs only: `cd website && node scripts/check-terms.mjs` (or the recipe's equivalent) on the changed page; `just check-docs` runs at the end of the plan.

### Done when

```
git diff --stat   # only the Edit list
cd website && node --test scripts/ && node scripts/check-terms.mjs
```

**Commit:** `Document the first project with the org`

---

## After the phases

- Sonnet code review of the whole branch against `origin/main` and this plan; fixes by an implementer with an exact brief.
- `just check` once on the heavy host.
- PR against `main`, based on the design branch (`claude/onboarding-design`), saying so; M1 and M2 ship in the same release (D-FR-6); whichever merges second regenerates `openapi.json` and `schema.gen.ts`.
