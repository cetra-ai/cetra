import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { HttpResponse, http } from "msw";
import { describe, expect, it, vi } from "vitest";
import type { Schema } from "@/api/types";
import { TooltipProvider } from "@/components/ui/tooltip";
import type { Widget as WidgetModel, WidgetQuery } from "@/lib/dashboards/types";
import { server } from "@/mocks/node";
import { Widget, type WidgetContext } from "./widget";

type Body = Schema<"WidgetQueryRequest">;
type Answer = Schema<"WidgetQueryResponse">;

const QUERY_PATH = "/api/v1/projects/:project/dashboards/query";
const H1 = "2026-01-01T10:00:00.000000000Z";
const H2 = "2026-01-01T10:10:00.000000000Z";

const CONTEXT: WidgetContext = {
  org: "acme",
  project: "support-bot",
  from: "2026-01-01T10:00:00.000Z",
  to: "2026-01-01T11:00:00.000Z",
  includeEval: false,
  includeExperiments: false,
};

/** Answers every widget query with `respond`, and records the request bodies. */
function answer(respond: (body: Body) => Answer | Record<string, unknown>, status = 200) {
  const bodies: Body[] = [];
  server.use(
    http.post(QUERY_PATH, async ({ request }) => {
      const body = (await request.json()) as Body;
      bodies.push(body);
      return HttpResponse.json(respond(body), { status });
    }),
  );
  return bodies;
}

function seriesAnswer(series: Extract<Answer, { shape: "series" }>["series"]): Answer {
  return { shape: "series", bucket_ns: 600_000_000_000, series };
}

function totalAnswer(rows: Extract<Answer, { shape: "total" }>["rows"]): Answer {
  return { shape: "total", rows };
}

function sankeyAnswer(
  stages: Extract<Answer, { shape: "sankey" }>["stages"],
  links: Extract<Answer, { shape: "sankey" }>["links"],
): Answer {
  return { shape: "sankey", stages, links };
}

function widget(
  chart: NonNullable<WidgetModel["chart"]>,
  query: WidgetQuery,
  title = "Test",
): WidgetModel {
  return { id: "w1", title, kind: "chart", chart, query, layout: { x: 0, y: 0, w: 6, h: 7 } };
}

function renderWidget(
  model: WidgetModel,
  props: Partial<Parameters<typeof Widget>[0]> = {},
  context: WidgetContext = CONTEXT,
) {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  return render(
    <QueryClientProvider client={client}>
      <TooltipProvider>
        <Widget widget={model} context={context} {...props} />
      </TooltipProvider>
    </QueryClientProvider>,
  );
}

/** An ISO time with nanoseconds, as the server writes a bucket's start. */
function isoAt(ms: number): string {
  return new Date(ms).toISOString().replace(".000Z", ".000000000Z");
}

/** A ResizeObserver that reports every observed element at `width` once it is observed. */
class FixedWidthObserver {
  constructor(
    private readonly callback: ResizeObserverCallback,
    private readonly width: number,
  ) {}
  observe(target: Element): void {
    this.callback(
      [
        {
          target,
          contentRect: { width: this.width, height: 200 },
        } as unknown as ResizeObserverEntry,
      ],
      this as unknown as ResizeObserver,
    );
  }
  unobserve(): void {}
  disconnect(): void {}
}

