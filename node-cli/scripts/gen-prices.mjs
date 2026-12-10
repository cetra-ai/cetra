import { mkdirSync, readFileSync, writeFileSync } from "node:fs";
import process from "node:process";

const PRICE_PROVIDERS = new Set([
  "anthropic",
  "openai",
  "gcp.gemini",
  "deepseek",
  "x_ai",
  "mistral_ai",
  "moonshot",
  "qwen_ai_platform",
  "dashscope",
  "zai",
  "minimax",
  "cohere",
  "opencode_go",
  "github_copilot",
]);

const builtinUrl = new URL("../../crates/otel/prices/builtin.json", import.meta.url);
const outUrl = new URL("../src/spend/prices.gen.json", import.meta.url);

function cmpAscii(a, b) {
  return a < b ? -1 : a > b ? 1 : 0;
}

function toCompactTier(tier) {
  const out = { m: tier.min_input_tokens };
  if (tier.price_input !== null && tier.price_input !== undefined) {
    out.i = tier.price_input;
  }
  if (tier.price_output !== null && tier.price_output !== undefined) {
    out.o = tier.price_output;
  }
  if (tier.price_cache_read !== null && tier.price_cache_read !== undefined) {
    out.r = tier.price_cache_read;
  }
  if (tier.price_cache_write !== null && tier.price_cache_write !== undefined) {
    out.w = tier.price_cache_write;
  }
  return out;
}

function toCompactRow(row) {
  const out = {
    n: row.model_name,
    p: row.match_pattern,
    v: row.provider,
  };
  const validFromMs = Date.parse(row.valid_from);
  if (Number.isFinite(validFromMs) && validFromMs > 0) {
    out.f = validFromMs;
  }
  if (row.price_input !== null && row.price_input !== undefined) {
    out.i = row.price_input;
  }
  if (row.price_output !== null && row.price_output !== undefined) {
    out.o = row.price_output;
  }
  if (row.price_cache_read !== null && row.price_cache_read !== undefined) {
    out.r = row.price_cache_read;
  }
  if (row.price_cache_write !== null && row.price_cache_write !== undefined) {
    out.w = row.price_cache_write;
  }
  if (Array.isArray(row.tiers) && row.tiers.length > 0) {
    out.t = row.tiers.map(toCompactTier);
  }
  return out;
}

const builtinRows = JSON.parse(readFileSync(builtinUrl, "utf8"));
const compactRows = builtinRows
  .filter((row) => PRICE_PROVIDERS.has(row.provider))
  .map(toCompactRow)
  .sort((a, b) => cmpAscii(a.v, b.v) || cmpAscii(a.n, b.n) || (a.f ?? 0) - (b.f ?? 0));

const generated = `[\n${compactRows.map((row) => `  ${JSON.stringify(row)}`).join(",\n")}\n]\n`;

if (process.argv.includes("--check")) {
  let existing = null;
  try {
    existing = readFileSync(outUrl, "utf8");
  } catch (error) {
    if (error?.code !== "ENOENT") {
      throw error;
    }
  }
  if (existing !== generated) {
    process.stderr.write(
      "prices.gen.json is out of date; run: pnpm --dir node-cli run gen:prices\n",
    );
    process.exit(1);
  }
} else {
  mkdirSync(new URL(".", outUrl), { recursive: true });
  writeFileSync(outUrl, generated, "utf8");
}
