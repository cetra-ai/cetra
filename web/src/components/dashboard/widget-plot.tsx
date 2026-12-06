import {
  type KeyboardEvent,
  useContext,
  useEffect,
  useId,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
} from "react";
import type { BarShapeProps } from "recharts";
import {
  Area,
  Bar,
  CartesianGrid,
  ComposedChart,
  Legend,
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
  BucketBar,
  formatTick,
  largestValue,
  lineDot,
  roundsTop,
  solitary,
  tickBudget,
  xAxisTicks,
} from "@/components/charts/plot-helpers";
import { indexOf, useDragZoom } from "@/components/charts/use-drag-zoom";
import { type ChartConfig, ChartContainer } from "@/components/ui/chart";
import { axisTicks, formatValue } from "@/lib/dashboards/format";
import type { PlotColumn } from "@/lib/dashboards/plot";
import { formatTimestamp } from "@/lib/format";
import type { ChartRow } from "@/lib/metrics";
import { type TimeZoneSetting, useTimeZone } from "@/lib/settings";

export type PlotKind = "line" | "bar" | "area";

/**
 * The value axis's width and the chart's right margin: the plot is narrower than the chart by these. The margin holds
 * half of the last time label (`11-19 00:00`, about 77 px), which is centred on the plot's right edge.
 * Narrow mini-charts (e.g. 3-column split scores) use compact margins so the plot area isn't squished.
 */
const Y_AXIS_WIDTH = 72;
const PLOT_RIGHT_MARGIN = 32;
const COMPACT_WIDTH_THRESHOLD = 260;
const COMPACT_Y_AXIS_WIDTH = 34;
const COMPACT_RIGHT_MARGIN = 8;
const COMPACT_BOTTOM_MARGIN = 6;
/** The width assumed before the chart is measured: the chart's initial dimension. */
const UNMEASURED_WIDTH = 640;

/** Axis labels: `ticks` undefined lets Recharts choose them; `domain` is `[0, top]` unless `auto`. */
type Axis = {
  ticks?: number[];
  domain: [number, number] | ["auto", "auto"];
  format: (value: number) => string;
};

/**
 * One time chart of a widget: a category X axis of buckets, a value axis, and the series as
 * lines, bars or areas. The X axis labels follow the plot's measured width (`tickBudget`). Only
 * the chart under the pointer shows its tooltip; all the time charts of the dashboard share a
 * cursor. The chart is one keyboard stop: arrows move between buckets, Home and End jump to the
 * ends, Enter opens the bucket (D-C-3).
 */
