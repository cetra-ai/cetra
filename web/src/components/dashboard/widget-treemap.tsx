import { Fragment, useContext, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { LayoutKey } from "@/components/charts/layout-key";
import { formatValue } from "@/lib/dashboards/format";
import type { TablePlot, TableRow } from "@/lib/dashboards/plot";

export type WidgetTreemapProps = {
  title: string;
  plot: TablePlot;
  colorOf: (group: string | null | undefined, other: boolean, index: number) => string;
  onGroup?: (group: string) => void;
};

export type TreemapInput = {
  row: TableRow;
  value: number;
  index: number;
  share: number;
};

export type TreemapTile = {
  x: number;
  y: number;
  w: number;
  h: number;
  row: TableRow;
  index: number;
  share: number;
};

const DEFAULT_WIDTH = 520;
const DEFAULT_HEIGHT = 220;

function worstRatio(areas: readonly number[], side: number): number {
  let sum = 0;
  let min = Number.POSITIVE_INFINITY;
  let max = 0;
  for (const area of areas) {
    sum += area;
    if (area < min) min = area;
    if (area > max) max = area;
  }
  if (sum <= 0 || side <= 0 || min <= 0) return Number.POSITIVE_INFINITY;
  const s2 = side * side;
  const sum2 = sum * sum;
  return Math.max((s2 * max) / sum2, sum2 / (s2 * min));
}

/**
 * Pure squarified treemap layout partitioning `[x, x + width] × [y, y + height]` into
 * exact area-preserving rectangles (`sum(w * h) === width * height`).
 */
export function squarify(
  items: readonly TreemapInput[],
  x: number,
  y: number,
  width: number,
  height: number,
): TreemapTile[] {
  if (
    !Number.isFinite(x) ||
    !Number.isFinite(y) ||
    !Number.isFinite(width) ||
    !Number.isFinite(height) ||
    width <= 0 ||
    height <= 0
  ) {
    return [];
  }
  const valid = items
    .filter((item) => Number.isFinite(item.value) && item.value > 0)
    .sort((left, right) => right.value - left.value);
  if (valid.length === 0) return [];
  const totalValue = valid.reduce((sum, item) => sum + item.value, 0);
  if (!Number.isFinite(totalValue) || totalValue <= 0) return [];

  const totalArea = width * height;
  if (!Number.isFinite(totalArea) || totalArea <= 0) return [];
  const areas = valid.map((item) => (item.value / totalValue) * totalArea);
  const tiles: TreemapTile[] = [];
  const right = x + width;
  const bottom = y + height;
  let rx = x;
  let ry = y;
  let cursor = 0;

  while (cursor < valid.length) {
    let remArea = 0;
    for (let i = cursor; i < areas.length; i += 1) {
      remArea += areas[i] ?? 0;
    }
    if (!Number.isFinite(remArea) || remArea <= 0) {
      for (let i = cursor; i < valid.length; i += 1) {
        const item = valid[i];
        if (!item) continue;
        tiles.push({
          x: rx,
          y: ry,
          w: 0,
          h: 0,
          row: item.row,
          index: item.index,
          share: item.share,
        });
      }
      break;
    }

    const rw = Math.max(0, right - rx);
    const rh = Math.max(0, bottom - ry);
    const horizontalStrip = rw < rh;
    const side = horizontalStrip ? rw : rh;

    let end = cursor + 1;
    let stripArea = areas[cursor] ?? 0;
    const stripAreas = [stripArea];
    while (end < valid.length) {
      const nextArea = areas[end] ?? 0;
      const candidate = [...stripAreas, nextArea];
      if (worstRatio(candidate, side) > worstRatio(stripAreas, side)) break;
      stripAreas.push(nextArea);
      stripArea += nextArea;
      end += 1;
    }

    if (!Number.isFinite(stripArea) || stripArea <= 0) {
      break;
    }

    const isLast = end === valid.length;
    if (horizontalStrip) {
      const stripH = isLast ? rh : Math.max(0, Math.min(rh, (stripArea / remArea) * rh));
      let cx = rx;
      for (let i = cursor; i < end; i += 1) {
        const item = valid[i];
        const area = areas[i] ?? 0;
        if (!item) continue;
        const w =
          i === end - 1
            ? Math.max(0, right - cx)
            : Math.max(0, Math.min(right - cx, (area / stripArea) * rw));
        tiles.push({
          x: cx,
          y: ry,
          w,
          h: stripH,
          row: item.row,
          index: item.index,
          share: item.share,
        });
        cx = Math.min(right, cx + w);
      }
      ry = Math.min(bottom, ry + stripH);
    } else {
      const stripW = isLast ? rw : Math.max(0, Math.min(rw, (stripArea / remArea) * rw));
      let cy = ry;
      for (let i = cursor; i < end; i += 1) {
        const item = valid[i];
        const area = areas[i] ?? 0;
        if (!item) continue;
        const h =
          i === end - 1
            ? Math.max(0, bottom - cy)
            : Math.max(0, Math.min(bottom - cy, (area / stripArea) * rh));
        tiles.push({
          x: rx,
          y: cy,
          w: stripW,
          h,
          row: item.row,
          index: item.index,
          share: item.share,
        });
        cy = Math.min(bottom, cy + h);
      }
      rx = Math.min(right, rx + stripW);
    }
    cursor = end;
  }

  return tiles;
}

function tileLabel(row: TableRow): string {
  return row.other ? "Other" : (row.group ?? "Total");
}

function tooltipPosition(
  tile: TreemapTile,
  boxWidth: number,
  boxHeight: number,
): { left?: number; right?: number; top?: number; bottom?: number } {
  const horiz =
    tile.x + tile.w / 2 > boxWidth / 2
      ? { right: Math.max(4, boxWidth - (tile.x + tile.w)) }
      : { left: Math.max(4, tile.x) };
  if (tile.y + tile.h + 88 <= boxHeight) {
    return { ...horiz, top: tile.y + tile.h + 4 };
  }
  if (tile.y >= 88) {
    return { ...horiz, bottom: boxHeight - tile.y + 4 };
  }
  return { ...horiz, top: Math.max(4, Math.min(boxHeight - 88, tile.y + 8)) };
}

/**
 * Squarified proportional treemap sized by the first measure, with optional secondary measure,
 * hover/focus tooltips, and click-to-drill-down on non-`other` groups.
 */
function renderTileLabel(label: string) {
  if (!label.includes("/")) return label;
  const parts = label.split("/");
  return parts.map((part, i) => (
    // biome-ignore lint/suspicious/noArrayIndexKey: path segments are positional
    <Fragment key={i}>
      {i > 0 ? (
        <>
          /<wbr />
        </>
      ) : null}
      {part}
    </Fragment>
  ));
}

export function WidgetTreemap({ title, plot, colorOf, onGroup }: WidgetTreemapProps) {
  const root = useRef<HTMLElement>(null);
  const [size, setSize] = useState<{ width: number; height: number } | undefined>(undefined);
  const [activeIndex, setActiveIndex] = useState<number | null>(null);

  const items = useMemo<TreemapInput[]>(() => {
    const positive = plot.rows
      .map((row) => ({ row, value: row.values[0] }))
      .filter(
        (entry): entry is { row: TableRow; value: number } =>
          typeof entry.value === "number" && Number.isFinite(entry.value) && entry.value > 0,
      )
      .sort((left, right) => right.value - left.value);
    const total = positive.reduce((sum, entry) => sum + entry.value, 0);
    return positive.map((entry, index) => ({
      row: entry.row,
      value: entry.value,
      index,
      share: total > 0 ? entry.value / total : 0,
    }));
  }, [plot.rows]);
  const hasItems = items.length > 0;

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
  }, [hasItems]);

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
  }, [layoutKey, hasItems]);

  const boxWidth = size?.width ?? DEFAULT_WIDTH;
  const boxHeight = size?.height ?? DEFAULT_HEIGHT;
  const tiles = useMemo(
    () => squarify(items, 0, 0, boxWidth, boxHeight),
    [items, boxWidth, boxHeight],
  );

  if (!hasItems) {
    return (
      <figure
        aria-label={title}
        className="relative m-0 mt-2 flex min-h-0 w-full flex-1 items-center justify-center p-2"
      >
        <p className="text-center text-caption text-muted-foreground">
          No positive values in this range.
        </p>
      </figure>
    );
  }

  const primaryCol = plot.columns[0];
  const primaryKind = primaryCol?.kind ?? "count";
  const secondaryCol = plot.columns[1];
  const activeTile = activeIndex === null ? undefined : tiles[activeIndex];
  const activeColor = activeTile
    ? colorOf(activeTile.row.group, activeTile.row.other, activeTile.index)
    : undefined;

  return (
    <figure
      ref={root}
      aria-label={title}
      className="relative m-0 mt-2 min-h-0 w-full flex-1 select-none"
      onMouseLeave={() => setActiveIndex(null)}
    >
      {tiles.map((tile, position) => {
        const { row } = tile;
        const label = tileLabel(row);
        const color = colorOf(row.group, row.other, tile.index);
        const primaryValue = row.values[0] ?? null;
        const primaryText = formatValue(primaryKind, primaryValue);
        const shareText = `${(tile.share * 100).toFixed(1)}%`;
        const secondaryValue = row.values[1] ?? null;
        const secondaryText = secondaryCol ? formatValue(secondaryCol.kind, secondaryValue) : null;
        const ariaLabel = secondaryCol
          ? `${label}: ${primaryText} (${shareText}), ${secondaryCol.label}: ${secondaryText}`
          : `${label}: ${primaryText} (${shareText})`;

        const innerW = tile.w - 4;
        const innerH = tile.h - 4;
        const showLabel = innerW >= 54 && innerH >= 32;
        const showPrimary = innerW >= 68 && innerH >= 50;
        const showSecondary = Boolean(secondaryCol) && innerW >= 96 && innerH >= 74;
        const clickable = Boolean(onGroup && !row.other && row.group);

        const surfaceStyle = {
          backgroundColor: `color-mix(in srgb, ${color} 14%, var(--background))`,
          borderColor: `color-mix(in srgb, ${color} 42%, var(--border))`,
        };
        const tileBody = (
          <>
            <span
              aria-hidden="true"
              className="pointer-events-none absolute inset-x-0 top-0 h-[3px]"
              style={{ backgroundColor: color }}
            />
            {showLabel ? (
              <span
                className={
                  innerH >= 96
                    ? "line-clamp-3 w-full break-words leading-snug text-caption font-semibold text-foreground"
                    : "block w-full truncate text-caption font-semibold text-foreground"
                }
              >
                {innerH >= 96 ? renderTileLabel(label) : label}
              </span>
            ) : null}
            {showPrimary ? (
              <span className="mt-auto flex w-full flex-col gap-0.5 pt-1">
                <span className="flex items-baseline justify-between gap-1.5 font-mono text-caption tabular-nums">
                  <span className="truncate font-medium text-foreground">{primaryText}</span>
                  <span className="shrink-0 text-muted-foreground">{shareText}</span>
                </span>
                {showSecondary && secondaryCol ? (
                  <span className="truncate font-mono text-caption text-muted-foreground tabular-nums">
                    {secondaryText} {secondaryCol.label}
                  </span>
                ) : null}
              </span>
            ) : null}
          </>
        );

        const sharedClassName =
          "focus-ring relative flex h-full w-full flex-col justify-between overflow-hidden rounded-md border px-2 pb-1.5 pt-2 text-left transition-[filter] duration-150";
        const handlers = {
          onMouseEnter: () => setActiveIndex(position),
          onFocus: () => setActiveIndex(position),
          onBlur: () => setActiveIndex((current) => (current === position ? null : current)),
        };

        return (
          <div
            key={`${row.other ? "other" : (row.group ?? "total")}:${tile.index}`}
            className="absolute p-0.5"
            style={{ left: tile.x, top: tile.y, width: tile.w, height: tile.h }}
          >
            {clickable ? (
              <button
                type="button"
                aria-label={ariaLabel}
                className={`${sharedClassName} cursor-pointer hover:brightness-95 dark:hover:brightness-110`}
                style={surfaceStyle}
                onClick={() => {
                  if (row.group) onGroup?.(row.group);
                }}
                {...handlers}
              >
                {tileBody}
              </button>
            ) : (
              <div
                role="img"
                // biome-ignore lint/a11y/noNoninteractiveTabindex: keyboard users inspect tile tooltips
                tabIndex={0}
                aria-label={ariaLabel}
                className={sharedClassName}
                style={surfaceStyle}
                {...handlers}
              >
                {tileBody}
              </div>
            )}
          </div>
        );
      })}
      {activeTile ? (
        <div
          role="tooltip"
          className="pointer-events-none absolute z-20 grid min-w-36 max-w-64 gap-1 rounded-lg border bg-popover px-2.5 py-1.5 text-caption text-popover-foreground card-elevated"
          style={tooltipPosition(activeTile, boxWidth, boxHeight)}
        >
          <div className="flex items-center gap-1.5 font-medium text-foreground">
            <span
              aria-hidden="true"
              className="size-2 shrink-0 rounded-[2px]"
              style={{ backgroundColor: activeColor }}
            />
            <span className="break-words">{tileLabel(activeTile.row)}</span>
          </div>
          <div className="flex items-center justify-between gap-3">
            <span className="text-muted-foreground">{primaryCol?.label ?? "Value"}</span>
            <span className="font-mono text-foreground tabular-nums">
              {formatValue(primaryKind, activeTile.row.values[0] ?? null)}
            </span>
          </div>
          <div className="flex items-center justify-between gap-3">
            <span className="text-muted-foreground">Share</span>
            <span className="font-mono text-foreground tabular-nums">
              {(activeTile.share * 100).toFixed(1)}%
            </span>
          </div>
          {secondaryCol ? (
            <div className="flex items-center justify-between gap-3">
              <span className="text-muted-foreground">{secondaryCol.label}</span>
              <span className="font-mono text-foreground tabular-nums">
                {formatValue(secondaryCol.kind, activeTile.row.values[1] ?? null)}
              </span>
            </div>
          ) : null}
        </div>
      ) : null}
    </figure>
  );
}
