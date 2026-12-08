import { type HttpHandler, HttpResponse, http } from "msw";
import type { Schema } from "@/api/types";
import { type Chip, type ChipValue, type Field, parseChip, splitConjuncts } from "@/lib/dsl/dsl";
import {
  bucketWidth,
  type Dataset,
  percentile,
  rfc3339,
  scoreNumber,
  visibleTraces,
} from "@/mocks/generated/dataset";

const PROJECT = "/api/v1/projects/:project";
const MS_PER_NS = 1_000_000;
/** The most groups a dashboard's split keeps (spec 05 § Dashboard queries). */
const DASHBOARD_LIMIT = 20;

type Body = Schema<"WidgetQueryRequest">;
type Query = Schema<"WidgetQueryBody">;
type Measure = Schema<"MeasureBody">;
type Source = Schema<"WidgetSourceBody">;
type Trace = Schema<"TraceSummary">;
type Cell = string | number | boolean | null | string[];
/** One source row. `__time` is the start of its trace, in epoch milliseconds. */
type Row = Record<string, Cell>;
type Predicate = (row: Row) => boolean;

/**
 * The columns each source's rows carry. A filter names only these: anything else (a map key, a
 * score function, a column the mock does not model) is refused with `invalid_filter`.
 */
const COLUMNS: Record<Source, ReadonlySet<string>> = {
  traces: new Set([
    "trace_id",
    "name",
    "status",
    "environment",
    "release",
    "user_id",
    "session_id",
    "models",
    "tags",
    "duration_ns",
    "span_count",
    "error_count",
    "llm_count",
    "input_tokens",
    "output_tokens",
    "cache_read_tokens",
    "cache_write_tokens",
    "reasoning_tokens",
    "total_tokens",
    "cost_total",
  ]),
  spans: new Set([
    "trace_id",
    "span_kind",
    "model",
    "name",
    "status",
    "environment",
    "release",
    "user_id",
    "session_id",
    "tags",
    "duration_ns",
    "ttft_ns",
    "input_tokens",
    "output_tokens",
    "total_tokens",
    "cache_read_tokens",
    "cache_write_tokens",
    "reasoning_tokens",
    "cost_total",
    "cost_input",
    "cost_output",
    "service_name",
    "provider",
    "operation",
  ]),
  scores: new Set(["name", "source", "value_num", "data_type", "target", "value_str"]),
};

/** A `metadata['key']` field: every source but scores reads its trace's metadata. */
const METADATA_FIELD = /^metadata\['([^']+)'\]$/;

/** Whether `field` names a column of `source`'s rows, a metadata key included. */
function hasColumn(source: Source, field: string): boolean {
  return COLUMNS[source].has(field) || (source !== "scores" && METADATA_FIELD.test(field));
}

/**
 * The `metadata['key']` cells of a trace. The normalizer stores plain strings (`claude-code`); the generated
 * `user.*` values are JSON-encoded, so a JSON string is decoded.
 */
function metadataCells(trace: Trace): Row {
  const cells: Row = {};
  for (const [key, value] of Object.entries(trace.metadata ?? {})) {
    cells[`metadata['${key}']`] = decodeMetadata(value);
  }
  return cells;
}

function decodeMetadata(value: string): string {
  if (!value.startsWith('"')) {
    return value;
  }
  try {
    const parsed: unknown = JSON.parse(value);
    return typeof parsed === "string" ? parsed : value;
  } catch {
    return value;
  }
}

/** List columns: a row counts under each of its values. */
const LIST_COLUMNS: ReadonlySet<string> = new Set(["models", "tags"]);

/** A filter or a field the mock cannot evaluate. The path names where it was written. */
class Unsupported extends Error {
  constructor(readonly path: string) {
    super("unsupported");
  }
}

/**
 * The widget query endpoint (spec 05 § Dashboard queries) over the generated dataset, so that the
 * dashboard runs in the large mock. A traces widget reads the visible traces, a spans widget one
 * row per (trace, model) and a scores widget one row per score. Spans carry the trace's tokens and
 * cost split equally across its models, and its duration divided by the number of models; there
 * is no time to first token, and no cache tokens. So the TTFT widget is empty here, and the token
 * and LLM latency widgets show these approximations.
 */
