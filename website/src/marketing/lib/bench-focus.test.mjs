import assert from "node:assert/strict";
import { test } from "node:test";
import {
  activeProductIds,
  buildSweepFootnote,
  computeCardModel,
  computeFootprintPanelModel,
  computeLinearScale,
  computeLogScale,
  computeSearchCardModel,
  escapeHtml,
} from "./bench-focus.mjs";

const PRODUCTS = {
  cetra: { id: "cetra", name: "cetra", color: "#2dd4bf" },
  langfuse: { id: "langfuse", name: "Langfuse", color: "#f59e0b" },
  opik: { id: "opik", name: "Opik", color: "#38bdf8" },
  phoenix: { id: "phoenix", name: "Phoenix", color: "#fb7185" },
  laminar: { id: "laminar", name: "Laminar", color: "#a78bfa" },
  mlflow: { id: "mlflow", name: "MLflow", color: "#fb923c" },
};

const FEATURED = ["cetra", "langfuse", "opik", "phoenix"];

test("escapeHtml escapes HTML special characters", () => {
  assert.equal(
    escapeHtml("<script>\"a\" & 'b'</script>"),
    "&lt;script&gt;&quot;a&quot; &amp; &#39;b&#39;&lt;/script&gt;",
  );
});

test("activeProductIds returns featured list on all and 2-series pair on focus", () => {
  assert.deepEqual(activeProductIds(FEATURED, "all"), FEATURED);
  assert.deepEqual(activeProductIds(FEATURED, ""), FEATURED);
  assert.deepEqual(activeProductIds(FEATURED, "laminar"), ["cetra", "laminar"]);
  assert.deepEqual(activeProductIds(FEATURED, "cetra"), ["cetra"]);
});

test("computeCardModel scales strictly to visible products in 4-featured and 2-series modes", () => {
  const result = {
    id: "disk",
    unit: /** @type {const} */ ("MiB"),
    better: /** @type {const} */ ("lower"),
    values: {
      cetra: { value: 870 },
      langfuse: { value: 10965 },
      opik: { value: 4000 },
      phoenix: { value: 8844 },
      laminar: { value: 24542 },
    },
  };

  // In 4-featured mode, max must be Langfuse (10965) and NOT hidden Laminar (24542).
  const featuredModel = computeCardModel(result, PRODUCTS, FEATURED);
  assert.equal(featuredModel.rows.length, 4);
  assert.equal(featuredModel.rows.find((r) => r.id === "langfuse")?.width, 100);
  assert.equal(featuredModel.pillTone, "teal");
  assert.equal(featuredModel.pillText, "4.6×");
  assert.equal(featuredModel.leadText, "4.6× less than Opik (3.9 GiB)");

  // Focusing hidden Laminar scales strictly to cetra vs. Laminar (24542 -> 100%).
  const laminarModel = computeCardModel(result, PRODUCTS, ["cetra", "laminar"]);
  assert.deepEqual(
    laminarModel.rows.map((r) => r.id),
    ["cetra", "laminar"],
  );
  assert.equal(laminarModel.rows[1].width, 100);
  assert.equal(laminarModel.pillTone, "teal");
  assert.equal(laminarModel.pillText, "28.2×");
  assert.equal(laminarModel.leadText, "28.2× less than Laminar (24.0 GiB)");
});

