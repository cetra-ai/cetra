import { useQuery, useQueryClient } from "@tanstack/react-query";
import { Link } from "@tanstack/react-router";
import { useState } from "react";
import { $api } from "@/api/client";
import { problemMessage, problemOf } from "@/api/problem";
import { projectRef } from "@/api/project-ref";
import {
  alertEventsInit,
  alertRuleQuery,
  alertRulesQuery,
  channelsQuery,
} from "@/api/queries-alerts";
import { issueQuery, issueSourceQuery } from "@/api/queries-issues";
import type { Schema } from "@/api/types";
import { EventKindBadge } from "@/components/alerts/event-kind-badge";
import { cutTitle } from "@/components/alerts/issue-scope-fields";
import { RulePreview } from "@/components/alerts/rule-preview";
import { ConfirmDialog } from "@/components/confirm-dialog";
import { DisabledReason } from "@/components/disabled-reason";
import { FormError } from "@/components/form/form-error";
import { PlanLimitPrompt } from "@/components/plan/plan-limit-prompt";
import { StatusPill } from "@/components/settings/status-pill";
import { useProject } from "@/components/shell/project-context";
import { TimeText, type TimeTextStyle } from "@/components/time-text";
import { Button } from "@/components/ui/button";
import { Label } from "@/components/ui/label";
import { Skeleton } from "@/components/ui/skeleton";
import { Switch } from "@/components/ui/switch";
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from "@/components/ui/table";
import { conditionSummary, formatAlertValue, formFromRule } from "@/lib/alerts";
import { shortId } from "@/lib/format";
import { canManageAlerts } from "@/lib/roles";
import { type TimeZoneSetting, useTimeZone } from "@/lib/settings";

const CANNOT_MANAGE = "Only project members and above can manage alerts";

/**
 * A rule's content: enabled switch, edit and delete, condition, channels, the metric preview and
 * the history. `onDeleted` runs after a successful
 * delete (the page navigates to the list, the panel tells its list).
 */