export function widgetQueryHandler(dataset: Dataset, prefix: string = PROJECT): HttpHandler {
  return http.post(`${prefix}/dashboards/query`, async ({ request }) => {
    const body = (await request.json()) as Body;
    try {
      return HttpResponse.json(answer(dataset, body));
    } catch (error) {
      if (error instanceof Unsupported) {
        return unsupported(error.path);
      }
      throw error;
    }
  });
}

function unsupported(path: string): Response {
  return HttpResponse.json(
    {
      type: "about:blank",
      title: "Bad Request",
      status: 400,
      code: "invalid_filter",
      detail: "The mock cannot evaluate this filter.",
      errors: [
        {
          field: path,
          message: "The mock cannot evaluate this filter.",
          position: { line: 1, column: 1 },
        },
      ],
    },
    { status: 400, headers: { "Content-Type": "application/problem+json" } },
  );
}

export function answerWidgetQuery(dataset: Dataset, body: Body): Schema<"WidgetQueryResponse"> {
  // Match HttpResponse.json() serialization (e.g. undefined array entries become null).
  return JSON.parse(JSON.stringify(answer(dataset, body))) as Schema<"WidgetQueryResponse">;
}

function answer(dataset: Dataset, body: Body) {
  const query = body.query;
  const from = Date.parse(body.from);
  const to = Date.parse(body.to);
  const previousFrom = from - (to - from);
  const start = body.shape === "total" && body.compare ? previousFrom : from;
  // A filter that names `environment` lifts the evaluation exclusion (spec 05 § Default exclusions).
  const texts = [body.filter, query.filter, ...query.measures.map((measure) => measure.where)];
  const names = texts.some((text) => text !== undefined && /\benvironment\b/i.test(text));
  const visible = visibleTraces(
    dataset.traces,
    body.include_eval === true || names,
    body.include_experiments === true,
  );
  const dashboardFilter = body.filter ? compile(body.filter, COLUMNS.traces, "filter") : undefined;
  const traces = visible.filter((trace) => {
    const startsAt = Date.parse(trace.start_time);
    if (startsAt < start || startsAt >= to) {
      return false;
    }
    return dashboardFilter === undefined || dashboardFilter(traceRow(trace));
  });
  const rows = sourceRows(query.source, traces).filter((row) => {
    const time = row.__time as number;
    return time >= start && time < to;
  });
  const widgetFilter = query.filter
    ? compile(query.filter, COLUMNS[query.source], "query.filter")
    : undefined;
  const scoped = widgetFilter ? rows.filter(widgetFilter) : rows;
  const measures = query.measures.map((measure, index) => ({
    measure,
    where: measure.where
      ? compile(measure.where, COLUMNS[query.source], `query.measures[${index}].where`)
      : undefined,
  }));
  for (const { measure } of measures) {
    checkField(measure, query.source);
  }
  const current = scoped.filter((row) => (row.__time as number) >= from);
  const previous = scoped.filter((row) => (row.__time as number) < from);
  if (body.shape === "heatmap") {
    return heatmapAnswer(body, query, current, from, to);
  }
  if (body.shape === "sankey") {
    return sankeyAnswer(query, measures, current);
  }
  const groups = groupsOf(body, query, current);

  if (body.shape === "total") {
    return {
      shape: "total" as const,
      rows: groups.map((group) => ({
        ...(group.group === undefined ? {} : { group: group.group }),
        other: group.other,
        values: measures.map(({ measure, where }) =>
          aggregate(measure, where, current.filter(group.match)),
        ),
        ...(body.compare
          ? {
              previous: measures.map(({ measure, where }) =>
                aggregate(measure, where, previous.filter(group.match)),
              ),
            }
          : {}),
      })),
    };
  }
  const width = bucketWidth(body.bucket, from, to);
  const series = groups.flatMap((group) =>
    measures.map(({ measure, where }, index) => {
      const inGroup = current.filter(group.match);
      const byBucket = new Map<number, Row[]>();
      for (const row of inGroup) {
        const start = bucketStart(row.__time as number, width);
        byBucket.set(start, [...(byBucket.get(start) ?? []), row]);
      }
      const points = [...byBucket.keys()]
        .sort((left, right) => left - right)
        .map((start) => {
          const bucketRows = byBucket.get(start) ?? [];
          const value = aggregate(measure, where, bucketRows);
          return {
            time: rfc3339(start),
            rows: bucketRows.length,
            ...(value === undefined ? {} : { value }),
          };
        });
      return {
        measure: index,
        ...(group.group === undefined ? {} : { group: group.group }),
        other: group.other,
        points,
      };
    }),
  );
  return { shape: "series" as const, bucket_ns: width * MS_PER_NS, series };
}

