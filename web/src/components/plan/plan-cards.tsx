import { Check } from "lucide-react";
import { type ReactNode, useId } from "react";
import type { Schema } from "@/api/types";
import { SettingsCard } from "@/components/settings/settings-card";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from "@/components/ui/table";
import { currentPlanId, formatPrice, gains, isUpgrade } from "./offers";
import { numbers } from "./usage-meter";

type Offers = Schema<"OrgOffers">;
type PlanOffer = Schema<"PlanOffer">;
type Entitlements = Schema<"OrgEntitlements">;

/** The plan cards of the Plan page: the Recommended badge, "You gain", and the checkout links (D-P-77). */
export function PlanCards({
  offers,
  entitlements,
}: {
  offers: Offers;
  entitlements: Entitlements;
}) {
  const current = currentPlanId(entitlements.plan);
  return (
    <div id="plans" className="flex flex-col gap-3">
      <h2 className="text-ui font-medium">Plans</h2>
      <div className="grid gap-4 md:grid-cols-2 xl:grid-cols-3">
        {offers.plans.map((card) => (
          <PlanCard
            key={card.id}
            card={card}
            offers={offers}
            entitlements={entitlements}
            current={current}
          />
        ))}
      </div>
    </div>
  );
}

function PlanCard({
  card,
  offers,
  entitlements,
  current,
}: {
  card: PlanOffer;
  offers: Offers;
  entitlements: Entitlements;
  current: string;
}) {
  const titleId = useId();
  const isCurrent = card.id === current;
  const upgrade = !isCurrent && isUpgrade(offers, card, current);
  const recommended = upgrade && offers.recommended_plan === card.id;
  const gained = upgrade ? gains(card, entitlements.limits, entitlements.features) : [];

  let action: ReactNode = null;
  if (isCurrent) {
    action = (
      <p className="text-body text-muted-foreground" aria-hidden="true">
        Your current plan
      </p>
    );
  } else if (card.checkout_url !== undefined && upgrade) {
    action = (
      <Button asChild variant={recommended ? "default" : "outline"}>
        <a href={card.checkout_url}>Upgrade to {card.name}</a>
      </Button>
    );
  } else if (card.checkout_url !== undefined) {
    action = (
      <Button asChild variant="outline">
        <a href={card.checkout_url}>Switch to {card.name}</a>
      </Button>
    );
  } else if (upgrade) {
    action = <p className="text-body text-muted-foreground">Ask an owner to upgrade.</p>;
  }

  return (
    <article
      id={`plan-${card.id}`}
      aria-labelledby={titleId}
      className="flex flex-col gap-4 rounded-lg border bg-card p-5 text-card-foreground"
    >
      <div className="flex flex-col gap-2">
        <div className="flex flex-wrap items-center gap-2">
          <h3 id={titleId} className="text-ui font-medium">
            {card.name}
          </h3>
          {isCurrent ? <Badge variant="secondary">Current plan</Badge> : null}
          {recommended ? <Badge>Recommended</Badge> : null}
        </div>
        <p className="text-body">
          <span className="text-title font-medium">{formatPrice(card.price_cents)}</span>{" "}
          <span className="text-muted-foreground">/month</span>
        </p>
      </div>
      <ul className="flex flex-col gap-2">
        {card.points.map((point) => (
          <li key={point} className="flex items-start gap-2 text-body">
            <Check className="mt-0.5 size-4 shrink-0" aria-hidden="true" />
            <span>{point}</span>
          </li>
        ))}
      </ul>
      {gained.length > 0 ? (
        <p className="text-body text-muted-foreground">You gain: {gained.join(", ")}.</p>
      ) : null}
      {action === null ? null : (
        <div className="mt-auto flex flex-wrap items-center gap-3">{action}</div>
      )}
    </article>
  );
}

/** The add-ons of the Plan page: where each is sold, and whether the org has it. */
export function AddOnCards({
  offers,
  entitlements,
}: {
  offers: Offers;
  entitlements: Entitlements;
}) {
  if (offers.add_ons.length === 0) {
    return null;
  }
  const current = currentPlanId(entitlements.plan);
  return (
    <SettingsCard title="Add-ons">
      <div className="grid gap-4 md:grid-cols-2">
        {offers.add_ons.map((addOn) => {
          const included = entitlements.plan.add_ons.includes(addOn.id);
          const onPlan = addOn.plans.includes(current);
          const planNames = offers.plans
            .filter((plan) => addOn.plans.includes(plan.id))
            .map((plan) => plan.name);
          const [firstPlan] = addOn.plans;
          const firstName = offers.plans.find((plan) => plan.id === firstPlan)?.name;

          let action: ReactNode = null;
          if (addOn.checkout_url !== undefined && onPlan && !included) {
            action = (
              <Button asChild variant="outline">
                <a href={addOn.checkout_url}>Add {addOn.name}</a>
              </Button>
            );
          } else if (!onPlan && firstPlan !== undefined) {
            action = (
              <a className="text-body underline underline-offset-4" href={`#plan-${firstPlan}`}>
                See {firstName ?? firstPlan}
              </a>
            );
          }

          return (
            <AddOnCard
              key={addOn.id}
              addOn={addOn}
              included={included}
              planNames={planNames}
              action={action}
            />
          );
        })}
      </div>
    </SettingsCard>
  );
}

