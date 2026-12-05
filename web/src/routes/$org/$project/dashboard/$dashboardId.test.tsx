import { fireEvent, screen, waitFor, within } from "@testing-library/react";
import { HttpResponse, http } from "msw";
import { expect, it } from "vitest";
import type { Schema } from "@/api/types";
import { OVERVIEW } from "@/lib/dashboards/overview";
import type { Dashboard } from "@/lib/dashboards/types";
import { dashboardHandlers } from "@/mocks/dashboards";
import { server } from "@/mocks/node";
import { renderApp } from "@/test/render";
import { recordRequests } from "@/test/requests";
import dashboardDocument from "../../../../../../fixtures/api/static/dashboard.json";
import projectFixture from "../../../../../../fixtures/api/static/project.json";

const DASHBOARD_ID = dashboardDocument.id;
const CUSTOM = `/acme/support-bot/dashboard/${DASHBOARD_ID}`;
const OVERVIEW_URL = "/acme/support-bot/dashboard";
const UUID_PATH = /^\/acme\/support-bot\/dashboard\/[0-9a-f-]{36}$/;

/** The project as a member of the given role sees it. */
function asRole(role: string) {
  server.use(
    http.get("/api/v1/projects/:project", () => HttpResponse.json({ ...projectFixture, role })),
  );
}

it("loads the dashboard named in the URL", async () => {
  const { router } = await renderApp(CUSTOM);
  expect(await screen.findByRole("heading", { level: 2, name: "Traffic" })).toBeInTheDocument();
  expect(screen.getByRole("button", { name: "Switch dashboard" })).toHaveTextContent(
    "Support overview",
  );
  expect(router.state.location.pathname).toBe(CUSTOM);
});

it("shows a not-found state with a link to the Overview for an unknown id", async () => {
  await renderApp("/acme/support-bot/dashboard/01900000-0000-7000-8000-00000000dead");
  expect(await screen.findByRole("heading", { name: "Dashboard not found" })).toBeInTheDocument();
  expect(screen.getByRole("link", { name: "Go to the Overview" })).toHaveAttribute(
    "href",
    OVERVIEW_URL,
  );
});

it("keeps the range, filter, group and flags when switching dashboards", async () => {
  const { router, user } = await renderApp(
    `${CUSTOM}?range=1h&group=model&eval=1&filter=status%20%3D%20'error'`,
  );
  await user.click(await screen.findByRole("button", { name: "Switch dashboard" }));
  await user.click(screen.getByRole("menuitem", { name: "Overview" }));
  await waitFor(() => expect(router.state.location.pathname).toBe(OVERVIEW_URL));
  expect(router.state.location.search).toMatchObject({
    range: "1h",
    group: "model",
    eval: 1,
    filter: "status = 'error'",
  });
});

it("lists the Overview and the project's dashboards, and opens the chosen one", async () => {
  const { router, user } = await renderApp(OVERVIEW_URL);
  await user.click(await screen.findByRole("button", { name: "Switch dashboard" }));
  expect(screen.getByRole("menuitem", { name: "Overview" })).toBeInTheDocument();
  await user.click(screen.getByRole("menuitem", { name: "Support overview" }));
  await waitFor(() => expect(router.state.location.pathname).toBe(CUSTOM));
});

it("the dashboard switcher sits in the breadcrumb on the dashboard", async () => {
  await renderApp(CUSTOM);
  await screen.findByRole("heading", { level: 2, name: "Traffic" });
  const crumb = screen.getByRole("navigation", { name: "Breadcrumb" });
  expect(within(crumb).getByRole("button", { name: "Switch dashboard" })).toHaveTextContent(
    dashboardDocument.name,
  );
});

it("the breadcrumb has no dashboard switcher on Traces after visiting the dashboard", async () => {
  const { router } = await renderApp(CUSTOM);
  await screen.findByRole("heading", { level: 2, name: "Traffic" });
  router.history.push("/acme/support-bot/traces");
  await waitFor(() => expect(router.state.location.pathname).toBe("/acme/support-bot/traces"));
  const crumb = await screen.findByRole("navigation", { name: "Breadcrumb" });
  expect(within(crumb).getByRole("heading", { level: 1, name: "Traces" })).toBeInTheDocument();
  await waitFor(() =>
    expect(
      within(crumb).queryByRole("button", { name: "Switch dashboard" }),
    ).not.toBeInTheDocument(),
  );
});

