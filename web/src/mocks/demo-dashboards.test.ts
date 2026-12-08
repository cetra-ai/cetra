import { expect, it } from "vitest";
import type { Schema } from "@/api/types";
import { COLUMNS } from "@/lib/dashboards/draft";
import type { Dashboard, Widget } from "@/lib/dashboards/types";
import { validateDashboard } from "@/lib/dashboards/validate";
import { createBaseBrowserHandlers } from "@/mocks/browser-handlers";
import { dashboardHandlers, seedDashboards } from "@/mocks/dashboards";
import { demoOverview, demoOverviews, demoTemplateDashboards } from "@/mocks/demo-dashboards";
import { createDataset, type Profile, SUPPORT_PROFILE } from "@/mocks/generated/dataset";
import { largeHandlers } from "@/mocks/generated/handlers";
import { CODING_PROFILE, EXTRACTION_PROFILE, VOICE_PROFILE } from "@/mocks/generated/profiles";
import { server } from "@/mocks/node";
import { type StoryId, storyProject } from "@/mocks/projects";

const NOW = Date.parse("2026-11-19T12:00:00.000Z");
const DAY_MS = 86_400_000;
const STORIES: readonly StoryId[] = ["support", "coding", "voice", "extraction"];
const PROFILES: Record<StoryId, Profile> = {
  support: SUPPORT_PROFILE,
  coding: CODING_PROFILE,
  voice: VOICE_PROFILE,
  extraction: EXTRACTION_PROFILE,
};

function baseOf(story: StoryId): string {
  return `${location.origin}/api/v1/projects/${encodeURIComponent(storyProject(story).ref)}`;
}

/** The query shape a widget's chart reads. */
function shapeOf(widget: Widget): Schema<"WidgetQueryRequest">["shape"] {
  const type = widget.chart?.type;
  if (type === "sankey") {
    return "sankey";
  }
  if (type === "heatmap" && widget.query?.bins !== undefined) {
    return "heatmap";
  }
  return type === "number" ||
    type === "donut" ||
    type === "treemap" ||
    type === "bubble" ||
    type === "radar" ||
    type === "table" ||
    type === "bar_h"
    ? "total"
    : "series";
}

/** Whether any cell of a grid is covered by two widgets. */
function overlaps(widgets: readonly Widget[]): boolean {
  const seen = new Set<string>();
  for (const widget of widgets) {
    for (let x = widget.layout.x; x < widget.layout.x + widget.layout.w; x++) {
      for (let y = widget.layout.y; y < widget.layout.y + widget.layout.h; y++) {
        const key = `${x},${y}`;
        if (seen.has(key)) {
          return true;
        }
        seen.add(key);
      }
    }
  }
  return false;
}

it("every Demo dashboard passes the dashboard validator and fills the grid without overlap", () => {
  const dashboards: Dashboard[] = [...Object.values(demoOverviews()), ...demoTemplateDashboards()];
  for (const dashboard of dashboards) {
    expect(
      validateDashboard({
        name: dashboard.name,
        description: dashboard.description,
        definition: dashboard.definition,
      }),
    ).toEqual([]);
    for (const widget of dashboard.definition.widgets) {
      expect(widget.layout.x + widget.layout.w).toBeLessThanOrEqual(COLUMNS);
    }
    expect(overlaps(dashboard.definition.widgets)).toBe(false);
  }
  expect(demoTemplateDashboards().map((dashboard) => dashboard.name)).toEqual([
    "Cost",
    "Latency",
    "Quality",
  ]);
});

it("each story's Overview draws the richer chart types, with its own flow and spend map", () => {
  for (const story of STORIES) {
    const types = new Set(demoOverview(story).definition.widgets.map((w) => w.chart?.type));
    for (const type of ["band", "heatmap", "donut", "sankey", "treemap", "radar"]) {
      expect(types).toContain(type);
    }
    // Only the code agent's models differ in pace and price, so only it plots them as bubbles.
    expect(types.has("bubble")).toBe(story === "coding");
  }
  const flow = (story: StoryId) =>
    demoOverview(story).definition.widgets.find((widget) => widget.id === "demo-flow");
  expect(flow("coding")?.query?.stages?.map((stage) => stage.field)).toEqual([
    "metadata['coding_agent']",
    "metadata['repository']",
    "status",
  ]);
  expect(flow("support")?.query?.stages?.map((stage) => stage.field)).toEqual([
    "name",
    "model",
    "status",
  ]);
  const map = (story: StoryId) =>
    demoOverview(story).definition.widgets.find((widget) => widget.id === "demo-spend-map");
  expect(map("coding")?.query?.breakdown?.field).toBe("metadata['repository']");
  expect(map("support")?.query?.breakdown?.field).toBe("metadata['feature']");
  expect(map("voice")?.query?.breakdown?.field).toBe("name");
});

