import type { QueryClient } from "@tanstack/react-query";
import { createFileRoute, Link, redirect } from "@tanstack/react-router";
import { FolderOpen, Loader2, Plus, Settings } from "lucide-react";
import { useState } from "react";
import { $api } from "@/api/client";
import { projectListInit, projectListOptions, projectQuery } from "@/api/queries";
import { DisabledReason } from "@/components/disabled-reason";
import { EmptyState } from "@/components/empty-state";
import { ProjectCard } from "@/components/home/project-card";
import { ProjectTable } from "@/components/home/project-table";
import { UsageStrip } from "@/components/home/usage-strip";
import { useProjectActivity } from "@/components/home/use-project-activity";
import { ProjectViewSwitch } from "@/components/home/view-switch";
import { NewProjectDialog } from "@/components/settings/new-project-dialog";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Skeleton } from "@/components/ui/skeleton";
import { readLastProject } from "@/lib/last-project";
import { filterProjects, useProjectView } from "@/lib/org-home";
import { atLeast } from "@/lib/roles";

export const Route = createFileRoute("/$org/")({
  loader: async ({ context, params, preload }) => {
    const projects = await context.queryClient.ensureInfiniteQueryData(
      projectListOptions(params.org),
    );
    // Opening the app on the org (after sign-in, from a bookmark) lands on a project's traces;
    // navigating to the org from inside the app shows this page.
    if (preload || !context.isOpening()) {
      return;
    }
    const project = await landingProject(
      context.queryClient,
      params.org,
      projects.pages[0]?.data[0]?.slug,
    );
    if (project !== undefined) {
      throw redirect({
        to: "/$org/$project/traces",
        params: { org: params.org, project },
        replace: true,
      });
    }
  },
  pendingMs: 0,
  pendingComponent: ProjectsPending,
  component: OrgHome,
});

/** The last project opened in the org if it still opens, else the first listed project. */
async function landingProject(
  queryClient: QueryClient,
  org: string,
  first: string | undefined,
): Promise<string | undefined> {
  const last = readLastProject(org);
  if (last !== undefined && last.slug !== first) {
    try {
      await queryClient.ensureQueryData(projectQuery(org, last.slug));
      return last.slug;
    } catch {
      // Deleted, renamed or no longer visible: fall back to the first project.
    }
  }
  return first;
}

function OrgHome() {
  const { org } = Route.useParams();
  const [creating, setCreating] = useState(false);
  const [search, setSearch] = useState("");
  const view = useProjectView();
  const { data: me } = $api.useSuspenseQuery("get", "/api/auth/me");
  const membership = me.orgs.find((item) => item.slug === org);
  const projects = $api.useInfiniteQuery(
    "get",
    "/api/v1/orgs/{org}/projects",
    projectListInit(org),
    {
      pageParamName: "cursor",
      initialPageParam: null,
      getNextPageParam: (page) => page.next_cursor ?? undefined,
    },
  );
  const activity = useProjectActivity(org, projects.data?.pages.map((page) => page.data) ?? []);

  if (projects.error) {
    throw projects.error;
  }
  if (projects.isPending) {
    return <ProjectsPending />;
  }

  const rows = projects.data.pages.flatMap((page) => page.data);
  const shown = filterProjects(rows, search);

  return (
    <main className="mx-auto flex w-full max-w-5xl flex-1 flex-col gap-6 overflow-auto px-6 py-6">
      <div className="flex items-start justify-between gap-4">
        <h1 className="text-heading font-semibold tracking-tight">{membership?.name ?? org}</h1>
        <div className="flex shrink-0 items-center gap-2">
          <DisabledReason
            reason={
              atLeast(membership?.role, "admin")
                ? undefined
                : "Only admins and owners can create projects"
            }
          >
            <Button
              type="button"
              size="sm"
              disabled={!atLeast(membership?.role, "admin")}
              onClick={() => setCreating(true)}
            >
              <Plus />
              New project
            </Button>
          </DisabledReason>
          <Button
            asChild
            variant="outline"
            size="sm"
            className="font-normal text-foreground/80 hover:text-foreground"
          >
            <Link to="/$org/settings/general" params={{ org }}>
              <Settings />
              Settings
            </Link>
          </Button>
        </div>
      </div>
      <UsageStrip org={org} />
      <section className="flex flex-col gap-3">
        <div className="flex flex-wrap items-center gap-2">
          <h2 className="text-title font-medium">Projects</h2>
          <span className="text-caption text-muted-foreground">Last 24 hours</span>
          {rows.length > 0 ? (
            <div className="ml-auto flex items-center gap-2">
              <Input
                aria-label="Search projects"
                placeholder="Search by name or slug"
                value={search}
                onChange={(event) => setSearch(event.target.value)}
                className="h-7 w-56 border-border/50 bg-foreground/[0.04] text-body"
              />
              <ProjectViewSwitch />
            </div>
          ) : null}
        </div>
        {rows.length === 0 ? (
          <EmptyState
            icon={FolderOpen}
            title="No projects yet"
            description="Create a project to start sending traces."
          />
        ) : shown.length === 0 ? (
          <p className="text-body text-muted-foreground">No projects match the search.</p>
        ) : view === "table" ? (
          <ProjectTable org={org} rows={shown} activity={activity} />
        ) : (
          <ul
            aria-label="Projects"
            className="grid grid-cols-1 gap-4 sm:grid-cols-2 lg:grid-cols-3"
          >
            {shown.map((project) => (
              <li key={project.id}>
                <ProjectCard org={org} project={project} activity={activity(project.id)} />
              </li>
            ))}
          </ul>
        )}
        {projects.hasNextPage && search !== "" ? (
          <p className="text-caption text-muted-foreground">
            The search covers the loaded projects. Load more to search the rest.
          </p>
        ) : null}
        {projects.hasNextPage ? (
          <Button
            type="button"
            variant="outline"
            className="w-fit"
            disabled={projects.isFetchingNextPage}
            onClick={() => {
              void projects.fetchNextPage();
            }}
          >
            {projects.isFetchingNextPage ? <Loader2 className="animate-spin" /> : null}
            Load more
          </Button>
        ) : null}
      </section>
      <NewProjectDialog org={org} open={creating} onOpenChange={setCreating} />
    </main>
  );
}

function ProjectsPending() {
  return (
    <main className="mx-auto flex w-full max-w-5xl flex-1 flex-col gap-3 overflow-auto px-4 py-6">
      <Skeleton className="h-8 w-40" />
      <Skeleton className="h-20 w-full" />
      <div className="grid grid-cols-1 gap-3 sm:grid-cols-2 lg:grid-cols-3">
        <Skeleton className="h-36 w-full" />
        <Skeleton className="h-36 w-full" />
        <Skeleton className="h-36 w-full" />
      </div>
    </main>
  );
}
