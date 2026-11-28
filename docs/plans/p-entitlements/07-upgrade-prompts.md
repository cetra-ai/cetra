# Track P: upgrade prompts in the cell UI

**Summary.** The cell UI already has a usage banner (D-P-38), a Plan settings page (D-P-32), and Upgrade buttons on `plan_limit` errors (D-P-15). All of them link to `entitlements.upgrade_url`. This plan turns them into upgrade prompts for cetra Cloud:
- the banner names the plan and its included units, says what happens past them, and can be dismissed per browser unless ingest is stopped;
- a `plan_limit` error reads "Free includes 1 enabled alert rule." with an "Upgrade for more" button;
- the Plan page's button reads "Upgrade" on Free and "Manage plan" on a paid plan;
- the dev mocks get plan scenarios (`?plan=free-85`, …).

There is no server or API change.

**Prerequisites.** None. Everything this plan needs is in `main` (`GET /api/v1/orgs/{org}/entitlements` returns plan, limits, usage and `upgrade_url`).

**Read first.**
- `AGENTS.md`.
- `docs/spec/11-ui.md` § Settings: the Plans bullet, and the online-rules bullet's `plan_limit` sentence.
- `docs/mvp-decisions.md` § Track P: D-P-14, D-P-15, D-P-32, D-P-38, and D-P-76 (added by this plan).
- `web/src/components/plan/*`.
- `web/src/routes/$org/route.tsx`, `web/src/routes/$org/settings/plan.tsx`.
- The schemas `OrgEntitlements`, `OrgPlan`, `OrgLimits` and `OrgMonthUsage` in `web/src/api/schema.gen.ts`.
- `fixtures/api/static/org-entitlements.json`.

## What it is, and what it is not

When this plan is done, an owner or admin of a cloud org at 85% of Free sees "You've used 85% of your Free plan's 100,000 units this month. New spans are dropped once you reach them." with Upgrade and Dismiss. At 100% of Free, the banner cannot be dismissed. Starter and Pro say that additional units are billed as overage, and their button reads "Manage plan".

Out of scope:
- server changes;
- prices in the cell (the cell does not know them; the control plane's billing page shows them);
- query parameters on the URL, and Q's direct Checkout link (`/checkout?org=…&plan=…`). Q confirmed on 2026-11-28 that every button uses the single `upgrade_url` (`<Q>/orgs/{org}/billing`; the path stays when the page becomes "Plan and billing"). Its page shows plan cards to a Free owner and the current plan to a paid one. A banner should not skip the comparison. The org id is the same on the cell and on Q.
- banners for members and viewers (D-P-38 keeps the banner for owners and admins);
- emails (D-P-38 already sends them).

## Decisions this plan relies on

| ID | Summary |
|---|---|
| D-P-15 | Every Upgrade button links to `entitlements.upgrade_url` (`{org}` = org id). No URL, no button: a self-hosted instance shows no button. |
| D-P-29 | A cloud org is created on its cell with the control plane's id, so `{org}` is the control-plane org id. On cloud the URL is `https://app.cetra.sh/orgs/{org}/billing` (Q's config). |
| D-P-38 | The banner is shown to owners and admins at `usage.notice` `warning` (80% of `units_included`) and `reached` (100%). |
| D-P-76 (new) | The wording of the upgrade prompts, the dismissal rule, the hard-cap rule and the button labels. Its text is below. |

**D-P-76 text** (added to `docs/mvp-decisions.md` by the main session):

> Upgrade prompts (2026-11-28). A plan is *hard-capped* when `units_cap` and `units_included` are both set and `units_cap <= units_included`: Free, or a paid plan whose owner's spend cap buys no overage (D-Q-57). Otherwise it has overage. The org is *on Free* when `plan.id` is `free` or absent (the instance defaults; a cloud cell's defaults are Free, D-Q-23). Being on Free comes from the plan id, never from the numbers (Q, 2026-11-28).
>
> The banner names the plan and its included units:
> - at `warning`: "You've used N% of your <plan> plan's <included> units this month.", followed by "New spans are dropped once you reach them." (hard-capped, on Free), "Your spend cap stops new spans once you reach them." (hard-capped, paid) or "Additional units are billed as overage.";
> - at `reached`: "You've used all <included> units of your <plan> plan this month. New spans are being dropped until <date> (UTC)." (hard-capped, on Free); "You've reached your spend cap on the <plan> plan this month. New spans are being dropped until <date> (UTC). Raise your spend cap to keep ingesting." (hard-capped, paid); or "You've used all <included> units included in your <plan> plan this month. Additional units are billed as overage."
>
> A browser can dismiss the banner for an org until the month or the notice level changes, except at `reached` on a hard-capped plan.
>
> A `plan_limit` error reads "<plan> includes <n> <noun>." with an "Upgrade for more" button. It falls back to the server's detail when the limit is not known.
>
> The Upgrade button reads "Upgrade" on Free and "Manage plan" on a paid plan, in the banner and on the Plan page.
>
> The cell knows no prices.

