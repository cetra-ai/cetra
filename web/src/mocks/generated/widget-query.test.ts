import { beforeEach, expect, it } from "vitest";
import type { Schema } from "@/api/types";
import { createDataset, visibleTraces } from "@/mocks/generated/dataset";
import { largeHandlers } from "@/mocks/generated/handlers";
import { server } from "@/mocks/node";

const NOW = Date.parse("2026-06-01T00:00:00.000Z");
const DAY_MS = 86_400_000;
const URL_PATH = `${location.origin}/api/v1/projects/acme%2Fsupport-bot/dashboards/query`;
const RANGE = {
  from: new Date(NOW - 30 * DAY_MS).toISOString(),
  to: new Date(NOW + DAY_MS).toISOString(),
};

type Body = Schema<"WidgetQueryRequest">;

async function ask(
  body: Partial<Body> & Pick<Body, "query">,
): Promise<{ status: number; json: unknown }> {
  const response = await fetch(URL_PATH, {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ ...RANGE, shape: "total", ...body }),
  });
  return { status: response.status, json: await response.json() };
}

const dataset = createDataset({ seed: 3, now: NOW, traces: 300 });
beforeEach(() => {
  server.use(...largeHandlers(dataset));
});

function inRange(start: string): boolean {
  const time = Date.parse(start);
  return time >= Date.parse(RANGE.from) && time < Date.parse(RANGE.to);
}

it("counts the visible traces of the range in every bucket", async () => {
  const visible = visibleTraces(dataset.traces, false, false).filter((trace) =>
    inRange(trace.start_time),
  );
  const answer = await ask({
    shape: "series",
    bucket: "1d",
    query: { source: "traces", measures: [{ agg: "count" }] },
  });
  const body = answer.json as Schema<"WidgetSeriesResponse"> & { shape: string };
  expect(answer.status).toBe(200);
  expect(body.shape).toBe("series");
  const counted = body.series
    .flatMap((series) => series.points)
    .reduce((sum, point) => sum + (point.value ?? 0), 0);
  expect(counted).toBe(visible.length);
});

it("keeps the largest groups of a breakdown and sums the rest into other", async () => {
  const all = await ask({ query: { source: "traces", measures: [{ agg: "count" }] } });
  const total = (all.json as { rows: { values: number[] }[] }).rows[0]?.values[0] ?? 0;
  const split = await ask({
    query: {
      source: "traces",
      measures: [{ agg: "count" }],
      breakdown: { field: "status", limit: 1, other: true },
    },
  });
  const rows = (split.json as { rows: { group?: string; other: boolean; values: number[] }[] })
    .rows;
  expect(rows).toHaveLength(2);
  expect(rows[0]?.other).toBe(false);
  expect(rows[1]).toMatchObject({ other: true });
  expect((rows[0]?.values[0] ?? 0) + (rows[1]?.values[0] ?? 0)).toBe(total);
});

it("answers a rate as the share of the rows that match its condition", async () => {
  const visible = visibleTraces(dataset.traces, false, false).filter((trace) =>
    inRange(trace.start_time),
  );
  const errors = visible.filter((trace) => trace.status === "error").length;
  const answer = await ask({
    query: { source: "traces", measures: [{ agg: "rate", where: "status = 'error'" }] },
  });
  const rows = (answer.json as { rows: { values: number[] }[] }).rows;
  expect(rows[0]?.values[0]).toBeCloseTo(errors / visible.length, 10);
});

it("answers a total with its previous range when asked to compare", async () => {
  const answer = await ask({
    compare: true,
    query: { source: "traces", measures: [{ agg: "count" }] },
  });
  const rows = (answer.json as { rows: { values: number[]; previous: number[] }[] }).rows;
  expect(rows[0]?.previous).toHaveLength(1);
  expect(rows[0]?.previous[0]).toBeGreaterThanOrEqual(0);
});

