import { createContext, type ReactNode, useContext } from "react";

/** The list's active search text, so its cells can mark what matched (05 § Full-text search). */
export const SearchHighlightContext = createContext<string | undefined>(undefined);

/**
 * `text` with every case-insensitive occurrence of `query` marked, as the list search matches it:
 * the whole search text as one substring. An empty query marks nothing.
 */
export function highlightMatches(text: string, query: string | undefined): ReactNode {
  const needle = query?.trim().toLowerCase();
  if (!needle) {
    return text;
  }
  const haystack = text.toLowerCase();
  const parts: ReactNode[] = [];
  let from = 0;
  let at = haystack.indexOf(needle);
  while (at >= 0) {
    if (at > from) {
      parts.push(text.slice(from, at));
    }
    parts.push(
      <mark key={at} className="rounded-sm bg-primary/25 text-inherit">
        {text.slice(at, at + needle.length)}
      </mark>,
    );
    from = at + needle.length;
    at = haystack.indexOf(needle, from);
  }
  if (parts.length === 0) {
    return text;
  }
  if (from < text.length) {
    parts.push(text.slice(from));
  }
  return parts;
}

/** How many characters a snippet keeps before the first match. */
const SNIPPET_LEAD = 12;

/**
 * `text` from shortly before the first match of `query`, after "…", so a one-line cell shows what
 * matched; `text` itself when the match is near the start or there is none. Starts on a word.
 */
export function snippetAround(text: string, query: string | undefined): string {
  const needle = query?.trim().toLowerCase();
  if (!needle) {
    return text;
  }
  const at = text.toLowerCase().indexOf(needle);
  if (at <= SNIPPET_LEAD) {
    return text;
  }
  const space = text.lastIndexOf(" ", at - SNIPPET_LEAD);
  const start = space >= 0 ? space + 1 : at - SNIPPET_LEAD;
  return `…${text.slice(start)}`;
}

/** `text` with the list's active search marked, starting near the first match. */
export function SearchHighlighted({ text }: { text: string }) {
  const query = useContext(SearchHighlightContext);
  return highlightMatches(snippetAround(text, query), query);
}
