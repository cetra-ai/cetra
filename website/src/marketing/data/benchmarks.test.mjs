import assert from "node:assert/strict";
import { test } from "node:test";
import {
  barPercent,
  behind,
  competitorNames,
  findResult,
  formatCompactCount,
  formatEntry,
  formatRange,
  formatRateLabel,
  formatRatio,
  formatSweepDuration,
  formatValue,
  lead,
  leadWords,
  loadBenchmarks,
  validate,
} from "./benchmarks.mjs";

const data = () => structuredClone(loadBenchmarks());
const today = () => new Date("2026-12-02T00:00:00Z");
const find = (d, id) => d.results.find((r) => r.id === id);

test("the file is valid", () => {
  assert.deepEqual(validate(loadBenchmarks(), new Date()), []);
});

test("every product id in the file is used in some result, and cetra has a value in every result", () => {
  const d = loadBenchmarks();
  const used = new Set();
  for (const r of d.results) {
    assert.ok("cetra" in r.values, r.id);
    for (const key of Object.keys(r.values)) used.add(key);
  }
  for (const p of d.products) assert.ok(used.has(p.id), p.id);
});

test("formatValue formats each unit", () => {
  const cases = [
    [60.5, "ms", "60.5 ms"],
    [41672, "ms", "41.7 s"],
    [446.88, "ms", "447 ms"],
    [2596, "ms", "2.6 s"],
    [43000, "spans/s", "43,000 spans/s"],
    [41133.5, "spans/s", "41,134 spans/s"],
    [850, "spans/s", "850 spans/s"],
    [158.76, "req/s", "159 req/s"],
    [10.89, "req/s", "10.9 req/s"],
    [995.9, "MiB", "996 MiB"],
    [10970.5, "MiB", "10.7 GiB"],
    [100.3, "MiB", "100 MiB"],
    [2.89, "s", "2.9 s"],
    [0.9, "s", "0.9 s"],
    [55, "ms", "55.0 ms"],
    [1, "services", "1 service"],
    [7, "services", "7 services"],
  ];
  for (const [value, unit, text] of cases) {
    assert.equal(formatValue(value, unit), text, `${value} ${unit}`);
  }
});

test("formatRatio", () => {
  assert.equal(formatRatio(28.666), "28.7×");
  assert.equal(formatRatio(11.016), "11×");
  assert.equal(formatRatio(8.234), "8.2×");
  assert.equal(formatRatio(232.8), "233×");
  assert.equal(formatRatio(1), "1×");
});

test("barPercent", () => {
  assert.equal(barPercent(0, 10), 0);
  assert.equal(barPercent(10, 0), 0);
  assert.equal(barPercent(60.5, 41672), 1);
  assert.equal(barPercent(10, 40), 25);
  assert.equal(barPercent(40, 40), 100);
});

test("leadWords", () => {
  assert.equal(leadWords("ms"), "faster than");
  assert.equal(leadWords("s"), "faster than");
  assert.equal(leadWords("MiB"), "less than");
  assert.equal(leadWords("services"), "fewer than");
  assert.equal(leadWords("spans/s"), "more than");
  assert.equal(leadWords("req/s"), "more than");
});

test("competitorNames lists the competitors, or the one there is", () => {
  const d = data();
  assert.equal(competitorNames(d), "Langfuse, Laminar and Phoenix");
  d.products = d.products.slice(0, 2);
  assert.equal(competitorNames(d), "Langfuse");
});

test("lead picks the best comparable competitor", () => {
  const d = loadBenchmarks();
  const cases = [
    ["ingest-rate", "langfuse", "40.3×"],
    ["search-phrase", "laminar", "26.2×"],
    ["concurrent-throughput", "laminar", "16×"],
    ["restore", "phoenix", "66.4×"],
    ["disk", "phoenix", "10.2×"],
    ["idle-memory", "phoenix", "6.1×"],
  ];
  for (const [id, who, ratio] of cases) {
    const best = lead(findResult(d, id));
    assert.equal(best.id, who, id);
    assert.equal(formatRatio(best.ratio), ratio, id);
  }
});

