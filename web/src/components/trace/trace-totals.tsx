import type { Schema } from "@/api/types";
import { formatCost } from "@/lib/format";

/** Trace count, error count and cost of a set of traces (D-C-31). */
export type Totals = { traceCount: number; errorTraceCount: number; costTotal: number };

/** The API's totals as `Totals`. */
export function totalsOf(data: Schema<"TraceTotals">): Totals {
  return {
    traceCount: data.trace_count,
    errorTraceCount: data.error_trace_count,
    costTotal: data.cost_total,
  };
}

/**
 * Totals of the checked rows: the count is every checked id; errors and cost come from the loaded
 * rows among them (status `error`; a missing cost adds 0).
 */
export function selectionTotals(
  rows: readonly Schema<"TraceSummary">[],
  ids: ReadonlySet<string>,
): Totals {
  const totals: Totals = { traceCount: ids.size, errorTraceCount: 0, costTotal: 0 };
  for (const row of rows) {
    if (ids.has(row.trace_id)) {
      if (row.status === "error") {
        totals.errorTraceCount += 1;
      }
      totals.costTotal += row.cost_total ?? 0;
    }
  }
  return totals;
}

const number = (value: number) => value.toLocaleString("en-US");

/** `1 trace`, `2 traces`, `1,204 traces`: en-US grouping, singular for exactly 1. */
export function countText(n: number, singular: string, plural: string): string {
  return `${number(n)} ${n === 1 ? singular : plural}`;
}

type Props = {
  /** Totals of the checked rows; undefined when no row is checked. */
  selected: Totals | undefined;
  /** Totals of the whole list once loaded. */
  list: Totals | undefined;
  /** The list totals query's status. */
  listStatus: "pending" | "error" | "success";
  /** Number of rows currently loaded in the table. */
  loaded?: number;
  /** How long the list's search took, in ms; shown after the totals while a search is active. */
  searchMs?: number;
};

function Sep() {
  return (
    <span aria-hidden="true" className="mx-1.5 opacity-45">
      {" · "}
    </span>
  );
}

function Parts({ first, totals }: { first: string; totals: Totals }) {
  return (
    <>
      <span className="text-foreground/80">{first}</span>
      <Sep />
      <span className={totals.errorTraceCount > 0 ? "text-status-error" : undefined}>
        {countText(totals.errorTraceCount, "error", "errors")}
      </span>
      <Sep />
      <span className="num text-foreground/80" title="Total cost">
        {formatCost(totals.costTotal)}
      </span>
    </>
  );
}

export function TraceTotalsLine({ selected, list, listStatus, loaded, searchMs }: Props) {
  return (
    <div className="flex h-7 shrink-0 items-center border-t border-border bg-surface px-3 font-mono text-caption tabular-nums text-muted-foreground">
      <section aria-label="Totals" className="flex min-w-0 items-center">
        {selected !== undefined ? (
          <Parts
            first={
              list
                ? `${number(selected.traceCount)} of ${number(list.traceCount)} selected`
                : `${number(selected.traceCount)} selected`
            }
            totals={selected}
          />
        ) : listStatus === "success" && list ? (
          <Parts first={countText(list.traceCount, "trace", "traces")} totals={list} />
        ) : listStatus === "error" ? (
          "Totals unavailable"
        ) : (
          "Counting…"
        )}
        {searchMs !== undefined ? (
          <>
            <Sep />
            <span className="text-foreground/80" title="Search time">
              {number(searchMs)} ms
            </span>
          </>
        ) : null}
      </section>
      {loaded !== undefined ? (
        <span className="ml-auto shrink-0 tabular-nums">{loaded} loaded</span>
      ) : null}
    </div>
  );
}
