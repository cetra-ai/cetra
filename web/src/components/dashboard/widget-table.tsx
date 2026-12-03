import { useEffect, useState, useSyncExternalStore } from "react";
import { formatValue } from "@/lib/dashboards/format";
import type { TablePlot } from "@/lib/dashboards/plot";
import { isEmbedVisible, subscribeEmbedVisible } from "@/lib/embed";
import { PALETTE } from "@/lib/metrics";

/** A map field reads as its key: `metadata['repository']` is "repository". */
const MAP_FIELD = /^(?:metadata|attributes|resource_attributes)\['(.+)'\]$/;

/** The heading of the group column: the breakdown field, a map field by its key, or "Group". */
export function groupHeading(field: string | undefined): string {
  if (field === undefined) {
    return "Group";
  }
  return MAP_FIELD.exec(field)?.[1] ?? field;
}

/** Lowercases a column label for inline metric readouts while keeping acronyms like "LLM calls". */
function metricSuffix(label: string): string {
  if (/^[A-Z]{2,}\b/.test(label)) {
    return label;
  }
  return label.toLowerCase();
}

export function pluralGroupLabel(field: string | undefined, count: number): string {
  const base = groupHeading(field).toLowerCase();
  if (count === 1 || base.endsWith("s")) {
    return `${count} ${base}`;
  }
  if (/[^aeiou]y$/.test(base)) {
    return `${count} ${base.slice(0, -1)}ies`;
  }
  return `${count} ${base}s`;
}

/**
 * A table of the groups of a total answer, one column per measure. With `share`, renders a ranked
 * breakdown with full-width proportional share bars and categorical dots. A model row opens that
 * model's traces.
 */