it("splits LLM spans by model, with no time to first token", async () => {
  const llm = await ask({
    query: {
      source: "spans",
      filter: "span_kind = 'llm' AND model IS NOT NULL",
      measures: [{ agg: "sum", field: "cost_total", label: "Cost" }],
      breakdown: { field: "model", limit: 2, other: false },
    },
  });
  const rows = (llm.json as { rows: { group?: string; values: number[] }[] }).rows;
  expect(rows.length).toBeGreaterThan(0);
  expect(rows.length).toBeLessThanOrEqual(2);
  const ttft = await ask({
    query: {
      source: "spans",
      filter: "span_kind = 'llm' AND ttft_ns IS NOT NULL",
      measures: [{ agg: "p50", field: "ttft_ns" }],
    },
  });
  expect((ttft.json as { rows: { values: unknown[] }[] }).rows[0]?.values[0]).toBeNull();
});

it("lets a filter that names environment reach the evaluation traces", async () => {
  const evaluation = visibleTraces(dataset.traces, true, false).filter(
    (trace) => trace.environment === "cetra-eval" && inRange(trace.start_time),
  ).length;
  const answer = await ask({
    filter: "environment = 'cetra-eval'",
    query: { source: "traces", measures: [{ agg: "count" }] },
  });
  expect((answer.json as { rows: { values: number[] }[] }).rows[0]?.values[0]).toBe(evaluation);
});

it("refuses a filter it cannot evaluate, with invalid_filter", async () => {
  const answer = await ask({
    query: { source: "traces", filter: "attributes['team'] = 'a'", measures: [{ agg: "count" }] },
  });
  expect(answer.status).toBe(400);
  expect(answer.json).toMatchObject({
    code: "invalid_filter",
    detail: "The mock cannot evaluate this filter.",
    errors: [{ field: "query.filter" }],
  });
});

it("ranks a dashboard split's groups by the first measure, keeps 20 and has no other group", async () => {
  // Six models are too few to pass the limit: every trace gets one of thirty.
  const wide = {
    ...dataset,
    traces: dataset.traces.map((trace, index) => ({
      ...trace,
      models: [`model-${String(index % 30).padStart(2, "0")}`],
    })),
  };
  server.use(...largeHandlers(wide));
  const measures = [{ agg: "sum" as const, field: "cost_total" }];
  const split = await ask({ group_by: "model", query: { source: "spans", measures } });
  const rows = (split.json as { rows: { group?: string; other: boolean; values: number[] }[] })
    .rows;
  expect(rows).toHaveLength(20);
  expect(rows.some((row) => row.other)).toBe(false);
  // The split is the breakdown of the twenty largest groups, with no other group.
  const breakdown = await ask({
    query: {
      source: "spans",
      measures,
      breakdown: { field: "model", limit: 20, other: false },
    },
  });
  expect(rows).toEqual((breakdown.json as { rows: unknown[] }).rows);
  const values = rows.map((row) => row.values[0] ?? 0);
  expect([...values].sort((left, right) => right - left)).toEqual(values);
});

/** The in-range visible traces' `user.plan`, decoded from its JSON string. */
function plansInRange(): string[] {
  return visibleTraces(dataset.traces, false, false)
    .filter((trace) => inRange(trace.start_time))
    .flatMap((trace) => {
      const raw = trace.metadata?.["user.plan"];
      return raw === undefined ? [] : [JSON.parse(raw) as string];
    });
}

it("breaks down by a metadata key, decoding JSON-encoded values", async () => {
  const plans = plansInRange();
  expect(plans.length).toBeGreaterThan(0);
  const answer = await ask({
    query: {
      source: "traces",
      measures: [{ agg: "count" }],
      breakdown: { field: "metadata['user.plan']", limit: 20, other: false },
    },
  });
  expect(answer.status).toBe(200);
  const rows = (answer.json as { rows: { group?: string; values: number[] }[] }).rows;
  const expected = new Map<string, number>();
  for (const plan of plans) {
    expected.set(plan, (expected.get(plan) ?? 0) + 1);
  }
  expect(new Map(rows.map((row) => [row.group ?? "", row.values[0] ?? 0]))).toEqual(expected);
});

