import { Link } from "@tanstack/react-router";
import { memo } from "react";
import type { Schema } from "@/api/types";
import { useProject } from "@/components/shell/project-context";
import { Badge } from "@/components/ui/badge";
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from "@/components/ui/table";
import { Tooltip, TooltipContent, TooltipTrigger } from "@/components/ui/tooltip";
import { cn } from "@/lib/cn";
import { previewJson } from "@/lib/datasets";
import { deltaDirection, itemShortId } from "@/lib/experiments";

type DataType = Schema<"ScoreSummary">["data_type"];

const DELTA_PILL_CLASS = {
  better: "border-status-ok/25 bg-status-ok/12 text-status-ok",
  worse: "border-status-error/25 bg-status-error/12 text-status-error",
  same: "border-border/75 bg-foreground/[0.04] text-muted-foreground",
} as const;

/** The output preview of a cell: at most this many characters, shown in three lines. */
const OUTPUT_PREVIEW_CHARS = 300;

/** A column header: the experiment's name linked to its page, with "Baseline" on the first. */
export function ExperimentColumnHeader({
  experiment,
  baseline,
}: {
  experiment: Schema<"Experiment">;
  baseline: boolean;
}) {
  const { org, project } = useProject();
  return (
    <span className="flex flex-wrap items-center gap-x-2 gap-y-1">
      <Link
        to="/$org/$project/experiments"
        params={{ org, project }}
        search={{ experiment: experiment.id }}
        className="rounded-sm font-medium text-foreground underline-offset-4 outline-none hover:underline focus-visible:outline-2 focus-visible:outline-ring focus-visible:outline-offset-2 focus-visible:outline-solid"
      >
        {experiment.name}
      </Link>
      {baseline ? <Badge variant="secondary">Baseline</Badge> : null}
    </span>
  );
}

/** Score names in the baseline's order, then the names only the other experiments have. */
export function scoreNames(experiments: readonly Schema<"ExperimentSummary">[]): string[] {
  const names: string[] = [];
  for (const experiment of experiments) {
    for (const score of experiment.scores) {
      if (!names.includes(score.name)) {
        names.push(score.name);
      }
    }
  }
  return names;
}

/** The data type of each score name, from the first experiment that has it. */
export function scoreDataTypes(
  experiments: readonly Schema<"ExperimentSummary">[],
): ReadonlyMap<string, DataType> {
  const types = new Map<string, DataType>();
  for (const experiment of experiments) {
    for (const score of experiment.scores) {
      if (!types.has(score.name)) {
        types.set(score.name, score.data_type);
      }
    }
  }
  return types;
}

/** A click on a link or a button inside a row belongs to that control, not to the row. */
function isControl(target: EventTarget | null): boolean {
  return target instanceof Element && target.closest("a, button, [role='button']") !== null;
}

/**
 * The items of a comparison, one row each. The experiments come baseline first. A cell is
 * matched to its column by `experiment_id`, never by position (D-J-13); a column without a cell
 * shows "Not run". A row click calls `onOpenItem` with the item id.
 */
export function CompareTable({
  rows,
  experiments,
  onOpenItem,
}: {
  rows: Schema<"CompareRow">[];
  experiments: Schema<"ExperimentSummary">[];
  onOpenItem: (datasetItemId: string) => void;
}) {
  const baselineId = experiments[0]?.experiment.id;
  const dataTypes = scoreDataTypes(experiments);
  return (
    <div className="overflow-hidden rounded-lg border border-border/75 bg-card card-elevated">
      <Table aria-label="Items">
        <TableHeader>
          <TableRow>
            <TableHead>Item</TableHead>
            <TableHead>Input</TableHead>
            <TableHead>Expected</TableHead>
            {experiments.map((summary, index) => (
              <TableHead key={summary.experiment.id} className="border-l border-row-line">
                <ExperimentColumnHeader experiment={summary.experiment} baseline={index === 0} />
              </TableHead>
            ))}
          </TableRow>
        </TableHeader>
        <TableBody>
          {rows.map((row) => {
            const baselineCell = row.cells.find((cell) => cell.experiment_id === baselineId);
            return (
              <TableRow
                key={row.dataset_item_id}
                className="cursor-pointer"
                onClick={(event) => {
                  if (!isControl(event.target)) {
                    onOpenItem(row.dataset_item_id);
                  }
                }}
              >
                <TableCell className="align-top">
                  <span className="font-mono text-body text-muted-foreground">
                    {itemShortId(row.dataset_item_id)}
                  </span>
                </TableCell>
                <TableCell className="align-top">
                  <span className="block max-w-[200px] truncate font-mono text-body">
                    {previewJson(row.input)}
                  </span>
                </TableCell>
                <TableCell className="align-top">
                  <span className="block max-w-[200px] truncate font-mono text-body text-muted-foreground">
                    {previewJson(row.expected_output)}
                  </span>
                </TableCell>
                {experiments.map((summary, index) => {
                  const cell = row.cells.find(
                    (candidate) => candidate.experiment_id === summary.experiment.id,
                  );
                  return (
                    <TableCell
                      key={summary.experiment.id}
                      className={cn("border-l border-row-line", cellTint(cell))}
                    >
                      {cell === undefined ? (
                        <span className="text-body text-muted-foreground">Not run</span>
                      ) : (
                        <CellView
                          cell={cell}
                          baseline={index === 0}
                          baselineScores={index === 0 ? undefined : baselineCell?.scores}
                          dataTypes={dataTypes}
                        />
                      )}
                    </TableCell>
                  );
                })}
              </TableRow>
            );
          })}
        </TableBody>
      </Table>
    </div>
  );
}

