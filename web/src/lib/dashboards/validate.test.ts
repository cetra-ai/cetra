import { expect, it } from "vitest";
import type { Chart, Definition, Widget, WidgetQuery } from "./types";
import { validateDashboard, validateDefinition } from "./validate";

function query(measures: unknown[], extra: Record<string, unknown> = {}): WidgetQuery {
  return { source: "traces", measures, ...extra } as WidgetQuery;
}

function chart(overrides: Partial<Widget> & Record<string, unknown> = {}): Widget {
  return {
    id: "w1",
    title: "Requests",
    kind: "chart",
    layout: { x: 0, y: 0, w: 6, h: 4 },
    chart: { type: "line" },
    query: query([{ agg: "count" }]),
    ...overrides,
  } as Widget;
}

function heading(overrides: Record<string, unknown> = {}): Widget {
  return {
    id: "h1",
    title: "Traffic",
    kind: "heading",
    layout: { x: 0, y: 0, w: 60, h: 1 },
    ...overrides,
  } as Widget;
}

function definitionOf(...widgets: Widget[]): Definition {
  return { widgets };
}

/** The issues of a definition with one widget, as `field: message` strings. */
function issuesOf(widget: Widget) {
  return validateDefinition(definitionOf(widget)).map(
    (issue) => `${issue.field}: ${issue.message}`,
  );
}

const valid = { name: "Support", definition: definitionOf(chart()) };

it("accepts a valid dashboard", () => {
  expect(validateDashboard(valid)).toEqual([]);
  expect(
    validateDashboard({ name: "Support", description: "", definition: { widgets: [] } }),
  ).toEqual([]);
});

it("checks the name: trimmed, 1 to 100 characters", () => {
  expect(validateDashboard({ name: "   " })).toEqual([
    { field: "name", message: "must be 1 to 100 characters" },
  ]);
  expect(validateDashboard({ name: `  ${"n".repeat(100)}  ` })).toEqual([]);
  expect(validateDashboard({ name: "n".repeat(101) })).toEqual([
    { field: "name", message: "must be 1 to 100 characters" },
  ]);
});

it("checks the description: trimmed, at most 500 characters, blank is fine", () => {
  expect(validateDashboard({ name: "a", description: "d".repeat(501) })).toEqual([
    { field: "description", message: "must be at most 500 characters" },
  ]);
  expect(validateDashboard({ name: "a", description: `  ${"d".repeat(500)}  ` })).toEqual([]);
  expect(validateDashboard({ name: "a", description: " \t " })).toEqual([]);
});

it("checks the definition only when it is given", () => {
  expect(validateDashboard({ name: "Support" })).toEqual([]);
  const widgets = Array.from({ length: 51 }, (_, index) => heading({ id: `h${index}` }));
  expect(validateDashboard({ name: "a", definition: { widgets } })).toEqual([
    { field: "definition.widgets", message: "must have at most 50 widgets" },
  ]);
});

it("refuses a definition over 256 KiB at definition", () => {
  const big = chart({
    query: query([{ agg: "count" }], { filter: "x".repeat(262_200) }),
  });
  expect(validateDefinition(definitionOf(big))).toEqual([
    { field: "definition", message: "must be at most 262144 bytes" },
  ]);
});

it("checks widget ids: 1 to 64 characters of letters, digits, _ and -, unique", () => {
  expect(issuesOf(chart({ id: "bad id!" }))).toEqual([
    "definition.widgets[0].id: must be 1 to 64 characters of letters, digits, _ or -",
  ]);
  expect(issuesOf(chart({ id: "a".repeat(65) }))).toEqual([
    "definition.widgets[0].id: must be 1 to 64 characters of letters, digits, _ or -",
  ]);
  expect(
    validateDefinition(definitionOf(heading({ id: "same" }), heading({ id: "same" }))),
  ).toEqual([{ field: "definition.widgets[1].id", message: "must be unique in the dashboard" }]);
});

it("checks titles: a heading needs 1 to 100 trimmed characters, a chart at most 100", () => {
  expect(issuesOf(heading({ title: "   " }))).toEqual([
    "definition.widgets[0].title: a heading needs 1 to 100 characters",
  ]);
  expect(issuesOf(chart({ title: "" }))).toEqual([]);
  expect(issuesOf(chart({ title: "t".repeat(101) }))).toEqual([
    "definition.widgets[0].title: must be at most 100 characters",
  ]);
});

