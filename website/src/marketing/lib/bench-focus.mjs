/**
 * Pure browser-safe formatting, scaling, and focus-state helpers for `/benchmarks/`.
 * Contains ZERO Node built-ins so both SSR Astro templates and client `<script>` blocks can import it.
 */

/** @typedef {"spans/s" | "req/s" | "ms" | "s" | "MiB" | "services"} Unit */
/** @typedef {{ value?: number, p95?: number, timeoutSecs?: number, hits?: number, context?: string, note?: string }} MetricValue */
/** @typedef {{ id: string, unit: Unit, better: "higher" | "lower", values: Record<string, MetricValue> }} PageResult */
/** @typedef {{ id: string, name: string, color: string }} ProductMeta */
/** @typedef {{ rate: number, achieved: number, ms?: number, rejected?: boolean, errors: number }} SweepPoint */
/** @typedef {{ holdSecs: number, rates: number[], series: Record<string, SweepPoint[]> }} SweepSummary */
/**
 * @typedef {{
 *   id: string,
 *   name: string,
 *   ours: boolean,
 *   isTimeout: boolean,
 *   width: number,
 *   valueText: string,
 *   sub: string,
 * }} CardRowModel
 *
 * @typedef {{
 *   rows: CardRowModel[],
 *   pillText: string | null,
 *   pillTone: "teal" | "neutral" | "timeout" | null,
 *   leadText: string | null,
 * }} CardModel
 */

export const MIN_HEADLINE_LEAD = 1.05;

/** @type {Record<string, string>} */
export const FALLBACK_COLORS = {
  cetra: "#2dd4bf",
  langfuse: "#f59e0b",
  opik: "#38bdf8",
  phoenix: "#fb7185",
  laminar: "#a78bfa",
  langwatch: "#fde047",
  mlflow: "#fb923c",
  helicone: "#f472b6",
};

/** @param {{ id: string, color?: string }} product @returns {string} */
export function productColor(product) {
  return product.color ?? FALLBACK_COLORS[product.id] ?? "#a8a29e";
}

/** @param {string} s @returns {string} */
export function escapeHtml(s) {
  return String(s)
    .replaceAll("&", "&amp;")
    .replaceAll("<", "&lt;")
    .replaceAll(">", "&gt;")
    .replaceAll('"', "&quot;")
    .replaceAll("'", "&#39;");
}

/** @param {readonly string[]} featuredIds @param {string} focused @returns {string[]} */
export function activeProductIds(featuredIds, focused) {
  if (!focused || focused === "all") return [...featuredIds];
  if (focused === "cetra") return ["cetra"];
  return ["cetra", focused];
}

/**
 * @param {number} n
 * @param {number} digits
 * @returns {string}
 */
const fmt = (n, digits) =>
  new Intl.NumberFormat("en-US", {
    minimumFractionDigits: digits,
    maximumFractionDigits: digits,
  }).format(n);

/** @param {number} n @returns {number} */
const round = (n) => (Math.round(n * 10) / 10 >= 100 ? Math.round(n) : Math.round(n * 10) / 10);

/** @param {number} n @returns {string} */
const num = (n) => fmt(round(n), round(n) >= 100 ? 0 : 1);

/** @param {number} value @param {Unit} unit @returns {string} */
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

/** @param {MetricValue} entry @param {Unit} unit @returns {string} */
export function formatEntry(entry, unit) {
  if (entry.timeoutSecs !== undefined) return `Timed out (> ${entry.timeoutSecs} s)`;
  if (entry.value === undefined) return "—";
  return formatValue(entry.value, unit);
}

/** @param {number} n @returns {string} */
export function formatCompactCount(n) {
  if (n >= 100_000) return `${Math.round(n / 1000)}k`;
  if (n >= 1000) return `${(n / 1000).toFixed(1).replace(/\.0$/, "")}k`;
  return fmt(n, 0);
}

/** @param {number} rate @returns {string} */
export function formatRateLabel(rate) {
  if (rate >= 10_000 && rate % 1000 === 0) return `${rate / 1000}k/s`;
  return `${fmt(rate, 0)}/s`;
}

