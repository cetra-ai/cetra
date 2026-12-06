import {
  type KeyboardEvent,
  useContext,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
} from "react";
import type { Schema } from "@/api/types";
import { LayoutKey } from "@/components/charts/layout-key";
import { AXIS_TICK } from "@/components/charts/plot-helpers";
import { formatValue, type MeasureKind } from "@/lib/dashboards/format";
import { groupHeading } from "./widget-table";

export type SankeyNodeTarget = {
  stage: number;
  field: string;
  label: string;
  total: number;
};

export type SankeyLinkTarget = {
  stage: number;
  sourceField: string;
  sourceLabel: string;
  targetField: string;
  targetLabel: string;
  value: number;
};

export type WidgetSankeyProps = {
  title: string;
  answer: Schema<"WidgetSankeyResponse">;
  kind: MeasureKind;
  colorOf: (label: string | null | undefined, other: boolean, index: number) => string;
  onNode?: (target: SankeyNodeTarget) => void;
  onLink?: (target: SankeyLinkTarget) => void;
};

export type SankeyLayoutColumn = {
  stage: number;
  field: string;
  label: string;
  x: number;
  total: number;
};

export type SankeyLayoutNode = {
  stage: number;
  index: number;
  field: string;
  label: string | undefined;
  displayLabel: string;
  other: boolean;
  total: number;
  share: number;
  x: number;
  y: number;
  w: number;
  h: number;
};

export type SankeyLayoutLink = {
  index: number;
  stage: number;
  source: number;
  target: number;
  sourceField: string;
  sourceLabel: string | undefined;
  sourceDisplayLabel: string;
  sourceOther: boolean;
  targetField: string;
  targetLabel: string | undefined;
  targetDisplayLabel: string;
  targetOther: boolean;
  value: number;
  srcShare: number;
  totalShare: number;
  path: string;
  anchorX: number;
  anchorY: number;
};

export type SankeyLayout = {
  width: number;
  height: number;
  totalFlow: number;
  columns: SankeyLayoutColumn[];
  nodes: SankeyLayoutNode[];
  links: SankeyLayoutLink[];
};

type ActiveTarget =
  | { kind: "node"; stage: number; index: number }
  | { kind: "link"; index: number };

const DEFAULT_WIDTH = 560;
const DEFAULT_HEIGHT = 260;
const PAD_LEFT = 8;
const PAD_RIGHT = 8;
const PAD_BOTTOM = 8;
const NODE_WIDTH = 14;
const HEADER_HEIGHT = 22;

function truncateLabel(text: string, maxChars: number): string {
  if (text.length <= maxChars) return text;
  if (maxChars <= 1) return text.slice(0, Math.max(0, maxChars));
  return `${text.slice(0, maxChars - 1)}…`;
}

function handleActivateKey(event: KeyboardEvent<SVGGraphicsElement>, onActivate: () => void): void {
  if (event.key === "Enter" || event.key === " ") {
    event.preventDefault();
    onActivate();
  }
}

function tooltipPosition(
  anchorX: number,
  anchorY: number,
  boxWidth: number,
  boxHeight: number,
): { left?: number; right?: number; top?: number; bottom?: number } {
  const horiz =
    anchorX > boxWidth / 2
      ? { right: Math.max(4, boxWidth - anchorX + 8) }
      : { left: Math.max(4, anchorX + 8) };
  if (anchorY + 104 <= boxHeight) {
    return { ...horiz, top: Math.max(4, anchorY + 4) };
  }
  if (anchorY >= 104) {
    return { ...horiz, bottom: Math.max(4, boxHeight - anchorY + 4) };
  }
  return { ...horiz, top: Math.max(4, Math.min(boxHeight - 104, anchorY - 24)) };
}

/**
 * Pure multi-stage Sankey layout placing stage columns evenly across `[0, width] × [0, height]`
 * with dynamic vertical gaps, non-overlapping clamped node rectangles, and proportional cubic
 * Bezier ribbon paths.
 */