test("computeCardModel handles timeout, non-comparable note/hits, tie, and competitor lead", () => {
  const timeoutResult = {
    id: "search-phrase",
    unit: /** @type {const} */ ("ms"),
    better: /** @type {const} */ ("lower"),
    values: {
      cetra: { value: 13.5, hits: 500 },
      phoenix: { timeoutSecs: 120 },
    },
  };
  const timeoutModel = computeCardModel(timeoutResult, PRODUCTS, ["cetra", "phoenix"]);
  assert.equal(timeoutModel.pillTone, "timeout");
  assert.equal(timeoutModel.pillText, "timed out");
  assert.equal(timeoutModel.leadText, null);
  assert.equal(timeoutModel.rows[1].isTimeout, true);
  assert.equal(timeoutModel.rows[1].width, 100);

  const nonComparableNote = {
    id: "load-list",
    unit: /** @type {const} */ ("ms"),
    better: /** @type {const} */ ("lower"),
    values: {
      cetra: { value: 5.6 },
      phoenix: { value: 27.9, note: "at 50 spans/s" },
    },
  };
  const noteModel = computeCardModel(nonComparableNote, PRODUCTS, ["cetra", "phoenix"]);
  assert.equal(noteModel.pillTone, null);
  assert.equal(noteModel.pillText, null);
  assert.equal(noteModel.leadText, null);
  assert.equal(noteModel.rows[1].sub, "at 50 spans/s");

  const mismatchedHits = {
    id: "search-phrase",
    unit: /** @type {const} */ ("ms"),
    better: /** @type {const} */ ("lower"),
    values: {
      cetra: { value: 13.5, hits: 500 },
      mlflow: { value: 90, hits: 42 },
    },
  };
  const hitsModel = computeCardModel(mismatchedHits, PRODUCTS, ["cetra", "mlflow"]);
  assert.equal(hitsModel.pillTone, null);
  assert.equal(hitsModel.pillText, null);
  assert.equal(hitsModel.leadText, null);

  const tieResult = {
    id: "trace-list",
    unit: /** @type {const} */ ("ms"),
    better: /** @type {const} */ ("lower"),
    values: {
      cetra: { value: 10 },
      opik: { value: 10.3 },
    },
  };
  const tieModel = computeCardModel(tieResult, PRODUCTS, ["cetra", "opik"]);
  assert.equal(tieModel.pillTone, null);
  assert.equal(tieModel.pillText, null);
  assert.equal(tieModel.leadText, null);

  const competitorAhead = {
    id: "trace-list",
    unit: /** @type {const} */ ("ms"),
    better: /** @type {const} */ ("lower"),
    values: {
      cetra: { value: 20 },
      opik: { value: 10 },
    },
  };
  const aheadModel = computeCardModel(competitorAhead, PRODUCTS, ["cetra", "opik"]);
  assert.equal(aheadModel.pillTone, "neutral");
  assert.equal(aheadModel.pillText, "Opik 2× faster");
  assert.equal(aheadModel.leadText, null);
});

test("computeLinearScale adapts cleanly across ms, seconds, 14m, and 30m", () => {
  const s500 = computeLinearScale(500);
  assert.equal(s500.maxY, 500);
  assert.deepEqual(s500.ticks, [0, 100, 200, 300, 400, 500]);

  const s45 = computeLinearScale(45_000);
  assert.equal(s45.maxY, 50_000);
  assert.deepEqual(s45.ticks, [0, 10_000, 20_000, 30_000, 40_000, 50_000]);

  const s14m = computeLinearScale(840_000);
  assert.equal(s14m.maxY, 840_000);
  assert.deepEqual(s14m.ticks, [0, 120_000, 240_000, 360_000, 480_000, 600_000, 720_000, 840_000]);

  const s30m = computeLinearScale(1_800_000);
  assert.equal(s30m.maxY, 1_800_000);
  assert.deepEqual(s30m.ticks, [0, 300_000, 600_000, 900_000, 1_200_000, 1_500_000, 1_800_000]);
});

test("computeLogScale keeps 1M ms ceiling up to 1M and expands above 1M", () => {
  const le1m = computeLogScale(777_860);
  assert.equal(le1m.maxLog, 1_000_000);
  assert.deepEqual(le1m.ticks, [10, 50, 100, 1000, 10_000, 60_000, 600_000]);

  const exact1m = computeLogScale(1_000_000);
  assert.equal(exact1m.maxLog, 1_000_000);

  const gt1m = computeLogScale(2_400_000);
  assert.ok(gt1m.maxLog > 1_000_000);
  assert.ok(gt1m.maxLog >= 2_400_000);
  assert.ok(gt1m.ticks.includes(3_600_000));
});