it("checks the layout bounds and that x + w fits the grid", () => {
  expect(issuesOf(chart({ layout: { x: 60, y: 0, w: 1, h: 1 } }))).toEqual([
    "definition.widgets[0].layout.x: must be 0 to 59",
    "definition.widgets[0].layout.w: x + w must be at most 60",
  ]);
  expect(issuesOf(chart({ layout: { x: 0, y: 1001, w: 1, h: 1 } }))).toEqual([
    "definition.widgets[0].layout.y: must be 0 to 1000",
  ]);
  expect(issuesOf(chart({ layout: { x: 0, y: 0, w: 61, h: 1 } }))).toEqual([
    "definition.widgets[0].layout.w: must be 1 to 60",
  ]);
  expect(issuesOf(chart({ layout: { x: 40, y: 0, w: 21, h: 1 } }))).toEqual([
    "definition.widgets[0].layout.w: x + w must be at most 60",
  ]);
  expect(issuesOf(chart({ layout: { x: 0, y: 0, w: 1, h: 41 } }))).toEqual([
    "definition.widgets[0].layout.h: must be 1 to 40",
  ]);
});

it("refuses a chart on a heading and a query on a heading", () => {
  expect(issuesOf(heading({ chart: { type: "line" }, query: query([{ agg: "count" }]) }))).toEqual([
    "definition.widgets[0].chart: a heading has no chart",
    "definition.widgets[0].query: a heading has no query",
  ]);
});

it("needs chart and query on a chart widget", () => {
  expect(issuesOf(chart({ chart: undefined, query: undefined }))).toEqual([
    "definition.widgets[0].chart: a chart needs chart",
    "definition.widgets[0].query: a chart needs a query",
  ]);
});

it("checks the chart options by type", () => {
  const stacked = (type: string) => issuesOf(chart({ chart: { type, stacked: true } as Chart }));
  expect(stacked("line")).toEqual([
    "definition.widgets[0].chart.stacked: only bar and area charts stack",
  ]);
  expect(stacked("area")).toEqual([]);
  expect(
    issuesOf(
      chart({
        chart: { type: "bar", split: true },
        query: query([{ agg: "count" }], { breakdown: { field: "name" } }),
      }),
    ),
  ).toEqual(["definition.widgets[0].chart.split: only line charts split"]);
  expect(issuesOf(chart({ chart: { type: "line", fade_below: 5 } }))).toEqual([
    "definition.widgets[0].chart.fade_below: only bar charts fade",
  ]);
  expect(issuesOf(chart({ chart: { type: "bar", fade_below: 0 } }))).toEqual([
    "definition.widgets[0].chart.fade_below: must be 1 to 1000",
  ]);
  expect(issuesOf(chart({ chart: { type: "bar", fade_below: 1001 } }))).toEqual([
    "definition.widgets[0].chart.fade_below: must be 1 to 1000",
  ]);
  expect(issuesOf(chart({ chart: { type: "bar", fade_below: 5 } }))).toEqual([]);
  expect(issuesOf(chart({ chart: { type: "bar", share: true } }))).toEqual([
    "definition.widgets[0].chart.share: only table charts show a share",
  ]);
  expect(issuesOf(chart({ chart: { type: "line", compare: true } as Chart }))).toEqual([
    "definition.widgets[0].chart.compare: only radar charts compare periods",
  ]);
});

