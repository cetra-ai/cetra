import { fireEvent, render, screen, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { describe, expect, it, vi } from "vitest";
import type { Schema } from "@/api/types";
import { LayoutKey } from "@/components/charts/layout-key";
import type { SeriesPlot } from "@/lib/dashboards/plot";
import { WidgetHeatmap } from "./widget-heatmap";

const START = Date.UTC(2026, 0, 1, 10, 0);
const BUCKET_NS = 600_000_000_000;
const BUCKET_MS = 600_000;

function iso(ms: number): string {
  return new Date(ms).toISOString();
}

function makeDistributionAnswer(
  overrides: Partial<Schema<"WidgetHeatmapResponse">> = {},
): Schema<"WidgetHeatmapResponse"> {
  return {
    bucket_ns: BUCKET_NS,
    y_field: "duration_ns",
    y_edges: [10_000_000, 100_000_000, 500_000_000, 2_000_000_000],
    overflow: true,
    cells: [
      { time: iso(START), bin: 0, count: 4 },
      { time: iso(START), bin: 2, count: 1 },
      { time: iso(START + 2 * BUCKET_MS), bin: 1, count: 12 },
    ],
    ...overrides,
  };
}

function makeMatrixPlot(overrides: Partial<SeriesPlot> = {}): SeriesPlot {
  return {
    bucketMs: BUCKET_MS,
    columns: [
      {
        key: "m0:gpt-4o",
        label: "gpt-4o",
        kind: "count",
        color: "var(--chart-1)",
        group: "gpt-4o",
      },
      {
        key: "m0:claude-sonnet-4-very-long-name",
        label: "claude-sonnet-4-very-long-name",
        kind: "count",
        color: "var(--chart-2)",
        group: "claude-sonnet-4-very-long-name",
      },
      {
        key: "m0:\u001fother",
        label: "Other",
        kind: "count",
        color: "var(--muted-foreground)",
        group: null,
      },
    ],
    rows: [
      {
        time: START,
        "m0:gpt-4o": 10,
        "m0:claude-sonnet-4-very-long-name": 0,
        "m0:\u001fother": 3,
      },
      {
        time: START + BUCKET_MS,
        "m0:gpt-4o": null,
        "m0:claude-sonnet-4-very-long-name": 5,
        "m0:\u001fother": 2,
      },
    ],
    ...overrides,
  };
}

class FixedSizeObserver {
  constructor(
    private readonly callback: ResizeObserverCallback,
    private readonly width: number,
    private readonly height: number,
  ) {}
  observe(target: Element): void {
    this.callback(
      [
        {
          target,
          contentRect: { width: this.width, height: this.height },
        } as unknown as ResizeObserverEntry,
      ],
      this as unknown as ResizeObserver,
    );
  }
  unobserve(): void {}
  disconnect(): void {}
}

describe("WidgetHeatmap", () => {
  it("renders distribution mode cells, Y-bin labels including overflow >=, X ticks, and legend", () => {
    const answer = makeDistributionAnswer();
    const { container } = render(
      <WidgetHeatmap
        mode="distribution"
        title="Latency distribution"
        answer={answer}
        yKind="duration"
      />,
    );

    const figure = screen.getByRole("figure", { name: "Latency distribution" });
    const svg = within(figure).getByRole("img", { name: "Latency distribution" });

    // 3 bins × 3 contiguous time columns (START, START+1, START+2) = 9 cells.
    const rects = svg.querySelectorAll("rect[data-row][data-col]");
    expect(rects).toHaveLength(9);

    // Y-bin labels from top (bin 2 overflow) to bottom (bin 0).
    expect(within(svg as unknown as HTMLElement).getByText("≥ 500ms")).toBeInTheDocument();
    expect(within(svg as unknown as HTMLElement).getByText("100ms")).toBeInTheDocument();
    expect(within(svg as unknown as HTMLElement).getByText("10ms")).toBeInTheDocument();

    // X-axis ticks are rendered.
    const textNodes = [...svg.querySelectorAll("text")].map((el) => el.textContent);
    expect(textNodes.length).toBeGreaterThan(3);

    // Legend displays min (1) and max (12) counts.
    expect(container).toHaveTextContent("1");
    expect(container).toHaveTextContent("12");
  });

  it("renders constant distribution range as a single bin without overflow", () => {
    const answer = makeDistributionAnswer({
      y_edges: [250_000_000, 250_000_000],
      overflow: false,
      cells: [{ time: iso(START), bin: 0, count: 7 }],
    });
    const { container } = render(
      <WidgetHeatmap mode="distribution" title="Constant" answer={answer} yKind="duration" />,
    );

    const svg = screen.getByRole("img", { name: "Constant" });
    expect(svg.querySelectorAll("rect[data-row][data-col]")).toHaveLength(1);
    expect(svg.textContent).toContain("250ms");
    expect(svg.textContent).not.toContain("≥");
    expect(container).toHaveTextContent("7");
  });

  it("renders matrix mode cells with distinct null vs 0 fills, constant min === max, and negative values", () => {
    const plot = makeMatrixPlot();
    const { container, rerender } = render(
      <WidgetHeatmap mode="matrix" title="Model matrix" plot={plot} bucketNs={BUCKET_NS} />,
    );

    const svg = screen.getByRole("img", { name: "Model matrix" });
    // Null cell is at row 0 (gpt-4o), col 1; zero cell is at row 1 (claude...), col 0.
    const nullRect = svg.querySelector('rect[data-row="0"][data-col="1"]');
    const zeroRect = svg.querySelector('rect[data-row="1"][data-col="0"]');
    const maxRect = svg.querySelector('rect[data-row="0"][data-col="0"]');
    expect(nullRect?.getAttribute("fill")).toContain("var(--muted)");
    expect(zeroRect?.getAttribute("fill")).toContain("var(--chart-1)");
    expect(nullRect?.getAttribute("fill")).not.toBe(zeroRect?.getAttribute("fill"));
    expect(zeroRect?.getAttribute("fill")).not.toBe(maxRect?.getAttribute("fill"));

    // Long label (> 14 chars) is truncated on Y axis, with a wider matrix Y-axis margin so 14-char model names do not clip.
    expect(svg.textContent).toContain("claude-sonnet…");
    expect(svg.textContent).not.toContain("claude-sonnet-4-very-long-name");
    expect(maxRect?.getAttribute("x")).toBe("116");
    expect(svg.querySelector('text[text-anchor="end"]')?.getAttribute("x")).toBe("108");
    // Null legend swatch appears when matrix contains null.
    expect(screen.getByText("Null")).toBeInTheDocument();

    // Constant min === max without null.
    const constantPlot: SeriesPlot = {
      bucketMs: BUCKET_MS,
      columns: [{ key: "m0:a", label: "a", kind: "score", color: "var(--chart-1)", group: "a" }],
      rows: [
        { time: START, "m0:a": 0.5 },
        { time: START + BUCKET_MS, "m0:a": 0.5 },
      ],
    };
    rerender(
      <WidgetHeatmap
        mode="matrix"
        title="Constant matrix"
        plot={constantPlot}
        bucketNs={BUCKET_NS}
      />,
    );
    expect(screen.queryByText("Null")).not.toBeInTheDocument();
    const constCells = screen
      .getByRole("img", { name: "Constant matrix" })
      .querySelectorAll("rect[data-row][data-col]");
    expect(constCells[0]?.getAttribute("fill")).toBe(
      "color-mix(in srgb, var(--chart-1) 53%, var(--background))",
    );

    // Negative values (scores.value_num) scale linearly without throwing.
    const negativePlot: SeriesPlot = {
      bucketMs: BUCKET_MS,
      columns: [
        { key: "m0:a", label: "a", kind: "score", color: "var(--chart-1)", group: "a" },
        { key: "m0:b", label: "b", kind: "score", color: "var(--chart-2)", group: "b" },
      ],
      rows: [
        { time: START, "m0:a": -0.8, "m0:b": 0.2 },
        { time: START + BUCKET_MS, "m0:a": -0.3, "m0:b": 0.0 },
      ],
    };
    rerender(
      <WidgetHeatmap mode="matrix" title="Score matrix" plot={negativePlot} bucketNs={BUCKET_NS} />,
    );
    expect(container).toHaveTextContent("-0.8");
    expect(container).toHaveTextContent("0.2");
  });

  it("shows empty state on empty distribution, empty matrix, or all-null matrix", () => {
    const emptyDist = makeDistributionAnswer({ y_edges: [], cells: [] });
    const { rerender } = render(
      <WidgetHeatmap mode="distribution" title="Empty dist" answer={emptyDist} yKind="duration" />,
    );
    expect(screen.getByText("No data in this range.")).toBeInTheDocument();

    const noCellsDist = makeDistributionAnswer({ cells: [] });
    rerender(
      <WidgetHeatmap mode="distribution" title="No cells" answer={noCellsDist} yKind="duration" />,
    );
    expect(screen.getByText("No data in this range.")).toBeInTheDocument();

    const emptyMatrix: SeriesPlot = { bucketMs: BUCKET_MS, columns: [], rows: [] };
    rerender(
      <WidgetHeatmap mode="matrix" title="Empty matrix" plot={emptyMatrix} bucketNs={BUCKET_NS} />,
    );
    expect(screen.getByText("No data in this range.")).toBeInTheDocument();

    const allNullMatrix: SeriesPlot = {
      bucketMs: BUCKET_MS,
      columns: [{ key: "m0:a", label: "a", kind: "score", color: "var(--chart-1)", group: "a" }],
      rows: [
        { time: START, "m0:a": null },
        { time: START + BUCKET_MS, "m0:a": null },
      ],
    };
    rerender(
      <WidgetHeatmap mode="matrix" title="All null" plot={allNullMatrix} bucketNs={BUCKET_NS} />,
    );
    expect(screen.getByText("No data in this range.")).toBeInTheDocument();
  });

  it("invokes onCell on populated distribution cells and ignores empty cells", async () => {
    const user = userEvent.setup();
    const onCell = vi.fn();
    const answer = makeDistributionAnswer();
    render(
      <WidgetHeatmap
        mode="distribution"
        title="Distribution click"
        answer={answer}
        yKind="duration"
        onCell={onCell}
      />,
    );

    const svg = screen.getByRole("img", { name: "Distribution click" });
    // Top row (rowIdx=0) is bin=2 (overflow); colIdx=0 is START, count=1.
    const overflowCell = svg.querySelector('rect[data-row="0"][data-col="0"]');
    expect(overflowCell).not.toBeNull();
    if (overflowCell) await user.click(overflowCell);
    expect(onCell).toHaveBeenCalledTimes(1);
    expect(onCell).toHaveBeenLastCalledWith({
      timeMs: START,
      bin: 2,
      low: 500_000_000,
      high: 2_000_000_000,
      isLast: true,
      overflow: true,
      count: 1,
    });

    // Bottom row (rowIdx=2) is bin=0; colIdx=0 is START, count=4.
    const bottomCell = svg.querySelector('rect[data-row="2"][data-col="0"]');
    if (bottomCell) await user.click(bottomCell);
    expect(onCell).toHaveBeenCalledTimes(2);
    expect(onCell).toHaveBeenLastCalledWith({
      timeMs: START,
      bin: 0,
      low: 10_000_000,
      high: 100_000_000,
      isLast: false,
      overflow: false,
      count: 4,
    });

    // Empty cell (rowIdx=0, colIdx=1) does not trigger onCell.
    const emptyCell = svg.querySelector('rect[data-row="0"][data-col="1"]');
    if (emptyCell) await user.click(emptyCell);
    expect(onCell).toHaveBeenCalledTimes(2);
  });

  it("invokes onCell for regular matrix groups and ignores other (group === null) or null value cells", async () => {
    const user = userEvent.setup();
    const onCell = vi.fn();
    const plot = makeMatrixPlot();
    render(
      <WidgetHeatmap
        mode="matrix"
        title="Matrix click"
        plot={plot}
        bucketNs={BUCKET_NS}
        onCell={onCell}
      />,
    );

    const svg = screen.getByRole("img", { name: "Matrix click" });
    // Regular group cell: row 0 (gpt-4o), col 0 (value 10).
    const regularCell = svg.querySelector('rect[data-row="0"][data-col="0"]');
    if (regularCell) await user.click(regularCell);
    expect(onCell).toHaveBeenCalledTimes(1);
    expect(onCell).toHaveBeenLastCalledWith({
      timeMs: START,
      group: "gpt-4o",
      other: false,
      value: 10,
    });

    // Null value cell: row 0 (gpt-4o), col 1 (value null) -> ignored.
    const nullCell = svg.querySelector('rect[data-row="0"][data-col="1"]');
    if (nullCell) await user.click(nullCell);
    expect(onCell).toHaveBeenCalledTimes(1);

    // Other group cell: row 2 (group === null), col 0 (value 3) -> ignored.
    const otherCell = svg.querySelector('rect[data-row="2"][data-col="0"]');
    if (otherCell) await user.click(otherCell);
    expect(onCell).toHaveBeenCalledTimes(1);
  });

  it("zooms on >= 8 px mouse drag across >= 2 columns and suppresses click", () => {
    const onCell = vi.fn();
    const onZoom = vi.fn();
    const answer = makeDistributionAnswer();
    render(
      <WidgetHeatmap
        mode="distribution"
        title="Drag zoom"
        answer={answer}
        yKind="duration"
        onCell={onCell}
        onZoom={onZoom}
      />,
    );

    const svg = screen.getByRole("img", { name: "Drag zoom" });
    const col0Cell = svg.querySelector('rect[data-row="2"][data-col="0"]');
    const col2Cell = svg.querySelector('rect[data-row="2"][data-col="2"]');
    expect(col0Cell).not.toBeNull();
    expect(col2Cell).not.toBeNull();

    if (col0Cell && col2Cell) {
      fireEvent.pointerDown(col0Cell, { button: 0, clientX: 100, pointerType: "mouse" });
      fireEvent.pointerMove(col2Cell, { clientX: 140, pointerType: "mouse" });
      expect(svg.querySelector('[data-testid="heatmap-drag-selection"]')).toBeInTheDocument();
      fireEvent.pointerUp(col2Cell, { button: 0, clientX: 140, pointerType: "mouse" });
      fireEvent.click(col2Cell);
    }

    expect(onZoom).toHaveBeenCalledTimes(1);
    expect(onZoom).toHaveBeenCalledWith(START, START + 3 * BUCKET_MS);
    expect(onCell).not.toHaveBeenCalled();

    // Drag < 8 px does not zoom and allows click.
    if (col0Cell && col2Cell) {
      fireEvent.pointerDown(col0Cell, { button: 0, clientX: 100, pointerType: "mouse" });
      fireEvent.pointerMove(col2Cell, { clientX: 104, pointerType: "mouse" });
      fireEvent.pointerUp(col2Cell, { button: 0, clientX: 104, pointerType: "mouse" });
      fireEvent.click(col0Cell);
    }
    expect(onZoom).toHaveBeenCalledTimes(1);
    expect(onCell).toHaveBeenCalledTimes(1);

    // Touch drag does not zoom.
    if (col0Cell && col2Cell) {
      fireEvent.pointerDown(col0Cell, { button: 0, clientX: 100, pointerType: "touch" });
      fireEvent.pointerMove(col2Cell, { clientX: 180, pointerType: "touch" });
      fireEvent.pointerUp(col2Cell, { button: 0, clientX: 180, pointerType: "touch" });
    }
    expect(onZoom).toHaveBeenCalledTimes(1);

    // Escape cancels drag and swallows subsequent click.
    if (col0Cell && col2Cell) {
      fireEvent.pointerDown(col0Cell, { button: 0, clientX: 100, pointerType: "mouse" });
      fireEvent.pointerMove(col2Cell, { clientX: 140, pointerType: "mouse" });
      expect(svg.querySelector('[data-testid="heatmap-drag-selection"]')).toBeInTheDocument();
      fireEvent.keyDown(document, { key: "Escape" });
      expect(svg.querySelector('[data-testid="heatmap-drag-selection"]')).not.toBeInTheDocument();
      fireEvent.pointerUp(col2Cell, { button: 0, clientX: 140, pointerType: "mouse" });
      fireEvent.click(col0Cell);
    }
    expect(onZoom).toHaveBeenCalledTimes(1);
    expect(onCell).toHaveBeenCalledTimes(1);

    // Fallback coordinate mapping when dragging directly on <svg> via getBoundingClientRect.
    vi.spyOn(svg, "getBoundingClientRect").mockReturnValue({
      x: 0,
      y: 0,
      left: 0,
      top: 0,
      right: 520,
      bottom: 220,
      width: 520,
      height: 220,
      toJSON: () => ({}),
    });
    // Y_AXIS_WIDTH_DISTRIBUTION=76, plotWidth=420, 3 cols => col0 starts at 76, col2 covers ~356..496.
    fireEvent.pointerDown(svg, { button: 0, clientX: 90, pointerType: "mouse" });
    fireEvent.pointerMove(svg, { clientX: 400, pointerType: "mouse" });
    fireEvent.pointerUp(svg, { button: 0, clientX: 400, pointerType: "mouse" });
    expect(onZoom).toHaveBeenCalledTimes(2);
    expect(onZoom).toHaveBeenLastCalledWith(START, START + 3 * BUCKET_MS);

    // >= 8 px drag inside a single column does not zoom.
    fireEvent.pointerDown(svg, { button: 0, clientX: 80, pointerType: "mouse" });
    fireEvent.pointerMove(svg, { clientX: 100, pointerType: "mouse" });
    fireEvent.pointerUp(svg, { button: 0, clientX: 100, pointerType: "mouse" });
    expect(onZoom).toHaveBeenCalledTimes(2);
  });

  it("does not drop cells on wide sparse ranges exceeding 10,000 buckets and ignores undefined matrix group", async () => {
    const user = userEvent.setup();
    const onCell = vi.fn();
    const wideEnd = START + 20_000 * BUCKET_MS;
    const wideAnswer = makeDistributionAnswer({
      cells: [
        { time: iso(START), bin: 0, count: 2 },
        { time: iso(wideEnd), bin: 2, count: 5 },
      ],
    });
    const { rerender } = render(
      <WidgetHeatmap
        mode="distribution"
        title="Wide sparse"
        answer={wideAnswer}
        yKind="duration"
      />,
    );
    const wideSvg = screen.getByRole("img", { name: "Wide sparse" });
    // Only the 2 populated timestamps exist (3 bins × 2 cols = 6 cells).
    expect(wideSvg.querySelectorAll("rect[data-row][data-col]")).toHaveLength(6);

    const undefinedGroupPlot: SeriesPlot = {
      bucketMs: BUCKET_MS,
      columns: [
        { key: "m0", label: "Traces", kind: "count", color: "var(--chart-1)", group: undefined },
      ],
      rows: [{ time: START, m0: 10 }],
    };
    rerender(
      <WidgetHeatmap
        mode="matrix"
        title="Ungrouped matrix"
        plot={undefinedGroupPlot}
        bucketNs={BUCKET_NS}
        onCell={onCell}
      />,
    );
    const cell = screen
      .getByRole("img", { name: "Ungrouped matrix" })
      .querySelector('rect[data-row="0"][data-col="0"]');
    if (cell) await user.click(cell);
    expect(onCell).not.toHaveBeenCalled();
  });

  it("supports 2D keyboard navigation, live announcement, tooltip with full label, and Enter activation", async () => {
    const user = userEvent.setup();
    const onCell = vi.fn();
    const plot = makeMatrixPlot();
    render(
      <WidgetHeatmap
        mode="matrix"
        title="Keyboard matrix"
        plot={plot}
        bucketNs={BUCKET_NS}
        onCell={onCell}
      />,
    );

    const group = screen.getByRole("group", { name: "Keyboard matrix" });
    group.focus();

    // ArrowRight moves to (row 0, col 0) -> ArrowDown moves to (row 1, col 0: claude-sonnet-4-very-long-name, value 0).
    await user.keyboard("{ArrowRight}{ArrowDown}");

    const tooltip = screen.getByRole("tooltip");
    expect(within(tooltip).getByText("claude-sonnet-4-very-long-name")).toBeInTheDocument();
    expect(within(tooltip).getByText("0")).toBeInTheDocument();

    const live = group.querySelector('[aria-live="polite"]');
    expect(live?.textContent).toContain("claude-sonnet-4-very-long-name");
    expect(live?.textContent).toContain("0");

    await user.keyboard("{Enter}");
    expect(onCell).toHaveBeenCalledTimes(1);
    expect(onCell).toHaveBeenCalledWith({
      timeMs: START,
      group: "claude-sonnet-4-very-long-name",
      other: false,
      value: 0,
    });

    // Escape clears focus cursor and tooltip.
    await user.keyboard("{Escape}");
    expect(screen.queryByRole("tooltip")).not.toBeInTheDocument();
    expect(live?.textContent).toBe("");
  });

  it("attaches ResizeObserver cleanly when transitioning empty -> populated and responds to LayoutKey", () => {
    const observeSpy = vi.fn();
    const disconnectSpy = vi.fn();
    vi.stubGlobal(
      "ResizeObserver",
      class extends FixedSizeObserver {
        constructor(callback: ResizeObserverCallback) {
          super(callback, 640, 240);
        }
        override observe(target: Element): void {
          observeSpy(target);
          super.observe(target);
        }
        override disconnect(): void {
          disconnectSpy();
        }
      },
    );

    try {
      const emptyAnswer = makeDistributionAnswer({ y_edges: [], cells: [] });
      const populatedAnswer = makeDistributionAnswer();

      const { rerender } = render(
        <LayoutKey.Provider value="k1">
          <WidgetHeatmap
            mode="distribution"
            title="Resize test"
            answer={emptyAnswer}
            yKind="duration"
          />
        </LayoutKey.Provider>,
      );
      expect(screen.getByText("No data in this range.")).toBeInTheDocument();
      expect(observeSpy).toHaveBeenCalledTimes(0);

      rerender(
        <LayoutKey.Provider value="k1">
          <WidgetHeatmap
            mode="distribution"
            title="Resize test"
            answer={populatedAnswer}
            yKind="duration"
          />
        </LayoutKey.Provider>,
      );
      expect(observeSpy).toHaveBeenCalledTimes(1);
      const svg = screen.getByRole("img", { name: "Resize test" });
      expect(svg).toHaveAttribute("width", "640");
      expect(svg).toHaveAttribute("height", "240");

      rerender(
        <LayoutKey.Provider value="k2">
          <WidgetHeatmap
            mode="distribution"
            title="Resize test"
            answer={populatedAnswer}
            yKind="duration"
          />
        </LayoutKey.Provider>,
      );
      expect(screen.getByRole("img", { name: "Resize test" })).toHaveAttribute("width", "640");

      rerender(
        <LayoutKey.Provider value="k2">
          <WidgetHeatmap
            mode="distribution"
            title="Resize test"
            answer={emptyAnswer}
            yKind="duration"
          />
        </LayoutKey.Provider>,
      );
      expect(screen.getByText("No data in this range.")).toBeInTheDocument();
      expect(disconnectSpy).toHaveBeenCalled();

      rerender(
        <LayoutKey.Provider value="k2">
          <WidgetHeatmap
            mode="distribution"
            title="Resize test"
            answer={populatedAnswer}
            yKind="duration"
          />
        </LayoutKey.Provider>,
      );
      expect(observeSpy).toHaveBeenCalledTimes(2);
    } finally {
      vi.unstubAllGlobals();
    }
  });
});
