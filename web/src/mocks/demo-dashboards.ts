import { OVERVIEW } from "@/lib/dashboards/overview";
import { CHART_HEIGHT, chartAt, ERROR, FULL, HALF, LLM, query } from "@/lib/dashboards/preset";
import { TEMPLATES } from "@/lib/dashboards/templates";
import type { Dashboard, Widget } from "@/lib/dashboards/types";
import type { StoryId } from "./projects";

/**
 * The Demo org's dashboards (D-C-35): an Overview of each story project that draws the preset's
 * number tiles over the richer chart types (band, heatmap, donut, sankey, treemap, radar, and the
 * code agent's bubbles), so the first page a visitor opens shows what the dashboards can draw, and
 * the Cost, Latency and Quality templates as dashboards of every project. Only the Demo org and the homepage embeds serve
 * them (`createBaseBrowserHandlers`); the mock builds keep the preset, which the docs show.
 */

const AUTHOR = "01900000-0000-7000-8000-000000000100";
const CREATED_AT = "2026-11-10T09:00:00.000000000Z";

/** The ids of the stored Overviews, one per story. */
const OVERVIEW_IDS: Record<StoryId, string> = {
  support: "01900000-0000-7000-8000-000000570501",
  coding: "01900000-0000-7000-8000-000000570502",
  voice: "01900000-0000-7000-8000-000000570503",
  extraction: "01900000-0000-7000-8000-000000570504",
};

/** The coding agents' runs (spec 02 § Coding agents). */
const REPOSITORY = "metadata['repository'] IS NOT NULL";

/** Rows of the full-width flow. */
const FLOW_HEIGHT = 8;
const ROW_1 = 4;
const ROW_2 = ROW_1 + CHART_HEIGHT;
const ROW_3 = ROW_2 + CHART_HEIGHT;
const ROW_4 = ROW_3 + FLOW_HEIGHT;
const ROW_5 = ROW_4 + CHART_HEIGHT;
const ROW_6 = ROW_5 + CHART_HEIGHT;

/** The story's flow: where its spend goes, stage by stage. */
function flowOf(story: StoryId): Widget {
  if (story === "coding") {
    return chartAt(
      "demo-flow",
      "Spend flow (agent → repository → status)",
      0,
      ROW_3,
      { type: "sankey" },
      query("traces", [{ agg: "sum", field: "cost_total", label: "Cost" }], {
        filter: REPOSITORY,
        stages: [
          { field: "metadata['coding_agent']", limit: 5 },
          { field: "metadata['repository']", limit: 5 },
          { field: "status", limit: 4 },
        ],
      }),
      { w: FULL, h: FLOW_HEIGHT },
    );
  }
  return chartAt(
    "demo-flow",
    "Cost flow (step → model → status)",
    0,
    ROW_3,
    { type: "sankey" },
    query("spans", [{ agg: "sum", field: "cost_total", label: "Cost" }], {
      filter: LLM,
      stages: [
        { field: "name", limit: 6 },
        { field: "model", limit: 6 },
        { field: "status", limit: 4 },
      ],
    }),
    { w: FULL, h: FLOW_HEIGHT },
  );
}

/** The story's spend map: its cost split by what the story is about. */
function spendMapOf(story: StoryId): Widget {
  const [title, field] =
    story === "coding"
      ? ["Spend by repository", "metadata['repository']"]
      : story === "support"
        ? ["Spend by feature", "metadata['feature']"]
        : ["Spend by trace name", "name"];
  return chartAt(
    "demo-spend-map",
    title,
    0,
    ROW_4,
    { type: "treemap" },
    query(
      "traces",
      [
        { agg: "sum", field: "cost_total", label: "Cost" },
        { agg: "count", label: "Traces" },
      ],
      {
        ...(story === "coding" ? { filter: REPOSITORY } : {}),
        breakdown: { field, limit: 12, other: true },
      },
    ),
  );
}

/**
 * The models next to the spend map: the code agent's cost against latency, one bubble per model.
 * The other stories' models share one pace and price (their data stays as tuned), so their bubbles
 * would sit on one spot; they show the cost of each model over time instead.
 */
function modelsOf(story: StoryId): Widget {
  if (story === "coding") {
    return chartAt(
      "demo-models",
      "Cost vs latency by model",
      HALF,
      ROW_4,
      { type: "bubble" },
      query(
        "spans",
        [
          { agg: "avg", field: "duration_ns", label: "Avg latency" },
          { agg: "avg", field: "cost_total", label: "Avg cost" },
          { agg: "count", label: "Calls" },
        ],
        { filter: LLM, breakdown: { field: "model", limit: 12, other: false } },
      ),
    );
  }
  return chartAt(
    "demo-models",
    "Cost by model",
    HALF,
    ROW_4,
    { type: "area", stacked: true },
    query("spans", [{ agg: "sum", field: "cost_total", label: "Cost" }], {
      filter: LLM,
      breakdown: { field: "model", limit: 5, other: true },
    }),
  );
}

/**
 * The story's traffic per group against the previous period, as counts the radar scales to fit
 * (a rate's 0 to 100 % axis leaves a small polygon). The code agent's is its LLM calls by model;
 * the other stories', whose few models would give one or two spokes, their traces by name.
 */
