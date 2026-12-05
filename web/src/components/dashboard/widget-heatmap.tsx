import {
  type KeyboardEvent,
  type MouseEvent,
  type PointerEvent,
  useContext,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
} from "react";
import type { Schema } from "@/api/types";
import { LayoutKey } from "@/components/charts/layout-key";
import {
  AXIS_TICK,
  axisStyle,
  formatTick,
  tickBudget,
  xAxisTicks,
} from "@/components/charts/plot-helpers";
import { formatValue, type MeasureKind } from "@/lib/dashboards/format";
import type { SeriesPlot } from "@/lib/dashboards/plot";
import { formatTimestamp } from "@/lib/format";
import { epochMs } from "@/lib/metrics";
import { useTimeZone } from "@/lib/settings";

export type HeatmapDistributionCell = {
  timeMs: number;
  bin: number;
  low: number;
  high: number;
  isLast: boolean;
  overflow: boolean;
  count: number;
};

export type HeatmapMatrixCell = {
  timeMs: number;
  group: string | null;
  other: boolean;
  value: number;
};

export type WidgetHeatmapProps =
  | {
      mode: "distribution";
      title: string;
      answer: Schema<"WidgetHeatmapResponse">;
      yKind: MeasureKind;
      onCell?: (cell: HeatmapDistributionCell) => void;
      onZoom?: (fromMs: number, toMs: number) => void;
    }
  | {
      mode: "matrix";
      title: string;
      plot: SeriesPlot;
      bucketNs: number;
      onCell?: (cell: HeatmapMatrixCell) => void;
      onZoom?: (fromMs: number, toMs: number) => void;
    };

const NS_PER_MS = 1_000_000;
const MAX_BUCKETS = 10_000;
const DEFAULT_WIDTH = 520;
const DEFAULT_HEIGHT = 220;
const Y_AXIS_WIDTH_DISTRIBUTION = 76;
const Y_AXIS_WIDTH_MATRIX = 116;
const RIGHT_MARGIN = 24;
const TOP_MARGIN = 8;
const X_AXIS_HEIGHT = 24;
const CELL_GAP = 1.5;
const DRAG_PX = 8;
const MAX_Y_LABEL = 14;
const NULL_FILL = "color-mix(in srgb, var(--muted) 45%, transparent)";

type GridRow =
  | {
      mode: "distribution";
      key: string;
      bin: number;
      low: number;
      high: number;
      isLast: boolean;
      overflow: boolean;
      axisLabel: string;
      fullLabel: string;
      kind: MeasureKind;
    }
  | {
      mode: "matrix";
      key: string;
      group: string | null;
      other: boolean;
      clickableGroup: boolean;
      axisLabel: string;
      fullLabel: string;
      kind: MeasureKind;
    };

type NormalizedGrid = {
  times: number[];
  bucketMs: number;
  yRows: GridRow[];
  grid: (number | null)[][];
  minVal: number;
  maxVal: number;
  hasNull: boolean;
  valueKind: MeasureKind;
};

type CellCoord = { row: number; col: number };

type DragPress = {
  startCol: number;
  endCol: number;
  startX: number;
  reach: number;
  armed: boolean;
};

function truncateYLabel(label: string): string {
  return label.length > MAX_Y_LABEL ? `${label.slice(0, MAX_Y_LABEL - 1)}…` : label;
}

function distributionRangeLabel(
  kind: MeasureKind,
  low: number,
  high: number,
  isLast: boolean,
  overflow: boolean,
): string {
  if (isLast && overflow) {
    return `≥ ${formatValue(kind, low)}`;
  }
  if (low === high) {
    return formatValue(kind, low);
  }
  return `${formatValue(kind, low)} – ${formatValue(kind, high)}`;
}

function cellFill(
  mode: "distribution" | "matrix",
  value: number | null,
  minVal: number,
  maxVal: number,
): string {
  if (value === null) {
    return NULL_FILL;
  }
  if (mode === "distribution") {
    const raw = maxVal === minVal ? 0.65 : (value - minVal) / (maxVal - minVal);
    const t = Math.sqrt(Math.max(0, Math.min(1, raw)));
    return `color-mix(in srgb, var(--chart-1) ${Math.round(14 + t * 82)}%, var(--background))`;
  }
  const t =
    maxVal === minVal ? 0.5 : Math.max(0, Math.min(1, (value - minVal) / (maxVal - minVal)));
  return `color-mix(in srgb, var(--chart-1) ${Math.round(10 + t * 86)}%, var(--background))`;
}

