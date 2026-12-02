import { afterEach, describe, expect, it, vi } from "vitest";
import {
  isEmbedMode,
  isSafeEmbedTarget,
  notifyEmbedBlocked,
  resetEmbedModeForTests,
  shouldBlockEmbedNavigation,
} from "./embed";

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

  it("shouldBlockEmbedNavigation blocks pathname changes and list detail drawers while allowing same-page interactions", () => {
    // Pathname changes are always blocked.
    expect(
      shouldBlockEmbedNavigation(
        { pathname: "/acme/support-bot/traces/t1", search: "?mode=timeline" },
        { pathname: "/acme/support-bot/sessions/sess-0142", search: "" },
      ),
    ).toBe(true);
    expect(
      shouldBlockEmbedNavigation(
        { pathname: "/acme/support-bot/alerts", search: "" },
        { pathname: "/acme/support-bot/alerts/new", search: "" },
      ),
    ).toBe(true);
    expect(
      shouldBlockEmbedNavigation(
        { pathname: "/acme/support-bot/embed/assistant", search: "?conversation=1" },
        { pathname: "/acme/support-bot/traces/t1", search: "" },
      ),
    ).toBe(true);

    // Same-page trace/session/alert filter/sort updates remain allowed.
    expect(
      shouldBlockEmbedNavigation(
        { pathname: "/acme/support-bot/traces/t1", search: "?mode=timeline" },
        { pathname: "/acme/support-bot/traces/t1", search: "?mode=timeline&span=s1" },
      ),
    ).toBe(false);
    expect(
      shouldBlockEmbedNavigation(
        { pathname: "/acme/support-bot/alerts", search: "" },
        { pathname: "/acme/support-bot/alerts/", search: "?state=firing" },
      ),
    ).toBe(false);
    expect(
      shouldBlockEmbedNavigation(
        { pathname: "/acme/support-bot/sessions/sess-0142", search: "?focus=conversation" },
        {
          pathname: "/acme/support-bot/sessions/sess-0142",
          search: "?focus=conversation&trace=t1",
        },
      ),
    ).toBe(false);
    expect(
      shouldBlockEmbedNavigation(
        { pathname: "/acme/invoice-pipeline/traces", search: "?focus=table" },
        {
          pathname: "/acme/invoice-pipeline/traces",
          search: "?focus=table&sort=duration&dir=desc",
        },
      ),
    ).toBe(false);

    // Opening list detail drawers (?rule= on /alerts, ?trace= on /traces) is blocked.
    expect(
      shouldBlockEmbedNavigation(
        { pathname: "/acme/support-bot/alerts", search: "" },
        { pathname: "/acme/support-bot/alerts", search: "?rule=r1" },
      ),
    ).toBe(true);
    expect(
      shouldBlockEmbedNavigation(
        { pathname: "/acme/support-bot/alerts/", search: "?state=firing" },
        { pathname: "/acme/support-bot/alerts/", search: "?state=firing&rule=r1" },
      ),
    ).toBe(true);
    expect(
      shouldBlockEmbedNavigation(
        { pathname: "/acme/invoice-pipeline/traces", search: "?focus=table" },
        { pathname: "/acme/invoice-pipeline/traces", search: "?focus=table&trace=t1" },
      ),
    ).toBe(true);
  });

  it("notifyEmbedBlocked posts cetra:embed-blocked only in embed mode to a distinct parent window", () => {
    const parent = { postMessage: vi.fn() } as unknown as Window & {
      postMessage: ReturnType<typeof vi.fn>;
    };

    resetEmbedModeForTests(false);
    notifyEmbedBlocked(parent);
    expect(parent.postMessage).not.toHaveBeenCalled();

    resetEmbedModeForTests(true);
    notifyEmbedBlocked(window);
    expect(parent.postMessage).not.toHaveBeenCalled();

    notifyEmbedBlocked(parent);
    expect(parent.postMessage).toHaveBeenCalledTimes(1);
    expect(parent.postMessage).toHaveBeenCalledWith({ type: "cetra:embed-blocked" }, "*");
  });
});
