import { useQuery } from "@tanstack/react-query";
import { createFileRoute } from "@tanstack/react-router";
import { Check, ExternalLink, Lock, TriangleAlert } from "lucide-react";
import type { BarShapeProps } from "recharts";
import { Bar, BarChart, CartesianGrid, Legend, XAxis, YAxis } from "recharts";
import { orgUsageQuery } from "@/api/queries-settings";
import type { Schema } from "@/api/types";
import { BucketBar, roundsTop } from "@/components/charts/plot-helpers";
import { type Feature, featureOffer } from "@/components/plan/feature-label";
import { upgradeLabel } from "@/components/plan/plan-kind";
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

export const Route = createFileRoute("/$org/settings/plan")({
  component: OrgPlanPage,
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

const FEATURE_NAMES: Record<Feature, string> = {
  retention_management: "Retention management",
  project_roles: "Project roles",
  sso_enforcement: "SSO enforcement",
  org_sso: "Single sign-on",
  saml: "SAML single sign-on",
  scim: "SCIM provisioning",
  audit_log: "Audit log",
};

const USAGE_CHART: ChartConfig = {
  spans: { label: "Spans", color: "var(--chart-1)" },
  scores: { label: "Scores", color: "var(--chart-2)" },
};
/** The stack of the usage bars, bottom first: the order the segments render in. */
const USAGE_STACK = ["spans", "scores"] as const;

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

/**
 * The outbound upgrade link of this page (D-P-32): the fallback view and the plan's card
 * action, which go to the instance's `entitlements.upgrade_url` in a new tab. The rest of the
 * UI leads here instead (D-P-77). Renders nothing when the instance sets no URL.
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
  const { query, allows, upgradeUrl } = useOrgEntitlements(org);

  if (query.error) {
    throw query.error;
  }

  return (
    <SettingsPage title="Plan" description="What this organization's plan includes.">
      {query.data === undefined ? (
        <>
          <Skeleton className="h-16 w-full" />
          <Skeleton className="h-48 w-full" />
        </>
      ) : (
        <PlanDetails org={org} entitlements={query.data} allows={allows} upgradeUrl={upgradeUrl} />
      )}
    </SettingsPage>
  );
}

type Entitlements = Schema<"OrgEntitlements">;

function PlanDetails({
  org,
  entitlements,
  allows,
  upgradeUrl,
}: {
  org: string;
  entitlements: Entitlements;
  allows: (feature: Feature) => boolean;
  upgradeUrl: string | undefined;
}) {
  const { plan, limits } = entitlements;
  const name = [plan.name, ...plan.add_ons.map(capitalise)].join(" + ");
  const { status, expires_at, grace_ends_at } = plan;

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

  return (
    <>
      <SettingsCard
        title={name}
        description={plan.source === "defaults" ? "Instance defaults apply." : undefined}
        actions={<OutboundUpgradeButton url={upgradeUrl} label={upgradeLabel(plan)} />}
      >
        {status === "grace" && expires_at !== undefined && grace_ends_at !== undefined ? (
          <p role="alert" className="flex items-center gap-2 text-body text-status-warn">
            <TriangleAlert className="size-4 shrink-0" aria-hidden="true" />
            This plan expired on {day(expires_at)}. It stays in effect until {day(grace_ends_at)}.
          </p>
        ) : null}
      </SettingsCard>

      <UsageSection org={org} entitlements={entitlements} />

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
                <span className="flex items-center gap-1 text-muted-foreground">
                  <Lock className="size-4" aria-hidden="true" />
                  {featureOffer(feature)}
                </span>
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
  );
}

function UsageSection({ org, entitlements }: { org: string; entitlements: Entitlements }) {
  const { usage, limits } = entitlements;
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
