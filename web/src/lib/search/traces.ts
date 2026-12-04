import type { Schema } from "@/api/types";
import { type EmbedFocus, isEmbedMode } from "@/lib/embed";
import {
  FILTER_MAX,
  parseEnum,
  parseFlag,
  parseHex,
  parseRfc3339,
  parseString,
  parseViewId,
  SEARCH_MAX,
} from "@/lib/search/common";
import { PRESETS, type Preset } from "@/lib/time-range";

const TRACE_SORTS = ["start_time", "duration", "cost_total", "total_tokens"] as const;
const SORT_ORDERS = ["asc", "desc"] as const;
const TRACE_MODES = ["tree", "timeline", "transcript"] as const;

export type TraceMode = (typeof TRACE_MODES)[number];

/** The Tree mode's metric columns, in their default order. */
export const TREE_METRICS = ["duration", "tokens", "cost"] as const;

export type TreeMetric = (typeof TREE_METRICS)[number];

/** The span panel's tabs. */
export const SPAN_TABS = ["chat", "io", "attributes", "scores", "annotate"] as const;

export type SpanTab = (typeof SPAN_TABS)[number];

/** The most span ids an embed's `collapse` names. */
const COLLAPSE_MAX = 20;

/** Search params of the full trace page. The list keeps its own URL. */
export type TracePageSearch = {
  span?: string;
  mode?: TraceMode;
  /**
   * Embed-only focus mode: `transcript` hides TraceHeader; `tree` hides it too, in Tree mode;
   * `chat` renders only the span ChatTab.
   */
  focus?: EmbedFocus;
  /** Embed-only Tree mode metric columns, in order, each once (`cost` or `cost,tokens,duration`). */
  metrics?: string;
  /** Embed-only span ids collapsed when the tree loads, comma-separated. */
  collapse?: string;
  /** Embed-only tab the span panel opens on. */
  tab?: SpanTab;
};

export function parseTracePageSearch(search: Record<string, unknown>): TracePageSearch {
  const span = parseHex(search.span, 16);
  const mode = parseEnum(search.mode, TRACE_MODES);
  const focus =
    isEmbedMode() &&
    (search.focus === "transcript" || search.focus === "chat" || search.focus === "tree")
      ? search.focus
      : undefined;
  const embed = isEmbedMode();
  const metrics = embed ? parseMetricOrder(search.metrics) : undefined;
  const collapse = embed ? parseCollapse(search.collapse) : undefined;
  const tab = embed ? parseEnum(search.tab, SPAN_TABS) : undefined;
  return {
    ...(span ? { span } : {}),
    ...(mode ? { mode } : {}),
    ...(focus ? { focus } : {}),
    ...(metrics ? { metrics } : {}),
    ...(collapse ? { collapse } : {}),
    ...(tab ? { tab } : {}),
  };
}

/** Comma-separated span ids (16 lowercase hex), at most `COLLAPSE_MAX`; anything else is dropped. */
function parseCollapse(value: unknown): string | undefined {
  if (typeof value !== "string") {
    return undefined;
  }
  const ids = value.split(",");
  return ids.length <= COLLAPSE_MAX && ids.every((id) => parseHex(id, 16) === id)
    ? value
    : undefined;
}

/** A comma-separated list of Tree metrics, each once; anything else is dropped. */
function parseMetricOrder(value: unknown): string | undefined {
  return typeof value === "string" && metricOrderOf(value) ? value : undefined;
}

/** The metric ids of a parsed `metrics` value, or undefined for the default order. */
export function metricOrderOf(value: string | undefined): TreeMetric[] | undefined {
  if (value === undefined) {
    return undefined;
  }
  const ids = value.split(",");
  const known: ReadonlySet<string> = new Set(TREE_METRICS);
  if (ids.length === 0 || new Set(ids).size !== ids.length || !ids.every((id) => known.has(id))) {
    return undefined;
  }
  return ids as TreeMetric[];
}

