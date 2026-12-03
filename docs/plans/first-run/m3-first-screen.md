# Track FR — M3: the first screen (plan)

The project's empty traces page and the setup's "Send your first trace" screen become the two-path first screen (D-FR-3): **Connect your app** on the left (the project's name, the `init` command, the "Copy prompt for your coding agent" button, the two migration links, and a folded **Manual setup** with the key created in place, D-FR-4) and **Explore the Demo org** on the right. The snippets stop putting the key in source code: the OTel tab keeps its env lines, and the Python, TypeScript and Vercel tabs show `export CETRA_API_KEY=…` / `export CETRA_BASE_URL=…` lines, then code that calls `init()` with no key. The same snippets show in the Settings key dialog, which uses the same component. The web's agent prompt has the agent run `init` itself (D-FR-3 amendment, the user's answer of 2026-12-03), and shares its later steps with `node-cli/src/prompt.ts`.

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
- `node-cli/src/prompt.ts`, `node-cli/src/prompt.test.ts`, `node-cli/src/init.ts` (step 8 calls `agentPrompt`).
- `fixtures/api/static/api-keys.json` (one active secret key) and `fixtures/api/static/project.json` (role `owner`): the default mocks.

## What it is, and what it is not

When it is done:
- A project's traces page with no trace (the existing probe, unchanged) shows the heading "Send your first trace", the waiting line, and the first screen: two columns from the `md` breakpoint (one above the other below it), Connect your app then Explore the Demo org. Where the Demo org is off (`demoOrgEnabled()` false: the mock builds and the tests), only the Connect column shows.
- Connect your app, for project admins and above: the project's name; the command `npx @cetra-ai/cli@latest init --url <origin> --project <org>/<project>` with a copy button; "Copy prompt for your coding agent"; the links "Switching from Langfuse" and "Switching from Laminar"; a folded "Manual setup" holding the key area and the snippet tabs.
- The key area: while the project has no active secret key, a "Create a secret key" button creates one (`kind: secret`, `name: "First run"`, `scopes: ["ingest"]`) and shows it once in a key field with a copy button; the snippets then carry it. With an active key: "This project has a key; it was shown once. Create another in Settings → API keys" (the last part a link).
- Members below project admin: the project's name, "Ask a project admin to connect the app.", the migration links, and Manual setup with the snippets and the placeholder key. No command, no prompt button, no key area.
- The setup's "Send your first trace" (`/setup` and `/setup/workspace`): the same first screen in a wider card, with the key just created leading the Connect column, the command and prompt below it, no key button, and the snippets (in Manual setup) carrying the key. The waiting / received line and "Go to project" stay under it.
- The copied prompt has the agent run the command, then follows `init`'s own steps; it never contains a key.
- The snippets everywhere (first screen, setup, Settings key dialog) put the key only in env lines.

Out of scope:
- The inline name and slug form, the "Rename" link and dialog, the "creating a key fixes the slug" hint, and the `first_run.*` events (M3b).
- The first-trace moment (M4, `first-trace.md`).
- Docs screenshots (none shows the empty traces page or the setup screen; `website/scripts/check-screenshots.mjs` is unaffected).

## Decisions this plan relies on

| ID | Summary |
|---|---|
| D-FR-3 | The two-column first screen, its content and order, the members' variant, the setup variant, the Demo column hidden where the Demo org is off, shown when the probe finds no trace. |
| D-FR-3 amendment (the user, 2026-12-03) | The agent prompt has the agent run `npx @cetra-ai/cli@latest init --url <origin> --project <org>/<project>` itself; the user's only step is the browser approval. Then `init`'s own steps. No key. |
| D-FR-3 amendment (prompt text, see below) | The web's prompt and `init`'s share their steps from `node-cli/src/prompt.ts`. |
| D-FR-4 | The key in place: ingest-only, named "First run", shown once; active key = secret, not revoked, not expired; the "has a key" note; snippets set the key through the environment only; the setup screen has no button. |
| D-C-35 | The Demo org: slug `demo`, never opened by itself, off in the mock builds. |
| D-L-5 | A secret is shown once and is never left in the query or mutation cache (`gcTime: 0` and `reset()`). |

The coordinator's answer on keeping the two prompts in step (2026-12-03): **PENDING — option A assumed in this draft**: `prompt.ts` exports its steps and the numbering, the web imports them from `node-cli/src/prompt.ts` (a file with no imports) and puts its own `init` step first. One source of text; the web build already reads files outside `web/` (`vite.config.ts` reads the root `Cargo.toml`; tests import `fixtures/api`).

Choices made here from the code (no product question left):
- **"Active key".** `GET /api/v1/projects/{project}/api-keys` returns the non-revoked keys, newest first (`meta/api_keys.rs::list_api_keys`); the first screen reads its first page (`apiKeysInit`: `limit: 50`) and counts a key active when `kind === "secret"` and (`expires_at` absent or `Date.parse(expires_at) > Date.now()`). A project with more than 50 live keys whose newest 50 are all public or expired shows the button; creating one more key is harmless. When the list fails, the area shows today's link "Create a secret key in Settings → API keys".
- **The key leaves the mutation cache.** As `/setup/workspace` does, the new key is copied into component state in the mutation's `onSuccess` (hook options) and the mutation is `reset()`, with `gcTime: 0`; the list is invalidated. The key field stays while the component is mounted even after the refetched list shows the key as active.
- **Wording** not fixed by the design doc is fixed in the phases below (headings, helper lines, the Demo description).
- **The get-started docs and SDK example tests** already keep the key out of source code (`quickstart.mdx`: Python `cetra.init()` and TypeScript `init({ apiKey: process.env.CETRA_API_KEY })` after `export CETRA_API_KEY=…`; `examples.test-helpers.ts::quickStart` matches); M3 leaves them as they are. The reference pages that pass `api_key="sk-cetra-test"` are API examples, not first-run snippets, and stay.

## Versions

No new dependency.

## Phases and dependency graph

```
P1 snippets ─────┐
P2 prompt text ──┼──▶ P3 first-screen components ──▶ P4 traces page + setup wiring
P5 docs, specs, changelog, roadmap  (parallel with P1–P4)
```

| Phase | Files |
|---|---|
| P1 | `web/src/components/onboarding/snippets.ts`, `web/src/components/onboarding/snippet-tabs.tsx`, `web/src/components/onboarding/onboarding.test.ts`, `web/src/components/secret-dialog.test.tsx` |
| P2 | `node-cli/src/prompt.ts`, `node-cli/src/prompt.test.ts`, `web/src/components/onboarding/agent-prompt.ts` (new), `web/src/components/onboarding/agent-prompt.test.ts` (new) |
| P3 | `web/src/components/onboarding/first-screen.tsx` (new), `web/src/components/onboarding/key-in-place.tsx` (new), `web/src/components/onboarding/first-screen.test.tsx` (new), `web/src/lib/demo-org.ts` |
| P4 | `web/src/components/onboarding/panel.tsx`, `web/src/components/onboarding/first-trace.tsx`, `web/src/components/auth/auth-layout.tsx`, `web/src/components/onboarding/snippets.ts`, `web/src/routes/$org/$project/traces/index.test.tsx`, `web/src/routes/setup/index.test.tsx`, `web/src/routes/setup/workspace.test.tsx` |
| P5 | `docs/plans/first-run/README.md`, `docs/mvp-decisions.md`, `docs/spec/11-ui.md`, `docs/roadmap.md`, `CHANGELOG.md`, `website/src/content/docs/docs/tracing/traces.mdx`, `website/src/content/docs/docs/get-started/run-cetra.mdx`, `website/src/content/docs/docs/get-started/coding-agent.mdx` |

P1, P2 and P5 can run in parallel (disjoint files). P3 needs P1 (the `SnippetTabs` props) and P2 (`initCommand`, `firstScreenPrompt`). P4 needs P3.

Machine load rule for every phase: run only the touched tests while iterating (`pnpm --dir web exec vitest run <paths> --maxWorkers=8`, `pnpm --dir node-cli exec vitest run <paths>`), plus `pnpm --dir web exec tsc -b` / `pnpm --dir node-cli typecheck` and Biome on the touched files (`pnpm exec biome check <paths>` from the repo root). The full `just check` runs once at the end of the plan on the heavy-run host, not in the phases.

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
3. `onboarding.test.ts`: update the snippet tests (the `state.ts` tests stay as they are).
4. `secret-dialog.test.tsx` "shows snippets for a secret key": keep it (the OTel tab still holds `Authorization=Bearer <key>`), and add the assertion below.

### Tests

`onboarding.test.ts` (replace the three snippet tests):
- `builds the OTel endpoint from the origin`: unchanged assertions.
- `sets the SDK key and URL through the environment`: `envSnippet(ORIGIN)` is exactly `"export CETRA_API_KEY=sk-cetra-…\nexport CETRA_BASE_URL=https://cetra.example"`; `envSnippet(ORIGIN, key)` contains `export CETRA_API_KEY=${key}`.
- `keeps the key out of the code`: for each of `pythonSnippet()`, `typescriptSnippet()`, `vercelSnippet()`: does not contain `sk-cetra`, contains `CETRA_API_KEY` and `CETRA_BASE_URL`; `pythonSnippet()` contains `cetra.init()`; `typescriptSnippet()` contains `cetra.init();`; `vercelSnippet()` contains `experimental_telemetry: cetra.aiTelemetry()`.
- `fills a real key into the env lines only`: `otelSnippet(ORIGIN, key)` contains `Authorization=Bearer ${key}`; `envSnippet(ORIGIN, key)` contains the key; `PLACEHOLDER_KEY` is `"sk-cetra-…"`; `API_KEY_NOTE` is `"Create a secret key in Settings → API keys"`.

`secret-dialog.test.tsx`, in "shows snippets for a secret key": after clicking the "Python" tab (`user.click(screen.getByRole("tab", { name: "Python" }))`), the dialog has text `export CETRA_API_KEY=${SK_SECRET}` and `cetra.init()`, and buttons "Copy Python environment" and "Copy Python code". (The test's `setup()` returns `user`; use it.)

**Done when:** `pnpm --dir web exec vitest run src/components/onboarding src/components/secret-dialog.test.tsx src/routes/setup --maxWorkers=8` passes, `pnpm --dir web exec tsc -b` passes, Biome passes on the touched files. (`routes/setup` tests still pass: they read the key field and the waiting line, not the snippet text.)

**Commit:** `Keep the key out of code in the first-run snippets`

---

## P2 — The agent prompt for the first screen

**Goal:** the web builds the `init` command and an agent prompt that runs it, sharing `init`'s steps from `node-cli/src/prompt.ts`.

**Edit:** `node-cli/src/prompt.ts`, `node-cli/src/prompt.test.ts`, `web/src/components/onboarding/agent-prompt.ts` (new), `web/src/components/onboarding/agent-prompt.test.ts` (new).

### Contracts

`node-cli/src/prompt.ts` (keep `CHECK_QUERY` and its comment; `agentPrompt`'s signature and output are unchanged):

```ts
/** What the prompt's steps need to know. */
export interface PromptValues {
  envFile: string;
  tracesUrl: string;
  skill: boolean;
}

/** The prompt's first line. */
export const PROMPT_TITLE = "Add cetra tracing to this app.";

/** The steps of `init`'s prompt, unnumbered. A step's later lines start with three spaces. The web's
 *  first screen puts its own step first (web/src/components/onboarding/agent-prompt.ts). */
export function agentSteps(values: PromptValues): string[];

/** The title, a blank line, then the steps numbered from 1. */
export function numberedPrompt(steps: string[]): string;

/** The text `init` prints for the coding agent. */
export function agentPrompt(values: PromptValues): string {
  return numberedPrompt(agentSteps(values));
}
```

`agentSteps` returns, in order (the same text as today without the `N. ` prefixes; step 4's three lines joined by `"\n"`):
1. the skill step (`values.skill` picks the same two texts as today),
2. the SDK step with `${values.envFile}`,
3. the run step,
4. `"Check that traces arrived:\n" + `   npx @cetra-ai/cli query "${CHECK_QUERY}" --since 15m --json` + "\n   If it returns no rows, follow the troubleshooting steps of the skill."`,
5. `` `Tell me what you changed, and give me this link: ${values.tracesUrl}` ``.

`numberedPrompt(steps)` = `[PROMPT_TITLE, "", ...steps.map((step, index) => `${index + 1}. ${step}`)].join("\n")`.

`web/src/components/onboarding/agent-prompt.ts` (new):

```ts
import { agentSteps, numberedPrompt } from "../../../../node-cli/src/prompt";

/** The first screen's command (D-FR-3). `origin` is the browser's origin. */
export function initCommand(origin: string, org: string, project: string): string {
  return `npx @cetra-ai/cli@latest init --url ${origin} --project ${org}/${project}`;
}

/** The prompt the first screen copies (D-FR-3 amendment): the agent runs `init`, the user approves
 *  it in the browser, then `init`'s own steps. It never contains a key. */
export function firstScreenPrompt(origin: string, org: string, project: string): string {
  return numberedPrompt([
    `Run this in the app's directory:\n   ${initCommand(origin, org, project)}\n   It opens a page in my browser. Ask me to approve it there, and wait until the command ends. It writes CETRA_API_KEY and CETRA_BASE_URL to .env and installs the cetra skill.`,
    ...agentSteps({ envFile: ".env", tracesUrl: `${origin}/${org}/${project}/traces`, skill: true }),
  ]);
}
```

The relative import is the only one from `web/src` into `node-cli`; `prompt.ts` must keep having no imports (state it in a comment at the top of `prompt.ts`: `// No imports: the web imports this file (web/src/components/onboarding/agent-prompt.ts).`).

### Steps

1. Rewrite `node-cli/src/prompt.ts` to the contract; `init.ts` is unchanged (it calls `agentPrompt`).
2. Create `agent-prompt.ts` as above.
3. Check that `pnpm --dir web exec tsc -b` and `pnpm --dir web exec vite build` resolve the import (Vite allows files under the workspace root; if `tsc -b` refuses the file for being outside `include`, stop and report — do not change `tsconfig.app.json`).

### Tests

`node-cli/src/prompt.test.ts`: the existing two `agentPrompt` tests stay unchanged (they prove the output did not move). Add:
- `numbers the steps under the title`: `numberedPrompt(["a", "b\n   c"])` is `"Add cetra tracing to this app.\n\n1. a\n2. b\n   c"`.
- `agentSteps has the five steps of the prompt`: `agentSteps({...VALUES, skill: true})` has length 5 and `agentSteps(...)[3]` starts with `"Check that traces arrived:\n"`.

`web/src/components/onboarding/agent-prompt.test.ts` (new):
- `builds the init command`: `initCommand("https://cell.example", "acme", "support-bot")` is `"npx @cetra-ai/cli@latest init --url https://cell.example --project acme/support-bot"`.
- `runs init first, then init's own steps`: the prompt for those values: line 0 is `"Add cetra tracing to this app."`, line 2 is `"1. Run this in the app's directory:"`, line 3 is `"   npx @cetra-ai/cli@latest init --url https://cell.example --project acme/support-bot"`; the text contains `"2. Read the cetra skill (.claude/skills/cetra or .agents/skills/cetra)"`, `"CETRA_API_KEY and CETRA_BASE_URL in .env:"`, `"5. Check that traces arrived:"`, and ends with `"6. Tell me what you changed, and give me this link: https://cell.example/acme/support-bot/traces"`.
- `matches init's prompt after its first step`: the prompt with its first step removed and renumbered equals `agentPrompt({ envFile: ".env", tracesUrl: "https://cell.example/acme/support-bot/traces", skill: true })` — compute by comparing `firstScreenPrompt(...)` with `numberedPrompt([FIRST, ...agentSteps(...)])` is circular, so instead assert: every line of `agentPrompt(...)` after its first two lines, with its leading step number `N.` replaced by `N+1.`, appears in `firstScreenPrompt(...)` in the same order (implement with a small loop over lines; numbered lines match `/^(\d+)\. /`).
- `never contains a key`: the prompt does not match `/sk-cetra-/`.

**Done when:** `pnpm --dir node-cli exec vitest run src/prompt.test.ts src/init.test.ts` and `pnpm --dir node-cli typecheck` pass; `pnpm --dir web exec vitest run src/components/onboarding/agent-prompt.test.ts --maxWorkers=8` and `pnpm --dir web exec tsc -b` pass; Biome passes on the touched files.

**Commit:** `Share init's prompt steps with the first screen's agent prompt`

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
}): JSX.Element;
```

`key-in-place.tsx`:

```tsx
/** D-FR-4: the key area of Manual setup, for project admins. Calls `onKey` with a key it creates. */
export function KeyInPlace(props: {
  org: string;
  project: string;
  onKey: (secret: string) => void;
}): JSX.Element | null;