/** The traces row of one trace. */
function traceRow(trace: Trace): Row {
  return {
    trace_id: trace.trace_id,
    name: trace.name ?? null,
    status: trace.status ?? null,
    environment: trace.environment ?? null,
    release: trace.release ?? null,
    user_id: trace.user_id ?? null,
    session_id: trace.session_id ?? null,
    models: trace.models,
    tags: trace.tags,
    duration_ns: trace.duration_ns,
    span_count: trace.span_count,
    error_count: trace.error_count,
    llm_count: trace.llm_count,
    input_tokens: trace.input_tokens ?? null,
    output_tokens: trace.output_tokens ?? null,
    cache_read_tokens: trace.cache_read_tokens ?? null,
    cache_write_tokens: trace.cache_write_tokens ?? null,
    reasoning_tokens: trace.reasoning_tokens ?? null,
    total_tokens: trace.total_tokens ?? null,
    cost_total: trace.cost_total ?? null,
    ...metadataCells(trace),
    __time: Date.parse(trace.start_time),
  };
}

function providerOfModel(model: string): string {
  if (model.startsWith("claude-")) {
    return "anthropic";
  }
  if (
    model.startsWith("gpt-") ||
    model.startsWith("o1") ||
    model.startsWith("o3") ||
    model.startsWith("o4")
  ) {
    return "openai";
  }
  if (model.startsWith("gemini-")) {
    return "google";
  }
  return "other";
}

/** One spans row per model of the trace, with the trace's tokens and cost split equally. */
function spanRows(trace: Trace): Row[] {
  const count = trace.models.length;
  const share = (value: number | undefined): number | null =>
    value === undefined ? null : value / count;
  return trace.models.map((model) => ({
    trace_id: trace.trace_id,
    span_kind: "llm",
    model,
    name: trace.name ?? null,
    status: trace.status ?? null,
    environment: trace.environment ?? null,
    release: trace.release ?? null,
    user_id: trace.user_id ?? null,
    session_id: trace.session_id ?? null,
    tags: trace.tags,
    duration_ns: trace.duration_ns / count,
    ttft_ns: null,
    input_tokens: share(trace.input_tokens),
    output_tokens: share(trace.output_tokens),
    total_tokens: share(trace.total_tokens),
    cache_read_tokens: share(trace.cache_read_tokens ?? undefined),
    cache_write_tokens: share(trace.cache_write_tokens ?? undefined),
    reasoning_tokens: null,
    cost_total: share(trace.cost_total),
    cost_input: null,
    cost_output: null,
    service_name: null,
    provider: providerOfModel(model),
    operation: null,
    ...metadataCells(trace),
    __time: Date.parse(trace.start_time),
  }));
}

/** One scores row per score of the trace, at the trace's start. */
function scoreRows(trace: Trace): Row[] {
  return trace.scores.map((score) => ({
    name: score.name,
    source: score.source,
    value_num: scoreNumber(score) ?? null,
    data_type: score.value.data_type,
    target: "trace",
    value_str:
      score.value.data_type === "categorical"
        ? score.value.value.label
        : score.value.data_type === "text"
          ? score.value.value
          : null,
    __time: Date.parse(trace.start_time),
  }));
}

function sourceRows(source: Source, traces: readonly Trace[]): Row[] {
  if (source === "traces") {
    return traces.map(traceRow);
  }
  if (source === "spans") {
    return traces.flatMap(spanRows);
  }
  return traces.flatMap(scoreRows);
}

/** Compiles a filter (spec 05 DSL) into a predicate over rows. Anything it does not model is refused. */
function compile(text: string, columns: ReadonlySet<string>, path: string): Predicate {
  const withMetadata = columns !== COLUMNS.scores;
  const predicates = splitConjuncts(text).map((conjunct) =>
    predicateOf(parseChip(conjunct.text), columns, withMetadata, path),
  );
  return (row) => predicates.every((predicate) => predicate(row));
}

/**
 * A predicate over traces for `filter`, or undefined when the mock cannot evaluate it. The trace
 * list uses it (M13), with the same columns as a traces widget.
 */
