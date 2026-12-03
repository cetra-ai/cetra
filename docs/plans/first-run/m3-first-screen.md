# Track FR — M3: the first screen (plan)

The project's empty traces page and the setup's "Send your first trace" screen become the two-path first screen (D-FR-3): **Connect your app** on the left (the project's name, the `init` command, the "Copy prompt for your coding agent" button, the two migration links, and a folded **Manual setup** with the key created in place, D-FR-4) and **Explore the Demo org** on the right. The snippets stop putting the key in source code: the OTel tab keeps its env lines, and the Python, TypeScript and Vercel tabs show `export CETRA_API_KEY=…` / `export CETRA_BASE_URL=…` lines, then code that calls `init()` with no key. The same snippets show in the Settings key dialog, which uses the same component. The web's agent prompt has the agent run `init` itself and then follow the prompt that `init` prints (D-FR-3 amendment, the user's answer of 2026-12-03 and the coordinator's of the same day); `node-cli` does not change.

**Note (2026-12-04, after implementation):** `main`'s docs reset (`cb25d7b`) removed `get-started/coding-agent.mdx`, `get-started/run-cetra.mdx` and `tracing/traces.mdx`. The merge put the "From the app" prompt section in `get-started/quickstart.mdx` (the coding-agent tab), and the first screen's description in `get-started/ui.mdx`; P2's page test reads `quickstart.mdx`.

**Prerequisites:** `main` with M1 (#353) and M2 (#352) merged. This branch is cut from `151fb41`.

**Read first:**
- `docs/plans/first-run/README.md`: D-FR-3, D-FR-4, D-FR-6 (the hint and the Rename link are M3b), § Milestones M3 and M3b, § Open questions.
- `web/src/components/onboarding/` (every file): `panel.tsx` (the traces page's panel today), `first-trace.tsx` (the setup screen), `snippets.ts`, `snippet-tabs.tsx`, `state.ts`, `poll.ts`, `onboarding.test.ts`.
- `web/src/routes/$org/$project/traces/index.tsx`: the `onboarding` branch near line 779 (renders `<OnboardingPanel origin={window.location.origin} />`); its test `index.test.tsx` lines 680–730 and `stubClipboard` (near line 1488).
- `web/src/routes/setup/index.tsx` and `workspace.tsx` (both render `FirstTraceScreen`), and their tests.
- `web/src/components/secret-dialog.tsx` (renders `SnippetTabs` for a new secret key) and its test.
- `web/src/components/settings/create-key-dialog.tsx`: `useCreateKey` (`gcTime: 0`), the 403 message.
- `web/src/api/queries-settings.ts`: `apiKeysInit`, `apiKeysKey`.
- `web/src/lib/demo-org.ts`: `DEMO_ORG_SLUG`, `demoOrgEnabled`.
- `web/src/components/auth/auth-layout.tsx`, `web/src/components/copy-button.tsx`, `web/src/components/form/text-field.tsx`, `web/src/components/form/form-error.tsx`, `web/src/lib/roles.ts` (`atLeast`).
- `node-cli/src/init.ts` (§ 8 prints `agentPrompt`'s text to stderr after "Paste this prompt into your coding agent:"), `node-cli/src/prompt.ts`, `node-cli/src/device.ts` (prints the URL and code before polling, up to 15 min), `node-cli/src/local.ts` (line 155: without `--yes` and without a TTY, no local server is started). Read only: `node-cli` does not change.
- `fixtures/api/static/api-keys.json` (one active secret key) and `fixtures/api/static/project.json` (role `owner`): the default mocks.

## What it is, and what it is not

When it is done:
- A project's traces page with no trace (the existing probe, unchanged) shows the heading "Send your first trace", the waiting line, and the first screen: two columns from the `md` breakpoint (one above the other below it), Connect your app then Explore the Demo org. Where the Demo org is off (`demoOrgEnabled()` false: the mock builds and the tests), only the Connect column shows.
- Connect your app, for project admins and above: the project's name; the command `npx @cetra-ai/cli@latest init --url <origin> --project <org>/<project>` with a copy button; "Copy prompt for your coding agent"; the links "Switching from Langfuse" and "Switching from Laminar"; a folded "Manual setup" holding the key area and the snippet tabs.
- The key area: while the project has no active secret key, a "Create a secret key" button creates one (`kind: secret`, `name: "First run"`, `scopes: ["ingest"]`) and shows it once in a key field with a copy button; the snippets then carry it. With an active key: "This project has a key; it was shown once. Create another in Settings → API keys" (the last part a link).
- Members below project admin: the project's name, "Ask a project admin to connect the app.", the migration links, and Manual setup with the snippets and the placeholder key. No command, no prompt button, no key area.
- The setup's "Send your first trace" (`/setup` and `/setup/workspace`): the same first screen in a wider card, with the key just created leading the Connect column, the command and prompt below it, no key button, and the snippets (in Manual setup) carrying the key. The waiting / received line and "Go to project" stay under it.
- Inside the Demo org (`isDemoOrg(org)`), an empty project (the playground, or one the user made there) shows a short note instead of the first screen: "Projects in the Demo org hold sample data and can't receive traces. Connect your app from one of your own projects." and, when `/api/auth/me` lists an org that is not the Demo org, a link "Go to <its name>" to the first such org's home (`/$org`). No command, prompt, key area, snippets or Demo column.
- The copied prompt has the agent run the command and then follow the prompt that `init` prints; it never contains a key.
- The snippets everywhere (first screen, setup, Settings key dialog) put the key only in env lines.

Out of scope:
- The inline name and slug form, the "Rename" link and dialog, the "creating a key fixes the slug" hint, and the `first_run.*` events (M3b).
- The first-trace moment (M4, `first-trace.md`).
- Docs screenshots (none shows the empty traces page or the setup screen; `website/scripts/check-screenshots.mjs` is unaffected).

## Decisions this plan relies on

| ID | Summary |
|---|---|
| D-FR-3 | The two-column first screen, its content and order, the members' variant, the setup variant, the Demo column hidden where the Demo org is off, shown when the probe finds no trace. |
| D-FR-3 amendment (the user, 2026-12-03) | The agent prompt has the agent run `npx @cetra-ai/cli@latest init --url <origin> --project <org>/<project>` itself; the user's only step is the browser approval. No key. |
| D-FR-3 amendment (the coordinator, 2026-12-03: option D) | The web's prompt does not repeat `init`'s steps: it tells the agent to run `init` and follow the prompt `init` prints, which alone knows the env file it wrote, whether it installed the skill, and the traces URL of the grant. Rejected: sharing `init`'s steps from `node-cli/src/prompt.ts` (A) or copying them with a test comparing the copies (B): the web would fill in the env file, the skill and the traces URL that only `init` knows, and get them wrong when `init` runs with other flags; separate wording of the same steps (C): a second text to keep correct by hand. |
| D-FR-3 amendment (the coordinator, 2026-12-03: option 1) | Inside the Demo org, an empty project shows a note (sample data, cannot receive traces; connect from your own project) and a link to the first non-Demo org of `me`, if any; nothing else of the first screen. Rejected: the plain empty list (no explanation); the normal first screen (its command, prompt and key would target the reserved `demo` slug or the mock layer). |
| D-FR-4 | The key in place: ingest-only, named "First run", shown once; active key = secret, not revoked, not expired; the "has a key" note; snippets set the key through the environment only; the setup screen has no button. |
| D-C-35 | The Demo org: slug `demo`, never opened by itself, off in the mock builds. |
| D-L-5 | A secret is shown once and is never left in the query or mutation cache (`gcTime: 0` and `reset()`). |

`init` without a TTY (checked in the code, 2026-12-03): the key-replacement question is skipped and the existing key kept (`init.ts` § 5); a missing local server is not started without `--yes` (`local.ts:155`, an error, never a wait); the device flow prints the URL and the code to stderr before it polls, opens a browser only when it can, and waits up to 15 minutes (`device.ts:153`, `MAX_EXPIRES_IN_S`). So the prompt tells the agent to run `init` in the background or with a long timeout, and to pass the printed URL and code on when no browser page opened.

Choices made here from the code (no product question left):
- **"Active key".** `GET /api/v1/projects/{project}/api-keys` returns the non-revoked keys, newest first (`meta/api_keys.rs::list_api_keys`); the first screen reads its first page (`apiKeysInit`: `limit: 50`, through the same `useInfiniteQuery` as Settings, so the cache entry is shared) and counts a key active when `kind === "secret"` and (`expires_at` absent or `Date.parse(expires_at) > Date.now()`). A project with more than 50 live keys whose newest 50 are all public or expired shows the button; creating one more key is harmless. When the list fails, the area shows today's link "Create a secret key in Settings → API keys".
- **The key leaves the mutation cache.** As `/setup` does (`setup/index.tsx`, `onSuccess` in the hook options, then `reset()`, `gcTime: 0`), the new key is handed to React state and the mutation is reset; the list is invalidated.
- **The key survives the panel.** The traces page unmounts the first screen while its probe refetches (`probing`, `traces/index.tsx` near line 410; the probe has `staleTime: 0`, so a remount, a reconnect (`refetchOnReconnect`) or an invalidation refetches it; window focus does not, `client.ts:59`), which would lose a key not yet copied. So the created key is held by `TracesPage` (state `{ ref, secret }`, used only while `ref` is the current project's ref) and passed down; the key field stays until the page itself unmounts, even after the refetched list shows the key as active.
- **Wording** not fixed by the design doc is fixed in the phases below (headings, helper lines, the Demo description).
- **The get-started docs and SDK example tests** already keep the key out of source code (`quickstart.mdx`: Python `cetra.init()` and TypeScript `init({ apiKey: process.env.CETRA_API_KEY })` after `export CETRA_API_KEY=…`; `examples.test-helpers.ts::quickStart` matches); M3 leaves them as they are. The reference pages that pass `api_key="sk-cetra-test"` are API examples, not first-run snippets, and stay.

## Versions

No new dependency.

## Phases and dependency graph

```
P1 snippets ─────┐
P2 agent prompt ─┼──▶ P3 first-screen components ──▶ P4 traces page + setup wiring
P5 docs, specs, changelog, roadmap  (parallel with P1–P4)
```

| Phase | Files |
|---|---|
| P1 | `web/src/components/onboarding/snippets.ts`, `web/src/components/onboarding/snippet-tabs.tsx`, `web/src/components/onboarding/onboarding.test.ts`, `web/src/components/secret-dialog.test.tsx` |
| P2 | `web/src/components/onboarding/agent-prompt.ts` (new), `web/src/components/onboarding/agent-prompt.test.ts` (new), `website/src/content/docs/docs/get-started/coding-agent.mdx` |
| P3 | `web/src/components/onboarding/first-screen.tsx` (new), `web/src/components/onboarding/key-in-place.tsx` (new), `web/src/components/onboarding/first-screen.test.tsx` (new), `web/src/lib/demo-org.ts` |
| P4 | `web/src/routes/$org/$project/traces/index.tsx`, `web/src/components/onboarding/panel.tsx`, `web/src/components/onboarding/panel.test.tsx` (new), `web/src/components/onboarding/first-trace.tsx`, `web/src/components/auth/auth-layout.tsx`, `web/src/components/onboarding/snippets.ts`, `web/src/routes/$org/$project/traces/index.test.tsx`, `web/src/routes/setup/index.test.tsx`, `web/src/routes/setup/workspace.test.tsx` |
| P5 | `docs/plans/first-run/README.md`, `docs/mvp-decisions.md`, `docs/spec/08-auth.md`, `docs/spec/11-ui.md`, `docs/roadmap.md`, `CHANGELOG.md`, `website/src/content/docs/docs/tracing/traces.mdx`, `website/src/content/docs/docs/get-started/run-cetra.mdx` |

P1, P2 and P5 can run in parallel (disjoint files). P3 needs P1 (the `SnippetTabs` props) and P2 (`initCommand`, `firstScreenPrompt`). P4 needs P3.

Setup, once per worktree before the first phase: `export PATH="$HOME/.local/share/nvm/v26.13.0/bin:$PATH"` (the nvm Node matching `.node-version`), then `pnpm install --frozen-lockfile` at the repo root.

Machine load rule for every phase: run only the touched tests while iterating (`pnpm --dir web exec vitest run <paths> --maxWorkers=8`), plus `pnpm --dir web exec tsc -b` and Biome on the touched files (`pnpm exec biome check <paths>` from the repo root). The full `just check` runs once at the end of the plan on the heavy-run host, not in the phases.

---

## P1 — Snippets without keys in code

**Goal:** the snippet tabs set the key and URL through the environment and never put the key in source code (D-FR-4).

**Edit:** `web/src/components/onboarding/snippets.ts`, `web/src/components/onboarding/snippet-tabs.tsx`, `web/src/components/onboarding/onboarding.test.ts`, `web/src/components/secret-dialog.test.tsx`.

### Contracts

`snippets.ts` becomes exactly the following. `API_KEY_ASK_NOTE` stays in P1 because `panel.tsx` still imports it; P4 deletes it with that import.

```ts
export const PLACEHOLDER_KEY = "sk-cetra-…";

export const API_KEY_NOTE = "Create a secret key in Settings → API keys";

/** Removed in P4 with its last user, `panel.tsx`. */
export const API_KEY_ASK_NOTE = "Ask a project admin for a secret key";

export const WAITING_LINE = "Waiting for the first trace…";

/** Raw OTLP/HTTP exporter settings. The endpoint is `<origin>/v1/traces`. */
export function otelSnippet(origin: string, key: string = PLACEHOLDER_KEY): string {
  return [
    `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT=${origin}/v1/traces`,
    `OTEL_EXPORTER_OTLP_TRACES_HEADERS="Authorization=Bearer ${key}"`,
    "OTEL_EXPORTER_OTLP_TRACES_PROTOCOL=http/protobuf",
  ].join("\n");
}

/** The SDKs' environment (D-FR-4): the key never goes into source code. */
export function envSnippet(origin: string, key: string = PLACEHOLDER_KEY): string {
  return [`export CETRA_API_KEY=${key}`, `export CETRA_BASE_URL=${origin}`].join("\n");
}

/** `cetra.init()` reads `CETRA_API_KEY` and `CETRA_BASE_URL`. */
export function pythonSnippet(): string {
  return ["import cetra", "", "cetra.init()  # reads CETRA_API_KEY and CETRA_BASE_URL"].join("\n");
}

/** `cetra.init()` reads the same variables as Python. */
export function typescriptSnippet(): string {
  return [
    'import * as cetra from "@cetra-ai/sdk";',
    "",
    "cetra.init(); // reads CETRA_API_KEY and CETRA_BASE_URL",
  ].join("\n");
}

/** Pass `cetra.aiTelemetry()` as the AI SDK's `experimental_telemetry`. */
export function vercelSnippet(): string {
  return [
    'import { generateText } from "ai";',
    'import * as cetra from "@cetra-ai/sdk";',
    "",
    "cetra.init(); // reads CETRA_API_KEY and CETRA_BASE_URL",
    "",
    "await generateText({",
    "  model,",
    '  prompt: "Hello",',
    "  experimental_telemetry: cetra.aiTelemetry(),",
    "});",
  ].join("\n");
}
```

`snippet-tabs.tsx`: props unchanged (`origin: string; apiKey?: string` defaulting to `PLACEHOLDER_KEY`). The tab list:

```ts
const TABS = [
  { id: "otel", label: "OTel env vars", env: otelSnippet, code: undefined },
  { id: "python", label: "Python", env: envSnippet, code: pythonSnippet },
  { id: "typescript", label: "TypeScript", env: envSnippet, code: typescriptSnippet },
  { id: "vercel", label: "Vercel AI SDK", env: envSnippet, code: vercelSnippet },
] as const;
```

### Steps

1. Replace `snippets.ts` with the contract above.
2. In `snippet-tabs.tsx`, keep `Tabs defaultValue="otel"` and the triggers. Each `TabsContent` renders a `flex flex-col gap-2` holding:
   - the env block: the existing bordered block (`relative rounded-md border bg-muted/40`, the `pre` with `font-mono text-caption whitespace-pre`, the `CopyButton` top right) showing `tab.env(origin, apiKey)`. Its `CopyButton` label: `tab.label` for the OTel tab (so its button stays "Copy OTel env vars"), `` `${tab.label} environment` `` for the others.
   - for tabs with `code`: a second identical block showing `tab.code()`, `CopyButton` label `` `${tab.label} code` ``.
   Extract the block into a local `function SnippetBlock({ value, label }: { value: string; label: string })` in the same file (two callers).
3. `onboarding.test.ts`: update the snippet tests (the `state.ts` tests stay as they are); drop `API_KEY_ASK_NOTE` from its import and its assertion (P4 deletes the constant).
4. `secret-dialog.test.tsx` "shows snippets for a secret key": keep it (the OTel tab still holds `Authorization=Bearer <key>`), and add the assertion below.

### Tests

`onboarding.test.ts` (replace the three snippet tests):
- `builds the OTel endpoint from the origin`: unchanged assertions.
- `sets the SDK key and URL through the environment`: `envSnippet(ORIGIN)` is exactly `"export CETRA_API_KEY=sk-cetra-…\nexport CETRA_BASE_URL=https://cetra.example"`; `envSnippet(ORIGIN, key)` contains `export CETRA_API_KEY=${key}`.
- `keeps the key out of the code`: for each of `pythonSnippet()`, `typescriptSnippet()`, `vercelSnippet()`: does not contain `sk-cetra`, contains `CETRA_API_KEY` and `CETRA_BASE_URL`; `pythonSnippet()` contains `cetra.init()`; `typescriptSnippet()` contains `cetra.init();`; `vercelSnippet()` contains `experimental_telemetry: cetra.aiTelemetry()`.
- `fills a real key into the env lines only`: `otelSnippet(ORIGIN, key)` contains `Authorization=Bearer ${key}`; `envSnippet(ORIGIN, key)` contains the key; `PLACEHOLDER_KEY` is `"sk-cetra-…"`; `API_KEY_NOTE` is `"Create a secret key in Settings → API keys"`.

`secret-dialog.test.tsx`, in "shows snippets for a secret key" (make the test `async`): after clicking the "Python" tab (`user.click(screen.getByRole("tab", { name: "Python" }))`), the dialog has text `export CETRA_API_KEY=${SK_SECRET}` and `cetra.init()`, and buttons "Copy Python environment" and "Copy Python code". (The test's `setup()` returns `user`; use it.)

**Done when:** `pnpm --dir web exec vitest run src/components/onboarding src/components/secret-dialog.test.tsx src/routes/setup --maxWorkers=8` passes, `pnpm --dir web exec tsc -b` passes, Biome passes on the touched files. (`routes/setup` tests still pass: they read the key field and the waiting line, not the snippet text.)

**Commit:** `Keep the key out of code in the first-run snippets`

---

## P2 — The agent prompt for the first screen

**Goal:** the web builds the `init` command and the agent prompt that runs it (D-FR-3 amendment, option D).

**Edit:** `web/src/components/onboarding/agent-prompt.ts` (new), `web/src/components/onboarding/agent-prompt.test.ts` (new), `website/src/content/docs/docs/get-started/coding-agent.mdx`.

### Contracts

`web/src/components/onboarding/agent-prompt.ts` (new), exactly:

```ts
/** The first screen's command (D-FR-3). `origin` is the browser's origin. */
export function initCommand(origin: string, org: string, project: string): string {
  return `npx @cetra-ai/cli@latest init --url ${origin} --project ${org}/${project}`;
}

/**
 * The prompt the first screen copies (D-FR-3 amendment): the agent runs `init`, the user approves it
 * in the browser, and the agent follows the prompt `init` prints (`node-cli/src/prompt.ts`), which
 * alone knows the env file, the skill and the traces URL. It never contains a key.
 */
export function firstScreenPrompt(origin: string, org: string, project: string): string {
  return [
    "Add cetra tracing to this app.",
    "",
    "1. Run this in the app's directory:",
    `   ${initCommand(origin, org, project)}`,
    "   It waits until I approve it in my browser, for up to 15 minutes: run it in the background or with a long timeout, and read its output. If no browser page opened, give me the URL and the code it prints.",
    "2. When it ends, it prints a prompt for you. Follow it.",
    "",
    "Never paste the API key into code or chat.",
  ].join("\n");
}
```

### Steps

1. Create the file as above (no imports).
2. `website/src/content/docs/docs/get-started/coding-agent.mdx`: after § The prompt (before § Self-hosted), add a section (the outer `~~~~` fence and the 3-space indent of every line are the plan's, not the page's: in the page the heading starts at column 0, and the prompt's own lines keep only their own leading spaces, so the block equals `firstScreenPrompt("<SERVER_URL>", "<ORG>", "<PROJECT>")` exactly):
   ~~~~md
   ## From the app

   A project with no traces shows **Copy prompt for your coding agent** on its traces page. That prompt asks the agent to run `init` for you, with the server and the project filled in, and then to follow the prompt that `init` prints:

   ```text
   Add cetra tracing to this app.

   1. Run this in the app's directory:
      npx @cetra-ai/cli@latest init --url <SERVER_URL> --project <ORG>/<PROJECT>
      It waits until I approve it in my browser, for up to 15 minutes: run it in the background or with a long timeout, and read its output. If no browser page opened, give me the URL and the code it prints.
   2. When it ends, it prints a prompt for you. Follow it.

   Never paste the API key into code or chat.
   ```

   You approve the sign-in in your browser; the agent does the rest. The prompt holds no key.
   ~~~~
   The `text` fence needs no marker: `check-samples.mjs` does not check `text` blocks (the page's existing `text` block has none).

### Tests

`agent-prompt.test.ts` (new), with `ORIGIN = "https://cell.example"`, org `acme`, project `support-bot`:
- `builds the init command`: `initCommand(ORIGIN, "acme", "support-bot")` is `"npx @cetra-ai/cli@latest init --url https://cell.example --project acme/support-bot"`.
- `has the agent run init and follow its prompt`: the prompt's lines: line 0 `"Add cetra tracing to this app."`, line 2 `"1. Run this in the app's directory:"`, line 3 `"   npx @cetra-ai/cli@latest init --url https://cell.example --project acme/support-bot"`, line 5 `"2. When it ends, it prints a prompt for you. Follow it."`, last line `"Never paste the API key into code or chat."`.
- `never contains a key`: the prompt does not match `/sk-cetra-/` and does not contain `CETRA_API_KEY=`.
- `is the prompt the coding-agent page shows`: read `website/src/content/docs/docs/get-started/coding-agent.mdx` with `readFileSync(fileURLToPath(new URL("../../../../website/src/content/docs/docs/get-started/coding-agent.mdx", import.meta.url)), "utf8")` (as `node-cli/src/prompt.test.ts` reads `SKILL.md`; put `// @ts-expect-error node builtin, available under Vitest` above each `node:` import, as `web/src/test/contrast.test.ts:3-7` does); its § From the app `text` block, with the page's indentation (none inside the page), equals `firstScreenPrompt("<SERVER_URL>", "<ORG>", "<PROJECT>")`: assert `page.includes(`\`\`\`text\n${firstScreenPrompt("<SERVER_URL>", "<ORG>", "<PROJECT>")}\n\`\`\``)` (a template literal: Biome's `useTemplate`).

**Done when:** `pnpm --dir web exec vitest run src/components/onboarding/agent-prompt.test.ts --maxWorkers=8` and `pnpm --dir web exec tsc -b` pass; Biome passes on the touched files.

**Commit:** `Add the first screen's agent prompt`

---

## P3 — The first-screen components

**Goal:** a `FirstScreen` component with the Connect and Demo columns, and the key in place, tested on its own.

**Edit:** `web/src/components/onboarding/first-screen.tsx` (new), `web/src/components/onboarding/key-in-place.tsx` (new), `web/src/components/onboarding/first-screen.test.tsx` (new), `web/src/lib/demo-org.ts`.

### Contracts

`web/src/lib/demo-org.ts`, after `DEMO_ORG_SLUG`:

```ts
/** The Demo org project the first screen opens (D-FR-3): the mocks' `support-bot`. */
export const DEMO_PROJECT_SLUG = "support-bot";
```

`first-screen.tsx`:

```tsx
export const MIGRATION_LINKS = [
  { label: "Switching from Langfuse", href: "https://cetra.sh/docs/integrations/from-langfuse/" },
  { label: "Switching from Laminar", href: "https://cetra.sh/docs/integrations/from-laminar/" },
] as const;

/** D-FR-3's first screen: Connect your app, and Explore the Demo org when `demo` is true. */
export function FirstScreen(props: {
  origin: string;
  org: string;
  project: string;
  projectName: string;
  /** Project admin or above: may approve `init` and create keys. */
  canConnect: boolean;
  /** `demoOrgEnabled()`; a prop so tests can show the column. */
  demo: boolean;
  /** The setup screen's new key: leads the column, fills the snippets, and replaces the key area. */
  secret?: string;
  /** A key created by the key area, held by the caller so it outlives this component. */
  createdKey?: string;
  /** Called with the secret when the key area creates a key. Omitted with `secret`. */
  onKeyCreated?: (secret: string) => void;
})
```

`key-in-place.tsx`:

```tsx
/** D-FR-4: the key area of Manual setup, for project admins. Calls `onCreated` with a key it creates. */
export function KeyInPlace(props: {
  org: string;
  project: string;
  /** The key it created earlier, held by the caller. Shown instead of the button. */
  created: string | undefined;
  onCreated: (secret: string) => void;
})

/** A secret key that is neither revoked (the list omits those) nor expired. */
export function hasActiveKey(keys: Schema<"ApiKey">[], now: number): boolean;

/** The read-only key field, its copy button and the one-time line (shared with the setup secret). */
export function SecretKeyField({ secret }: { secret: string });
```

No return type annotations on the components (`@types/react` 19 has no global `JSX`); the signatures above show the props only.

### Steps

`first-screen.tsx`, `FirstScreen`:
1. Root: `<div className={demo ? "grid gap-8 md:grid-cols-2" : "grid gap-8"}>` containing `ConnectColumn` and, when `demo`, `DemoColumn` (both local functions).
2. `ConnectColumn` is a `<section aria-labelledby="first-screen-connect" className="flex min-w-0 flex-col gap-4">`:
   1. `<h2 id="first-screen-connect" className="text-body font-medium">Connect your app</h2>` (h2: the setup screen's title is the h1, the traces page's "Send your first trace" an h2 beside it).
   2. `<p className="text-body text-muted-foreground">Project: <span className="font-medium text-foreground">{projectName}</span></p>`.
   3. When `secret` is set: `<SecretKeyField secret={secret} />`.
   4. When `canConnect`:
      - `<p className="text-body">Run this in your app's directory. It signs you in, creates a key and writes it to .env.</p>`
      - a command block, the same markup as P1's `SnippetBlock` (bordered `pre` and a top-right `CopyButton`) with value `initCommand(origin, org, project)` and `CopyButton` label `"init command"` (button name "Copy init command"). Do not import `SnippetBlock` (it is local to `snippet-tabs.tsx`); write the markup here.
      - `<PromptButton value={firstScreenPrompt(origin, org, project)} />`: a local component, a `Button variant="outline" className="w-fit"` with text "Copy prompt for your coding agent" and a lucide `Bot` icon (`aria-hidden`); on click `navigator.clipboard.writeText(value)`; on success the icon becomes `Check` for 1.5 s (copy `CopyButton`'s effect pattern); a rejected write is ignored. Its accessible name stays "Copy prompt for your coding agent".
      - `<p className="text-caption text-muted-foreground">The agent runs the command, you approve it in your browser, and it adds tracing to your app.</p>`
   5. When not `canConnect`: `<p className="text-body">Ask a project admin to connect the app.</p>`.
   6. The migration links: `<ul className="flex flex-col gap-1 text-body">` with one `<li><a href target="_blank" rel="noopener noreferrer" className="underline underline-offset-4">{label}</a></li>` per `MIGRATION_LINKS` entry.
   7. Manual setup: `<details className="group rounded-md border" open={createdKey !== undefined || undefined}>` (open on mount when a key was created, so a remounted screen shows it; `undefined` leaves the element uncontrolled) with `<summary className="cursor-pointer px-3 py-2 text-body font-medium">Manual setup</summary>` and a body `<div className="flex flex-col gap-3 px-3 pb-3">`:
      - when `canConnect && secret === undefined && onKeyCreated !== undefined`: `<KeyInPlace org={org} project={project} created={createdKey} onCreated={onKeyCreated} />`;
      - `<SnippetTabs origin={origin} apiKey={secret ?? createdKey ?? PLACEHOLDER_KEY} />`.
3. `DemoColumn` is a `<section aria-labelledby="first-screen-demo" className="flex min-w-0 flex-col gap-4 md:border-l md:pl-8">`: `<h2 id="first-screen-demo" className="text-body font-medium">Explore the Demo org</h2>`, `<p className="text-body text-muted-foreground">Browse a sample support bot: its traces, sessions, scores and dashboards. Nothing you do there touches your project.</p>`, and `<Button asChild variant="outline" className="w-fit"><Link to="/$org/$project/traces" params={{ org: DEMO_ORG_SLUG, project: DEMO_PROJECT_SLUG }}>Open the Demo org</Link></Button>`.

`key-in-place.tsx`:
1. `hasActiveKey(keys, now)`: `keys.some((key) => key.kind === "secret" && (key.expires_at === undefined || Date.parse(key.expires_at) > now))`.
2. `SecretKeyField`: the markup of today's `first-trace.tsx` key block, moved here: a `TextField id="first-run-secret" label="Secret key" value={secret} onChange={() => {}} readOnly` beside `<CopyButton value={secret} label="secret key" />`, then `<p className="text-body text-muted-foreground">Copy it now. You won't see it again.</p>`.
3. `KeyInPlace`:
   1. (no local key state: `created` comes from the caller).
   2. `const keys = $api.useInfiniteQuery("get", "/api/v1/projects/{project}/api-keys", apiKeysInit(org, project), { pageParamName: "cursor", initialPageParam: null, getNextPageParam: (page) => page.next_cursor ?? undefined })` — the same call as `routes/$org/$project/settings/api-keys.tsx:175` and `components/settings/settings-home.tsx:92` (INFINITE): openapi-react-query gives a plain `useQuery` with these arguments the same cache key, and the two shapes (one page vs `{ pages, pageParams }`) would break whichever screen reads second. Read the first page only: `const listed = keys.data?.pages[0]?.data ?? [];` (never call `fetchNextPage`).
   3. `const create = $api.useMutation("post", "/api/v1/projects/{project}/api-keys", { gcTime: 0, onSuccess: (response) => { onCreated(response.secret); create.reset(); void queryClient.invalidateQueries({ queryKey: apiKeysKey(org, project) }); } })` — `onSuccess` in the hook options (not in `mutate`), as `setup/index.tsx` does with its `setup` mutation; `queryClient` from `useQueryClient()`.
   4. Render, first match wins:
      - `created !== undefined` → `<SecretKeyField secret={created} />`.
      - `keys.isPending` → `null`.
      - `keys.isError` → `<p className="text-body text-muted-foreground"><Link to="/$org/$project/settings/api-keys" params={{ org, project }} className="underline underline-offset-4">{API_KEY_NOTE}</Link></p>`.
      - `hasActiveKey(listed, Date.now())` → `<p className="text-body text-muted-foreground">This project has a key; it was shown once. Create another in <Link … same link …>Settings → API keys</Link></p>`.
      - otherwise → a `flex flex-col gap-2` with `<Button type="button" className="w-fit" disabled={create.isPending} onClick={…}>Create a secret key</Button>` and `<FormError message={…} />`. The click calls `create.mutate({ params: { path: { project: projectRef(org, project) } }, body: { kind: "secret", name: "First run", scopes: ["ingest"] } })`. The message: none while `create.error` is null; `"Only project admins can create keys."` when `problemOf(create.error)?.status === 403`; else `problemMessage(create.error, "Could not create the key.")`.

### Tests

`first-screen.test.tsx` renders `FirstScreen` with a local `renderInProject`-style helper copied from `web/src/components/datasets/datasets-empty.test.tsx` (a `QueryClient` with `retry: false`, a root route whose component renders the UI, `createRouter` with `createMemoryHistory`, `await router.load()`, `userEvent.setup()`); `FirstScreen` reads no project context, so drop the `ProjectProvider`, and return the `queryClient` too (the key test reads its mutation cache). `userEvent.setup()` replaces `navigator.clipboard`, so stub the clipboard (as `index.test.tsx::stubClipboard` does, copied locally) **after** the helper returns. For the key tests, render through a small local `Harness` that holds `const [created, setCreated] = useState<string>()` and passes `createdKey={created} onKeyCreated={setCreated}`, as the traces page will. Match sentence fragments with a regex or `{ exact: false }`. Mock endpoints with `server.use` only. Use `{ origin: "https://cell.example", org: "acme", project: "support-bot", projectName: "Support bot" }`.

- `shows the command and the prompt to project admins`: `canConnect`, `demo: false`. The text `npx @cetra-ai/cli@latest init --url https://cell.example --project acme/support-bot` is shown; clicking "Copy init command" writes it; clicking "Copy prompt for your coding agent" writes `firstScreenPrompt("https://cell.example", "acme", "support-bot")`. 
- `shows the project's name`: "Project:" and "Support bot".
- `links to the migration pages`: links "Switching from Langfuse" and "Switching from Laminar" with the two hrefs and `target="_blank"`.
- `hides the Demo column where the Demo org is off`: `demo: false` → no heading "Explore the Demo org".
- `opens the Demo org's support-bot project`: `demo: true` → the heading, and the link "Open the Demo org" has href `/demo/support-bot/traces`.
- `asks members to get an admin`: `canConnect: false` → "Ask a project admin to connect the app." shown; no "Copy init command", no "Copy prompt for your coding agent", no "Create a secret key"; after opening "Manual setup" (click the summary), the OTel tab holds `Bearer sk-cetra-…`; no request to `/api-keys` was made (record requests in a `server.use` handler and assert none).
- `creates an ingest-only key in place`: `server.use` a list handler that answers `{ data: [], next_cursor: null }` until the create has been called and `fixtures/api/static/api-keys.json` after (a closure flag set by the create handler), and a create handler → 201 with `fixtures/api/static/api-key-created.json` (import it), recording its body. Open Manual setup, click "Create a secret key": the body is `{ kind: "secret", name: "First run", scopes: ["ingest"] }`; the "Secret key" field holds `sk-cetra-EXAMPLE0EXAMPLE0EXAMPLE0EXAMPLE0`; wait until the list handler has answered the fixture at least once (count its calls after the flag), then the field is still shown and no "Create a secret key" button is shown; the OTel tab holds `Bearer sk-cetra-EXAMPLE0…`; the mutation cache does not contain `sk-cetra-EXAMPLE0` (same `cached()` check as `workspace.test.tsx`).
- `says when the project already has a key`: default mocks (the list holds an active secret key) → text matching `/This project has a key; it was shown once\./` and the link "Settings → API keys" to `/acme/support-bot/settings/api-keys`; no "Create a secret key".
- `offers the button when the only keys are public or expired`: list → one public key and one secret key with `expires_at` in the past → "Create a secret key".
- `explains a refused creation`: list → `{ data: [], next_cursor: null }`, create → `problemResponse(403, "forbidden")` (from `@/test/problem`; `isProblem` needs a `code`) → after clicking "Create a secret key", "Only project admins can create keys.".
- `links to Settings when the keys cannot be listed`: list → 500 → link "Create a secret key in Settings → API keys".
- `leads with the setup key and offers no key button`: `secret` set, `canConnect` → the "Secret key" field holds it before the command in document order (`compareDocumentPosition`), no "Create a secret key", no request to `/api-keys`, and the OTel tab (after opening Manual setup) holds it.
- `hasActiveKey` unit cases: empty → false; secret without `expires_at` → true; secret expiring in the future → true; expired secret → false; public only → false.

**Done when:** `pnpm --dir web exec vitest run src/components/onboarding --maxWorkers=8` and `pnpm --dir web exec tsc -b` pass; Biome passes on the touched files.

**Commit:** `Add the first screen's Connect and Demo columns`

---

## P4 — Wire the first screen into the traces page and the setup

**Goal:** the empty traces page and both setup paths show the first screen.

**Edit:** `web/src/routes/$org/$project/traces/index.tsx`, `web/src/components/onboarding/panel.tsx`, `web/src/components/onboarding/panel.test.tsx` (new), `web/src/components/onboarding/first-trace.tsx`, `web/src/components/auth/auth-layout.tsx`, `web/src/components/onboarding/snippets.ts` (only to delete `API_KEY_ASK_NOTE`), `web/src/routes/$org/$project/traces/index.test.tsx`, `web/src/routes/setup/index.test.tsx`, `web/src/routes/setup/workspace.test.tsx`.

### Steps

1. `traces/index.tsx`, `TracesPage`: add `const [firstRunKey, setFirstRunKey] = useState<{ ref: string; secret: string }>();` and render `<OnboardingPanel origin={window.location.origin} createdKey={firstRunKey?.ref === ref ? firstRunKey.secret : undefined} onKeyCreated={(secret) => { setFirstRunKey({ ref, secret }); }} />` in the `onboarding` branch (near line 781), where `ref` is added to the existing `const { org, project, data } = useProject();` (line 122; `ProjectContextValue.ref` is `<org>/<project>`). Nothing else in the route changes.
   `panel.tsx`: the export becomes `OnboardingPanel({ origin, createdKey, onKeyCreated }: { origin: string; createdKey: string | undefined; onKeyCreated: (secret: string) => void })`. Body: `const { org, project, data } = useProject();` then
   ```tsx
   <div className="mx-auto flex w-full max-w-5xl flex-col gap-6 px-4 py-10">
     <div className="flex flex-col gap-1">
       <h2 className="text-title font-medium">Send your first trace</h2>
       <p className="text-body text-muted-foreground">{WAITING_LINE}</p>
     </div>
     <FirstScreen origin={origin} org={org} project={project} projectName={data.name}
       canConnect={atLeast(data.role, "admin")} demo={demoOrgEnabled()}
       createdKey={createdKey} onKeyCreated={onKeyCreated} />
   </div>
   ```
   Before that return, when `isDemoOrg(org)` (`@/lib/demo-org`), return the Demo note instead:
   ```tsx
   <div className="mx-auto flex w-full max-w-2xl flex-col gap-2 px-4 py-10">
     <h2 className="text-title font-medium">No traces in this project</h2>
     <p className="text-body text-muted-foreground">
       Projects in the Demo org hold sample data and can't receive traces. Connect your app from one of your own projects.
     </p>
     {own ? (
       <Link to="/$org" params={{ org: own.slug }} className="w-fit text-body underline underline-offset-4">
         Go to {own.name}
       </Link>
     ) : null}
   </div>
   ```
   where `const { data: me } = useQuery(meQuery);` (`@/api/queries`; `useQuery`, not suspense: the link is optional) and `const own = me?.orgs.find((org) => !isDemoOrg(org.slug));`. Hooks must run unconditionally: call `useQuery(meQuery)` at the top of `OnboardingPanel` for both branches. The Demo note takes no `createdKey`.
   Delete `ApiKeyNote` and the now-unused imports. Then delete `API_KEY_ASK_NOTE` from `snippets.ts` (grep: no other user).
2. `auth-layout.tsx`: `"wide"` maps to `max-w-5xl` instead of `max-w-2xl` (its only user is `first-trace.tsx`; `narrow` unchanged).
3. `first-trace.tsx`, `FirstTraceScreen` (props unchanged): `AuthLayout width="wide" title="Send your first trace"` with no `description`; children, in order: `<FirstScreen origin={window.location.origin} org={org} project={project} projectName={projectName} canConnect secret={secret} demo={demoOrgEnabled()} />`, the received / waiting status (unchanged), and the "Go to project" button (unchanged). Delete the old key block and the `SnippetTabs` call (both now inside `FirstScreen`) and unused imports.
4. `traces/index.test.tsx`: replace the three onboarding-content tests (lines ~682–728: "shows onboarding snippets…", "links admins to the API keys page from onboarding", "asks members to get a key from an admin") with the route-level tests below. The other tests that find or rule out the "OTel env vars" tab keep working unchanged: content inside a closed `<details>` stays in jsdom's accessibility tree (checked with the repo's jsdom). Do not change them.
5. `setup/index.test.tsx` and `workspace.test.tsx`: the existing assertions keep working (heading "Send your first trace", the "Secret key" field, "Go to project", the waiting line). Add the tests below.

### Tests

`traces/index.test.tsx`:
- `shows the first screen when the project has no traces`: empty list → heading "Send your first trace", "Waiting for the first trace…", heading "Connect your app", the text `npx @cetra-ai/cli@latest init --url ${window.location.origin} --project acme/support-bot`; no heading "Explore the Demo org" (the Demo org is off in tests).
- `copies the OTel snippet from Manual setup`: open "Manual setup", click "Copy OTel env vars" → `otelSnippet(window.location.origin)` written (the default mocks have an active key, so the placeholder is used).
- `asks members to get an admin to connect the app`: project `role: "member"` → "Ask a project admin to connect the app."; no "Copy init command".
- `keeps a created key while the probe refetches`: `server.use` the traces list (and so the probe, same endpoint) empty, the api-keys list empty, the create → 201 `api-key-created.json`. Wait for `await screen.findByRole("heading", { name: "Connect your app" })`, open "Manual setup", `await user.click(await screen.findByRole("button", { name: "Create a secret key" }))`; the "Secret key" field holds the secret. Then make the traces handler wait on a promise the test controls (`let release!: () => void; const gate = new Promise<void>((resolve) => { release = resolve; });` and `await gate` in the handler before answering empty), call `void queryClient.invalidateQueries({ queryKey: traceProbeOptions("acme", "support-bot").queryKey })` (`renderApp` returns `queryClient`; import `traceProbeOptions` from `@/components/data-table/use-infinite-list`), and assert the panel unmounted: `await screen.findByRole("status", { name: "Loading traces" })` and no heading "Connect your app". Then `release()`; after `await screen.findByRole("heading", { name: "Connect your app" })`, the "Secret key" field still holds the secret and the Manual setup `<details>` (`screen.getByText("Manual setup").closest("details")`) has the `open` attribute (it reopens itself when a key was created, P3).

`panel.test.tsx` (new), with a `renderInProject(ui, org)` helper copied from `web/src/components/datasets/datasets-empty.test.tsx` and given an `org` parameter (its `ProjectProvider` with that org, project `playground`, `data: { ...projectFixture, slug: "playground", name: "Playground", role: "owner" }` (the JSON's `role` is a `string`; `Schema<"Project">.role` is the `OrgRole` union)). Wait for `/api/auth/me` before asserting: use `findBy…` for the link, and for the no-link case count the `me` handler's calls and `waitFor` one before asserting the absence:
- `explains that Demo org projects cannot receive traces`: `<OnboardingPanel origin="https://cell.example" createdKey={undefined} onKeyCreated={vi.fn()} />` → text matching `/Projects in the Demo org hold sample data/`; the link "Go to Acme" with href `/acme` (the default `me` mock lists `acme`); no heading "Connect your app", no text `npx @cetra-ai/cli`, no tab "OTel env vars".
- `leaves the link out when the user has no org of their own`: `server.use` `GET /api/auth/me` → the `me.json` fixture with `orgs: []` → the note, and no link "Go to".
- `shows the first screen outside the Demo org`: org `acme` → heading "Connect your app".

`setup/index.test.tsx`:
- in "creates the admin, the org and the project, then shows the key", add: the heading "Connect your app", text matching `/--project acme\/support-bot/`, and no button "Create a secret key".

`workspace.test.tsx`:
- in "creates the org with its project and a secret key, then shows the key", add the same three assertions.

**Done when:** `pnpm --dir web exec vitest run src/components/onboarding src/routes/setup 'src/routes/$org/$project/traces' src/components/secret-dialog.test.tsx src/test --maxWorkers=8`, `pnpm --dir web exec tsc -b` and `pnpm --dir web run build` pass; Biome passes on the touched files. By hand (optional, `just web-dev`): open a project with no trace in the mocks to check the layout.

**Commit:** `Show the two-path first screen on empty projects and after setup`

---

## P5 — Decisions, spec, docs, changelog, roadmap

**Goal:** the design doc, decisions, spec 11, the docs site, the changelog and the roadmap describe M3.

**Edit:** `docs/plans/first-run/README.md`, `docs/mvp-decisions.md`, `docs/spec/08-auth.md`, `docs/spec/11-ui.md`, `docs/roadmap.md`, `CHANGELOG.md`, `website/src/content/docs/docs/tracing/traces.mdx`, `website/src/content/docs/docs/get-started/run-cetra.mdx`.

### Steps

1. `README.md`:
   - In D-FR-3's decision cell, after `a "Copy prompt for your coding agent" button;`, insert: `its prompt has the agent run that same command itself (in the background or with a long timeout, passing on the printed sign-in URL and code when no browser page opened), so the user's only step is the browser approval, then follow the prompt \`init\` prints, which alone knows the env file it wrote, whether it installed the skill and the traces URL; the copied prompt repeats none of \`init\`'s steps and never contains a key (amended 2026-12-03: the user's answer to the open question, and the coordinator's choice of the prompt's text);`.
   - In D-FR-3's decision cell, after the sentence that ends `where the Demo org is off (the mock builds, D-C-35), the screen has the Connect column only.`, insert: `Inside the Demo org, an empty project shows a note instead ("Projects in the Demo org hold sample data and can't receive traces. Connect your app from one of your own projects.") with a link to the first org of the user's that is not the Demo org, when there is one, and nothing else of the first screen (amended 2026-12-03).`
   - In D-FR-3's rejected-alternatives cell, insert before the row's closing ` |`: ` Inside the Demo org: the plain empty list (it explains nothing), or the normal first screen (its command, prompt and key would target the reserved \`demo\` slug or the mock layer).`
   - In D-FR-3's rejected-alternatives cell, also insert before the row's closing ` |`: ` For the prompt: giving the prompt \`init\` prints, which assumes \`init\` has run (one more step for the user); repeating \`init\`'s steps in the web, shared from \`node-cli/src/prompt.ts\` or copied with a test comparing the copies (the web would fill in the env file, the skill and the traces URL that only \`init\` knows, wrong when \`init\` runs with other flags); separate wording of the same steps (a second text to keep correct by hand).`
   - § Milestones, M3 "Depends on": replace `, and the open question answered before its plan` with nothing (keep `M1 (both change \`/setup/workspace\`'s screens)`).
   - § Open questions: replace the numbered item with `None.`
2. `mvp-decisions.md`: in the D-L-3 row (grep `| D-L-3 |`), insert before the row's closing ` |`: ` Amended by D-FR-3 and D-FR-4 (the setup's "Send your first trace" screen is the first screen; its snippets set the key through the environment).` In § Track FR, after the `D-FR-2` row, add these rows exactly (D-FR-6 shipped with M2 without its row; D-FR-5 waits for M3b):
   ```md
   | D-FR-3 | The first screen | **The project's empty traces page, and the setup's "Send your first trace", show two equal columns: Connect your app and Explore the Demo org.** Connect your app shows the project's name, `npx @cetra-ai/cli@latest init --url <origin> --project <org>/<project>`, "Copy prompt for your coding agent" (a prompt that has the agent run that command, with one browser approval by the user, then follow the prompt `init` prints; it never holds a key), the links to the Langfuse and Laminar migration guides, and a folded Manual setup with the key in place (D-FR-4) and the snippets. Members below project admin see "Ask a project admin to connect the app" instead of the command, the prompt and the key button. On the setup screen the new key leads the column. Explore the Demo org opens the Demo org's `support-bot` project, and is absent where the Demo org is off. Inside the Demo org, an empty project shows a note that its projects hold sample data and cannot receive traces, with a link to the user's first own org. The inline name and slug form and the Rename link are M3b (D-FR-6). Amends D-L-3. Rejected: opening the Demo org by default; snippets first; repeating `init`'s steps in the web's prompt (the web cannot know the env file, the skill or the traces URL that `init` fills in); the normal first screen inside the Demo org. |
   | D-FR-4 | The key in place | **Manual setup creates the key on the page.** While the project has no active secret key (not revoked, not expired), project admins see "Create a secret key": an ingest-only key named "First run", shown once with a copy button. Otherwise "This project has a key; it was shown once. Create another in Settings → API keys". The snippets set the key only through the environment (`OTEL_EXPORTER_OTLP_*`, or `CETRA_API_KEY` and `CETRA_BASE_URL` above code that calls `init()`), here, on the setup screen and in the Settings key dialog. Amends D-L-3. Rejected: the Settings link as the only way; a key with full scopes; the key in source code. |
   | D-FR-6 | A project's slug can change until a key exists | **While no API key was ever created for the project (secret or public, revoked included), a project admin can change its slug**; the check and the change are one `meta.db` write. `slug_changeable` on the single-project read tells the UI, for project admins and above. The change is audited as its own action, and the UI moves to the new URL. Afterwards the slug is fixed. Rejected: keeping `default` forever; a naming step before the first screen; "no trace stored" as the condition. |
   ```
3. `spec/11-ui.md`:
   - Line 10 (the `/setup` route line): replace `then the "Send your first trace" screen (D-L-3)` with `then the "Send your first trace" screen: the first screen with the new key leading its Connect column (D-L-3, D-FR-3)`.
   - Line 113 (Empty state): replace `onboarding snippets (OTel env vars, Python, TS, Vercel AI SDK) with the project's key prefix, shown when` with `the first screen (D-FR-3), shown when`, and append right after the sentence that ends `does onboarding show, and it polls the list every 5 s.` (before `Otherwise the list is empty`): `The first screen has two columns from the \`md\` breakpoint, Connect your app and Explore the Demo org (the second only where the Demo org is on, D-C-35). Connect your app shows the project's name; for project admins and above, \`npx @cetra-ai/cli@latest init --url <origin> --project <org>/<project>\` with a copy button and "Copy prompt for your coding agent" (a prompt that runs that command, then \`init\`'s own steps; never a key); for other roles, "Ask a project admin to connect the app."; the links "Switching from Langfuse" and "Switching from Laminar"; and a folded "Manual setup": for project admins, "Create a secret key" (an ingest-only key named "First run", shown once in a key field) while the project has no active secret key, else "This project has a key; it was shown once. Create another in Settings → API keys"; then the snippet tabs (OTel env vars, Python, TypeScript, Vercel AI SDK), which set the key only in env lines (\`OTEL_EXPORTER_OTLP_*\`, or \`export CETRA_API_KEY\` and \`CETRA_BASE_URL\` above code that calls \`init()\`), with the placeholder \`sk-cetra-…\` until a key is created (D-FR-4). The Settings key dialog shows the same tabs. Explore the Demo org has a short description and "Open the Demo org", which opens the Demo org's \`support-bot\` traces. Inside the Demo org, an empty project shows instead "No traces in this project", a note that Demo org projects hold sample data and can't receive traces, and a link to the user's first own org when \`me\` lists one.`
3b. `spec/08-auth.md` line 5: replace `An API key is shown at the end with copy-paste OTel/SDK snippets.` with `An API key is shown at the end, on the first screen (spec 11, D-FR-3): the key, the \`init\` command and agent prompt, and snippets that set the key through the environment.`
4. `roadmap.md`, the FR row: the plan column becomes ``[`plans/first-run/`](plans/first-run/): design README (M1–M3b), `m1-plan.md`, `m2-plan.md`, `m3-first-screen.md` and `first-trace.md` (M4)``; the status column becomes `Design merged; **M1** and **M2** merged; **M3** (the first screen) in review`.
5. `CHANGELOG.md` § `[Unreleased]` § `Added`, a line: `- A project with no traces opens on a first screen with two paths: connect your app with \`npx @cetra-ai/cli@latest init\` or a prompt for your coding agent, or explore the Demo org. Project admins can create an ingest-only key there, and the links for switching from Langfuse or Laminar are on it.` § `Changed` (create the subsection after `Added` if absent, in the file's order): `- The snippets on the empty traces page, the setup screen and the API key dialog set the key through environment variables and no longer put it in code.`
6. `traces.mdx`: replace `A project with no traces shows setup snippets until the first trace arrives.` with: `A project with no traces shows its first screen until the first trace arrives. **Connect your app** gives the \`npx @cetra-ai/cli@latest init\` command for this project, a **Copy prompt for your coding agent** button whose prompt has the agent run that command and add tracing, the [Langfuse](/docs/integrations/from-langfuse/) and [Laminar](/docs/integrations/from-laminar/) migration guides, and **Manual setup**: a **Create a secret key** button, while the project has no key, and snippets that read the key from environment variables. Creating a key and running \`init\` need the project admin role. Beside it, or below it on a narrow screen, **Explore the Demo org** opens a sample project.`
7. `run-cetra.mdx` § First start: after the sentence that ends `organization and project.`, add: `The next screen shows the project's new secret key once, the \`init\` command and the prompt for your coding agent ([Set up with your coding agent](/docs/get-started/coding-agent/)), and snippets for the SDKs and OpenTelemetry.`
8. (The `coding-agent.mdx` section is written in P2, with the test that checks it.)
9. Run `pnpm --dir website exec node scripts/check-terms.mjs` and `node --test` for the scripts if quick; the full `just check-docs` runs at the end.

### Tests

No code. `just check-docs` (at the end of the plan) covers the links (`/docs/integrations/from-langfuse/`, `/docs/integrations/from-laminar/`, `/docs/get-started/coding-agent/`), terms and samples.

**Done when:** the edits are made exactly as listed; `cd website && node scripts/check-terms.mjs && node scripts/check-samples.mjs` pass (if those scripts take arguments or need a build, skip and say so).

**Commit:** `Document the first screen (track FR M3)`

---

## End of plan

After P1–P5: a Sonnet code review of the branch against `origin/main`; fixes by an implementer; then `just check` once on the heavy-run host; then the PR.
