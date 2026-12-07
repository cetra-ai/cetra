import assert from "node:assert/strict";
import { test } from "node:test";
import {
  applyEndpoint,
  cellUrl,
  collectLineTargets,
  hasPlaceholderInCodeFence,
  isAllowedEndpoint,
  isValidCell,
  optionsForEndpoint,
  PLACEHOLDER,
  PRESETS,
  parseCellCookie,
  replacePlaceholderInMarkdown,
  resolveEndpoint,
  SELF_HOSTED_URL,
} from "./endpoint.mjs";

test("isValidCell and cellUrl accept valid labels and reject invalid ones", () => {
  const maxLabel = "a".repeat(63);
  for (const valid of ["eu1", "us1", "a", maxLabel]) {
    assert.equal(isValidCell(valid), true, `expected ${valid} to be valid`);
    assert.equal(cellUrl(valid), `https://${valid}.cetra.sh`);
  }

  for (const invalid of ["", "EU1", "eu-1", "eu.1", "eu1/x", "a".repeat(64), null, undefined, 42]) {
    assert.equal(isValidCell(invalid), false, `expected ${String(invalid)} to be invalid`);
    if (typeof invalid === "string") {
      assert.equal(cellUrl(invalid), null);
    }
  }
});

test("isAllowedEndpoint allows placeholder, localhost, and valid cloud cells only", () => {
  for (const allowed of [
    "",
    SELF_HOSTED_URL,
    "https://eu1.cetra.sh",
    "https://eu2.cetra.sh",
    "https://ap1.cetra.sh",
  ]) {
    assert.equal(isAllowedEndpoint(allowed), true, `expected ${allowed} to be allowed`);
  }

  for (const disallowed of [
    "http://eu1.cetra.sh",
    "https://evil.example",
    "https://eu1.cetra.sh:8443",
    "https://a.b.cetra.sh",
    "https://.cetra.sh",
    "http://localhost:8080/",
    "javascript:alert(1)",
    null,
    undefined,
  ]) {
    assert.equal(isAllowedEndpoint(disallowed), false, `expected ${String(disallowed)} disallowed`);
  }
});

test("parseCellCookie extracts valid cell values and ignores invalid or malformed ones", () => {
  assert.equal(parseCellCookie("cetra_cell=eu1"), "eu1");
  assert.equal(parseCellCookie("a=1; cetra_cell=us1; b=2"), "us1");
  assert.equal(parseCellCookie("cetra_cell=eu%31"), "eu1");
  assert.equal(parseCellCookie("cetra_cell=%E0%A4%A"), null);
  assert.equal(parseCellCookie(""), null);
  assert.equal(parseCellCookie("other=eu1"), null);
  assert.equal(parseCellCookie("cetra_cell="), null);
  assert.equal(parseCellCookie("cetra_cell=EU-1"), null);
  assert.equal(parseCellCookie("cetra_cell=https://evil.com"), null);
  assert.equal(parseCellCookie("cetra_cell=EU-1; cetra_cell=eu2"), "eu2");
  assert.equal(parseCellCookie("cetra_cell=%E0%A4%A; cetra_cell=us1"), "us1");
});

test("resolveEndpoint respects precedence of valid storage > cookie > placeholder", () => {
  assert.equal(resolveEndpoint({ cookieHeader: "", storedValue: null }), "");
  assert.equal(
    resolveEndpoint({ cookieHeader: "cetra_cell=eu1", storedValue: null }),
    "https://eu1.cetra.sh",
  );
  assert.equal(
    resolveEndpoint({ cookieHeader: "cetra_cell=ap1", storedValue: null }),
    "https://ap1.cetra.sh",
  );
  assert.equal(
    resolveEndpoint({ cookieHeader: "cetra_cell=eu1", storedValue: SELF_HOSTED_URL }),
    SELF_HOSTED_URL,
  );
  assert.equal(resolveEndpoint({ cookieHeader: "cetra_cell=eu1", storedValue: "" }), "");
  assert.equal(
    resolveEndpoint({ cookieHeader: "cetra_cell=eu1", storedValue: "https://evil.example" }),
    "https://eu1.cetra.sh",
  );
  assert.equal(resolveEndpoint({ cookieHeader: "", storedValue: "https://evil.example" }), "");
});