function buildDistributionGrid(
  answer: Schema<"WidgetHeatmapResponse">,
  yKind: MeasureKind,
): NormalizedGrid | null {
  const numBins = answer.y_edges.length - 1;
  if (numBins < 1 || answer.cells.length === 0) {
    return null;
  }

  const bucketMs = Math.max(1, Math.round(answer.bucket_ns / NS_PER_MS));
  const timeSet = new Set<number>();
  const parsedCells: Array<{ timeMs: number; bin: number; count: number }> = [];

  for (const cell of answer.cells) {
    const timeMs = epochMs(cell.time);
    if (
      timeMs === undefined ||
      !Number.isInteger(cell.bin) ||
      cell.bin < 0 ||
      cell.bin >= numBins ||
      !Number.isFinite(cell.count) ||
      cell.count <= 0
    ) {
      continue;
    }
    timeSet.add(timeMs);
    parsedCells.push({ timeMs, bin: cell.bin, count: cell.count });
  }

  if (parsedCells.length === 0) {
    return null;
  }

  const ordered = [...timeSet].sort((left, right) => left - right);
  const start = ordered[0];
  const end = ordered.at(-1);
  if (start !== undefined && end !== undefined && answer.bucket_ns > 0) {
    const count = Math.round((end - start) / bucketMs);
    if (count > 0 && count <= MAX_BUCKETS) {
      for (let i = 0; i <= count; i += 1) {
        timeSet.add(start + i * bucketMs);
      }
    }
  }
  const times = [...timeSet].sort((left, right) => left - right);
  const timeIndex = new Map<number, number>();
  for (let c = 0; c < times.length; c += 1) {
    const t = times[c];
    if (t !== undefined) timeIndex.set(t, c);
  }

  const yRows: GridRow[] = [];
  for (let b = numBins - 1; b >= 0; b -= 1) {
    const low = answer.y_edges[b];
    const high = answer.y_edges[b + 1];
    if (
      low === undefined ||
      high === undefined ||
      !Number.isFinite(low) ||
      !Number.isFinite(high)
    ) {
      return null;
    }
    const isLast = b === numBins - 1;
    const overflow = isLast && answer.overflow;
    const axisLabel = overflow ? `≥ ${formatValue(yKind, low)}` : formatValue(yKind, low);
    const fullLabel = distributionRangeLabel(yKind, low, high, isLast, overflow);
    yRows.push({
      mode: "distribution",
      key: `bin-${b}`,
      bin: b,
      low,
      high,
      isLast,
      overflow,
      axisLabel,
      fullLabel,
      kind: "count",
    });
  }

  const grid: (number | null)[][] = yRows.map(() => times.map(() => null));
  for (const cell of parsedCells) {
    const rowIdx = numBins - 1 - cell.bin;
    const colIdx = timeIndex.get(cell.timeMs);
    const rowArr = grid[rowIdx];
    if (rowArr && colIdx !== undefined) {
      rowArr[colIdx] = (rowArr[colIdx] ?? 0) + cell.count;
    }
  }

  let minVal = Number.POSITIVE_INFINITY;
  let maxVal = Number.NEGATIVE_INFINITY;
  let hasNull = false;
  for (const row of grid) {
    for (const value of row) {
      if (value === null || !Number.isFinite(value)) {
        hasNull = true;
      } else {
        if (value < minVal) minVal = value;
        if (value > maxVal) maxVal = value;
      }
    }
  }

  if (!Number.isFinite(minVal) || !Number.isFinite(maxVal)) {
    return null;
  }

  return {
    times,
    bucketMs,
    yRows,
    grid,
    minVal,
    maxVal,
    hasNull,
    valueKind: "count",
  };
}

