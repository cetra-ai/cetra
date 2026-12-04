import { Bar, BarChart, CartesianGrid, ReferenceLine, Tooltip, XAxis, YAxis } from "recharts";
import type { Schema } from "@/api/types";
import type { CountBucket } from "@/components/charts/count-bar-chart";
import { AXIS_TICK, axisStyle, BAR_RADIUS, formatTick } from "@/components/charts/plot-helpers";
import { type ChartConfig, ChartContainer } from "@/components/ui/chart";
import { axisTicks } from "@/lib/dashboards/format";
import { formatTimestamp } from "@/lib/format";
import { epochMs } from "@/lib/metrics";
import { type TimeZoneSetting, useTimeZone } from "@/lib/settings";

/** Days the occurrence chart shows, the last one included (D-IC-16). */
export const OCCURRENCE_DAYS = 14;

const DAY_MS = 24 * 60 * 60 * 1000;

/**
 * The period of the chart: the start of the UTC day `OCCURRENCE_DAYS - 1` days before the day
 * of `now`, up to `now`. `fromMs` is the first bucket's start.
 */
export function occurrenceWindow(now: number): { from: string; to: string; fromMs: number } {
  const date = new Date(now);
  const today = Date.UTC(date.getUTCFullYear(), date.getUTCMonth(), date.getUTCDate());
  const fromMs = today - (OCCURRENCE_DAYS - 1) * DAY_MS;
  return { from: new Date(fromMs).toISOString(), to: date.toISOString(), fromMs };
}

/** One bucket per day from `fromMs`, oldest first. A day the API leaves out counts zero. */
export function occurrenceBuckets(
  days: readonly Pick<Schema<"IssueDay">, "day" | "count">[],
  fromMs: number,
): CountBucket[] {
  const counts = new Map<number, number>();
  for (const day of days) {
    const time = epochMs(day.day);
    if (time !== undefined) {
      counts.set(time, day.count);
    }
  }
  return Array.from({ length: OCCURRENCE_DAYS }, (_, index) => {
    const time = fromMs + index * DAY_MS;
    return { time, count: counts.get(time) ?? 0 };
  });
}

/** A day of the chart when the issue was resolved, or when it happened again after that. */
export type OccurrenceMark = { time: number; label: "Resolved" | "Regressed" };

const MARK_COLOR: Record<OccurrenceMark["label"], string> = {
  Resolved: "var(--status-ok)",
  Regressed: "var(--status-error)",
};

/**
 * The marks of `events` on the chart's days from `fromMs`: a change to `resolved` is "Resolved",
 * a `regressed` event "Regressed", each on its UTC day. Events outside the 14 days are left out.
 */
export function occurrenceMarks(
  events: readonly Pick<Schema<"IssueEvent">, "kind" | "at" | "to_value">[],
  fromMs: number,
): OccurrenceMark[] {
  const toMs = fromMs + OCCURRENCE_DAYS * DAY_MS;
  const marks: OccurrenceMark[] = [];
  for (const event of events) {
    const label =
      event.kind === "regressed"
        ? "Regressed"
        : event.kind === "state_changed" && event.to_value === "resolved"
          ? "Resolved"
          : undefined;
    const at = epochMs(event.at);
    if (label === undefined || at === undefined || at < fromMs || at >= toMs) {
      continue;
    }
    const time = Math.floor(at / DAY_MS) * DAY_MS;
    if (!marks.some((mark) => mark.time === time && mark.label === label)) {
      marks.push({ time, label });
    }
  }
  return marks.sort((left, right) => left.time - right.time);
}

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
