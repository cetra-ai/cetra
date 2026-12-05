import { fireEvent, render, screen, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { describe, expect, it, vi } from "vitest";
import type { Schema } from "@/api/types";
import { LayoutKey } from "@/components/charts/layout-key";
import { PALETTE } from "@/lib/metrics";
import { layoutSankey, WidgetSankey } from "./widget-sankey";

type SankeyAnswer = Schema<"WidgetSankeyResponse">;

const colorOf = (_label: string | null | undefined, other: boolean, index: number) =>
  other ? "var(--muted-foreground)" : (PALETTE[index % PALETTE.length] ?? PALETTE[0]);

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

function twoStageAnswer(): SankeyAnswer {
  return {
    stages: [
      {
        field: "name",
        nodes: [
          { label: "chat", other: false, total: 80 },
          { label: "embed", other: false, total: 20 },
        ],
      },
      {
        field: "status",
        nodes: [
          { label: "ok", other: false, total: 90 },
          { label: "error", other: false, total: 10 },
        ],
      },
    ],
    links: [
      { stage: 0, source: 0, target: 0, value: 72 },
      { stage: 0, source: 1, target: 0, value: 18 },
      { stage: 0, source: 0, target: 1, value: 8 },
      { stage: 0, source: 1, target: 1, value: 2 },
    ],
  };
}

function threeStageAnswer(): SankeyAnswer {
  return {
    stages: [
      {
        field: "metadata['feature']",
        nodes: [
          { label: "assistant", other: false, total: 70 },
          { label: "search", other: false, total: 30 },
        ],
      },
      {
        field: "model",
        nodes: [
          { label: "gpt-4o", other: false, total: 60 },
          { label: "claude-sonnet", other: false, total: 40 },
        ],
      },
      {
        field: "status",
        nodes: [
          { label: "ok", other: false, total: 90 },
          { other: true, total: 10 },
        ],
      },
    ],
    links: [
      { stage: 0, source: 0, target: 0, value: 45 },
      { stage: 0, source: 0, target: 1, value: 25 },
      { stage: 0, source: 1, target: 0, value: 15 },
      { stage: 0, source: 1, target: 1, value: 15 },
      { stage: 1, source: 0, target: 0, value: 55 },
      { stage: 1, source: 1, target: 0, value: 35 },
      { stage: 1, source: 0, target: 1, value: 5 },
      { stage: 1, source: 1, target: 1, value: 5 },
    ],
  };
}

describe("layoutSankey", () => {
  it("computes finite non-overlapping node rects and cubic Bezier paths for 2- and 3-stage graphs", () => {
    for (const answer of [twoStageAnswer(), threeStageAnswer()]) {
      const width = 560;
      const height = 260;
      const layout = layoutSankey(answer.stages, answer.links, width, height);

      expect(layout.columns).toHaveLength(answer.stages.length);
      expect(layout.links).toHaveLength(answer.links.length);

      for (let s = 0; s < answer.stages.length; s += 1) {
        const stageNodes = layout.nodes.filter((n) => n.stage === s);
        for (let i = 0; i < stageNodes.length; i += 1) {
          const node = stageNodes[i];
          expect(node).toBeDefined();
          if (!node) continue;
          expect(Number.isFinite(node.x)).toBe(true);
          expect(Number.isFinite(node.y)).toBe(true);
          expect(Number.isFinite(node.w)).toBe(true);
          expect(Number.isFinite(node.h)).toBe(true);
          expect(node.w).toBeGreaterThan(0);
          expect(node.h).toBeGreaterThan(0);
          expect(node.x).toBeGreaterThanOrEqual(0);
          expect(node.y).toBeGreaterThanOrEqual(0);
          expect(node.x + node.w).toBeLessThanOrEqual(width);
          expect(node.y + node.h).toBeLessThanOrEqual(height);

          if (i > 0) {
            const prev = stageNodes[i - 1];
            if (prev) {
              expect(node.y).toBeGreaterThanOrEqual(prev.y + prev.h - 1e-9);
            }
          }
        }
      }

      for (const link of layout.links) {
        expect(link.path).toMatch(
          /^M [\d.-]+,[\d.-]+ C [\d.-]+,[\d.-]+ [\d.-]+,[\d.-]+ [\d.-]+,[\d.-]+ L [\d.-]+,[\d.-]+ C [\d.-]+,[\d.-]+ [\d.-]+,[\d.-]+ [\d.-]+,[\d.-]+ Z$/,
        );
      }
    }
  });

  it("keeps a dense 13-node stage inside a compact 400x120 container without overlap", () => {
    const denseNodes: Schema<"SankeyNode">[] = Array.from({ length: 12 }, (_, idx) => ({
      label: `model-${idx + 1}`,
      other: false,
      total: idx === 0 ? 900 : 8,
    }));
    denseNodes.push({ other: true, total: 4 });

    const stages: Schema<"SankeyStage">[] = [
      { field: "model", nodes: denseNodes },
      { field: "status", nodes: [{ label: "ok", other: false, total: 992 }] },
    ];
    const links: Schema<"SankeyLink">[] = denseNodes.map((node, idx) => ({
      stage: 0,
      source: idx,
      target: 0,
      value: node.total,
    }));

    const layout = layoutSankey(stages, links, 400, 120);
    const stage0 = layout.nodes.filter((n) => n.stage === 0);
    expect(stage0).toHaveLength(13);

    for (let i = 0; i < stage0.length; i += 1) {
      const node = stage0[i];
      if (!node) continue;
      expect(node.h).toBeGreaterThan(0);
      expect(node.y).toBeGreaterThanOrEqual(22);
      expect(node.y + node.h).toBeLessThanOrEqual(120);
      expect(node.x + node.w).toBeLessThanOrEqual(400);
      if (i > 0) {
        const prev = stage0[i - 1];
        if (prev) {
          expect(node.y).toBeGreaterThan(prev.y + prev.h);
        }
      }
    }
  });

  it("handles single-node stages and non-finite or non-positive bounds gracefully", () => {
    const singleStage: Schema<"SankeyStage">[] = [
      { field: "a", nodes: [{ label: "only", other: false, total: 50 }] },
      { field: "b", nodes: [{ label: "done", other: false, total: 50 }] },
    ];
    const singleLinks: Schema<"SankeyLink">[] = [{ stage: 0, source: 0, target: 0, value: 50 }];

    const ok = layoutSankey(singleStage, singleLinks, 300, 160);
    expect(ok.nodes).toHaveLength(2);
    expect(ok.links).toHaveLength(1);
    expect(ok.nodes[0]?.h).toBeCloseTo(160 - 22 - 8, 6);

    for (const [w, h] of [
      [0, 200],
      [200, 0],
      [20, 200],
      [200, 20],
      [Number.NaN, 200],
      [200, Number.POSITIVE_INFINITY],
      [Number.NEGATIVE_INFINITY, 200],
    ] as const) {
      const empty = layoutSankey(singleStage, singleLinks, w, h);
      expect(empty.nodes).toEqual([]);
      expect(empty.links).toEqual([]);
    }
  });
});

describe("WidgetSankey", () => {
  it("renders 3-stage Sankey with stage headers, node labels, formatted totals, and flow ribbons", () => {
    const { container } = render(
      <WidgetSankey title="Token flow" answer={threeStageAnswer()} kind="cost" colorOf={colorOf} />,
    );

    const figure = screen.getByRole("figure", { name: "Token flow" });
    const svg = container.querySelector("svg");
    expect(svg).not.toBeNull();
    expect(svg).not.toHaveAttribute("role", "img");
    expect(within(figure).getByTitle("Token flow")).toBeInTheDocument();

    // Stage headers (map key stripped cleanly)
    expect(within(figure).getByText("feature")).toBeInTheDocument();
    expect(within(figure).getByText("model")).toBeInTheDocument();
    expect(within(figure).getByText("status")).toBeInTheDocument();

    // Node labels and formatted totals
    expect(within(figure).getByText("assistant")).toBeInTheDocument();
    expect(within(figure).getByText("gpt-4o")).toBeInTheDocument();
    expect(within(figure).getByText("$70.00 (70.0%)")).toBeInTheDocument();
    expect(within(figure).getByText("$60.00 (60.0%)")).toBeInTheDocument();

    // Flow ribbons
    const paths = container.querySelectorAll("svg path");
    expect(paths).toHaveLength(8);
  });

  it("renders empty state when links is empty", () => {
    const emptyAnswer: SankeyAnswer = {
      stages: [
        { field: "name", nodes: [] },
        { field: "status", nodes: [] },
      ],
      links: [],
    };
    render(<WidgetSankey title="Empty flow" answer={emptyAnswer} kind="count" colorOf={colorOf} />);
    expect(screen.getByRole("figure", { name: "Empty flow" })).toBeInTheDocument();
    expect(screen.getByText("No data in this range.")).toBeInTheDocument();
  });

  it("highlights connected ribbons and shows floating tooltip on node and link hover/focus", () => {
    const { container } = render(
      <WidgetSankey
        title="Flow highlight"
        answer={threeStageAnswer()}
        kind="count"
        colorOf={colorOf}
        onNode={vi.fn()}
        onLink={vi.fn()}
      />,
    );

    const gptNode = screen.getByRole("button", { name: /model: gpt-4o, 60 \(60\.0%\)/ });
    fireEvent.focus(gptNode);

    const nodeTooltip = screen.getByRole("tooltip");
    expect(within(nodeTooltip).getByText("model")).toBeInTheDocument();
    expect(within(nodeTooltip).getByText("gpt-4o")).toBeInTheDocument();
    expect(within(nodeTooltip).getByText("60")).toBeInTheDocument();
    expect(within(nodeTooltip).getByText("60.0%")).toBeInTheDocument();

    // Connected ribbons to gpt-4o (3 links: assistant->gpt-4o, search->gpt-4o, gpt-4o->ok, gpt-4o->Other = 4 links)
    const paths = Array.from(container.querySelectorAll("svg path"));
    const highlighted = paths.filter((p) => p.getAttribute("fill-opacity") === "0.58");
    const dimmed = paths.filter((p) => p.getAttribute("fill-opacity") === "0.08");
    expect(highlighted).toHaveLength(4);
    expect(dimmed).toHaveLength(4);

    fireEvent.blur(gptNode);
    expect(screen.queryByRole("tooltip")).not.toBeInTheDocument();

    const linkEl = screen.getByRole("button", { name: "assistant → gpt-4o: 45" });
    fireEvent.mouseEnter(linkEl);

    const linkTooltip = screen.getByRole("tooltip");
    expect(within(linkTooltip).getByText("assistant → gpt-4o")).toBeInTheDocument();
    expect(within(linkTooltip).getByText("45")).toBeInTheDocument();
    expect(within(linkTooltip).getByText("64.3%")).toBeInTheDocument();
    expect(within(linkTooltip).getByText("45.0%")).toBeInTheDocument();

    const linkHighlighted = paths.filter((p) => p.getAttribute("fill-opacity") === "0.58");
    expect(linkHighlighted).toHaveLength(1);
  });

  it("calls onNode on regular node click or Enter and skips other: true nodes", async () => {
    const user = userEvent.setup();
    const onNode = vi.fn();
    render(
      <WidgetSankey
        title="Node drilldown"
        answer={threeStageAnswer()}
        kind="count"
        colorOf={colorOf}
        onNode={onNode}
      />,
    );

    const regular = screen.getByRole("button", { name: /feature: assistant/ });
    await user.click(regular);
    expect(onNode).toHaveBeenCalledTimes(1);
    expect(onNode).toHaveBeenLastCalledWith({
      stage: 0,
      field: "metadata['feature']",
      label: "assistant",
      total: 70,
    });

    regular.focus();
    await user.keyboard("{Enter}");
    expect(onNode).toHaveBeenCalledTimes(2);

    const otherNode = screen.getByLabelText(/status: Other,/);
    expect(otherNode).toHaveAttribute("role", "img");
    expect(otherNode).toHaveAttribute("tabindex", "0");
    await user.click(otherNode);
    expect(onNode).toHaveBeenCalledTimes(2);
  });

  it("calls onLink on regular link click or Enter and skips links touching other: true", async () => {
    const user = userEvent.setup();
    const onLink = vi.fn();
    render(
      <WidgetSankey
        title="Link drilldown"
        answer={threeStageAnswer()}
        kind="count"
        colorOf={colorOf}
        onLink={onLink}
      />,
    );

    const regularLink = screen.getByRole("button", { name: "assistant → gpt-4o: 45" });
    await user.click(regularLink);
    expect(onLink).toHaveBeenCalledTimes(1);
    expect(onLink).toHaveBeenLastCalledWith({
      stage: 0,
      sourceField: "metadata['feature']",
      sourceLabel: "assistant",
      targetField: "model",
      targetLabel: "gpt-4o",
      value: 45,
    });

    regularLink.focus();
    await user.keyboard("{Enter}");
    expect(onLink).toHaveBeenCalledTimes(2);

    const otherLink = screen.getByLabelText("gpt-4o → Other: 5");
    expect(otherLink).not.toHaveAttribute("role", "button");
    await user.click(otherLink);
    expect(onLink).toHaveBeenCalledTimes(2);
  });

  it("attaches ResizeObserver cleanly when transitioning from empty to populated", () => {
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
      const emptyAnswer: SankeyAnswer = {
        stages: [
          { field: "name", nodes: [] },
          { field: "status", nodes: [] },
        ],
        links: [],
      };
      const { container, rerender } = render(
        <LayoutKey.Provider value="k1">
          <WidgetSankey title="Measured flow" answer={emptyAnswer} kind="count" colorOf={colorOf} />
        </LayoutKey.Provider>,
      );
      expect(screen.getByText("No data in this range.")).toBeInTheDocument();
      expect(observeSpy).toHaveBeenCalledTimes(0);

      rerender(
        <LayoutKey.Provider value="k1">
          <WidgetSankey
            title="Measured flow"
            answer={twoStageAnswer()}
            kind="count"
            colorOf={colorOf}
          />
        </LayoutKey.Provider>,
      );
      expect(observeSpy).toHaveBeenCalledTimes(1);
      expect(container.querySelector("svg")).toHaveAttribute("viewBox", "0 0 640 240");

      rerender(
        <LayoutKey.Provider value="k2">
          <WidgetSankey title="Measured flow" answer={emptyAnswer} kind="count" colorOf={colorOf} />
        </LayoutKey.Provider>,
      );
      expect(screen.getByText("No data in this range.")).toBeInTheDocument();
      expect(disconnectSpy).toHaveBeenCalledTimes(1);

      rerender(
        <LayoutKey.Provider value="k2">
          <WidgetSankey
            title="Measured flow"
            answer={twoStageAnswer()}
            kind="count"
            colorOf={colorOf}
          />
        </LayoutKey.Provider>,
      );
      expect(observeSpy).toHaveBeenCalledTimes(2);
      expect(container.querySelector("svg")).toHaveAttribute("viewBox", "0 0 640 240");
    } finally {
      vi.unstubAllGlobals();
    }
  });
});
