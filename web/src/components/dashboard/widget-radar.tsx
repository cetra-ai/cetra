import { PolarAngleAxis, PolarGrid, PolarRadiusAxis, Radar, RadarChart, Tooltip } from "recharts";
import { AXIS_TICK } from "@/components/charts/plot-helpers";
import { type ChartConfig, ChartContainer } from "@/components/ui/chart";
import { axisTicks, formatValue, type MeasureKind } from "@/lib/dashboards/format";
import type { TablePlot } from "@/lib/dashboards/plot";

export type WidgetRadarProps = {
  title: string;
  plot: TablePlot;
  compare: boolean;
  onGroup?: (group: string) => void;
};

type RadarPoint = {
  group: string;
  current: number;
  previous: number | null;
};

const MAX_SPOKE_LABEL = 18;

/** Truncates long spoke labels for the polar angle axis while keeping full labels in tooltips. */
export function truncateSpokeLabel(label: string): string {
  return label.length > MAX_SPOKE_LABEL ? `${label.slice(0, MAX_SPOKE_LABEL - 1)}…` : label;
}

/**
 * Formats a signed delta safely for all measure kinds, including durations where `formatDuration`
 * clamps non-positive values to `"0ms"`.
 */
export function formatSignedDelta(kind: MeasureKind, delta: number): string {
  const sign = delta > 0 ? "+" : delta < 0 ? "−" : "";
  return `${sign}${formatValue(kind, Math.abs(delta))}`;
}

/**
 * Multi-spoke evaluation polygon chart across breakdown groups, with an optional dashed
 * previous-period baseline overlay, delta tooltips, and accessible spoke click-through.
 */
export function WidgetRadar({ title, plot, compare, onGroup }: WidgetRadarProps) {
  const points: RadarPoint[] = [];
  for (const row of plot.rows) {
    if (row.other || row.group == null) {
      continue;
    }
    const current = row.values[0];
    if (typeof current !== "number" || !Number.isFinite(current)) {
      continue;
    }
    const rawPrevious = row.previous?.[0];
    const previous =
      typeof rawPrevious === "number" && Number.isFinite(rawPrevious) ? rawPrevious : null;
    points.push({ group: row.group, current, previous });
  }

  if (points.length < 3) {
    return (
      <figure aria-label={title} className="m-0 flex min-h-0 flex-1 flex-col">
        <div className="flex flex-1 items-center justify-center p-2">
          <p className="text-center text-caption text-muted-foreground">
            Needs at least 3 groups to draw a radar chart.
          </p>
        </div>
      </figure>
    );
  }

  const primary = plot.columns[0];
  const kind: MeasureKind = primary?.kind ?? "number";
  const measureLabel = primary?.label ?? "Current";
  const showPrevious = compare && points.some((point) => point.previous !== null);

  const values: number[] = [];
  for (const point of points) {
    values.push(point.current);
    if (showPrevious && point.previous !== null) {
      values.push(point.previous);
    }
  }
  const minVal = Math.min(...values);
  const maxVal = Math.max(...values);

  let domain: [number, number];
  if (minVal >= 0 && maxVal <= 1) {
    domain = [0, 1];
  } else if (maxVal <= 0) {
    domain = [minVal, 0];
  } else {
    domain = [Math.min(0, minVal), axisTicks(kind, maxVal).ticks.at(-1) ?? 1];
  }

  const config: ChartConfig = {
    current: { label: measureLabel, color: "var(--chart-1)" },
    ...(showPrevious ? { previous: { label: "Previous", color: "var(--chart-2)" } } : {}),
  };

  return (
    <figure aria-label={title} className="m-0 flex min-h-0 flex-1 flex-col">
      <ChartContainer
        config={config}
        initialDimension={{ width: 320, height: 180 }}
        className="aspect-auto min-h-0 w-full flex-1"
      >
        <RadarChart
          data={points}
          accessibilityLayer={false}
          margin={{ top: 8, right: 24, bottom: 8, left: 24 }}
        >
          <PolarGrid stroke="var(--border)" strokeDasharray="2 3" />
          <PolarAngleAxis
            dataKey="group"
            tick={AXIS_TICK}
            tickFormatter={(value) => truncateSpokeLabel(String(value))}
          />
          <PolarRadiusAxis
            domain={domain}
            tick={AXIS_TICK}
            tickCount={4}
            allowDecimals={kind !== "count"}
            tickFormatter={(value) => formatValue(kind, Number(value))}
            axisLine={false}
          />
          {showPrevious ? (
            <Radar
              name="Previous"
              dataKey="previous"
              stroke="var(--chart-2)"
              fill="var(--chart-2)"
              fillOpacity={0.12}
              strokeWidth={1.6}
              strokeDasharray="4 3"
              isAnimationActive={false}
            />
          ) : null}
          <Radar
            name="Current"
            dataKey="current"
            stroke="var(--chart-1)"
            fill="var(--chart-1)"
            fillOpacity={0.24}
            strokeWidth={2}
            isAnimationActive={false}
          />
          <Tooltip
            content={(props) => (
              <RadarTooltip
                active={props.active}
                payload={props.payload as ReadonlyArray<{ payload?: RadarPoint }> | undefined}
                kind={kind}
                measureLabel={measureLabel}
                compare={showPrevious}
              />
            )}
          />
        </RadarChart>
      </ChartContainer>
      {showPrevious ? (
        <div className="flex shrink-0 items-center justify-center gap-4 pb-1 text-caption text-muted-foreground">
          <span className="inline-flex items-center gap-1.5">
            <span className="h-0.5 w-3 rounded-full bg-[var(--chart-1)]" aria-hidden="true" />
            Current
          </span>
          <span className="inline-flex items-center gap-1.5">
            <span
              className="h-0 w-3 border-t-2 border-dashed border-[var(--chart-2)]"
              aria-hidden="true"
            />
            Previous
          </span>
        </div>
      ) : null}
      <ul
        aria-label="Spokes"
        className="mt-1 flex shrink-0 flex-wrap items-center justify-center gap-1.5"
      >
        {points.map((point) => (
          <li key={point.group}>
            {onGroup ? (
              <button
                type="button"
                title={point.group}
                onClick={() => onGroup(point.group)}
                className="focus-ring inline-flex max-w-40 items-center rounded-sm border border-border/60 bg-muted/40 px-1.5 py-0.5 text-caption text-foreground transition-colors hover:bg-muted"
              >
                <span className="truncate">{point.group}</span>
              </button>
            ) : (
              <span
                title={point.group}
                className="inline-flex max-w-40 items-center rounded-sm border border-border/40 px-1.5 py-0.5 text-caption text-muted-foreground"
              >
                <span className="truncate">{point.group}</span>
              </span>
            )}
          </li>
        ))}
      </ul>
    </figure>
  );
}

