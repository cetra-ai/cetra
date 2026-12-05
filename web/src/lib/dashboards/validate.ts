import { COLUMNS } from "./draft";
import {
  breakdownFields,
  countDistinctFields,
  isListField,
  isMapKeyField,
  numericFields,
} from "./fields";
import type { Agg, Chart, Definition, Measure, Widget, WidgetQuery, WidgetSource } from "./types";

/** One invalid field, with the path the server would report (`definition.widgets[0].id`). */
export type FieldIssue = { field: string; message: string };

const MAX_NAME_CHARS = 100;
const MAX_DESCRIPTION_CHARS = 500;
const MAX_WIDGETS = 50;
const MAX_DEFINITION_BYTES = 262144;
const MAX_ID_CHARS = 64;
const MAX_TITLE_CHARS = 100;
const MAX_LABEL_CHARS = 60;
const MAX_MEASURES = 6;
const MAX_BREAKDOWN_LIMIT = 20;
const DEFAULT_BREAKDOWN_LIMIT = 5;
const MAX_SPLIT_GROUPS = 6;
const MIN_BAND_MEASURES = 2;
const MAX_BAND_MEASURES = 5;
const MIN_RADAR_GROUPS = 3;
const MAX_RADAR_GROUPS = 8;
const MAX_DONUT_GROUPS = 12;
const MIN_TREEMAP_MEASURES = 1;
const MAX_TREEMAP_MEASURES = 2;
const MIN_BUBBLE_MEASURES = 2;
const MAX_BUBBLE_MEASURES = 3;
export const MIN_HEATMAP_BINS = 4;
export const MAX_HEATMAP_BINS = 24;
export const DEFAULT_HEATMAP_BINS = 12;
const MIN_SANKEY_STAGES = 2;
const MAX_SANKEY_STAGES = 3;
const MAX_SANKEY_LIMIT = 12;
const DEFAULT_SANKEY_LIMIT = 6;
const BAND_AGGS: ReadonlySet<Agg> = new Set(["min", "p50", "p75", "p90", "p95", "p99", "max"]);

/** Characters, as Rust's `chars().count()` counts them. */
function chars(text: string): number {
  return Array.from(text).length;
}

/**
 * The rules of spec 04 § Dashboards, as `routes/dashboards.rs` checks them. The paths are the
 * server's. The filter expressions are not checked here: the server parses them.
 *
 * `definition` is optional: a PATCH that omits it checks only the other fields.
 */
export function validateDashboard(input: {
  name: string;
  description?: string;
  definition?: Definition;
}): FieldIssue[] {
  const issues: FieldIssue[] = [];
  const name = input.name.trim();
  if (chars(name) < 1 || chars(name) > MAX_NAME_CHARS) {
    issues.push({ field: "name", message: "must be 1 to 100 characters" });
  }
  if (input.description !== undefined && chars(input.description.trim()) > MAX_DESCRIPTION_CHARS) {
    issues.push({ field: "description", message: "must be at most 500 characters" });
  }
  if (input.definition !== undefined) {
    issues.push(...validateDefinition(input.definition));
  }
  return issues;
}

/** The widgets of a definition, with the paths under `definition`. */
export function validateDefinition(definition: Definition): FieldIssue[] {
  const issues: FieldIssue[] = [];
  const bytes = new TextEncoder().encode(JSON.stringify(definition)).length;
  if (bytes > MAX_DEFINITION_BYTES) {
    issues.push({ field: "definition", message: "must be at most 262144 bytes" });
  }
  if (definition.widgets.length > MAX_WIDGETS) {
    issues.push({ field: "definition.widgets", message: "must have at most 50 widgets" });
  }
  const ids = new Set<string>();
  definition.widgets.forEach((widget, index) => {
    issues.push(...validateWidget(widget, `definition.widgets[${index}]`, ids));
  });
  return issues;
}

