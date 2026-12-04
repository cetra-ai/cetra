# Track FR — M3b: naming on the first screen, and its events (plan)

The first screen (M3) gets the project's naming (D-FR-6, D-FR-3): for project admins, while the project's slug could change when the page opened (`slug_changeable`), an inline form with "Name" and "Slug" inputs and its own "Save" button; otherwise the project's name with a "Rename" button that opens a dialog editing the name (and the slug, when the project read says it can still change). A slug change moves the page to the project's new URL, so the `init` command and the prompt follow. Next to the command and the key button, a hint says that creating a key fixes the slug. The project settings' Name card and these two places share one hook, extracted from the settings card. The web also sends two analytics events (D-FR-5): `first_run.shown` when the first screen appears because the project's probe found no trace, and `first_run.path_chosen { path }` when the user takes a path. The events join the server's catalog, its golden dump, and the web's catalog.

**Prerequisites:** `main` with M1 (#353), M2 (#352) and M3 (#356) merged. This branch is cut from `ec86f28`.

**Read first:**
- `docs/plans/first-run/README.md`: D-FR-3 (the name area and the hint), D-FR-5 (the events), D-FR-6 (`slug_changeable`, the inline form, the Rename dialog, the move to the new URL), § Milestones M3b.
- `docs/plans/first-run/m3-first-screen.md`: how the first screen was built, especially § Choices made here from the code (the key held by `TracesPage`).
- `web/src/components/onboarding/first-screen.tsx`, `key-in-place.tsx`, `panel.tsx`, `snippet-tabs.tsx`, `first-trace.tsx`, and their tests `first-screen.test.tsx`, `panel.test.tsx`.
- `web/src/routes/$org/$project/traces/index.tsx`: `TracesPage` (line 121: `useProject()`, `firstRunKey`), the probe (lines 400–418: `listEmpty`, `projectProbe`, `probeRows`, `probing`, `onboarding`), the `onboarding` branch (near line 781). Its test `index.test.tsx` lines 683–790 (the first-screen tests) and `stubClipboard` (near line 1556).
- `web/src/routes/$org/$project/settings/general.tsx` lines 1–181 (`ProjectNameCard`, the save logic this plan moves into the hook) and its test `general.test.tsx` (the slug tests near lines 530–660).
- `web/src/components/shell/project-context.tsx` (`useProject`, `ProjectContextValue`), `web/src/lib/project-slug.ts` (`projectSlugError`), `web/src/lib/deletions.ts` (`removeProjectReads`), `web/src/api/queries.ts` (`projectQuery`, `projectListOptions`).
- `web/src/components/account/create-token-dialog.tsx` (the dialog pattern: the form mounted only while open), `web/src/components/ui/dialog.tsx`, `web/src/components/form/text-field.tsx`, `submit-button.tsx`, `form-error.tsx`, `web/src/components/copy-button.tsx` (`onCopied`).
- Analytics: `crates/server/src/analytics/catalog.rs` (all of it), `fixtures/analytics/catalog.json`, `crates/server/src/api/openapi.rs` `analytics_paths` (near line 1523), `web/src/lib/analytics.ts`, `web/src/lib/analytics-catalog.test.ts`, `web/src/components/theme-toggle.test.tsx` (how a test captures tracked events with `startAnalytics({ send, flushMs })`).

## What it is, and what it is not

When it is done:
- On a project's empty traces page, for project admins and above, when `slug_changeable` was true when the page opened for this project: under "Connect your app", a form labelled "Project name" with the inputs "Name" and "Slug", pre-filled with the current values, and a "Save" button (disabled until a value changes). Saving sends only what changed (`PATCH /api/v1/projects/{project}`). A name change refreshes the project; a slug change moves the page to `/$org/<new slug>/traces`, so the command and the prompt carry the new slug. A taken slug comes back as the slug field's error "This slug is taken."; the slug's shape is checked before sending (`projectSlugError`). Nothing waits on the form; leaving it keeps the current values.
- Otherwise, for project admins: "Project: <name>" and a "Rename" button. It opens the "Rename project" dialog: "Name", plus "Slug" when the project read says `slug_changeable: true` at that moment, pre-filled; "Save" saves and closes, "Cancel" closes. The same errors as the form.
- Members below project admin: "Project: <name>" only, as in M3.
- While the form is shown, two hints: under the command's helper line, "Running this command or creating a key fixes the project's slug."; in Manual setup, above the key button, "Creating a key fixes the project's slug." (the second not once a key was created on the page).
- If a slug save is refused because a key now exists (`slug fixed`, for example a key created in place during the same visit), the form gives way to the name with the Rename button, and the message "The slug can no longer change: an API key was created for this project." shows under it.
- The project settings' Name card behaves as today, through the same hook.
- `first_run.shown` (no properties) is sent once per visit of a project's traces page when the first screen appears because the probe found no trace: not when the probe failed, not inside the Demo org (its note is not the first screen), and not on the setup screen.
- `first_run.path_chosen { path }` is sent from the traces page's first screen when the user copies the command (`cli`), copies the agent prompt (`agent_prompt`), creates a key or copies a snippet (`manual`), clicks "Open the Demo org" (`demo`), or clicks a migration link (`migration`). Each action sends one event, every time. The setup screen and the Settings key dialog send none.
- The catalog has 42 events (8 web); `POST /api/v1/analytics/events` accepts the two new names; the golden dump and the web's `WEB_EVENT_PROPERTIES` list them.

Out of scope:
- The first-trace moment (M4, `first-trace.md`).
- The setup's "Send your first trace": it keeps the project's name as plain text (no form, no Rename: setup created a key, so the slug is fixed, and the user named the project a moment before), and sends no event.
- The telemetry docs page: `self-hosting/security-and-telemetry.mdx` no longer lists the catalog's events since the docs reset (`cb25d7b`), so it does not change. Spec 12 § Product analytics still describes the heartbeat counters that `036c33d` removed; this plan changes only its event counts there (a follow-up rewrites the paragraph).
- Docs screenshots (none shows the empty traces page).

## Decisions this plan relies on

| ID | Summary |
|---|---|
| D-FR-3 | The first screen's name area: the inline form while `slug_changeable` was true when the page opened, else the name with a Rename link; members see the name only. |
| D-FR-5 | `first_run.shown` once per page visit when the probe found no trace (not when it failed), no properties; `first_run.path_chosen { path: cli \| agent_prompt \| manual \| demo \| migration }`; the setup screen sends none; ids and enums only. |
| D-FR-6 | The slug's own input (never derived from the name); the Rename dialog edits the name and the slug, or the name only when the slug cannot change; after a change the UI moves to the new URL; the hint that creating a key fixes the slug, next to the key button and the command; `slug_changeable` is on the single-project read only. |
| D-TL-14, D-TL-15 | Web events go through `lib/analytics.ts`'s `track`; the catalog is typed, append-only, golden-checked; properties are code-defined enums. |
| Coordinator's answers (2026-12-04) | Q1: the setup screen keeps the plain name (no Rename). Q2: the form is fixed for the visit by `slug_changeable` at the page's open; a later `slug fixed` refusal turns it into the name with Rename and the settings' message. The two hint texts above. |

Choices made here from the code (no product question left):
- **"When the page opened".** The panel unmounts and remounts while the probe refetches (M3 § Choices), and the project read is refetched after a save. So `TracesPage` keeps `{ id, open }`, set from `data.slug_changeable === true` the first time it renders a project id (`data.id`, which a slug change does not change), and passes `open` down. A slug change keeps the form (same id); another project gets its own value.
- **One visit, one `first_run.shown`.** `TracesPage` remembers the project id it last sent the event for (a `useRef`); a remount of the page (leaving and coming back) is a new visit and sends again; a slug change does not (same id).
- **The shared hook** lives in `web/src/lib/project-rename.ts` (`lib/` already holds hooks such as `use-delayed-flag.ts`): the settings card, the inline form and the dialog use it; its body is `ProjectNameCard`'s save logic, unchanged except for the navigation target and the `slug fixed` flag.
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
| P2 | `web/src/lib/project-rename.ts` (new), `web/src/routes/$org/$project/settings/general.tsx` |
| P3 | `web/src/components/onboarding/project-name.tsx` (new), `web/src/components/onboarding/project-name.test.tsx` (new), `web/src/components/onboarding/first-screen.tsx`, `web/src/components/onboarding/first-screen.test.tsx`, `web/src/components/onboarding/panel.tsx`, `web/src/components/onboarding/panel.test.tsx`, `web/src/routes/$org/$project/traces/index.tsx`, `web/src/routes/$org/$project/traces/index.test.tsx` |
| P4 | `web/src/components/onboarding/first-screen.tsx`, `web/src/components/onboarding/first-screen.test.tsx`, `web/src/components/onboarding/snippet-tabs.tsx`, `web/src/components/onboarding/panel.tsx`, `web/src/components/onboarding/panel.test.tsx`, `web/src/routes/$org/$project/traces/index.tsx`, `web/src/routes/$org/$project/traces/index.test.tsx` |
| P5 | `docs/plans/first-run/README.md`, `docs/mvp-decisions.md`, `docs/spec/11-ui.md`, `docs/spec/12-operations.md`, `docs/roadmap.md`, `CHANGELOG.md`, `website/src/content/docs/docs/get-started/ui.mdx` |

P1, P2 and P5 run in parallel (disjoint files). P3 needs P2 (the hook). P4 needs P1 (the `WebEvent` type) and P3 (the same files).

Setup, once per worktree before the first web phase: `export PATH="$HOME/.local/share/nvm/v26.13.0/bin:$PATH"`, then `pnpm install --frozen-lockfile` at the repo root.

Machine load rule for every phase: run only the touched tests while iterating (`pnpm --dir web exec vitest run <paths> --maxWorkers=8`), plus `pnpm --dir web exec tsc -b` and Biome on the touched files (`pnpm exec biome check <paths>` from the repo root). Rust compiles and tests run once, right before the commit, on the heavy-run host (P1 says how). The full `just check` runs once at the end of the plan, not in the phases.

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

1. `catalog.rs`: add the enum, the two variants, their arms in `name()` (`"first_run.path_chosen"`, `"first_run.shown"`), in `source()` (the `Source::Web` arm), in `properties()` (`FirstRunPathChosen { path }` inserts `"path"` with `enum_value(path)`; `FirstRunShown` joins the no-property arm), the `CATALOG` lines, and the `parse_web` arms, all in alphabetical place as the file keeps them.
2. Tests module: `every_event()` gains `Event::FirstRunPathChosen { path: FirstRunPath::AgentPrompt }` and `Event::FirstRunShown` in alphabetical place; its doc comment says 42 variants; `catalog_names_are_sorted_unique_and_dotted` and `every_variant_is_in_the_catalog` assert 42.
3. `fixtures/analytics/catalog.json`: the two lines.
4. `openapi.rs`: the description string.
5. `web/src/lib/analytics.ts`: the contract above (the module comment and everything else unchanged).
6. Regenerate and test on the heavy-run host (the worktree has no Rust build; its disk is shared with other sessions). From the worktree root:
   ```bash
   rsync -a --delete --exclude target --exclude node_modules --exclude .git ./ macbook-m4-vm:~/cetra-fr-m3b-p1/
   ssh macbook-m4-vm 'cd ~/cetra-fr-m3b-p1 && export CARGO_TARGET_DIR=$HOME/cetra-fr-m3/target && cargo test -p cetra-server --lib analytics:: && cargo test -p cetra-server --lib routes::analytics && just openapi'
   rsync macbook-m4-vm:~/cetra-fr-m3b-p1/crates/server/openapi.json crates/server/openapi.json
   rsync macbook-m4-vm:~/cetra-fr-m3b-p1/web/src/api/schema.gen.ts web/src/api/schema.gen.ts
   ```
   `git diff --stat` must then show only the six files of **Edit**; the two generated files change only in the description string.

### Tests

`catalog.rs`:
- `the_catalog_matches_the_golden_file`, `catalog_names_are_sorted_unique_and_dotted` (42), `every_variant_is_in_the_catalog` (42), `properties_match_the_spec`, `property_values_are_scalars`: pass with the new entries.
- `parse_web_accepts_each_web_event`: add `("first_run.shown", json!({}), Event::FirstRunShown)` and `("first_run.path_chosen", json!({"path": "agent_prompt"}), Event::FirstRunPathChosen { path: FirstRunPath::AgentPrompt })`.
- `parse_web_refuses_wrong_types`: add `("first_run.path_chosen", json!({"path": "slack"}))`, `("first_run.path_chosen", json!({"path": true}))` and `("first_run.path_chosen", json!({}))`.
- New `first_run_paths_serialize_in_snake_case`: `enum_value(FirstRunPath::Cli)` is `json!("cli")`, `AgentPrompt` → `"agent_prompt"`, `Manual` → `"manual"`, `Demo` → `"demo"`, `Migration` → `"migration"`.

`web/src/lib/analytics-catalog.test.ts`: unchanged, and passes ("web events match the golden catalog").

**Done when:** the step 6 commands pass; `pnpm --dir web exec vitest run src/lib/analytics-catalog.test.ts src/lib/analytics.test.ts --maxWorkers=8` and `pnpm --dir web exec tsc -b` pass locally; `cargo fmt --check` passes for the crate on the host (`ssh macbook-m4-vm 'cd ~/cetra-fr-m3b-p1 && cargo fmt --all --check'`); Biome passes on `web/src/lib/analytics.ts`.

**Commit:** `Add the first-run events to the analytics catalog`

---

## P2 — One hook for renaming a project

**Goal:** the settings' Name card's save logic moves into `useProjectRename`, unchanged in behaviour, so the first screen can use it (refactor only).

**Edit:** `web/src/lib/project-rename.ts` (new), `web/src/routes/$org/$project/settings/general.tsx`.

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
}: {
  /** Whether to offer the slug; the caller decides from `slug_changeable`. */
  slugChangeable: boolean;
  target: RenameTarget;
  onSaved?: () => void;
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

Two differences from today's card, both needed by the first screen and harmless to it: on `slug fixed` the hook also sets `slugFixed` (so `slugEditable` turns false and no slug is sent again) and resets the slug input to `data.slug`; `onSaved` is new. The card's `slugChangeable` is the live `data.slug_changeable === true`, which the invalidation turns false as today.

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
3. Remove the imports `general.tsx` no longer uses (`fieldErrors`, `projectSlugError`, `removeProjectReads`, `Schema` if unused, `useNavigate` if unused; keep what `RetentionCard` and the rest still use: check each with grep in the file).

### Tests

- `general.test.tsx` passes unchanged (it covers the name save, the slug save and the move to the new URL, the taken slug, `slug fixed`, the read-only slug and the 403).

**Done when:** `pnpm --dir web exec vitest run 'src/routes/$org/$project/settings/general.test.tsx' --maxWorkers=8` passes, `pnpm --dir web exec tsc -b` passes, Biome passes on the two files.

**Commit:** `Share the project rename logic with a hook`

---

## P3 — The name form and the Rename dialog on the first screen

**Goal:** project admins can name the project and change its slug from the first screen (D-FR-3, D-FR-6).

**Edit:** `web/src/components/onboarding/project-name.tsx` (new), `web/src/components/onboarding/project-name.test.tsx` (new), `web/src/components/onboarding/first-screen.tsx`, `web/src/components/onboarding/first-screen.test.tsx`, `web/src/components/onboarding/panel.tsx`, `web/src/components/onboarding/panel.test.tsx`, `web/src/routes/$org/$project/traces/index.tsx`, `web/src/routes/$org/$project/traces/index.test.tsx`.

### Contracts

`project-name.tsx` (new) exports:

```ts
/** How the first screen shows the project's name to a project admin (D-FR-3). */
export type Naming = "form" | "rename";

/** The first screen's name area for project admins; needs the project context. */
export function ProjectName({ naming }: { naming: Naming }): JSX.Element;

export const SLUG_HINT_COMMAND = "Running this command or creating a key fixes the project's slug.";
export const SLUG_HINT_KEY = "Creating a key fixes the project's slug.";
```

`FirstScreen` props: `projectName` stays (the setup screen and members); a new optional prop

```ts
  /** Project admins on the traces page: the inline form or the Rename button. Needs the project context. */
  naming?: Naming;
```

`OnboardingPanel` props gain `nameForm: boolean` (`slug_changeable` when the page opened for this project).

### Steps

1. `project-name.tsx`, `ProjectName({ naming })`:
   - `const { data } = useProject();` and `const rename = useProjectRename({ slugChangeable: naming === "form", target: "/$org/$project/traces" });` (the form's hook).
   - When `naming === "form" && !rename.slugFixed`: render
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
   - Otherwise: a `div` (`flex flex-col gap-1`) holding `<p className="text-body text-muted-foreground">Project: <span className="font-medium text-foreground">{data.name}</span>{" "}<Button type="button" variant="link" className="h-auto p-0" onClick={() => setOpen(true)}>Rename</Button></p>`, then `<FormError message={rename.error} />` (shows the `slug fixed` message after the switch), then `<RenameDialog open={open} onOpenChange={setOpen} />`, where `const [open, setOpen] = useState(false);` is declared at the top of `ProjectName` (hooks unconditionally).
   - `RenameDialog({ open, onOpenChange })` (file-local): `<Dialog open={open} onOpenChange={onOpenChange}>{open ? <RenameForm onDone={() => onOpenChange(false)} /> : null}</Dialog>` (the form mounts at each opening, so it is pre-filled with the current values).
   - `RenameForm({ onDone })` (file-local): `const { data } = useProject();` and `const rename = useProjectRename({ slugChangeable: data.slug_changeable === true, target: "/$org/$project/traces", onSaved: onDone });` (read once at mount: the dialog decides at its opening). Renders `DialogContent` with `DialogHeader` → `DialogTitle` "Rename project" and `DialogDescription` "The name shows across cetra." when `!rename.slugEditable`, else "The name shows across cetra. The slug is part of every URL of this project; it can change until an API key is created for it."; a `<form id="rename-project" noValidate onSubmit=…>` with the "Name" `TextField` (id `rename-project-name`) and, when `rename.slugEditable`, the "Slug" `TextField` (id `rename-project-slug`), same props as the inline form, and `FormError`; `DialogFooter` with `<Button type="button" variant="outline" onClick={onDone}>Cancel</Button>` and `<SubmitButton form="rename-project" pending={rename.pending} disabled={!rename.dirty}>Save</SubmitButton>`.
2. `first-screen.tsx`: pass `naming` through to `ConnectColumn`. In `ConnectColumn`, the "Project:" paragraph becomes `{naming === undefined ? <p …>Project: …{projectName}…</p> : <ProjectName naming={naming} />}` (the `p` unchanged). When `naming === "form"`: after the command's caption paragraph ("The agent runs the command…"), add `<p className="text-caption text-muted-foreground">{SLUG_HINT_COMMAND}</p>`; in Manual setup, just before `KeyInPlace`, add `<p className="text-caption text-muted-foreground">{SLUG_HINT_KEY}</p>` when `createdKey === undefined` (inside the same `canConnect && secret === undefined && onKeyCreated !== undefined` condition).
3. `panel.tsx`: `OnboardingPanel` takes `nameForm: boolean` and passes `naming={atLeast(data.role, "admin") ? (nameForm ? "form" : "rename") : undefined}` to `FirstScreen` (`projectName` stays).
4. `traces/index.tsx`, `TracesPage`, after `firstRunKey`:
   ```ts
   // `slug_changeable` when the page opened for this project (D-FR-3): kept by project id, so a
   // slug change or the probe's refetch does not flip the first screen's name form.
   const [nameForm, setNameForm] = useState({ id: data.id, open: data.slug_changeable === true });
   if (nameForm.id !== data.id) {
     setNameForm({ id: data.id, open: data.slug_changeable === true });
   }
   ```
   and pass `nameForm={nameForm.id === data.id ? nameForm.open : data.slug_changeable === true}` to `OnboardingPanel`.
5. `panel.test.tsx`: its `OnboardingPanel` renders pass `nameForm={false}`; add the test below.
6. `first-screen.test.tsx`: the existing tests pass no `naming` and keep passing; add the tests below. Tests that render `naming` wrap `FirstScreen` in a `ProjectProvider` (as `panel.test.tsx` does) with `data: { ...projectFixture, slug: "support-bot", name: "Support bot", role: "owner", slug_changeable: <case> }`.

### Tests

`project-name.test.tsx` (new). Render inside `ProjectProvider` with a router (copy `renderPanel` from `panel.test.tsx`: a root route and also a `/$org/$project/traces` route, so the move can be observed through `router.state.location.pathname`); `server.use` a `PATCH /api/v1/projects/:project` handler that records the body:
- `saves the name only`: `naming="form"`, change Name to "Checkout bot", click "Save" → the body is exactly `{ name: "Checkout bot" }`; the location does not change; "Saved" shows.
- `changes the slug and moves to the new URL`: change Slug to `checkout-bot`, Save → body `{ slug: "checkout-bot" }`; the location becomes `/acme/checkout-bot/traces`.
- `checks the slug before sending`: Slug `Bad Slug` → Save sends nothing (handler not called); the slug field shows the `projectSlugError` message.
- `shows a taken slug on its field`: PATCH → 409 `problemResponse` with `detail: "slug taken"` (see `general.test.tsx` for the exact problem shape it uses) → "This slug is taken." on the Slug field.
- `turns into the Rename button when the slug became fixed`: PATCH → the `slug fixed` problem (as in `general.test.tsx`) → no form "Project name"; button "Rename"; text `SLUG_FIXED_MESSAGE`.
- `keeps Save disabled until something changes`: the Save button is disabled on first render.
- `renames from the dialog`: `naming="rename"`, project `slug_changeable: false` → "Project: Support bot", click "Rename" → dialog "Rename project" with "Name" and no "Slug"; change the name, Save → body `{ name: … }`, dialog closed.
- `offers the slug in the dialog while it can change`: `naming="rename"`, `slug_changeable: true` → the dialog has "Slug" pre-filled `support-bot`.
- `cancel keeps the values`: open, edit the name, Cancel → no request; reopening shows the current name again.

`first-screen.test.tsx`:
- `shows the slug hints with the name form`: `naming="form"` → both `SLUG_HINT_COMMAND` and `SLUG_HINT_KEY` texts (open Manual setup; mock the api-keys list empty so the key button shows).
- `shows no hint without the form`: `naming="rename"` → neither text; no `naming` → neither text and no "Rename".

`panel.test.tsx`:
- `gives members the name only`: project `role: "member"`, `nameForm={true}` → "Project: Playground", no form "Project name", no button "Rename".

`traces/index.test.tsx` (empty traces list as in the other first-screen tests; `server.use` the project read with `slug_changeable: true` and a PATCH handler answering the merged project, like `savingProject` in `general.test.tsx`):
- `names the project from the first screen`: change Slug to `checkout-bot`, Save → `router.state.location.pathname` is `/acme/checkout-bot/traces`, and the command text ends with `--project acme/checkout-bot`; the form "Project name" is still shown.
- `keeps the name form while the probe refetches`: the project read answers `slug_changeable: true` first, then `false` (switch a flag after the first answer); invalidate the probe as in "keeps a created key while the probe refetches" and the project query (`projectQuery("acme", "support-bot").queryKey`) → after the panel comes back, the form "Project name" is still shown.
- `offers Rename when the slug is fixed`: the default project mock (`slug_changeable: false`, role owner) → button "Rename", no form "Project name".

**Done when:** `pnpm --dir web exec vitest run src/components/onboarding 'src/routes/$org/$project/traces/index.test.tsx' 'src/routes/$org/$project/settings/general.test.tsx' src/routes/setup --maxWorkers=8` passes, `pnpm --dir web exec tsc -b` passes, Biome passes on the touched files.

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
2. `first-screen.tsx`, `ConnectColumn` (receives `onPathChosen`):
   - the command's `CopyButton`: `onCopied={() => onPathChosen?.("cli")}`;
   - `PromptButton` takes `onCopied?: () => void`, called after `setCopied(true)`; pass `() => onPathChosen?.("agent_prompt")`;
   - each migration `<a>`: `onClick={() => onPathChosen?.("migration")}`;
   - `KeyInPlace`'s `onCreated`: `(secret) => { onKeyCreated(secret); onPathChosen?.("manual"); }`;
   - `SnippetTabs`: `onCopied={() => onPathChosen?.("manual")}`.
   `DemoColumn` takes `onPathChosen` too; its `Link`: `onClick={() => onPathChosen?.("demo")}`.
3. `panel.tsx`: pass `onPathChosen={(path) => { track({ name: "first_run.path_chosen", properties: { path } }); }}` to `FirstScreen` (`track` from `@/lib/analytics`). The Demo org note sends nothing.
4. `traces/index.tsx`, `TracesPage`: after `onboarding` is computed:
   ```ts
   // D-FR-5: once per visit of this project, when the probe found no trace (not when it failed),
   // outside the Demo org, whose note is not the first screen.
   const firstScreen =
     onboarding && !projectProbe.isError && probeRows === 0 && !isDemoOrg(org);
   const shownFor = useRef<string | undefined>(undefined);
   useEffect(() => {
     if (firstScreen && shownFor.current !== data.id) {
       shownFor.current = data.id;
       track({ name: "first_run.shown" });
     }
   }, [firstScreen, data.id]);
   ```
   (`isDemoOrg` from `@/lib/demo-org`, `track` from `@/lib/analytics`; add `useRef`/`useEffect` to the React import if missing). The hooks sit with the other hooks, before any early return of the component.
5. Tests capture events as `theme-toggle.test.tsx` does: `startAnalytics({ send: async (events) => { sent.push(events); }, flushMs: 60_000 })`, then `stop()` in a `finally`, then read `sent.flat()`.

### Tests

`first-screen.test.tsx` (each with `onPathChosen={vi.fn()}`, `demo` true where it clicks the Demo link, `stubClipboard()`):
- `reports the paths`: copy the command → called with `"cli"`; copy the prompt → `"agent_prompt"`; open Manual setup and copy the OTel env vars → `"manual"`; click "Switching from Langfuse" → `"migration"`; click "Open the Demo org" → `"demo"`.
- `reports a created key as manual`: api-keys list empty, create → 201 → called with `"manual"` once.
- `reports nothing when the clipboard refuses`: `writeText` rejects → copy the command → not called.
- `the setup variant reports nothing`: with `secret` set and no `onPathChosen`, copying the command throws nothing (no callback; a smoke test).

`panel.test.tsx`:
- `tracks the chosen path`: org `acme`, analytics started, copy the init command → the sent events equal `[{ name: "first_run.path_chosen", properties: { path: "cli" } }]`.
- `the Demo org note tracks nothing`: org `demo`, analytics started → no events.

`traces/index.test.tsx` (analytics started around `renderApp`):
- `tracks the first screen once per visit`: empty list → after the heading "Connect your app", events are `[{ name: "first_run.shown" }]`; invalidate the probe as in "keeps a created key while the probe refetches" and wait for the panel to come back → still one `first_run.shown`.
- `does not track the first screen when the probe failed`: the probe (`traceProbeOptions`) sends only `limit=1`, while the list always sends `from`. `server.use` the traces endpoint to answer `problemResponse(500, "internal")` when `new URL(request.url).searchParams.has("from")` is false, and `{ data: [], next_cursor: null }` otherwise. The first screen still shows (`onboardingShown` shows it when the probe failed): after `await screen.findByRole("heading", { name: "Connect your app" })`, `stop()` and assert that no sent event is named `first_run.shown`.
- `tracks nothing when the project has traces`: the default mocks (traces) → no `first_run.shown` after the first row shows.

**Done when:** `pnpm --dir web exec vitest run src/components/onboarding src/components/secret-dialog.test.tsx 'src/routes/$org/$project/traces/index.test.tsx' src/lib/analytics-catalog.test.ts --maxWorkers=8` passes, `pnpm --dir web exec tsc -b` passes, Biome passes on the touched files.

**Commit:** `Send the first-run analytics events`

---

## P5 — Decisions, specs, docs, changelog, roadmap

**Goal:** the documents say what M3b ships.

**Edit:** `docs/plans/first-run/README.md`, `docs/mvp-decisions.md`, `docs/spec/11-ui.md`, `docs/spec/12-operations.md`, `docs/roadmap.md`, `CHANGELOG.md`, `website/src/content/docs/docs/get-started/ui.mdx`.

### Steps

1. `README.md`, D-FR-3: after "otherwise the name with a "Rename" link);", insert " (amended 2026-12-04, the coordinator: the form is decided by `slug_changeable` when the page opened and stays for the visit; if a slug save is then refused because a key now exists, it becomes the name with the Rename link and the message "The slug can no longer change: an API key was created for this project."; the setup's "Send your first trace" keeps the plain name, with no Rename link, since its key fixed the slug)". Apply the same amendment to D-FR-3's row in `docs/mvp-decisions.md` (§ Track FR, the `D-FR-3` line; read it first and append the same parenthesis at the end of its description cell).
2. `docs/spec/11-ui.md`, line 113 (the traces Empty state): replace "Connect your app shows the project's name;" with "Connect your app shows the project's name: for project admins, while `slug_changeable` was true when the page opened, a form with "Name" and "Slug" and its own "Save" (a slug change moves to the project's new URL; a later `slug fixed` refusal turns the form into the name with "Rename"), otherwise the name and a "Rename" button opening a dialog with "Name", and "Slug" while the project read says `slug_changeable`; with the form, "Running this command or creating a key fixes the project's slug." under the command and "Creating a key fixes the project's slug." above the key button (D-FR-6); other roles see the name only;". Line 309 (§ Product analytics): after "`theme.changed` and `assistant.panel_opened`" insert ", and on a project's empty traces page `first_run.shown` (once per visit when the probe found no trace) and `first_run.path_chosen` with `path` `cli`, `agent_prompt`, `manual`, `demo` or `migration` (D-FR-5)". Check line 10 (the setup screen): no change (the setup keeps the plain name).
3. `docs/spec/12-operations.md` § Product analytics: "6 web events" → "8 web events" (the server count, 34, is unchanged).
4. `docs/roadmap.md`, the FR row: plans column adds `` `m3-first-screen.md`, `m3b-name-and-events.md` `` (keep the order: … `m2-plan.md`, `m3-first-screen.md`, `m3b-name-and-events.md` and `first-trace.md` (M4)); status column: "Design merged; **M1**, **M2** and **M3** merged; **M3b** (naming and events) in review".
5. `CHANGELOG.md` § `[Unreleased]` § Added, after the first-screen line: "- Project admins can name a new project and change its slug on its first screen, or rename it from there once the slug is fixed; the first screen sends `first_run.shown` and `first_run.path_chosen` to the analytics catalog where `[analytics]` is set (D-FR-5, D-FR-6)."
6. `get-started/ui.mdx`, the first-screen paragraph (line 11): after "A project with no traces opens on its first screen until the first trace arrives." insert " While the project has no API key, a project admin can name it and change its slug there; creating a key or running `init` fixes the slug, and **Rename** still changes the name."

### Tests

None (documents). `cd website && node scripts/check-terms.mjs` must pass.

**Done when:** the edits are made exactly as listed; `cd website && node scripts/check-terms.mjs` passes.

**Commit:** `Document naming on the first screen and its events (track FR M3b)`

---

## End of plan

After P5 and P4: a Sonnet code review of the branch against `origin/main`, its findings fixed by an implementer, then `just check` once on the heavy-run host, then one PR.
