// The benchmark results (design §7, §14; D-W-29). One file, ./benchmarks.json, written by the
// harness in tools/bench/platform/ (copied by hand from docs/research/benchmarks/ until it does).
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { textProblems } from "./compare.mjs";

/**
 * @typedef {{
 *   value?: number,
 *   min?: number,
 *   max?: number,
 *   p95?: number,
 *   timeoutSecs?: number,
 *   hits?: number,
 *   context?: string,
 *   note?: string,
 * }} Value
 * @typedef {{ id: string, name: string, version: string, setup: string, color?: string }} Product
 * @typedef {{ label: string, mib: number }} DiskComponent
 * @typedef {{ product: string, target: string, probe: string, outcome: string }} FailedProbe
 * @typedef {{ name: string, reason: string }} Exclusion
 * @typedef {{ short: string, detail: string }} Omission
 * @typedef {{ id: string, title: string, lede: string }} Group
 * @typedef {{ id: string, group: string, label: string, method: string, unit: Unit,
 *   better: "higher" | "lower", values: Record<string, Value> }} Result
 * @typedef {"spans/s" | "req/s" | "ms" | "s" | "MiB" | "services"} Unit
 * @typedef {{ title: string, detail: string }} Caveat
 * @typedef {{
 *   rate: number,
 *   achieved: number,
 *   ms?: number,
 *   rejected?: boolean,
 *   errors: number,
 * }} SweepPoint
 * @typedef {{
 *   holdSecs: number,
 *   runs: number,
 *   defaultRate: number,
 *   rates: number[],
 *   series: Record<string, SweepPoint[]>,
 * }} VisibilitySweep
 * @typedef {{
 *   date: string,
 *   runs: number,
 *   machine: string,
 *   dataset: string,
 *   reproduce: string,
 *   products: Product[],
 *   featuredProducts: string[],
 *   groups: Group[],
 *   results: Result[],
 *   headline: string[],
 *   home: string[],
 *   whereOthersLead: Caveat[],
 *   visibilitySweep: VisibilitySweep,
 *   diskBreakdown?: Record<string, DiskComponent[]>,
 *   failedProbes?: FailedProbe[],
 *   exclusions?: Exclusion[],
 *   methodologyNotes?: Caveat[],
 *   omissions?: Record<string, Omission>,
 * }} Benchmarks
 */

export const UNITS = ["spans/s", "req/s", "ms", "s", "MiB", "services"];
export const FEATURED_COUNT = 4;
export const HEADLINE_COUNT = 6;
export const HOME_COUNT = 3;
export const WHERE_OTHERS_LEAD_MAX = 8;
/** A headline lead must still read above "1×" once rounded to one decimal. */
export const MIN_HEADLINE_LEAD = 1.05;
export const HEX_COLOR = /^#[0-9a-f]{6}$/i;
export const LABEL_MAX = 60;
export const METHOD_MAX = 200;
export const NOTE_MAX = 60;
export const CAVEAT_TITLE_MAX = 80;
export const CAVEAT_DETAIL_MAX = 260;
export const REPRODUCE_PREFIX = "https://github.com/cetra-ai/cetra/";

// Both `astro build` and `node --test` run with the cwd at website/ (as compare.mjs).
const FILE = join(process.cwd(), "src/marketing/data/benchmarks.json");

const fmt = (n, digits) =>
  new Intl.NumberFormat("en-US", {
    minimumFractionDigits: digits,
    maximumFractionDigits: digits,
  }).format(n);

/** The value as `num` shows it: one decimal under 100, none from 100 up. */
const round = (n) => (Math.round(n * 10) / 10 >= 100 ? Math.round(n) : Math.round(n * 10) / 10);

/** One decimal under 100, none from 100 up, decided on the rounded value (99.96 -> "100"). */
const num = (n) => fmt(round(n), round(n) >= 100 ? 0 : 1);

