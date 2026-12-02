import { Clock } from "lucide-react";
import { useState } from "react";
import { Button } from "@/components/ui/button";
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuSeparator,
  DropdownMenuTrigger,
} from "@/components/ui/dropdown-menu";
import { clearHistory, type HistoryEntry, readHistory } from "@/lib/sql/history";

/** The first non-empty line of a query, left whole so CSS `truncate` handles the ellipsis. */
function firstLine(query: string): string {
  return (
    query
      .split("\n")
      .find((item) => item.trim().length > 0)
      ?.trim() ?? ""
  );
}

export function HistoryMenu({
  projectRef,
  onPick,
}: {
  projectRef: string;
  onPick: (entry: HistoryEntry) => void;
}) {
  const [entries, setEntries] = useState<HistoryEntry[]>([]);
  return (
    <DropdownMenu
      onOpenChange={(open) => {
        if (open) {
          setEntries(readHistory(projectRef));
        }
      }}
    >
      <DropdownMenuTrigger asChild>
        <Button
          type="button"
          variant="ghost"
          size="xs"
          className="font-normal text-foreground/80 hover:text-foreground"
        >
          <Clock />
          History
        </Button>
      </DropdownMenuTrigger>
      <DropdownMenuContent align="end" className="w-96 max-w-[calc(100vw-2rem)]">
        {entries.length === 0 ? <DropdownMenuItem disabled>No runs yet</DropdownMenuItem> : null}
        {entries.map((entry) => (
          <DropdownMenuItem
            key={`${entry.ranAt}|${JSON.stringify(entry.params)}|${entry.query}`}
            title={entry.query}
            onSelect={() => onPick(entry)}
          >
            <span className="min-w-0 flex-1 truncate font-mono text-caption">
              {firstLine(entry.query)}
            </span>
            <span className="shrink-0 font-mono text-caption text-muted-foreground tabular-nums">
              {entry.rows === undefined
                ? "failed"
                : `${entry.rows} ${entry.rows === 1 ? "row" : "rows"}`}
            </span>
          </DropdownMenuItem>
        ))}
        {entries.length > 0 ? (
          <>
            <DropdownMenuSeparator />
            <DropdownMenuItem
              onSelect={() => {
                clearHistory(projectRef);
                setEntries([]);
              }}
            >
              Clear history
            </DropdownMenuItem>
          </>
        ) : null}
      </DropdownMenuContent>
    </DropdownMenu>
  );
}