test("buildSweepFootnote summarizes measured, rejected, and 100%-rejected series", () => {
  const sweep = {
    holdSecs: 120,
    rates: [100, 500, 1500],
    series: {
      cetra: [
        { rate: 100, achieved: 100, ms: 12, errors: 0 },
        { rate: 500, achieved: 500, ms: 14, errors: 0 },
        { rate: 1500, achieved: 1500, ms: 15, errors: 0 },
      ],
      mlflow: [
        { rate: 100, achieved: 12, rejected: true, errors: 1200 },
        { rate: 500, achieved: 15, rejected: true, errors: 5000 },
        { rate: 1500, achieved: 20, rejected: true, errors: 15000 },
      ],
    },
  };
  const note = buildSweepFootnote(sweep, [PRODUCTS.cetra, PRODUCTS.mlflow]);
  assert.match(note, /MLflow rejects spans at every tested rate \(100\/s\+\)/);
  assert.match(note, /cetra stays at 15\.0 ms up to 1,500 spans\/s with zero errors\./);
});

test("computeFootprintPanelModel scopes rows and switches badge to neutral when competitor leads", () => {
  const result = {
    id: "settled-memory",
    unit: /** @type {const} */ ("MiB"),
    better: /** @type {const} */ ("lower"),
    values: {
      cetra: { value: 200 },
      langfuse: { value: 2888 },
      opik: { value: 150 },
      phoenix: { value: 632 },
      laminar: { value: 964 },
    },
  };

  const focusOpik = computeFootprintPanelModel(result, PRODUCTS, ["cetra", "opik"]);
  assert.equal(focusOpik.rows.length, 2);
  assert.equal(focusOpik.badgeText, "Opik 1.3× less");
  assert.equal(focusOpik.badgeNeutral, true);

  const focusLangfuse = computeFootprintPanelModel(result, PRODUCTS, ["cetra", "langfuse"]);
  assert.equal(focusLangfuse.badgeText, "14.4× less");
  assert.equal(focusLangfuse.badgeNeutral, false);
});

test("computeSearchCardModel follows exact badge precedence and neutral trace-note handling", () => {
  const chineseResult = {
    id: "search-chinese",
    unit: /** @type {const} */ ("ms"),
    better: /** @type {const} */ ("lower"),
    values: {
      cetra: { value: 52, hits: 299 },
      langfuse: { value: 20, hits: 0, note: "skips unspaced CJK" },
      phoenix: { timeoutSecs: 120 },
      mlflow: { value: 80, hits: 142, note: "trace-level hits" },
    },
  };

  // All timed out or 0 hits -> "only tool with hits"
  const featured = computeSearchCardModel(chineseResult, PRODUCTS, [
    "cetra",
    "langfuse",
    "phoenix",
  ]);
  assert.equal(featured.badgeText, "only tool with hits");
  assert.equal(featured.badgeNeutral, false);
  const lfRow = featured.rows.find((r) => r.id === "langfuse");
  assert.equal(lfRow?.missedHits, true);
  assert.equal(lfRow?.hasNeutralNote, false);
  assert.equal(lfRow?.tip, "Langfuse returned 0 of 299 matching spans");

  // Single focused rival with timeout -> "timed out" and dynamic timeout label
  const phx = computeSearchCardModel(chineseResult, PRODUCTS, ["cetra", "phoenix"]);
  assert.equal(phx.badgeText, "timed out");
  assert.equal(phx.rows[1].displayValue, "> 120 s");

  // Trace-level hits > 0 with note -> neutral badge & neutral tooltip (not missedHits!)
  const mlf = computeSearchCardModel(chineseResult, PRODUCTS, ["cetra", "mlflow"]);
  assert.equal(mlf.badgeText, "trace-level hits");
  assert.equal(mlf.badgeNeutral, true);
  assert.equal(mlf.rows[1].missedHits, false);
  assert.equal(mlf.rows[1].hasNeutralNote, true);
  assert.equal(mlf.rows[1].tip, "trace-level hits");
});

