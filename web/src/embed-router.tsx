import type { QueryClient } from "@tanstack/react-query";
import {
  createRootRouteWithContext,
  createRoute,
  createRouter,
  notFound,
  Outlet,
} from "@tanstack/react-router";
import { type ComponentType, lazy, Suspense } from "react";
import { $api } from "@/api/client";
import { problemOf } from "@/api/problem";
import { projectRef } from "@/api/project-ref";
import { projectInit, projectQuery, traceDetailQuery } from "@/api/queries";
import {
  getLoadedDashboardView,
  LazyDashboardView,
  loadDashboardView,
} from "@/components/dashboard/lazy-dashboard-view";
import { ScoreDefinitionsProvider } from "@/components/score-badge";
import { ProjectProvider, useProject } from "@/components/shell/project-context";
import { TooltipProvider } from "@/components/ui/tooltip";
import { parseDashboardSearch } from "@/lib/search/dashboard";
import {
  metricOrderOf,
  parseTracePageSearch,
  type TraceMode,
  type TracePageSearch,
} from "@/lib/search/traces";

type TraceViewComponent = ComponentType<
  Parameters<typeof import("@/components/trace/trace-view").TraceView>[0]
>;

let loadedTraceView: TraceViewComponent | null = null;
let pendingTraceLoad: Promise<TraceViewComponent> | null = null;

function loadTraceView(): Promise<TraceViewComponent> {
  if (loadedTraceView) {
    return Promise.resolve(loadedTraceView);
  }
  if (!pendingTraceLoad) {
    pendingTraceLoad = import("@/components/trace/trace-view").then((mod) => {
      loadedTraceView = mod.TraceView;
      return mod.TraceView;
    });
  }
  return pendingTraceLoad;
}

const LazyTraceView = lazy(async () => ({ default: await loadTraceView() }));

export interface EmbedRouterContext {
  queryClient: QueryClient;
}

const rootRoute = createRootRouteWithContext<EmbedRouterContext>()({
  component: () => (
    <TooltipProvider>
      <div className="flex h-dvh w-screen flex-col overflow-hidden bg-background text-foreground">
        <Outlet />
      </div>
    </TooltipProvider>
  ),
  notFoundComponent: () => null,
});

const orgRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: "$org",
  component: () => <Outlet />,
});

const projectRoute = createRoute({
  getParentRoute: () => orgRoute,
  path: "$project",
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
      await Promise.all([
        loadTraceView(),
        context.queryClient.ensureQueryData(
          traceDetailQuery(params.org, params.project, params.traceId),
        ),
      ]);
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

function EmbedTracePage() {
  const { traceId } = traceRoute.useParams();
  const search = traceRoute.useSearch();
  const navigate = traceRoute.useNavigate();
  const Trace = loadedTraceView;
  const props = {
    traceId,
    spanId: search.span,
    mode: search.mode,
    metricOrder: metricOrderOf(search.metrics),
    hideHeader: search.focus === "transcript" || search.focus === "tree",
    initialCollapsed: search.collapse?.split(","),
    initialSpanTab: search.tab,
    onModeChange: (next: TraceMode) => {
      void navigate({
        search: (prev) => withMode(prev, next),
        replace: true,
      });
    },
    onSelectSpan: (spanId: string) => {
      void navigate({
        search: (prev) => ({ ...prev, span: spanId }),
        replace: true,
      });
    },
    onShowSummary: () => {
      void navigate({
        search: (prev) => withoutSpan(prev),
        replace: true,
      });
    },
  };
  return (
    <div className="relative h-full min-h-0 flex-1">
      <div className="absolute inset-0 flex min-h-0 flex-col">
        {Trace ? (
          <Trace {...props} />
        ) : (
          <Suspense fallback={null}>
            <LazyTraceView {...props} />
          </Suspense>
        )}
      </div>
    </div>
  );
}

const dashboardRoute = createRoute({
  getParentRoute: () => projectRoute,
  path: "dashboard/$dashboardId",
  validateSearch: (search) => parseDashboardSearch(search),
  loader: async () => {
    await loadDashboardView();
  },
  component: EmbedDashboardPage,
});

function EmbedDashboardPage() {
  const { org, project } = useProject();
  const { dashboardId } = dashboardRoute.useParams();
  const search = dashboardRoute.useSearch();
  const Loaded = getLoadedDashboardView();
  const key = `${org}/${project}/${dashboardId}`;
  return Loaded ? (
    <Loaded key={key} search={search} dashboardId={dashboardId} active />
  ) : (
    <Suspense fallback={null}>
      <LazyDashboardView key={key} search={search} dashboardId={dashboardId} active />
    </Suspense>
  );
}

const routeTree = rootRoute.addChildren([
  orgRoute.addChildren([projectRoute.addChildren([traceRoute, dashboardRoute])]),
]);

/**
 * Kicks off the lazy view chunk for the initial embed route before router mount so chunk fetch
 * overlaps with React root creation and cache seeding.
 */
export function preloadEmbedRoute(pathname: string): void {
  const parts = pathname.split("/").filter(Boolean);
  const section = parts[2];
  if (section === "traces") {
    void loadTraceView();
  } else if (section === "dashboard") {
    void loadDashboardView();
  }
}

/**
 * Minimal TanStack Router for `embed.html` (trace & dashboard previews only): skips `routeTree.gen.ts`,
 * the 50+ non-embed routes, sidebars, auth, settings, and assistant drawer so Hero previews ship
 * a fraction of the JS and zero unused preloads.
 */
export function createEmbedRouter(context: EmbedRouterContext) {
  return createRouter({
    routeTree,
    context,
    defaultPreload: false,
  });
}