/** "41672", "ms" -> "41.7 s"; "10970.5", "MiB" -> "10.7 GiB". @param {number} value @param {Unit} unit */
export function formatValue(value, unit) {
  switch (unit) {
    case "ms":
      return round(value) >= 1000 ? `${num(value / 1000)} s` : `${num(value)} ms`;
    case "s":
      return `${num(value)} s`;
    case "MiB":
      return round(value) >= 1024 ? `${num(value / 1024)} GiB` : `${num(value)} MiB`;
    case "services":
      return `${fmt(value, 0)} ${value === 1 ? "service" : "services"}`;
    default:
      return `${num(value)} ${unit}`;
  }
}

/** @param {Value} v @param {Unit} unit @returns {string} */
export function formatEntry(v, unit) {
  if (v.timeoutSecs !== undefined) return `Timed out (> ${v.timeoutSecs} s)`;
  if (v.value === undefined) throw new Error("benchmarks: entry has neither value nor timeoutSecs");
  return formatValue(v.value, unit);
}

/**
 * Formats a visibility-sweep duration in milliseconds for races and charts:
 * "13.6 ms", "713 ms", "41.9 s", "1m 54s", "12m 58s".
 * @param {number} ms
 */
export function formatSweepDuration(ms) {
  if (round(ms) < 1000) return `${num(ms)} ms`;
  const secs = ms / 1000;
  if (secs < 60) return `${num(secs)} s`;
  const totalSecs = Math.round(secs);
  const mins = Math.floor(totalSecs / 60);
  const rem = totalSecs % 60;
  return `${mins}m ${String(rem).padStart(2, "0")}s`;
}

/** Formats an ingest rate for pills and chart ticks: "100/s", "1,500/s", "20k/s", "40k/s". @param {number} rate */
export function formatRateLabel(rate) {
  if (rate >= 10_000 && rate % 1000 === 0) return `${rate / 1000}k/s`;
  return `${fmt(rate, 0)}/s`;
}

/** Compact error count for sub-labels: "22.5k", "146k", "568k". @param {number} count */
export function formatCompactCount(count) {
  if (count >= 100_000) return `${Math.round(count / 1000)}k`;
  if (count >= 1000) return `${(count / 1000).toFixed(1).replace(/\.0$/, "")}k`;
  return fmt(count, 0);
}

/** @param {number} min @param {number} max @param {Unit} unit @returns {string | null} */
export function formatRange(min, max, unit) {
  const lo = formatValue(min, unit);
  const hi = formatValue(max, unit);
  if (lo === hi) return null;
  const loSpace = lo.indexOf(" ");
  const hiSpace = hi.indexOf(" ");
  const loNum = loSpace === -1 ? lo : lo.slice(0, loSpace);
  const loUnit = loSpace === -1 ? "" : lo.slice(loSpace + 1);
  const hiNum = hiSpace === -1 ? hi : hi.slice(0, hiSpace);
  const hiUnit = hiSpace === -1 ? "" : hi.slice(hiSpace + 1);
  if (loUnit === hiUnit) return `${loNum}–${hiNum} ${hiUnit}`;
  return `${lo}–${hi}`;
}

/** 28.67 -> "28.7×", 11.02 -> "11×", 232.8 -> "233×". @param {number} ratio */
export function formatRatio(ratio) {
  const text = ratio >= 100 ? fmt(ratio, 0) : fmt(ratio, 1).replace(/\.0$/, "");
  return `${text}×`;
}

/** The words after a ratio, by unit: "27.4× more than", "233× faster than". @param {Unit} unit */
export function leadWords(unit) {
  switch (unit) {
    case "ms":
    case "s":
      return "faster than";
    case "MiB":
      return "less than";
    case "services":
      return "fewer than";
    default:
      return "more than";
  }
}

/**
 * The featured products in display order.
 * @param {Benchmarks} b
 * @returns {Product[]}
 */
