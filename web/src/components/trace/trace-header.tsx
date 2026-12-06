import { useQueryClient } from "@tanstack/react-query";
import { Link, useNavigate } from "@tanstack/react-router";
import {
  ChevronDown,
  ChevronUp,
  Clock,
  Coins,
  DollarSign,
  ListTree,
  SquareArrowOutUpRight,
  Timer,
  Trash2,
  X,
} from "lucide-react";
import { lazy, type ReactNode, Suspense, useRef, useState } from "react";
import { $api } from "@/api/client";
import { problemMessage } from "@/api/problem";
import { traceDetailQuery } from "@/api/queries";
import type { Schema } from "@/api/types";
import { QueuesChip } from "@/components/annotation-queues/queues-chip";
import { forgetTrace } from "@/components/command/recent-traces";
import { CopyButton } from "@/components/copy-button";
import { DisabledReason } from "@/components/disabled-reason";
import { IdText } from "@/components/id-text";
import { IssueChips } from "@/components/issues/issue-chips";
import { ScoreBadge } from "@/components/score-badge";
import { useProject } from "@/components/shell/project-context";
import { TimeText } from "@/components/time-text";
import { MetricChip } from "@/components/trace/metric-chip";
import { Badge } from "@/components/ui/badge";
import { Button, buttonVariants } from "@/components/ui/button";
import { Tooltip, TooltipContent, TooltipProvider, TooltipTrigger } from "@/components/ui/tooltip";
import { cn } from "@/lib/cn";
import { categoryClasses, environmentClasses } from "@/lib/colors";
import { invalidateProjectReads } from "@/lib/deletions";
import { isEmbedMode } from "@/lib/embed";
import { formatCost, formatDuration, formatTokens } from "@/lib/format";
import { type ListReturn, useBackState, useOnSessionPage } from "@/lib/list-return";
import { atLeast } from "@/lib/roles";
import type { TraceMode } from "@/lib/search/traces";
import type { StreamStatus } from "@/lib/sse";

const LazyConfirmDialog = lazy(async () => ({
  default: (await import("@/components/confirm-dialog")).ConfirmDialog,
}));

const LIVE_DOT: Record<StreamStatus, string> = {
  connecting: "bg-muted-foreground",
  open: "bg-status-ok",
  retrying: "bg-status-error",
  closed: "bg-muted-foreground",
};

