import { useVirtualizer } from "@tanstack/react-virtual";
import { Check, ChevronDown, ChevronRight, Copy, Search } from "lucide-react";
import { type ReactNode, useMemo, useRef, useState } from "react";
import { CopyButton } from "@/components/copy-button";
import { MediaChip } from "@/components/payload/media-chip";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { cn } from "@/lib/cn";
import {
  ancestorPaths,
  defaultCollapsedPaths,
  type JsonRow,
  jsonRows,
  visibleJsonRows,
} from "@/lib/json-rows";

const ROW_HEIGHT = 22;
const VIRTUAL_THRESHOLD = 300;
const STRING_LIMIT = 200;
const TOOLBAR_ROW_THRESHOLD = 12;
const INDENT_PX = 16;

export function JsonView({
  value,
  defaultExpandDepth = 2,
  showCopy = true,
}: {
  value: unknown;
  defaultExpandDepth?: number;
  showCopy?: boolean;
}) {
  const rows = useMemo(() => jsonRows(value), [value]);
  const rootRow = rows[0];
  const hideRoot =
    rootRow !== undefined &&
    (rootRow.kind === "object" || rootRow.kind === "array") &&
    rootRow.childCount > 0;
  const hasNested = useMemo(
    () => rows.some((row) => row.childCount > 0 && (!hideRoot || row.path !== "")),
    [rows, hideRoot],
  );
  const showToolbar = hasNested || rows.length > TOOLBAR_ROW_THRESHOLD;

  const [collapsed, setCollapsed] = useState(() => defaultCollapsedPaths(rows, defaultExpandDepth));
  const [query, setQuery] = useState("");
  const [openStrings, setOpenStrings] = useState<ReadonlySet<string>>(() => new Set());
  const [seen, setSeen] = useState(rows);
  if (seen !== rows) {
    setSeen(rows);
    setCollapsed(defaultCollapsedPaths(rows, defaultExpandDepth));
    setQuery("");
    setOpenStrings(new Set());
  }

  const needle = query.trim().toLowerCase();
  const forced = useMemo(() => {
    const open = new Set<string>();
    if (!needle) {
      return open;
    }
    for (const row of rows) {
      if (!rowMatches(row, needle)) {
        continue;
      }
      for (const path of ancestorPaths(row.path)) {
        open.add(path);
      }
    }
    return open;
  }, [rows, needle]);
  const effective = useMemo(() => {
    if (forced.size === 0) {
      return collapsed;
    }
    const next = new Set(collapsed);
    for (const path of forced) {
      next.delete(path);
    }
    return next;
  }, [collapsed, forced]);
  const visible = useMemo(() => {
    const all = visibleJsonRows(rows, effective);
    return hideRoot ? all.filter((index) => index !== 0) : all;
  }, [rows, effective, hideRoot]);
  const virtual = visible.length > VIRTUAL_THRESHOLD;
  const scrollRef = useRef<HTMLDivElement>(null);
  const virtualizer = useVirtualizer({
    count: virtual ? visible.length : 0,
    getScrollElement: () => scrollRef.current,
    estimateSize: () => ROW_HEIGHT,
    measureElement: (element) => {
      const height = element.getBoundingClientRect().height;
      return height > 0 ? height : ROW_HEIGHT;
    },
    overscan: 12,
  });

  const pretty = useMemo(() => JSON.stringify(value, null, 2) ?? "", [value]);

  function toggle(path: string) {
    setCollapsed((current) => {
      const next = new Set(current);
      if (next.has(path)) {
        next.delete(path);
      } else {
        next.add(path);
      }
      return next;
    });
  }

  function toggleString(path: string) {
    setOpenStrings((current) => {
      const next = new Set(current);
      if (next.has(path)) {
        next.delete(path);
      } else {
        next.add(path);
      }
      return next;
    });
  }

  function rowAt(index: number): JsonRow | undefined {
    const rowIndex = visible[index];
    return rowIndex === undefined ? undefined : rows[rowIndex];
  }

  return (
    <div className="flex min-w-0 flex-col gap-1">
      {showToolbar ? (
        <div className="mb-1 flex flex-wrap items-center gap-1 border-b border-border/60 pb-1.5">
          <Button
            type="button"
            variant="ghost"
            size="xs"
            className="h-6 px-2 text-caption text-muted-foreground hover:text-foreground"
            onClick={() => setCollapsed(new Set())}
          >
            Expand all
          </Button>
          <Button
            type="button"
            variant="ghost"
            size="xs"
            className="h-6 px-2 text-caption text-muted-foreground hover:text-foreground"
            onClick={() =>
              setCollapsed(
                new Set(
                  rows
                    .filter((row) => row.childCount > 0 && (!hideRoot || row.path !== ""))
                    .map((row) => row.path),
                ),
              )
            }
          >
            Collapse all
          </Button>
          {showCopy ? <CopyButton value={pretty} label="JSON" /> : null}
          <div className="relative ml-auto flex items-center">
            <Search
              aria-hidden="true"
              className="pointer-events-none absolute left-2 size-3 text-muted-foreground/70"
            />
            <Input
              value={query}
              aria-label="Search JSON"
              placeholder="Filter keys…"
              className="h-6 w-36 pl-6 text-caption"
              onChange={(event) => setQuery(event.target.value)}
            />
          </div>
        </div>
      ) : null}
      {virtual ? (
        <div ref={scrollRef} data-scroll-container className="h-80 overflow-auto">
          <div className="relative w-full" style={{ height: virtualizer.getTotalSize() }}>
            {virtualizer.getVirtualItems().map((item) => {
              const row = rowAt(item.index);
              if (!row) {
                return null;
              }
              return (
                <div
                  key={row.path || "root"}
                  ref={virtualizer.measureElement}
                  data-index={item.index}
                  className="absolute top-0 w-full"
                  style={{ transform: `translateY(${item.start}px)` }}
                >
                  <JsonRowView
                    row={row}
                    displayDepth={hideRoot ? Math.max(0, row.depth - 1) : row.depth}
                    showChevronGutter={hasNested}
                    collapsed={effective.has(row.path)}
                    query={needle}
                    stringOpen={openStrings.has(row.path)}
                    onToggle={toggle}
                    onToggleString={toggleString}
                  />
                </div>
              );
            })}
          </div>
        </div>
      ) : (
        <div className="flex flex-col">
          {visible.map((index) => {
            const row = rows[index];
            if (!row) {
              return null;
            }
            return (
              <JsonRowView
                key={row.path || "root"}
                row={row}
                displayDepth={hideRoot ? Math.max(0, row.depth - 1) : row.depth}
                showChevronGutter={hasNested}
                collapsed={effective.has(row.path)}
                query={needle}
                stringOpen={openStrings.has(row.path)}
                onToggle={toggle}
                onToggleString={toggleString}
              />
            );
          })}
        </div>
      )}
    </div>
  );
}