export function featuredProducts(b) {
  const byId = new Map(b.products.map((p) => [p.id, p]));
  /** @type {Product[]} */
  const out = [];
  for (const id of b.featuredProducts) {
    const p = byId.get(id);
    if (p) out.push(p);
  }
  return out;
}

/** The competitors' names, "Langfuse, Laminar and Phoenix". @param {Benchmarks} b */
export function competitorNames(b) {
  const names = b.products.slice(1).map((p) => p.name);
  return names.length > 1
    ? `${names.slice(0, -1).join(", ")} and ${names.at(-1)}`
    : (names[0] ?? "");
}

/** A bar's width in percent of the longest; at least 1 for a non-zero value. */
export function barPercent(value, max) {
  if (value === 0 || max === 0) return 0;
  return Math.max(1, Math.round((value / max) * 1000) / 10);
}

/**
 * Whether a competitor's value can be compared with cetra's: it has no note, and when cetra's
 * value counts results, it found the same number.
 * @param {Value} own @param {Value} other
 */
export function comparable(own, other) {
  return (
    own.value !== undefined &&
    other.value !== undefined &&
    other.note === undefined &&
    (own.hits === undefined || other.hits === own.hits)
  );
}

/**
 * The best competitor value comparable with cetra's, and cetra's lead over it (above 1 when
 * cetra is ahead, 1 on a tie); null when no value is comparable.
 * @param {Result} result
 * @param {readonly string[]} [productIds]
 * @returns {{ id: string, value: number, ratio: number } | null}
 */
export function lead(result, productIds) {
  const own = result.values.cetra;
  if (!own || own.value === undefined) return null;
  const ownValue = own.value;
  const allowed = productIds ? new Set(productIds) : null;
  const rivals = Object.entries(result.values).filter(
    ([id, v]) => id !== "cetra" && (!allowed || allowed.has(id)) && comparable(own, v),
  );
  if (rivals.length === 0) return null;
  const higher = result.better === "higher";
  const [id, best] = rivals.reduce((a, b) =>
    higher
      ? /** @type {number} */ (b[1].value) > /** @type {number} */ (a[1].value)
        ? b
        : a
      : /** @type {number} */ (b[1].value) < /** @type {number} */ (a[1].value)
        ? b
        : a,
  );
  const bestValue = /** @type {number} */ (best.value);
  const ratio = higher ? ownValue / bestValue : bestValue / ownValue;
  return { id, value: bestValue, ratio };
}

/** The word after a competitor's ratio, by unit: "66× slower", "34× more". @param {Unit} unit */
export function behindWords(unit) {
  switch (unit) {
    case "ms":
    case "s":
      return "slower";
    case "MiB":
    case "services":
      return "more";
    default:
      return "less";
  }
}

/**
 * How far a competitor is behind cetra on a result, as the table's note says it ("66× slower");
 * null when its value cannot be compared with cetra's or cetra's lead is under
 * `MIN_HEADLINE_LEAD`.
 * @param {Result} result @param {string} id
 * @returns {string | null}
 */
export function behind(result, id) {
  const own = result.values.cetra;
  const other = result.values[id];
  if (id === "cetra" || !own || !other || !comparable(own, other)) return null;
  const ownValue = /** @type {number} */ (own.value);
  const otherValue = /** @type {number} */ (other.value);
  if (ownValue === 0 || otherValue === 0) return null;
  const ratio = result.better === "higher" ? ownValue / otherValue : otherValue / ownValue;
  if (ratio < MIN_HEADLINE_LEAD) return null;
  return `${formatRatio(ratio)} ${behindWords(result.unit)}`;
}

/** The word after a competitor's lead ratio, by unit: "3.8× faster", "1.4× less". @param {Unit} unit */
export function aheadWords(unit) {
  switch (unit) {
    case "ms":
    case "s":
      return "faster";
    case "MiB":
      return "less";
    case "services":
      return "fewer";
    default:
      return "more";
  }
}

