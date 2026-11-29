import type { Schema } from "@/api/types";
import { FEATURE_NAMES, type Feature } from "./feature-label";
import { numbers } from "./usage-meter";

type Offers = Schema<"OrgOffers">;
type PlanOffer = Schema<"PlanOffer">;
type Limits = Schema<"OrgLimits">;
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

/** Whether a card's limit grows on the org's: unlimited, or larger. A current unlimited limit never grows. */
function grows(card: number | undefined, current: number | undefined): boolean {
  if (current === undefined) {
    return false;
  }
  return card === undefined || card > current;
}

/** The card's limit as a whole multiple of the current one, when that is an integer of at least 2. */
function wholeRatio(card: number, current: number): number | undefined {
  if (current <= 0) {
    return undefined;
  }
  const ratio = card / current;
  return Number.isInteger(ratio) && ratio >= 2 ? ratio : undefined;
}

/** The count limits of "You gain", with the noun of their text. */
const COUNT_GAINS = [
  ["max_seats", "seats"],
  ["max_projects", "projects"],
  ["max_alert_rules", "alert rules"],
  ["max_active_online_rules", "online evaluation rules"],
  ["max_active_issue_sources", "issue sources"],
  ["max_annotation_queues", "annotation queues"],
] as const;

/** "You gain" items for `card` against the org's `limits` and `features` (D-P-77). */
export function gains(card: PlanOffer, limits: Limits, features: Feature[]): string[] {
  const items: string[] = [];
  const offered = card.limits;

  if (grows(offered.units_included, limits.units_included)) {
    const included = offered.units_included;
    if (included === undefined) {
      items.push("unlimited units");
    } else {
      const ratio = wholeRatio(included, limits.units_included ?? 0);
      items.push(ratio === undefined ? `${numbers.format(included)} units` : `${ratio}× the units`);
    }
  }

  if (grows(offered.data_access_days, limits.data_access_days)) {
    const days = offered.data_access_days;
    if (days === undefined) {
      items.push("unlimited data access");
    } else if (days % 365 === 0) {
      const years = days / 365;
      items.push(`${numbers.format(years)} ${years === 1 ? "year" : "years"} of data`);
    } else {
      items.push(`${numbers.format(days)} days of data`);
    }
  }

  if (grows(offered.ingest_spans_per_sec, limits.ingest_spans_per_sec)) {
    const rate = offered.ingest_spans_per_sec;
    if (rate === undefined) {
      items.push("unlimited ingest");
    } else {
      const ratio = wholeRatio(rate, limits.ingest_spans_per_sec ?? 0);
      items.push(
        ratio === undefined
          ? `${numbers.format(rate)} spans/s ingest`
          : `${ratio}× the ingest rate`,
      );
    }
  }

  for (const [key, noun] of COUNT_GAINS) {
    if (grows(offered[key], limits[key])) {
      const count = offered[key];
      items.push(count === undefined ? `unlimited ${noun}` : `${numbers.format(count)} ${noun}`);
    }
  }

  for (const feature of card.features) {
    if (!features.includes(feature)) {
      items.push(FEATURE_NAMES[feature]);
    }
  }
  return items;
}

/**
 * The anchor of the cheapest upgrade card, else add-on, that grants `feature`: "plan-pro",
 * "add-on-teams". Undefined when none does.
 */
export function unlockAnchor(
  offers: Offers,
  feature: Feature,
  currentId: string,
): { anchor: string; name: string } | undefined {
  const byPrice = (a: { price_cents: number }, b: { price_cents: number }) =>
    a.price_cents - b.price_cents;
  const plan = offers.plans
    .filter((card) => card.features.includes(feature) && isUpgrade(offers, card, currentId))
    .sort(byPrice)[0];
  if (plan !== undefined) {
    return { anchor: `plan-${plan.id}`, name: plan.name };
  }
  const addOn = offers.add_ons.filter((item) => item.features.includes(feature)).sort(byPrice)[0];
  if (addOn !== undefined) {
    return { anchor: `add-on-${addOn.id}`, name: addOn.name };
  }
  return undefined;
}
