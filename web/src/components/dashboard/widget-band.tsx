import {
  type KeyboardEvent,
  useContext,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
} from "react";
import {
  Area,
  CartesianGrid,
  ComposedChart,
  Line,
  ReferenceArea,
  ReferenceLine,
  Tooltip,
  XAxis,
  YAxis,
} from "recharts";
import { LayoutKey } from "@/components/charts/layout-key";
import {
  AXIS_TICK,
  axisStyle,
  formatTick,
  lineDot,
  solitary,
  tickBudget,
  xAxisTicks,
} from "@/components/charts/plot-helpers";
import { useDragZoom } from "@/components/charts/use-drag-zoom";
import { type ChartConfig, ChartContainer } from "@/components/ui/chart";
import { axisTicks, formatValue } from "@/lib/dashboards/format";
import type { PlotColumn, SeriesPlot } from "@/lib/dashboards/plot";
import type { Agg, Measure } from "@/lib/dashboards/types";
import { formatTimestamp } from "@/lib/format";
import type { ChartRow } from "@/lib/metrics";
import { type TimeZoneSetting, useTimeZone } from "@/lib/settings";

export type WidgetBandProps = {
  title: string;
  measures: readonly Measure[];
  plot: SeriesPlot;
  bucketNs: number;
  onBucket?: (timeMs: number) => void;
  onZoom?: (fromMs: number, toMs: number) => void;
};

const Y_AXIS_WIDTH = 72;
const PLOT_RIGHT_MARGIN = 32;
const COMPACT_WIDTH_THRESHOLD = 260;
const COMPACT_Y_AXIS_WIDTH = 34;
const COMPACT_RIGHT_MARGIN = 8;
const COMPACT_BOTTOM_MARGIN = 6;
const UNMEASURED_WIDTH = 640;

const BAND_RANK: Partial<Record<Agg, number>> = {
  min: 0,
  p50: 1,
  p75: 2,
  p90: 3,
  p95: 4,
  p99: 5,
  max: 6,
};

type Axis = {
  ticks?: number[];
  domain: [number, number] | ["auto", "auto"];
  format: (value: number) => string;
};

type BandEntry = {
  measure: Measure;
  col: PlotColumn;
  rank: number;
  label: string;
};

type BandRow = {
  time: number;
  primary: number | null;
  outerLow: number | null;
  outerHigh: number | null;
  raw: ChartRow;
  [key: `band_${number}`]: [number, number] | null;
};

type BandInterval = {
  key: `band_${number}`;
  label: string;
  opacity: number;
};

function isFiniteNumber(value: unknown): value is number {
  return typeof value === "number" && Number.isFinite(value);
}

function bandOpacity(distance: number): number {
  if (distance === 1) return 0.28;
  if (distance === 2) return 0.17;
  return 0.1;
}

/**
 * Percentile band chart: renders a smooth primary curve (p50 when present, else lowest-ranked
 * statistic) inside defensively clamped translucent percentile ribbons with drag-zoom, keyboard
 * bucket navigation, and tooltips showing exact per-statistic values.
 */
