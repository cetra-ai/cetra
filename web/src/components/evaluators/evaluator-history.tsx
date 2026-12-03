import { History, Loader2 } from "lucide-react";
import { useEffect, useState } from "react";
import { $api } from "@/api/client";
import { evaluatorVersionsInit } from "@/api/queries-evaluation";
import type { Schema } from "@/api/types";
import { CreatedBy } from "@/components/created-by";
import { EmptyState } from "@/components/empty-state";
import { TimeText } from "@/components/time-text";
import { Button } from "@/components/ui/button";
import { Skeleton } from "@/components/ui/skeleton";
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from "@/components/ui/table";
import { type FieldChange, type VersionDiff, versionDiff } from "@/lib/evaluator-diff";
import type { DiffLine } from "@/lib/line-diff";

type Version = Schema<"EvaluatorVersion">;

const WEBHOOK_NOTE =
  "No visible change. A webhook's URL, headers and secret are write-only, so a change to them does not show here.";

/** The version history of an evaluator, newest first, with the diff of the selected version. */
export function EvaluatorHistory({
  org,
  project,
  evaluatorId,
}: {
  org: string;
  project: string;
  evaluatorId: string;
}) {
  const query = $api.useInfiniteQuery(
    "get",
    "/api/v1/projects/{project}/evaluators/{id}/versions",
    evaluatorVersionsInit(org, project, evaluatorId),
    {
      pageParamName: "cursor",
      initialPageParam: null,
      getNextPageParam: (page) => page.next_cursor ?? undefined,
    },
  );
  const { fetchNextPage, hasNextPage, isFetchingNextPage } = query;
  const rows = query.data?.pages.flatMap((page) => page.data) ?? [];
  const [selected, setSelected] = useState<number | undefined>();
  const current = rows.find((row) => row.version === selected) ?? rows[0];
  const previous =
    current === undefined ? undefined : rows.find((row) => row.version === current.version - 1);
  // Version 1 has no predecessor, so only later versions need their previous page.
  const needsPrevious = current !== undefined && current.version > 1 && previous === undefined;

  useEffect(() => {
    if (needsPrevious && hasNextPage && !isFetchingNextPage) {
      void fetchNextPage();
    }
  }, [needsPrevious, hasNextPage, isFetchingNextPage, fetchNextPage]);

  if (query.error) {
    throw query.error;
  }
  if (query.isPending) {
    return (
      <div className="flex flex-col gap-2">
        <Skeleton className="h-8 w-full" />
        <Skeleton className="h-8 w-full" />
      </div>
    );
  }
  if (current === undefined) {
    return (
      <EmptyState
        icon={History}
        title="No version history yet"
        description="It starts with the next change to the evaluator's configuration."
      />
    );
  }

  const loadingPrevious = needsPrevious && hasNextPage;
  let subtitle: string;
  if (previous !== undefined) {
    subtitle = `Compared with version ${previous.version}`;
  } else if (loadingPrevious) {
    subtitle = "Loading the previous version…";
  } else {
    subtitle = current.version === 1 ? "First version" : "Earliest recorded version";
  }

  return (
    <div className="grid gap-4 md:grid-cols-[220px_1fr]">
      <div className="flex flex-col gap-3">
        <ul className="flex flex-col gap-2">
          {rows.map((row) => {
            const isCurrent = row.version === current.version;
            return (
              <li
                key={row.version}
                className={`flex flex-col gap-0.5 rounded-md border px-2.5 py-1.5 transition-colors hover:bg-row-hover ${
                  isCurrent ? "border-primary/35 bg-primary/[0.08]" : "border-transparent"
                }`}
              >
                <button
                  type="button"
                  aria-current={isCurrent ? "true" : undefined}
                  onClick={() => setSelected(row.version)}
                  className="focus-ring flex w-full flex-col items-start gap-0.5 rounded-sm text-left text-ui"
                >
                  <span className="font-mono text-body font-medium">v{row.version}</span>
                  <span className="font-mono text-caption text-muted-foreground tabular-nums">
                    <TimeText value={row.created_at} style="datetime" />
                  </span>
                </button>
                <span className="max-w-full truncate text-caption text-muted-foreground">
                  <CreatedBy createdBy={row.created_by} />
                </span>
              </li>
            );
          })}
        </ul>
        {hasNextPage ? (
          <Button
            type="button"
            variant="outline"
            className="w-fit"
            disabled={isFetchingNextPage}
            onClick={() => {
              void fetchNextPage();
            }}
          >
            {isFetchingNextPage ? <Loader2 className="animate-spin" /> : null}
            Load more
          </Button>
        ) : null}
      </div>
      <section className="flex flex-col gap-3">
        <div className="flex flex-col gap-1">
          <h2 className="text-ui font-medium">Version {current.version}</h2>
          <p className="text-body text-muted-foreground">{subtitle}</p>
        </div>
        {loadingPrevious ? null : (
          <DiffBody current={current} diff={versionDiff(previous, current)} />
        )}
      </section>
    </div>
  );
}

