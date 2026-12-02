import type { Schema } from "@/api/types";
import type { ColumnSpec } from "@/components/data-table/column-layout";
import type { DataTableColumn } from "@/components/data-table/data-table";
import { FilterHit } from "@/components/filter-hit";
import { LazyTooltip } from "@/components/lazy-tooltip";
import { RelativeTime } from "@/components/relative-time";
import { ScoreAverageBadge } from "@/components/score-badge";
import { BarCell } from "@/components/user/bar-cell";
import { Sparkline } from "@/components/user/sparkline";
import { PlanPill } from "@/components/user/user-chips";
import { cn } from "@/lib/cn";
import { formatCost, formatTokens } from "@/lib/format";
import { USER_COLUMN_IDS, type UserColumnId } from "@/lib/search/users";
import { decodeValue, scoreText, userIdentity } from "@/lib/user-identity";

const HIDDEN = new Set<UserColumnId>(["metadata"]);

const LABELS: Record<UserColumnId, string> = {
  user: "User",
  activity: "Activity",
  traces: "Traces",
  sessions: "Sessions",
  traces_per_session: "Traces / session",
  tokens: "Tokens",
  cost: "Cost",
  errors: "Errors",
  error_rate: "Error rate",
  metadata: "Metadata",
  first_seen: "First seen",
  last_seen: "Last seen",
};

export type UserColumn = ColumnSpec & { label: string };

export function userScoreNames(rows: readonly Schema<"EndUserSummary">[]): string[] {
  const names = new Set<string>();
  for (const row of rows) {
    for (const score of row.scores) {
      names.add(score.name);
    }
  }
  return [...names].sort((left, right) => left.localeCompare(right));
}

export function userColumnSpecs(scoreNames: readonly string[]): UserColumn[] {
  const fixed: UserColumn[] = USER_COLUMN_IDS.map((id) => ({
    id,
    label: LABELS[id],
    ...(HIDDEN.has(id) ? {} : { defaultVisible: true }),
  }));
  const scores: UserColumn[] = scoreNames.map((name) => ({
    id: `score:${name}`,
    label: name,
    defaultVisible: true,
  }));
  const at = fixed.findIndex((column) => column.id === "error_rate");
  return [...fixed.slice(0, at + 1), ...scores, ...fixed.slice(at + 1)];
}

export function orderedUserColumns(
  rows: readonly Schema<"EndUserSummary">[],
  visible: readonly string[],
  onFilter?: (conjunct: string) => void,
): DataTableColumn<Schema<"EndUserSummary">>[] {
  const byId = new Map(userColumnDefs(rows, onFilter).map((column) => [column.id, column]));
  return visible.flatMap((id) => {
    const column = byId.get(id);
    return column ? [column] : [];
  });
}

function maxOf(values: readonly number[]): number {
  return values.reduce((max, value) => Math.max(max, value), 0);
}