it("the large mock answers every widget of every story's Overview with data", async () => {
  for (const story of STORIES) {
    server.use(
      ...largeHandlers(
        createDataset({ seed: 1, now: NOW, traces: 5000, profile: PROFILES[story] }),
      ),
    );
    for (const widget of demoOverview(story).definition.widgets) {
      const shape = shapeOf(widget);
      const response = await fetch(`${baseOf(story)}/dashboards/query`, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          from: new Date(NOW - DAY_MS).toISOString(),
          to: new Date(NOW).toISOString(),
          shape,
          query: widget.query,
          ...(shape === "series" || shape === "heatmap" ? { bucket: "1h" } : {}),
          ...(widget.chart?.type === "radar" ? { compare: true } : {}),
        }),
      });
      expect(response.status, `${story} ${widget.id}`).toBe(200);
      const body = (await response.json()) as {
        rows?: { values: unknown[] }[];
        series?: { points: { value?: unknown }[] }[];
        cells?: unknown[];
        links?: unknown[];
      };
      const answered =
        shape === "total"
          ? (body.rows?.length ?? 0) >= 1 && typeof body.rows?.[0]?.values[0] === "number"
          : shape === "sankey"
            ? (body.links?.length ?? 0) >= 1
            : shape === "heatmap"
              ? (body.cells?.length ?? 0) >= 1
              : (body.series ?? []).some((series) =>
                  series.points.some((point) => typeof point.value === "number"),
                );
      expect(answered, `${story} ${widget.id}`).toBe(true);
    }
  }
});

it("a story project keeps its own Overview; saving or resetting it leaves the others alone", async () => {
  server.use(...dashboardHandlers(seedDashboards(), undefined, { coding: demoOverview("coding") }));
  const coding = await fetch(`${baseOf("coding")}/dashboards/overview`);
  expect(coding.status).toBe(200);
  const stored = (await coding.json()) as Dashboard;
  expect(stored.definition.widgets.some((widget) => widget.id === "demo-flow")).toBe(true);
  // A project without one shows the preset.
  expect((await fetch(`${baseOf("voice")}/dashboards/overview`)).status).toBe(404);

  const saved = await fetch(`${baseOf("coding")}/dashboards/overview`, {
    method: "PUT",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ version: stored.version, definition: { widgets: [] } }),
  });
  expect(saved.status).toBe(200);
  expect(((await saved.json()) as Dashboard).version).toBe(stored.version + 1);
  expect((await fetch(`${baseOf("voice")}/dashboards/overview`)).status).toBe(404);

  expect(
    (await fetch(`${baseOf("coding")}/dashboards/overview`, { method: "DELETE" })).status,
  ).toBe(204);
  expect((await fetch(`${baseOf("coding")}/dashboards/overview`)).status).toBe(404);
});

it("only the Demo mock layer serves the Demo dashboards", async () => {
  server.use(...createBaseBrowserHandlers());
  expect((await fetch(`${baseOf("coding")}/dashboards/overview`)).status).toBe(404);
  const plain = (await (await fetch(`${baseOf("coding")}/dashboards`)).json()) as {
    data: { name: string }[];
  };
  expect(plain.data.map((item) => item.name)).not.toContain("Latency");

  server.use(...createBaseBrowserHandlers({ demo: true }));
  for (const story of STORIES) {
    const overview = await fetch(`${baseOf(story)}/dashboards/overview`);
    expect(overview.status).toBe(200);
    expect(((await overview.json()) as Dashboard).id).toBe(demoOverview(story).id);
    const list = (await (await fetch(`${baseOf(story)}/dashboards`)).json()) as {
      data: { name: string }[];
    };
    expect(list.data.map((item) => item.name)).toEqual(
      expect.arrayContaining(["Cost", "Latency", "Quality"]),
    );
  }
});

it("the code agent's models differ in pace and prompt caching", () => {
  const dataset = createDataset({ seed: 1, now: NOW, traces: 5000, profile: CODING_PROFILE });
  const byModel = new Map<string, { duration: number; cost: number; count: number }>();
  let cacheRead = 0;
  for (const trace of dataset.traces) {
    const model = trace.models[0];
    if (model === undefined) {
      continue;
    }
    const entry = byModel.get(model) ?? { duration: 0, cost: 0, count: 0 };
    entry.duration += trace.duration_ns;
    entry.cost += trace.cost_total ?? 0;
    entry.count += 1;
    byModel.set(model, entry);
    cacheRead += trace.cache_read_tokens ?? 0;
  }
  const average = (model: string, field: "duration" | "cost") => {
    const entry = byModel.get(model);
    if (entry === undefined) {
      throw new Error(`no ${model} traces`);
    }
    return entry[field] / entry.count;
  };
  expect(average("claude-haiku-4-5", "duration")).toBeLessThan(
    average("claude-sonnet-4-5", "duration") * 0.6,
  );
  expect(average("glm-5.3", "duration")).toBeGreaterThan(average("claude-sonnet-4-5", "duration"));
  expect(cacheRead).toBeGreaterThan(0);
});