describe("time charts", () => {
  it("draws a line chart of the series answer, asking for the bucket of the range", async () => {
    const bodies = answer(() =>
      seriesAnswer([
        { measure: 0, other: false, points: [{ time: H1, value: 2, rows: 2 }] },
        { measure: 1, other: false, points: [{ time: H2, value: 3, rows: 3 }] },
      ]),
    );
    renderWidget(
      widget(
        { type: "line" },
        {
          source: "traces",
          measures: [
            { agg: "count", label: "Traces" },
            { agg: "p95", field: "duration_ns" },
          ],
        },
      ),
    );
    expect(
      await screen.findByRole("group", { name: /^Test\. Arrow keys move between time buckets/ }),
    ).toBeInTheDocument();
    expect(bodies[0]).toMatchObject({ shape: "series", bucket: "1m" });
    expect(bodies[0]?.query.source).toBe("traces");
  });

  it("fades a bar whose bucket has fewer rows than fade_below", async () => {
    answer(() =>
      seriesAnswer([
        {
          measure: 0,
          other: false,
          points: [
            { time: H1, value: 0.5, rows: 2 },
            { time: H2, value: 0.1, rows: 9 },
          ],
        },
      ]),
    );
    const { container } = renderWidget(
      widget(
        { type: "bar", fade_below: 5 },
        {
          source: "traces",
          measures: [{ agg: "rate", where: "status = 'error'" }],
        },
      ),
    );
    await screen.findByRole("group", { name: /^Test\./ });
    const opacities = [
      ...container.querySelectorAll(".recharts-bar-rectangle rect, .recharts-bar-rectangle path"),
    ].map((rect) => rect.getAttribute("fill-opacity"));
    expect(opacities).toContain("0.35");
    expect(opacities).toContain(null);
  });

  it("splits a line into one small chart per group, sorted by name, at most six, then says how many more", async () => {
    // Seven groups in no particular order: the first six by name are drawn, the seventh is the "+1 more".
    answer(() =>
      seriesAnswer(
        ["g7", "g3", "g1", "g6", "g2", "g5", "g4"].map((group) => ({
          measure: 0,
          group,
          other: false,
          points: [{ time: H1, value: 1, rows: 1 }],
        })),
      ),
    );
    renderWidget(
      widget(
        { type: "line", split: true },
        {
          source: "scores",
          measures: [{ agg: "avg", field: "value_num" }],
          breakdown: { field: "name", limit: 6, other: false },
        },
      ),
    );
    await waitFor(() => {
      expect(screen.getAllByRole("group", { name: /^Test · g\d\. / })).toHaveLength(6);
    });
    const names = screen
      .getAllByRole("group", { name: /^Test · g\d\. / })
      .map((chart) => chart.getAttribute("aria-label")?.split(".")[0]);
    expect(names).toEqual([
      "Test · g1",
      "Test · g2",
      "Test · g3",
      "Test · g4",
      "Test · g5",
      "Test · g6",
    ]);
    expect(screen.getByText("+1 more")).toBeInTheDocument();
  });

  it("lays four split charts in rows of up to three, each row an equal share of the card", async () => {
    answer(() =>
      seriesAnswer(
        ["g1", "g2", "g3", "g4"].map((group) => ({
          measure: 0,
          group,
          other: false,
          points: [{ time: H1, value: 1, rows: 1 }],
        })),
      ),
    );
    renderWidget(
      widget(
        { type: "line", split: true },
        {
          source: "scores",
          measures: [{ agg: "avg", field: "value_num" }],
          breakdown: { field: "name", limit: 6, other: false },
        },
      ),
    );
    const charts = await screen.findAllByRole("group", { name: /^Test · g\d\. / });
    expect(charts).toHaveLength(4);
    // Each chart sits in its own cell of the grid; the cells are the grid's children.
    const grid = charts[0]?.parentElement?.parentElement;
    // jsdom writes the zero minimum as "0px"; a browser keeps "0".
    expect(grid?.style.gridTemplateColumns).toMatch(/^repeat\(3, minmax\(0(px)?, 1fr\)\)$/);
    expect(grid?.style.gridTemplateRows).toMatch(/^repeat\(2, minmax\(0(px)?, 1fr\)\)$/);
  });

  it("labels the X axis with at most one label per 90 px of the plot's measured width", async () => {
    vi.stubGlobal(
      "ResizeObserver",
      class extends FixedWidthObserver {
        constructor(callback: ResizeObserverCallback) {
          super(callback, 300);
        }
      },
    );
    try {
      // A day of ten-minute buckets: far more round times than a 300 px chart can label.
      const start = Date.UTC(2026, 0, 1, 0, 0);
      const points = Array.from({ length: 144 }, (_, index) => ({
        time: isoAt(start + index * 600_000),
        value: index,
        rows: 1,
      }));
      answer(() => seriesAnswer([{ measure: 0, other: false, points }]));
      const { container } = renderWidget(
        widget(
          { type: "line" },
          { source: "traces", measures: [{ agg: "count", label: "Traces" }] },
        ),
      );
      await screen.findByRole("group", { name: /^Test\. Arrow keys/ });
      await waitFor(() => {
        expect(
          container.querySelectorAll(".recharts-xAxis .recharts-cartesian-axis-tick"),
        ).not.toHaveLength(0);
      });
      const labels = container.querySelectorAll(".recharts-xAxis .recharts-cartesian-axis-tick");
      // 300 px less the 84 px of the value axis and its margin: 216 px, two labels at least.
      expect(labels.length).toBeLessThanOrEqual(2);
    } finally {
      vi.unstubAllGlobals();
    }
  });

  it("stacks the bars of every series of a stacked chart", async () => {
    answer(() =>
      seriesAnswer([
        { measure: 0, other: false, points: [{ time: H1, value: 2, rows: 2 }] },
        { measure: 1, other: false, points: [{ time: H1, value: 3, rows: 3 }] },
      ]),
    );
    const { container } = renderWidget(
      widget(
        { type: "bar", stacked: true },
        {
          source: "traces",
          measures: [
            { agg: "count", where: "status <> 'error'", label: "OK" },
            { agg: "count", where: "status = 'error'", label: "Errors" },
          ],
        },
      ),
    );
    await screen.findByRole("group", { name: /^Test\./ });
    const stacks = container.querySelectorAll(".recharts-bar");
    expect(stacks.length).toBe(2);
  });

  it("opens the bucket of a bar with its group's clause", async () => {
    answer(() =>
      seriesAnswer([
        { measure: 0, group: "alpha", other: false, points: [{ time: H1, value: 2, rows: 2 }] },
      ]),
    );
    const onBucket = vi.fn();
    renderWidget(
      widget(
        { type: "bar" },
        {
          source: "traces",
          measures: [{ agg: "count" }],
          breakdown: { field: "name" },
        },
      ),
      { onBucket },
    );
    const bucket = await waitFor(() => {
      const found = document.querySelector('[aria-label="Open bucket 2026-01-01T10:00:00.000Z"]');
      expect(found).toBeInstanceOf(Element);
      return found as HTMLElement;
    });
    fireEvent.click(bucket);
    expect(onBucket).toHaveBeenCalledWith({
      from: "2026-01-01T10:00:00.000Z",
      to: "2026-01-01T10:10:00.000Z",
      clause: "name = 'alpha'",
    });
  });

  it("opens a bucket of a two-group chart without a group, by click and by Enter", async () => {
    answer(() =>
      seriesAnswer([
        { measure: 0, group: "alpha", other: false, points: [{ time: H1, value: 2, rows: 2 }] },
        { measure: 0, group: "beta", other: false, points: [{ time: H1, value: 1, rows: 1 }] },
      ]),
    );
    const onBucket = vi.fn();
    renderWidget(
      widget(
        { type: "bar" },
        { source: "traces", measures: [{ agg: "count" }], breakdown: { field: "name" } },
      ),
      { onBucket },
    );
    const buckets = await waitFor(() => {
      const found = document.querySelectorAll(
        '[aria-label="Open bucket 2026-01-01T10:00:00.000Z"]',
      );
      expect(found.length).toBe(2);
      return [...found] as HTMLElement[];
    });
    fireEvent.click(buckets[0] as HTMLElement);
    expect(onBucket).toHaveBeenLastCalledWith({
      from: "2026-01-01T10:00:00.000Z",
      to: "2026-01-01T10:10:00.000Z",
    });
    const chart = screen.getByRole("group", { name: /^Test\. Arrow keys/ });
    chart.focus();
    fireEvent.keyDown(chart, { key: "ArrowRight" });
    fireEvent.keyDown(chart, { key: "Enter" });
    expect(onBucket).toHaveBeenLastCalledWith({
      from: "2026-01-01T10:00:00.000Z",
      to: "2026-01-01T10:10:00.000Z",
    });
  });

  it("opens an area's bucket without a group, even with one group", async () => {
    answer(() =>
      seriesAnswer([
        { measure: 0, group: "alpha", other: false, points: [{ time: H1, value: 2, rows: 2 }] },
      ]),
    );
    const onBucket = vi.fn();
    renderWidget(
      widget(
        { type: "area" },
        { source: "traces", measures: [{ agg: "count" }], breakdown: { field: "name" } },
      ),
      { onBucket },
    );
    const chart = await screen.findByRole("group", { name: /^Test\. Arrow keys/ });
    chart.focus();
    fireEvent.keyDown(chart, { key: "ArrowRight" });
    fireEvent.keyDown(chart, { key: "Enter" });
    expect(onBucket).toHaveBeenCalledWith({
      from: "2026-01-01T10:00:00.000Z",
      to: "2026-01-01T10:10:00.000Z",
    });
  });

  it("opens the bucket from the keyboard with Enter", async () => {
    answer(() =>
      seriesAnswer([{ measure: 0, other: false, points: [{ time: H1, value: 2, rows: 2 }] }]),
    );
    const onBucket = vi.fn();
    renderWidget(widget({ type: "line" }, { source: "traces", measures: [{ agg: "count" }] }), {
      onBucket,
    });
    const chart = await screen.findByRole("group", { name: /^Test\. Arrow keys/ });
    chart.focus();
    fireEvent.keyDown(chart, { key: "ArrowRight" });
    fireEvent.keyDown(chart, { key: "Enter" });
    expect(onBucket).toHaveBeenCalledWith(
      expect.objectContaining({ from: "2026-01-01T10:00:00.000Z" }),
    );
  });

  it("gives scores no bucket buttons, since they open no list", async () => {
    answer(() =>
      seriesAnswer([{ measure: 0, other: false, points: [{ time: H1, value: 0.5, rows: 1 }] }]),
    );
    const { container } = renderWidget(
      widget(
        { type: "line" },
        { source: "scores", measures: [{ agg: "avg", field: "value_num" }] },
      ),
    );
    await screen.findByRole("group", { name: /^Test\./ });
    expect(container.querySelectorAll('[aria-label^="Open bucket"]')).toHaveLength(0);
  });
});

