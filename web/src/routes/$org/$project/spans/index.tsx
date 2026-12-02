import { useInfiniteQuery } from "@tanstack/react-query";
import { createFileRoute } from "@tanstack/react-router";
import { Rows3 } from "lucide-react";
import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { problemOf } from "@/api/problem";
import { spanListOptions } from "@/api/queries";
import type { Schema } from "@/api/types";
import { AddMatchingDialog } from "@/components/annotation-queues/add-matching-dialog";
import {
  AddToQueueDialog,
  addToQueueReason,
  type QueueItemTarget,
} from "@/components/annotation-queues/add-to-queue-dialog";
import { useShortcut } from "@/components/command/use-shortcut";
import { ColumnChooser } from "@/components/data-table/column-chooser";
import {
  lockedColumnIds,
  readColumnChoice,
  sameColumnIds,
  visibleColumnIds,
  writeColumnChoice,
} from "@/components/data-table/column-layout";
import { DataTable } from "@/components/data-table/data-table";
import { countLabel, NewRowsPill, useNewRows } from "@/components/data-table/new-rows";
import { DisabledReason } from "@/components/disabled-reason";
import { EmptyState } from "@/components/empty-state";
import { CarriedNotice } from "@/components/facets/carried-notice";
import {
  FacetPanel,
  type FacetScope,
  FiltersToggle,
  useFacetsOpen,
} from "@/components/facets/facet-panel";
import { PresetChips } from "@/components/facets/preset-chips";
import { FilterBar } from "@/components/filter-bar/filter-bar";
import { filterMessage } from "@/components/filter-bar/logic";
import { TraceLayoutControls } from "@/components/layout-switcher";
import { ListToolbar } from "@/components/list-toolbar";
import { useDefaultSavedView } from "@/components/saved-views/default-view";
import { SavedViewsMenu } from "@/components/saved-views/saved-views-menu";
import { useProject } from "@/components/shell/project-context";
import { orderedSpanColumns, spanColumnSpecs, spanRowTone } from "@/components/span-columns";
import { Filmstrip } from "@/components/trace/filmstrip";
import { SplitPane } from "@/components/trace/split-pane";
import { TraceView } from "@/components/trace/trace-view";
import { Button } from "@/components/ui/button";
import { DropdownMenuItem } from "@/components/ui/dropdown-menu";
import { TooltipProvider } from "@/components/ui/tooltip";
import { appendFilter } from "@/lib/dsl/dsl";
import { formatDuration } from "@/lib/format";
import {
  anchorKey,
  keepSameProject,
  LIST_CACHE,
  NEW_ROWS_LIMIT,
  useListAnchor,
} from "@/lib/list-anchor";
import { rangeOnly, writeListContext } from "@/lib/list-context";
import { getTraceMaximized, setTraceMaximized, useListLayout } from "@/lib/list-layout";
import { parseSpansSearch, type SpansSearch } from "@/lib/search/spans";
import { type RangeState, rangeFromSearch, resolveRange } from "@/lib/time-range";

const TABLE_ID = "spans";

const SORT_COLUMN: Record<Schema<"SpanSort">, string> = {
  start_time: "start",
  duration: "duration",
  cost_total: "cost",
  total_tokens: "tokens",
};

const COLUMN_SORT: Record<string, Schema<"SpanSort">> = {
  start: "start_time",
  duration: "duration",
  cost: "cost_total",
  tokens: "total_tokens",
};

const NO_SPANS: ReadonlySet<string> = new Set();

/** The checked rows (`trace_id:span_id`) as queue items. */
function spanItems(ids: ReadonlySet<string>): QueueItemTarget[] {
  return [...ids].map((id) => {
    const [traceId, spanId] = id.split(":");
    return { trace_id: traceId, span_id: spanId };
  });
}

export const Route = createFileRoute("/$org/$project/spans/")({
  validateSearch: (search) => parseSpansSearch(search),
  component: SpansPage,
});

