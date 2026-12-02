import type { ReactNode } from "react";
import type { Schema } from "@/api/types";
import { ScoreDistribution } from "@/components/experiments/score-distribution";
import { headlineText, scoreSummaryText } from "@/lib/experiments";
import { formatCost, formatDuration } from "@/lib/format";

/** The summary of an experiment: its counts, latency and cost, then one card per score. */
export function ScoreSummaryCards({ summary }: { summary: Schema<"ExperimentSummary"> }) {
  const expected = summary.experiment.item_count * summary.experiment.repetitions;
  const latencyPrimary =
    summary.latency_p50_ns !== undefined
      ? `p50 ${formatDuration(summary.latency_p50_ns)}`
      : summary.latency_p95_ns !== undefined
        ? `p95 ${formatDuration(summary.latency_p95_ns)}`
        : "—";
  const latencySecondary =
    summary.latency_p50_ns !== undefined && summary.latency_p95_ns !== undefined
      ? `p95 ${formatDuration(summary.latency_p95_ns)}`
      : undefined;
  return (
    <div className="@container">
      <ul aria-label="Summary" className="grid grid-cols-2 gap-3 @3xl:grid-cols-4">
        <Card title="Results" text={`${summary.result_count} of ${expected}`} />
        <Card
          title="Errors"
          text={String(summary.error_count)}
          tone={summary.error_count > 0 ? "error" : undefined}
        />
        <Card title="Latency" text={latencyPrimary} detail={latencySecondary} />
        <Card title="Cost" text={formatCost(summary.cost_total)} />
        {summary.scores.map((score) => (
          <Card
            key={score.name}
            title={score.name}
            text={headlineText(score)}
            detail={score.data_type === "categorical" ? undefined : scoreSummaryText(score)}
            chart={<ScoreDistribution summary={score} />}
          />
        ))}
      </ul>
    </div>
  );
}

function Card({
  title,
  text,
  detail,
  chart,
  tone,
}: {
  title: string;
  text: string;
  /** The full statistics line, under the headline in muted text. */
  detail?: string;
  chart?: ReactNode;
  tone?: "error";
}) {
  const detailParts = detail === undefined ? undefined : detail.split(" · ");
  return (
    <li className="flex flex-col gap-1 rounded-lg border border-border/75 bg-card card-elevated p-3.5">
      <span className="text-caption text-muted-foreground">{title}</span>
      <span
        className={
          tone === "error"
            ? "font-mono text-heading font-semibold tabular-nums whitespace-nowrap text-status-error"
            : "font-mono text-heading font-semibold tabular-nums whitespace-nowrap text-foreground"
        }
      >
        {text}
      </span>
      {detailParts === undefined ? null : (
        <span className="flex flex-wrap gap-x-2 gap-y-0.5 font-mono text-caption text-muted-foreground tabular-nums">
          {detailParts.map((part, index) => (
            // biome-ignore lint/suspicious/noArrayIndexKey: static summary segments in fixed order
            <span key={`${index}-${part}`} className="whitespace-nowrap">
              {part}
            </span>
          ))}
        </span>
      )}
      {chart === undefined ? null : <div className="pt-1">{chart}</div>}
    </li>
  );
}
