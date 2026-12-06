import {
  CartesianGrid,
  Cell,
  Scatter,
  ScatterChart,
  type ScatterPointItem,
  Tooltip,
  XAxis,
  YAxis,
  ZAxis,
} from "recharts";
import { AXIS_TICK } from "@/components/charts/plot-helpers";
import { type ChartConfig, ChartContainer } from "@/components/ui/chart";
import { axisTicks, formatValue, type MeasureKind } from "@/lib/dashboards/format";
import type { TablePlot } from "@/lib/dashboards/plot";

export type WidgetBubbleProps = {
  title: string;
  plot: TablePlot;
  colorOf: (group: string | null | undefined, other: boolean, index: number) => string;
  onGroup?: (group: string) => void;
};

type BubblePoint = {
  label: string;
  group: string | null | undefined;
  other: boolean;
  x: number;
  y: number;
  z: number;
  rawZ: number | null;
  color: string;
};

type Axis = {
  ticks?: number[];
  domain: [number, number] | ["auto", "auto"];
  format: (value: number) => string;
};

/**
 * 2D/3D scatter plot mapping measure `[0]` to X, measure `[1]` to Y, and optional measure `[2]`
 * to bubble area, with custom tooltips and an interactive legend chip bar for drill-down.
 */
export function WidgetBubble({ title, plot, colorOf, onGroup }: WidgetBubbleProps) {
  const xCol = plot.columns[0];
  const yCol = plot.columns[1];
  const zCol = plot.columns[2];
  if (!xCol || !yCol) {
    return emptyState(title);
  }

  const points: BubblePoint[] = [];
  for (const row of plot.rows) {
    const x = row.values[0];
    const y = row.values[1];
    if (typeof x !== "number" || !Number.isFinite(x)) continue;
    if (typeof y !== "number" || !Number.isFinite(y)) continue;
    const rawZ = zCol ? (row.values[2] ?? null) : null;
    const z = zCol ? Math.max(0, typeof rawZ === "number" && Number.isFinite(rawZ) ? rawZ : 0) : 1;
    points.push({
      label: row.other ? "Other" : (row.group ?? "Total"),
      group: row.group,
      other: row.other,
      x,
      y,
      z,
      rawZ,
      color: colorOf(row.group, row.other, points.length),
    });
  }

  if (points.length === 0) {
    return emptyState(title);
  }

  const xAxis = bubbleAxis(
    xCol.kind,
    points.map((point) => point.x),
  );
  const yAxis = bubbleAxis(
    yCol.kind,
    points.map((point) => point.y),
  );

  const config: ChartConfig = {
    x: { label: xCol.label },
    y: { label: yCol.label },
    ...(zCol ? { z: { label: zCol.label } } : {}),
  };

  function handlePointClick(item: ScatterPointItem) {
    const point = item.payload as BubblePoint | undefined;
    if (onGroup && point && !point.other && point.group) {
      onGroup(point.group);
    }
  }

  return (
    <figure aria-label={title} className="m-0 flex min-h-0 flex-1 flex-col">
      <ChartContainer
        config={config}
        initialDimension={{ width: 640, height: 180 }}
        className="aspect-auto min-h-0 w-full flex-1"
      >
        <ScatterChart
          accessibilityLayer={false}
          margin={{ top: 16, right: 28, left: 0, bottom: 0 }}
        >
          <CartesianGrid stroke="var(--border)" strokeDasharray="2 3" strokeOpacity={0.65} />
          <XAxis
            type="number"
            dataKey="x"
            name={xCol.label}
            tick={AXIS_TICK}
            ticks={xAxis.ticks}
            domain={xAxis.domain}
            tickFormatter={(v) => xAxis.format(Number(v))}
            axisLine={false}
            tickLine={false}
          />
          <YAxis
            type="number"
            dataKey="y"
            name={yCol.label}
            tick={AXIS_TICK}
            ticks={yAxis.ticks}
            domain={yAxis.domain}
            tickFormatter={(v) => yAxis.format(Number(v))}
            width={68}
            axisLine={false}
            tickLine={false}
          />
          <ZAxis type="number" dataKey="z" range={zCol ? [90, 720] : [160, 160]} />
          <Tooltip
            cursor={{ strokeDasharray: "3 3", stroke: "var(--border)" }}
            content={(props) => (
              <BubbleTooltip
                active={props.active}
                payload={props.payload as ReadonlyArray<{ payload?: BubblePoint }> | undefined}
                xCol={xCol}
                yCol={yCol}
                zCol={zCol}
              />
            )}
          />
          <Scatter data={points} isAnimationActive={false} onClick={handlePointClick}>
            {points.map((point, index) => (
              <Cell
                // biome-ignore lint/suspicious/noArrayIndexKey: points are positional; labels can repeat
                key={index}
                fill={point.color}
                fillOpacity={0.32}
                stroke={point.color}
                strokeWidth={2}
                cursor={onGroup && !point.other && point.group ? "pointer" : undefined}
              />
            ))}
          </Scatter>
        </ScatterChart>
      </ChartContainer>
      <ul
        className="mt-1.5 flex shrink-0 flex-wrap items-center gap-1.5"
        aria-label={`${title} legend`}
      >
        {points.map((point, index) => {
          const clickableGroup = onGroup && !point.other && point.group ? point.group : undefined;
          return (
            // biome-ignore lint/suspicious/noArrayIndexKey: points are positional; labels can repeat
            <li key={index} className="min-w-0">
              {clickableGroup ? (
                <button
                  type="button"
                  onClick={() => onGroup?.(clickableGroup)}
                  className="focus-ring inline-flex max-w-44 cursor-pointer items-center gap-1.5 rounded-full border border-border/60 bg-background/60 px-2 py-0.5 text-caption text-foreground transition-colors hover:bg-muted"
                >
                  <span
                    aria-hidden="true"
                    className="size-2 shrink-0 rounded-full"
                    style={{ backgroundColor: point.color }}
                  />
                  <span className="truncate">{point.label}</span>
                </button>
              ) : (
                <span className="inline-flex max-w-44 items-center gap-1.5 rounded-full border border-border/40 px-2 py-0.5 text-caption text-muted-foreground">
                  <span
                    aria-hidden="true"
                    className="size-2 shrink-0 rounded-full"
                    style={{ backgroundColor: point.color }}
                  />
                  <span className="truncate">{point.label}</span>
                </span>
              )}
            </li>
          );
        })}
      </ul>
    </figure>
  );
}