## Versions

No new dependency.

## Phases and dependency graph

```
P1 (plan helpers, PlanLimitPrompt) ──► P2 (alerts, online rules)
                                   ├─► P3 (queues, issue sources)
                                   ├─► P4 (seats, projects)
                                   ├─► P5 (banner)
                                   └─► P6 (Plan page)
P7 (mock scenarios): independent of every other phase; run any time.
```

The phases run one after another in one worktree, P1 first. Their **Edit** lists do not overlap.

Rules for every phase:
- Prefix every shell command with `export PATH=$HOME/.local/share/nvm/v26.13.0/bin:$PATH;` (Node is not on the default PATH).
- Run only the touched tests, with `cd web && pnpm exec vitest run <paths> --maxWorkers=8`, plus `cd web && pnpm typecheck` and `pnpm exec biome check <paths>` from the repo root.
- Do not run `just check`.
- Test style: tests render with `renderApp` from `@/test/render`, and override endpoints with `server.use(http.get(...))` from `@/mocks/node`, as `web/src/components/plan/usage-banner.test.tsx` does. Problem answers come from `problemResponse` in `@/test/problem`.

---

### P1: plan helpers and the limit prompt

**Goal:** add the hard-cap helper, a label prop on `UpgradeButton`, and a `PlanLimitPrompt` component.

**Edit:**
- `web/src/components/plan/plan-kind.ts` (new)
- `web/src/components/plan/plan-kind.test.ts` (new)
- `web/src/components/plan/upgrade-button.tsx`
- `web/src/components/plan/plan-limit-prompt.tsx` (new)
- `web/src/components/plan/plan-limit-prompt.test.tsx` (new)

**Steps:**

1. `plan-kind.ts`, in full:

```ts
import type { Schema } from "@/api/types";

type Limits = Schema<"OrgLimits">;

/**
 * Whether the plan stops ingest at its included units, with no overage (D-P-76): both
 * `units_cap` and `units_included` set, and the cap not above them. Free is hard-capped.
 */
export function hardCapped(limits: Limits): boolean {
  return (
    limits.units_cap !== undefined &&
    limits.units_included !== undefined &&
    limits.units_cap <= limits.units_included
  );
}

/**
 * Whether the org is on Free (D-P-76): plan id `free`, or no id (the instance defaults, which
 * are Free on a cloud cell). Decided by the plan, never by the limits: a paid org whose spend
 * cap buys no overage is hard-capped but not on Free.
 */
export function onFree(plan: Schema<"OrgPlan">): boolean {
  return plan.id === undefined || plan.id === "free";
}

/** The Upgrade button's label (D-P-76): "Upgrade" on Free, else "Manage plan". */
export function upgradeLabel(plan: Schema<"OrgPlan">): string {
  return onFree(plan) ? "Upgrade" : "Manage plan";
}

/** The count limits a `plan_limit` error can name, and how to say one or many of each. */
export const LIMIT_NOUNS = {
  max_alert_rules: ["enabled alert rule", "enabled alert rules"],
  max_active_online_rules: ["active online evaluation rule", "active online evaluation rules"],
  max_annotation_queues: ["annotation queue", "annotation queues"],
  max_active_issue_sources: ["active issue source", "active issue sources"],
  max_seats: ["seat", "seats"],
  max_projects: ["project", "projects"],
} as const satisfies Partial<Record<keyof Limits, readonly [string, string]>>;

export type CountLimit = keyof typeof LIMIT_NOUNS;
```

2. `upgrade-button.tsx`: add an optional `label?: string` prop, default `"Upgrade"`, rendered in place of the literal text `Upgrade`. Keep everything else (no URL → `null`, new tab, `ExternalLink` icon). Update the doc comment to mention the label.

3. `plan-limit-prompt.tsx`: export

