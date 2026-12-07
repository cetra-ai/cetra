import { type QueryClient, QueryClientProvider } from "@tanstack/react-query";
import {
  createRootRouteWithContext,
  createRoute,
  createRouter,
  notFound,
  Outlet,
  type RouterHistory,
  RouterProvider,
} from "@tanstack/react-router";
import { $api } from "@/api/client";
import { problemOf } from "@/api/problem";
import { projectRef } from "@/api/project-ref";
import {
  meQuery,
  projectInit,
  projectQuery,
  spanDetailQuery,
  traceDetailQuery,
} from "@/api/queries";
import { liveScoreDefinitionsQuery } from "@/api/queries-evaluation";
import { issueOccurrencesQuery, traceIssuesQuery } from "@/api/queries-issues";
import { occurrenceWindow } from "@/components/issues/occurrence-window";
import { ScoreDefinitionsProvider } from "@/components/score-badge";
import { ProjectProvider } from "@/components/shell/project-context";
import { ThemeProvider } from "@/components/theme-provider";
import { type TraceActionContext, TraceViewCore } from "@/components/trace/trace-view-core";
import { Button } from "@/components/ui/button";
import { TooltipProvider } from "@/components/ui/tooltip";
import { notifyEmbedBlocked } from "@/lib/embed";
import {
  metricOrderOf,
  parseTracePageSearch,
  type TraceMode,
  type TracePageSearch,
} from "@/lib/search/traces";
import type { EmbedTraceIssuesSnapshot } from "@/mocks/embed-dashboard-snapshot";
import { buildShowcaseTrace } from "@/mocks/generated/dataset";
import { ALL_SCORE_DEFINITIONS } from "@/mocks/generated/scores";
import { projectOfRef, STORY_PROFILES, storyProjectPayload } from "@/mocks/projects-data";
import meFixture from "../../fixtures/api/static/me.json";

export interface EmbedTraceContext {
  queryClient: QueryClient;
}

const rootRoute = createRootRouteWithContext<EmbedTraceContext>()({
  component: () => (
    <TooltipProvider>
      <div className="flex h-dvh w-screen flex-col overflow-hidden bg-background text-foreground">
        <Outlet />
      </div>
    </TooltipProvider>
  ),
  notFoundComponent: () => null,
});

const projectRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: "$org/$project",
  loader: async ({ context, params }) => {
    try {
      await context.queryClient.ensureQueryData(projectQuery(params.org, params.project));
    } catch (error) {
      if (problemOf(error)?.status === 404) {
        throw notFound();
      }
      throw error;
    }
  },
  component: EmbedProjectLayout,
});

function EmbedProjectLayout() {
  const { org, project } = projectRoute.useParams();
  const { data } = $api.useSuspenseQuery(
    "get",
    "/api/v1/projects/{project}",
    projectInit(org, project),
  );
  const ref = projectRef(org, project);
  return (
    <ProjectProvider value={{ org, project, ref, data }}>
      <ScoreDefinitionsProvider>
        <div className="relative flex min-h-0 flex-1 overflow-hidden">
          <main className="relative flex min-h-0 w-full flex-1 flex-col overflow-hidden bg-background">
            <Outlet />
          </main>
        </div>
      </ScoreDefinitionsProvider>
    </ProjectProvider>
  );
}

const traceRoute = createRoute({
  getParentRoute: () => projectRoute,
  path: "traces/$traceId",
  validateSearch: (search) => parseTracePageSearch(search),
  loader: async ({ context, params }) => {
    try {
      await context.queryClient.ensureQueryData(
        traceDetailQuery(params.org, params.project, params.traceId),
      );
    } catch (error) {
      if (problemOf(error)?.status === 404) {
        throw notFound();
      }
      throw error;
    }
  },
  component: EmbedTracePage,
});

function withoutSpan(search: TracePageSearch): TracePageSearch {
  const { span: _span, ...rest } = search;
  return rest;
}

function withMode(search: TracePageSearch, mode: TraceMode): TracePageSearch {
  const { mode: _mode, ...rest } = search;
  return mode === "tree" ? rest : { ...rest, mode };
}

function renderEmbedTraceActions({ selectedRow }: TraceActionContext) {
  const block = () => {
    notifyEmbedBlocked();
  };
  return (
    <>
      <Button type="button" variant="outline" size="xs" onClick={block}>
        Run evaluator
      </Button>
      <Button type="button" variant="outline" size="xs" onClick={block}>
        Add to dataset
      </Button>
      {selectedRow?.span.span_kind === "llm" ? (
        <Button type="button" variant="outline" size="sm" onClick={block}>
          Open in playground
        </Button>
      ) : null}
      <Button type="button" variant="outline" size="xs" onClick={block}>
        Add to queue
      </Button>
    </>
  );
}

function EmbedTracePage() {
  const { traceId } = traceRoute.useParams();
  const search = traceRoute.useSearch();
  const navigate = traceRoute.useNavigate();
  return (
    <div className="relative h-full min-h-0 flex-1">
      <div className="absolute inset-0 flex min-h-0 flex-col">
        <TraceViewCore
          traceId={traceId}
          spanId={search.span}
          mode={search.mode}
          metricOrder={metricOrderOf(search.metrics)}
          hideHeader={search.focus === "transcript" || search.focus === "tree"}
          initialCollapsed={search.collapse?.split(",")}
          initialSpanTab={search.tab}
          renderActions={renderEmbedTraceActions}
          onModeChange={(next) => {
            void navigate({
              search: (prev) => withMode(prev, next),
              replace: true,
            });
          }}
          onSelectSpan={(spanId) => {
            void navigate({
              search: (prev) => ({ ...prev, span: spanId }),
              replace: true,
            });
          }}
          onShowSummary={() => {
            void navigate({
              search: (prev) => withoutSpan(prev),
              replace: true,
            });
          }}
        />
      </div>
    </div>
  );
}

const routeTree = rootRoute.addChildren([projectRoute.addChildren([traceRoute])]);

export function createEmbedTraceRouter(options: {
  queryClient: QueryClient;
  history?: RouterHistory;
}) {
  return createRouter({
    routeTree,
    context: { queryClient: options.queryClient },
    history: options.history,
    defaultPreload: false,
  });
}

export function seedInitialShowcase(
  queryClient: QueryClient,
  url: URL,
  now: number,
  issues?: EmbedTraceIssuesSnapshot,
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
      if (issues) {
        const traceIssues = issues.byTrace[`${storyProject.story}:${id}`] ?? [];
        queryClient.setQueryData(traceIssuesQuery(org, project, id).queryKey, traceIssues);
        const period = occurrenceWindow(now);
        for (const { issue } of traceIssues) {
          const occurrences = issues.occurrences[issue.id];
          if (occurrences) {
            queryClient.setQueryData(
              issueOccurrencesQuery(org, project, issue.id, period).queryKey,
              occurrences,
            );
          }
        }
      }
    }
  }
}

export function EmbedTraceApp({
  queryClient,
  router,
}: {
  queryClient: QueryClient;
  router: ReturnType<typeof createEmbedTraceRouter>;
}) {
  return (
    <QueryClientProvider client={queryClient}>
      <ThemeProvider>
        <RouterProvider router={router} />
      </ThemeProvider>
    </QueryClientProvider>
  );
}