/** The cell's background: red when regressed, green when improved (regressed wins). */
function cellTint(cell: Schema<"CompareCell"> | undefined): string {
  if (cell?.regressed) {
    return "bg-status-error/10 align-top";
  }
  if (cell?.improved) {
    return "bg-status-ok/10 align-top";
  }
  return "align-top";
}

const BASELINE_CHIP_CLASS =
  "rounded-full border border-border/75 bg-foreground/[0.04] px-2 py-0.5 leading-none font-mono text-caption whitespace-nowrap text-muted-foreground tabular-nums";

/** A score value of an item: "pass" or "fail" for a boolean score, three decimals otherwise. */
export function itemScoreText(value: number, dataType: DataType | undefined): string {
  if (dataType === "boolean") {
    return value === 1 ? "pass" : value === 0 ? "fail" : value.toFixed(3);
  }
  return value.toFixed(3);
}

/**
 * One cell: the output preview (two lines at most), the error, and the scores. The baseline
 * shows its scores side by side, its passing boolean scores counted in one "N pass" chip. A candidate shows only the scores whose difference to
 * the baseline's value for the item does not print as zero, as "name before → after" coloured by
 * direction, and "no change" when none differs. A ▲ or ▼ in the corner marks an improved or
 * regressed cell.
 */
const CellView = memo(function CellView({
  cell,
  baseline,
  baselineScores,
  dataTypes,
}: {
  cell: Schema<"CompareCell">;
  baseline: boolean;
  baselineScores: Record<string, number> | undefined;
  dataTypes: ReadonlyMap<string, DataType>;
}) {
  const scores = Object.entries(cell.scores);
  const passes = scores.filter(
    ([name, value]) => dataTypes.get(name) === "boolean" && value === 1,
  ).length;
  const changes = baseline
    ? []
    : scores.flatMap(([name, value]) => {
        const baseValue = baselineScores?.[name];
        const dataType = dataTypes.get(name);
        if (baseValue === undefined || dataType === undefined) {
          return [];
        }
        const direction = deltaDirection(value - baseValue, dataType);
        return direction === "same" ? [] : [{ name, value, baseValue, dataType, direction }];
      });
  return (
    <div className="flex max-w-sm flex-col gap-2">
      <div className="flex items-start justify-between gap-2">
        <div className="min-w-0 flex-1">
          {cell.output === undefined ? (
            <p className="text-body text-muted-foreground">No output</p>
          ) : (
            <p className="line-clamp-2 font-mono text-body whitespace-normal break-words">
              {previewJson(cell.output, OUTPUT_PREVIEW_CHARS)}
            </p>
          )}
        </div>
        {cell.improved || cell.regressed ? (
          <div className="flex shrink-0 items-center gap-1 pt-0.5">
            {cell.improved ? (
              <span
                title="Improved"
                className="inline-flex items-center rounded-full bg-status-ok/12 px-1.5 py-0.5 leading-none font-mono text-caption font-semibold text-status-ok"
              >
                ▲<span className="sr-only">Improved</span>
              </span>
            ) : null}
            {cell.regressed ? (
              <span
                title="Regressed"
                className="inline-flex items-center rounded-full bg-status-error/12 px-1.5 py-0.5 leading-none font-mono text-caption font-semibold text-status-error"
              >
                ▼<span className="sr-only">Regressed</span>
              </span>
            ) : null}
          </div>
        ) : null}
      </div>
      {cell.error === undefined ? null : (
        <Tooltip>
          <TooltipTrigger asChild>
            <Badge variant="destructive">Error</Badge>
          </TooltipTrigger>
          <TooltipContent>{cell.error}</TooltipContent>
        </Tooltip>
      )}
      {scores.length === 0 ? null : baseline ? (
        <div className="flex flex-wrap gap-1">
          {scores
            .filter(([name, value]) => !(dataTypes.get(name) === "boolean" && value === 1))
            .map(([name, value]) => (
              <span key={name} className={BASELINE_CHIP_CLASS}>
                {`${name} ${itemScoreText(value, dataTypes.get(name))}`}
              </span>
            ))}
          {passes === 0 ? null : <span className={BASELINE_CHIP_CLASS}>{`${passes} pass`}</span>}
        </div>
      ) : changes.length === 0 ? (
        <span className="text-caption text-muted-foreground">no change</span>
      ) : (
        <div className="flex flex-wrap gap-1">
          {changes.map((change) => (
            <Badge
              key={change.name}
              variant="outline"
              className={`leading-none font-mono whitespace-nowrap tabular-nums ${DELTA_PILL_CLASS[change.direction]}`}
            >
              {`${change.name} ${itemScoreText(change.baseValue, change.dataType)} → ${itemScoreText(change.value, change.dataType)}`}
            </Badge>
          ))}
        </div>
      )}
    </div>
  );
});