```ts
export function PlanLimitPrompt({
  org,
  limit,
  detail,
  hint,
}: {
  org: string;
  limit: CountLimit;
  /** The server's problem detail, shown when the plan or the limit is not known. */
  detail: string;
  /** What else the user can do, e.g. "Disable another rule." */
  hint?: string;
}): JSX.Element
```

   Body:
   1. `const { query, upgradeUrl } = useOrgEntitlements(org);`
   2. `const value = query.data?.limits[limit];`
   3. `const message = value === undefined || query.data === undefined ? detail : \`${query.data.plan.name} includes ${numbers.format(value)} ${LIMIT_NOUNS[limit][value === 1 ? 0 : 1]}.\``. Import `numbers` from `./usage-meter`.
   4. Render:
      ```tsx
      <div role="alert" className="flex flex-col items-start gap-1 text-body">
        <p className="text-destructive">{message}</p>
        {hint ? <p className="text-caption">{hint}</p> : null}
        <UpgradeButton url={upgradeUrl} label="Upgrade for more" />
      </div>
      ```

**Tests:**

`plan-kind.test.ts` (plain vitest, no render):
- `hardCapped` is true for cap 100000 / included 100000;
- true for cap 50000 / included 100000;
- false for cap 300000 / included 200000;
- false with no cap;
- false with no included;
- false with neither;
- `onFree` is true for `{id: "free"}` and for a plan with no id, false for `{id: "starter"}`; `upgradeLabel` returns "Upgrade" for `{id: "free"}`, "Upgrade" with no id, and "Manage plan" for `{id: "pro"}` (build plans as full `Schema<"OrgPlan">` values: `name`, `add_ons: []`, `source`).

`plan-limit-prompt.test.tsx`: render the component alone inside `<QueryClientProvider client={new QueryClient({ defaultOptions: { queries: { retry: false } } })}>`, as `web/src/components/annotation-queues/definitions-picker.test.tsx` does (MSW is already started by `web/src/test/setup.ts`). Override `GET /api/v1/orgs/:org/entitlements` with the fixture `fixtures/api/static/org-entitlements.json` modified per case. Cases:
- **names the plan and the limit:** plan name "Free", `max_alert_rules: 1`, limit `max_alert_rules`. The text "Free includes 1 enabled alert rule." shows, and the link "Upgrade for more" has `href` = the fixture's `upgrade_url`.
- **plural and thousands:** `max_seats: 1000`, limit `max_seats`. The text reads "Pro includes 1,000 seats.".
- **falls back to the server detail when the limit is unset:** the fixture as-is, limit `max_alert_rules`. The text equals the `detail` prop.
- **falls back while the entitlements load or fail:** the entitlements answer 500. The `detail` text shows and there is no link.
- **no URL, no button:** `upgrade_url` removed. The message shows, and no link named "Upgrade for more" exists.
- **shows the hint:** a `hint` prop renders its text.

**Done when:** vitest on the two test files passes, and so do tsc and biome on the edited files.

**Commit:** `Add the plan-limit prompt and the hard-cap rule`

---

### P2: alert and online rules use the prompt

**Goal:** the four alert and online rule `plan_limit` displays render `PlanLimitPrompt`.

**Edit:**
- `web/src/components/alerts/rule-form.tsx`
- `web/src/components/alerts/rule-detail.tsx`
- `web/src/components/online-rules/rule-form.tsx`
- `web/src/components/online-rules/enabled-switch.tsx`
- `web/src/routes/$org/$project/alerts/index.tsx`: the per-row enabled switch, around lines 719–766. It takes `upgradeUrl` as a prop (lines 90, 418, 718).
- these tests:
  - `web/src/routes/$org/$project/alerts/new.test.tsx` (lines 155, 174 and 183 assert the old hint);
  - `web/src/routes/$org/$project/alerts/index.test.tsx` (lines 497 and 809–810);
  - `web/src/routes/$org/$project/alerts/$ruleId/edit.test.tsx` (line 68 is a fallback case; it stays green);
  - `web/src/routes/$org/$project/online-rules/new.test.tsx` (line 216);
  - any other test file under `web/src/routes/$org/$project/online-rules/` or `web/src/components/{alerts,online-rules}/` that asserts the "Upgrade" link or a removed hint in a `plan_limit` case.

**Steps:**