describe("other widgets", () => {
  it("shows a number, its change against the previous period, and a sparkline", async () => {
    answer((body) =>
      body.shape === "total"
        ? totalAnswer([{ other: false, values: [10], previous: [5] }])
        : seriesAnswer([
            {
              measure: 0,
              other: false,
              points: [
                { time: H1, value: 1, rows: 1 },
                { time: H2, value: 3, rows: 1 },
              ],
            },
          ]),
    );
    const user = userEvent.setup();
    const { container } = renderWidget(
      widget(
        { type: "number" },
        { source: "traces", measures: [{ agg: "count", label: "Traces" }] },
      ),
    );
    expect(await screen.findByText("100%")).toBeInTheDocument();
    expect(screen.getByRole("figure", { name: "Test: 10" })).toBeInTheDocument();
    const card = screen.getByRole("region", { name: "Test" });
    expect(card).toHaveClass("rounded-lg", "bg-card", "card-elevated");
    const gradient = container.querySelector("defs linearGradient");
    const polygon = container.querySelector("polygon");
    expect(gradient).not.toBeNull();
    expect(polygon).not.toBeNull();
    expect(polygon?.getAttribute("fill")).toBe(`url(#${gradient?.getAttribute("id")})`);
    expect(container.querySelector("polyline")).not.toBeNull();
    await user.hover(screen.getByRole("button", { name: /100%/ }));
    expect(await screen.findByText("Previous period: 5")).toBeInTheDocument();
  });

  it("sends a number without the dashboard's split, and a chart with it", async () => {
    const bodies = answer((body) =>
      body.shape === "total"
        ? totalAnswer([{ other: false, values: [10], previous: [5] }])
        : seriesAnswer([{ measure: 0, other: false, points: [{ time: H1, value: 1, rows: 1 }] }]),
    );
    const context = { ...CONTEXT, groupBy: "model" as const };
    const { unmount } = renderWidget(
      widget({ type: "number" }, { source: "traces", measures: [{ agg: "count" }] }),
      {},
      context,
    );
    expect(await screen.findByText("100%")).toBeInTheDocument();
    await waitFor(() => expect(bodies.some((body) => body.shape === "series")).toBe(true));
    expect(bodies.every((body) => body.group_by === undefined)).toBe(true);
    expect(bodies.every((body) => body.compare === undefined || body.compare === true)).toBe(true);
    unmount();
    bodies.length = 0;
    renderWidget(
      widget({ type: "line" }, { source: "traces", measures: [{ agg: "count" }] }),
      {},
      context,
    );
    await waitFor(() => expect(bodies.length).toBeGreaterThan(0));
    expect(bodies[0]).toMatchObject({ group_by: "model" });
  });

  it("badges a rise from zero as new, and a large rise as a ratio", async () => {
    answer(() => totalAnswer([{ other: false, values: [4], previous: [0] }]));
    const { unmount } = renderWidget(
      widget({ type: "number" }, { source: "traces", measures: [{ agg: "count" }] }),
    );
    expect(await screen.findByText("new")).toBeInTheDocument();
    unmount();
    answer(() => totalAnswer([{ other: false, values: [1], previous: [0.1] }]));
    renderWidget(
      widget(
        { type: "number" },
        { source: "traces", measures: [{ agg: "sum", field: "cost_total" }] },
      ),
    );
    expect(await screen.findByText("×10")).toBeInTheDocument();
  });

  it("draws one horizontal bar per group", async () => {
    answer(() =>
      totalAnswer([
        { group: "alpha", other: false, values: [3] },
        { group: "beta", other: false, values: [1] },
      ]),
    );
    renderWidget(
      widget(
        { type: "bar_h" },
        { source: "traces", measures: [{ agg: "count" }], breakdown: { field: "name" } },
      ),
    );
    expect((await screen.findAllByText("alpha")).length).toBeGreaterThan(0);
    expect(screen.getAllByText("beta").length).toBeGreaterThan(0);
  });

  it("colours the other group's bar muted, and tolerates two measures with one label", async () => {
    answer(() =>
      totalAnswer([
        { group: "model-a", other: false, values: [3, 1] },
        { other: true, values: [4, 2] },
      ]),
    );
    const errors = vi.spyOn(console, "error").mockImplementation(() => undefined);
    try {
      const { container } = renderWidget(
        widget(
          { type: "bar_h" },
          {
            source: "spans",
            measures: [
              { agg: "count", label: "Calls" },
              { agg: "count", label: "Calls" },
            ],
            breakdown: { field: "model", other: true },
          },
        ),
      );
      await screen.findAllByText("Other");
      const fills = [...container.querySelectorAll(".recharts-bar-rectangle path")].map((bar) =>
        bar.getAttribute("fill"),
      );
      expect(fills).toContain("var(--muted-foreground)");
      expect(fills.filter((fill) => fill === "var(--muted-foreground)")).toHaveLength(1);
      expect(errors.mock.calls.some((call) => String(call[0]).includes("same key"))).toBe(false);
    } finally {
      errors.mockRestore();
    }
  });

  it("shares a table row over every row of the answer, the other group included", async () => {
    answer(() =>
      totalAnswer([
        { group: "model-a", other: false, values: [3] },
        { group: "model-b", other: false, values: [1] },
        { other: true, values: [4] },
      ]),
    );
    renderWidget(
      widget(
        { type: "table", share: true },
        {
          source: "spans",
          measures: [{ agg: "sum", field: "cost_total", label: "Cost" }],
          breakdown: { field: "model" },
        },
      ),
    );
    const row = await screen.findByRole("row", { name: /model-a/ });
    expect(row.querySelector("div[aria-hidden]")).toHaveStyle({ width: "37.5%" });
  });

  it("lists the groups of a table with a share bar, and opens a model's traces", async () => {
    answer(() =>
      totalAnswer([
        { group: "model-a", other: false, values: [3] },
        { group: "model-b", other: false, values: [1] },
      ]),
    );
    const onModel = vi.fn();
    renderWidget(
      widget(
        { type: "table", share: true },
        {
          source: "spans",
          measures: [{ agg: "sum", field: "cost_total", label: "Cost" }],
          breakdown: { field: "model" },
        },
      ),
      { onModel },
    );
    const row = await screen.findByRole("row", { name: /model-a/ });
    expect(row.querySelector("div[aria-hidden]")).toHaveStyle({ width: "75%" });
    fireEvent.click(screen.getByRole("button", { name: "Open traces of model-a" }));
    expect(onModel).toHaveBeenCalledWith("model-a");
  });

  it("shows a model's full name in the title of its row, and gives the value columns a fixed width", async () => {
    const name = "claude-haiku-4-5-20251001-extended-context";
    answer(() => totalAnswer([{ group: name, other: false, values: [3] }]));
    renderWidget(
      widget(
        { type: "table" },
        {
          source: "spans",
          measures: [{ agg: "sum", field: "cost_total", label: "Cost" }],
          breakdown: { field: "model" },
        },
      ),
    );
    const cell = await screen.findByTitle(name);
    expect(cell.tagName).toBe("TD");
    expect(screen.getByRole("columnheader", { name: "model" })).not.toHaveClass("w-2/5");
    expect(screen.getByRole("columnheader", { name: "Cost" })).toHaveClass("w-32");
  });

  it("shows a heading as a second-level title, with no card", () => {
    renderWidget({
      id: "h",
      title: "Volume",
      kind: "heading",
      layout: { x: 0, y: 0, w: 12, h: 1 },
    });
    expect(screen.getByRole("heading", { level: 2, name: "Volume" })).toBeInTheDocument();
  });

  it("says why a widget has no data, and names its filter", async () => {
    answer(() => seriesAnswer([]));
    const { unmount } = renderWidget(
      widget({ type: "line" }, { source: "traces", measures: [{ agg: "count" }] }),
    );
    expect(await screen.findByText("No traces in range.")).toBeInTheDocument();
    unmount();
    renderWidget(
      widget(
        { type: "line" },
        {
          source: "traces",
          filter: "status = 'error'",
          measures: [{ agg: "count" }],
        },
      ),
    );
    expect(
      await screen.findByText("No traces in range match this widget's filter."),
    ).toBeInTheDocument();
  });

  it("shows the error and retries the query", async () => {
    let calls = 0;
    server.use(
      http.post(QUERY_PATH, () => {
        calls += 1;
        if (calls === 1) {
          return HttpResponse.json(
            {
              type: "about:blank",
              title: "Query failed",
              status: 500,
              code: "query_failed",
              detail: "The query failed.",
            },
            { status: 500 },
          );
        }
        return HttpResponse.json(
          seriesAnswer([{ measure: 0, other: false, points: [{ time: H1, value: 2, rows: 2 }] }]),
        );
      }),
    );
    const user = userEvent.setup();
    renderWidget(widget({ type: "line" }, { source: "traces", measures: [{ agg: "count" }] }));
    expect(await screen.findByRole("alert")).toHaveTextContent("The query failed.");
    await user.click(screen.getByRole("button", { name: "Retry" }));
    expect(await screen.findByRole("group", { name: /^Test\./ })).toBeInTheDocument();
  });
});