function validateWidget(widget: Widget, base: string, ids: Set<string>): FieldIssue[] {
  const issues: FieldIssue[] = [];
  const idOk = /^[A-Za-z0-9_-]+$/.test(widget.id) && chars(widget.id) <= MAX_ID_CHARS;
  if (!idOk) {
    issues.push({
      field: `${base}.id`,
      message: "must be 1 to 64 characters of letters, digits, _ or -",
    });
  } else if (ids.has(widget.id)) {
    issues.push({ field: `${base}.id`, message: "must be unique in the dashboard" });
  } else {
    ids.add(widget.id);
  }

  if (widget.kind === "heading") {
    const length = chars(widget.title.trim());
    if (length < 1 || length > MAX_TITLE_CHARS) {
      issues.push({
        field: `${base}.title`,
        message: "a heading needs 1 to 100 characters",
      });
    }
  } else if (chars(widget.title) > MAX_TITLE_CHARS) {
    issues.push({ field: `${base}.title`, message: "must be at most 100 characters" });
  }

  issues.push(...validateLayout(widget, base));

  if (widget.kind === "heading") {
    if (widget.chart !== undefined) {
      issues.push({ field: `${base}.chart`, message: "a heading has no chart" });
    }
    if (widget.query !== undefined) {
      issues.push({ field: `${base}.query`, message: "a heading has no query" });
    }
    return issues;
  }
  if (widget.chart === undefined) {
    issues.push({ field: `${base}.chart`, message: "a chart needs chart" });
  } else {
    issues.push(...validateChartOptions(widget.chart, base));
  }
  if (widget.query === undefined) {
    issues.push({ field: `${base}.query`, message: "a chart needs a query" });
  } else {
    issues.push(...validateQuery(widget.query, widget, base));
  }
  return issues;
}

function validateLayout(widget: Widget, base: string): FieldIssue[] {
  const issues: FieldIssue[] = [];
  const { x, y, w, h } = widget.layout;
  if (!(x >= 0 && x < COLUMNS)) {
    issues.push({ field: `${base}.layout.x`, message: `must be 0 to ${COLUMNS - 1}` });
  }
  if (!(y >= 0 && y <= 1000)) {
    issues.push({ field: `${base}.layout.y`, message: "must be 0 to 1000" });
  }
  if (!(w >= 1 && w <= COLUMNS)) {
    issues.push({ field: `${base}.layout.w`, message: `must be 1 to ${COLUMNS}` });
  } else if (x + w > COLUMNS) {
    issues.push({ field: `${base}.layout.w`, message: `x + w must be at most ${COLUMNS}` });
  }
  if (!(h >= 1 && h <= 40)) {
    issues.push({ field: `${base}.layout.h`, message: "must be 1 to 40" });
  }
  return issues;
}

/** The per-type rules of a chart's settings. */
function validateChartOptions(chart: Chart, base: string): FieldIssue[] {
  const issues: FieldIssue[] = [];
  const type = chart.type;
  if (chart.stacked !== undefined && type !== "bar" && type !== "area") {
    issues.push({ field: `${base}.chart.stacked`, message: "only bar and area charts stack" });
  }
  if (chart.split !== undefined && type !== "line") {
    issues.push({ field: `${base}.chart.split`, message: "only line charts split" });
  }
  if (chart.fade_below !== undefined) {
    if (type !== "bar") {
      issues.push({ field: `${base}.chart.fade_below`, message: "only bar charts fade" });
    } else if (!(chart.fade_below >= 1 && chart.fade_below <= 1000)) {
      issues.push({ field: `${base}.chart.fade_below`, message: "must be 1 to 1000" });
    }
  }
  if (chart.share !== undefined && type !== "table") {
    issues.push({ field: `${base}.chart.share`, message: "only table charts show a share" });
  }
  if (chart.compare !== undefined && type !== "radar") {
    issues.push({ field: `${base}.chart.compare`, message: "only radar charts compare periods" });
  }
  return issues;
}

