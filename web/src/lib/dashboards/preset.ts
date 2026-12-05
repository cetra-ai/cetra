import { COLUMNS } from "./draft";
import type { Chart, Measure, Widget, WidgetQuery, WidgetSource } from "./types";

/** Building blocks of the built-in dashboards: the Overview and the templates (D-C-21). */

/** Rows of a chart. */
export const CHART_HEIGHT = 7;
/** Rows of a number tile. */
export const NUMBER_HEIGHT = 4;
/** Half the grid's width. */
export const HALF = COLUMNS / 2;
/** Full width of the grid. */
export const FULL = COLUMNS;
/** LLM spans with a model. */
export const LLM = "span_kind = 'llm' AND model IS NOT NULL";
/** LLM spans with a time to first token. */
export const LLM_TTFT = "span_kind = 'llm' AND ttft_ns IS NOT NULL";
export const ERROR = "status = 'error'";

/** A number tile `w` columns wide at column `x` of the first row. */
export function numberAt(id: string, title: string, x: number, w: number, q: WidgetQuery): Widget {
  return {
    id,
    title,
    kind: "chart",
    chart: { type: "number" },
    query: q,
    layout: { x, y: 0, w, h: NUMBER_HEIGHT },
  };
}

/** A chart at `(x, y)` — defaults to half width (`w: 30`), standard height (`h: 7`). */
export function chartAt(
  id: string,
  title: string,
  x: number,
  y: number,
  settings: Chart,
  q: WidgetQuery,
  size: { w?: number; h?: number } = {},
): Widget {
  return {
    id,
    title,
    layout: { x, y, w: size.w ?? HALF, h: size.h ?? CHART_HEIGHT },
    kind: "chart",
    chart: settings,
    query: q,
  };
}

/** A query over one source: its measures, an optional filter, breakdown, bins, or stages. */
export function query(
  source: WidgetSource,
  measures: Measure[],
  options: {
    filter?: string;
    breakdown?: WidgetQuery["breakdown"];
    bins?: WidgetQuery["bins"];
    stages?: WidgetQuery["stages"];
  } = {},
): WidgetQuery {
  return {
    source,
    measures,
    ...(options.filter ? { filter: options.filter } : {}),
    ...(options.breakdown ? { breakdown: options.breakdown } : {}),
    ...(options.bins ? { bins: options.bins } : {}),
    ...(options.stages ? { stages: options.stages } : {}),
  };
}
