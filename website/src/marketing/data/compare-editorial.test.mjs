import assert from "node:assert/strict";
import { test } from "node:test";
import {
  findResult,
  formatCompactCount,
  formatEntry,
  formatRatio,
  formatSweepDuration,
  loadBenchmarks,
} from "./benchmarks.mjs";
import { COMPETITORS, textProblems } from "./compare.mjs";
import {
  editorialFor,
  isMeasuredCompetitor,
  loadAllEditorials,
  MEASURED_COMPETITORS,
  validateEditorial,
} from "./compare-editorial.mjs";
import { formatMoney, formatUnits, monthlyPrice, PLANS } from "./pricing.mjs";

/**
 * Collects every string field inside an editorial record with its field path.
 * @param {import("./compare-editorial.mjs").CompetitorEditorial} entry
 */
function allTextFields(entry) {
  /** @type {[string, string][]} */
  const fields = [
    ["eyebrow", entry.eyebrow],
    ["metaTitle", entry.metaTitle],
    ["metaDescription", entry.metaDescription],
    ["tagline", entry.tagline],
    ["hubSummary", entry.hubSummary],
    ["ogTagline", entry.ogTagline],
    ["verdict.headline", entry.verdict.headline],
    ["verdict.summary", entry.verdict.summary],
    ["architecture.title", entry.architecture.title],
    ["architecture.summary", entry.architecture.summary],
    ["architecture.day2Ops", entry.architecture.day2Ops],
    ["cost.title", entry.cost.title],
    ["cost.summary", entry.cost.summary],
    ["cost.footnote", entry.cost.footnote],
  ];
  if (entry.cost.basisNote !== undefined) {
    fields.push(["cost.basisNote", entry.cost.basisNote]);
  }
  entry.verdict.wedges.forEach((w, i) => {
    fields.push([`verdict.wedges[${i}].label`, w.label]);
    fields.push([`verdict.wedges[${i}].cetra`, w.cetra]);
    fields.push([`verdict.wedges[${i}].them`, w.them]);
  });
  entry.architecture.cetraPoints.forEach((p, i) => {
    fields.push([`architecture.cetraPoints[${i}]`, p]);
  });
  entry.architecture.themPoints.forEach((p, i) => {
    fields.push([`architecture.themPoints[${i}]`, p]);
  });
  entry.cost.rows.forEach((r, i) => {
    fields.push([`cost.rows[${i}].tier`, r.tier]);
    fields.push([`cost.rows[${i}].cetra`, r.cetra]);
    fields.push([`cost.rows[${i}].them`, r.them]);
    fields.push([`cost.rows[${i}].delta`, r.delta]);
  });
  entry.switchReasons.forEach((r, i) => {
    fields.push([`switchReasons[${i}].title`, r.title]);
    fields.push([`switchReasons[${i}].body`, r.body]);
  });
  entry.faqs.forEach((f, i) => {
    fields.push([`faqs[${i}].question`, f.question]);
    fields.push([`faqs[${i}].answerText`, f.answerText]);
  });
  return fields;
}

test("loadAllEditorials covers every slug in COMPETITORS", () => {
  const all = loadAllEditorials();
  assert.deepEqual(Object.keys(all).sort(), [...COMPETITORS].sort());
});

test("every competitor passes validateEditorial and structural limits", () => {
  for (const slug of COMPETITORS) {
    const entry = editorialFor(slug);
    assert.deepEqual(validateEditorial(slug, entry), [], slug);
    assert.ok([...entry.metaDescription].length <= 160, `${slug} metaDescription <= 160`);
    assert.ok(!entry.metaTitle.includes("· cetra"), `${slug} metaTitle omits suffix`);
    assert.ok([...entry.ogTagline].length <= 120, `${slug} ogTagline <= 120`);
    assert.equal(entry.verdict.wedges.length, 3, `${slug} has 3 wedges`);
    assert.ok(entry.cost.rows.length >= 3, `${slug} has >= 3 cost rows`);
    assert.equal(entry.switchReasons.length, 4, `${slug} has 4 switchReasons`);
    assert.ok(entry.faqs.length >= 3 && entry.faqs.length <= 4, `${slug} has 3-4 FAQs`);
  }
});

