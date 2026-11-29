import { useQuery } from "@tanstack/react-query";
import { createFileRoute } from "@tanstack/react-router";
import { Check, ExternalLink, Lock, TriangleAlert } from "lucide-react";
import { type ReactNode, useEffect, useRef, useState } from "react";
import type { BarShapeProps } from "recharts";
import { Bar, BarChart, CartesianGrid, Legend, XAxis, YAxis } from "recharts";
import { orgEntitlementsQuery, orgOffersQuery, orgUsageQuery } from "@/api/queries-settings";
import type { Schema } from "@/api/types";
import { BucketBar, roundsTop } from "@/components/charts/plot-helpers";
import { FEATURE_NAMES, type Feature, featureOffer } from "@/components/plan/feature-label";
import { currentPlanId, unlockAnchor } from "@/components/plan/offers";
import { AddOnCards, Comparison, CreditsCard, PlanCards } from "@/components/plan/plan-cards";
import { upgradeLabel } from "@/components/plan/plan-kind";
import { usageMessage } from "@/components/plan/usage-banner";
import { day, numbers, UsageMeter } from "@/components/plan/usage-meter";
import { useOrgEntitlements } from "@/components/plan/use-org-entitlements";
import { SettingsCard } from "@/components/settings/settings-card";
import { SettingsPage } from "@/components/settings/settings-page";
import { Button } from "@/components/ui/button";
import {
  type ChartConfig,
  ChartContainer,
  ChartTooltip,
  ChartTooltipContent,
} from "@/components/ui/chart";
import { Skeleton } from "@/components/ui/skeleton";
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from "@/components/ui/table";
import { formatBytes, formatCost } from "@/lib/format";

type CheckoutResult = "done" | "cancelled";

export const Route = createFileRoute("/$org/settings/plan")({
  component: OrgPlanPage,
  validateSearch: (search: Record<string, unknown>): { checkout?: CheckoutResult } => ({
    checkout:
      search.checkout === "done" || search.checkout === "cancelled" ? search.checkout : undefined,
  }),
});

const FEATURES: Feature[] = [
  "retention_management",
  "project_roles",
  "sso_enforcement",
  "org_sso",
  "saml",
  "scim",
  "audit_log",
];

const USAGE_CHART: ChartConfig = {
  spans: { label: "Spans", color: "var(--chart-1)" },
  scores: { label: "Scores", color: "var(--chart-2)" },
};
/** The stack of the usage bars, bottom first: the order the segments render in. */
const USAGE_STACK = ["spans", "scores"] as const;

/** How long the checkout notice waits for the new plan before it asks the user to reload. */
const CHECKOUT_WAIT_MS = 60_000;

function formatLimit(value: number | undefined): string {
  return value === undefined ? "unlimited" : numbers.format(value);
}

/** The org's audit retention: unset is the instance's default, 0 is kept forever. */
function auditRetention(days: number | undefined): string {
  if (days === undefined) {
    return "Instance default";
  }
  return days === 0 ? "Kept forever" : `${numbers.format(days)} days`;
}

function capitalise(word: string): string {
  return word.charAt(0).toUpperCase() + word.slice(1);
}

type Entitlements = Schema<"OrgEntitlements">;
type Offers = Schema<"OrgOffers">;

/** The plan and its add-ons, as the plan card's title names them. */
function planName(entitlements: Entitlements): string {
  return [entitlements.plan.name, ...entitlements.plan.add_ons.map(capitalise)].join(" + ");
}

/** Changes when the plan or its add-ons change (the checkout wait compares it). */
function planKey(entitlements: Entitlements): string {
  return [entitlements.plan.id ?? "free", ...entitlements.plan.add_ons].join("+");
}

/** The offers as the page has them: loading, unavailable (today's view), or loaded. */
type OffersState =
  | { status: "pending" }
  | { status: "error" }
  | { status: "ready"; offers: Offers };

/**
 * The outbound upgrade link of the fallback view (D-P-32): the instance's
 * `entitlements.upgrade_url`, in a new tab. Renders nothing when the instance sets no URL.
 */