/** @param {number} ms @returns {string} */
export function formatSweepDuration(ms) {
  if (round(ms) < 1000) return `${num(ms)} ms`;
  const secs = ms / 1000;
  if (secs < 60) return `${num(secs)} s`;
  const totalSecs = Math.round(secs);
  const mins = Math.floor(totalSecs / 60);
  const rem = totalSecs % 60;
  return `${mins}m ${String(rem).padStart(2, "0")}s`;
}

/** @param {number} value @param {number} max @returns {number} */
export function barPercent(value, max) {
  if (value === 0 || max === 0) return 0;
  return Math.max(1, Math.round((value / max) * 1000) / 10);
}

/** @param {number} ratio @returns {string} */
export function formatRatio(ratio) {
  const text = ratio >= 100 ? fmt(ratio, 0) : fmt(ratio, 1).replace(/\.0$/, "");
  return `${text}×`;
}

/** @param {Unit} unit @returns {string} */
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

/** @param {Unit} unit @returns {string} */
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
 * Whether a competitor's value can be compared with cetra's.
 * @param {MetricValue} own
 * @param {MetricValue} other
 * @returns {boolean}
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
 * The best comparable rival within `productIds` (or all rivals when omitted).
 * @param {PageResult} result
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

/**
 * How far a competitor leads cetra on a result ("3.8× faster"); null otherwise.
 * @param {PageResult} result
 * @param {string} id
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

/**
 * Compute visible rows, bar scale, ratio pill, and lead text strictly over `visibleIds`.
 * Handles: (a) cetra leads >= 1.05x (`pillTone: "teal"`, `pillText: formatRatio(ratio)`, `leadText`),
 * (b) competitor leads >= 1.05x (`pillTone: "neutral"`, `pillText: "${name} ${formatRatio(inv)} ${aheadWords(unit)}"`, `leadText: null`),
 * (c) tie < 1.05x (`pillTone: null`, `pillText: null`, `leadText: null`),
 * (d) all visible rivals timed out (`pillTone: "timeout"`, `pillText: "timed out"`, `leadText: null`),
 * (e) non-comparable note / mismatched hits (`pillTone: null`, `pillText: null`, `leadText: null`).
 * @param {PageResult} result
 * @param {Record<string, ProductMeta>} productsById
 * @param {readonly string[]} visibleIds
 * @returns {CardModel}
 */
export function computeCardModel(result, productsById, visibleIds) {
  /** @type {{ id: string, product: ProductMeta, v: MetricValue | undefined }[]} */
  const entries = [];
  for (const id of visibleIds) {
    const product = productsById[id];
    if (product) entries.push({ id, product, v: result.values[id] });
  }

  const numericValues = entries.flatMap(({ v }) => (v?.value !== undefined ? [v.value] : []));
  const max = numericValues.length > 0 ? Math.max(...numericValues) : 1;

  const rows = entries.map(({ id, product, v }) => {
    if (!v) {
      return {
        id,
        name: product.name,
        ours: id === "cetra",
        isTimeout: false,
        width: 0,
        valueText: "Not measured",
        sub: "",
      };
    }
    return {
      id,
      name: product.name,
      ours: id === "cetra",
      isTimeout: v.timeoutSecs !== undefined || v.value === undefined,
      width: v.value === undefined ? 100 : barPercent(v.value, max),
      valueText: formatEntry(v, result.unit),
      sub: [v.context, v.note].filter(Boolean).join(" · "),
    };
  });

  const own = result.values.cetra;
  const rivalEntries = entries.filter(({ id }) => id !== "cetra");
  const measuredRivalIds = rivalEntries.filter(({ v }) => v !== undefined).map(({ id }) => id);
  const best = lead(result, visibleIds);

  /** @type {string | null} */
  let pillText = null;
  /** @type {"teal" | "neutral" | "timeout" | null} */
  let pillTone = null;
  /** @type {string | null} */
  let leadText = null;

  if (best && own?.value !== undefined && own.value > 0 && best.value > 0) {
    const bestName = productsById[best.id]?.name ?? best.id;
    if (best.ratio >= MIN_HEADLINE_LEAD) {
      pillTone = "teal";
      pillText = formatRatio(best.ratio);
      leadText = `${pillText} ${leadWords(result.unit)} ${bestName} (${formatValue(best.value, result.unit)})`;
    } else {
      const inv = 1 / best.ratio;
      if (inv >= MIN_HEADLINE_LEAD) {
        pillTone = "neutral";
        pillText = `${bestName} ${formatRatio(inv)} ${aheadWords(result.unit)}`;
      }
    }
  } else if (
    measuredRivalIds.length > 0 &&
    measuredRivalIds.every((id) => result.values[id]?.timeoutSecs !== undefined)
  ) {
    pillTone = "timeout";
    pillText = "timed out";
  } else if (measuredRivalIds.length === 0 && rivalEntries.length > 0) {
    pillTone = "neutral";
    pillText = "not measured";
  }

  return { rows, pillText, pillTone, leadText };
}

