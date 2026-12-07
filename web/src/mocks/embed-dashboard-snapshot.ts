import type { Schema } from "@/api/types";
import type { Dashboard, Widget } from "@/lib/dashboards/types";
import type { StoryId } from "./projects-data";

export const SEVEN_DAYS_MS = 7 * 24 * 60 * 60 * 1000;
/** Tolerance around 7 days when matching precomputed showcase dashboard queries. */
const RANGE_TOLERANCE_MS = 2 * 60 * 60 * 1000;

export interface EmbedTraceIssueEntry {
  issue: Schema<"Issue">;
  spanIds: string[];
}

export interface EmbedTraceIssuesSnapshot {
  /** Issues attached to showcase traces, keyed by `${story}:${traceId}`. */
  byTrace: Record<string, EmbedTraceIssueEntry[]>;
  /** 14-day occurrence sparkline payloads keyed by issue ID. */
  occurrences: Record<string, Schema<"IssueOccurrences">>;
}

export interface EmbedDashboardsSnapshot {
  /** Precomputed showcase dashboards keyed by `${story}:${dashboardId}`. */
  dashboards: Record<string, Dashboard>;
  /** Precomputed 7-day `POST /dashboards/query` answers keyed by `canonicalShowcaseQueryKey`. */
  queries: Record<string, Schema<"WidgetQueryResponse">>;
  /** Static project schema served to FilterBar so opening a full dashboard skips embed-fetch-full. */
  schema: Schema<"SchemaResponse">;
  /** Static org entitlements served to TimeRangePicker so full dashboards skip embed-fetch-full. */
  entitlements: Schema<"OrgEntitlements">;
  /** Precomputed showcase trace issues and sparklines so span issue banners render without full mock. */
  issues?: EmbedTraceIssuesSnapshot;
}

declare global {
  interface Window {
    __CETRA_EMBED_DASHBOARDS__?: EmbedDashboardsSnapshot;
  }
}

export function readGlobalEmbedDashboards(): EmbedDashboardsSnapshot | undefined {
  return (globalThis as { __CETRA_EMBED_DASHBOARDS__?: EmbedDashboardsSnapshot })
    .__CETRA_EMBED_DASHBOARDS__;
}

function stableStringify(value: unknown): string {
  if (value === null || typeof value !== "object") {
    return JSON.stringify(value);
  }
  if (Array.isArray(value)) {
    return `[${value.map((item) => (item === undefined ? "null" : stableStringify(item))).join(",")}]`;
  }
  const entries = Object.entries(value as Record<string, unknown>)
    .filter(([, entryValue]) => entryValue !== undefined)
    .sort(([left], [right]) => (left < right ? -1 : left > right ? 1 : 0));
  return `{${entries
    .map(([key, entryValue]) => `${JSON.stringify(key)}:${stableStringify(entryValue)}`)
    .join(",")}}`;
}

/**
 * Produces a stable, time-window-independent key for a `POST /dashboards/query` body when its
 * range is the default 7-day window (`to - from ≈ 7d`) and has no time-series bucket timestamps.
 * Returns `undefined` for non-7d ranges or series/heatmap shapes so those fall back to the full
 * in-browser mock dataset.
 */
export function canonicalShowcaseQueryKey(
  story: StoryId,
  body: Schema<"WidgetQueryRequest">,
): string | undefined {
  if (body.shape !== "total" && body.shape !== "sankey") {
    return undefined;
  }
  const fromMs = Date.parse(body.from);
  const toMs = Date.parse(body.to);
  if (!Number.isFinite(fromMs) || !Number.isFinite(toMs)) {
    return undefined;
  }
  if (Math.abs(toMs - fromMs - SEVEN_DAYS_MS) > RANGE_TOLERANCE_MS) {
    return undefined;
  }
  const { from: _from, to: _to, ...rest } = body;
  return `${story}:${stableStringify(rest)}`;
}

/** Matches `useModelRanking` (`components/dashboard/use-model-ranking.ts`) for the default 7d view. */
export function modelRankingWidgetBody(from: string, to: string): Schema<"WidgetQueryRequest"> {
  return {
    from,
    to,
    shape: "total",
    include_eval: false,
    include_experiments: false,
    query: {
      source: "spans",
      filter: "span_kind = 'llm' AND model IS NOT NULL",
      measures: [{ agg: "sum", field: "cost_total" }],
      breakdown: { field: "model", limit: 10, other: false },
    },
  };
}

