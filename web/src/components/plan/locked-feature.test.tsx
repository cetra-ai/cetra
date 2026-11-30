import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import {
  createMemoryHistory,
  createRootRoute,
  createRouter,
  RouterProvider,
} from "@tanstack/react-router";
import { render, screen, waitFor } from "@testing-library/react";
import { HttpResponse, http } from "msw";
import { expect, it } from "vitest";
import { server } from "@/mocks/node";
import entitlementsFixture from "../../../../fixtures/api/static/org-entitlements.json";
import type { Feature } from "./feature-label";
import { LockedFeature } from "./locked-feature";

/** Renders the lock line alone, under a root route with the router and query client it needs. */
async function renderLocked(feature: Feature) {
  const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  const root = createRootRoute({
    component: () => <LockedFeature feature={feature} org="acme" />,
  });
  const router = createRouter({
    routeTree: root,
    history: createMemoryHistory({ initialEntries: ["/"] }),
  });
  render(
    <QueryClientProvider client={queryClient}>
      <RouterProvider router={router} />
    </QueryClientProvider>,
  );
  await router.load();
  return queryClient;
}

it("says what unlocks the feature", async () => {
  await renderLocked("project_roles");

  expect(screen.getByRole("note", { name: "Locked feature" })).toHaveTextContent(
    "Available with the Teams add-on or an enterprise licence.",
  );
  expect(await screen.findByRole("link", { name: "Upgrade" })).toBeInTheDocument();
});

it("says what unlocks single sign-on", async () => {
  await renderLocked("org_sso");

  expect(screen.getByRole("note", { name: "Locked feature" })).toHaveTextContent(
    "Available with the Teams add-on or an enterprise licence.",
  );
  expect(await screen.findByRole("link", { name: "Upgrade" })).toBeInTheDocument();
});

it("leads to the Plan page in the same tab", async () => {
  await renderLocked("sso_enforcement");

  const link = await screen.findByRole("link", { name: "Upgrade" });
  expect(link).toHaveAttribute("href", "/acme/settings/plan");
  expect(link).not.toHaveAttribute("target");
});

it("has no upgrade link without an upgrade URL", async () => {
  const { upgrade_url: _omitted, ...rest } = entitlementsFixture;
  server.use(http.get("/api/v1/orgs/:org/entitlements", () => HttpResponse.json(rest)));

  const queryClient = await renderLocked("sso_enforcement");

  // Wait for the entitlements, so the link is not absent only because they are loading.
  await waitFor(() =>
    expect(queryClient.getQueryCache().getAll()[0]?.state.status).toBe("success"),
  );
  expect(screen.queryByRole("link", { name: "Upgrade" })).toBeNull();
});
