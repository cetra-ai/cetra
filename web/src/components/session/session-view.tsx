import { useQuery } from "@tanstack/react-query";
import { Link, useNavigate } from "@tanstack/react-router";
import { ChevronLeft, Clock, Coins, DollarSign, MessagesSquare, TriangleAlert } from "lucide-react";
import { useState } from "react";
import { problemOf } from "@/api/problem";
import { sessionQuery } from "@/api/queries";
import type { Schema } from "@/api/types";
import { AnnotationForm } from "@/components/annotation/annotation-form";
import { AddToQueueButton } from "@/components/annotation-queues/add-to-queue-dialog";
import { QueuesChip } from "@/components/annotation-queues/queues-chip";
import { BACK_LINK_CLASS, BackLink } from "@/components/back-link";
import { CopyButton } from "@/components/copy-button";
import { DisabledReason } from "@/components/disabled-reason";
import { ScoreBadge } from "@/components/score-badge";
import { badgeValue, SessionConversation } from "@/components/session/session-conversation";
import { useSessionSteps } from "@/components/session/use-session-steps";
import { useProject } from "@/components/shell/project-context";
import { TimeText } from "@/components/time-text";
import { MetricChip } from "@/components/trace/metric-chip";
import { Button } from "@/components/ui/button";
import {
  Sheet,
  SheetContent,
  SheetDescription,
  SheetHeader,
  SheetTitle,
} from "@/components/ui/sheet";
import { Skeleton } from "@/components/ui/skeleton";
import { targetKey } from "@/lib/annotation";
import { cn } from "@/lib/cn";
import { categoryClasses } from "@/lib/colors";
import { isEmbedMode } from "@/lib/embed";
import { formatCost, formatTokens } from "@/lib/format";
import { useListReturn } from "@/lib/list-return";
import { canAnnotate } from "@/lib/roles";
import { parseSessionsSearch, type SessionPageSearch } from "@/lib/search/sessions";
import { nextFailed } from "@/lib/session-turns";

export function SessionView({
  sessionId,
  search,
  conversationOnly = false,
}: {
  sessionId: string;
  search: SessionPageSearch;
  /** Renders only the single-panel conversation list without header or trace split. */
  conversationOnly?: boolean;
}) {
  const { org, project } = useProject();
  const detail = useQuery(
    sessionQuery(org, project, sessionId, {
      includeEval: search.eval === 1,
      includeExperiments: search.exp === 1,
    }),
  );

  if (detail.isPending) {
    return (
      <div className="flex flex-col gap-2 p-3">
        <Skeleton className="h-4 w-1/2" />
        <Skeleton className="h-4 w-2/3" />
      </div>
    );
  }
  if (detail.isError) {
    return (
      <p className="p-3 text-body">
        {problemOf(detail.error)?.title ?? "Could not load this session"}
      </p>
    );
  }

  return (
    <SessionLoaded
      data={detail.data}
      search={search}
      sessionId={sessionId}
      conversationOnly={conversationOnly}
    />
  );
}

/** The session page once its detail is loaded: the header and the turns with their steps. */
function SessionLoaded({
  data,
  search,
  sessionId,
  conversationOnly = false,
}: {
  data: Schema<"SessionDetail">;
  search: SessionPageSearch;
  sessionId: string;
  conversationOnly?: boolean;
}) {
  const { org, project } = useProject();
  const navigate = useNavigate();
  const steps = useSessionSteps({
    org,
    project,
    session: data.session,
    turns: data.turns,
    includeEval: search.eval === 1,
    includeExperiments: search.exp === 1,
  });
  // The trace id of the turn to scroll to, or null. The conversation clears it once it has scrolled.
  const [scrollTarget, setScrollTarget] = useState<string | null>(null);

  const { session, turns, truncated } = data;
  function selectTurn(next: string) {
    void navigate({
      to: "/$org/$project/sessions/$sessionId",
      params: { org, project, sessionId },
      search: (prev: SessionPageSearch) => ({ ...prev, trace: next }),
      replace: true,
      // Keeps the history state, which carries the way back to where the session was opened from.
      state: true,
    });
  }

  const failedIndex = turns.findIndex((turn) => turn.trace.status === "error");
  // The errors chip: the next failed turn after the selected one, wrapping (D-C-28).
  function showNextError() {
    const turn = turns[nextFailed(turns, search.trace)];
    if (!turn) {
      return;
    }
    setScrollTarget(turn.trace.trace_id);
    selectTurn(turn.trace.trace_id);
  }

  return (
    <div className="flex min-h-0 flex-1 flex-col">
      {conversationOnly ? null : (
        <SessionHeader
          session={session}
          onShowErrors={failedIndex >= 0 ? showNextError : undefined}
        />
      )}
      {truncated ? (
        <div className="shrink-0 border-b bg-surface/50 px-4 py-1.5 text-caption text-muted-foreground">
          Showing the first 1 000 turns
        </div>
      ) : null}
      {steps.truncated ? (
        <div className="shrink-0 border-b bg-surface/50 px-4 py-1.5 text-caption text-muted-foreground">
          Some steps are not shown: this session has more than 5 000 steps per 100 turns.
        </div>
      ) : null}
      <SessionConversation
        turns={turns}
        steps={steps}
        trace={search.trace}
        onSelectTrace={selectTurn}
        scrollTarget={scrollTarget}
        onScrolled={() => {
          setScrollTarget(null);
        }}
        conversationOnly={conversationOnly}
        onCloseTrace={() => {
          return navigate({
            to: "/$org/$project/sessions/$sessionId",
            params: { org, project, sessionId },
            search: (prev: SessionPageSearch) => {
              const { trace: _trace, ...rest } = prev;
              return rest;
            },
            replace: true,
            state: true,
          });
        }}
      />
    </div>
  );
}

