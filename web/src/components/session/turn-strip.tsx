import { cn } from "cn";
import { memo } from "react";
import type { Schema } from "@/api/types";
import { formatDuration } from "@/lib/format";
import { stripWeight } from "@/lib/session-turns";

/**
 * One cell per turn, sized by its duration and coloured by its status (D-C-28). A click selects
 * the turn. The cells are not tab stops: the conversation's j and k keys are the keyboard path.
 */
export const TurnStrip = memo(function TurnStrip({
  turns,
  visible,
  selectedTraceId,
  onPick,
}: {
  turns: readonly Schema<"SessionTurn">[];
  /** Trace ids of the turns the search and filters keep. */
  visible: ReadonlySet<string>;
  selectedTraceId: string | undefined;
  onPick: (traceId: string) => void;
}) {
  if (turns.length < 2) {
    return null;
  }
  return (
    <fieldset
      aria-label="Turns overview"
      className="m-0 flex h-5 min-w-0 gap-1 overflow-hidden border-0 px-4 py-1.5"
    >
      {turns.map((turn, offset) => {
        const traceId = turn.trace.trace_id;
        const failed = turn.trace.status === "error";
        const selected = traceId === selectedTraceId;
        const label = `#${offset + 1} ${turn.trace.name}, ${formatDuration(turn.trace.duration_ns)}${failed ? ", failed" : ""}`;
        return (
          <button
            key={traceId}
            type="button"
            tabIndex={-1}
            aria-label={label}
            title={label}
            className={cn(
              "focus-ring min-w-[3px] rounded-xs transition-colors",
              failed
                ? selected
                  ? "bg-status-error ring-1 ring-primary"
                  : "bg-status-error"
                : selected
                  ? "bg-primary"
                  : "bg-muted-foreground/35 hover:bg-muted-foreground/55",
              !visible.has(traceId) && "opacity-30",
            )}
            style={{ flexGrow: stripWeight(turn), flexBasis: 0 }}
            onClick={() => {
              onPick(traceId);
            }}
          />
        );
      })}
    </fieldset>
  );
});