export function tracePredicate(filter: string): ((trace: Trace) => boolean) | undefined {
  try {
    const predicate = compile(filter, COLUMNS.traces, "filter");
    return (trace) => predicate(traceRow(trace));
  } catch (error) {
    if (error instanceof Unsupported) {
      return undefined;
    }
    throw error;
  }
}

function predicateOf(
  chip: Chip,
  columns: ReadonlySet<string>,
  withMetadata: boolean,
  path: string,
): Predicate {
  switch (chip.kind) {
    case "compare": {
      const column = plainColumn(chip.field, columns, withMetadata, path);
      return comparison(column, chip.op, chip.value, path);
    }
    case "null": {
      const column = plainColumn(chip.field, columns, withMetadata, path);
      return (row) => {
        const isNull = row[column] === null || row[column] === undefined;
        return chip.negated ? !isNull : isNull;
      };
    }
    case "in": {
      const column = plainColumn(chip.field, columns, withMetadata, path);
      const values = chip.values.map((value) => scalar(value, path));
      return (row) => {
        const cell = row[column];
        if (cell === null || cell === undefined) {
          return false;
        }
        const hit = Array.isArray(cell)
          ? values.some((value) => cell.includes(String(value)))
          : values.some((value) => cell === value);
        return chip.negated ? !hit : hit;
      };
    }
    case "contains": {
      const column = plainColumn(chip.field, columns, withMetadata, path);
      if (!LIST_COLUMNS.has(column)) {
        throw new Unsupported(path);
      }
      return (row) => {
        const cell = row[column];
        return Array.isArray(cell) && chip.values.every((value) => cell.includes(value));
      };
    }
    default:
      throw new Unsupported(path);
  }
}

function plainColumn(
  field: Field,
  columns: ReadonlySet<string>,
  withMetadata: boolean,
  path: string,
): string {
  if (withMetadata && "key" in field && field.column === "metadata") {
    return `metadata['${field.key}']`;
  }
  if (!("column" in field) || "key" in field || !columns.has(field.column)) {
    throw new Unsupported(path);
  }
  return field.column;
}

function comparison(column: string, op: string, value: ChipValue, path: string): Predicate {
  const target = scalar(value, path);
  const tests: Record<string, (left: string | number, right: string | number) => boolean> = {
    "=": (left, right) => left === right,
    "!=": (left, right) => left !== right,
    "<>": (left, right) => left !== right,
    "<": (left, right) => left < right,
    "<=": (left, right) => left <= right,
    ">": (left, right) => left > right,
    ">=": (left, right) => left >= right,
  };
  const test = tests[op];
  if (!test) {
    throw new Unsupported(path);
  }
  return (row) => {
    const cell = row[column];
    if (cell === null || cell === undefined || Array.isArray(cell) || typeof cell === "boolean") {
      return false;
    }
    if (typeof cell !== typeof target) {
      return false;
    }
    return test(cell, target);
  };
}

function scalar(value: ChipValue, path: string): string | number {
  if (value.kind === "boolean") {
    throw new Unsupported(path);
  }
  return value.value;
}

/** A measure's field, when it has one, must be a column of its source. */
function checkField(measure: Measure, source: Source): void {
  if (measure.field !== undefined && !COLUMNS[source].has(measure.field)) {
    throw new Unsupported("query.measures.field");
  }
}

/** The values of a row under a field: each list item, or the one value, or none when null. */
function valuesOf(row: Row, field: string): (string | number)[] {
  const cell = row[field];
  if (Array.isArray(cell)) {
    return cell;
  }
  if (cell === null || cell === undefined || typeof cell === "boolean") {
    return [];
  }
  return [cell];
}

function numberOf(row: Row, field: string | undefined): number | undefined {
  if (field === undefined) {
    return undefined;
  }
  const cell = row[field];
  return typeof cell === "number" ? cell : undefined;
}

/**
 * One measure over rows, as the spec aggregates it: `count` and `rate` over all rows, the others
 * over the numeric values. `undefined` when there is nothing to aggregate (a gap).
 */
function aggregate(
  measure: Measure,
  where: Predicate | undefined,
  rows: readonly Row[],
): number | undefined {
  const matched = where ? rows.filter(where) : rows;
  switch (measure.agg) {
    case "count":
      return matched.length;
    case "count_distinct": {
      const field = measure.field ?? "";
      return new Set(matched.flatMap((row) => valuesOf(row, field))).size;
    }
    case "rate":
      return rows.length === 0 ? undefined : matched.length / rows.length;
    default: {
      const numbers = matched
        .map((row) => numberOf(row, measure.field))
        .filter((value): value is number => value !== undefined);
      if (numbers.length === 0) {
        return undefined;
      }
      return numeric(measure.agg, numbers);
    }
  }
}

