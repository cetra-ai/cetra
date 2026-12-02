import { diffLines } from "@/lib/line-diff";

/** The line diff of two texts: removed lines in red, added lines in green, the rest muted. */
export function LineDiffView({
  before,
  after,
  label,
}: {
  before: string;
  after: string;
  label: string;
}) {
  const lines = diffLines(before, after);
  if (lines.every((line) => line.op === "same")) {
    return <p className="text-body text-muted-foreground">No change.</p>;
  }
  return (
    <section aria-label={label}>
      <pre className="overflow-x-auto rounded-lg border border-border/75 bg-card card-elevated py-1 font-mono text-caption whitespace-pre-wrap">
        {lines.map((line, index) => (
          <div
            // The lines of one diff never reorder, so their position is a stable key.
            // biome-ignore lint/suspicious/noArrayIndexKey: a diff is rendered once, in order
            key={index}
            data-op={line.op}
            className={
              line.op === "added"
                ? "flex gap-3 bg-status-ok/12 px-3 py-0.5 text-status-ok"
                : line.op === "removed"
                  ? "flex gap-3 bg-status-error/12 px-3 py-0.5 text-status-error"
                  : "flex gap-3 px-3 py-0.5 text-muted-foreground"
            }
          >
            <span
              aria-hidden="true"
              className="w-5 shrink-0 select-none text-right opacity-45 tabular-nums"
            >
              {index + 1}
            </span>
            <span aria-hidden="true" className="shrink-0 select-none">
              {line.op === "added" ? "+" : line.op === "removed" ? "-" : " "}
            </span>
            {line.op === "added" ? (
              <span className="sr-only">Added </span>
            ) : line.op === "removed" ? (
              <span className="sr-only">Removed </span>
            ) : null}
            <span className={line.op === "same" ? "text-foreground/75" : undefined}>
              {line.text}
            </span>
          </div>
        ))}
      </pre>
    </section>
  );
}