/** The query's shape, its labels, and the chart-type rules that read the query. */
function validateQuery(query: WidgetQuery, widget: Widget, base: string): FieldIssue[] {
  const queryBase = `${base}.query`;
  const issues = validateShape(query, queryBase);
  query.measures.forEach((measure, index) => {
    if (measure.label !== undefined && chars(measure.label) > MAX_LABEL_CHARS) {
      issues.push({
        field: `${queryBase}.measures[${index}].label`,
        message: "must be at most 60 characters",
      });
    }
  });
  const chart = widget.chart;
  if (chart === undefined) {
    return issues;
  }
  const stagesConflict =
    (query.breakdown !== undefined || query.bins !== undefined) && (query.stages?.length ?? 0) > 0;
  if (query.stages !== undefined && chart.type !== "sankey" && !stagesConflict) {
    issues.push({
      field: `${queryBase}.stages`,
      message: "stages is only valid on sankey charts",
    });
  }
  if (chart.type === "line" && chart.split === true) {
    if (query.breakdown === undefined) {
      issues.push({ field: `${queryBase}.breakdown`, message: "a split chart needs a breakdown" });
    } else if ((query.breakdown.limit ?? DEFAULT_BREAKDOWN_LIMIT) > MAX_SPLIT_GROUPS) {
      issues.push({
        field: `${queryBase}.breakdown.limit`,
        message: "a split chart has at most 6 groups",
      });
    }
  }
  if (chart.type !== "heatmap" && query.bins !== undefined && query.breakdown === undefined) {
    issues.push({ field: `${queryBase}.bins`, message: "bins is only valid on heatmap charts" });
  }
  if (chart.type === "bar_h" && query.breakdown === undefined) {
    issues.push({
      field: `${queryBase}.breakdown`,
      message: "a horizontal bar chart needs a breakdown",
    });
  }
  if (chart.type === "number") {
    if (query.measures.length !== 1) {
      issues.push({
        field: `${queryBase}.measures`,
        message: "a number chart has exactly one measure",
      });
    }
    if (query.breakdown !== undefined) {
      issues.push({ field: `${queryBase}.breakdown`, message: "a number chart has no breakdown" });
    }
  }
  if (chart.type === "band") {
    issues.push(...validateBandQuery(query, queryBase));
  }
  if (chart.type === "radar") {
    issues.push(...validateRadarQuery(query, queryBase));
  }
  if (chart.type === "treemap") {
    issues.push(...validateTreemapQuery(query, queryBase));
  }
  if (chart.type === "donut") {
    issues.push(...validateDonutQuery(query, queryBase));
  }
  if (chart.type === "bubble") {
    issues.push(...validateBubbleQuery(query, queryBase));
  }
  if (chart.type === "heatmap") {
    issues.push(...validateHeatmapQuery(query, queryBase));
  }
  if (chart.type === "sankey") {
    issues.push(...validateSankeyQuery(query, queryBase));
  }
  return issues;
}

function validateBandQuery(query: WidgetQuery, queryBase: string): FieldIssue[] {
  const issues: FieldIssue[] = [];
  if (query.measures.length < MIN_BAND_MEASURES || query.measures.length > MAX_BAND_MEASURES) {
    issues.push({
      field: `${queryBase}.measures`,
      message: "a percentile band chart has 2 to 5 measures",
    });
  }
  if (query.breakdown !== undefined) {
    issues.push({
      field: `${queryBase}.breakdown`,
      message: "a percentile band chart has no breakdown",
    });
  }
  const seenAggs = new Set<Agg>();
  const firstField = query.measures[0]?.field;
  query.measures.forEach((measure, index) => {
    if (!BAND_AGGS.has(measure.agg)) {
      issues.push({
        field: `${queryBase}.measures[${index}].agg`,
        message: "a percentile band measure must be min, max or a percentile",
      });
    } else if (seenAggs.has(measure.agg)) {
      issues.push({
        field: `${queryBase}.measures[${index}].agg`,
        message: "percentile band measures must use distinct statistics",
      });
    } else {
      seenAggs.add(measure.agg);
    }
    if (measure.where !== undefined && measure.where.trim() !== "") {
      issues.push({
        field: `${queryBase}.measures[${index}].where`,
        message: "a percentile band measure cannot have a condition",
      });
    }
    if (
      index > 0 &&
      firstField !== undefined &&
      measure.field !== undefined &&
      measure.field !== firstField
    ) {
      issues.push({
        field: `${queryBase}.measures[${index}].field`,
        message: "all percentile band measures must use the same field",
      });
    }
  });
  return issues;
}