test("lead ignores values with another hit count, and returns null when none is left", () => {
  const d = data();
  assert.equal(lead(findResult(d, "search-chinese")), null);
  assert.equal(lead(findResult(d, "search-long")).id, "laminar");
  const lf = findResult(d, "search-long").values.langfuse;
  lf.value = 1;
  delete lf.min;
  delete lf.max;
  assert.deepEqual(validate(d, today()), []);
});

test("lead ignores values with a note", () => {
  assert.equal(lead(findResult(loadBenchmarks(), "load-visibility")).id, "langfuse");
});

test("findResult throws on an unknown id", () => {
  assert.throws(() => findResult(loadBenchmarks(), "no-such-result"), /no result no-such-result/);
});

test("a result where a comparable competitor is better is rejected", () => {
  const d = data();
  const lf = find(d, "trace-list").values.langfuse;
  lf.value = 1;
  delete lf.min;
  delete lf.max;
  delete lf.p95;
  assert.ok(validate(d, today()).includes("trace-list: cetra does not lead (langfuse is better)"));
});

test("a tie is accepted", () => {
  const d = data();
  const row = find(d, "trace-list");
  row.values.langfuse.value = row.values.cetra.value;
  delete row.values.langfuse.min;
  delete row.values.langfuse.max;
  delete row.values.langfuse.p95;
  assert.deepEqual(validate(d, today()), []);
});

test("a better competitor value with a note is accepted", () => {
  const d = data();
  const ph = find(d, "trace-list").values.phoenix;
  ph.value = 1;
  ph.note = "on 100k spans";
  delete ph.min;
  delete ph.max;
  delete ph.p95;
  assert.deepEqual(validate(d, today()), []);
});

test("a headline result with no comparable value is rejected", () => {
  const d = data();
  d.headline[2] = "search-chinese";
  assert.ok(
    validate(d, today()).includes("headline search-chinese: no comparable value cetra beats"),
  );
});

test("home must be headline results", () => {
  const d = data();
  d.home[0] = "trace-list";
  assert.ok(validate(d, today()).includes("home must list 3 different headline results"));
});

test("headline must have six different results", () => {
  const d = data();
  d.headline[1] = d.headline[0];
  assert.ok(validate(d, today()).includes("headline must list 6 different results"));
});

test("unknown product, missing cetra value, bad unit, bad better", () => {
  const cases = [
    [
      (d) => (find(d, "trace-list").values.helicone = { value: 10 }),
      "trace-list: unknown product helicone",
    ],
    [(d) => delete find(d, "trace-list").values.cetra, "trace-list: no value for cetra"],
    [
      (d) => (find(d, "trace-list").unit = "ns"),
      "trace-list: unit must be one of spans/s, req/s, ms, s, MiB, services",
    ],
    [(d) => (find(d, "trace-list").better = "up"), "trace-list: better must be higher or lower"],
  ];
  for (const [change, message] of cases) {
    const d = data();
    change(d);
    let problems;
    assert.doesNotThrow(() => {
      problems = validate(d, today());
    });
    assert.ok(problems.includes(message), message);
  }
});

test("deleting the cetra value of a headline result does not throw", () => {
  const d = data();
  delete find(d, "ingest-rate").values.cetra;
  let problems;
  assert.doesNotThrow(() => {
    problems = validate(d, today());
  });
  assert.ok(problems.includes("ingest-rate: no value for cetra"));
});