it("creates a new dashboard from the switcher and opens it", async () => {
  const { router, user } = await renderApp(OVERVIEW_URL);
  await user.click(await screen.findByRole("button", { name: "Switch dashboard" }));
  await user.click(screen.getByRole("menuitem", { name: "New dashboard" }));
  await user.type(screen.getByLabelText("Name"), "Ops board");
  await user.click(screen.getByRole("button", { name: "Create dashboard" }));
  await waitFor(() => expect(router.state.location.pathname).toMatch(UUID_PATH));
  expect(await screen.findByRole("button", { name: "Switch dashboard" })).toHaveTextContent(
    "Ops board",
  );
});

it("gives a member on a custom dashboard Edit and the menu", async () => {
  const { user } = await renderApp(CUSTOM);
  await screen.findByRole("heading", { level: 2, name: "Traffic" });
  expect(screen.getByRole("button", { name: "Edit" })).toBeInTheDocument();
  await user.click(screen.getByRole("button", { name: "Dashboard actions" }));
  expect(screen.getByRole("menuitem", { name: "Rename" })).toBeInTheDocument();
  expect(screen.getByRole("menuitem", { name: "Duplicate" })).toBeInTheDocument();
  expect(screen.getByRole("menuitem", { name: "Delete" })).toBeInTheDocument();
});

it("gives a member on the Overview Edit and Duplicate, but no rename, delete or reset", async () => {
  const { user } = await renderApp(OVERVIEW_URL);
  await screen.findByRole("region", { name: "Traces & errors" });
  expect(screen.getByRole("button", { name: "Edit" })).toBeInTheDocument();
  await user.click(screen.getByRole("button", { name: "Dashboard actions" }));
  expect(screen.getByRole("menuitem", { name: "Duplicate" })).toBeInTheDocument();
  expect(screen.queryByRole("menuitem", { name: "Rename" })).not.toBeInTheDocument();
  expect(screen.queryByRole("menuitem", { name: "Delete" })).not.toBeInTheDocument();
  expect(screen.queryByRole("menuitem", { name: "Reset to default" })).not.toBeInTheDocument();
});

it("gives a viewer the switcher only", async () => {
  asRole("viewer");
  const { user } = await renderApp(CUSTOM);
  await screen.findByRole("heading", { level: 2, name: "Traffic" });
  expect(screen.queryByRole("button", { name: "Edit" })).not.toBeInTheDocument();
  expect(screen.queryByRole("button", { name: "Dashboard actions" })).not.toBeInTheDocument();
  await user.click(screen.getByRole("button", { name: "Switch dashboard" }));
  expect(screen.getByRole("menuitem", { name: "Support overview" })).toBeInTheDocument();
  expect(screen.queryByRole("menuitem", { name: "New dashboard" })).not.toBeInTheDocument();
});

it("duplicates the Overview into a dashboard with its widgets", async () => {
  const requests = recordRequests();
  try {
    const { router, user } = await renderApp(OVERVIEW_URL);
    await screen.findByRole("region", { name: "Traces & errors" });
    await user.click(screen.getByRole("button", { name: "Dashboard actions" }));
    await user.click(screen.getByRole("menuitem", { name: "Duplicate" }));
    await user.click(screen.getByRole("button", { name: "Duplicate" }));
    await waitFor(() => expect(router.state.location.pathname).toMatch(UUID_PATH));
    const post = requests.calls.find(
      (call) => call.method === "POST" && call.path.endsWith("/dashboards"),
    );
    await waitFor(() => expect(post?.body).toBeDefined());
    expect(post?.body).toMatchObject({
      name: "Copy of Overview",
      definition: { widgets: OVERVIEW.widgets },
    });
    expect(await screen.findByRole("region", { name: "Traces & errors" })).toBeInTheDocument();
  } finally {
    requests.stop();
  }
});

