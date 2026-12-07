import type { HttpHandler } from "msw";
import type { Schema } from "@/api/types";
import meFixture from "../../../fixtures/api/static/me.json";
import {
  canonicalShowcaseQueryKey,
  dispatchTraceIssueRequest,
  type EmbedDashboardsSnapshot,
  readGlobalEmbedDashboards,
} from "./embed-dashboard-snapshot";
import type { FullMockModules } from "./embed-fetch-full";
import { buildShowcaseTrace, createDataset, type ShowcaseTraceBundle } from "./generated/dataset";
import { ALL_SCORE_DEFINITIONS, buildTraceScores } from "./generated/scores";
import {
  projectOfRef,
  STORY_PROFILES,
  STORY_TRACE_COUNTS,
  type StoryId,
  storyProjectPayload,
} from "./projects-data";

const PROJECT_API_PREFIX = "/api/v1/projects/";

function parseProjectPath(pathname: string): { ref: string; tail: string } | undefined {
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
    return {
      ref: decodeURIComponent(segment),
      tail: slashIndex === -1 ? "" : rest.slice(slashIndex),
    };
  } catch {
    return undefined;
  }
}

function jsonResponse(body: unknown): Response {
  return new Response(JSON.stringify(body), {
    status: 200,
    headers: { "Content-Type": "application/json" },
  });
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
 * Shared dispatcher core used by both `embed-fetch.ts` (which lazy-loads the full MSW mock chunk
 * on demand so Hero trace embeds skip ~1.1 MB of handlers) and `demo-org.ts` (which passes an
 * inline loader so the production build keeps all Demo org code inside one `demo-org-*.js` chunk).
 */
export function createEmbedDispatcherCore(
  now: number,
  loadFull: () => Promise<FullMockModules>,
  dashboardSnapshot: EmbedDashboardsSnapshot | undefined = readGlobalEmbedDashboards(),
): EmbedDispatch {
  const showcaseCache = new Map<string, ShowcaseTraceBundle | null>();
  const projectCache = new Map<StoryId, HttpHandler[]>();
  let fullMockPromise: Promise<FullMockModules> | null = null;

  const getShowcase = (story: StoryId, traceId: string): ShowcaseTraceBundle | undefined => {
    const key = `${story}:${traceId}`;
    const cached = showcaseCache.get(key);
    if (cached !== undefined) {
      return cached ?? undefined;
    }
    const built = buildShowcaseTrace({ now, profile: STORY_PROFILES[story], traceId });
    showcaseCache.set(key, built ?? null);
    return built;
  };

  const fastDispatch = async (request: Request, url: URL): Promise<Response | undefined> => {
    const { pathname } = url;
    if (request.method === "POST") {
      if (!dashboardSnapshot) {
        return undefined;
      }
      const parsed = parseProjectPath(pathname);
      if (parsed?.tail !== "/dashboards/query") {
        return undefined;
      }
      const storyProject = projectOfRef(parsed.ref);
      if (!storyProject) {
        return undefined;
      }
      try {
        const body = (await request.clone().json()) as Schema<"WidgetQueryRequest">;
        const key = canonicalShowcaseQueryKey(storyProject.story, body);
        if (key && key in dashboardSnapshot.queries) {
          return jsonResponse(dashboardSnapshot.queries[key]);
        }
      } catch {
        return undefined;
      }
      return undefined;
    }
    if (request.method !== "GET") {
      return undefined;
    }
    if (pathname === "/api/auth/me") {
      return jsonResponse(meFixture);
    }
    if (dashboardSnapshot && /^\/api\/v1\/orgs\/[^/]+\/entitlements$/.test(pathname)) {
      return jsonResponse(dashboardSnapshot.entitlements);
    }
    const parsed = parseProjectPath(pathname);
    if (!parsed) {
      return undefined;
    }
    const storyProject = projectOfRef(parsed.ref);
    if (!storyProject) {
      return undefined;
    }
    if (parsed.tail === "") {
      return jsonResponse(storyProjectPayload(storyProject, now));
    }
    if (parsed.tail === "/score-definitions") {
      return jsonResponse({ data: ALL_SCORE_DEFINITIONS, next_cursor: null });
    }
    if (parsed.tail === "/schema" && dashboardSnapshot) {
      return jsonResponse(dashboardSnapshot.schema);
    }
    if (parsed.tail.startsWith("/dashboards/") && dashboardSnapshot) {
      const dashboardId = parsed.tail.slice("/dashboards/".length);
      if (dashboardId && !dashboardId.includes("/")) {
        const cached = dashboardSnapshot.dashboards[`${storyProject.story}:${dashboardId}`];
        if (cached) {
          return jsonResponse(cached);
        }
      }
    }
    const issueBody = dispatchTraceIssueRequest(
      parsed.tail,
      url.searchParams,
      storyProject.story,
      storyProject.id,
      now,
      dashboardSnapshot?.issues,
    );
    if (issueBody !== undefined) {
      return jsonResponse(issueBody);
    }
    if (parsed.tail === "/scores") {
      const traceId = url.searchParams.get("trace_id");
      if (!traceId) {
        return undefined;
      }
      const showcase = getShowcase(storyProject.story, traceId);
      if (!showcase) {
        return undefined;
      }
      if (url.searchParams.get("source") === "issue") {
        return dashboardSnapshot?.issues
          ? jsonResponse({ data: [], next_cursor: null })
          : undefined;
      }
      const scores = buildTraceScores(
        showcase.detail,
        url.searchParams.get("target"),
        url.searchParams.get("span_id"),
      );
      return jsonResponse({ data: scores, next_cursor: null });
    }
    if (parsed.tail.startsWith("/traces/")) {
      const parts = parsed.tail.slice("/traces/".length).split("/");
      const traceId = parts[0];
      if (!traceId) {
        return undefined;
      }
      if (parts.length === 1) {
        const showcase = getShowcase(storyProject.story, traceId);
        return showcase ? jsonResponse(showcase.detail) : undefined;
      }
      if (parts.length === 3 && parts[1] === "spans" && parts[2]) {
        const span = getShowcase(storyProject.story, traceId)?.spanDetail(parts[2]);
        return span ? jsonResponse(span) : undefined;
      }
    }
    return undefined;
  };

  const getFullMock = (): Promise<FullMockModules> => {
    if (!fullMockPromise) {
      fullMockPromise = loadFull();
    }
    return fullMockPromise;
  };

  const handlersFor = (pathname: string, full: FullMockModules): HttpHandler[] => {
    const parsed = parseProjectPath(pathname);
    const storyProject = projectOfRef(parsed?.ref);
    if (!storyProject) {
      return full.baseHandlers;
    }
    let cached = projectCache.get(storyProject.story);
    if (cached === undefined) {
      const dataset = createDataset({
        seed: 1,
        now,
        traces: STORY_TRACE_COUNTS[storyProject.story],
        profile: STORY_PROFILES[storyProject.story],
      });
      cached = full.largeHandlers(dataset, {
        project: storyProject.ref,
        datasets: storyProject.story === "support",
      });
      projectCache.set(storyProject.story, cached);
    }
    return [...cached, ...full.baseHandlers];
  };

  return async (request) => {
    if (request.signal.aborted) {
      throw abortError(request.signal);
    }
    const url = new URL(request.url);
    const fast = await fastDispatch(request, url);
    if (fast !== undefined) {
      return withAbortableBody(fast, request.signal);
    }
    const full = await getFullMock();
    if (request.signal.aborted) {
      throw abortError(request.signal);
    }
    const response = await full.getResponse(handlersFor(url.pathname, full), request, {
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
