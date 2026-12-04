import { useQuery } from "@tanstack/react-query";
import { Link } from "@tanstack/react-router";
import { Gauge } from "lucide-react";
import { problemOf } from "@/api/problem";
import { scoresQuery } from "@/api/queries";
import type { Schema } from "@/api/types";
import { IdText } from "@/components/id-text";
import { ScoreBadge } from "@/components/score-badge";
import { useProject } from "@/components/shell/project-context";
import { TimeText } from "@/components/time-text";
import { Skeleton } from "@/components/ui/skeleton";
import { Tooltip, TooltipContent, TooltipTrigger } from "@/components/ui/tooltip";
import { isEmbedMode } from "@/lib/embed";

export function ScoresTab({ traceId, spanId }: { traceId: string; spanId: string }) {
  const { org, project } = useProject();
  const traceScores = useQuery(
    scoresQuery(org, project, { trace_id: traceId, target: "trace", limit: 1000 }),
  );
  const spanScores = useQuery(
    scoresQuery(org, project, {
      trace_id: traceId,
      span_id: spanId,
      target: "span",
      limit: 1000,
    }),
  );

  if (traceScores.isPending || spanScores.isPending) {
    return (
      <div className="flex flex-col gap-2">
        <Skeleton className="h-8 w-full" />
        <Skeleton className="h-8 w-3/4" />
      </div>
    );
  }
  if (traceScores.isError || spanScores.isError) {
    const error = traceScores.error ?? spanScores.error;
    return <p className="text-body">{problemOf(error)?.title ?? "Could not load scores"}</p>;
  }

  const onTrace = byName(forTrace(traceScores.data.data, traceId));
  const onSpan = byName(forSpan(spanScores.data.data, spanId));
  if (onTrace.length === 0 && onSpan.length === 0) {
    return (
      <div className="flex flex-col items-center justify-center gap-1.5 rounded-lg border border-dashed border-border/75 bg-foreground/[0.015] px-4 py-8 text-center">
        <Gauge aria-hidden="true" className="size-5 text-muted-foreground/60" />
        <p className="text-body font-medium text-foreground/80">No scores</p>
        <p className="text-caption text-muted-foreground">
          Run an evaluator or add human feedback from the Annotate tab.
        </p>
      </div>
    );
  }

  return (
    <div className="flex flex-col gap-3">
      <ScoreGroup title="On this span" scores={onSpan} />
      <ScoreGroup title="On this trace" scores={onTrace} />
    </div>
  );
}

function ScoreGroup({ title, scores }: { title: string; scores: Schema<"Score">[] }) {
  return (
    <section
      className={`flex flex-col overflow-hidden rounded-lg border border-border/75 bg-foreground/[0.02] ${
        scores.length === 0 ? "opacity-65" : ""
      }`}
    >
      <div className="flex h-8 items-center gap-1.5 bg-foreground/[0.02] px-3">
        <h3 className="text-body font-medium">{title}</h3>
        <span className="rounded-full bg-muted/70 px-1.5 font-mono text-caption font-normal tabular-nums text-muted-foreground">
          {scores.length}
        </span>
      </div>
      {scores.length > 0 ? <ScoreTable scores={scores} /> : null}
    </section>
  );
}

