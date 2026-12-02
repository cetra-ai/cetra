import { useQuery, useQueryClient } from "@tanstack/react-query";
import { useVirtualizer } from "@tanstack/react-virtual";
import { ChevronDown, ChevronRight, Maximize2 } from "lucide-react";
import { useEffect, useMemo, useRef, useState } from "react";
import { spanDetailQuery } from "@/api/queries";
import type { Schema } from "@/api/types";
import { KindIcon } from "@/components/kind-icon";
import { MessageView } from "@/components/payload/message-view";
import { ToolCallLine } from "@/components/payload/tool-call-line";
import { useProject } from "@/components/shell/project-context";
import { TreeToolbar } from "@/components/trace/tree-toolbar";
import { Button } from "@/components/ui/button";
import { Skeleton } from "@/components/ui/skeleton";
import { cn } from "@/lib/cn";
import { formatCost, formatDuration, formatTokens } from "@/lib/format";
import type { TraceMode } from "@/lib/search/traces";
import { foldedMessage, matchToolSpans, toolArguments, toolLinks } from "@/lib/tool-calls";
import {
  freshInput,
  messageText,
  payloadMessages,
  type TranscriptItem,
  transcriptSpans,
} from "@/lib/transcript";

const PAGE = 50;
const CONCURRENCY = 4;
/** A block must rest under the pointer this long before its span detail is prefetched. */
const HOVER_PREFETCH_MS = 100;
const OVERSCAN = 6;

function rowEstimate(row: Row | undefined): number {
  return row?.kind === "section" ? 24 : 72;
}

type TurnItem = Extract<TranscriptItem, { kind: "turn" }>;
type SectionItem = Extract<TranscriptItem, { kind: "section" }>;

type Row =
  | { kind: "section"; item: SectionItem; key: string }
  | { kind: "turn"; item: TurnItem; previousLlmId?: string; key: string }
  | { kind: "more"; key: "more" };

export function TranscriptView({
  traceId,
  spans,
  selectedSpanId,
  onSelectSpan,
  mode,
  onMode,
  wide,
  onWide,
}: {
  traceId: string;
  spans: readonly Schema<"TreeSpan">[];
  selectedSpanId?: string;
  onSelectSpan: (spanId: string) => void;
  mode: TraceMode;
  onMode: (mode: TraceMode) => void;
  /** Full width: the transcript is shown alone, without the side pane. */
  wide: boolean;
  onWide: (on: boolean) => void;
}) {
  const items = useMemo(() => transcriptSpans(spans), [spans]);
  const [collapsed, setCollapsed] = useState<ReadonlySet<string>>(() => new Set());
  const [cap, setCap] = useState(PAGE);
  const rows = useMemo(() => visibleRows(items, collapsed, cap), [items, collapsed, cap]);
  const scrollRef = useRef<HTMLDivElement>(null);
  const virtualizer = useVirtualizer({
    count: rows.length,
    getScrollElement: () => scrollRef.current,
    estimateSize: (index) => rowEstimate(rows[index]),
    measureElement: (element) => {
      const height = element.getBoundingClientRect().height;
      const index = Number(element.getAttribute("data-index"));
      return height > 0 ? height : rowEstimate(rows[index]);
    },
    overscan: OVERSCAN,
  });
  const visibleIds = [
    ...new Set(
      virtualizer
        .getVirtualItems()
        .map((item) => rows[item.index])
        .flatMap((row) =>
          row?.kind === "turn"
            ? [...(row.previousLlmId ? [row.previousLlmId] : []), row.item.span.span.span_id]
            : [],
        ),
    ),
  ];
  useDetailLoader(traceId, visibleIds);
  const selectedIndex = useMemo(
    () =>
      selectedSpanId === undefined
        ? -1
        : rows.findIndex(
            (row) => row.kind === "turn" && row.item.span.span.span_id === selectedSpanId,
          ),
    [rows, selectedSpanId],
  );
  useEffect(() => {
    if (selectedIndex >= 0) virtualizer.scrollToIndex(selectedIndex, { align: "auto" });
  }, [selectedIndex, virtualizer]);

  return (
    <section aria-label="Transcript" className="flex min-h-0 flex-1 flex-col">
      <TreeToolbar
        mode={mode}
        onMode={onMode}
        end={
          <Button
            type="button"
            size="xs"
            variant={wide ? "secondary" : "ghost"}
            aria-pressed={wide}
            onClick={() => onWide(!wide)}
          >
            <Maximize2 />
            Full width
          </Button>
        }
      />
      {items.length === 0 ? (
        <p className="p-3 text-caption text-muted-foreground">
          No LLM or tool calls in this trace. Switch to Tree.
        </p>
      ) : (
        <div
          ref={scrollRef}
          data-scroll-container
          className="relative min-h-0 flex-1 overflow-auto"
        >
          <div className="relative w-full" style={{ height: virtualizer.getTotalSize() }}>
            {virtualizer.getVirtualItems().map((item) => {
              const row = rows[item.index];
              if (!row) return null;
              return (
                <div
                  key={row.key}
                  data-index={item.index}
                  ref={virtualizer.measureElement}
                  className="absolute top-0 left-0 w-full min-w-0"
                  style={{ transform: `translateY(${item.start}px)` }}
                >
                  {row.kind === "section" ? (
                    <SectionRow
                      item={row.item}
                      collapsed={collapsed.has(row.item.span.span.span_id)}
                      onToggle={() => toggle(setCollapsed, row.item.span.span.span_id)}
                    />
                  ) : null}
                  {row.kind === "turn" ? (
                    <TurnRow
                      traceId={traceId}
                      item={row.item}
                      previousLlmId={row.previousLlmId}
                      hasPrevTurn={rows[item.index - 1]?.kind === "turn"}
                      hasNextTurn={rows[item.index + 1]?.kind === "turn"}
                      selected={row.item.span.span.span_id === selectedSpanId}
                      onSelect={() => onSelectSpan(row.item.span.span.span_id)}
                      spans={spans}
                    />
                  ) : null}
                  {row.kind === "more" ? (
                    <div className="mx-auto w-full max-w-[820px] px-4 py-2">
                      <Button
                        type="button"
                        variant="outline"
                        size="xs"
                        onClick={() => setCap((current) => current + PAGE)}
                      >
                        Load more
                      </Button>
                    </div>
                  ) : null}
                </div>
              );
            })}
          </div>
        </div>
      )}
    </section>
  );
}