/**
 * @typedef {{
 *   id: string,
 *   name: string,
 *   ours: boolean,
 *   valueText: string,
 *   ratioText: string | null,
 *   width: number,
 * }} FootprintRowModel
 *
 * @typedef {{
 *   cetraHeadline: string,
 *   badgeText: string | null,
 *   badgeNeutral: boolean,
 *   rows: FootprintRowModel[],
 * }} FootprintPanelModel
 */

/**
 * Compute rows and badge for a FootprintChart panel strictly over `visibleIds`.
 * @param {PageResult} result
 * @param {Record<string, ProductMeta>} productsById
 * @param {readonly string[]} visibleIds
 * @returns {FootprintPanelModel}
 */
export function computeFootprintPanelModel(result, productsById, visibleIds) {
  const cetra = result.values.cetra;
  const cetraVal = cetra?.value ?? 1;
  /** @type {{ id: string, product: ProductMeta, v: MetricValue | undefined }[]} */
  const visibleEntries = [];
  for (const id of visibleIds) {
    const product = productsById[id];
    if (product) visibleEntries.push({ id, product, v: result.values[id] });
  }

  const numeric = visibleEntries.flatMap(({ v }) => (v?.value !== undefined ? [v.value] : []));
  const maxVal = numeric.length > 0 ? Math.max(...numeric) : 1;

  const rows = visibleEntries
    .map(({ id, product, v }) => {
      const ours = id === "cetra";
      if (!v) {
        return {
          id,
          name: product.name,
          ours,
          valueText: "Not measured",
          ratioText: null,
          width: 0,
          missing: true,
        };
      }
      const val = v.value ?? 0;
      const ratio = !ours && val > 0 && cetraVal > 0 ? val / cetraVal : null;
      return {
        id,
        name: product.name,
        ours,
        valueText: formatEntry(v, result.unit),
        ratioText: ratio !== null && ratio >= 1.1 ? formatRatio(ratio) : null,
        width: v.value === undefined ? 100 : barPercent(val, maxVal),
        missing: false,
      };
    })
    .sort((a, z) =>
      a.ours ? -1 : z.ours ? 1 : a.missing !== z.missing ? (a.missing ? 1 : -1) : a.width - z.width,
    )
    .map(({ missing: _missing, ...row }) => row);

  const allRivals = visibleEntries.filter(({ id }) => id !== "cetra");
  const rivals = allRivals.filter(
    /** @returns {e is { id: string, product: ProductMeta, v: MetricValue }} */
    (e) => e.v !== undefined,
  );
  const comparableRivals = rivals.filter(
    ({ v }) => cetra && comparable(cetra, v) && (v.value ?? 0) > 0 && cetraVal > 0,
  );

  /** @type {string | null} */
  let badgeText = null;
  let badgeNeutral = false;
  if (rivals.length === 0 && allRivals.length > 0) {
    badgeText = "not measured";
    badgeNeutral = true;
  } else if (rivals.length === 1) {
    const rival = rivals[0];
    if (comparableRivals.length === 1) {
      const rivalVal = /** @type {number} */ (rival.v.value);
      const ratio = rivalVal / cetraVal;
      const inv = cetraVal / rivalVal;
      if (inv >= MIN_HEADLINE_LEAD) {
        badgeText = `${rival.product.name} ${formatRatio(inv)} ${aheadWords(result.unit)}`;
        badgeNeutral = true;
      } else if (ratio >= MIN_HEADLINE_LEAD) {
        badgeText = `${formatRatio(ratio)} ${aheadWords(result.unit)}`;
      }
    } else if (rival.v.timeoutSecs !== undefined) {
      badgeText = "timed out";
      badgeNeutral = true;
    }
  } else if (comparableRivals.length > 0) {
    const minRatio = Math.min(
      ...comparableRivals.map(({ v }) => /** @type {number} */ (v.value) / cetraVal),
    );
    const maxRatio = Math.max(
      ...comparableRivals.map(({ v }) => /** @type {number} */ (v.value) / cetraVal),
    );
    if (minRatio <= 1 / MIN_HEADLINE_LEAD) {
      const leader = comparableRivals.reduce((a, b) =>
        /** @type {number} */ (a.v.value) < /** @type {number} */ (b.v.value) ? a : b,
      );
      const inv = cetraVal / /** @type {number} */ (leader.v.value);
      badgeText = `${leader.product.name} ${formatRatio(inv)} ${aheadWords(result.unit)}`;
      badgeNeutral = true;
    } else if (maxRatio >= MIN_HEADLINE_LEAD) {
      badgeText = `up to ${formatRatio(maxRatio)} ${aheadWords(result.unit)}`;
    }
  }

  return {
    cetraHeadline: cetra ? formatEntry(cetra, result.unit) : "—",
    badgeText,
    badgeNeutral,
    rows,
  };
}

