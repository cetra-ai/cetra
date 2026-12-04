import { keepPreviousData } from "@tanstack/react-query";
import { createFileRoute, Link, useNavigate } from "@tanstack/react-router";
import { FlaskConical, Info, Loader2 } from "lucide-react";
import { useEffect, useRef, useState } from "react";
import { $api } from "@/api/client";
import { problemMessage, problemOf } from "@/api/problem";
import { compareInit } from "@/api/queries-experiments";
import type { Schema } from "@/api/types";
import { EmptyState } from "@/components/empty-state";
import { CompareItemSheet } from "@/components/experiments/compare-item-view";
import {
  CompareTable,
  ExperimentColumnHeader,
  scoreNames,
} from "@/components/experiments/compare-table";
import { ScoreAverageBadge } from "@/components/score-badge";
import { useProject } from "@/components/shell/project-context";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Skeleton } from "@/components/ui/skeleton";
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from "@/components/ui/table";
import { Tooltip, TooltipContent, TooltipTrigger } from "@/components/ui/tooltip";
import { isEmbedMode } from "@/lib/embed";
import {
  type CompareOnly,
  compareIdList,
  DEFAULT_THRESHOLD,
  deltaDirection,
  deltaText,
  headlineText,
  headlineValue,
  metadataTags,
  parseCompareSearch,
} from "@/lib/experiments";
import { formatCost, formatDuration, formatRelative } from "@/lib/format";

/** The threshold is written to the URL this long after the last keystroke. */
const THRESHOLD_DEBOUNCE_MS = 300;
/** The largest threshold the server accepts (D-J-13). */
const MAX_THRESHOLD = 1000;
const MINUS = "−";

const DELTA_PILL_CLASS = {
  better: "border-status-ok/25 bg-status-ok/12 text-status-ok",
  worse: "border-status-error/25 bg-status-error/12 text-status-error",
  same: "border-border/75 bg-foreground/[0.04] text-muted-foreground",
} as const;

/** The segmented control of `only`: undefined is every item. */
const ONLY_OPTIONS: { value: CompareOnly | undefined; label: string }[] = [
  { value: undefined, label: "All" },
  { value: "regressed", label: "Regressed" },
  { value: "improved", label: "Improved" },
  { value: "changed", label: "Changed" },
];

/** The message of an empty item list, per `only`. */
const EMPTY_MESSAGE: Record<CompareOnly, string> = {
  regressed: "No regressions at this threshold",
  improved: "No improvements at this threshold",
  changed: "No changes at this threshold",
};

export const Route = createFileRoute("/$org/$project/experiments/compare")({
  validateSearch: (search) => parseCompareSearch(search),
  component: ComparePage,
});

function ComparePage() {
  const { org, project } = useProject();
  const { ids } = Route.useSearch();
  if (compareIdList(ids).length < 2) {
    return (
      <div className="mx-auto flex w-full max-w-3xl flex-1 flex-col gap-6 px-4 py-6">
        <EmptyState
          icon={FlaskConical}
          title="Pick experiments to compare"
          description="Select two to four experiments of the same dataset on the Experiments page."
        />
        <div className="flex justify-center">
          <Button type="button" variant="outline" asChild>
            <Link to="/$org/$project/experiments" params={{ org, project }} search={{}}>
              Go to Experiments
            </Link>
          </Button>
        </div>
      </div>
    );
  }
  return <CompareView />;
}

