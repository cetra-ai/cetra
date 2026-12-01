import {
  EMBED_NAVIGATE_EVENT,
  EMBED_READY_EVENT,
  type EmbedChildMessage,
  isSafeEmbedTarget,
} from "@/lib/embed";
import type { AppRouter } from "@/router";

export type EmbedBridgeOptions = {
  /** Override parent window (defaults to `window.parent`). */
  parentWindow?: Window | null;
};

/**
 * Connects an embedded router to its parent page:
 * - Posts `{ type: "cetra:embed-ready", href }` once the current route resolves and after each resolved navigation.
 * - Listens for `{ type: "cetra:navigate", to }` from `parentWindow` and calls `router.navigate({ href: to, replace: true })`.
 * Returns a cleanup function that removes the listener and unsubscribes from router events.
 */
export function installEmbedBridge(router: AppRouter, options?: EmbedBridgeOptions): () => void {
  const parentWindow = options?.parentWindow === undefined ? window.parent : options.parentWindow;

  const postReady = (href: string) => {
    if (parentWindow && parentWindow !== window) {
      parentWindow.postMessage({ type: EMBED_READY_EVENT, href } satisfies EmbedChildMessage, "*");
    }
  };

  const onMessage = (event: MessageEvent) => {
    if (!parentWindow || parentWindow === window || event.source !== parentWindow) {
      return;
    }
    if (typeof event.data !== "object" || event.data === null) {
      return;
    }
    const data = event.data as { type?: unknown; to?: unknown };
    if (data.type === EMBED_NAVIGATE_EVENT && isSafeEmbedTarget(data.to)) {
      if (router.state.resolvedLocation?.href === data.to) {
        postReady(data.to);
      } else {
        void router.navigate({ href: data.to, replace: true });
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
    unsubscribe();
  };
}
