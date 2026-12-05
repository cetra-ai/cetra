import { render, screen, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { describe, expect, it, vi } from "vitest";
import type { TablePlot } from "@/lib/dashboards/plot";
import { formatSignedDelta, RadarTooltip, truncateSpokeLabel, WidgetRadar } from "./widget-radar";

function makePlot(
  rows: TablePlot["rows"],
  column: TablePlot["columns"][number] = { label: "Avg score", kind: "score" },
): TablePlot {
  return { columns: [column], rows };
}

describe("WidgetRadar", () => {
  it("renders a 5-spoke radar chart with current polygon and formatted spoke labels", () => {
    const longSpoke = "extremely_long_evaluation_criterion_label";
    const plot = makePlot([
      { group: "accuracy", other: false, values: [0.92] },
      { group: "relevance", other: false, values: [0.84] },
      { group: "coherence", other: false, values: [0.78] },
      { group: "conciseness", other: false, values: [0.71] },
      { group: longSpoke, other: false, values: [0.88] },
    ]);

    const { container } = render(<WidgetRadar title="Eval quality" plot={plot} compare={false} />);

    expect(screen.getByRole("figure", { name: "Eval quality" })).toBeInTheDocument();
    expect(container.querySelectorAll(".recharts-radar-polygon")).toHaveLength(1);

    const angleTicks = [...container.querySelectorAll(".recharts-polar-angle-axis-tick-value")].map(
      (node) => node.textContent,
    );
    expect(angleTicks).toContain("accuracy");
    expect(angleTicks).toContain(truncateSpokeLabel(longSpoke));
    expect(angleTicks).not.toContain(longSpoke);

    const spokeList = screen.getByRole("list", { name: "Spokes" });
    expect(within(spokeList).getByText(longSpoke)).toBeInTheDocument();
  });

  it("renders both Current and Previous polygons when compare is true and previous values exist", () => {
    const plot = makePlot([
      { group: "accuracy", other: false, values: [0.9], previous: [0.8] },
      { group: "relevance", other: false, values: [0.85], previous: [0.82] },
      { group: "coherence", other: false, values: [0.75], previous: [null] },
      { group: "safety", other: false, values: [0.95], previous: [0.9] },
    ]);

    const { container } = render(
      <WidgetRadar title="Eval comparison" plot={plot} compare={true} />,
    );

    expect(container.querySelectorAll(".recharts-radar-polygon")).toHaveLength(2);
    expect(screen.getByText("Current")).toBeInTheDocument();
    expect(screen.getByText("Previous")).toBeInTheDocument();
  });

  it("omits the Previous polygon when previous is absent or all null", () => {
    const withoutPrevious = makePlot([
      { group: "accuracy", other: false, values: [0.9] },
      { group: "relevance", other: false, values: [0.85] },
      { group: "coherence", other: false, values: [0.75] },
    ]);

    const { container, rerender } = render(
      <WidgetRadar title="No previous" plot={withoutPrevious} compare={true} />,
    );
    expect(container.querySelectorAll(".recharts-radar-polygon")).toHaveLength(1);
    expect(screen.queryByText("Previous")).not.toBeInTheDocument();

    const allNullPrevious = makePlot([
      { group: "accuracy", other: false, values: [0.9], previous: [null] },
      { group: "relevance", other: false, values: [0.85], previous: [null] },
      { group: "coherence", other: false, values: [0.75], previous: [null] },
    ]);

    rerender(<WidgetRadar title="Null previous" plot={allNullPrevious} compare={true} />);
    expect(container.querySelectorAll(".recharts-radar-polygon")).toHaveLength(1);
    expect(screen.queryByText("Previous")).not.toBeInTheDocument();
  });

  it("renders the fallback message when fewer than 3 valid groups remain", () => {
    const plot = makePlot([
      { group: "accuracy", other: false, values: [0.9] },
      { group: "relevance", other: false, values: [0.8] },
      { group: null, other: true, values: [0.5] },
      { group: "missing", other: false, values: [null] },
      { group: null, other: false, values: [0.7] },
    ]);

    const { container } = render(
      <WidgetRadar title="Too few groups" plot={plot} compare={false} />,
    );

    expect(screen.getByText("Needs at least 3 groups to draw a radar chart.")).toBeInTheDocument();
    expect(container.querySelectorAll(".recharts-radar-polygon")).toHaveLength(0);
  });

  it("handles [0, 1] score values and negative values without throwing", () => {
    const scorePlot = makePlot([
      { group: "a", other: false, values: [0.2] },
      { group: "b", other: false, values: [0.6] },
      { group: "c", other: false, values: [0.9] },
    ]);

    const { container, rerender } = render(
      <WidgetRadar title="Unit scores" plot={scorePlot} compare={false} />,
    );
    expect(container.querySelectorAll(".recharts-radar-polygon")).toHaveLength(1);
    const unitRadiusTicks = [
      ...container.querySelectorAll(".recharts-polar-radius-axis-tick-value"),
    ].map((node) => node.textContent);
    expect(unitRadiusTicks).toContain("0");
    expect(unitRadiusTicks).toContain("1");

    const negativePlot = makePlot(
      [
        { group: "a", other: false, values: [-10] },
        { group: "b", other: false, values: [-5] },
        { group: "c", other: false, values: [-2] },
      ],
      { label: "Signed score", kind: "number" },
    );

    rerender(<WidgetRadar title="Negative scores" plot={negativePlot} compare={false} />);
    expect(container.querySelectorAll(".recharts-radar-polygon")).toHaveLength(1);

    const mixedPlot = makePlot(
      [
        { group: "a", other: false, values: [-4] },
        { group: "b", other: false, values: [12] },
        { group: "c", other: false, values: [30] },
      ],
      { label: "Net metric", kind: "number" },
    );

    rerender(<WidgetRadar title="Mixed scores" plot={mixedPlot} compare={false} />);
    expect(container.querySelectorAll(".recharts-radar-polygon")).toHaveLength(1);
  });

  it("invokes onGroup when clicking a spoke button and renders non-interactive labels when omitted", async () => {
    const user = userEvent.setup();
    const onGroup = vi.fn();
    const plot = makePlot([
      { group: "accuracy", other: false, values: [0.9] },
      { group: "relevance", other: false, values: [0.8] },
      { group: "coherence", other: false, values: [0.7] },
    ]);

    const { rerender } = render(
      <WidgetRadar title="Interactive spokes" plot={plot} compare={false} onGroup={onGroup} />,
    );

    await user.click(screen.getByRole("button", { name: "accuracy" }));
    expect(onGroup).toHaveBeenCalledTimes(1);
    expect(onGroup).toHaveBeenCalledWith("accuracy");

    rerender(<WidgetRadar title="Read-only spokes" plot={plot} compare={false} />);
    expect(screen.queryAllByRole("button")).toHaveLength(0);
    const spokeList = screen.getByRole("list", { name: "Spokes" });
    expect(within(spokeList).getByText("accuracy")).toBeInTheDocument();
  });

  it("formats signed duration deltas safely and renders full labels in the tooltip", () => {
    expect(formatSignedDelta("duration", 50_000_000)).toBe("+50ms");
    expect(formatSignedDelta("duration", -50_000_000)).toBe("−50ms");
    expect(formatSignedDelta("duration", 0)).toBe("0ms");
    expect(formatSignedDelta("score", -0.15)).toBe("−0.15");

    const fullLabel = "extremely_long_evaluation_criterion_label";
    render(
      <RadarTooltip
        active={true}
        payload={[{ payload: { group: fullLabel, current: 150_000_000, previous: 200_000_000 } }]}
        kind="duration"
        measureLabel="p95 duration"
        compare={true}
      />,
    );

    expect(screen.getByText(fullLabel)).toBeInTheDocument();
    expect(screen.getByText("150ms")).toBeInTheDocument();
    expect(screen.getByText("200ms")).toBeInTheDocument();
    expect(screen.getByText("−50ms")).toBeInTheDocument();
  });
});