function SessionHeader({
  session,
  onShowErrors,
}: {
  session: Schema<"SessionSummary">;
  /** Selects the next failed turn. Absent when no turn failed. */
  onShowErrors?: () => void;
}) {
  const { org, project, data } = useProject();
  const [annotating, setAnnotating] = useState(false);
  const canAnnotateSession = canAnnotate(data.role);
  const ret = useListReturn("sessions");
  return (
    <header className="flex shrink-0 flex-col gap-1.5 border-b bg-background px-4 py-2.5">
      <div className="flex min-w-0 flex-wrap items-center gap-2">
        {isEmbedMode() ? null : (
          <>
            <BackLink
              fallback={
                <Link
                  to="/$org/$project/sessions"
                  params={{ org, project }}
                  search={parseSessionsSearch(ret?.search ?? {})}
                  state={(current) => ({
                    ...current,
                    listRestore: ret
                      ? {
                          anchorId: ret.anchorId,
                          anchorOffset: ret.anchorOffset,
                          openedId: ret.openedId,
                        }
                      : undefined,
                  })}
                  aria-label="Back to sessions"
                  className={BACK_LINK_CLASS}
                >
                  <ChevronLeft aria-hidden="true" className="size-3.5" />
                  Sessions
                </Link>
              }
            />
            <span aria-hidden="true" className="text-muted-foreground/60">
              /
            </span>
          </>
        )}
        <span className="min-w-0 truncate font-mono text-title font-semibold select-text">
          {session.session_id}
        </span>
        <CopyButton value={session.session_id} label="session ID" />
        {session.user_id ? (
          <Link
            to="/$org/$project/users/$userId"
            params={{ org, project, userId: session.user_id }}
            className="focus-ring rounded-full border border-border/75 bg-muted/40 px-2 py-0.5 font-mono text-caption leading-none text-muted-foreground transition-colors hover:text-foreground"
          >
            {session.user_id}
          </Link>
        ) : null}
        <div className="ml-auto flex shrink-0 items-center gap-2">
          <DisabledReason reason={canAnnotateSession ? undefined : "Only members can annotate"}>
            <Button
              type="button"
              variant="outline"
              size="xs"
              className="font-normal text-foreground/80 hover:text-foreground"
              disabled={!canAnnotateSession}
              onClick={() => {
                setAnnotating(true);
              }}
            >
              Annotate
            </Button>
          </DisabledReason>
          <AddToQueueButton target="session" items={[{ session_id: session.session_id }]} />
        </div>
      </div>
      <div className="flex flex-wrap items-center gap-x-2.5 gap-y-1.5 text-caption text-muted-foreground">
        <MetricChip icon={Clock} label="Time span">
          <TimeText value={session.start_time} style="datetime" />
          <span aria-hidden="true"> → </span>
          <TimeText value={session.end_time} style="datetime" />
        </MetricChip>
        <MetricChip icon={MessagesSquare} label="Turns">
          {session.trace_count} turns
        </MetricChip>
        {session.total_tokens !== undefined ? (
          <MetricChip icon={Coins} label="Tokens">
            {formatTokens(session.total_tokens)}
          </MetricChip>
        ) : null}
        {session.cost_total !== undefined ? (
          <MetricChip icon={DollarSign} label="Cost">
            {formatCost(session.cost_total)}
          </MetricChip>
        ) : null}
        {session.error_count > 0 ? (
          <button
            type="button"
            className="focus-ring inline-flex items-center gap-1 rounded-full border border-status-error/40 bg-status-error/10 px-2 py-0.5 text-caption font-medium leading-none text-status-error disabled:opacity-50"
            disabled={!onShowErrors}
            onClick={onShowErrors}
          >
            <TriangleAlert aria-hidden="true" className="size-3" />
            <span className="num">{session.error_count} errors</span>
          </button>
        ) : null}
        {session.tags.map((tag) => (
          <span
            key={tag}
            className={`text-caption ${cn(
              "inline-flex rounded-full border px-2 py-0.5 leading-none",
              categoryClasses(tag).pill,
            )}`}
          >
            {tag}
          </span>
        ))}
        {[...session.scores]
          .sort((left, right) => left.name.localeCompare(right.name))
          .map((score) => (
            <span
              key={score.score_id}
              className="inline-flex items-center gap-1 rounded-full bg-muted/50 px-2 py-0.5 text-caption text-muted-foreground"
            >
              <span>{score.name}</span>{" "}
              <ScoreBadge name={score.name} value={score.value} text={badgeValue(score.value)} />
            </span>
          ))}
        <QueuesChip sessionId={session.session_id} />
      </div>
      <Sheet open={annotating} onOpenChange={setAnnotating}>
        <SheetContent side="right" className="overflow-y-auto">
          <SheetHeader>
            <SheetTitle>Annotate session</SheetTitle>
            <SheetDescription>{session.session_id}</SheetDescription>
          </SheetHeader>
          <div className="px-4 pb-4">
            <AnnotationForm
              key={targetKey({ type: "session", sessionId: session.session_id })}
              target={{ type: "session", sessionId: session.session_id }}
              context={{ userId: session.user_id }}
            />
          </div>
        </SheetContent>
      </Sheet>
    </header>
  );
}
