import { Link, useNavigate } from "@tanstack/react-router";
import { type ReactNode, useMemo } from "react";
import { problemMessage, problemOf } from "@/api/problem";
import { projectRef } from "@/api/project-ref";
import { usePatchIssueSource } from "@/api/queries-issues";
import type { Schema } from "@/api/types";
import { DataTable, type DataTableColumn } from "@/components/data-table/data-table";
import { DisabledReason } from "@/components/disabled-reason";
import { FormError } from "@/components/form/form-error";
import { PlanLimitPrompt } from "@/components/plan/plan-limit-prompt";
import { RelativeTime } from "@/components/relative-time";
import { Switch } from "@/components/ui/switch";

type Source = Schema<"IssueSource">;

export const CANNOT_MANAGE_SOURCES = "Only members can manage issue sources";

export const KIND_LABELS: Record<Schema<"IssueSourceKind">, string> = {
  error: "Errors",
  score: "Bad scores",
  feedback: "User feedback",
  topic: "Topics",
};

/** "1 open issue" or "2 open issues". */
export function openIssuesText(count: number): string {
  return `${count} open ${count === 1 ? "issue" : "issues"}`;
}

/** Clicks on a cell's own controls (switch, link) do not open the row's source. */
function stopRowClick(event: { stopPropagation: () => void }) {
  event.stopPropagation();
}

/** The source's enabled flag, saved as it is toggled. A plan-limit refusal shows the upgrade. */
function EnabledSourceSwitch({
  org,
  project,
  source,
  canManage,
}: {
  org: string;
  project: string;
  source: Source;
  canManage: boolean;
}) {
  const update = usePatchIssueSource(org, project);
  const planLimited = problemOf(update.error)?.code === "plan_limit";

  return (
    <div className="flex flex-col items-start gap-1">
      <DisabledReason reason={canManage ? undefined : CANNOT_MANAGE_SOURCES}>
        <Switch
          aria-label={`Enable ${source.name}`}
          checked={source.enabled}
          disabled={!canManage || update.isPending}
          onClick={stopRowClick}
          onCheckedChange={(enabled) => {
            update.mutate({
              params: { path: { project: projectRef(org, project), id: source.id } },
              body: { enabled },
            });
          }}
        />
      </DisabledReason>
      {update.error ? (
        planLimited ? (
          <PlanLimitPrompt
            org={org}
            limit="max_active_issue_sources"
            detail={problemMessage(update.error, "Could not update the source.")}
            hint="Disable another source."
          />
        ) : (
          <FormError message={problemMessage(update.error, "Could not update the source.")} />
        )
      ) : null}
    </div>
  );
}

function columnsOf(org: string, project: string, canManage: boolean): DataTableColumn<Source>[] {
  return [
    {
      id: "name",
      size: 220,
      header: "Name",
      enableSorting: false,
      cell: ({ row }) => (
        <span className="truncate font-medium text-foreground">{row.original.name}</span>
      ),
    },
    {
      id: "kind",
      size: 120,
      header: "Kind",
      enableSorting: false,
      cell: ({ row }) => (
        <span className="inline-flex items-center rounded-full border border-border/70 bg-muted/60 px-2 py-0.5 text-caption text-muted-foreground">
          {KIND_LABELS[row.original.kind]}
        </span>
      ),
    },
    {
      id: "filter",
      size: 260,
      header: "Filter",
      enableSorting: false,
      meta: { grow: true },
      cell: ({ row }) =>
        row.original.filter ? (
          <code
            className="block truncate font-mono text-caption text-muted-foreground"
            title={row.original.filter}
          >
            {row.original.filter}
          </code>
        ) : (
          <span className="text-caption text-muted-foreground">No filter</span>
        ),
    },
    {
      id: "enabled",
      size: 112,
      header: "Enabled",
      enableSorting: false,
      cell: ({ row }) => (
        <EnabledSourceSwitch
          org={org}
          project={project}
          source={row.original}
          canManage={canManage}
        />
      ),
    },
    {
      id: "open_issues",
      size: 136,
      header: "Open issues",
      enableSorting: false,
      cell: ({ row }) => (
        <Link
          to="/$org/$project/issues"
          params={{ org, project }}
          search={{ source: row.original.id }}
          className={`font-mono text-caption tabular-nums underline-offset-4 hover:underline ${
            row.original.open_issues > 0 ? "font-medium text-foreground" : "text-muted-foreground"
          }`}
          onClick={stopRowClick}
        >
          {openIssuesText(row.original.open_issues)}
        </Link>
      ),
    },
    {
      id: "updated",
      size: 136,
      header: "Updated",
      enableSorting: false,
      cell: ({ row }) => (
        <span className="font-mono text-caption text-muted-foreground tabular-nums">
          <RelativeTime value={row.original.updated_at} />
        </span>
      ),
    },
  ];
}

/** The project's issue sources. Activating a row opens its source page. */
export function SourceList({
  org,
  project,
  rows,
  canManage,
  emptyState,
}: {
  org: string;
  project: string;
  rows: Source[];
  canManage: boolean;
  emptyState: ReactNode;
}) {
  const navigate = useNavigate();
  const columns = useMemo(() => columnsOf(org, project, canManage), [org, project, canManage]);
  return (
    <DataTable
      tableId="issue-sources"
      ariaLabel="Issue sources"
      columns={columns}
      rows={rows}
      getRowId={(row) => row.id}
      rowTone={(row) => (row.paused_reason ? "error" : undefined)}
      onActivate={(row) => {
        void navigate({
          to: "/$org/$project/issue-sources/$sourceId",
          params: { org, project, sourceId: row.id },
        });
      }}
      hasNextPage={false}
      isFetchingNextPage={false}
      fetchNextPage={() => undefined}
      emptyState={emptyState}
    />
  );
}
