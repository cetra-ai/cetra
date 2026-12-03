import { ListFilter } from "lucide-react";
import { type PointerEvent as ReactPointerEvent, useEffect, useRef, useState } from "react";
import { FacetSection } from "@/components/facets/facet-section";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { splitConjuncts } from "@/lib/dsl/dsl";
import { isEmbedMode } from "@/lib/embed";
import { FACETS, type FacetDef, type FacetView } from "@/lib/facets";

/** The window and flags a facet's counts are taken over: the list's own (D1, D3). */
export type FacetScope = {
  from: string;
  to: string;
  includeEval: boolean;
  includeExperiments: boolean;
  search?: string;
};

/** The props every section body takes. `filter` is the list's whole filter text. */
export type FacetBodyProps = {
  view: FacetView;
  def: FacetDef;
  filter: string;
  onFilter: (text: string) => void;
  scope: FacetScope;
};

const OPEN_KEY = "cetra.facets.open";
const WIDTH_KEY = "cetra.facets.width";
const WIDTH_DEFAULT = 248;
const WIDTH_MIN = 180;
const WIDTH_MAX = 420;
const WIDTH_KEY_STEP = 16;
const SLIDE_MS = 180;

function prefersReducedMotion(): boolean {
  try {
    return window.matchMedia?.("(prefers-reduced-motion: reduce)").matches ?? false;
  } catch {
    return false;
  }
}

function clampWidth(value: number): number {
  return Math.min(WIDTH_MAX, Math.max(WIDTH_MIN, Math.round(value)));
}

function readStoredWidth(): number {
  const raw = readStored(WIDTH_KEY);
  if (raw === null) {
    return WIDTH_DEFAULT;
  }
  const value = Number(raw);
  return Number.isFinite(value) && value >= WIDTH_MIN && value <= WIDTH_MAX
    ? Math.round(value)
    : WIDTH_DEFAULT;
}

function expandedKey(view: FacetView): string {
  return `cetra.facets.${view}.expanded`;
}

function readStored(key: string): string | null {
  try {
    return window.localStorage.getItem(key);
  } catch {
    // Blocked storage: the panel keeps its defaults for this page view.
    return null;
  }
}

function writeStored(key: string, value: string): void {
  try {
    window.localStorage.setItem(key, value);
  } catch {
    // Blocked storage: the choice lasts until the page is left.
  }
}

/** Whether the facet panel is open. Defaults to open; kept per browser (D3). */
export function useFacetsOpen(): [boolean, (open: boolean) => void] {
  const [open, setOpenState] = useState(() =>
    isEmbedMode() ? false : readStored(OPEN_KEY) !== "0",
  );
  function setOpen(next: boolean) {
    setOpenState(next);
    if (!isEmbedMode()) {
      writeStored(OPEN_KEY, next ? "1" : "0");
    }
  }
  return [open, setOpen];
}

/** The expanded section ids of a view: the stored choice, else the config's `defaultOpen` ones. */
function readExpanded(view: FacetView): string[] {
  const defaults = FACETS[view].filter((def) => def.defaultOpen === true).map((def) => def.id);
  const stored = readStored(expandedKey(view));
  if (stored === null) {
    return defaults;
  }
  try {
    const parsed: unknown = JSON.parse(stored);
    return Array.isArray(parsed) && parsed.every((item) => typeof item === "string")
      ? parsed
      : defaults;
  } catch {
    return defaults;
  }
}

/** The top-level conjunct count. A filter that cannot be split counts as one (never throws). */
function conjunctCount(filter: string): number {
  try {
    return splitConjuncts(filter).length;
  } catch {
    return filter.trim().length > 0 ? 1 : 0;
  }
}

/** The "Filters" button of row 2. Its badge counts the top-level conjuncts of the filter. */
export function FiltersToggle({
  open,
  onOpenChange,
  filter,
}: {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  filter: string;
}) {
  const count = conjunctCount(filter);
  return (
    <Button
      type="button"
      variant="outline"
      size="xs"
      aria-pressed={open}
      onClick={() => onOpenChange(!open)}
      className="font-normal text-foreground/85 hover:text-foreground"
    >
      <ListFilter />
      <span className="text-body">Filters</span>
      {count > 0 ? (
        <>
          {" "}
          <span className="rounded-sm bg-muted px-1 tabular-nums">{count}</span>{" "}
          <span className="sr-only">active</span>
        </>
      ) : null}
    </Button>
  );
}