function trafficRadarOf(story: StoryId): Widget {
  const coding = story === "coding";
  return chartAt(
    "demo-traffic",
    coding ? "LLM calls by model" : "Traces by name",
    0,
    ROW_5,
    { type: "radar", compare: true },
    coding
      ? query("spans", [{ agg: "count", label: "Calls" }], {
          filter: LLM,
          breakdown: { field: "model", limit: 6, other: false },
        })
      : query("traces", [{ agg: "count", label: "Traces" }], {
          breakdown: { field: "name", limit: 6, other: false },
        }),
  );
}

function definitionOf(story: StoryId): Widget[] {
  // The preset's five number tiles, unchanged.
  const tiles = structuredClone(OVERVIEW.widgets.slice(0, 5));
  return [
    ...tiles,
    chartAt(
      "demo-traces",
      "Traces & errors",
      0,
      ROW_1,
      { type: "bar", stacked: true },
      query("traces", [
        { agg: "count", where: "status <> 'error'", label: "OK" },
        { agg: "count", where: ERROR, label: "Errors" },
      ]),
    ),
    chartAt(
      "demo-latency",
      "Latency percentiles",
      HALF,
      ROW_1,
      { type: "band" },
      query("traces", [
        { agg: "p50", field: "duration_ns", label: "p50" },
        { agg: "p95", field: "duration_ns", label: "p95" },
        { agg: "p99", field: "duration_ns", label: "p99" },
      ]),
    ),
    chartAt(
      "demo-latency-distribution",
      "Latency distribution",
      0,
      ROW_2,
      { type: "heatmap" },
      query("traces", [{ agg: "count", label: "Traces" }], {
        bins: { field: "duration_ns", count: 12, scale: "log" },
      }),
    ),
    chartAt(
      "demo-model-share",
      "Spend share by model",
      HALF,
      ROW_2,
      { type: "donut" },
      query("spans", [{ agg: "sum", field: "cost_total", label: "Cost" }], {
        filter: LLM,
        breakdown: { field: "model", limit: 8, other: true },
      }),
    ),
    flowOf(story),
    spendMapOf(story),
    modelsOf(story),
    trafficRadarOf(story),
    chartAt(
      "demo-model-latency",
      "LLM latency by model",
      HALF,
      ROW_5,
      { type: "heatmap" },
      query("spans", [{ agg: "p95", field: "duration_ns", label: "p95" }], {
        filter: LLM,
        breakdown: { field: "model", limit: 8, other: false },
      }),
    ),
    chartAt(
      "demo-tokens",
      "Tokens by type",
      0,
      ROW_6,
      { type: "area", stacked: true },
      query(
        "spans",
        [
          { agg: "sum", field: "input_tokens", label: "Input" },
          { agg: "sum", field: "output_tokens", label: "Output" },
          { agg: "sum", field: "cache_read_tokens", label: "Cache read" },
          { agg: "sum", field: "cache_write_tokens", label: "Cache write" },
        ],
        { filter: "span_kind IN ('llm', 'embedding')" },
      ),
    ),
    chartAt(
      "demo-scores",
      "Scores",
      HALF,
      ROW_6,
      { type: "line" },
      query("scores", [{ agg: "avg", field: "value_num" }], {
        filter: "value_num IS NOT NULL",
        breakdown: { field: "name", limit: 6, other: false },
      }),
    ),
  ];
}

/** The Demo org's stored Overview of a story project. Fresh objects on every call. */
export function demoOverview(story: StoryId): Dashboard {
  return {
    id: OVERVIEW_IDS[story],
    name: "Overview",
    definition: { widgets: definitionOf(story) },
    version: 1,
    created_by: AUTHOR,
    updated_by: AUTHOR,
    created_at: CREATED_AT,
    updated_at: CREATED_AT,
  };
}

/** The templates the Demo org shows as dashboards, with their ids. */
const TEMPLATE_IDS = {
  cost: "01900000-0000-7000-8000-000000570511",
  latency: "01900000-0000-7000-8000-000000570512",
  quality: "01900000-0000-7000-8000-000000570513",
} as const;

/**
 * The Cost, Latency and Quality templates as dashboards, shown in every project of the Demo org.
 * Fresh objects on every call.
 */
export function demoTemplateDashboards(): Dashboard[] {
  return TEMPLATES.flatMap((template) => {
    const id = TEMPLATE_IDS[template.id as keyof typeof TEMPLATE_IDS];
    if (id === undefined) {
      return [];
    }
    return [
      {
        id,
        name: template.name,
        description: template.description,
        definition: structuredClone(template.definition),
        version: 1,
        created_by: AUTHOR,
        updated_by: AUTHOR,
        created_at: CREATED_AT,
        updated_at: CREATED_AT,
      },
    ];
  });
}

/** The stored Overview of every story project. */
export function demoOverviews(): Record<StoryId, Dashboard> {
  return {
    support: demoOverview("support"),
    coding: demoOverview("coding"),
    voice: demoOverview("voice"),
    extraction: demoOverview("extraction"),
  };
}
