import { Minus } from "lucide-react";
import { type ReactNode, useEffect, useId, useState } from "react";
import { useFacetQuery } from "@/api/queries";
import type { FacetBodyProps } from "@/components/facets/facet-panel";
import { TextFacet } from "@/components/facets/text-facet";
import { useProject } from "@/components/shell/project-context";
import { Button } from "@/components/ui/button";
import { Checkbox } from "@/components/ui/checkbox";
import { Input } from "@/components/ui/input";
import { Skeleton } from "@/components/ui/skeleton";
import {
  fieldText,
  readValues,
  type Selection,
  type SelectKind,
  withoutField,
  writeValues,
} from "@/lib/facets";
import { formatTokens } from "@/lib/format";

const SHOWN_FIRST = 8;
const FIRST_LIMIT = 10;
const WIDE_LIMIT = 50;
const SEARCH_DEBOUNCE_MS = 250;

function selectKindOf(kind: FacetBodyProps["def"]["kind"]): SelectKind {
  if (kind === "list") {
    return "list";
  }
  return kind === "bool" ? "bool" : "values";
}

/** A values facet (D3): checkboxes by default, or `TextFacet` when `mode === "text"` for scalar fields. */
export function ValuesFacet({
  mode = "select",
  ...props
}: FacetBodyProps & { mode?: "select" | "text" }) {
  const { def } = props;
  const canText = def.kind === "values";
  if (canText && mode === "text") {
    return <TextFacet {...props} />;
  }
  return <SelectValues {...props} selectKind={selectKindOf(def.kind)} />;
}

type Row = { value: string; count?: number };