function numeric(agg: Measure["agg"], numbers: readonly number[]): number | undefined {
  const sum = numbers.reduce((total, value) => total + value, 0);
  switch (agg) {
    case "sum":
      return sum;
    case "avg":
      return sum / numbers.length;
    case "min":
      return Math.min(...numbers);
    case "max":
      return Math.max(...numbers);
    case "p50":
      return percentile(numbers, 50);
    case "p75":
      return percentile(numbers, 75);
    case "p90":
      return percentile(numbers, 90);
    case "p95":
      return percentile(numbers, 95);
    case "p99":
      return percentile(numbers, 99);
    default:
      return undefined;
  }
}

/** A group of rows: `match` tells whether a row belongs to it. */
type GroupSpec = { group?: string; other: boolean; match: (row: Row) => boolean };

/**
 * The groups of a query. Without a split there is one group of every row. A breakdown keeps its
 * `limit` values (default 5) and `other` (default true) is one more group of the rows having any
 * other value. The dashboard's split (`group_by`) is a breakdown with `limit: 20, other: false`,
 * and is ignored when the query has its own breakdown, and for scores. The kept values are the
 * `limit` values with the largest first measure over the rows, nulls last, then by value
 * ascending (spec 05 § Dashboard queries).
 */
function groupsOf(body: Body, query: Query, rows: readonly Row[]): GroupSpec[] {
  const breakdown = query.breakdown;
  const dashboardSplit =
    body.group_by && query.source !== "scores"
      ? groupColumn(body.group_by, query.source)
      : undefined;
  const field = breakdown?.field ?? dashboardSplit;
  if (field === undefined) {
    return [{ other: false, match: () => true }];
  }
  if (breakdown && !hasColumn(query.source, field)) {
    throw new Unsupported("query.breakdown");
  }
  const limit = breakdown ? (breakdown.limit ?? 5) : DASHBOARD_LIMIT;
  const other = breakdown ? (breakdown.other ?? true) : false;
  const values = [...new Set(rows.flatMap((row) => valuesOf(row, field).map(String)))];
  const first = query.measures[0];
  const firstWhere = first?.where
    ? compile(first.where, COLUMNS[query.source], "query.measures[0].where")
    : undefined;
  const ranked = values
    .map((value) => {
      const inValue = rows.filter((row) =>
        valuesOf(row, field).some((item) => String(item) === value),
      );
      const total = first ? aggregate(first, firstWhere, inValue) : undefined;
      return { value, total: total ?? Number.NEGATIVE_INFINITY };
    })
    .sort((left, right) => right.total - left.total || left.value.localeCompare(right.value));
  const kept = ranked.slice(0, limit).map((item) => item.value);
  const keptSet = new Set(kept);
  const specs: GroupSpec[] = kept.map((value) => ({
    group: value,
    other: false,
    match: (row: Row) => valuesOf(row, field).some((item) => String(item) === value),
  }));
  if (other) {
    specs.push({
      other: true,
      match: (row: Row) => valuesOf(row, field).some((item) => !keptSet.has(String(item))),
    });
  }
  return specs;
}

/** The column a dashboard split reads: a trace counts under each of its `models`. */
function groupColumn(groupBy: string, source: Source): string {
  if (groupBy === "model" && source === "traces") {
    return "models";
  }
  return groupBy;
}

function bucketStart(time: number, width: number): number {
  return Math.floor(time / width) * width;
}