test("every text field across all 9 competitors passes textProblems and terminology rules", () => {
  for (const slug of COMPETITORS) {
    const entry = editorialFor(slug);
    for (const [field, text] of allTextFields(entry)) {
      assert.deepEqual(textProblems(`${slug}.${field}`, text), [], `${slug}.${field}`);
      assert.ok(!/\bon-prem(ise)?\b/i.test(text), `${slug}.${field} avoids on-prem`);
      // Allow the official SPDX name "Elastic License 2.0", require British "licence" elsewhere.
      const withoutElastic = text.replaceAll("Elastic License 2.0", "");
      assert.ok(!/\blicense\b/i.test(withoutElastic), `${slug}.${field} uses British licence`);
    }
  }
});

test("MEASURED_COMPETITORS and isMeasuredCompetitor match measuredInBenchmarks", () => {
  assert.deepEqual(MEASURED_COMPETITORS, [
    "langfuse",
    "laminar",
    "phoenix",
    "opik",
    "mlflow",
    "langwatch",
    "helicone",
  ]);
  for (const slug of COMPETITORS) {
    const entry = editorialFor(slug);
    const expected = MEASURED_COMPETITORS.includes(/** @type {any} */ (slug));
    assert.equal(isMeasuredCompetitor(slug), expected, slug);
    assert.equal(entry.measuredInBenchmarks, expected, slug);
  }
  assert.equal(isMeasuredCompetitor("nonexistent"), false);
});

test("all measured competitor editorials reflect live benchmarks.json values", () => {
  const b = loadBenchmarks();
  const ingest = findResult(b, "ingest-rate");
  const disk = findResult(b, "disk");
  const search = findResult(b, "search-phrase");
  const idle = findResult(b, "idle-memory");
  const restore = findResult(b, "restore");
  const defaultRate = b.visibilitySweep.defaultRate;

  for (const slug of MEASURED_COMPETITORS) {
    const entry = editorialFor(slug);
    const allText = allTextFields(entry)
      .map(([, v]) => v)
      .join("\n");

    const ingestRatio = formatRatio(
      /** @type {number} */ (ingest.values.cetra.value) /
        /** @type {number} */ (ingest.values[slug].value),
    );
    const cetraIngest = formatEntry(ingest.values.cetra, ingest.unit);
    const themIngest = formatEntry(ingest.values[slug], ingest.unit);
    const cetraIdle = formatEntry(idle.values.cetra, idle.unit);
    const themIdle = formatEntry(idle.values[slug], idle.unit);

    assert.ok(allText.includes(ingestRatio), `${slug} includes ingest ratio ${ingestRatio}`);
    assert.ok(allText.includes(cetraIngest), `${slug} includes cetra ingest ${cetraIngest}`);
    assert.ok(allText.includes(themIngest), `${slug} includes them ingest ${themIngest}`);
    assert.ok(allText.includes(cetraIdle), `${slug} includes cetra idle ${cetraIdle}`);
    assert.ok(allText.includes(themIdle), `${slug} includes them idle ${themIdle}`);

    const lagPt = b.visibilitySweep.series[slug].find((p) => p.rate === defaultRate);
    assert.ok(lagPt);
    if (lagPt.rejected && lagPt.errors === 0) {
      assert.ok(allText.includes("> 30m"), `${slug} includes > 30m drain timeout`);
    } else if (lagPt.rejected) {
      assert.ok(
        allText.includes(formatCompactCount(lagPt.errors)),
        `${slug} includes rejected error count`,
      );
    } else {
      assert.ok(
        allText.includes(formatSweepDuration(/** @type {number} */ (lagPt.ms))),
        `${slug} includes lag duration`,
      );
    }

    if (disk.values[slug]?.value !== undefined && restore.values[slug]?.value !== undefined) {
      const diskRatio = formatRatio(
        /** @type {number} */ (disk.values[slug].value) /
          /** @type {number} */ (disk.values.cetra.value),
      );
      const cetraDisk = formatEntry(disk.values.cetra, disk.unit);
      const themDisk = formatEntry(disk.values[slug], disk.unit);
      const cetraRestore = formatEntry(restore.values.cetra, restore.unit);
      const themRestore = formatEntry(restore.values[slug], restore.unit);

      assert.ok(allText.includes(diskRatio), `${slug} includes disk ratio ${diskRatio}`);
      assert.ok(allText.includes(cetraDisk), `${slug} includes cetra disk ${cetraDisk}`);
      assert.ok(allText.includes(themDisk), `${slug} includes them disk ${themDisk}`);
      assert.ok(allText.includes(cetraRestore), `${slug} includes cetra restore ${cetraRestore}`);
      assert.ok(allText.includes(themRestore), `${slug} includes them restore ${themRestore}`);
    }

    const searchVal = search.values[slug];
    if (searchVal?.value !== undefined) {
      const searchRatio = formatRatio(
        searchVal.value / /** @type {number} */ (search.values.cetra.value),
      );
      assert.ok(allText.includes(searchRatio), `${slug} includes search ratio ${searchRatio}`);
    } else if (searchVal) {
      assert.ok(
        allText.includes(formatEntry(searchVal, search.unit)),
        `${slug} includes search timeout`,
      );
    }
  }
});