/** A secret key that is neither revoked (the list omits those) nor expired. */
export function hasActiveKey(keys: Schema<"ApiKey">[], now: number): boolean;

/** The read-only key field, its copy button and the one-time line (shared with the setup secret). */
export function SecretKeyField({ secret }: { secret: string }): JSX.Element;
```

### Steps

`first-screen.tsx`, `FirstScreen`:
1. Root: `<div className={demo ? "grid gap-8 md:grid-cols-2" : "grid gap-8"}>` containing `ConnectColumn` and, when `demo`, `DemoColumn` (both local functions).
2. `ConnectColumn` is a `<section aria-labelledby="first-screen-connect" className="flex min-w-0 flex-col gap-4">`:
   1. `<h3 id="first-screen-connect" className="text-body font-medium">Connect your app</h3>`.
   2. `<p className="text-body text-muted-foreground">Project: <span className="font-medium text-foreground">{projectName}</span></p>`.
   3. When `secret` is set: `<SecretKeyField secret={secret} />`.
   4. When `canConnect`:
      - `<p className="text-body">Run this in your app's directory. It signs you in, creates a key and writes it to .env.</p>`
      - a command block, the same markup as P1's `SnippetBlock` (bordered `pre` and a top-right `CopyButton`) with value `initCommand(origin, org, project)` and `CopyButton` label `"init command"` (button name "Copy init command"). Do not import `SnippetBlock` (it is local to `snippet-tabs.tsx`); write the markup here.
      - `<PromptButton value={firstScreenPrompt(origin, org, project)} />`: a local component, a `Button variant="outline" className="w-fit"` with text "Copy prompt for your coding agent" and a lucide `Bot` icon (`aria-hidden`); on click `navigator.clipboard.writeText(value)`; on success the icon becomes `Check` for 1.5 s (copy `CopyButton`'s effect pattern); a rejected write is ignored. Its accessible name stays "Copy prompt for your coding agent".
      - `<p className="text-caption text-muted-foreground">The agent runs the command, you approve it in your browser, and it adds tracing to your app.</p>`
   5. When not `canConnect`: `<p className="text-body">Ask a project admin to connect the app.</p>`.
   6. The migration links: `<ul className="flex flex-col gap-1 text-body">` with one `<li><a href target="_blank" rel="noopener noreferrer" className="underline underline-offset-4">{label}</a></li>` per `MIGRATION_LINKS` entry.
   7. Manual setup: `<details className="group rounded-md border">` with `<summary className="cursor-pointer px-3 py-2 text-body font-medium">Manual setup</summary>` and a body `<div className="flex flex-col gap-3 px-3 pb-3">`:
      - when `canConnect && secret === undefined`: `<KeyInPlace org project onKey={setCreated} />`, where `const [created, setCreated] = useState<string>()` lives in `ConnectColumn`;
      - `<SnippetTabs origin={origin} apiKey={secret ?? created ?? PLACEHOLDER_KEY} />`.
3. `DemoColumn` is a `<section aria-labelledby="first-screen-demo" className="flex min-w-0 flex-col gap-4 md:border-l md:pl-8">`: `<h3 id="first-screen-demo" className="text-body font-medium">Explore the Demo org</h3>`, `<p className="text-body text-muted-foreground">Browse a sample support bot: its traces, sessions, scores and dashboards. Nothing you do there touches your project.</p>`, and `<Button asChild variant="outline" className="w-fit"><Link to="/$org/$project/traces" params={{ org: DEMO_ORG_SLUG, project: DEMO_PROJECT_SLUG }}>Open the Demo org</Link></Button>`.

`key-in-place.tsx`:
1. `hasActiveKey(keys, now)`: `keys.some((key) => key.kind === "secret" && (key.expires_at === undefined || Date.parse(key.expires_at) > now))`.
2. `SecretKeyField`: the markup of today's `first-trace.tsx` key block, moved here: a `TextField id="first-run-secret" label="Secret key" value={secret} onChange={() => {}} readOnly` beside `<CopyButton value={secret} label="secret key" />`, then `<p className="text-body text-muted-foreground">Copy it now. You won't see it again.</p>`.
3. `KeyInPlace`:
   1. `const [secret, setSecret] = useState<string>()`.
   2. `const keys = $api.useQuery("get", "/api/v1/projects/{project}/api-keys", apiKeysInit(org, project))`.
   3. `const create = $api.useMutation("post", "/api/v1/projects/{project}/api-keys", { gcTime: 0, onSuccess: (response) => { setSecret(response.secret); onKey(response.secret); create.reset(); void queryClient.invalidateQueries({ queryKey: apiKeysKey(org, project) }); } })` — `onSuccess` in the hook options (not in `mutate`), as `setup/index.tsx` does; `queryClient` from `useQueryClient()`. If TypeScript refuses `create.reset()` inside its own initializer, keep the call and use a `const createRef`-free form: declare `const create = …` and call `create.reset()` — the closure runs after assignment; if the compiler still errors, stop and report.
   4. Render, first match wins:
      - `secret !== undefined` → `<SecretKeyField secret={secret} />`.
      - `keys.isPending` → `null`.
      - `keys.isError` → `<p className="text-body text-muted-foreground"><Link to="/$org/$project/settings/api-keys" params={{ org, project }} className="underline underline-offset-4">{API_KEY_NOTE}</Link></p>`.
      - `hasActiveKey(keys.data.data, Date.now())` → `<p className="text-body text-muted-foreground">This project has a key; it was shown once. Create another in <Link … same link …>Settings → API keys</Link></p>`.
      - otherwise → a `flex flex-col gap-2` with `<Button type="button" className="w-fit" disabled={create.isPending} onClick={…}>Create a secret key</Button>` and `<FormError message={…} />`. The click calls `create.mutate({ params: { path: { project: projectRef(org, project) } }, body: { kind: "secret", name: "First run", scopes: ["ingest"] } })`. The message: none while `create.error` is null; `"Only project admins can create keys."` when `problemOf(create.error)?.status === 403`; else `problemMessage(create.error, "Could not create the key.")`.

### Tests

`first-screen.test.tsx` renders `FirstScreen` with a local `renderInProject`-style helper copied from `web/src/components/datasets/datasets-empty.test.tsx` (a `QueryClient` with `retry: false`, a root route whose component renders the UI, `createRouter` with `createMemoryHistory`, `await router.load()`, `userEvent.setup()`); `FirstScreen` reads no project context, so drop the `ProjectProvider`, and return the `queryClient` too (the key test reads its mutation cache). Mock endpoints with `server.use` only. Use `{ origin: "https://cell.example", org: "acme", project: "support-bot", projectName: "Support bot" }`.

- `shows the command and the prompt to project admins`: `canConnect`, `demo: false`. The text `npx @cetra-ai/cli@latest init --url https://cell.example --project acme/support-bot` is shown; clicking "Copy init command" writes it; clicking "Copy prompt for your coding agent" writes `firstScreenPrompt("https://cell.example", "acme", "support-bot")`. Stub the clipboard as `index.test.tsx::stubClipboard` does.
- `shows the project's name`: "Project:" and "Support bot".
- `links to the migration pages`: links "Switching from Langfuse" and "Switching from Laminar" with the two hrefs and `target="_blank"`.
- `hides the Demo column where the Demo org is off`: `demo: false` → no heading "Explore the Demo org".
- `opens the Demo org's support-bot project`: `demo: true` → the heading, and the link "Open the Demo org" has href `/demo/support-bot/traces`.
- `asks members to get an admin`: `canConnect: false` → "Ask a project admin to connect the app." shown; no "Copy init command", no "Copy prompt for your coding agent", no "Create a secret key"; after opening "Manual setup" (click the summary), the OTel tab holds `Bearer sk-cetra-…`; no request to `/api-keys` was made (record requests in a `server.use` handler and assert none).
- `creates an ingest-only key in place`: `server.use` the list → `{ data: [], next_cursor: null }` and the create → 201 `{ key: <the api-keys.json key>, secret: "sk-cetra-EXAMPLE0EXAMPLE0EXAMPLE0EXAMPLE0" }` recording its body. Open Manual setup, click "Create a secret key": the body is `{ kind: "secret", name: "First run", scopes: ["ingest"] }`; the "Secret key" field holds the secret; the OTel tab holds `Bearer sk-cetra-EXAMPLE0…`; the mutation cache does not contain `sk-cetra-EXAMPLE0` (same `cached()` check as `workspace.test.tsx`); after the list refetch answers the key (switch the list handler to the fixture after the click), the field is still shown.
- `says when the project already has a key`: default mocks (the list holds an active secret key) → the "This project has a key; it was shown once." text and the link "Settings → API keys" to `/acme/support-bot/settings/api-keys`; no "Create a secret key".
- `offers the button when the only keys are public or expired`: list → one public key and one secret key with `expires_at` in the past → "Create a secret key".
- `explains a refused creation`: create → 403 problem → "Only project admins can create keys.".
- `links to Settings when the keys cannot be listed`: list → 500 → link "Create a secret key in Settings → API keys".
- `leads with the setup key and offers no key button`: `secret` set, `canConnect` → the "Secret key" field holds it before the command in document order (`compareDocumentPosition`), no "Create a secret key", no request to `/api-keys`, and the OTel tab (after opening Manual setup) holds it.
- `hasActiveKey` unit cases: empty → false; secret without `expires_at` → true; secret expiring in the future → true; expired secret → false; public only → false.

**Done when:** `pnpm --dir web exec vitest run src/components/onboarding --maxWorkers=8` and `pnpm --dir web exec tsc -b` pass; Biome passes on the touched files.

**Commit:** `Add the first screen's Connect and Demo columns`

---

## P4 — Wire the first screen into the traces page and the setup

**Goal:** the empty traces page and both setup paths show the first screen.

**Edit:** `web/src/components/onboarding/panel.tsx`, `web/src/components/onboarding/first-trace.tsx`, `web/src/components/auth/auth-layout.tsx`, `web/src/components/onboarding/snippets.ts` (only to delete `API_KEY_ASK_NOTE`), `web/src/routes/$org/$project/traces/index.test.tsx`, `web/src/routes/setup/index.test.tsx`, `web/src/routes/setup/workspace.test.tsx`.

### Steps

1. `panel.tsx`: keep the export `OnboardingPanel({ origin }: { origin: string })` (the traces route is unchanged). Body: `const { org, project, data } = useProject();` then
   ```tsx
   <div className="mx-auto flex w-full max-w-5xl flex-col gap-6 px-4 py-10">
     <div className="flex flex-col gap-1">
       <h2 className="text-title font-medium">Send your first trace</h2>
       <p className="text-body text-muted-foreground">{WAITING_LINE}</p>
     </div>
     <FirstScreen origin={origin} org={org} project={project} projectName={data.name}
       canConnect={atLeast(data.role, "admin")} demo={demoOrgEnabled()} />
   </div>
   ```
   Delete `ApiKeyNote` and the now-unused imports. Then delete `API_KEY_ASK_NOTE` from `snippets.ts` (grep: no other user).
2. `auth-layout.tsx`: `width` gains `"full"`, mapped to `max-w-5xl` (narrow `max-w-sm`, wide `max-w-2xl` unchanged).
3. `first-trace.tsx`, `FirstTraceScreen` (props unchanged): `AuthLayout width="full" title="Send your first trace"` with no `description`; children, in order: `<FirstScreen origin={window.location.origin} org={org} project={project} projectName={projectName} canConnect secret={secret} demo={demoOrgEnabled()} />`, the received / waiting status (unchanged), and the "Go to project" button (unchanged). Delete the old key block and the `SnippetTabs` call (both now inside `FirstScreen`) and unused imports.
4. `traces/index.test.tsx`: replace the three onboarding-content tests (lines ~682–728: "shows onboarding snippets…", "links admins to the API keys page from onboarding", "asks members to get a key from an admin") with the route-level tests below. The probe and polling tests below them keep their assertions; where one waits for onboarding with `findByRole("tab", { name: "OTel env vars" })`, the tab is now inside the folded Manual setup — change those waits to `findByRole("heading", { name: "Connect your app" })` and the "not shown" checks to `queryByRole("heading", { name: "Connect your app" })`. Grep the file for `OTel env vars` and `Waiting for the first trace` and convert every use.
5. `setup/index.test.tsx` and `workspace.test.tsx`: the existing assertions keep working (heading "Send your first trace", the "Secret key" field, "Go to project", the waiting line). Add the tests below.

### Tests

`traces/index.test.tsx`:
- `shows the first screen when the project has no traces`: empty list → heading "Send your first trace", "Waiting for the first trace…", heading "Connect your app", the text `npx @cetra-ai/cli@latest init --url ${window.location.origin} --project acme/support-bot`; no heading "Explore the Demo org" (the Demo org is off in tests).
- `copies the OTel snippet from Manual setup`: open "Manual setup", click "Copy OTel env vars" → `otelSnippet(window.location.origin)` written (the default mocks have an active key, so the placeholder is used).
- `asks members to get an admin to connect the app`: project `role: "member"` → "Ask a project admin to connect the app."; no "Copy init command".

`setup/index.test.tsx`:
- in "creates the admin, the org and the project, then shows the key", add: the heading "Connect your app", the text `--project acme/support-bot`, and no button "Create a secret key".

`workspace.test.tsx`:
- in "creates the org with its project and a secret key, then shows the key", add the same three assertions.

**Done when:** `pnpm --dir web exec vitest run src/components/onboarding src/routes/setup 'src/routes/$org/$project/traces' src/components/secret-dialog.test.tsx src/test --maxWorkers=8`, `pnpm --dir web exec tsc -b` and `pnpm --dir web run build` pass; Biome passes on the touched files. By hand (optional, `just web-dev`): open a project with no trace in the mocks to check the layout.

**Commit:** `Show the two-path first screen on empty projects and after setup`

---

## P5 — Decisions, spec, docs, changelog, roadmap

**Goal:** the design doc, decisions, spec 11, the docs site, the changelog and the roadmap describe M3.

**Edit:** `docs/plans/first-run/README.md`, `docs/mvp-decisions.md`, `docs/spec/11-ui.md`, `docs/roadmap.md`, `CHANGELOG.md`, `website/src/content/docs/docs/tracing/traces.mdx`, `website/src/content/docs/docs/get-started/run-cetra.mdx`, `website/src/content/docs/docs/get-started/coding-agent.mdx`.

### Steps

1. `README.md`:
   - In D-FR-3's decision cell, after `a "Copy prompt for your coding agent" button;`, insert: `the prompt has the agent run that same command itself, so the user's only step is the browser approval, then follows \`init\`'s own steps (read the skill or llms.txt, install the SDK, load \`CETRA_API_KEY\` and \`CETRA_BASE_URL\` from the \`.env\` that \`init\` wrote, run the app once, check with \`cetra-cli query\`, return the traces link), never contains a key, and shares those steps' text with \`init\`'s prompt (\`node-cli/src/prompt.ts\`, imported by the web) (amended 2026-12-03, the user's answer A to the open question);`.
   - In D-FR-3's rejected-alternatives cell, append: ` The same prompt \`init\` prints, which assumes \`init\` has run: one more step for the user. A copy of \`init\`'s steps in the web, or a test comparing two copies: the text drifts, or needs a test to say so.`
   - § Milestones, M3 "Depends on": replace `, and the open question answered before its plan` with nothing (keep `M1 (both change \`/setup/workspace\`'s screens)`).
   - § Open questions: replace the numbered item with `None.`
2. `mvp-decisions.md` § Track FR: add rows `D-FR-3` and `D-FR-4` after `D-FR-2`, in the table's style (`| # | Topic | **Bold summary.** Detail. Rejected: …`), condensed from the README's cells (D-FR-3 with the amendment). Keep the M3b parts in the D-FR-3 row (the inline form) as the design states them; implementation status is not recorded there.
3. `spec/11-ui.md`:
   - Line 10 (the `/setup` route line): replace `then the "Send your first trace" screen (D-L-3)` with `then the "Send your first trace" screen: the first screen with the new key leading its Connect column (D-L-3, D-FR-3)`.
   - Line 113 (Empty state): replace `onboarding snippets (OTel env vars, Python, TS, Vercel AI SDK) with the project's key prefix, shown when` with `the first screen (D-FR-3), shown when`, and append after the polling sentence: `The first screen has two columns from the \`md\` breakpoint, Connect your app and Explore the Demo org (the second only where the Demo org is on, D-C-35). Connect your app shows the project's name; for project admins and above, \`npx @cetra-ai/cli@latest init --url <origin> --project <org>/<project>\` with a copy button and "Copy prompt for your coding agent" (a prompt that runs that command, then \`init\`'s own steps; never a key); for other roles, "Ask a project admin to connect the app."; the links "Switching from Langfuse" and "Switching from Laminar"; and a folded "Manual setup": for project admins, "Create a secret key" (an ingest-only key named "First run", shown once in a key field) while the project has no active secret key, else "This project has a key; it was shown once. Create another in Settings → API keys"; then the snippet tabs (OTel env vars, Python, TypeScript, Vercel AI SDK), which set the key only in env lines (\`OTEL_EXPORTER_OTLP_*\`, or \`export CETRA_API_KEY\` and \`CETRA_BASE_URL\` above code that calls \`init()\`), with the placeholder \`sk-cetra-…\` until a key is created (D-FR-4). The Settings key dialog shows the same tabs. Explore the Demo org has a short description and "Open the Demo org", which opens the Demo org's \`support-bot\` traces.`
4. `roadmap.md`, the FR row: the plan column becomes ``[`plans/first-run/`](plans/first-run/): design README (M1–M3b), `m1-plan.md`, `m2-plan.md`, `m3-first-screen.md` and `first-trace.md` (M4)``; the status column becomes `Design merged; **M1** and **M2** merged; **M3** (the first screen) in review`.
5. `CHANGELOG.md` § `[Unreleased]` § `Added`, a line: `- A project with no traces opens on a first screen with two paths: connect your app with \`npx @cetra-ai/cli@latest init\` or a prompt for your coding agent, or explore the Demo org. Project admins can create an ingest-only key there, and the links for switching from Langfuse or Laminar are on it.` § `Changed` (create the subsection after `Added` if absent, in the file's order): `- The setup snippets set the API key through environment variables and no longer put it in code.`
6. `traces.mdx`: replace `A project with no traces shows setup snippets until the first trace arrives.` with: `A project with no traces shows its first screen until the first trace arrives. On the left, **Connect your app** gives the \`npx @cetra-ai/cli@latest init\` command for this project, a **Copy prompt for your coding agent** button whose prompt has the agent run that command and add tracing, the [Langfuse](/docs/integrations/from-langfuse/) and [Laminar](/docs/integrations/from-laminar/) migration guides, and **Manual setup**: a **Create a secret key** button, while the project has no key, and snippets that read the key from environment variables. Creating a key and running \`init\` need the project admin role. On the right, **Explore the Demo org** opens a sample project.`
7. `run-cetra.mdx` § First start: after the sentence that ends `organization and project.`, add: `The next screen shows the project's new secret key once, the \`init\` command and the prompt for your coding agent ([Set up with your coding agent](/docs/get-started/coding-agent/)), and snippets for the SDKs and OpenTelemetry.`
8. `coding-agent.mdx`: after § The prompt (before § Self-hosted), add a section:
   ```md
   ## From the app

   A project with no traces shows **Copy prompt for your coding agent** on its traces page. That prompt starts with a step that runs `init` for you, with the server and the project filled in:

   ```text
   1. Run this in the app's directory:
      npx @cetra-ai/cli@latest init --url <SERVER_URL> --project <ORG>/<PROJECT>
      It opens a page in my browser. Ask me to approve it there, and wait until the command ends. It writes CETRA_API_KEY and CETRA_BASE_URL to .env and installs the cetra skill.
   ```

   Its next steps are the steps of [the prompt](#the-prompt) above. You approve the sign-in in your browser; the agent does the rest. The prompt holds no key.
   ```
   Mark the `text` block as untested the way the page's other blocks are (read `website/scripts/check-samples.mjs` for the marker; the existing ```text block in § The prompt shows whether `text` blocks need one).
9. Run `pnpm --dir website exec node scripts/check-terms.mjs` and `node --test` for the scripts if quick; the full `just check-docs` runs at the end.

### Tests

No code. `just check-docs` (at the end of the plan) covers the links (`/docs/integrations/from-langfuse/`, `#the-prompt`), terms and samples.

**Done when:** the edits are made exactly as listed; `cd website && node scripts/check-terms.mjs && node scripts/check-samples.mjs` pass (if those scripts take arguments or need a build, skip and say so).

**Commit:** `Document the first screen (track FR M3)`

---

## End of plan

After P1–P5: a Sonnet code review of the branch against `origin/main`; fixes by an implementer; then `just check` once on the heavy-run host; then the PR.
