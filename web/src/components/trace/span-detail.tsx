import { keepPreviousData, useQuery } from "@tanstack/react-query";
import { lazy, Suspense, useState } from "react";
import { problemOf } from "@/api/problem";
import { spanDetailQuery } from "@/api/queries";
import type { Schema } from "@/api/types";
import { useProject } from "@/components/shell/project-context";
import { AttributesTab } from "@/components/trace/attributes-tab";
import { ChatTab } from "@/components/trace/chat-tab";
import { IoTab } from "@/components/trace/io-tab";
import { ScoresTab } from "@/components/trace/scores-tab";
import { type HeaderSpan, SpanHeader } from "@/components/trace/span-header";
import { Skeleton } from "@/components/ui/skeleton";
import { Tabs, TabsContent, TabsList, TabsTrigger } from "@/components/ui/tabs";
import { TooltipProvider } from "@/components/ui/tooltip";
import { cn } from "@/lib/cn";
import { isEmbedMode } from "@/lib/embed";
import { SPAN_TABS, type SpanTab } from "@/lib/search/traces";
import { useDelayedFlag } from "@/lib/use-delayed-flag";
import { STORAGE_PREFIX } from "@/product";

const LazyAnnotateTab = lazy(async () => ({
  default: (await import("@/components/trace/annotate-tab")).AnnotateTab,
}));

const TAB_KEY = `${STORAGE_PREFIX}span-tab`;

export function SpanDetail({
  traceId,
  spanId,
  summary,
  detached = false,
  onAddFilter,
  spans,
  initialTab,
}: {
  traceId: string;
  spanId: string;
  /** The selected tree row's span. The header shows it while the detail of a new span loads. */
  summary?: Schema<"SpanSummary">;
  detached?: boolean;
  onAddFilter?: (conjunct: string) => void;
  /** The trace's tree: a tool call's duration comes from its tool span. */
  spans?: readonly Schema<"TreeSpan">[];
  /** The tab to open on (an embed's `tab`); the stored choice when missing. */
  initialTab?: SpanTab;
}) {
  const { org, project } = useProject();
  // The previous span's body stays on screen while the next one loads, so switching does not flash.
  const span = useQuery({
    ...spanDetailQuery(org, project, traceId, spanId),
    placeholderData: keepPreviousData,
  });
  const placeholder = span.isPlaceholderData;
  const slow = useDelayedFlag(placeholder);
  const [choice, setChoice] = useState(() => initialTab ?? readStoredTab());
  function select(value: string) {
    if (!isSpanTab(value)) return;
    setChoice(value);
    if (!isEmbedMode()) {
      try {
        localStorage.setItem(TAB_KEY, value);
      } catch {
        // Blocked storage: the tab choice stays in component state.
      }
    }
  }

  if (span.isPending) {
    return (
      <section aria-label="Loading span" aria-busy="true" className="flex min-h-0 flex-1 flex-col">
        {summary?.span_id === spanId ? <SpanHeader span={summary} detached={detached} /> : null}
        {/* The skeleton waits before it shows (`.skeleton`), so a quick load does not flash. */}
        <div className="flex flex-col gap-2 p-3">
          <Skeleton className="h-4 w-2/3" />
          <Skeleton className="h-4 w-full" />
          <Skeleton className="h-4 w-1/2" />
        </div>
      </section>
    );
  }
  if (span.isError) {
    return (
      <p className="p-3 text-body">{problemOf(span.error)?.title ?? "Could not load this span"}</p>
    );
  }

  const detail = span.data;
  // While the detail is a placeholder the header shows the selected span's summary, never the previous span.
  const headerSpan: HeaderSpan | undefined = placeholder
    ? summary?.span_id === spanId
      ? summary
      : undefined
    : detail;
  const messages = hasMessages(detail);
  const tab = activeTab(choice, messages);
  return (
    <TooltipProvider>
      <section aria-label="Span" className="relative flex min-h-0 flex-1 flex-col">
        {slow ? (
          <div
            role="progressbar"
            aria-label="Loading span"
            className="absolute inset-x-0 top-0 z-10 h-0.5 animate-pulse bg-primary/60"
          />
        ) : null}
        {headerSpan ? <SpanHeader span={headerSpan} detached={detached} /> : null}
        <Tabs
          value={tab}
          onValueChange={select}
          className={cn("min-h-0 flex-1 gap-0 transition-opacity", slow && "opacity-60")}
        >
          <TabsList variant="line" className="h-9 w-full justify-start gap-3 border-b px-4">
            {messages ? (
              <TabsTrigger value="chat" className="text-body">
                Chat
              </TabsTrigger>
            ) : null}
            <TabsTrigger value="io" className="text-body">
              Input / Output
            </TabsTrigger>
            <TabsTrigger value="attributes" className="text-body">
              Attributes
            </TabsTrigger>
            <TabsTrigger value="scores" className="text-body">
              Scores
            </TabsTrigger>
            <TabsTrigger value="annotate" className="text-body">
              Annotate
            </TabsTrigger>
          </TabsList>
          {messages ? (
            <TabsContent value="chat" className="min-h-0 overflow-auto px-4 pb-4 pt-3">
              <div key={`${detail.span_id}:${tab}`} className="detail-swap">
                <ChatTab span={detail} spans={spans} />
              </div>
            </TabsContent>
          ) : null}
          <TabsContent value="io" className="min-h-0 overflow-auto px-4 pb-4 pt-3">
            <div key={`${detail.span_id}:${tab}`} className="detail-swap">
              <IoTab span={detail} />
            </div>
          </TabsContent>
          <TabsContent value="attributes" className="min-h-0 overflow-auto px-4 pb-4 pt-3">
            <div key={`${detail.span_id}:${tab}`} className="detail-swap">
              <AttributesTab span={detail} onAddFilter={onAddFilter} />
            </div>
          </TabsContent>
          <TabsContent value="scores" className="min-h-0 overflow-auto px-4 pb-4 pt-3">
            <div key={`${detail.span_id}:${tab}`} className="detail-swap">
              <ScoresTab traceId={traceId} spanId={spanId} />
            </div>
          </TabsContent>
          <TabsContent value="annotate" className="min-h-0 overflow-auto px-4 pb-4 pt-3">
            <div key={`${detail.span_id}:${tab}`} className="detail-swap">
              <Suspense fallback={null}>
                <LazyAnnotateTab traceId={traceId} spanId={spanId} />
              </Suspense>
            </div>
          </TabsContent>
        </Tabs>
      </section>
    </TooltipProvider>
  );
}

function hasMessages(span: Schema<"SpanDetail">): boolean {
  return span.input?.format === "messages" || span.output?.format === "messages";
}

function isSpanTab(value: string): value is SpanTab {
  return (SPAN_TABS as readonly string[]).includes(value);
}

function readStoredTab(): SpanTab | null {
  if (isEmbedMode()) {
    return null;
  }
  try {
    const stored = localStorage.getItem(TAB_KEY);
    return stored !== null && isSpanTab(stored) ? stored : null;
  } catch {
    return null;
  }
}

function activeTab(choice: SpanTab | null, messages: boolean): SpanTab {
  if (choice === "scores" || choice === "annotate" || choice === "attributes" || choice === "io") {
    return choice;
  }
  if (choice === "chat" && messages) return "chat";
  if (messages) return "chat";
  return "io";
}
