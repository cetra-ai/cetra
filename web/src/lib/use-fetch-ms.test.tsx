import { QueryClient, QueryClientProvider, useQuery } from "@tanstack/react-query";
import { renderHook, waitFor } from "@testing-library/react";
import type { ReactNode } from "react";
import { expect, it } from "vitest";
import { useFetchMs } from "@/lib/use-fetch-ms";

function wrapper(client: QueryClient) {
  return ({ children }: { children: ReactNode }) => (
    <QueryClientProvider client={client}>{children}</QueryClientProvider>
  );
}

it("times a query's fetch, and stays off when disabled", async () => {
  const client = new QueryClient();
  const key = ["timed"];
  const { result } = renderHook(
    () => {
      useQuery({
        queryKey: key,
        queryFn: () => new Promise((resolve) => setTimeout(() => resolve(1), 20)),
      });
      return { on: useFetchMs(key, true), off: useFetchMs(key, false) };
    },
    { wrapper: wrapper(client) },
  );
  await waitFor(() => expect(result.current.on).toBeTypeOf("number"));
  expect(result.current.on).toBeGreaterThanOrEqual(10);
  expect(result.current.off).toBeUndefined();
});
