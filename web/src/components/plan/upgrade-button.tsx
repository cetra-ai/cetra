import { Link } from "@tanstack/react-router";
import { Button } from "@/components/ui/button";
import { useOrgEntitlements } from "./use-org-entitlements";

/**
 * Leads to the org's Plan page in the same tab (D-P-77). Renders nothing when the instance
 * sets no `entitlements.upgrade_url` (D-P-15): there is nothing to upgrade to.
 * `label` defaults to "Upgrade"; the banner and the prompts pass their own (D-P-76).
 */
export function UpgradeButton({ org, label = "Upgrade" }: { org: string; label?: string }) {
  const { upgradeUrl } = useOrgEntitlements(org);
  if (upgradeUrl === undefined) {
    return null;
  }
  return (
    <Button asChild size="sm" variant="outline">
      <Link to="/$org/settings/plan" params={{ org }}>
        {label}
      </Link>
    </Button>
  );
}
