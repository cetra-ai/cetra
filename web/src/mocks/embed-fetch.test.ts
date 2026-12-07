import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { Schema } from "@/api/types";
import { postEventStream, type StreamBlock } from "@/lib/event-stream";
import {
  canonicalShowcaseQueryKey,
  type EmbedDashboardsSnapshot,
  type EmbedTraceIssuesSnapshot,
  modelRankingWidgetBody,
  SEVEN_DAYS_MS,
} from "./embed-dashboard-snapshot";
import { installEmbedTraceFetch } from "./embed-trace-fetch";
import { VOICE_AUDIO_TRACE_ID } from "./generated/story-voice";
import { STORY_DASHBOARD_IDS, storyDashboards } from "./story-dashboards";

const datasetSpies = vi.hoisted(() => ({
  calls: [] as string[],
}));

vi.mock("./generated/dataset", async (importOriginal) => {
  const actual = await importOriginal<typeof import("./generated/dataset")>();
  return {
    ...actual,
    createDataset: (...args: Parameters<typeof actual.createDataset>) => {
      datasetSpies.calls.push(args[0].profile?.names[0] ?? "default");
      return actual.createDataset(...args);
    },
  };
});

import { createEmbedDispatcher, installEmbedFetch } from "./embed-fetch";

const FIXED_NOW = Date.UTC(2026, 10, 20, 12, 0, 0);

