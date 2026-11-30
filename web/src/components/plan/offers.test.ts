import { describe, expect, it } from "vitest";
import type { Schema } from "@/api/types";
import offersFixture from "../../../../fixtures/api/static/org-offers.json";
import { currentPlanId, formatPrice, gains, isUpgrade, unlockAnchor } from "./offers";

type Offers = Schema<"OrgOffers">;
type Limits = Schema<"OrgLimits">;
type PlanOffer = Schema<"PlanOffer">;

const offers = offersFixture as Offers;

function card(id: string): PlanOffer {
  const found = offers.plans.find((plan) => plan.id === id);
  if (found === undefined) {
    throw new Error(`no card ${id} in the fixture`);
  }
  return found;
}

/** Free's limits in cetra-control's catalog, as the org holds them. */
const FREE: Limits = {
  units_included: 100000,
  units_cap: 100000,
  ingest_spans_per_sec: 200,
  data_access_days: 30,
  max_seats: 1,
  max_projects: 1,
  max_alert_rules: 1,
  max_active_online_rules: 1,
  max_active_issue_sources: 1,
  max_annotation_queues: 1,
};

/** Starter's limits in cetra-control's catalog. */
const STARTER: Limits = {
  units_included: 200000,
  ingest_spans_per_sec: 2000,
  ingest_burst: 20000,
  data_access_days: 120,
  max_alert_rules: 20,
  max_active_online_rules: 10,
  max_annotation_queues: 3,
  max_active_issue_sources: 3,
};

describe("gains", () => {
  it("lists what Starter adds to Free", () => {
    expect(gains(card("starter"), FREE, [])).toEqual([
      "2× the units",
      "120 days of data",
      "10× the ingest rate",
      "unlimited seats",
      "unlimited projects",
      "20 alert rules",
      "10 online evaluation rules",
      "3 issue sources",
      "3 annotation queues",
    ]);
  });

  it("lists what Pro adds to Free, ending with its feature", () => {
    const items = gains(card("pro"), FREE, []);
    expect(items.slice(0, 3)).toEqual(["4× the units", "5 years of data", "100× the ingest rate"]);
    expect(items.at(-1)).toBe("Retention management");
  });

  it("lists what Pro adds to Starter, with no seats or projects", () => {
    expect(gains(card("pro"), STARTER, [])).toEqual([
      "2× the units",
      "5 years of data",
      "10× the ingest rate",
      "unlimited alert rules",
      "unlimited online evaluation rules",
      "unlimited issue sources",
      "unlimited annotation queues",
      "Retention management",
    ]);
  });

  it("writes the number when the ratio is not a whole number", () => {
    expect(gains(card("pro"), { units_included: 300000 }, [])).toContain("400,000 units");
  });

  it("adds nothing for a limit the org already has unlimited", () => {
    expect(gains(card("pro"), {}, [])).toEqual(["Retention management"]);
  });

  it("writes the number, not a ratio, from a current value of 0", () => {
    expect(gains(card("starter"), { units_included: 0 }, [])).toContain("200,000 units");
  });

  it("writes 365 days as one year", () => {
    const oneYear = { ...card("pro"), limits: { data_access_days: 365 }, features: [] };
    expect(gains(oneYear, { data_access_days: 30 }, [])).toEqual(["1 year of data"]);
  });

  it("adds no feature the org already holds", () => {
    expect(gains(card("pro"), {}, ["retention_management"])).toEqual([]);
  });

  it("never counts the units cap as a gain", () => {
    expect(gains(card("starter"), FREE, []).some((item) => item.includes("cap"))).toBe(false);
  });
});

describe("unlockAnchor", () => {
  it("points to the cheapest upgrade card that grants the feature", () => {
    expect(unlockAnchor(offers, "retention_management", "free")).toEqual({
      anchor: "plan-pro",
      name: "Pro",
    });
  });

  it("points to the add-on when no card grants the feature", () => {
    expect(unlockAnchor(offers, "project_roles", "starter")).toEqual({
      anchor: "add-on-teams",
      name: "Teams",
    });
  });

  it("is undefined for a feature nothing sells", () => {
    expect(unlockAnchor(offers, "saml", "free")).toBeUndefined();
  });
});

describe("isUpgrade", () => {
  it("counts every paid card as an upgrade when the current id is not listed", () => {
    expect(isUpgrade(offers, card("starter"), "gold")).toBe(true);
    expect(isUpgrade(offers, card("free"), "gold")).toBe(false);
  });

  it("counts only the more expensive cards above the current plan", () => {
    expect(isUpgrade(offers, card("pro"), "starter")).toBe(true);
    expect(isUpgrade(offers, card("starter"), "pro")).toBe(false);
    expect(isUpgrade(offers, card("pro"), "pro")).toBe(false);
  });
});

describe("formatPrice", () => {
  it("writes whole dollars without cents, and cents when there are some", () => {
    expect(formatPrice(3000)).toBe("$30");
    expect(formatPrice(0)).toBe("$0");
    expect(formatPrice(2550)).toBe("$25.50");
  });
});

describe("currentPlanId", () => {
  it("is free when the org has no plan id", () => {
    expect(currentPlanId({ name: "Free", add_ons: [], source: "defaults" })).toBe("free");
    expect(currentPlanId({ id: "pro", name: "Pro", add_ons: [], source: "token" })).toBe("pro");
  });
});
