import { afterEach, describe, expect, it, vi } from "vitest";
import type { AppRouter } from "@/router";
import { installEmbedBridge } from "./embed-bridge";

type ResolvedEvent = {
  toLocation: { href: string };
};

function createFakeRouter(initialHref?: string) {
  const listeners = new Set<(event: ResolvedEvent) => void>();
  const navigate = vi.fn(async (opts: { href: string; replace?: boolean }) => {
    routerState.resolvedLocation = { href: opts.href };
    for (const listener of listeners) {
      listener({ toLocation: { href: opts.href } });
    }
  });
  const routerState: { resolvedLocation?: { href: string } } =
    initialHref === undefined ? {} : { resolvedLocation: { href: initialHref } };

  const unsubscribeSpy = vi.fn();
  const router = {
    state: routerState,
    navigate,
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

  return { router, navigate, unsubscribeSpy, emitResolved };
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

  it("stops listening and unsubscribes on cleanup", () => {
    const parent = createFakeParent();
    const { router, navigate, unsubscribeSpy, emitResolved } = createFakeRouter();

    const cleanup = installEmbedBridge(router, { parentWindow: parent });
    cleanup();

    expect(unsubscribeSpy).toHaveBeenCalledTimes(1);

    dispatchMessage(parent, { type: "cetra:navigate", to: "/acme/support-bot/alerts" });
    emitResolved("/acme/support-bot/alerts");

    expect(navigate).not.toHaveBeenCalled();
    expect(parent.postMessage).not.toHaveBeenCalled();
  });
});
