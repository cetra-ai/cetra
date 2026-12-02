import { ChevronDown, ChevronUp } from "lucide-react";
import type { KeyboardEvent, ReactNode } from "react";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import type { TraceMode } from "@/lib/search/traces";

type TreeControls = {
  query: string;
  onQuery: (value: string) => void;
  matchLabel: string;
  onPrevious: () => void;
  onNext: () => void;
  errorsOnly: boolean;
  onErrorsOnly: (on: boolean) => void;
  onExpandAll: () => void;
  onCollapseDepth: () => void;
  /** Timeline only: the zoom controls are left out when these are not given. */
  onFit?: () => void;
  zoomLabel?: string;
};

export function TreeToolbar({
  mode,
  onMode,
  end,
  ...tree
}: {
  mode: TraceMode;
  onMode: (mode: TraceMode) => void;
  /** Shown at the right end of the bar, such as the Transcript's Full width toggle. */
  end?: ReactNode;
} & Partial<TreeControls>) {
  const controls = treeControls(tree);
  return (
    <div className="flex min-h-9 shrink-0 flex-nowrap items-center gap-1 overflow-x-auto border-b px-2.5 py-1">
      <ModeToggle mode={mode} onMode={onMode} />
      {controls ? <TreeControls controls={controls} /> : null}
      {end ? (
        <>
          <span className="flex-1" />
          {end}
        </>
      ) : null}
    </div>
  );
}

function ModeToggle({ mode, onMode }: { mode: TraceMode; onMode: (mode: TraceMode) => void }) {
  const item = (active: boolean) =>
    `h-6 rounded-[4px] px-1.5 ${
      active
        ? "bg-muted font-medium text-foreground hover:bg-muted"
        : "font-normal text-muted-foreground hover:bg-transparent hover:text-foreground"
    }`;
  return (
    <div
      role="radiogroup"
      aria-label="Trace view"
      className="inline-flex shrink-0 items-center rounded-md border border-border/70 bg-foreground/[0.04] p-0.5"
    >
      <Button
        type="button"
        role="radio"
        size="xs"
        variant="ghost"
        aria-checked={mode === "tree"}
        className={item(mode === "tree")}
        onClick={() => onMode("tree")}
      >
        <span className="text-caption">Tree</span>
      </Button>
      <Button
        type="button"
        role="radio"
        size="xs"
        variant="ghost"
        aria-checked={mode === "timeline"}
        className={item(mode === "timeline")}
        onClick={() => onMode("timeline")}
      >
        <span className="text-caption">Timeline</span>
      </Button>
      <Button
        type="button"
        role="radio"
        size="xs"
        variant="ghost"
        aria-checked={mode === "transcript"}
        className={item(mode === "transcript")}
        onClick={() => onMode("transcript")}
      >
        <span className="text-caption">Transcript</span>
      </Button>
    </div>
  );
}

function TreeControls({ controls }: { controls: TreeControls }) {
  function onSearchKey(event: KeyboardEvent<HTMLInputElement>) {
    if (event.key !== "Enter") return;
    event.preventDefault();
    if (event.shiftKey) controls.onPrevious();
    else controls.onNext();
  }

  const hasQuery = controls.query.trim().length > 0;

  return (
    <>
      <Input
        value={controls.query}
        type="search"
        aria-label="Search spans"
        placeholder="Search spans…"
        className="h-6 w-28 min-w-[72px] max-w-[160px] flex-1 border-border/50 bg-foreground/[0.04] text-caption focus-visible:border-ring focus-visible:bg-background md:text-caption dark:bg-foreground/[0.04] dark:focus-visible:bg-background"
        onChange={(event) => controls.onQuery(event.target.value)}
        onKeyDown={onSearchKey}
      />
      {hasQuery ? (
        <>
          <span className="num shrink-0 font-mono text-caption text-muted-foreground">
            {controls.matchLabel}
          </span>
          <Button
            type="button"
            variant="ghost"
            size="icon-xs"
            aria-label="Previous match"
            onClick={controls.onPrevious}
          >
            <ChevronUp />
          </Button>
          <Button
            type="button"
            variant="ghost"
            size="icon-xs"
            aria-label="Next match"
            onClick={controls.onNext}
          >
            <ChevronDown />
          </Button>
        </>
      ) : null}
      <Button
        type="button"
        variant={controls.errorsOnly ? "secondary" : "ghost"}
        size="xs"
        aria-pressed={controls.errorsOnly}
        className={
          controls.errorsOnly
            ? "shrink-0 px-1.5 font-medium"
            : "shrink-0 px-1.5 font-normal text-foreground/75 hover:text-foreground"
        }
        onClick={() => controls.onErrorsOnly(!controls.errorsOnly)}
      >
        <span className="text-caption">Errors only</span>
      </Button>
      <Button
        type="button"
        variant="ghost"
        size="xs"
        className="shrink-0 px-1.5 font-normal text-foreground/75 hover:text-foreground"
        onClick={controls.onExpandAll}
      >
        <span className="text-caption">Expand all</span>
      </Button>
      <Button
        type="button"
        variant="ghost"
        size="xs"
        aria-label="Collapse to depth 1"
        className="shrink-0 px-1.5 font-normal text-foreground/75 hover:text-foreground"
        onClick={controls.onCollapseDepth}
      >
        <span className="text-caption">Collapse</span>
      </Button>
      {controls.zoomLabel !== undefined && controls.onFit ? (
        <>
          <span className="min-w-2 flex-1" />
          <span className="num shrink-0 font-mono text-caption text-muted-foreground">
            {controls.zoomLabel}
          </span>
          <Button
            type="button"
            variant="outline"
            size="xs"
            className="shrink-0 px-1.5 font-normal text-foreground/85 hover:text-foreground"
            onClick={controls.onFit}
          >
            <span className="text-caption">Fit</span>
          </Button>
        </>
      ) : null}
    </>
  );
}

function treeControls(props: Partial<TreeControls>): TreeControls | undefined {
  if (
    props.query === undefined ||
    !props.onQuery ||
    props.matchLabel === undefined ||
    !props.onPrevious ||
    !props.onNext ||
    props.errorsOnly === undefined ||
    !props.onErrorsOnly ||
    !props.onExpandAll ||
    !props.onCollapseDepth
  ) {
    return undefined;
  }
  return {
    query: props.query,
    onQuery: props.onQuery,
    matchLabel: props.matchLabel,
    onPrevious: props.onPrevious,
    onNext: props.onNext,
    errorsOnly: props.errorsOnly,
    onErrorsOnly: props.onErrorsOnly,
    onExpandAll: props.onExpandAll,
    onCollapseDepth: props.onCollapseDepth,
    onFit: props.onFit,
    zoomLabel: props.zoomLabel,
  };
}