/**
 * How far a competitor leads cetra on a result ("3.8× faster"); null when its value cannot be
 * compared with cetra's or its lead is under `MIN_HEADLINE_LEAD`.
 * @param {Result} result @param {string} id
 * @returns {string | null}
 */
export function ahead(result, id) {
  const own = result.values.cetra;
  const other = result.values[id];
  if (id === "cetra" || !own || !other || !comparable(own, other)) return null;
  const ownValue = /** @type {number} */ (own.value);
  const otherValue = /** @type {number} */ (other.value);
  if (ownValue === 0 || otherValue === 0) return null;
  const inverseRatio = result.better === "higher" ? otherValue / ownValue : ownValue / otherValue;
  if (inverseRatio < MIN_HEADLINE_LEAD) return null;
  return `${formatRatio(inverseRatio)} ${aheadWords(result.unit)}`;
}

/** @param {Benchmarks} b @param {string} id @returns {Result} */
export function findResult(b, id) {
  const result = b.results.find((r) => r.id === id);
  if (!result) throw new Error(`benchmarks.json: no result ${id}`);
  return result;
}

/** Reads and validates the file; throws with every problem. @returns {Benchmarks} */
export function loadBenchmarks() {
  const b = JSON.parse(readFileSync(FILE, "utf8"));
  const problems = validate(b, new Date());
  if (problems.length > 0) throw new Error(`benchmarks.json: ${problems.join("; ")}`);
  return b;
}

const ID = /^[a-z0-9-]+$/;
const DAY_MS = 86_400_000;

/** A string of 1 to `max` characters (counted by code point). */
function isText(s, max) {
  return typeof s === "string" && [...s].length >= 1 && [...s].length <= max;
}

/** Non-empty after trimming. */
function isFilled(s) {
  return typeof s === "string" && s.trim() !== "";
}

/** A real YYYY-MM-DD date, the same test as compare.mjs's checkedOn. */
function isIsoDate(s) {
  if (typeof s !== "string" || !/^\d{4}-\d{2}-\d{2}$/.test(s)) return false;
  const d = new Date(`${s}T00:00:00Z`);
  return !Number.isNaN(d.getTime()) && d.toISOString().slice(0, 10) === s;
}

/** Validate an optional array of object records whose string fields must be filled and pass textProblems. */
function checkTextRecords(problems, list, name, fields) {
  if (list === undefined) return;
  if (!Array.isArray(list)) {
    problems.push(`${name} must be an array`);
    return;
  }
  list.forEach((entry, index) => {
    const prefix = `${name}[${index}]`;
    if (!entry || typeof entry !== "object") {
      problems.push(`${prefix}: must be an object`);
      return;
    }
    for (const field of fields) {
      if (isFilled(entry[field])) {
        problems.push(...textProblems(`${prefix}.${field}`, entry[field]));
      } else {
        problems.push(`${prefix}.${field}: must be a non-empty string`);
      }
    }
  });
}

/**
 * Problems with the results file; empty when valid. Never throws: a field of the wrong type is a
 * problem, and the checks that need it are skipped.
 * @param {any} b @param {Date} now
 * @returns {string[]}
 */
