import { afterEach, describe, expect, it, vi } from "vitest";
import {
  isEmbedVisible,
  resetEmbedModeForTests,
  resetEmbedVisibleForTests,
  subscribeEmbedVisible,
} from "@/lib/embed";
import type { AppRouter } from "@/router";
import { installEmbedBridge } from "./embed-bridge";

type ResolvedEvent = {
  toLocation: { href: string };
};

type FakeBlocker = {
  enableBeforeUnload?: boolean | (() => boolean);
  blockerFn: (args: {
    currentLocation: { pathname: string; search: string };
    nextLocation: { pathname: string; search: string };
    action: string;
  }) => boolean;
};

function createFakeRouter(initialHref?: string) {
  const listeners = new Set<(event: ResolvedEvent) => void>();
  const blockers = new Set<FakeBlocker>();
  const navigate = vi.fn(
    async (opts: { href: string; replace?: boolean; ignoreBlocker?: boolean }) => {
      routerState.resolvedLocation = { href: opts.href };
      for (const listener of listeners) {
        listener({ toLocation: { href: opts.href } });
      }
    },
  );
  const routerState: { resolvedLocation?: { href: string } } =
    initialHref === undefined ? {} : { resolvedLocation: { href: initialHref } };

  const unsubscribeSpy = vi.fn();
  const unblockSpy = vi.fn();
  const block = vi.fn((blocker: FakeBlocker) => {
    blockers.add(blocker);
    return () => {
      blockers.delete(blocker);
      unblockSpy();
    };
  });
  const router = {
    state: routerState,
    navigate,
    history: { block },
    subscribe: vi.fn((event: string, listener: (event: ResolvedEvent) => void) => {
      if (event === "onResolved") {
        listeners.add(listener);
      }
      return () => {
        listeners.delete(listener);
        unsubscribeSpy();
      };
    }),
  } as unknown as AppRouter;

  const emitResolved = (href: string) => {
    routerState.resolvedLocation = { href };
    for (const listener of listeners) {
      listener({ toLocation: { href } });
    }
  };

  const checkBlocked = (currentHref: string, nextHref: string) => {
    const cur = new URL(currentHref, "https://demo.cetra.sh");
    const next = new URL(nextHref, "https://demo.cetra.sh");
    for (const blocker of blockers) {
      if (
        blocker.blockerFn({
          currentLocation: { pathname: cur.pathname, search: cur.search },
          nextLocation: { pathname: next.pathname, search: next.search },
          action: "PUSH",
        })
      ) {
        return true;
      }
    }
    return false;
  };

  return { router, navigate, unsubscribeSpy, unblockSpy, block, emitResolved, checkBlocked };
}

function createFakeParent() {
  return { postMessage: vi.fn() } as unknown as Window & {
    postMessage: ReturnType<typeof vi.fn>;
  };
}

function dispatchMessage(source: Window | null, data: unknown) {
  const event = new MessageEvent("message", { data });
  Object.defineProperty(event, "source", { value: source });
  window.dispatchEvent(event);
}