export function WidgetPlot({
  title,
  kind,
  stacked,
  columns,
  rows,
  bucketNs,
  fadeBelow,
  onBucket,
  onZoom,
}: {
  title: string;
  kind: PlotKind;
  stacked: boolean;
  columns: PlotColumn[];
  rows: ChartRow[];
  bucketNs: number;
  /** Bars and areas: buckets with fewer rows than this are faded. */
  fadeBelow?: number;
  /** A bucket was opened: its time, and its group when the chart has exactly one (else undefined). */
  onBucket?: (timeMs: number, group: string | null | undefined) => void;
  onZoom?: (fromMs: number, toMs: number) => void;
}) {
  const zone = useTimeZone();
  const gradientPrefix = useId().replaceAll(":", "");
  const style = axisStyle(rows);
  const config = useMemo(() => chartConfig(columns), [columns]);
  const axis = useMemo(
    () => valueAxis(columns, rows, kind, stacked),
    [columns, rows, kind, stacked],
  );
  const [active, setActive] = useState<number | null>(null);
  const index = active !== null && active < rows.length ? active : null;
  const activeRow = index === null ? undefined : rows[index];
  // Only the chart under the pointer shows its tooltip; the others share its cursor line.
  const [hovered, setHovered] = useState(false);
  // The chart's own width, measured, sets how many X-axis labels fit.
  const root = useRef<HTMLDivElement>(null);
  const [width, setWidth] = useState<number | undefined>(undefined);
  useEffect(() => {
    const element = root.current;
    if (!element) return;
    const measure = (measured: number) => {
      // A hidden chart measures 0: the last measurement (or the default) stays.
      if (measured > 0) setWidth(measured);
    };
    measure(element.clientWidth);
    const observer = new ResizeObserver((entries) => {
      measure(entries[0]?.contentRect.width ?? element.clientWidth);
    });
    observer.observe(element);
    return () => observer.disconnect();
  }, []);
  // When the dashboard cell redraws the chart at a new size, the labels fit it in the same render.
  const layoutKey = useContext(LayoutKey);
  // biome-ignore lint/correctness/useExhaustiveDependencies: a new key is what asks for a measure
  useLayoutEffect(() => {
    const measured = root.current?.clientWidth ?? 0;
    if (measured > 0) setWidth(measured);
  }, [layoutKey]);
  const compact = width !== undefined && width < COMPACT_WIDTH_THRESHOLD;
  const yAxisWidth = compact ? COMPACT_Y_AXIS_WIDTH : Y_AXIS_WIDTH;
  const rightMargin = compact ? COMPACT_RIGHT_MARGIN : PLOT_RIGHT_MARGIN;
  const bottomMargin = compact ? COMPACT_BOTTOM_MARGIN : 0;
  const plotWidth = (width ?? UNMEASURED_WIDTH) - yAxisWidth - rightMargin;
  const drag = useDragZoom({ rows, bucketNs, onZoom });
  // A bucket opens with its group only when the chart has one group (and is not an area): with
  // several groups, the bucket is opened without a group, so it lists every group's rows.
  const distinctGroups = new Set(columns.map((column) => column.group));
  const bucketGroup = kind !== "area" && distinctGroups.size === 1 ? columns[0]?.group : undefined;

  function onKeyDown(event: KeyboardEvent<HTMLDivElement>) {
    if (rows.length === 0) return;
    const last = rows.length - 1;
    let next: number | null | undefined;
    if (event.key === "ArrowRight") next = index === null ? 0 : Math.min(last, index + 1);
    else if (event.key === "ArrowLeft") next = index === null ? last : Math.max(0, index - 1);
    else if (event.key === "Home") next = 0;
    else if (event.key === "End") next = last;
    else if (event.key === "Escape") next = null;
    else if ((event.key === "Enter" || event.key === " ") && activeRow && onBucket) {
      event.preventDefault();
      onBucket(activeRow.time, bucketGroup);
      return;
    }
    if (next === undefined) return;
    event.preventDefault();
    setActive(next);
  }

  const openBucket = onBucket ? (timeMs: number) => onBucket(timeMs, bucketGroup) : undefined;
  const fadeKey = (column: PlotColumn) =>
    fadeBelow === undefined ? undefined : `${column.key}__rows`;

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
          data={rows}
          margin={{ top: 8, right: rightMargin, left: 0, bottom: bottomMargin }}
          accessibilityLayer={false}
          syncId="dashboard"
          syncMethod="value"
          onMouseDown={drag.onMouseDown}
          onMouseMove={drag.onMouseMove}
          onMouseUp={drag.onMouseUp}
          // An area has no per-point target, so the chart's own click opens the bucket.
          onClick={
            kind === "area" && onBucket
              ? (state) => {
                  const at = indexOf(state);
                  const time = at === undefined ? undefined : rows[at]?.time;
                  if (time !== undefined) onBucket(time, undefined);
                }
              : undefined
          }
        >
          <CartesianGrid
            stroke="var(--border)"
            strokeDasharray="2 3"
            strokeOpacity={0.65}
            vertical={false}
          />
          {kind === "area" ? (
            <defs>
              {columns.map((column, index) => (
                <linearGradient
                  key={column.key}
                  id={`${gradientPrefix}-area-${index}`}
                  x1="0"
                  y1="0"
                  x2="0"
                  y2="1"
                >
                  <stop offset="0%" stopColor={column.color} stopOpacity={stacked ? 0.42 : 0.28} />
                  <stop
                    offset="100%"
                    stopColor={column.color}
                    stopOpacity={stacked ? 0.08 : 0.02}
                  />
                </linearGradient>
              ))}
            </defs>
          ) : null}
          <XAxis
            dataKey="time"
            tick={AXIS_TICK}
            ticks={xAxisTicks(rows, zone === "utc", tickBudget(plotWidth))}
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
                <SeriesTooltip
                  {...props}
                  columns={columns}
                  zone={zone}
                  axisStyle={style}
                  fadeBelow={fadeBelow}
                />
              ) : null
            }
            cursor={{ stroke: "var(--border)" }}
          />
          {columns.length > 1 ? <Legend iconSize={8} wrapperStyle={{ fontSize: 11 }} /> : null}
          {columns.map((column, index) => {
            if (kind === "bar") {
              return (
                <Bar
                  key={column.key}
                  dataKey={column.key}
                  name={column.label}
                  fill={column.color}
                  stackId={stacked ? "stack" : undefined}
                  isAnimationActive={false}
                  shape={(props: BarShapeProps) => (
                    <BucketBar
                      {...props}
                      onBucket={openBucket}
                      fadeKey={fadeKey(column)}
                      fadeBelow={fadeBelow}
                      roundTop={roundsTop(
                        props.payload,
                        column.key,
                        stacked ? columns.map((c) => c.key) : undefined,
                      )}
                    />
                  )}
                />
              );
            }
            if (kind === "area") {
              return (
                <Area
                  key={column.key}
                  dataKey={column.key}
                  name={column.label}
                  stroke={column.color}
                  strokeWidth={1.75}
                  fill={`url(#${gradientPrefix}-area-${index})`}
                  fillOpacity={1}
                  stackId={stacked ? "stack" : undefined}
                  dot={false}
                  connectNulls={false}
                  isAnimationActive={false}
                  type="monotone"
                />
              );
            }
            return (
              <Line
                key={column.key}
                dataKey={column.key}
                name={column.label}
                stroke={column.color}
                strokeWidth={1.75}
                legendType="plainline"
                dot={lineDot(column.key, openBucket, solitary(rows, column.key))}
                activeDot={{ r: 3, strokeWidth: 1.5 }}
                connectNulls={false}
                isAnimationActive={false}
                type="monotone"
              />
            );
          })}
          {drag.shade ? (
            <ReferenceArea
              x1={rows[drag.shade.start]?.time}
              x2={rows[drag.shade.end]?.time}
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
      <p className="sr-only" aria-live="polite">
        {activeRow ? bucketSummary(activeRow, columns, zone, style) : ""}
      </p>
    </div>
  );
}