test("null shapes do not throw", () => {
  const d1 = data();
  find(d1, "trace-list").values = null;
  assert.doesNotThrow(() => validate(d1, today()));
  assert.ok(validate(d1, today()).includes("trace-list: values must be an object"));

  const d2 = data();
  find(d2, "trace-list").values.langfuse = null;
  assert.doesNotThrow(() => validate(d2, today()));
  assert.ok(validate(d2, today()).includes("trace-list.langfuse: value must be a number above 0"));

  const d3 = data();
  d3.products[1] = null;
  assert.doesNotThrow(() => validate(d3, today()));
  assert.ok(validate(d3, today()).includes("product 1: bad id"));
});

test("a zero value is rejected", () => {
  const d = data();
  find(d, "trace-list").values.langfuse.value = 0;
  assert.ok(validate(d, today()).includes("trace-list.langfuse: value must be a number above 0"));
});

test("groups need results, products need a competitor", () => {
  const d1 = data();
  d1.results = d1.results.filter((r) => r.group !== "load");
  assert.ok(validate(d1, today()).includes("group load has no result"));

  const d2 = data();
  d2.products = d2.products.slice(0, 1);
  assert.ok(validate(d2, today()).includes("products must list cetra and at least one competitor"));
});

test("a note too long is rejected", () => {
  const d = data();
  find(d, "trace-list").values.phoenix.note = "x".repeat(61);
  assert.ok(validate(d, today()).includes("trace-list.phoenix: note must be 1 to 60 characters"));
});

test("hits missing when cetra counts hits", () => {
  const d = data();
  delete find(d, "search-rare").values.laminar.hits;
  assert.ok(validate(d, today()).includes("search-rare.laminar: hits missing"));
});

test("a banned word in a label is reported", () => {
  const d = data();
  find(d, "trace-list").label = "A powerful search";
  assert.ok(validate(d, today()).includes("trace-list.label: banned word powerful"));
});

test("the date", () => {
  const d1 = data();
  d1.date = "2026-13-01";
  assert.ok(validate(d1, today()).includes("date must be YYYY-MM-DD"));

  const d2 = data();
  d2.date = "2026-12-05";
  assert.ok(validate(d2, today()).includes("date is in the future"));

  const d3 = data();
  d3.date = "2026-12-03";
  assert.deepEqual(validate(d3, today()), []);
});

test("the first product must be cetra", () => {
  const d = data();
  [d.products[0], d.products[1]] = [d.products[1], d.products[0]];
  assert.ok(validate(d, today()).includes("the first product must be cetra"));
});

test("reproduce must be a cetra GitHub link", () => {
  const d = data();
  d.reproduce = "https://example.com/x";
  assert.ok(
    validate(d, today()).includes(
      "reproduce must be a link into https://github.com/cetra-ai/cetra/",
    ),
  );
});

test("not an object", () => {
  assert.deepEqual(validate(null, today()), ["file is not a JSON object"]);
  assert.doesNotThrow(() => validate({}, today()));
  assert.doesNotThrow(() => validate({ products: 3, groups: "x", results: {} }, today()));
});

test("a headline id that names no result is rejected", () => {
  const b = data();
  b.headline[0] = "nope";
  b.home = ["search-phrase", "disk", "idle-memory"];
  assert.ok(validate(b, today()).includes("headline nope: no such result"));
});

test("formatValue rounds before picking the unit and decimals", () => {
  assert.equal(formatValue(99.96, "ms"), "100 ms");
  assert.equal(formatValue(999.6, "ms"), "1.0 s");
  assert.equal(formatValue(1023.8, "MiB"), "1.0 GiB");
});

test("a headline lead that rounds to 1× is rejected", () => {
  const b = data();
  const r = b.results.find((x) => x.id === "idle-memory");
  for (const id of ["phoenix", "laminar", "langfuse"]) {
    r.values[id].value = 89; // 1.03× cetra's 86.7
    delete r.values[id].min;
    delete r.values[id].max;
  }
  assert.ok(validate(b, today()).includes("headline idle-memory: no comparable value cetra beats"));
});