function JsonRowView({
  row,
  displayDepth,
  showChevronGutter,
  collapsed,
  query,
  stringOpen,
  onToggle,
  onToggleString,
}: {
  row: JsonRow;
  displayDepth: number;
  showChevronGutter: boolean;
  collapsed: boolean;
  query: string;
  stringOpen: boolean;
  onToggle: (path: string) => void;
  onToggleString: (path: string) => void;
}) {
  const container = row.kind === "object" || row.kind === "array";
  const expanded = container && row.childCount > 0 && !collapsed;
  const label = row.key || "value";
  const canCopyLeaf = !container && !(row.kind === "string" && row.preview.startsWith("media://"));

  return (
    <div
      className="group relative flex min-h-[22px] min-w-0 items-start gap-1.5 rounded px-1 py-0.5 font-mono text-body leading-[18px] hover:bg-foreground/[0.035]"
      style={{ paddingLeft: displayDepth * INDENT_PX + 4 }}
    >
      {displayDepth > 0 ? (
        <span
          aria-hidden="true"
          className="pointer-events-none absolute top-0 bottom-0 left-[10px] opacity-75"
          style={{
            width: displayDepth * INDENT_PX,
            backgroundImage: `repeating-linear-gradient(to right, var(--border) 0, var(--border) 1px, transparent 1px, transparent ${INDENT_PX}px)`,
          }}
        />
      ) : null}
      {container && row.childCount > 0 ? (
        <button
          type="button"
          className="mt-[2px] inline-flex size-3.5 shrink-0 items-center justify-center text-muted-foreground hover:text-foreground"
          aria-expanded={!collapsed}
          aria-label={`${collapsed ? "Expand" : "Collapse"} ${label}`}
          onClick={() => onToggle(row.path)}
        >
          {collapsed ? <ChevronRight className="size-3" /> : <ChevronDown className="size-3" />}
        </button>
      ) : showChevronGutter ? (
        <span className="inline-block size-3.5 shrink-0" />
      ) : null}
      {row.key ? (
        <span className="shrink-0 text-muted-foreground">
          <Highlight text={row.key} query={query} />
          <span aria-hidden="true" className="text-muted-foreground/45">
            :
          </span>
        </span>
      ) : null}
      {container && !expanded ? (
        <span className="rounded bg-foreground/[0.05] px-1.5 text-caption text-muted-foreground">
          {row.childCount === 0 ? (row.kind === "array" ? "[]" : "{}") : row.preview}
        </span>
      ) : null}
      {container && expanded ? (
        <span
          aria-hidden="true"
          className="rounded bg-foreground/[0.04] px-1.5 text-caption text-muted-foreground/70"
        >
          {row.kind === "array" ? `[ ${row.childCount} ]` : `{ ${row.childCount} }`}
        </span>
      ) : null}
      {container ? null : (
        <JsonPrimitive
          row={row}
          query={query}
          open={stringOpen}
          onToggle={() => onToggleString(row.path)}
        />
      )}
      {canCopyLeaf ? <RowCopyButton value={row.preview} label={label} /> : null}
    </div>
  );
}