it("deletes a custom dashboard and opens the Overview", async () => {
  const { router, user } = await renderApp(CUSTOM);
  await screen.findByRole("heading", { level: 2, name: "Traffic" });
  await user.click(screen.getByRole("button", { name: "Dashboard actions" }));
  await user.click(screen.getByRole("menuitem", { name: "Delete" }));
  const dialog = await screen.findByRole("dialog");
  await user.click(within(dialog).getByRole("button", { name: "Delete dashboard" }));
  await waitFor(() => expect(router.state.location.pathname).toBe(OVERVIEW_URL));
});

it("drills down from donut/treemap groups and span buckets while preserving range, filters, and eval/exp flags", async () => {
  const custom: Dashboard = {
    ...(dashboardDocument as unknown as Dashboard),
    definition: {
      widgets: [
        {
          id: "traces-donut",
          title: "Traces by flag",
          kind: "chart",
          chart: { type: "donut" },
          query: {
            source: "traces",
            filter: "status = 'error'",
            measures: [{ agg: "count" }],
            breakdown: { field: "metadata['FeatureFlag']" },
          },
          layout: { x: 0, y: 0, w: 30, h: 7 },
        },
        {
          id: "spans-treemap",
          title: "Spans cost by model",
          kind: "chart",
          chart: { type: "treemap" },
          query: {
            source: "spans",
            filter: "span_kind = 'llm'",
            measures: [{ agg: "sum", field: "cost_total" }],
            breakdown: { field: "model" },
          },
          layout: { x: 30, y: 0, w: 30, h: 7 },
        },
        {
          id: "spans-band",
          title: "LLM latency band",
          kind: "chart",
          chart: { type: "band" },
          query: {
            source: "spans",
            filter: "span_kind = 'llm'",
            measures: [
              { agg: "p50", field: "duration_ns" },
              { agg: "p95", field: "duration_ns" },
            ],
          },
          layout: { x: 0, y: 7, w: 60, h: 7 },
        },
      ],
    },
  };
  server.use(
    ...dashboardHandlers([custom]),
    http.post("/api/v1/projects/:project/dashboards/query", async ({ request }) => {
      const body = (await request.json()) as Schema<"WidgetQueryRequest">;
      if (body.shape === "series") {
        return HttpResponse.json({
          shape: "series",
          bucket_ns: 600_000_000_000,
          series: [
            {
              measure: 0,
              other: false,
              points: [{ time: "2026-01-01T10:00:00.000000000Z", value: 120_000_000, rows: 2 }],
            },
            {
              measure: 1,
              other: false,
              points: [{ time: "2026-01-01T10:00:00.000000000Z", value: 300_000_000, rows: 2 }],
            },
          ],
        });
      }
      if (body.query.source === "traces") {
        return HttpResponse.json({
          shape: "total",
          rows: [{ group: "beta", other: false, values: [12] }],
        });
      }
      return HttpResponse.json({
        shape: "total",
        rows: [{ group: "gpt-4o", other: false, values: [4.5] }],
      });
    }),
  );

  const url = `${CUSTOM}?range=7d&filter=environment%20%3D%20'prod'&eval=1&exp=1`;
  const tracesRun = await renderApp(url);
  const donutCard = await screen.findByRole("region", { name: "Traces by flag" });
  fireEvent.click(await within(donutCard).findByRole("button", { name: /beta/ }));
  await waitFor(() =>
    expect(tracesRun.router.state.location.pathname).toBe("/acme/support-bot/traces"),
  );
  expect(tracesRun.router.state.location.search).toEqual({
    range: "7d",
    filter: "environment = 'prod' AND status = 'error' AND metadata['FeatureFlag'] = 'beta'",
    eval: 1,
    exp: 1,
  });
  tracesRun.unmount();

  const spansRun = await renderApp(url);
  const treemapCard = await screen.findByRole("region", { name: "Spans cost by model" });
  fireEvent.click(await within(treemapCard).findByRole("button", { name: /^gpt-4o:/ }));
  await waitFor(() =>
    expect(spansRun.router.state.location.pathname).toBe("/acme/support-bot/spans"),
  );
  expect(spansRun.router.state.location.search).toEqual({
    range: "7d",
    filter: "span_kind = 'llm' AND model = 'gpt-4o'",
    eval: 1,
    exp: 1,
  });
  spansRun.unmount();

  const bandRun = await renderApp(url);
  const bandCard = await screen.findByRole("region", { name: "LLM latency band" });
  const bandChart = await within(bandCard).findByRole("group", { name: /^LLM latency band\./ });
  bandChart.focus();
  fireEvent.keyDown(bandChart, { key: "ArrowRight" });
  fireEvent.keyDown(bandChart, { key: "Enter" });
  await waitFor(() =>
    expect(bandRun.router.state.location.pathname).toBe("/acme/support-bot/spans"),
  );
  expect(bandRun.router.state.location.search).toEqual({
    from: "2026-01-01T10:00:00.000Z",
    to: "2026-01-01T10:10:00.000Z",
    filter: "span_kind = 'llm'",
    eval: 1,
    exp: 1,
  });
});