it("validates percentile band charts", () => {
  expect(
    issuesOf(
      chart({
        chart: { type: "band" },
        query: query([
          { agg: "p50", field: "duration_ns" },
          { agg: "p95", field: "duration_ns" },
        ]),
      }),
    ),
  ).toEqual([]);
  expect(
    issuesOf(
      chart({
        chart: { type: "band" },
        query: query([{ agg: "p50", field: "duration_ns" }]),
      }),
    ),
  ).toEqual(["definition.widgets[0].query.measures: a percentile band chart has 2 to 5 measures"]);
  expect(
    issuesOf(
      chart({
        chart: { type: "band" },
        query: query([
          { agg: "min", field: "duration_ns" },
          { agg: "p50", field: "duration_ns" },
          { agg: "p75", field: "duration_ns" },
          { agg: "p90", field: "duration_ns" },
          { agg: "p95", field: "duration_ns" },
          { agg: "max", field: "duration_ns" },
        ]),
      }),
    ),
  ).toEqual(["definition.widgets[0].query.measures: a percentile band chart has 2 to 5 measures"]);
  expect(
    issuesOf(
      chart({
        chart: { type: "band" },
        query: query(
          [
            { agg: "p50", field: "duration_ns" },
            { agg: "p95", field: "duration_ns" },
          ],
          { breakdown: { field: "name" } },
        ),
      }),
    ),
  ).toEqual(["definition.widgets[0].query.breakdown: a percentile band chart has no breakdown"]);
  expect(
    issuesOf(
      chart({
        chart: { type: "band" },
        query: query([
          { agg: "avg", field: "duration_ns" },
          { agg: "p95", field: "duration_ns" },
        ]),
      }),
    ),
  ).toEqual([
    "definition.widgets[0].query.measures[0].agg: a percentile band measure must be min, max or a percentile",
  ]);
  expect(
    issuesOf(
      chart({
        chart: { type: "band" },
        query: query([
          { agg: "p95", field: "duration_ns" },
          { agg: "p95", field: "duration_ns" },
        ]),
      }),
    ),
  ).toEqual([
    "definition.widgets[0].query.measures[1].agg: percentile band measures must use distinct statistics",
  ]);
  expect(
    issuesOf(
      chart({
        chart: { type: "band" },
        query: query([
          { agg: "p50", field: "duration_ns", where: "status = 'ok'" },
          { agg: "p95", field: "duration_ns" },
        ]),
      }),
    ),
  ).toEqual([
    "definition.widgets[0].query.measures[0].where: a percentile band measure cannot have a condition",
  ]);
  expect(
    issuesOf(
      chart({
        chart: { type: "band" },
        query: query([
          { agg: "p50", field: "duration_ns" },
          { agg: "p95", field: "cost_total" },
        ]),
      }),
    ),
  ).toEqual([
    "definition.widgets[0].query.measures[1].field: all percentile band measures must use the same field",
  ]);
});

it("validates radar charts", () => {
  expect(
    issuesOf(
      chart({
        chart: { type: "radar", compare: true },
        query: query([{ agg: "avg", field: "value_num" }], {
          source: "scores",
          breakdown: { field: "name", limit: 5, other: false },
        }),
      }),
    ),
  ).toEqual([]);
  expect(
    issuesOf(
      chart({
        chart: { type: "radar" },
        query: query([{ agg: "count" }, { agg: "sum", field: "cost_total" }], {
          breakdown: { field: "name", limit: 4, other: false },
        }),
      }),
    ),
  ).toEqual(["definition.widgets[0].query.measures: a radar chart has exactly one measure"]);
  expect(
    issuesOf(
      chart({
        chart: { type: "radar" },
        query: query([{ agg: "count" }]),
      }),
    ),
  ).toEqual(["definition.widgets[0].query.breakdown: a radar chart needs a breakdown"]);
  expect(
    issuesOf(
      chart({
        chart: { type: "radar" },
        query: query([{ agg: "count" }], {
          breakdown: { field: "name", limit: 2, other: false },
        }),
      }),
    ),
  ).toEqual(["definition.widgets[0].query.breakdown.limit: a radar chart has 3 to 8 groups"]);
  expect(
    issuesOf(
      chart({
        chart: { type: "radar" },
        query: query([{ agg: "count" }], {
          breakdown: { field: "name", limit: Number.NaN, other: false },
        }),
      }),
    ),
  ).toEqual(["definition.widgets[0].query.breakdown.limit: a radar chart has 3 to 8 groups"]);
  expect(
    issuesOf(
      chart({
        chart: { type: "radar" },
        query: query([{ agg: "count" }], {
          breakdown: { field: "name", limit: 9 },
        }),
      }),
    ),
  ).toEqual([
    "definition.widgets[0].query.breakdown.limit: a radar chart has 3 to 8 groups",
    "definition.widgets[0].query.breakdown.other: a radar chart does not group remaining values into other",
  ]);
});