export function validate(b, now) {
  const problems = [];
  if (!b || typeof b !== "object") return ["file is not a JSON object"];

  if (!isIsoDate(b.date)) {
    problems.push("date must be YYYY-MM-DD");
  } else if (new Date(`${b.date}T00:00:00Z`).getTime() - now.getTime() > DAY_MS) {
    problems.push("date is in the future");
  }

  if (!Number.isInteger(b.runs) || b.runs < 1) {
    problems.push("runs must be a positive integer");
  }

  if (!isFilled(b.machine) || !isFilled(b.dataset)) {
    problems.push("machine and dataset are required");
  }

  if (typeof b.reproduce !== "string" || !b.reproduce.startsWith(REPRODUCE_PREFIX)) {
    problems.push(`reproduce must be a link into ${REPRODUCE_PREFIX}`);
  }

  // Products. A product that is not valid adds no id, so the rules below treat it as unknown.
  const productIds = new Set();
  if (!Array.isArray(b.products) || b.products.length < 2) {
    problems.push("products must list cetra and at least one competitor");
  }
  if (Array.isArray(b.products)) {
    if (b.products.length > 0 && b.products[0]?.id !== "cetra") {
      problems.push("the first product must be cetra");
    }
    b.products.forEach((p, index) => {
      if (!p || typeof p !== "object" || typeof p.id !== "string" || !ID.test(p.id)) {
        problems.push(`product ${index}: bad id`);
        return;
      }
      if (!isFilled(p.name) || !isFilled(p.version) || !isFilled(p.setup)) {
        problems.push(`product ${p.id}: name, version and setup are required`);
      }
      if (p.color !== undefined && (typeof p.color !== "string" || !HEX_COLOR.test(p.color))) {
        problems.push(`product ${p.id}: color must be #rrggbb`);
      }
      if (productIds.has(p.id)) problems.push(`duplicate product ${p.id}`);
      productIds.add(p.id);
    });
  }

  // Featured products.
  const featuredIds = Array.isArray(b.featuredProducts) ? b.featuredProducts : null;
  const expectedFeatured = Math.min(FEATURED_COUNT, productIds.size);
  const featuredValid =
    featuredIds !== null &&
    expectedFeatured > 0 &&
    featuredIds.length === expectedFeatured &&
    featuredIds[0] === "cetra" &&
    new Set(featuredIds).size === expectedFeatured &&
    featuredIds.every((id) => typeof id === "string" && productIds.has(id));
  if (productIds.size > 0 && !featuredValid) {
    problems.push(
      `featuredProducts must list ${expectedFeatured} distinct products starting with cetra`,
    );
  }

  // Groups.
  const groupIds = new Set();
  if (!Array.isArray(b.groups) || b.groups.length === 0) {
    problems.push("groups must be a non-empty array");
  } else {
    b.groups.forEach((g, index) => {
      if (
        !g ||
        typeof g !== "object" ||
        typeof g.id !== "string" ||
        !ID.test(g.id) ||
        !isFilled(g.title) ||
        !isFilled(g.lede)
      ) {
        problems.push(`group ${index}: id, title and lede are required`);
        return;
      }
      if (groupIds.has(g.id)) problems.push(`duplicate group ${g.id}`);
      groupIds.add(g.id);
      problems.push(...textProblems(`${g.id}.lede`, g.lede));
      problems.push(...textProblems(`${g.id}.title`, g.title));
    });
  }

  // Results. `passed` holds the results that pass every check of this rule (textProblems aside).
  const passed = new Map();
  if (!Array.isArray(b.results) || b.results.length === 0) {
    problems.push("results must be a non-empty array");
  } else {
    const seen = new Set();
    const groupsWithResults = new Set();
    b.results.forEach((r, index) => {
      const o = r && typeof r === "object" ? r : {};
      const id = typeof o.id === "string" ? o.id : `result ${index}`;
      const found = [];
      const text = [];

      if (!ID.test(id) || seen.has(id)) found.push(`${id}: bad or duplicate id`);
      seen.add(id);

      if (typeof o.group === "string") groupsWithResults.add(o.group);
      if (typeof o.group !== "string" || !groupIds.has(o.group)) {
        found.push(`${id}: unknown group ${o.group}`);
      }

      if (isText(o.label, LABEL_MAX)) {
        text.push(...textProblems(`${id}.label`, o.label));
      } else {
        found.push(`${id}: label must be 1 to ${LABEL_MAX} characters`);
      }
      if (isText(o.method, METHOD_MAX)) {
        text.push(...textProblems(`${id}.method`, o.method));
      } else {
        found.push(`${id}: method must be 1 to ${METHOD_MAX} characters`);
      }

      if (!UNITS.includes(o.unit)) found.push(`${id}: unit must be one of ${UNITS.join(", ")}`);
      if (o.better !== "higher" && o.better !== "lower") {
        found.push(`${id}: better must be higher or lower`);
      }

      const values = o.values;
      if (!values || typeof values !== "object") {
        found.push(`${id}: values must be an object`);
      } else {
        for (const key of Object.keys(values)) {
          if (!productIds.has(key)) found.push(`${id}: unknown product ${key}`);
        }
        if (!("cetra" in values)) found.push(`${id}: no value for cetra`);

        for (const [p, v] of Object.entries(values)) {
          if (!v || typeof v !== "object") {
            found.push(`${id}.${p}: value must be a number above 0`);
            continue;
          }
          if (v.timeoutSecs !== undefined) {
            if (!Number.isFinite(v.timeoutSecs) || v.timeoutSecs <= 0) {
              found.push(`${id}.${p}: timeoutSecs must be a number above 0`);
            }
            if (p === "cetra") {
              found.push(`${id}.cetra: cetra cannot time out`);
            }
            if (
              v.value !== undefined ||
              v.min !== undefined ||
              v.max !== undefined ||
              v.p95 !== undefined
            ) {
              found.push(`${id}.${p}: timeoutSecs cannot be combined with value, min, max, or p95`);
            }
          } else {
            if (!Number.isFinite(v.value) || v.value <= 0) {
              found.push(`${id}.${p}: value must be a number above 0`);
              continue;
            }
            if (v.min !== undefined || v.max !== undefined) {
              if (
                !Number.isFinite(v.min) ||
                v.min <= 0 ||
                !Number.isFinite(v.max) ||
                v.max <= 0 ||
                v.min > v.value ||
                v.value > v.max
              ) {
                found.push(`${id}.${p}: min and max must bound value above 0`);
              }
            }
            if (v.p95 !== undefined && (!Number.isFinite(v.p95) || v.p95 < v.value)) {
              found.push(`${id}.${p}: p95 must be at least value`);
            }
          }
          if (v.hits !== undefined && !(Number.isInteger(v.hits) && v.hits >= 0)) {
            found.push(`${id}.${p}: hits must be a whole number`);
          }
          if (v.context !== undefined) {
            if (isText(v.context, NOTE_MAX)) {
              text.push(...textProblems(`${id}.${p}.context`, v.context));
            } else {
              found.push(`${id}.${p}: context must be 1 to ${NOTE_MAX} characters`);
            }
          }
          if (v.note !== undefined) {
            if (isText(v.note, NOTE_MAX)) {
              text.push(...textProblems(`${id}.${p}.note`, v.note));
            } else {
              found.push(`${id}.${p}: note must be 1 to ${NOTE_MAX} characters`);
            }
          }
        }

        const cetra = values.cetra;
        if (cetra && typeof cetra === "object" && cetra.hits !== undefined) {
          for (const [p, v] of Object.entries(values)) {
            if (
              v &&
              typeof v === "object" &&
              v.note === undefined &&
              v.timeoutSecs === undefined &&
              v.hits === undefined
            ) {
              found.push(`${id}.${p}: hits missing`);
            }
          }
        }
      }

      if (found.length === 0) passed.set(id, o);

      problems.push(...found, ...text);
    });
    for (const gid of groupIds) {
      if (!groupsWithResults.has(gid)) problems.push(`group ${gid} has no result`);
    }
  }

  // Headline: six different results, each one cetra beats on a comparable value (including featured).
  const headline = Array.isArray(b.headline) ? b.headline : null;
  if (
    !headline ||
    headline.length !== HEADLINE_COUNT ||
    new Set(headline).size !== HEADLINE_COUNT
  ) {
    problems.push(`headline must list ${HEADLINE_COUNT} different results`);
  }
  const resultIds = new Set(
    Array.isArray(b.results)
      ? b.results.map((r) => r?.id).filter((id) => typeof id === "string")
      : [],
  );
  for (const id of headline ?? []) {
    if (Array.isArray(b.results) && !resultIds.has(id))
      problems.push(`headline ${id}: no such result`);
    const r = passed.get(id);
    if (!r) continue;
    const bestAll = lead(r);
    if (!bestAll || bestAll.ratio < MIN_HEADLINE_LEAD) {
      problems.push(`headline ${id}: no comparable value cetra beats`);
    } else if (featuredValid) {
      const bestFeatured = lead(r, featuredIds);
      if (!bestFeatured || bestFeatured.ratio < MIN_HEADLINE_LEAD) {
        problems.push(`headline ${id}: no featured comparable value cetra beats`);
      }
    }
  }

  // Home: three different headline results.
  const home = Array.isArray(b.home) ? b.home : null;
  const headlineIds = new Set(headline ?? []);
  if (
    !home ||
    home.length !== HOME_COUNT ||
    new Set(home).size !== HOME_COUNT ||
    !home.every((id) => headlineIds.has(id))
  ) {
    problems.push(`home must list ${HOME_COUNT} different headline results`);
  }

  // Where others lead: 1..WHERE_OTHERS_LEAD_MAX caveats.
  if (
    !Array.isArray(b.whereOthersLead) ||
    b.whereOthersLead.length < 1 ||
    b.whereOthersLead.length > WHERE_OTHERS_LEAD_MAX
  ) {
    problems.push(`whereOthersLead must have 1 to ${WHERE_OTHERS_LEAD_MAX} items`);
  } else {
    b.whereOthersLead.forEach((c, index) => {
      if (!c || typeof c !== "object") {
        problems.push(`whereOthersLead[${index}]: must be an object`);
        return;
      }
      if (isText(c.title, CAVEAT_TITLE_MAX) && isFilled(c.title)) {
        problems.push(...textProblems(`whereOthersLead[${index}].title`, c.title));
      } else {
        problems.push(
          `whereOthersLead[${index}].title: must be 1 to ${CAVEAT_TITLE_MAX} characters`,
        );
      }
      if (isText(c.detail, CAVEAT_DETAIL_MAX) && isFilled(c.detail)) {
        problems.push(...textProblems(`whereOthersLead[${index}].detail`, c.detail));
      } else {
        problems.push(
          `whereOthersLead[${index}].detail: must be 1 to ${CAVEAT_DETAIL_MAX} characters`,
        );
      }
    });
  }

  // Visibility sweep across ingest rates (equal-rate 120 s bursts, no visibility timeout).
  const sw = b.visibilitySweep;
  if (!sw || typeof sw !== "object") {
    problems.push("visibilitySweep is required");
  } else {
    if (!Number.isInteger(sw.holdSecs) || sw.holdSecs < 1) {
      problems.push("visibilitySweep.holdSecs must be a positive integer");
    }
    if (!Number.isInteger(sw.runs) || sw.runs < 1) {
      problems.push("visibilitySweep.runs must be a positive integer");
    }
    const rates = Array.isArray(sw.rates) ? sw.rates : [];
    if (
      rates.length < 2 ||
      !rates.every((r, i) => Number.isFinite(r) && r > 0 && (i === 0 || r > rates[i - 1]))
    ) {
      problems.push("visibilitySweep.rates must be a strictly increasing list of rates");
    } else if (!rates.includes(sw.defaultRate)) {
      problems.push("visibilitySweep.defaultRate must be one of visibilitySweep.rates");
    }
    if (!sw.series || typeof sw.series !== "object") {
      problems.push("visibilitySweep.series must be an object");
    } else {
      for (const pid of productIds) {
        const pts = sw.series[pid];
        if (!Array.isArray(pts) || pts.length !== rates.length) {
          problems.push(`visibilitySweep.series.${pid} must have one point per rate`);
          continue;
        }
        pts.forEach((pt, idx) => {
          const prefix = `visibilitySweep.series.${pid}[${idx}]`;
          if (!pt || typeof pt !== "object") {
            problems.push(`${prefix}: must be an object`);
            return;
          }
          if (pt.rate !== rates[idx]) {
            problems.push(`${prefix}: rate must match visibilitySweep.rates[${idx}]`);
          }
          if (!Number.isFinite(pt.achieved) || pt.achieved < 0) {
            problems.push(`${prefix}: achieved must be a non-negative number`);
          }
          if (!Number.isInteger(pt.errors) || pt.errors < 0) {
            problems.push(`${prefix}: errors must be a non-negative integer`);
          }
          if (pt.rejected === true) {
            if (pid === "cetra") problems.push(`${prefix}: cetra cannot be rejected`);
            if (pt.ms !== undefined) problems.push(`${prefix}: rejected cannot also set ms`);
          } else if (!Number.isFinite(pt.ms) || pt.ms <= 0) {
            problems.push(`${prefix}: ms must be a number above 0 when not rejected`);
          }
        });
      }
    }
  }

  // Optional disk breakdown, failed probes, exclusions, and methodology notes.
  if (b.diskBreakdown !== undefined) {
    if (!b.diskBreakdown || typeof b.diskBreakdown !== "object" || Array.isArray(b.diskBreakdown)) {
      problems.push("diskBreakdown must be an object");
    } else {
      for (const [pid, items] of Object.entries(b.diskBreakdown)) {
        if (!productIds.has(pid)) {
          problems.push(`diskBreakdown: unknown product ${pid}`);
        }
        if (!Array.isArray(items) || items.length === 0) {
          problems.push(`diskBreakdown.${pid}: must be a non-empty array`);
          continue;
        }
        items.forEach((item, index) => {
          const prefix = `diskBreakdown.${pid}[${index}]`;
          if (!item || typeof item !== "object") {
            problems.push(`${prefix}: must be an object`);
            return;
          }
          if (isFilled(item.label)) {
            problems.push(...textProblems(`${prefix}.label`, item.label));
          } else {
            problems.push(`${prefix}.label: must be a non-empty string`);
          }
          if (!Number.isFinite(item.mib) || item.mib < 0) {
            problems.push(`${prefix}.mib: must be a non-negative number`);
          }
        });
      }
    }
  }

  checkTextRecords(problems, b.failedProbes, "failedProbes", [
    "product",
    "target",
    "probe",
    "outcome",
  ]);
  checkTextRecords(problems, b.exclusions, "exclusions", ["name", "reason"]);
  checkTextRecords(problems, b.methodologyNotes, "methodologyNotes", ["title", "detail"]);

  if (b.omissions !== undefined) {
    if (!b.omissions || typeof b.omissions !== "object" || Array.isArray(b.omissions)) {
      problems.push("omissions must be an object");
    } else {
      for (const [pid, item] of Object.entries(b.omissions)) {
        if (!productIds.has(pid)) {
          problems.push(`omissions: unknown product ${pid}`);
        }
        const prefix = `omissions.${pid}`;
        if (!item || typeof item !== "object" || Array.isArray(item)) {
          problems.push(`${prefix}: must be an object`);
          continue;
        }
        if (isText(item.short, 30) && isFilled(item.short)) {
          problems.push(...textProblems(`${prefix}.short`, item.short));
        } else {
          problems.push(`${prefix}.short: must be 1 to 30 characters`);
        }
        if (isText(item.detail, 160) && isFilled(item.detail)) {
          problems.push(...textProblems(`${prefix}.detail`, item.detail));
        } else {
          problems.push(`${prefix}.detail: must be 1 to 160 characters`);
        }
      }
    }
  }

  return problems;
}