function OutboundUpgradeButton({ url, label }: { url: string | undefined; label: string }) {
  if (url === undefined) {
    return null;
  }
  return (
    <Button asChild size="sm" variant="outline">
      <a href={url} target="_blank" rel="noopener noreferrer">
        {label}
        <ExternalLink aria-hidden="true" />
      </a>
    </Button>
  );
}

function OrgPlanPage() {
  const { org } = Route.useParams();
  const { checkout } = Route.useSearch();
  const { query, allows, upgradeUrl } = useOrgEntitlements(org);
  const offers = useQuery(orgOffersQuery(org));

  if (query.error && query.data === undefined) {
    throw query.error;
  }

  const offersState: OffersState =
    offers.data !== undefined
      ? { status: "ready", offers: offers.data }
      : offers.isError
        ? { status: "error" }
        : { status: "pending" };

  return (
    <SettingsPage title="Plan" description="What this organization's plan includes.">
      {checkout === undefined ? null : <CheckoutNotice org={org} checkout={checkout} />}
      {query.data === undefined ? (
        <>
          <Skeleton className="h-16 w-full" />
          <Skeleton className="h-48 w-full" />
        </>
      ) : (
        <PlanDetails
          org={org}
          entitlements={query.data}
          allows={allows}
          upgradeUrl={upgradeUrl}
          offers={offersState}
        />
      )}
    </SettingsPage>
  );
}

/**
 * The notice after Stripe Checkout (D-P-77). On `done` it polls the entitlements every 2 s for a
 * minute, until the plan changes: the payment is confirmed a few seconds later by the push.
 */
function CheckoutNotice({ org, checkout }: { org: string; checkout: CheckoutResult }) {
  const [startedAt] = useState(() => Date.now());
  // The plan as it was when the wait began: the first data the notice sees.
  const initial = useRef<string | undefined>(undefined);
  const [waited, setWaited] = useState(false);

  useEffect(() => {
    if (checkout !== "done") {
      return;
    }
    const timer = window.setTimeout(() => setWaited(true), CHECKOUT_WAIT_MS);
    return () => window.clearTimeout(timer);
  }, [checkout]);

  const { data } = useQuery({
    ...orgEntitlementsQuery(org),
    refetchInterval: (query) => {
      if (checkout !== "done" || query.state.data === undefined) {
        return false;
      }
      if (initial.current === undefined) {
        initial.current = planKey(query.state.data);
      }
      const unchanged = planKey(query.state.data) === initial.current;
      return unchanged && Date.now() - startedAt < CHECKOUT_WAIT_MS ? 2000 : false;
    },
  });

  let text: string;
  if (checkout === "cancelled") {
    text = "Checkout was cancelled. Nothing changed.";
  } else if (
    data !== undefined &&
    initial.current !== undefined &&
    planKey(data) !== initial.current
  ) {
    text = `Your plan is now ${planName(data)}.`;
  } else if (waited) {
    text = "Payment received. If the plan above has not changed yet, reload this page in a minute.";
  } else {
    text = "Thanks. Your new plan applies as soon as the payment is confirmed.";
  }
  return (
    <p role="status" className="text-body">
      {text}
    </p>
  );
}