function validateRadarQuery(query: WidgetQuery, queryBase: string): FieldIssue[] {
  const issues: FieldIssue[] = [];
  if (query.measures.length !== 1) {
    issues.push({
      field: `${queryBase}.measures`,
      message: "a radar chart has exactly one measure",
    });
  }
  if (query.breakdown === undefined) {
    issues.push({ field: `${queryBase}.breakdown`, message: "a radar chart needs a breakdown" });
  } else {
    const limit = query.breakdown.limit ?? DEFAULT_BREAKDOWN_LIMIT;
    if (!(limit >= MIN_RADAR_GROUPS && limit <= MAX_RADAR_GROUPS)) {
      issues.push({
        field: `${queryBase}.breakdown.limit`,
        message: "a radar chart has 3 to 8 groups",
      });
    }
    if (query.breakdown.other !== false) {
      issues.push({
        field: `${queryBase}.breakdown.other`,
        message: "a radar chart does not group remaining values into other",
      });
    }
  }
  return issues;
}

function validateTreemapQuery(query: WidgetQuery, queryBase: string): FieldIssue[] {
  const issues: FieldIssue[] = [];
  if (
    query.measures.length < MIN_TREEMAP_MEASURES ||
    query.measures.length > MAX_TREEMAP_MEASURES
  ) {
    issues.push({
      field: `${queryBase}.measures`,
      message: "a treemap chart has 1 or 2 measures",
    });
  }
  const first = query.measures[0];
  if (first) {
    if (first.agg !== "count" && first.agg !== "sum") {
      issues.push({
        field: `${queryBase}.measures[0].agg`,
        message: "a treemap's primary measure must be count or sum",
      });
    }
    if (first.agg === "sum" && query.source === "scores") {
      issues.push({
        field: `${queryBase}.measures[0].field`,
        message: "a treemap cannot sum signed score values",
      });
    }
  }
  if (query.breakdown === undefined) {
    issues.push({ field: `${queryBase}.breakdown`, message: "a treemap chart needs a breakdown" });
  } else if (isListField(query.breakdown.field)) {
    issues.push({
      field: `${queryBase}.breakdown.field`,
      message: "a treemap chart cannot break down by a list field",
    });
  }
  return issues;
}

function validateDonutQuery(query: WidgetQuery, queryBase: string): FieldIssue[] {
  const issues: FieldIssue[] = [];
  if (query.measures.length !== 1) {
    issues.push({
      field: `${queryBase}.measures`,
      message: "a donut chart has exactly one measure",
    });
  }
  const first = query.measures[0];
  if (first) {
    if (first.agg !== "count" && first.agg !== "sum") {
      issues.push({
        field: `${queryBase}.measures[0].agg`,
        message: "a donut chart measure must be count or sum",
      });
    }
    if (first.agg === "sum" && query.source === "scores") {
      issues.push({
        field: `${queryBase}.measures[0].field`,
        message: "a donut chart cannot sum signed score values",
      });
    }
  }
  if (query.breakdown === undefined) {
    issues.push({ field: `${queryBase}.breakdown`, message: "a donut chart needs a breakdown" });
  } else {
    if (isListField(query.breakdown.field)) {
      issues.push({
        field: `${queryBase}.breakdown.field`,
        message: "a donut chart cannot break down by a list field",
      });
    }
    const limit = query.breakdown.limit ?? DEFAULT_BREAKDOWN_LIMIT;
    if (!(limit <= MAX_DONUT_GROUPS)) {
      issues.push({
        field: `${queryBase}.breakdown.limit`,
        message: "a donut chart has at most 12 groups",
      });
    }
  }
  return issues;
}

