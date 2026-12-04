# Track FR — M4: the first-trace moment (plan)

The first trace becomes a visible moment, all in the browser (`first-trace.md`, D-FR-7 to D-FR-9). While a project's traces page shows its first screen, it polls the project's probe every 5 s instead of the list; when the probe finds a trace, the page renews the list's window, shows "Your first trace arrived" (or "Traces arrived" for an older project) above the list with "Open it", and highlights the trace's row. A browser-local **waiting project** (per signed-in user, in `localStorage`) is set when the first screen of a project younger than 14 days shows, or when the self-hosted setup's "Send your first trace" shows. While it is set, every signed-in page except that project's own traces list page polls its probe by project id every 30 s, and a **notice** in the corner of the app says "Your first trace arrived in `<project>`" with "Open it". Whoever shows the arrival clears the entry and sends `first_run.first_trace_seen`, a new web event of the analytics catalog that names the project by its id alone.

**Prerequisites:** `main` with M3b merged (#357, `5cf5fc1`). This branch is cut from `5cf5fc1`.

**Read first:**
- `docs/plans/first-run/first-trace.md`, all of it (D-FR-7, D-FR-8, D-FR-9, § Milestone M4).
- `docs/plans/first-run/README.md`: D-FR-3, D-FR-5 (and `first_run.shown`), D-FR-6.
- `docs/plans/first-run/m3b-name-and-events.md` § Choices made here from the code (the `naming` state kept by project id; one `first_run.shown` per visit) and § P1 (how a catalog event is added).
- `web/src/routes/$org/$project/traces/index.tsx`: `TracesPage` (lines 123–136: `useProject()`, `naming`); the list query and its `refetchInterval` (lines 240–261); `openTrace` (line 375); the probe, `probing`, `onboarding`, `firstScreen` and `first_run.shown` (lines 412–444); `highlighted` (lines 508–514); the content column (the `<div className="flex min-w-0 flex-1 flex-col">` near line 810). Its test `index.test.tsx`: the first-screen tests at lines 686–1150, `editableProject` and the naming tests near lines 2366–2560.
- `web/src/components/onboarding/state.ts`, `poll.ts`, `first-trace.tsx` (the setup screen's `FirstTraceScreen`), `web/src/routes/setup/index.tsx` and `workspace.tsx` with their tests.
- `web/src/components/data-table/use-infinite-list.ts` (`traceProbeOptions`), `web/src/lib/list-anchor.ts` (`useListAnchor`, `renew`, the `entries` map, `anchorKey`) and its test.
- `web/src/lib/analytics.ts`, `analytics-install.ts`, and their tests `analytics.test.ts`, `analytics-install.test.tsx`, `analytics-catalog.test.ts`.
- `web/src/api/client.ts` (`api`, `unauthorizedMiddleware`), `web/src/api/session.ts`, `web/src/api/auth.ts` (`clearUserData`), `web/src/components/auth/use-sign-out.ts`, `web/src/components/user-menu.test.tsx`.
- `web/src/routes/__root.tsx`, `web/src/routes/$org/route.tsx`, `web/src/routes/account.tsx`, `web/src/routes/admin/route.tsx`, `web/src/lib/embed.ts` (`isEmbedMode`), `web/src/lib/last-project.ts` (the `localStorage` pattern), `web/src/product.ts` (`STORAGE_PREFIX`).
- `web/src/test/setup.ts`, `web/src/test/render.tsx` (`renderApp`), `web/src/test/fixtures.ts` (`ADA_ID`, `PROJECT_ID`), `fixtures/api/static/me.json`, `project.json`, `setup-response.json`, `org-created.json`.
- Analytics on the server: `crates/server/src/analytics/catalog.rs` (all of it), `crates/server/src/routes/analytics.rs` (`resolve`, lines 130–180, and its tests), `fixtures/analytics/catalog.json`, `crates/server/src/api/openapi.rs` near line 1523.

## The check against a real server (first-trace.md § Why)

Done before this plan, on 2026-12-04, against a real `cetra serve` (the local debug build of 2026-11-25; the list's window and the probe are unchanged since). With the window's anchor fixed, then one OTLP span starting 3 s after the anchor: the list (`from = anchor − 15 min`, `to = anchor`) answered 0 rows every second for 10 s, while the probe (`limit=1`, no window) answered the trace from the first second, and a renewed window (`to = now`) answered it too. So polling the list misses a trace that started after the page opened, and M4 polls the probe as D-FR-7 says. (The 2026-12-03 walk-through's trace most likely started before the page opened: an SDK's span starts before its export.) The final `just check` run repeats the check on a build of this branch (§ After the phases).

## What it is, and what it is not

When it is done:
- **The first screen polls the probe.** While a project's traces page shows its first screen, it refetches the probe (`limit=1`, all time) every 5 s, also after an error, and no longer refetches the list. While the first screen has already shown on this visit, a poll shows no loading state (the first screen stays up); a cached empty answer met when a visit starts is still hidden until it is refreshed (the existing guard).
- **The arrival.** The *visit's first probe answer* is the first answer the page receives on this visit (a failed probe is not an answer). When it is empty, a later answer with a trace is the arrival: the page renews the list's window (on a preset range), shows above the list, for the rest of the visit, "Your first trace arrived" when the project is the waiting project or was created less than 14 days ago, otherwise "Traces arrived", with an "Open it" button that opens the probe's trace by id, and highlights that trace's row when it is in the list. When the visit's first answer has a trace, the page shows the list as today, with no arrival.
- **The waiting project.** One entry per signed-in user in `localStorage` (`cetra.first_run.waiting.<user id>`, holding the project's id and the time it was set). It is set (unless it already holds that project, whose time is then kept) when the traces page's first screen shows because the visit's first probe answer was empty, outside the Demo org, for a project created less than 14 days ago; and when the setup's "Send your first trace" shows. It is cleared when its arrival is shown (on the traces page, or by the notice), when the setup screen's "First trace received" appears, on sign-out, and when the probe by id answers 403 or 404. It reads as absent 14 days after it was set.
- **The waiting project's traces page.** Whenever the waiting project's traces list page shows without its first screen (a trace already there, or a filter, search, custom range or toggle), it runs the probe at once, then every 30 s while the entry is set, paused while the tab is hidden and at once when it shows again. A trace there is the arrival, with the heading "Your first trace arrived"; it renews the window only on a preset range and never changes the filter, search or toggles.
- **The notice.** On the signed-in app's pages (routes under `/$org`, `/account` and `/admin`; never the sign-in, sign-up, device, invitation or setup pages, never the embed views), while the waiting project is set and the waiting project's traces list page is not the one open, the app polls the project's probe by id every 30 s (paused while hidden, at once when shown again). A 401 stops the polling for the rest of the page's life without sending the user to sign-in and keeps the entry; a 403 or 404 clears the entry; any other failure keeps polling. When it finds a trace, it reads the project (`GET /api/v1/projects/{id}`) and the user's orgs (`GET /api/auth/me`); if either fails, it shows nothing and tries again at the next poll. Then it re-reads the entry and, only if it still holds that project, clears it and shows a panel in the bottom-right corner: "Your first trace arrived in **`<project name>`**", "Open it" (the project's traces page with that trace open, on a fresh window) and a close button. The panel stays until "Open it" or close is clicked.
- **The event.** `first_run.first_trace_seen` (web, no properties) is sent by whoever clears the entry for an arrival (the traces page or the notice), with `project` set to the project's id and no `org`. An event tracked before analytics has started is queued until it starts, and dropped once analytics is known to be off.
- **Across tabs:** a tab re-reads the entry right before acting and acts only if it is still set; the others see the change (`storage` event) and stop.
- The catalog has 43 events (9 web); the server already resolves an event whose `project` is a project id with no `org`, which a new server test shows.

Out of scope:
- Any server change other than the catalog's new event (and its test).
- The setup screen's "First trace received" line: unchanged, except that the screen sets and clears the waiting project.
- The telemetry docs page (`self-hosting/security-and-telemetry.mdx`): it lists no events since the docs reset (`cb25d7b`), as M3b found, so it does not change; P6 removes its mention from `first-trace.md`'s M4 section.
- Docs screenshots (none shows the empty traces page or the notice).
- A notice for users who never saw the first screen, on another browser or device (non-goals of `first-trace.md`).

## Decisions this plan relies on

| ID | Summary |
|---|---|
| D-FR-5 | `first_run.shown` once per visit when the first screen shows because the probe found no trace; unchanged. |
| D-FR-7 | The traces page polls the probe (5 s) while its first screen shows; no loading state between polls; the arrival (renewed window, "Your first trace arrived" / "Traces arrived", "Open it", row highlight); the waiting project's own list page watches it (at once, then 30 s). |
| D-FR-8 | The waiting project: browser-local, per user, project id and time; set by a young project's first screen and by the setup screen; cleared by its arrival, sign-out, 403/404, after 14 days; the app-wide 30 s poll and its 401 rule; the notice; tabs re-read before acting. |
| D-FR-9 | `first_run.first_trace_seen`, no properties, sent once per waiting project by the tab that clears it, with the project's id alone; queued until analytics starts. Spec 09's rule gains "or the project's id alone". |
| D-TL-14, D-TL-15 | Web events go through `lib/analytics.ts`'s `track`; the catalog is typed, append-only and golden-checked. |

Choices made here from the code (no product question left):
- **"The visit's first probe answer" after a failed first probe.** D-FR-7 says that when the first screen shows because the visit's first probe failed, the page polls the probe and, "once the probe answers, behaves as in the normal case". This plan reads it as: the first answer that does arrive is the visit's first answer. Empty: the normal first screen (the waiting project is set, `first_run.shown` is sent as today, and a later trace is the arrival). With a trace: the list as today, with no arrival (unless the project is the waiting project, whose watch shows it).
- **After a failed first probe, a found trace** leaves the list on the window of the page's opening, which may show "No traces in this time range." until refresh, as today; the refresh button renews it. Accepted: this reading of D-FR-7 gives no arrival there.
- **The visit.** As `naming` (M3b), the visit state is kept in `TracesPage` by project id (`data.id`): another project is another visit, and a slug change is not. A remount (leaving the page and coming back) is a new visit.
- **"Answered on this visit"** is read from TanStack Query's state: an answer counts when the probe is enabled for the first screen, `isSuccess` is true and `isFetching` is false. A probe with a cached answer starts fetching on the render that enables it (its `staleTime` is 0), so the cached answer never counts.
- **Pausing while hidden.** Both probes use TanStack Query's `refetchInterval` (which pauses while the document is hidden, `refetchIntervalInBackground` being false) and `refetchOnWindowFocus: true` on that query only (the app's default is false), which refetches a stale query when the document becomes visible. The 5 s first-screen poll pauses while hidden too; the note does not ask for it to run hidden, and the list's poll it replaces paused as well.
- **The arrival's moment.** The arrival is applied in a `useLayoutEffect`, so the frame between "the probe found a trace" and "the window is renewed" is never painted with "No traces in this time range.".
- **The app's poll skips the open traces page** through a small in-memory registry: `TracesPage` registers its project id while mounted; the notice reads it to decide whether to poll, at the start of each poll (so the first poll, whose options were computed before the page's registration effect ran, sends no request), and right before acting, to drop an answer that the page now owns.
- **Leaving the first screen.** When the waiting project's page leaves its first screen (a filter, search, custom range or toggle), the probe's options stay enabled with the same key, so the page refetches it explicitly at that moment ("at once", D-FR-7).
- **Sign-out** clears the entry in `useSignOut` (the user menu and the home page) and in the invitation page's own sign-out.
- **The notice's corner.** Bottom right, above the assistant window when both are there (the notice is small and closable; the assistant window can be moved).
- **A slug saved from the first screen** gives the list and the probe new keys (they carry the slug), so the page shows its loading state once while both load, as it does today. Accepted: it is a new address, not a poll.
- **The 14 days** are checked when the entry is read (on a write, another tab's change, or a mount); a tab left open across the 14-day mark keeps the entry until then. Accepted.
- **Set once per visit.** The traces page sets the waiting project at most once per visit (`ArrivalVisit.waitingSet`), so a failed poll followed by an empty answer never takes the entry back from a project another tab set meanwhile.
- **The arrival's highlight** keeps the row's `live-row` class for the visit; the animation may replay when the virtualized row remounts. Accepted.
- **The notice's requests** use a second openapi-fetch client without the 401 middleware (`quietApi`), so a 401 never sends the user to sign-in; it is the same client otherwise.
- **The notice's state** (the shown notice) lives in the root layout's component and carries the user id it was shown for; it shows only for that user.
- **"On a fresh time window".** "Open it" forgets the project's remembered traces windows (`forgetListAnchors`) before it navigates. If that project's traces page is already open in this tab (the panel was left up), the mounted page keeps its window; accepted.
- **The early-event queue** holds only events tracked with a project override (the waiting project's event), at most 50; other events tracked before analytics starts are dropped as today. `installAnalytics` marks analytics off when the config says so or cannot be read; tests reset the module after each test.
- **The arrival panel and the notice** use `role="status"`; the notice is a `section` labelled "First trace arrived" with `role="status"` on its text only (it holds buttons).

## Versions

No new dependency.

## Phases and dependency graph

```
P1 catalog event (Rust + golden + OpenAPI text) ─────────────────────────────────────────┐
P2 waiting-project store, setup screens, sign-out ─▶ P3 traces page: probe poll + arrival ─▶ P4 traces page: waiting project + event ─▶ P5 notice
P6 docs, specs, decisions, changelog, roadmap  (parallel with P1–P5)
```

| Phase | Files |
|---|---|
| P1 | `crates/server/src/analytics/catalog.rs`, `crates/server/src/routes/analytics.rs`, `crates/server/src/api/analytics.rs`, `fixtures/analytics/catalog.json`, `crates/server/src/api/openapi.rs`, `crates/server/openapi.json` (generated), `web/src/api/schema.gen.ts` (generated) |
| P2 | `web/src/lib/waiting-project.ts` (new), `web/src/lib/waiting-project.test.ts` (new), `web/src/components/onboarding/first-trace.tsx`, `web/src/routes/setup/index.tsx`, `web/src/routes/setup/index.test.tsx`, `web/src/routes/setup/workspace.tsx`, `web/src/routes/setup/workspace.test.tsx`, `web/src/components/auth/use-sign-out.ts`, `web/src/components/user-menu.test.tsx`, `web/src/routes/invite/$token.tsx`, `web/src/routes/invite/$token.test.tsx` |
| P3 | `web/src/components/onboarding/state.ts`, `web/src/routes/$org/$project/traces/index.tsx`, `web/src/routes/$org/$project/traces/index.test.tsx` |
| P4 | `web/src/lib/waiting-project.ts`, `web/src/lib/waiting-project.test.ts`, `web/src/components/onboarding/poll.ts`, `web/src/components/onboarding/state.ts`, `web/src/lib/analytics.ts`, `web/src/lib/analytics.test.ts`, `web/src/lib/analytics-install.ts`, `web/src/lib/analytics-install.test.tsx`, `web/src/test/setup.ts`, `web/src/routes/$org/$project/traces/index.tsx`, `web/src/routes/$org/$project/traces/index.test.tsx` |
| P5 | `web/src/components/onboarding/first-trace-notice.tsx` (new), `web/src/components/onboarding/first-trace-notice.test.tsx` (new), `web/src/routes/__root.tsx`, `web/src/api/client.ts`, `web/src/lib/list-anchor.ts`, `web/src/lib/list-anchor.test.ts`, `web/src/lib/waiting-project.ts`, `web/src/lib/waiting-project.test.ts`, `web/src/routes/$org/$project/traces/index.tsx` |
| P6 | `docs/mvp-decisions.md`, `docs/spec/09-api.md`, `docs/spec/11-ui.md`, `docs/spec/12-operations.md`, `docs/plans/first-run/first-trace.md`, `docs/roadmap.md`, `CHANGELOG.md`, `website/src/content/docs/docs/get-started/ui.mdx` |

P1, P2, P3 and P6 run in parallel (disjoint files). P4 needs P2 (the store) and P3 (the same page). P5 needs P4 (the store's hook, `track`'s override, the page). P1 and P4 meet only in `just check` (the web catalog test reads the golden file P1 changes).

Setup, once per worktree before the first web phase: `export PATH="$HOME/.local/share/nvm/v26.13.0/bin:$PATH"`, then `pnpm install --frozen-lockfile` at the repo root.

Machine load rule for every web phase: run only the touched tests while iterating (`pnpm --dir web exec vitest run <paths> --maxWorkers=8`), plus `pnpm --dir web run typecheck` (it generates the git-ignored `routeTree.gen.ts`, then runs `tsc -b`) and Biome on the touched files (`pnpm exec biome check --write <paths>` from the repo root, which also formats them; then `pnpm exec biome check <paths>` must be clean). No phase runs cargo: Rust compiles and tests once, in the final `just check`. The full `just check` runs once at the end of the plan, not in the phases.

---

## P1 — `first_run.first_trace_seen` in the catalog

**Goal:** the server accepts `first_run.first_trace_seen` and resolves it by a project id alone; the golden dump and the OpenAPI text list it (D-FR-9).

**Edit:** `crates/server/src/analytics/catalog.rs`, `crates/server/src/routes/analytics.rs`, `crates/server/src/api/analytics.rs`, `fixtures/analytics/catalog.json`, `crates/server/src/api/openapi.rs`, `crates/server/openapi.json`, `web/src/api/schema.gen.ts`.

### Contracts

New `Event` variant, in alphabetical place (after `ExperimentCreated`, before `FirstRunPathChosen`):

```rust
    /// The waiting project's first trace is shown to the user (D-FR-9).
    FirstRunFirstTraceSeen,
```

| Variant | Name | Source | Properties |
|---|---|---|---|
| `FirstRunFirstTraceSeen` | `first_run.first_trace_seen` | Web | none |

### Steps

1. `catalog.rs` `CATALOG`: insert `spec("first_run.first_trace_seen", Source::Web, &[]),` between `experiment.created` and `first_run.path_chosen`.
2. `Event`: add the variant above.
3. `Event::name`: add `Self::FirstRunFirstTraceSeen => "first_run.first_trace_seen",` before the `FirstRunPathChosen` arm.
4. `Event::source`: add `| Self::FirstRunFirstTraceSeen` to the web arm, before `| Self::FirstRunPathChosen { .. }`.
5. `Event::properties`: add `| Self::FirstRunFirstTraceSeen` to the arm that lists the events with no properties (the one that holds `Self::FirstRunShown`), before `| Self::FirstRunShown`.
6. `parse_web`: add `"first_run.first_trace_seen" => Some(Event::FirstRunFirstTraceSeen),` before the `"first_run.shown"` arm.
7. Tests in `catalog.rs`: in `every_event`, add `Event::FirstRunFirstTraceSeen,` before `Event::FirstRunPathChosen { .. }` and change its doc comment to "One sample of each of the 43 variants."; change both `42` assertions (`catalog_names_are_sorted_unique_and_dotted`, `every_variant_is_in_the_catalog`) to `43`; in `parse_web_accepts_each_web_event`, add the case `("first_run.first_trace_seen", json!({}), Event::FirstRunFirstTraceSeen),` after the `first_run.shown` case. If any other test of the file counts events or web events (search for `42`, `8` and `web`), update it to 43 and 9 and report it.
8. `fixtures/analytics/catalog.json`: insert `    {"name": "first_run.first_trace_seen", "source": "web", "properties": []},` before the `first_run.path_chosen` line.
9. `openapi.rs` (`analytics_paths`, near line 1523): in the description string, replace `` `first_run.shown`, `first_run.path_chosen`). `` with `` `first_run.shown`, `first_run.path_chosen`, `first_run.first_trace_seen`). An event's `project` is the page's project, or a project id alone. ``. Make the identical change to the same description in `crates/server/openapi.json` (one string) and `web/src/api/schema.gen.ts` (one `@description` line). Likewise, the doc comment of `AnalyticsEventInput.project` in `crates/server/src/api/analytics.rs:25`, "The page's project, as in the URL (slug or id). Resolved by the server, never stored.", becomes "The page's project, as in the URL (slug or id), or a project's id alone (D-FR-9). Resolved by the server, never stored."; change the same sentence in `openapi.json` (near line 30050) and `schema.gen.ts` (near line 4763). These two files are generated by `just openapi`; the final `just check` verifies they match.
10. `crates/server/src/routes/analytics.rs` tests: add, after `an_org_only_event_resolves_the_org`:

```rust
    #[tokio::test]
    async fn a_project_id_alone_resolves_the_project() {
        let receiver = Receiver::start(200).await;
        let app = posthog_app(&receiver).await;
        let seeded = app.seed().await;
        let body = json!({ "events": [{
            "name": "first_run.first_trace_seen",
            "project": seeded.project.id.to_string(),
        }] });
        assert_eq!(
            post(&app, &seeded.cookie, &body).await,
            StatusCode::NO_CONTENT
        );
        let bodies = receiver.wait_for(1, Duration::from_secs(2)).await;
        let events = batch_events(&bodies);
        let event = events
            .iter()
            .find(|event| event["event"] == "first_run.first_trace_seen")
            .expect("the event reaches PostHog");
        assert_eq!(
            event["properties"]["project_id"],
            seeded.project.id.to_string()
        );
        assert_eq!(
            event["properties"]["$groups"]["org"],
            seeded.org_id.to_string()
        );
    }
```

### Tests

- `catalog_names_are_sorted_unique_and_dotted`, `every_variant_is_in_the_catalog` (43), `the_catalog_matches_the_golden_file`, `properties_match_the_spec`, `parse_web_accepts_each_web_event` (the new case).
- `routes::analytics::tests::a_project_id_alone_resolves_the_project` (new).

**Done when:** the diff is limited to the Edit list; no cargo run (the final `just check` compiles and tests it).

**Commit:** `Add first_run.first_trace_seen to the analytics catalog`

---

## P2 — The waiting project's store, the setup screens and sign-out

**Goal:** the browser keeps the waiting project per user; the setup's "Send your first trace" sets it and its "First trace received" clears it; sign-out clears it (D-FR-8).

**Edit:** `web/src/lib/waiting-project.ts` (new), `web/src/lib/waiting-project.test.ts` (new), `web/src/components/onboarding/first-trace.tsx`, `web/src/routes/setup/index.tsx`, `web/src/routes/setup/index.test.tsx`, `web/src/routes/setup/workspace.tsx`, `web/src/routes/setup/workspace.test.tsx`, `web/src/components/auth/use-sign-out.ts`, `web/src/components/user-menu.test.tsx`, `web/src/routes/invite/$token.tsx`, `web/src/routes/invite/$token.test.tsx`.

### Contracts

`web/src/lib/waiting-project.ts`:

```ts
import { STORAGE_PREFIX } from "@/product";

/**
 * How long the waiting project is kept, and the age under which a project's first screen sets it
 * (D-FR-7, D-FR-8): 14 days.
 */
export const WAITING_MAX_AGE_MS = 14 * 24 * 60 * 60 * 1000;

/** The project a user waits on for a first trace (D-FR-8): its id (slugs can change) and when it was set (epoch ms). */
export type WaitingProject = { projectId: string; setAt: number };

/** The `localStorage` key of a user's waiting project. */
export function waitingProjectKey(userId: string): string {
  return `${STORAGE_PREFIX}first_run.waiting.${userId}`;
}

/** The user's waiting project, or undefined when none is stored, it is invalid, or it was set 14 days ago or more. */
export function readWaitingProject(userId: string, now: number = Date.now()): WaitingProject | undefined;

/** Makes `projectId` the user's waiting project, unless it already is (its time is then kept). */
export function setWaitingProject(userId: string, projectId: string, now: number = Date.now()): void;

/**
 * Re-reads the entry and, only when it still holds `projectId`, removes it and returns true: the
 * caller then shows the arrival and sends the event. Otherwise returns false and changes nothing.
 */
export function claimWaitingProject(userId: string, projectId: string, now: number = Date.now()): boolean;

/** Removes the user's waiting project (sign-out). */
export function clearWaitingProject(userId: string): void;
```

Stored value (JSON): `{"project_id": "<uuid>", "set_at": <epoch ms>}`.

### Steps

1. `waiting-project.ts`. Follow `lib/last-project.ts`: every `localStorage` call is in a `try`/`catch` that ignores the failure (storage blocked or full: reads give undefined, writes do nothing).
   - a private `function parseWaitingProject(raw: string | null, now: number): WaitingProject | undefined` holds the parsing below, and `readWaitingProject` is `parseWaitingProject(<getItem(waitingProjectKey(userId)) in a try, null on failure>, now)`. Parsing: `null` → undefined. `JSON.parse` in a `try`; the value must be an object with `project_id` a non-empty string and `set_at` a finite number, else undefined. When `now - set_at >= WAITING_MAX_AGE_MS`, undefined (the stored item is left as is; the next `set` replaces it). Otherwise `{ projectId: project_id, setAt: set_at }`.
   - `setWaitingProject`: when `readWaitingProject(userId, now)?.projectId === projectId`, return. Otherwise `setItem(key, JSON.stringify({ project_id: projectId, set_at: now }))`.
   - `claimWaitingProject`: when `readWaitingProject(userId, now)?.projectId !== projectId`, return false. Otherwise `removeItem(key)` and return true (also true when `removeItem` throws: the caller acts once in this tab).
   - `clearWaitingProject`: `removeItem(key)`.
2. `first-trace.tsx` (`FirstTraceScreen`): add two props, `projectId: string` (the created project's id) and `userId: string | undefined` (the signed-in user's id; undefined only if `me` is missing). Add:
   - an effect with deps `[userId, projectId]`: when `userId !== undefined`, `setWaitingProject(userId, projectId)`;
   - an effect with deps `[received, userId, projectId]`: when `received && userId !== undefined`, `claimWaitingProject(userId, projectId)` (its result is ignored: the setup screen sends no event, D-FR-5). Place both effects after the `received` computation; the polling query is unchanged.
3. `routes/setup/index.tsx`: extend `Created` with `projectId: string; userId: string`; in `onSuccess` set `projectId: response.project.id` and `userId: response.user.id`; pass `projectId={created.projectId}` and `userId={created.userId}` to `FirstTraceScreen`.
4. `routes/setup/workspace.tsx`: extend the `created` state type with `projectId: string; userId: string | undefined`; in `onSubmit`, in the `setCreated({...})` call, add `projectId: currentOrg.project.id` and `userId: queryClient.getQueryData<Schema<"Me">>(meQuery.queryKey)?.user.id` (the page needs a session, so `me` is cached; `meQuery` and `Schema` are already imported; openapi-react-query's keys carry no data type, so the type argument is required, as in `org-switcher.test.tsx:153`); pass both to `FirstTraceScreen`.
5. `use-sign-out.ts`: import `meQuery` from `@/api/queries`, `type Schema` from `@/api/types` and `clearWaitingProject`. In `signOut`, before `setSigningOut(true)`, read `const userId = queryClient.getQueryData<Schema<"Me">>(meQuery.queryKey)?.user.id;` and, when defined, `clearWaitingProject(userId)`.
6. `routes/invite/$token.tsx`: the sign-out of the "signed in as someone else" panel (the component around line 245, whose button calls `logout.mutate(` near line 267) clears the entry too, only once the logout succeeded (a failed logout keeps the user signed in): read `const userId = queryClient.getQueryData<Schema<"Me">>(meQuery.queryKey)?.user.id;` right before `logout.mutate(`, and in the mutate call's success callback (the one that leads to `onSignedOut()`), before anything removes queries, `if (userId !== undefined) { clearWaitingProject(userId); }`. Read the call's callbacks at lines 267–275 and put it in the one that runs on success; `queryClient` is already in that component; add the imports that are missing.

### Tests

`web/src/lib/waiting-project.test.ts` (new; `localStorage` is cleared after each test by `test/setup.ts`):
- "reads back the project it set" (`setAt` is the `now` passed).
- "keeps the time when the same project is set again" (set at 1000, set again at 5000 → `setAt` 1000).
- "replaces the entry with another project".
- "keeps one entry per user" (user A's entry is not user B's).
- "reads nothing 14 days after it was set" (`now = setAt + WAITING_MAX_AGE_MS` → undefined; `now = setAt + WAITING_MAX_AGE_MS - 1` → the entry).
- "reads nothing from an invalid value" (`"x"`, `"{}"`, `{"project_id":"","set_at":1}`, `{"project_id":"p","set_at":"1"}`).
- "claims the entry once" (true and removed; a second claim false).
- "does not claim another project's entry" (false, entry kept).
- "clears the entry".
- "survives blocked storage" (`vi.spyOn(Storage.prototype, "getItem")`, `setItem`, `removeItem` throwing: read undefined, set and clear do not throw, claim false); restore the spies.

`routes/setup/index.test.tsx`:
- "remembers the new project as the waiting project": after the setup submit (as in "creates the admin, the org and the project, then shows the key", with the traces handler answering `[]` so no trace is received), `readWaitingProject(setupResponse.user.id)?.projectId` equals `setupResponse.project.id` (import `fixtures/api/static/setup-response.json` as that test does).
- "clears the waiting project when the first trace is received": a traces handler that answers one trace; after "First trace received" shows, `readWaitingProject(setupResponse.user.id)` is undefined.

`routes/setup/workspace.test.tsx`:
- "remembers the org's first project as the waiting project": with `server.use(http.get("/api/v1/projects/:project/traces", () => HttpResponse.json({ data: [], next_cursor: null })))` (the default mocks answer with traces, which would show "First trace received" and clear the entry), after the flow of "creates the org with its project and a secret key, then shows the key", `readWaitingProject(meFixture.user.id)?.projectId` equals `projectFixture.id` (`created.project` is `projectFixture` in that file).

`components/user-menu.test.tsx`:
- "signing out forgets the waiting project": `const OTHER_ID = "01900000-0000-7000-8000-0000000000aa";` (no project of the mocks), a traces handler answering `[]` for `params.project === OTHER_ID` and falling through otherwise (`return undefined`), `setWaitingProject(ADA_ID, OTHER_ID)` before `renderApp("/acme")`; right before clicking "Sign out", `readWaitingProject(ADA_ID)?.projectId` is `OTHER_ID`; sign out as "signs out and opens the login page" does; then `readWaitingProject(ADA_ID)` is undefined.

`routes/invite/$token.test.tsx`:
- "signing out from an invitation forgets the waiting project": as "asks a different signed-in user to sign out", with `setWaitingProject(ADA_ID, OTHER_ID)` before rendering (same `OTHER_ID` and `[]` traces handler); after the sign-out click, `await waitFor(() => expect(readWaitingProject(ADA_ID)).toBeUndefined())`.

**Done when:** `pnpm --dir web exec vitest run src/lib/waiting-project.test.ts src/routes/setup/index.test.tsx src/routes/setup/workspace.test.tsx src/components/user-menu.test.tsx 'src/routes/invite/$token.test.tsx' --maxWorkers=8`, the typecheck and Biome on the touched files pass.

**Commit:** `Remember the waiting project in the browser`

---

## P3 — The traces page polls the probe and shows the arrival

**Goal:** while the first screen shows, the traces page polls the probe (not the list) with no loading state between polls; a trace found after an empty first answer is the arrival (D-FR-7, without the waiting project, which P4 adds).

**Edit:** `web/src/components/onboarding/state.ts`, `web/src/routes/$org/$project/traces/index.tsx`, `web/src/routes/$org/$project/traces/index.test.tsx`.

### Contracts

`state.ts` additions (a local 14-day constant, so that P3 does not wait for P2's `WAITING_MAX_AGE_MS`; P4 replaces it):

```ts
/** A project younger than this is new (D-FR-7, D-FR-8): 14 days. */
const NEW_PROJECT_MS = 14 * 24 * 60 * 60 * 1000;

/** Whether a project created at `createdAt` (RFC 3339) is less than 14 days old at `now`; false for an unreadable date. */
export function isNewProject(createdAt: string, now: number): boolean {
  const created = Date.parse(createdAt);
  return Number.isFinite(created) && now - created < NEW_PROJECT_MS;
}

/** The arrival's heading on the traces page (D-FR-7). */
export const FIRST_TRACE_ARRIVED = "Your first trace arrived";
/** The arrival's heading for a project neither waited on nor new. */
export const TRACES_ARRIVED = "Traces arrived";
```

`index.tsx`, a module-level type and helper next to `TABLE_ID`:

```ts
/** One visit of a project's traces page (D-FR-7), kept by project id like `naming`. */
type ArrivalVisit = {
  id: string;
  /** The visit's first probe answer: unknown until one arrives (a failed probe is no answer). */
  baseline: "unknown" | "empty" | "found";
  /** The first screen has shown on this visit, so a later poll keeps it up without a loading state. */
  shown: boolean;
  /** The trace whose arrival shows above the list for the rest of the visit. */
  arrival: { traceId: string; heading: string } | undefined;
};

function newVisit(id: string): ArrivalVisit {
  return { id, baseline: "unknown", shown: false, arrival: undefined };
}
```

### Steps

1. `state.ts`: add the contracts above.
2. `index.tsx`, the visit state, right after the `naming` block (after line 136):

```ts
  const [visitState, setVisit] = useState<ArrivalVisit>(() => newVisit(data.id));
  let visit = visitState;
  if (visitState.id !== data.id) {
    visit = newVisit(data.id);
    setVisit(visit);
  }
```

3. The list stops polling: delete the list query's `refetchInterval` option (lines 248–260) and nothing else of that query. `onboardingPollMs` and `onboardingShown` stay imported (used below and by `onboarding`).
4. The probe query (lines 416–421) becomes:

```ts
  // The probe runs alongside the list, not after it answers empty, so onboarding costs no
  // extra round trip. Once the list has rows the probe is not needed. While the first screen
  // shows, the probe (not the list, whose window ends when the page opened) polls for the first
  // trace, also after an error (D-FR-7).
  const firstScreenProbe = !hold && needsOnboarding && rows.length === 0;
  const projectProbe = useQuery({
    ...probe,
    enabled: firstScreenProbe,
    refetchOnWindowFocus: true,
    refetchInterval: (query) =>
      firstScreenProbe && (query.state.data?.data.length ?? 0) === 0 ? onboardingPollMs() : false,
  });
```

5. `probing` (lines 424–427) gains `&& !visit.shown` on its refetch part:

```ts
  // A cached empty answer is not trusted while it refetches at the start of a visit: a trace may
  // have arrived since. Once the first screen has shown on this visit, a poll keeps it up.
  const probing =
    listEmpty &&
    needsOnboarding &&
    (projectProbe.isPending || (projectProbe.isFetching && probeRows === 0 && !visit.shown));
```

6. After the `first_run.shown` effects (after line 444), add three effects, in this order:

```ts
  // The visit's first probe answer (D-FR-7). A cached answer never counts: the probe fetches on
  // the render that enables it (staleTime 0).
  const probeAnswered = firstScreenProbe && projectProbe.isSuccess && !projectProbe.isFetching;
  useEffect(() => {
    if (!probeAnswered || probeRows === undefined) {
      return;
    }
    setVisit((previous) =>
      previous.id === data.id && previous.baseline === "unknown"
        ? { ...previous, baseline: probeRows === 0 ? "empty" : "found" }
        : previous,
    );
  }, [probeAnswered, probeRows, data.id]);
  useEffect(() => {
    if (onboarding) {
      setVisit((previous) =>
        previous.id === data.id && !previous.shown ? { ...previous, shown: true } : previous,
      );
    }
  }, [onboarding, data.id]);
  // The arrival (D-FR-7): a trace after an empty first answer. A layout effect, so the frame
  // between the probe's answer and the renewed window is never painted.
  const probeTrace = projectProbe.data?.data[0];
  const armed = visit.baseline === "empty";
  useLayoutEffect(() => {
    if (visit.arrival !== undefined || !armed || probeTrace === undefined || projectProbe.isFetching) {
      return;
    }
    if (range.kind === "preset") {
      listAnchor.renew();
    }
    const heading = isNewProject(data.created_at, Date.now()) ? FIRST_TRACE_ARRIVED : TRACES_ARRIVED;
    setVisit((previous) =>
      previous.id === data.id && previous.arrival === undefined
        ? { ...previous, arrival: { traceId: probeTrace.trace_id, heading } }
        : previous,
    );
  }, [visit.arrival, armed, probeTrace, projectProbe.isFetching, range.kind, listAnchor.renew, data.id, data.created_at]);
```

   `range` is the existing `rangeFromSearch(search)` value; `listAnchor.renew` is stable (`useCallback` with no deps). Import `isNewProject`, `FIRST_TRACE_ARRIVED` and `TRACES_ARRIVED` from `@/components/onboarding/state`. If Biome's `useExhaustiveDependencies` asks for a different list, follow it as long as the effect's body stays as written, and report it.
7. `highlighted` (lines 508–514) also holds the arrived trace:

```ts
  const arrivedId = visit.arrival?.traceId;
  const highlighted = useMemo(() => {
    if (restoredHighlight.size === 0 && arrivedId === undefined) {
      return live.highlighted;
    }
    const ids = new Set([...live.highlighted, ...restoredHighlight]);
    if (arrivedId !== undefined) {
      ids.add(arrivedId);
    }
    return ids;
  }, [live.highlighted, restoredHighlight, arrivedId]);
```

8. The arrival panel: make it the first child of `<div className="flex min-w-0 flex-1 flex-col">` (the column that holds the filter error, the skeleton, the first screen and the table):

```tsx
                    {visit.arrival && !tableOnly ? (
                      <div
                        role="status"
                        className="flex shrink-0 items-center gap-3 border-b border-border bg-surface px-3 py-2"
                      >
                        <CircleCheck aria-hidden="true" className="size-4 text-muted-foreground" />
                        <p className="text-body font-medium">{visit.arrival.heading}</p>
                        <Button
                          type="button"
                          size="sm"
                          variant="outline"
                          onClick={() => {
                            if (visit.arrival) {
                              openTrace(visit.arrival.traceId);
                            }
                          }}
                        >
                          Open it
                        </Button>
                      </div>
                    ) : null}
```

   Add `CircleCheck` to the `lucide-react` import.

### Tests

In `index.test.tsx`. A helper at the top of the new tests' block (after the existing first-screen tests), used by several cases:

```ts
/** A trace list handler that honours the window, as the server does: `[from, to)` on `start_time`. */
function inWindow(url: URL, trace: Schema<"TraceSummary">): boolean {
  const from = url.searchParams.get("from");
  const to = url.searchParams.get("to");
  const start = Date.parse(trace.start_time);
  return (from === null || start >= Date.parse(from)) && (to === null || start < Date.parse(to));
}

/** The project read with `created_at` now, so the project is new. */
function newProject() {
  return http.get("/api/v1/projects/:project", () =>
    HttpResponse.json({ ...projectFixture, created_at: new Date().toISOString() }),
  );
}
```

(A probe request is one without `from`; `createDataset({ seed: 1, now: Date.now(), traces: 1 }).traces[0]` gives a trace, as "replaces onboarding with the table when a trace arrives" does.) Each test that calls `setOnboardingPollMs(20)` restores it in `finally`, as the existing ones do.

Change these existing tests, whose refetch of the probe after the first screen showed used to show a loading state; each now checks the first screen stays up while the held refetch runs, then that it is still there after `release()`:
- "tracks the first screen once per visit" (line 734): after the invalidation, wait until the held probe request started (count probe requests as "hides onboarding while a cached empty probe refetches" does), then `expect(screen.queryByRole("status", { name: "Loading traces" })).toBeNull()` and the "Connect your app" heading is present; after `release()`, still one `first_run.shown`.
- "keeps a created key while the probe refetches" (line 855): the same, and the key field keeps its value throughout.
- "hides onboarding while a cached empty probe refetches" (line 1009): rename to "hides a cached empty probe at the start of a new visit". The default mocks give every project the same id, so override the project read as "tracks the first screen again on a later visit" does (lines 775–778: `{ ...projectFixture, id: String(params.project) }`), and make the traces handler answer `[]` for support-bot only and fall through otherwise (lines 779–782), holding support-bot's probe (a request without `from`) once `holding` is set. First screen on support-bot; navigate to `code-agent` (its traces show); set `holding = true`; navigate back to support-bot: "Loading traces" shows and the first screen does not; after `release()`, the first screen shows. Add a new test "keeps the first screen up while the probe polls" with the old test's flow (invalidate on the same visit, held): no "Loading traces", the "OTel env vars" tab stays.
- "keeps the name form while the probe refetches" (line 2421) and "keeps the slug fixed message for the visit" (line 2463): no loading state while held; the form (or the message) is present before and after `release()`.

New tests:
- "polls the probe, not the list, while the first screen shows": `setOnboardingPollMs(20)`; count probe and list requests (`request:start` as "shows the empty range, not onboarding, when the project has traces outside it"); after the first screen shows, wait 150 ms: at least 3 more probe requests, no more list requests.
- "keeps polling the probe after a failed poll": the probe answers `[]`, then a 500 once, then `[]`: after the 500, probes continue (the count still grows) and the first screen stays.
- "shows the arrival of a trace that started after the page opened": `newProject()`; `setOnboardingPollMs(20)`; the list handler answers `[trace]` only when `ready && inWindow(url, trace)`, the probe answers `[trace]` when `ready`; after the first screen shows, set `trace.start_time` to `new Date(Date.now() - 1).toISOString()` (after the page opened) and `ready = true`. Then "Your first trace arrived" shows, the grid holds the trace's name, and the trace's row (`within(grid).getByText(trace.name).closest('[role="row"]')`) has the class `live-row` (the class `data-table.tsx` sets for `highlightedRowIds`). Without the renewal, the honest list handler would never answer it.
- "opens the arrived trace": continue the arrival flow; click "Open it": `router.state.location.search.trace` is the trace id.
- "says Traces arrived for an older project": as the arrival test without `newProject()` (the fixture project is from 2026-01-01): "Traces arrived" shows, "Your first trace arrived" does not.
- "shows the arrival of a trace outside any renewed window": `newProject()`; `setOnboardingPollMs(20)`; the trace's `start_time` is 30 days ago; the probe answers it when `ready`, the honest list never does: "Your first trace arrived" shows with "No traces in this time range."; "Open it" opens the trace.
- "shows no arrival when the visit's first answer had a trace": the probe answers `[trace]` at once and the list `[]` (as "shows the empty range…"): no arrival heading.
- "shows no arrival when the first probe failed and the next found a trace": `setOnboardingPollMs(20)`; the probe answers 500 first, then `[trace]`; the list `[]`. The first screen shows, then "No traces in this time range."; neither arrival heading ever shows (check after 150 ms).
- "treats the first answer after a failed probe as the visit's first": `newProject()`; `setOnboardingPollMs(20)`; the probe answers 500, then `[]`, then `[trace]` (with `ready`): "Your first trace arrived" shows.

**Done when:** `pnpm --dir web exec vitest run 'src/routes/$org/$project/traces/index.test.tsx' --maxWorkers=8`, the typecheck and Biome on the touched files pass.

**Commit:** `Show the first trace's arrival on the traces page`

---

## P4 — The waiting project on the traces page, and the event

**Goal:** a young project's first screen sets the waiting project; the waiting project's own list page watches it (at once, then every 30 s); its arrival clears the entry and sends `first_run.first_trace_seen` with the project's id alone, queued until analytics starts (D-FR-7, D-FR-8, D-FR-9).

**Edit:** `web/src/lib/waiting-project.ts`, `web/src/lib/waiting-project.test.ts`, `web/src/components/onboarding/poll.ts`, `web/src/components/onboarding/state.ts`, `web/src/lib/analytics.ts`, `web/src/lib/analytics.test.ts`, `web/src/lib/analytics-install.ts`, `web/src/lib/analytics-install.test.tsx`, `web/src/test/setup.ts`, `web/src/routes/$org/$project/traces/index.tsx`, `web/src/routes/$org/$project/traces/index.test.tsx`.

### Contracts

`poll.ts` additions:

```ts
/** How often the waiting project's probe runs outside its first screen (D-FR-7, D-FR-8). */
export const WAITING_POLL_MS = 30_000;

let waitingMs = WAITING_POLL_MS;

export function waitingPollMs(): number {
  return waitingMs;
}

/** Tests pass a short interval. Read on each render. */
export function setWaitingPollMs(ms: number): void {
  waitingMs = ms;
}
```

`waiting-project.ts` additions:

```ts
/** The user's waiting project, kept current across this tab's writes and other tabs' (`storage`). */
export function useWaitingProject(userId: string | undefined): WaitingProject | undefined;
```

`analytics.ts` changes:

```ts
export type WebEvent =
  | ... // unchanged members
  | { name: "first_run.first_trace_seen" };

// WEB_EVENT_PROPERTIES gains, in sorted place (before "first_run.path_chosen"):
//   "first_run.first_trace_seen": [],

/** Overrides of the page's context for one event. */
export interface TrackOptions {
  /**
   * The project's id, sent alone as the event's `project`, with no `org` (D-FR-9): the waiting
   * project's event, sent from whatever page is open, the Demo org's included.
   */
  projectId?: string;
}

export function track(event: WebEvent, options?: TrackOptions): void;

/** Analytics is known to be off: the events kept from before the start are dropped, and so are later ones. */
export function analyticsOff(): void;

/** Tests only: stops tracking and forgets the early events, as at page load. */
export function resetAnalytics(): void;
```

### Steps

1. `poll.ts`: add the contracts. Update the comment of `ONBOARDING_POLL_MS` to "How often the project's probe refetches while the first screen shows (D-FR-7)." `state.ts`: delete P3's local `NEW_PROJECT_MS` and use `WAITING_MAX_AGE_MS` (imported from `@/lib/waiting-project`) in `isNewProject`, whose comment then says "A project younger than `WAITING_MAX_AGE_MS` is new".
2. `waiting-project.ts`:
   - add a module-level `const listeners = new Set<() => void>();` and `function notify(): void { for (const listener of listeners) listener(); }`; call `notify()` at the end of `setWaitingProject` (only when it wrote), of `claimWaitingProject` (only when it returns true) and of `clearWaitingProject`;
   - `useWaitingProject` with `useSyncExternalStore`: `subscribe(callback)` adds `callback` to `listeners` and a `window` `storage` listener that calls it when `event.key === null` or `event.key === waitingProjectKey(userId)` (only when `userId` is defined); it returns the cleanup that removes both. `getSnapshot` returns the raw stored string (`localStorage.getItem(waitingProjectKey(userId))` in a `try`, `null` on failure or when `userId` is undefined), so the snapshot is a stable primitive. The hook returns `useMemo(() => parseWaitingProject(raw, Date.now()), [raw])` (`raw` is `null` without a user). Wrap `subscribe` and `getSnapshot` in `useCallback` with `[userId]`.
3. `analytics.ts`:
   - add the `WebEvent` member, the `WEB_EVENT_PROPERTIES` entry and the `TrackOptions` interface above;
   - add module state: `let phase: "unknown" | "on" | "off" = "unknown";` and `let early: WireEvent[] = [];` with the doc comment "Project events tracked before analytics started: sent at start, dropped when analytics is off. At most `MAX_BATCH`.";
   - `track(event, options = {})`: build `context` as `options.projectId === undefined ? undefined : { project: options.projectId }`. When `active` is undefined: if `phase === "unknown"`, `context !== undefined` and `early.length < MAX_BATCH`, push the wire event (built from `context`) to `early`; then return. When active: build the wire event from `context ?? active.context()` exactly as today (`org` and `project` only when defined, `properties` only when the event has them), push it, and flush at `MAX_BATCH` as today. Move the wire-event building into a private `function toWire(event: WebEvent, context: AnalyticsContext): WireEvent` used by both paths;
   - `startAnalytics`: after `active = instance;`, set `phase = "on"` and move the early events into the new queue (`instance.queue.push(...early.splice(0));`). The returned `stop` sets `phase = "off"` after `stopActive()` (inside the existing `if (active === instance)`);
   - `analyticsOff()`: `phase = "off"; early = [];`;
   - `resetAnalytics()`: `stopActive(); phase = "unknown"; early = [];`;
   - update the `WireEvent` doc comment: "One event as sent: `org` and `project` are the page's route parameters, or `project` alone is a project's id (D-FR-9)."
4. `analytics-install.ts`: call `analyticsOff()` before each early `return () => {};` (the config read failed, or `analytics` is false).
5. `test/setup.ts`: import `resetAnalytics` and call it in `afterEach`, after `cleanup()` and `settleTeardownRequests()`.
6. `index.tsx`:
   - read the user and the entry near the top of `TracesPage`, after `useProject()`:

```ts
  // The signed-in user, from the cache the `/$org` loader filled; not refetched on mount. Not
  // `enabled: false`: a query whose only observers are disabled is skipped by `refetchQueries`.
  const userId = useQuery({ ...meQuery, refetchOnMount: false }).data?.user.id;
  const waiting = useWaitingProject(userId);
  const isWaiting = waiting?.projectId === data.id;
```

     (`meQuery` from `@/api/queries`, which the file already imports from.)
   - the probe: `enabled: firstScreenProbe || (!hold && isWaiting)`, and

```ts
    refetchInterval: (query) => {
      if (firstScreenProbe && (query.state.data?.data.length ?? 0) === 0) {
        return onboardingPollMs();
      }
      return !hold && isWaiting ? waitingPollMs() : false;
    },
```

     `probeAnswered` keeps `firstScreenProbe` (the waiting watch never sets the baseline).
   - probe at once when the waiting project's page leaves its first screen (D-FR-7): after the probe query,

```ts
  // The probe's key does not change when the first screen gives way (a filter, search, custom
  // range or toggle), so the waiting watch asks at once itself (D-FR-7).
  const wasFirstScreenProbe = useRef(firstScreenProbe);
  useEffect(() => {
    if (wasFirstScreenProbe.current && !firstScreenProbe && isWaiting && !hold) {
      void projectProbe.refetch();
    }
    wasFirstScreenProbe.current = firstScreenProbe;
  }, [firstScreenProbe, isWaiting, hold, projectProbe.refetch]);
```
   - set the waiting project, an effect after the baseline effect:

```ts
  // A young project's first screen makes it the waiting project (D-FR-8): only when the visit's
  // first answer was empty, outside the Demo org (`firstScreen`).
  // Once per visit: a failed poll then an empty answer must not take the entry back from a
  // project another tab set meanwhile.
  useEffect(() => {
    if (
      firstScreen &&
      !visit.waitingSet &&
      visit.baseline === "empty" &&
      userId !== undefined &&
      isNewProject(data.created_at, Date.now())
    ) {
      setWaitingProject(userId, data.id);
      setVisit((previous) =>
        previous.id === data.id ? { ...previous, waitingSet: true } : previous,
      );
    }
  }, [firstScreen, visit.waitingSet, visit.baseline, userId, data.id, data.created_at]);
```

     For this, `ArrivalVisit` gains `/** This visit has set the waiting project (at most once per visit). */ waitingSet: boolean;` and `newVisit` sets it to `false`.

   - the arrival effect: `const armed = visit.baseline === "empty" || isWaiting;`; the heading is `isWaiting || isNewProject(data.created_at, Date.now()) ? FIRST_TRACE_ARRIVED : TRACES_ARRIVED`; after the `setVisit(...)` call, add:

```ts
    // The tab that clears the entry sends the event (D-FR-8, D-FR-9).
    if (isWaiting && userId !== undefined && claimWaitingProject(userId, data.id)) {
      track({ name: "first_run.first_trace_seen" }, { projectId: data.id });
    }
```

     and add `isWaiting` and `userId` to its deps.

### Tests

`waiting-project.test.ts` (with `renderHook` from `@testing-library/react`):
- "useWaitingProject follows this tab's writes" (set, claim, clear each re-render the hook's value).
- "useWaitingProject follows other tabs" (write the item directly with `localStorage.setItem`, then `window.dispatchEvent(new StorageEvent("storage", { key: waitingProjectKey(ADA_ID) }))` inside `act`: the hook returns the entry).
- "useWaitingProject reads nothing without a user".

`analytics.test.ts`:
- "sends a project event with the project's id alone": `start` with a context returning `{ org: "acme", project: "support-bot" }`; `track({ name: "first_run.first_trace_seen" }, { projectId: "p1" })`; the sent event is `{ name: "first_run.first_trace_seen", project: "p1" }` (no `org`).
- "queues a project event tracked before start and sends it at the first flush" (`start` with `flushMs: 10`, then wait for `send`, or call `stop()`).
- "drops a plain event tracked before start" (the existing "track does nothing before start" stays as is).
- "drops the early project events once analytics is off" (`analyticsOff()`, then `start`: nothing sent).
- "keeps at most 50 early project events" (track 51, start, flush: 50 sent).
- "drops a project event after stop".

`analytics-install.test.tsx`:
- "turns analytics off when the server says so": with `analytics: false` in the config, after `installAnalytics`, a `track` with a `projectId`, then `const stop = startAnalytics({ send, flushMs: 10 })` and `stop()` (which flushes): `send` was never called. Follow the file's existing setup for the config.

`analytics-catalog.test.ts` passes once P1's golden file and this phase's `WEB_EVENT_PROPERTIES` meet (the final check).

`index.test.tsx` (`ADA_ID` from `@/test/fixtures`, `act` added to the `@testing-library/react` import, `readWaitingProject`, `setWaitingProject`, `waitingProjectKey` from `@/lib/waiting-project`, `setWaitingPollMs`, `WAITING_POLL_MS` from `@/components/onboarding/poll`; restore the poll intervals in `finally`):
- "remembers a new project as the waiting project when its first screen shows": `newProject()`, probe `[]`: after the first screen, `readWaitingProject(ADA_ID)?.projectId` is `projectFixture.id`.
- "does not remember an old project": the fixture project: nothing stored.
- "does not remember a project whose probe failed": `newProject()`, probe 500: nothing stored.
- "keeps the waiting time when the first screen shows again": `const setAt = Date.now() - 60_000; setWaitingProject(ADA_ID, projectFixture.id, setAt);` with `newProject()`, probe `[]`: after the first screen, `readWaitingProject(ADA_ID)?.setAt` is still `setAt`.
- "clears the waiting project and sends first_trace_seen on arrival": `newProject()`, capture events with `startAnalytics`; the arrival flow of P3; then `readWaitingProject(ADA_ID)` is undefined and exactly one sent event is `{ name: "first_run.first_trace_seen", project: projectFixture.id }` (no `org`).
- "says Your first trace arrived for the waiting project even when it is old": the fixture project (2026-01-01), the entry set to it; the arrival flow: "Your first trace arrived".
- "shows the arrival at once on the waiting project's list when a trace is there": entry set to `projectFixture.id`; the default mocks (the list and the probe have traces): "Your first trace arrived" shows without the first screen, the entry is cleared, the event is sent.
- "watches the waiting project under a filter": `setWaitingPollMs(20)`; entry set; open `/acme/support-bot/traces?filter=name%20%3D%20%27missing%27`; the list answers `[]`, the probe `[]` then `[trace]` (with `ready`): "Your first trace arrived" shows and `router.state.location.search.filter` is unchanged.
- "keeps a custom range when the waiting project's trace arrives": entry set; an absolute range in the URL as in "an absolute range sends no list and no check request" (`index.test.tsx:2218`: `?from=2026-01-01T09:00:00.000Z&to=2026-01-01T11:00:00.000Z`), with `setWaitingPollMs(20)` and a probe answering `[]` then `[trace]`; record URLs with `recordUrls()` and `isListRequest` as that test does; after "Your first trace arrived" shows, wait 100 ms: no list request started after the arrival, and `router.state.location.search.from`/`.to` are unchanged.
- "stops watching when another tab clears the entry": `setWaitingPollMs(20)`; entry set; probe `[]` with rows in the list (default list mocks, probe overridden to `[]`); after two probes, `localStorage.removeItem(waitingProjectKey(ADA_ID))` and dispatch the `storage` event in `act`; read the probe count 30 ms later (a poll in flight may still start), then check it is unchanged 150 ms after that.
- "sends no event when the entry changed before the arrival": `newProject()`; `OTHER_ID` (a module-level `const OTHER_ID = "01900000-0000-7000-8000-0000000000aa";` in `index.test.tsx`, a project id no mock owns) with **one** traces handler whose first branch is `if (params.project === OTHER_ID) return HttpResponse.json({ data: [], next_cursor: null });`, followed by the arrival flow's list and probe logic (so P5's notice, once it exists, finds nothing for `OTHER_ID`; two handlers would leave the answer to MSW's precedence); capture events; the arrival flow of P3, except that after the first screen shows and `readWaitingProject(ADA_ID)?.projectId` is `projectFixture.id`, run `act(() => setWaitingProject(ADA_ID, OTHER_ID))` (another tab's or a later first screen's replacement), then set `ready = true`: "Your first trace arrived" shows (new project), no `first_run.first_trace_seen` is sent, and the entry still holds `OTHER_ID`.
- "sets the waiting project once per visit": `newProject()`; `setOnboardingPollMs(20)`; one traces handler whose first branch answers `[]` for `OTHER_ID` (as in the case above; P5's notice will poll it); for support-bot, the list answers `[]` and the probe `[]`, then (after a flag) a 500 once, then `[]`; after the first screen shows and the entry holds `projectFixture.id`, `act(() => setWaitingProject(ADA_ID, OTHER_ID))`, then raise the flag; after the 500 and two more empty answers, the entry still holds `OTHER_ID`.
- "probes at once when the waiting project's page leaves its first screen": `newProject()`, the traces handler answers `[]` to the list and the probe, the default poll intervals (no `set…PollMs`); count probe requests; after the first screen shows (the entry is set), `router.navigate({ to: "/$org/$project/traces", params: { org: "acme", project: "support-bot" }, search: { search: "x" } })` (not typing: the search box debounces 300 ms); within 200 ms one more probe request starts.

**Done when:** `pnpm --dir web exec vitest run src/lib/waiting-project.test.ts src/lib/analytics.test.ts src/lib/analytics-install.test.tsx src/lib/analytics-catalog.test.ts 'src/routes/$org/$project/traces/index.test.tsx' --maxWorkers=8` (the catalog test may fail only on the missing golden line when P1 is not merged into the worktree yet; report it), the typecheck and Biome on the touched files pass.

**Commit:** `Watch the waiting project on its traces page and send first_trace_seen`

---

## P5 — The notice

**Goal:** while the waiting project is set, the signed-in app (outside that project's traces list page) polls it by id and shows the notice when its first trace arrives (D-FR-8, D-FR-9).

**Edit:** `web/src/components/onboarding/first-trace-notice.tsx` (new), `web/src/components/onboarding/first-trace-notice.test.tsx` (new), `web/src/routes/__root.tsx`, `web/src/api/client.ts`, `web/src/lib/list-anchor.ts`, `web/src/lib/list-anchor.test.ts`, `web/src/lib/waiting-project.ts`, `web/src/lib/waiting-project.test.ts`, `web/src/routes/$org/$project/traces/index.tsx`.

### Contracts

`client.ts`, after `api.use(unauthorizedMiddleware);`:

```ts
/**
 * `api` without the 401 handler: for background polls whose 401 must not send the user to sign-in
 * (the waiting project's probe, D-FR-8).
 */
export const quietApi = createClient<paths>({
  baseUrl: window.location.origin,
  credentials: "same-origin",
  fetch: (request: Request) => globalThis.fetch(request),
});
```

`list-anchor.ts`:

```ts
/** Forgets every remembered window of one list of a project, so its next visit starts now (D-FR-8). */
export function forgetListAnchors(org: string, project: string, list: AnchoredList): void;
```

Body: delete every `entries` key that starts with `` `${org}/${project}/${list}\n` `` (the prefix `anchorKey` writes).

`waiting-project.ts` additions (the traces page that watches the waiting project, D-FR-7):

```ts
/** Registers the project whose traces list page is open in this tab; returns the cleanup that unregisters it (only if it is still the one registered). */
export function watchFromTracesPage(projectId: string): () => void;

/** Whether the open traces list page is `projectId`'s (read right before acting). */
export function tracesPageWatches(projectId: string): boolean;

/** The project whose traces list page is open in this tab, kept current. */
export function useTracesPageProject(): string | undefined;
```

Implement with a module-level `let watched: string | undefined` and its own listener set (`useSyncExternalStore`, snapshot `watched`).

`first-trace-notice.tsx`:

```ts
/** What one poll of the waiting project found. */
export type WaitingPoll =
  | { kind: "waiting" }
  | { kind: "unauthorized" }
  | { kind: "gone" }
  | { kind: "unresolved" }
  | { kind: "arrived"; org: string; project: string; projectName: string; traceId: string };

/** One poll of the waiting project, by id, with `quietApi` (D-FR-8). Throws on a network error or another failure, so the poll goes on. */
export async function pollWaitingProject(projectId: string, signal?: AbortSignal): Promise<WaitingPoll>;

/** The first-trace notice, mounted once in the root layout (D-FR-8). */
export function FirstTraceNotice(): ReactNode;
```

### Steps

1. `client.ts`, `list-anchor.ts`: the contracts above.
2. `waiting-project.ts`: the registry above. `index.tsx`: in `TracesPage`, after the `isWaiting` line, `useEffect(() => watchFromTracesPage(data.id), [data.id]);` (import it).
3. `pollWaitingProject(projectId, signal)`:
   0. When `tracesPageWatches(projectId)`, return `{ kind: "waiting" }` without a request (the page registered after this poll's options were computed; it owns the project). This relies on the page's registration effect (inside `<Outlet />`) running before the notice's query subscribes (a later sibling). If "does not poll on the waiting project's own traces page" still sees one request, do not add a delay: change that test to assert instead that no notice shows and the page's own arrival (not the notice) clears the entry, and report it (the `arrived` branch re-checks the registry, so the user sees no difference).
   1. `const probe = await quietApi.GET("/api/v1/projects/{project}/traces", { params: { path: { project: projectId }, query: { limit: 1 } }, signal });`
   2. `probe.response.status` 401 → `{ kind: "unauthorized" }`; 403 or 404 → `{ kind: "gone" }`; any other `probe.error`, or no `probe.data` → `throw new Error(\`waiting probe failed: ${probe.response.status}\`)` (status only, no body).
   3. `const row = probe.data.data[0];` undefined → `{ kind: "waiting" }`.
   4. `const [project, me] = await Promise.all([quietApi.GET("/api/v1/projects/{project}", { params: { path: { project: projectId } }, signal }), quietApi.GET("/api/auth/me", { signal })]);`
   5. Either response's status 401 → `{ kind: "unauthorized" }`. Either one with an `error` or no `data` → `{ kind: "unresolved" }`.
   6. `const org = me.data.orgs.find((entry) => entry.id === project.data.org_id);` undefined → `{ kind: "unresolved" }`.
   7. Return `{ kind: "arrived", org: org.slug, project: project.data.slug, projectName: project.data.name, traceId: row.trace_id }`.
4. `FirstTraceNotice`:
   1. `const signedIn = useRouterState({ select: (state) => state.matches.some((match) => SIGNED_IN_ROUTES.has(match.routeId)) }) && !isEmbedMode();` with the module constant `const SIGNED_IN_ROUTES: ReadonlySet<string> = new Set(["/$org", "/account", "/admin"]);` (the route ids of `routes/$org/route.tsx`, `routes/account.tsx`, `routes/admin/route.tsx`).
   2. The user: the component is split in two so that `me` is observed only on the signed-in pages. A `useQuery` observer with `enabled: false` makes TanStack Query treat `me` as disabled (`Query.isDisabled()` is true when every observer is disabled), and `refetchQueries` then skips it: `/setup/workspace`'s refresh of `me` after creating an org would be lost. So `FirstTraceNotice` (always mounted) holds `signedIn`, the `notice` state and the panel, and renders `{signedIn ? <WaitingPoll onArrived={setNotice} /> : null}`; `WaitingPoll` (a private component of the same file, rendering `null`) holds steps 2–7, with `const userId = useQuery({ ...meQuery, refetchOnMount: false }).data?.user.id;` (cached by the root's `requireSession` on every signed-in page; not refetched on mount) and `const activeUser = userId;`. The panel's user check reads `queryClient.getQueryData<Schema<"Me">>(meQuery.queryKey)?.user.id` (no observer). Since `WaitingPoll` unmounts off the signed-in pages, its `stopped` state resets there by itself (step 4's render-time reset is not needed).
   3. `const waitingId = useWaitingProject(activeUser)?.projectId;`, `const watched = useTracesPageProject();` Use `waitingId` (never `waiting.projectId`) everywhere below, in bodies and dependency lists.
   4. State: `const [stopped, setStopped] = useState<string>();` (the `"<user id>/<project id>"` a 401 stopped). A 401 ends at the sign-in page, which is not a signed-in route, and the password sign-in navigates inside the app, so the next signed-in visit must resume (D-FR-8): in render, `if (!signedIn && stopped !== undefined) { setStopped(undefined); }`. `const [notice, setNotice] = useState<{ userId: string } & Extract<WaitingPoll, { kind: "arrived" }>>();`
   5. `const pollKey = activeUser !== undefined && waitingId !== undefined ? \`${activeUser}/${waitingId}\` : undefined;`
   6. The poll:

```ts
  const poll = useQuery({
    queryKey: ["first-trace-notice", pollKey],
    queryFn: ({ signal }) => pollWaitingProject(waitingId ?? "", signal),
    enabled: pollKey !== undefined && watched !== waitingId && stopped !== pollKey,
    staleTime: 0,
    gcTime: 0,
    retry: false,
    refetchOnWindowFocus: true,
    // A 401 stops the interval at once, before the effect below marks it stopped.
    refetchInterval: (query) => (query.state.data?.kind === "unauthorized" ? false : waitingPollMs()),
  });
```

   7. An effect with deps `[poll.data, activeUser, waitingId, pollKey]` acts on `poll.data` (return early when `activeUser`, `waitingId`, `pollKey` or `poll.data` is undefined; a repeated identical result needs no action, so `dataUpdatedAt` is not a dependency):
      - `unauthorized` → `setStopped(pollKey)` (the entry is kept);
      - `gone` → `claimWaitingProject(activeUser, waitingId)` (result ignored);
      - `waiting`, `unresolved` → nothing (the next poll retries);
      - `arrived` → if `tracesPageWatches(waitingId)`, nothing (the page owns it). Else if `claimWaitingProject(activeUser, waitingId)`: `setNotice({ userId: activeUser, ...poll.data })` and `track({ name: "first_run.first_trace_seen" }, { projectId: waitingId })`.
      If Biome's `useExhaustiveDependencies` asks for a different list, follow it as long as the body stays as written, and report it.
   8. Render `null` unless `signedIn && notice !== undefined && notice.userId === userId`. Otherwise:

```tsx
    <section
      aria-label="First trace arrived"
      className="fixed right-4 bottom-4 z-50 flex w-80 items-start gap-3 rounded-md border border-border bg-background p-4 shadow-lg"
    >
      <div className="flex min-w-0 flex-1 flex-col gap-3">
        <p role="status" className="text-body">
          Your first trace arrived in <span className="font-medium">{notice.projectName}</span>
        </p>
        <Button type="button" size="sm" className="w-fit" onClick={openIt}>
          Open it
        </Button>
      </div>
      <Button type="button" variant="ghost" size="icon-xs" aria-label="Close" onClick={() => setNotice(undefined)}>
        <X />
      </Button>
    </section>
```

      `openIt`: `forgetListAnchors(notice.org, notice.project, "traces")`, `setNotice(undefined)`, then `void navigate({ to: "/$org/$project/traces", params: { org: notice.org, project: notice.project }, search: { trace: notice.traceId } })` with `const navigate = useNavigate();`. If the `search` object does not type-check against `parseTracesSearch`'s output, use `search: (prev) => ({ trace: notice.traceId })` with the route's types and report it.
5. `__root.tsx`: render `<FirstTraceNotice />` after `<Outlet />` inside `TooltipProvider`.

### Tests

`list-anchor.test.ts`:
- "forgetListAnchors forgets one list of one project": remembered anchors for `acme/support-bot` traces (two window keys), `acme/support-bot` spans, and `acme/code-agent` traces; after `forgetListAnchors("acme", "support-bot", "traces")`, only the two traces keys of support-bot are fresh lookups (`reused: false`), the others are reused. Follow the file's existing way of checking `reused`.

`waiting-project.test.ts`:
- "registers the open traces page and unregisters it" (a cleanup of an older registration leaves the newer one).

`first-trace-notice.test.tsx` (new; the trace is `createDataset({ seed: 1, now: Date.now(), traces: 1 }).traces[0]` from `@/mocks/generated/dataset`, as in `index.test.tsx`; `renderApp`, `server.use`, `setWaitingProject(ADA_ID, NEW_ID)` before rendering with `const NEW_ID = "01900000-0000-7000-8000-0000000000aa"`, a project read for `NEW_ID` answering `{ ...projectFixture, id: NEW_ID, slug: "new-app", name: "New app" }`, a traces handler that answers the probe of `NEW_ID` (`params.project === NEW_ID`) and leaves other requests to the default mocks; `setWaitingPollMs(20)` restored in `finally`; count requests whose path contains `NEW_ID`):
- "shows the notice when the waiting project's first trace arrives": on `/account`; the probe answers `[trace]`: the section "First trace arrived" shows "Your first trace arrived in New app"; the entry is cleared; one `{ name: "first_run.first_trace_seen", project: NEW_ID }` is sent (`startAnalytics` capture).
- "opens the project's traces with the trace": click "Open it": `router.state.location.pathname` is `/acme/new-app/traces`, `search.trace` is the trace id, and the notice is gone.
- "closes": click "Close": the notice is gone and the entry stays cleared.
- "shows nothing while the probe finds no trace" (after 100 ms, no notice, the entry kept, several probes).
- "keeps polling after a server error": the probe answers 500 once, then `[trace]`: the notice shows.
- "stops on 401 and keeps the entry": the probe answers 401: after 100 ms, one probe only, the location is still `/account`, the entry is kept.
- "resumes after the next signed-in visit": the probe answers 401 first, then `[trace]`; after the 401 (one probe, 100 ms), `router.navigate({ to: "/device" })` (signed in, not a listed route), then `router.navigate({ to: "/account" })`: the notice shows.
- "clears the entry on 404" and "clears the entry on 403".
- "retries when the project cannot be read": the project read answers 500 once, then the project: no notice after the first poll, then the notice.
- "does not poll on the waiting project's own traces page": entry set to `PROJECT_ID` (support-bot), render `/acme/support-bot/traces`: no request path contains `PROJECT_ID` (the page probes by `acme/support-bot`).
- "does not poll on the device and setup pages": entry set; render `/device` (signed in, outside the listed routes): no request for `NEW_ID` after 100 ms; the same for `/setup/workspace`. (Not `/login`: it redirects a signed-in user to `/`, `login.tsx:30-41`.)
- "ignores another user's entry": `setWaitingProject(BOB_ID, NEW_ID)`: no request for `NEW_ID`.
- "pauses while the tab is hidden": `setWaitingPollMs(20)`; the probe answers `[]`; after the first probe, `Object.defineProperty(document, "visibilityState", { value: "hidden", configurable: true })` and `window.dispatchEvent(new Event("visibilitychange"))` (TanStack's `focusManager` listens on `window`); read the count 30 ms later (a request in flight may still start), then check it is unchanged 100 ms after that. Delete the property in `finally` (as `analytics.test.ts` does).
- "probes at once when the tab shows again": the default 30 s interval; one probe at mount; hide as above, then set `"visible"` and dispatch again on `window`: a second probe starts within 100 ms.
- "does not request the waiting project's probe on its own traces page's first render": covered by "does not poll on the waiting project's own traces page" (the poll's step 0).

**Done when:** `pnpm --dir web exec vitest run src/components/onboarding/first-trace-notice.test.tsx src/lib/list-anchor.test.ts src/lib/waiting-project.test.ts 'src/routes/$org/$project/traces/index.test.tsx' src/components/user-menu.test.tsx 'src/routes/invite/$token.test.tsx' src/routes/setup/index.test.tsx src/routes/setup/workspace.test.tsx --maxWorkers=8`, the typecheck and Biome on the touched files pass.

**Commit:** `Show a notice when the waiting project's first trace arrives`

---

## P6 — Specs, decisions, docs, changelog, roadmap

**Goal:** the specs, decisions and user docs say what M4 does.

**Edit:** `docs/mvp-decisions.md`, `docs/spec/09-api.md`, `docs/spec/11-ui.md`, `docs/spec/12-operations.md`, `docs/plans/first-run/first-trace.md`, `docs/roadmap.md`, `CHANGELOG.md`, `website/src/content/docs/docs/get-started/ui.mdx`.

### Steps

1. `docs/mvp-decisions.md` § Track FR: insert after the D-FR-6 row, before D-FR-10:

```
| D-FR-7 | The first trace's arrival on the traces page | **While a project's first screen shows, the traces page polls the project's probe every 5 s (not the list, whose window ends when the page opened), also after an error, with no loading state between polls.** After an empty first answer of the visit, a trace is the arrival: the list's window is renewed on a preset range, "Your first trace arrived" (the waiting project, or a project younger than 14 days; else "Traces arrived") shows above the list for the visit with "Open it", which opens the probe's trace, and its row is highlighted. The waiting project's own list page, shown without its first screen, probes at once and then every 30 s and shows the same arrival without changing the filter, search or toggles. Rejected: a toast; a full-page celebration; polling the list. |
| D-FR-8 | The waiting project and the notice | **The browser remembers one waiting project per signed-in user (its id and the time set), set by the first screen of a project younger than 14 days and by the setup's "Send your first trace".** It is cleared by its arrival, by sign-out, by a 403 or 404 of its probe and after 14 days. While it is set, the signed-in app (not sign-in, device, invitation or setup pages, not the embed views, not the project's own traces list page) probes it by id every 30 s, paused while hidden; a 401 stops the polling without a redirect and keeps the entry. A found trace shows a notice in the corner, "Your first trace arrived in <project>", with "Open it" and a close button, until clicked or closed. A tab re-reads the entry before acting and acts only if it is still set. Rejected: a server-side first-span record; an org-wide check; a banner while waiting; a lock across tabs; an auto-hiding toast; a browser-only key. |
| D-FR-9 | Time to first trace | **`first_run.first_trace_seen` (web, no properties) is sent once per waiting project by the tab that clears it, when the arrival shows on the traces page or in the notice.** It names the project by its id alone, with no org, so it is resolved from the Demo org too; it is queued until analytics starts and dropped when analytics is off. With `first_run.shown` it gives the time to the first trace per user and project. Rejected: a server event at the first stored span (it has no user). |
```

2. `docs/spec/09-api.md` § Product analytics (line 286): replace "`org` and `project` are the page's route parameters:" with "`org` and `project` are the page's route parameters, or `project` alone is a project's id (`first_run.first_trace_seen`, D-FR-9):".
3. `docs/spec/11-ui.md`:
   - line 113 (Traces (list), the empty state): replace "Only when that answers no rows does onboarding show, and it polls the list every 5 s." with "Only when that answers no rows does onboarding show; while it shows, that request (not the list, whose window ends when the page opened) repeats every 5 s, also after an error, and a repeat shows no loading state (D-FR-7)."
   - after that bullet, add a bullet:

```
- First trace (D-FR-7, D-FR-8): when the visit's first all-time answer was empty and a later one finds a trace, the page renews the window (on a preset range), shows "Your first trace arrived" above the list for the rest of the visit (when the project is the waiting project or is younger than 14 days; otherwise "Traces arrived") with "Open it", which opens that trace, and highlights its row. A young project's first screen (and the setup's "Send your first trace") makes it the browser's waiting project, kept per user in `localStorage` (`cetra.first_run.waiting.<user id>`: the project's id and when it was set) for up to 14 days and cleared on sign-out. The waiting project's list page, shown without its first screen, asks at once and then every 30 s, and shows the same arrival. On every other signed-in page (under `/$org`, `/account`, `/admin`; never in the embed views), the app asks every 30 s by project id, paused while the tab is hidden; when a trace is there, it reads the project and `me`, clears the entry and shows a notice in the bottom-right corner, "Your first trace arrived in <project>", with "Open it" (the traces page with that trace, on a fresh window) and a close button. A 401 stops asking without leaving the page; a 403 or 404 clears the entry. Tabs re-read the entry before acting.
```

   - line 10 (the `/setup` row): after "the first screen with the new key leading its Connect column (D-L-3, D-FR-3)", add "; it makes its project the waiting project (D-FR-8)".
   - § Product analytics (line 309): replace "and on a project's empty traces page `first_run.shown` (once per visit when the probe found no trace) and `first_run.path_chosen` with `path` `cli`, `agent_prompt`, `manual`, `demo` or `migration` (D-FR-5). Each event carries the leaf route's `org` and `project` parameters." with "and on a project's empty traces page `first_run.shown` (once per visit when the probe found no trace) and `first_run.path_chosen` with `path` `cli`, `agent_prompt`, `manual`, `demo` or `migration` (D-FR-5), and `first_run.first_trace_seen` when the waiting project's arrival shows on its traces page or in the notice (D-FR-9). Each event carries the leaf route's `org` and `project` parameters, except `first_run.first_trace_seen`, which carries the waiting project's id alone as `project` and, tracked before analytics starts, waits for it (dropped when analytics is off)."
4. `docs/spec/12-operations.md` § Product analytics: "8 web events" → "9 web events".
5. `docs/plans/first-run/first-trace.md` § Milestone M4, **Delivers**: delete "the telemetry docs page, " (it lists no events since the docs reset, as M3b found).
6. `docs/roadmap.md`, the FR row: the plans cell ends "… `m3b-name-and-events.md`, `first-trace.md` and `m4-first-trace.md` (M4)"; the status cell becomes "Design merged; **M1**, **M2**, **M3** and **M3b** merged; **M4** (the first-trace moment) in review".
7. `CHANGELOG.md` § `[Unreleased]` § Added, after the M3b line: "- When a new project's first trace arrives, its traces page says so with **Open it**, and if you are elsewhere in the app (the Demo org included), a notice in the corner tells you, in the browser where you saw its first screen; where `[analytics]` is set, it sends `first_run.first_trace_seen` (D-FR-7, D-FR-8, D-FR-9)."
8. `website/src/content/docs/docs/get-started/ui.mdx`: after the sentence ending "…shows the project's new secret key once.", add: "When the first trace arrives, the traces page says so, highlights it and offers **Open it**. If you went elsewhere in cetra meanwhile, even to the Demo org, a notice in the bottom-right corner tells you, in the same browser, for up to 14 days."
9. Run `cd website && node scripts/check-terms.mjs` if the script accepts being run alone (else skip and report); the final `just check` runs `check-docs`.

**Done when:** the diff is limited to the Edit list and reads as above.

**Commit:** `Document the first-trace moment (track FR M4)`

---

## After the phases

1. Code review on Sonnet of the whole branch against `origin/main`; fixes by an implementer with an exact brief.
2. On `macbook-m4-vm`, in a checkout of this session's own: `df -h ~` first; `export PATH=$HOME/.local/share/nvm/v26.13.0/bin:$PATH` (the VM's nvm directory: check `ls ~/.local/share/nvm/`); `just openapi` must leave `crates/server/openapi.json` and `web/src/api/schema.gen.ts` unchanged; then `just check`. Then repeat the real-server check (§ The check against a real server) with that build's `target/debug/cetra`.
3. Remove the build directories this session created on the VM.