function PlanDetails({
  org,
  entitlements,
  allows,
  upgradeUrl,
  offers,
}: {
  org: string;
  entitlements: Entitlements;
  allows: (feature: Feature) => boolean;
  upgradeUrl: string | undefined;
  offers: OffersState;
}) {
  const { plan, limits } = entitlements;
  const name = planName(entitlements);
  const { status, expires_at, grace_ends_at } = plan;
  const selling = offers.status === "ready" ? offers.offers : undefined;

  const limitRows: [string, string][] = [
    ["Units per month (included)", formatLimit(limits.units_included)],
    ["Monthly cap", formatLimit(limits.units_cap)],
    ["Ingest rate (spans/s)", formatLimit(limits.ingest_spans_per_sec)],
    ["Ingest burst", formatLimit(limits.ingest_burst)],
    [
      "Data access",
      limits.data_access_days === undefined
        ? "unlimited"
        : `${numbers.format(limits.data_access_days)} days`,
    ],
    ["Seats", formatLimit(limits.max_seats)],
    ["Projects", formatLimit(limits.max_projects)],
    ["Alert rules", formatLimit(limits.max_alert_rules)],
    ["Active online evaluation rules", formatLimit(limits.max_active_online_rules)],
    ["Active issue sources", formatLimit(limits.max_active_issue_sources)],
    ["Annotation queues", formatLimit(limits.max_annotation_queues)],
    ["Audit retention", auditRetention(limits.audit_retention_days)],
  ];

  let planAction: ReactNode;
  if (selling !== undefined) {
    planAction = (
      <Button asChild size="sm" variant="outline">
        <a href={selling.billing_url}>Manage card and invoices</a>
      </Button>
    );
  } else if (offers.status === "error") {
    planAction = <OutboundUpgradeButton url={upgradeUrl} label={upgradeLabel(plan)} />;
  }

  return (
    <>
      <SettingsCard
        title={name}
        description={plan.source === "defaults" ? "Instance defaults apply." : undefined}
        actions={planAction}
      >
        {status === "grace" && expires_at !== undefined && grace_ends_at !== undefined ? (
          <p role="alert" className="flex items-center gap-2 text-body text-status-warn">
            <TriangleAlert className="size-4 shrink-0" aria-hidden="true" />
            This plan expired on {day(expires_at)}. It stays in effect until {day(grace_ends_at)}.
          </p>
        ) : null}
      </SettingsCard>

      <UsageSection org={org} entitlements={entitlements} plansLink={selling !== undefined} />

      {offers.status === "pending" ? <Skeleton className="h-64 w-full" /> : null}

      {selling === undefined ? null : (
        <>
          <PlanCards offers={selling} entitlements={entitlements} />
          <AddOnCards offers={selling} entitlements={entitlements} />
          <CreditsCard offers={selling} entitlements={entitlements} />
          <Comparison offers={selling} />
        </>
      )}

      {offers.status === "pending" ? null : (
        <>
          <SettingsCard title="Features">
            <ul className="flex flex-col divide-y rounded-md border">
              {FEATURES.map((feature) => (
                <li
                  key={feature}
                  className="flex items-center justify-between gap-4 px-3 py-2 text-body"
                >
                  <span>{FEATURE_NAMES[feature]}</span>
                  {allows(feature) ? (
                    <span className="flex items-center gap-1 text-muted-foreground">
                      <Check className="size-4" aria-hidden="true" />
                      Included
                    </span>
                  ) : (
                    <LockedFeature
                      feature={feature}
                      offers={selling}
                      current={currentPlanId(plan)}
                    />
                  )}
                </li>
              ))}
            </ul>
          </SettingsCard>

          <SettingsCard title="Limits">
            <Table aria-label="Limits">
              <TableHeader>
                <TableRow>
                  <TableHead>Limit</TableHead>
                  <TableHead className="text-right">Value</TableHead>
                </TableRow>
              </TableHeader>
              <TableBody>
                {limitRows.map(([label, value]) => (
                  <TableRow key={label}>
                    <TableCell>{label}</TableCell>
                    <TableCell className="text-right tabular-nums">{value}</TableCell>
                  </TableRow>
                ))}
              </TableBody>
            </Table>
          </SettingsCard>
        </>
      )}
    </>
  );
}

/**
 * A feature the plan lacks. With offers, it links to the cheapest card or add-on that unlocks
 * it (D-P-77); without, it says what unlocks it (D-P-15).
 */
function LockedFeature({
  feature,
  offers,
  current,
}: {
  feature: Feature;
  offers: Offers | undefined;
  current: string;
}) {
  const unlock = offers === undefined ? undefined : unlockAnchor(offers, feature, current);
  return (
    <span className="flex items-center gap-1 text-muted-foreground">
      <Lock className="size-4" aria-hidden="true" />
      {unlock === undefined ? (
        featureOffer(feature)
      ) : (
        <a className="underline underline-offset-4" href={`#${unlock.anchor}`}>
          {unlock.anchor.startsWith("plan-")
            ? `Available on ${unlock.name}`
            : `Available with the ${unlock.name} add-on`}
        </a>
      )}
    </span>
  );
}