test("pricing figures in editorials match pricing.mjs", () => {
  const [free, starter, pro] = PLANS;
  const freeUnits = formatUnits(free.includedUnits);
  const starterBase = formatMoney(starter.priceMonthly);
  const starter1M = formatMoney(/** @type {number} */ (monthlyPrice(starter, 1_000_000)));
  const starter105M = formatMoney(/** @type {number} */ (monthlyPrice(starter, 1_050_000)));
  const starter5M = formatMoney(/** @type {number} */ (monthlyPrice(starter, 5_000_000)));
  const pro5M = formatMoney(/** @type {number} */ (monthlyPrice(pro, 5_000_000)));

  for (const slug of COMPETITORS) {
    const costText = allTextFields(editorialFor(slug))
      .filter(([k]) => k.startsWith("cost."))
      .map(([, v]) => v)
      .join("\n");
    assert.ok(costText.includes(freeUnits), `${slug} cost includes ${freeUnits}`);
    assert.ok(costText.includes(starterBase), `${slug} cost includes ${starterBase}`);
  }

  const lfCost = editorialFor("langfuse").cost;
  assert.ok(lfCost.rows.some((r) => r.cetra.includes(starter1M)));
  assert.ok(lfCost.rows.some((r) => r.cetra.includes(starter5M)));
  assert.ok(lfCost.footnote.includes(pro5M));

  const btCost = editorialFor("braintrust").cost;
  assert.ok(btCost.basisNote?.includes("7.4 KiB"));
  assert.ok(btCost.rows.some((r) => r.cetra.includes(starter105M)));

  const lmCost = editorialFor("laminar").cost;
  assert.ok(lmCost.basisNote?.includes("7.4 KiB"));
  assert.ok(lmCost.rows.some((r) => r.cetra.includes(starter1M)));
});

test("editorialFor throws on unknown competitor slug", () => {
  assert.throws(() => editorialFor("nonexistent"), /Unknown competitor slug: nonexistent/);
});

test("validateEditorial reports metaDescription, metaTitle, ogTagline, and textProblems errors", () => {
  const base = structuredClone(editorialFor("langfuse"));

  const longDesc = structuredClone(base);
  longDesc.metaDescription = "a".repeat(161);
  assert.ok(validateEditorial("langfuse", longDesc).some((p) => p.includes("metaDescription")));

  const badTitle = structuredClone(base);
  badTitle.metaTitle = "cetra vs Langfuse · cetra";
  assert.ok(validateEditorial("langfuse", badTitle).some((p) => p.includes("metaTitle")));

  const longOg = structuredClone(base);
  longOg.ogTagline = "b".repeat(121);
  assert.ok(validateEditorial("langfuse", longOg).some((p) => p.includes("ogTagline")));

  const banned = structuredClone(base);
  banned.verdict.wedges[0].cetra = "A seamless single binary";
  assert.ok(validateEditorial("langfuse", banned).some((p) => p.includes("banned word seamless")));

  const caps = structuredClone(base);
  caps.faqs[0].answerText = "Cetra ingests OTLP.";
  assert.ok(
    validateEditorial("langfuse", caps).some((p) => p.includes("write cetra in lower case")),
  );
});
