import { Bar, BarChart, CartesianGrid, ReferenceLine, Tooltip, XAxis, YAxis } from "recharts";
import type { Schema } from "@/api/types";
import type { CountBucket } from "@/components/charts/count-bar-chart";
import { AXIS_TICK, axisStyle, BAR_RADIUS, formatTick } from "@/components/charts/plot-helpers";
import {
  OCCURRENCE_DAYS,
  type OccurrenceMark,
  occurrenceBuckets,
  occurrenceMarks,
  occurrenceWindow,
} from "@/components/issues/occurrence-window";
import { type ChartConfig, ChartContainer } from "@/components/ui/chart";
import { axisTicks } from "@/lib/dashboards/format";
import { formatTimestamp } from "@/lib/format";
import { type TimeZoneSetting, useTimeZone } from "@/lib/settings";

export {
  OCCURRENCE_DAYS,
  type OccurrenceMark,
  occurrenceBuckets,
  occurrenceMarks,
  occurrenceWindow,
};

const MARK_COLOR: Record<OccurrenceMark["label"], string> = {
  Resolved: "var(--status-ok)",
  Regressed: "var(--status-error)",
};

/**
 * Occurrences of an issue per UTC day over the last 14 days, with Y-axis scale and gridlines, and
 * a labelled line on each day of `marks` (resolved, regressed).
 */
export function OccurrenceChart({
  days,
  fromMs,
  marks = [],
}: {
  days: readonly Pick<Schema<"IssueDay">, "day" | "count">[];
  fromMs: number;
  marks?: readonly OccurrenceMark[];
}) {
  const zone = useTimeZone();
  const rows = occurrenceBuckets(days, fromMs);
  const style = axisStyle(rows);
  const max = rows.reduce((peak, row) => Math.max(peak, row.count ?? 0), 0);
  const yAxis = axisTicks("count", max);
  const config = {
    count: { label: "Occurrences", color: "var(--chart-1)" },
  } satisfies ChartConfig;

  return (
    <div
      role="img"
      aria-label={
        marks.length > 0
          ? `Occurrences per day, ${marks.map((mark) => mark.label.toLowerCase()).join(" then ")}`
          : "Occurrences per day"
      }
      className="h-24 w-full select-none"
    >
      <ChartContainer
        config={config}
        initialDimension={{ width: 640, height: 96 }}
        className="aspect-auto h-24 w-full"
      >
        <BarChart
          data={rows}
          barCategoryGap="20%"
          maxBarSize={28}
          margin={{ top: marks.length > 0 ? 18 : 6, right: 12, bottom: 0, left: 0 }}
          accessibilityLayer={false}
        >
          <CartesianGrid
            stroke="var(--border)"
            strokeDasharray="2 3"
            strokeOpacity={0.65}
            vertical={false}
          />
          <XAxis
            dataKey="time"
            tick={{ ...AXIS_TICK, fontSize: 10 }}
            padding={{ left: 8, right: 8 }}
            tickFormatter={(value) => formatTick(value, zone, style)}
            minTickGap={40}
            height={20}
            tickMargin={4}
            axisLine={false}
            tickLine={false}
          />
          <YAxis
            width={36}
            tick={AXIS_TICK}
            ticks={yAxis.ticks}
            interval={0}
            domain={[0, yAxis.ticks.at(-1) ?? "auto"]}
            tickFormatter={(value) => (typeof value === "number" ? yAxis.format(value) : "")}
            axisLine={false}
            tickLine={false}
          />
          <Tooltip
            cursor={{ fill: "var(--muted-foreground)", fillOpacity: 0.12 }}
            content={<OccurrenceTooltip zone={zone} />}
          />
          {marks.map((mark) => (
            <ReferenceLine
              key={`${mark.label}-${mark.time}`}
              x={mark.time}
              stroke={MARK_COLOR[mark.label]}
              strokeDasharray="3 3"
              label={{
                value: mark.label,
                position: "top",
                fill: MARK_COLOR[mark.label],
                fontSize: 10,
              }}
            />
          ))}
          <Bar
            dataKey="count"
            fill="var(--chart-1)"
            radius={[BAR_RADIUS, BAR_RADIUS, 0, 0]}
            isAnimationActive={false}
          />
        </BarChart>
      </ChartContainer>
    </div>
  );
}

function OccurrenceTooltip({
  active,
  payload,
  zone,
}: {
  active?: boolean;
  payload?: ReadonlyArray<{ payload?: CountBucket }>;
  zone: TimeZoneSetting;
}) {
  const row = payload?.[0]?.payload;
  if (!active || !row || row.count === null) {
    return null;
  }
  return (
    <div className="grid min-w-32 gap-1 rounded-lg border bg-popover px-2.5 py-1.5 text-caption card-elevated">
      <div className="font-mono text-caption text-muted-foreground">
        {formatTimestamp(new Date(row.time).toISOString(), zone, "datetime")}
      </div>
      <div className="flex items-center justify-between gap-4">
        <span className="text-muted-foreground">Occurrences</span>
        <span className="font-mono tabular-nums">{row.count}</span>
      </div>
    </div>
  );
}