function validateBubbleQuery(query: WidgetQuery, queryBase: string): FieldIssue[] {
  const issues: FieldIssue[] = [];
  if (query.measures.length < MIN_BUBBLE_MEASURES || query.measures.length > MAX_BUBBLE_MEASURES) {
    issues.push({
      field: `${queryBase}.measures`,
      message: "a bubble chart has 2 or 3 measures",
    });
  }
  if (query.breakdown === undefined) {
    issues.push({ field: `${queryBase}.breakdown`, message: "a bubble chart needs a breakdown" });
  }
  return issues;
}

function validateHeatmapQuery(query: WidgetQuery, queryBase: string): FieldIssue[] {
  const issues: FieldIssue[] = [];
  if (query.measures.length !== 1) {
    issues.push({
      field: `${queryBase}.measures`,
      message: "a heatmap chart has exactly one measure",
    });
  }
  if (query.bins === undefined && query.breakdown === undefined) {
    issues.push({
      field: `${queryBase}.bins`,
      message: "a heatmap chart needs either bins or a breakdown",
    });
  }
  const first = query.measures[0];
  if (query.bins !== undefined && first !== undefined) {
    if (first.agg !== "count") {
      issues.push({
        field: `${queryBase}.measures[0].agg`,
        message: "a distribution heatmap must use count",
      });
    }
    if (first.where !== undefined && first.where.trim() !== "") {
      issues.push({
        field: `${queryBase}.measures[0].where`,
        message: "a distribution heatmap measure cannot have a condition",
      });
    }
  }
  return issues;
}

function validateSankeyQuery(query: WidgetQuery, queryBase: string): FieldIssue[] {
  const issues: FieldIssue[] = [];
  if (query.stages === undefined || query.stages.length === 0) {
    issues.push({
      field: `${queryBase}.stages`,
      message: "a sankey chart has 2 or 3 stages",
    });
  }
  if (query.breakdown !== undefined) {
    issues.push({
      field: `${queryBase}.breakdown`,
      message: "a sankey chart has no breakdown",
    });
  }
  if (query.measures.length !== 1) {
    issues.push({
      field: `${queryBase}.measures`,
      message: "a sankey chart has exactly one measure",
    });
  }
  const first = query.measures[0];
  if (first) {
    if (first.agg !== "count" && first.agg !== "sum") {
      issues.push({
        field: `${queryBase}.measures[0].agg`,
        message: "a sankey chart measure must be count or sum",
      });
    }
    if (first.agg === "sum" && query.source === "scores") {
      issues.push({
        field: `${queryBase}.measures[0].field`,
        message: "a sankey chart cannot sum signed score values",
      });
    }
    if (first.where !== undefined && first.where.trim() !== "") {
      issues.push({
        field: `${queryBase}.measures[0].where`,
        message: "a sankey measure cannot have a condition",
      });
    }
  }
  return issues;
}

/**
 * The fields of a query, as `validate_shape` checks them: 1 to 6 measures, each measure's field
 * and condition for its aggregate, and the breakdown's field and limit.
 */