it("drills down from distribution and matrix heatmap cells while preserving filters and eval/exp flags", async () => {
  const custom: Dashboard = {
    ...(dashboardDocument as unknown as Dashboard),
    definition: {
      widgets: [
        {
          id: "traces-heatmap-dist",
          title: "Trace duration distribution",
          kind: "chart",
          chart: { type: "heatmap" },
          query: {
            source: "traces",
            filter: "status = 'error'",
            measures: [{ agg: "count" }],
            bins: { field: "duration_ns", count: 8, scale: "log" },
          },
          layout: { x: 0, y: 0, w: 30, h: 7 },
        },
        {
          id: "spans-heatmap-matrix",
          title: "Span latency matrix",
          kind: "chart",
          chart: { type: "heatmap" },
          query: {
            source: "spans",
            filter: "span_kind = 'llm'",
            measures: [{ agg: "p95", field: "duration_ns" }],
            breakdown: { field: "model", limit: 5 },
          },
          layout: { x: 30, y: 0, w: 30, h: 7 },
        },
      ],
    },
  };
  server.use(
    ...dashboardHandlers([custom]),
    http.post("/api/v1/projects/:project/dashboards/query", async ({ request }) => {
      const body = (await request.json()) as Schema<"WidgetQueryRequest">;
      if (body.shape === "heatmap") {
        return HttpResponse.json({
          shape: "heatmap",
          bucket_ns: 600_000_000_000,
          y_field: "duration_ns",
          y_edges: [10_000_000, 100_000_000, 500_000_000],
          overflow: true,
          cells: [
            { time: "2026-01-01T10:00:00.000000000Z", bin: 0, count: 4 },
            { time: "2026-01-01T10:10:00.000000000Z", bin: 1, count: 2 },
          ],
        });
      }
      return HttpResponse.json({
        shape: "series",
        bucket_ns: 600_000_000_000,
        series: [
          {
            measure: 0,
            group: "gpt-4o",
            other: false,
            points: [{ time: "2026-01-01T10:00:00.000000000Z", value: 120_000_000, rows: 3 }],
          },
        ],
      });
    }),
  );

  const url = `${CUSTOM}?range=7d&filter=environment%20%3D%20'prod'&eval=1&exp=1`;
  const distRun = await renderApp(url);
  const distCard = await screen.findByRole("region", { name: "Trace duration distribution" });
  const distSvg = await within(distCard).findByRole("img", {
    name: "Trace duration distribution",
  });
  const distCell = distSvg.querySelector('rect[data-row="1"][data-col="0"]');
  expect(distCell).not.toBeNull();
  if (distCell) fireEvent.click(distCell);
  await waitFor(() =>
    expect(distRun.router.state.location.pathname).toBe("/acme/support-bot/traces"),
  );
  expect(distRun.router.state.location.search).toEqual({
    from: "2026-01-01T10:00:00.000Z",
    to: "2026-01-01T10:10:00.000Z",
    filter:
      "environment = 'prod' AND status = 'error' AND duration_ns >= 10000000 AND duration_ns < 100000000",
    eval: 1,
    exp: 1,
  });
  distRun.unmount();

  const matrixRun = await renderApp(url);
  const matrixCard = await screen.findByRole("region", { name: "Span latency matrix" });
  const matrixSvg = await within(matrixCard).findByRole("img", { name: "Span latency matrix" });
  const matrixCell = matrixSvg.querySelector('rect[data-row="0"][data-col="0"]');
  expect(matrixCell).not.toBeNull();
  if (matrixCell) fireEvent.click(matrixCell);
  await waitFor(() =>
    expect(matrixRun.router.state.location.pathname).toBe("/acme/support-bot/spans"),
  );
  expect(matrixRun.router.state.location.search).toEqual({
    from: "2026-01-01T10:00:00.000Z",
    to: "2026-01-01T10:10:00.000Z",
    filter: "span_kind = 'llm' AND model = 'gpt-4o'",
    eval: 1,
    exp: 1,
  });
});

