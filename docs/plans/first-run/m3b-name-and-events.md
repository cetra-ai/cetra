# Track FR — M3b: naming on the first screen, and its events (plan)

The first screen (M3) gets the project's naming (D-FR-6, D-FR-3): for project admins, while the project's slug could change when the page opened (`slug_changeable`), an inline form with "Name" and "Slug" inputs and its own "Save" button; otherwise the project's name with a "Rename" button that opens a dialog editing the name (and the slug, when the project read says it can still change). A slug change moves the page to the project's new URL, so the `init` command and the prompt follow. Next to the command and the key button, a hint says that running the command or creating a key fixes the slug. The project settings' Name card and these two places share one hook, extracted from the settings card. The web also sends two analytics events (D-FR-5): `first_run.shown` when the first screen appears because the project's probe found no trace, and `first_run.path_chosen { path }` when the user takes a path. The events join the server's catalog, its golden dump, and the web's catalog. Spec 12's product-analytics paragraph, stale since the heartbeat counters were removed (`036c33d`), is rewritten from the code.

**Prerequisites:** `main` with M1 (#353), M2 (#352) and M3 (#356) merged. This branch is cut from `ec86f28`.

**Read first:**
- `docs/plans/first-run/README.md`: D-FR-3 (the name area and the hint), D-FR-5 (the events), D-FR-6 (`slug_changeable`, the inline form, the Rename dialog, the move to the new URL), § Milestones M3b.
- `docs/plans/first-run/m3-first-screen.md`: how the first screen was built, especially § Choices made here from the code (the key held by `TracesPage`).
- `web/src/components/onboarding/first-screen.tsx`, `key-in-place.tsx`, `panel.tsx`, `snippet-tabs.tsx`, `first-trace.tsx`, and their tests `first-screen.test.tsx` (`renderScreen`, `Harness`, `stubClipboard`), `panel.test.tsx` (`renderPanel`).
- `web/src/routes/$org/$project/traces/index.tsx`: `TracesPage` (line 122: `useProject()`; line 124: `firstRunKey`; line 228: `queryClient`), the probe (lines 400–418: `listEmpty`, `projectProbe`, `probeRows`, `probing`, `onboarding`), the `onboarding` branch (near line 781). Its test `index.test.tsx` lines 683–790 (the first-screen tests) and `stubClipboard` (near line 1556).
- `web/src/routes/$org/$project/settings/general.tsx` lines 1–181 (`ProjectNameCard`, the save logic this plan moves into the hook) and its test `general.test.tsx` (`savingProject` at line 20; the slug tests near lines 520–660).
- `web/src/components/shell/project-context.tsx` (`useProject`, `ProjectContextValue`), `web/src/lib/project-slug.ts` (`projectSlugError`), `web/src/lib/deletions.ts` (`removeProjectReads`), `web/src/api/queries.ts` (`projectQuery`, `projectListOptions`), `web/src/test/problem.ts` (`problemResponse`).
- `web/src/components/account/create-token-dialog.tsx` (the dialog pattern: the form mounted only while open), `web/src/components/ui/dialog.tsx`, `web/src/components/form/text-field.tsx`, `submit-button.tsx`, `form-error.tsx`, `web/src/components/copy-button.tsx` (`onCopied`).
- Analytics: `crates/server/src/analytics/catalog.rs` (all of it), `crates/server/src/analytics/mod.rs`, `posthog.rs` (constants and module comment), `crates/server/src/routes/analytics.rs` (lines 60–130), `fixtures/analytics/catalog.json`, `crates/server/src/api/openapi.rs` `analytics_paths` (near line 1523), `web/src/lib/analytics.ts`, `web/src/lib/analytics-catalog.test.ts`, `web/src/components/theme-toggle.test.tsx` (how a test captures tracked events with `startAnalytics({ send, flushMs })`).

## What it is, and what it is not

When it is done:
- On a project's empty traces page, for project admins and above, when `slug_changeable` was true when the page opened for this project: under "Connect your app", a form labelled "Project name" with the inputs "Name" and "Slug", pre-filled with the current values, and a "Save" button (disabled until a value changes). Saving sends only what changed (`PATCH /api/v1/projects/{project}`). A name change refreshes the project and shows "Saved"; a slug change moves the page to `/$org/<new slug>/traces`, so the command and the prompt carry the new slug. A taken slug comes back as the slug field's error "This slug is taken."; the slug's shape is checked before sending (`projectSlugError`). Nothing waits on the form; leaving it keeps the current values.
- Otherwise, for project admins: "Project: <name>" and a "Rename" button. It opens the "Rename project" dialog: "Name", plus "Slug" when the project read said `slug_changeable: true` when the dialog opened, pre-filled; "Save" saves and closes, "Cancel" closes. The same errors as the form.
- Members below project admin: "Project: <name>" only, as in M3.
- While the form is shown, two hints: under the command's helper line, "Running this command or creating a key fixes the project's slug."; in Manual setup, above the "Create a secret key" button (only where that button shows), "Creating a key fixes the project's slug."
- When the admin creates a key from this page's Manual setup, the form gives way at once to the name with the Rename button, and the project read is refetched (it then says `slug_changeable: false`).
- When a key was created elsewhere (another tab, another admin, `init`), the form stays as it opened; a slug save is then refused (`slug fixed`) and the form gives way to the name with the Rename button and the message "The slug can no longer change: an API key was created for this project.", which stays for the visit. Name-only saves work in both cases.
- The project settings' Name card behaves as today, through the same hook; on `slug fixed` its slug turns read-only at once, without waiting for the refetch.
- `first_run.shown` (no properties) is sent once per visit of a project's traces page when the first screen appears because the probe found no trace: not when the probe failed, not inside the Demo org (its note is not the first screen), and not on the setup screen.
- `first_run.path_chosen { path }` is sent from the traces page's first screen when the user copies the command (`cli`), copies the agent prompt (`agent_prompt`), creates a key or copies a snippet (`manual`), clicks "Open the Demo org" (`demo`), or clicks a migration link (`migration`). Each action sends one event, every time. The setup screen and the Settings key dialog send none.
- The catalog has 42 events (8 web); `POST /api/v1/analytics/events` accepts the two new names; the golden dump and the web's `WEB_EVENT_PROPERTIES` list them.
- Spec 12 describes the analytics as the code does after `036c33d` (no counters, PostHog only).

Out of scope:
- The first-trace moment (M4, `first-trace.md`).
- The setup's "Send your first trace": it keeps the project's name as plain text (no form, no Rename: setup created a key, so the slug is fixed, and the user named the project a moment before; the coordinator's answer Q1), and sends no event.
- The telemetry docs page: `self-hosting/security-and-telemetry.mdx` no longer lists the catalog's events since the docs reset (`cb25d7b`), so it does not change; P5 removes the design doc's two mentions of it.
- Docs screenshots (none shows the empty traces page).

## Decisions this plan relies on

| ID | Summary |
|---|---|
| D-FR-3 | The first screen's name area: the inline form while `slug_changeable` was true when the page opened, else the name with a Rename link; members see the name only. |
| D-FR-5 | `first_run.shown` once per page visit when the probe found no trace (not when it failed), no properties; `first_run.path_chosen { path: cli \| agent_prompt \| manual \| demo \| migration }`; the setup screen sends none; ids and enums only. |
| D-FR-6 | The slug's own input (never derived from the name); the Rename dialog edits the name and the slug, or the name only when the slug cannot change; after a change the UI moves to the new URL; the hint that creating a key fixes the slug, next to the key button and the command; `slug_changeable` is on the single-project read only. |
| D-TL-14, D-TL-15 | Web events go through `lib/analytics.ts`'s `track`; the catalog is typed, append-only, golden-checked; properties are code-defined enums. |
| Coordinator's answers (2026-12-04) | **Q1:** the setup screen keeps the plain name, no Rename; recorded in D-FR-3. **Q2:** the form is decided by `slug_changeable` when the page opened and stays for the visit, except: a key created from this page's own Manual setup switches it at once to the name with Rename, and the project read is refetched; a key created elsewhere keeps the form until a slug save is refused (`slug fixed`), which shows the settings' message and then switches. Name-only saves work in both cases. **Hints:** the two texts above. **Spec 12:** rewrite the stale product-analytics paragraph from the code in this change. |

Choices made here from the code (no product question left):
- **"When the page opened", and the switch.** The panel unmounts and remounts while the probe refetches (M3 § Choices), so the name area's state cannot live in the panel. `TracesPage` keeps `naming = { id, form, fixedNotice }`, set from `data.slug_changeable === true` the first time it renders a project id (`data.id`, which a slug change does not change). It sets `form: false` when the key area creates a key, and `form: false, fixedNotice: true` when the form reports `slug fixed`. A slug change keeps the form (same id); another project gets its own value. `TracesPage` is not remounted when its `$project` param changes (no route sets `remountDeps`), so this state survives a slug change.
- **One visit, one `first_run.shown`.** `TracesPage` remembers the project id it last sent the event for (a `useRef`); a remount of the page (leaving and coming back) is a new visit and sends again; a slug change does not (same id).
- **The shared hook** lives in `web/src/lib/project-rename.ts` (`lib/` already holds hooks such as `use-delayed-flag.ts`): the settings card, the inline form and the dialog use it; its body is `ProjectNameCard`'s save logic, unchanged except for the navigation target, the `slug fixed` flag and two optional callbacks.
- **Accepted edges of Q2.** A save that changes both the name and the slug and is refused with `slug fixed` switches to the Rename row and drops the typed name (the user renames again from the dialog). A key created in Settings → API keys in the same tab counts as "elsewhere": the project read is not refetched there, so the form stays until a slug save is refused. Migration links count clicks (`onClick`), not middle-clicks. An event queued under the old slug and not yet sent when the slug changes (the queue flushes every 5 s) cannot be resolved by the server and is dropped.
- **The "Rename" link** is a `Button variant="link"` (it opens a dialog, so its role is button). The docs call it the Rename button.
- **Event plumbing.** `FirstScreen` takes an optional `onPathChosen`; only `OnboardingPanel` passes it (calling `track`), so the setup screen sends nothing. `SnippetTabs` takes an optional `onCopied`; the Settings key dialog does not pass it.

## Versions

No new dependency.

## Phases and dependency graph

```
P1 catalog events (Rust + golden + web types) ──────────────┐
P2 extract useProjectRename (settings, behaviour-preserving) ─▶ P3 name form + Rename dialog ─▶ P4 send the events
P5 docs, specs, decisions, changelog, roadmap  (parallel with P1–P4)
```

| Phase | Files |
|---|---|
| P1 | `crates/server/src/analytics/catalog.rs`, `crates/server/src/api/openapi.rs`, `crates/server/openapi.json` (generated), `web/src/api/schema.gen.ts` (generated), `fixtures/analytics/catalog.json`, `web/src/lib/analytics.ts` |
| P2 | `web/src/lib/project-rename.ts` (new), `web/src/routes/$org/$project/settings/general.tsx`, `web/src/routes/$org/$project/settings/general.test.tsx` |
| P3 | `web/src/components/onboarding/project-name.tsx` (new), `web/src/components/onboarding/project-name.test.tsx` (new), `web/src/components/onboarding/first-screen.tsx`, `web/src/components/onboarding/first-screen.test.tsx`, `web/src/components/onboarding/key-in-place.tsx`, `web/src/components/onboarding/panel.tsx`, `web/src/components/onboarding/panel.test.tsx`, `web/src/routes/$org/$project/traces/index.tsx`, `web/src/routes/$org/$project/traces/index.test.tsx` |
| P4 | `web/src/components/onboarding/first-screen.tsx`, `web/src/components/onboarding/first-screen.test.tsx`, `web/src/components/onboarding/snippet-tabs.tsx`, `web/src/components/onboarding/panel.tsx`, `web/src/components/onboarding/panel.test.tsx`, `web/src/routes/$org/$project/traces/index.tsx`, `web/src/routes/$org/$project/traces/index.test.tsx` |
| P5 | `docs/plans/first-run/README.md`, `docs/plans/first-run/first-trace.md`, `docs/mvp-decisions.md`, `docs/spec/11-ui.md`, `docs/spec/12-operations.md`, `docs/roadmap.md`, `CHANGELOG.md`, `website/src/content/docs/docs/get-started/ui.mdx`, `website/src/content/docs/docs/platform/organizations-and-access.mdx` |

P1, P2 and P5 run in parallel (disjoint files). P3 needs P2 (the hook). P4 needs P1 (the `WebEvent` type) and P3 (the same files).

Setup, once per worktree before the first web phase: `export PATH="$HOME/.local/share/nvm/v26.13.0/bin:$PATH"`, then `pnpm install --frozen-lockfile` at the repo root.

Machine load rule for every phase: run only the touched tests while iterating (`pnpm --dir web exec vitest run <paths> --maxWorkers=8`), plus `pnpm --dir web run typecheck` (it generates the git-ignored `routeTree.gen.ts`, then runs `tsc -b`) and Biome on the touched files (`pnpm exec biome check --write <paths>` from the repo root, which also formats them; then `pnpm exec biome check <paths>` must be clean). Rust compiles and tests run once, right before the commit, on the heavy-run host (P1 says how). The full `just check` runs once at the end of the plan, not in the phases.

---

## P1 — The two events in the catalog

**Goal:** the server accepts `first_run.shown` and `first_run.path_chosen`, and the golden dump and the web's catalog list them (D-FR-5).

**Edit:** `crates/server/src/analytics/catalog.rs`, `crates/server/src/api/openapi.rs`, `crates/server/openapi.json`, `web/src/api/schema.gen.ts`, `fixtures/analytics/catalog.json`, `web/src/lib/analytics.ts`.

### Contracts

`catalog.rs`, a new property enum, placed after `enum Theme` (same derives as `Theme`, since `parse_web` deserializes it):

```rust
/// The first screen's path a user takes (D-FR-5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum FirstRunPath {
    /// Copies the `init` command.
    Cli,
    /// Copies the agent prompt.
    AgentPrompt,
    /// Creates a key or copies a snippet in Manual setup.
    Manual,
    /// Opens the Demo org.
    Demo,
    /// Opens a migration page.
    Migration,
}
```

New `Event` variants, in alphabetical place (after `ExperimentCreated`, before `InviteCreated`):

```rust
    /// The user takes a path of the first screen.
    FirstRunPathChosen { path: FirstRunPath },
    /// The first screen appears because the project's probe found no trace.
    FirstRunShown,
```

| Variant | Name | Source | Properties |
|---|---|---|---|
| `FirstRunPathChosen { path }` | `first_run.path_chosen` | Web | `path` → `enum_value(path)` |
| `FirstRunShown` | `first_run.shown` | Web | none |

`CATALOG` gains, between `experiment.created` and `invite.created`:

```rust
    spec("first_run.path_chosen", Source::Web, &["path"]),
    spec("first_run.shown", Source::Web, &[]),
```

`parse_web` gains, before `_ => None`:

```rust
        "first_run.shown" => Some(Event::FirstRunShown),
        "first_run.path_chosen" => Some(Event::FirstRunPathChosen {
            path: FirstRunPath::deserialize(properties.get("path")?).ok()?,
        }),
```

`fixtures/analytics/catalog.json` gains, between the `experiment.created` and `invite.created` lines, in the file's one-line-per-event style:

```json
    {"name": "first_run.path_chosen", "source": "web", "properties": ["path"]},
    {"name": "first_run.shown", "source": "web", "properties": []},
```

`openapi.rs`, `analytics_paths`, the description's list becomes: `` (`page.viewed` with a route template, `command_palette.opened`, `live_tail.toggled`, `list_layout.changed`, `theme.changed`, `assistant.panel_opened`, `first_run.shown`, `first_run.path_chosen`) ``; the rest of the string is unchanged.

`web/src/lib/analytics.ts`:

```ts
/** The first screen's paths (D-FR-5). */
export type FirstRunPath = "cli" | "agent_prompt" | "manual" | "demo" | "migration";

/** The web events of the catalog, with their properties. */
export type WebEvent =
  | { name: "page.viewed"; properties: { route: string } }
  | { name: "command_palette.opened" }
  | { name: "live_tail.toggled"; properties: { on: boolean } }
  | { name: "list_layout.changed"; properties: { layout: "drawer" | "bottom" | "page" } }
  | { name: "theme.changed"; properties: { theme: "light" | "dark" | "system" } }
  | { name: "assistant.panel_opened" }
  | { name: "first_run.shown" }
  | { name: "first_run.path_chosen"; properties: { path: FirstRunPath } };

/** The property keys of each web event, sorted (checked against the golden catalog). */
export const WEB_EVENT_PROPERTIES: Record<WebEvent["name"], readonly string[]> = {
  "assistant.panel_opened": [],
  "command_palette.opened": [],
  "first_run.path_chosen": ["path"],
  "first_run.shown": [],
  "list_layout.changed": ["layout"],
  "live_tail.toggled": ["on"],
  "page.viewed": ["route"],
  "theme.changed": ["theme"],
};
```

### Steps

1. `catalog.rs`: add the enum, the two variants, their arms in `name()` (`"first_run.path_chosen"`, `"first_run.shown"`), in `source()` (the `Source::Web` arm), in `properties()` (`FirstRunPathChosen { path }` inserts `"path"` with `enum_value(path)`; `FirstRunShown` joins the no-property arm) and the `CATALOG` lines, in alphabetical place as the file keeps them; the `parse_web` arms go right before `_ => None` (that match is not alphabetical).
2. Tests module: `every_event()` gains `Event::FirstRunPathChosen { path: FirstRunPath::AgentPrompt }` and `Event::FirstRunShown` in alphabetical place; its doc comment says 42 variants; `catalog_names_are_sorted_unique_and_dotted` and `every_variant_is_in_the_catalog` assert 42.
3. `fixtures/analytics/catalog.json`: the two lines.
4. `openapi.rs`: the description string.
5. `web/src/lib/analytics.ts`: the contract above (the module comment and everything else unchanged).
6. Regenerate and test on the heavy-run host (the worktree has no Rust build; its disk is shared with other sessions). From the worktree root:
   ```bash
   rsync -a --delete --exclude target --exclude node_modules --exclude .git ./ macbook-m4-vm:~/cetra-fr-m3b-p1/
   ssh macbook-m4-vm 'cd ~/cetra-fr-m3b-p1 && export CARGO_TARGET_DIR=$HOME/cetra-fr-m3b-target && cargo test -p cetra-server --lib analytics:: && cargo test -p cetra-server --lib routes::analytics && cargo clippy -p cetra-server --all-targets -- -D warnings && cargo fmt --all && just openapi'
   rsync macbook-m4-vm:~/cetra-fr-m3b-p1/crates/server/openapi.json crates/server/openapi.json
   rsync macbook-m4-vm:~/cetra-fr-m3b-p1/web/src/api/schema.gen.ts web/src/api/schema.gen.ts
   ```
   then bring back the formatted Rust file: `rsync macbook-m4-vm:~/cetra-fr-m3b-p1/crates/server/src/analytics/catalog.rs crates/server/src/analytics/catalog.rs` (rustfmt splits the new struct literals over several lines, as the file's other entries are). The copied `rust-toolchain.toml` is what lets the host's cargo pick the toolchain. `CARGO_TARGET_DIR` is this branch's own target on the host (the coordinating session reuses it for the final `just check`). `just openapi` runs `pnpm install --frozen-lockfile` on the host first (its `js-install` dependency); the host has Node and pnpm on its PATH. The first build takes several minutes: run the `ssh` command with a 30-minute timeout. `git diff --stat` must then show only the six files of **Edit**; the two generated files change only in the description string.

### Tests

`catalog.rs`:
- `the_catalog_matches_the_golden_file`, `catalog_names_are_sorted_unique_and_dotted` (42), `every_variant_is_in_the_catalog` (42), `properties_match_the_spec`, `property_values_are_scalars`: pass with the new entries.
- `parse_web_accepts_each_web_event`: add `("first_run.shown", json!({}), Event::FirstRunShown)` and `("first_run.path_chosen", json!({"path": "agent_prompt"}), Event::FirstRunPathChosen { path: FirstRunPath::AgentPrompt })`.
- `parse_web_refuses_wrong_types`: add `("first_run.path_chosen", json!({"path": "slack"}))`, `("first_run.path_chosen", json!({"path": true}))` and `("first_run.path_chosen", json!({}))`.
- New `first_run_paths_serialize_in_snake_case`: `enum_value(FirstRunPath::Cli)` is `json!("cli")`, `AgentPrompt` → `"agent_prompt"`, `Manual` → `"manual"`, `Demo` → `"demo"`, `Migration` → `"migration"`.

`web/src/lib/analytics-catalog.test.ts`: unchanged, and passes ("web events match the golden catalog").

**Done when:** the step 6 commands pass (tests, clippy, fmt, `just openapi`); `pnpm --dir web exec vitest run src/lib/analytics-catalog.test.ts src/lib/analytics.test.ts --maxWorkers=8` and `pnpm --dir web run typecheck` pass locally; Biome passes on `web/src/lib/analytics.ts`.

**Commit:** `Add the first-run events to the analytics catalog`

---

## P2 — One hook for renaming a project

**Goal:** the settings' Name card's save logic moves into `useProjectRename`, so the first screen can use it; the one behaviour change is that a `slug fixed` refusal turns the card's slug read-only at once.

**Edit:** `web/src/lib/project-rename.ts` (new), `web/src/routes/$org/$project/settings/general.tsx`, `web/src/routes/$org/$project/settings/general.test.tsx`.

### Contracts

`web/src/lib/project-rename.ts` (new), exactly:

```ts
import { useQueryClient } from "@tanstack/react-query";
import { useNavigate } from "@tanstack/react-router";
import { useState } from "react";
import { $api } from "@/api/client";
import { fieldErrors, problemMessage, problemOf } from "@/api/problem";
import { projectListOptions, projectQuery } from "@/api/queries";
import type { Schema } from "@/api/types";
import { useProject } from "@/components/shell/project-context";
import { removeProjectReads } from "@/lib/deletions";
import { projectSlugError } from "@/lib/project-slug";

/** The page a slug change moves to, under the new slug (D-FR-6). */
export type RenameTarget = "/$org/$project/settings/general" | "/$org/$project/traces";

export const SLUG_FIXED_MESSAGE =
  "The slug can no longer change: an API key was created for this project.";

/** The name and slug inputs of a project, and their save (D-FR-6). */
export interface ProjectRename {
  name: string;
  setName: (value: string) => void;
  /** The client check once the name was edited, else the server's. */
  nameError: string | undefined;
  slug: string;
  setSlug: (value: string) => void;
  slugError: string | undefined;
  /** `slugChangeable`, and no `slug fixed` refusal since. Only then is a slug sent. */
  slugEditable: boolean;
  /** True once the server refused a slug change because a key now exists. */
  slugFixed: boolean;
  /** A message for the whole form. */
  error: string | undefined;
  dirty: boolean;
  invalid: boolean;
  pending: boolean;
  saved: boolean;
  /** Validates, then sends what changed; calls `onSaved` on success. */
  submit: () => void;
}

export function useProjectRename({
  slugChangeable,
  target,
  onSaved,
  onSlugFixed,
}: {
  /** Whether to offer the slug; the caller decides from `slug_changeable`. */
  slugChangeable: boolean;
  target: RenameTarget;
  /** Called on success, before a slug change navigates. */
  onSaved?: () => void;
  /** Called when the server refuses the slug because a key now exists. */
  onSlugFixed?: () => void;
}): ProjectRename {
  const { org, project, ref, data } = useProject();
  const queryClient = useQueryClient();
  const navigate = useNavigate();
  const mutation = $api.useMutation("patch", "/api/v1/projects/{project}");
  const [name, setNameValue] = useState(data.name);
  const [touched, setTouched] = useState(false);
  const [serverError, setServerError] = useState<string | undefined>();
  const [slug, setSlugValue] = useState(data.slug);
  const [slugTouched, setSlugTouched] = useState(false);
  const [slugServerError, setSlugServerError] = useState<string | undefined>();
  const [slugFixed, setSlugFixed] = useState(false);
  const [error, setError] = useState<string | undefined>();
  const [saved, setSaved] = useState(false);

  const slugEditable = slugChangeable && !slugFixed;
  const trimmed = name.trim();
  const clientError = trimmed.length === 0 ? "Enter a name." : undefined;
  const nextSlug = slug.trim();
  const slugClientError = slugEditable ? projectSlugError(nextSlug) : undefined;
  const nameDirty = trimmed !== data.name;
  const slugDirty = slugEditable && nextSlug !== data.slug;
  const invalid = clientError !== undefined || slugClientError !== undefined;

  function submit() {
    setSaved(false);
    setError(undefined);
    setServerError(undefined);
    setSlugServerError(undefined);
    mutation.reset();
    if (invalid) {
      setTouched(true);
      setSlugTouched(true);
      return;
    }
    const body: Schema<"UpdateProjectRequest"> = {};
    if (nameDirty) {
      body.name = trimmed;
    }
    if (slugDirty) {
      body.slug = nextSlug;
    }
    mutation.mutate(
      { params: { path: { project: ref } }, body },
      {
        onSuccess: async () => {
          setSaved(true);
          onSaved?.();
          if (body.slug === undefined) {
            void queryClient.invalidateQueries({ queryKey: projectQuery(org, project).queryKey });
            void queryClient.invalidateQueries({ queryKey: projectListOptions(org).queryKey });
            return;
          }
          // Navigate first: the project layout holds a suspense query on the old key, so it must
          // not refetch the old ref (the same order as the delete flow).
          await navigate({
            to: target,
            params: { org, project: body.slug },
            replace: true,
            ignoreBlocker: true,
          });
          queryClient.removeQueries({ queryKey: projectQuery(org, project).queryKey });
          removeProjectReads(queryClient, ref);
          void queryClient.invalidateQueries({ queryKey: projectListOptions(org).queryKey });
        },
        onError: (caught) => {
          const fields = fieldErrors(caught);
          const problem = problemOf(caught);
          if (fields.name !== undefined) {
            setServerError(fields.name);
            return;
          }
          if (problem?.detail === "slug taken") {
            setSlugServerError("This slug is taken.");
            return;
          }
          if (problem?.detail === "slug fixed") {
            setSlugFixed(true);
            setSlugValue(data.slug);
            setError(SLUG_FIXED_MESSAGE);
            onSlugFixed?.();
            void queryClient.invalidateQueries({ queryKey: projectQuery(org, project).queryKey });
            return;
          }
          if (fields.slug !== undefined) {
            setSlugServerError(fields.slug);
            return;
          }
          if (problem?.status === 403) {
            setError("Only project admins can change these settings.");
            return;
          }
          setError(problemMessage(caught, "Could not save the project."));
        },
      },
    );
  }

  return {
    name,
    setName: (value) => {
      setNameValue(value);
      setTouched(true);
      setSaved(false);
      setServerError(undefined);
    },
    nameError: (touched ? clientError : undefined) ?? serverError,
    slug,
    setSlug: (value) => {
      setSlugValue(value);
      setSlugTouched(true);
      setSaved(false);
      setSlugServerError(undefined);
    },
    slugError: (slugTouched ? slugClientError : undefined) ?? slugServerError,
    slugEditable,
    slugFixed,
    error,
    dirty: nameDirty || slugDirty,
    invalid,
    pending: mutation.isPending,
    saved,
    submit,
  };
}
```

Differences from today's card: on `slug fixed` the hook also sets `slugFixed` (so `slugEditable` turns false at once, no slug is sent again, and the card shows its read-only slug without waiting for the refetch) and resets the slug input to `data.slug`; `onSaved` and `onSlugFixed` are new (the card passes neither). The card's `slugChangeable` is the live `data.slug_changeable === true`, which the invalidation turns false as today.

### Steps

1. Create `project-rename.ts` as above.
2. `general.tsx`, `ProjectNameCard`: replace its body down to `return` with
   ```ts
   const { data } = useProject();
   const canEdit = atLeast(data.role, "admin");
   const rename = useProjectRename({
     slugChangeable: data.slug_changeable === true,
     target: "/$org/$project/settings/general",
   });
   ```
   and the JSX with the same elements fed from `rename`: `SettingsFormCard` `dirty={rename.dirty}`, `invalid={rename.invalid}`, `pending={rename.pending}`, `saved={rename.saved}`, `error={rename.error}`, `disabledReason` unchanged, `onSubmit={rename.submit}`; the name `TextField` `value={rename.name}`, `error={rename.nameError}`, `disabled={!canEdit || rename.pending}`, `onChange={rename.setName}`; the slug `TextField` shown when `rename.slugEditable` (else the `ReadOnlyCodeField`, unchanged), `value={rename.slug}`, `error={rename.slugError}`, `disabled={!canEdit || rename.pending}`, `onChange={rename.setSlug}`. Ids, labels, `maxLength`, `required` and descriptions unchanged.
3. Imports of `general.tsx`: add `import { useProjectRename } from "@/lib/project-rename";`; remove `projectSlugError` and `Schema` (no longer used); keep `fieldErrors`, `removeProjectReads`, `useNavigate`, `useQueryClient`, `projectListOptions` and `projectQuery` (the retention and timeout cards and the delete flow still use them). `pnpm --dir web run typecheck` and Biome confirm nothing unused is left.

### Tests

- `general.test.tsx`'s existing tests pass unchanged (they cover the name save, the slug save and the move to the new URL, the taken slug, `slug fixed`, the read-only slug and the 403).
- New test `makes the slug read-only on a slug fixed refusal without a refetch`, after `says when a key fixed the slug meanwhile` and built like it, except that the GET handler always answers `{ ...projectFixture, slug_changeable: true }` (so only the hook's own `slugFixed` can hide the input): after the alert with the message, `await waitFor(() => expect(screen.queryByRole("textbox", { name: "Slug" })).toBeNull())`, and the read-only slug field (the `ReadOnlyCodeField` with label "Slug") shows `support-bot`: assert `screen.getByText("support-bot")` inside `form("Project")`.

**Done when:** `pnpm --dir web exec vitest run 'src/routes/$org/$project/settings/general.test.tsx' --maxWorkers=8` passes, `pnpm --dir web run typecheck` passes, Biome passes on the three files.

**Commit:** `Share the project rename logic with a hook`

---

## P3 — The name form and the Rename dialog on the first screen

**Goal:** project admins can name the project and change its slug from the first screen (D-FR-3, D-FR-6, the coordinator's Q2).

**Edit:** `web/src/components/onboarding/project-name.tsx` (new), `web/src/components/onboarding/project-name.test.tsx` (new), `web/src/components/onboarding/first-screen.tsx`, `web/src/components/onboarding/first-screen.test.tsx`, `web/src/components/onboarding/key-in-place.tsx`, `web/src/components/onboarding/panel.tsx`, `web/src/components/onboarding/panel.test.tsx`, `web/src/routes/$org/$project/traces/index.tsx`, `web/src/routes/$org/$project/traces/index.test.tsx`.

### Contracts

`project-name.tsx` (new) exports:

```ts
/** The first screen's name area for a project admin (D-FR-3), decided by the traces page. */
export interface Naming {
  /** The inline name and slug form; else the name with the Rename button. */
  form: boolean;
  /** Show `SLUG_FIXED_MESSAGE` under the name: a slug save was refused during this visit. */
  fixedNotice: boolean;
  /** Called when the form's slug save is refused with `slug fixed`. */
  onSlugFixed: () => void;
}

export const SLUG_HINT_COMMAND = "Running this command or creating a key fixes the project's slug.";
export const SLUG_HINT_KEY = "Creating a key fixes the project's slug.";

/** Needs the project context. */
export function ProjectName({ naming }: { naming: Naming }) { … }
```

(No return type annotation: React 19's types have no global `JSX` namespace.)

`FirstScreen` props: `projectName` stays (the setup screen and members); a new optional prop, passed on to `ConnectColumn`:

```ts
  /** Project admins on the traces page. Needs the project context. */
  naming?: Naming;
```

`KeyInPlace` props gain `slugHint?: string`.

`OnboardingPanel` props become:

```ts
{
  origin: string;
  /** The key the key area created, held by the traces page. */
  createdKey: string | undefined;
  onKeyCreated: (secret: string) => void;
  /** `TracesPage`'s name area state for this project. */
  nameForm: boolean;
  slugFixedNotice: boolean;
  onSlugFixed: () => void;
}
```

### Steps

1. `project-name.tsx`:
   - `ProjectName({ naming })`: when `naming.form`, return `<NameForm onSlugFixed={naming.onSlugFixed} />`; otherwise return `<RenameRow fixedNotice={naming.fixedNotice} />`.
   - `NameForm({ onSlugFixed })` (file-local): `const rename = useProjectRename({ slugChangeable: true, target: "/$org/$project/traces", onSlugFixed });` and render
     ```tsx
     <form aria-label="Project name" className="flex flex-col gap-2" noValidate onSubmit={(event) => { event.preventDefault(); rename.submit(); }}>
       <div className="grid gap-2 sm:grid-cols-2">
         <TextField id="first-screen-name" label="Name" value={rename.name} required maxLength={100}
           error={rename.nameError} disabled={rename.pending} onChange={rename.setName} />
         <TextField id="first-screen-slug" label="Slug" value={rename.slug} required maxLength={48}
           error={rename.slugError} disabled={rename.pending} onChange={rename.setSlug} />
       </div>
       <div className="flex items-center gap-3">
         <SubmitButton pending={rename.pending} disabled={!rename.dirty} variant="outline">Save</SubmitButton>
         {rename.saved && !rename.dirty ? <p role="status" className="text-body text-muted-foreground">Saved</p> : null}
       </div>
       <FormError message={rename.error} />
     </form>
     ```
   - `RenameRow({ fixedNotice })` (file-local): `const { data } = useProject(); const [open, setOpen] = useState(false);` and render a `div` (`flex flex-col gap-1`) holding `<p className="text-body text-muted-foreground">Project: <span className="font-medium text-foreground">{data.name}</span>{" "}<Button type="button" variant="link" className="h-auto p-0" onClick={() => setOpen(true)}>Rename</Button></p>`, then `{fixedNotice ? <p role="alert" className="text-body text-destructive">{SLUG_FIXED_MESSAGE}</p> : null}` (`SLUG_FIXED_MESSAGE` from `@/lib/project-rename`), then `<RenameDialog open={open} onOpenChange={setOpen} />`.
   - `RenameDialog({ open, onOpenChange })` (file-local): `<Dialog open={open} onOpenChange={onOpenChange}>{open ? <RenameForm onDone={() => onOpenChange(false)} /> : null}</Dialog>` (the form mounts at each opening, so it is pre-filled with the current values).
   - `RenameForm({ onDone })` (file-local): `const { data } = useProject(); const [slugAtOpen] = useState(data.slug_changeable === true);` (decided at the dialog's opening; a refetch while it is open does not remove the field) and `const rename = useProjectRename({ slugChangeable: slugAtOpen, target: "/$org/$project/traces", onSaved: onDone });`. Renders `DialogContent` guarded as `create-token-dialog.tsx:94-106` does, because the hook's callbacks sit on `mutate` and do not run once the form unmounts (a slug change the server accepted would then never move the page): `showCloseButton={!rename.pending}`, `onEscapeKeyDown` and `onInteractOutside` call `event.preventDefault()` while `rename.pending`; inside it, `DialogHeader` → `DialogTitle` "Rename project" and `DialogDescription`: "The name shows across cetra." when `!rename.slugEditable`, else "The name shows across cetra. The slug is part of every URL of this project; it can change until an API key is created for it."; a `<form id="rename-project" noValidate onSubmit={(event) => { event.preventDefault(); rename.submit(); }} className="flex flex-col gap-3">` with the "Name" `TextField` (id `rename-project-name`) and, when `rename.slugEditable`, the "Slug" `TextField` (id `rename-project-slug`), same other props as in `NameForm`, then `<FormError message={rename.error} />`; `DialogFooter` with `<Button type="button" variant="outline" disabled={rename.pending} onClick={onDone}>Cancel</Button>` and `<SubmitButton form="rename-project" pending={rename.pending} disabled={!rename.dirty}>Save</SubmitButton>`.
2. `key-in-place.tsx`: `KeyInPlace` takes `slugHint?: string`. In the branch that renders the "Create a secret key" button only, render `{slugHint ? <p className="text-caption text-muted-foreground">{slugHint}</p> : null}` as the first child of the `flex flex-col gap-2` div, above the button. The other branches do not change.
3. `first-screen.tsx`: `FirstScreen` and `ConnectColumn` take `naming?: Naming` (`FirstScreen` passes it down). In `ConnectColumn`:
   - the "Project:" paragraph becomes `{naming === undefined ? <p …unchanged…>Project: …{projectName}…</p> : <ProjectName naming={naming} />}`;
   - when `naming?.form`, after the command's caption paragraph ("The agent runs the command…"), add `<p className="text-caption text-muted-foreground">{SLUG_HINT_COMMAND}</p>`;
   - `KeyInPlace` gets `slugHint={naming?.form ? SLUG_HINT_KEY : undefined}`.
4. `panel.tsx`: `OnboardingPanel` takes the props of the contract and passes `naming={atLeast(data.role, "admin") ? { form: nameForm, fixedNotice: slugFixedNotice, onSlugFixed } : undefined}` to `FirstScreen` (`projectName` stays).
5. `traces/index.tsx`, `TracesPage`, right after `firstRunKey` (line 124):
   ```ts
   // The first screen's name area (D-FR-3): decided by `slug_changeable` when the page opened for
   // this project, kept by project id so a slug change or the probe's refetch does not flip it.
   const [naming, setNaming] = useState({
     id: data.id,
     form: data.slug_changeable === true,
     fixedNotice: false,
   });
   if (naming.id !== data.id) {
     setNaming({ id: data.id, form: data.slug_changeable === true, fixedNotice: false });
   }
   ```
   (a state update during render, React's documented pattern for state derived from a changed prop). In the `onboarding` branch, `OnboardingPanel` gets:
   ```tsx
   nameForm={naming.id === data.id ? naming.form : data.slug_changeable === true}
   slugFixedNotice={naming.id === data.id && naming.fixedNotice}
   onSlugFixed={() => {
     setNaming({ id: data.id, form: false, fixedNotice: true });
   }}
   onKeyCreated={(secret) => {
     setFirstRunKey({ ref, secret });
     // A key fixes the slug (D-FR-6): the form gives way now, and the read says so.
     setNaming((previous) => ({ id: data.id, form: false, fixedNotice: previous.id === data.id && previous.fixedNotice }));
     void queryClient.invalidateQueries({ queryKey: projectQuery(org, project).queryKey });
   }}
   ```
   (`projectQuery` from `@/api/queries`; `queryClient` is the one declared at line 228.)
6. `panel.test.tsx`: `renderPanel` becomes `renderPanel(org: string, options: { role?: Schema<"Project">["role"]; nameForm?: boolean } = {})` (`import type { Schema } from "@/api/types";`): the provider's `data` uses `role: options.role ?? "owner"` (no cast needed), and `OnboardingPanel` gets `nameForm={options.nameForm ?? false}`, `slugFixedNotice={false}`, `onSlugFixed={vi.fn()}`. Existing calls keep working.
7. `first-screen.test.tsx`: the existing tests pass no `naming` and keep passing. For the new tests, add a helper `inProject(ui: ReactNode, slugChangeable = true)` returning `<ProjectProvider value={{ org: "acme", project: "support-bot", ref: projectRef("acme", "support-bot"), data: { ...projectFixture, role: "owner", slug_changeable: slugChangeable } as Schema<"Project"> }}>{ui}</ProjectProvider>` (imports: `ProjectProvider` from `@/components/shell/project-context`, `projectRef` from `@/api/project-ref`, `projectFixture` from `../../../../fixtures/api/static/project.json`), rendered through `renderScreen`.

### Tests

`project-name.test.tsx` (new). Harness, exactly:
```tsx
async function renderName(naming: Naming, slugChangeable: boolean) {
  const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  const rootRoute = createRootRoute({
    component: () => (
      <ProjectProvider
        value={{
          org: "acme",
          project: "support-bot",
          ref: projectRef("acme", "support-bot"),
          data: { ...projectFixture, role: "owner", slug_changeable: slugChangeable } as Schema<"Project">,
        }}
      >
        <ProjectName naming={naming} />
      </ProjectProvider>
    ),
  });
  const traces = createRoute({ getParentRoute: () => rootRoute, path: "$org/$project/traces", component: () => null });
  const router = createRouter({
    routeTree: rootRoute.addChildren([traces]),
    history: createMemoryHistory({ initialEntries: ["/acme/support-bot/traces"] }),
  });
  render(
    <QueryClientProvider client={queryClient}>
      <RouterProvider router={router} />
    </QueryClientProvider>,
  );
  await router.load();
  return { user: userEvent.setup(), router };
}
```
A move is read from `router.state.location.pathname`. The provider's `data` is static, so a name-only save never settles "Saved" here (that is asserted in the traces page test). `server.use` a `PATCH /api/v1/projects/:project` handler that records each body and answers `{ ...projectFixture, ...body }`.
- `saves the name only`: `naming={{ form: true, fixedNotice: false, onSlugFixed: vi.fn() }}`, change Name to "Checkout bot", click "Save" → one PATCH, body exactly `{ name: "Checkout bot" }`; the pathname stays `/acme/support-bot/traces`.
- `changes the slug and moves to the new URL`: change Slug to `checkout-bot`, Save → body `{ slug: "checkout-bot" }`; the pathname becomes `/acme/checkout-bot/traces`.
- `checks the slug before sending`: Slug `Bad Slug`, Save → the handler is not called; the Slug field shows `projectSlugError("Bad Slug") ?? ""` (the function returns `string | undefined`).
- `shows a taken slug on its field`: PATCH → `problemResponse(409, "conflict", { detail: "slug taken", errors: [{ field: "slug", message: "is taken" }] })` → "This slug is taken."
- `reports a slug fixed refusal`: PATCH → `problemResponse(409, "conflict", { detail: "slug fixed" })` → `onSlugFixed` called once.
- `keeps Save disabled until something changes`: the "Save" button is disabled on first render.
- `shows the slug fixed message with Rename`: `naming={{ form: false, fixedNotice: true, onSlugFixed: vi.fn() }}` → button "Rename", no form "Project name", an alert with `SLUG_FIXED_MESSAGE`.
- `renames from the dialog`: `form: false`, `slug_changeable: false` → `getByText(/Project:/)` and "Support bot"; click "Rename" → dialog "Rename project" with textbox "Name" and no textbox "Slug"; change the name, click the dialog's "Save" → body `{ name: … }`, the dialog is gone.
- `offers the slug in the dialog while it can change`: `form: false`, `slug_changeable: true` → the dialog's textbox "Slug" has the value `support-bot`.
- `keeps the dialog open while saving`: the PATCH handler waits on a promise the test releases (as the traces test "keeps a created key while the probe refetches" does); open, change the slug (`slug_changeable: true`), Save → "Cancel" is disabled and `user.keyboard("{Escape}")` leaves the dialog open; release → the pathname becomes `/acme/<new slug>/traces` and the dialog is gone.
- `cancel keeps the values`: open, change the name, "Cancel" → no PATCH; open again → the textbox "Name" has "Support bot".

`first-screen.test.tsx`:
- `shows the slug hints with the name form`: `server.use` the api-keys list empty (`{ data: [], next_cursor: null }`); render `inProject(<Harness {...PROPS} naming={{ form: true, fixedNotice: false, onSlugFixed: vi.fn() }} />)`; open "Manual setup" → texts `SLUG_HINT_COMMAND` and (after `findByRole("button", { name: "Create a secret key" })`) `SLUG_HINT_KEY`.
- `leaves the key hint out when the project has a key`: same with the default api-keys mock (one active key) → `SLUG_HINT_COMMAND` shows, `SLUG_HINT_KEY` does not (after the "This project has a key" text shows).
- `shows no hint without the form`: `naming={{ form: false, … }}` → neither hint, button "Rename"; no `naming` (no provider needed) → neither hint and no "Rename".

`panel.test.tsx`:
- `gives members the name only`: `renderPanel("acme", { role: "member", nameForm: true })` → `getByText(/Project:/)` and `getByText("Playground")`; no form "Project name"; no button "Rename".

`traces/index.test.tsx` (empty traces list as in the other first-screen tests). Add this helper next to `projectAs` and use it in each case (`changeable` is read at each GET; `refuse`, when it returns a response, answers the PATCH instead):
```ts
function editableProject(changeable: () => boolean, refuse?: () => Response | undefined) {
  let current: Record<string, unknown> = { ...projectFixture, slug_changeable: true };
  return [
    http.get("/api/v1/projects/:project", () =>
      HttpResponse.json({ ...current, slug_changeable: changeable() }),
    ),
    http.patch("/api/v1/projects/:project", async ({ request }) => {
      const refused = refuse?.();
      if (refused) {
        return refused;
      }
      const body = (await request.json()) as Record<string, unknown>;
      current = { ...current, ...body };
      return HttpResponse.json(current);
    }),
  ];
}
```
Cases (`let changeable = true` and `editableProject(() => changeable)` where a case flips it; `problemResponse` from `@/test/problem`, `projectQuery` from `@/api/queries`):
- `names the project from the first screen`: change Name to "Checkout bot", Save → "Saved" shows (the layout refetches the project); then change Slug to `checkout-bot`, Save → `router.state.location.pathname` is `/acme/checkout-bot/traces`, the text ending `--project acme/checkout-bot` shows, and the form "Project name" is still there.
- `switches to Rename once a key is created here`: the api-keys list empty, `POST …/api-keys` → 201 `api-key-created.json` and sets `changeable = false` (the GET answers `slug_changeable: changeable`). Open Manual setup, click "Create a secret key" → the form "Project name" is gone, button "Rename" shows, and `await waitFor(() => expect(queryClient.getQueryData(projectQuery("acme", "support-bot").queryKey)).toMatchObject({ slug_changeable: false }))` (`getQueryData` is untyped for this key, so use `toMatchObject`, as `general.test.tsx:392` does).
- `keeps the name form while the probe refetches`: GET answers `slug_changeable: changeable`; once the form shows, set `changeable = false`, invalidate `projectQuery("acme", "support-bot").queryKey` and wait for the cache to hold `slug_changeable: false` (as above); then hold and release the probe as in "keeps a created key while the probe refetches" → after the panel comes back, the form "Project name" is still shown.
- `keeps the slug fixed message for the visit`: PATCH → `problemResponse(409, "conflict", { detail: "slug fixed" })`; change Slug, Save → button "Rename" and the alert `SLUG_FIXED_MESSAGE`; hold and release the probe → after the panel comes back, still "Rename" and the alert, no form.
- `offers Rename when the slug is fixed`: the default project mock (`slug_changeable: false`, role owner) → button "Rename", no form "Project name".

**Done when:** `pnpm --dir web exec vitest run src/components/onboarding 'src/routes/$org/$project/traces/index.test.tsx' 'src/routes/$org/$project/settings/general.test.tsx' src/routes/setup --maxWorkers=8` passes, `pnpm --dir web run typecheck` passes, Biome passes on the touched files.

**Commit:** `Name the project from the first screen`

---

## P4 — Send the first-run events

**Goal:** the traces page's first screen sends `first_run.shown` and `first_run.path_chosen` (D-FR-5).

**Edit:** `web/src/components/onboarding/first-screen.tsx`, `web/src/components/onboarding/first-screen.test.tsx`, `web/src/components/onboarding/snippet-tabs.tsx`, `web/src/components/onboarding/panel.tsx`, `web/src/components/onboarding/panel.test.tsx`, `web/src/routes/$org/$project/traces/index.tsx`, `web/src/routes/$org/$project/traces/index.test.tsx`.

### Contracts

`FirstScreen` gains the optional prop

```ts
  /** Called when the user takes a path (D-FR-5). Only the traces page passes it. */
  onPathChosen?: (path: FirstRunPath) => void;
```

(`FirstRunPath` from `@/lib/analytics`). `SnippetTabs` gains `onCopied?: () => void`.

### Steps

1. `snippet-tabs.tsx`: `SnippetTabs({ origin, apiKey, onCopied })`; `SnippetBlock` takes `onCopied?: () => void` and passes it to its `CopyButton` (`onCopied` prop, called after a successful write). Both blocks of every tab get it. `secret-dialog.tsx` does not change (it passes none).
2. `first-screen.tsx`, `ConnectColumn` (receives `onPathChosen` from `FirstScreen`):
   - the command's `CopyButton`: `onCopied={() => onPathChosen?.("cli")}`;
   - `PromptButton` takes `onCopied?: () => void`, called right after `setCopied(true)`; pass `() => onPathChosen?.("agent_prompt")`;
   - each migration `<a>`: `onClick={() => onPathChosen?.("migration")}`;
   - `KeyInPlace`'s `onCreated`: `(secret) => { onKeyCreated(secret); onPathChosen?.("manual"); }`;
   - `SnippetTabs`: `onCopied={() => onPathChosen?.("manual")}`.
   `DemoColumn` takes `onPathChosen?: (path: FirstRunPath) => void` too; its `Link`: `onClick={() => onPathChosen?.("demo")}`.
3. `panel.tsx`: pass `onPathChosen={(path) => { track({ name: "first_run.path_chosen", properties: { path } }); }}` to `FirstScreen` (`track` from `@/lib/analytics`). The Demo org note sends nothing.
4. `traces/index.tsx`, `TracesPage`: right after `onboarding` is computed (line ~417):
   ```ts
   // D-FR-5: once per visit of this project, when the probe found no trace (not when it failed),
   // outside the Demo org, whose note is not the first screen.
   const firstScreen = onboarding && !projectProbe.isError && probeRows === 0 && !isDemoOrg(org);
   const shownFor = useRef<string | undefined>(undefined);
   // Another project is another visit: its first screen is reported again on the way back.
   useEffect(() => {
     shownFor.current = undefined;
   }, [data.id]);
   useEffect(() => {
     if (firstScreen && shownFor.current !== data.id) {
       shownFor.current = data.id;
       track({ name: "first_run.shown" });
     }
   }, [firstScreen, data.id]);
   ```
   (`isDemoOrg` from `@/lib/demo-org`, `track` from `@/lib/analytics`; `useRef` and `useEffect` are already imported). Check that no early `return` precedes this point in `TracesPage` (hooks must run unconditionally); if one does, stop and report.
5. Tests capture events as `theme-toggle.test.tsx` does: `const sent: WireEvent[][] = []; const stop = startAnalytics({ send: async (events) => { sent.push(events); }, flushMs: 60_000 });`, the test body in `try`, `stop()` in `finally` (it flushes the queue), then read `sent.flat()`.

### Tests

`first-screen.test.tsx` (each with `stubClipboard()` and `const onPathChosen = vi.fn()`):
- `reports the paths`: `<FirstScreen {...PROPS} demo onPathChosen={onPathChosen} />`; copy the command → last call `"cli"`; click "Copy prompt for your coding agent" → `"agent_prompt"`; open Manual setup, click "Copy OTel env vars" → `"manual"`; click the link "Switching from Langfuse" → `"migration"`; click "Open the Demo org" → `"demo"`. Assert each with `await waitFor(() => expect(onPathChosen).toHaveBeenLastCalledWith(…))`. The two `<a>` and the `Link` navigate; the test router has only a root route, so give `renderScreen`'s router no extra routes and only assert the callback.
- `reports a created key as manual`: `<Harness {...PROPS} onPathChosen={onPathChosen} />`, api-keys list empty, create → 201 `api-key-created.json` → called once with `"manual"`.
- `reports nothing when the clipboard refuses`: after `renderScreen` returns (its `userEvent.setup()` installs its own clipboard, so a stub defined earlier is replaced), define `navigator.clipboard` with `writeText: vi.fn().mockRejectedValue(new Error("denied"))` → copy the command → not called. Every clipboard stub in P4's tests is defined after the render, as the existing tests do.

`panel.test.tsx`:
- `tracks the chosen path`: `renderPanel("acme")` with analytics started, `stubClipboard`-style clipboard stub (copy the helper from `first-screen.test.tsx`), click "Copy init command" → `sent.flat()` equals `[{ name: "first_run.path_chosen", properties: { path: "cli" } }]`.
- `the Demo org note tracks nothing`: `renderPanel("demo")` with analytics started; after the note shows → no events.

`traces/index.test.tsx` (analytics started around `renderApp`; `startAnalytics` with no `context` sends no org or project):
- `tracks the first screen once per visit`: empty list → wait for the heading "Connect your app"; with analytics still running, hold and release the probe as in "keeps a created key while the probe refetches", wait for the heading again, then `stop()` → the names in `sent.flat()` include exactly one `first_run.shown`.
- `does not track the first screen when the probe failed`: the probe (`traceProbeOptions`) sends only `limit=1`, while the list always sends `from`. `server.use` the traces endpoint to answer `problemResponse(500, "internal")` when `new URL(request.url).searchParams.has("from")` is false, and `{ data: [], next_cursor: null }` otherwise. The first screen still shows (`onboardingShown` shows it when the probe failed): after `await screen.findByRole("heading", { name: "Connect your app" })`, `stop()` → no `first_run.shown`.
- `tracks nothing when the project has traces`: the default mocks → after the first row shows (find a row as the existing list tests do), `stop()` → no `first_run.shown`.

**Done when:** `pnpm --dir web exec vitest run src/components/onboarding src/components/secret-dialog.test.tsx 'src/routes/$org/$project/traces/index.test.tsx' src/lib/analytics-catalog.test.ts --maxWorkers=8` passes, `pnpm --dir web run typecheck` passes, Biome passes on the touched files.

**Commit:** `Send the first-run analytics events`

---

## P5 — Decisions, specs, docs, changelog, roadmap

**Goal:** the documents say what M3b ships, and spec 12's analytics paragraph matches the code.

**Edit:** `docs/plans/first-run/README.md`, `docs/plans/first-run/first-trace.md`, `docs/mvp-decisions.md`, `docs/spec/11-ui.md`, `docs/spec/12-operations.md`, `docs/roadmap.md`, `CHANGELOG.md`, `website/src/content/docs/docs/get-started/ui.mdx`, `website/src/content/docs/docs/platform/organizations-and-access.mdx`.

### Steps

1. `docs/plans/first-run/README.md`:
   - D-FR-3: right after `otherwise the name with a "Rename" link)` and before the `;` that follows it, insert ` (amended 2026-12-04, the coordinator: the form stays for the visit, except that a key created from this page's Manual setup turns it at once into the name with the Rename link and refetches the project; after a key created elsewhere, a refused slug save shows "The slug can no longer change: an API key was created for this project." and then turns it the same way; name-only saves keep working; the setup's "Send your first trace" keeps the plain name with no Rename link, since its key fixed the slug)`.
   - § Architecture › Contracts, last bullet (line 68): it becomes exactly "- The two analytics events join the catalog and its committed dump (`fixtures/analytics/catalog.json`) (D-FR-5); the telemetry docs page lists no events since the docs reset (`cb25d7b`)."
   - § Milestones, the closing paragraph: replace "the analytics catalog with its dump and the telemetry docs page," with "the analytics catalog with its dump,".
2. `docs/mvp-decisions.md` § Track FR:
   - D-FR-3 row: replace the sentence "The inline name and slug form and the Rename link are M3b (D-FR-6)." with "For project admins, the project's name is an inline name and slug form while `slug_changeable` was true when the page opened, else the name with a Rename button (D-FR-6); the form stays for the visit, except that a key created in its Manual setup switches it at once, and a slug save refused because a key exists shows why and switches it; the setup screen keeps the plain name (amended 2026-12-04)."
   - Add a D-FR-5 row between the D-FR-4 and D-FR-6 rows, exactly:
     `| D-FR-5 | First-run measurements | **Two web events of the analytics catalog, sent wherever `[analytics]` is set.** `first_run.shown` (no properties) once per visit of a project's traces page when the first screen appears because its probe found no trace (not when the probe failed, not inside the Demo org); `first_run.path_chosen` with `path` `cli` (the `init` command copied), `agent_prompt` (the agent prompt copied), `manual` (a key created or a snippet copied), `demo` (the Demo org opened) or `migration` (a migration page opened). The setup screen sends none (self-hosted, where analytics is off). Ids and enums only. Rejected: measuring from page views (they carry the route template only, which cannot tell the first screen from an empty list). |`
   - D-FR-6 row: after "The change is audited as its own action, and the UI moves to the new URL." insert " The slug changes in the project settings, in the first screen's inline form and in its Rename dialog; the first screen says that running `init` or creating a key fixes the slug."
3. `docs/spec/11-ui.md`, line 113 (the traces Empty state): replace "Connect your app shows the project's name;" with "Connect your app shows the project's name: for project admins, while `slug_changeable` was true when the page opened, a form with "Name" and "Slug" and its own "Save" (a slug change moves to the project's new URL; a key created in Manual setup, or a slug save refused with `slug fixed`, turns the form into the name with "Rename", the latter with the message "The slug can no longer change: an API key was created for this project."), otherwise the name and a "Rename" button opening a dialog with "Name", and "Slug" while the project read says `slug_changeable`; with the form, "Running this command or creating a key fixes the project's slug." under the command and "Creating a key fixes the project's slug." above the key button (D-FR-6); other roles, and the setup screen, show the name only;". Line 309 (§ Product analytics): after "`theme.changed` and `assistant.panel_opened`" insert ", and on a project's empty traces page `first_run.shown` (once per visit when the probe found no trace) and `first_run.path_chosen` with `path` `cli`, `agent_prompt`, `manual`, `demo` or `migration` (D-FR-5)". Line 10 (the setup screen): no change. Line 253 (§ Settings, project General): replace "an input for project admins while `slug_changeable` is true" with "an input for project admins while `slug_changeable` is true and no save was refused with `slug fixed` since the page opened," (read the line first; keep the rest).
4. `docs/spec/12-operations.md`:
   - § Product analytics (line 165): replace the whole paragraph with exactly:
     "One typed catalog (`crates/server/src/analytics/catalog.rs`, golden `fixtures/analytics/catalog.json`): 8 web events sent by the UI to `POST /api/v1/analytics/events` (at most 50 events and 64 KiB read per request, 60 requests a minute per user) and 34 server events recorded by API handlers and MCP tools with `analytics::record`. Events go to one place only, the operator's PostHog, through a sink that runs when `[analytics]` is set, restore mode is off and its HTTP client could be built (a failed build logs a warning at startup); without a sink, recording does nothing and the endpoint drops what it receives. `GET /api/auth/config` says `analytics: true` only while the sink runs, and the UI sends only then. An event is sent when it has a user and its request carried neither `DNT: 1` nor `Sec-GPC: 1` (read by a middleware into a task-local; outside a request: opted out). The sink keeps a bounded queue of 10 000 (new events dropped when full) and posts batches of 100, or every 10 s, to `<posthog_host>/batch/`, with no retry, failures at `debug` at most once a minute, and its own HTTP client (no redirects, 10 s timeout). A capture carries `distinct_id` = the user's UUID, `$groups.org` = the org id, `project_id`, `via` (server events), the catalog properties, `$set.org_role` when the role is known, `$ip: null`, `$geoip_disable: true`, `$process_person_profile: true`; `$groupidentify` (with `distinct_id` `org_<org id>`, no person profile) sets the group's `plan` the first time an org's event is sent, when its plan changes, and otherwise at most once an hour. A web event's org and project are resolved with the page's access checks, only while the sink runs; an event whose org or project cannot be resolved, or that exceeds the five contexts resolved per request, is dropped. Shutdown drops queued events. The heartbeat does not count these events; it sends only its own bucketed volumes (D-TL-8)."
     Before writing it, check each number and behaviour against `crates/server/src/analytics/mod.rs`, `posthog.rs` (`FLUSH_INTERVAL`, `MAX_BATCH`, `QUEUE_CAPACITY`, `REQUEST_TIMEOUT`, `FAILURE_LOG_INTERVAL`, `GROUP_REFRESH_NS`, `group_due`, `capture`, `group_identify`), `routes/analytics.rs` (`MAX_EVENTS`, `MAX_BODY_BYTES`, `MAX_CONTEXTS`, the drop of an unresolved context), `analytics/actor.rs` (`request_opted_out`) and `serve.rs` (the sink's worker is one of the background tasks aborted at shutdown); if any differs, stop and report it.
   - § Telemetry (line 155): replace "`website/src/content/docs/docs/self-hosting/telemetry.md`" with "`website/src/content/docs/docs/self-hosting/security-and-telemetry.mdx` § What the daily heartbeat sends" (that page replaced it in the docs reset `cb25d7b`).
5. `docs/roadmap.md`, the FR row (line 74): the plans column reads "`m1-plan.md`, `m2-plan.md`, `m3-first-screen.md` and `first-trace.md` (M4)"; make it "`m1-plan.md`, `m2-plan.md`, `m3-first-screen.md`, `m3b-name-and-events.md` and `first-trace.md` (M4)". Status column: "Design merged; **M1**, **M2** and **M3** merged; **M3b** (naming and events) in review".
6. `CHANGELOG.md` § `[Unreleased]` § Added, right after the line that starts "- A project with no traces opens on a first screen": "- Project admins can name a new project and change its slug on its first screen until it has an API key, and rename it from there afterwards; where `[analytics]` is set, the first screen sends `first_run.shown` and `first_run.path_chosen` (D-FR-5, D-FR-6)."
7. `website/src/content/docs/docs/get-started/ui.mdx`, line 11: after "A project with no traces opens on its first screen until the first trace arrives." insert " While the project has no API key, a project admin can name it and change its slug there; running `init` or creating a key fixes the slug, and **Rename** still changes the name."
8. `docs/plans/first-run/first-trace.md` line 30 (M4's design, stale for the same reason): replace "with its dump and telemetry docs page" with "with its dump". Add this file to the commit (it is in this phase's **Edit** list).
9. `website/src/content/docs/docs/platform/organizations-and-access.mdx`, line 13: replace "an admin can change it under **Project Settings → General** until the first API key is created" with "an admin can change it under **Project Settings → General**, or on the project's first screen, until the first API key is created".

### Tests

None (documents).

**Done when:** the edits are made exactly as listed; `cd website && node scripts/check-terms.mjs` passes.

**Commit:** `Document naming on the first screen and its events (track FR M3b)`

---

## End of plan

After P4 and P5: a Sonnet code review of the branch against `origin/main`, its findings fixed by an implementer, then `just check` once on the heavy-run host, then one PR.
