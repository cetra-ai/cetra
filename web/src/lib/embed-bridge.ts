import type { AnyRouter } from "@tanstack/react-router";
import {
  EMBED_BLOCKED_EVENT,
  EMBED_NAVIGATE_EVENT,
  EMBED_READY_EVENT,
  EMBED_VISIBLE_EVENT,
  type EmbedChildMessage,
  isSafeEmbedTarget,
  markEmbedVisible,
  shouldBlockEmbedNavigation,
} from "@/lib/embed";

export type EmbedBridgeOptions = {
  /** Override parent window (defaults to `window.parent`). */
  parentWindow?: Window | null;
};

/**
 * Connects an embedded router to its parent page:
 * - Posts `{ type: "cetra:embed-ready", href }` once the current route resolves and after each resolved navigation.
 * - Listens for `{ type: "cetra:navigate", to }` from `parentWindow` and calls `router.navigate({ href: to, replace: true, ignoreBlocker: true })`.
 * - Blocks user-initiated navigations that leave the current pathname or open list detail drawers,
 *   posting `{ type: "cetra:embed-blocked" }` so the parent frame can show a subtle preview notice.
 * Returns a cleanup function that removes all listeners, unblocks history, and unsubscribes from router events.
 */
export function installEmbedBridge(router: AnyRouter, options?: EmbedBridgeOptions): () => void {
  const parentWindow = options?.parentWindow === undefined ? window.parent : options.parentWindow;

  const postToParent = (message: EmbedChildMessage) => {
    if (parentWindow && parentWindow !== window) {
      parentWindow.postMessage(message, "*");
    }
  };

  const postReady = (href: string) => {
    postToParent({ type: EMBED_READY_EVENT, href });
  };

  const unblock = router.history.block({
    enableBeforeUnload: false,
    blockerFn: ({
      currentLocation,
      nextLocation,
    }: {
      currentLocation: { pathname: string; search: string };
      nextLocation: { pathname: string; search: string };
    }) => {
      if (shouldBlockEmbedNavigation(currentLocation, nextLocation)) {
        postToParent({ type: EMBED_BLOCKED_EVENT });
        return true;
      }
      return false;
    },
  });

  const onMessage = (event: MessageEvent) => {
    if (!parentWindow || parentWindow === window || event.source !== parentWindow) {
      return;
    }
    if (typeof event.data !== "object" || event.data === null) {
      return;
    }
    const data = event.data as { type?: unknown; to?: unknown };
    if (data.type === EMBED_VISIBLE_EVENT) {
      markEmbedVisible();
      if (router.state.resolvedLocation !== undefined) {
        postReady(router.state.resolvedLocation.href);
      }
      return;
    }
    if (data.type === EMBED_NAVIGATE_EVENT && isSafeEmbedTarget(data.to)) {
      if (router.state.resolvedLocation?.href === data.to) {
        postReady(data.to);
      } else {
        void router.navigate({ href: data.to, replace: true, ignoreBlocker: true });
      }
    }
  };

  window.addEventListener("message", onMessage);
  const unsubscribe = router.subscribe("onResolved", (event) => {
    postReady(event.toLocation.href);
  });
  if (router.state.resolvedLocation !== undefined) {
    postReady(router.state.resolvedLocation.href);
  }

  return () => {
    window.removeEventListener("message", onMessage);
    unblock();
    unsubscribe();
  };
}
