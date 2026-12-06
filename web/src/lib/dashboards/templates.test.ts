import { expect, it } from "vitest";
import { COLUMNS } from "./draft";
import { TEMPLATES } from "./templates";
import type { ChartType, Widget } from "./types";
import { validateDefinition } from "./validate";

function overlaps(a: Widget, b: Widget): boolean {
  const left = a.layout;
  const right = b.layout;
  return (
    left.x < right.x + right.w &&
    right.x < left.x + left.w &&
    left.y < right.y + right.h &&
    right.y < left.y + left.h
  );
}

it("every template passes the dashboard's own validation", () => {
  for (const template of TEMPLATES) {
    expect(validateDefinition(template.definition)).toEqual([]);
  }
});

it("templates' widgets have unique ids and do not overlap", () => {
  for (const template of TEMPLATES) {
    const widgets = template.definition.widgets;
    const ids = widgets.map((widget) => widget.id);
    expect(new Set(ids).size, template.id).toBe(ids.length);
    for (let i = 0; i < widgets.length; i += 1) {
      for (let j = i + 1; j < widgets.length; j += 1) {
        const a = widgets[i];
        const b = widgets[j];
        if (a && b) {
          expect(overlaps(a, b), `${template.id}: ${a.id} and ${b.id}`).toBe(false);
        }
      }
    }
  }
});

it("the ids and names are Cost, Latency, Quality and Coding agents, in that order", () => {
  expect(TEMPLATES.map((template) => template.id)).toEqual([
    "cost",
    "latency",
    "quality",
    "coding_agents",
  ]);
  expect(TEMPLATES.map((template) => template.name)).toEqual([
    "Cost",
    "Latency",
    "Quality",
    "Coding agents",
  ]);
});

it("the coding agents template filters every widget on coding_agent", () => {
  const template = TEMPLATES.find((item) => item.id === "coding_agents");
  expect(template).toBeDefined();
  for (const widget of template?.definition.widgets ?? []) {
    expect(widget.query?.filter, widget.id).toContain("metadata['coding_agent'] IS NOT NULL");
  }
});

it("each number row fills the width", () => {
  for (const template of TEMPLATES) {
    const tiles = template.definition.widgets.filter((widget) => widget.chart?.type === "number");
    expect(
      tiles.reduce((sum, widget) => sum + widget.layout.w, 0),
      template.id,
    ).toBe(COLUMNS);
  }
});

it("Cost, Latency, and Quality showcase all seven new chart types", () => {
  const byId = new Map(TEMPLATES.map((template) => [template.id, template]));
  const showcaseWidgets = [
    ...(byId.get("cost")?.definition.widgets ?? []),
    ...(byId.get("latency")?.definition.widgets ?? []),
    ...(byId.get("quality")?.definition.widgets ?? []),
  ];

  const chartTypes = new Set(showcaseWidgets.map((widget) => widget.chart?.type));
  const expectedTypes: ChartType[] = [
    "band",
    "radar",
    "treemap",
    "donut",
    "bubble",
    "heatmap",
    "sankey",
  ];
  for (const expected of expectedTypes) {
    expect(chartTypes.has(expected), expected).toBe(true);
  }

  const heatmaps = showcaseWidgets.filter((widget) => widget.chart?.type === "heatmap");
  expect(heatmaps.some((widget) => widget.query?.bins !== undefined)).toBe(true);
  expect(heatmaps.some((widget) => widget.query?.breakdown !== undefined)).toBe(true);

  const radar = showcaseWidgets.find((widget) => widget.chart?.type === "radar");
  expect(radar?.chart?.compare).toBe(true);

  const sankey = showcaseWidgets.find((widget) => widget.chart?.type === "sankey");
  expect(sankey?.query?.stages?.length).toBe(3);
});