describe("installEmbedFetch", () => {
  let restoreFetch: (() => void) | undefined;

  beforeEach(() => {
    datasetSpies.calls.length = 0;
  });

  afterEach(() => {
    restoreFetch?.();
    restoreFetch = undefined;
  });

  it("serves /api/auth/me and /api/v1/orgs/acme/projects without invoking baseFetch", async () => {
    const baseFetch = vi.fn<typeof fetch>();
    restoreFetch = installEmbedFetch({ now: FIXED_NOW, baseFetch });

    const meRes = await fetch("/api/auth/me");
    expect(meRes.status).toBe(200);
    const me = (await meRes.json()) as { user?: { id?: string } };
    expect(me.user?.id).toBeTruthy();

    const projectsRes = await fetch("/api/v1/orgs/acme/projects");
    expect(projectsRes.status).toBe(200);
    const projects = (await projectsRes.json()) as { data: { slug: string }[] };
    expect(projects.data.map((project) => project.slug)).toEqual(
      expect.arrayContaining(["support-bot", "code-agent", "voice-desk", "invoice-pipeline"]),
    );

    expect(baseFetch).not.toHaveBeenCalled();
    expect(datasetSpies.calls).toEqual([]);
  });

  it("fast-paths showcase traces, spans and scores without building the 5,000-trace dataset", async () => {
    const baseFetch = vi.fn<typeof fetch>();
    restoreFetch = installEmbedFetch({ now: FIXED_NOW, baseFetch });

    const first = await fetch(
      "/api/v1/projects/acme%2Fsupport-bot/traces/a0000000000000000000000000000003",
    );
    expect(first.status).toBe(200);
    const firstBody = (await first.json()) as { trace: { trace_id: string } };
    expect(firstBody.trace.trace_id).toBe("a0000000000000000000000000000003");
    expect(datasetSpies.calls).toEqual([]);

    const scoresRes = await fetch(
      "/api/v1/projects/acme%2Fsupport-bot/scores?trace_id=a0000000000000000000000000000003&target=trace&limit=1000",
    );
    expect(scoresRes.status).toBe(200);
    const scoresBody = (await scoresRes.json()) as {
      data: { name: string; source: string; reason?: string }[];
    };
    expect(scoresBody.data.map((s) => s.name)).toEqual(["correctness", "relevance"]);
    expect(scoresBody.data.every((s) => typeof s.reason === "string" && s.reason.length > 0)).toBe(
      true,
    );

    const heroErrorRes = await fetch(
      "/api/v1/projects/acme%2Fsupport-bot/traces/a000000000000000000000000000000b",
    );
    expect(heroErrorRes.status).toBe(200);
    const heroErrorBody = (await heroErrorRes.json()) as {
      trace: { trace_id: string; status: string; error_count: number };
      spans: { span: { span_id: string; name: string; status: string } }[];
    };
    expect(heroErrorBody.trace.trace_id).toBe("a000000000000000000000000000000b");
    expect(heroErrorBody.trace.status).toBe("error");
    expect(heroErrorBody.trace.error_count).toBe(1);
    expect(
      heroErrorBody.spans.find((row) => row.span.span_id === "0000000b00000009")?.span,
    ).toMatchObject({ name: "draft answer (sonnet-4-5)", status: "error" });
    expect(
      heroErrorBody.spans.find((row) => row.span.span_id === "0000000b0000000a")?.span,
    ).toMatchObject({ name: "draft answer (fallback, gpt-4.1)", status: "ok" });

    const spanRes = await fetch(
      "/api/v1/projects/acme%2Fsupport-bot/traces/a000000000000000000000000000000b/spans/0000000b00000009",
    );
    expect(spanRes.status).toBe(200);
    const spanBody = (await spanRes.json()) as { span_id: string; status: string };
    expect(spanBody).toMatchObject({ span_id: "0000000b00000009", status: "error" });

    const heroErrorScoresRes = await fetch(
      "/api/v1/projects/acme%2Fsupport-bot/scores?trace_id=a000000000000000000000000000000b&target=trace&limit=1000",
    );
    expect(heroErrorScoresRes.status).toBe(200);
    const heroErrorScoresBody = (await heroErrorScoresRes.json()) as {
      data: {
        name: string;
        value: { data_type: string; value: number | boolean };
        reason?: string;
      }[];
    };
    expect(heroErrorScoresBody.data[0]?.value).toEqual({ data_type: "numeric", value: 0.9 });
    expect(heroErrorScoresBody.data[0]?.reason).toContain("gpt-4.1 fallback");

    const defsRes = await fetch("/api/v1/projects/acme%2Fsupport-bot/score-definitions");
    expect(defsRes.status).toBe(200);

    expect(datasetSpies.calls).toEqual([]);
    expect(baseFetch).not.toHaveBeenCalled();

    // Non-showcase aggregate requests lazily build and cache the full project dataset once.
    const listFirst = await fetch("/api/v1/projects/acme%2Fsupport-bot/traces?limit=5");
    expect(listFirst.status).toBe(200);
    expect(datasetSpies.calls).toHaveLength(1);

    const listSecond = await fetch("/api/v1/projects/acme%2Fsupport-bot/traces?limit=5");
    expect(listSecond.status).toBe(200);
    expect(datasetSpies.calls).toHaveLength(1);
  });

  it("serves extraction experiment compare and voice audio trace on demand", async () => {
    const baseFetch = vi.fn<typeof fetch>();
    restoreFetch = installEmbedFetch({ now: FIXED_NOW, baseFetch });

    const compareRes = await fetch(
      "/api/v1/projects/acme%2Finvoice-pipeline/experiments/compare?ids=01900000-0000-7000-8000-000000570931,01900000-0000-7000-8000-000000570932",
    );
    expect(compareRes.status).toBe(200);
    const compareBody = (await compareRes.json()) as {
      experiments: { experiment: { id: string } }[];
      rows: unknown[];
    };
    expect(compareBody.experiments.map((entry) => entry.experiment.id)).toEqual([
      "01900000-0000-7000-8000-000000570931",
      "01900000-0000-7000-8000-000000570932",
    ]);
    expect(compareBody.rows.length).toBeGreaterThan(0);

    const voiceRes = await fetch(
      `/api/v1/projects/acme%2Fvoice-desk/traces/${VOICE_AUDIO_TRACE_ID}`,
    );
    expect(voiceRes.status).toBe(200);
    const voiceBody = (await voiceRes.json()) as { trace: { trace_id: string } };
    expect(voiceBody.trace.trace_id).toBe(VOICE_AUDIO_TRACE_ID);

    expect(datasetSpies.calls).toHaveLength(2);
    expect(baseFetch).not.toHaveBeenCalled();
  });

  it("fast-paths precomputed 7d showcase dashboards and falls back cleanly for non-7d ranges", async () => {
    const baseFetch = vi.fn<typeof fetch>();
    const codingDashboard = storyDashboards().find(
      (d) => d.id === STORY_DASHBOARD_IDS.codingAgents,
    );
    if (!codingDashboard) {
      throw new Error("missing codingAgents showcase dashboard");
    }

    const from7d = new Date(FIXED_NOW - SEVEN_DAYS_MS).toISOString();
    const to7d = new Date(FIXED_NOW).toISOString();
    const rankingBody = modelRankingWidgetBody(from7d, to7d);
    const rankingKey = canonicalShowcaseQueryKey("coding", rankingBody);
    if (!rankingKey) {
      throw new Error("missing canonical key for coding model ranking");
    }

    const precomputedRanking: Schema<"WidgetQueryResponse"> = {
      shape: "total",
      rows: [{ group: "claude-sonnet-4-5", other: false, values: [42.5] }],
    };
    const snapshot: EmbedDashboardsSnapshot = {
      dashboards: {
        [`coding:${STORY_DASHBOARD_IDS.codingAgents}`]: codingDashboard,
      },
      queries: {
        [rankingKey]: precomputedRanking,
      },
      schema: { tables: [] } as unknown as Schema<"SchemaResponse">,
      entitlements: {
        limits: { data_access_days: 90 },
      } as unknown as Schema<"OrgEntitlements">,
    };

    restoreFetch = installEmbedFetch({
      now: FIXED_NOW,
      baseFetch,
      dashboardSnapshot: snapshot,
    });

    const dashRes = await fetch(
      `/api/v1/projects/acme%2Fcode-agent/dashboards/${STORY_DASHBOARD_IDS.codingAgents}`,
    );
    expect(dashRes.status).toBe(200);
    expect(((await dashRes.json()) as { id: string }).id).toBe(STORY_DASHBOARD_IDS.codingAgents);

    const schemaRes = await fetch("/api/v1/projects/acme%2Fcode-agent/schema");
    expect(schemaRes.status).toBe(200);

    // Slightly shifted 7d anchor (like minuteAnchor()) still hits the snapshot without createDataset.
    const shiftedTo = FIXED_NOW - 30_000;
    const shiftedBody = modelRankingWidgetBody(
      new Date(shiftedTo - SEVEN_DAYS_MS).toISOString(),
      new Date(shiftedTo).toISOString(),
    );
    const query7dRes = await fetch("/api/v1/projects/acme%2Fcode-agent/dashboards/query", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(shiftedBody),
    });
    expect(query7dRes.status).toBe(200);
    expect(await query7dRes.json()).toEqual(precomputedRanking);
    expect(datasetSpies.calls).toEqual([]);

    // Switching to a 24h range misses the 7d snapshot and falls back to the full mock without consuming body.
    const query24hBody = modelRankingWidgetBody(
      new Date(FIXED_NOW - 24 * 60 * 60 * 1000).toISOString(),
      to7d,
    );
    const query24hRes = await fetch("/api/v1/projects/acme%2Fcode-agent/dashboards/query", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(query24hBody),
    });
    expect(query24hRes.status).toBe(200);
    const body24h = (await query24hRes.json()) as { shape: string; rows: unknown[] };
    expect(body24h.shape).toBe("total");
    expect(body24h.rows.length).toBeGreaterThan(0);
    expect(datasetSpies.calls).toHaveLength(1);
    expect(baseFetch).not.toHaveBeenCalled();
  });

  it("passes non-/api/ and cross-origin requests (including POST Request with body) through to baseFetch without consuming the body", async () => {
    const observedBodies: string[] = [];
    const baseFetch = vi.fn<typeof fetch>(async (input, init) => {
      if (input instanceof Request) {
        expect(input.bodyUsed).toBe(false);
        observedBodies.push(await input.text());
      } else if (typeof init?.body === "string") {
        observedBodies.push(init.body);
      }
      return new Response("ok", { status: 200 });
    });
    restoreFetch = installEmbedFetch({ now: FIXED_NOW, baseFetch });

    const staticReq = new Request(`${window.location.origin}/assets/app.js`, {
      method: "POST",
      body: "local-asset-payload",
    });
    const staticRes = await fetch(staticReq);
    expect(staticRes.status).toBe(200);

    const crossOriginReq = new Request("https://cdn.example.com/api/v1/ping", {
      method: "POST",
      body: "cross-origin-payload",
    });
    const crossOriginRes = await fetch(crossOriginReq);
    expect(crossOriginRes.status).toBe(200);

    expect(baseFetch).toHaveBeenCalledTimes(2);
    expect(observedBodies).toEqual(["local-asset-payload", "cross-origin-payload"]);
  });

  it("streams playground POST SSE responses via postEventStream-compatible ReadableStream", async () => {
    const baseFetch = vi.fn<typeof fetch>();
    restoreFetch = installEmbedFetch({ now: FIXED_NOW, baseFetch });

    const controller = new AbortController();
    const blocks: StreamBlock[] = [];

    await postEventStream(
      "/api/v1/projects/acme%2Fsupport-bot/playground/runs",
      {
        model: "gpt-4o-mini",
        source: { prompt: { name: "support-reply", version: 3 } },
      },
      {
        signal: controller.signal,
        onBlock: (block) => blocks.push(block),
      },
    );

    expect(blocks.some((block) => block.event === "start")).toBe(true);
    expect(blocks.some((block) => block.event === "text")).toBe(true);
    expect(blocks[blocks.length - 1]?.event).toBe("done");
    expect(baseFetch).not.toHaveBeenCalled();
  });

  it("aborts an in-flight streaming SSE response mid-stream with AbortError when signal aborts", async () => {
    const baseFetch = vi.fn<typeof fetch>();
    restoreFetch = installEmbedFetch({ now: FIXED_NOW, baseFetch });

    const controller = new AbortController();
    const blocks: StreamBlock[] = [];

    const runPromise = postEventStream(
      "/api/v1/projects/acme%2Fsupport-bot/playground/runs",
      {
        model: "gpt-4o-mini",
        source: { prompt: { name: "support-reply", version: 3 } },
      },
      {
        signal: controller.signal,
        onBlock: (block) => {
          blocks.push(block);
          if (block.event === "start") {
            controller.abort();
          }
        },
      },
    );

    await expect(runPromise).rejects.toMatchObject({ name: "AbortError" });
    expect(blocks).toHaveLength(1);
    expect(blocks[0]?.event).toBe("start");
    expect(baseFetch).not.toHaveBeenCalled();
  });

  it("rejects with AbortError when signal is already aborted", async () => {
    const baseFetch = vi.fn<typeof fetch>();
    restoreFetch = installEmbedFetch({ now: FIXED_NOW, baseFetch });

    const controller = new AbortController();
    controller.abort();

    await expect(fetch("/api/auth/me", { signal: controller.signal })).rejects.toMatchObject({
      name: "AbortError",
    });
    expect(baseFetch).not.toHaveBeenCalled();
  });

  it("restores globalThis.fetch when cleanup is called", () => {
    const before = globalThis.fetch;
    const cleanup = installEmbedFetch({ now: FIXED_NOW });
    expect(globalThis.fetch).not.toBe(before);

    cleanup();
    expect(globalThis.fetch).toBe(before);
  });

  it("serves precomputed showcase trace issues and sparkline occurrences without building datasets", async () => {
    const issueId = "01900000-0000-7000-8000-000000570106";
    const traceId = "a000000000000000000000000000000b";
    const spanId = "0000000b00000009";
    const ts = new Date(FIXED_NOW).toISOString();
    const issue: Schema<"Issue"> = {
      id: issueId,
      project_id: "01900000-0000-7000-8000-000000570001",
      source_id: "01900000-0000-7000-8000-000000570306",
      source_name: "Errors",
      kind: "error",
      title: "RateLimitError: rate_limit_exceeded",
      description: "Primary model rate-limited.",
      score_name: `issue:${issueId}`,
      state: "open",
      regressed: false,
      merged_from: [],
      first_seen: ts,
      last_seen: ts,
      created_at: ts,
      updated_at: ts,
      count: 131,
      users: 32,
    };
    const issues: EmbedTraceIssuesSnapshot = {
      byTrace: { [`support:${traceId}`]: [{ issue, spanIds: [spanId] }] },
      occurrences: {
        [issueId]: { days: [{ day: "2026-11-20", count: 14, users: 5 }], examples: [] },
      },
    };
    restoreFetch = installEmbedTraceFetch({ now: FIXED_NOW, issues });

    const scoresRes = await fetch(
      `/api/v1/projects/acme%2Fsupport-bot/scores?trace_id=${traceId}&source=issue&limit=100`,
    );
    expect(scoresRes.status).toBe(200);
    const scoresBody = (await scoresRes.json()) as {
      data: { name: string; metadata?: Record<string, string> }[];
    };
    expect(scoresBody.data).toHaveLength(1);
    expect(scoresBody.data[0]?.name).toBe(`issue:${issueId}`);
    expect(scoresBody.data[0]?.metadata?.["cetra.issue.span_id"]).toBe(spanId);

    const issuesRes = await fetch(
      `/api/v1/projects/acme%2Fsupport-bot/issues?state=open,resolved,ignored,merged&ids=${issueId}&limit=100`,
    );
    expect(issuesRes.status).toBe(200);
    const issuesBody = (await issuesRes.json()) as { data: Schema<"Issue">[] };
    expect(issuesBody.data.map((entry) => entry.title)).toEqual([
      "RateLimitError: rate_limit_exceeded",
    ]);

    const occRes = await fetch(
      `/api/v1/projects/acme%2Fsupport-bot/issues/${issueId}/occurrences?from=2026-11-07T00:00:00Z&to=2026-11-20T12:00:00Z`,
    );
    expect(occRes.status).toBe(200);
    const occBody = (await occRes.json()) as Schema<"IssueOccurrences">;
    expect(occBody.days).toEqual([{ day: "2026-11-20", count: 14, users: 5 }]);
    expect(datasetSpies.calls).toEqual([]);
  });
});

describe("createEmbedDispatcher", () => {
  it("answers a matching request and returns undefined for a path no handler matches", async () => {
    const dispatch = createEmbedDispatcher(FIXED_NOW);
    const answered = await dispatch(new Request(`${location.origin}/api/v1/orgs/acme/projects`));
    expect(answered?.status).toBe(200);
    const unmatched = await dispatch(new Request(`${location.origin}/api/v1/no-such-route`));
    expect(unmatched).toBeUndefined();
  });

  it("answers the previews' org home from now, and the org as Acme", async () => {
    const dispatch = createEmbedDispatcher(FIXED_NOW);
    const get = async (path: string) =>
      (await (await dispatch(new Request(`${location.origin}${path}`)))?.json()) as Record<
        string,
        unknown
      >;
    expect((await get("/api/v1/orgs/acme/projects/activity")).to).toBe(
      new Date(FIXED_NOW + 1).toISOString(),
    );
    expect((await get("/api/v1/projects/acme%2Fsupport-bot")).last_ingest_at).toBe(
      new Date(FIXED_NOW - 60_000).toISOString(),
    );
    expect(await get("/api/v1/orgs/acme")).toMatchObject({ slug: "acme", name: "Acme" });
  });
});