/** Custom tooltip showing the full spoke name, current value, previous value, and signed delta. */
export function RadarTooltip({
  active,
  payload,
  kind,
  measureLabel,
  compare,
}: {
  active?: boolean;
  payload?: ReadonlyArray<{ payload?: RadarPoint }>;
  kind: MeasureKind;
  measureLabel: string;
  compare: boolean;
}) {
  const point = payload?.[0]?.payload;
  if (!active || !point) {
    return null;
  }
  const hasPrevious = compare && point.previous !== null;
  const delta = point.previous !== null ? point.current - point.previous : 0;

  return (
    <div className="grid min-w-36 gap-1 rounded-lg border bg-popover px-2.5 py-1.5 text-caption card-elevated">
      <div className="font-mono text-muted-foreground">{point.group}</div>
      <div className="flex items-center justify-between gap-3">
        <span className="flex items-center gap-1.5 text-muted-foreground">
          <span
            className="size-2 shrink-0 rounded-[2px]"
            style={{ background: "var(--chart-1)" }}
          />
          {measureLabel}
        </span>
        <span className="font-mono text-foreground tabular-nums">
          {formatValue(kind, point.current)}
        </span>
      </div>
      {hasPrevious && point.previous !== null ? (
        <>
          <div className="flex items-center justify-between gap-3">
            <span className="flex items-center gap-1.5 text-muted-foreground">
              <span
                className="size-2 shrink-0 rounded-[2px]"
                style={{ background: "var(--chart-2)" }}
              />
              Previous
            </span>
            <span className="font-mono text-foreground tabular-nums">
              {formatValue(kind, point.previous)}
            </span>
          </div>
          <div className="flex items-center justify-between gap-3 border-t border-border/50 pt-1">
            <span className="text-muted-foreground">Delta</span>
            <span className="font-mono text-foreground tabular-nums">
              {formatSignedDelta(kind, delta)}
            </span>
          </div>
        </>
      ) : null}
    </div>
  );
}
