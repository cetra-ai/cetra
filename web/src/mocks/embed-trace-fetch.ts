import meFixture from "../../../fixtures/api/static/me.json";
import { buildShowcaseTrace, type ShowcaseTraceBundle } from "./generated/dataset";
import { ALL_SCORE_DEFINITIONS, buildTraceScores } from "./generated/scores";
import { projectOfRef, STORY_PROFILES, type StoryId, storyProjectPayload } from "./projects-data";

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

/**
 * Ultra-lightweight `window.fetch` interceptor for trace-only embeds (`embed-trace.html`): serves
 * standalone showcase traces, spans, scores, score definitions, project metadata, and `/api/auth/me`
 * without ever importing `createDataset`, `embed-fetch-full`, or `msw`.
 */
export function installEmbedTraceFetch(options: { now: number }): () => void {
  const { now } = options;
  const showcaseCache = new Map<string, ShowcaseTraceBundle | null>();
  const baseFetch = globalThis.fetch.bind(globalThis);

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

  const dispatch = (request: Request): Response | undefined => {
    if (request.method !== "GET") {
      return undefined;
    }
    const url = new URL(request.url);
    const { pathname } = url;
    if (pathname === "/api/auth/me") {
      return jsonResponse(meFixture);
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
        return jsonResponse({ data: [], next_cursor: null });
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

  globalThis.fetch = async (input, init) => {
    const request = new Request(input, init);
    const url = new URL(request.url);
    if (url.origin === window.location.origin && url.pathname.startsWith("/api/")) {
      const response = dispatch(request);
      if (response !== undefined) {
        return response;
      }
    }
    return baseFetch(input, init);
  };

  return () => {
    globalThis.fetch = baseFetch;
  };
}
