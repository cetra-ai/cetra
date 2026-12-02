import { ChevronRight, Plus } from "lucide-react";
import { useState } from "react";
import type { Schema } from "@/api/types";
import { Button } from "@/components/ui/button";

function toggled(set: ReadonlySet<string>, key: string): ReadonlySet<string> {
  const next = new Set(set);
  if (next.has(key)) {
    next.delete(key);
  } else {
    next.add(key);
  }
  return next;
}

export function SchemaBrowser({
  schema,
  failed,
  onInsert,
}: {
  schema: Schema<"SchemaResponse"> | undefined;
  /** The schema request failed. */
  failed: boolean;
  onInsert: (text: string) => void;
}) {
  const [expanded, setExpanded] = useState<ReadonlySet<string>>(() => new Set(["traces"]));
  if (failed) {
    return (
      <nav
        aria-label="Schema"
        className="flex min-h-0 flex-1 flex-col gap-2 overflow-auto p-2 text-body"
      >
        <p className="text-destructive">Schema unavailable</p>
      </nav>
    );
  }
  if (schema === undefined) {
    return (
      <nav
        aria-label="Schema"
        className="flex min-h-0 flex-1 flex-col gap-2 overflow-auto p-2 text-body"
      >
        <p className="text-muted-foreground">Loading…</p>
      </nav>
    );
  }
  return (
    <nav
      aria-label="Schema"
      className="flex min-h-0 flex-1 flex-col gap-1.5 overflow-auto p-2 text-body"
    >
      {schema.views.map((view) => {
        const open = expanded.has(view.name);
        return (
          <div key={view.name} className="border-b border-row-line pb-1.5 last:border-b-0">
            <div className="flex items-center gap-1 rounded-md px-1.5 py-1 hover:bg-row-hover">
              <button
                type="button"
                aria-expanded={open}
                aria-controls={`schema-${view.name}`}
                title={view.description}
                className="text-body flex min-w-0 flex-1 items-center gap-1.5 text-left font-mono font-medium text-foreground/90"
                onClick={() => setExpanded((previous) => toggled(previous, view.name))}
              >
                <ChevronRight
                  className={`size-3 shrink-0 text-muted-foreground transition-transform ${
                    open ? "rotate-90" : ""
                  }`}
                />
                <span className="truncate">{view.name}</span>
              </button>
              <Button
                type="button"
                variant="ghost"
                size="icon-xs"
                className="text-muted-foreground hover:text-foreground"
                aria-label={`Insert ${view.name}`}
                onClick={() => onInsert(view.name)}
              >
                <Plus />
              </Button>
            </div>
            {open ? (
              <ul
                id={`schema-${view.name}`}
                aria-label={`${view.name} columns`}
                className="mt-0.5 flex flex-col divide-y divide-row-line pl-2"
              >
                {view.columns.map((column) => (
                  <li key={column.name}>
                    <button
                      type="button"
                      className="text-body flex w-full items-center justify-between gap-2 rounded-md px-2 py-1 text-left font-normal text-foreground/80 transition-colors hover:bg-row-hover hover:text-foreground"
                      title={column.description}
                      aria-label={`Insert ${column.name}`}
                      onClick={() => onInsert(column.name)}
                    >
                      <span className="min-w-0 truncate font-mono">{column.name}</span>
                      <span className="shrink-0 font-mono text-caption text-muted-foreground">
                        {column.column_type}
                      </span>
                    </button>
                  </li>
                ))}
              </ul>
            ) : null}
          </div>
        );
      })}
      <div key="functions" className="pt-0.5">
        <div className="flex items-center gap-1 rounded-md px-1.5 py-1 hover:bg-row-hover">
          <button
            type="button"
            aria-expanded={expanded.has("functions")}
            aria-controls="schema-functions"
            className="text-body flex min-w-0 flex-1 items-center gap-1.5 text-left font-mono font-medium text-foreground/90"
            onClick={() => setExpanded((previous) => toggled(previous, "functions"))}
          >
            <ChevronRight
              className={`size-3 shrink-0 text-muted-foreground transition-transform ${
                expanded.has("functions") ? "rotate-90" : ""
              }`}
            />
            <span>Functions</span>
          </button>
        </div>
        {expanded.has("functions") ? (
          <ul
            id="schema-functions"
            aria-label="Functions"
            className="mt-0.5 flex flex-col divide-y divide-row-line pl-2"
          >
            {schema.functions
              .filter((fn) => fn.in_sql)
              .map((fn) => (
                <li key={fn.name}>
                  <button
                    type="button"
                    className="text-body flex w-full items-center justify-between gap-2 rounded-md px-2 py-1 text-left font-normal text-foreground/80 transition-colors hover:bg-row-hover hover:text-foreground"
                    title={fn.signature}
                    aria-label={`Insert ${fn.name}(`}
                    onClick={() => onInsert(`${fn.name}(`)}
                  >
                    <span className="min-w-0 truncate font-mono">{fn.name}</span>
                  </button>
                </li>
              ))}
          </ul>
        ) : null}
      </div>
    </nav>
  );
}