function SectionRow({
  item,
  collapsed,
  onToggle,
}: {
  item: SectionItem;
  collapsed: boolean;
  onToggle: () => void;
}) {
  return (
    <div className="mx-auto w-full max-w-[820px] px-4 pt-2 pb-0.5">
      <button
        type="button"
        aria-expanded={!collapsed}
        className="flex h-6 w-full items-center gap-1.5 text-left text-caption font-medium text-muted-foreground transition-colors hover:text-foreground"
        style={{ paddingLeft: item.depth * 12 }}
        onClick={onToggle}
      >
        {collapsed ? <ChevronRight className="size-3" /> : <ChevronDown className="size-3" />}
        <KindIcon kind={item.span.span.span_kind} />
        <span className="min-w-0 truncate">{item.span.span.name}</span>
      </button>
    </div>
  );
}

function TurnRow({
  traceId,
  item,
  previousLlmId,
  hasPrevTurn,
  hasNextTurn,
  selected,
  onSelect,
  spans,
}: {
  traceId: string;
  item: TurnItem;
  previousLlmId?: string;
  hasPrevTurn: boolean;
  hasNextTurn: boolean;
  selected: boolean;
  onSelect: () => void;
  spans: readonly Schema<"TreeSpan">[];
}) {
  const { org, project, ref } = useProject();
  const client = useQueryClient();
  const hoverTimer = useRef<number | undefined>(undefined);
  useEffect(() => () => window.clearTimeout(hoverTimer.current), []);
  const span = item.span.span;
  const isTool = span.span_kind === "tool";
  const showSeparateModel = span.model !== undefined && span.name !== span.model;
  const detail = useQuery({
    ...spanDetailQuery(org, project, traceId, span.span_id),
    enabled: false,
  });
  const previous = useQuery({
    ...spanDetailQuery(org, project, traceId, previousLlmId ?? span.span_id),
    enabled: false,
  });
  const loaded = detail.data;
  return (
    // The whole turn selects its span; the header button is the keyboard path. Clicks on
    // controls inside the turn, and clicks that end a text selection, are left alone.
    // biome-ignore lint/a11y/noStaticElementInteractions: the header button is the keyboard equivalent.
    // biome-ignore lint/a11y/useKeyWithClickEvents: the header button is the keyboard equivalent.
    <div
      data-turn={span.span_id}
      aria-current={selected ? "true" : undefined}
      className={cn(
        "min-w-0 cursor-pointer px-4 transition-colors",
        selected ? "bg-selection shadow-[inset_2px_0_0_var(--primary)]" : "hover:bg-row-hover",
      )}
      onClick={(event) => {
        const target = event.target as HTMLElement;
        if (target.closest("button, a, input, textarea, select, [role='button'], [role='tab']")) {
          return;
        }
        if ((window.getSelection()?.toString() ?? "").length > 0) {
          return;
        }
        onSelect();
      }}
      onPointerEnter={() => {
        window.clearTimeout(hoverTimer.current);
        hoverTimer.current = window.setTimeout(() => {
          void client.prefetchQuery(spanDetailQuery(org, project, traceId, span.span_id));
        }, HOVER_PREFETCH_MS);
      }}
      onPointerLeave={() => {
        window.clearTimeout(hoverTimer.current);
      }}
    >
      <div className="mx-auto grid w-full max-w-[820px] grid-cols-[24px_minmax(0,1fr)] gap-2.5">
        <div aria-hidden="true" className="relative flex flex-col items-center">
          <span
            className={cn(
              "w-px shrink-0",
              isTool ? "h-[11px]" : "h-2.5",
              hasPrevTurn ? "bg-border/80" : "bg-transparent",
            )}
          />
          <span
            className={cn(
              "flex size-[22px] shrink-0 items-center justify-center rounded-md border",
              railBadgeStyle(span.span_kind),
            )}
          >
            <KindIcon kind={span.span_kind} />
          </span>
          {hasNextTurn ? <span className="w-px flex-1 bg-border/80" /> : null}
        </div>
        <div className={cn("flex min-w-0 flex-1 flex-col gap-2", isTool ? "py-1.5" : "py-2.5")}>
          {isTool ? (
            <>
              <div className="rounded-lg border border-border/65 bg-surface/65 px-2.5 py-1.5 transition-colors hover:border-border hover:bg-card">
                <ToolCallLine
                  name={span.name}
                  durationNs={span.duration_ns}
                  error={span.status === "error" ? span.status_message || "Failed" : undefined}
                  args={
                    loaded ? { value: toolArguments(loaded.input?.value, span.name) } : undefined
                  }
                  result={loaded?.output !== undefined ? { value: loaded.output.value } : undefined}
                  onClick={onSelect}
                />
              </div>
              {detail.isError ? <p className="text-caption">Could not load this span</p> : null}
            </>
          ) : (
            <>
              <button
                type="button"
                className="flex min-h-[22px] w-full flex-wrap items-center gap-2 text-left text-caption"
                onClick={onSelect}
              >
                <span className="min-w-0 truncate text-body font-semibold text-foreground">
                  {showSeparateModel ? span.name : (span.model ?? span.name)}
                </span>
                {showSeparateModel ? (
                  <span className="shrink-0 rounded border border-border/60 bg-foreground/[0.04] px-1.5 py-px font-mono text-caption text-muted-foreground">
                    {span.model}
                  </span>
                ) : null}
                <span className="ml-auto flex shrink-0 items-center gap-2 font-mono text-caption text-muted-foreground">
                  <span className="num">{formatDuration(span.duration_ns)}</span>
                  {span.total_tokens !== undefined ? (
                    <span className="num">{formatTokens(span.total_tokens)}</span>
                  ) : null}
                  {span.cost_total !== undefined ? (
                    <span className="num">{formatCost(span.cost_total)}</span>
                  ) : null}
                </span>
              </button>
              {detail.isError ? (
                <p className="text-caption">Could not load this span</p>
              ) : !loaded ||
                (span.span_kind === "llm" && previousLlmId !== undefined && previous.isPending) ? (
                <Skeleton className="h-4 w-2/3" />
              ) : (
                <>
                  {previousLlmId !== undefined && previous.isError ? (
                    <p className="text-caption text-muted-foreground">
                      Earlier context could not be loaded
                    </p>
                  ) : null}
                  <LlmTurn
                    detail={loaded}
                    previous={previousLlmId !== undefined ? previous.data : undefined}
                    projectRef={ref}
                    llm={span}
                    spans={spans}
                  />
                </>
              )}
            </>
          )}
        </div>
      </div>
    </div>
  );
}

