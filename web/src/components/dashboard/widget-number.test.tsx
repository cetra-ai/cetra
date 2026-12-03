import { render, screen } from "@testing-library/react";
import { describe, expect, it } from "vitest";
import { TooltipProvider } from "@/components/ui/tooltip";
import { WidgetNumber } from "./widget-number";

describe("WidgetNumber", () => {
  it("wraps the change badge under the value when they do not fit side by side", () => {
    render(
      <TooltipProvider>
        <WidgetNumber
          label="Tokens: 1,644,679"
          kind="count"
          value={1_644_679}
          previous={1_200_000}
          tone="neutral"
        />
      </TooltipProvider>,
    );
    const valueEl = screen.getByText("1,644,679");
    expect(valueEl).toHaveClass("font-mono", "text-heading", "font-semibold", "tabular-nums");
    const badge = screen.getByText(/%$/);
    expect(badge).toBeInTheDocument();
    expect(badge).toHaveClass("rounded-full", "bg-muted", "font-mono");
    expect(badge.className).not.toMatch(/truncate|overflow-hidden|whitespace-nowrap/);
    const trigger = screen.getByRole("button");
    expect(trigger.className).toContain("flex-wrap");
    expect(trigger).toContainElement(badge);
  });

  it("renders toned pill deltas and a gradient-filled sparkline area when >= 2 points", () => {
    const { container, rerender } = render(
      <TooltipProvider>
        <WidgetNumber
          label="Errors: 5%"
          kind="rate"
          value={0.05}
          previous={0.1}
          tone="up-bad"
          sparkline={[0.12, 0.08, 0.05]}
        />
      </TooltipProvider>,
    );
    expect(screen.getByText("50%")).toHaveClass("rounded-full", "border", "tone-good");
    const gradient = container.querySelector("defs linearGradient");
    const polygon = container.querySelector("polygon");
    const polyline = container.querySelector("polyline");
    expect(gradient).not.toBeNull();
    expect(polygon).not.toBeNull();
    expect(polyline).not.toBeNull();
    expect(polygon?.getAttribute("fill")).toBe(`url(#${gradient?.getAttribute("id")})`);

    rerender(
      <TooltipProvider>
        <WidgetNumber
          label="Errors: 15%"
          kind="rate"
          value={0.15}
          previous={0.1}
          tone="up-bad"
          sparkline={[0.15, null]}
        />
      </TooltipProvider>,
    );
    expect(screen.getByText("50%")).toHaveClass("rounded-full", "border", "tone-bad");
    expect(container.querySelector("polyline")).toBeNull();
    expect(container.querySelector("polygon")).toBeNull();
  });
});
