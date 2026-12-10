import { execFileSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import { describe, expect, it } from "vitest";
import { lookupUnitPrices, priceUsage } from "./prices.js";
import type { UsageEvent } from "./types.js";

function makeEvent(overrides: Partial<UsageEvent> = {}): UsageEvent {
  return {
    agent: "claude-code",
    sessionId: "sess-1",
    timestampMs: Date.parse("2026-05-01T12:00:00Z"),
    model: "claude-haiku-4-5",
    isSubagent: false,
    tokens: {
      input: 0,
      output: 0,
      cacheRead: 0,
      cacheWrite: 0,
    },
    ...overrides,
  };
}

describe("prices", () => {
  it("keeps prices.gen.json in sync with crates/otel/prices/builtin.json", () => {
    const scriptPath = fileURLToPath(new URL("../../scripts/gen-prices.mjs", import.meta.url));
    expect(() => execFileSync(process.execPath, [scriptPath, "--check"])).not.toThrow();
  });

  it("prices claude-haiku-4-5 with both 5m and 1h ephemeral cache writes", () => {
    const priced = priceUsage(
      makeEvent({
        model: "claude-haiku-4-5",
        provider: "anthropic",
        tokens: {
          input: 100_000,
          output: 50_000,
          cacheRead: 200_000,
          cacheWrite: 300_000,
          cacheWrite1h: 100_000,
        },
      }),
    );

    expect(priced.priced).toBe(true);
    // 100k * 1/1M (0.1) + 50k * 5/1M (0.25) + 200k * 0.1/1M (0.02)
    // + 100k * 2/1M (0.2) + 200k * 1.25/1M (0.25) = 0.82
    expect(priced.costUsd).toBeCloseTo(0.82, 10);
  });

  it("strips [1m] context suffix", () => {
    const base = lookupUnitPrices("claude-haiku-4-5", "anthropic");
    const withSuffix = lookupUnitPrices("claude-haiku-4-5[1m]", "anthropic");
    expect(withSuffix).toBeDefined();
    expect(withSuffix).toEqual(base);
  });

  it("strips vendor prefix and prefers publisher deepseek over dashscope", () => {
    const expected = { input: 0.3, output: 1.2, cacheRead: 0.006, cacheWrite: 0 };
    expect(lookupUnitPrices("deepseek/deepseek-v4-flash", "openrouter")).toEqual(expected);
    expect(lookupUnitPrices("deepseek/deepseek-v4-flash")).toEqual(expected);
    expect(lookupUnitPrices("deepseek-v4-flash", "openrouter")).toEqual(expected);
    expect(lookupUnitPrices("deepseek-v4-flash")).toEqual(expected);
  });

  it("cascades vendor-strip, date-strip, and dot-to-dash", () => {
    const expected = lookupUnitPrices("claude-haiku-4-5", "anthropic");
    expect(expected).toBeDefined();
    expect(lookupUnitPrices("anthropic/claude-haiku-4.5-20260501", "openrouter")).toEqual(expected);
    expect(lookupUnitPrices("anthropic/claude-haiku-4.5-20260501")).toEqual(expected);
  });

  it("normalizes provider hints with whitespace and mixed case", () => {
    const expected = lookupUnitPrices("gemini-2.5-pro", "gcp.gemini");
    expect(expected).toBeDefined();
    expect(lookupUnitPrices("gemini-2.5-pro", " Google ")).toEqual(expected);
    expect(lookupUnitPrices("gemini-2.5-pro", "GEMINI")).toEqual(expected);
  });

  it("applies long-context tier when totalInputTokens meets or exceeds min_input_tokens", () => {
    const base = lookupUnitPrices("claude-haiku-5-5", "anthropic", undefined, 50_000);
    expect(base).toEqual({
      input: 0.1,
      output: 0.5,
      cacheRead: 0.01,
      cacheWrite: 0.125,
    });

    const tiered = lookupUnitPrices("claude-haiku-5-5", "anthropic", undefined, 100_000);
    expect(tiered).toEqual({
      input: 0.5,
      output: 2.5,
      cacheRead: 0.05,
      cacheWrite: 0.625,
    });
  });

  it("handles rows with null price_output cleanly with 0 output cost", () => {
    const priced = priceUsage(
      makeEvent({
        model: "mistral-embed",
        provider: "mistral_ai",
        tokens: {
          input: 1_000_000,
          output: 500_000,
          cacheRead: 0,
          cacheWrite: 0,
        },
      }),
    );

    expect(priced.priced).toBe(true);
    expect(priced.costUsd).toBeCloseTo(0.1, 10);
  });

  it("honors positive reportedCostUsd over price table and ignores 0", () => {
    const reported = priceUsage(
      makeEvent({
        model: "claude-haiku-4-5",
        provider: "anthropic",
        reportedCostUsd: 1.234,
        tokens: {
          input: 1_000_000,
          output: 0,
          cacheRead: 0,
          cacheWrite: 0,
        },
      }),
    );
    expect(reported.priced).toBe(true);
    expect(reported.costUsd).toBe(1.234);

    const zeroReported = priceUsage(
      makeEvent({
        model: "claude-haiku-4-5",
        provider: "anthropic",
        reportedCostUsd: 0,
        tokens: {
          input: 1_000_000,
          output: 0,
          cacheRead: 0,
          cacheWrite: 0,
        },
      }),
    );
    expect(zeroReported.priced).toBe(true);
    expect(zeroReported.costUsd).toBeCloseTo(1, 10);
  });

  it("returns costUsd 0 and priced false for unknown model", () => {
    const unknown = priceUsage(
      makeEvent({
        model: "does-not-exist-model-xyz",
        tokens: {
          input: 10_000,
          output: 5_000,
          cacheRead: 0,
          cacheWrite: 0,
        },
      }),
    );
    expect(unknown.priced).toBe(false);
    expect(unknown.costUsd).toBe(0);
  });

  it("strips Antigravity / reasoning effort suffixes (-high, -tiered-high, -medium) as fallback", () => {
    const neon = lookupUnitPrices("gemini-4-neon-high", "gcp.gemini");
    expect(neon).toBeDefined();
    expect(neon?.input).toBeCloseTo(3, 10);
    expect(neon?.output).toBeCloseTo(15, 10);
    expect(neon?.cacheRead).toBeCloseTo(0.15, 10);

    const hydrogen = lookupUnitPrices("gemini-4-hydrogen-tiered-high", "gcp.gemini");
    expect(hydrogen).toBeDefined();
    expect(hydrogen?.input).toBeCloseTo(1.5, 10);
    expect(hydrogen?.output).toBeCloseTo(7.5, 10);
    expect(hydrogen?.cacheRead).toBeCloseTo(0.075, 10);

    const hydrogenMed = lookupUnitPrices("gemini-4-hydrogen-medium", "gcp.gemini");
    expect(hydrogenMed).toEqual(hydrogen);
  });
});
