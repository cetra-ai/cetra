# First run: the first screen of a new user on a cell (track FR)

Design doc. It splits the cell's work into milestones; each milestone gets its own plan, written just before it starts, from the code of that day. Decisions are `D-FR-<n>` (`docs/roadmap.md` § Decision IDs) and go in `docs/mvp-decisions.md` § Track FR when this doc merges.

Three related pieces of work are **not** in this doc:

- **The first-trace moment** (a visible "your first trace arrived" wherever the user is, and the measurement of the time to the first trace) is part 2 of the track: [`first-trace.md`](first-trace.md) (D-FR-7 to D-FR-9, M4).
- **The cloud sign-up** (app.cetra.sh: the sign-up page, the region, an org created without a form) belongs to track Q in `cetra-control`. This doc ends with what the cell offers it and what the user asked for; Q writes its own design and plan against its own code.
- **The Demo org fixes** (its home cards are frozen at the fixtures' dates, and it shows as "Acme · Demo" next to a user org that may also be called Acme) are a bug fix of D-C-35, done in its own PR under track C.

## Why

A new user should see the product working within the first minute, on their own data or on the Demo org. Today, the first screens on a cell ask for work before they show anything.

What a new user meets on the cell today (walked on a local build of `main` at `4fcfad9` on 2026-12-03 for self-hosted; read from `cetra-control` `main` at `e2ab311` for the cloud):

- **Cloud:** the control plane provisions an org with **no project**. The user lands on an empty org home with "New project"; once the project exists, its traces page shows "Send your first trace" with snippets that carry a placeholder key, and "Create a secret key in Settings → API keys".
- **Self-hosted:** with a password, one setup form creates the admin, the org and the project; with SSO, setup creates the admin and `/setup/workspace` then creates the org, the project and a key (D-L-3). Either way the next screen shows a new key filled into the snippets; once the user leaves it ("Go to project"), the traces page shows the placeholder key and the Settings link again.
- **Both:** the snippets are OTel, Python, TypeScript and Vercel AI SDK; `npx @cetra-ai/cli@latest init` (track AO), which signs in, creates the key and writes `.env` with no copying, is not offered. The Demo org (D-C-35) is reachable only from the org switcher.

## Goals

1. Every new org opens on a project, ready to receive traces.
2. The first screen offers two equal paths: **connect your app** (one command, or a prompt for a coding agent) and **explore the Demo org**.
3. The key never has to be fetched from Settings during the first run.
4. Users switching from Langfuse or Laminar find their migration page from the first screen.
5. A user can name their first project, and change its slug, before connecting anything, so nobody is stuck with `default` unless they keep it.
6. The first screen's use is measured on the cloud's cells: who sees it, and which path they take.

## Non-goals

- The first-trace moment, the cloud sign-up and the Demo org fixes (see above).
- Importing another tool's history. Only the links to the existing migration pages.
- Opening the Demo org by default (D-C-35 stands: it never opens by itself).
- A no-code first trace from the playground, automatic insights on the first data, or a reverse trial. Discussed with the user and set aside for now.
- Changing an org's slug: org slugs stay permanent (the user, 2026-12-03).

## Decisions

| ID | Decision | Rejected alternatives |
|---|---|---|
| D-FR-1 | **The first project comes with the org.** Every way of creating an org on a cell creates exactly one project with it, in the same transaction: the control plane's provisioning call, `POST /api/v1/orgs` (the "New organization" form, `/setup/workspace`), the password setup and the headless `[init]` (the last two already do). Its name is the one the form or the config gives, when there is one (password setup, `/setup/workspace`, `[init]`'s required `init.project`); else "Default", slug `default`. `POST /api/v1/orgs` takes an optional project name, and its response becomes a schema of its own that adds the created `project` to the org; `/setup/workspace` sends the name there, and its separate project step is removed. The first project is created before entitlements apply and never counts against `max_projects` when created (it is the org's only project). It is recorded like any project creation (its audit record, and its analytics event where there is a user; the provisioning call has none, as for `org.created`). Opening a new org from outside the app (the control plane's open URL `/<org>`, a link) then lands on its first project's traces page: the org home redirects an opening visit to a project (D-C-33), which an org with no project could not do. After the in-app "New organization" dialog, the user lands on that project's traces page, not the org home. The setup screens keep the keys they create today. The password setup and `[init]` keep their single audit record (`auth.setup_completed`, `instance.init_applied`), which already names the project, and send no `project.created` event (they run where analytics is off). Existing orgs without a project are left as they are. Amends D-L-3 and D-P-29 (the provisioning call now creates the first project). | Creating the project when the org is first opened: a write on navigation, and a second code path. Having the control plane create it after provisioning: two calls that can fail apart. Keeping `/setup/workspace`'s second call: it would create a second project next to the first. |
| D-FR-2 | **Provisioning never fails on a taken slug.** The provisioning call keeps its request (no slug; the slug is derived from the org's name, as today). When the derived slug is taken, or is the `org` fallback that a name with no ASCII letters or digits gives (Q is asked to name the org "My org" when the first word has no ASCII letters, so `s-org` does not appear), provisioning adds a short random suffix at once, within the slug's length limit, instead of trying the numbered variants and refusing after 99. If a few random candidates are all taken, provisioning answers 503 with its own problem code (`slug_unavailable`), which the control plane retries, never 409: the control plane reads a 409 from the provisioning call as "this id was deleted" and marks the org gone (spec 09 documents 409 only for that). Org slugs stay permanent. Derived slugs on the "New organization" form (when its slug is left empty) and on the setup keep the numbered variants; an explicit slug is never varied. The derivation's handling of accents ("José's org" gives `jos-s-org`) is kept. | Refusing after 99: a common name (and the control plane's default org names, see the last section) would make provisioning fail. |
| D-FR-3 | **The first screen** is the project's empty traces page (and the setup's "Send your first trace" screen), with two equal columns: **Connect your app** and **Explore the Demo org**. Connect your app shows, in order: the project's name (D-FR-6: if `slug_changeable` was true when the page opened, a small inline form with two inputs, "Name" and "Slug", pre-filled with the current values and saved together by its own "Save" button, a taken slug coming back as a field error; saving updates the command; nothing waits on it, and leaving it keeps the current values; otherwise the name with a "Rename" link); `npx @cetra-ai/cli@latest init --url <origin> --project <org>/<project>`, where `<origin>` is the origin the browser is on (on the cloud, the cell's hostname, D-Q-6; `init` signs in through that instance's own `/device` page, so no cloud detection is needed; on a loopback origin, `init` run on another machine may offer to start a local server, which is accepted); a "Copy prompt for your coding agent" button; its prompt has the agent run that same command itself (in the background or with a long timeout, passing on the printed sign-in URL and code when no browser page opened), so the user's only step is the browser approval, then follow the prompt `init` prints, which alone knows the env file it wrote, whether it installed the skill and the traces URL; the copied prompt repeats none of `init`'s steps and never contains a key (amended 2026-12-03: the user's answer to the open question, and the coordinator's choice of the prompt's text); the links "Switching from Langfuse" and "Switching from Laminar" to `https://cetra.sh/docs/integrations/from-langfuse/` and `…/from-laminar/`; and the snippets under a folded "Manual setup". Members below project admin, who cannot approve `init` (spec 08 § Device authorization) or create keys, see "Ask a project admin to connect the app" instead of the command, the prompt button and the key button; they keep the migration links, the Manual setup snippets (with the placeholder key) and the Demo column, and see the project's name without the field or the link. On the setup's "Send your first trace", the key just created leads the column, and the `init` command stays below it (running it creates a second key, which is accepted). Explore the Demo org shows a short static description and opens the Demo org's `support-bot` project; where the Demo org is off (the mock builds, D-C-35), the screen has the Connect column only. Inside the Demo org, an empty project shows a note instead ("Projects in the Demo org hold sample data and can't receive traces. Connect your app from one of your own projects.") with a link to the first org of the user's that is not the Demo org, when there is one, and nothing else of the first screen (amended 2026-12-03). The page shows the first screen when the project's existing probe finds no trace, as today. Amends D-L-3 (the setup screen's content). | Opening the Demo org by default with a banner: the user chose two equal paths (2026-12-03), and D-C-35 stays. Snippets first: they need a key and code changes before anything shows. A live preview in the Demo card: it loads the Demo org's chunk on every first screen. Detecting the cloud to drop `--url`: a generic config key would decide it, and the explicit URL is right everywhere. Inside the Demo org: the plain empty list (it explains nothing), or the normal first screen (its command, prompt and key would target the reserved `demo` slug or the mock layer). For the prompt: giving the prompt `init` prints, which assumes `init` has run (one more step for the user); repeating `init`'s steps in the web, shared from `node-cli/src/prompt.ts` or copied with a test comparing the copies (the web would fill in the env file, the skill and the traces URL that only `init` knows, wrong when `init` runs with other flags); separate wording of the same steps (a second text to keep correct by hand). |
| D-FR-4 | **The key in place.** Manual setup creates the key on the page. While the project has no active key, project admins and above see a "Create a secret key" button; it creates a key with the `ingest` scope only (as `init` does), named "First run", and shows it once in a key field with a copy button above the snippet tabs, as the setup screen does today. The snippets set the key through the environment: the OTel tab shows the `OTEL_EXPORTER_OTLP_*` lines with the key, and the Python, TypeScript and Vercel tabs show `CETRA_API_KEY` and `CETRA_BASE_URL` lines to export, then code that reads them; no snippet puts the key in source code. The same snippets show after a key is created in Settings → API keys, which changes the same way. Once the project has an active key (after a reload, in another tab, for another admin), the button is replaced by "This project has a key; it was shown once. Create another in Settings → API keys". On the setup's "Send your first trace", which already created a key, there is no button. The copied agent prompt never contains a key. An active key is a secret key (`sk-cetra-…`) that is neither revoked nor expired; public keys do not count. Amends D-L-3 (the snippets no longer carry the key in source code). | Keeping the Settings link as the only way: the step the walk-through showed users fall into. A key with the setup's default scopes: the first run only needs to send. Filling the key into source code snippets: it ends up committed. |
| D-FR-5 | **Measurements**, in the cells' analytics catalog (track TL), sent wherever `[analytics]` is set (the cloud's cells, to the relay, D-Q-231; D-TL-14). Two web events, sent for the signed-in user like the others: `first_run.shown` once per page visit when the first screen appears on a project's traces page because its probe found no trace (not when the probe failed; no properties; it also fires on later empty projects and visits, and the analysis keeps a user's earliest one per project), and `first_run.path_chosen { path: cli \| agent_prompt \| manual \| demo \| migration }` when the user copies the `init` command (`cli`), copies the agent prompt (`agent_prompt`), creates a key or copies a snippet (`manual`), opens the Demo org (`demo`) or opens a migration page (`migration`). The setup's "Send your first trace" sends none: setup runs only on self-hosted instances, where analytics is off. Ids and enums only, like the rest of the catalog. | Measuring from page views: they carry the route template only, which cannot tell the first screen from a list. |
| D-FR-6 | **A project's slug can change until a key is created for it** (the user asked for "while the project is empty", 2026-12-03): while no API key was ever created for the project (secret or public, revoked included; they stay in `meta.db`), a project admin or above can change the slug, the check and the change being one `meta.db` write so that a key created at the same moment cannot slip between them; the new slug follows the creation rules. Without a key, nothing can have been sent over OTLP, and `init` has not linked anything to the slug (its approval creates a key; `.cetra/project.json` holds the org and project slugs). The project response gains `slug_changeable` for project admins and above (absent for other roles, who cannot change it), so the UI offers the change only when the server would accept it. The change is its own slug input, never a slug derived from the name on the client or the server: in the project settings, in the first screen's inline name and slug form (D-FR-3), and in the dialog its "Rename" link opens, which edits both the name and the slug (pre-filled with the current values), or the name only when the slug cannot change. A slug change is recorded in the audit log as its own action (spec 08). After that the slug is fixed, as today. After a change, the UI moves to the project's new URL. The first screen says, next to the key button and the command, that creating a key fixes the slug. A command or prompt copied before a slug change carries the old `--project`, which then only fails to preselect a project on the approval page. Accepted: a project made by a setup screen (which creates a key) keeps its slug, and so does one connected without touching the inline form; and references to the old slug that need no key (a stale `CETRA_PROJECT`, a `--project` given to `cetra query` or `init`, an MCP call, a bookmark) stop resolving, or later reach another project that took the freed slug, which the caller must be able to read or write anyway. `slug_changeable` is on the single-project read only, not in project lists. | Accepting `default` forever: Free users (one project) keep it in URLs and `CETRA_PROJECT`. A required naming step before the command: a form before the first screen's value, which the user wanted gone. Offering the rename on the `/device` approval page: covers `init` only, not the key button. Replacing the empty Default from "New project": two ways to get the same result (the user, 2026-12-03). "No trace stored" as the condition: it needs a persisted first-trace record, while a key is required to send any trace over OTLP (judge traces from evaluator test runs need none, and do not tie anything to the slug). |
| D-FR-10 | **The control plane learns the org's name.** The internal membership lookup (`POST /api/internal/v1/memberships/lookup`) returns each org's current `name` beside its id, slug and role, so the control plane can follow a rename made on the cell (its own copy and the Stripe customer's name; track Q's FO3, the user's answer of 2026-12-03). An additive response field; the control plane's other internal calls are unchanged. | A rename call from the control plane to the cell: the user renames where they already are, the cell, and the control plane only follows. |

## Architecture

```
control plane (track Q)        cell (cetra)
  provisioning call  ───────▶  org + its first project (D-FR-1), slug fallback (D-FR-2)
  open URL /<org>    ───────▶  redirect to the project's empty traces page = first screen (D-FR-3)
                                 ├ Connect your app: project name + Rename (D-FR-6), init,
                                 │  agent prompt, migration links, manual setup with the
                                 │  key in place (D-FR-4)
                                 └ Explore the Demo org (D-C-35)
                               first-run analytics events (D-FR-5)
```

**Contracts**

- The provisioning call's request is unchanged; the cell creates the first project (D-FR-1) and picks a free slug (D-FR-2) on its side.
- `POST /api/v1/orgs` gains an optional project name in the request and the created `project` in its own response schema (D-FR-1). The project response gains `slug_changeable`, and the project update accepts a new slug while D-FR-6 allows it. Spec 09 and `openapi.json` change with them.
- The first screen uses the existing key creation endpoint (D-FR-4) and the existing docs pages.
- The two analytics events join the catalog, its committed dump (`fixtures/analytics/catalog.json`) and the telemetry docs page (D-FR-5).

## Milestones

Each milestone is one plan of 3–6 phases and one PR.

### M1 — The first project with the org (cetra, server and `web/`)

- **Delivers:** every new org has its first project (D-FR-1), with its audit record and event; `POST /api/v1/orgs` takes the project name and returns the project, and `/setup/workspace` and the "New organization" dialog use it; the provisioning slug fallback (D-FR-2); the org's name in the internal membership lookup (D-FR-10). A user who opens a new org lands on its traces page.
- **Depends on:** nothing.
- **Leaves out:** the first screen's content.

### M2 — Project slug change until a key exists (cetra, server and `web/`)

- **Delivers:** `slug_changeable` on the project, the project update accepting a new slug while D-FR-6 allows it, its audit action, and the slug field in the project settings.
- **Depends on:** nothing.
- **Leaves out:** the first screen's "Rename" link (M3).

### M3 — The first screen (cetra, `web/`)

- **Delivers:** the two-path first screen on the empty traces page and on the setup's "Send your first trace" (D-FR-3, with the project's name shown plainly), the key in place, and the snippets without keys in code, also in the Settings key dialog, the get-started docs and the SDK example tests (D-FR-4).
- **Depends on:** M1 (both change `/setup/workspace`'s screens).
- **Leaves out:** the name and slug form, the Rename dialog and the events (M3b), the first-trace moment (`first-trace.md`).

### M3b — Naming on the first screen, and its events (cetra, `web/` and the analytics catalog)

- **Delivers:** the inline name and slug form and the "Rename" dialog with the slug hint (D-FR-6), and the `first_run.shown` and `first_run.path_chosen` events (D-FR-5).
- **Depends on:** M2 (`slug_changeable`) and M3.
- **Leaves out:** the first-trace moment.

M1 and M2 can run in parallel; both change the API, so the one that merges second regenerates `openapi.json` and the web's generated schema. M3 follows M1; M3b follows M2 and M3. **Release:** M1 and M2 reach the cells in the same release, so a Free user never gets a `default` project without the means to change its slug: no release is cut, and nothing is shipped to the cells, between M1's merge and M2's.

Each milestone updates, in the same PR, what it changes: the specs (04 for the first project; 09's internal provisioning endpoint (the first project, the 503) and D-P-29 for M1; 09's project update and 11 § Settings for M2; 08 and the audit catalog in `docs/plans/ea-enterprise-admin/README.md` § Audit log for who may change a slug and its audit action; 09 and `openapi.json` for the API; 11 for the first screen; 12 § Product analytics for the events), the `fixtures/api` examples of the changed responses, the analytics catalog with its dump and the telemetry docs page, the docs pages that show the first run (get-started), `docs/roadmap.md`'s track FR row, and `CHANGELOG.md`.

## Open questions

None.

## For track Q: the cloud sign-up

What the user asked for (2026-12-03), for Q's own design in `cetra-control`. Q decides how, records its D-Q decisions, and may push back on any of it.

- **Sign-up page:** the email check stays before entry for email and password sign-ups; the Google, GitHub and Microsoft buttons come first, and the email form is folded behind "Continue with email" (unfolded on an invitation link, where the provider buttons are hidden, D-Q-174).
- **No org form for the first org:** a new user with no org gets one created for them and is sent straight into it, after sign-up, after a `/device` sign-in (D-Q-142) and after a plan chosen on the pricing page (D-Q-180). Users who arrive from a cell (an invitation) keep today's flow. The "New organization" form stays for the second org.
- **Region:** when two or more regions are open (today EU and US), one question first, "Where should your data be stored?", pre-selected from the browser's time zone, saying it cannot change later (D-Q-66).
- **Name:** "`<first word of the user's name>`'s org", else "My org", never derived from the email; renamable. The cell derives the slug from that name and it is permanent, so the user's first name stays in the org's URL (accepted by the user with the permanent slug); the cell adds a random suffix to a taken slug instead of failing (D-FR-2).
- **No deletion** of automatic orgs that stay empty.
- **For Q to settle:** how "arrived from a cell" is detected (a `continue`, including one that expired before the email was verified), what happens when a cell is unreachable or the creation is refused, a rate limit on automatic creation, whether empty orgs count toward a cell's capacity (D-Q-67), how long provisioning takes today and whether it should start earlier, and the decisions this amends (D-Q-20, D-Q-36, D-Q-142, D-Q-180).
- **Provisioning answers:** from M1 on, the provisioning call answers 503 `slug_unavailable` (retryable) when it cannot find a free slug; 409 keeps meaning only "this id was deleted".
- **The org slug carries the user's first name:** keep it out of Q's own analytics and emails.
- **The org's name:** from M1 on, the internal membership lookup returns each org's name (D-FR-10), for Q's rename sync (FO3).
- **What the cell gives it:** a new org always has its first project (D-FR-1, M1), so the automatic org opens on its project's traces page once M1 is shipped to the cells, and on the two-path first screen once M3 is.
