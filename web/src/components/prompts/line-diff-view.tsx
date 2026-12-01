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
      <pre className="overflow-x-auto rounded-lg border bg-card card-elevated font-mono text-body whitespace-pre-wrap">
        {lines.map((line, index) => (
          <div
            // The lines of one diff never reorder, so their position is a stable key.
            // biome-ignore lint/suspicious/noArrayIndexKey: a diff is rendered once, in order
            key={index}
            data-op={line.op}
            className={
              line.op === "added"
                ? "bg-status-ok/12 text-foreground"
                : line.op === "removed"
                  ? "bg-status-error/12 text-foreground"
                  : "text-muted-foreground"
            }
          >
            {line.op === "added" ? "+ " : line.op === "removed" ? "- " : "  "}
            {line.text}
          </div>
        ))}
      </pre>
    </section>
  );
}