export function layoutSankey(
  stages: readonly Schema<"SankeyStage">[],
  links: readonly Schema<"SankeyLink">[],
  width: number,
  height: number,
): SankeyLayout {
  const innerWidth = width - PAD_LEFT - PAD_RIGHT - NODE_WIDTH;
  const innerHeight = height - HEADER_HEIGHT - PAD_BOTTOM;
  if (
    stages.length < 2 ||
    !Number.isFinite(width) ||
    !Number.isFinite(height) ||
    innerWidth <= 0 ||
    innerHeight <= 0
  ) {
    return { width: 0, height: 0, totalFlow: 0, columns: [], nodes: [], links: [] };
  }

  const columns: SankeyLayoutColumn[] = [];
  const nodesByStage: SankeyLayoutNode[][] = [];
  const nodes: SankeyLayoutNode[] = [];
  const maxBottom = HEADER_HEIGHT + innerHeight;

  for (let s = 0; s < stages.length; s += 1) {
    const stage = stages[s];
    if (!stage) continue;
    const x = PAD_LEFT + (s / (stages.length - 1)) * innerWidth;
    const n = stage.nodes.length;
    const stageTotal = stage.nodes.reduce(
      (sum, node) => sum + (Number.isFinite(node.total) && node.total > 0 ? node.total : 0),
      0,
    );
    columns.push({
      stage: s,
      field: stage.field,
      label: groupHeading(stage.field),
      x,
      total: stageTotal,
    });

    const stageNodes: SankeyLayoutNode[] = [];
    if (n > 0) {
      const gap = n > 1 ? Math.min(8, (innerHeight * 0.25) / (n - 1)) : 0;
      const avail = innerHeight - gap * Math.max(0, n - 1);
      const minH = Math.min(4, avail / Math.max(1, n));
      const rawHeights = stage.nodes.map((node) => {
        const val = Number.isFinite(node.total) && node.total > 0 ? node.total : 0;
        const proportional = stageTotal > 0 ? (val / stageTotal) * avail : avail / n;
        return Math.max(minH, proportional);
      });
      const rawSum = rawHeights.reduce((sum, h) => sum + h, 0);
      const scale = rawSum > avail && rawSum > 0 ? avail / rawSum : 1;

      let cursorY = HEADER_HEIGHT;
      for (let idx = 0; idx < n; idx += 1) {
        const node = stage.nodes[idx];
        if (!node) continue;
        const val = Number.isFinite(node.total) && node.total > 0 ? node.total : 0;
        const scaledH = (rawHeights[idx] ?? 0) * scale;
        const y = cursorY;
        const h = Math.max(0, Math.min(scaledH, maxBottom - y));
        cursorY = y + h + gap;

        const layoutNode: SankeyLayoutNode = {
          stage: s,
          index: idx,
          field: stage.field,
          label: node.label,
          displayLabel: node.other ? "Other" : (node.label ?? "Unknown"),
          other: node.other,
          total: val,
          share: stageTotal > 0 ? val / stageTotal : 0,
          x,
          y,
          w: NODE_WIDTH,
          h,
        };
        stageNodes.push(layoutNode);
        nodes.push(layoutNode);
      }
    }
    nodesByStage.push(stageNodes);
  }

  const stageZeroTotal = columns[0]?.total ?? 0;
  const totalFlow =
    stageZeroTotal > 0
      ? stageZeroTotal
      : links.reduce(
          (sum, link) =>
            link.stage === 0 && Number.isFinite(link.value) && link.value > 0
              ? sum + link.value
              : sum,
          0,
        );

  const srcOffsets = new Map<string, number>();
  const dstOffsets = new Map<string, number>();
  const layoutLinks: SankeyLayoutLink[] = [];

  for (const link of links) {
    if (!Number.isFinite(link.value) || link.value <= 0) continue;
    const srcNode = nodesByStage[link.stage]?.[link.source];
    const dstNode = nodesByStage[link.stage + 1]?.[link.target];
    if (!srcNode || !dstNode) continue;

    const srcKey = `${link.stage}:${link.source}`;
    const dstKey = `${link.stage + 1}:${link.target}`;
    const srcUsed = srcOffsets.get(srcKey) ?? 0;
    const dstUsed = dstOffsets.get(dstKey) ?? 0;
    const rawSrcH = srcNode.total > 0 ? (link.value / srcNode.total) * srcNode.h : 0;
    const rawDstH = dstNode.total > 0 ? (link.value / dstNode.total) * dstNode.h : 0;
    const srcH = Math.max(0, Math.min(rawSrcH, srcNode.h - srcUsed));
    const dstH = Math.max(0, Math.min(rawDstH, dstNode.h - dstUsed));
    srcOffsets.set(srcKey, srcUsed + srcH);
    dstOffsets.set(dstKey, dstUsed + dstH);

    const x0 = srcNode.x + srcNode.w;
    const x1 = dstNode.x;
    const y0Top = srcNode.y + srcUsed;
    const y0Bot = y0Top + srcH;
    const y1Top = dstNode.y + dstUsed;
    const y1Bot = y1Top + dstH;
    const mx = (x0 + x1) / 2;
    const path = `M ${x0},${y0Top} C ${mx},${y0Top} ${mx},${y1Top} ${x1},${y1Top} L ${x1},${y1Bot} C ${mx},${y1Bot} ${mx},${y0Bot} ${x0},${y0Bot} Z`;

    layoutLinks.push({
      index: layoutLinks.length,
      stage: link.stage,
      source: link.source,
      target: link.target,
      sourceField: srcNode.field,
      sourceLabel: srcNode.label,
      sourceDisplayLabel: srcNode.displayLabel,
      sourceOther: srcNode.other,
      targetField: dstNode.field,
      targetLabel: dstNode.label,
      targetDisplayLabel: dstNode.displayLabel,
      targetOther: dstNode.other,
      value: link.value,
      srcShare: srcNode.total > 0 ? link.value / srcNode.total : 0,
      totalShare: totalFlow > 0 ? link.value / totalFlow : 0,
      path,
      anchorX: mx,
      anchorY: (y0Top + y0Bot + y1Top + y1Bot) / 4,
    });
  }

  return {
    width,
    height,
    totalFlow,
    columns,
    nodes,
    links: layoutLinks,
  };
}

