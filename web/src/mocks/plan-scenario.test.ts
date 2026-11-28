import { afterEach, describe, expect, it } from "vitest";
import { planScenarioHandlers, readPlanScenario, scenarioEntitlements } from "./plan-scenario";

function visit(search: string) {
  window.history.replaceState({}, "", `/${search}`);
}

afterEach(() => {
  sessionStorage.clear();
  visit("");
});

describe("the dev server's plan scenario", () => {
  it("is none with no query and nothing stored", () => {
    expect(readPlanScenario()).toBeUndefined();
  });

  it("reads ?plan= and remembers it for the session", () => {
    visit("?plan=starter-85");
    expect(readPlanScenario()).toEqual({ plan: "starter", percent: 85 });

    visit("");
    expect(readPlanScenario()).toEqual({ plan: "starter", percent: 85 });
  });

  it("clears with ?plan=none", () => {
    visit("?plan=starter-85");
    readPlanScenario();

    visit("?plan=none");
    expect(readPlanScenario()).toBeUndefined();

    visit("");
    expect(readPlanScenario()).toBeUndefined();
  });

  it("reads ?plan=capped-100 as Starter at its spend cap", () => {
    visit("?plan=capped-100");
    expect(readPlanScenario()).toEqual({ plan: "capped", percent: 100 });
  });

  it("gives capped at 100% a units cap equal to the included units, reached", () => {
    const entitlements = scenarioEntitlements(
      { plan: "capped", percent: 100 },
      new Date("2026-11-28T12:00:00Z"),
    );

    expect(entitlements.plan).toMatchObject({ id: "starter", name: "Starter" });
    expect(entitlements.limits.units_cap).toBe(200000);
    expect(entitlements.usage.units).toBe(200000);
    expect(entitlements.usage.notice).toBe("reached");
  });

  it("ignores an unknown plan or percentage", () => {
    visit("?plan=gold-85");
    expect(readPlanScenario()).toBeUndefined();

    visit("?plan=free-70");
    expect(readPlanScenario()).toBeUndefined();
  });

  it("gives Free at 85% a warning for 85,000 units, resetting on the next month's first day", () => {
    const entitlements = scenarioEntitlements(
      { plan: "free", percent: 85 },
      new Date("2026-11-28T12:00:00Z"),
    );

    expect(entitlements.usage).toEqual({
      month: "2026-11",
      units: 85000,
      notice: "warning",
      resets_at: "2026-12-01T00:00:00.000000000Z",
    });
  });

  it("rolls the reset over into January in December", () => {
    const entitlements = scenarioEntitlements(
      { plan: "free", percent: 100 },
      new Date("2026-12-15T12:00:00Z"),
    );

    expect(entitlements.usage.resets_at).toBe("2027-01-01T00:00:00.000000000Z");
  });

  it("gives Pro at 100% its included units, reached", () => {
    const entitlements = scenarioEntitlements(
      { plan: "pro", percent: 100 },
      new Date("2026-11-28T12:00:00Z"),
    );

    expect(entitlements.usage.units).toBe(400000);
    expect(entitlements.usage.notice).toBe("reached");
  });

  it("has no handlers without a scenario, the entitlements and plan-limit answers on Free, and only the entitlements on a paid plan", () => {
    expect(planScenarioHandlers(null)).toHaveLength(0);
    expect(planScenarioHandlers({ plan: "free", percent: 85 })).toHaveLength(5);
    expect(planScenarioHandlers({ plan: "starter", percent: 85 })).toHaveLength(1);
    expect(planScenarioHandlers({ plan: "capped", percent: 100 })).toHaveLength(1);
  });
});