it("drills down from sankey links on spans and sankey nodes on traces while preserving range and flags", async () => {
  const custom: Dashboard = {
    ...(dashboardDocument as unknown as Dashboard),
    definition: {
      widgets: [
        {
          id: "spans-sankey",
          title: "Span feature flow",
          kind: "chart",
          chart: { type: "sankey" },
          query: {
            source: "spans",
            filter: "span_kind = 'llm'",
            measures: [{ agg: "count" }],
            stages: [
              { field: "metadata['Feature']", limit: 6 },
              { field: "model", limit: 6 },
            ],
          },
          layout: { x: 0, y: 0, w: 30, h: 7 },
        },
        {
          id: "traces-sankey",
          title: "Trace flow",
          kind: "chart",
          chart: { type: "sankey" },
          query: {
            source: "traces",
            measures: [{ agg: "count" }],
            stages: [
              { field: "name", limit: 6 },
              { field: "status", limit: 6 },
            ],
          },
          layout: { x: 30, y: 0, w: 30, h: 7 },
        },
      ],
    },
  };

  server.use(
    ...dashboardHandlers([custom]),
    http.post("/api/v1/projects/:project/dashboards/query", async ({ request }) => {
      const body = (await request.json()) as Schema<"WidgetQueryRequest">;
      if (body.shape === "sankey" && body.query.source === "spans") {
        return HttpResponse.json({
          shape: "sankey",
          stages: [
            {
              field: "metadata['Feature']",
              nodes: [{ label: "assistant", other: false, total: 45 }],
            },
            {
              field: "model",
              nodes: [{ label: "gpt-4o", other: false, total: 45 }],
            },
          ],
          links: [{ stage: 0, source: 0, target: 0, value: 45 }],
        });
      }
      if (body.shape === "sankey" && body.query.source === "traces") {
        return HttpResponse.json({
          shape: "sankey",
          stages: [
            {
              field: "name",
              nodes: [{ label: "chat", other: false, total: 80 }],
            },
            {
              field: "status",
              nodes: [{ label: "ok", other: false, total: 80 }],
            },
          ],
          links: [{ stage: 0, source: 0, target: 0, value: 80 }],
        });
      }
      return HttpResponse.json({ shape: "total", rows: [] });
    }),
  );

  const url = `${CUSTOM}?range=7d&filter=environment%20%3D%20'prod'&eval=1&exp=1`;
  const spansRun = await renderApp(url);
  const spansCard = await screen.findByRole("region", { name: "Span feature flow" });
  fireEvent.click(await within(spansCard).findByRole("button", { name: "assistant → gpt-4o: 45" }));
  await waitFor(() =>
    expect(spansRun.router.state.location.pathname).toBe("/acme/support-bot/spans"),
  );
  expect(spansRun.router.state.location.search).toEqual({
    range: "7d",
    filter: "span_kind = 'llm' AND metadata['Feature'] = 'assistant' AND model = 'gpt-4o'",
    eval: 1,
    exp: 1,
  });
  spansRun.unmount();

  const tracesRun = await renderApp(url);
  const tracesCard = await screen.findByRole("region", { name: "Trace flow" });
  fireEvent.click(await within(tracesCard).findByRole("button", { name: /^name: chat,/ }));
  await waitFor(() =>
    expect(tracesRun.router.state.location.pathname).toBe("/acme/support-bot/traces"),
  );
  expect(tracesRun.router.state.location.search).toEqual({
    range: "7d",
    filter: "environment = 'prod' AND name = 'chat'",
    eval: 1,
    exp: 1,
  });
});
