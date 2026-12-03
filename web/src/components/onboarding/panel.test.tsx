import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import {
  createMemoryHistory,
  createRootRoute,
  createRouter,
  RouterProvider,
} from "@tanstack/react-router";
import { render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { HttpResponse, http } from "msw";
import { expect, it, vi } from "vitest";
import { projectRef } from "@/api/project-ref";
import { meQuery } from "@/api/queries";
import { OnboardingPanel } from "@/components/onboarding/panel";
import { ProjectProvider } from "@/components/shell/project-context";
import { TooltipProvider } from "@/components/ui/tooltip";
import { server } from "@/mocks/node";
import meFixture from "../../../../fixtures/api/static/me.json";
import projectFixture from "../../../../fixtures/api/static/project.json";

const ORIGIN = "https://cell.example";
const PROJECT = "playground";

/** Renders the panel inside the project context of `org`; returns the user and the query client. */
async function renderPanel(org: string) {
  const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  const rootRoute = createRootRoute({
    component: () => (
      <ProjectProvider
        value={{
          org,
          project: PROJECT,
          ref: projectRef(org, PROJECT),
          data: { ...projectFixture, slug: PROJECT, name: "Playground", role: "owner" },
        }}
      >
        <TooltipProvider>
          <OnboardingPanel origin={ORIGIN} createdKey={undefined} onKeyCreated={vi.fn()} />
        </TooltipProvider>
      </ProjectProvider>
    ),
  });
  const router = createRouter({
    routeTree: rootRoute,
    history: createMemoryHistory({ initialEntries: ["/"] }),
  });
  render(
    <QueryClientProvider client={queryClient}>
      <RouterProvider router={router} />
    </QueryClientProvider>,
  );
  await router.load();
  return { user: userEvent.setup(), queryClient };
}

it("explains that Demo org projects cannot receive traces", async () => {
  await renderPanel("demo");
  expect(
    screen.getByText(/Projects in the Demo org hold sample data/, { exact: false }),
  ).toBeInTheDocument();
  expect(await screen.findByRole("link", { name: "Go to Acme" })).toHaveAttribute("href", "/acme");
  expect(screen.queryByRole("heading", { name: "Connect your app" })).toBeNull();
  expect(screen.queryByText(/npx @cetra-ai\/cli/)).toBeNull();
  expect(screen.queryByRole("tab", { name: "OTel env vars" })).toBeNull();
});

it("leaves the link out when the user has no org of their own", async () => {
  server.use(http.get("/api/auth/me", () => HttpResponse.json({ ...meFixture, orgs: [] })));
  const { queryClient } = await renderPanel("demo");
  expect(
    screen.getByText(/Projects in the Demo org hold sample data/, { exact: false }),
  ).toBeInTheDocument();
  await waitFor(() => {
    expect(queryClient.getQueryState(meQuery.queryKey)?.status).toBe("success");
  });
  expect(screen.queryByRole("link", { name: /Go to/ })).toBeNull();
});

it("shows the first screen outside the Demo org", async () => {
  await renderPanel("acme");
  expect(await screen.findByRole("heading", { name: "Connect your app" })).toBeInTheDocument();
  expect(screen.queryByText(/Projects in the Demo org hold sample data/)).toBeNull();
});
