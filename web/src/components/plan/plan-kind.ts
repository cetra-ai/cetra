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
