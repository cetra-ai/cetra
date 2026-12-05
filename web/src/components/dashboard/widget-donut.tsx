import { useState } from "react";
import { Cell, Pie, PieChart } from "recharts";
import { type ChartConfig, ChartContainer } from "@/components/ui/chart";
import { cn } from "@/lib/cn";
import { formatValue } from "@/lib/dashboards/format";
import type { TablePlot, TableRow } from "@/lib/dashboards/plot";

export type WidgetDonutProps = {
  title: string;
  plot: TablePlot;
  colorOf: (group: string | null | undefined, other: boolean, index: number) => string;
  onGroup?: (group: string) => void;
};

type DonutSlice = {
  label: string;
  group: string | null | undefined;
  other: boolean;
  value: number;
  share: number;
  color: string;
};

/**
 * A ring breakdown of positive values with a centered KPI total that pivots to the hovered or
 * focused slice, paired with a compact interactive legend.
 */
export function WidgetDonut({ title, plot, colorOf, onGroup }: WidgetDonutProps) {
  const [activeIndex, setActiveIndex] = useState<number | null>(null);

  const primary = plot.columns[0];
  const kind = primary?.kind ?? "count";

  const positive: Array<{ row: TableRow; value: number }> = [];
  let total = 0;
  for (const row of plot.rows) {
    const value = row.values[0];
    if (typeof value === "number" && Number.isFinite(value) && value > 0) {
      positive.push({ row, value });
      total += value;
    }
  }

  if (positive.length === 0) {
    return (
      <figure
        aria-label={title}
        className="m-0 flex min-h-0 flex-1 items-center justify-center p-2"
      >
        <p className="text-center text-caption text-muted-foreground">
          No positive values in this range.
        </p>
      </figure>
    );
  }

  const slices: DonutSlice[] = positive.map(({ row, value }, index) => ({
    label: row.other ? "Other" : (row.group ?? "Total"),
    group: row.group,
    other: row.other,
    value,
    share: value / total,
    color: colorOf(row.group, row.other, index),
  }));

  const active = activeIndex !== null ? slices[activeIndex] : undefined;
  const hasActive = active !== undefined;
  const config: ChartConfig = { value: { label: primary?.label ?? "" } };

  return (
    <figure
      aria-label={title}
      className="m-0 mt-1 flex min-h-0 flex-1 flex-col items-center gap-3 sm:flex-row sm:items-stretch"
    >
      <div className="relative flex min-h-[160px] w-full shrink-0 items-center justify-center sm:min-h-0 sm:w-[46%] sm:min-w-[160px]">
        <ChartContainer
          config={config}
          initialDimension={{ width: 200, height: 180 }}
          className="aspect-auto h-full w-full"
        >
          <PieChart accessibilityLayer={false}>
            <Pie
              data={slices}
              dataKey="value"
              nameKey="label"
              stroke="none"
              innerRadius="64%"
              outerRadius="86%"
              paddingAngle={slices.length > 1 ? 2 : 0}
              cornerRadius={4}
              isAnimationActive={false}
              onMouseEnter={(_data, index) => setActiveIndex(index)}
              onMouseLeave={() => setActiveIndex(null)}
              onClick={(_data, index) => {
                const slice = slices[index];
                if (slice && onGroup && !slice.other && slice.group) {
                  onGroup(slice.group);
                }
              }}
            >
              {slices.map((slice, index) => (
                <Cell
                  // biome-ignore lint/suspicious/noArrayIndexKey: slices are positional; labels can repeat
                  key={index}
                  fill={slice.color}
                  fillOpacity={!hasActive || activeIndex === index ? 1 : 0.3}
                  className={onGroup && !slice.other && slice.group ? "cursor-pointer" : undefined}
                />
              ))}
            </Pie>
          </PieChart>
        </ChartContainer>
        <div className="pointer-events-none absolute inset-0 flex flex-col items-center justify-center px-6 text-center">
          <span className="max-w-full truncate font-mono text-heading font-semibold leading-tight tabular-nums text-foreground">
            {formatValue(kind, active ? active.value : total)}
          </span>
          <span className="max-w-24 truncate text-caption text-muted-foreground">
            {active ? active.label : "Total"}
          </span>
        </div>
      </div>

      <ul className="m-0 flex min-h-0 w-full flex-1 list-none flex-col gap-0.5 overflow-y-auto p-0">
        {slices.map((slice, index) => {
          const isActive = activeIndex === index;
          const clickableGroup = onGroup && !slice.other && slice.group ? slice.group : undefined;
          const rowClass = cn(
            "focus-ring flex w-full items-center justify-between gap-2 rounded-md px-2 py-1 text-left transition-colors",
            isActive ? "bg-row-hover" : "hover:bg-row-hover",
            !isActive && hasActive ? "opacity-55" : undefined,
            clickableGroup ? "cursor-pointer" : "cursor-default",
          );
          const content = (
            <>
              <span className="flex min-w-0 items-center gap-2" title={slice.label}>
                <span
                  aria-hidden="true"
                  className="size-2 shrink-0 rounded-full"
                  style={{ backgroundColor: slice.color }}
                />
                <span className="truncate text-body text-foreground">{slice.label}</span>
              </span>
              <span className="flex shrink-0 items-center gap-2 font-mono text-caption tabular-nums">
                <span className="text-foreground">{formatValue(kind, slice.value)}</span>
                <span className="w-11 text-right text-muted-foreground">
                  {(slice.share * 100).toFixed(1)}%
                </span>
              </span>
            </>
          );
          const onEnter = () => setActiveIndex(index);
          const onLeave = () => setActiveIndex((prev) => (prev === index ? null : prev));

          return (
            <li
              // biome-ignore lint/suspicious/noArrayIndexKey: slices are positional; labels can repeat
              key={index}
              className="m-0 p-0"
            >
              {clickableGroup ? (
                <button
                  type="button"
                  className={rowClass}
                  onMouseEnter={onEnter}
                  onMouseLeave={onLeave}
                  onFocus={onEnter}
                  onBlur={onLeave}
                  onClick={() => onGroup?.(clickableGroup)}
                >
                  {content}
                </button>
              ) : (
                // biome-ignore lint/a11y/noStaticElementInteractions: hover and focus pivot the center KPI
                <div
                  // biome-ignore lint/a11y/noNoninteractiveTabindex: keyboard users pivot the center KPI
                  tabIndex={0}
                  className={rowClass}
                  onMouseEnter={onEnter}
                  onMouseLeave={onLeave}
                  onFocus={onEnter}
                  onBlur={onLeave}
                >
                  {content}
                </div>
              )}
            </li>
          );
        })}
      </ul>
    </figure>
  );
}