function userColumnDefs(
  rows: readonly Schema<"EndUserSummary">[],
  onFilter?: (conjunct: string) => void,
): DataTableColumn<Schema<"EndUserSummary">>[] {
  const maxTraces = maxOf(rows.map((row) => row.trace_count));
  const maxTokens = maxOf(rows.map((row) => row.total_tokens ?? 0));
  const maxCost = maxOf(rows.map((row) => row.cost_total ?? 0));
  const fixed: DataTableColumn<Schema<"EndUserSummary">>[] = [
    {
      id: "user",
      size: 220,
      header: "User",
      enableSorting: false,
      cell: ({ row }) => <UserCell user={row.original} onFilter={onFilter} />,
    },
    {
      id: "activity",
      size: 96,
      header: "Activity",
      enableSorting: false,
      cell: ({ row }) => (
        <Sparkline
          values={row.original.activity}
          label={`${row.original.trace_count} traces over the range`}
        />
      ),
    },
    {
      id: "traces",
      accessorFn: (row) => row.trace_count,
      size: 72,
      header: "Traces",
      enableSorting: true,
      meta: { align: "right" },
      cell: ({ row }) => (
        <BarCell value={row.original.trace_count} max={maxTraces}>
          <span className="num text-foreground/90">{row.original.trace_count}</span>
        </BarCell>
      ),
    },
    {
      id: "sessions",
      accessorFn: (row) => row.session_count,
      size: 88,
      header: "Sessions",
      enableSorting: true,
      meta: { align: "right" },
      cell: ({ row }) => (
        <span className="num text-foreground/85">{row.original.session_count}</span>
      ),
    },
    {
      id: "traces_per_session",
      accessorFn: (row) => (row.session_count > 0 ? row.trace_count / row.session_count : null),
      size: 140,
      header: "Traces / session",
      enableSorting: true,
      meta: { align: "right" },
      cell: ({ row }) => (
        <span className="num text-muted-foreground">
          {row.original.session_count > 0
            ? (row.original.trace_count / row.original.session_count).toFixed(1)
            : "—"}
        </span>
      ),
    },
    {
      id: "tokens",
      accessorFn: (row) => row.total_tokens,
      size: 80,
      header: "Tokens",
      enableSorting: true,
      meta: { align: "right" },
      cell: ({ row }) => (
        <BarCell value={row.original.total_tokens} max={maxTokens}>
          <span className="num text-muted-foreground">
            {formatTokens(row.original.total_tokens)}
          </span>
        </BarCell>
      ),
    },
    {
      id: "cost",
      accessorFn: (row) => row.cost_total,
      size: 88,
      header: "Cost",
      enableSorting: true,
      meta: { align: "right" },
      cell: ({ row }) => (
        <BarCell value={row.original.cost_total} max={maxCost}>
          <span className="num text-muted-foreground">{formatCost(row.original.cost_total)}</span>
        </BarCell>
      ),
    },
    {
      id: "errors",
      accessorFn: (row) => row.error_count,
      size: 72,
      header: "Errors",
      enableSorting: true,
      meta: { align: "right" },
      cell: ({ row }) => (
        <span
          className={cn(
            "num",
            row.original.error_count > 0
              ? "font-medium text-status-error"
              : "text-muted-foreground",
          )}
        >
          {row.original.error_count}
        </span>
      ),
    },
    {
      id: "error_rate",
      accessorFn: (row) => (row.trace_count > 0 ? row.error_trace_count / row.trace_count : null),
      size: 88,
      header: "Error rate",
      enableSorting: true,
      meta: { align: "right" },
      cell: ({ row }) => {
        const { trace_count: traces, error_trace_count: errors } = row.original;
        return (
          <span
            className={cn(
              "num",
              errors > 0 ? "font-medium text-status-error" : "text-muted-foreground",
            )}
          >
            {traces > 0 ? `${Math.round((errors / traces) * 100)}%` : "—"}
          </span>
        );
      },
    },
    {
      id: "metadata",
      size: 220,
      header: "Metadata",
      enableSorting: false,
      cell: ({ row }) => <MetadataCell metadata={row.original.metadata} />,
    },
    {
      id: "first_seen",
      accessorFn: (row) => row.first_seen,
      size: 104,
      header: "First seen",
      enableSorting: true,
      cell: ({ row }) => (
        <span className="text-muted-foreground">
          <RelativeTime value={row.original.first_seen} />
        </span>
      ),
    },
    {
      id: "last_seen",
      accessorFn: (row) => row.last_seen,
      size: 104,
      header: "Last seen",
      enableSorting: true,
      cell: ({ row }) => (
        <span className="text-muted-foreground">
          <RelativeTime value={row.original.last_seen} />
        </span>
      ),
    },
  ];
  const names = userScoreNames(rows);
  const scores = names.map((name) => scoreColumn(name));
  const at = fixed.findIndex((column) => column.id === "error_rate");
  return [...fixed.slice(0, at + 1), ...scores, ...fixed.slice(at + 1)];
}

function scoreColumn(name: string): DataTableColumn<Schema<"EndUserSummary">> {
  return {
    id: `score:${name}`,
    size: 96,
    header: name,
    enableSorting: false,
    meta: { align: "right" },
    cell: ({ row }) => <ScoreCell user={row.original} name={name} />,
  };
}

/** The name (UP-4) with the id after it in mono, or the id alone, and the plan pill. */
function UserCell({
  user,
  onFilter,
}: {
  user: Schema<"EndUserSummary">;
  onFilter?: (conjunct: string) => void;
}) {
  const { name, plan } = userIdentity(user.metadata);
  const id = (
    <FilterHit
      label={`Filter by user ${user.user_id}`}
      field={{ column: "user_id" }}
      value={user.user_id}
      opens="user"
      onFilter={onFilter}
    >
      <span
        className={
          name
            ? "text-caption truncate font-mono text-muted-foreground"
            : "truncate font-mono font-medium text-foreground"
        }
      >
        {user.user_id}
      </span>
    </FilterHit>
  );
  return (
    <span
      className="flex min-w-0 items-center gap-1.5"
      title={name ? `${name} (${user.user_id})` : user.user_id}
    >
      {name ? (
        <>
          <span className="truncate font-medium text-foreground">{name}</span>
          {id}
        </>
      ) : (
        id
      )}
      {plan ? <PlanPill plan={plan} /> : null}
    </span>
  );
}

function ScoreCell({ user, name }: { user: Schema<"EndUserSummary">; name: string }) {
  const score = user.scores.find((item) => item.name === name);
  if (!score) {
    return <span className="text-muted-foreground">—</span>;
  }
  const text = scoreText(score);
  return (
    <LazyTooltip content={`${score.count} scores`}>
      <ScoreAverageBadge
        name={name}
        avg={score.avg}
        dataType={score.data_type}
        text={text}
        className="num"
      />
    </LazyTooltip>
  );
}

function MetadataCell({ metadata }: { metadata?: Record<string, string> }) {
  const entries = Object.entries(metadata ?? {});
  if (entries.length === 0) {
    return <span className="text-muted-foreground">—</span>;
  }
  const text = entries.map(([key, value]) => `${key}: ${decodeValue(value)}`).join(" · ");
  return (
    <span className="block truncate text-muted-foreground" title={text}>
      {text}
    </span>
  );
}