test("optionsForEndpoint returns presets or inserts non-preset cloud cells before Self-hosted", () => {
  for (const preset of ["", "https://eu1.cetra.sh", "https://us1.cetra.sh", SELF_HOSTED_URL]) {
    assert.deepEqual(optionsForEndpoint(preset), PRESETS);
  }

  assert.deepEqual(optionsForEndpoint("https://eu2.cetra.sh"), [
    PRESETS[0],
    PRESETS[1],
    PRESETS[2],
    { value: "https://eu2.cetra.sh", label: "Cloud (eu2.cetra.sh)" },
    PRESETS[3],
  ]);

  assert.deepEqual(optionsForEndpoint(SELF_HOSTED_URL, "https://eu2.cetra.sh"), [
    PRESETS[0],
    PRESETS[1],
    PRESETS[2],
    { value: "https://eu2.cetra.sh", label: "Cloud (eu2.cetra.sh)" },
    PRESETS[3],
  ]);

  assert.deepEqual(optionsForEndpoint("https://eu2.cetra.sh", "https://eu2.cetra.sh"), [
    PRESETS[0],
    PRESETS[1],
    PRESETS[2],
    { value: "https://eu2.cetra.sh", label: "Cloud (eu2.cetra.sh)" },
    PRESETS[3],
  ]);
});

test("hasPlaceholderInCodeFence detects fenced code blocks and ignores prose", () => {
  assert.equal(
    hasPlaceholderInCodeFence(
      "Replace `<CETRA_URL>` with your URL.\n\n```bash\nexport OTEL_EXPORTER_OTLP_ENDPOINT=<CETRA_URL>\n```\n",
    ),
    true,
  );
  assert.equal(
    hasPlaceholderInCodeFence("   ~~~yaml\nendpoint: <CETRA_URL>/v1/traces\n   ~~~\n"),
    true,
  );
  assert.equal(
    hasPlaceholderInCodeFence(
      "Replace `<CETRA_URL>` with your cetra URL.\n\nNo code block here.\n",
    ),
    false,
  );
  assert.equal(
    hasPlaceholderInCodeFence("Inline fence ```bash` <CETRA_URL> is not a fenced block.\n"),
    false,
  );
});

test("replacePlaceholderInMarkdown replaces fenced code lines only and preserves CRLF", () => {
  const input = [
    "Replace `<CETRA_URL>` with your cetra URL.",
    "",
    "```bash",
    'export A="<CETRA_URL>" B="<CETRA_URL>/v1/traces"',
    "```",
    "",
    "   ~~~yaml",
    "endpoint: <CETRA_URL>/v1/traces",
    "   ~~~",
    "",
  ].join("\n");

  const expected = [
    "Replace `<CETRA_URL>` with your cetra URL.",
    "",
    "```bash",
    'export A="https://eu1.cetra.sh" B="https://eu1.cetra.sh/v1/traces"',
    "```",
    "",
    "   ~~~yaml",
    "endpoint: https://eu1.cetra.sh/v1/traces",
    "   ~~~",
    "",
  ].join("\n");

  assert.equal(replacePlaceholderInMarkdown(input, "https://eu1.cetra.sh"), expected);
  assert.equal(replacePlaceholderInMarkdown(input, ""), input);
  assert.equal(replacePlaceholderInMarkdown(input, "https://evil.example"), input);

  const crlf = "Prose `<CETRA_URL>`\r\n\r\n```bash\r\ncurl <CETRA_URL>/v1/traces\r\n```\r\n";
  assert.equal(
    replacePlaceholderInMarkdown(crlf, SELF_HOSTED_URL),
    "Prose `<CETRA_URL>`\r\n\r\n```bash\r\ncurl http://localhost:8080/v1/traces\r\n```\r\n",
  );
});

