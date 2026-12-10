import rawPrices from "./prices.gen.json" with { type: "json" };
import type { PricedEvent, UsageEvent } from "./types.js";

export interface CompactPriceTier {
  /** min_input_tokens */
  m: number;
  /** price_input */
  i?: number;
  /** price_output */
  o?: number;
  /** price_cache_read */
  r?: number;
  /** price_cache_write */
  w?: number;
}

export interface CompactPriceRow {
  /** model_name */
  n: string;
  /** match_pattern (anchored case-insensitive regex) */
  p: string;
  /** provider */
  v: string;
  /** valid_from epoch ms (omitted when <= 0 / 1970-01-01) */
  f?: number;
  /** price_input USD per 1M */
  i?: number;
  /** price_output USD per 1M */
  o?: number;
  /** price_cache_read USD per 1M */
  r?: number;
  /** price_cache_write USD per 1M (5m rate for Anthropic) */
  w?: number;
  /** tiers */
  t?: CompactPriceTier[];
}

export const PRICE_PROVIDERS = [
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
] as const;

export interface UnitPrices {
  input: number;
  output: number;
  cacheRead: number;
  cacheWrite: number;
}

interface CompiledPriceRow {
  row: CompactPriceRow;
  re?: RegExp;
  providerRank: number;
}

const PROVIDER_RANK = new Map<string, number>(
  PRICE_PROVIDERS.map((provider, index) => [provider, index]),
);

const PROVIDER_ALIASES: Record<string, string> = {
  google: "gcp.gemini",
  gemini: "gcp.gemini",
  "x-ai": "x_ai",
  xai: "x_ai",
  mistralai: "mistral_ai",
  mistral: "mistral_ai",
  "z-ai": "zai",
  qwen: "qwen_ai_platform",
};

const COMPILED_ROWS: CompiledPriceRow[] = (rawPrices as readonly CompactPriceRow[]).map((row) => ({
  row,
  providerRank: PROVIDER_RANK.get(row.v) ?? Number.MAX_SAFE_INTEGER,
}));

function getRegex(entry: CompiledPriceRow): RegExp {
  if (!entry.re) {
    entry.re = new RegExp(`^(?:${entry.row.p})$`, "i");
  }
  return entry.re;
}

function normalizeProvider(raw?: string): string | undefined {
  const normalized = raw?.trim().toLowerCase();
  if (!normalized) {
    return undefined;
  }
  return PROVIDER_ALIASES[normalized] ?? normalized;
}

function stripDate(model: string): string {
  return model.replace(/-(?:20\d{6}|20\d{2}-\d{2}-\d{2})$/, "");
}

function stripEffort(model: string): string {
  return model.replace(/-(?:tiered-)?(?:minimal|low|medium|high|xhigh)$/i, "");
}

function dotToDash(model: string): string {
  return model.replace(/(?<=\d)\.(?=\d)/g, "-");
}

function variants(model: string): string[] {
  const noDate = stripDate(model);
  const noEffort = stripEffort(model);
  const noDateEffort = stripEffort(noDate);
  const out: string[] = [];
  for (const candidate of [
    model,
    noDate,
    dotToDash(model),
    dotToDash(noDate),
    noEffort,
    noDateEffort,
    dotToDash(noEffort),
    dotToDash(noDateEffort),
  ]) {
    if (candidate.length > 0 && !out.includes(candidate)) {
      out.push(candidate);
    }
  }
  return out;
}

function cmpAscii(a: string, b: string): number {
  return a < b ? -1 : a > b ? 1 : 0;
}

function pickBestRow(matches: CompiledPriceRow[], ts: number): CompactPriceRow | undefined {
  if (matches.length === 0) {
    return undefined;
  }

  let bestRank = Number.MAX_SAFE_INTEGER;
  for (const entry of matches) {
    if (entry.providerRank < bestRank) {
      bestRank = entry.providerRank;
    }
  }

  const providerMatches = matches.filter((entry) => entry.providerRank === bestRank);
  const active = providerMatches.filter((entry) => (entry.row.f ?? 0) <= ts);

  if (active.length > 0) {
    active.sort((a, b) => (b.row.f ?? 0) - (a.row.f ?? 0) || cmpAscii(a.row.n, b.row.n));
    return active[0]?.row;
  }

  providerMatches.sort((a, b) => (a.row.f ?? 0) - (b.row.f ?? 0) || cmpAscii(a.row.n, b.row.n));
  return providerMatches[0]?.row;
}

