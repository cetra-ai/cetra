import type { Schema } from "@/api/types";
import { numbers } from "./usage-meter";

type Offers = Schema<"OrgOffers">;
type PlanOffer = Schema<"PlanOffer">;
type OrgPlan = Schema<"OrgPlan">;

/** "$30", "$150", "$0", "$25.50". */
export function formatPrice(cents: number): string {
  const dollars = `$${numbers.format(Math.floor(cents / 100))}`;
  const rest = cents % 100;
  return rest === 0 ? dollars : `${dollars}.${String(rest).padStart(2, "0")}`;
}

/** The org's current plan among the offers: `plan.id`, or "free" when absent. */
export function currentPlanId(plan: OrgPlan): string {
  return plan.id ?? "free";
}

/**
 * The cards above the current plan: price higher than the current card's (all paid cards when
 * the current id is not listed).
 */
export function isUpgrade(offers: Offers, card: PlanOffer, currentId: string): boolean {
  const current = offers.plans.find((plan) => plan.id === currentId);
  return current === undefined ? card.paid : card.price_cents > current.price_cents;
}
