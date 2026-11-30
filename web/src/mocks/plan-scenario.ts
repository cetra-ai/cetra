import { type HttpHandler, HttpResponse, http } from "msw";
import type { Schema } from "@/api/types";
import { STORAGE_PREFIX } from "@/product";
import entitlementsFixture from "../../../fixtures/api/static/org-entitlements.json";

export const PLAN_SCENARIO_KEY = `${STORAGE_PREFIX}mock-plan`;

export type PlanScenario = {
  plan: "free" | "starter" | "pro" | "capped";
  percent: 50 | 85 | 100;
};

const SCENARIO = /^(free|starter|pro|capped)-(50|85|100)$/;

function parseScenario(value: string): PlanScenario | undefined {
  const match = SCENARIO.exec(value);
  if (match === null) {
    return undefined;
  }
  return {
    plan: match[1] as PlanScenario["plan"],
    percent: Number(match[2]) as PlanScenario["percent"],
  };
}

/**
 * The dev server's plan scenario (`?plan=free-85`, `starter-100`, `pro-50`, `capped-100`),
 * remembered for the tab's session. `?plan=none` clears it. An unparsable query gives no scenario.
 */
export function readPlanScenario(): PlanScenario | undefined {
  try {
    const requested = new URLSearchParams(window.location.search).get("plan");
    if (requested === "none") {
      sessionStorage.removeItem(PLAN_SCENARIO_KEY);
      return undefined;
    }
    if (requested !== null) {
      const parsed = parseScenario(requested);
      if (parsed !== undefined) {
        sessionStorage.setItem(PLAN_SCENARIO_KEY, requested);
      }
      return parsed;
    }
    const stored = sessionStorage.getItem(PLAN_SCENARIO_KEY);
    return stored === null ? undefined : parseScenario(stored);
  } catch {
    return undefined;
  }
}

const INCLUDED: Record<PlanScenario["plan"], number> = {
  free: 100000,
  starter: 200000,
  pro: 400000,
  capped: 200000,
};

const PLANS: Record<PlanScenario["plan"], Schema<"OrgEntitlements">["plan"]> = {
  free: { name: "Free", add_ons: [], source: "defaults" },
  starter: { id: "starter", name: "Starter", add_ons: [], source: "token", status: "active" },
  pro: { id: "pro", name: "Pro", add_ons: [], source: "token", status: "active" },
  capped: { id: "starter", name: "Starter", add_ons: [], source: "token", status: "active" },
};

/** The limits of cetra-control's catalog (D-P-77), so the Plan page's limits read as they do in cloud. */
const STARTER_LIMITS = {
  units_included: 200000,
  ingest_spans_per_sec: 2000,
  ingest_burst: 20000,
  data_access_days: 120,
  max_alert_rules: 20,
  max_active_online_rules: 10,
  max_annotation_queues: 3,
  max_active_issue_sources: 3,
};

const LIMITS: Record<PlanScenario["plan"], Schema<"OrgEntitlements">["limits"]> = {
  free: {
    units_included: 100000,
    units_cap: 100000,
    ingest_spans_per_sec: 200,
    ingest_burst: 5000,
    data_access_days: 30,
    max_seats: 1,
    max_projects: 1,
    max_alert_rules: 1,
    max_active_online_rules: 1,
    max_annotation_queues: 1,
    max_active_issue_sources: 1,
  },
  starter: STARTER_LIMITS,
  pro: {
    units_included: 400000,
    ingest_spans_per_sec: 20000,
    ingest_burst: 100000,
    data_access_days: 1825,
  },
  // A paid plan whose spend cap buys no overage: the cap is the included count.
  capped: { ...STARTER_LIMITS, units_cap: 200000 },
};

/** The cell features each scenario holds: Pro carries retention management. */
const FEATURES: Record<PlanScenario["plan"], Schema<"OrgEntitlements">["features"]> = {
  free: [],
  starter: [],
  pro: ["retention_management"],
  capped: [],
};

/** The entitlements a scenario stands for, with this month's usage at `now` (UTC). */
export function scenarioEntitlements(scenario: PlanScenario, now: Date): Schema<"OrgEntitlements"> {
  const included = INCLUDED[scenario.plan];
  const next = new Date(Date.UTC(now.getUTCFullYear(), now.getUTCMonth() + 1, 1));
  const notice = { 50: "none", 85: "warning", 100: "reached" } as const;
  return {
    features: FEATURES[scenario.plan],
    plan: PLANS[scenario.plan],
    limits: LIMITS[scenario.plan],
    usage: {
      month: `${now.getUTCFullYear()}-${String(now.getUTCMonth() + 1).padStart(2, "0")}`,
      units: (included * scenario.percent) / 100,
      notice: notice[scenario.percent],
      resets_at: `${next.toISOString().slice(0, 10)}T00:00:00.000000000Z`,
    },
    upgrade_url: entitlementsFixture.upgrade_url,
  };
}

/** The create calls a Free org cannot make past its included count, with the server's details. */
const FREE_LIMITS: [string, string][] = [
  ["/api/v1/projects/:project/alert-rules", "Your plan allows 1 enabled alert rule."],
  ["/api/v1/projects/:project/online-rules", "Your plan allows 1 active online rule."],
  ["/api/v1/projects/:project/annotation-queues", "Your plan allows 1 annotation queue."],
  ["/api/v1/projects/:project/issue-sources", "Your plan allows 1 active issue source."],
];

/**
 * The mock handlers for a scenario: its entitlements, and on Free the `plan_limit` answers to
 * creates. `null` (no scenario) gives none, without reading storage.
 */
export function planScenarioHandlers(
  scenario: PlanScenario | null | undefined = readPlanScenario(),
): HttpHandler[] {
  if (!scenario) {
    return [];
  }
  const handlers: HttpHandler[] = [
    http.get("/api/v1/orgs/:org/entitlements", () =>
      HttpResponse.json(scenarioEntitlements(scenario, new Date())),
    ),
  ];
  if (scenario.plan === "free") {
    for (const [path, detail] of FREE_LIMITS) {
      handlers.push(
        http.post(path, () =>
          HttpResponse.json(
            { type: "about:blank", title: "Forbidden", status: 403, code: "plan_limit", detail },
            { status: 403, headers: { "Content-Type": "application/problem+json" } },
          ),
        ),
      );
    }
  }
  return handlers;
}
