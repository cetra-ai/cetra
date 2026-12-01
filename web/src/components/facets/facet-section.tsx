import { ChevronDown, ChevronRight } from "lucide-react";
import { useState } from "react";
import type { FacetBodyProps } from "@/components/facets/facet-panel";
import { KeysFacet } from "@/components/facets/keys-facet";
import { RangeFacet } from "@/components/facets/range-facet";
import { TextFacet } from "@/components/facets/text-facet";
import { ValuesFacet } from "@/components/facets/values-facet";
import { Button } from "@/components/ui/button";
import { clearField, clearKeys, ownedConjuncts, ownedKeyConjuncts, readText } from "@/lib/facets";

/** One collapsible section of the facet panel: header with badge and Clear, body by kind (D3). */
export function FacetSection({
  expanded,
  onToggle,
  ...props
}: FacetBodyProps & { expanded: boolean; onToggle: () => void }) {
  const { def, filter, onFilter } = props;
  const [textMode, setTextMode] = useState(
    () => def.kind === "values" && readText(filter, def.field, "values") !== undefined,
  );
  const [prevExpanded, setPrevExpanded] = useState(expanded);
  if (expanded !== prevExpanded) {
    setPrevExpanded(expanded);
    if (expanded && def.kind === "values" && readText(filter, def.field, "values") !== undefined) {
      setTextMode(true);
    }
  }
  // A keys section owns the conjuncts of every key of its map column (D3).
  const isKeys = def.kind === "keys";
  const owned = isKeys
    ? ownedKeyConjuncts(filter, def.field.column).length
    : ownedConjuncts(filter, def.field, def.kind).length;
  const Chevron = expanded ? ChevronDown : ChevronRight;
  return (
    <section className="flex shrink-0 flex-col gap-1.5 border-b border-row-line py-2">
      <div className="flex shrink-0 items-center gap-1">
        <button
          type="button"
          aria-expanded={expanded}
          onClick={onToggle}
          className={`focus-ring flex min-w-0 flex-1 items-center gap-1 rounded-sm text-left text-body transition-colors ${
            expanded
              ? "font-medium text-foreground"
              : "font-normal text-foreground/75 hover:text-foreground"
          }`}
        >
          <Chevron className="size-3.5 shrink-0 text-muted-foreground" />
          <span className="truncate">{def.label}</span>
          {owned > 0 ? (
            <span className="shrink-0 rounded-sm bg-primary/10 px-1 text-caption font-normal tabular-nums">
              {owned}
            </span>
          ) : null}
        </button>
        {owned > 0 ? (
          <Button
            type="button"
            variant="ghost"
            size="xs"
            onClick={() =>
              onFilter(isKeys ? clearKeys(filter, def.field.column) : clearField(filter, def.field))
            }
          >
            Clear
          </Button>
        ) : null}
        {expanded && def.kind === "values" ? (
          <Button
            type="button"
            variant={textMode ? "secondary" : "ghost"}
            size="icon-xs"
            aria-label={`Text filter for ${def.label}`}
            aria-pressed={textMode}
            title={textMode ? "Switch to value picker" : "Switch to text pattern filter"}
            onClick={() => setTextMode((prev) => !prev)}
            className={
              textMode
                ? "font-mono text-secondary-foreground"
                : "bg-muted/60 font-mono text-muted-foreground hover:bg-muted hover:text-foreground"
            }
          >
            <span className="text-caption">Aa</span>
          </Button>
        ) : null}
      </div>
      {expanded ? <FacetBody {...props} textMode={textMode} /> : null}
    </section>
  );
}

function FacetBody({ textMode, ...props }: FacetBodyProps & { textMode: boolean }) {
  switch (props.def.kind) {
    case "values":
    case "list":
    case "bool":
      return <ValuesFacet {...props} mode={textMode ? "text" : "select"} />;
    case "text":
      return <TextFacet {...props} />;
    case "keys":
      return <KeysFacet {...props} />;
    case "range":
      return <RangeFacet {...props} />;
  }
}