it("filters on a metadata key, and a missing key is null", async () => {
  const plans = plansInRange();
  const plan = plans[0] ?? "";
  const equal = await ask({
    query: {
      source: "traces",
      filter: `metadata['user.plan'] = '${plan}'`,
      measures: [{ agg: "count" }],
    },
  });
  expect(equal.status).toBe(200);
  expect((equal.json as { rows: { values: number[] }[] }).rows[0]?.values[0]).toBe(
    plans.filter((candidate) => candidate === plan).length,
  );
  const missing = await ask({
    query: {
      source: "traces",
      filter: "metadata['repository'] IS NOT NULL",
      measures: [{ agg: "count" }],
    },
  });
  expect(missing.status).toBe(200);
  expect((missing.json as { rows: { values: number[] }[] }).rows[0]?.values[0]).toBe(0);
});

it("refuses a metadata breakdown on scores", async () => {
  const answer = await ask({
    query: {
      source: "scores",
      measures: [{ agg: "count" }],
      breakdown: { field: "metadata['user.plan']" },
    },
  });
  expect(answer.status).toBe(400);
});

it("answers a heatmap query with finite ascending y_edges, sparse sorted cells, and overflow on outliers", async () => {
  // Build >= 101 traces so nearest-rank p99 < max and overflow triggers.
  const baseTrace = dataset.traces[0];
  if (!baseTrace) {
    throw new Error("dataset has no traces");
  }
  const outlierDataset = {
    ...dataset,
    traces: Array.from({ length: 105 }, (_, index) => ({
      ...baseTrace,
      trace_id: `trace-${index}`,
      start_time: new Date(NOW - (index % 3) * 3_600_000 - 1_000).toISOString(),
      duration_ns: index === 0 ? 1_000_000_000_000 : (index + 1) * 1_000_000,
    })),
  };
  server.use(...largeHandlers(outlierDataset));

  const answer = await ask({
    shape: "heatmap",
    bucket: "1h",
    group_by: "model",
    query: {
      source: "traces",
      measures: [{ agg: "count" }],
      bins: { field: "duration_ns", count: 12, scale: "log" },
    },
  });
  expect(answer.status).toBe(200);
  const body = answer.json as Schema<"WidgetHeatmapResponse"> & { shape: string };
  expect(body.shape).toBe("heatmap");
  expect(body.y_field).toBe("duration_ns");
  expect(body.overflow).toBe(true);
  expect(body.y_edges.length).toBeGreaterThanOrEqual(3);
  for (let index = 1; index < body.y_edges.length; index += 1) {
    expect(body.y_edges[index]).toBeGreaterThan(
      body.y_edges[index - 1] ?? Number.NEGATIVE_INFINITY,
    );
  }
  const totalCount = body.cells.reduce((sum, cell) => sum + cell.count, 0);
  expect(totalCount).toBe(105);
  for (let index = 1; index < body.cells.length; index += 1) {
    const prev = body.cells[index - 1];
    const curr = body.cells[index];
    if (prev && curr) {
      const order = prev.time.localeCompare(curr.time) || prev.bin - curr.bin;
      expect(order).toBeLessThan(0);
    }
  }
});

it("returns an empty heatmap response on an empty range and rejects invalid bins", async () => {
  const empty = await ask({
    from: new Date(NOW + 10 * DAY_MS).toISOString(),
    to: new Date(NOW + 11 * DAY_MS).toISOString(),
    shape: "heatmap",
    bucket: "1h",
    query: {
      source: "traces",
      measures: [{ agg: "count" }],
      bins: { field: "duration_ns", count: 8, scale: "linear" },
    },
  });
  expect(empty.status).toBe(200);
  expect(empty.json).toEqual({
    shape: "heatmap",
    bucket_ns: 3_600_000_000_000,
    y_field: "duration_ns",
    y_edges: [],
    overflow: false,
    cells: [],
  });

  const missingBins = await ask({
    shape: "heatmap",
    query: { source: "traces", measures: [{ agg: "count" }] },
  });
  expect(missingBins.status).toBe(400);

  const badField = await ask({
    shape: "heatmap",
    query: {
      source: "traces",
      measures: [{ agg: "count" }],
      bins: { field: "unknown_field" },
    },
  });
  expect(badField.status).toBe(400);
});

