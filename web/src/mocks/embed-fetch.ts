import { getResponse, type HttpHandler } from "msw";
import { createBaseBrowserHandlers } from "./browser-handlers";
import { createDataset, type Profile } from "./generated/dataset";
import { largeHandlers } from "./generated/handlers";
import { CODING_STORY_PROFILE } from "./generated/story-coding";
import { EXTRACTION_STORY_PROFILE } from "./generated/story-extraction";
import { SUPPORT_STORY_PROFILE } from "./generated/story-support";
import { VOICE_STORY_PROFILE } from "./generated/story-voice";
import { projectHandlers, projectOfRef, type StoryId } from "./projects";

export type EmbedFetchOptions = {
  /** Base timestamp (ms since epoch) passed to `createDataset`. Defaults to `Date.now()`. */
  now?: number;
  /** Override base fetch implementation (primarily for tests). Defaults to `globalThis.fetch`. */
  baseFetch?: typeof fetch;
};

const PROJECT_API_PREFIX = "/api/v1/projects/";

const STORY_TRACE_COUNTS: Record<StoryId, number> = {
  support: 5_000,
  coding: 8_000,
  voice: 2_000,
  extraction: 2_000,
};

const STORY_PROFILES: Record<StoryId, Profile> = {
  support: SUPPORT_STORY_PROFILE,
  coding: CODING_STORY_PROFILE,
  voice: VOICE_STORY_PROFILE,
  extraction: EXTRACTION_STORY_PROFILE,
};

function projectRefFromPath(pathname: string): string | undefined {
  if (!pathname.startsWith(PROJECT_API_PREFIX)) {
    return undefined;
  }
  const rest = pathname.slice(PROJECT_API_PREFIX.length);
  const slashIndex = rest.indexOf("/");
  const segment = slashIndex === -1 ? rest : rest.slice(0, slashIndex);
  if (segment.length === 0) {
    return undefined;
  }
  try {
    return decodeURIComponent(segment);
  } catch {
    return undefined;
  }
}

function abortError(signal: AbortSignal): unknown {
  return signal.reason ?? new DOMException("The operation was aborted.", "AbortError");
}

function withAbortableBody(response: Response, signal: AbortSignal | undefined): Response {
  if (!signal || response.body === null) {
    return response;
  }
  const reader = response.body.getReader();
  let settled = false;
  let onAbort = () => {};

  const stream = new ReadableStream<Uint8Array>({
    start(controller) {
      onAbort = () => {
        if (settled) {
          return;
        }
        settled = true;
        signal.removeEventListener("abort", onAbort);
        void reader.cancel().catch(() => {});
        controller.error(abortError(signal));
      };

      if (signal.aborted) {
        onAbort();
        return;
      }
      signal.addEventListener("abort", onAbort, { once: true });

      void (async () => {
        try {
          for (;;) {
            const { done, value } = await reader.read();
            if (settled) {
              return;
            }
            if (done) {
              settled = true;
              signal.removeEventListener("abort", onAbort);
              controller.close();
              return;
            }
            controller.enqueue(value);
          }
        } catch (error) {
          if (!settled) {
            settled = true;
            signal.removeEventListener("abort", onAbort);
            controller.error(error);
          }
        }
      })();
    },
    cancel() {
      settled = true;
      signal.removeEventListener("abort", onAbort);
      return reader.cancel().catch(() => {});
    },
  });

  return new Response(stream, {
    status: response.status,
    statusText: response.statusText,
    headers: response.headers,
  });
}

/** Answers one request from the mocks, or `undefined` when no handler matches it. */
export type EmbedDispatch = (request: Request) => Promise<Response | undefined>;

/**
 * The demo.cetra.sh mock layer as one function: the story projects' large datasets (built on
 * each project's first request, anchored at `now`), `projectHandlers` and the base browser
 * handlers. Throws the signal's reason when `request.signal` is already aborted or aborts before
 * the answer; the answer's body follows the signal.
 */
export function createEmbedDispatcher(now: number): EmbedDispatch {
  const baseHandlers = [...projectHandlers, ...createBaseBrowserHandlers()];
  const projectCache = new Map<StoryId, HttpHandler[]>();

  const handlersFor = (pathname: string): HttpHandler[] => {
    const ref = projectRefFromPath(pathname);
    const storyProject = projectOfRef(ref);
    if (!storyProject) {
      return baseHandlers;
    }
    let cached = projectCache.get(storyProject.story);
    if (cached === undefined) {
      const dataset = createDataset({
        seed: 1,
        now,
        traces: STORY_TRACE_COUNTS[storyProject.story],
        profile: STORY_PROFILES[storyProject.story],
      });
      cached = largeHandlers(dataset, {
        project: storyProject.ref,
        datasets: storyProject.story === "support",
      });
      projectCache.set(storyProject.story, cached);
    }
    return [...cached, ...baseHandlers];
  };

  return async (request) => {
    if (request.signal.aborted) {
      throw abortError(request.signal);
    }
    const response = await getResponse(handlersFor(new URL(request.url).pathname), request, {
      baseUrl: window.location.origin,
      quiet: true,
    });
    if (response === undefined) {
      return undefined;
    }
    if (request.signal.aborted) {
      void response.body?.cancel().catch(() => {});
      throw abortError(request.signal);
    }
    return withAbortableBody(response, request.signal);
  };
}

/**
 * Replaces `globalThis.fetch` with an in-memory MSW dispatcher for same-origin `/api/` requests,
 * lazily building each story project's large dataset on its first request. Returns a cleanup
 * function that restores the original `globalThis.fetch`.
 */
export function installEmbedFetch(options?: EmbedFetchOptions): () => void {
  const originalFetch = options?.baseFetch ?? globalThis.fetch.bind(globalThis);
  const previousGlobalFetch = globalThis.fetch;
  const dispatch = createEmbedDispatcher(options?.now ?? Date.now());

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