function validateShape(query: WidgetQuery, queryBase: string): FieldIssue[] {
  const source = query.source;
  const issues: FieldIssue[] = [];
  if (query.measures.length < 1 || query.measures.length > MAX_MEASURES) {
    issues.push({ field: `${queryBase}.measures`, message: "must have 1 to 6 measures" });
  }
  query.measures.forEach((measure, index) => {
    issues.push(...validateMeasure(measure, source, `${queryBase}.measures[${index}]`));
  });
  if (query.breakdown !== undefined) {
    const { field, limit } = query.breakdown;
    if (!breakdownFields(source).includes(field) && !isMapKeyField(source, field)) {
      issues.push({
        field: `${queryBase}.breakdown.field`,
        message: "not a breakdown field of this source",
      });
    }
    if (limit !== undefined && (limit < 1 || limit > MAX_BREAKDOWN_LIMIT)) {
      issues.push({ field: `${queryBase}.breakdown.limit`, message: "must be 1 to 20" });
    }
  }
  if (query.bins !== undefined && query.breakdown !== undefined) {
    issues.push({
      field: `${queryBase}.bins`,
      message: "bins and breakdown cannot both be set",
    });
  }
  if (query.bins !== undefined) {
    const bins = query.bins;
    if (!numericFields(source).includes(bins.field)) {
      issues.push({
        field: `${queryBase}.bins.field`,
        message: "not a numeric field of this source",
      });
    }
    if (
      bins.count !== undefined &&
      !(
        Number.isInteger(bins.count) &&
        bins.count >= MIN_HEATMAP_BINS &&
        bins.count <= MAX_HEATMAP_BINS
      )
    ) {
      issues.push({
        field: `${queryBase}.bins.count`,
        message: "must be 4 to 24",
      });
    }
  }
  if (query.stages !== undefined && query.stages.length > 0) {
    if (query.bins !== undefined) {
      issues.push({
        field: `${queryBase}.stages`,
        message: "stages cannot be combined with breakdown or bins",
      });
    } else if (query.breakdown !== undefined) {
      issues.push({
        field: `${queryBase}.stages`,
        message: "stages and breakdown cannot both be set",
      });
    }
    if (query.stages.length < MIN_SANKEY_STAGES || query.stages.length > MAX_SANKEY_STAGES) {
      issues.push({
        field: `${queryBase}.stages`,
        message: "a sankey chart has 2 or 3 stages",
      });
    }
    const seen = new Set<string>();
    query.stages.forEach((stage, index) => {
      if (!breakdownFields(source).includes(stage.field) && !isMapKeyField(source, stage.field)) {
        issues.push({
          field: `${queryBase}.stages[${index}].field`,
          message: "not a breakdown field of this source",
        });
      } else if (isListField(stage.field)) {
        issues.push({
          field: `${queryBase}.stages[${index}].field`,
          message: "a sankey stage cannot be a list field",
        });
      } else if (seen.has(stage.field)) {
        issues.push({
          field: `${queryBase}.stages[${index}].field`,
          message: "sankey stages must use distinct fields",
        });
      } else {
        seen.add(stage.field);
      }
      const limit = stage.limit === undefined ? DEFAULT_SANKEY_LIMIT : stage.limit;
      if (!(Number.isInteger(limit) && limit >= 1 && limit <= MAX_SANKEY_LIMIT)) {
        issues.push({ field: `${queryBase}.stages[${index}].limit`, message: "must be 1 to 12" });
      }
    });
  }
  return issues;
}

function validateMeasure(measure: Measure, source: WidgetSource, base: string): FieldIssue[] {
  const issues: FieldIssue[] = [];
  const fieldPath = `${base}.field`;
  const wherePath = `${base}.where`;
  const hasCondition = measure.where !== undefined && measure.where.trim() !== "";
  const field = measure.field;
  switch (measure.agg) {
    case "count":
      if (field !== undefined) {
        issues.push({ field: fieldPath, message: "count takes no field" });
      }
      break;
    case "rate":
      if (field !== undefined) {
        issues.push({ field: fieldPath, message: "rate takes no field" });
      }
      if (!hasCondition) {
        issues.push({ field: wherePath, message: "rate needs a where" });
      }
      break;
    case "count_distinct":
      if (field === undefined) {
        issues.push({ field: fieldPath, message: "count_distinct needs a field" });
      } else if (!countDistinctFields(source).includes(field) && !isMapKeyField(source, field)) {
        issues.push({ field: fieldPath, message: "count_distinct does not take this field" });
      }
      break;
    default:
      if (field === undefined) {
        issues.push({ field: fieldPath, message: "needs a numeric field" });
      } else if (!numericFields(source).includes(field)) {
        issues.push({ field: fieldPath, message: "not a numeric field of this source" });
      }
  }
  return issues;
}
