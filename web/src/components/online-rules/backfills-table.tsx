import { useQuery, useQueryClient } from "@tanstack/react-query";
import { Loader2 } from "lucide-react";
import { useEffect, useRef } from "react";
import { backfillsQuery, evalJobsKey, onlineRuleKey } from "@/api/queries-online-rules";
import type { Schema } from "@/api/types";
import { TimeText } from "@/components/time-text";
import { Badge } from "@/components/ui/badge";
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from "@/components/ui/table";

type Backfill = Schema<"Backfill">;
type BackfillPage = Schema<"BackfillPage">;

const STATUS_LABELS: Record<Backfill["status"], string> = {
  running: "Running",
  done: "Done",
  failed: "Failed",
};

/** The sentences the stored error strings stand for (spec 06, D-I-41). */
const ERROR_TEXT: Record<string, string> = {
  interrupted: "Interrupted by a server restart. Run it again.",
  "rule disabled": "The rule was disabled.",
  "rule changed": "The rule was edited during the run. Run it again.",
  "storage unavailable": "Storage was busy. Run it again.",
  "invalid filter": "The rule's filter no longer parses. Fix the rule, then run it again.",
  "storage read failed": "The traces could not be read.",
  "rule could not be read": "The rule could not be read.",
  "evaluator could not be read": "The evaluator could not be read.",
};

/** Refetch every 2 s while a backfill runs, else not at all. */
export function backfillRefetchInterval(data: BackfillPage | undefined): number | false {
  return data?.data.some((backfill) => backfill.status === "running") ? 2000 : false;
}

/** The rule's backfills, newest first, refreshed while one of them runs. */
export function BackfillsTable({
  org,
  project,
  ruleId,
}: {
  org: string;
  project: string;
  ruleId: string;
}) {
  const queryClient = useQueryClient();
  const query = useQuery({
    ...backfillsQuery(org, project, ruleId),
    refetchInterval: (state) => backfillRefetchInterval(state.state.data),
  });
  // The ids that were running at the last read: one that is no longer running ended, so its
  // jobs and the rule's counters changed.
  const running = useRef<Set<string>>(new Set());
  const data = query.data;
  useEffect(() => {
    if (data === undefined) {
      return;
    }
    const now = new Set(
      data.data.filter((backfill) => backfill.status === "running").map((backfill) => backfill.id),
    );
    const ended = [...running.current].some((id) => !now.has(id));
    running.current = now;
    if (ended) {
      void queryClient.invalidateQueries({ queryKey: evalJobsKey(org, project) });
      void queryClient.invalidateQueries({ queryKey: onlineRuleKey(org, project, ruleId) });
    }
  }, [data, queryClient, org, project, ruleId]);
  if (query.isError) {
    return (
      <p role="alert" className="text-caption text-destructive">
        The backfills could not be loaded.
      </p>
    );
  }
  if (query.isPending) {
    return <p className="text-caption text-muted-foreground">Loading backfills…</p>;
  }
  const backfills = query.data.data;
  if (backfills.length === 0) {
    return <p className="text-caption text-muted-foreground">No backfills yet.</p>;
  }
  return (
    <div className="overflow-x-auto rounded-lg border border-border/75 bg-card card-elevated">
      <Table aria-label="Backfills">
        <TableHeader>
          <TableRow>
            <TableHead>Started</TableHead>
            <TableHead>Window</TableHead>
            <TableHead>Status</TableHead>
            <TableHead className="text-right">Matched</TableHead>
            <TableHead className="text-right">Queued</TableHead>
          </TableRow>
        </TableHeader>
        <TableBody>
          {backfills.map((backfill) => (
            <TableRow key={backfill.id}>
              <TableCell className="font-mono text-caption text-muted-foreground tabular-nums">
                <TimeText value={backfill.created_at} style="datetime" />
              </TableCell>
              <TableCell className="font-mono text-caption text-muted-foreground tabular-nums">
                <div className="flex flex-col">
                  <span className="whitespace-nowrap">
                    <TimeText value={backfill.from} style="datetime" />{" "}
                    <span aria-hidden="true">–</span>
                  </span>
                  <span className="whitespace-nowrap">
                    <TimeText value={backfill.to} style="datetime" />
                  </span>
                </div>
              </TableCell>
              <TableCell className="whitespace-normal">
                <div className="flex max-w-[200px] flex-col gap-0.5 whitespace-normal">
                  <Badge
                    variant="outline"
                    className={`w-fit ${
                      backfill.status === "done"
                        ? "border-status-ok/30 bg-status-ok/10 text-status-ok"
                        : backfill.status === "failed"
                          ? "border-status-error/30 bg-status-error/10 text-status-error"
                          : "border-primary/30 bg-primary/10 text-primary"
                    }`}
                  >
                    {backfill.status === "running" ? (
                      <Loader2 className="animate-spin" aria-hidden="true" />
                    ) : null}
                    {STATUS_LABELS[backfill.status]}
                  </Badge>
                  {backfill.status === "failed" && backfill.error ? (
                    <span className="break-words whitespace-normal text-caption text-muted-foreground">
                      {ERROR_TEXT[backfill.error] ?? backfill.error}
                    </span>
                  ) : null}
                </div>
              </TableCell>
              <TableCell className="text-right font-mono tabular-nums">
                {backfill.matched.toLocaleString("en-US")}
              </TableCell>
              <TableCell className="text-right font-mono tabular-nums">
                {backfill.enqueued.toLocaleString("en-US")}
              </TableCell>
            </TableRow>
          ))}
        </TableBody>
      </Table>
    </div>
  );
}
