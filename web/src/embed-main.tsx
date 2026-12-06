import { QueryClientProvider } from "@tanstack/react-query";
import { RouterProvider } from "@tanstack/react-router";
import { createRoot } from "react-dom/client";
import "@fontsource-variable/inter";
import "@fontsource-variable/jetbrains-mono";
import { createAppQueryClient } from "@/api/client";
import { meQuery, projectQuery, spanDetailQuery, traceDetailQuery } from "@/api/queries";
import { liveScoreDefinitionsQuery } from "@/api/queries-evaluation";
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
 * Synchronously pre-seeds the TanStack Query cache for standalone showcase traces so the Hero
 * preview paints its full waterfall and span inspector on the very first React frame with zero
 * async loader waterfalls or loading skeletons.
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
  }
}

function main(): void {
  applyResolvedTheme(resolveTheme(readStoredTheme()));
  applyPalette(readStoredPalette());
  applyDensity(readStoredDensity());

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