1. `alerts/rule-form.tsx`:
   1. In `showError`, the `plan_limit` branch still calls `setFormError(...)` as today: the existing message is the fallback detail.
   2. In the JSX, the block that renders the form error, then `{planLimited ? <p className="text-caption">Upgrade your plan, disable another rule, or save this one disabled.</p> : null}` and `{planLimited ? <UpgradeButton url={upgradeUrl} /> : null}` (around lines 450–462) becomes:
      - when `planLimited`: `<PlanLimitPrompt org={org} limit="max_alert_rules" detail={problemMessage(create.error ?? update.error, "Your plan does not allow another enabled alert rule.")} hint="Disable another rule, or save this one disabled." />`, and the plain form error is **not** rendered;
      - the detail comes from the mutation error, not from `formError`, because `formError` can be cleared while the error stays. The existing test at `new.test.tsx:163-185` ("clears the plan limit hint once a later submit fails client validation") must stay green. Keep whatever today's code does to hide the hint after a client-validation failure (the submit calls `create.reset()`/`update.reset()`, which clears `planLimited`);
      - otherwise the form error as today.
      Read the JSX first. If the form error is rendered by a `FormError` component above these lines, wrap it as `{planLimited ? <PlanLimitPrompt …/> : <FormError message={formError} />}`.
   3. Remove the `upgradeUrl` variable and the `UpgradeButton` import if they are no longer used.
2. `alerts/rule-detail.tsx`: inside `{update.error ? (…) : null}`, when `planLimited` render `<PlanLimitPrompt org={org} limit="max_alert_rules" detail={problemMessage(update.error, "Could not update the rule.")} hint="Disable another rule." />` instead of the `FormError`, the hint `<p>` and the `UpgradeButton`. Otherwise render the `FormError` as today. Drop unused imports and variables.
3. `online-rules/rule-form.tsx`:
   1. `onError` keeps setting `formError` with `upgrade: true` for `plan_limit`.
   2. In the JSX (around lines 675–684), when `formError.upgrade` is true render `<PlanLimitPrompt org={org} limit="max_active_online_rules" detail={formError.message} hint={formError.hint} />` instead of the destructive `role="alert"` div. Otherwise keep the div, minus its `UpgradeButton` branch.
   3. Keep `PLAN_HINT` as is.
   4. Drop unused imports and variables.
4. `online-rules/enabled-switch.tsx`: as step 2, with `limit="max_active_online_rules"`, the detail `problemMessage(update.error, "Could not update the rule.")` and the hint "Disable another rule.".
4b. `routes/$org/$project/alerts/index.tsx`, the row switch (around lines 719–766): as step 2, with `limit="max_alert_rules"`, the detail being the message its `FormError` shows today, and the hint "Disable another rule.". Remove the `upgradeUrl` prop from the row component and from its callers (lines 90, 418, 718), and the now-unused `useOrgEntitlements`/`UpgradeButton` imports, if nothing else in the file uses them.
5. Tests:
   1. Every existing assertion on the link named "Upgrade" in a plan-limit case becomes "Upgrade for more".
   2. Assertions on the removed hint texts change to the new hints:
      - "Disable another rule, or save this one disabled.";
      - "Disable another rule.";
      - the online rule form's `PLAN_HINT`, unchanged.
   3. Assertions on the server detail stay. The fixture's Pro plan has no `max_alert_rules`, so the detail is the fallback.
   4. New "names the plan" tests must wait for the plan text with `await screen.findByText(...)`. `PlanLimitPrompt` shows the server detail until the entitlements load, then switches.

**Tests** (add to the existing test file of each route, e.g. `routes/$org/$project/alerts/new.test.tsx` and `routes/$org/$project/online-rules/new.test.tsx`):
- **alerts new: names the Free plan.** Entitlements with plan name "Free" and `max_alert_rules: 1`; the create answers 403 `plan_limit`. The page shows "Free includes 1 enabled alert rule.", the hint, and the link "Upgrade for more" with the fixture's URL.
- **online rules new: names the Free plan.** The same, with `max_active_online_rules: 1` and "Free includes 1 active online evaluation rule.".
- The existing fallback cases stay green.

**Done when:** vitest on every edited test file passes, and so do tsc and biome.

**Commit:** `Name the plan in alert and online rule limit errors`

---

### P3: annotation queues and issue sources use the prompt

**Goal:** the queue dialog and both issue-source displays render `PlanLimitPrompt`.

**Edit:**
- `web/src/components/annotation-queues/queue-dialog.tsx`
- `web/src/components/annotation-queues/queue-dialog.test.tsx`
- `web/src/components/issue-sources/source-form.tsx`
- `web/src/components/issue-sources/source-list.tsx`
- these tests:
  - `web/src/routes/$org/$project/issue-sources/index.test.tsx` (lines 76–77: the old hint and the "Upgrade" link);
  - `web/src/routes/$org/$project/issue-sources/new.test.tsx` (line 167);
  - any other test under `web/src/components/{annotation-queues,issue-sources}/` that asserts the "Upgrade" link in a `plan_limit` case. `queue-dialog.test.tsx:124` is one of them.