/**
 * @typedef {{
 *   id: string,
 *   name: string,
 *   ours: boolean,
 *   isTimeout: boolean,
 *   missedHits: boolean,
 *   hasNeutralNote: boolean,
 *   tip: string | null,
 *   displayValue: string,
 *   width: number,
 * }} SearchRowModel
 *
 * @typedef {{
 *   rows: SearchRowModel[],
 *   badgeText: string | null,
 *   badgeNeutral: boolean,
 * }} SearchCardModel
 */

/**
 * Compute rows and badge for a SearchChart card strictly over `visibleIds`.
 * @param {PageResult} result
 * @param {Record<string, ProductMeta>} productsById
 * @param {readonly string[]} visibleIds
 * @returns {SearchCardModel}
 */
export function computeSearchCardModel(result, productsById, visibleIds) {
  /** @type {{ id: string, product: ProductMeta, v: MetricValue | undefined }[]} */
  const entries = [];
  for (const id of visibleIds) {
    const product = productsById[id];
    if (product) entries.push({ id, product, v: result.values[id] });
  }

  const cetraHits = result.values.cetra?.hits;
  const numeric = entries.flatMap(({ v }) => (v?.value !== undefined ? [v.value] : []));
  const max = numeric.length > 0 ? Math.max(...numeric) : 1;

  const rows = entries.map(({ id, product, v }) => {
    const ours = id === "cetra";
    if (!v) {
      return {
        id,
        name: product.name,
        ours,
        isTimeout: false,
        missedHits: false,
        hasNeutralNote: false,
        tip: null,
        displayValue: "Not measured",
        width: 0,
      };
    }
    const isTimeout = v.timeoutSecs !== undefined;
    const missedHits =
      !ours &&
      !isTimeout &&
      cetraHits !== undefined &&
      cetraHits > 0 &&
      v.hits !== undefined &&
      v.hits < cetraHits &&
      (v.note === undefined || v.hits === 0);
    const hasNeutralNote = !ours && !isTimeout && v.note !== undefined && (v.hits ?? 0) > 0;
    const tip = missedHits
      ? `${product.name} returned ${v.hits} of ${cetraHits} matching spans`
      : hasNeutralNote
        ? /** @type {string} */ (v.note)
        : null;
    const valueText = formatEntry(v, result.unit);
    const displayValue = isTimeout
      ? `> ${v.timeoutSecs} s`
      : tip !== null && v.hits !== undefined
        ? `${valueText} (${v.hits} hits)`
        : valueText;
    const width = isTimeout ? 100 : v.value !== undefined ? barPercent(v.value, max) : 0;
    return {
      id,
      name: product.name,
      ours,
      isTimeout,
      missedHits,
      hasNeutralNote,
      tip,
      displayValue,
      width,
    };
  });

  const allRivals = entries.filter(({ id }) => id !== "cetra");
  const visibleRivals = allRivals.filter(
    /** @returns {e is { id: string, product: ProductMeta, v: MetricValue }} */
    (e) => e.v !== undefined,
  );
  const best = lead(result, visibleIds);

  /** @type {string | null} */
  let badgeText = null;
  let badgeNeutral = false;

  if (visibleRivals.length === 0 && allRivals.length > 0) {
    badgeText = "not measured";
    badgeNeutral = true;
  } else if (best && best.ratio >= MIN_HEADLINE_LEAD) {
    badgeText = `${formatRatio(best.ratio)} faster`;
  } else {
    const aheadMatch =
      best && best.ratio < 1 ? visibleRivals.find(({ id }) => id === best.id) : undefined;
    const aheadText = aheadMatch ? ahead(result, aheadMatch.id) : null;
    if (aheadMatch && aheadText !== null) {
      badgeText = `${aheadMatch.product.name} ${aheadText}`;
      badgeNeutral = true;
    } else if (
      visibleRivals.length > 0 &&
      visibleRivals.every(({ v }) => v.timeoutSecs !== undefined)
    ) {
      badgeText = "timed out";
    } else if (
      cetraHits !== undefined &&
      cetraHits > 0 &&
      visibleRivals.length > 0 &&
      visibleRivals.every(({ v }) => v.timeoutSecs !== undefined || v.hits === 0)
    ) {
      badgeText = "only tool with hits";
    } else if (visibleRivals.length === 1 && visibleRivals[0].v.note !== undefined) {
      badgeText = visibleRivals[0].v.note;
      badgeNeutral = true;
    }
  }

  return { rows, badgeText, badgeNeutral };
}