/**
 * Returns the `POST /dashboards/query` request body for a showcase widget that uses a
 * non-time-series shape (`total` or `sankey`), or `undefined` for series/heatmap/heading widgets.
 */
export function showcaseWidgetBody(
  widget: Widget,
  from: string,
  to: string,
): Schema<"WidgetQueryRequest"> | undefined {
  if (widget.kind !== "chart" || !widget.chart || !widget.query) {
    return undefined;
  }
  const chartType = widget.chart.type;
  const shape =
    chartType === "sankey"
      ? "sankey"
      : chartType === "bar_h" ||
          chartType === "table" ||
          chartType === "number" ||
          chartType === "radar" ||
          chartType === "treemap" ||
          chartType === "donut" ||
          chartType === "bubble"
        ? "total"
        : undefined;
  if (shape === undefined) {
    return undefined;
  }
  const compare =
    chartType === "number" || (chartType === "radar" && widget.chart.compare === true);
  return {
    from,
    to,
    shape,
    query: widget.query,
    include_eval: false,
    include_experiments: false,
    ...(shape === "total" && compare ? { compare: true } : {}),
  };
}

/**
 * Answers the 3 read-only issue endpoints used by `SpanIssues` (`GET /scores?source=issue`,
 * `GET /issues?ids=...`, and `GET /issues/:id/occurrences`) from a precomputed
 * `EmbedTraceIssuesSnapshot`. Returns `undefined` when the snapshot does not cover the request.
 */
export function dispatchTraceIssueRequest(
  tail: string,
  searchParams: URLSearchParams,
  story: StoryId,
  projectId: string,
  now: number,
  snapshot: EmbedTraceIssuesSnapshot | undefined,
): unknown | undefined {
  if (!snapshot) {
    return undefined;
  }
  if (tail === "/scores" && searchParams.get("source") === "issue") {
    const traceId = searchParams.get("trace_id");
    if (!traceId) {
      return undefined;
    }
    const entries = snapshot.byTrace[`${story}:${traceId}`];
    if (!entries) {
      return undefined;
    }
    const ts = new Date(now).toISOString();
    const scores: Schema<"Score">[] = [];
    for (const { issue, spanIds } of entries) {
      const targets = spanIds.length > 0 ? spanIds : [undefined];
      for (const spanId of targets) {
        scores.push({
          score_id: `${issue.id.slice(0, 24)}${traceId.slice(-12)}`,
          project_id: projectId,
          target: { type: "trace", trace_id: traceId },
          name: `issue:${issue.id}`,
          value: { data_type: "boolean", value: true },
          source: "issue",
          metadata: {
            "cetra.issue.source_id": issue.source_id,
            ...(spanId === undefined ? {} : { "cetra.issue.span_id": spanId }),
          },
          created_at: ts,
          updated_at: ts,
          ingest_time: ts,
          deleted: false,
        });
      }
    }
    return { data: scores, next_cursor: null };
  }
  if (tail === "/issues") {
    const idsParam = searchParams.get("ids");
    if (!idsParam) {
      return undefined;
    }
    const wanted = new Set(idsParam.split(",").filter(Boolean));
    const found: Schema<"Issue">[] = [];
    const seen = new Set<string>();
    for (const entries of Object.values(snapshot.byTrace)) {
      for (const { issue } of entries) {
        if (wanted.has(issue.id) && !seen.has(issue.id)) {
          seen.add(issue.id);
          found.push(issue);
        }
      }
    }
    if (found.length === wanted.size) {
      return { data: found, next_cursor: null };
    }
    return undefined;
  }
  if (tail.startsWith("/issues/") && tail.endsWith("/occurrences")) {
    const issueId = tail.slice("/issues/".length, -"/occurrences".length);
    if (issueId && !issueId.includes("/") && issueId in snapshot.occurrences) {
      return snapshot.occurrences[issueId];
    }
  }
  return undefined;
}