/**
 * The value axis: round ticks from 0 to the top of the largest value (the stacked sum of a stacked
 * chart). A chart with a negative value (a score) sizes its axis to the data instead.
 */
function valueAxis(
  columns: readonly PlotColumn[],
  rows: readonly ChartRow[],
  kind: PlotKind,
  stacked: boolean,
): Axis {
  const first = columns[0];
  const kindOf = first?.kind ?? "count";
  const stackedColumns = columns.map((column) => ({
    key: column.key,
    stacked: stacked && kind !== "line",
  }));
  if (smallestValue(columns, rows) < 0) {
    return { domain: ["auto", "auto"], format: axisTicks(kindOf, 1).format };
  }
  const scale = axisTicks(kindOf, largestValue(stackedColumns, rows));
  const top = scale.ticks.at(-1) ?? 1;
  return { ticks: scale.ticks, domain: [0, top], format: scale.format };
}

/** The smallest present value of the columns, or `Infinity` when there is none. */
function smallestValue(columns: readonly PlotColumn[], rows: readonly ChartRow[]): number {
  let min = Number.POSITIVE_INFINITY;
  for (const row of rows) {
    for (const column of columns) {
      const value = row[column.key];
      if (typeof value === "number" && !Number.isNaN(value)) {
        min = Math.min(min, value);
      }
    }
  }
  return min;
}

function chartConfig(columns: readonly PlotColumn[]): ChartConfig {
  const config: ChartConfig = {};
  for (const column of columns) {
    config[column.key] = { label: column.label };
  }
  return config;
}

function SeriesTooltip({
  active,
  payload,
  columns,
  zone,
  axisStyle: style,
  fadeBelow,
}: {
  active?: boolean;
  payload?: ReadonlyArray<{ payload?: ChartRow }>;
  columns: readonly PlotColumn[];
  zone: TimeZoneSetting;
  axisStyle: "time" | "datetime";
  fadeBelow?: number;
}) {
  const row = payload?.[0]?.payload;
  if (!active || !row) {
    return null;
  }
  return (
    <div className="grid min-w-32 gap-1 rounded-lg border bg-popover px-2.5 py-1.5 text-caption card-elevated">
      <div className="font-mono text-caption text-muted-foreground">
        {formatTimestamp(new Date(row.time).toISOString(), zone, style)}
      </div>
      {columns.map((column) => {
        const rowsOf = row[`${column.key}__rows`];
        const thin = fadeBelow !== undefined && typeof rowsOf === "number" && rowsOf < fadeBelow;
        return (
          <div key={column.key} className="flex items-center justify-between gap-3">
            <span className="flex items-center gap-1.5 text-muted-foreground">
              <span
                className="size-2 shrink-0 rounded-[2px]"
                style={{ background: column.color }}
              />
              {column.label}
            </span>
            <span className="font-mono text-foreground tabular-nums">
              {formatValue(column.kind, row[column.key])}
              {thin ? ` (${rowsOf} rows)` : ""}
            </span>
          </div>
        );
      })}
    </div>
  );
}

function bucketSummary(
  row: ChartRow,
  columns: readonly PlotColumn[],
  zone: TimeZoneSetting,
  style: "time" | "datetime",
): string {
  const values = columns
    .map((column) => `${column.label} ${formatValue(column.kind, row[column.key])}`)
    .join(", ");
  return `${formatTimestamp(new Date(row.time).toISOString(), zone, style)}: ${values}`;
}
