import assert from "node:assert/strict";
import { test } from "node:test";
import { loadBenchmarks } from "./benchmarks.mjs";
import { textProblems } from "./compare.mjs";
import { homeFaqItems, PRICING_FAQ } from "./faq.mjs";

const CODING_AGENTS = [
  "Claude Code",
  "Codex",
  "Gemini CLI",
  "GitHub Copilot",
  "Qwen Code",
  "Pi",
  "OpenClaw",
  "OpenCode",
  "Goose",
  "Oh My Pi",
];

test("homeFaqItems returns 7 valid items with live benchmark figures", () => {
  const b = loadBenchmarks();
  const items = homeFaqItems(b);
  assert.equal(items.length, 7);

  for (const [i, item] of items.entries()) {
    assert.ok(item.question.trim().length > 0, `home[${i}] question`);
    assert.ok(item.answerText.trim().length > 0, `home[${i}] answerText`);
    assert.deepEqual(textProblems(`home[${i}].question`, item.question), []);
    assert.deepEqual(textProblems(`home[${i}].answerText`, item.answerText), []);
    if (item.link) {
      assert.ok(item.link.label.trim().length > 0, `home[${i}] link.label`);
      assert.ok(item.link.href.startsWith("/"), `home[${i}] link.href`);
    }
  }

  assert.ok(items[0].answerText.includes("40,281 spans/s"));
  assert.ok(items[0].answerText.includes("16.7 ms"));
});

test("coding-agent FAQ lists all 10 supported agents", () => {
  const items = homeFaqItems(loadBenchmarks());
  const agentItem = items.find((item) => item.question === "Can it trace my coding agents?");
  assert.ok(agentItem);
  for (const agent of CODING_AGENTS) {
    assert.ok(agentItem.answerText.includes(agent), `missing coding agent ${agent}`);
  }
  assert.ok(agentItem.answerText.includes("cetra agents setup"));
  assert.deepEqual(agentItem.link, {
    label: "Set up Claude Code",
    href: "/docs/integrations/claude-code/",
  });
});

test("PRICING_FAQ returns 6 valid items", () => {
  assert.equal(PRICING_FAQ.length, 6);

  for (const [i, item] of PRICING_FAQ.entries()) {
    assert.ok(item.question.trim().length > 0, `pricing[${i}] question`);
    assert.ok(item.answerText.trim().length > 0, `pricing[${i}] answerText`);
    assert.deepEqual(textProblems(`pricing[${i}].question`, item.question), []);
    assert.deepEqual(textProblems(`pricing[${i}].answerText`, item.answerText), []);
    if (item.link) {
      assert.ok(item.link.label.trim().length > 0, `pricing[${i}] link.label`);
      assert.ok(item.link.href.startsWith("/"), `pricing[${i}] link.href`);
    }
  }
});