export function RuleDetail({
  rule,
  onDeleted,
}: {
  rule: Schema<"AlertRule">;
  onDeleted: () => void;
}) {
  const { org, project, data } = useProject();
  const queryClient = useQueryClient();
  const canEdit = canManageAlerts(data.role);
  const channels = useQuery(channelsQuery(org, project));
  const zone = useTimeZone();
  const events = $api.useInfiniteQuery(
    "get",
    "/api/v1/projects/{project}/alert-rules/{id}/events",
    alertEventsInit(org, project, rule.id),
    {
      pageParamName: "cursor",
      initialPageParam: null,
      getNextPageParam: (page) => page.next_cursor ?? undefined,
    },
  );
  const update = $api.useMutation("patch", "/api/v1/projects/{project}/alert-rules/{id}");
  const remove = $api.useMutation("delete", "/api/v1/projects/{project}/alert-rules/{id}");
  // Never cleared on close, so the dialog does not blank while it animates out.
  const [deleteOpen, setDeleteOpen] = useState(false);

  const history = events.data?.pages.flatMap((page) => page.data) ?? [];
  const updateProblem = problemOf(update.error);
  const planLimited = updateProblem?.status === 403 && updateProblem.code === "plan_limit";

  return (
    <div className="flex flex-col gap-5">
      <div className="flex flex-wrap items-start justify-between gap-3 rounded-lg border border-border/75 bg-foreground/[0.025] p-3.5">
        <div className="flex flex-col gap-1.5">
          <div className="flex items-center gap-2">
            <DisabledReason reason={canEdit ? undefined : CANNOT_MANAGE}>
              <Switch
                id="rule-enabled"
                checked={rule.enabled}
                disabled={!canEdit || update.isPending}
                onCheckedChange={(enabled) => {
                  update.mutate(
                    {
                      params: { path: { project: projectRef(org, project), id: rule.id } },
                      body: { enabled },
                    },
                    {
                      onSuccess: (next) => {
                        queryClient.setQueryData(
                          alertRuleQuery(org, project, rule.id).queryKey,
                          next,
                        );
                        void queryClient.invalidateQueries({
                          queryKey: alertRulesQuery(org, project).queryKey,
                        });
                      },
                    },
                  );
                }}
              />
            </DisabledReason>
            <Label htmlFor="rule-enabled">Enabled</Label>
          </div>
          <p className="text-caption text-muted-foreground">
            Disabling or changing the condition resets the state to OK.
          </p>
          {update.error ? (
            planLimited ? (
              <PlanLimitPrompt
                org={org}
                limit="max_alert_rules"
                detail={problemMessage(update.error, "Could not update the rule.")}
                hint="Disable another rule."
              />
            ) : (
              <FormError message={problemMessage(update.error, "Could not update the rule.")} />
            )
          ) : null}
        </div>
        <div className="flex items-center gap-2">
          <DisabledReason reason={canEdit ? undefined : CANNOT_MANAGE}>
            {canEdit ? (
              <Button asChild variant="outline" size="sm">
                <Link
                  to="/$org/$project/alerts/$ruleId/edit"
                  params={{ org, project, ruleId: rule.id }}
                >
                  Edit
                </Link>
              </Button>
            ) : (
              <Button type="button" variant="outline" size="sm" disabled>
                Edit
              </Button>
            )}
          </DisabledReason>
          <DisabledReason reason={canEdit ? undefined : CANNOT_MANAGE}>
            <Button
              type="button"
              variant="outline"
              size="sm"
              disabled={!canEdit}
              onClick={() => setDeleteOpen(true)}
            >
              Delete rule
            </Button>
          </DisabledReason>
        </div>
      </div>

      {rule.last_error ? (
        <p
          role="alert"
          className="rounded-lg border border-status-error/35 bg-status-error/10 px-3.5 py-2.5 text-body text-status-error"
        >
          The last evaluation failed: {rule.last_error}
        </p>
      ) : null}

      <div className="rounded-lg border bg-card p-3.5 card-elevated">
        <dl className="grid grid-cols-[max-content_1fr] gap-x-6 gap-y-2 text-body">
          <dt className="text-caption text-muted-foreground">Condition</dt>
          <dd className="font-mono text-caption text-foreground">
            {conditionSummary(rule.condition)}
          </dd>
          {rule.condition.issue_id !== undefined ? (
            <>
              <dt className="text-caption text-muted-foreground">Scope</dt>
              <dd>
                <IssueScopeLink issueId={rule.condition.issue_id} />
              </dd>
            </>
          ) : null}
          {rule.condition.source_id !== undefined ? (
            <>
              <dt className="text-caption text-muted-foreground">Scope</dt>
              <dd>
                <SourceScopeLink sourceId={rule.condition.source_id} />
              </dd>
            </>
          ) : null}
          <dt className="text-caption text-muted-foreground">Filter</dt>
          <dd>
            {rule.condition.filter ? (
              <span className="font-mono text-caption text-foreground">
                {rule.condition.filter}
              </span>
            ) : (
              <span className="text-muted-foreground">All traces</span>
            )}
          </dd>
          {rule.condition.min_count !== undefined ? (
            <>
              <dt className="text-caption text-muted-foreground">Minimum samples</dt>
              <dd className="font-mono tabular-nums">{rule.condition.min_count}</dd>
            </>
          ) : null}
          <dt className="text-caption text-muted-foreground">Last value</dt>
          <dd className="font-mono font-medium tabular-nums">
            {formatAlertValue(rule.condition, rule.last_value)}
          </dd>
          <dt className="text-caption text-muted-foreground">Samples</dt>
          <dd className="font-mono tabular-nums">{rule.last_count ?? "—"}</dd>
          <dt className="text-caption text-muted-foreground">Last evaluated</dt>
          <dd className="font-mono text-caption tabular-nums text-muted-foreground">
            {rule.last_evaluated_at ? (
              <TimeText value={rule.last_evaluated_at} style="date-minute" />
            ) : (
              "Never"
            )}
          </dd>
          <dt className="text-caption text-muted-foreground">Last fired</dt>
          <dd className="font-mono text-caption tabular-nums text-muted-foreground">
            {rule.last_fired_at ? (
              <TimeText value={rule.last_fired_at} style="date-minute" />
            ) : (
              "Never"
            )}
          </dd>
          <dt className="text-caption text-muted-foreground">Channels</dt>
          <dd>
            {channels.error ? (
              <span className="text-destructive">
                {problemMessage(channels.error, "Could not load the channels.")}
              </span>
            ) : (
              channelNames(rule.channel_ids, channels.data?.data)
            )}
          </dd>
          <dt className="text-caption text-muted-foreground">Reminders</dt>
          <dd>
            {rule.notify_while_firing
              ? `Every ${Math.round(rule.cooldown_s / 60)} minutes while firing`
              : "Off"}
          </dd>
        </dl>
      </div>

      <RulePreview org={org} project={project} values={formFromRule(rule)} />

      <div className="flex flex-col gap-3">
        <h2 className="text-body font-semibold text-foreground">History</h2>
        {events.error ? (
          <p role="alert" className="text-body text-destructive">
            {problemMessage(events.error, "Could not load the history.")}
          </p>
        ) : events.isPending ? (
          <>
            <Skeleton className="h-8 w-full" />
            <Skeleton className="h-8 w-full" />
          </>
        ) : history.length === 0 ? (
          <div className="rounded-lg border border-dashed border-border/75 bg-foreground/[0.015] px-4 py-6 text-center">
            <p className="text-body text-muted-foreground">
              No events yet. Events appear when the rule fires or resolves.
            </p>
          </div>
        ) : (
          <>
            <div className="overflow-hidden rounded-lg border bg-card card-elevated">
              <Table aria-label="Alert events">
                <TableHeader>
                  <TableRow>
                    <TableHead>Time</TableHead>
                    <TableHead>Event</TableHead>
                    <TableHead>Value</TableHead>
                    <TableHead>Window</TableHead>
                    <TableHead>Notifications</TableHead>
                  </TableRow>
                </TableHeader>
                <TableBody>
                  {history.map((event) => (
                    <TableRow key={event.id}>
                      <TableCell className="font-mono tabular-nums text-muted-foreground">
                        <span className="text-caption">
                          <TimeText value={event.created_at} style="date-minute" />
                        </span>
                      </TableCell>
                      <TableCell>
                        <EventKindBadge kind={event.kind} />
                      </TableCell>
                      <TableCell className="font-mono tabular-nums">
                        {event.value === undefined ? (
                          "—"
                        ) : (
                          <>
                            <span
                              className={
                                event.kind === "fired"
                                  ? "font-medium text-status-error"
                                  : "text-foreground"
                              }
                            >
                              {event.metric === rule.condition.metric
                                ? formatAlertValue(rule.condition, event.value)
                                : event.value.toFixed(3)}
                            </span>
                            {event.count !== undefined ? (
                              <span className="text-muted-foreground">
                                {" "}
                                · {event.count} {event.count === 1 ? "sample" : "samples"}
                              </span>
                            ) : null}
                          </>
                        )}
                      </TableCell>
                      <TableCell className="font-mono tabular-nums text-muted-foreground">
                        <span className="text-caption">
                          <EventWindow from={event.window_from} to={event.window_to} zone={zone} />
                        </span>
                      </TableCell>
                      <TableCell>
                        {event.deliveries.length === 0 ? (
                          <span className="text-muted-foreground">No channels</span>
                        ) : (
                          <ul className="flex flex-col gap-1">
                            {event.deliveries.map((delivery) => (
                              <li key={delivery.id} className="flex flex-wrap items-center gap-2">
                                <span className="font-medium text-foreground">
                                  {delivery.channel_name}
                                </span>
                                <DeliveryBadge status={delivery.status} />
                                {delivery.attempts > 1 ? (
                                  <span className="text-caption font-mono tabular-nums text-muted-foreground">
                                    {delivery.attempts} attempts
                                  </span>
                                ) : null}
                                {delivery.last_error ? (
                                  <span className="text-caption text-muted-foreground">
                                    {delivery.last_error}
                                  </span>
                                ) : null}
                              </li>
                            ))}
                          </ul>
                        )}
                      </TableCell>
                    </TableRow>
                  ))}
                </TableBody>
              </Table>
            </div>
            {events.hasNextPage ? (
              <div>
                <Button
                  type="button"
                  variant="outline"
                  size="sm"
                  disabled={events.isFetchingNextPage}
                  onClick={() => {
                    void events.fetchNextPage();
                  }}
                >
                  Load more
                </Button>
              </div>
            ) : null}
          </>
        )}
      </div>

      <ConfirmDialog
        open={deleteOpen}
        onOpenChange={setDeleteOpen}
        title="Delete alert rule?"
        description="Its history is deleted too."
        confirmLabel="Delete"
        destructive
        pending={remove.isPending}
        error={
          remove.error ? problemMessage(remove.error, "Could not delete the rule.") : undefined
        }
        onConfirm={() => {
          remove.mutate(
            { params: { path: { project: projectRef(org, project), id: rule.id } } },
            {
              onSuccess: () => {
                setDeleteOpen(false);
                remove.reset();
                void queryClient.invalidateQueries({
                  queryKey: alertRulesQuery(org, project).queryKey,
                });
                onDeleted();
              },
            },
          );
        }}
      />
    </div>
  );
}