function CompareView() {
  const { org, project } = useProject();
  const search = Route.useSearch();
  const navigate = useNavigate();
  const threshold = search.threshold ?? DEFAULT_THRESHOLD;
  const query = $api.useInfiniteQuery(
    "get",
    "/api/v1/projects/{project}/experiments/compare",
    compareInit(org, project, compareIdList(search.ids), threshold, search.only),
    {
      pageParamName: "cursor",
      initialPageParam: null,
      getNextPageParam: (page) => page.next_cursor ?? undefined,
      placeholderData: keepPreviousData,
    },
  );

  const backLink = (
    <Link
      to="/$org/$project/experiments"
      params={{ org, project }}
      search={{}}
      className="w-fit rounded-sm text-body text-muted-foreground underline-offset-4 outline-none hover:underline focus-visible:outline-2 focus-visible:outline-ring focus-visible:outline-offset-2 focus-visible:outline-solid"
    >
      Experiments
    </Link>
  );

  // With no page loaded, a refused comparison (400) and a hidden experiment (404) are shown on the
  // page and anything else goes to the error boundary. After a page, a failed "Load more" is shown
  // next to the button.
  const hasPages = query.data !== undefined;
  const failure = hasPages ? undefined : (query.error ?? undefined);
  const nextPageFailure = hasPages ? (query.error ?? undefined) : undefined;
  const failureStatus = problemOf(failure)?.status;
  if (failure !== undefined && failureStatus !== 400 && failureStatus !== 404) {
    throw failure;
  }
  const failed = failure !== undefined;

  // Every page repeats the summaries, deltas and warnings, so the first one holds them.
  const first = query.data?.pages[0];
  const experiments = first?.experiments ?? [];
  const rows = query.data?.pages.flatMap((page) => page.rows) ?? [];
  const selected =
    search.item === undefined ? undefined : rows.find((row) => row.dataset_item_id === search.item);

  function setOnly(only: CompareOnly | undefined) {
    void navigate({
      to: "/$org/$project/experiments/compare",
      params: { org, project },
      search: (prev) => ({ ...prev, ids: prev.ids ?? "", only }),
    });
  }

  function openItem(datasetItemId: string | undefined) {
    void navigate({
      to: "/$org/$project/experiments/compare",
      params: { org, project },
      search: (prev) => ({ ...prev, ids: prev.ids ?? "", item: datasetItemId }),
    });
  }

  // Up and down move to the neighbouring loaded item; past the ends nothing happens.
  function stepItem(delta: 1 | -1) {
    const index = rows.findIndex((row) => row.dataset_item_id === search.item);
    const next = rows[index + delta];
    if (index !== -1 && next !== undefined) {
      openItem(next.dataset_item_id);
    }
  }

  return (
    <div className="flex h-full min-h-0 w-full flex-col">
      <div className="flex min-h-9 shrink-0 flex-wrap items-center gap-2 border-b border-border/75 bg-surface/45 px-3 py-1.5">
        {isEmbedMode() ? null : (
          <>
            {backLink}
            <span aria-hidden="true" className="text-muted-foreground/60">
              /
            </span>
          </>
        )}
        <h2 className="text-ui font-medium">Compare experiments</h2>
        {failed ? null : (
          <>
            <fieldset
              aria-label="Show"
              className="m-0 inline-flex min-w-0 flex-wrap items-center gap-0.5 rounded-md border border-border/70 bg-foreground/[0.04] p-0.5"
            >
              {ONLY_OPTIONS.map((option) => {
                const active = search.only === option.value;
                return (
                  <Button
                    key={option.label}
                    type="button"
                    size="xs"
                    variant="ghost"
                    aria-pressed={active}
                    className={
                      active
                        ? "bg-card text-foreground shadow-xs font-medium hover:bg-card"
                        : "font-normal text-muted-foreground hover:bg-transparent hover:text-foreground"
                    }
                    onClick={() => {
                      setOnly(option.value);
                    }}
                  >
                    {option.label}
                  </Button>
                );
              })}
            </fieldset>
            <div className="ml-auto">
              <ThresholdInput threshold={threshold} />
            </div>
          </>
        )}
      </div>

      <div className="flex min-h-0 flex-1 flex-col gap-4 overflow-auto px-3 py-3">
        {failed ? (
          <div
            role="alert"
            className="rounded-lg border border-status-error/30 bg-status-error/10 px-3 py-2 text-body"
          >
            {failureStatus === 404
              ? "One of these experiments was not found. It may have been deleted or be outside your plan's data window."
              : problemMessage(failure, "These experiments cannot be compared")}
          </div>
        ) : null}

        {first?.warnings.map((warning) => (
          <p
            key={warning}
            role="status"
            className="rounded-lg border border-status-warn/30 bg-status-warn/10 px-3 py-2 text-body text-status-warn"
          >
            {formatWarning(warning, experiments)}
          </p>
        ))}

        {query.isPending ? (
          <>
            <Skeleton className="h-8 w-full" />
            <Skeleton className="h-8 w-full" />
          </>
        ) : failed ? null : (
          <>
            <CompareSummary
              experiments={experiments}
              deltas={first?.deltas ?? []}
              onOnly={setOnly}
            />
            <section className="flex flex-col gap-3">
              {rows.length > 0 ? (
                <CompareTable rows={rows} experiments={experiments} onOpenItem={openItem} />
              ) : query.hasNextPage ? null : (
                <p className="text-ui text-muted-foreground">
                  {search.only === undefined ? "No items to compare" : EMPTY_MESSAGE[search.only]}
                </p>
              )}
              {nextPageFailure === undefined ? null : (
                <p role="alert" className="text-ui text-status-error">
                  {problemMessage(nextPageFailure, "The next page could not be loaded")}
                </p>
              )}
              {query.hasNextPage ? (
                <Button
                  type="button"
                  variant="outline"
                  className="w-fit"
                  disabled={query.isFetchingNextPage}
                  onClick={() => {
                    void query.fetchNextPage();
                  }}
                >
                  {query.isFetchingNextPage ? <Loader2 className="animate-spin" /> : null}
                  Load more
                </Button>
              ) : null}
            </section>
          </>
        )}
      </div>

      <CompareItemSheet
        row={failed ? undefined : selected}
        experiments={experiments}
        onStep={stepItem}
        onClose={() => {
          openItem(undefined);
        }}
      />
    </div>
  );
}

