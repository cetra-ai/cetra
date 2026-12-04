import { hashKey, type QueryKey, useQueryClient } from "@tanstack/react-query";
import { useEffect, useState } from "react";

/**
 * How long the last fetch of `queryKey` took, in whole ms, measured in the browser the way the
 * SQL console times its runs; undefined while off, before the first fetch ends, or while one runs.
 */
export function useFetchMs(queryKey: QueryKey, enabled: boolean): number | undefined {
  const client = useQueryClient();
  const hash = hashKey(queryKey);
  const [ms, setMs] = useState<number | undefined>();
  useEffect(() => {
    setMs(undefined);
    if (!enabled) {
      return;
    }
    // A fetch the query started in the same commit is timed from here: at most a frame short.
    let started =
      client.getQueryCache().get(hash)?.state.fetchStatus === "fetching"
        ? performance.now()
        : undefined;
    return client.getQueryCache().subscribe((event) => {
      if (event.type !== "updated" || event.query.queryHash !== hash) {
        return;
      }
      if (event.action.type === "fetch") {
        started = performance.now();
        setMs(undefined);
      } else if (event.action.type === "success" && started !== undefined) {
        setMs(Math.round(performance.now() - started));
        started = undefined;
      }
    });
  }, [client, hash, enabled]);
  return ms;
}