**Steps:**

1. `queue-dialog.tsx`: replace `<FormError message={error} />` followed by `{planLimited ? <UpgradeButton url={upgradeUrl} /> : null}` with:
   - `{planLimited ? <PlanLimitPrompt org={org} limit="max_annotation_queues" detail={error ?? ""} /> : <FormError message={error} />}`;
   - no hint;
   - the detail is `problemMessage(queue === undefined ? create.error : patch.error, "Could not save the queue.")` rather than `error`, so it never renders empty.
   Drop unused imports and variables.
2. `source-form.tsx`: as P2 step 3, with `limit="max_active_issue_sources"`.
3. `source-list.tsx`: as P2 step 2, with `limit="max_active_issue_sources"`, the detail `problemMessage(update.error, "Could not update the source.")` and the hint "Disable another source.".
4. Tests: as P2 step 5. The source list's hint changes from "Upgrade your plan or disable another source." to "Disable another source.".

**Tests:**
- **queue dialog: names the Free plan.** `max_annotation_queues: 1`, plan "Free"; the create answers `plan_limit`. The dialog shows "Free includes 1 annotation queue." and "Upgrade for more".
- **issue sources new: names the Starter plan.** Plan "Starter", `max_active_issue_sources: 3`. The page shows "Starter includes 3 active issue sources.".
- The existing fallback cases stay green.

**Done when:** vitest on every edited test file passes, and so do tsc and biome.

**Commit:** `Name the plan in queue and issue source limit errors`

---

### P4: seats and projects use the prompt

**Goal:** the invite dialog, the new-project dialog and the member role change render `PlanLimitPrompt`.

**Edit:**
- `web/src/components/settings/invite-dialog.tsx`
- `web/src/components/settings/new-project-dialog.tsx`
- `web/src/components/settings/org-members.tsx`
- these tests:
  - `web/src/routes/$org/settings/members.test.tsx` (lines 220 and 520);
  - `web/src/routes/home.test.tsx` (line 583);
  - any other test under `web/src/components/settings/` that asserts the "Upgrade" link in a `plan_limit` case.

  `web/src/routes/$org/$project/settings/members.test.tsx:271` and `settings/general.test.tsx:440,467` are `LockedFeature` and retention cases. They keep the default "Upgrade" and must stay green untouched. `routes/device.tsx:385` handles `plan_limit` with text only and is out of scope: do not touch it.

**Steps:**

1. `invite-dialog.tsx` (around lines 190–201) and `new-project-dialog.tsx` (around lines 195–202) each render a `<FormError …/>`, then `{planLimited ? <UpgradeButton url={upgradeUrl} /> : null}`. Replace the pair with `{planLimited ? <PlanLimitPrompt org={org} limit=… detail={problemMessage(create.error, <the fallback text that onError passes today>)} /> : <FormError …as today… />}`:
   - `limit="max_seats"` for the invite dialog;
   - `limit="max_projects"` for the new-project dialog.
   When `planLimited`, the `FormError` is not rendered.
1b. `org-members.tsx` role change (around lines 330–342) uses `SettingsFormCard` (`settings-card.tsx:83-132`), which takes `error` (a string) and `footerExtra`. When `planLimited`, pass `error={undefined}` and `footerExtra={<PlanLimitPrompt org={org} limit="max_seats" detail={roleErrorMessage(change.error)} />}`. Otherwise pass `error` as today and leave out the `UpgradeButton` footer. `roleErrorMessage` is the function at lines 273–287; check its exact name and signature in the file.
2. Drop unused imports and variables.
3. Tests: as P2 step 5.

**Tests:**
- **invite: names the plan.** Plan "Free", `max_seats: 1`. The dialog shows "Free includes 1 seat." and "Upgrade for more".
- **new project: names the plan.** Plan "Starter", `max_projects: 3`. It shows "Starter includes 3 projects.".
- The existing fallback cases stay green.

**Done when:** vitest on every edited test file passes, and so do tsc and biome.

**Commit:** `Name the plan in seat and project limit errors`

---

### P5: the usage banner

**Goal:** the banner names the plan and included units, labels its button by plan kind, and can be dismissed per browser.

**Edit:**
- `web/src/components/plan/usage-banner.tsx`
- `web/src/components/plan/usage-banner.test.tsx`
- `web/src/routes/$org/route.tsx` (only the `key` of step 3.9)

**Steps:**