/** Replaces raw experiment UUIDs in a warning string with their display names and fixes singular item grammar. */
function formatWarning(
  warning: string,
  experiments: readonly Schema<"ExperimentSummary">[],
): string {
  let text = warning;
  for (const summary of experiments) {
    text = text.replaceAll(summary.experiment.id, summary.experiment.name);
  }
  return text
    .replace(/\b1 items are\b/g, "1 item is")
    .replace(/\b1 items have\b/g, "1 item has")
    .replace(/\b1 items\b/g, "1 item");
}

/** The draft as a threshold: a number in [0, 1000], or undefined when empty, not a number or out of range. */
function draftThreshold(draft: string): number | undefined {
  if (draft.trim() === "") {
    return undefined;
  }
  const value = Number(draft);
  return Number.isFinite(value) && value >= 0 && value <= MAX_THRESHOLD ? value : undefined;
}

/**
 * The regression threshold: written to `?threshold` after the typing pauses. When the URL changes
 * the draft takes the new value, unless the input has focus (the user is typing). Its help text
 * is in a tooltip.
 */
function ThresholdInput({ threshold }: { threshold: number }) {
  const { org, project } = useProject();
  const navigate = useNavigate();
  const [draft, setDraft] = useState(String(threshold));
  const inputRef = useRef<HTMLInputElement>(null);
  const invalid = draft.trim() !== "" && draftThreshold(draft) === undefined;

  useEffect(() => {
    if (document.activeElement !== inputRef.current) {
      setDraft(String(threshold));
    }
  }, [threshold]);

  useEffect(() => {
    const value = draftThreshold(draft);
    if (value === undefined || value === threshold) {
      return;
    }
    const timer = window.setTimeout(() => {
      void navigate({
        to: "/$org/$project/experiments/compare",
        params: { org, project },
        search: (prev) => ({ ...prev, ids: prev.ids ?? "", threshold: value }),
      });
    }, THRESHOLD_DEBOUNCE_MS);
    return () => window.clearTimeout(timer);
  }, [draft, threshold, navigate, org, project]);

  return (
    <div className="flex items-center gap-1">
      <span className="text-body text-muted-foreground">Threshold</span>
      <Input
        ref={inputRef}
        id="regression-threshold"
        type="number"
        aria-label="Regression threshold"
        aria-invalid={invalid || undefined}
        aria-describedby={invalid ? "regression-threshold-range" : undefined}
        className="h-7 w-20 border-border/50 bg-foreground/[0.04] font-mono text-caption md:text-caption tabular-nums"
        step={0.05}
        min={0}
        max={MAX_THRESHOLD}
        value={draft}
        onChange={(event) => {
          setDraft(event.target.value);
        }}
      />
      <Tooltip>
        <TooltipTrigger asChild>
          <Button type="button" variant="ghost" size="icon-xs" aria-label="About the threshold">
            <Info />
          </Button>
        </TooltipTrigger>
        <TooltipContent className="max-w-xs text-body">
          A score that drops by more than this, or a new error, marks a regression. A score that
          rises by more than this, or a fixed error, marks an improvement. Higher scores are better.
        </TooltipContent>
      </Tooltip>
      {invalid ? (
        <span id="regression-threshold-range" className="text-caption text-status-error">
          Between 0 and 1000
        </span>
      ) : null}
    </div>
  );
}

