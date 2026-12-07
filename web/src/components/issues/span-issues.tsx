import { useQuery } from "@tanstack/react-query";
import { Link } from "@tanstack/react-router";
import { Bug, ChevronRight } from "lucide-react";
import { useState } from "react";
import { issueOccurrencesQuery, traceIssuesQuery } from "@/api/queries-issues";
import type { Schema } from "@/api/types";
import { IssueStateBadge } from "@/components/issues/issue-state-badge";
import { occurrenceBuckets, occurrenceWindow } from "@/components/issues/occurrence-window";
import { useProject } from "@/components/shell/project-context";
import { formatRelative } from "@/lib/format";

/**
 * The issues whose occurrences on the trace came from this span, one card each, linking to the
 * issue's page. Renders nothing when the span has none.
 */
export function SpanIssues({ traceId, spanId }: { traceId: string; spanId: string }) {
  const { org, project } = useProject();
  const issues = useQuery(traceIssuesQuery(org, project, traceId));
  const ofSpan = (issues.data ?? []).filter((entry) => entry.spanIds.includes(spanId));
  if (ofSpan.length === 0) {
    return null;
  }
  return (
    <ul aria-label="Issues of this span" className="flex flex-col gap-1.5">
      {ofSpan.map(({ issue }) => (
        <li key={issue.id}>
          <SpanIssueCard issue={issue} />
        </li>
      ))}
    </ul>
  );
}

function SpanIssueCard({ issue }: { issue: Schema<"Issue"> }) {
  const { org, project } = useProject();
  const ssrNow = (globalThis as { __CETRA_EMBED_SSR__?: { now?: number } }).__CETRA_EMBED_SSR__
    ?.now;
  const now = ssrNow ?? Date.now();
  const [period] = useState(() => occurrenceWindow(now));
  const occurrences = useQuery(issueOccurrencesQuery(org, project, issue.id, period));
  const buckets = occurrences.data
    ? occurrenceBuckets(occurrences.data.days, period.fromMs)
    : undefined;
  const peak = Math.max(1, ...(buckets ?? []).map((bucket) => bucket.count ?? 0));
  const facts = [
    `${issue.count} in 24 h`,
    issue.users > 0 ? `${issue.users} ${issue.users === 1 ? "user" : "users"}` : undefined,
    `first seen ${formatRelative(issue.first_seen, now)}`,
  ].filter((fact) => fact !== undefined);

  return (
    <Link
      to="/$org/$project/issues/$issueId"
      params={{ org, project, issueId: issue.id }}
      className="focus-ring group flex items-center gap-2.5 rounded-md border border-status-error/30 bg-status-error/[0.06] px-2.5 py-1.5 hover:bg-status-error/10"
    >
      <Bug aria-hidden="true" className="size-4 shrink-0 text-status-error" />
      <span className="flex min-w-0 flex-1 flex-col">
        <span className="flex min-w-0 items-center gap-1.5">
          <span className="text-caption text-muted-foreground">Issue</span>
          <span className="min-w-0 truncate text-body font-medium" title={issue.title}>
            {issue.title}
          </span>
          {issue.state === "open" ? null : <IssueStateBadge state={issue.state} />}
        </span>
        <span className="text-caption font-mono text-muted-foreground">{facts.join(" · ")}</span>
      </span>
      {/* On a square-root scale, so the quiet days stay visible next to a burst. */}
      {buckets === undefined ? null : (
        <span
          aria-hidden="true"
          data-testid="span-issue-trend"
          className="flex h-6 shrink-0 items-end gap-0.5"
        >
          {buckets.map(({ time, count }) => (
            <span
              key={time}
              className={`w-1.5 rounded-[1px] ${count !== null && count > 0 ? "bg-status-error/70" : "bg-border"}`}
              style={{
                height:
                  count !== null && count > 0
                    ? `${Math.max(15, Math.sqrt(count / peak) * 100)}%`
                    : "10%",
              }}
            />
          ))}
        </span>
      )}
      <ChevronRight
        aria-hidden="true"
        className="size-4 shrink-0 text-muted-foreground group-hover:text-foreground"
      />
    </Link>
  );
}