describe("new chart types", () => {
  it("renders a percentile band widget without group_by even when context.groupBy is set", async () => {
    const bodies = answer(() =>
      seriesAnswer([
        {
          measure: 0,
          other: false,
          points: [
            { time: H1, value: 100_000_000, rows: 4 },
            { time: H2, value: 150_000_000, rows: 5 },
          ],
        },
        {
          measure: 1,
          other: false,
          points: [
            { time: H1, value: 300_000_000, rows: 4 },
            { time: H2, value: 400_000_000, rows: 5 },
          ],
        },
      ]),
    );
    const onBucket = vi.fn();
    renderWidget(
      widget(
        { type: "band" },
        {
          source: "traces",
          measures: [
            { agg: "p50", field: "duration_ns" },
            { agg: "p95", field: "duration_ns" },
          ],
        },
      ),
      { onBucket },
      { ...CONTEXT, groupBy: "model" },
    );

    const chart = await screen.findByRole("group", { name: /^Test\. Arrow keys/ });
    expect(screen.getByText("p50–p95")).toBeInTheDocument();
    expect(bodies[0]).toMatchObject({ shape: "series", bucket: "1m" });
    expect(bodies[0]?.group_by).toBeUndefined();

    chart.focus();
    fireEvent.keyDown(chart, { key: "ArrowRight" });
    fireEvent.keyDown(chart, { key: "Enter" });
    expect(onBucket).toHaveBeenCalledWith({
      from: "2026-01-01T10:00:00.000Z",
      to: "2026-01-01T10:10:00.000Z",
    });
  });

  it("renders a radar widget, sends compare only when enabled, and fires onGroup for traces", async () => {
    const bodies = answer(() =>
      totalAnswer([
        { group: "accuracy", other: false, values: [0.9], previous: [0.8] },
        { group: "relevance", other: false, values: [0.85], previous: [0.75] },
        { group: "safety", other: false, values: [0.95], previous: [0.9] },
      ]),
    );
    const onGroup = vi.fn();
    const { unmount } = renderWidget(
      widget(
        { type: "radar", compare: true },
        {
          source: "traces",
          measures: [{ agg: "count" }],
          breakdown: { field: "name", limit: 5, other: false },
        },
      ),
      { onGroup },
    );

    expect(await screen.findByRole("figure", { name: "Test" })).toBeInTheDocument();
    expect(screen.getByText("Previous")).toBeInTheDocument();
    expect(bodies[0]).toMatchObject({ shape: "total", compare: true });

    fireEvent.click(screen.getByRole("button", { name: "accuracy" }));
    expect(onGroup).toHaveBeenCalledWith("name = 'accuracy'");

    unmount();
    bodies.length = 0;
    renderWidget(
      widget(
        { type: "radar" },
        {
          source: "scores",
          measures: [{ agg: "avg", field: "value_num" }],
          breakdown: { field: "name", limit: 5, other: false },
        },
      ),
      { onGroup },
    );

    await screen.findByRole("figure", { name: "Test" });
    expect(bodies[0]).toMatchObject({ shape: "total" });
    expect(bodies[0]?.compare).toBeUndefined();
    expect(screen.queryByRole("button", { name: "accuracy" })).not.toBeInTheDocument();
  });

  it("renders treemap, donut, and bubble widgets, drilling down on traces/spans with mixed-case map keys and cycling palette colors", async () => {
    const bodies = answer(() =>
      totalAnswer([
        { group: "Alpha", other: false, values: [60, 200_000_000, 10] },
        { group: "Beta", other: false, values: [30, 150_000_000, 5] },
        { group: "Gamma", other: false, values: [20, 120_000_000, 4] },
        { group: "Delta", other: false, values: [15, 110_000_000, 3] },
        { group: "Epsilon", other: false, values: [10, 100_000_000, 2] },
        { group: "Zeta", other: false, values: [5, 90_000_000, 1] },
      ]),
    );
    const onGroup = vi.fn();

    const treemapView = renderWidget(
      widget(
        { type: "treemap" },
        {
          source: "traces",
          measures: [{ agg: "count" }],
          breakdown: { field: "metadata['FeatureFlag']" },
        },
      ),
      { onGroup },
    );
    const alphaTile = await screen.findByRole("button", { name: /^Alpha:/ });
    expect(bodies.at(-1)?.shape).toBe("total");
    fireEvent.click(alphaTile);
    expect(onGroup).toHaveBeenLastCalledWith("metadata['FeatureFlag'] = 'Alpha'");
    // 6th non-model item cycles to PALETTE[0] rather than falling back to gray.
    const zetaTile = screen.getByRole("button", { name: /^Zeta:/ });
    expect(
      (zetaTile.querySelector("span[aria-hidden='true']") as HTMLElement).style.backgroundColor,
    ).toBe("var(--chart-1)");
    treemapView.unmount();

    const donutView = renderWidget(
      widget(
        { type: "donut" },
        {
          source: "spans",
          measures: [{ agg: "sum", field: "cost_total" }],
          breakdown: { field: "model" },
        },
      ),
      { onGroup },
      { ...CONTEXT, ranking: ["Beta", "Alpha"] },
    );
    const betaButton = await screen.findByRole("button", { name: /Beta/ });
    expect(
      (betaButton.querySelector("span[aria-hidden='true']") as HTMLElement).style.backgroundColor,
    ).toBe("var(--chart-1)");
    expect(bodies.at(-1)?.shape).toBe("total");
    fireEvent.click(betaButton);
    expect(onGroup).toHaveBeenLastCalledWith("model = 'Beta'");
    donutView.unmount();

    const bubbleView = renderWidget(
      widget(
        { type: "bubble" },
        {
          source: "traces",
          measures: [
            { agg: "sum", field: "cost_total" },
            { agg: "p95", field: "duration_ns" },
            { agg: "count" },
          ],
          breakdown: { field: "models" },
        },
      ),
      { onGroup },
    );
    const gammaBubble = await screen.findByRole("button", { name: "Gamma" });
    expect(bodies.at(-1)?.shape).toBe("total");
    fireEvent.click(gammaBubble);
    expect(onGroup).toHaveBeenLastCalledWith("models @> ['Gamma']");
    bubbleView.unmount();

    // Scores widgets disable drill-down click targets.
    renderWidget(
      widget(
        { type: "bubble" },
        {
          source: "scores",
          measures: [{ agg: "avg", field: "value_num" }, { agg: "count" }],
          breakdown: { field: "name" },
        },
      ),
      { onGroup },
    );
    await screen.findByRole("figure", { name: "Test" });
    expect(screen.queryByRole("button", { name: "Alpha" })).not.toBeInTheDocument();
  });

  it("renders distribution heatmap without group_by, handles empty state, and drills down with binClause", async () => {
    const bodies = answer(() => ({
      shape: "heatmap",
      bucket_ns: 600_000_000_000,
      y_field: "duration_ns",
      y_edges: [10_000_000, 100_000_000, 500_000_000],
      overflow: true,
      cells: [
        { time: H1, bin: 0, count: 4 },
        { time: H2, bin: 1, count: 2 },
      ],
    }));
    const onBucket = vi.fn();
    const onZoom = vi.fn();
    const { unmount } = renderWidget(
      widget(
        { type: "heatmap" },
        {
          source: "traces",
          measures: [{ agg: "count" }],
          bins: { field: "duration_ns", count: 8, scale: "log" },
        },
      ),
      { onBucket, onZoom },
      { ...CONTEXT, groupBy: "model" },
    );

    const svg = await screen.findByRole("img", { name: "Test" });
    expect(bodies[0]).toMatchObject({ shape: "heatmap", bucket: "1m" });
    expect(bodies[0]?.group_by).toBeUndefined();

    // Bottom row (rowIdx=1) is bin 0 at colIdx=0 (H1): [10_000_000, 100_000_000).
    const interiorCell = svg.querySelector('rect[data-row="1"][data-col="0"]');
    expect(interiorCell).not.toBeNull();
    if (interiorCell) fireEvent.click(interiorCell);
    expect(onBucket).toHaveBeenLastCalledWith({
      from: "2026-01-01T10:00:00.000Z",
      to: "2026-01-01T10:10:00.000Z",
      clause: "duration_ns >= 10000000 AND duration_ns < 100000000",
    });

    // Top row (rowIdx=0) is bin 1 (overflow) at colIdx=1 (H2): >= 100_000_000.
    const overflowCell = svg.querySelector('rect[data-row="0"][data-col="1"]');
    expect(overflowCell).not.toBeNull();
    if (overflowCell) fireEvent.click(overflowCell);
    expect(onBucket).toHaveBeenLastCalledWith({
      from: "2026-01-01T10:10:00.000Z",
      to: "2026-01-01T10:20:00.000Z",
      clause: "duration_ns >= 100000000",
    });

    // Drag zoom across the two columns.
    if (interiorCell && overflowCell) {
      fireEvent.pointerDown(interiorCell, { button: 0, clientX: 100, pointerType: "mouse" });
      fireEvent.pointerMove(overflowCell, { clientX: 160, pointerType: "mouse" });
      fireEvent.pointerUp(overflowCell, { button: 0, clientX: 160, pointerType: "mouse" });
    }
    expect(onZoom).toHaveBeenCalledWith(Date.parse(H1), Date.parse(H2) + 600_000);
    unmount();

    // Empty y_edges/cells falls back to emptyReason.
    answer(() => ({
      shape: "heatmap",
      bucket_ns: 600_000_000_000,
      y_field: "duration_ns",
      y_edges: [],
      overflow: false,
      cells: [],
    }));
    renderWidget(
      widget(
        { type: "heatmap" },
        {
          source: "traces",
          measures: [{ agg: "count" }],
          bins: { field: "duration_ns", count: 8, scale: "log" },
        },
      ),
    );
    expect(await screen.findByText("No traces in range.")).toBeInTheDocument();
  });

  it("renders matrix heatmap with breakdown drill-down and disables clicks/zoom on scores", async () => {
    const bodies = answer(() =>
      seriesAnswer([
        {
          measure: 0,
          group: "gpt-4o",
          other: false,
          points: [
            { time: H1, value: 4, rows: 4 },
            { time: H2, value: 7, rows: 7 },
          ],
        },
        {
          measure: 0,
          other: true,
          points: [{ time: H1, value: 2, rows: 2 }],
        },
      ]),
    );
    const onBucket = vi.fn();
    const onZoom = vi.fn();
    const { unmount } = renderWidget(
      widget(
        { type: "heatmap" },
        {
          source: "spans",
          measures: [{ agg: "count" }],
          breakdown: { field: "model", limit: 5 },
        },
      ),
      { onBucket, onZoom },
    );

    const svg = await screen.findByRole("img", { name: "Test" });
    expect(bodies[0]).toMatchObject({ shape: "series", bucket: "1m" });

    // Row 0 is gpt-4o, col 0 is H1.
    const cell = svg.querySelector('rect[data-row="0"][data-col="0"]');
    expect(cell).not.toBeNull();
    if (cell) fireEvent.click(cell);
    expect(onBucket).toHaveBeenCalledTimes(1);
    expect(onBucket).toHaveBeenLastCalledWith({
      from: "2026-01-01T10:00:00.000Z",
      to: "2026-01-01T10:10:00.000Z",
      clause: "model = 'gpt-4o'",
    });

    // Other group cell (row 1) does not trigger onBucket.
    const otherCell = svg.querySelector('rect[data-row="1"][data-col="0"]');
    if (otherCell) fireEvent.click(otherCell);
    expect(onBucket).toHaveBeenCalledTimes(1);
    unmount();

    // Scores heatmap (both matrix and distribution) disables cell clicks and zoom.
    const scoresOnBucket = vi.fn();
    const scoresOnZoom = vi.fn();
    answer(() =>
      seriesAnswer([
        {
          measure: 0,
          group: "accuracy",
          other: false,
          points: [
            { time: H1, value: 0.9, rows: 1 },
            { time: H2, value: 0.8, rows: 1 },
          ],
        },
      ]),
    );
    const scoresMatrix = renderWidget(
      widget(
        { type: "heatmap" },
        {
          source: "scores",
          measures: [{ agg: "avg", field: "value_num" }],
          breakdown: { field: "name", limit: 5 },
        },
      ),
      { onBucket: scoresOnBucket, onZoom: scoresOnZoom },
    );
    const scoresSvg = await screen.findByRole("img", { name: "Test" });
    const scoreCell0 = scoresSvg.querySelector('rect[data-row="0"][data-col="0"]');
    const scoreCell1 = scoresSvg.querySelector('rect[data-row="0"][data-col="1"]');
    if (scoreCell0 && scoreCell1) {
      fireEvent.click(scoreCell0);
      fireEvent.pointerDown(scoreCell0, { button: 0, clientX: 100, pointerType: "mouse" });
      fireEvent.pointerMove(scoreCell1, { clientX: 160, pointerType: "mouse" });
      fireEvent.pointerUp(scoreCell1, { button: 0, clientX: 160, pointerType: "mouse" });
    }
    expect(scoresOnBucket).not.toHaveBeenCalled();
    expect(scoresOnZoom).not.toHaveBeenCalled();
    scoresMatrix.unmount();

    answer(() => ({
      shape: "heatmap",
      bucket_ns: 600_000_000_000,
      y_field: "value_num",
      y_edges: [0, 0.5, 1],
      overflow: false,
      cells: [
        { time: H1, bin: 0, count: 2 },
        { time: H2, bin: 1, count: 3 },
      ],
    }));
    renderWidget(
      widget(
        { type: "heatmap" },
        {
          source: "scores",
          measures: [{ agg: "count" }],
          bins: { field: "value_num", count: 8, scale: "linear" },
        },
      ),
      { onBucket: scoresOnBucket, onZoom: scoresOnZoom },
    );
    const distScoresSvg = await screen.findByRole("img", { name: "Test" });
    const distCell0 = distScoresSvg.querySelector('rect[data-row="1"][data-col="0"]');
    const distCell1 = distScoresSvg.querySelector('rect[data-row="0"][data-col="1"]');
    if (distCell0 && distCell1) {
      fireEvent.click(distCell0);
      fireEvent.pointerDown(distCell0, { button: 0, clientX: 100, pointerType: "mouse" });
      fireEvent.pointerMove(distCell1, { clientX: 160, pointerType: "mouse" });
      fireEvent.pointerUp(distCell1, { button: 0, clientX: 160, pointerType: "mouse" });
    }
    expect(scoresOnBucket).not.toHaveBeenCalled();
    expect(scoresOnZoom).not.toHaveBeenCalled();
  });

  it("renders a sankey widget without bucket, compare, or group_by, drills down on nodes/links, and disables clicks on scores", async () => {
    const bodies = answer((body) => {
      if (body.query.source === "scores") {
        return sankeyAnswer(
          [
            { field: "name", nodes: [{ label: "accuracy", other: false, total: 10 }] },
            { field: "source", nodes: [{ label: "eval", other: false, total: 10 }] },
          ],
          [{ stage: 0, source: 0, target: 0, value: 10 }],
        );
      }
      return sankeyAnswer(
        [
          {
            field: "metadata['FeatureFlag']",
            nodes: [
              { label: "Alpha", other: false, total: 60 },
              { other: true, total: 10 },
            ],
          },
          {
            field: "model",
            nodes: [{ label: "gpt-4o", other: false, total: 70 }],
          },
        ],
        [
          { stage: 0, source: 0, target: 0, value: 60 },
          { stage: 0, source: 1, target: 0, value: 10 },
        ],
      );
    });
    const onGroup = vi.fn();

    const spansView = renderWidget(
      widget(
        { type: "sankey" },
        {
          source: "spans",
          measures: [{ agg: "count" }],
          stages: [
            { field: "metadata['FeatureFlag']", limit: 6 },
            { field: "model", limit: 6 },
          ],
        },
      ),
      { onGroup },
      { ...CONTEXT, groupBy: "model", ranking: ["other-model", "gpt-4o"] },
    );

    expect(await screen.findByRole("figure", { name: "Test" })).toBeInTheDocument();
    expect(bodies[0]).toMatchObject({ shape: "sankey" });
    expect(bodies[0]?.bucket).toBeUndefined();
    expect(bodies[0]?.compare).toBeUndefined();
    expect(bodies[0]?.group_by).toBeUndefined();

    // Model color follows context.ranking index (gpt-4o is index 1 -> --chart-2).
    const modelRect = screen.getByRole("button", { name: /^model: gpt-4o,/ });
    expect(modelRect).toHaveAttribute("fill", "var(--chart-2)");

    // Clicking a regular node calls onGroup with groupClause (preserving mixed-case map keys).
    fireEvent.click(screen.getByRole("button", { name: /^FeatureFlag: Alpha,/ }));
    expect(onGroup).toHaveBeenLastCalledWith("metadata['FeatureFlag'] = 'Alpha'");

    // Clicking a regular link calls onGroup with sankeyLinkClause.
    fireEvent.click(screen.getByRole("button", { name: "Alpha → gpt-4o: 60" }));
    expect(onGroup).toHaveBeenLastCalledWith(
      "metadata['FeatureFlag'] = 'Alpha' AND model = 'gpt-4o'",
    );

    // Other node and link touching Other are not clickable buttons.
    expect(screen.getByLabelText(/^FeatureFlag: Other,/)).toHaveAttribute("role", "img");
    expect(screen.getByLabelText("Other → gpt-4o: 10")).not.toHaveAttribute("role", "button");
    spansView.unmount();

    // Scores widgets disable node and link clicks.
    renderWidget(
      widget(
        { type: "sankey" },
        {
          source: "scores",
          measures: [{ agg: "count" }],
          stages: [
            { field: "name", limit: 6 },
            { field: "source", limit: 6 },
          ],
        },
      ),
      { onGroup },
    );
    await screen.findByRole("figure", { name: "Test" });
    expect(screen.queryByRole("button", { name: /accuracy/ })).not.toBeInTheDocument();
    expect(screen.queryByRole("button", { name: /accuracy → eval/ })).not.toBeInTheDocument();
  });

  it("shows empty reason when a sankey answer has no links", async () => {
    answer(() =>
      sankeyAnswer(
        [
          { field: "name", nodes: [] },
          { field: "status", nodes: [] },
        ],
        [],
      ),
    );
    renderWidget(
      widget(
        { type: "sankey" },
        {
          source: "traces",
          measures: [{ agg: "count" }],
          stages: [
            { field: "name", limit: 6 },
            { field: "status", limit: 6 },
          ],
        },
      ),
    );
    expect(await screen.findByText("No traces in range.")).toBeInTheDocument();
  });
});