/** The difference of a lower-is-better value to the baseline's, coloured: a rise is worse. */
function LowerIsBetter({
  value,
  base,
  format,
}: {
  value: number | undefined;
  base: number | undefined;
  format: (value: number) => string;
}) {
  if (value === undefined) {
    return <span>—</span>;
  }
  if (base === undefined || value === base) {
    return <span className="tabular-nums">{format(value)}</span>;
  }
  const difference = value - base;
  const sign = difference > 0 ? "+" : MINUS;
  const direction = difference > 0 ? "worse" : "better";
  return (
    <span className="flex flex-wrap items-center gap-2 font-mono tabular-nums">
      <span>{format(value)}</span>
      <Badge variant="outline" className={`font-mono ${DELTA_PILL_CLASS[direction]}`}>
        {`${sign}${format(Math.abs(difference))}`}
      </Badge>
    </span>
  );
}

/**
 * One experiment's column header on one line: its name, "Baseline" on the first, then its
 * metadata values the name does not already hold and its creation time, muted
 * ("extract-invoice v4 · gemini-2.5-flash · 16d ago"). Each value's key is in its tooltip.
 */
function ExperimentHeader({
  summary,
  baseline,
}: {
  summary: Schema<"ExperimentSummary">;
  baseline: boolean;
}) {
  const tags = metadataTags(summary.experiment.metadata).filter(
    ([, text]) => !summary.experiment.name.includes(text),
  );
  return (
    <div className="flex flex-wrap items-center gap-x-2 gap-y-1">
      <ExperimentColumnHeader experiment={summary.experiment} baseline={baseline} />
      <span className="text-caption font-normal text-muted-foreground">
        {tags.map(([key, text]) => (
          <span key={key} title={key}>
            {`· ${text} `}
          </span>
        ))}
        {`· ${formatRelative(summary.experiment.created_at, Date.now())}`}
      </span>
    </div>
  );
}

/**
 * Whether a score row changed: a candidate's delta prints as non-zero, or a candidate improved
 * or regressed an item on it.
 */
function scoreChanged(
  name: string,
  dataType: Schema<"ScoreSummary">["data_type"] | undefined,
  deltas: readonly Schema<"ScoreDeltas">[],
): boolean {
  return deltas.some((entry) => {
    const delta = entry.scores[name];
    if (delta === undefined) {
      return false;
    }
    return (
      delta.improved > 0 ||
      delta.regressed > 0 ||
      (dataType !== undefined && deltaDirection(delta.delta, dataType) !== "same")
    );
  });
}

/** The most items a candidate's score deltas compared: the n shown once per candidate. */
function comparedItems(entry: Schema<"ScoreDeltas">): number {
  return Math.max(0, ...Object.values(entry.scores).map((delta) => delta.n_compared));
}

/**
 * The summary: one row per score, one column per experiment. A candidate's cell shows, on one
 * line, its value, its delta to the baseline, its improved count and its regressed count when
 * there is one; a baseline cell shows its value. A row that changed is tinted with its name in
 * bold; a row that did not is muted and its candidates say "no change". Errors, latency and cost
 * follow, each with the candidate's difference (lower is better). Above the table, each
 * candidate's improved and regressed item counts (a click on one sets `only`) and how many items
 * it compared.
 */