/** The issue of an issue rule: its title, or its short id while it loads or fails. */
function IssueScopeLink({ issueId }: { issueId: string }) {
  const { org, project } = useProject();
  const issue = useQuery(issueQuery(org, project, issueId));
  return (
    <Link
      to="/$org/$project/issues/$issueId"
      params={{ org, project, issueId }}
      className="underline underline-offset-4"
    >
      {issue.data ? cutTitle(issue.data.title) : shortId(issueId)}
    </Link>
  );
}

/** The source of a source rule: its name, or its short id while it loads or fails. */
function SourceScopeLink({ sourceId }: { sourceId: string }) {
  const { org, project } = useProject();
  const source = useQuery(issueSourceQuery(org, project, sourceId));
  return (
    <Link
      to="/$org/$project/issue-sources/$sourceId"
      params={{ org, project, sourceId }}
      className="underline underline-offset-4"
    >
      {source.data ? source.data.name : shortId(sourceId)}
    </Link>
  );
}

/** "Team Slack, Pager webhook"; "—" while the channels load; "Deleted channel" for an unknown id. */
function channelNames(ids: string[], loaded: Schema<"NotificationChannel">[] | undefined): string {
  if (ids.length === 0) {
    return "None";
  }
  if (loaded === undefined) {
    return "—";
  }
  return ids
    .map((id) => loaded.find((channel) => channel.id === id)?.name ?? "Deleted channel")
    .join(", ");
}