it("validates treemap charts", () => {
  expect(
    issuesOf(
      chart({
        chart: { type: "treemap" },
        query: query(
          [
            { agg: "sum", field: "cost_total" },
            { agg: "avg", field: "duration_ns" },
          ],
          { source: "spans", breakdown: { field: "model", limit: 10 } },
        ),
      }),
    ),
  ).toEqual([]);
  expect(
    issuesOf(
      chart({
        chart: { type: "treemap" },
        query: query([{ agg: "count" }, { agg: "count" }, { agg: "count" }], {
          breakdown: { field: "name" },
        }),
      }),
    ),
  ).toEqual(["definition.widgets[0].query.measures: a treemap chart has 1 or 2 measures"]);
  expect(
    issuesOf(
      chart({
        chart: { type: "treemap" },
        query: query([{ agg: "avg", field: "duration_ns" }], {
          breakdown: { field: "name" },
        }),
      }),
    ),
  ).toEqual([
    "definition.widgets[0].query.measures[0].agg: a treemap's primary measure must be count or sum",
  ]);
  expect(
    issuesOf(
      chart({
        chart: { type: "treemap" },
        query: query([{ agg: "sum", field: "value_num" }], {
          source: "scores",
          breakdown: { field: "name" },
        }),
      }),
    ),
  ).toEqual([
    "definition.widgets[0].query.measures[0].field: a treemap cannot sum signed score values",
  ]);
  expect(
    issuesOf(
      chart({
        chart: { type: "treemap" },
        query: query([{ agg: "count" }]),
      }),
    ),
  ).toEqual(["definition.widgets[0].query.breakdown: a treemap chart needs a breakdown"]);
  expect(
    issuesOf(
      chart({
        chart: { type: "treemap" },
        query: query([{ agg: "count" }], { breakdown: { field: "models" } }),
      }),
    ),
  ).toEqual([
    "definition.widgets[0].query.breakdown.field: a treemap chart cannot break down by a list field",
  ]);
});

it("validates donut charts", () => {
  expect(
    issuesOf(
      chart({
        chart: { type: "donut" },
        query: query([{ agg: "count" }], { breakdown: { field: "status", limit: 12 } }),
      }),
    ),
  ).toEqual([]);
  expect(
    issuesOf(
      chart({
        chart: { type: "donut" },
        query: query([{ agg: "count" }, { agg: "count" }], { breakdown: { field: "status" } }),
      }),
    ),
  ).toEqual(["definition.widgets[0].query.measures: a donut chart has exactly one measure"]);
  expect(
    issuesOf(
      chart({
        chart: { type: "donut" },
        query: query([{ agg: "count_distinct", field: "user_id" }], {
          breakdown: { field: "status" },
        }),
      }),
    ),
  ).toEqual([
    "definition.widgets[0].query.measures[0].agg: a donut chart measure must be count or sum",
  ]);
  expect(
    issuesOf(
      chart({
        chart: { type: "donut" },
        query: query([{ agg: "sum", field: "value_num" }], {
          source: "scores",
          breakdown: { field: "name" },
        }),
      }),
    ),
  ).toEqual([
    "definition.widgets[0].query.measures[0].field: a donut chart cannot sum signed score values",
  ]);
  expect(
    issuesOf(
      chart({
        chart: { type: "donut" },
        query: query([{ agg: "count" }]),
      }),
    ),
  ).toEqual(["definition.widgets[0].query.breakdown: a donut chart needs a breakdown"]);
  expect(
    issuesOf(
      chart({
        chart: { type: "donut" },
        query: query([{ agg: "count" }], { breakdown: { field: "tags", limit: 13 } }),
      }),
    ),
  ).toEqual([
    "definition.widgets[0].query.breakdown.field: a donut chart cannot break down by a list field",
    "definition.widgets[0].query.breakdown.limit: a donut chart has at most 12 groups",
  ]);
  expect(
    issuesOf(
      chart({
        chart: { type: "donut" },
        query: query([{ agg: "count" }], { breakdown: { field: "status", limit: Number.NaN } }),
      }),
    ),
  ).toEqual(["definition.widgets[0].query.breakdown.limit: a donut chart has at most 12 groups"]);
});

