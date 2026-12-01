import { afterEach, describe, expect, it } from "vitest";
import { isEmbedMode, isSafeEmbedTarget, resetEmbedModeForTests } from "./embed";

describe("embed", () => {
  afterEach(() => {
    resetEmbedModeForTests();
    window.history.replaceState(null, "", "/");
  });

  it('returns false when embed query param is absent or not "1"', () => {
    window.history.replaceState(null, "", "/acme/support-bot/traces");
    expect(isEmbedMode()).toBe(false);

    resetEmbedModeForTests();
    window.history.replaceState(null, "", "/acme/support-bot/traces?embed=0");
    expect(isEmbedMode()).toBe(false);

    resetEmbedModeForTests();
    window.history.replaceState(null, "", "/acme/support-bot/traces?embed=true");
    expect(isEmbedMode()).toBe(false);
  });

  it("returns true when ?embed=1 is present and stays latched after URL changes", () => {
    window.history.replaceState(null, "", "/acme/support-bot/traces?embed=1");
    expect(isEmbedMode()).toBe(true);

    window.history.replaceState(null, "", "/acme/code-agent/traces?mode=timeline");
    expect(isEmbedMode()).toBe(true);
  });

  it("isSafeEmbedTarget accepts relative paths and rejects protocol-relative URLs, backslash origin escapes (/\\evil.com), absolute URLs, empty strings, and control characters", () => {
    expect(isSafeEmbedTarget("/")).toBe(true);
    expect(isSafeEmbedTarget("/acme/support-bot/traces?mode=timeline")).toBe(true);
    expect(isSafeEmbedTarget(`/${"a".repeat(2047)}`)).toBe(true);

    expect(isSafeEmbedTarget("//evil.com")).toBe(false);
    expect(isSafeEmbedTarget("/\\evil.com")).toBe(false);
    expect(isSafeEmbedTarget("https://evil.com/acme")).toBe(false);
    expect(isSafeEmbedTarget("http://evil.com")).toBe(false);
    expect(isSafeEmbedTarget("acme/support-bot")).toBe(false);
    expect(isSafeEmbedTarget("")).toBe(false);
    expect(isSafeEmbedTarget("/a\nb")).toBe(false);
    expect(isSafeEmbedTarget("/a\x00b")).toBe(false);
    expect(isSafeEmbedTarget("/a\x7fb")).toBe(false);
    expect(isSafeEmbedTarget(`/${"a".repeat(2048)}`)).toBe(false);
    expect(isSafeEmbedTarget(null)).toBe(false);
    expect(isSafeEmbedTarget(42)).toBe(false);
  });
});
