import { useQuery } from "@tanstack/react-query";
import { createFileRoute, Link } from "@tanstack/react-router";
import { Plus, Radar } from "lucide-react";
import { issueSourcesQuery } from "@/api/queries-issues";
import { DisabledReason } from "@/components/disabled-reason";
import { EmptyState } from "@/components/empty-state";
import { SourceList } from "@/components/issue-sources/source-list";
import { PageToolbar, PageToolbarSummary } from "@/components/page-toolbar";
import { useProject } from "@/components/shell/project-context";
import { Button } from "@/components/ui/button";
import { Skeleton } from "@/components/ui/skeleton";
import { canManageEvaluation } from "@/lib/roles";

export const Route = createFileRoute("/$org/$project/issue-sources/")({
  component: IssueSourcesPage,
});

const NO_PERMISSION = "Only members can manage issue sources";

function IssueSourcesPage() {
  const { org, project, data } = useProject();
  const canManage = canManageEvaluation(data.role);
  const sources = useQuery(issueSourcesQuery(org, project));

  if (sources.isError) {
    throw sources.error;
  }

  const newSource = (
    <DisabledReason reason={canManage ? undefined : NO_PERMISSION}>
      {canManage ? (
        <Button asChild size="sm">
          <Link to="/$org/$project/issue-sources/new" params={{ org, project }}>
            <Plus />
            New source
          </Link>
        </Button>
      ) : (
        <Button disabled size="sm">
          <Plus />
          New source
        </Button>
      )}
    </DisabledReason>
  );

  return (
    <div className="flex h-full min-h-0 w-full flex-col">
      <PageToolbar actions={newSource}>
        {!sources.isPending && sources.data.data.length > 0 ? (
          <PageToolbarSummary>
            <span className="font-mono">
              {sources.data.data.length === 1 ? "1 source" : `${sources.data.data.length} sources`}
            </span>
          </PageToolbarSummary>
        ) : null}
      </PageToolbar>
      <div className="flex min-h-0 flex-1 flex-col px-4 py-4">
        {sources.isPending ? (
          <Skeleton className="h-48 w-full" />
        ) : sources.data.data.length === 0 ? (
          <div className="flex flex-col items-center gap-3 rounded-lg border border-dashed border-border/75 bg-foreground/[0.015] px-6 py-10">
            <EmptyState
              icon={Radar}
              title="No issue sources yet"
              description="Add an error source to start finding issues."
            />
          </div>
        ) : (
          <div className="flex min-h-0 flex-1 flex-col overflow-hidden rounded-lg border bg-card card-elevated">
            <SourceList
              org={org}
              project={project}
              rows={sources.data.data}
              canManage={canManage}
              emptyState={null}
            />
          </div>
        )}
      </div>
    </div>
  );
}