1. `usageMessage` becomes `usageMessage(entitlements: Schema<"OrgEntitlements">): string`, built from `usage.notice`, `usage.units`, `usage.resets_at`, `plan.name`, `limits.units_included`, `hardCapped(limits)` and `onFree(plan)`. With `included = limits.units_included`:
   - `included === undefined` (a cap and no included value): the texts stay exactly as today:
     - warning: "This organization has used 80% of its monthly units.";
     - reached: "This organization used all units included in its plan; additional units are billed as overage.".
   - `warning`:
     - `pct = Math.max(80, Math.min(99, Math.floor((units / included) * 100)))`;
     - the text is `You've used ${pct}% of your ${plan} plan's ${numbers.format(included)} units this month. ` followed by:
       - hard-capped and on Free: `New spans are dropped once you reach them.`;
       - hard-capped and not on Free: `Your spend cap stops new spans once you reach them.`;
       - otherwise: `Additional units are billed as overage.`.
   - `reached`, hard-capped, on Free: `You've used all ${numbers.format(included)} units of your ${plan} plan this month. New spans are being dropped until ${day(resets_at)} (UTC).`
   - `reached`, hard-capped, not on Free: `You've reached your spend cap on the ${plan} plan this month. New spans are being dropped until ${day(resets_at)} (UTC). Raise your spend cap to keep ingesting.`
   - `reached`, not hard-capped: `You've used all ${numbers.format(included)} units included in your ${plan} plan this month. Additional units are billed as overage.`
   - `plan` is `plan.name`. Import `numbers` and `day` from `./usage-meter`.
2. The button is `<UpgradeButton url={upgradeUrl} label={upgradeLabel(plan)} />`.
3. Dismissal:
   1. Storage key: `` `${STORAGE_PREFIX}usage-banner.${org}` `` (`STORAGE_PREFIX` from `@/product`).
   2. Stored value: `` `${usage.month}.${usage.notice}` ``.
   3. `dismissible = !(usage.notice === "reached" && hardCapped(limits))`.
   4. Read the stored value once with `useState(() => readDismissed(org))`.
   5. The banner renders `null` when `dismissible && stored === \`${month}.${notice}\``.
   6. A ghost icon `Button` (`size="icon"`, `aria-label="Dismiss"`, lucide `X` icon, at the end of the row) shows only when `dismissible`. Its click writes the value and sets the state.
   7. `readDismissed` and the write wrap `localStorage` in `try { … } catch { return undefined; }` (writes ignore errors), as `web/src/lib/sql/history.ts` does.
   8. The hook order must not change between renders. Call `useState` right after `useOrgEntitlements`, before any early `return`.
   9. In `web/src/routes/$org/route.tsx`, render `<UsageBanner key={org} org={org} />`, so that switching orgs re-reads the stored value.
4. Keep `role="status"` and `aria-label="Usage"`, and the doc comment, updated to cite D-P-76.