it("validates bubble charts", () => {
  expect(
    issuesOf(
      chart({
        chart: { type: "bubble" },
        query: query(
          [
            { agg: "avg", field: "cost_total" },
            { agg: "p95", field: "duration_ns" },
            { agg: "count" },
          ],
          { source: "spans", breakdown: { field: "model" } },
        ),
      }),
    ),
  ).toEqual([]);
  expect(
    issuesOf(
      chart({
        chart: { type: "bubble" },
        query: query([{ agg: "count" }], { breakdown: { field: "name" } }),
      }),
    ),
  ).toEqual(["definition.widgets[0].query.measures: a bubble chart has 2 or 3 measures"]);
  expect(
    issuesOf(
      chart({
        chart: { type: "bubble" },
        query: query([{ agg: "count" }, { agg: "count" }, { agg: "count" }, { agg: "count" }], {
          breakdown: { field: "name" },
        }),
      }),
    ),
  ).toEqual(["definition.widgets[0].query.measures: a bubble chart has 2 or 3 measures"]);
  expect(
    issuesOf(
      chart({
        chart: { type: "bubble" },
        query: query([
          { agg: "avg", field: "cost_total" },
          { agg: "p95", field: "duration_ns" },
        ]),
      }),
    ),
  ).toEqual(["definition.widgets[0].query.breakdown: a bubble chart needs a breakdown"]);
});

it("validates heatmap charts in distribution and matrix modes", () => {
  expect(
    issuesOf(
      chart({
        chart: { type: "heatmap" },
        query: query([{ agg: "count" }], {
          bins: { field: "duration_ns", count: 12, scale: "log" },
        }),
      }),
    ),
  ).toEqual([]);
  expect(
    issuesOf(
      chart({
        chart: { type: "heatmap" },
        query: query([{ agg: "count" }], {
          bins: { field: "duration_ns" },
        }),
      }),
    ),
  ).toEqual([]);
  expect(
    issuesOf(
      chart({
        chart: { type: "heatmap" },
        query: query([{ agg: "avg", field: "duration_ns" }], {
          breakdown: { field: "name" },
        }),
      }),
    ),
  ).toEqual([]);
  expect(
    issuesOf(
      chart({
        chart: { type: "heatmap" },
        query: query([{ agg: "count" }, { agg: "count" }], {
          bins: { field: "duration_ns" },
        }),
      }),
    ),
  ).toEqual(["definition.widgets[0].query.measures: a heatmap chart has exactly one measure"]);
  expect(
    issuesOf(
      chart({
        chart: { type: "heatmap" },
        query: query([{ agg: "count" }]),
      }),
    ),
  ).toEqual(["definition.widgets[0].query.bins: a heatmap chart needs either bins or a breakdown"]);
  expect(
    issuesOf(
      chart({
        chart: { type: "heatmap" },
        query: query([{ agg: "avg", field: "duration_ns", where: "status = 'ok'" }], {
          bins: { field: "duration_ns", count: 12, scale: "linear" },
        }),
      }),
    ),
  ).toEqual([
    "definition.widgets[0].query.measures[0].agg: a distribution heatmap must use count",
    "definition.widgets[0].query.measures[0].where: a distribution heatmap measure cannot have a condition",
  ]);
  expect(
    issuesOf(
      chart({
        chart: { type: "heatmap" },
        query: query([{ agg: "count" }], {
          bins: { field: "name", count: 3 },
        }),
      }),
    ),
  ).toEqual([
    "definition.widgets[0].query.bins.field: not a numeric field of this source",
    "definition.widgets[0].query.bins.count: must be 4 to 24",
  ]);
  expect(
    issuesOf(
      chart({
        chart: { type: "heatmap" },
        query: query([{ agg: "count" }], {
          bins: { field: "duration_ns", count: 25 },
        }),
      }),
    ),
  ).toEqual(["definition.widgets[0].query.bins.count: must be 4 to 24"]);
  expect(
    issuesOf(
      chart({
        chart: { type: "heatmap" },
        query: query([{ agg: "count" }], {
          bins: { field: "duration_ns", count: 12.5 },
        }),
      }),
    ),
  ).toEqual(["definition.widgets[0].query.bins.count: must be 4 to 24"]);
  expect(
    issuesOf(
      chart({
        chart: { type: "heatmap" },
        query: query([{ agg: "count" }], {
          bins: { field: "duration_ns", count: Number.NaN },
        }),
      }),
    ),
  ).toEqual(["definition.widgets[0].query.bins.count: must be 4 to 24"]);
  expect(
    issuesOf(
      chart({
        chart: { type: "heatmap" },
        query: query([{ agg: "count" }], {
          breakdown: { field: "name" },
          bins: { field: "duration_ns" },
        }),
      }),
    ),
  ).toEqual(["definition.widgets[0].query.bins: bins and breakdown cannot both be set"]);
  expect(
    issuesOf(
      chart({
        chart: { type: "line" },
        query: query([{ agg: "count" }], {
          bins: { field: "duration_ns" },
        }),
      }),
    ),
  ).toEqual(["definition.widgets[0].query.bins: bins is only valid on heatmap charts"]);
  expect(
    issuesOf(
      chart({
        chart: { type: "line" },
        query: query([{ agg: "count" }], {
          breakdown: { field: "name" },
          bins: { field: "duration_ns" },
        }),
      }),
    ),
  ).toEqual(["definition.widgets[0].query.bins: bins and breakdown cannot both be set"]);
});

