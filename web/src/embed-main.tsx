import { QueryClientProvider } from "@tanstack/react-query";
import { RouterProvider } from "@tanstack/react-router";
import { createRoot } from "react-dom/client";
import { createAppQueryClient } from "@/api/client";
import { dashboardQuery, widgetQuery } from "@/api/dashboards";
import {
  meQuery,
  projectQuery,
  schemaQuery,
  spanDetailQuery,
  traceDetailQuery,
} from "@/api/queries";
import { liveScoreDefinitionsQuery } from "@/api/queries-evaluation";
import { orgEntitlementsQuery } from "@/api/queries-settings";
import {
  applyDensity,
  applyPalette,
  applyResolvedTheme,
  readStoredDensity,
  readStoredPalette,
  readStoredTheme,
  resolveTheme,
  ThemeProvider,
} from "@/components/theme-provider";
import { createEmbedRouter, preloadEmbedRoute } from "@/embed-router";
import { isEmbedMode } from "@/lib/embed";
import { installEmbedBridge } from "@/lib/embed-bridge";
import { inheritParentFonts } from "@/lib/embed-fonts";
import {
  canonicalShowcaseQueryKey,
  modelRankingWidgetBody,
  readGlobalEmbedDashboards,
  SEVEN_DAYS_MS,
  showcaseWidgetBody,
} from "@/mocks/embed-dashboard-snapshot";
import { installEmbedFetch } from "@/mocks/embed-fetch";
import { buildShowcaseTrace } from "@/mocks/generated/dataset";
import { ALL_SCORE_DEFINITIONS } from "@/mocks/generated/scores";
import { projectOfRef, STORY_PROFILES, storyProjectPayload } from "@/mocks/projects-data";
import meFixture from "../../fixtures/api/static/me.json";
import "./styles.css";

/**
 * Rewrites `/embed.html?to=/acme/...&embed=1` into the target SPA URL before the router mounts so
 * all route params, search params, and `isEmbedMode()` behave identically to direct routes.
 */
function resolveInitialEmbedUrl(): URL {
  const current = new URL(window.location.href);
  const to = current.searchParams.get("to");
  if (to?.startsWith("/") && !to.startsWith("//")) {
    const target = new URL(to, window.location.origin);
    target.searchParams.set("embed", "1");
    const nextHref = `${target.pathname}${target.search}${target.hash}`;
    window.history.replaceState(null, "", nextHref);
    return target;
  }
  return current;
}

/**
 * Synchronously pre-seeds the TanStack Query cache for standalone showcase traces and precomputed
 * showcase dashboards so previews paint real waterfalls and charts on the very first React frame
 * with zero loading skeletons and zero `embed-fetch-full` download.
 */
function seedInitialShowcase(
  queryClient: ReturnType<typeof createAppQueryClient>,
  url: URL,
  now: number,
): void {
  queryClient.setQueryData(meQuery.queryKey, meFixture);

  const parts = url.pathname.split("/").filter(Boolean);
  const [org, project, section, id] = parts;
  if (!org || !project) {
    return;
  }
  const storyProject = projectOfRef(`${org}/${project}`);
  if (!storyProject) {
    return;
  }

  queryClient.setQueryData(
    projectQuery(org, project).queryKey,
    storyProjectPayload(storyProject, now),
  );
  queryClient.setQueryData(liveScoreDefinitionsQuery(org, project).queryKey, {
    data: ALL_SCORE_DEFINITIONS,
    next_cursor: null,
  });

  if (section === "traces" && id) {
    const showcase = buildShowcaseTrace({
      now,
      profile: STORY_PROFILES[storyProject.story],
      traceId: id,
    });
    if (showcase) {
      queryClient.setQueryData(traceDetailQuery(org, project, id).queryKey, showcase.detail);
      const spanId = url.searchParams.get("span");
      if (spanId) {
        const span = showcase.spanDetail(spanId);
        if (span) {
          queryClient.setQueryData(spanDetailQuery(org, project, id, spanId).queryKey, span);
        }
      }
    }
    return;
  }

  if (section === "dashboard" && id) {
    const snapshot = readGlobalEmbedDashboards();
    if (!snapshot) {
      return;
    }
    queryClient.setQueryData(orgEntitlementsQuery(org).queryKey, snapshot.entitlements);
    queryClient.setQueryData(schemaQuery(org, project).queryKey, snapshot.schema);
    const dashboard = snapshot.dashboards[`${storyProject.story}:${id}`];
    if (!dashboard) {
      return;
    }
    queryClient.setQueryData(dashboardQuery(org, project, id).queryKey, dashboard);

    // Match DashboardView's minute-anchored 7d window when the URL asks for range=7d with no filter/group.
    if (
      url.searchParams.get("range") === "7d" &&
      !url.searchParams.get("filter") &&
      !url.searchParams.get("group") &&
      url.searchParams.get("eval") !== "1" &&
      url.searchParams.get("exp") !== "1"
    ) {
      const anchor = Math.floor(now / 60_000) * 60_000;
      const from = new Date(anchor - SEVEN_DAYS_MS).toISOString();
      const to = new Date(anchor).toISOString();

      const rankingBody = modelRankingWidgetBody(from, to);
      const rankingKey = canonicalShowcaseQueryKey(storyProject.story, rankingBody);
      if (rankingKey && rankingKey in snapshot.queries) {
        queryClient.setQueryData(
          widgetQuery(org, project, rankingBody).queryKey,
          snapshot.queries[rankingKey],
        );
      }

      for (const widget of dashboard.definition.widgets) {
        const body = showcaseWidgetBody(widget, from, to);
        if (!body) {
          continue;
        }
        const key = canonicalShowcaseQueryKey(storyProject.story, body);
        if (key && key in snapshot.queries) {
          queryClient.setQueryData(widgetQuery(org, project, body).queryKey, snapshot.queries[key]);
        }
      }
    }
  }
}

function main(): void {
  document.documentElement.dataset.embed = "true";
  applyResolvedTheme(resolveTheme(readStoredTheme()));
  applyPalette(readStoredPalette());
  applyDensity(readStoredDensity());
  inheritParentFonts();

  const targetUrl = resolveInitialEmbedUrl();
  isEmbedMode();
  preloadEmbedRoute(targetUrl.pathname);
  const now = Date.now();
  installEmbedFetch({ now });

  const root = document.getElementById("root");
  if (!root) {
    throw new Error("Missing #root");
  }

  const queryClient = createAppQueryClient();
  seedInitialShowcase(queryClient, targetUrl, now);

  const router = createEmbedRouter({ queryClient });
  installEmbedBridge(router);

  createRoot(root).render(
    <QueryClientProvider client={queryClient}>
      <ThemeProvider>
        <RouterProvider router={router} />
      </ThemeProvider>
    </QueryClientProvider>,
  );
}

main();