**Tests** (rewrite `usage-banner.test.tsx`; keep `ownerMe`):
- Replace `entitlementsWith` with `entitlementsWith({ plan = { id: "pro", name: "Pro" }, notice, units, limits, month = "2026-01" }: { plan?: { id?: string; name: string }; notice: "none" | "warning" | "reached"; units: number; limits: Record<string, number>; month?: string })`. It spreads the fixture, sets `plan.name` and `plan.id` (removing `id` when undefined), replaces `limits` entirely (no spread of the fixture's limits), and sets `usage.notice`, `usage.units` and `usage.month`. The fixture's `resets_at` (`2026-02-01T00:00:00.000000000Z`) stays.
- For "render the app again", `unmount()` the first `renderApp` result, then call `renderApp` again. Each call makes a fresh query client.
- **Free at 85%:**
  - Plan `{id: "free", name: "Free"}`, limits `{units_included: 100000, units_cap: 100000}`, usage `{notice: "warning", units: 85000}`.
  - The text is "You've used 85% of your Free plan's 100,000 units this month. New spans are dropped once you reach them.".
  - The link "Upgrade" has the fixture's URL.
  - A "Dismiss" button exists.
- **Free at 100%:**
  - Notice `reached`, units 100000, `resets_at` "2026-02-01T00:00:00.000000000Z".
  - The text is "You've used all 100,000 units of your Free plan this month. New spans are being dropped until 2026-02-01 (UTC).".
  - No "Dismiss" button.
- **Starter at its spend cap:** plan `{id: "starter", name: "Starter"}`, limits `{units_included: 200000, units_cap: 200000}`, notice reached. The text is "You've reached your spend cap on the Starter plan this month. New spans are being dropped until 2026-02-01 (UTC). Raise your spend cap to keep ingesting.", the link is "Manage plan", and there is no Dismiss button. At warning (units 170000) the text ends "Your spend cap stops new spans once you reach them.".
- **Starter at 85%:**
  - Plan `{id: "starter", name: "Starter"}`, `{units_included: 200000}` (no cap), units 170000.
  - The text is "… 85% of your Starter plan's 200,000 units this month. Additional units are billed as overage.".
  - The link is named "Manage plan".
- **Pro at 100%:**
  - Plan `{id: "pro", name: "Pro"}`, `{units_included: 400000, units_cap: 1000000}`, notice reached.
  - The text is "You've used all 400,000 units included in your Pro plan this month. Additional units are billed as overage.".
  - It has a Dismiss button.
- **percent is clamped:** warning with units 79000 of 100000 shows "80%"; warning with 99900 of 100000 shows "99%".
- **dismissal persists:**
  - Click Dismiss and the banner disappears.
  - Render the app again in the same test: the banner stays hidden.
  - `localStorage` holds `cetra.usage-banner.acme` = `2026-01.warning`.
- **dismissal ends with a new level:** store `2026-01.warning`, then serve notice `reached` on a non-capped plan. The banner shows.
- **dismissal ends with a new month:** store `2025-12.warning`, then serve month `2026-01` warning. The banner shows.
- **no included units:** limits `{units_cap: 100000}` only. Warning shows "This organization has used 80% of its monthly units.". Reached shows "This organization used all units included in its plan; additional units are billed as overage.".
- **none:** notice `none` renders nothing.
- **members see no banner:** keep the existing role case if it exists; otherwise add one with role `member`.
- **self-hosted:** no `upgrade_url`. The text shows, with no link.

**Done when:** vitest on `usage-banner.test.tsx` passes, and so do tsc and biome.

**Commit:** `Name the plan and its units in the usage banner`

---

### P6: the Plan page button

**Goal:** the Plan page's header button reads "Upgrade" or "Manage plan".

**Edit:**
- `web/src/routes/$org/settings/plan.tsx`
- `web/src/routes/$org/settings/plan.test.tsx`

**Steps:**

1. In `PlanDetails`, change `actions={<UpgradeButton url={upgradeUrl} />}` to `actions={<UpgradeButton url={upgradeUrl} label={upgradeLabel(plan)} />}`. Import `upgradeLabel` from `@/components/plan/plan-kind`.
2. Fix the existing tests:
   - `plan.test.tsx:109` looks up the link "Upgrade" on the Pro fixture (`id: "pro"`). It becomes "Manage plan".
   - `plan.test.tsx:169` asserts no "Upgrade" link. Make it assert that neither a link named "Upgrade" nor one named "Manage plan" exists.

**Tests:**
- **Free shows Upgrade:**
  - Plan `{id: "free", name: "Free"}`, limits `{units_included: 100000, units_cap: 100000}`, usage units 50000.
  - The link "Upgrade" has the fixture URL.
  - The text "50,000 of 100,000 units" shows.
- **Pro shows Manage plan:** the fixture, with the link "Manage plan".
- **self-hosted shows no button:** no `upgrade_url`; neither link exists.

**Done when:** vitest on `plan.test.tsx` passes, and so do tsc and biome.

**Commit:** `Label the Plan page's button by plan`

---

### P7: plan scenarios in the dev mocks

**Goal:** `just web-dev` can show any plan at any usage with `?plan=<free|starter|pro>-<50|85|100>`.

**Edit:**
- `web/src/mocks/plan-scenario.ts` (new)
- `web/src/mocks/plan-scenario.test.ts` (new)
- `web/src/mocks/browser.ts`

**Steps:**

1. `plan-scenario.ts`:
   1. `export const PLAN_SCENARIO_KEY = \`${STORAGE_PREFIX}mock-plan\`;`
   2. `export type PlanScenario = { plan: "free" | "starter" | "pro"; percent: 50 | 85 | 100 };`
   3. `export function readPlanScenario(): PlanScenario | undefined` works like `readMockMode` in `mock-mode.ts`:
      - `?plan=free-85` parses and is stored in `sessionStorage`;
      - `?plan=none` removes it;
      - otherwise it reads the stored value;
      - anything unparsable is `undefined`;
      - everything is inside try/catch.
   4. `export function scenarioEntitlements(scenario: PlanScenario, now: Date): Schema<"OrgEntitlements">` builds the scenario's entitlements:
      - `features: []`;
      - `upgrade_url` from `fixtures/api/static/org-entitlements.json`;
      - `month` = `now`'s UTC `YYYY-MM`;
      - `resets_at` = the first day of the next UTC month, as `YYYY-MM-01T00:00:00.000000000Z`;
      - `units = included * percent / 100`;
      - `notice`: 50 → `none`, 85 → `warning`, 100 → `reached`.
      Plans:
      - free: `plan {name: "Free", add_ons: [], source: "defaults"}`; limits:
        - `units_included: 100000`, `units_cap: 100000`;
        - `ingest_spans_per_sec: 1000`, `ingest_burst: 5000`;
        - `max_alert_rules: 1`, `max_active_online_rules: 1`, `max_annotation_queues: 1`, `max_active_issue_sources: 1`.
      - starter: `plan {id: "starter", name: "Starter", add_ons: [], source: "token", status: "active"}`; limits:
        - `units_included: 200000`;
        - `max_alert_rules: 20`, `max_active_online_rules: 10`, `max_annotation_queues: 3`, `max_active_issue_sources: 3`.
      - pro: `plan {id: "pro", name: "Pro", add_ons: [], source: "token", status: "active"}`; limits `units_included: 400000` only.
      The token plans have no `expires_at` or `grace_ends_at`; check that the schema makes them optional.
   5. `export function planScenarioHandlers(scenario: PlanScenario | null | undefined = readPlanScenario()): HttpHandler[]` (`null` = no scenario, without reading storage)`:
      - with no scenario: `[]`;
      - otherwise, `http.get("/api/v1/orgs/:org/entitlements", () => HttpResponse.json(scenarioEntitlements(scenario, new Date())))`;
      - for `free` only, also `POST` handlers that answer 403 `plan_limit` problems for `/api/v1/projects/:project/alert-rules`, `/online-rules`, `/annotation-queues` and `/issue-sources`. Their details are the server's:
        - "Your plan allows 1 enabled alert rule.";
        - "Your plan allows 1 active online rule.";
        - "Your plan allows 1 annotation queue.";
        - "Your plan allows 1 active issue source.".
        Build the problem body inline (mock code cannot import `web/src/test/problem.ts`; copy its shape): `{type: "about:blank", title: "Forbidden", status: 403, code: "plan_limit", detail}`, answered with `HttpResponse.json(body, {status: 403, headers: {"Content-Type": "application/problem+json"}})` as `handlers.ts:62-65` does.
2. `browser.ts`: spread `...planScenarioHandlers()` first in `setupWorker(…)`, so it wins over every other handler.

**Tests** (`plan-scenario.test.ts`; copy the `visit()` helper and the `afterEach` that clears `sessionStorage` and resets the URL from `mock-mode.test.ts:3-11`):
- with no query and nothing stored, `readPlanScenario` is undefined;
- `?plan=starter-85` returns `{plan: "starter", percent: 85}`, and it is remembered after the query is gone;
- `?plan=none` clears it;
- `?plan=gold-85` and `?plan=free-70` are undefined;
- `scenarioEntitlements({plan: "free", percent: 85}, new Date("2026-11-28T12:00:00Z"))` has:
  - units 85000, notice `warning`;
  - month `2026-11`;
  - resets_at `2026-12-01T00:00:00.000000000Z`;
- December rolls over: `now` 2026-12-15 gives resets_at `2027-01-01T00:00:00.000000000Z`;
- the pro scenario at 100 has units 400000 and notice `reached`;
- `planScenarioHandlers(null)` is empty; a free scenario gives 5 handlers and starter gives 1.

**Done when:** vitest on `plan-scenario.test.ts` passes, and so do tsc and biome. By hand (the main session): `just web-dev` with `?plan=free-85`, `starter-100` and the other scenarios.

**Commit:** `Add plan scenarios to the dev mocks`

---

### P8 (main session): spec, decision, changelog, docs

**Edit:**
- `docs/mvp-decisions.md`: D-P-76 after D-P-75.
- `docs/spec/11-ui.md`, Plans bullet:
  - the banner's wording and dismissal;
  - the button labels;
  - the limit prompt;
  - the online-rules sentence, with the prompt.
- `CHANGELOG.md` § Unreleased › Changed: one line.
- `website/src/content/docs/docs/platform/plans-and-licence.mdx` § Usage: the banner and the button.
- `web/README.md` or the dev-mock docs, if they list mock query parameters: add `?plan=`.

**Commit:** `Document the upgrade prompts`
