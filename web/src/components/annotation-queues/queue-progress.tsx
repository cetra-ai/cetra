import type { Schema } from "@/api/types";
import { progressOf } from "@/lib/annotation-queues";

/** Inline progress bar beside "n of N done", from the queue's item counts. */
export function QueueProgress({ counts }: { counts: Schema<"QueueCounts"> }) {
  const { done, total } = progressOf(counts);
  const fill = total === 0 ? 0 : Math.round((done / total) * 100);
  return (
    <div className="flex min-w-36 items-center gap-2.5">
      <div
        role="progressbar"
        aria-label="Reviewed"
        aria-valuemin={0}
        aria-valuemax={total}
        aria-valuenow={done}
        className="h-1.5 flex-1 overflow-hidden rounded-full bg-foreground/[0.06]"
      >
        <div
          className="h-full rounded-full bg-primary transition-all"
          style={{ width: `${fill}%` }}
        />
      </div>
      <span className="shrink-0 font-mono text-caption text-muted-foreground tabular-nums">{`${done} of ${total} done`}</span>
    </div>
  );
}
