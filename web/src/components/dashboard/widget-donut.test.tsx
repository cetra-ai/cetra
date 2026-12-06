import { fireEvent, render, screen, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { describe, expect, it, vi } from "vitest";
import type { TablePlot } from "@/lib/dashboards/plot";
import { WidgetDonut } from "./widget-donut";

const PALETTE = ["var(--chart-1)", "var(--chart-2)", "var(--chart-3)"];
const colorOf = (_group: string | null | undefined, other: boolean, index: number) =>
  other ? "var(--muted-foreground)" : (PALETTE[index % PALETTE.length] ?? "var(--chart-1)");

const SAMPLE_PLOT: TablePlot = {
  columns: [{ label: "Traces", kind: "count" }],
  rows: [
    { group: "gpt-4o", other: false, values: [600] },
    { group: "claude-3-5-sonnet", other: false, values: [300] },
    { group: null, other: true, values: [100] },
  ],
};

describe("WidgetDonut", () => {
  it("renders total sum in the center KPI by default and lists every positive slice with value and share %", () => {
    render(<WidgetDonut title="Traces by model" plot={SAMPLE_PLOT} colorOf={colorOf} />);

    const figure = screen.getByRole("figure", { name: "Traces by model" });
    expect(figure).toBeInTheDocument();
    expect(within(figure).getByText("1,000")).toBeInTheDocument();
    expect(within(figure).getByText("Total")).toBeInTheDocument();
    expect(within(figure).queryAllByRole("button")).toHaveLength(0);

    const list = within(figure).getByRole("list");
    const items = within(list).getAllByRole("listitem");
    expect(items).toHaveLength(3);

    expect(within(items[0] as HTMLElement).getByText("gpt-4o")).toBeInTheDocument();
    expect(within(items[0] as HTMLElement).getByText("600")).toBeInTheDocument();
    expect(within(items[0] as HTMLElement).getByText("60.0%")).toBeInTheDocument();

    expect(within(items[1] as HTMLElement).getByText("claude-3-5-sonnet")).toBeInTheDocument();
    expect(within(items[1] as HTMLElement).getByText("300")).toBeInTheDocument();
    expect(within(items[1] as HTMLElement).getByText("30.0%")).toBeInTheDocument();

    expect(within(items[2] as HTMLElement).getByText("Other")).toBeInTheDocument();
    expect(within(items[2] as HTMLElement).getByText("100")).toBeInTheDocument();
    expect(within(items[2] as HTMLElement).getByText("10.0%")).toBeInTheDocument();
  });

  it("pivots the center KPI on hover and focus of a legend item and resets to Total on leave/blur", async () => {
    const user = userEvent.setup();
    const onGroup = vi.fn();
    const { container } = render(
      <WidgetDonut
        title="Cost by model"
        plot={{
          columns: [{ label: "Cost", kind: "cost" }],
          rows: [
            { group: "gpt-4o", other: false, values: [12.5] },
            { group: "haiku", other: false, values: [2.5] },
            { group: null, other: true, values: [5] },
          ],
        }}
        colorOf={colorOf}
        onGroup={onGroup}
      />,
    );

    const figure = screen.getByRole("figure", { name: "Cost by model" });
    expect(within(figure).getByText("$20.00")).toBeInTheDocument();
    expect(within(figure).getByText("Total")).toBeInTheDocument();

    const gptButton = screen.getByRole("button", { name: /gpt-4o/ });
    await user.hover(gptButton);
    expect(within(figure).queryByText("Total")).not.toBeInTheDocument();
    expect(within(figure).getAllByText("$12.50")).toHaveLength(2);
    expect(within(figure).getAllByText("gpt-4o")).toHaveLength(2);

    const sectorOpacities = [...container.querySelectorAll(".recharts-pie-sector path")].map((el) =>
      el.getAttribute("fill-opacity"),
    );
    expect(sectorOpacities).toEqual(["1", "0.3", "0.3"]);

    await user.unhover(gptButton);
    expect(within(figure).getByText("$20.00")).toBeInTheDocument();
    expect(within(figure).getByText("Total")).toBeInTheDocument();

    const otherRow = within(figure).getByText("Other").closest("[tabindex='0']");
    expect(otherRow).not.toBeNull();
    fireEvent.focus(otherRow as Element);
    expect(within(figure).queryByText("Total")).not.toBeInTheDocument();
    expect(within(figure).getAllByText("$5.00")).toHaveLength(2);
    expect(within(figure).getAllByText("Other")).toHaveLength(2);

    fireEvent.blur(otherRow as Element);
    expect(within(figure).getByText("$20.00")).toBeInTheDocument();
    expect(within(figure).getByText("Total")).toBeInTheDocument();
  });

  it("omits 0, negative, and null rows and shows empty state when no positive values remain", () => {
    const mixedPlot: TablePlot = {
      columns: [{ label: "Traces", kind: "count" }],
      rows: [
        { group: "active", other: false, values: [40] },
        { group: "zero", other: false, values: [0] },
        { group: "negative", other: false, values: [-5] },
        { group: "missing", other: false, values: [null] },
        { group: "nan", other: false, values: [Number.NaN] },
      ],
    };

    const { rerender } = render(
      <WidgetDonut title="Filtered donut" plot={mixedPlot} colorOf={colorOf} />,
    );

    expect(screen.getByText("100.0%")).toBeInTheDocument();
    expect(screen.getAllByText("40")).toHaveLength(2);
    expect(screen.queryByText("zero")).not.toBeInTheDocument();
    expect(screen.queryByText("negative")).not.toBeInTheDocument();
    expect(screen.queryByText("missing")).not.toBeInTheDocument();
    expect(screen.queryByText("nan")).not.toBeInTheDocument();

    rerender(
      <WidgetDonut
        title="Empty donut"
        plot={{
          columns: [{ label: "Traces", kind: "count" }],
          rows: [
            { group: "zero", other: false, values: [0] },
            { group: "negative", other: false, values: [-1] },
            { group: "missing", other: false, values: [null] },
          ],
        }}
        colorOf={colorOf}
      />,
    );

    expect(screen.getByText("No positive values in this range.")).toBeInTheDocument();
    expect(screen.queryByRole("list")).not.toBeInTheDocument();
  });

  it("invokes onGroup when clicking a non-other slice or legend item, and ignores other: true", async () => {
    const user = userEvent.setup();
    const onGroup = vi.fn();
    const { container } = render(
      <WidgetDonut title="Model clicks" plot={SAMPLE_PLOT} colorOf={colorOf} onGroup={onGroup} />,
    );

    await user.click(screen.getByRole("button", { name: /claude-3-5-sonnet/ }));
    expect(onGroup).toHaveBeenCalledTimes(1);
    expect(onGroup).toHaveBeenCalledWith("claude-3-5-sonnet");

    const otherRow = screen.getByText("Other").closest("[tabindex='0']");
    expect(otherRow).not.toBeNull();
    expect(otherRow?.tagName).toBe("DIV");
    await user.click(otherRow as Element);
    expect(onGroup).toHaveBeenCalledTimes(1);

    const sectors = container.querySelectorAll(".recharts-pie-sector");
    expect(sectors.length).toBe(3);
    fireEvent.click(sectors[0] as Element);
    expect(onGroup).toHaveBeenCalledTimes(2);
    expect(onGroup).toHaveBeenLastCalledWith("gpt-4o");

    fireEvent.click(sectors[2] as Element);
    expect(onGroup).toHaveBeenCalledTimes(2);
  });
});
