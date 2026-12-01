import { Bar, BarChart, CartesianGrid, Cell, Tooltip, XAxis, YAxis } from "recharts";
import { AXIS_TICK, BAR_RADIUS } from "@/components/charts/plot-helpers";
import { type ChartConfig, ChartContainer } from "@/components/ui/chart";
import { axisTicks, formatValue } from "@/lib/dashboards/format";
import type { TablePlot } from "@/lib/dashboards/plot";

type BarRow = {
  name: string;
  value: number;
  color: string;
  other: boolean;
  values: (number | null)[];
};

/** Width of one character of the axis font (11 px monospace), measured. */
const AXIS_CHAR_PX = 7;
/** The label column's bounds, px: a long label (`github.com/acme/data-pipelines`) gets room, up to a cap. */
const LABEL_MIN_PX = 48;
const LABEL_MAX_PX = 240;
/** Room right of the plot for half of the last tick's label (`$300.00`), which is centred on the edge. */
const RIGHT_MARGIN_PX = 28;

/** The width of the label column for these group names: the longest one, within the bounds. */
export function labelWidth(names: readonly string[]): number {
  const longest = names.reduce((max, name) => Math.max(max, name.length), 0);
  return Math.min(LABEL_MAX_PX, Math.max(LABEL_MIN_PX, Math.ceil(longest * AXIS_CHAR_PX) + 12));
}

/**
 * One horizontal bar per group, sized by the first measure. The tooltip lists every measure.
 * `colorOf` gives a group's colour (the model colours of the dashboard); the other group, which
 * has no colour of its own, is `other`.
 */
export function WidgetBarH({
  plot,
  colorOf,
}: {
  plot: TablePlot;
  colorOf: (group: string | null | undefined, other: boolean) => string;
}) {
  const first = plot.columns[0];
  const rows: BarRow[] = plot.rows.map((row) => ({
    name: row.other ? "Other" : (row.group ?? "Total"),
    value: row.values[0] ?? 0,
    color: colorOf(row.group, row.other),
    other: row.other,
    values: row.values,
  }));
  const largest = rows.reduce((max, row) => Math.max(max, row.value), 0);
  const scale = axisTicks(first?.kind ?? "count", largest);
  const config: ChartConfig = { value: { label: first?.label ?? "" } };
  return (
    <ChartContainer
      config={config}
      initialDimension={{ width: 640, height: 160 }}
      className="aspect-auto min-h-0 w-full flex-1"
    >
      <BarChart
        data={rows}
        layout="vertical"
        margin={{ top: 4, right: RIGHT_MARGIN_PX, left: 0, bottom: 0 }}
      >
        <CartesianGrid
          stroke="var(--border)"
          strokeDasharray="2 3"
          strokeOpacity={0.65}
          horizontal={false}
        />
        <XAxis
          type="number"
          tick={AXIS_TICK}
          ticks={scale.ticks}
          domain={[0, scale.ticks.at(-1) ?? 1]}
          tickFormatter={(value) => scale.format(Number(value))}
          axisLine={false}
          tickLine={false}
        />
        <YAxis
          type="category"
          dataKey="name"
          width={labelWidth(rows.map((row) => row.name))}
          tick={AXIS_TICK}
          axisLine={false}
          tickLine={false}
        />
        <Tooltip
          cursor={{ fill: "var(--muted)" }}
          content={(props) => (
            <BarTooltip
              active={props.active}
              payload={props.payload as ReadonlyArray<{ payload?: BarRow }> | undefined}
              columns={plot.columns}
            />
          )}
        />
        <Bar dataKey="value" isAnimationActive={false} radius={[0, BAR_RADIUS, BAR_RADIUS, 0]}>
          {rows.map((row, index) => (
            // biome-ignore lint/suspicious/noArrayIndexKey: rows are positional; names can repeat
            <Cell key={index} fill={row.color} />
          ))}
        </Bar>
      </BarChart>
    </ChartContainer>
  );
}

function BarTooltip({
  active,
  payload,
  columns,
}: {
  active?: boolean;
  payload?: ReadonlyArray<{ payload?: BarRow }>;
  columns: TablePlot["columns"];
}) {
  const row = payload?.[0]?.payload;
  if (!active || !row) {
    return null;
  }
  return (
    <div className="grid min-w-32 gap-1 rounded-lg border bg-popover/95 px-2.5 py-1.5 text-caption shadow-lg backdrop-blur-xs">
      <div className="font-mono text-muted-foreground">{row.name}</div>
      {columns.map((column, index) => (
        // biome-ignore lint/suspicious/noArrayIndexKey: measures are positional; labels can repeat
        <div key={index} className="flex items-center justify-between gap-3">
          <span className="text-muted-foreground">{column.label}</span>
          <span className="font-mono text-foreground tabular-nums">
            {formatValue(column.kind, row.values[index] ?? null)}
          </span>
        </div>
      ))}
    </div>
  );
}