test("formatEntry formats numeric values and timeouts", () => {
  assert.equal(formatEntry({ value: 40281.3 }, "spans/s"), "40,281 spans/s");
  assert.equal(formatEntry({ timeoutSecs: 120 }, "ms"), "Timed out (> 120 s)");
  assert.throws(() => formatEntry({}, "ms"), /neither value nor timeoutSecs/);
});

test("formatRange formats same-unit, mixed-unit, and omits equal rounded bounds", () => {
  assert.equal(formatRange(16.0, 17.4, "ms"), "16.0–17.4 ms");
  assert.equal(formatRange(39496.5, 40752.8, "spans/s"), "39,497–40,753 spans/s");
  assert.equal(formatRange(949.9, 1919.7, "ms"), "950 ms–1.9 s");
  assert.equal(formatRange(869.0, 1047.0, "MiB"), "869 MiB–1.0 GiB");
  assert.equal(formatRange(1000.0, 1000.1, "spans/s"), null);
});

test("timeoutSecs validation rules", () => {
  const d1 = data();
  find(d1, "search-rare").values.cetra = { timeoutSecs: 120 };
  assert.ok(validate(d1, today()).includes("search-rare.cetra: cetra cannot time out"));

  const d2 = data();
  find(d2, "search-rare").values.phoenix = { timeoutSecs: 120, value: 100 };
  assert.ok(
    validate(d2, today()).includes(
      "search-rare.phoenix: timeoutSecs cannot be combined with value, min, max, or p95",
    ),
  );

  const d3 = data();
  find(d3, "search-rare").values.phoenix = { timeoutSecs: 0 };
  assert.ok(
    validate(d3, today()).includes("search-rare.phoenix: timeoutSecs must be a number above 0"),
  );

  // timeoutSecs entries on search rows do not require hits
  const d4 = data();
  assert.equal(find(d4, "search-rare").values.phoenix.hits, undefined);
  assert.deepEqual(validate(d4, today()), []);
});

test("min, max, and p95 bounds validation", () => {
  const d1 = data();
  find(d1, "trace-list").values.cetra.min = 10;
  assert.ok(
    validate(d1, today()).includes("trace-list.cetra: min and max must bound value above 0"),
  );

  const d2 = data();
  find(d2, "trace-list").values.cetra.max = 5;
  assert.ok(
    validate(d2, today()).includes("trace-list.cetra: min and max must bound value above 0"),
  );

  const d3 = data();
  delete find(d3, "trace-list").values.cetra.max;
  assert.ok(
    validate(d3, today()).includes("trace-list.cetra: min and max must bound value above 0"),
  );

  const d4 = data();
  find(d4, "trace-list").values.cetra.p95 = 5;
  assert.ok(validate(d4, today()).includes("trace-list.cetra: p95 must be at least value"));
});

test("context does not disqualify comparison and is validated as text", () => {
  const d = data();
  assert.equal(lead(find(d, "visibility-lag")).id, "phoenix");
  find(d, "visibility-lag").values.cetra.context = "blazing fast";
  assert.ok(validate(d, today()).includes("visibility-lag.cetra.context: banned word blazing"));

  const d2 = data();
  find(d2, "visibility-lag").values.cetra.context = "x".repeat(61);
  assert.ok(
    validate(d2, today()).includes("visibility-lag.cetra: context must be 1 to 60 characters"),
  );
});

test("runs and whereOthersLead validation", () => {
  const d1 = data();
  d1.runs = 0;
  assert.ok(validate(d1, today()).includes("runs must be a positive integer"));

  const d2 = data();
  d2.whereOthersLead = [];
  assert.ok(validate(d2, today()).includes("whereOthersLead must have 1 to 5 items"));

  const d3 = data();
  d3.whereOthersLead.push(
    { title: "A", detail: "B" },
    { title: "C", detail: "D" },
    { title: "E", detail: "F" },
  );
  assert.ok(validate(d3, today()).includes("whereOthersLead must have 1 to 5 items"));

  const d4 = data();
  d4.whereOthersLead[0].title = "x".repeat(81);
  assert.ok(validate(d4, today()).includes("whereOthersLead[0].title: must be 1 to 80 characters"));

  const d5 = data();
  d5.whereOthersLead[0].detail = "Cetra uses less disk";
  assert.ok(validate(d5, today()).includes("whereOthersLead[0].detail: write cetra in lower case"));
});