export function WidgetBand({ title, measures, plot, bucketNs, onBucket, onZoom }: WidgetBandProps) {
  const zone = useTimeZone();
  const style = axisStyle(plot.rows);

  const ordered = useMemo<BandEntry[]>(() => {
    const entries: BandEntry[] = [];
    for (let i = 0; i < measures.length; i += 1) {
      const measure = measures[i];
      if (!measure) continue;
      const col = plot.columns.find((item) => item.key === `m${i}`);
      if (!col) continue;
      entries.push({
        measure,
        col,
        rank: BAND_RANK[measure.agg] ?? Number.MAX_SAFE_INTEGER,
        label: measure.label?.trim() || measure.agg,
      });
    }
    entries.sort((left, right) => left.rank - right.rank);
    return entries;
  }, [measures, plot.columns]);

  const primaryIndex = useMemo(() => {
    const p50 = ordered.findIndex((entry) => entry.measure.agg === "p50");
    return Math.max(p50, 0);
  }, [ordered]);

  const primaryEntry = ordered[primaryIndex];

  const intervals = useMemo<BandInterval[]>(() => {
    const list: BandInterval[] = [];
    for (let i = 0; i < ordered.length - 1; i += 1) {
      const low = ordered[i];
      const high = ordered[i + 1];
      if (!low || !high) continue;
      const distance = i < primaryIndex ? primaryIndex - i : i - primaryIndex + 1;
      list.push({
        key: `band_${i}`,
        label: `${low.label}\u2013${high.label}`,
        opacity: bandOpacity(distance),
      });
    }
    return list;
  }, [ordered, primaryIndex]);

  const bandRows = useMemo<BandRow[]>(() => {
    if (!primaryEntry) return [];
    return plot.rows.map((row) => {
      const values = ordered.map((entry) => {
        const value = row[entry.col.key];
        return isFiniteNumber(value) ? value : null;
      });
      const rawPrimary = row[primaryEntry.col.key];
      const primary = isFiniteNumber(rawPrimary) ? rawPrimary : null;
      let low = Number.POSITIVE_INFINITY;
      let high = Number.NEGATIVE_INFINITY;
      let hasValue = false;
      for (const value of values) {
        if (value !== null) {
          hasValue = true;
          if (value < low) low = value;
          if (value > high) high = value;
        }
      }
      const bandRow: BandRow = {
        time: row.time,
        primary,
        outerLow: hasValue ? low : null,
        outerHigh: hasValue ? high : null,
        raw: row,
      };
      for (let i = 0; i < ordered.length - 1; i += 1) {
        const a = values[i] ?? null;
        const b = values[i + 1] ?? null;
        bandRow[`band_${i}`] = a !== null && b !== null ? [Math.min(a, b), Math.max(a, b)] : null;
      }
      return bandRow;
    });
  }, [ordered, plot.rows, primaryEntry]);

  const config = useMemo<ChartConfig>(() => {
    const next: ChartConfig = {};
    if (primaryEntry) {
      next.primary = { label: primaryEntry.label };
    }
    for (const entry of ordered) {
      next[entry.col.key] = { label: entry.label };
    }
    return next;
  }, [ordered, primaryEntry]);

  const axis = useMemo(() => bandValueAxis(ordered, plot.rows), [ordered, plot.rows]);

  const [active, setActive] = useState<number | null>(null);
  const index = active !== null && active < bandRows.length ? active : null;
  const activeRow = index === null ? undefined : bandRows[index];
  // Only the chart under the pointer shows its tooltip; the others share its cursor line.
  const [hovered, setHovered] = useState(false);

  const hasData = primaryEntry !== undefined && plot.rows.length > 0;

  const root = useRef<HTMLDivElement>(null);
  const [width, setWidth] = useState<number | undefined>(undefined);
  // biome-ignore lint/correctness/useExhaustiveDependencies: re-attach observer when chart mounts/unmounts
  useEffect(() => {
    const element = root.current;
    if (!element) return;
    const measure = (measured: number) => {
      if (measured > 0) setWidth(measured);
    };
    measure(element.clientWidth);
    if (typeof ResizeObserver === "undefined") return;
    const observer = new ResizeObserver((entries) => {
      measure(entries[0]?.contentRect.width ?? element.clientWidth);
    });
    observer.observe(element);
    return () => observer.disconnect();
  }, [hasData]);

  const layoutKey = useContext(LayoutKey);
  // biome-ignore lint/correctness/useExhaustiveDependencies: a new key or chart mount asks for a measure
  useLayoutEffect(() => {
    const measured = root.current?.clientWidth ?? 0;
    if (measured > 0) setWidth(measured);
  }, [layoutKey, hasData]);

  const compact = width !== undefined && width < COMPACT_WIDTH_THRESHOLD;
  const yAxisWidth = compact ? COMPACT_Y_AXIS_WIDTH : Y_AXIS_WIDTH;
  const rightMargin = compact ? COMPACT_RIGHT_MARGIN : PLOT_RIGHT_MARGIN;
  const bottomMargin = compact ? COMPACT_BOTTOM_MARGIN : 0;
  const plotWidth = (width ?? UNMEASURED_WIDTH) - yAxisWidth - rightMargin;
  const drag = useDragZoom({ rows: plot.rows, bucketNs, onZoom });

  if (!hasData || !primaryEntry) {
    return (
      <div className="flex flex-1 items-center justify-center p-2">
        <p className="text-center text-caption text-muted-foreground">No data in this range.</p>
      </div>
    );
  }

  function onKeyDown(event: KeyboardEvent<HTMLDivElement>) {
    if (bandRows.length === 0) return;
    const last = bandRows.length - 1;
    let next: number | null | undefined;
    if (event.key === "ArrowRight") next = index === null ? 0 : Math.min(last, index + 1);
    else if (event.key === "ArrowLeft") next = index === null ? last : Math.max(0, index - 1);
    else if (event.key === "Home") next = 0;
    else if (event.key === "End") next = last;
    else if (event.key === "Escape") next = null;
    else if ((event.key === "Enter" || event.key === " ") && activeRow && onBucket) {
      event.preventDefault();
      onBucket(activeRow.time);
      return;
    }
    if (next === undefined) return;
    event.preventDefault();
    setActive(next);
  }

  const showSolitary = solitary(plot.rows, primaryEntry.col.key);

  return (
    // biome-ignore lint/a11y/useSemanticElements: a chart is a focusable group with a custom keyboard model (D-C-3)
    <div
      ref={root}
      role="group"
      aria-roledescription="chart"
      aria-label={`${title}. Arrow keys move between time buckets${onBucket ? "; Enter opens the bucket" : ""}.`}
      // biome-ignore lint/a11y/noNoninteractiveTabindex: the chart is one keyboard stop (D-C-3)
      tabIndex={0}
      className="focus-ring mt-2 flex min-h-0 flex-1 flex-col rounded-sm"
      onKeyDown={onKeyDown}
      onBlur={(event) => {
        if (!event.currentTarget.contains(event.relatedTarget)) setActive(null);
      }}
      onMouseEnter={() => setHovered(true)}
      onMouseLeave={() => {
        setHovered(false);
        drag.onMouseLeave();
      }}
      onClickCapture={drag.onClickCapture}
    >
      <ChartContainer
        config={config}
        data-chart-container=""
        initialDimension={{ width: 640, height: 160 }}
        className="aspect-auto min-h-0 w-full flex-1"
      >
        <ComposedChart
          data={bandRows}
          margin={{ top: 8, right: rightMargin, left: 0, bottom: bottomMargin }}
          accessibilityLayer={false}
          syncId="dashboard"
          syncMethod="value"
          onMouseDown={drag.onMouseDown}
          onMouseMove={drag.onMouseMove}
          onMouseUp={drag.onMouseUp}
        >
          <CartesianGrid
            stroke="var(--border)"
            strokeDasharray="2 3"
            strokeOpacity={0.65}
            vertical={false}
          />
          <XAxis
            dataKey="time"
            tick={AXIS_TICK}
            ticks={xAxisTicks(plot.rows, zone === "utc", tickBudget(plotWidth))}
            interval={0}
            padding={{ left: 8, right: 8 }}
            tickFormatter={(value) => formatTick(value, zone, style)}
            minTickGap={28}
            axisLine={false}
            tickLine={false}
          />
          <YAxis
            tick={AXIS_TICK}
            ticks={axis.ticks}
            domain={axis.domain}
            tickFormatter={(value) => (typeof value === "number" ? axis.format(value) : "—")}
            width={yAxisWidth}
            axisLine={false}
            tickLine={false}
          />
          <Tooltip
            content={(props) =>
              hovered ? (
                <BandTooltip
                  active={props.active}
                  payload={props.payload as ReadonlyArray<{ payload?: BandRow }> | undefined}
                  ordered={ordered}
                  primaryIndex={primaryIndex}
                  zone={zone}
                  axisStyle={style}
                />
              ) : null
            }
            cursor={{ stroke: "var(--border)" }}
          />
          {intervals.map((interval) => (
            <Area
              key={interval.key}
              type="monotone"
              dataKey={interval.key}
              stroke="none"
              fill="var(--chart-1)"
              fillOpacity={interval.opacity}
              dot={false}
              activeDot={false}
              connectNulls={false}
              isAnimationActive={false}
            />
          ))}
          {primaryIndex > 0 ? (
            <Line
              type="monotone"
              dataKey="outerLow"
              stroke="var(--chart-1)"
              strokeWidth={1}
              strokeOpacity={0.55}
              strokeDasharray="3 3"
              dot={false}
              activeDot={false}
              connectNulls={false}
              isAnimationActive={false}
            />
          ) : null}
          {primaryIndex < ordered.length - 1 ? (
            <Line
              type="monotone"
              dataKey="outerHigh"
              stroke="var(--chart-1)"
              strokeWidth={1}
              strokeOpacity={0.55}
              strokeDasharray="3 3"
              dot={false}
              activeDot={false}
              connectNulls={false}
              isAnimationActive={false}
            />
          ) : null}
          <Line
            type="monotone"
            dataKey="primary"
            stroke="var(--chart-1)"
            strokeWidth={2.2}
            dot={lineDot("primary", onBucket, showSolitary)}
            activeDot={{ r: 3, strokeWidth: 1.5 }}
            connectNulls={false}
            isAnimationActive={false}
          />
          {drag.shade ? (
            <ReferenceArea
              x1={plot.rows[drag.shade.start]?.time}
              x2={plot.rows[drag.shade.end]?.time}
              stroke="none"
              fill="var(--ring)"
              fillOpacity={0.15}
              ifOverflow="extendDomain"
            />
          ) : null}
          {activeRow ? (
            <ReferenceLine
              x={activeRow.time}
              stroke="var(--ring)"
              strokeWidth={1.5}
              ifOverflow="extendDomain"
            />
          ) : null}
        </ComposedChart>
      </ChartContainer>
      <div className="flex flex-wrap items-center justify-center gap-x-3 gap-y-1 pt-1 text-caption text-muted-foreground">
        <span className="flex items-center gap-1.5 text-foreground">
          <span
            aria-hidden="true"
            className="inline-block h-0.5 w-3 shrink-0 rounded-full"
            style={{ background: "var(--chart-1)" }}
          />
          <span>{primaryEntry.label}</span>
        </span>
        {intervals.map((interval) => (
          <span key={interval.key} className="flex items-center gap-1.5">
            <span
              aria-hidden="true"
              className="inline-block size-2.5 shrink-0 rounded-[2px]"
              style={{ background: "var(--chart-1)", opacity: interval.opacity }}
            />
            <span>{interval.label}</span>
          </span>
        ))}
      </div>
      <p className="sr-only" aria-live="polite">
        {activeRow ? bandBucketSummary(activeRow, ordered, zone, style) : ""}
      </p>
    </div>
  );
}

