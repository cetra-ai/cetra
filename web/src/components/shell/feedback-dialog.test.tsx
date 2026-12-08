import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import {
  createMemoryHistory,
  createRootRoute,
  createRoute,
  createRouter,
  Outlet,
  RouterProvider,
} from "@tanstack/react-router";
import { render, screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { HttpResponse, http } from "msw";
import { describe, expect, it } from "vitest";
import { FeedbackDialog } from "@/components/shell/feedback-dialog";
import { server } from "@/mocks/node";
import { problemResponse } from "@/test/problem";
import authConfigFixture from "../../../../fixtures/api/static/auth-config.json";

async function renderDialog(initialPath = "/acme/support-bot/traces") {
  const queryClient = new QueryClient({
    defaultOptions: {
      queries: { retry: false, gcTime: Infinity, staleTime: Infinity },
    },
  });
  const rootRoute = createRootRoute({ component: () => <Outlet /> });
  const orgRoute = createRoute({
    getParentRoute: () => rootRoute,
    path: "/$org",
    component: () => <Outlet />,
  });
  const projectRoute = createRoute({
    getParentRoute: () => orgRoute,
    path: "/$project/traces",
    component: () => <FeedbackDialog open onOpenChange={() => undefined} />,
  });
  const router = createRouter({
    routeTree: rootRoute.addChildren([orgRoute.addChildren([projectRoute])]),
    history: createMemoryHistory({ initialEntries: [initialPath] }),
  });
  render(
    <QueryClientProvider client={queryClient}>
      <RouterProvider router={router} />
    </QueryClientProvider>,
  );
  await router.load();
  return { user: userEvent.setup() };
}

describe("FeedbackDialog", () => {
  it("shows outbound GitHub and contact links when feedback_enabled is false", async () => {
    await renderDialog();

    expect(await screen.findByRole("link", { name: /Report a bug/ })).toHaveAttribute(
      "href",
      expect.stringContaining("https://github.com/cetra-ai/cetra/issues/new"),
    );
    expect(screen.getByRole("link", { name: /Request a feature/ })).toHaveAttribute(
      "href",
      "https://github.com/cetra-ai/cetra/discussions/new?category=ideas",
    );
    expect(screen.getByRole("link", { name: /Send private feedback/ })).toHaveAttribute(
      "href",
      "https://cetra.sh/contact/?topic=feedback",
    );
    expect(screen.queryByRole("textbox", { name: "Feedback message" })).toBeNull();
  });

  it("submits inline feedback when feedback_enabled is true", async () => {
    let submitted: unknown;
    server.use(
      http.get("/api/auth/config", () =>
        HttpResponse.json({ ...authConfigFixture, feedback_enabled: true }),
      ),
      http.post("/api/v1/product-feedback", async ({ request }) => {
        submitted = await request.json();
        return new HttpResponse(null, { status: 204 });
      }),
    );

    const { user } = await renderDialog();

    const box = await screen.findByRole("textbox", { name: "Feedback message" });
    await user.click(screen.getByRole("button", { name: "Bug" }));
    await user.type(box, "Filters reset when switching tabs.");
    await user.click(screen.getByRole("button", { name: "Send feedback" }));

    expect(await screen.findByText("Thanks for the feedback.")).toBeInTheDocument();
    expect(submitted).toEqual({
      category: "bug",
      message: "Filters reset when switching tabs.",
      org: "acme",
      page: "/acme/support-bot/traces",
    });
  });

  it("shows a rate-limit error when the server answers 429", async () => {
    server.use(
      http.get("/api/auth/config", () =>
        HttpResponse.json({ ...authConfigFixture, feedback_enabled: true }),
      ),
      http.post("/api/v1/product-feedback", () => problemResponse(429, "rate_limited")),
    );

    const { user } = await renderDialog();

    const box = await screen.findByRole("textbox", { name: "Feedback message" });
    await user.type(box, "Another quick note");
    await user.click(screen.getByRole("button", { name: "Send feedback" }));

    expect(await screen.findByRole("alert")).toHaveTextContent(/try again in a few minutes/i);
  });
});