/** The Select tab: checkboxes of the field's values with counts, "(none)" and Exclude (D3, D4). */
function SelectValues({
  view,
  def,
  filter,
  onFilter,
  scope,
  selectKind,
}: FacetBodyProps & { selectKind: SelectKind }) {
  const { org, project } = useProject();
  const [draft, setDraft] = useState("");
  const [q, setQ] = useState("");
  const [showMore, setShowMore] = useState(false);
  const [wide, setWide] = useState(false);
  const idBase = useId();
  useEffect(() => {
    const timer = window.setTimeout(() => setQ(draft.trim()), SEARCH_DEBOUNCE_MS);
    return () => window.clearTimeout(timer);
  }, [draft]);

  const query = useFacetQuery(org, project, {
    view,
    field: fieldText(def.field),
    from: scope.from,
    to: scope.to,
    includeEval: scope.includeEval,
    includeExperiments: scope.includeExperiments,
    search: scope.search,
    filter: withoutField(filter, def.field) || undefined,
    q: q || undefined,
    limit: wide ? WIDE_LIMIT : FIRST_LIMIT,
  });
  const data = query.data;
  const all = data?.values ?? [];
  const shown = showMore ? all : all.slice(0, SHOWN_FIRST);
  const canShowMore = !showMore && (all.length > SHOWN_FIRST || data?.more === true);
  const { selection, mixed } = readValues(filter, def.field, selectKind);
  const isList = def.kind === "list";

  // Selected values come first, even when the cut or the search hides them from the answer.
  const selectedRows: Row[] = selection.values.map((value) => ({
    value,
    count: all.find((item) => item.value === value)?.count,
  }));
  const otherRows: Row[] = shown
    .filter((item) => !selection.values.includes(item.value))
    .map((item) => ({ value: item.value, count: item.count }));
  const rows = [...selectedRows, ...otherRows];

  function write(next: Selection) {
    onFilter(writeValues(filter, def.field, selectKind, next));
  }

  function setValue(value: string, checked: boolean) {
    const fresh = selection.values.length === 0 && !selection.none;
    const others = selection.values.filter((item) => item !== value);
    write({
      mode: fresh ? "include" : selection.mode,
      values: checked ? [...others, value] : others,
      none: false,
    });
  }

  function setNone(checked: boolean) {
    write({ mode: selection.mode, values: [], none: checked });
  }

  function exclude(value: string) {
    const values =
      selection.mode === "exclude"
        ? [...selection.values.filter((item) => item !== value), value]
        : [value];
    write({ mode: "exclude", values, none: false });
  }

  let body: ReactNode;
  if (query.isError) {
    body = <p className="text-caption text-muted-foreground">Could not load values</p>;
  } else if (!data) {
    body = (
      <div className="flex flex-col gap-1.5">
        <Skeleton className="h-4 w-full" />
        <Skeleton className="h-4 w-full" />
        <Skeleton className="h-4 w-full" />
      </div>
    );
  } else {
    const maxCount = Math.max(1, ...rows.map((r) => r.count ?? 0));
    body = (
      <>
        {rows.map((row, index) => {
          const id = `${idBase}-${index}`;
          const isSelected = selection.values.includes(row.value);
          const excluded = isSelected && selection.mode === "exclude";
          const count = row.count ?? 0;
          return (
            <label
              key={row.value}
              htmlFor={id}
              className="group relative isolate flex h-6 shrink-0 items-center gap-1.5 overflow-hidden rounded-sm px-1 hover:bg-row-hover"
            >
              {count > 0 ? (
                <span
                  aria-hidden="true"
                  className="pointer-events-none absolute inset-y-0.5 left-0 -z-10 rounded-sm bg-foreground/[0.045]"
                  style={{ width: `${Math.max(8, Math.round((count / maxCount) * 70))}%` }}
                />
              ) : null}
              <Checkbox
                id={id}
                aria-label={excluded ? `Excluded ${row.value}` : row.value}
                checked={isSelected}
                disabled={mixed}
                className="size-3.5 border-border/80"
                onCheckedChange={(checked) => setValue(row.value, checked === true)}
              />
              <span
                title={row.value}
                className={`min-w-0 flex-1 truncate text-body font-normal text-foreground/80 group-hover:text-foreground ${
                  excluded ? "line-through" : ""
                }`}
              >
                {row.value}
              </span>
              <span
                className={`shrink-0 font-mono text-caption tabular-nums text-muted-foreground ${
                  !isList && !mixed ? "group-hover:opacity-0" : ""
                }`}
              >
                {row.count === undefined ? "–" : formatTokens(row.count)}
              </span>
              {!isList && !mixed ? (
                <Button
                  type="button"
                  variant="ghost"
                  size="icon-xs"
                  aria-label={`Exclude ${row.value}`}
                  className="absolute right-0.5 shrink-0 bg-background/90 opacity-0 group-hover:opacity-100 focus-visible:opacity-100"
                  onClick={() => exclude(row.value)}
                >
                  <Minus />
                </Button>
              ) : null}
            </label>
          );
        })}
        {data.missing > 0 && !isList ? (
          <label
            htmlFor={`${idBase}-none`}
            className="flex h-6 shrink-0 items-center gap-1.5 rounded-sm px-1 hover:bg-row-hover"
          >
            <Checkbox
              id={`${idBase}-none`}
              aria-label="(none)"
              checked={selection.none}
              disabled={mixed}
              className="size-3.5 border-border/80"
              onCheckedChange={(checked) => setNone(checked === true)}
            />
            <span className="min-w-0 flex-1 truncate text-body font-normal text-muted-foreground">
              (none)
            </span>
            <span className="shrink-0 font-mono text-caption tabular-nums text-muted-foreground">
              {formatTokens(data.missing)}
            </span>
          </label>
        ) : null}
        {all.length === 0 && data.missing === 0 && selection.values.length === 0 ? (
          <p className="text-caption text-muted-foreground">No values</p>
        ) : null}
        {canShowMore ? (
          <Button
            type="button"
            variant="ghost"
            size="xs"
            className="shrink-0 self-start font-normal text-muted-foreground hover:text-foreground"
            onClick={() => {
              setShowMore(true);
              if (data.more) {
                setWide(true);
              }
            }}
          >
            <span className="text-caption">Show more</span>
          </Button>
        ) : null}
        {showMore && data.more ? (
          <p className="text-caption text-muted-foreground">Refine the search to see more</p>
        ) : null}
      </>
    );
  }

  const showSearch = draft.length > 0 || all.length > 6 || data?.more === true;

  return (
    <div className="flex flex-col gap-1.5">
      {showSearch ? (
        <Input
          type="search"
          aria-label={`Search ${def.label} values`}
          placeholder="Search values"
          value={draft}
          maxLength={200}
          onChange={(event) => setDraft(event.target.value)}
          className="h-7 shrink-0 border-border/40 bg-foreground/[0.04] text-caption focus-visible:border-ring focus-visible:bg-background md:text-caption dark:bg-foreground/[0.04] dark:focus-visible:bg-background"
        />
      ) : null}
      {mixed ? <p className="text-caption text-muted-foreground">Edited as text</p> : null}
      {body}
    </div>
  );
}
