import { MutationCache, QueryClient, type QueryKey } from "@tanstack/react-query";
import createClient from "openapi-fetch";
import createQueryHooks from "openapi-react-query";
import { problemOf } from "./problem";
import type { paths } from "./schema.gen";
import { unauthorizedMiddleware } from "./session";

const API_BASE_URL = typeof window !== "undefined" ? window.location.origin : "https://cetra.sh";

export const api = createClient<paths>({
  baseUrl: API_BASE_URL,
  credentials: "same-origin",
  // Read fetch at call time. The client is created at import, before tests install MSW.
  fetch: (request: Request) => globalThis.fetch(request),
});

api.use(unauthorizedMiddleware);

/**
 * `api` without the 401 handler: for background polls whose 401 must not send the user to sign-in
 * (the waiting project's probe, D-FR-8).
 */
export const quietApi = createClient<paths>({
  baseUrl: API_BASE_URL,
  credentials: "same-origin",
  fetch: (request: Request) => globalThis.fetch(request),
});

export const $api = createQueryHooks(api);

/** Up to 2 retries. A problem response with status 400–499 is not retried. */
export function retryQuery(failureCount: number, error: unknown): boolean {
  const problem = problemOf(error);
  if (problem && problem.status >= 400 && problem.status <= 499) {
    return false;
  }
  return failureCount < 2;
}

const LIST_PATHS: ReadonlySet<string> = new Set([
  "/api/v1/projects/{project}/traces",
  "/api/v1/projects/{project}/spans",
  "/api/v1/projects/{project}/sessions",
  "/api/v1/projects/{project}/users",
]);

/**
 * A list query of Traces, Spans, Sessions or Users, or a widget query (the traces histogram, the
 * Users KPIs): cached as long as a list window, D-C-23. The widget path is `WIDGET_QUERY_PATH` in
 * `@/api/dashboards`, written out here: importing it would be a cycle through `$api`.
 */
export function isWindowQuery(query: { queryKey: QueryKey }): boolean {
  if (query.queryKey[0] === "post") {
    return query.queryKey[1] === "/api/v1/projects/{project}/dashboards/query";
  }
  return query.queryKey[0] === "get" && LIST_PATHS.has(String(query.queryKey[1]));
}

export function createAppQueryClient(): QueryClient {
  const client: QueryClient = new QueryClient({
    // A write marks the lists stale without refetching the one on screen; the next mount
    // refetches it in the background.
    mutationCache: new MutationCache({
      onSuccess: () => {
        void client.invalidateQueries({ predicate: isWindowQuery, refetchType: "none" });
      },
    }),
    defaultOptions: {
      queries: {
        staleTime: 30_000,
        refetchOnWindowFocus: false,
        retry: retryQuery,
      },
    },
  });
  return client;
}