function bandValueAxis(ordered: readonly BandEntry[], rows: readonly ChartRow[]): Axis {
  const kindOf = ordered[0]?.col.kind ?? "count";
  let min = Number.POSITIVE_INFINITY;
  let max = 0;
  let any = false;
  for (const row of rows) {
    for (const entry of ordered) {
      const value = row[entry.col.key];
      if (isFiniteNumber(value)) {
        any = true;
        if (value < min) min = value;
        if (value > max) max = value;
      }
    }
  }
  if (min < 0) {
    return { domain: ["auto", "auto"], format: axisTicks(kindOf, 1).format };
  }
  const scale = axisTicks(kindOf, any ? max : 0);
  const top = scale.ticks.at(-1) ?? 1;
  return { ticks: scale.ticks, domain: [0, top], format: scale.format };
}

function BandTooltip({
  active,
  payload,
  ordered,
  primaryIndex,
  zone,
  axisStyle: style,
}: {
  active?: boolean;
  payload?: ReadonlyArray<{ payload?: BandRow }>;
  ordered: readonly BandEntry[];
  primaryIndex: number;
  zone: TimeZoneSetting;
  axisStyle: "time" | "datetime";
}) {
  const bandRow = payload?.[0]?.payload;
  if (!active || !bandRow) {
    return null;
  }
  const primaryEntry = ordered[primaryIndex];
  const entriesDesc = [...ordered].reverse();
  return (
    <div className="grid min-w-32 gap-1 rounded-lg border bg-popover px-2.5 py-1.5 text-caption card-elevated">
      <div className="font-mono text-caption text-muted-foreground">
        {formatTimestamp(new Date(bandRow.time).toISOString(), zone, style)}
      </div>
      {entriesDesc.map((entry) => {
        const isPrimary = entry === primaryEntry;
        return (
          <div key={entry.col.key} className="flex items-center justify-between gap-3">
            <span
              className={
                isPrimary
                  ? "flex items-center gap-1.5 font-medium text-foreground"
                  : "flex items-center gap-1.5 text-muted-foreground"
              }
            >
              <span
                className="size-2 shrink-0 rounded-[2px]"
                style={{ background: "var(--chart-1)", opacity: isPrimary ? 1 : 0.45 }}
              />
              {entry.label}
            </span>
            <span className="font-mono text-foreground tabular-nums">
              {formatValue(entry.col.kind, bandRow.raw[entry.col.key])}
            </span>
          </div>
        );
      })}
    </div>
  );
}

function bandBucketSummary(
  row: BandRow,
  ordered: readonly BandEntry[],
  zone: TimeZoneSetting,
  style: "time" | "datetime",
): string {
  const values = ordered
    .map((entry) => `${entry.label} ${formatValue(entry.col.kind, row.raw[entry.col.key])}`)
    .join(", ");
  return `${formatTimestamp(new Date(row.time).toISOString(), zone, style)}: ${values}`;
}
