import { describe, expect, it } from "vitest";
import dashboardDocument from "../../../../fixtures/api/static/dashboard.json";
import { blankForm, CHART_TYPES, formOf, widgetOf, withSource } from "./editor";
import type { Definition, Widget } from "./types";

const definition = dashboardDocument.definition as Definition;

function widgetNamed(title: string): Widget {
  const widget = definition.widgets.find((item) => item.title === title);
  if (!widget) {
    throw new Error(`no fixture widget ${title}`);
  }
  return widget;
}

describe("formOf and widgetOf", () => {
  it("round-trips a stored widget unchanged", () => {
    for (const widget of definition.widgets) {
      if (widget.kind === "chart") {
        expect(widgetOf(formOf(widget), widget)).toEqual(widget);
      }
    }
  });

  it("writes only the options of the chart type", () => {
    const base: Widget = { ...widgetNamed("Requests by model") };
    const form = { ...formOf(base), type: "line" as const, stacked: true, fadeBelow: "4" };
    const widget = widgetOf(form, base);
    expect(widget.chart).toEqual({ type: "line" });

    const bar = widgetOf(
      { ...form, type: "bar", stacked: true, split: true, fadeBelow: "4", share: true },
      base,
    );
    expect(bar.chart).toEqual({ type: "bar", stacked: true, fade_below: 4 });
  });

  it("round-trips radar compare and strips compare when switching away from radar", () => {
    const radarWidget: Widget = {
      id: "w-radar",
      title: "Quality",
      kind: "chart",
      layout: { x: 0, y: 0, w: 20, h: 8 },
      chart: { type: "radar", compare: true },
      query: {
        source: "scores",
        measures: [{ agg: "avg", field: "value_num" }],
        breakdown: { field: "name", limit: 5, other: false },
      },
    };
    const form = formOf(radarWidget);
    expect(form.compare).toBe(true);
    expect(widgetOf(form, radarWidget)).toEqual(radarWidget);

    const switched = widgetOf({ ...form, type: "bar_h" }, radarWidget);
    expect(switched.chart).toEqual({ type: "bar_h" });
  });

  it("writes a map key typed for count_distinct as the field", () => {
    const base: Widget = {
      id: "w-1",
      title: "",
      kind: "chart",
      layout: { x: 0, y: 0, w: 6, h: 7 },
    };
    const form = {
      ...blankForm(),
      measures: [
        {
          rowId: "r",
          agg: "count_distinct" as const,
          field: "trace_id",
          mapKey: "metadata['tier']",
          where: "",
          label: "",
        },
      ],
    };
    expect(widgetOf(form, base).query?.measures).toEqual([
      { agg: "count_distinct", field: "metadata['tier']" },
    ]);
  });

  it("sends a number that does not parse as 0, which the rules refuse", () => {
    const base: Widget = {
      id: "w-1",
      title: "",
      kind: "chart",
      layout: { x: 0, y: 0, w: 6, h: 7 },
    };
    const form = { ...blankForm(), breakdown: true, breakdownField: "model", limit: "x" };
    expect(widgetOf(form, base).query?.breakdown).toEqual({ field: "model", limit: 0 });
  });

  it("keeps the layout and id of the base widget", () => {
    const base = widgetNamed("Error rate");
    expect(widgetOf(formOf(base), base).layout).toEqual(base.layout);
    expect(widgetOf(formOf(base), base).id).toBe(base.id);
  });

  it("includes heatmap in CHART_TYPES and round-trips distribution heatmap", () => {
    expect(CHART_TYPES).toContain("heatmap");
    const heatmapWidget: Widget = {
      id: "w-heat",
      title: "Latency distribution",
      kind: "chart",
      layout: { x: 0, y: 0, w: 30, h: 8 },
      chart: { type: "heatmap" },
      query: {
        source: "traces",
        measures: [{ agg: "count" }],
        bins: { field: "duration_ns", count: 16, scale: "linear" },
      },
    };
    const form = formOf(heatmapWidget);
    expect(form.heatmapMode).toBe("bins");
    expect(form.binsField).toBe("duration_ns");
    expect(form.binsCount).toBe("16");
    expect(form.binsScale).toBe("linear");
    expect(widgetOf(form, heatmapWidget)).toEqual(heatmapWidget);
  });

  it("sends invalid binsCount text as 0 and omits breakdown in bins mode", () => {
    const base: Widget = {
      id: "w-heat-bad",
      title: "",
      kind: "chart",
      layout: { x: 0, y: 0, w: 30, h: 8 },
    };
    const form = {
      ...blankForm(),
      type: "heatmap" as const,
      heatmapMode: "bins" as const,
      breakdown: true,
      breakdownField: "name",
      binsField: "duration_ns",
      binsCount: "abc",
      binsScale: "log" as const,
    };
    const widget = widgetOf(form, base);
    expect(widget.query?.breakdown).toBeUndefined();
    expect(widget.query?.bins).toEqual({ field: "duration_ns", count: 0, scale: "log" });
  });

  it("round-trips matrix heatmap and drops bins when switching away from heatmap", () => {
    const matrixWidget: Widget = {
      id: "w-matrix",
      title: "Model latency",
      kind: "chart",
      layout: { x: 0, y: 0, w: 30, h: 8 },
      chart: { type: "heatmap" },
      query: {
        source: "spans",
        measures: [{ agg: "p95", field: "duration_ns" }],
        breakdown: { field: "model", limit: 6 },
      },
    };
    const form = formOf(matrixWidget);
    expect(form.heatmapMode).toBe("breakdown");
    expect(widgetOf(form, matrixWidget)).toEqual(matrixWidget);

    const switched = widgetOf({ ...form, heatmapMode: "bins", type: "line" }, matrixWidget);
    expect(switched.chart).toEqual({ type: "line" });
    expect(switched.query?.bins).toBeUndefined();
  });
});