/** The facet sidebar beside a list (D3). */
export function FacetPanel({
  open = true,
  view,
  filter,
  onFilter,
  scope,
  note,
}: {
  /** Whether the panel is open. Animates width and unmounts its body after closing so closed panels fetch nothing. */
  open?: boolean;
  view: FacetView;
  filter: string;
  onFilter: (text: string) => void;
  scope: FacetScope;
  /** A muted line at the top, e.g. "Counts are traces" on the users list. */
  note?: string;
}) {
  const [search, setSearch] = useState("");
  const [expanded, setExpanded] = useState(() => readExpanded(view));
  const [width, setWidth] = useState(readStoredWidth);
  const [resizing, setResizing] = useState(false);
  const [mounted, setMounted] = useState(open);
  const dragCleanupRef = useRef<(() => void) | null>(null);
  if (open && !mounted) {
    setMounted(true);
  }
  useEffect(() => {
    if (!open) {
      dragCleanupRef.current?.();
      dragCleanupRef.current = null;
      setResizing(false);
    }
  }, [open]);
  useEffect(() => {
    return () => {
      dragCleanupRef.current?.();
      dragCleanupRef.current = null;
    };
  }, []);
  useEffect(() => {
    if (open || !mounted) {
      return;
    }
    if (prefersReducedMotion()) {
      setMounted(false);
      return;
    }
    const timer = window.setTimeout(() => setMounted(false), SLIDE_MS);
    return () => window.clearTimeout(timer);
  }, [open, mounted]);

  const needle = search.trim().toLowerCase();
  const defs = FACETS[view].filter((def) => def.label.toLowerCase().includes(needle));

  function toggle(id: string) {
    const next = expanded.includes(id) ? expanded.filter((item) => item !== id) : [...expanded, id];
    setExpanded(next);
    writeStored(expandedKey(view), JSON.stringify(next));
  }

  function commitWidth(next: number) {
    const clamped = clampWidth(next);
    setWidth(clamped);
    writeStored(WIDTH_KEY, String(clamped));
  }

  function onResizePointerDown(event: ReactPointerEvent<HTMLDivElement>) {
    event.preventDefault();
    dragCleanupRef.current?.();
    const handle = event.currentTarget;
    handle.setPointerCapture?.(event.pointerId);
    setResizing(true);
    const startX = event.clientX;
    const startWidth = width;
    const move = (moveEvent: PointerEvent) => {
      setWidth(clampWidth(startWidth + (moveEvent.clientX - startX)));
    };
    const cleanup = () => {
      handle.removeEventListener("pointermove", move);
      handle.removeEventListener("pointerup", stop);
      handle.removeEventListener("pointercancel", stop);
      dragCleanupRef.current = null;
    };
    const stop = (upEvent: PointerEvent) => {
      cleanup();
      setResizing(false);
      commitWidth(startWidth + (upEvent.clientX - startX));
    };
    dragCleanupRef.current = cleanup;
    handle.addEventListener("pointermove", move);
    handle.addEventListener("pointerup", stop);
    handle.addEventListener("pointercancel", stop);
  }

  return (
    <div
      data-slot="facet-panel-shell"
      data-state={open ? "open" : "closed"}
      className={`relative flex min-h-0 shrink-0 ${
        resizing
          ? "transition-none"
          : "transition-[width] duration-[180ms] ease-[cubic-bezier(0.16,1,0.3,1)] motion-reduce:transition-none"
      }`}
      style={{ width: open ? width : 0 }}
    >
      <div className="flex min-h-0 w-full flex-1 overflow-hidden">
        {mounted ? (
          <aside
            aria-label="Filter facets"
            aria-hidden={!open || undefined}
            inert={!open || undefined}
            style={{ width }}
            className={`flex min-h-0 shrink-0 flex-col gap-1 overflow-y-auto border-r p-2.5 transition-[opacity,transform] duration-[180ms] ease-[cubic-bezier(0.16,1,0.3,1)] motion-reduce:transition-none ${
              open ? "translate-x-0 opacity-100" : "pointer-events-none -translate-x-1.5 opacity-0"
            }`}
          >
            {note ? <p className="text-caption text-muted-foreground">{note}</p> : null}
            <Input
              type="search"
              aria-label="Search filters"
              placeholder="Search filters"
              value={search}
              onChange={(event) => setSearch(event.target.value)}
              className="h-7 shrink-0 border-border/40 bg-foreground/[0.04] text-caption focus-visible:border-ring focus-visible:bg-background md:text-caption dark:bg-foreground/[0.04] dark:focus-visible:bg-background"
            />
            {defs.length === 0 ? (
              <p className="px-1 py-2 text-caption text-muted-foreground">No matching filters</p>
            ) : null}
            {defs.map((def) => (
              <FacetSection
                key={def.id}
                view={view}
                def={def}
                filter={filter}
                onFilter={onFilter}
                scope={scope}
                expanded={expanded.includes(def.id)}
                onToggle={() => toggle(def.id)}
              />
            ))}
          </aside>
        ) : null}
      </div>
      {open ? (
        /* biome-ignore lint/a11y/useSemanticElements: a focusable window splitter, not a thematic break */
        <div
          role="separator"
          aria-orientation="vertical"
          aria-label="Resize filter sidebar"
          aria-valuemin={WIDTH_MIN}
          aria-valuemax={WIDTH_MAX}
          aria-valuenow={width}
          tabIndex={0}
          onPointerDown={onResizePointerDown}
          onDoubleClick={() => commitWidth(WIDTH_DEFAULT)}
          onKeyDown={(event) => {
            if (event.key === "ArrowRight") {
              event.preventDefault();
              commitWidth(width + WIDTH_KEY_STEP);
            } else if (event.key === "ArrowLeft") {
              event.preventDefault();
              commitWidth(width - WIDTH_KEY_STEP);
            } else if (event.key === "Home") {
              event.preventDefault();
              commitWidth(WIDTH_MIN);
            } else if (event.key === "End") {
              event.preventDefault();
              commitWidth(WIDTH_MAX);
            }
          }}
          className="absolute inset-y-0 -right-1 z-20 w-2 cursor-col-resize touch-none after:absolute after:inset-y-0 after:left-1/2 after:w-px after:-translate-x-1/2 after:bg-transparent hover:after:bg-primary/70 focus-visible:outline-hidden focus-visible:after:bg-primary"
        />
      ) : null}
    </div>
  );
}
