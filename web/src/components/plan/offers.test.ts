import { describe, expect, it } from "vitest";
import type { Schema } from "@/api/types";
import offersFixture from "../../../../fixtures/api/static/org-offers.json";
import { currentPlanId, formatPrice, isUpgrade } from "./offers";

type Offers = Schema<"OrgOffers">;
type PlanOffer = Schema<"PlanOffer">;

const offers = offersFixture as Offers;

function card(id: string): PlanOffer {
  const found = offers.plans.find((plan) => plan.id === id);
  if (found === undefined) {
    throw new Error(`no card ${id} in the fixture`);
  }
  return found;
}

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
