import { createMemoryHistory } from "@tanstack/react-router";
import { renderToString } from "react-dom/server";
import { createAppQueryClient } from "@/api/client";
import type { Schema } from "@/api/types";
import { createEmbedTraceRouter, EmbedTraceApp, seedInitialShowcase } from "@/embed-trace-app";
import {
  canonicalShowcaseQueryKey,
  type EmbedDashboardsSnapshot,
  modelRankingWidgetBody,
  SEVEN_DAYS_MS,
  showcaseWidgetBody,
} from "@/mocks/embed-dashboard-snapshot";
import { createDataset, type Dataset } from "@/mocks/generated/dataset";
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
 * Build-time SSR renderer for `embed-trace.html` (`scripts/prerender-embed-trace.mjs`): renders
 * the real `TraceViewCore` into static HTML so the Hero iframe paints crisp real DOM immediately
 * before `embed-trace.js` finishes downloading and hydrates it in place.
 */
export async function renderEmbedTraceHtml(path: string, now: number): Promise<string> {
  const queryClient = createAppQueryClient();
  const url = new URL(path, "https://cetra.sh");
  seedInitialShowcase(queryClient, url, now);

  const history = createMemoryHistory({
    initialEntries: [`${url.pathname}${url.search}${url.hash}`],
  });
  const router = createEmbedTraceRouter({ queryClient, history });
  await router.load();

  return renderToString(<EmbedTraceApp queryClient={queryClient} router={router} />);
}

/**
 * Build-time precomputation of the 3 marketing showcase dashboards (`570405`, `570406`, `570407`)
 * and their 7-day non-time-series widget + model-ranking queries. Injected into `dist-demo/embed.html`
 * so `AgentEra` and `/coding-agents/` paint real charts with zero `embed-fetch-full` download and
 * zero 5,000-trace client generation; changing the range or filter still falls back seamlessly.
 */
export function buildEmbedDashboardsSnapshot(now: number): EmbedDashboardsSnapshot {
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
  };
}
