import { useMatchRoute } from "@tanstack/react-router";
import { X } from "lucide-react";
import { useState } from "react";
import type { Schema } from "@/api/types";
import { Button } from "@/components/ui/button";
import { STORAGE_PREFIX } from "@/product";
import { hardCapped, onFree, upgradeLabel } from "./plan-kind";
import { UpgradeButton } from "./upgrade-button";
import { day, numbers } from "./usage-meter";
import { useOrgEntitlements } from "./use-org-entitlements";

type Entitlements = Schema<"OrgEntitlements">;

/**
 * This month's usage notice for an org (D-P-38, wording D-P-76): 80 % of `units_included`, or
 * 100 %. Names the plan and its included units. Shown to owners and admins only, by the org
 * layout. Renders nothing at `none` or while loading, and on the Plan page, which shows the same
 * message with its own button (D-P-77). Dismissible per browser until the month or
 * the notice level changes, except at `reached` on a hard-capped plan.
 */
export function UsageBanner({ org }: { org: string }) {
  const { query } = useOrgEntitlements(org);
  const matchRoute = useMatchRoute();
  // Read once per mount; the layout keys the banner by org, so another org re-reads its value.
  const [dismissed, setDismissed] = useState(() => readDismissed(org));
  if (matchRoute({ to: "/$org/settings/plan", params: { org } })) {
    return null;
  }
  const entitlements = query.data;
  // Some test mocks answer without `usage`; the banner then shows nothing, as before D-P-76.
  if (entitlements?.usage === undefined || entitlements.usage.notice === "none") {
    return null;
  }
  const { usage, limits, plan } = entitlements;
  const dismissible = !(usage.notice === "reached" && hardCapped(limits));
  const stored = `${usage.month}.${usage.notice}`;
  if (dismissible && dismissed === stored) {
    return null;
  }
  return (
    <div
      role="status"
      aria-label="Usage"
      className="flex flex-wrap items-center gap-2 border-b bg-muted px-4 py-2 text-body"
    >
      <span>{usageMessage(entitlements)}</span>
      <UpgradeButton org={org} label={upgradeLabel(plan)} />
      {dismissible ? (
        <Button
          variant="ghost"
          size="icon"
          aria-label="Dismiss"
          onClick={() => {
            writeDismissed(org, stored);
            setDismissed(stored);
          }}
        >
          <X aria-hidden="true" />
        </Button>
      ) : null}
    </div>
  );
}

/** The usage message of D-P-76, shared by the banner and the Plan page's usage card. */
export function usageMessage(entitlements: Entitlements): string {
  const { usage, limits, plan } = entitlements;
  const included = limits.units_included;
  if (included === undefined) {
    return usage.notice === "warning"
      ? "This organization has used 80% of its monthly units."
      : "This organization used all units included in its plan; additional units are billed as overage.";
  }
  const capped = hardCapped(limits);
  const units = numbers.format(included);
  if (usage.notice === "warning") {
    const pct = Math.max(80, Math.min(99, Math.floor((usage.units / included) * 100)));
    const tail = capped
      ? onFree(plan)
        ? "New spans are dropped once you reach them."
        : "Your spend cap stops new spans once you reach them."
      : "Additional units are billed as overage.";
    return `You've used ${pct}% of your ${plan.name} plan's ${units} units this month. ${tail}`;
  }
  if (capped && onFree(plan)) {
    return `You've used all ${units} units of your ${plan.name} plan this month. New spans are being dropped until ${day(usage.resets_at)} (UTC).`;
  }
  if (capped) {
    return `You've reached your spend cap on the ${plan.name} plan this month. New spans are being dropped until ${day(usage.resets_at)} (UTC). Raise your spend cap to keep ingesting.`;
  }
  return `You've used all ${units} units included in your ${plan.name} plan this month. Additional units are billed as overage.`;
}

function dismissalKey(org: string): string {
  return `${STORAGE_PREFIX}usage-banner.${org}`;
}

function readDismissed(org: string): string | undefined {
  try {
    return localStorage.getItem(dismissalKey(org)) ?? undefined;
  } catch {
    return undefined;
  }
}

function writeDismissed(org: string, value: string): void {
  try {
    localStorage.setItem(dismissalKey(org), value);
  } catch {
    // Private mode or a full quota: the dismissal then lasts for this page only.
  }
}