function DiffBody({ current, diff }: { current: Version; diff: VersionDiff }) {
  if (diff.nothingVisible) {
    return (
      <p className="text-ui text-muted-foreground">
        {current.kind === "webhook" ? WEBHOOK_NOTE : "No change."}
      </p>
    );
  }
  const fields = [
    ...diff.config.map((change) => ({ field: change.path, change })),
    ...diff.output.map((change) => ({ field: `output_score.${change.path}`, change })),
  ];
  return (
    <div className="flex flex-col gap-4">
      {diff.name ? <p className="text-ui">{nameText(diff.name)}</p> : null}
      {diff.prompt ? <Prompt lines={diff.prompt} /> : null}
      {fields.length > 0 ? (
        <div className="overflow-hidden rounded-lg border border-border/75 bg-card card-elevated">
          <Table aria-label="Changed fields">
            <TableHeader>
              <TableRow>
                <TableHead>Field</TableHead>
                <TableHead>Before</TableHead>
                <TableHead>After</TableHead>
              </TableRow>
            </TableHeader>
            <TableBody>
              {fields.map(({ field, change }) => (
                <TableRow key={field}>
                  <TableCell className="font-mono text-body font-medium">{field}</TableCell>
                  <TableCell className="font-mono text-body text-muted-foreground">
                    {formatValue(change.before)}
                  </TableCell>
                  <TableCell className="font-mono text-body">{formatValue(change.after)}</TableCell>
                </TableRow>
              ))}
            </TableBody>
          </Table>
        </div>
      ) : null}
    </div>
  );
}

function Prompt({ lines }: { lines: DiffLine[] }) {
  return (
    <pre className="overflow-hidden rounded-lg border border-border/75 bg-card card-elevated py-1 font-mono text-caption whitespace-pre-wrap">
      {lines.map((line, index) => (
        <div
          // The lines of one diff never reorder, so their position is a stable key.
          // biome-ignore lint/suspicious/noArrayIndexKey: a diff is rendered once, in order
          key={index}
          data-op={line.op}
          className={
            line.op === "added"
              ? "bg-status-ok/12 px-3 py-0.5 text-status-ok"
              : line.op === "removed"
                ? "bg-status-error/12 px-3 py-0.5 text-status-error"
                : "px-3 py-0.5 text-muted-foreground"
          }
        >
          {line.op === "added" ? "+ " : line.op === "removed" ? "- " : "  "}
          {line.text}
        </div>
      ))}
    </pre>
  );
}

function nameText(change: FieldChange): string {
  if (change.before === undefined) {
    return `Name: ${formatPlain(change.after)}`;
  }
  return `Name: ${formatPlain(change.before)} -> ${formatPlain(change.after)}`;
}

function formatPlain(value: unknown): string {
  return typeof value === "string" ? value : JSON.stringify(value);
}

function formatValue(value: unknown): string {
  return value === undefined ? "—" : JSON.stringify(value);
}