function heatmapAnswer(
  body: Body,
  query: Query,
  current: readonly Row[],
  from: number,
  to: number,
) {
  const bins = query.bins;
  if (!bins) {
    throw new Unsupported("query.bins");
  }
  if (!COLUMNS[query.source].has(bins.field)) {
    throw new Unsupported("query.bins.field");
  }
  const width = bucketWidth(body.bucket, from, to);
  const bucketNs = width * MS_PER_NS;
  const finiteRows: { row: Row; value: number }[] = [];
  for (const row of current) {
    const value = row[bins.field];
    if (typeof value === "number" && Number.isFinite(value)) {
      finiteRows.push({ row, value });
    }
  }
  if (finiteRows.length === 0) {
    return {
      shape: "heatmap" as const,
      bucket_ns: bucketNs,
      y_field: bins.field,
      y_edges: [] as number[],
      overflow: false,
      cells: [] as Schema<"HeatmapCell">[],
    };
  }
  const values = finiteRows.map((entry) => entry.value);
  let min = Number.POSITIVE_INFINITY;
  let max = Number.NEGATIVE_INFINITY;
  let minPos: number | undefined;
  for (const value of values) {
    if (value < min) {
      min = value;
    }
    if (value > max) {
      max = value;
    }
    if (value > 0 && (minPos === undefined || value < minPos)) {
      minPos = value;
    }
  }
  const p99 = percentile(values, 99) ?? max;
  const count = bins.count ?? 12;
  const scale = bins.scale ?? "log";
  const { yEdges, overflow } = computeHeatmapEdges(min, max, p99, minPos, count, scale);
  if (yEdges.length < 2) {
    return {
      shape: "heatmap" as const,
      bucket_ns: bucketNs,
      y_field: bins.field,
      y_edges: [] as number[],
      overflow: false,
      cells: [] as Schema<"HeatmapCell">[],
    };
  }
  const numBins = yEdges.length - 1;
  const byTime = new Map<number, Map<number, number>>();
  for (const { row, value } of finiteRows) {
    let bin = numBins - 1;
    for (let index = 0; index < numBins - 1; index += 1) {
      const upper = yEdges[index + 1];
      if (upper !== undefined && value < upper) {
        bin = index;
        break;
      }
    }
    const timeMs = bucketStart(row.__time as number, width);
    let binsMap = byTime.get(timeMs);
    if (!binsMap) {
      binsMap = new Map<number, number>();
      byTime.set(timeMs, binsMap);
    }
    binsMap.set(bin, (binsMap.get(bin) ?? 0) + 1);
  }
  const cells: Schema<"HeatmapCell">[] = [];
  for (const timeMs of [...byTime.keys()].sort((left, right) => left - right)) {
    const binsMap = byTime.get(timeMs);
    if (!binsMap) {
      continue;
    }
    const time = rfc3339(timeMs);
    for (const bin of [...binsMap.keys()].sort((left, right) => left - right)) {
      const cellCount = binsMap.get(bin);
      if (cellCount !== undefined && cellCount > 0) {
        cells.push({ time, bin, count: cellCount });
      }
    }
  }
  return {
    shape: "heatmap" as const,
    bucket_ns: bucketNs,
    y_field: bins.field,
    y_edges: yEdges,
    overflow,
    cells,
  };
}

function computeHeatmapEdges(
  min: number,
  max: number,
  p99: number,
  minPos: number | undefined,
  count: number,
  scale: Schema<"BinScaleBody">,
): { yEdges: number[]; overflow: boolean } {
  if (!Number.isFinite(min) || !Number.isFinite(max) || min > max || count < 1) {
    return { yEdges: [], overflow: false };
  }
  if (min === max) {
    return { yEdges: [min, max], overflow: false };
  }
  const p99Clamped = Number.isFinite(p99) ? Math.min(max, Math.max(min, p99)) : max;
  let cap: number;
  let overflow: boolean;
  let regularBins: number;
  if (count >= 2 && p99Clamped > min && max > p99Clamped) {
    cap = p99Clamped;
    overflow = true;
    regularBins = count - 1;
  } else {
    cap = max;
    overflow = false;
    regularBins = count;
  }

  const edges: number[] = [];
  const useLog =
    scale === "log" &&
    cap > 0 &&
    minPos !== undefined &&
    Number.isFinite(minPos) &&
    minPos > 0 &&
    minPos < cap;

  if (useLog) {
    if (min <= 0 && regularBins >= 2) {
      edges.push(min);
      pushLogEdges(edges, minPos, cap, regularBins - 1);
    } else if (min > 0) {
      pushLogEdges(edges, min, cap, regularBins);
    } else {
      pushLinearEdges(edges, min, cap, regularBins);
    }
  } else {
    pushLinearEdges(edges, min, cap, regularBins);
  }

  if (overflow) {
    edges.push(max);
  }

  const deduped: number[] = [];
  for (const edge of edges) {
    if (!Number.isFinite(edge)) {
      continue;
    }
    const prev = deduped.at(-1);
    if (prev === undefined || edge > prev) {
      deduped.push(edge);
    }
  }
  if (deduped.length < 2) {
    return { yEdges: [min, max], overflow: false };
  }
  return { yEdges: deduped, overflow: overflow && deduped.length >= 3 };
}