const LINEAR_STEPS = [
  5, 10, 20, 50, 100, 200, 500, 1_000, 2_000, 5_000, 10_000, 15_000, 30_000, 60_000, 120_000,
  300_000, 600_000, 1_200_000, 1_800_000, 3_600_000,
];

/**
 * Dynamic linear Y scale from max measured ms across visible series.
 * @param {number} maxMs
 * @returns {{ maxY: number, ticks: number[] }}
 */
export function computeLinearScale(maxMs) {
  const safeMax = Number.isFinite(maxMs) && maxMs > 0 ? maxMs : 100;
  let step = LINEAR_STEPS.find((s) => Math.ceil(safeMax / s) <= 7);
  if (step === undefined) {
    step = 3_600_000;
    while (Math.ceil(safeMax / step) > 7) step *= 2;
  }
  const count = Math.max(2, Math.ceil(safeMax / step));
  const maxY = count * step;
  const ticks = Array.from({ length: count + 1 }, (_, i) => i * step);
  return { maxY, ticks };
}

/**
 * Dynamic log Y scale expanding above 1,000,000 ms if any visible point exceeds it.
 * @param {number} maxMs
 * @returns {{ maxLog: number, ticks: number[] }}
 */
export function computeLogScale(maxMs) {
  const ticks = [10, 50, 100, 1000, 10_000, 60_000, 600_000];
  if (!Number.isFinite(maxMs) || maxMs <= 1_000_000) {
    return { maxLog: 1_000_000, ticks };
  }
  const maxLog = Math.pow(10, Math.ceil(Math.log10(maxMs)));
  for (let hourTick = 3_600_000; hourTick <= maxLog; hourTick *= 10) {
    ticks.push(hourTick);
  }
  return { maxLog, ticks };
}