it("validates sankey charts", () => {
  expect(
    issuesOf(
      chart({
        chart: { type: "sankey" },
        query: query([{ agg: "count" }], {
          stages: [{ field: "name" }, { field: "status", limit: 6, other: true }],
        }),
      }),
    ),
  ).toEqual([]);
  expect(
    issuesOf(
      chart({
        chart: { type: "sankey" },
        query: query([{ agg: "sum", field: "cost_total" }], {
          source: "spans",
          stages: [
            { field: "metadata['feature']", limit: 4 },
            { field: "model", limit: 8 },
            { field: "status", limit: 12, other: false },
          ],
        }),
      }),
    ),
  ).toEqual([]);
  expect(
    issuesOf(
      chart({
        chart: { type: "sankey" },
        query: query([{ agg: "count" }], { stages: [{ field: "name" }] }),
      }),
    ),
  ).toEqual(["definition.widgets[0].query.stages: a sankey chart has 2 or 3 stages"]);
  expect(
    issuesOf(
      chart({
        chart: { type: "sankey" },
        query: query([{ agg: "count" }], {
          stages: [
            { field: "name" },
            { field: "status" },
            { field: "environment" },
            { field: "release" },
          ],
        }),
      }),
    ),
  ).toEqual(["definition.widgets[0].query.stages: a sankey chart has 2 or 3 stages"]);
  expect(
    issuesOf(
      chart({
        chart: { type: "sankey" },
        query: query([{ agg: "count" }], {
          stages: [{ field: "tags" }, { field: "models" }],
        }),
      }),
    ),
  ).toEqual([
    "definition.widgets[0].query.stages[0].field: a sankey stage cannot be a list field",
    "definition.widgets[0].query.stages[1].field: a sankey stage cannot be a list field",
  ]);
  expect(
    issuesOf(
      chart({
        chart: { type: "sankey" },
        query: query([{ agg: "count" }], {
          stages: [{ field: "name" }, { field: "name" }],
        }),
      }),
    ),
  ).toEqual([
    "definition.widgets[0].query.stages[1].field: sankey stages must use distinct fields",
  ]);
  expect(
    issuesOf(
      chart({
        chart: { type: "sankey" },
        query: query([{ agg: "count" }], {
          stages: [
            { field: "name", limit: 0 },
            { field: "status", limit: 13 },
          ],
        }),
      }),
    ),
  ).toEqual([
    "definition.widgets[0].query.stages[0].limit: must be 1 to 12",
    "definition.widgets[0].query.stages[1].limit: must be 1 to 12",
  ]);
  expect(
    issuesOf(
      chart({
        chart: { type: "sankey" },
        query: query([{ agg: "count" }], {
          stages: [
            { field: "name", limit: 2.5 },
            { field: "status", limit: Number.NaN },
          ],
        }),
      }),
    ),
  ).toEqual([
    "definition.widgets[0].query.stages[0].limit: must be 1 to 12",
    "definition.widgets[0].query.stages[1].limit: must be 1 to 12",
  ]);
  expect(
    issuesOf(
      chart({
        chart: { type: "sankey" },
        query: query([{ agg: "sum", field: "value_num" }], {
          source: "scores",
          stages: [{ field: "name" }, { field: "source" }],
        }),
      }),
    ),
  ).toEqual([
    "definition.widgets[0].query.measures[0].field: a sankey chart cannot sum signed score values",
  ]);
  expect(
    issuesOf(
      chart({
        chart: { type: "sankey" },
        query: query([{ agg: "count", where: "status = 'ok'" }], {
          stages: [{ field: "name" }, { field: "status" }],
        }),
      }),
    ),
  ).toEqual([
    "definition.widgets[0].query.measures[0].where: a sankey measure cannot have a condition",
  ]);
  expect(
    issuesOf(
      chart({
        chart: { type: "sankey" },
        query: query([{ agg: "count" }], {
          breakdown: { field: "name" },
          stages: [{ field: "name" }, { field: "status" }],
        }),
      }),
    ),
  ).toEqual([
    "definition.widgets[0].query.stages: stages and breakdown cannot both be set",
    "definition.widgets[0].query.breakdown: a sankey chart has no breakdown",
  ]);
  expect(
    issuesOf(
      chart({
        chart: { type: "bar_h" },
        query: query([{ agg: "count" }], {
          breakdown: { field: "name" },
          stages: [{ field: "name" }, { field: "status" }],
        }),
      }),
    ),
  ).toEqual(["definition.widgets[0].query.stages: stages and breakdown cannot both be set"]);
  expect(
    issuesOf(
      chart({
        chart: { type: "heatmap" },
        query: query([{ agg: "count" }], {
          bins: { field: "duration_ns" },
          stages: [{ field: "name" }, { field: "status" }],
        }),
      }),
    ),
  ).toEqual([
    "definition.widgets[0].query.stages: stages cannot be combined with breakdown or bins",
  ]);
  expect(
    issuesOf(
      chart({
        chart: { type: "sankey" },
        query: query([{ agg: "count" }], {
          bins: { field: "duration_ns" },
          stages: [{ field: "name" }, { field: "status" }],
        }),
      }),
    ),
  ).toEqual([
    "definition.widgets[0].query.stages: stages cannot be combined with breakdown or bins",
    "definition.widgets[0].query.bins: bins is only valid on heatmap charts",
  ]);
  expect(
    issuesOf(
      chart({
        chart: { type: "line" },
        query: query([{ agg: "count" }], {
          stages: [{ field: "name" }, { field: "status" }],
        }),
      }),
    ),
  ).toEqual(["definition.widgets[0].query.stages: stages is only valid on sankey charts"]);
  expect(
    issuesOf(
      chart({
        chart: { type: "bar_h" },
        query: query([{ agg: "count" }], {
          breakdown: { field: "name" },
          stages: [],
        }),
      }),
    ),
  ).toEqual(["definition.widgets[0].query.stages: stages is only valid on sankey charts"]);
});