function pushLinearEdges(out: number[], lo: number, hi: number, n: number): void {
  const span = hi - lo;
  out.push(lo);
  for (let index = 1; index < n; index += 1) {
    const t = index / n;
    const value = Number.isFinite(span) ? lo + span * t : lo * (1 - t) + hi * t;
    if (Number.isFinite(value) && value > lo && value < hi) {
      out.push(value);
    }
  }
  out.push(hi);
}

function pushLogEdges(out: number[], lo: number, hi: number, n: number): void {
  const lnLo = Math.log(lo);
  const lnHi = Math.log(hi);
  out.push(lo);
  for (let index = 1; index < n; index += 1) {
    const t = index / n;
    const value = Math.exp(lnLo + (lnHi - lnLo) * t);
    if (Number.isFinite(value) && value > lo && value < hi) {
      out.push(value);
    }
  }
  out.push(hi);
}

const DEFAULT_SANKEY_LIMIT = 6;
const MAX_SANKEY_LIMIT = 12;

function cmpStr(left: string, right: string): number {
  return left < right ? -1 : left > right ? 1 : 0;
}

function sankeyAnswer(
  query: Query,
  measures: readonly { measure: Measure; where: Predicate | undefined }[],
  current: readonly Row[],
) {
  if (query.breakdown !== undefined) {
    throw new Unsupported("query.breakdown");
  }
  const stages = query.stages;
  if (!stages || stages.length < 2 || stages.length > 3) {
    throw new Unsupported("query.stages");
  }
  const seenFields = new Set<string>();
  for (const stage of stages) {
    if (
      LIST_COLUMNS.has(stage.field) ||
      !hasColumn(query.source, stage.field) ||
      seenFields.has(stage.field)
    ) {
      throw new Unsupported("query.stages");
    }
    const limit = stage.limit ?? DEFAULT_SANKEY_LIMIT;
    if (!Number.isInteger(limit) || limit < 1 || limit > MAX_SANKEY_LIMIT) {
      throw new Unsupported("query.stages");
    }
    seenFields.add(stage.field);
  }
  const first = measures[0];
  if (
    !first ||
    measures.length !== 1 ||
    (first.measure.agg !== "count" && first.measure.agg !== "sum")
  ) {
    throw new Unsupported("query.measures");
  }
  if (
    first.where !== undefined ||
    (first.measure.where !== undefined && first.measure.where.trim() !== "")
  ) {
    throw new Unsupported("query.measures[0].where");
  }
  if (first.measure.agg === "sum" && query.source === "scores") {
    throw new Unsupported("query.measures.field");
  }
  const isSum = first.measure.agg === "sum";
  const sumField = first.measure.field;
  const emptyResult = () => ({
    shape: "sankey" as const,
    stages: stages.map((stage) => ({ field: stage.field, nodes: [] })),
    links: [],
  });

  const population = current.filter((row) => {
    for (const stage of stages) {
      const value = row[stage.field];
      if (typeof value !== "string" || value === "") {
        return false;
      }
    }
    if (isSum) {
      const num = sumField === undefined ? undefined : row[sumField];
      if (typeof num !== "number" || !Number.isFinite(num) || num <= 0) {
        return false;
      }
    }
    return true;
  });
  if (population.length === 0) {
    return emptyResult();
  }

  const rowWeight = (row: Row): number =>
    isSum && sumField !== undefined ? (row[sumField] as number) : 1;

  // Pass 1: rank top-limit labels per stage over the uniform population.
  const topNames: string[][] = [];
  for (const stage of stages) {
    const totals = new Map<string, number>();
    for (const row of population) {
      const label = row[stage.field] as string;
      totals.set(label, (totals.get(label) ?? 0) + rowWeight(row));
    }
    const ranked = [...totals.entries()]
      .sort(([leftLabel, leftVal], [rightLabel, rightVal]) => {
        if (rightVal !== leftVal) {
          return rightVal - leftVal;
        }
        return cmpStr(leftLabel, rightLabel);
      })
      .slice(0, stage.limit ?? DEFAULT_SANKEY_LIMIT)
      .map(([label]) => label);
    if (ranked.length === 0) {
      return emptyResult();
    }
    topNames.push(ranked);
  }

  // Pass 2: filter rows by the conjunction of all `other === false` top sets, then aggregate hops.
  const topSets = topNames.map((names) => new Set(names));
  const slotMaps = topNames.map((names) => new Map(names.map((name, idx) => [name, idx])));
  const hopRows = population.filter((row) =>
    stages.every((stage, idx) => {
      if (stage.other ?? true) {
        return true;
      }
      return topSets[idx]?.has(row[stage.field] as string) ?? false;
    }),
  );

  const rawEdges: { stage: number; srcSlot: number; dstSlot: number; value: number }[] = [];
  for (let s = 0; s < stages.length - 1; s += 1) {
    const srcStage = stages[s];
    const dstStage = stages[s + 1];
    if (!srcStage || !dstStage) {
      continue;
    }
    const edgeMap = new Map<string, { srcSlot: number; dstSlot: number; value: number }>();
    for (const row of hopRows) {
      const srcSlot = slotMaps[s]?.get(row[srcStage.field] as string) ?? -1;
      const dstSlot = slotMaps[s + 1]?.get(row[dstStage.field] as string) ?? -1;
      const key = `${srcSlot}:${dstSlot}`;
      const prev = edgeMap.get(key);
      if (prev) {
        prev.value += rowWeight(row);
      } else {
        edgeMap.set(key, { srcSlot, dstSlot, value: rowWeight(row) });
      }
    }
    for (const edge of edgeMap.values()) {
      if (Number.isFinite(edge.value) && edge.value > 0) {
        rawEdges.push({ stage: s, ...edge });
      }
    }
  }

  // Assemble: derive surviving node totals from edges, prune zero totals, sort deterministically.
  const nodeTotals: Map<number, number>[] = stages.map(() => new Map());
  for (const edge of rawEdges) {
    const srcTotals = nodeTotals[edge.stage];
    if (srcTotals) {
      srcTotals.set(edge.srcSlot, (srcTotals.get(edge.srcSlot) ?? 0) + edge.value);
    }
    if (edge.stage + 1 === stages.length - 1) {
      const dstTotals = nodeTotals[edge.stage + 1];
      if (dstTotals) {
        dstTotals.set(edge.dstSlot, (dstTotals.get(edge.dstSlot) ?? 0) + edge.value);
      }
    }
  }

  const slotToIndex: Map<number, number>[] = [];
  const assembledStages: Schema<"SankeyStage">[] = stages.map((stage, s) => {
    const totals = nodeTotals[s] ?? new Map<number, number>();
    const candidates: { slot: number; label?: string; other: boolean; total: number }[] = [];
    for (const [slot, total] of totals.entries()) {
      if (!Number.isFinite(total) || total <= 0) {
        continue;
      }
      if (slot === -1) {
        candidates.push({ slot, other: true, total });
      } else {
        const label = topNames[s]?.[slot];
        if (label !== undefined) {
          candidates.push({ slot, label, other: false, total });
        }
      }
    }
    candidates.sort((left, right) => {
      if (left.other !== right.other) {
        return left.other ? 1 : -1;
      }
      if (right.total !== left.total) {
        return right.total - left.total;
      }
      return cmpStr(left.label ?? "", right.label ?? "");
    });
    const map = new Map<number, number>();
    const nodes: Schema<"SankeyNode">[] = candidates.map((candidate, idx) => {
      map.set(candidate.slot, idx);
      return candidate.other
        ? { other: true, total: candidate.total }
        : { label: candidate.label, other: false, total: candidate.total };
    });
    slotToIndex.push(map);
    return { field: stage.field, nodes };
  });

  const links: Schema<"SankeyLink">[] = [];
  for (const edge of rawEdges) {
    const source = slotToIndex[edge.stage]?.get(edge.srcSlot);
    const target = slotToIndex[edge.stage + 1]?.get(edge.dstSlot);
    if (source === undefined || target === undefined) {
      continue;
    }
    links.push({ stage: edge.stage, source, target, value: edge.value });
  }
  links.sort((left, right) => {
    if (left.stage !== right.stage) {
      return left.stage - right.stage;
    }
    if (right.value !== left.value) {
      return right.value - left.value;
    }
    if (left.source !== right.source) {
      return left.source - right.source;
    }
    return left.target - right.target;
  });

  return { shape: "sankey" as const, stages: assembledStages, links };
}
