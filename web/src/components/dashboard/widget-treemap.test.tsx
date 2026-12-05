import { fireEvent, render, screen, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { describe, expect, it, vi } from "vitest";
import { LayoutKey } from "@/components/charts/layout-key";
import type { TablePlot } from "@/lib/dashboards/plot";
import { PALETTE } from "@/lib/metrics";
import { squarify, type TreemapInput, WidgetTreemap } from "./widget-treemap";

const colorOf = (_group: string | null | undefined, other: boolean, index: number) =>
  other ? "var(--muted-foreground)" : (PALETTE[index % PALETTE.length] ?? PALETTE[0]);

function makeItem(group: string, value: number, index: number, total: number): TreemapInput {
  return {
    row: { group, other: false, values: [value] },
    value,
    index,
    share: value / total,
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

describe("squarify", () => {
  it("partitions the rectangle exactly with positive non-overlapping tiles inside bounds", () => {
    const cases: Array<{ x: number; y: number; w: number; h: number; values: number[] }> = [
      { x: 0, y: 0, w: 520, h: 220, values: [600, 300, 150, 80, 40, 20, 10] },
      { x: 10, y: 20, w: 200, h: 420, values: [500, 250, 125, 60, 30, 15] },
      { x: 0, y: 0, w: 400, h: 200, values: [100] },
    ];

    for (const testCase of cases) {
      const total = testCase.values.reduce((sum, value) => sum + value, 0);
      const items = testCase.values.map((value, index) =>
        makeItem(`g-${index}`, value, index, total),
      );
      const tiles = squarify(items, testCase.x, testCase.y, testCase.w, testCase.h);
      expect(tiles).toHaveLength(testCase.values.length);

      let areaSum = 0;
      for (let i = 0; i < tiles.length; i += 1) {
        const tile = tiles[i];
        expect(tile).toBeDefined();
        if (!tile) continue;
        expect(tile.w).toBeGreaterThan(0);
        expect(tile.h).toBeGreaterThan(0);
        expect(tile.x).toBeGreaterThanOrEqual(testCase.x - 1e-6);
        expect(tile.y).toBeGreaterThanOrEqual(testCase.y - 1e-6);
        expect(tile.x + tile.w).toBeLessThanOrEqual(testCase.x + testCase.w + 1e-6);
        expect(tile.y + tile.h).toBeLessThanOrEqual(testCase.y + testCase.h + 1e-6);
        areaSum += tile.w * tile.h;

        for (let j = i + 1; j < tiles.length; j += 1) {
          const other = tiles[j];
          if (!other) continue;
          const disjoint =
            tile.x + tile.w <= other.x + 1e-6 ||
            other.x + other.w <= tile.x + 1e-6 ||
            tile.y + tile.h <= other.y + 1e-6 ||
            other.y + other.h <= tile.y + 1e-6;
          expect(disjoint).toBe(true);
        }
      }
      expect(areaSum).toBeCloseTo(testCase.w * testCase.h, 6);
    }
  });

  it("returns an empty list for empty inputs or non-positive bounds", () => {
    const items = [makeItem("a", 10, 0, 10)];
    expect(squarify([], 0, 0, 500, 200)).toEqual([]);
    expect(squarify(items, 0, 0, 0, 200)).toEqual([]);
    expect(squarify(items, 0, 0, 500, -10)).toEqual([]);
  });
});

describe("WidgetTreemap", () => {
  it("renders positive rows, omits 0, negative and null rows, and shows empty state when none remain", () => {
    const plot: TablePlot = {
      columns: [{ label: "Cost", kind: "cost" }],
      rows: [
        { group: "gpt-4o", other: false, values: [120] },
        { group: "claude-sonnet", other: false, values: [80] },
        { group: "zero-model", other: false, values: [0] },
        { group: "negative-model", other: false, values: [-5] },
        { group: "null-model", other: false, values: [null] },
      ],
    };
    const { rerender } = render(
      <WidgetTreemap title="Spend by model" plot={plot} colorOf={colorOf} />,
    );

    const figure = screen.getByRole("figure", { name: "Spend by model" });
    expect(within(figure).getByText("gpt-4o")).toBeInTheDocument();
    expect(within(figure).getByText("claude-sonnet")).toBeInTheDocument();
    expect(within(figure).getByText("60.0%")).toBeInTheDocument();
    expect(within(figure).getByText("40.0%")).toBeInTheDocument();
    expect(within(figure).queryByText("zero-model")).not.toBeInTheDocument();
    expect(within(figure).queryByText("negative-model")).not.toBeInTheDocument();
    expect(within(figure).queryByText("null-model")).not.toBeInTheDocument();

    const emptyPlot: TablePlot = {
      columns: [{ label: "Cost", kind: "cost" }],
      rows: [
        { group: "zero-model", other: false, values: [0] },
        { group: "negative-model", other: false, values: [-1] },
        { group: "null-model", other: false, values: [null] },
      ],
    };
    rerender(<WidgetTreemap title="Spend by model" plot={emptyPlot} colorOf={colorOf} />);
    expect(screen.getByText("No positive values in this range.")).toBeInTheDocument();
  });

  it("displays optional secondary measure in tile and hover/focus tooltip when present", () => {
    const plot: TablePlot = {
      columns: [
        { label: "Cost", kind: "cost" },
        { label: "Traces", kind: "count" },
      ],
      rows: [
        { group: "gpt-4o", other: false, values: [300, 1250] },
        { group: "gpt-4o-mini", other: false, values: [100, 4000] },
      ],
    };
    render(<WidgetTreemap title="Spend and volume" plot={plot} colorOf={colorOf} />);

    expect(screen.getByText(/1,250 Traces/)).toBeInTheDocument();
    const tile = screen.getByLabelText(/gpt-4o:/);
    fireEvent.focus(tile);

    const tooltip = screen.getByRole("tooltip");
    expect(within(tooltip).getByText("gpt-4o")).toBeInTheDocument();
    expect(within(tooltip).getByText("$300.00")).toBeInTheDocument();
    expect(within(tooltip).getByText("75.0%")).toBeInTheDocument();
    expect(within(tooltip).getByText("Traces")).toBeInTheDocument();
    expect(within(tooltip).getByText("1,250")).toBeInTheDocument();

    fireEvent.blur(tile);
    expect(screen.queryByRole("tooltip")).not.toBeInTheDocument();
  });

  it("invokes onGroup for regular tiles and not for other tiles", async () => {
    const user = userEvent.setup();
    const onGroup = vi.fn();
    const plot: TablePlot = {
      columns: [{ label: "Traces", kind: "count" }],
      rows: [
        { group: "gpt-4o", other: false, values: [60] },
        { group: null, other: true, values: [40] },
      ],
    };
    render(
      <WidgetTreemap title="Traces by model" plot={plot} colorOf={colorOf} onGroup={onGroup} />,
    );

    const regularButton = screen.getByRole("button", { name: /^gpt-4o:/ });
    await user.click(regularButton);
    expect(onGroup).toHaveBeenCalledTimes(1);
    expect(onGroup).toHaveBeenCalledWith("gpt-4o");

    const otherTile = screen.getByLabelText(/^Other:/);
    expect(otherTile.tagName).toBe("DIV");
    expect(otherTile).toHaveAttribute("tabindex", "0");
    await user.click(otherTile);
    expect(onGroup).toHaveBeenCalledTimes(1);
  });

  it("measures container changes via ResizeObserver and LayoutKey", () => {
    vi.stubGlobal(
      "ResizeObserver",
      class extends FixedSizeObserver {
        constructor(callback: ResizeObserverCallback) {
          super(callback, 640, 240);
        }
      },
    );
    try {
      const plot: TablePlot = {
        columns: [{ label: "Traces", kind: "count" }],
        rows: [{ group: "gpt-4o", other: false, values: [100] }],
      };
      const { container, rerender } = render(
        <LayoutKey.Provider value="k1">
          <WidgetTreemap title="Measured" plot={plot} colorOf={colorOf} />
        </LayoutKey.Provider>,
      );
      const wrapper = container.querySelector("figure > div");
      expect(wrapper).toHaveStyle({ width: "640px", height: "240px" });

      rerender(
        <LayoutKey.Provider value="k2">
          <WidgetTreemap title="Measured" plot={plot} colorOf={colorOf} />
        </LayoutKey.Provider>,
      );
      expect(container.querySelector("figure > div")).toHaveStyle({
        width: "640px",
        height: "240px",
      });
    } finally {
      vi.unstubAllGlobals();
    }
  });
});
