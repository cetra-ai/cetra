import { type CountLimit, LIMIT_NOUNS } from "./plan-kind";
import { UpgradeButton } from "./upgrade-button";
import { numbers } from "./usage-meter";
import { useOrgEntitlements } from "./use-org-entitlements";

/**
 * The message under a `plan_limit` error (D-P-76): "<plan> includes <n> <noun>." with an
 * "Upgrade for more" button. Falls back to the server's `detail` while the entitlements load,
 * fail, or do not name the limit.
 */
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
}) {
  const { query, upgradeUrl } = useOrgEntitlements(org);
  const value = query.data?.limits[limit];
  const message =
    value === undefined || query.data === undefined
      ? detail
      : `${query.data.plan.name} includes ${numbers.format(value)} ${LIMIT_NOUNS[limit][value === 1 ? 0 : 1]}.`;
  return (
    <div role="alert" className="flex flex-col items-start gap-1 text-body">
      <p className="text-destructive">{message}</p>
      {hint ? <p className="text-caption">{hint}</p> : null}
      <UpgradeButton url={upgradeUrl} label="Upgrade for more" />
    </div>
  );
}