function UsageSection({
  org,
  entitlements,
  plansLink,
}: {
  org: string;
  entitlements: Entitlements;
  plansLink: boolean;
}) {
  const { usage, limits, plan } = entitlements;
  const query = useQuery(orgUsageQuery(org));

  if (query.error) {
    throw query.error;
  }

  return (
    <SettingsCard title="Usage this month">
      <UsageMeter
        units={usage.units}
        resetsAt={usage.resets_at}
        included={limits.units_included}
        cap={limits.units_cap}
      />
      <p className="text-caption text-muted-foreground">Counted live on this server.</p>
      {usage.notice === "warning" || usage.notice === "reached" ? (
        <div role="alert" className="flex flex-wrap items-center gap-2 text-body">
          <span>{usageMessage(entitlements)}</span>
          {plansLink ? (
            <Button asChild size="sm" variant="outline">
              <a href="#plans">{upgradeLabel(plan)}</a>
            </Button>
          ) : null}
        </div>
      ) : null}
      {query.data === undefined ? (
        <Skeleton className="h-48 w-full" />
      ) : query.data.days.length === 0 ? (
        <p className="text-body text-muted-foreground">No usage this month.</p>
      ) : (
        <>
          <ChartContainer
            config={USAGE_CHART}
            role="img"
            aria-label="Daily units"
            className="aspect-auto h-64 w-full"
          >
            <BarChart data={query.data.days} margin={{ top: 8, right: 8, bottom: 0, left: 0 }}>
              <CartesianGrid vertical={false} />
              <XAxis dataKey="day" tickLine={false} axisLine={false} tickMargin={8} />
              <YAxis tickLine={false} axisLine={false} width={56} />
              <ChartTooltip content={<ChartTooltipContent />} />
              <Legend />
              <Bar
                dataKey="spans"
                stackId="units"
                fill="var(--color-spans)"
                shape={(props: BarShapeProps) => (
                  <BucketBar {...props} roundTop={roundsTop(props.payload, "spans", USAGE_STACK)} />
                )}
              />
              <Bar
                dataKey="scores"
                stackId="units"
                fill="var(--color-scores)"
                shape={(props: BarShapeProps) => (
                  <BucketBar
                    {...props}
                    roundTop={roundsTop(props.payload, "scores", USAGE_STACK)}
                  />
                )}
              />
            </BarChart>
          </ChartContainer>
          <UsageTotals days={query.data.days} />
        </>
      )}
    </SettingsCard>
  );
}

function UsageTotals({ days }: { days: Schema<"OrgUsage">["days"] }) {
  const totals = days.reduce(
    (sum, row) => ({
      spans: sum.spans + row.spans,
      scores: sum.scores + row.scores,
      units: sum.units + row.units,
      bytes: sum.bytes + row.bytes,
      cost: sum.cost + row.judge_cost_usd,
    }),
    { spans: 0, scores: 0, units: 0, bytes: 0, cost: 0 },
  );

  return (
    <Table aria-label="Usage totals">
      <TableHeader>
        <TableRow>
          <TableHead className="text-right">Spans</TableHead>
          <TableHead className="text-right">Scores</TableHead>
          <TableHead className="text-right">Units</TableHead>
          <TableHead className="text-right">Bytes</TableHead>
          <TableHead className="text-right">Judge cost</TableHead>
        </TableRow>
      </TableHeader>
      <TableBody>
        <TableRow>
          <TableCell className="text-right tabular-nums">{numbers.format(totals.spans)}</TableCell>
          <TableCell className="text-right tabular-nums">{numbers.format(totals.scores)}</TableCell>
          <TableCell className="text-right tabular-nums">{numbers.format(totals.units)}</TableCell>
          <TableCell className="text-right tabular-nums">{formatBytes(totals.bytes)}</TableCell>
          <TableCell className="text-right tabular-nums">{formatCost(totals.cost)}</TableCell>
        </TableRow>
      </TableBody>
    </Table>
  );
}
