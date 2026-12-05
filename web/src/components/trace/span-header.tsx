import { Link } from "@tanstack/react-router";
import { Clock, Coins, DollarSign, Sparkles, Timer, Zap } from "lucide-react";
import type { ReactNode } from "react";
import type { Schema } from "@/api/types";
import { IdText } from "@/components/id-text";
import { SpanIssues } from "@/components/issues/span-issues";
import { KindIcon, kindLabel } from "@/components/kind-icon";
import { useProject } from "@/components/shell/project-context";
import { TimeText } from "@/components/time-text";
import { MetricChip } from "@/components/trace/metric-chip";
import { Badge } from "@/components/ui/badge";
import { Tooltip, TooltipContent, TooltipTrigger } from "@/components/ui/tooltip";
import { cn } from "@/lib/cn";
import { environmentClasses } from "@/lib/colors";
import { isEmbedMode } from "@/lib/embed";
import { formatCost, formatDuration, formatTokens } from "@/lib/format";
import { useBackState, useOnSessionPage } from "@/lib/list-return";

/**
 * The span detail, or the tree's span summary while the detail loads. The summary has the
 * identity, status, timing, tokens, cost, model and links; the detail-only fields (operation, the
 * cost breakdown, request and response model, conventions and truncation) appear with the detail.
 */
export type HeaderSpan = Schema<"SpanDetail"> | Schema<"SpanSummary">;

export function SpanHeader({ span, detached }: { span: HeaderSpan; detached: boolean }) {
  const tokens = tokenSummary(span);
  const { org, project } = useProject();
  const backState = useBackState("Trace");
  const onSessionPage = useOnSessionPage(span.session_id ?? "");
  const detail = "truncated" in span ? span : undefined;
  const modelsDiffer =
    detail !== undefined &&
    detail.request_model !== undefined &&
    detail.response_model !== undefined &&
    detail.request_model !== detail.response_model;
  // The site's previews keep the name, status, duration, tokens, cost and model: the rest is noise there.
  const full = !isEmbedMode();

  return (
    <header className="flex shrink-0 flex-col gap-1.5 bg-background px-4 pt-3 pb-2.5">
      <div className="flex min-w-0 items-center gap-2">
        <KindIcon kind={span.span_kind} />
        <div className="flex min-w-0 flex-col">
          <span className="text-caption uppercase tracking-wide text-muted-foreground">
            {span.parent_span_id === undefined ? "Root span" : kindLabel(span.span_kind)}
          </span>
          <span className="min-w-0 truncate text-title font-semibold select-text">{span.name}</span>
        </div>
        {span.status === "ok" ? (
          <StatusPill className="bg-status-ok/12 text-status-ok">OK</StatusPill>
        ) : null}
        {span.status === "error" ? (
          <StatusPill className="bg-status-error/12 text-status-error">Error</StatusPill>
        ) : null}
        {span.status_message ? (
          <span className="min-w-0 truncate text-body text-muted-foreground select-text">
            {span.status_message}
          </span>
        ) : null}
        {full ? (
          <span className="ml-auto">
            <IdText value={span.span_id} kind="span" />
          </span>
        ) : null}
      </div>
      <div className="flex flex-wrap items-center gap-2">
        {full ? (
          <MetricChip icon={Clock} label="Start time">
            <TimeText value={span.start_time} style="time" />
          </MetricChip>
        ) : null}
        <MetricChip icon={Timer} label="Duration">
          {formatDuration(span.duration_ns)}
        </MetricChip>
        {full && span.ttft_ns !== undefined ? (
          <MetricChip icon={Zap} label="Time to first token">
            {formatDuration(span.ttft_ns)}
          </MetricChip>
        ) : null}
        {tokens ? (
          <MetricChip icon={Coins} label="Tokens">
            {tokens}
          </MetricChip>
        ) : null}
        {span.cost_total !== undefined ? (
          detail ? (
            <Tooltip>
              <TooltipTrigger asChild>
                <MetricChip icon={DollarSign} label="Cost">
                  {formatCost(span.cost_total)}
                </MetricChip>
              </TooltipTrigger>
              <TooltipContent className="flex-col items-start">
                <span>input {formatCost(detail.cost_input)}</span>
                <span>output {formatCost(detail.cost_output)}</span>
                <span>{detail.cost_source ?? "none"}</span>
              </TooltipContent>
            </Tooltip>
          ) : (
            <MetricChip icon={DollarSign} label="Cost">
              {formatCost(span.cost_total)}
            </MetricChip>
          )
        ) : null}
        {span.model ? (
          modelsDiffer ? (
            <Tooltip>
              <TooltipTrigger asChild>
                <MetricChip icon={Sparkles} label="Model">
                  {span.model}
                </MetricChip>
              </TooltipTrigger>
              <TooltipContent className="flex-col items-start">
                <span>request {detail?.request_model}</span>
                <span>response {detail?.response_model}</span>
              </TooltipContent>
            </Tooltip>
          ) : (
            <MetricChip icon={Sparkles} label="Model">
              {span.model}
            </MetricChip>
          )
        ) : null}
      </div>
      {full ? (
        <div className="flex flex-wrap items-center gap-x-2.5 gap-y-1 text-caption text-muted-foreground">
          {span.provider ? <Pair label="provider">{span.provider}</Pair> : null}
          {detail?.operation ? <Pair label="operation">{detail.operation}</Pair> : null}
          {span.service_name ? <Pair label="service">{span.service_name}</Pair> : null}
          {span.environment ? (
            <span
              className={`text-caption ${cn(
                "inline-flex rounded-full border px-2 py-0.5 leading-none",
                environmentClasses(span.environment).pill,
              )}`}
            >
              {span.environment}
            </span>
          ) : null}
          {span.release ? <Pair label="release">{span.release}</Pair> : null}
          {span.session_id ? (
            <Pair label="session">
              <Link
                to="/$org/$project/sessions/$sessionId"
                params={{ org, project, sessionId: span.session_id }}
                state={onSessionPage ? true : backState}
                className="focus-ring rounded-sm underline-offset-2 hover:underline"
              >
                {span.session_id}
              </Link>
            </Pair>
          ) : null}
          {span.prompt_name ? (
            <Pair label="prompt">
              <Link
                to="/$org/$project/prompts/$prompt"
                params={{ org, project, prompt: span.prompt_name }}
                search={span.prompt_version ? { version: span.prompt_version } : {}}
                className="focus-ring rounded-sm underline-offset-2 hover:underline"
              >
                {span.prompt_name}
                {span.prompt_version ? `@${span.prompt_version}` : ""}
              </Link>
            </Pair>
          ) : null}
          {span.user_id ? (
            <Pair label="user">
              <Link
                to="/$org/$project/users/$userId"
                params={{ org, project, userId: span.user_id }}
                className="focus-ring rounded-sm underline-offset-2 hover:underline"
              >
                {span.user_id}
              </Link>
            </Pair>
          ) : null}
          {detail && detail.truncated.length > 0 ? (
            <Tooltip>
              <TooltipTrigger asChild>
                <Badge variant="outline" className="h-4 px-1.5 text-caption text-muted-foreground">
                  truncated at ingest
                </Badge>
              </TooltipTrigger>
              <TooltipContent>{detail.truncated.join(", ")}</TooltipContent>
            </Tooltip>
          ) : null}
          {detached ? (
            <Badge variant="secondary" className="h-4 px-1.5 text-caption">
              detached
            </Badge>
          ) : null}
          {detail?.conventions.map((convention) => (
            <Badge
              key={convention}
              variant="secondary"
              className="h-4 rounded-full bg-muted/60 px-2 text-caption font-normal text-muted-foreground"
            >
              {convention}
            </Badge>
          ))}
        </div>
      ) : null}
      <SpanIssues traceId={span.trace_id} spanId={span.span_id} />
    </header>
  );
}