function buildMatrixGrid(plot: SeriesPlot, bucketNs: number): NormalizedGrid | null {
  if (plot.rows.length === 0 || plot.columns.length === 0) {
    return null;
  }
  const times = plot.rows.map((row) => row.time);
  const bucketMs = Math.max(1, Math.round(bucketNs / NS_PER_MS));

  const yRows: GridRow[] = plot.columns.map((col) => {
    const other = col.group === null;
    const group = col.group ?? null;
    const clickableGroup = !other && col.group !== null && col.group !== undefined;
    return {
      mode: "matrix",
      key: col.key,
      group,
      other,
      clickableGroup,
      axisLabel: col.label,
      fullLabel: col.label,
      kind: col.kind,
    };
  });

  let minVal = Number.POSITIVE_INFINITY;
  let maxVal = Number.NEGATIVE_INFINITY;
  let hasNull = false;
  let hasFinite = false;

  const grid: (number | null)[][] = plot.columns.map((col) =>
    plot.rows.map((row) => {
      const raw = row[col.key];
      if (typeof raw === "number" && Number.isFinite(raw)) {
        hasFinite = true;
        if (raw < minVal) minVal = raw;
        if (raw > maxVal) maxVal = raw;
        return raw;
      }
      hasNull = true;
      return null;
    }),
  );

  if (!hasFinite || !Number.isFinite(minVal) || !Number.isFinite(maxVal)) {
    return null;
  }

  return {
    times,
    bucketMs,
    yRows,
    grid,
    minVal,
    maxVal,
    hasNull,
    valueKind: plot.columns[0]?.kind ?? "number",
  };
}

function cellCoordsFromTarget(target: EventTarget | null): CellCoord | null {
  if (!(target instanceof Element)) return null;
  const cellEl = target.closest("[data-row][data-col]");
  if (!cellEl) return null;
  const row = Number(cellEl.getAttribute("data-row"));
  const col = Number(cellEl.getAttribute("data-col"));
  if (!Number.isInteger(row) || !Number.isInteger(col)) return null;
  return { row, col };
}

function resolveColFromPointer(
  target: EventTarget | null,
  clientX: number,
  svgEl: SVGSVGElement | null,
  groupEl: HTMLDivElement | null,
  yAxisWidth: number,
  plotWidth: number,
  numCols: number,
): number | undefined {
  if (target instanceof Element) {
    const cellEl = target.closest("[data-col]");
    if (cellEl) {
      const raw = Number(cellEl.getAttribute("data-col"));
      if (Number.isInteger(raw) && raw >= 0 && raw < numCols) {
        return raw;
      }
    }
  }
  const rect =
    svgEl && svgEl.getBoundingClientRect().width > 0
      ? svgEl.getBoundingClientRect()
      : groupEl?.getBoundingClientRect();
  if (rect && rect.width > 0 && plotWidth > 0 && numCols > 0) {
    const ratio = (clientX - rect.left - yAxisWidth) / plotWidth;
    const idx = Math.floor(ratio * numCols);
    return Math.max(0, Math.min(numCols - 1, idx));
  }
  return undefined;
}

/**
 * Native SVG 2D heatmap supporting both numeric distribution heatmaps (`shape: "heatmap"`) and
 * time × category matrices (`SeriesPlot`), with sequential `var(--chart-1)` scaling, distinct
 * `null` vs `0` fills, tooltips, 2D keyboard navigation, 8 px drag-zoom, and cell click-through.
 */