test("buildSweepFootnote distinguishes 0-error drain timeout and mid-sweep span drops", () => {
  const sweep = {
    holdSecs: 120,
    rates: [100, 200, 500, 20000],
    series: {
      cetra: [
        { rate: 100, achieved: 100, ms: 16.8, errors: 0 },
        { rate: 200, achieved: 200, ms: 12.5, errors: 0 },
        { rate: 500, achieved: 500, ms: 12.2, errors: 0 },
        { rate: 20000, achieved: 19970, ms: 24.0, errors: 0 },
      ],
      langwatch: [
        { rate: 100, achieved: 101, ms: 305987.8, errors: 0 },
        { rate: 200, achieved: 200, ms: 722148.7, errors: 0 },
        { rate: 500, achieved: 500, rejected: true, errors: 0 },
        { rate: 20000, achieved: 1107, rejected: true, errors: 0 },
      ],
      helicone: [
        { rate: 100, achieved: 2.1, ms: 7054.8, errors: 3674 },
        { rate: 200, achieved: 1.5, ms: 4022.9, errors: 3682 },
        { rate: 500, achieved: 2.5, ms: 1511.2, errors: 3622 },
        { rate: 20000, achieved: 0, rejected: true, errors: 60456 },
      ],
    },
  };
  const lwNote = buildSweepFootnote(sweep, [
    PRODUCTS.cetra,
    { id: "langwatch", name: "LangWatch" },
  ]);
  assert.match(lwNote, /LangWatch reaches 12m 02s before exceeding the 30m drain cap at 500\/s/);

  const hcNote = buildSweepFootnote(sweep, [PRODUCTS.cetra, { id: "helicone", name: "Helicone" }]);
  assert.match(
    hcNote,
    /Helicone drops spans from 100\/s \(up to 3\.7k errors\) and rejects probes at 20k\/s/,
  );
});

test("missing rivals render Not measured rows and sub-1 restore scales to 100%", () => {
  const prods = {
    ...PRODUCTS,
    langwatch: { id: "langwatch", name: "LangWatch", color: "#fde047" },
  };
  const restore = {
    id: "restore",
    unit: /** @type {const} */ ("s"),
    better: /** @type {const} */ ("lower"),
    values: {
      cetra: { value: 0.48 },
      langfuse: { value: 47.27 },
    },
  };

  const card = computeCardModel(restore, prods, ["cetra", "langwatch"]);
  assert.equal(card.rows.length, 2);
  assert.equal(card.rows[0].width, 100);
  assert.equal(card.rows[1].valueText, "Not measured");
  assert.equal(card.rows[1].width, 0);
  assert.equal(card.pillTone, "neutral");
  assert.equal(card.pillText, "not measured");

  const fp = computeFootprintPanelModel(restore, prods, ["cetra", "langwatch"]);
  assert.equal(fp.rows.length, 2);
  assert.equal(fp.rows[0].id, "cetra");
  assert.equal(fp.rows[0].width, 100);
  assert.equal(fp.rows[1].id, "langwatch");
  assert.equal(fp.rows[1].valueText, "Not measured");
  assert.equal(fp.rows[1].width, 0);
  assert.equal(fp.badgeText, "not measured");
  assert.equal(fp.badgeNeutral, true);

  const search = {
    id: "search-phrase",
    unit: /** @type {const} */ ("ms"),
    better: /** @type {const} */ ("lower"),
    values: { cetra: { value: 13.5, hits: 500 } },
  };
  const sc = computeSearchCardModel(search, prods, ["cetra", "langwatch"]);
  assert.equal(sc.rows.length, 2);
  assert.equal(sc.rows[0].width, 100);
  assert.equal(sc.rows[1].displayValue, "Not measured");
  assert.equal(sc.rows[1].width, 0);
  assert.equal(sc.badgeText, "not measured");
  assert.equal(sc.badgeNeutral, true);
});