function AddOnCard({
  addOn,
  included,
  planNames,
  action,
}: {
  addOn: Offers["add_ons"][number];
  included: boolean;
  planNames: string[];
  action: ReactNode;
}) {
  const titleId = useId();
  return (
    <article
      id={`add-on-${addOn.id}`}
      aria-labelledby={titleId}
      className="flex flex-col gap-3 rounded-lg border p-5"
    >
      <div className="flex flex-wrap items-center gap-2">
        <h3 id={titleId} className="text-ui font-medium">
          {addOn.name}
        </h3>
        {included ? <Badge variant="secondary">Included</Badge> : null}
      </div>
      <p className="text-body">
        <span className="font-medium">{formatPrice(addOn.price_cents)}</span>{" "}
        <span className="text-muted-foreground">/month</span>
      </p>
      <ul className="flex flex-col gap-2">
        {addOn.points.map((point) => (
          <li key={point} className="flex items-start gap-2 text-body">
            <Check className="mt-0.5 size-4 shrink-0" aria-hidden="true" />
            <span>{point}</span>
          </li>
        ))}
      </ul>
      {planNames.length > 0 ? (
        <p className="text-body text-muted-foreground">Available on {planNames.join(", ")}.</p>
      ) : null}
      {action === null ? null : (
        <div className="mt-auto flex flex-wrap items-center gap-3">{action}</div>
      )}
    </article>
  );
}

/** Usage credits: Q's price tiers, Buy credits for a paid plan, and the balance on the billing page. */
export function CreditsCard({
  offers,
  entitlements,
}: {
  offers: Offers;
  entitlements: Entitlements;
}) {
  const credits = offers.credits;
  if (credits === undefined) {
    return null;
  }
  const currentCard = offers.plans.find((plan) => plan.id === currentPlanId(entitlements.plan));
  const paid = currentCard?.paid === true;
  return (
    <SettingsCard title="Usage credits">
      <p className="text-body text-muted-foreground">
        Prepaid usage beyond your plan's units, from ${numbers.format(credits.min_dollars)} to $
        {numbers.format(credits.max_dollars)}.
      </p>
      <Table aria-label="Credit prices">
        <TableHeader>
          <TableRow>
            <TableHead>Units this month</TableHead>
            <TableHead className="text-right">Price</TableHead>
          </TableRow>
        </TableHeader>
        <TableBody>
          {credits.rows.map((row) => (
            <TableRow key={row.range}>
              <TableCell>{row.range}</TableCell>
              <TableCell className="text-right tabular-nums">{row.price}</TableCell>
            </TableRow>
          ))}
        </TableBody>
      </Table>
      <div className="flex flex-wrap items-center gap-3">
        {credits.buy_url !== undefined && paid ? (
          <Button asChild variant="outline">
            <a href={credits.buy_url}>Buy credits</a>
          </Button>
        ) : null}
        <a className="text-body underline underline-offset-4" href={offers.billing_url}>
          See your balance
        </a>
      </div>
    </SettingsCard>
  );
}

/** Cetra-control's comparison rows, one column per plan. */
export function Comparison({ offers }: { offers: Offers }) {
  return (
    <SettingsCard title="Compare plans">
      <Table aria-label="Compare plans">
        <TableHeader>
          <TableRow>
            <TableHead />
            {offers.plans.map((plan) => (
              <TableHead key={plan.id} className="text-right">
                {plan.name}
              </TableHead>
            ))}
          </TableRow>
        </TableHeader>
        <TableBody>
          {offers.comparison.map((row) => (
            <TableRow key={row.key}>
              <TableHead
                scope="row"
                className="font-normal tracking-normal normal-case text-foreground"
              >
                {row.label}
              </TableHead>
              {offers.plans.map((plan) => (
                <TableCell key={plan.id} className="text-right tabular-nums">
                  {row.cells.find((cell) => cell.plan === plan.id)?.text ?? ""}
                </TableCell>
              ))}
            </TableRow>
          ))}
        </TableBody>
      </Table>
    </SettingsCard>
  );
}