export function TraceHeader({
  trace,
  spanId,
  mode,
  onClose,
  onPrevious,
  onNext,
  live,
  actions,
  layout,
  backLink,
  fullPageListReturn,
}: {
  trace: Schema<"TraceSummary">;
  spanId?: string;
  mode?: TraceMode;
  onClose?: () => void | Promise<void>;
  /** Opens the previous trace. The button is hidden when this is missing. */
  onPrevious?: () => void;
  /** Opens the next trace. The button is hidden when this is missing. */
  onNext?: () => void;
  live?: { status: StreamStatus; onStop: () => void };
  /** Buttons placed before the copy button. */
  actions?: ReactNode;
  /** Layout switcher, shown when the trace is open beside a list. */
  layout?: ReactNode;
  /** Shown before the trace name, e.g. the link back to the list on the full page. */
  backLink?: ReactNode;
  /** The list return the full-page link carries, read when the link is followed. */
  fullPageListReturn?: () => ListReturn | undefined;
}) {
  const { org, project, ref, data } = useProject();
  const search = pageSearch(spanId, mode);
  const href = traceHref(org, project, trace.trace_id, search);
  const navigate = useNavigate();
  const queryClient = useQueryClient();
  const [confirmOpen, setConfirmOpen] = useState(false);
  // Captured on click, before the navigation reads it, so the list can mark its own entry first.
  const fullPageReturn = useRef<ListReturn | undefined>(undefined);
  const deletion = $api.useMutation("post", "/api/v1/projects/{project}/deletions");
  const canDelete = atLeast(data.role, "admin");
  // The site's previews keep the name, status, actions, duration, cost, spans, tags and scores.
  const full = !isEmbedMode();
  const backState = useBackState("Trace");
  const onSessionPage = useOnSessionPage(trace.session_id ?? "");

  function deleteTrace() {
    deletion.mutate(
      {
        params: { path: { project: ref } },
        body: { kind: "trace_ids", trace_ids: [trace.trace_id] },
      },
      {
        onSuccess: async () => {
          setConfirmOpen(false);
          // Leave the trace first: a view still showing it would refetch a deleted trace.
          if (onClose) {
            await onClose();
          } else {
            await navigate({ to: "/$org/$project/traces", params: { org, project } });
          }
          forgetTrace(trace.trace_id);
          // Drop the cached detail so a view still mounted does not flash "Could not load this trace".
          queryClient.removeQueries({
            queryKey: traceDetailQuery(org, project, trace.trace_id).queryKey,
          });
          void invalidateProjectReads(queryClient);
        },
      },
    );
  }

  return (
    <TooltipProvider>
      <section
        aria-label="Trace"
        className="flex shrink-0 flex-col gap-1.5 border-b bg-background px-4 py-2.5"
      >
        {/* When the name and the actions don't fit on one line, the actions wrap below the name
            (and among themselves in a narrow column) instead of running past the edge; the name is
            truncated only when it doesn't fit on a line of its own. */}
        <div className="flex min-w-0 flex-wrap items-center gap-2">
          <div className="flex min-w-48 flex-auto items-center gap-2">
            {backLink}
            <span className="min-w-0 truncate text-title font-semibold select-text">
              {trace.name}
            </span>
            {trace.status === "ok" ? (
              <StatusPill className="bg-status-ok/12 text-status-ok">OK</StatusPill>
            ) : null}
            {trace.status === "error" ? (
              <StatusPill className="bg-status-error/12 text-status-error">Error</StatusPill>
            ) : null}
            {full ? <IdText value={trace.trace_id} kind="trace" /> : null}
          </div>
          <div className="ml-auto flex max-w-full flex-wrap items-center justify-end gap-1">
            {live ? (
              <span className="inline-flex items-center gap-1">
                <span role="status" className="inline-flex">
                  <span
                    aria-hidden="true"
                    className={cn("size-2 shrink-0 rounded-full", LIVE_DOT[live.status])}
                  />
                  <span className="sr-only">{live.status}</span>
                </span>
                <Badge variant="secondary" className="h-4 px-1.5 text-caption">
                  Live
                </Badge>
                <Button type="button" variant="ghost" size="xs" onClick={live.onStop}>
                  Stop
                </Button>
              </span>
            ) : null}
            {full ? (
              <DisabledReason
                reason={canDelete ? undefined : "Only project admins can delete traces"}
              >
                <Button
                  type="button"
                  variant="ghost"
                  size="icon-xs"
                  aria-label="Delete trace"
                  disabled={!canDelete}
                  onClick={() => {
                    deletion.reset();
                    setConfirmOpen(true);
                  }}
                >
                  <Trash2 />
                </Button>
              </DisabledReason>
            ) : null}
            {actions}
            {layout}
            {full ? <CopyButton value={href} label="link" /> : null}
            {onClose ? (
              <Link
                to="/$org/$project/traces/$traceId"
                params={{ org, project, traceId: trace.trace_id }}
                search={search}
                onClick={() => {
                  fullPageReturn.current = fullPageListReturn?.();
                }}
                state={(current) => ({ ...current, listReturn: fullPageReturn.current })}
                aria-label="Open full page"
                className={cn(buttonVariants({ variant: "ghost", size: "icon-xs" }))}
              >
                <SquareArrowOutUpRight />
              </Link>
            ) : null}
            {onPrevious ? (
              <Button
                type="button"
                variant="ghost"
                size="icon-xs"
                aria-label="Previous trace"
                onClick={onPrevious}
              >
                <ChevronUp />
              </Button>
            ) : null}
            {onNext ? (
              <Button
                type="button"
                variant="ghost"
                size="icon-xs"
                aria-label="Next trace"
                onClick={onNext}
              >
                <ChevronDown />
              </Button>
            ) : null}
            {onClose ? (
              <Button
                type="button"
                variant="ghost"
                size="icon-xs"
                aria-label="Close"
                onClick={onClose}
              >
                <X />
              </Button>
            ) : null}
          </div>
        </div>
        <div className="flex flex-wrap items-center gap-x-2.5 gap-y-1.5 text-caption text-muted-foreground">
          {full ? (
            <MetricChip icon={Clock} label="Start time">
              <TimeText value={trace.start_time} style="datetime" />
            </MetricChip>
          ) : null}
          <MetricChip icon={Timer} label="Duration">
            {formatDuration(trace.duration_ns)}
          </MetricChip>
          {full ? <Tokens trace={trace} /> : null}
          {trace.cost_total !== undefined ? (
            <MetricChip icon={DollarSign} label="Cost">
              {formatCost(trace.cost_total)}
            </MetricChip>
          ) : null}
          <MetricChip icon={ListTree} label="Spans">
            {trace.span_count} spans
          </MetricChip>
          {full ? <span>{trace.llm_count} LLM calls</span> : null}
          {full && trace.session_id ? (
            <span>
              session{" "}
              <Link
                to="/$org/$project/sessions/$sessionId"
                params={{ org, project, sessionId: trace.session_id }}
                state={onSessionPage ? true : backState}
                className="focus-ring rounded-sm text-foreground/90 underline-offset-2 hover:underline"
              >
                {trace.session_id}
              </Link>
            </span>
          ) : null}
          {full && trace.user_id ? (
            <span>
              user{" "}
              <Link
                to="/$org/$project/users/$userId"
                params={{ org, project, userId: trace.user_id }}
                className="focus-ring rounded-sm text-foreground/90 underline-offset-2 hover:underline"
              >
                {trace.user_id}
              </Link>
            </span>
          ) : null}
          {full && trace.environment ? (
            <span
              className={`text-caption ${cn(
                "inline-flex rounded-full border px-2 py-0.5 leading-none",
                environmentClasses(trace.environment).pill,
              )}`}
            >
              {trace.environment}
            </span>
          ) : null}
          {full && trace.release ? <span>{trace.release}</span> : null}
          {trace.tags.map((tag) => (
            <span
              key={tag}
              className={`text-caption ${cn(
                "inline-flex rounded-full border px-2 py-0.5 leading-none",
                categoryClasses(tag).pill,
              )}`}
            >
              {tag}
            </span>
          ))}
          {scoreBadges(trace.scores).map((score) => (
            <span
              key={score.score_id}
              className="inline-flex items-center gap-1 rounded-full bg-muted/50 px-2 py-0.5 text-caption text-muted-foreground"
            >
              <span>{score.name}</span>{" "}
              <ScoreBadge name={score.name} value={score.value} text={badgeValue(score.value)} />
            </span>
          ))}
          {full ? <IssueChips traceId={trace.trace_id} /> : null}
          {full ? <QueuesChip traceId={trace.trace_id} /> : null}
        </div>
      </section>
      {full && confirmOpen ? (
        <Suspense fallback={null}>
          <LazyConfirmDialog
            open={confirmOpen}
            onOpenChange={setConfirmOpen}
            title="Delete this trace?"
            description="Its spans, scores and evaluation traces are hidden within seconds and removed within 24 hours; stored copies are purged after the storage grace period. This cannot be undone."
            confirmLabel="Delete trace"
            destructive
            pending={deletion.isPending}
            error={
              deletion.error
                ? problemMessage(deletion.error, "Could not delete the trace.")
                : undefined
            }
            onConfirm={deleteTrace}
          />
        </Suspense>
      ) : null}
    </TooltipProvider>
  );
}

