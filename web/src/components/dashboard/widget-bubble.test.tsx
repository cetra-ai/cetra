import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";
import type { TablePlot } from "@/lib/dashboards/plot";
import { PALETTE } from "@/lib/metrics";
import { WidgetBubble } from "./widget-bubble";

const colorOf = (_group: string | null | undefined, other: boolean, index: number) =>
  other ? "var(--muted-foreground)" : (PALETTE[index % PALETTE.length] ?? PALETTE[0]);

describe("WidgetBubble", () => {
  it("renders a 3-measure scatter plot with X/Y axis labels and legend entries", () => {
    const plot: TablePlot = {
      columns: [
        { label: "Cost", kind: "cost" },
        { label: "Latency", kind: "duration" },
        { label: "Calls", kind: "count" },
      ],
      rows: [
        { group: "gpt-4o", other: false, values: [12.5, 450_000_000, 1200] },
        { group: "claude-sonnet", other: false, values: [8.0, 320_000_000, 800] },
      ],
    };

    const { container } = render(
      <WidgetBubble title="Cost vs Latency" plot={plot} colorOf={colorOf} />,
    );

    expect(screen.getByRole("figure", { name: "Cost vs Latency" })).toBeInTheDocument();
    expect(
      container.querySelectorAll(".recharts-xAxis .recharts-cartesian-axis-tick").length,
    ).toBeGreaterThan(0);
    expect(
      container.querySelectorAll(".recharts-yAxis .recharts-cartesian-axis-tick").length,
    ).toBeGreaterThan(0);
    expect(container.querySelectorAll(".recharts-scatter-symbol")).toHaveLength(2);
    expect(screen.getByText("gpt-4o")).toBeInTheDocument();
    expect(screen.getByText("claude-sonnet")).toBeInTheDocument();
  });

  it("renders a 2-measure scatter plot with uniform bubble size without throwing", () => {
    const plot: TablePlot = {
      columns: [
        { label: "Cost", kind: "cost" },
        { label: "Latency", kind: "duration" },
      ],
      rows: [
        { group: "gpt-4o", other: false, values: [4, 200_000_000] },
        { group: "claude-haiku", other: false, values: [1, 100_000_000] },
      ],
    };

    const { container } = render(<WidgetBubble title="2D Scatter" plot={plot} colorOf={colorOf} />);

    const symbols = [...container.querySelectorAll(".recharts-scatter-symbol path")];
    expect(symbols).toHaveLength(2);
    const paths = symbols.map((el) => el.getAttribute("d"));
    expect(paths[0]).toBeTruthy();
    expect(paths[0]).toBe(paths[1]);
  });

  it("skips rows with null X or Y, clamps negative/null Z to minimum radius, and shows empty state when no valid points remain", () => {
    const plotWithMixedRows: TablePlot = {
      columns: [
        { label: "Score", kind: "score" },
        { label: "Tokens", kind: "count" },
        { label: "Delta", kind: "number" },
      ],
      rows: [
        { group: "missing-x", other: false, values: [null, 100, 50] },
        { group: "missing-y", other: false, values: [0.5, null, 50] },
        { group: "neg-z", other: false, values: [0.2, 50, -25] },
        { group: "null-z", other: false, values: [0.4, 80, null] },
        { group: "large-z", other: false, values: [0.8, 120, 500] },
      ],
    };

    const { container, unmount } = render(
      <WidgetBubble title="Filtered Scatter" plot={plotWithMixedRows} colorOf={colorOf} />,
    );

    expect(screen.queryByText("missing-x")).not.toBeInTheDocument();
    expect(screen.queryByText("missing-y")).not.toBeInTheDocument();
    expect(screen.getByText("neg-z")).toBeInTheDocument();
    expect(screen.getByText("null-z")).toBeInTheDocument();
    expect(screen.getByText("large-z")).toBeInTheDocument();

    const symbols = [...container.querySelectorAll(".recharts-scatter-symbol path")];
    expect(symbols).toHaveLength(3);
    // Negative and null Z both clamp to 0 and therefore share the exact minimum symbol path.
    expect(symbols[0]?.getAttribute("d")).toBe(symbols[1]?.getAttribute("d"));
    expect(symbols[2]?.getAttribute("d")).not.toBe(symbols[0]?.getAttribute("d"));

    unmount();

    const allInvalidPlot: TablePlot = {
      columns: [
        { label: "Cost", kind: "cost" },
        { label: "Latency", kind: "duration" },
      ],
      rows: [
        { group: "a", other: false, values: [null, 10] },
        { group: "b", other: false, values: [5, null] },
      ],
    };

    render(<WidgetBubble title="Empty Scatter" plot={allInvalidPlot} colorOf={colorOf} />);
    expect(screen.getByText("No data in this range.")).toBeInTheDocument();
  });

  it("handles negative X and Y values using auto domain without throwing", () => {
    const plot: TablePlot = {
      columns: [
        { label: "Delta X", kind: "score" },
        { label: "Delta Y", kind: "number" },
      ],
      rows: [
        { group: "g1", other: false, values: [-0.5, -10] },
        { group: "g2", other: false, values: [0.8, 25] },
      ],
    };

    const { container } = render(
      <WidgetBubble title="Negative Values" plot={plot} colorOf={colorOf} />,
    );
    expect(container.querySelectorAll(".recharts-scatter-symbol")).toHaveLength(2);
  });

  it("invokes onGroup when clicking a non-other legend button or bubble, and ignores other: true", () => {
    const onGroup = vi.fn();
    const plot: TablePlot = {
      columns: [
        { label: "Cost", kind: "cost" },
        { label: "Latency", kind: "duration" },
      ],
      rows: [
        { group: "gpt-4o", other: false, values: [10, 400_000_000] },
        { group: null, other: true, values: [2, 150_000_000] },
      ],
    };

    const { container, rerender } = render(
      <WidgetBubble title="Drill-down" plot={plot} colorOf={colorOf} onGroup={onGroup} />,
    );

    const gptButton = screen.getByRole("button", { name: "gpt-4o" });
    fireEvent.click(gptButton);
    expect(onGroup).toHaveBeenCalledTimes(1);
    expect(onGroup).toHaveBeenCalledWith("gpt-4o");

    expect(screen.queryByRole("button", { name: "Other" })).not.toBeInTheDocument();
    fireEvent.click(screen.getByText("Other"));
    expect(onGroup).toHaveBeenCalledTimes(1);

    const symbols = container.querySelectorAll(".recharts-scatter-symbol");
    expect(symbols).toHaveLength(2);
    if (symbols[0]) {
      fireEvent.click(symbols[0]);
    }
    expect(onGroup).toHaveBeenCalledTimes(2);
    expect(onGroup).toHaveBeenLastCalledWith("gpt-4o");

    if (symbols[1]) {
      fireEvent.click(symbols[1]);
    }
    expect(onGroup).toHaveBeenCalledTimes(2);

    rerender(<WidgetBubble title="Drill-down" plot={plot} colorOf={colorOf} />);
    expect(screen.queryByRole("button", { name: "gpt-4o" })).not.toBeInTheDocument();
  });

  it("shows empty state when fewer than 2 columns are present and preserves rawZ in tooltip", async () => {
    const oneColPlot: TablePlot = {
      columns: [{ label: "Cost", kind: "cost" }],
      rows: [{ group: "gpt-4o", other: false, values: [10] }],
    };
    const { unmount } = render(
      <WidgetBubble title="Too few columns" plot={oneColPlot} colorOf={colorOf} />,
    );
    expect(screen.getByText("No data in this range.")).toBeInTheDocument();
    unmount();

    const plot: TablePlot = {
      columns: [
        { label: "Cost", kind: "cost" },
        { label: "Latency", kind: "duration" },
        { label: "Score Delta", kind: "number" },
      ],
      rows: [{ group: "neg-group", other: false, values: [5, 100_000_000, -12.5] }],
    };
    const { container } = render(
      <WidgetBubble title="Raw Z Tooltip" plot={plot} colorOf={colorOf} />,
    );
    const symbol = container.querySelector(".recharts-scatter-symbol");
    expect(symbol).not.toBeNull();
    if (symbol) {
      fireEvent.mouseOver(symbol);
    }
    await waitFor(() => {
      expect(screen.getByText("Score Delta")).toBeInTheDocument();
    });
    expect(screen.getByText("-12.5")).toBeInTheDocument();
  });
});
