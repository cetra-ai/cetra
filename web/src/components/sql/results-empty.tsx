import { shortcutLabel } from "@/lib/shortcuts";
import { SQL_EXAMPLES, type SqlExample } from "@/lib/sql/examples";

/** The first lines of a query, enough to tell the examples apart. */
const PREVIEW_LINES = 3;

/** Shown before the first run: how to run, and the examples to start from. */
export function ResultsEmpty({ onPick }: { onPick: (example: SqlExample) => void }) {
  const shortcut = shortcutLabel("⌘↵", navigator.userAgent);
  return (
    <div className="mx-auto w-full max-w-4xl overflow-y-auto pt-4 text-ui">
      <h2 className="flex flex-wrap items-center gap-2 font-medium text-ui">
        <span>Run a query to see results</span>
        <kbd className="rounded border border-border/70 bg-foreground/[0.04] px-1.5 py-0.5 font-mono font-normal text-caption text-muted-foreground">
          {shortcut}
        </kbd>
      </h2>
      <p className="mt-4 text-body text-muted-foreground">Or start from an example:</p>
      <ul className="mt-2 grid gap-2.5 sm:grid-cols-2 xl:grid-cols-3">
        {SQL_EXAMPLES.map((example) => (
          <li key={example.name} className="min-w-0">
            <button
              type="button"
              onClick={() => onPick(example)}
              className="flex w-full min-w-0 flex-col gap-1.5 overflow-hidden rounded-lg border border-border/75 bg-card card-elevated p-3 text-left transition-colors hover:border-border hover:bg-row-hover focus-visible:outline-hidden focus-visible:ring-1 focus-visible:ring-ring"
            >
              <span className="block w-full truncate font-medium text-body text-foreground">
                {example.name}
              </span>
              <span className="flex h-12 w-full min-w-0 flex-col overflow-hidden font-mono text-caption leading-4 text-muted-foreground">
                {example.query
                  .split("\n")
                  .slice(0, PREVIEW_LINES)
                  .map((line, index) => (
                    // biome-ignore lint/suspicious/noArrayIndexKey: static preview lines in fixed order
                    <span key={index} className="block w-full truncate">
                      {line}
                    </span>
                  ))}
              </span>
            </button>
          </li>
        ))}
      </ul>
    </div>
  );
}