export function WidgetTable({
  plot,
  breakdownField,
  colorOf,
  onModel,
}: {
  plot: TablePlot;
  /** The split's field: a `model` or `models` group gets the "open traces" button. */
  breakdownField?: string;
  colorOf?: (group: string | null | undefined, other: boolean, index: number) => string;
  onModel?: (model: string) => void;
}) {
  const modelGroups = breakdownField === "model" || breakdownField === "models";
  const hasShare = plot.rows.some((row) => row.share !== undefined);
  const embedVisible = useSyncExternalStore(subscribeEmbedVisible, isEmbedVisible, () => true);
  const [mounted, setMounted] = useState(false);

  useEffect(() => {
    if (!hasShare) {
      return;
    }
    const frame = window.requestAnimationFrame(() => {
      setMounted(true);
    });
    return () => {
      window.cancelAnimationFrame(frame);
    };
  }, [hasShare]);

  const barsRevealed = embedVisible && mounted;

  if (hasShare) {
    const primaryColumn = plot.columns[0];
    const total = plot.rows.reduce((sum, row) => sum + Math.max(0, row.values[0] ?? 0), 0);
    const subtitle =
      primaryColumn && total > 0
        ? `Share of total (${formatValue(primaryColumn.kind, total)})`
        : "Share of total";
    const rowColor = (group: string | null | undefined, other: boolean, index: number) =>
      colorOf
        ? colorOf(group, other, index)
        : other
          ? "var(--muted-foreground)"
          : (PALETTE[index] ?? "var(--muted-foreground)");

    return (
      <div className="mt-1 flex min-h-0 flex-1 flex-col gap-2.5 overflow-y-auto overflow-x-hidden">
        <div className="flex shrink-0 items-baseline justify-between gap-2 text-caption text-muted-foreground">
          <span className="truncate">{subtitle}</span>
          <span className="shrink-0 tabular-nums">
            {pluralGroupLabel(breakdownField, plot.rows.length)}
          </span>
        </div>
        <table
          aria-label={groupHeading(breakdownField)}
          className="w-full border-collapse text-left"
        >
          <tbody className="flex flex-col gap-1.5">
            {plot.rows.map((row, index) => {
              const label = row.other ? "Other" : (row.group ?? "Total");
              const share = row.share ?? 0;
              const color = rowColor(row.group, row.other, index);
              return (
                <tr
                  key={row.group ?? `total-${index}`}
                  className="block rounded-md px-1.5 py-1 transition-colors hover:bg-row-hover"
                >
                  <td className="flex flex-col gap-1.5 p-0">
                    <div className="flex items-center justify-between gap-3">
                      <div className="flex min-w-0 items-center gap-2" title={label}>
                        <span
                          aria-hidden="true"
                          className="size-2 shrink-0 rounded-full"
                          style={{ backgroundColor: color }}
                        />
                        {modelGroups && onModel && row.group && !row.other ? (
                          <button
                            type="button"
                            aria-label={`Open traces of ${row.group}`}
                            className="focus-ring max-w-full truncate rounded-sm text-left text-body font-normal text-foreground hover:text-primary"
                            onClick={() => onModel(row.group as string)}
                          >
                            {row.group}
                          </button>
                        ) : (
                          <span className="truncate text-body font-normal text-foreground">
                            {label}
                          </span>
                        )}
                      </div>
                      <div className="flex shrink-0 items-center gap-4 font-mono text-caption tabular-nums">
                        {plot.columns.slice(1).map((column, offset) => (
                          <span
                            // biome-ignore lint/suspicious/noArrayIndexKey: measures are positional; labels can repeat
                            key={offset}
                            className="hidden whitespace-nowrap text-muted-foreground sm:inline"
                          >
                            {formatValue(column.kind, row.values[offset + 1] ?? null)}{" "}
                            {metricSuffix(column.label)}
                          </span>
                        ))}
                        {primaryColumn ? (
                          <span className="min-w-14 whitespace-nowrap text-right font-medium text-foreground">
                            {formatValue(primaryColumn.kind, row.values[0] ?? null)}
                          </span>
                        ) : null}
                        <span className="min-w-11 whitespace-nowrap text-right text-muted-foreground">
                          {(share * 100).toFixed(1)}%
                        </span>
                      </div>
                    </div>
                    <div className="h-1.5 w-full overflow-hidden rounded-full bg-foreground/[0.06]">
                      <div
                        aria-hidden="true"
                        className={`h-full origin-left rounded-full transition-transform duration-700 ease-[cubic-bezier(0.22,1,0.36,1)] motion-reduce:scale-x-100 motion-reduce:transition-none ${
                          barsRevealed ? "scale-x-100" : "scale-x-0"
                        }`}
                        style={{
                          width: `${share * 100}%`,
                          backgroundColor: color,
                          transitionDelay: `${index * 75}ms`,
                        }}
                      />
                    </div>
                  </td>
                </tr>
              );
            })}
          </tbody>
        </table>
      </div>
    );
  }

  return (
    <div className="min-h-0 flex-1 overflow-auto">
      <table className="w-full text-left text-caption">
        <thead className="text-muted-foreground">
          <tr>
            <th className="py-1 font-medium">{groupHeading(breakdownField)}</th>
            {plot.columns.map((column, index) => (
              <th
                // biome-ignore lint/suspicious/noArrayIndexKey: measures are positional; labels can repeat
                key={index}
                className={`whitespace-nowrap py-1 pl-3 text-right font-medium ${index === 0 ? "w-32" : "w-24"}`}
              >
                {column.label}
              </th>
            ))}
          </tr>
        </thead>
        <tbody>
          {plot.rows.map((row, index) => {
            const label = row.other ? "Other" : (row.group ?? "Total");
            return (
              <tr key={row.group ?? `total-${index}`} className="border-t border-row-line">
                <td className="max-w-0 truncate py-1 pr-2 font-mono" title={label}>
                  {modelGroups && onModel && row.group && !row.other ? (
                    <button
                      type="button"
                      aria-label={`Open traces of ${row.group}`}
                      className="focus-ring max-w-full truncate rounded-sm text-left font-mono"
                      onClick={() => onModel(row.group as string)}
                    >
                      {row.group}
                    </button>
                  ) : (
                    label
                  )}
                </td>
                {plot.columns.map((column, position) => (
                  <td
                    // biome-ignore lint/suspicious/noArrayIndexKey: measures are positional; labels can repeat
                    key={position}
                    className="whitespace-nowrap py-1 pl-3 text-right font-mono tabular-nums"
                  >
                    {formatValue(column.kind, row.values[position] ?? null)}
                  </td>
                ))}
              </tr>
            );
          })}
        </tbody>
      </table>
    </div>
  );
}
