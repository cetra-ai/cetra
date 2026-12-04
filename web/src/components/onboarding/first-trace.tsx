import { useQuery } from "@tanstack/react-query";
import { Link } from "@tanstack/react-router";
import { CircleCheck, Loader2 } from "lucide-react";
import { useEffect } from "react";
import { api } from "@/api/client";
import { projectRef } from "@/api/project-ref";
import { AuthLayout } from "@/components/auth/auth-layout";
import { FirstScreen } from "@/components/onboarding/first-screen";
import { onboardingPollMs } from "@/components/onboarding/poll";
import { WAITING_LINE } from "@/components/onboarding/snippets";
import { Button } from "@/components/ui/button";
import { demoOrgEnabled } from "@/lib/demo-org";
import { claimWaitingProject, setWaitingProject } from "@/lib/waiting-project";

/** The "Send your first trace" screen of the first run (D-L-3). */
export function FirstTraceScreen({
  org,
  project,
  projectId,
  projectName,
  secret,
  userId,
}: {
  org: string;
  project: string;
  projectId: string;
  projectName: string;
  secret: string;
  /** The signed-in user, whose browser keeps the waiting project (D-FR-8); undefined only if `me` is missing. */
  userId: string | undefined;
}) {
  const received =
    useQuery({
      queryKey: ["first-trace", org, project],
      queryFn: async ({ signal }) => {
        const to = new Date();
        const from = new Date(to.getTime() - 30 * 86_400_000);
        const { data, error } = await api.GET("/api/v1/projects/{project}/traces", {
          params: {
            path: { project: projectRef(org, project) },
            query: { from: from.toISOString(), to: to.toISOString(), limit: 1 },
          },
          signal,
        });
        if (error) {
          throw error;
        }
        return (data?.data.length ?? 0) > 0;
      },
      // Stop polling once the trace is seen or the query errored; a 401 redirects via
      // the middleware, and any other failure keeps the waiting line without polling.
      refetchInterval: (query) =>
        query.state.status === "error" || query.state.data === true ? false : onboardingPollMs(),
    }).data === true;

  // The screen sets the waiting project (D-FR-8) and clears it when the trace is received.
  useEffect(() => {
    if (userId !== undefined) {
      setWaitingProject(userId, projectId);
    }
  }, [userId, projectId]);
  useEffect(() => {
    if (received && userId !== undefined) {
      // The result is ignored: this screen sends no event (D-FR-5).
      claimWaitingProject(userId, projectId);
    }
  }, [received, userId, projectId]);

  return (
    <AuthLayout width="wide" title="Send your first trace">
      <FirstScreen
        origin={window.location.origin}
        org={org}
        project={project}
        projectName={projectName}
        canConnect
        demo={demoOrgEnabled()}
        secret={secret}
      />
      {received ? (
        <p role="status" className="flex items-center gap-2 text-body">
          <CircleCheck aria-hidden="true" className="size-4" />
          First trace received
        </p>
      ) : (
        <p role="status" className="flex items-center gap-2 text-body text-muted-foreground">
          <Loader2 aria-hidden="true" className="size-4 animate-spin" />
          {WAITING_LINE}
        </p>
      )}
      <Button asChild className="w-fit">
        <Link to="/$org/$project/traces" params={{ org, project }}>
          Go to project
        </Link>
      </Button>
    </AuthLayout>
  );
}