function matchPass(
  candidateModels: string[],
  strictProvider: string | undefined,
  ts: number,
): CompactPriceRow | undefined {
  for (const candidate of candidateModels) {
    const matches: CompiledPriceRow[] = [];
    for (const entry of COMPILED_ROWS) {
      if (strictProvider !== undefined && entry.row.v !== strictProvider) {
        continue;
      }
      if (getRegex(entry).test(candidate)) {
        matches.push(entry);
      }
    }
    const picked = pickBestRow(matches, ts);
    if (picked) {
      return picked;
    }
  }
  return undefined;
}

function resolveUnitPrices(row: CompactPriceRow, totalInputTokens?: number): UnitPrices {
  let i = row.i;
  let o = row.o;
  let r = row.r;
  let w = row.w;

  if (totalInputTokens !== undefined && row.t) {
    let bestTier: CompactPriceTier | undefined;
    for (const tier of row.t) {
      if (tier.m <= totalInputTokens && (!bestTier || tier.m > bestTier.m)) {
        bestTier = tier;
      }
    }
    if (bestTier) {
      i = bestTier.i ?? i;
      o = bestTier.o ?? o;
      r = bestTier.r ?? r;
      w = bestTier.w ?? w;
    }
  }

  const input = i ?? 0;
  const output = o ?? 0;
  const cacheRead = r ?? input;
  const cacheWrite = w ?? input;
  return { input, output, cacheRead, cacheWrite };
}

/** Look up unit prices (USD per 1M tokens). Defaults timestampMs to Number.POSITIVE_INFINITY (latest row). */
export function lookupUnitPrices(
  model: string,
  provider?: string,
  timestampMs?: number,
  totalInputTokens?: number,
): UnitPrices | undefined {
  const base = model.trim().replace(/\[[^\]]+\]$/, "");
  if (base.length === 0) {
    return undefined;
  }

  const slashIdx = base.indexOf("/");
  const vendor = slashIdx > 0 ? normalizeProvider(base.slice(0, slashIdx)) : undefined;
  const bare = slashIdx >= 0 && slashIdx + 1 < base.length ? base.slice(slashIdx + 1) : undefined;

  const baseAndBare = bare ? [...variants(base), ...variants(bare)] : variants(base);
  const explicitProvider = normalizeProvider(provider);
  const ts =
    timestampMs === undefined || Number.isNaN(timestampMs) ? Number.POSITIVE_INFINITY : timestampMs;

  if (explicitProvider !== undefined) {
    const matched = matchPass(baseAndBare, explicitProvider, ts);
    if (matched) {
      return resolveUnitPrices(matched, totalInputTokens);
    }
  }

  if (
    vendor !== undefined &&
    PROVIDER_RANK.has(vendor) &&
    vendor !== explicitProvider &&
    bare !== undefined
  ) {
    const matched = matchPass(variants(bare), vendor, ts);
    if (matched) {
      return resolveUnitPrices(matched, totalInputTokens);
    }
  }

  const fallback = matchPass(baseAndBare, undefined, ts);
  return fallback ? resolveUnitPrices(fallback, totalInputTokens) : undefined;
}

export function priceUsage(event: UsageEvent): PricedEvent {
  if (
    event.reportedCostUsd !== undefined &&
    Number.isFinite(event.reportedCostUsd) &&
    event.reportedCostUsd > 0
  ) {
    return { ...event, costUsd: event.reportedCostUsd, priced: true };
  }

  const totalInput = event.tokens.input + event.tokens.cacheRead + event.tokens.cacheWrite;
  const u = lookupUnitPrices(event.model, event.provider, event.timestampMs, totalInput);
  if (!u) {
    return { ...event, costUsd: 0, priced: false };
  }

  const inputCost = (event.tokens.input * u.input) / 1e6;
  const outputCost = (event.tokens.output * u.output) / 1e6;
  const cacheReadCost = (event.tokens.cacheRead * u.cacheRead) / 1e6;

  let cacheWriteCost: number;
  if (event.tokens.cacheWrite1h && event.tokens.cacheWrite1h > 0) {
    const w1h = Math.min(event.tokens.cacheWrite, event.tokens.cacheWrite1h);
    const w5m = event.tokens.cacheWrite - w1h;
    const rate1h = u.input > 0 ? u.input * 2 : u.cacheWrite;
    cacheWriteCost = (w1h * rate1h + w5m * u.cacheWrite) / 1e6;
  } else {
    cacheWriteCost = (event.tokens.cacheWrite * u.cacheWrite) / 1e6;
  }

  return {
    ...event,
    costUsd: inputCost + outputCost + cacheReadCost + cacheWriteCost,
    priced: true,
  };
}