it("needs a breakdown for a split line chart, at most 6 groups", () => {
  const split = (breakdown?: Record<string, unknown>) =>
    issuesOf(
      chart({
        chart: { type: "line", split: true },
        query: query([{ agg: "count" }], breakdown ? { breakdown } : {}),
      }),
    );
  expect(split()).toEqual([
    "definition.widgets[0].query.breakdown: a split chart needs a breakdown",
  ]);
  expect(split({ field: "models", limit: 7 })).toEqual([
    "definition.widgets[0].query.breakdown.limit: a split chart has at most 6 groups",
  ]);
  expect(split({ field: "models", limit: 6 })).toEqual([]);
  expect(split({ field: "models" })).toEqual([]);
});

it("needs a breakdown for a horizontal bar chart", () => {
  expect(issuesOf(chart({ chart: { type: "bar_h" } }))).toEqual([
    "definition.widgets[0].query.breakdown: a horizontal bar chart needs a breakdown",
  ]);
});

it("needs one measure and no breakdown for a number chart", () => {
  expect(
    issuesOf(
      chart({
        chart: { type: "number" },
        query: query([{ agg: "count" }, { agg: "count" }]),
      }),
    ),
  ).toEqual(["definition.widgets[0].query.measures: a number chart has exactly one measure"]);
  expect(
    issuesOf(
      chart({
        chart: { type: "number" },
        query: query([{ agg: "count" }], { breakdown: { field: "name" } }),
      }),
    ),
  ).toEqual(["definition.widgets[0].query.breakdown: a number chart has no breakdown"]);
});

it("checks the measure count: 1 to 6", () => {
  expect(issuesOf(chart({ query: query([]) }))).toEqual([
    "definition.widgets[0].query.measures: must have 1 to 6 measures",
  ]);
  expect(
    issuesOf(chart({ query: query(Array.from({ length: 7 }, () => ({ agg: "count" }))) })),
  ).toEqual(["definition.widgets[0].query.measures: must have 1 to 6 measures"]);
});