function CompareSummary({
  experiments,
  deltas,
  onOnly,
}: {
  experiments: Schema<"ExperimentSummary">[];
  deltas: Schema<"ScoreDeltas">[];
  onOnly: (only: CompareOnly) => void;
}) {
  if (experiments.length === 0) {
    return null;
  }
  const baseline = experiments[0];
  const names = scoreNames(experiments);
  return (
    <div className="flex flex-col gap-2">
      <div className="flex flex-wrap gap-x-6 gap-y-1 text-body">
        {experiments.slice(1).map((summary) => {
          const entry = deltas.find(
            (candidate) => candidate.experiment_id === summary.experiment.id,
          );
          if (entry === undefined) {
            return null;
          }
          return (
            <span key={summary.experiment.id} className="flex flex-wrap items-center gap-1">
              <span className="font-medium">{summary.experiment.name}:</span>
              <Button
                type="button"
                variant="ghost"
                size="xs"
                className="text-status-ok"
                onClick={() => {
                  onOnly("improved");
                }}
              >
                {`${entry.improved_items} improved`}
              </Button>
              <span className="text-muted-foreground">·</span>
              <Button
                type="button"
                variant="ghost"
                size="xs"
                className="text-status-error"
                onClick={() => {
                  onOnly("regressed");
                }}
              >
                {`${entry.regressed_items} regressed`}
              </Button>
              <span className="text-muted-foreground">{`items · ${comparedItems(entry)} compared`}</span>
            </span>
          );
        })}
      </div>
      <div className="overflow-hidden rounded-lg border border-border/75 bg-card card-elevated">
        <Table aria-label="Scores">
          <TableHeader>
            <TableRow>
              <TableHead>Score</TableHead>
              {experiments.map((summary, index) => (
                <TableHead key={summary.experiment.id}>
                  <ExperimentHeader summary={summary} baseline={index === 0} />
                </TableHead>
              ))}
            </TableRow>
          </TableHeader>
          <TableBody>
            {names.map((name) => {
              const dataType = experiments
                .flatMap((experiment) => experiment.scores)
                .find((score) => score.name === name)?.data_type;
              const changed = scoreChanged(name, dataType, deltas);
              return (
                <TableRow
                  key={name}
                  data-changed={changed ? "" : undefined}
                  className={changed ? "bg-muted/50" : "text-muted-foreground"}
                >
                  <TableCell className={changed ? "font-semibold" : "font-normal"}>
                    {name}
                  </TableCell>
                  {experiments.map((summary, index) => {
                    const score = summary.scores.find((candidate) => candidate.name === name);
                    if (score === undefined) {
                      return (
                        <TableCell key={summary.experiment.id} className="text-muted-foreground">
                          —
                        </TableCell>
                      );
                    }
                    const entry =
                      index === 0
                        ? undefined
                        : deltas.find(
                            (candidate) => candidate.experiment_id === summary.experiment.id,
                          );
                    const delta = entry?.scores[name];
                    const avg = headlineValue(score);
                    const value =
                      avg === undefined ? (
                        <span className="font-mono tabular-nums">{headlineText(score)}</span>
                      ) : (
                        <ScoreAverageBadge
                          name={name}
                          avg={avg}
                          dataType={score.data_type}
                          text={headlineText(score)}
                        />
                      );
                    return (
                      <TableCell key={summary.experiment.id}>
                        <span className="flex flex-wrap items-center gap-2">
                          {value}
                          {delta === undefined || dataType === undefined ? null : !changed ? (
                            <span className="text-caption">no change</span>
                          ) : (
                            <>
                              <Badge
                                variant="outline"
                                className={`font-mono ${DELTA_PILL_CLASS[deltaDirection(delta.delta, dataType)]}`}
                              >
                                {deltaText(delta.delta, dataType)}
                                <span className="sr-only"> versus baseline</span>
                              </Badge>
                              <span
                                className="font-mono text-caption text-status-ok tabular-nums"
                                title={`${delta.improved} improved`}
                              >
                                {`▲ ${delta.improved}`}
                                <span className="sr-only"> improved</span>
                              </span>
                              {delta.regressed === 0 ? null : (
                                <span
                                  className="font-mono text-caption text-status-error tabular-nums"
                                  title={`${delta.regressed} regressed`}
                                >
                                  {`▼ ${delta.regressed}`}
                                  <span className="sr-only"> regressed</span>
                                </span>
                              )}
                            </>
                          )}
                        </span>
                      </TableCell>
                    );
                  })}
                </TableRow>
              );
            })}
            <TableRow>
              <TableCell>Errors</TableCell>
              {experiments.map((summary, index) => (
                <TableCell key={summary.experiment.id}>
                  <LowerIsBetter
                    value={summary.error_count}
                    base={index === 0 ? undefined : baseline?.error_count}
                    format={String}
                  />
                </TableCell>
              ))}
            </TableRow>
            <TableRow>
              <TableCell>Latency p50</TableCell>
              {experiments.map((summary, index) => (
                <TableCell key={summary.experiment.id}>
                  <LowerIsBetter
                    value={summary.latency_p50_ns}
                    base={index === 0 ? undefined : baseline?.latency_p50_ns}
                    format={formatDuration}
                  />
                </TableCell>
              ))}
            </TableRow>
            <TableRow>
              <TableCell>Cost</TableCell>
              {experiments.map((summary, index) => (
                <TableCell key={summary.experiment.id}>
                  <LowerIsBetter
                    value={summary.cost_total}
                    base={index === 0 ? undefined : baseline?.cost_total}
                    format={(value) => formatCost(value)}
                  />
                </TableCell>
              ))}
            </TableRow>
          </TableBody>
        </Table>
      </div>
    </div>
  );
}