test("collectLineTargets and applyEndpoint handle single, split, multiple, and copy targets", () => {
  // Single text node
  const singleNodes = [{ nodeValue: 'export OTEL_EXPORTER_OTLP_ENDPOINT="<CETRA_URL>"' }];
  const singleTargets = { textTargets: collectLineTargets(singleNodes), copyTargets: [] };
  assert.equal(singleTargets.textTargets.length, 1);
  applyEndpoint(singleTargets, "https://eu1.cetra.sh");
  assert.equal(
    singleNodes[0].nodeValue,
    'export OTEL_EXPORTER_OTLP_ENDPOINT="https://eu1.cetra.sh"',
  );
  applyEndpoint(singleTargets, "https://us1.cetra.sh");
  assert.equal(
    singleNodes[0].nodeValue,
    'export OTEL_EXPORTER_OTLP_ENDPOINT="https://us1.cetra.sh"',
  );
  applyEndpoint(singleTargets, SELF_HOSTED_URL);
  assert.equal(
    singleNodes[0].nodeValue,
    'export OTEL_EXPORTER_OTLP_ENDPOINT="http://localhost:8080"',
  );
  applyEndpoint(singleTargets, "");
  assert.equal(singleNodes[0].nodeValue, 'export OTEL_EXPORTER_OTLP_ENDPOINT="<CETRA_URL>"');

  // Shiki-split 3-node token
  const split3 = [
    { nodeValue: "export FOO=" },
    { nodeValue: "<" },
    { nodeValue: "CETRA_URL" },
    { nodeValue: ">" },
  ];
  const split3Targets = { textTargets: collectLineTargets(split3), copyTargets: [] };
  assert.deepEqual(
    split3.map((n) => n.nodeValue),
    ["export FOO=", "", PLACEHOLDER, ""],
  );
  assert.equal(split3Targets.textTargets.length, 1);
  assert.equal(split3Targets.textTargets[0].node, split3[2]);
  applyEndpoint(split3Targets, "https://eu1.cetra.sh");
  assert.equal(split3.map((n) => n.nodeValue).join(""), "export FOO=https://eu1.cetra.sh");
  applyEndpoint(split3Targets, "");
  assert.equal(split3.map((n) => n.nodeValue).join(""), "export FOO=<CETRA_URL>");

  // Interleaved empty text node
  const withEmpty = [
    { nodeValue: "<" },
    { nodeValue: "" },
    { nodeValue: "CETRA_URL" },
    { nodeValue: ">" },
  ];
  const emptyTargets = { textTargets: collectLineTargets(withEmpty), copyTargets: [] };
  assert.deepEqual(
    withEmpty.map((n) => n.nodeValue),
    ["", "", PLACEHOLDER, ""],
  );
  applyEndpoint(emptyTargets, "https://eu1.cetra.sh");
  assert.equal(withEmpty.map((n) => n.nodeValue).join(""), "https://eu1.cetra.sh");
  applyEndpoint(emptyTargets, "");
  assert.equal(withEmpty.map((n) => n.nodeValue).join(""), "<CETRA_URL>");

  // Shiki-split 2-node token with suffix
  const split2 = [{ nodeValue: "<CETRA_" }, { nodeValue: "URL>/v1/traces" }];
  const split2Targets = { textTargets: collectLineTargets(split2), copyTargets: [] };
  assert.deepEqual(
    split2.map((n) => n.nodeValue),
    [PLACEHOLDER, "/v1/traces"],
  );
  applyEndpoint(split2Targets, "https://eu1.cetra.sh");
  assert.equal(split2.map((n) => n.nodeValue).join(""), "https://eu1.cetra.sh/v1/traces");
  applyEndpoint(split2Targets, "");
  assert.equal(split2.map((n) => n.nodeValue).join(""), "<CETRA_URL>/v1/traces");

  // Two placeholders on the same line (including split across nodes)
  const twoSplit = [
    { nodeValue: "<" },
    { nodeValue: "CETRA_URL" },
    { nodeValue: "> <CETRA_" },
    { nodeValue: "URL>" },
  ];
  const twoTargets = { textTargets: collectLineTargets(twoSplit), copyTargets: [] };
  assert.equal(twoSplit.map((n) => n.nodeValue).join(""), "<CETRA_URL> <CETRA_URL>");
  applyEndpoint(twoTargets, "https://us1.cetra.sh");
  assert.equal(
    twoSplit.map((n) => n.nodeValue).join(""),
    "https://us1.cetra.sh https://us1.cetra.sh",
  );
  applyEndpoint(twoTargets, "");
  assert.equal(twoSplit.map((n) => n.nodeValue).join(""), "<CETRA_URL> <CETRA_URL>");

  // Expressive Code copy button dataset.code with \u007f newline delimiters
  const rawCode = "export A=<CETRA_URL>\u007fcurl <CETRA_URL>/v1/traces";
  /** @type {Record<string, string | undefined>} */
  const dataset = { code: rawCode };
  const copyTargets = {
    textTargets: [],
    copyTargets: [{ dataset, template: rawCode }],
  };
  applyEndpoint(copyTargets, "https://eu1.cetra.sh");
  assert.equal(
    dataset.code,
    "export A=https://eu1.cetra.sh\u007fcurl https://eu1.cetra.sh/v1/traces",
  );
  applyEndpoint(copyTargets, "");
  assert.equal(dataset.code, rawCode);
});