function ScoreTable({ scores }: { scores: Schema<"Score">[] }) {
  // The site's previews keep the name, value and reason: there is no room for the rest.
  const full = !isEmbedMode();
  return (
    <div className="overflow-x-auto border-t border-row-line">
      <table className="w-full text-caption">
        <thead className="bg-surface/50 text-left text-muted-foreground">
          <tr>
            <th className="py-1.5 pr-2 pl-3 font-medium">Name</th>
            <th className="py-1.5 pr-2 font-medium">Value</th>
            {full ? <th className="py-1.5 pr-2 font-medium">Source</th> : null}
            <th className="py-1.5 pr-2 font-medium">Reason</th>
            {full ? (
              <>
                <th className="py-1.5 pr-2 font-medium">Author</th>
                <th className="py-1.5 pr-3 font-medium">Updated</th>
              </>
            ) : null}
          </tr>
        </thead>
        <tbody>
          {scores.map((score) => (
            <tr
              key={score.score_id}
              className="border-t border-row-line transition-colors hover:bg-row-hover"
            >
              <td className="py-2 pr-2 pl-3 font-medium text-foreground">{score.name}</td>
              <td className="py-2 pr-2">
                <ScoreBadge name={score.name} value={score.value} text={scoreValue(score.value)} />
              </td>
              {full ? (
                <td className="py-2 pr-2">
                  <Source score={score} />
                </td>
              ) : null}
              <td className="py-2 pr-2 text-muted-foreground">
                <Reason reason={score.reason} wrap={!full} />
              </td>
              {full ? (
                <>
                  <td className="py-2 pr-2">
                    <Author score={score} />
                  </td>
                  <td className="py-2 pr-3 font-mono tabular-nums text-muted-foreground">
                    <TimeText value={score.updated_at} style="datetime" />
                  </td>
                </>
              ) : null}
            </tr>
          ))}
        </tbody>
      </table>
    </div>
  );
}

/** Sources whose score comes from an evaluator run, and so has a judge trace. */
const EVALUATOR_SOURCES: ReadonlySet<string> = new Set(["llm_judge", "check", "webhook"]);

function Source({ score }: { score: Schema<"Score"> }) {
  const { org, project } = useProject();
  const judgeTraceId = score.metadata?.["judge.trace_id"];
  const badge = (
    <span className="inline-flex w-fit rounded-full bg-muted/60 px-2 py-0.5 font-mono text-caption text-muted-foreground">
      {score.source}
    </span>
  );
  if (!EVALUATOR_SOURCES.has(score.source) || !judgeTraceId) {
    return badge;
  }
  return (
    <span className="flex flex-col gap-0.5">
      {badge}
      <Link
        to="/$org/$project/traces/$traceId"
        params={{ org, project, traceId: judgeTraceId }}
        className="w-fit text-primary underline-offset-4 hover:underline"
      >
        View judge trace
      </Link>
    </span>
  );
}

/** A reason cut to one line with a tooltip, or wrapped in full when there is room (a preview). */
function Reason({ reason, wrap }: { reason: string | undefined; wrap: boolean }) {
  if (!reason) {
    return "—";
  }
  if (wrap) {
    return reason;
  }
  return (
    <Tooltip>
      <TooltipTrigger asChild>
        <span className="block max-w-48 truncate">{reason}</span>
      </TooltipTrigger>
      <TooltipContent>{reason}</TooltipContent>
    </Tooltip>
  );
}

function Author({ score }: { score: Schema<"Score"> }) {
  if (score.author_user_id) {
    return <IdText value={score.author_user_id} kind="author" />;
  }
  if (score.evaluator_id) {
    return <IdText value={score.evaluator_id} kind="evaluator" />;
  }
  return "—";
}

// Issue occurrences are not scores to read here; the trace's issues have their own chips (D-IC-18).
function forTrace(scores: Schema<"Score">[], traceId: string): Schema<"Score">[] {
  return scores.filter(
    (score) =>
      !score.deleted &&
      score.source !== "issue" &&
      score.target.type === "trace" &&
      score.target.trace_id === traceId,
  );
}

function forSpan(scores: Schema<"Score">[], spanId: string): Schema<"Score">[] {
  return scores.filter(
    (score) =>
      !score.deleted &&
      score.source !== "issue" &&
      score.target.type === "span" &&
      score.target.span_id === spanId,
  );
}

function byName(scores: Schema<"Score">[]): Schema<"Score">[] {
  return [...scores].sort((left, right) => {
    const name = left.name.localeCompare(right.name);
    if (name !== 0) {
      return name;
    }
    return right.updated_at.localeCompare(left.updated_at);
  });
}

function scoreValue(value: Schema<"ScoreValue">): string {
  if (value.data_type === "numeric") {
    return value.value.toFixed(3);
  }
  if (value.data_type === "boolean") {
    return value.value ? "✓" : "✗";
  }
  if (value.data_type === "categorical") {
    return value.value.label;
  }
  return value.value;
}
