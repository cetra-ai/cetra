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
import { PlanLimitPrompt } from "./plan-limit-prompt";

const DETAIL = "The plan does not allow this many alert rules.";

/**
 * Renders the prompt alone, under a root route with the router and query client it needs;
 * returns the query client to inspect the entitlements query.
 */
async function renderPrompt(props: Partial<Parameters<typeof PlanLimitPrompt>[0]> = {}) {
  const queryClient = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  });
  const root = createRootRoute({
    component: () => (
      <PlanLimitPrompt org="acme" limit="max_alert_rules" detail={DETAIL} {...props} />
    ),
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
  return { queryClient };
}

/** The fixture's entitlements with the plan named `name` and `limits` replaced. */
function entitlementsWith(name: string, limits: Record<string, number>) {
  return {
    ...entitlementsFixture,
    plan: { ...entitlementsFixture.plan, name },
    limits,
  };
}

it("names the plan and the limit", async () => {
  server.use(
    http.get("/api/v1/orgs/:org/entitlements", () =>
      HttpResponse.json(entitlementsWith("Free", { max_alert_rules: 1 })),
    ),
  );

  await renderPrompt();

  expect(await screen.findByText("Free includes 1 enabled alert rule.")).toBeInTheDocument();
  expect(screen.getByRole("link", { name: "Upgrade for more" })).toHaveAttribute(
    "href",
    "/acme/settings/plan",
  );
});

it("uses the plural noun and thousands separators", async () => {
  server.use(
    http.get("/api/v1/orgs/:org/entitlements", () =>
      HttpResponse.json(entitlementsWith("Pro", { max_seats: 1000 })),
    ),
  );

  await renderPrompt({ limit: "max_seats" });

  expect(await screen.findByText("Pro includes 1,000 seats.")).toBeInTheDocument();
});

it("falls back to the server detail when the limit is unset", async () => {
  server.use(
    http.get("/api/v1/orgs/:org/entitlements", () =>
      HttpResponse.json({ ...entitlementsFixture, limits: {} }),
    ),
  );

  await renderPrompt();

  // Wait for the entitlements, so the detail is not shown only because they are loading.
  expect(await screen.findByRole("link", { name: "Upgrade for more" })).toBeInTheDocument();
  expect(screen.getByText(DETAIL)).toBeInTheDocument();
});

it("shows the detail and no link while the entitlements fail", async () => {
  server.use(
    http.get("/api/v1/orgs/:org/entitlements", () =>
      HttpResponse.json({ title: "Server error", status: 500 }, { status: 500 }),
    ),
  );

  const { queryClient } = await renderPrompt();

  expect(screen.getByText(DETAIL)).toBeInTheDocument();
  await waitFor(() => expect(queryClient.getQueryCache().getAll()[0]?.state.status).toBe("error"));
  expect(screen.getByText(DETAIL)).toBeInTheDocument();
  expect(screen.queryByRole("link", { name: "Upgrade for more" })).not.toBeInTheDocument();
});

it("shows no button when the instance sets no upgrade URL", async () => {
  server.use(
    http.get("/api/v1/orgs/:org/entitlements", () =>
      HttpResponse.json({
        ...entitlementsWith("Free", { max_alert_rules: 1 }),
        upgrade_url: undefined,
      }),
    ),
  );

  await renderPrompt();

  expect(await screen.findByText("Free includes 1 enabled alert rule.")).toBeInTheDocument();
  expect(screen.queryByRole("link", { name: "Upgrade for more" })).not.toBeInTheDocument();
});

it("shows the hint", async () => {
  server.use(
    http.get("/api/v1/orgs/:org/entitlements", () =>
      HttpResponse.json(entitlementsWith("Free", { max_alert_rules: 1 })),
    ),
  );

  await renderPrompt({ hint: "Disable another rule." });

  expect(await screen.findByText("Disable another rule.")).toBeInTheDocument();
});
