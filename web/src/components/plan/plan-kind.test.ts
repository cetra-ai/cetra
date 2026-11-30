import { describe, expect, it } from "vitest";
import type { Schema } from "@/api/types";
import { hardCapped, onFree, upgradeLabel } from "./plan-kind";

type Limits = Schema<"OrgLimits">;
type Plan = Schema<"OrgPlan">;

function plan(id: string | undefined): Plan {
  return {
    ...(id === undefined ? {} : { id }),
    name: "Plan",
    add_ons: [],
    source: "token",
  } as Plan;
}

describe("hardCapped", () => {
  it("is true when the cap equals the included units", () => {
    expect(hardCapped({ units_cap: 100000, units_included: 100000 })).toBe(true);
  });

  it("is true when the cap is below the included units", () => {
    expect(hardCapped({ units_cap: 50000, units_included: 100000 })).toBe(true);
  });

  it("is false when the cap is above the included units", () => {
    expect(hardCapped({ units_cap: 300000, units_included: 200000 })).toBe(false);
  });

  it("is false with no cap", () => {
    expect(hardCapped({ units_included: 100000 } as Limits)).toBe(false);
  });

  it("is false with no included units", () => {
    expect(hardCapped({ units_cap: 100000 } as Limits)).toBe(false);
  });

  it("is false with neither", () => {
    expect(hardCapped({} as Limits)).toBe(false);
  });
});

describe("onFree", () => {
  it("is true for the free plan", () => {
    expect(onFree(plan("free"))).toBe(true);
  });

  it("is true for a plan with no id", () => {
    expect(onFree(plan(undefined))).toBe(true);
  });

  it("is false for a paid plan", () => {
    expect(onFree(plan("starter"))).toBe(false);
  });
});

describe("upgradeLabel", () => {
  it("reads Upgrade on Free", () => {
    expect(upgradeLabel(plan("free"))).toBe("Upgrade");
  });

  it("reads Upgrade with no plan id", () => {
    expect(upgradeLabel(plan(undefined))).toBe("Upgrade");
  });

  it("reads Manage plan on a paid plan", () => {
    expect(upgradeLabel(plan("pro"))).toBe("Manage plan");
  });
});