function StatusPill({ className, children }: { className: string; children: ReactNode }) {
  return (
    <span
      className={`text-caption ${cn("shrink-0 rounded-full px-2 py-0.5 font-medium leading-none", className)}`}
    >
      {children}
    </span>
  );
}

function Tokens({ trace }: { trace: Schema<"TraceSummary"> }) {
  if (trace.total_tokens === undefined) {
    return null;
  }
  const breakdown = tokenBreakdown(trace);
  const total = (
    <MetricChip icon={Coins} label="Tokens">
      {formatTokens(trace.total_tokens)}
    </MetricChip>
  );
  if (!breakdown) {
    return total;
  }
  return (
    <Tooltip>
      <TooltipTrigger asChild>{total}</TooltipTrigger>
      <TooltipContent>{breakdown}</TooltipContent>
    </Tooltip>
  );
}

function tokenBreakdown(trace: Schema<"TraceSummary">): string | undefined {
  const parts: string[] = [];
  if (trace.input_tokens !== undefined) {
    parts.push(`in ${formatTokens(trace.input_tokens)}`);
  }
  if (trace.output_tokens !== undefined) {
    parts.push(`out ${formatTokens(trace.output_tokens)}`);
  }
  if (trace.cache_read_tokens !== undefined) {
    parts.push(`cache ${formatTokens(trace.cache_read_tokens)}`);
  }
  if (trace.cache_write_tokens !== undefined) {
    parts.push(`cache write ${formatTokens(trace.cache_write_tokens)}`);
  }
  if (trace.reasoning_tokens !== undefined) {
    parts.push(`reasoning ${formatTokens(trace.reasoning_tokens)}`);
  }
  return parts.length > 0 ? parts.join(" · ") : undefined;
}

function pageSearch(spanId: string | undefined, mode: TraceMode | undefined) {
  return {
    ...(spanId ? { span: spanId } : {}),
    ...(mode ? { mode } : {}),
  };
}

function traceHref(
  org: string,
  project: string,
  traceId: string,
  search: { span?: string; mode?: TraceMode },
): string {
  const params = new URLSearchParams();
  if (search.span) {
    params.set("span", search.span);
  }
  if (search.mode) {
    params.set("mode", search.mode);
  }
  const query = params.toString();
  return new URL(
    `/${encodeURIComponent(org)}/${encodeURIComponent(project)}/traces/${encodeURIComponent(traceId)}${query ? `?${query}` : ""}`,
    typeof window !== "undefined" ? window.location.origin : "https://cetra.sh",
  ).href;
}

function scoreBadges(scores: Schema<"ScoreBrief">[]): Schema<"ScoreBrief">[] {
  return [...scores].sort((left, right) => left.name.localeCompare(right.name));
}

/** The score's value as its badge shows it. */
export function badgeValue(value: Schema<"ScoreValue">): string {
  if (value.data_type === "numeric") {
    return value.value.toFixed(3).replace(/\.?0+$/, "");
  }
  if (value.data_type === "boolean") {
    return value.value ? "✓" : "✗";
  }
  if (value.data_type === "categorical") {
    return value.value.label;
  }
  return value.value;
}