export const TRACE_COLUMN_IDS = [
  "status",
  "start",
  "name",
  "input",
  "output",
  "duration",
  "tokens",
  "cost",
  "models",
  "prompts",
  "session",
  "user",
  "tags",
  "env",
  "release",
  "spans",
  "errors",
  "llm_calls",
  "trace_id",
] as const;

export type TraceColumnId = (typeof TRACE_COLUMN_IDS)[number];

const TRACE_COLUMN_ID_SET: ReadonlySet<string> = new Set(TRACE_COLUMN_IDS);

export type TracesSearch = {
  sort?: Schema<"TraceSort">;
  order?: Schema<"SortOrder">;
  trace?: string;
  span?: string;
  range?: Preset;
  from?: string;
  to?: string;
  search?: string;
  eval?: 1;
  exp?: 1;
  cols?: string;
  filter?: string;
  view?: string;
  mode?: TraceMode;
  /** `1` while the traces list follows the live stream. */
  live?: 1;
  /** Embed-only single-pane focus mode: renders only the data table and totals footer. */
  focus?: EmbedFocus;
};

/** Disabled reason for the live toggle. Undefined when a preset range sorted by start time, newest first, can follow the stream. */
export function traceLiveReason(search: TracesSearch): string | undefined {
  if (isEmbedMode()) {
    return "Live updates are unavailable in embedded preview";
  }
  if (search.from !== undefined && search.to !== undefined) {
    return "Live needs a relative time range";
  }
  if ((search.sort ?? "start_time") !== "start_time" || (search.order ?? "desc") !== "desc") {
    return "Live follows start time, newest first";
  }
  return undefined;
}

/** Fixed column ids, plus `score:<name>` for a non-empty name. */
export function isTraceColumnId(id: string): boolean {
  return TRACE_COLUMN_ID_SET.has(id) || (id.startsWith("score:") && id.length > "score:".length);
}

export function parseTracesSearch(search: Record<string, unknown>): TracesSearch {
  const sort = parseEnum(search.sort, TRACE_SORTS);
  const order = parseEnum(search.order, SORT_ORDERS);
  const trace = parseHex(search.trace, 32);
  const span = parseHex(search.span, 16);
  const range = parseEnum(search.range, PRESETS);
  const from = parseRfc3339(search.from);
  const to = parseRfc3339(search.to);
  const absolute = from !== undefined && to !== undefined && Date.parse(from) < Date.parse(to);
  const text = parseString(search.search, SEARCH_MAX);
  const evalOn = parseFlag(search.eval);
  const expOn = parseFlag(search.exp);
  const cols = parseCols(search.cols);
  const filter = parseString(search.filter, FILTER_MAX);
  const view = parseViewId(search.view);
  const mode = parseEnum(search.mode, TRACE_MODES);
  const live = parseFlag(search.live);
  const focus = isEmbedMode() && search.focus === "table" ? "table" : undefined;
  return {
    ...(sort ? { sort } : {}),
    ...(order ? { order } : {}),
    ...(trace ? { trace } : {}),
    ...(span ? { span } : {}),
    ...(range ? { range } : {}),
    ...(absolute ? { from, to } : {}),
    ...(text ? { search: text } : {}),
    ...(evalOn ? { eval: 1 } : {}),
    ...(expOn ? { exp: 1 } : {}),
    ...(cols ? { cols } : {}),
    ...(filter ? { filter } : {}),
    ...(view ? { view } : {}),
    ...(mode ? { mode } : {}),
    ...(live ? { live: 1 } : {}),
    ...(focus ? { focus } : {}),
  };
}

function parseCols(value: unknown): string | undefined {
  if (typeof value !== "string") {
    return undefined;
  }
  const ids: string[] = [];
  for (const part of value.split(",")) {
    const id = part.trim();
    if (!isTraceColumnId(id) || ids.includes(id)) {
      continue;
    }
    ids.push(id);
  }
  return ids.length > 0 ? ids.join(",") : undefined;
}
