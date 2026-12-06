/** Message posted by the parent marketing site to navigate the embedded router in-place. */
export const EMBED_NAVIGATE_EVENT = "cetra:navigate" as const;

/** Message posted by the parent marketing site once the embed frame enters the viewport. */
export const EMBED_VISIBLE_EVENT = "cetra:embed-visible" as const;

/** Message posted by the embedded app after its router resolves a location. */
export const EMBED_READY_EVENT = "cetra:embed-ready" as const;

/** Message posted by the embedded app when a user clicks a blocked navigation target. */
export const EMBED_BLOCKED_EVENT = "cetra:embed-blocked" as const;

export type EmbedParentMessage =
  | {
      type: typeof EMBED_NAVIGATE_EVENT;
      to: string;
    }
  | {
      type: typeof EMBED_VISIBLE_EVENT;
    };

export type EmbedChildMessage =
  | {
      type: typeof EMBED_READY_EVENT;
      href: string;
    }
  | {
      type: typeof EMBED_BLOCKED_EVENT;
    };

/** Single-pane embed focus modes accepted on specific routes in embed mode. */
export type EmbedFocus = "conversation" | "transcript" | "table" | "tree";

/**
 * Compile-time guard: true only in `demo`/`embed` builds and local dev/test runs (`MODE !== "server"`).
 * Statically `false` in `vite build` (`MODE === "production"`), so Vite dead-code-eliminates
 * embed-only branches from `web/dist/`.
 */
export const EMBED_ALLOWED: boolean =
  import.meta.env.MODE === "demo" ||
  import.meta.env.MODE === "embed" ||
  import.meta.env.MODE === "embed-trace" ||
  (import.meta.env.DEV && import.meta.env.MODE !== "server");

let latched: boolean | undefined;

/**
 * Returns `true` when running inside a marketing embed (`?embed=1`) in an allowed build mode.
 * Latched on first call so subsequent router navigations that clear query params keep embed mode.
 */
export function isEmbedMode(): boolean {
  if (!EMBED_ALLOWED) {
    return false;
  }
  if (import.meta.env.MODE === "embed-trace") {
    return true;
  }
  if (latched === undefined) {
    latched =
      typeof window !== "undefined" &&
      new URLSearchParams(window.location.search).get("embed") === "1";
  }
  return latched;
}

/** Resets or overrides the latched embed mode state (for unit tests only). */
export function resetEmbedModeForTests(override?: boolean): void {
  latched = override;
}

/**
 * Validates that a `cetra:navigate` target is a bounded same-origin relative path
 * without protocol-relative (`//`), backslash-escape (`/\`), or control characters.
 */
export function isSafeEmbedTarget(to: unknown): to is string {
  if (typeof to !== "string" || to.length === 0 || to.length > 2048) {
    return false;
  }
  if (!to.startsWith("/") || to.startsWith("//") || to.startsWith("/\\")) {
    return false;
  }
  for (let i = 0; i < to.length; i += 1) {
    const code = to.charCodeAt(i);
    if (code < 0x20 || code === 0x7f) {
      return false;
    }
  }
  return true;
}

function normalizeEmbedPath(pathname: string): string {
  return pathname.length > 1 && pathname.endsWith("/") ? pathname.slice(0, -1) : pathname;
}

/**
 * Returns `true` when an in-embed user navigation should be blocked:
 * - any navigation that changes the route pathname (leaving the showcased view), or
 * - opening a list detail drawer (`?rule=` on `/alerts`, `?trace=` on `/traces`).
 * Same-page interactions (selecting spans, switching trace view modes, filtering status chips,
 * sorting columns, Playground runs) remain allowed.
 */
export function shouldBlockEmbedNavigation(
  current: { pathname: string; search: string },
  next: { pathname: string; search: string },
): boolean {
  const currentPath = normalizeEmbedPath(current.pathname);
  const nextPath = normalizeEmbedPath(next.pathname);
  if (nextPath !== currentPath) {
    return true;
  }

  const currentParams = new URLSearchParams(current.search);
  const nextParams = new URLSearchParams(next.search);

  if (currentPath.endsWith("/alerts")) {
    const nextRule = nextParams.get("rule");
    if (nextRule && nextRule !== currentParams.get("rule")) {
      return true;
    }
  }

  if (currentPath.endsWith("/traces")) {
    const nextTrace = nextParams.get("trace");
    if (nextTrace && nextTrace !== currentParams.get("trace")) {
      return true;
    }
  }

  return false;
}

/**
 * Notifies the parent marketing frame that a user clicked a blocked control in embed mode,
 * prompting the parent to show its subtle "Preview only" toast. No-ops outside embed mode.
 */
export function notifyEmbedBlocked(targetWindow?: Window | null): void {
  if (!isEmbedMode()) {
    return;
  }
  const parent =
    targetWindow === undefined
      ? typeof window !== "undefined"
        ? window.parent
        : null
      : targetWindow;
  if (parent && parent !== window) {
    parent.postMessage({ type: EMBED_BLOCKED_EVENT } satisfies EmbedChildMessage, "*");
  }
}

let embedVisible = false;
const embedVisibleListeners = new Set<() => void>();

/**
 * Returns `true` when the embed frame has entered the parent viewport (or outside framed embed
 * mode, where views are immediately visible). Used to defer scroll-reveal animations until visible.
 */
export function isEmbedVisible(): boolean {
  if (!isEmbedMode()) {
    return true;
  }
  if (typeof window === "undefined" || window.parent === window) {
    return true;
  }
  return embedVisible;
}

/** Marks the embedded frame visible and notifies subscribers. */
export function markEmbedVisible(): void {
  if (!EMBED_ALLOWED || embedVisible) {
    return;
  }
  embedVisible = true;
  for (const listener of embedVisibleListeners) {
    listener();
  }
}

/** Subscribes to embed viewport visibility transitions (for `useSyncExternalStore`). */
export function subscribeEmbedVisible(listener: () => void): () => void {
  if (!EMBED_ALLOWED) {
    return () => {};
  }
  embedVisibleListeners.add(listener);
  return () => {
    embedVisibleListeners.delete(listener);
  };
}

/** Resets embed visibility state (for unit tests only). */
export function resetEmbedVisibleForTests(visible = false): void {
  embedVisible = visible;
  embedVisibleListeners.clear();
}
