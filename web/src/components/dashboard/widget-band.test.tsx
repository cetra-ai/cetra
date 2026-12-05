import { render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { describe, expect, it, vi } from "vitest";
import type { SeriesPlot } from "@/lib/dashboards/plot";
import type { Measure } from "@/lib/dashboards/types";
import { WidgetBand } from "./widget-band";

const START = Date.UTC(2026, 0, 1, 10, 0);
const BUCKET_NS = 600_000_000_000;
const BUCKET_MS = 600_000;

function makePlot(
  aggs: readonly Measure["agg"][],
  rows: SeriesPlot["rows"],
  kind: SeriesPlot["columns"][number]["kind"] = "duration",
): SeriesPlot {
  return {
    bucketMs: BUCKET_MS,
    columns: aggs.map((agg, index) => ({
      key: `m${index}`,
      label: agg,
      kind,
      color: "var(--chart-1)",
      group: undefined,
    })),
    rows,
  };
}

describe("WidgetBand", () => {
  it("renders a 3-measure (p50, p95, p99) band chart with legend labels and X/Y ticks", async () => {
    const measures: Measure[] = [
      { agg: "p50", field: "duration_ns" },
      { agg: "p95", field: "duration_ns" },
      { agg: "p99", field: "duration_ns" },
    ];
    const plot = makePlot(
      ["p50", "p95", "p99"],
      [
        { time: START, m0: 100_000_000, m1: 250_000_000, m2: 400_000_000 },
        { time: START + BUCKET_MS, m0: 120_000_000, m1: 280_000_000, m2: 450_000_000 },
        { time: START + 2 * BUCKET_MS, m0: 110_000_000, m1: 260_000_000, m2: 420_000_000 },
      ],
    );

    const { container } = render(
      <WidgetBand title="Latency" measures={measures} plot={plot} bucketNs={BUCKET_NS} />,
    );

    expect(
      screen.getByRole("group", { name: /^Latency\. Arrow keys move between time buckets/ }),
    ).toBeInTheDocument();
    expect(screen.getByText("p50")).toBeInTheDocument();
    expect(screen.getByText("p50–p95")).toBeInTheDocument();
    expect(screen.getByText("p95–p99")).toBeInTheDocument();

    await waitFor(() => {
      expect(
        container.querySelectorAll(".recharts-xAxis .recharts-cartesian-axis-tick").length,
      ).toBeGreaterThan(0);
      expect(
        container.querySelectorAll(".recharts-yAxis .recharts-cartesian-axis-tick").length,
      ).toBeGreaterThan(0);
      expect(container.querySelectorAll(".recharts-area")).toHaveLength(2);
    });
  });

  it("defensively clamps inverted DDSketch values (p99 < p50) without NaN or throwing", async () => {
    const measures: Measure[] = [
      { agg: "p50", field: "duration_ns" },
      { agg: "p95", field: "duration_ns" },
      { agg: "p99", field: "duration_ns" },
    ];
    const plot = makePlot(
      ["p50", "p95", "p99"],
      [
        { time: START, m0: 200_000_000, m1: 198_000_000, m2: 195_000_000 },
        { time: START + BUCKET_MS, m0: 150_000_000, m1: 220_000_000, m2: 300_000_000 },
      ],
    );

    const { container } = render(
      <WidgetBand title="Latency" measures={measures} plot={plot} bucketNs={BUCKET_NS} />,
    );

    await waitFor(() => {
      const paths = [...container.querySelectorAll(".recharts-area-area, .recharts-line-curve")];
      expect(paths.length).toBeGreaterThan(0);
      for (const path of paths) {
        expect(path.getAttribute("d") ?? "").not.toContain("NaN");
      }
    });
  });

  it("handles symmetric (min, p50, max) and 2-measure sets, picking p50 when present and lowest rank when absent", async () => {
    const symmetricMeasures: Measure[] = [
      { agg: "max", field: "duration_ns" },
      { agg: "p50", field: "duration_ns" },
      { agg: "min", field: "duration_ns" },
    ];
    const symmetricPlot = makePlot(
      ["max", "p50", "min"],
      [
        { time: START, m0: 500_000_000, m1: 200_000_000, m2: 50_000_000 },
        { time: START + BUCKET_MS, m0: 550_000_000, m1: 220_000_000, m2: 60_000_000 },
      ],
    );

    const { container, rerender } = render(
      <WidgetBand
        title="Symmetric"
        measures={symmetricMeasures}
        plot={symmetricPlot}
        bucketNs={BUCKET_NS}
      />,
    );

    expect(screen.getByText("p50")).toBeInTheDocument();
    expect(screen.getByText("min–p50")).toBeInTheDocument();
    expect(screen.getByText("p50–max")).toBeInTheDocument();
    // Primary + outerLow + outerHigh = 3 lines when p50 is in the middle.
    await waitFor(() => {
      expect(container.querySelectorAll(".recharts-line")).toHaveLength(3);
    });

    // Two-measure set (p50, p95): p50 is primary (index 0), only outerHigh dashed line rendered.
    const twoMeasures: Measure[] = [
      { agg: "p50", field: "duration_ns" },
      { agg: "p95", field: "duration_ns" },
    ];
    const twoPlot = makePlot(
      ["p50", "p95"],
      [
        { time: START, m0: 100_000_000, m1: 300_000_000 },
        { time: START + BUCKET_MS, m0: 110_000_000, m1: 320_000_000 },
      ],
    );
    rerender(<WidgetBand title="Two" measures={twoMeasures} plot={twoPlot} bucketNs={BUCKET_NS} />);
    expect(screen.getByText("p50")).toBeInTheDocument();
    expect(screen.getByText("p50–p95")).toBeInTheDocument();
    await waitFor(() => {
      expect(container.querySelectorAll(".recharts-line")).toHaveLength(2);
    });

    // Without p50 (p75, p95): p75 (lowest ranked) is primary.
    const noP50Measures: Measure[] = [
      { agg: "p75", field: "duration_ns" },
      { agg: "p95", field: "duration_ns" },
    ];
    const noP50Plot = makePlot(
      ["p75", "p95"],
      [
        { time: START, m0: 180_000_000, m1: 300_000_000 },
        { time: START + BUCKET_MS, m0: 190_000_000, m1: 320_000_000 },
      ],
    );
    rerender(
      <WidgetBand title="NoP50" measures={noP50Measures} plot={noP50Plot} bucketNs={BUCKET_NS} />,
    );
    expect(screen.getByText("p75")).toBeInTheDocument();
    expect(screen.getByText("p75–p95")).toBeInTheDocument();
  });

  it("handles null gaps cleanly without breaking intervals", async () => {
    const measures: Measure[] = [
      { agg: "p50", field: "duration_ns" },
      { agg: "p95", field: "duration_ns" },
      { agg: "p99", field: "duration_ns" },
    ];
    const plot = makePlot(
      ["p50", "p95", "p99"],
      [
        { time: START, m0: 100_000_000, m1: 200_000_000, m2: 300_000_000 },
        { time: START + BUCKET_MS, m0: null, m1: null, m2: null },
        { time: START + 2 * BUCKET_MS, m0: 120_000_000, m1: null, m2: 340_000_000 },
        { time: START + 3 * BUCKET_MS, m0: 130_000_000, m1: 240_000_000, m2: 360_000_000 },
      ],
    );

    const { container } = render(
      <WidgetBand title="Gaps" measures={measures} plot={plot} bucketNs={BUCKET_NS} />,
    );

    await waitFor(() => {
      const paths = [...container.querySelectorAll(".recharts-area-area, .recharts-line-curve")];
      expect(paths.length).toBeGreaterThan(0);
      for (const path of paths) {
        expect(path.getAttribute("d") ?? "").not.toContain("NaN");
      }
    });
  });

  it("navigates buckets with ArrowRight and opens the focused bucket on Enter", async () => {
    const user = userEvent.setup();
    const onBucket = vi.fn();
    const measures: Measure[] = [
      { agg: "p50", field: "duration_ns", label: "Median" },
      { agg: "p95", field: "duration_ns" },
    ];
    const plot = makePlot(
      ["p50", "p95"],
      [
        { time: START, m0: 100_000_000, m1: 250_000_000 },
        { time: START + BUCKET_MS, m0: 150_000_000, m1: 300_000_000 },
      ],
    );

    render(
      <WidgetBand
        title="Latency"
        measures={measures}
        plot={plot}
        bucketNs={BUCKET_NS}
        onBucket={onBucket}
      />,
    );

    expect(screen.getByText("Median")).toBeInTheDocument();
    expect(screen.getByText("Median–p95")).toBeInTheDocument();

    const chart = screen.getByRole("group", {
      name: /^Latency\. Arrow keys move between time buckets; Enter opens the bucket\./,
    });
    chart.focus();
    await user.keyboard("{ArrowRight}{ArrowRight}{Enter}");

    expect(onBucket).toHaveBeenCalledTimes(1);
    expect(onBucket).toHaveBeenCalledWith(START + BUCKET_MS);
  });

  it("renders empty state when no measures match plot columns and handles negative scores", () => {
    const measures: Measure[] = [
      { agg: "p50", field: "value_num" },
      { agg: "p95", field: "value_num" },
    ];
    const emptyPlot: SeriesPlot = {
      bucketMs: BUCKET_MS,
      columns: [],
      rows: [{ time: START, m0: 1, m1: 2 }],
    };

    const { rerender } = render(
      <WidgetBand title="Empty" measures={measures} plot={emptyPlot} bucketNs={BUCKET_NS} />,
    );
    expect(screen.getByText("No data in this range.")).toBeInTheDocument();

    const negativePlot = makePlot(
      ["p50", "p95"],
      [
        { time: START, m0: -0.5, m1: 0.4 },
        { time: START + BUCKET_MS, m0: -0.2, m1: 0.8 },
      ],
      "score",
    );
    rerender(
      <WidgetBand title="Scores" measures={measures} plot={negativePlot} bucketNs={BUCKET_NS} />,
    );
    expect(screen.getByText("p50–p95")).toBeInTheDocument();
  });

  it("renders empty state for empty plot.rows and attaches ResizeObserver when populated", async () => {
    const observeSpy = vi.fn();
    const disconnectSpy = vi.fn();
    vi.stubGlobal(
      "ResizeObserver",
      class {
        constructor(private readonly callback: ResizeObserverCallback) {}
        observe(target: Element): void {
          observeSpy(target);
          this.callback(
            [
              {
                target,
                contentRect: { width: 200, height: 160 },
              } as unknown as ResizeObserverEntry,
            ],
            this as unknown as ResizeObserver,
          );
        }
        unobserve(): void {}
        disconnect(): void {
          disconnectSpy();
        }
      },
    );
    try {
      const measures: Measure[] = [
        { agg: "p50", field: "duration_ns" },
        { agg: "p95", field: "duration_ns" },
      ];
      const emptyRowsPlot = makePlot(["p50", "p95"], []);
      const populatedPlot = makePlot(
        ["p50", "p95"],
        [
          { time: START, m0: 100_000_000, m1: 250_000_000 },
          { time: START + BUCKET_MS, m0: 120_000_000, m1: 280_000_000 },
        ],
      );

      const observedGroups = () =>
        observeSpy.mock.calls.filter(
          ([el]) => el instanceof Element && el.getAttribute("role") === "group",
        );

      const { container, rerender } = render(
        <WidgetBand
          title="Latency"
          measures={measures}
          plot={emptyRowsPlot}
          bucketNs={BUCKET_NS}
        />,
      );
      expect(screen.getByText("No data in this range.")).toBeInTheDocument();
      expect(observedGroups()).toHaveLength(0);

      rerender(
        <WidgetBand
          title="Latency"
          measures={measures}
          plot={populatedPlot}
          bucketNs={BUCKET_NS}
        />,
      );
      expect(screen.getByText("p50–p95")).toBeInTheDocument();
      const chart = screen.getByRole("group", {
        name: /^Latency\. Arrow keys move between time buckets/,
      });
      expect(observedGroups()).toHaveLength(1);
      expect(observedGroups()[0]?.[0]).toBe(chart);

      await waitFor(() => {
        expect(container.querySelectorAll(".recharts-line")).toHaveLength(2);
      });

      rerender(
        <WidgetBand
          title="Latency"
          measures={measures}
          plot={emptyRowsPlot}
          bucketNs={BUCKET_NS}
        />,
      );
      expect(screen.getByText("No data in this range.")).toBeInTheDocument();
      expect(disconnectSpy).toHaveBeenCalled();

      rerender(
        <WidgetBand
          title="Latency"
          measures={measures}
          plot={populatedPlot}
          bucketNs={BUCKET_NS}
        />,
      );
      expect(observedGroups()).toHaveLength(2);
    } finally {
      vi.unstubAllGlobals();
    }
  });
});