function DeliveryBadge({ status }: { status: Schema<"DeliveryStatus"> }) {
  switch (status) {
    case "sent":
      return <StatusPill tone="ok">Sent</StatusPill>;
    case "failed":
      return <StatusPill tone="error">Failed</StatusPill>;
    case "pending":
      return <StatusPill tone="unset">Pending</StatusPill>;
  }
}

/** An event's window to the minute: "10:00 – 10:05", with the dates when its ends fall on
 *  different days in the shown zone ("11-18 23:55 – 11-19 00:05"). */
function EventWindow({ from, to, zone }: { from: string; to: string; zone: TimeZoneSetting }) {
  const style: TimeTextStyle =
    calendarDay(from, zone) === calendarDay(to, zone) ? "minute" : "date-minute";
  return (
    <>
      <TimeText value={from} style={style} />
      {" – "}
      <TimeText value={to} style={style} />
    </>
  );
}

/** The calendar day of an instant in the zone, or undefined for an unparsable value. */
function calendarDay(value: string, zone: TimeZoneSetting): string | undefined {
  const date = new Date(value);
  if (Number.isNaN(date.getTime())) {
    return undefined;
  }
  return zone === "utc"
    ? `${date.getUTCFullYear()}-${date.getUTCMonth()}-${date.getUTCDate()}`
    : `${date.getFullYear()}-${date.getMonth()}-${date.getDate()}`;
}