test("behind says how far a competitor trails cetra, in the unit's words", () => {
  const result = (unit, better, cetra, other) => ({
    id: "x",
    group: "g",
    label: "l",
    method: "m",
    unit,
    better,
    values: { cetra, rival: other },
  });
  assert.equal(
    behind(result("ms", "lower", { value: 16.7 }, { value: 1100 }), "rival"),
    "65.9× slower",
  );
  assert.equal(
    behind(result("s", "lower", { value: 0.5 }, { value: 47.3 }), "rival"),
    "94.6× slower",
  );
  assert.equal(
    behind(result("MiB", "lower", { value: 86.7 }, { value: 2970 }), "rival"),
    "34.3× more",
  );
  assert.equal(
    behind(result("spans/s", "higher", { value: 40281 }, { value: 150 }), "rival"),
    "269× less",
  );
});

test("behind is null when the values cannot be compared or cetra does not lead", () => {
  const result = (cetra, other) => ({
    id: "x",
    group: "g",
    label: "l",
    method: "m",
    unit: "ms",
    better: "lower",
    values: { cetra, rival: other },
  });
  assert.equal(behind(result({ value: 10 }, { timeoutSecs: 120 }), "rival"), null);
  assert.equal(behind(result({ value: 10 }, { value: 50, note: "n" }), "rival"), null);
  assert.equal(behind(result({ value: 10, hits: 3 }, { value: 50, hits: 2 }), "rival"), null);
  assert.equal(behind(result({ value: 10 }, { value: 10.4 }), "rival"), null);
  assert.equal(behind(result({ value: 10 }, { value: 5 }), "rival"), null);
  assert.equal(behind(result({ value: 10 }, { value: 50 }), "missing"), null);
  assert.equal(behind(result({ value: 10 }, { value: 50 }), "cetra"), null);
});

test("visibility sweep formatters and validation", () => {
  assert.equal(formatSweepDuration(13.6), "13.6 ms");
  assert.equal(formatSweepDuration(713.3), "713 ms");
  assert.equal(formatSweepDuration(41869.2), "41.9 s");
  assert.equal(formatSweepDuration(114383.9), "1m 54s");
  assert.equal(formatSweepDuration(303317.9), "5m 03s");
  assert.equal(formatSweepDuration(777860.3), "12m 58s");
  assert.equal(formatRateLabel(100), "100/s");
  assert.equal(formatRateLabel(1500), "1,500/s");
  assert.equal(formatRateLabel(20000), "20k/s");
  assert.equal(formatRateLabel(40000), "40k/s");
  assert.equal(formatCompactCount(22549), "22.5k");
  assert.equal(formatCompactCount(145838), "146k");

  const d1 = data();
  d1.visibilitySweep.defaultRate = 999;
  assert.ok(
    validate(d1, today()).includes(
      "visibilitySweep.defaultRate must be one of visibilitySweep.rates",
    ),
  );

  const d2 = data();
  d2.visibilitySweep.series.cetra[0] = { rate: 100, achieved: 100, rejected: true, errors: 1 };
  assert.ok(
    validate(d2, today()).includes("visibilitySweep.series.cetra[0]: cetra cannot be rejected"),
  );

  const d3 = data();
  d3.visibilitySweep.series.phoenix[4].ms = 100;
  assert.ok(
    validate(d3, today()).includes(
      "visibilitySweep.series.phoenix[4]: rejected cannot also set ms",
    ),
  );
});
