import { useQuery, useQueryClient } from "@tanstack/react-query";
import { useNavigate, useRouterState } from "@tanstack/react-router";
import { X } from "lucide-react";
import type { ReactNode } from "react";
import { useEffect, useState } from "react";
import { quietApi } from "@/api/client";
import { meQuery } from "@/api/queries";
import type { Schema } from "@/api/types";
import { Button } from "@/components/ui/button";
import { track } from "@/lib/analytics";
import { isEmbedMode } from "@/lib/embed";
import { forgetListAnchors } from "@/lib/list-anchor";
import {
  claimWaitingProject,
  tracesPageWatches,
  useTracesPageProject,
  useWaitingProject,
} from "@/lib/waiting-project";
import { waitingPollMs } from "./poll";

/** The route ids of the signed-in pages (`routes/$org`, `routes/account.tsx`, `routes/admin`). */
const SIGNED_IN_ROUTES: ReadonlySet<string> = new Set(["/$org", "/account", "/admin"]);

/** What one poll of the waiting project found. */
export type WaitingPoll =
  | { kind: "waiting" }
  | { kind: "unauthorized" }
  | { kind: "gone" }
  | { kind: "unresolved" }
  | { kind: "arrived"; org: string; project: string; projectName: string; traceId: string };

/** One poll of the waiting project, by id, with `quietApi` (D-FR-8). Throws on a network error or another failure, so the poll goes on. */
export async function pollWaitingProject(
  projectId: string,
  signal?: AbortSignal,
): Promise<WaitingPoll> {
  // The traces page that owns the project polls it itself (D-FR-8).
  if (tracesPageWatches(projectId)) {
    return { kind: "waiting" };
  }
  const probe = await quietApi.GET("/api/v1/projects/{project}/traces", {
    params: { path: { project: projectId }, query: { limit: 1 } },
    signal,
  });
  const probeStatus = probe.response.status;
  if (probeStatus === 401) {
    return { kind: "unauthorized" };
  }
  if (probeStatus === 403 || probeStatus === 404) {
    return { kind: "gone" };
  }
  if (probe.error || !probe.data) {
    throw new Error(`waiting probe failed: ${probeStatus}`);
  }
  const row = probe.data.data[0];
  if (row === undefined) {
    return { kind: "waiting" };
  }
  const [project, me] = await Promise.all([
    quietApi.GET("/api/v1/projects/{project}", {
      params: { path: { project: projectId } },
      signal,
    }),
    quietApi.GET("/api/auth/me", { signal }),
  ]);
  if (project.response.status === 401 || me.response.status === 401) {
    return { kind: "unauthorized" };
  }
  if (project.error || !project.data || me.error || !me.data) {
    return { kind: "unresolved" };
  }
  const org = me.data.orgs.find((entry) => entry.id === project.data.org_id);
  if (org === undefined) {
    return { kind: "unresolved" };
  }
  return {
    kind: "arrived",
    org: org.slug,
    project: project.data.slug,
    projectName: project.data.name,
    traceId: row.trace_id,
  };
}

/** The notice's content: the arrived poll and the user it is shown to. */
type Notice = { userId: string } & Extract<WaitingPoll, { kind: "arrived" }>;

/** The first-trace notice, mounted once in the root layout (D-FR-8). */
export function FirstTraceNotice(): ReactNode {
  const navigate = useNavigate();
  const queryClient = useQueryClient();
  const signedIn =
    useRouterState({
      select: (state) => state.matches.some((match) => SIGNED_IN_ROUTES.has(match.routeId)),
    }) && !isEmbedMode();
  const [notice, setNotice] = useState<Notice>();
  const userId = queryClient.getQueryData<Schema<"Me">>(meQuery.queryKey)?.user.id;
  function openIt(arrived: Notice) {
    forgetListAnchors(arrived.org, arrived.project, "traces");
    setNotice(undefined);
    void navigate({
      to: "/$org/$project/traces",
      params: { org: arrived.org, project: arrived.project },
      search: { trace: arrived.traceId },
    });
  }
  const shown = signedIn && notice !== undefined && notice.userId === userId ? notice : undefined;
  return (
    <>
      {signedIn ? <WaitingPoll onArrived={setNotice} /> : null}
      {shown === undefined ? null : (
        <section
          aria-label="First trace arrived"
          className="fixed right-4 bottom-4 z-50 flex w-80 items-start gap-3 rounded-md border border-border bg-background p-4 shadow-lg"
        >
          <div className="flex min-w-0 flex-1 flex-col gap-3">
            <p role="status" className="text-body">
              Your first trace arrived in <span className="font-medium">{shown.projectName}</span>
            </p>
            <Button type="button" size="sm" className="w-fit" onClick={() => openIt(shown)}>
              Open it
            </Button>
          </div>
          <Button
            type="button"
            variant="ghost"
            size="icon-xs"
            aria-label="Close"
            onClick={() => setNotice(undefined)}
          >
            <X />
          </Button>
        </section>
      )}
    </>
  );
}

/**
 * The poll of the waiting project, on the signed-in pages only (a private component, so `me` is
 * observed only there: an observer with `enabled: false` would make `refetchQueries` skip it).
 * Renders nothing; unmounting it ends the poll and resets its stop.
 */
function WaitingPoll({ onArrived }: { onArrived: (notice: Notice) => void }) {
  // The signed-in user, from the cache the root's `requireSession` filled; not refetched on mount.
  const userId = useQuery({ ...meQuery, refetchOnMount: false }).data?.user.id;
  const activeUser = userId;
  const waitingId = useWaitingProject(activeUser)?.projectId;
  const watched = useTracesPageProject();
  // The "<user id>/<project id>" a 401 stopped.
  const [stopped, setStopped] = useState<string>();
  const pollKey =
    activeUser !== undefined && waitingId !== undefined ? `${activeUser}/${waitingId}` : undefined;
  const poll = useQuery({
    queryKey: ["first-trace-notice", pollKey],
    queryFn: ({ signal }) => pollWaitingProject(waitingId ?? "", signal),
    enabled: pollKey !== undefined && watched !== waitingId && stopped !== pollKey,
    staleTime: 0,
    gcTime: 0,
    retry: false,
    refetchOnWindowFocus: true,
    // A 401 stops the interval at once, before the effect below marks it stopped.
    refetchInterval: (query) =>
      query.state.data?.kind === "unauthorized" ? false : waitingPollMs(),
  });
  useEffect(() => {
    const result = poll.data;
    if (
      activeUser === undefined ||
      waitingId === undefined ||
      pollKey === undefined ||
      result === undefined
    ) {
      return;
    }
    if (result.kind === "unauthorized") {
      setStopped(pollKey);
    } else if (result.kind === "gone") {
      claimWaitingProject(activeUser, waitingId);
    } else if (result.kind === "arrived" && !tracesPageWatches(waitingId)) {
      if (claimWaitingProject(activeUser, waitingId)) {
        onArrived({ userId: activeUser, ...result });
        track({ name: "first_run.first_trace_seen" }, { projectId: waitingId });
      }
    }
  }, [poll.data, activeUser, waitingId, pollKey, onArrived]);
  return null;
}