function SpansPage() {
  const { org, project, data } = useProject();
  const search = Route.useSearch();
  const navigate = Route.useNavigate();
  const applyView = useCallback(
    (next: Record<string, unknown>) => {
      void navigate({
        to: "/$org/$project/spans",
        params: { org, project },
        search: () => parseSpansSearch(next),
      });
    },
    [navigate, org, project],
  );
  const applyDefault = useCallback(
    (next: Record<string, unknown>) => {
      void navigate({
        to: "/$org/$project/spans",
        params: { org, project },
        search: () => parseSpansSearch(next),
        replace: true,
      });
    },
    [navigate, org, project],
  );
  const { hold, carried, dismissNotice } = useDefaultSavedView(
    "spans",
    search,
    applyDefault,
    "spans",
  );
  useEffect(() => {
    if (!hold) {
      writeListContext(org, project, "spans", search);
    }
  }, [hold, org, project, search]);
  function clearCarried() {
    dismissNotice();
    void navigate({
      to: "/$org/$project/spans",
      params: { org, project },
      search: (prev) => rangeOnly(prev),
    });
  }
  const [facetsOpen, setFacetsOpen] = useFacetsOpen();
  const range = rangeFromSearch(search);
  const rangeKey = range.kind === "preset" ? range.preset : `${range.from}\n${range.to}`;
  const windowKey = anchorKey(org, project, "spans", {
    rangeKey,
    filter: search.filter,
    search: search.search,
    sort: search.sort ?? "start_time",
    order: search.order ?? "desc",
    eval: search.eval === 1,
    exp: search.exp === 1,
  });
  const listAnchor = useListAnchor(windowKey, false);
  const anchor = listAnchor.anchor;
  const windowId = `${windowKey}\n${anchor}`;
  const [restoreAtMount] = useState(() => (listAnchor.reused ? listAnchor.scroll : undefined));
  const resolved = resolveRange(range, anchor);
  /** The list's window and flags: the facet panel, its presets and the filter bar fetch with it. */
  const facetScope: FacetScope = {
    from: resolved.from,
    to: resolved.to,
    includeEval: search.eval === 1,
    includeExperiments: search.exp === 1,
    search: search.search,
  };
  // Checked spans belong to the list they were checked in: a new filter, search, range or
  // eval/experiment flag clears them.
  const selectionKey = JSON.stringify([
    search.filter,
    search.search,
    rangeKey,
    search.eval,
    search.exp,
  ]);
  const [selection, setSelection] = useState<{ key: string; ids: ReadonlySet<string> }>({
    key: selectionKey,
    ids: NO_SPANS,
  });
  const checkedIds = selection.key === selectionKey ? selection.ids : NO_SPANS;
  const queueReason = addToQueueReason(data.role, checkedIds.size);
  const matchingQueueReason = addToQueueReason(data.role, 0);
  const [queueOpen, setQueueOpen] = useState(false);
  const [queueItems, setQueueItems] = useState<readonly QueueItemTarget[]>([]);
  const [matchOpen, setMatchOpen] = useState(false);
  const listOptions = spanListOptions(org, project, {
    from: resolved.from,
    to: resolved.to,
    sort: search.sort,
    order: search.order,
    search: search.search,
    filter: search.filter,
    includeEval: search.eval === 1,
    includeExperiments: search.exp === 1,
  });
  const list = useInfiniteQuery({
    ...listOptions,
    ...LIST_CACHE,
    placeholderData: keepSameProject(listOptions.queryKey),
    enabled: !hold,
  });
  // Spans that arrived since the anchor: asked once after a return to a remembered window.
  const newRows = useNewRows(
    spanListOptions(org, project, {
      from: new Date(anchor).toISOString(),
      to: new Date(listAnchor.lookedUpAt).toISOString(),
      search: search.search,
      filter: search.filter,
      includeEval: search.eval === 1,
      includeExperiments: search.exp === 1,
      limit: NEW_ROWS_LIMIT,
    }),
    listAnchor.reused &&
      range.kind === "preset" &&
      !hold &&
      list.isSuccess &&
      !list.isPlaceholderData,
  );
  const fetchNextPage = useCallback(() => {
    void list.fetchNextPage();
  }, [list.fetchNextPage]);
  const rows = useMemo(() => list.data?.pages.flatMap((page) => page.data) ?? [], [list.data]);
  const specs = useMemo(() => spanColumnSpecs(), []);
  const lockedIds = useMemo(() => lockedColumnIds(specs), [specs]);
  const defaults = useMemo(() => visibleColumnIds(specs, undefined), [specs]);
  const visible = useMemo(() => {
    const fromUrl = search.cols?.split(",");
    return visibleColumnIds(specs, fromUrl ?? readColumnChoice(TABLE_ID));
  }, [search.cols, specs]);
  const onFilter = useCallback(
    (conjunct: string) => {
      void navigate({
        to: "/$org/$project/spans",
        params: { org, project },
        search: (prev) => withFilter(prev, appendFilter(prev.filter ?? "", conjunct)),
      });
    },
    [navigate, org, project],
  );
  const tableColumns = useMemo(() => orderedSpanColumns(visible, onFilter), [visible, onFilter]);
  function onColumns(ids: string[]) {
    const choice = sameColumnIds(ids, defaults) ? undefined : ids;
    writeColumnChoice(TABLE_ID, choice);
    void navigate({
      to: "/$org/$project/spans",
      params: { org, project },
      search: (prev) => withCols(prev, choice?.join(",")),
    });
  }
  const layout = useListLayout();
  const traceOpen = search.trace !== undefined;
  const listScroll = useRef(0);
  const wasOpen = useRef(traceOpen);

  useLayoutEffect(() => {
    const node = document.querySelector<HTMLElement>(
      '[aria-label="Spans"] [data-scroll-container]',
    );
    if (node && wasOpen.current !== traceOpen) {
      node.scrollTop = listScroll.current;
      node.dispatchEvent(new Event("scroll"));
      wasOpen.current = traceOpen;
    }
    return () => {
      if (node) {
        listScroll.current = node.scrollTop;
      }
    };
  }, [traceOpen]);

  useShortcut("dismiss", () => {
    if (getTraceMaximized()) {
      setTraceMaximized(false);
      return;
    }
    if (!search.trace) {
      return;
    }
    void navigate({
      to: "/$org/$project/spans",
      params: { org, project },
      search: (prev) => withoutTrace(prev),
    });
  });

  const problem = list.isError ? problemOf(list.error) : undefined;
  const filterError = problem?.code === "invalid_filter" ? problem : undefined;
  if (problem && !filterError) {
    throw list.error;
  }

  const selectedRowId = search.trace && search.span ? `${search.trace}:${search.span}` : undefined;

  // A new window (a search change, refresh or the pill) starts at the top, where its rows show.
  const seenWindow = useRef(windowId);
  useLayoutEffect(() => {
    if (seenWindow.current === windowId) {
      return;
    }
    seenWindow.current = windowId;
    const node = document.querySelector<HTMLElement>(
      '[aria-label="Spans"] [data-scroll-container]',
    );
    if (node && node.scrollTop !== 0) {
      node.scrollTop = 0;
      node.dispatchEvent(new Event("scroll"));
    }
  }, [windowId]);

  return (
    <div className="relative h-full min-h-0 flex-1">
      <div className="absolute inset-0">
        <SplitPane
          name="traces"
          mode={layout}
          filmstrip={
            <Filmstrip
              items={rows.map((row) => ({
                id: `${row.trace_id}:${row.span_id}`,
                label: row.name,
                detail: formatDuration(row.duration_ns),
                status: row.status,
              }))}
              selectedId={selectedRowId}
              onSelect={(id) => {
                const row = rows.find(
                  (candidate) => `${candidate.trace_id}:${candidate.span_id}` === id,
                );
                if (!row) {
                  return;
                }
                void navigate({
                  to: "/$org/$project/spans",
                  params: { org, project },
                  search: (prev) => ({ ...prev, trace: row.trace_id, span: row.span_id }),
                });
              }}
              onBack={() => {
                void navigate({
                  to: "/$org/$project/spans",
                  params: { org, project },
                  search: (prev) => withoutTrace(prev),
                });
              }}
            />
          }
          open={traceOpen}
          start={
            <div className="flex h-full min-h-0 flex-col">
              <TooltipProvider>
                <ListToolbar
                  range={range}
                  onRange={(next) => {
                    const nextKey =
                      next.kind === "preset" ? next.preset : `${next.from}\n${next.to}`;
                    if (nextKey === rangeKey) {
                      listAnchor.renew();
                    }
                    void navigate({
                      to: "/$org/$project/spans",
                      params: { org, project },
                      search: (prev) => withRange(prev, next),
                    });
                  }}
                  onRefresh={listAnchor.renew}
                  updatedAt={anchor}
                  search={search.search ?? ""}
                  onSearch={(value) => {
                    void navigate({
                      to: "/$org/$project/spans",
                      params: { org, project },
                      search: (prev) => withSearch(prev, value),
                    });
                  }}
                  evalOn={search.eval === 1}
                  onEval={(on) => {
                    void navigate({
                      to: "/$org/$project/spans",
                      params: { org, project },
                      search: (prev) => withFlag(prev, "eval", on),
                    });
                  }}
                  expOn={search.exp === 1}
                  onExp={(on) => {
                    void navigate({
                      to: "/$org/$project/spans",
                      params: { org, project },
                      search: (prev) => withFlag(prev, "exp", on),
                    });
                  }}
                  notice={
                    carried ? (
                      <CarriedNotice
                        from={carried.from}
                        dropped={carried.dropped}
                        kept={carried.kept}
                        onClear={clearCarried}
                      />
                    ) : null
                  }
                  filter={
                    <FilterBar
                      view="spans"
                      value={search.filter ?? ""}
                      error={filterError}
                      scope={facetScope}
                      onApply={(text) => {
                        void navigate({
                          to: "/$org/$project/spans",
                          params: { org, project },
                          search: (prev) => withFilter(prev, text),
                        });
                      }}
                    />
                  }
                  filtersToggle={
                    <FiltersToggle
                      open={facetsOpen}
                      onOpenChange={setFacetsOpen}
                      filter={search.filter ?? ""}
                    />
                  }
                  presets={
                    <PresetChips
                      hold={hold}
                      view="spans"
                      filter={search.filter ?? ""}
                      onFilter={(text) => {
                        void navigate({
                          to: "/$org/$project/spans",
                          params: { org, project },
                          search: (prev) => withFilter(prev, text),
                        });
                      }}
                      scope={facetScope}
                    />
                  }
                  columns={
                    <ColumnChooser columns={specs} visible={visible} onVisible={onColumns} />
                  }
                  views={<SavedViewsMenu kind="spans" search={search} onApply={applyView} />}
                  actions={
                    checkedIds.size > 0 ? (
                      <DisabledReason reason={queueReason}>
                        <Button
                          type="button"
                          variant="outline"
                          size="sm"
                          disabled={queueReason !== undefined}
                          onClick={() => {
                            setQueueItems(spanItems(checkedIds));
                            setQueueOpen(true);
                          }}
                        >
                          {`Add ${checkedIds.size} to queue`}
                        </Button>
                      </DisabledReason>
                    ) : undefined
                  }
                  moreActions={
                    <DisabledReason reason={matchingQueueReason} className="block w-full">
                      <DropdownMenuItem
                        disabled={matchingQueueReason !== undefined}
                        onSelect={() => {
                          setMatchOpen(true);
                        }}
                      >
                        Add matching to queue…
                      </DropdownMenuItem>
                    </DisabledReason>
                  }
                />
                <AddToQueueDialog
                  open={queueOpen}
                  onOpenChange={setQueueOpen}
                  target="span"
                  items={queueItems}
                  onAdded={() => {
                    setSelection({ key: selectionKey, ids: NO_SPANS });
                  }}
                />
                <AddMatchingDialog
                  open={matchOpen}
                  onOpenChange={setMatchOpen}
                  target="span"
                  selection={{
                    filter: search.filter,
                    search: search.search,
                    from: resolved.from,
                    to: resolved.to,
                    includeExperiments: search.exp === 1,
                  }}
                />
                <div className="flex min-h-0 flex-1">
                  {!hold ? (
                    <FacetPanel
                      open={facetsOpen}
                      view="spans"
                      filter={search.filter ?? ""}
                      onFilter={(text) => {
                        void navigate({
                          to: "/$org/$project/spans",
                          params: { org, project },
                          search: (prev) => withFilter(prev, text),
                        });
                      }}
                      scope={facetScope}
                    />
                  ) : null}
                  <div className="flex min-w-0 flex-1 flex-col">
                    {filterError ? (
                      <div className="mx-auto flex max-w-md flex-col gap-2 px-4 py-16">
                        <h2 className="text-body font-medium">{filterError.title}</h2>
                        <p className="text-body text-destructive">{filterMessage(filterError)}</p>
                      </div>
                    ) : !hold && list.data && !(list.isPlaceholderData && rows.length === 0) ? (
                      <>
                        <DataTable
                          tableId="spans"
                          ariaLabel="Spans"
                          columns={tableColumns}
                          rows={rows}
                          getRowId={(row) => `${row.trace_id}:${row.span_id}`}
                          selectedRowId={selectedRowId}
                          checkedIds={checkedIds}
                          onCheckedChange={(ids) => {
                            setSelection({ key: selectionKey, ids });
                          }}
                          rowTone={spanRowTone}
                          onReorder={onColumns}
                          lockedColumnIds={lockedIds}
                          onActivate={(row) => {
                            void navigate({
                              to: "/$org/$project/spans",
                              params: { org, project },
                              search: (prev) => ({
                                ...prev,
                                trace: row.trace_id,
                                span: row.span_id,
                              }),
                            });
                          }}
                          onSelectionMove={(row) => {
                            void navigate({
                              to: "/$org/$project/spans",
                              params: { org, project },
                              search: (prev) => ({
                                ...prev,
                                trace: row.trace_id,
                                span: row.span_id,
                              }),
                              replace: true,
                            });
                          }}
                          stale={list.isPlaceholderData}
                          notice={
                            newRows && newRows.count > 0 ? (
                              <NewRowsPill
                                label={countLabel(
                                  newRows.count,
                                  newRows.more,
                                  "new span",
                                  "new spans",
                                )}
                                onClick={listAnchor.renew}
                              />
                            ) : null
                          }
                          onScrollAnchor={
                            list.isPlaceholderData ? undefined : listAnchor.rememberScroll
                          }
                          restoreAnchor={restoreAtMount}
                          hasNextPage={list.hasNextPage && !list.isPlaceholderData}
                          isFetchingNextPage={list.isFetchingNextPage}
                          fetchNextPage={fetchNextPage}
                          sorting={{
                            id: SORT_COLUMN[search.sort ?? "start_time"],
                            desc: (search.order ?? "desc") === "desc",
                          }}
                          onSortingChange={(next) => {
                            void navigate({
                              to: "/$org/$project/spans",
                              params: { org, project },
                              search: (prev) => withSort(prev, next),
                            });
                          }}
                          emptyState={<EmptyState icon={Rows3} title="No spans" />}
                        />
                        <div className="flex h-7 shrink-0 items-center justify-end border-t border-border bg-surface px-3 text-caption text-muted-foreground tabular-nums">
                          {rows.length} loaded
                        </div>
                      </>
                    ) : null}
                  </div>
                </div>
              </TooltipProvider>
            </div>
          }
          end={
            search.trace ? (
              <TraceView
                traceId={search.trace}
                spanId={search.span}
                onAddFilter={onFilter}
                layout={<TraceLayoutControls />}
                onClose={() => {
                  return navigate({
                    to: "/$org/$project/spans",
                    params: { org, project },
                    search: (prev) => withoutTrace(prev),
                  });
                }}
                onSelectSpan={(spanId) => {
                  void navigate({
                    to: "/$org/$project/spans",
                    params: { org, project },
                    search: (prev) => ({ ...prev, span: spanId }),
                    replace: true,
                  });
                }}
                onShowSummary={() => {
                  void navigate({
                    to: "/$org/$project/spans",
                    params: { org, project },
                    search: (prev) => withoutSpanParam(prev),
                    replace: true,
                  });
                }}
              />
            ) : null
          }
        />
      </div>
    </div>
  );
}