it("checks each aggregate's field", () => {
  expect(issuesOf(chart({ query: query([{ agg: "count", field: "name" }]) }))).toEqual([
    "definition.widgets[0].query.measures[0].field: count takes no field",
  ]);
  expect(issuesOf(chart({ query: query([{ agg: "p95" }]) }))).toEqual([
    "definition.widgets[0].query.measures[0].field: needs a numeric field",
  ]);
  expect(issuesOf(chart({ query: query([{ agg: "sum", field: "name" }]) }))).toEqual([
    "definition.widgets[0].query.measures[0].field: not a numeric field of this source",
  ]);
  expect(issuesOf(chart({ query: query([{ agg: "count_distinct" }]) }))).toEqual([
    "definition.widgets[0].query.measures[0].field: count_distinct needs a field",
  ]);
  expect(issuesOf(chart({ query: query([{ agg: "count_distinct", field: "tags" }]) }))).toEqual([
    "definition.widgets[0].query.measures[0].field: count_distinct does not take this field",
  ]);
  expect(issuesOf(chart({ query: query([{ agg: "count_distinct", field: "trace_id" }]) }))).toEqual(
    [],
  );
  expect(
    issuesOf(chart({ query: query([{ agg: "count_distinct", field: "metadata['user']" }]) })),
  ).toEqual([]);
});

it("refuses a bare map column as a field and checks map keys", () => {
  expect(issuesOf(chart({ query: query([{ agg: "count_distinct", field: "metadata" }]) }))).toEqual(
    ["definition.widgets[0].query.measures[0].field: count_distinct does not take this field"],
  );
  expect(
    issuesOf(
      chart({ query: query([{ agg: "count_distinct", field: `metadata['${"k".repeat(257)}']` }]) }),
    ),
  ).toEqual([
    "definition.widgets[0].query.measures[0].field: count_distinct does not take this field",
  ]);
});

it("needs a where for rate, and takes no field", () => {
  expect(issuesOf(chart({ query: query([{ agg: "rate", where: "  " }]) }))).toEqual([
    "definition.widgets[0].query.measures[0].where: rate needs a where",
  ]);
  expect(
    issuesOf(chart({ query: query([{ agg: "rate", field: "name", where: "status = 'error'" }]) })),
  ).toEqual(["definition.widgets[0].query.measures[0].field: rate takes no field"]);
  expect(issuesOf(chart({ query: query([{ agg: "rate", where: "error_count > 0" }]) }))).toEqual(
    [],
  );
});

it("checks the breakdown field and limit", () => {
  expect(
    issuesOf(chart({ query: query([{ agg: "count" }], { breakdown: { field: "duration_ns" } }) })),
  ).toEqual(["definition.widgets[0].query.breakdown.field: not a breakdown field of this source"]);
  expect(
    issuesOf(
      chart({ query: query([{ agg: "count" }], { breakdown: { field: "name", limit: 21 } }) }),
    ),
  ).toEqual(["definition.widgets[0].query.breakdown.limit: must be 1 to 20"]);
  expect(
    issuesOf(
      chart({ query: query([{ agg: "count" }], { breakdown: { field: "name", limit: 20 } }) }),
    ),
  ).toEqual([]);
});

it("checks measure labels: at most 60 characters", () => {
  expect(issuesOf(chart({ query: query([{ agg: "count", label: "l".repeat(61) }]) }))).toEqual([
    "definition.widgets[0].query.measures[0].label: must be at most 60 characters",
  ]);
});

it("reports every error at once, in path order", () => {
  const bad = chart({
    id: "bad id",
    title: "t".repeat(101),
    layout: { x: 59, y: 0, w: 2, h: 0 },
    query: query([{ agg: "count", field: "name" }, { agg: "rate" }], {
      breakdown: { field: "attributes" },
    }),
  });
  expect(issuesOf(bad)).toEqual([
    "definition.widgets[0].id: must be 1 to 64 characters of letters, digits, _ or -",
    "definition.widgets[0].title: must be at most 100 characters",
    "definition.widgets[0].layout.w: x + w must be at most 60",
    "definition.widgets[0].layout.h: must be 1 to 40",
    "definition.widgets[0].query.measures[0].field: count takes no field",
    "definition.widgets[0].query.measures[1].where: rate needs a where",
    "definition.widgets[0].query.breakdown.field: not a breakdown field of this source",
  ]);
});

it("names the dashboard fields first, then the definition, in one result", () => {
  const issues = validateDashboard({
    name: "",
    description: "d".repeat(501),
    definition: definitionOf(heading({ title: "" })),
  });
  expect(issues.map((issue) => issue.field)).toEqual([
    "name",
    "description",
    "definition.widgets[0].title",
  ]);
});