export function WidgetHeatmap(props: WidgetHeatmapProps) {
  const { title, mode, onZoom } = props;
  const zone = useTimeZone();

  const normalized = useMemo<NormalizedGrid | null>(() => {
    if (props.mode === "distribution") {
      return buildDistributionGrid(props.answer, props.yKind);
    }
    return buildMatrixGrid(props.plot, props.bucketNs);
  }, [props]);

  const hasData = normalized !== null;

  const boxRef = useRef<HTMLDivElement>(null);
  const groupRef = useRef<HTMLDivElement>(null);
  const svgRef = useRef<SVGSVGElement>(null);
  const [size, setSize] = useState<{ width: number; height: number } | undefined>(undefined);

  // biome-ignore lint/correctness/useExhaustiveDependencies: re-attach observer when heatmap mounts/unmounts
  useEffect(() => {
    const element = boxRef.current;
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
  // biome-ignore lint/correctness/useExhaustiveDependencies: a new key or heatmap mount asks for a measure
  useLayoutEffect(() => {
    const element = boxRef.current;
    if (!element) return;
    const width = element.clientWidth;
    const height = element.clientHeight;
    if (width > 0 && height > 0) {
      setSize((prev) =>
        prev && prev.width === width && prev.height === height ? prev : { width, height },
      );
    }
  }, [layoutKey, hasData]);

  const [focusCell, setFocusCell] = useState<CellCoord | null>(null);
  const [hoverCell, setHoverCell] = useState<CellCoord | null>(null);
  const [pressed, setPressed] = useState(false);
  const [dragShade, setDragShade] = useState<{ start: number; end: number } | null>(null);
  const pressRef = useRef<DragPress | null>(null);
  const swallowClickRef = useRef(false);

  useEffect(() => {
    if (!pressed) return;
    function onDocEscape(event: globalThis.KeyboardEvent) {
      if (event.key !== "Escape" || !pressRef.current) return;
      pressRef.current = null;
      setPressed(false);
      setDragShade(null);
      swallowClickRef.current = true;
    }
    document.addEventListener("keydown", onDocEscape);
    return () => document.removeEventListener("keydown", onDocEscape);
  }, [pressed]);

  const timeRows = useMemo(
    () => (normalized ? normalized.times.map((time) => ({ time })) : []),
    [normalized],
  );
  const style = useMemo(() => axisStyle(timeRows), [timeRows]);

  if (!normalized) {
    return (
      <figure aria-label={title} className="relative m-0 flex min-h-0 flex-1 flex-col">
        <div className="flex flex-1 items-center justify-center p-2">
          <p className="text-center text-caption text-muted-foreground">No data in this range.</p>
        </div>
      </figure>
    );
  }

  const { times, bucketMs, yRows, grid, minVal, maxVal, hasNull, valueKind } = normalized;
  const numRows = yRows.length;
  const numCols = times.length;

  const svgWidth = size?.width ?? DEFAULT_WIDTH;
  const svgHeight = size?.height ?? DEFAULT_HEIGHT;
  const yAxisWidth = mode === "matrix" ? Y_AXIS_WIDTH_MATRIX : Y_AXIS_WIDTH_DISTRIBUTION;
  const plotWidth = Math.max(40, svgWidth - yAxisWidth - RIGHT_MARGIN);
  const plotHeight = Math.max(40, svgHeight - TOP_MARGIN - X_AXIS_HEIGHT);

  const gapX = numCols > 1 && plotWidth > numCols * 3 ? CELL_GAP : 0;
  const gapY = numRows > 1 && plotHeight > numRows * 3 ? CELL_GAP : 0;
  const cellW = (plotWidth - gapX * Math.max(0, numCols - 1)) / numCols;
  const cellH = Math.max(1, (plotHeight - gapY * Math.max(0, numRows - 1)) / numRows);
  const rowPitch = cellH + gapY;
  const labelStep =
    mode === "distribution" && rowPitch < 14 ? Math.ceil(14 / Math.max(1, rowPitch)) : 1;

  const colX = (colIdx: number) => yAxisWidth + colIdx * (cellW + gapX);
  const rowY = (rowIdx: number) => TOP_MARGIN + rowIdx * (cellH + gapY);

  const timeIndex = new Map<number, number>();
  for (let c = 0; c < numCols; c += 1) {
    const t = times[c];
    if (t !== undefined) timeIndex.set(t, c);
  }
  const ticks = xAxisTicks(timeRows, zone === "utc", tickBudget(plotWidth));

  const validCoord = (coord: CellCoord | null): CellCoord | null =>
    coord && coord.row >= 0 && coord.row < numRows && coord.col >= 0 && coord.col < numCols
      ? coord
      : null;

  const validFocus = validCoord(focusCell);
  const validHover = validCoord(hoverCell);
  const activeCoord = validHover ?? validFocus;

  function isCellClickable(rowIdx: number, colIdx: number): boolean {
    const yRow = yRows[rowIdx];
    const value = grid[rowIdx]?.[colIdx] ?? null;
    if (!yRow || value === null) return false;
    if (props.mode === "distribution") {
      return Boolean(props.onCell);
    }
    return Boolean(props.onCell) && yRow.mode === "matrix" && yRow.clickableGroup;
  }

  function activateCell(rowIdx: number, colIdx: number) {
    const yRow = yRows[rowIdx];
    const timeMs = times[colIdx];
    const value = grid[rowIdx]?.[colIdx] ?? null;
    if (!yRow || timeMs === undefined || value === null) return;
    if (props.mode === "distribution" && yRow.mode === "distribution") {
      props.onCell?.({
        timeMs,
        bin: yRow.bin,
        low: yRow.low,
        high: yRow.high,
        isLast: yRow.isLast,
        overflow: yRow.overflow,
        count: value,
      });
    } else if (props.mode === "matrix" && yRow.mode === "matrix" && yRow.clickableGroup) {
      props.onCell?.({
        timeMs,
        group: yRow.group,
        other: yRow.other,
        value,
      });
    }
  }

  function onPointerDown(event: PointerEvent<HTMLDivElement>) {
    swallowClickRef.current = false;
    if (!onZoom || numCols < 2 || event.button !== 0) return;
    if (event.pointerType && event.pointerType !== "mouse") return;
    const col = resolveColFromPointer(
      event.target,
      event.clientX,
      svgRef.current,
      groupRef.current,
      yAxisWidth,
      plotWidth,
      numCols,
    );
    if (col === undefined) return;
    pressRef.current = {
      startCol: col,
      endCol: col,
      startX: event.clientX,
      reach: 0,
      armed: false,
    };
    setPressed(true);
  }

  function onPointerMove(event: PointerEvent<HTMLDivElement>) {
    const current = pressRef.current;
    if (current) {
      current.reach = Math.max(current.reach, Math.abs(event.clientX - current.startX));
      const col = resolveColFromPointer(
        event.target,
        event.clientX,
        svgRef.current,
        groupRef.current,
        yAxisWidth,
        plotWidth,
        numCols,
      );
      let moved = false;
      if (col !== undefined && col !== current.endCol) {
        current.endCol = col;
        moved = true;
      }
      const armed = current.reach >= DRAG_PX && current.endCol !== current.startCol;
      if (moved || armed !== current.armed) {
        current.armed = armed;
        setDragShade(armed ? { start: current.startCol, end: current.endCol } : null);
      }
      if (armed) {
        setHoverCell(null);
        return;
      }
    }
    setHoverCell(cellCoordsFromTarget(event.target));
  }

  function onPointerUp(event: PointerEvent<HTMLDivElement>) {
    const current = pressRef.current;
    pressRef.current = null;
    setPressed(false);
    setDragShade(null);
    if (!current) return;

    current.reach = Math.max(current.reach, Math.abs(event.clientX - current.startX));
    const col = resolveColFromPointer(
      event.target,
      event.clientX,
      svgRef.current,
      groupRef.current,
      yAxisWidth,
      plotWidth,
      numCols,
    );
    if (col !== undefined) {
      current.endCol = col;
    }
    if (!onZoom || current.reach < DRAG_PX) return;

    const low = Math.min(current.startCol, current.endCol);
    const high = Math.max(current.startCol, current.endCol);
    if (high <= low) return;
    const fromMs = times[low];
    const lastMs = times[high];
    if (fromMs === undefined || lastMs === undefined) return;

    swallowClickRef.current = true;
    onZoom(fromMs, lastMs + bucketMs);
  }

  function onPointerLeave() {
    setHoverCell(null);
    if (!pressRef.current) return;
    pressRef.current = null;
    setPressed(false);
    setDragShade(null);
    swallowClickRef.current = true;
  }

  function onClickCapture(event: MouseEvent<HTMLDivElement>) {
    if (swallowClickRef.current) {
      swallowClickRef.current = false;
      event.stopPropagation();
    }
  }

  function onClick(event: MouseEvent<HTMLDivElement>) {
    if (swallowClickRef.current) {
      swallowClickRef.current = false;
      return;
    }
    const coords = cellCoordsFromTarget(event.target);
    if (!coords) return;
    activateCell(coords.row, coords.col);
  }

  function onKeyDown(event: KeyboardEvent<HTMLDivElement>) {
    if (numRows === 0 || numCols === 0) return;
    let next: CellCoord | null | undefined;
    if (event.key === "ArrowRight") {
      next = validFocus
        ? { row: validFocus.row, col: Math.min(numCols - 1, validFocus.col + 1) }
        : { row: 0, col: 0 };
    } else if (event.key === "ArrowLeft") {
      next = validFocus
        ? { row: validFocus.row, col: Math.max(0, validFocus.col - 1) }
        : { row: 0, col: numCols - 1 };
    } else if (event.key === "ArrowDown") {
      next = validFocus
        ? { row: Math.min(numRows - 1, validFocus.row + 1), col: validFocus.col }
        : { row: 0, col: 0 };
    } else if (event.key === "ArrowUp") {
      next = validFocus
        ? { row: Math.max(0, validFocus.row - 1), col: validFocus.col }
        : { row: numRows - 1, col: 0 };
    } else if (event.key === "Home") {
      next = { row: validFocus?.row ?? 0, col: 0 };
    } else if (event.key === "End") {
      next = { row: validFocus?.row ?? 0, col: numCols - 1 };
    } else if (event.key === "Escape") {
      next = null;
    } else if ((event.key === "Enter" || event.key === " ") && validFocus) {
      event.preventDefault();
      activateCell(validFocus.row, validFocus.col);
      return;
    }
    if (next === undefined) return;
    event.preventDefault();
    setHoverCell(null);
    setFocusCell(next);
  }

  const activeYRow = activeCoord ? yRows[activeCoord.row] : undefined;
  const activeTimeMs = activeCoord ? times[activeCoord.col] : undefined;
  const activeValue = activeCoord ? (grid[activeCoord.row]?.[activeCoord.col] ?? null) : null;

  const focusYRow = validFocus ? yRows[validFocus.row] : undefined;
  const focusTimeMs = validFocus ? times[validFocus.col] : undefined;
  const focusValue = validFocus ? (grid[validFocus.row]?.[validFocus.col] ?? null) : null;
  const focusAnnouncement =
    focusYRow && focusTimeMs !== undefined
      ? `${formatTimestamp(new Date(focusTimeMs).toISOString(), zone, style)}, ${focusYRow.fullLabel}: ${
          focusValue === null ? "No data" : formatValue(focusYRow.kind, focusValue)
        }`
      : "";

  const dragRect =
    dragShade && dragShade.start !== dragShade.end
      ? (() => {
          const low = Math.min(dragShade.start, dragShade.end);
          const high = Math.max(dragShade.start, dragShade.end);
          const x = colX(low);
          const width = colX(high) + cellW - x;
          return { x, width };
        })()
      : null;

  const tooltipStyle =
    activeCoord && !dragRect
      ? (() => {
          const cx = colX(activeCoord.col) + cellW / 2;
          const cy = rowY(activeCoord.row);
          const horiz =
            cx > svgWidth / 2
              ? { right: Math.max(4, svgWidth - colX(activeCoord.col)) }
              : { left: Math.max(4, colX(activeCoord.col) + cellW + 4) };
          if (cy + cellH + 76 <= svgHeight) {
            return { ...horiz, top: cy + cellH + 4 };
          }
          if (cy >= 76) {
            return { ...horiz, bottom: svgHeight - cy + 4 };
          }
          return { ...horiz, top: Math.max(4, Math.min(svgHeight - 76, cy)) };
        })()
      : undefined;

  const minColor = cellFill(mode, minVal, minVal, maxVal);
  const maxColor = cellFill(mode, maxVal, minVal, maxVal);

  return (
    <figure aria-label={title} className="relative m-0 flex min-h-0 flex-1 flex-col select-none">
      {/* biome-ignore lint/a11y/useSemanticElements: a heatmap is a focusable group with a 2D keyboard model */}
      <div
        ref={groupRef}
        role="group"
        aria-roledescription="heatmap"
        // biome-ignore lint/a11y/noNoninteractiveTabindex: the heatmap is one keyboard stop (D-C-3)
        tabIndex={0}
        aria-label={title}
        className="focus-ring relative flex min-h-0 flex-1 flex-col rounded-sm"
        onKeyDown={onKeyDown}
        onBlur={(event) => {
          if (!event.currentTarget.contains(event.relatedTarget)) {
            setFocusCell(null);
          }
        }}
        onPointerDown={onPointerDown}
        onPointerMove={onPointerMove}
        onPointerUp={onPointerUp}
        onPointerLeave={onPointerLeave}
        onClickCapture={onClickCapture}
        onClick={onClick}
      >
        <div ref={boxRef} className="relative min-h-0 w-full flex-1">
          <svg
            ref={svgRef}
            role="img"
            aria-label={title}
            width={svgWidth}
            height={svgHeight}
            className="block"
          >
            {yRows.map((yRow, rowIdx) => {
              if (
                labelStep > 1 &&
                rowIdx !== 0 &&
                rowIdx !== numRows - 1 &&
                (rowIdx % labelStep !== 0 || numRows - 1 - rowIdx < labelStep)
              ) {
                return null;
              }
              return (
                <text
                  key={yRow.key}
                  x={yAxisWidth - 8}
                  y={rowY(rowIdx) + cellH / 2}
                  textAnchor="end"
                  dominantBaseline="central"
                  fontSize={AXIS_TICK.fontSize}
                  fontFamily={AXIS_TICK.fontFamily}
                  fill={AXIS_TICK.fill}
                >
                  {truncateYLabel(yRow.axisLabel)}
                </text>
              );
            })}

            {grid.map((rowValues, rowIdx) => {
              const rowKey = yRows[rowIdx]?.key ?? String(rowIdx);
              return rowValues.map((value, colIdx) => {
                const colTime = times[colIdx] ?? colIdx;
                const isActive =
                  activeCoord !== null && activeCoord.row === rowIdx && activeCoord.col === colIdx;
                const clickable = isCellClickable(rowIdx, colIdx);
                return (
                  <rect
                    key={`${rowKey}:${colTime}`}
                    data-row={rowIdx}
                    data-col={colIdx}
                    x={colX(colIdx)}
                    y={rowY(rowIdx)}
                    width={cellW}
                    height={cellH}
                    rx={2}
                    ry={2}
                    fill={cellFill(mode, value, minVal, maxVal)}
                    stroke={isActive ? "var(--foreground)" : undefined}
                    strokeWidth={isActive ? 1.5 : undefined}
                    className={clickable ? "cursor-pointer" : undefined}
                  />
                );
              });
            })}

            {dragRect ? (
              <rect
                data-testid="heatmap-drag-selection"
                x={dragRect.x}
                y={TOP_MARGIN}
                width={dragRect.width}
                height={plotHeight}
                rx={2}
                fill="var(--ring)"
                fillOpacity={0.18}
                stroke="var(--ring)"
                strokeWidth={1}
                pointerEvents="none"
              />
            ) : null}

            {ticks.map((tickTime) => {
              const colIdx = timeIndex.get(tickTime);
              if (colIdx === undefined) return null;
              return (
                <text
                  key={tickTime}
                  x={colX(colIdx) + cellW / 2}
                  y={TOP_MARGIN + plotHeight + 16}
                  textAnchor="middle"
                  fontSize={AXIS_TICK.fontSize}
                  fontFamily={AXIS_TICK.fontFamily}
                  fill={AXIS_TICK.fill}
                >
                  {formatTick(tickTime, zone, style)}
                </text>
              );
            })}
          </svg>

          {activeCoord && activeYRow && activeTimeMs !== undefined && tooltipStyle ? (
            <div
              role="tooltip"
              className="pointer-events-none absolute z-20 grid min-w-36 max-w-64 gap-1 rounded-lg border bg-popover px-2.5 py-1.5 text-caption text-popover-foreground card-elevated"
              style={tooltipStyle}
            >
              <div className="font-mono text-muted-foreground">
                {formatTimestamp(new Date(activeTimeMs).toISOString(), zone, style)}
              </div>
              <div className="font-medium break-words text-foreground">{activeYRow.fullLabel}</div>
              <div className="flex items-center justify-between gap-3">
                <span className="text-muted-foreground">
                  {props.mode === "distribution" ? "Count" : "Value"}
                </span>
                <span className="font-mono text-foreground tabular-nums">
                  {activeValue === null ? "—" : formatValue(activeYRow.kind, activeValue)}
                </span>
              </div>
            </div>
          ) : null}
        </div>

        <div className="flex flex-wrap items-center justify-end gap-x-3 gap-y-1 pt-1 text-caption text-muted-foreground">
          <div className="flex items-center gap-1.5">
            <span className="font-mono tabular-nums">{formatValue(valueKind, minVal)}</span>
            <span
              aria-hidden="true"
              className="inline-block h-2.5 w-20 rounded-[2px] border border-border/50"
              style={{
                background: `linear-gradient(to right, ${minColor}, ${maxColor})`,
              }}
            />
            <span className="font-mono tabular-nums">{formatValue(valueKind, maxVal)}</span>
          </div>
          {mode === "matrix" && hasNull ? (
            <span className="flex items-center gap-1.5">
              <span
                aria-hidden="true"
                className="inline-block size-2.5 shrink-0 rounded-[2px] border border-border/50"
                style={{ backgroundColor: NULL_FILL }}
              />
              <span>Null</span>
            </span>
          ) : null}
        </div>

        <p className="sr-only" aria-live="polite">
          {focusAnnouncement}
        </p>
      </div>
    </figure>
  );
}