it("answers a 2-stage sankey count query on traces and rejects invalid stages, breakdown, or measure where", async () => {
  const answer = await ask({
    shape: "sankey",
    query: {
      source: "traces",
      measures: [{ agg: "count", label: "Traces" }],
      stages: [
        { field: "name", limit: 3 },
        { field: "status", limit: 3 },
      ],
    },
  });
  expect(answer.status).toBe(200);
  const body = answer.json as Schema<"WidgetSankeyResponse"> & { shape: string };
  expect(body.shape).toBe("sankey");
  expect(body.stages).toHaveLength(2);
  expect(body.stages[0]?.field).toBe("name");
  expect(body.stages[1]?.field).toBe("status");
  expect(body.links.length).toBeGreaterThan(0);
  for (const stage of body.stages) {
    for (const node of stage.nodes) {
      if (node.other) {
        expect("label" in node).toBe(false);
      } else {
        expect(typeof node.label).toBe("string");
      }
    }
  }

  const badList = await ask({
    shape: "sankey",
    query: {
      source: "traces",
      measures: [{ agg: "count" }],
      stages: [{ field: "tags" }, { field: "status" }],
    },
  });
  expect(badList.status).toBe(400);

  const withBreakdown = await ask({
    shape: "sankey",
    query: {
      source: "traces",
      measures: [{ agg: "count" }],
      breakdown: { field: "name" },
      stages: [{ field: "name" }, { field: "status" }],
    },
  });
  expect(withBreakdown.status).toBe(400);

  const withWhere = await ask({
    shape: "sankey",
    query: {
      source: "traces",
      measures: [{ agg: "count", where: "status = 'ok'" }],
      stages: [{ field: "name" }, { field: "status" }],
    },
  });
  expect(withWhere.status).toBe(400);
});

it("answers a 3-stage spans cost sankey with flow conservation, non-null span fields, and other: false conjunction filtering", async () => {
  const answer = await ask({
    shape: "sankey",
    query: {
      source: "spans",
      measures: [{ agg: "sum", field: "cost_total", label: "Cost" }],
      stages: [
        { field: "metadata['user.plan']", limit: 2, other: false },
        { field: "model", limit: 2 },
        { field: "status", limit: 3 },
      ],
    },
  });
  expect(answer.status).toBe(200);
  const body = answer.json as Schema<"WidgetSankeyResponse"> & { shape: string };
  expect(body.shape).toBe("sankey");
  expect(body.stages).toHaveLength(3);
  expect(body.stages[0]?.nodes.some((n) => n.other)).toBe(false);
  expect(body.stages[0]?.nodes.length).toBeLessThanOrEqual(2);

  // Flow conservation on every middle node: sum(incoming) == sum(outgoing) == node.total.
  const midStage = body.stages[1];
  expect(midStage?.nodes.length).toBeGreaterThan(0);
  midStage?.nodes.forEach((node, idx) => {
    const incoming = body.links
      .filter((link) => link.stage === 0 && link.target === idx)
      .reduce((sum, link) => sum + link.value, 0);
    const outgoing = body.links
      .filter((link) => link.stage === 1 && link.source === idx)
      .reduce((sum, link) => sum + link.value, 0);
    expect(incoming).toBeCloseTo(outgoing, 10);
    expect(outgoing).toBeCloseTo(node.total, 10);
  });

  // Verify spanRows populates name, status, and provider (never all null).
  const byProvider = await ask({
    shape: "sankey",
    query: {
      source: "spans",
      measures: [{ agg: "count" }],
      stages: [{ field: "name" }, { field: "provider" }],
    },
  });
  expect(byProvider.status).toBe(200);
  const providerBody = byProvider.json as Schema<"WidgetSankeyResponse">;
  expect(providerBody.stages[0]?.nodes.length).toBeGreaterThan(0);
  expect(providerBody.stages[1]?.nodes.some((n) => n.label === "anthropic")).toBe(true);

  // Verify scoreRows populates source and value_str.
  const byScoreSource = await ask({
    shape: "sankey",
    query: {
      source: "scores",
      measures: [{ agg: "count" }],
      stages: [{ field: "name" }, { field: "source" }],
    },
  });
  expect(byScoreSource.status).toBe(200);
  const scoreBody = byScoreSource.json as Schema<"WidgetSankeyResponse">;
  expect(scoreBody.stages[0]?.nodes.length).toBeGreaterThan(0);
  expect(scoreBody.stages[1]?.nodes.length).toBeGreaterThan(0);
  expect(scoreBody.links.length).toBeGreaterThan(0);
});