function RowCopyButton({ value, label }: { value: string; label: string }) {
  const [copied, setCopied] = useState(false);

  async function onCopy() {
    try {
      await navigator.clipboard.writeText(value);
      setCopied(true);
      window.setTimeout(() => setCopied(false), 1200);
    } catch {
      // Clipboard unavailable (e.g. non-secure context).
    }
  }

  return (
    <button
      type="button"
      aria-label={`Copy ${label}`}
      onClick={onCopy}
      className={cn(
        "ml-auto inline-flex size-4 shrink-0 items-center justify-center rounded text-muted-foreground transition-opacity hover:text-foreground",
        copied ? "opacity-100 text-accent" : "opacity-0 group-hover:opacity-65 hover:!opacity-100",
      )}
    >
      {copied ? <Check className="size-3" /> : <Copy className="size-3" />}
    </button>
  );
}

function JsonPrimitive({
  row,
  query,
  open,
  onToggle,
}: {
  row: JsonRow;
  query: string;
  open: boolean;
  onToggle: () => void;
}) {
  if (row.kind === "string" && row.preview.startsWith("media://")) {
    return <MediaChip uri={row.preview} />;
  }
  if (row.kind === "string" && row.preview.length > STRING_LIMIT && !open) {
    const shown = `${row.preview.slice(0, STRING_LIMIT)}… (${row.preview.length} chars)`;
    return (
      <span className="min-w-0 break-words">
        <span aria-hidden="true" className="text-muted-foreground/45">
          "
        </span>
        <button type="button" className="text-left break-words text-kind-tool" onClick={onToggle}>
          <Highlight text={shown} query={query} />
        </button>
        <span aria-hidden="true" className="text-muted-foreground/45">
          "
        </span>
      </span>
    );
  }
  if (row.kind === "string") {
    return (
      <span className="min-w-0 break-words">
        <span aria-hidden="true" className="text-muted-foreground/45">
          "
        </span>
        <span className={cn("text-kind-tool", open && "whitespace-pre-wrap")}>
          <Highlight text={row.preview} query={query} />
        </span>
        <span aria-hidden="true" className="text-muted-foreground/45">
          "
        </span>
      </span>
    );
  }
  return (
    <span className={cn("min-w-0 break-words", kindClass(row.kind), open && "whitespace-pre-wrap")}>
      <Highlight text={row.preview} query={query} />
    </span>
  );
}

function Highlight({ text, query }: { text: string; query: string }): ReactNode {
  if (!query) {
    return text;
  }
  const lower = text.toLowerCase();
  const parts: ReactNode[] = [];
  let cursor = 0;
  while (cursor < text.length) {
    const at = lower.indexOf(query, cursor);
    if (at < 0) {
      parts.push(text.slice(cursor));
      break;
    }
    if (at > cursor) {
      parts.push(text.slice(cursor, at));
    }
    parts.push(<mark key={at}>{text.slice(at, at + query.length)}</mark>);
    cursor = at + query.length;
  }
  return parts;
}

function rowMatches(row: JsonRow, needle: string): boolean {
  if (row.key.toLowerCase().includes(needle)) {
    return true;
  }
  return (
    row.kind !== "object" && row.kind !== "array" && row.preview.toLowerCase().includes(needle)
  );
}

function kindClass(kind: JsonRow["kind"]): string {
  if (kind === "string") {
    return "text-kind-tool";
  }
  if (kind === "number") {
    return "text-kind-span";
  }
  if (kind === "boolean") {
    return "text-kind-llm";
  }
  return "text-muted-foreground";
}