function railBadgeStyle(kind: Schema<"SpanKind">): string {
  if (kind === "llm") return "border-kind-llm/30 bg-kind-llm/15";
  if (kind === "tool") return "border-kind-tool/30 bg-kind-tool/15";
  return "border-border bg-surface";
}

function LlmTurn({
  detail,
  previous,
  projectRef,
  llm,
  spans,
}: {
  detail: Schema<"SpanDetail">;
  previous: Schema<"SpanDetail"> | undefined;
  projectRef: string;
  llm: Schema<"SpanSummary">;
  spans: readonly Schema<"TreeSpan">[];
}) {
  // Matching scans the whole tree, so it runs once per loaded detail, not on every render.
  const { input, output, links } = useMemo(() => {
    const seen = previous
      ? [...payloadMessages(previous.input), ...payloadMessages(previous.output)]
      : undefined;
    // All the input matches tool spans, so a call shown on an earlier turn still gets its duration.
    const inputAll = payloadMessages(detail.input);
    const input = freshInput(seen, inputAll);
    const output = payloadMessages(detail.output);
    const links = toolLinks(
      [...input, ...output],
      seen ?? [],
      matchToolSpans(llm, spans, inputAll, output),
    );
    return { input, output, links };
  }, [detail, previous, llm, spans]);
  return (
    <div className="flex min-w-0 flex-col gap-2.5">
      {input
        .filter((message) => !foldedMessage(message, links))
        .map((message) => (
          <MessageView
            key={messageKey(message, "in")}
            message={message}
            projectRef={projectRef}
            links={links}
            variant="thread"
          />
        ))}
      {output
        .filter((message) => !foldedMessage(message, links))
        .map((message) => (
          <MessageView
            key={messageKey(message, "out")}
            message={message}
            projectRef={projectRef}
            links={links}
            variant="thread"
          />
        ))}
    </div>
  );
}