/** @param {number} ms @returns {string} */
export function formatLinearTick(ms) {
  if (ms === 0) return "0 s";
  if (ms < 1000) return `${Math.round(ms)} ms`;
  if (ms < 60_000) return `${Number((ms / 1000).toFixed(1))} s`;
  if (ms % 60_000 === 0) return `${ms / 60_000}m`;
  return `${Math.floor(ms / 60_000)}m ${Math.round((ms % 60_000) / 1000)}s`;
}

/** @param {number} ms @returns {string} */
export function formatLogTick(ms) {
  if (ms < 1000) return `${ms} ms`;
  if (ms < 60_000) return `${ms / 1000} s`;
  if (ms < 3_600_000) return `${ms / 60_000}m`;
  return `${ms / 3_600_000}h`;
}

/**
 * Build a concise factual footnote for the currently visible visibility-sweep products.
 * @param {SweepSummary} sweep
 * @param {readonly { id: string, name: string }[]} visibleProducts
 * @returns {string}
 */
export function buildSweepFootnote(sweep, visibleProducts) {
  const fmtInt = (n) =>
    new Intl.NumberFormat("en-US", { maximumFractionDigits: 0 }).format(Math.round(n));
  const rivals = visibleProducts.filter((p) => p.id !== "cetra");
  /** @type {string[]} */
  const rivalParts = [];

  for (const p of rivals) {
    const pts = sweep.series[p.id] ?? [];
    const measured = pts.filter((pt) => !pt.rejected && pt.ms !== undefined);
    const firstRej = pts.find((pt) => pt.rejected);
    const firstErr = measured.find((pt) => pt.errors > 0);
    if (measured.length === 0 && firstRej) {
      rivalParts.push(
        firstRej.errors === 0
          ? `${p.name} exceeds the 30m drain cap at every tested rate (${formatRateLabel(firstRej.rate)}+)`
          : `${p.name} rejects spans at every tested rate (${formatRateLabel(firstRej.rate)}+)`,
      );
    } else if (measured.length > 0) {
      const peakMs = measured.reduce((best, pt) => ((pt.ms ?? 0) > (best.ms ?? 0) ? pt : best));
      const peakAch = measured.reduce((best, pt) => (pt.achieved > best.achieved ? pt : best));
      if (firstRej && firstRej.errors === 0) {
        rivalParts.push(
          `${p.name} reaches ${formatSweepDuration(/** @type {number} */ (peakMs.ms))} before exceeding the 30m drain cap at ${formatRateLabel(firstRej.rate)}`,
        );
      } else if (firstRej && firstErr) {
        const peakErr = measured.reduce((best, pt) => (pt.errors > best.errors ? pt : best));
        rivalParts.push(
          `${p.name} drops spans from ${formatRateLabel(firstErr.rate)} (up to ${formatCompactCount(peakErr.errors)} errors) and rejects probes at ${formatRateLabel(firstRej.rate)}`,
        );
      } else if (firstRej) {
        rivalParts.push(
          `${p.name} reaches ${formatSweepDuration(/** @type {number} */ (peakMs.ms))} before rejecting spans at ${formatRateLabel(firstRej.rate)}`,
        );
      } else {
        rivalParts.push(
          `${p.name} reaches ${formatSweepDuration(/** @type {number} */ (peakMs.ms))} (${fmtInt(peakAch.achieved)}/s achieved)`,
        );
      }
    }
  }

  const cetraPts = (sweep.series.cetra ?? []).filter((pt) => !pt.rejected && pt.ms !== undefined);
  const lastCetra = cetraPts.at(-1);
  const cetraPart = lastCetra
    ? `cetra stays at ${formatSweepDuration(/** @type {number} */ (lastCetra.ms))} up to ${fmtInt(lastCetra.achieved)} spans/s with ${lastCetra.errors === 0 ? "zero errors" : `${formatCompactCount(lastCetra.errors)} errors`}.`
    : "";

  if (rivalParts.length === 0) return cetraPart;
  return `${rivalParts.join("; ")}. ${cetraPart}`.trim();
}
