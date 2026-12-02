import type { ReactNode } from "react";
import type { Schema } from "@/api/types";
import { DataTable, type DataTableColumn } from "@/components/data-table/data-table";
import { IssueStateBadge } from "@/components/issues/issue-state-badge";
import { RelativeTime } from "@/components/relative-time";

type Issue = Schema<"Issue">;

/** Occurrences and users of the period, with the singular for one. */
function activityText(issue: Issue): string {
  const occurrences = `${issue.count} ${issue.count === 1 ? "occurrence" : "occurrences"}`;
  const users = `${issue.users} ${issue.users === 1 ? "user" : "users"}`;
  return `${occurrences} · ${users}`;
}

const COLUMNS: DataTableColumn<Issue>[] = [
  {
    id: "title",
    size: 248,
    header: "Title",
    enableSorting: false,
    meta: { grow: true },
    cell: ({ row }) => (
      <span className="flex min-w-0 items-center gap-2">
        <span className="truncate font-medium text-foreground">{row.original.title}</span>
        {row.original.regressed ? (
          <span className="inline-flex shrink-0 items-center rounded-full border border-status-error/30 bg-status-error/15 px-2 py-0.5 text-caption font-medium text-status-error">
            Regressed
          </span>
        ) : null}
      </span>
    ),
  },
  {
    id: "source",
    size: 132,
    header: "Source",
    enableSorting: false,
    cell: ({ row }) => <span className="text-muted-foreground">{row.original.source_name}</span>,
  },
  {
    id: "state",
    size: 112,
    header: "State",
    enableSorting: false,
    cell: ({ row }) => <IssueStateBadge state={row.original.state} />,
  },
  {
    id: "activity",
    size: 224,
    header: "Last 24 h",
    enableSorting: false,
    cell: ({ row }) => (
      <span className="font-mono text-caption text-muted-foreground tabular-nums">
        {activityText(row.original)}
      </span>
    ),
  },
  {
    id: "last_seen",
    size: 120,
    header: "Last seen",
    enableSorting: false,
    cell: ({ row }) => (
      <span className="font-mono text-caption text-muted-foreground tabular-nums">
        <RelativeTime value={row.original.last_seen} />
      </span>
    ),
  },
  {
    id: "first_seen",
    size: 120,
    header: "First seen",
    enableSorting: false,
    cell: ({ row }) => (
      <span className="font-mono text-caption text-muted-foreground tabular-nums">
        <RelativeTime value={row.original.first_seen} />
      </span>
    ),
  },
];

/** The issues of the Issues list, as a keyboard-navigable grid (j/k, Enter opens the issue). */
export function IssueList({
  rows,
  hasNextPage,
  isFetchingNextPage,
  fetchNextPage,
  onOpen,
  emptyState,
}: {
  rows: Issue[];
  hasNextPage: boolean;
  isFetchingNextPage: boolean;
  fetchNextPage: () => void;
  onOpen: (issueId: string) => void;
  emptyState: ReactNode;
}) {
  return (
    <DataTable
      tableId="issues"
      ariaLabel="Issues"
      columns={COLUMNS}
      rows={rows}
      getRowId={(row) => row.id}
      rowTone={(row) => (row.state === "open" ? "error" : undefined)}
      onActivate={(row) => {
        onOpen(row.id);
      }}
      hasNextPage={hasNextPage}
      isFetchingNextPage={isFetchingNextPage}
      fetchNextPage={fetchNextPage}
      emptyState={emptyState}
    />
  );
}