function emptyState(title: string) {
  return (
    <figure aria-label={title} className="m-0 flex min-h-0 flex-1 flex-col">
      <div className="flex flex-1 items-center justify-center p-2">
        <p className="text-center text-caption text-muted-foreground">No data in this range.</p>
      </div>
    </figure>
  );
}

function bubbleAxis(kind: MeasureKind, values: readonly number[]): Axis {
  let min = Number.POSITIVE_INFINITY;
  let max = Number.NEGATIVE_INFINITY;
  for (const value of values) {
    min = Math.min(min, value);
    max = Math.max(max, value);
  }
  if (min < 0) {
    return { domain: ["auto", "auto"], format: axisTicks(kind, 1).format };
  }
  const scale = axisTicks(kind, Math.max(0, max));
  const top = scale.ticks.at(-1) ?? 1;
  return { ticks: scale.ticks, domain: [0, top], format: scale.format };
}

function BubbleTooltip({
  active,
  payload,
  xCol,
  yCol,
  zCol,
}: {
  active?: boolean;
  payload?: ReadonlyArray<{ payload?: BubblePoint }>;
  xCol: TablePlot["columns"][number];
  yCol: TablePlot["columns"][number];
  zCol: TablePlot["columns"][number] | undefined;
}) {
  const point = payload?.[0]?.payload;
  if (!active || !point) {
    return null;
  }
  return (
    <div className="grid min-w-36 gap-1 rounded-lg border bg-popover px-2.5 py-1.5 text-caption card-elevated">
      <div className="flex items-center gap-1.5 font-mono text-foreground">
        <span
          aria-hidden="true"
          className="size-2 shrink-0 rounded-full"
          style={{ backgroundColor: point.color }}
        />
        <span className="truncate">{point.label}</span>
      </div>
      <div className="flex items-center justify-between gap-3">
        <span className="text-muted-foreground">{xCol.label}</span>
        <span className="font-mono text-foreground tabular-nums">
          {formatValue(xCol.kind, point.x)}
        </span>
      </div>
      <div className="flex items-center justify-between gap-3">
        <span className="text-muted-foreground">{yCol.label}</span>
        <span className="font-mono text-foreground tabular-nums">
          {formatValue(yCol.kind, point.y)}
        </span>
      </div>
      {zCol ? (
        <div className="flex items-center justify-between gap-3">
          <span className="text-muted-foreground">{zCol.label}</span>
          <span className="font-mono text-foreground tabular-nums">
            {formatValue(zCol.kind, point.rawZ)}
          </span>
        </div>
      ) : null}
    </div>
  );
}