function withRange(search: SpansSearch, state: RangeState): SpansSearch {
  const { range: _range, from: _from, to: _to, ...rest } = search;
  if (state.kind === "preset") {
    return { ...rest, range: state.preset };
  }
  return { ...rest, from: state.from, to: state.to };
}

function withSearch(search: SpansSearch, value: string): SpansSearch {
  const { search: _search, ...rest } = search;
  const trimmed = value.trim();
  return trimmed.length > 0 ? { ...rest, search: trimmed } : rest;
}

function withFilter(search: SpansSearch, value: string): SpansSearch {
  const { filter: _filter, ...rest } = search;
  const trimmed = value.trim();
  return trimmed.length > 0 ? { ...rest, filter: trimmed } : rest;
}

function withFlag(search: SpansSearch, key: "eval" | "exp", on: boolean): SpansSearch {
  const { [key]: _flag, ...rest } = search;
  return on ? { ...rest, [key]: 1 } : rest;
}

function withCols(search: SpansSearch, cols: string | undefined): SpansSearch {
  const { cols: _cols, ...rest } = search;
  return cols ? { ...rest, cols } : rest;
}

function withSort(search: SpansSearch, next: { id: string; desc: boolean } | null): SpansSearch {
  const { sort: _sort, order: _order, ...rest } = search;
  if (!next) {
    return rest;
  }
  const sort = COLUMN_SORT[next.id];
  if (!sort) {
    return rest;
  }
  return { ...rest, sort, order: next.desc ? "desc" : "asc" };
}

function withoutSpanParam(search: SpansSearch): SpansSearch {
  const { span: _span, ...rest } = search;
  return rest;
}

function withoutTrace(search: SpansSearch): SpansSearch {
  const { trace: _trace, span: _span, ...rest } = search;
  return rest;
}