/**
 * Native responsive SVG multi-stage Sankey diagram with cubic Bezier flow ribbons,
 * path hover/focus highlighting, floating tooltips, and node/link click-to-drill-down.
 */
export function WidgetSankey({ title, answer, kind, colorOf, onNode, onLink }: WidgetSankeyProps) {
  const root = useRef<HTMLElement>(null);
  const [size, setSize] = useState<{ width: number; height: number } | undefined>(undefined);
  const [active, setActive] = useState<ActiveTarget | null>(null);

  const hasData =
    answer.stages.length >= 2 &&
    answer.links.length > 0 &&
    answer.stages.some((stage) => stage.nodes.length > 0);

  // biome-ignore lint/correctness/useExhaustiveDependencies: re-attach observer when figure mounts/unmounts
  useEffect(() => {
    const element = root.current;
    if (!element) return;
    const measure = (width: number, height: number) => {
      if (width > 0 && height > 0) {
        setSize((prev) =>
          prev && prev.width === width && prev.height === height ? prev : { width, height },
        );
      }
    };
    measure(element.clientWidth, element.clientHeight);
    if (typeof ResizeObserver === "undefined") return;
    const observer = new ResizeObserver((entries) => {
      const rect = entries[0]?.contentRect;
      measure(rect?.width ?? element.clientWidth, rect?.height ?? element.clientHeight);
    });
    observer.observe(element);
    return () => observer.disconnect();
  }, [hasData]);

  const layoutKey = useContext(LayoutKey);
  // biome-ignore lint/correctness/useExhaustiveDependencies: a new key or figure mount asks for a measure
  useLayoutEffect(() => {
    const element = root.current;
    if (!element) return;
    const width = element.clientWidth;
    const height = element.clientHeight;
    if (width > 0 && height > 0) {
      setSize((prev) =>
        prev && prev.width === width && prev.height === height ? prev : { width, height },
      );
    }
  }, [layoutKey, hasData]);

  const boxWidth = size?.width ?? DEFAULT_WIDTH;
  const boxHeight = size?.height ?? DEFAULT_HEIGHT;
  const layout = useMemo(
    () => layoutSankey(answer.stages, answer.links, boxWidth, boxHeight),
    [answer.stages, answer.links, boxWidth, boxHeight],
  );

  if (!hasData) {
    return (
      <figure
        aria-label={title}
        className="relative m-0 flex min-h-0 w-full flex-1 items-center justify-center p-2"
      >
        <p className="text-center text-caption text-muted-foreground">No data in this range.</p>
      </figure>
    );
  }

  const nodeColors = new Map<string, string>();
  for (const node of layout.nodes) {
    nodeColors.set(`${node.stage}:${node.index}`, colorOf(node.label, node.other, node.index));
  }

  const activeLink = active?.kind === "link" ? layout.links[active.index] : undefined;
  const activeNode =
    active?.kind === "node"
      ? layout.nodes.find((node) => node.stage === active.stage && node.index === active.index)
      : undefined;
  const hasActive = activeNode !== undefined || activeLink !== undefined;

  const isLinkHighlighted = (link: SankeyLayoutLink): boolean => {
    if (!hasActive || !active) return false;
    if (active.kind === "link") return link.index === active.index;
    return (
      (link.stage === active.stage && link.source === active.index) ||
      (link.stage + 1 === active.stage && link.target === active.index)
    );
  };

  const isNodeHighlighted = (node: SankeyLayoutNode): boolean => {
    if (!hasActive || !active) return true;
    if (active.kind === "node") {
      if (node.stage === active.stage && node.index === active.index) return true;
      return layout.links.some(
        (link) =>
          (link.stage === active.stage &&
            link.source === active.index &&
            node.stage === link.stage + 1 &&
            node.index === link.target) ||
          (link.stage + 1 === active.stage &&
            link.target === active.index &&
            node.stage === link.stage &&
            node.index === link.source),
      );
    }
    if (!activeLink) return true;
    return (
      (node.stage === activeLink.stage && node.index === activeLink.source) ||
      (node.stage === activeLink.stage + 1 && node.index === activeLink.target)
    );
  };

  const stageCount = layout.columns.length;
  const hopSpan =
    stageCount > 1
      ? (boxWidth - PAD_LEFT - PAD_RIGHT - NODE_WIDTH) / (stageCount - 1) - NODE_WIDTH
      : 0;

  return (
    <figure
      ref={root}
      aria-label={title}
      className="relative m-0 flex min-h-0 w-full flex-1 select-none flex-col"
      onMouseLeave={() => setActive(null)}
    >
      <svg
        viewBox={`0 0 ${boxWidth} ${boxHeight}`}
        width={boxWidth}
        height={boxHeight}
        className="block size-full min-h-0 min-w-0"
      >
        <title>{title}</title>

        {layout.columns.map((col, idx) => {
          const isFirst = idx === 0;
          const isLast = idx === stageCount - 1;
          const headerX = isFirst ? col.x : isLast ? col.x + NODE_WIDTH : col.x + NODE_WIDTH / 2;
          const textAnchor = isFirst ? "start" : isLast ? "end" : "middle";
          return (
            <text
              key={`${col.stage}:${col.field}`}
              x={headerX}
              y={14}
              textAnchor={textAnchor}
              fontSize={AXIS_TICK.fontSize}
              fontFamily={AXIS_TICK.fontFamily}
              fill={AXIS_TICK.fill}
              fontWeight={600}
            >
              {col.label}
            </text>
          );
        })}

        <g>
          {layout.links.map((link) => {
            const srcColor = nodeColors.get(`${link.stage}:${link.source}`) ?? "var(--chart-1)";
            const highlighted = isLinkHighlighted(link);
            const fillOpacity = !hasActive ? 0.28 : highlighted ? 0.58 : 0.08;
            const clickable = Boolean(
              onLink &&
                !link.sourceOther &&
                link.sourceLabel &&
                !link.targetOther &&
                link.targetLabel,
            );
            const ariaLabel = `${link.sourceDisplayLabel} → ${link.targetDisplayLabel}: ${formatValue(kind, link.value)}`;
            const activate = () => {
              if (
                onLink &&
                !link.sourceOther &&
                link.sourceLabel &&
                !link.targetOther &&
                link.targetLabel
              ) {
                onLink({
                  stage: link.stage,
                  sourceField: link.sourceField,
                  sourceLabel: link.sourceLabel,
                  targetField: link.targetField,
                  targetLabel: link.targetLabel,
                  value: link.value,
                });
              }
            };

            if (clickable) {
              return (
                // biome-ignore lint/a11y/useSemanticElements: SVG link trigger
                <path
                  key={`${link.stage}:${link.source}->${link.target}`}
                  role="button"
                  tabIndex={0}
                  aria-label={ariaLabel}
                  d={link.path}
                  fill={srcColor}
                  fillOpacity={fillOpacity}
                  className="focus-ring cursor-pointer transition-[fill-opacity] duration-150 motion-reduce:transition-none"
                  onMouseEnter={() => setActive({ kind: "link", index: link.index })}
                  onFocus={() => setActive({ kind: "link", index: link.index })}
                  onBlur={() =>
                    setActive((curr) =>
                      curr?.kind === "link" && curr.index === link.index ? null : curr,
                    )
                  }
                  onClick={activate}
                  onKeyDown={(event) => handleActivateKey(event, activate)}
                />
              );
            }

            return (
              // biome-ignore lint/a11y/noStaticElementInteractions: hover inspects Sankey link tooltip
              <path
                key={`${link.stage}:${link.source}->${link.target}`}
                aria-label={ariaLabel}
                d={link.path}
                fill={srcColor}
                fillOpacity={fillOpacity}
                className="transition-[fill-opacity] duration-150 motion-reduce:transition-none"
                onMouseEnter={() => setActive({ kind: "link", index: link.index })}
              />
            );
          })}
        </g>

        <g>
          {layout.nodes.map((node) => {
            const color = nodeColors.get(`${node.stage}:${node.index}`) ?? "var(--chart-1)";
            const highlighted = isNodeHighlighted(node);
            const stageCol = layout.columns[node.stage];
            const stageLabel = stageCol?.label ?? groupHeading(node.field);
            const shareText = `${(node.share * 100).toFixed(1)}%`;
            const valueText = formatValue(kind, node.total);
            const ariaLabel = `${stageLabel}: ${node.displayLabel}, ${valueText} (${shareText})`;
            const clickable = Boolean(onNode && !node.other && node.label);
            const isLast = node.stage === stageCount - 1;
            const labelAvailPx =
              !isLast && node.stage === 0 && stageCount === 3
                ? Math.max(40, hopSpan - 16)
                : Math.max(40, hopSpan / 2 - 10);
            const maxChars = Math.max(4, Math.floor(labelAvailPx / 6.5));
            const labelX = isLast ? node.x - 6 : node.x + node.w + 6;
            const textAnchor = isLast ? "end" : "start";

            const activate = () => {
              if (onNode && !node.other && node.label) {
                onNode({
                  stage: node.stage,
                  field: node.field,
                  label: node.label,
                  total: node.total,
                });
              }
            };
            const focusHandlers = {
              onMouseEnter: () => setActive({ kind: "node", stage: node.stage, index: node.index }),
              onFocus: () => setActive({ kind: "node", stage: node.stage, index: node.index }),
              onBlur: () =>
                setActive((curr) =>
                  curr?.kind === "node" && curr.stage === node.stage && curr.index === node.index
                    ? null
                    : curr,
                ),
            };

            return (
              <g key={`${node.stage}:${node.index}`}>
                {clickable ? (
                  // biome-ignore lint/a11y/useSemanticElements: SVG node trigger
                  <rect
                    role="button"
                    tabIndex={0}
                    aria-label={ariaLabel}
                    x={node.x}
                    y={node.y}
                    width={node.w}
                    height={node.h}
                    rx={2}
                    fill={color}
                    fillOpacity={highlighted ? 1 : 0.45}
                    className="focus-ring cursor-pointer transition-[fill-opacity] duration-150 motion-reduce:transition-none"
                    onClick={activate}
                    onKeyDown={(event) => handleActivateKey(event, activate)}
                    {...focusHandlers}
                  />
                ) : (
                  // biome-ignore lint/a11y/noInteractiveElementToNoninteractiveRole: keyboard users inspect Sankey node tooltip
                  <rect
                    role="img"
                    tabIndex={0}
                    aria-label={ariaLabel}
                    x={node.x}
                    y={node.y}
                    width={node.w}
                    height={node.h}
                    rx={2}
                    fill={color}
                    fillOpacity={highlighted ? 1 : 0.45}
                    className="focus-ring transition-[fill-opacity] duration-150 motion-reduce:transition-none"
                    {...focusHandlers}
                  />
                )}
                {node.h >= 28 ? (
                  <>
                    <text
                      x={labelX}
                      y={node.y + node.h / 2 - 2}
                      textAnchor={textAnchor}
                      fontSize={11}
                      fontWeight={500}
                      fill="var(--foreground)"
                      opacity={highlighted ? 1 : 0.45}
                      className="pointer-events-none"
                    >
                      {truncateLabel(node.displayLabel, maxChars)}
                    </text>
                    <text
                      x={labelX}
                      y={node.y + node.h / 2 + 11}
                      textAnchor={textAnchor}
                      fontSize={AXIS_TICK.fontSize}
                      fontFamily={AXIS_TICK.fontFamily}
                      fill={AXIS_TICK.fill}
                      opacity={highlighted ? 1 : 0.45}
                      className="pointer-events-none"
                    >
                      {valueText} ({shareText})
                    </text>
                  </>
                ) : node.h >= 12 ? (
                  <text
                    x={labelX}
                    y={node.y + node.h / 2 + 4}
                    textAnchor={textAnchor}
                    fontSize={11}
                    fill="var(--foreground)"
                    opacity={highlighted ? 1 : 0.45}
                    className="pointer-events-none"
                  >
                    {truncateLabel(node.displayLabel, Math.max(4, maxChars - 6))} · {valueText}
                  </text>
                ) : null}
              </g>
            );
          })}
        </g>
      </svg>

      {activeNode ? (
        <div
          role="tooltip"
          className="pointer-events-none absolute z-20 grid min-w-40 max-w-64 gap-1 rounded-lg border bg-popover px-2.5 py-1.5 text-caption text-popover-foreground card-elevated"
          style={tooltipPosition(
            activeNode.x + activeNode.w / 2,
            activeNode.y + activeNode.h / 2,
            boxWidth,
            boxHeight,
          )}
        >
          <div className="text-muted-foreground">
            {layout.columns[activeNode.stage]?.label ?? activeNode.field}
          </div>
          <div className="flex items-center gap-1.5 font-medium text-foreground">
            <span
              aria-hidden="true"
              className="size-2 shrink-0 rounded-[2px]"
              style={{
                backgroundColor:
                  nodeColors.get(`${activeNode.stage}:${activeNode.index}`) ?? "var(--chart-1)",
              }}
            />
            <span className="break-words">{activeNode.displayLabel}</span>
          </div>
          <div className="flex items-center justify-between gap-3">
            <span className="text-muted-foreground">Total</span>
            <span className="font-mono text-foreground tabular-nums">
              {formatValue(kind, activeNode.total)}
            </span>
          </div>
          <div className="flex items-center justify-between gap-3">
            <span className="text-muted-foreground">Stage share</span>
            <span className="font-mono text-foreground tabular-nums">
              {(activeNode.share * 100).toFixed(1)}%
            </span>
          </div>
        </div>
      ) : activeLink ? (
        <div
          role="tooltip"
          className="pointer-events-none absolute z-20 grid min-w-44 max-w-72 gap-1 rounded-lg border bg-popover px-2.5 py-1.5 text-caption text-popover-foreground card-elevated"
          style={tooltipPosition(activeLink.anchorX, activeLink.anchorY, boxWidth, boxHeight)}
        >
          <div className="flex items-center gap-1.5 font-medium text-foreground">
            <span
              aria-hidden="true"
              className="size-2 shrink-0 rounded-[2px]"
              style={{
                backgroundColor:
                  nodeColors.get(`${activeLink.stage}:${activeLink.source}`) ?? "var(--chart-1)",
              }}
            />
            <span className="break-words">
              {activeLink.sourceDisplayLabel} → {activeLink.targetDisplayLabel}
            </span>
          </div>
          <div className="flex items-center justify-between gap-3">
            <span className="text-muted-foreground">Flow</span>
            <span className="font-mono text-foreground tabular-nums">
              {formatValue(kind, activeLink.value)}
            </span>
          </div>
          <div className="flex items-center justify-between gap-3">
            <span className="text-muted-foreground">Of source</span>
            <span className="font-mono text-foreground tabular-nums">
              {(activeLink.srcShare * 100).toFixed(1)}%
            </span>
          </div>
          <div className="flex items-center justify-between gap-3">
            <span className="text-muted-foreground">Of total flow</span>
            <span className="font-mono text-foreground tabular-nums">
              {(activeLink.totalShare * 100).toFixed(1)}%
            </span>
          </div>
        </div>
      ) : null}
    </figure>
  );
}