describe("withSource", () => {
  it("drops a breakdown field the new source does not have", () => {
    const form = { ...blankForm(), breakdown: true, breakdownField: "model" };
    expect(withSource(form, "scores").breakdownField).toBe("");
    expect(withSource(form, "spans").breakdownField).toBe("model");
  });

  it("moves a measure field the new source lacks to its first field", () => {
    const form = {
      ...blankForm(),
      measures: [
        { rowId: "r", agg: "p95" as const, field: "cost_total", mapKey: "", where: "", label: "" },
      ],
    };
    expect(withSource(form, "scores").measures[0]?.field).toBe("value_num");
    expect(withSource(form, "traces").measures[0]?.field).toBe("cost_total");
  });

  it("clears the filter and each measure's condition, which were written over the old source", () => {
    const form = {
      ...blankForm(),
      filter: "status = 'error'",
      measures: [
        {
          rowId: "r",
          agg: "rate" as const,
          field: "",
          mapKey: "",
          where: "error_count > 0",
          label: "",
        },
      ],
    };
    const next = withSource(form, "spans");
    expect(next.filter).toBe("");
    expect(next.measures[0]?.where).toBe("");
  });

  it("clears a map key whose column the new source does not have", () => {
    const form = {
      ...blankForm(),
      measures: [
        {
          rowId: "r",
          agg: "count_distinct" as const,
          field: "trace_id",
          mapKey: "attributes['tier']",
          where: "",
          label: "",
        },
      ],
      breakdownMapKey: "attributes['tier']",
    };
    const toSpans = withSource(form, "spans");
    expect(toSpans.measures[0]?.mapKey).toBe("attributes['tier']");
    expect(toSpans.breakdownMapKey).toBe("attributes['tier']");
    const toTraces = withSource(form, "traces");
    expect(toTraces.measures[0]?.mapKey).toBe("");
    expect(toTraces.breakdownMapKey).toBe("");
  });

  it("resets binsField when the new source lacks it and preserves shared numeric fields", () => {
    const form = { ...blankForm(), type: "heatmap" as const, binsField: "duration_ns" };
    const toScores = withSource(form, "scores");
    expect(toScores.binsField).toBe("value_num");
    expect(withSource(toScores, "traces").binsField).toBe("duration_ns");
    expect(withSource(toScores, "spans").binsField).toBe("duration_ns");

    const costForm = { ...blankForm(), type: "heatmap" as const, binsField: "cost_total" };
    expect(withSource(costForm, "spans").binsField).toBe("cost_total");
  });
});