function StatusPill({ className, children }: { className: string; children: ReactNode }) {
  return (
    <span
      className={`text-caption ${cn("rounded-full px-2 py-0.5 font-medium leading-none", className)}`}
    >
      {children}
    </span>
  );
}

function Pair({ label, children }: { label: string; children: ReactNode }) {
  return (
    <span className="inline-flex items-center gap-1">
      <span>{label}</span>
      <span className="text-foreground/85">{children}</span>
    </span>
  );
}

/** `in 1.2k · out 40 · cache 1.0k`, with a part only when that count is present. */
function tokenSummary(span: HeaderSpan): string | undefined {
  const parts: string[] = [];
  if (span.input_tokens !== undefined) {
    parts.push(`in ${formatTokens(span.input_tokens)}`);
  }
  if (span.output_tokens !== undefined) {
    parts.push(`out ${formatTokens(span.output_tokens)}`);
  }
  if (span.cache_read_tokens !== undefined) {
    parts.push(`cache ${formatTokens(span.cache_read_tokens)}`);
  }
  if (span.cache_write_tokens !== undefined) {
    parts.push(`cache write ${formatTokens(span.cache_write_tokens)}`);
  }
  if (span.reasoning_tokens !== undefined) {
    parts.push(`reasoning ${formatTokens(span.reasoning_tokens)}`);
  }
  return parts.length > 0 ? parts.join(" · ") : undefined;
}