describe("embed-bridge", () => {
  const cleanups: (() => void)[] = [];

  afterEach(() => {
    while (cleanups.length > 0) {
      cleanups.pop()?.();
    }
    resetEmbedModeForTests();
    resetEmbedVisibleForTests();
  });

  it("posts cetra:embed-ready immediately when router already resolved and on subsequent onResolved events", () => {
    const parent = createFakeParent();
    const { router, emitResolved } = createFakeRouter("/acme/support-bot/traces?mode=timeline");

    cleanups.push(installEmbedBridge(router, { parentWindow: parent }));

    expect(parent.postMessage).toHaveBeenCalledTimes(1);
    expect(parent.postMessage).toHaveBeenNthCalledWith(
      1,
      { type: "cetra:embed-ready", href: "/acme/support-bot/traces?mode=timeline" },
      "*",
    );

    emitResolved("/acme/support-bot/issues/123");
    expect(parent.postMessage).toHaveBeenCalledTimes(2);
    expect(parent.postMessage).toHaveBeenNthCalledWith(
      2,
      { type: "cetra:embed-ready", href: "/acme/support-bot/issues/123" },
      "*",
    );
  });

  it("navigates with replace: true when parentWindow posts a safe cetra:navigate message", () => {
    const parent = createFakeParent();
    const { router, navigate } = createFakeRouter("/acme/support-bot/traces");

    cleanups.push(installEmbedBridge(router, { parentWindow: parent }));
    parent.postMessage.mockClear();

    dispatchMessage(parent, {
      type: "cetra:navigate",
      to: "/acme/support-bot/embed/assistant?conversation=01900000-0000-7000-8000-000000570801",
    });

    expect(navigate).toHaveBeenCalledTimes(1);
    expect(navigate).toHaveBeenCalledWith({
      href: "/acme/support-bot/embed/assistant?conversation=01900000-0000-7000-8000-000000570801",
      replace: true,
      ignoreBlocker: true,
    });
    expect(parent.postMessage).toHaveBeenCalledWith(
      {
        type: "cetra:embed-ready",
        href: "/acme/support-bot/embed/assistant?conversation=01900000-0000-7000-8000-000000570801",
      },
      "*",
    );
  });

  it("re-posts cetra:embed-ready immediately when cetra:navigate targets the already-resolved href", () => {
    const parent = createFakeParent();
    const { router, navigate } = createFakeRouter("/acme/support-bot/traces?mode=timeline");

    cleanups.push(installEmbedBridge(router, { parentWindow: parent }));
    parent.postMessage.mockClear();

    dispatchMessage(parent, {
      type: "cetra:navigate",
      to: "/acme/support-bot/traces?mode=timeline",
    });

    expect(navigate).not.toHaveBeenCalled();
    expect(parent.postMessage).toHaveBeenCalledTimes(1);
    expect(parent.postMessage).toHaveBeenCalledWith(
      { type: "cetra:embed-ready", href: "/acme/support-bot/traces?mode=timeline" },
      "*",
    );
  });

  it("ignores messages from other windows or with unsafe target URLs (e.g. https://evil.test, //evil.test)", () => {
    const parent = createFakeParent();
    const otherWindow = createFakeParent();
    const { router, navigate } = createFakeRouter("/acme/support-bot/traces");

    cleanups.push(installEmbedBridge(router, { parentWindow: parent }));
    parent.postMessage.mockClear();

    dispatchMessage(otherWindow, { type: "cetra:navigate", to: "/acme/support-bot/alerts" });
    dispatchMessage(window, { type: "cetra:navigate", to: "/acme/support-bot/alerts" });
    dispatchMessage(parent, { type: "cetra:navigate", to: "https://evil.test" });
    dispatchMessage(parent, { type: "cetra:navigate", to: "//evil.test" });
    dispatchMessage(parent, { type: "cetra:navigate", to: "/\\evil.test" });
    dispatchMessage(parent, { type: "cetra:navigate", to: "" });
    dispatchMessage(parent, { type: "other:event", to: "/acme/support-bot/alerts" });
    dispatchMessage(parent, null);

    expect(navigate).not.toHaveBeenCalled();
    expect(parent.postMessage).not.toHaveBeenCalled();
  });

  it("blocks cross-page and list-drawer navigations, disables beforeunload, and posts cetra:embed-blocked", () => {
    const parent = createFakeParent();
    const { router, block, checkBlocked } = createFakeRouter("/acme/support-bot/alerts");

    cleanups.push(installEmbedBridge(router, { parentWindow: parent }));
    parent.postMessage.mockClear();

    expect(block).toHaveBeenCalledTimes(1);
    expect(block.mock.calls[0]?.[0]?.enableBeforeUnload).toBe(false);

    // Cross-page navigation is blocked and notifies the parent.
    expect(checkBlocked("/acme/support-bot/alerts", "/acme/support-bot/alerts/new")).toBe(true);
    expect(parent.postMessage).toHaveBeenCalledTimes(1);
    expect(parent.postMessage).toHaveBeenCalledWith({ type: "cetra:embed-blocked" }, "*");

    // Opening a rule drawer on /alerts is also blocked.
    parent.postMessage.mockClear();
    expect(checkBlocked("/acme/support-bot/alerts", "/acme/support-bot/alerts?rule=r1")).toBe(true);
    expect(parent.postMessage).toHaveBeenCalledTimes(1);
    expect(parent.postMessage).toHaveBeenCalledWith({ type: "cetra:embed-blocked" }, "*");

    // Same-page filter update stays allowed without notifying the parent.
    parent.postMessage.mockClear();
    expect(checkBlocked("/acme/support-bot/alerts", "/acme/support-bot/alerts?state=firing")).toBe(
      false,
    );
    expect(parent.postMessage).not.toHaveBeenCalled();
  });

  it("marks embed visible when parentWindow posts cetra:embed-visible", () => {
    const parent = createFakeParent();
    const otherWindow = createFakeParent();
    const { router } = createFakeRouter("/acme/code-agent/dashboard/1");
    const onVisible = vi.fn();

    resetEmbedModeForTests(true);
    resetEmbedVisibleForTests(false);
    const unsub = subscribeEmbedVisible(onVisible);
    cleanups.push(unsub);
    cleanups.push(installEmbedBridge(router, { parentWindow: parent }));

    dispatchMessage(otherWindow, { type: "cetra:embed-visible" });
    expect(onVisible).not.toHaveBeenCalled();

    dispatchMessage(parent, { type: "cetra:embed-visible" });
    expect(onVisible).toHaveBeenCalledTimes(1);
    expect(isEmbedVisible()).toBe(true);
  });

  it("stops listening, unblocks history, and unsubscribes on cleanup", () => {
    const parent = createFakeParent();
    const { router, navigate, unsubscribeSpy, unblockSpy, emitResolved } = createFakeRouter();

    const cleanup = installEmbedBridge(router, { parentWindow: parent });
    cleanup();

    expect(unsubscribeSpy).toHaveBeenCalledTimes(1);
    expect(unblockSpy).toHaveBeenCalledTimes(1);

    dispatchMessage(parent, { type: "cetra:navigate", to: "/acme/support-bot/alerts" });
    emitResolved("/acme/support-bot/alerts");

    expect(navigate).not.toHaveBeenCalled();
    expect(parent.postMessage).not.toHaveBeenCalled();
  });
});
