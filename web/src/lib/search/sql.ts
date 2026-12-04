import { isEmbedMode } from "@/lib/embed";
import {
  parseEnum,
  parseFlag,
  parseRfc3339,
  parseString,
  parseViewId,
  SEARCH_MAX,
} from "@/lib/search/common";
import { PRESETS, type Preset, type RangeState } from "@/lib/time-range";

export type SqlSearch = {
  range?: Preset;
  from?: string;
  to?: string;
  /** Saved query id. */
  view?: string;
  /** Embed-only: the query the console opens with, in a single tab. */
  query?: string;
  /** Embed-only: run `query` once when the console opens. */
  autorun?: 1;
};

export function parseSqlSearch(search: Record<string, unknown>): SqlSearch {
  const range = parseEnum(search.range, PRESETS);
  const from = parseRfc3339(search.from);
  const to = parseRfc3339(search.to);
  const absolute = from !== undefined && to !== undefined && Date.parse(from) < Date.parse(to);
  const view = parseViewId(search.view);
  const embed = isEmbedMode();
  const query = embed ? parseString(search.query, SEARCH_MAX) : undefined;
  const autorun = embed && query !== undefined && parseFlag(search.autorun);
  return {
    ...(range ? { range } : {}),
    ...(absolute ? { from, to } : {}),
    ...(view ? { view } : {}),
    ...(query ? { query } : {}),
    ...(autorun ? { autorun: 1 } : {}),
  };
}

/** `search` with its range replaced by `state`. Other keys are kept. */
export function withSqlRange(search: SqlSearch, state: RangeState): SqlSearch {
  const { range: _range, from: _from, to: _to, ...rest } = search;
  if (state.kind === "preset") {
    return { ...rest, range: state.preset };
  }
  return { ...rest, from: state.from, to: state.to };
}

/** `search` without `view`. */
export function withoutView(search: SqlSearch): SqlSearch {
  const { view: _view, ...rest } = search;
  return rest;
}
