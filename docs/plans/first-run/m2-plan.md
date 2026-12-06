# Track FR — M2: project slug change until a key exists (plan)

A project's slug can change while no API key was ever created for the project (D-FR-6). The single-project read gains `slug_changeable` for project admins and above, `PATCH /api/v1/projects/{project}` accepts `slug` while that holds (the key check and the change are one conditional `UPDATE` inside the `meta.db` write), the change is recorded as `project.slug_changed`, and the project settings page shows a slug input when the slug can change and moves to the project's new URL after a change.

**Prerequisites:** the design branch `claude/onboarding-design` (PR #350), which this branch is cut from. Nothing from M1.

**Read first:**
- `docs/plans/first-run/README.md`: D-FR-6 and § Milestones (M2).
- `crates/server/src/routes/projects.rs`: `routes`, `get_project`, `project_detail`, `update_project`, `project_json`, `slug_error`, `field_error`, the test module (helpers `audit_rows`, `signed_in`, `add_member`, `support_bot`).
- `crates/server/src/meta/projects.rs`: `insert_project`, `update_project`, `ProjectPatch`, the test module.
- `crates/server/src/meta/orgs.rs`: `validate_project_slug`, `SlugError`.
- `crates/server/src/meta/mod.rs`: `MetaDb::write` (`BEGIN IMMEDIATE` on the one writer), `unique_or`.
- `crates/server/src/meta/api_keys.rs`: `insert_api_key`, `NewApiKey`.
- `crates/server/src/api/account.rs`: `Project`, `UpdateProjectRequest`.
- `crates/server/src/audit/catalog/project.rs`, `crates/server/src/audit/tests.rs` (`samples`).
- `crates/server/src/http/error.rs`: `ApiError::ConflictWith`.
- `crates/server/src/api/openapi.rs`: the `let patch_project = operation(…)` binding (near line 2494); `crates/server/tests/openapi.rs`: the error-code lint (near line 1544).
- `web/src/routes/$org/$project/settings/general.tsx` and its test; `web/src/lib/deletions.ts` (`removeProjectReads`); `web/src/components/settings/unsaved-changes.tsx`.

## What it is, and what it is not

When it is done:
- `GET /api/v1/projects/{project}` answers `slug_changeable: true|false` to a caller whose effective project role is admin (org owners and admins, and project-admin overrides); the field is absent for members, viewers, API keys, in `GET /orgs/{org}/projects`, in the `POST` and `PATCH` answers, and in the setup response.
- `PATCH /api/v1/projects/{project}` with `slug` changes the slug while no row of `api_keys` has the project's id (secret or public, revoked or expired included). Otherwise `409`. A taken slug is `409` with a `slug` field error. The current slug sent again is a no-op that is never refused.
- The change writes one `project.slug_changed` audit record in the same transaction.
- Project settings → General shows a Slug input in the Project card when `slug_changeable` is true, saves it with the name, and navigates to the project's new URL.

Out of scope:
- The first screen's inline name and slug form and its "Rename" dialog (M3b).
- The first project with the org (M1, in parallel).
- Org slugs (stay permanent).
- `docs/mvp-decisions.md` § Track FR: the D-FR decisions are added when the design PR merges, not here.

## Decisions this plan relies on

| ID | Summary |
|---|---|
| D-FR-6 | Slug changeable until any API key was created for the project; check and change in one `meta.db` write; `slug_changeable` on the single-project read only, for project admins and above; own audit action; new slug under the creation rules, never derived from the name; the UI moves to the new URL. |
| D-EA-2 | The audit record is written in the transaction of its change. |
| D-EA-5 | Details are allow-listed: no names or slugs. `project.slug_changed` has no details (like `project.renamed`). |
| D-L-5 / spec 11 § Settings | Settings cards: one Save per card, unsaved-changes guard. |

Choices made here from the code (no product question left):
- **Refusals.** A slug change on a project that has had a key is `409 conflict`, detail `slug fixed`, with the field error `{field: "slug", message: "cannot change once an API key was created for the project"}`. A taken slug is `409 conflict`, detail `slug taken` (the detail project create already uses), with `{field: "slug", message: "is taken"}`. Both use `ApiError::ConflictWith`. A malformed or reserved slug is `400` on `slug`, as on create.
- **Order of checks.** Field validation (name, slug, retention, timeout) and the retention entitlement come first, outside the transaction, as today. Inside the transaction, the slug is changed first; if it is fixed or taken, the transaction writes nothing else and the request fails, so a `PATCH` that carries a refused slug changes nothing.
- **Same slug.** A `slug` equal to the stored slug is skipped before the key check (no write, no audit), so a form that echoes the slug with a name change is never refused.
- **No trimming** of `slug`, as on create.

## Versions

No new dependency.

## Phases and dependency graph

```
P1 server ──▶ P2 contract + fixture ──▶ P3 web
   └────────────────────────────────▶ P4 specs, docs, changelog   (parallel with P2 and P3)
```

| Phase | Files |
|---|---|
| P1 | `crates/server/src/api/account.rs`, `crates/server/src/meta/projects.rs`, `crates/server/src/routes/projects.rs`, `crates/server/src/routes/auth.rs`, `crates/server/src/audit/catalog/project.rs`, `crates/server/src/audit/tests.rs`, `crates/server/src/api/openapi.rs`, `crates/server/tests/openapi.rs` |
| P2 | `crates/server/openapi.json`, `web/src/api/schema.gen.ts`, `fixtures/api/static/project.json` |
| P3 | `web/src/lib/project-slug.ts` (new), `web/src/lib/project-slug.test.ts` (new), `web/src/routes/$org/$project/settings/general.tsx`, `web/src/routes/$org/$project/settings/general.test.tsx` |
| P4 | `docs/spec/08-auth.md`, `docs/spec/09-api.md`, `docs/spec/11-ui.md`, `docs/plans/ea-enterprise-admin/README.md`, `website/src/content/docs/docs/platform/organizations.mdx`, `website/src/content/docs/docs/platform/audit-log.mdx`, `CHANGELOG.md`, `docs/roadmap.md` |

Machine load rule for every phase: run only the touched tests while iterating (`cargo test -p cetra-server <filter>`, `pnpm --dir web exec vitest run <paths> --maxWorkers=8`); the full `just check` runs once at the end of the plan on the heavy-run host, not in the phases.

---

## P1 — Server: `slug_changeable` and the slug change

**Goal:** the server reports whether a project's slug can change and changes it on `PATCH` under D-FR-6, with its audit record.

**Edit:** `crates/server/src/api/account.rs`, `crates/server/src/meta/projects.rs`, `crates/server/src/routes/projects.rs`, `crates/server/src/routes/auth.rs`, `crates/server/src/audit/catalog/project.rs`, `crates/server/src/audit/tests.rs`, `crates/server/src/api/openapi.rs`, `crates/server/tests/openapi.rs`.

### Contracts

`crates/server/src/api/account.rs`, in `Project`, after `last_ingest_at` and before `role`:

```rust
    /// Whether `PATCH` may change the slug: true while no API key was ever created for the
    /// project, revoked keys included (D-FR-6). Present when one project is read
    /// (`GET /projects/{project}`) by a project admin or above; absent for other roles, API
    /// keys, lists and the other answers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slug_changeable: Option<bool>,
```

`crates/server/src/api/account.rs`, in `UpdateProjectRequest`, after `name`:

```rust
    /// New URL slug, under the rules of project creation (2–48 characters of `[a-z0-9-]`, not
    /// `-` at either end or doubled, never `settings`). Accepted while no API key was ever
    /// created for the project (`slug_changeable`); otherwise `409`. A slug another project of
    /// the org uses is `409` with a `slug` field error. The current slug is accepted and changes
    /// nothing. Absent leaves the slug unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slug: Option<String>,
```

Every `Project { … }` literal gains `slug_changeable: None` — there are exactly three: `routes/projects.rs` `project_json`, `routes/auth.rs` (setup response, around line 205), and the test in `api/account.rs` (around line 451). `grep -rn "last_ingest_at: None," crates/server/src` must show each of them next to the new field (the hit in `routes/project_activity.rs` is another struct and does not change).

`crates/server/src/audit/catalog/project.rs`, a new variant after `Renamed`:

```rust
    /// Slugs are never recorded (D-EA-5).
    #[serde(rename = "project.slug_changed")]
    SlugChanged,
```

`crates/server/src/meta/projects.rs`, new items placed after `update_project`:

```rust
/// What [`change_project_slug`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SlugChange {
    /// The slug is the new one.
    Changed,
    /// An API key was created for the project (or the row is gone): nothing changed (D-FR-6).
    Fixed,
    /// Another project of the org has the slug: nothing changed.
    Taken,
}

/// Whether any API key was ever created for the project: a row of `api_keys`, secret or
/// public, revoked or expired included (D-FR-6).
///
/// # Errors
///
/// Returns [`MetaError::Db`] when the query fails.
pub(crate) async fn project_had_a_key<'e, E>(executor: E, id: ProjectId) -> Result<bool, MetaError>
where
    E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
{
    let exists: i64 =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM api_keys WHERE project_id = ?)")
            .bind(id.to_string())
            .fetch_one(executor)
            .await?;
    Ok(exists == 1)
}

/// Sets the slug and `updated_at` unless an API key was ever created for the project, in one
/// statement, so a key inserted in the same `meta.db` write (or committed before it) wins
/// (D-FR-6). The caller has validated `slug` with `validate_project_slug`.
///
/// # Errors
///
/// Returns [`MetaError`] when the update fails for another reason than a taken slug.
pub(crate) async fn change_project_slug(
    conn: &mut SqliteConnection,
    id: ProjectId,
    slug: &str,
    now: i64,
) -> Result<SlugChange, MetaError> {
    let result = sqlx::query(
        "UPDATE projects SET slug = ?1, updated_at = ?2 \
         WHERE id = ?3 AND NOT EXISTS (SELECT 1 FROM api_keys WHERE project_id = ?3)",
    )
    .bind(slug)
    .bind(now)
    .bind(id.to_string())
    .execute(&mut *conn)
    .await;
    match result {
        Ok(done) if done.rows_affected() == 1 => Ok(SlugChange::Changed),
        Ok(_) => Ok(SlugChange::Fixed),
        Err(error) => match unique_or(error, "slug taken") {
            MetaError::Conflict(_) => Ok(SlugChange::Taken),
            other => Err(other),
        },
    }
}
```

`crates/server/src/routes/projects.rs`, two constants next to `RETENTION_PLAN`:

```rust
/// The `409` detail and field message when the project has had an API key (D-FR-6).
const SLUG_FIXED: &str = "slug fixed";
const SLUG_FIXED_MESSAGE: &str = "cannot change once an API key was created for the project";
```

### Steps

1. `account.rs`: add the two fields above. Add `slug_changeable: None` to the test literal in `account.rs`. If the snapshot test there (`insta`) covers the `Project` JSON, the absent field leaves the snapshot unchanged; run it to confirm.
2. `routes/auth.rs`: add `slug_changeable: None` to the setup response's `Project` literal.
3. `audit/catalog/project.rs`: add `SlugChanged` as above. `audit/tests.rs`: add `ProjectAction::SlugChanged.into(),` to `samples()` right after `ProjectAction::Renamed.into(),`.
4. `meta/projects.rs`: add `SlugChange`, `project_had_a_key` and `change_project_slug` as above. `unique_or` is already imported.
5. `routes/projects.rs`, `project_json`: set `slug_changeable: None`.
6. `routes/projects.rs`, `project_detail` (shared with the assistant's `get_project_settings`, which then shows the field to admins too; that is accepted, it is the same read): after `last_ingest_at`, when `access.role == Some(Role::Admin)`, set `project.slug_changeable = Some(!projects::project_had_a_key(state.meta.reader(), access.project.id).await?)`. Otherwise leave it `None`. (`Role::Admin` is the top project role; org owners and admins are effective project admins.)
7. `routes/projects.rs`, `update_project`, before the transaction:
   1. After the name is trimmed, validate the slug: `let slug = match body.slug { None => None, Some(slug) => { orgs::validate_project_slug(&slug).map_err(slug_error)?; Some(slug) } };`.
   2. Change the write's return type from `()` to a local enum declared just above `update_project`:
      ```rust
      /// What the `PATCH` transaction did.
      enum ProjectUpdate {
          /// The row is gone; nothing was written.
          Missing,
          /// Every requested change was written.
          Updated,
          /// The slug can no longer change; nothing was written.
          SlugFixed,
          /// The slug is taken; nothing was written.
          SlugTaken,
      }
      ```
8. Inside the transaction:
   1. Extend the `old` query to read `slug` too: `SELECT name, slug, retention_days, CAST(…) FROM projects WHERE id = ?`, typed `Option<(String, String, Option<i64>, Option<i64>)>`, and destructure it as `let Some((old_name, old_slug, old_retention, old_timeout)) = old else { return Ok(ProjectUpdate::Missing); };` (today's `return Ok(())`). The write becomes `let outcome = state.meta.write(…).await?;`.
   2. Add `SlugChange` to the `use crate::meta::projects::{…}` import at the top of the file. Before any other write: `let slug_changed = match slug.as_deref() { Some(new) if new != old_slug => match projects::change_project_slug(conn, id, new, now).await? { SlugChange::Changed => true, SlugChange::Fixed => return Ok(ProjectUpdate::SlugFixed), SlugChange::Taken => return Ok(ProjectUpdate::SlugTaken) }, _ => false };`. Returning `Ok` commits a transaction that has written nothing.
   3. Keep the existing `update_project`, `Renamed`, `RetentionChanged` and `CompletionTimeoutChanged` code unchanged.
   4. After the `Renamed` record and before `RetentionChanged`: if `slug_changed`, record `Event::new(ProjectAction::SlugChanged).org(org_id).project(id).target(TargetKind::Project, id)` at `now`, the same way as `Renamed`.
   5. Return `Ok(ProjectUpdate::Updated)`.
9. After the write: `match outcome { ProjectUpdate::SlugFixed => return Err(slug_conflict(SLUG_FIXED, SLUG_FIXED_MESSAGE)), ProjectUpdate::SlugTaken => return Err(slug_conflict("slug taken", "is taken")), ProjectUpdate::Missing | ProjectUpdate::Updated => {} }`. The rest (`retention::apply_now`, re-read, `project_json(&project, role)`, `genai_log_events`) stays as it is; a `Missing` row still ends in the existing `NotFound` from the re-read. The answer's `slug_changeable` stays absent (`project_json`).
10. Add next to `slug_error`:
    ```rust
    /// `409` with a `slug` field error (D-FR-6).
    fn slug_conflict(detail: &'static str, message: &str) -> ApiError {
        ApiError::ConflictWith {
            detail,
            errors: vec![FieldError {
                field: "slug".to_owned(),
                message: message.to_owned(),
                position: None,
            }],
        }
    }
    ```
11. `api/openapi.rs`, `patch_project`: responses `&[400, 401, 403, 404, 409, 429]`, and add `.description(Some("A slug change is accepted while no API key was ever created for the project (`slug_changeable` on the project read); afterwards it is `409` with detail `slug fixed`. A slug another project of the org uses is `409` with detail `slug taken`. Both carry a `slug` field error."))` before `.parameters`. Follow the order of the `let delete_org = operation(…)` binding just below it (`.description` before `.securities`/`.parameters`); `patch_project` and `delete_org` are local `let` bindings near line 2494 and 2513, not functions.
12. `crates/server/tests/openapi.rs`, the error-code lint (around line 1544): remove `|| *id == "patch_project"` from the branch that expects `["400", "401", "403", "404", "429"]`, and add it to the branch `else if *id == "post_org_invite" || *id == "post_project"` (which expects `["400", "401", "403", "404", "409", "429"]`), so it reads `*id == "post_org_invite" || *id == "post_project" || *id == "patch_project"`.

### Tests

In `meta/projects.rs` tests (use `test_db`, `insert_org`, `insert_project`, a user from `crate::meta::users::insert_user` for `created_by` (`created_by` references `users(id)`; copy the `NewUser` literal of `signed_in` in `routes/projects.rs` tests), and `crate::meta::api_keys::insert_api_key` with a `NewApiKey` built like `key_with` in `routes/deletions.rs` tests (around line 705): `let minted = crate::auth::secret::new_key(KeyKind::Secret).unwrap();` and its `prefix` and `hash`, so each key has its own hash (`key_hash` is `UNIQUE`); `kind: "secret"` or `"public"`, `scopes: vec![KeyScope::Ingest]`):
- `a_project_without_keys_changes_its_slug`: `Changed`; `project_by_id` shows the new slug and `updated_at == now`.
- `a_key_fixes_the_slug`: after a secret key, `Fixed`, slug unchanged; `project_had_a_key` true.
- `a_revoked_or_public_key_also_fixes_the_slug`: a public key; and on another project a secret key with `revoked_at` set by SQL; both `Fixed`.
- `a_key_in_the_same_write_fixes_the_slug`: one `db.write` that inserts a key and then calls `change_project_slug`: `Fixed`.
- `a_taken_slug_is_reported`: two projects of one org; renaming the first to the second's slug gives `Taken`, both rows unchanged, and the transaction can still commit (the test's `write` returns `Ok`).
- `the_same_slug_in_another_org_is_free`: `Changed`.
- `project_had_a_key_is_false_without_keys`.

In `routes/projects.rs` tests (use `support_bot` and `signed_in`; create a key with `POST /api/v1/projects/{id}/api-keys` body `{"kind": "secret"}`, revoke with `DELETE /api/v1/projects/{id}/api-keys/{key_id}`):
- `get_project_says_the_slug_can_change_until_a_key_exists`: `GET` → `slug_changeable == Some(true)`; after creating a key → `Some(false)`; after revoking it → still `Some(false)`.
- `slug_changeable_is_only_on_an_admin_read`: an org member (`add_member` with `OrgRole::Member`) reads `GET /projects/{id}` → `None`; the org owner's `GET /orgs/acme/projects` items → `None`; the `POST` answer and a `PATCH` answer → `None`; a `GET` with a `read`-scoped secret API key (`Authorization: Bearer <secret>`, from the key-create answer, with `"scopes": ["read"]`) → `None`.
- `patch_changes_the_slug_and_records_it`: `PATCH {"slug": "bot"}` → `200`, `slug == "bot"`; `GET /api/v1/projects/acme%2Fbot` → `200`; `GET /api/v1/projects/acme%2Fsupport-bot` → `404`; `audit_rows(&app, "project.slug_changed")` is `vec![(Some(project.id.to_string()), serde_json::json!({}))]` (`project` is the `support_bot` answer); no `project.renamed` row.
- `patch_changes_the_name_and_slug_together`: `{"name": "Bot", "slug": "bot"}` → both changed, one `project.renamed` and one `project.slug_changed`.
- `patch_refuses_a_slug_once_a_key_was_created`: after a key, `PATCH {"slug": "bot", "name": "Other"}` → `409`, `problem().code == ProblemCode::Conflict`, detail `slug fixed`, `errors[0].field == "slug"`; a `GET` shows the old name and slug; no `project.renamed` and no `project.slug_changed` row.
- `patch_refuses_a_taken_slug`: a second project `playground`; `PATCH support-bot {"slug": "playground", "trace_completion_timeout_s": 120}` → `409`, detail `slug taken`, field `slug`; timeout unchanged (`GET` gives 60); no audit rows for either action.
- `patch_accepts_the_current_slug_after_a_key`: after a key, `PATCH {"slug": "support-bot", "name": "Renamed"}` → `200`, name changed, no `project.slug_changed` row.
- `patch_validates_the_slug`: `"settings"` → `400` with field `slug`; `"A"` → `400` with field `slug`; `"-bot"` → `400`.
- `a_member_cannot_change_the_slug`: an org member's `PATCH {"slug": "bot"}` → `403`; slug unchanged.
- `a_name_change_never_derives_a_slug`: `PATCH {"name": "Totally new"}` → slug still `support-bot`.

In `audit/tests.rs`: the sample is added; `every_action_name_is_group_dot_snake`, `action_names_are_unique` and `details_hold_no_forbidden_field` cover it.

### Done when

```
cargo test -p cetra-server --lib -- meta::projects routes::projects audit:: assistant::tools::reads api::account
cargo test -p cetra-server --test openapi -- --skip contract_file_is_up_to_date
cargo clippy -p cetra-server --all-targets -- -D warnings
cargo fmt --all -- --check
```

all pass. `grep -rn "slug_changeable" crates/server/src` shows the field, `project_json`, `project_detail`, the auth literal, the account test literal and the tests.

**Commit:** `Let a project's slug change until a key is created (FR M2)`

---

## P2 — Contract and fixture

**Goal:** the committed OpenAPI contract, the web's generated types and the project fixture carry the new fields.

**Edit:** `crates/server/openapi.json`, `web/src/api/schema.gen.ts`, `fixtures/api/static/project.json`.

### Steps

1. Run `just openapi` (it rewrites `crates/server/openapi.json` and `web/src/api/schema.gen.ts`). Do not edit either file by hand.
2. Check the diff: `Project` gains `slug_changeable` (boolean, not required), `UpdateProjectRequest` gains `slug` (string, not required), `patch_project` gains the `409` response and the description. Nothing else changes; if something else changes, stop and report.
3. `fixtures/api/static/project.json`: add `"slug_changeable": false,` after `"trace_completion_timeout_s": 60,` (the example project has an API key, `…0200`, so its slug is fixed). Keep the file's formatting (2-space indent, key order as above).

### Tests

The existing checks cover the change: `crates/server/tests/api_examples.rs` round-trips `static/project.json` into `Project` and checks it against the OpenAPI example; the web's mock tests read the fixture.

### Done when

```
cargo test -p cetra-server --test openapi
cargo test -p cetra-server --test api_examples
pnpm --dir web run typecheck
```

pass, and `git status` shows only the three files.

**Commit:** `Regenerate the API contract for the project slug change (FR M2)`

---

## P3 — Web: the slug field in project settings

**Goal:** a project admin changes the slug from Settings → General while the project has had no key, and lands on the project's new URL.

**Edit:** `web/src/lib/project-slug.ts` (new), `web/src/lib/project-slug.test.ts` (new), `web/src/routes/$org/$project/settings/general.tsx`, `web/src/routes/$org/$project/settings/general.test.tsx`.

### Contracts

`web/src/lib/project-slug.ts`, in full:

```ts
const SLUG_SHAPE = /^[a-z0-9]+(-[a-z0-9]+)*$/;

/** Project slugs the UI routes reserve (the server's `PROJECT_RESERVED`). */
const RESERVED = new Set(["settings"]);

/**
 * Why `slug` cannot be a project slug, or undefined when it can: 2 to 48 characters of
 * `[a-z0-9-]`, no dash at either end or doubled, never `settings` (spec 09). The server checks
 * the same rules; this gives the message before the request.
 */
export function projectSlugError(slug: string): string | undefined {
  if (slug.length === 0) {
    return "Enter a slug.";
  }
  if (slug.length < 2 || slug.length > 48 || !SLUG_SHAPE.test(slug)) {
    return "Use 2 to 48 lowercase letters, digits and single dashes, starting and ending with a letter or digit.";
  }
  if (RESERVED.has(slug)) {
    return `"${slug}" is reserved. Choose another slug.`;
  }
  return undefined;
}
```

`PROJECT_RESERVED` in `crates/server/src/meta/orgs.rs` is `&["settings"]` today; if it differs when you start, stop and report.

### Steps (`general.tsx`, `ProjectNameCard` only; the other cards do not change)

1. Imports: `projectSlugError` from `@/lib/project-slug`, `removeProjectReads` is already imported, `useNavigate` is already imported.
2. Change the card's doc comment to `/** Name and, while it can change, slug of the project (D-FR-6). */`.
3. State: add `const navigate = useNavigate();`, `const slugChangeable = data.slug_changeable === true;`, `const [slug, setSlug] = useState(data.slug);`, `const [slugTouched, setSlugTouched] = useState(false);`, `const [slugServerError, setSlugServerError] = useState<string | undefined>();`.
4. Derived values: `const nextSlug = slug.trim();`; `const slugClientError = slugChangeable ? projectSlugError(nextSlug) : undefined;`; `const nameDirty = trimmed !== data.name;`; `const slugDirty = slugChangeable && nextSlug !== data.slug;`; `const dirty = nameDirty || slugDirty;`; `const invalid = clientError !== undefined || slugClientError !== undefined;`.
5. `onSubmit`: reset `slugServerError` with the others. If `invalid`, set both touched flags and return. Build the body: `const body: Schema<"UpdateProjectRequest"> = {};` then `if (nameDirty) body.name = trimmed;` and `if (slugDirty) body.slug = nextSlug;` (import `type Schema` from `@/api/types`). Send `{ params: { path: { project: ref } }, body }`.
6. `onSuccess`:
   - Without a slug change: what it does today (`setSaved(true)`, invalidate `projectQuery(org, project)` and `projectListOptions(org)`).
   - With a slug change (`body.slug !== undefined`): `setSaved(true)`; `await navigate({ to: "/$org/$project/settings/general", params: { org, project: nextSlug }, replace: true, ignoreBlocker: true });` then `queryClient.removeQueries({ queryKey: projectQuery(org, project).queryKey });`, `removeProjectReads(queryClient, ref);` (`ref` and `project` are the old values captured by the closure) and `void queryClient.invalidateQueries({ queryKey: projectListOptions(org).queryKey });`. The callback becomes `async`. The order matches the delete flow in `ProjectGeneralPage.confirmDrop`: navigate first, so the layout's suspense query never refetches the old ref.
7. `onError`, each branch returning after it acts, in this order (`const fields = fieldErrors(caught); const problem = problemOf(caught);`):
   1. `fields.name !== undefined` → `setServerError(fields.name)`.
   2. `problem?.detail === "slug taken"` → `setSlugServerError("This slug is taken.")`.
   3. `problem?.detail === "slug fixed"` → `setError("The slug can no longer change: an API key was created for this project.")` and `void queryClient.invalidateQueries({ queryKey: projectQuery(org, project).queryKey })` (the next read has `slug_changeable: false`, so the field becomes read-only).
   4. `fields.slug !== undefined` (a `400`) → `setSlugServerError(fields.slug)`.
   5. `problem?.status === 403` → today's message; otherwise today's generic `setError(problemMessage(…))`.
8. Render: keep the Name field. Replace the `ReadOnlyCodeField` by:
   - when `slugChangeable`: `<TextField id="project-slug" label="Slug" value={slug} required maxLength={48} error={(slugTouched ? slugClientError : undefined) ?? slugServerError} description="Part of every URL of this project. It can change until an API key is created for the project." disabled={mutation.isPending} onChange={(value) => { setSlug(value); setSlugTouched(true); setSaved(false); setSlugServerError(undefined); }} />`;
   - otherwise the existing `ReadOnlyCodeField` with `description="Part of every URL of this project. It is fixed once the project has an API key."`.
9. `SettingsFormCard` props: `dirty={dirty}`, `invalid={invalid}`; the rest unchanged.

### Tests

`web/src/lib/project-slug.test.ts`:
- accepts `bot`, `support-bot`, `a1`, a 48-character slug;
- `""` → "Enter a slug.";
- `a`, a 49-character slug, `-bot`, `bot-`, `a--b`, `Bot`, `b_t`, `bot ` → the shape message;
- `settings` → the reserved message.

`general.test.tsx` (use `savingProject`, which merges the body into the next read; give the fixture `slug_changeable: true` where needed, e.g. `let current = { ...projectFixture, slug_changeable: true }` through a small variant `savingProject(onPatch, overrides)` with an optional second argument merged into `current`; existing callers keep working):
- `shows the slug read-only when it cannot change`: the fixture (`slug_changeable: false`) shows the `support-bot` code chip and the fixed-slug description, and no Slug textbox.
- `shows the slug read-only to a member`: a `GET` handler answering the fixture without `slug_changeable` (`const { slug_changeable: _omit, ...rest } = projectFixture;` then `{ ...rest, role: "member" }`) → code chip, no Slug textbox.
- `saves only the name from the Project card` (existing): still sends `{ name }` only, also with `slug_changeable: true` and the slug untouched.
- `changes the slug and moves to the new URL`: with `slug_changeable: true` and the `GET` handler answering any `:project` param from `current`, type `bot` in Slug, Save → body `{ slug: "bot" }`, `router.state.location.pathname` becomes `/acme/bot/settings/general`.
- `saves the name and slug together`: body `{ name: "Bot", slug: "bot" }`.
- `checks the slug before saving`: `Bad Slug` → shape message under the field, Save sends nothing.
- `shows a taken slug under the field`: the `PATCH` answers `problemResponse(409, "conflict", { detail: "slug taken", errors: [{ field: "slug", message: "is taken" }] })` → "This slug is taken." under Slug; the URL does not change. Check `web/src/test/problem.ts` for how `problemResponse` takes `errors`; if it does not, build the response with `HttpResponse.json(…, { status: 409, headers: { "content-type": "application/problem+json" } })` as other tests in `web/src` do.
- `says when a key fixed the slug meanwhile`: `409` with detail `slug fixed` → the form error text; after the refetch (the `GET` now answers `slug_changeable: false`) the Slug textbox is gone.

### Done when

```
pnpm --dir web exec vitest run src/lib/project-slug.test.ts 'src/routes/$org/$project/settings/general.test.tsx' --maxWorkers=8
pnpm --dir web run typecheck
pnpm --dir web exec biome check src/lib/project-slug.ts src/lib/project-slug.test.ts 'src/routes/$org/$project/settings/general.tsx' 'src/routes/$org/$project/settings/general.test.tsx'
```

pass. By hand, if a browser is at hand: `just web-dev`, open `/acme/support-bot/settings/general` — the slug is read-only (the fixture has a key).

**Commit:** `Change a project's slug from its settings until a key exists (FR M2)`

---

## P4 — Specs, docs and changelog

**Goal:** the specs, the audit catalog, the user docs and the changelog describe the slug change.

**Edit:** `docs/spec/08-auth.md`, `docs/spec/09-api.md`, `docs/spec/11-ui.md`, `docs/plans/ea-enterprise-admin/README.md`, `website/src/content/docs/docs/platform/organizations.mdx`, `website/src/content/docs/docs/platform/audit-log.mdx`, `CHANGELOG.md`, `docs/roadmap.md`.

### Steps

1. `docs/spec/09-api.md` line 67 (`GET/PATCH /api/v1/projects/{project}`): inside the parenthesis "(PATCH also sets `trace_completion_timeout_s`, 10–3600 s: when online rules consider a trace complete, D-I-7)", just before its closing `)`, insert: "; PATCH takes `slug` under the creation rules while no API key was ever created for the project, revoked ones included (`409` with detail `slug fixed` afterwards, `409` with detail `slug taken` for a slug of another project of the org, both with a `slug` field error; the current slug is a no-op), and `GET` answers `slug_changeable` to project admins and above, absent elsewhere and in lists (D-FR-6)". Keep the sentence's punctuation consistent with the cell.
2. `docs/spec/08-auth.md`, the permissions table row "Manage API keys, LLM connections, the assistant setting (D-AS-3), project settings (retention), GDPR deletions": change "project settings (retention)" to "project settings (retention; the slug until the project has had an API key, D-FR-6)". In § Audit records, after the paragraph that begins "The catalog also covers project objects", add one sentence: "A project slug change records `project.slug_changed`, with no details (D-FR-6)."
3. `docs/plans/ea-enterprise-admin/README.md` § Audit log → Event catalog, the **Orgs and projects** bullet: "project create, rename, delete requested and applied; retention changed" becomes "project create, rename, slug change (`project.slug_changed`, no details, D-FR-6), delete requested and applied; retention changed".
4. `docs/spec/11-ui.md` § Settings:
   - line 249: "slugs are read-only code chips with a copy button" becomes "slugs are read-only code chips with a copy button, except a project's slug while it can change (D-FR-6)".
   - line 253, **Project** bullet: "General (name; retention in days …" becomes "General (name; the slug, an input for project admins while `slug_changeable` is true and a read-only chip otherwise, and after a slug change the page moves to the project's new URL, D-FR-6; retention in days …".
5. `website/src/content/docs/docs/platform/organizations.mdx` § Organizations and projects: add a paragraph after the first one: "A project's slug is part of its URLs and of `<org>/<project>` references. Until an API key is created for the project, an admin can change it in the project's **Settings** under **General**; after that it is fixed. A key created and then revoked still fixes it. Organization slugs never change." And in the roles table, "project settings (retention)" becomes "project settings (retention, the slug until the first key)". Follow `website/STYLE.md`.
6. `website/src/content/docs/docs/platform/audit-log.mdx`, the **Orgs and projects** row: "Creating, renaming and deleting a project." becomes "Creating, renaming, changing the slug of and deleting a project."
7. `CHANGELOG.md` § `[Unreleased]` → `### Added`: "- A project's slug can be changed in its settings until an API key is created for it; the project read answers `slug_changeable` to project admins (D-FR-6)."
8. `docs/roadmap.md`, the **FR** row's status cell: "**Design** in review" becomes "**Design** in review; M2 in PR".

### Tests

`just check-docs` checks the site (banned terms, links). No code changes.

### Done when

The edits are done as listed and `git status` shows only the eight files. `just check-docs` (which builds the site) runs once with the final `just check` on the heavy-run host, not in this phase.

**Commit:** `Document the project slug change (FR M2)`

---

## After the phases

- Sonnet code review of the branch against its base, findings fixed by an implementer.
- `just check` once, on the heavy-run host.
- The PR says: based on the design branch (PR #350); M1 and M2 must reach the cells in the same release; whichever of M1 and M2 merges second regenerates `openapi.json` and `schema.gen.ts`, and adds `slug_changeable: None` to any `Project { … }` literal M1 adds (for instance in `POST /api/v1/orgs`'s new response).