function useDetailLoader(traceId: string, visibleIds: readonly string[]) {
  const { org, project } = useProject();
  const client = useQueryClient();
  const inflight = useRef(new Set<string>());
  const [tick, setTick] = useState(0);

  useEffect(() => {
    // `tick` changes when a prefetch settles, which frees a concurrency slot.
    void tick;
    const room = CONCURRENCY - inflight.current.size;
    if (room <= 0) return;
    const next: string[] = [];
    for (const id of visibleIds) {
      if (next.length >= room) break;
      if (inflight.current.has(id)) continue;
      const state = client.getQueryState(spanDetailQuery(org, project, traceId, id).queryKey);
      if (
        state?.status === "success" ||
        state?.status === "error" ||
        state?.fetchStatus === "fetching"
      ) {
        continue;
      }
      next.push(id);
    }
    for (const id of next) {
      inflight.current.add(id);
      // A finished prefetch frees a slot. prefetchQuery swallows cancellation.
      void client.prefetchQuery(spanDetailQuery(org, project, traceId, id)).finally(() => {
        inflight.current.delete(id);
        setTick((current) => current + 1);
      });
    }
  }, [client, org, project, traceId, tick, visibleIds]);
}

const messageCounts = new WeakMap<Schema<"Message">, string>();
let messageCount = 0;

function messageKey(message: Schema<"Message">, side: string): string {
  const cached = messageCounts.get(message);
  if (cached) return cached;
  messageCount += 1;
  const key = `${side}:${message.role}:${messageText(message)}:${messageCount}`;
  messageCounts.set(message, key);
  return key;
}

function visibleRows(
  items: readonly TranscriptItem[],
  collapsed: ReadonlySet<string>,
  cap: number,
): Row[] {
  const rows: Row[] = [];
  let hiddenDepth: number | null = null;
  let turnIndex = 0;
  let previousLlmId: string | undefined;
  let more = false;
  for (const item of items) {
    if (item.kind === "section") {
      if (hiddenDepth !== null && item.depth <= hiddenDepth) hiddenDepth = null;
      if (hiddenDepth !== null) continue;
      rows.push({ kind: "section", item, key: item.span.span.span_id });
      if (collapsed.has(item.span.span.span_id)) hiddenDepth = item.depth;
      continue;
    }
    const ordinal = turnIndex;
    turnIndex += 1;
    const spanId = item.span.span.span_id;
    const llm = item.span.span.span_kind === "llm";
    if (hiddenDepth !== null) {
      if (llm) previousLlmId = spanId;
      continue;
    }
    if (ordinal >= cap) {
      more = true;
      if (llm) previousLlmId = spanId;
      continue;
    }
    rows.push({
      kind: "turn",
      item,
      key: spanId,
      ...(llm && previousLlmId ? { previousLlmId } : {}),
    });
    if (llm) previousLlmId = spanId;
  }
  if (more) rows.push({ kind: "more", key: "more" });
  return rows;
}

function toggle(
  setCollapsed: (update: (current: ReadonlySet<string>) => ReadonlySet<string>) => void,
  spanId: string,
) {
  setCollapsed((current) => {
    const next = new Set(current);
    if (next.has(spanId)) next.delete(spanId);
    else next.add(spanId);
    return next;
  });
}
