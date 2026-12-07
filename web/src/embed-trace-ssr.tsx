import { createMemoryHistory } from "@tanstack/react-router";
import { renderToString } from "react-dom/server";
import { createAppQueryClient } from "@/api/client";
import type { Schema } from "@/api/types";
import { createEmbedTraceRouter, EmbedTraceApp, seedInitialShowcase } from "@/embed-trace-app";
import {
  canonicalShowcaseQueryKey,
  type EmbedDashboardsSnapshot,
  type EmbedTraceIssuesSnapshot,
  modelRankingWidgetBody,
  SEVEN_DAYS_MS,
  showcaseWidgetBody,
} from "@/mocks/embed-dashboard-snapshot";
import { createDataset, type Dataset } from "@/mocks/generated/dataset";
import { STORY_ISSUES, storyIssue, storyOccurrences } from "@/mocks/generated/stories";
import { answerWidgetQuery } from "@/mocks/generated/widget-query";
import { STORY_PROFILES, STORY_TRACE_COUNTS, type StoryId } from "@/mocks/projects-data";
import {
  STORY_DASHBOARD_IDS,
  STORY_DASHBOARD_STORIES,
  storyDashboards,
} from "@/mocks/story-dashboards";
import entitlementsFixture from "../../fixtures/api/static/org-entitlements.json";
import schemaFixture from "../../fixtures/api/static/schema.json";

const SHOWCASE_DASHBOARD_IDS: ReadonlySet<string> = new Set([
  STORY_DASHBOARD_IDS.codingAgents,
  STORY_DASHBOARD_IDS.productionCost,
  STORY_DASHBOARD_IDS.codingAgentsFlow,
]);

/**
 * Build-time precomputation of every story's hero-trace issues and their 14-day sparkline
 * buckets so `SpanIssues` renders the real issue banner card during SSR and in `embed-trace.html`
 * / `embed.html` without bundling or running `createDataset` in the browser.
 */
export function buildEmbedTraceIssuesSnapshot(
  now: number,
  datasetCache: Map<StoryId, Dataset> = new Map(),
): EmbedTraceIssuesSnapshot {
  const datasetOf = (story: StoryId): Dataset => {
    let cached = datasetCache.get(story);
    if (!cached) {
      cached = createDataset({
        seed: 1,
        now,
        traces: STORY_TRACE_COUNTS[story],
        profile: STORY_PROFILES[story],
      });
      datasetCache.set(story, cached);
    }
    return cached;
  };

  const byTrace: EmbedTraceIssuesSnapshot["byTrace"] = {};
  const occurrences: EmbedTraceIssuesSnapshot["occurrences"] = {};

  for (const def of STORY_ISSUES) {
    const dataset = datasetOf(def.story);
    const issue = storyIssue(dataset, def);
    if (!issue) {
      continue;
    }
    const heroIndex = def.hero.index(dataset);
    const heroTrace = heroIndex >= 0 ? dataset.traces[heroIndex] : undefined;
    if (!heroTrace) {
      continue;
    }
    const spanId = def.hero.spanId?.(dataset, heroIndex);
    const key = `${def.story}:${heroTrace.trace_id}`;
    const list = byTrace[key] ?? [];
    list.push({ issue, spanIds: spanId ? [spanId] : [] });
    byTrace[key] = list;
    const occ = storyOccurrences(dataset, def);
    occurrences[issue.id] = { days: occ.days, examples: [] };
  }

  return { byTrace, occurrences };
}

/**
 * Build-time SSR renderer for `embed-trace.html` (`scripts/prerender-embed-trace.mjs`): renders
 * the real `TraceViewCore` into static HTML so the Hero iframe paints crisp real DOM immediately
 * before `embed-trace.js` finishes downloading and hydrates it in place.
 */
export async function renderEmbedTraceHtml(
  path: string,
  now: number,
  issues?: EmbedTraceIssuesSnapshot,
): Promise<string> {
  const queryClient = createAppQueryClient();
  const url = new URL(path, "https://cetra.sh");
  seedInitialShowcase(queryClient, url, now, issues);

  const history = createMemoryHistory({
    initialEntries: [`${url.pathname}${url.search}${url.hash}`],
  });
  const router = createEmbedTraceRouter({ queryClient, history });
  await router.load();

  const globalSsr = globalThis as {
    __CETRA_EMBED_SSR__?: { path: string; now: number; issues?: EmbedTraceIssuesSnapshot };
  };
  const previous = globalSsr.__CETRA_EMBED_SSR__;
  globalSsr.__CETRA_EMBED_SSR__ = { path, now, issues };
  try {
    return renderToString(<EmbedTraceApp queryClient={queryClient} router={router} />);
  } finally {
    if (previous === undefined) {
      delete globalSsr.__CETRA_EMBED_SSR__;
    } else {
      globalSsr.__CETRA_EMBED_SSR__ = previous;
    }
  }
}

/**
 * Build-time precomputation of the 3 marketing showcase dashboards (`570405`, `570406`, `570407`)
 * and their 7-day non-time-series widget + model-ranking queries. Injected into `dist-demo/embed.html`
 * so `AgentEra` and `/coding-agents/` paint real charts with zero `embed-fetch-full` download and
 * zero 5,000-trace client generation; changing the range or filter still falls back seamlessly.
 */
export function buildEmbedDashboardsSnapshot(
  now: number,
  issues?: EmbedTraceIssuesSnapshot,
): EmbedDashboardsSnapshot {
  const from = new Date(now - SEVEN_DAYS_MS).toISOString();
  const to = new Date(now).toISOString();
  const datasets = new Map<StoryId, Dataset>();
  const datasetOf = (story: StoryId): Dataset => {
    let cached = datasets.get(story);
    if (!cached) {
      cached = createDataset({
        seed: 1,
        now,
        traces: STORY_TRACE_COUNTS[story],
        profile: STORY_PROFILES[story],
      });
      datasets.set(story, cached);
    }
    return cached;
  };

  const dashboards: EmbedDashboardsSnapshot["dashboards"] = {};
  const queries: EmbedDashboardsSnapshot["queries"] = {};
  const seenStories = new Set<StoryId>();

  for (const dashboard of storyDashboards()) {
    if (!SHOWCASE_DASHBOARD_IDS.has(dashboard.id)) {
      continue;
    }
    const story = STORY_DASHBOARD_STORIES[dashboard.id];
    if (!story) {
      continue;
    }
    seenStories.add(story);
    dashboards[`${story}:${dashboard.id}`] = dashboard;
    const dataset = datasetOf(story);

    for (const widget of dashboard.definition.widgets) {
      const body = showcaseWidgetBody(widget, from, to);
      if (!body) {
        continue;
      }
      const key = canonicalShowcaseQueryKey(story, body);
      if (key) {
        queries[key] = answerWidgetQuery(dataset, body);
      }
    }
  }

  for (const story of seenStories) {
    const rankingBody = modelRankingWidgetBody(from, to);
    const key = canonicalShowcaseQueryKey(story, rankingBody);
    if (key) {
      queries[key] = answerWidgetQuery(datasetOf(story), rankingBody);
    }
  }

  return {
    dashboards,
    queries,
    schema: schemaFixture as Schema<"SchemaResponse">,
    entitlements: entitlementsFixture as Schema<"OrgEntitlements">,
    issues: issues ?? buildEmbedTraceIssuesSnapshot(now, datasets),
  };
}
