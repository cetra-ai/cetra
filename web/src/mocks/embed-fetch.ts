import type { EmbedDashboardsSnapshot } from "./embed-dashboard-snapshot";
import { createEmbedDispatcherCore, type EmbedDispatch } from "./embed-fetch-core";

export type { EmbedDispatch };

export type EmbedFetchOptions = {
  /** Base timestamp (ms since epoch) passed to `createDataset`. Defaults to `Date.now()`. */
  now?: number;
  /** Override base fetch implementation (primarily for tests). Defaults to `globalThis.fetch`. */
  baseFetch?: typeof fetch;
  /** Precomputed showcase dashboard snapshot (defaults to `window.__CETRA_EMBED_DASHBOARDS__`). */
  dashboardSnapshot?: EmbedDashboardsSnapshot;
};

/**
 * The demo.cetra.sh mock layer as one function:
 * - Fast-path for standalone showcase traces (`/api/auth/me`, project metadata, score definitions,
 *   showcase trace/span detail and scores) and precomputed showcase dashboards with zero
 *   background-trace generation and without eagerly importing the full MSW/fixture handler chunk.
 * - Lazy full-mock fallback (code-split into `embed-fetch-full`) for aggregate/list/dashboard/SSE routes.
 */
export function createEmbedDispatcher(
  now: number,
  dashboardSnapshot?: EmbedDashboardsSnapshot,
): EmbedDispatch {
  return createEmbedDispatcherCore(
    now,
    () =>
      import("./embed-fetch-full").then(({ createFullMockModules }) => createFullMockModules(now)),
    dashboardSnapshot,
  );
}

/**
 * Replaces `globalThis.fetch` with an in-memory mock dispatcher for same-origin `/api/` requests,
 * answering showcase trace views directly and lazily loading/building each story project's large
 * dataset only when an aggregate/list route needs it. Returns a cleanup function that restores `fetch`.
 */
export function installEmbedFetch(options?: EmbedFetchOptions): () => void {
  const originalFetch = options?.baseFetch ?? globalThis.fetch.bind(globalThis);
  const previousGlobalFetch = globalThis.fetch;
  const dispatch = createEmbedDispatcher(options?.now ?? Date.now(), options?.dashboardSnapshot);

  globalThis.fetch = async (input: RequestInfo | URL, init?: RequestInit): Promise<Response> => {
    const rawUrl =
      typeof input === "string" ? input : input instanceof URL ? input.href : input.url;
    const url = new URL(rawUrl, window.location.href);
    if (url.origin !== window.location.origin || !url.pathname.startsWith("/api/")) {
      return originalFetch(input, init);
    }

    const request =
      input instanceof Request
        ? init === undefined
          ? input
          : new Request(input, init)
        : new Request(url.href, init);

    const response = await dispatch(request);
    return response ?? originalFetch(request);
  };

  return () => {
    globalThis.fetch = previousGlobalFetch;
  };
}
