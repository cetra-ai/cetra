import { useQuery } from "@tanstack/react-query";
import { createFileRoute, Link, notFound } from "@tanstack/react-router";
import { ChevronLeft } from "lucide-react";
import { problemOf } from "@/api/problem";
import { spanDetailQuery, traceDetailQuery } from "@/api/queries";
import { useProject } from "@/components/shell/project-context";
import { ChatTab } from "@/components/trace/chat-tab";
import { TraceView } from "@/components/trace/trace-view";
import { Skeleton } from "@/components/ui/skeleton";
import { isEmbedMode } from "@/lib/embed";
import { useListReturn } from "@/lib/list-return";
import {
  metricOrderOf,
  parseTracePageSearch,
  parseTracesSearch,
  type TraceMode,
  type TracePageSearch,
} from "@/lib/search/traces";

export const Route = createFileRoute("/$org/$project/traces/$traceId")({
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
  component: TracePage,
});

function TracePage() {
  const { traceId } = Route.useParams();
  const search = Route.useSearch();
  const navigate = Route.useNavigate();
  const { org, project } = useProject();
  const ret = useListReturn("traces");
  const embed = isEmbedMode();

  if (embed && search.focus === "chat" && search.span !== undefined) {
    return <FocusedSpanChat traceId={traceId} spanId={search.span} />;
  }

  return (
    <div className="relative h-full min-h-0 flex-1">
      <div className="absolute inset-0 flex min-h-0 flex-col">
        <TraceView
          traceId={traceId}
          spanId={search.span}
          mode={search.mode}
          metricOrder={metricOrderOf(search.metrics)}
          hideHeader={embed && (search.focus === "transcript" || search.focus === "tree")}
          initialCollapsed={search.collapse?.split(",")}
          initialSpanTab={search.tab}
          backLink={
            embed ? undefined : (
              <>
                <Link
                  to="/$org/$project/traces"
                  params={{ org, project }}
                  search={parseTracesSearch(ret?.search ?? {})}
                  state={(current) => ({
                    ...current,
                    listRestore: ret
                      ? {
                          anchorId: ret.anchorId,
                          anchorOffset: ret.anchorOffset,
                          openedId: ret.openedId,
                        }
                      : undefined,
                  })}
                  aria-label="Back to traces"
                  className="focus-ring -ml-1 inline-flex items-center gap-0.5 rounded-sm px-1 text-body text-muted-foreground hover:bg-row-hover hover:text-foreground"
                >
                  <ChevronLeft aria-hidden="true" className="size-3.5" />
                  Traces
                </Link>
                <span aria-hidden="true" className="text-muted-foreground/60">
                  /
                </span>
              </>
            )
          }
          onModeChange={(next) => {
            void navigate({
              to: "/$org/$project/traces/$traceId",
              search: (prev) => withMode(prev, next),
              replace: true,
            });
          }}
          onSelectSpan={(spanId) => {
            void navigate({
              to: "/$org/$project/traces/$traceId",
              search: (prev) => ({ ...prev, span: spanId }),
              replace: true,
            });
          }}
          onShowSummary={() => {
            void navigate({
              to: "/$org/$project/traces/$traceId",
              search: (prev) => withoutSpan(prev),
              replace: true,
            });
          }}
        />
      </div>
    </div>
  );
}

function FocusedSpanChat({ traceId, spanId }: { traceId: string; spanId: string }) {
  const { org, project } = useProject();
  const trace = useQuery(traceDetailQuery(org, project, traceId));
  const span = useQuery(spanDetailQuery(org, project, traceId, spanId));

  if (span.isPending || trace.isPending) {
    return (
      <div className="flex flex-col gap-2 p-3">
        <Skeleton className="h-4 w-2/3" />
        <Skeleton className="h-20 w-full" />
      </div>
    );
  }
  if (span.isError || trace.isError || !span.data || !trace.data) {
    return <p className="p-3 text-body">Could not load this span</p>;
  }
  return (
    <div className="h-full min-h-0 flex-1 overflow-auto p-3">
      <ChatTab span={span.data} spans={trace.data.spans} />
    </div>
  );
}

function withoutSpan(search: TracePageSearch): TracePageSearch {
  const { span: _span, ...rest } = search;
  return rest;
}

function withMode(search: TracePageSearch, mode: TraceMode): TracePageSearch {
  const { mode: _mode, ...rest } = search;
  return mode === "tree" ? rest : { ...rest, mode };
}
