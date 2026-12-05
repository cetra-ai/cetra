import assert from "node:assert/strict";
import { test } from "node:test";
import { checkIndex } from "./check-integrations.mjs";

const row = (slug) => `| [Title](/docs/integrations/${slug}/) | ✓ | — | How |`;
const index = (...rows) => ["## Section", "", "| A | B |", "|---|---|", ...rows].join("\n");

test("a matching row and page has no finding", () => {
  assert.deepEqual(checkIndex(index(row("p")), new Set(["p"])), []);
});

test("a page without a row is a finding", () => {
  const findings = checkIndex(index(), new Set(["p"]));
  assert.deepEqual(findings, ["p.mdx:1: has 0 rows in the index, expected 1"]);
});

test("a row without a page is a finding", () => {
  const findings = checkIndex(index(row("ghost")), new Set());
  assert.deepEqual(findings, ["index.mdx:5: no page for ghost"]);
});

test("a duplicate row for one page is a finding", () => {
  const findings = checkIndex(index(row("p"), row("p")), new Set(["p"]));
  assert.deepEqual(findings, ["index.mdx:6: duplicate row for p"]);
});
