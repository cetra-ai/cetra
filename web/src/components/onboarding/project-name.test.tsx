import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import {
  createMemoryHistory,
  createRootRoute,
  createRoute,
  createRouter,
  RouterProvider,
} from "@tanstack/react-router";
import { render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { HttpResponse, http } from "msw";
import { expect, it, vi } from "vitest";
import { projectRef } from "@/api/project-ref";
import type { Schema } from "@/api/types";
import { type Naming, ProjectName } from "@/components/onboarding/project-name";
import { ProjectProvider } from "@/components/shell/project-context";
import { SLUG_FIXED_MESSAGE } from "@/lib/project-rename";
import { projectSlugError } from "@/lib/project-slug";
import { server } from "@/mocks/node";
import { problemResponse } from "@/test/problem";
import projectFixture from "../../../../fixtures/api/static/project.json";

/** Renders the name area in the project context, at the traces page's route; returns the user and the router. */
async function renderName(naming: Naming, slugChangeable: boolean) {
  const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  const rootRoute = createRootRoute({
    component: () => (
      <ProjectProvider
        value={{
          org: "acme",
          project: "support-bot",
          ref: projectRef("acme", "support-bot"),
          data: {
            ...projectFixture,
            role: "owner",
            slug_changeable: slugChangeable,
          } as Schema<"Project">,
        }}
      >
        <ProjectName naming={naming} />
      </ProjectProvider>
    ),
  });
  const traces = createRoute({
    getParentRoute: () => rootRoute,
    path: "$org/$project/traces",
    component: () => null,
  });
  const router = createRouter({
    routeTree: rootRoute.addChildren([traces]),
    history: createMemoryHistory({ initialEntries: ["/acme/support-bot/traces"] }),
  });
  render(
    <QueryClientProvider client={queryClient}>
      <RouterProvider router={router} />
    </QueryClientProvider>,
  );
  await router.load();
  return { user: userEvent.setup(), router };
}

/** Records each PATCH body and answers with the project merged with it. */
function recordPatches() {
  const bodies: unknown[] = [];
  server.use(
    http.patch("/api/v1/projects/:project", async ({ request }) => {
      const body = (await request.json()) as Record<string, unknown>;
      bodies.push(body);
      return HttpResponse.json({ ...projectFixture, ...body });
    }),
  );
  return bodies;
}

it("saves the name only", async () => {
  const bodies = recordPatches();
  const { user, router } = await renderName(
    { form: true, fixedNotice: false, onSlugFixed: vi.fn() },
    true,
  );

  const name = screen.getByRole("textbox", { name: "Name" });
  await user.clear(name);
  await user.type(name, "Checkout bot");
  await user.click(screen.getByRole("button", { name: "Save" }));

  await waitFor(() => {
    expect(bodies).toEqual([{ name: "Checkout bot" }]);
  });
  expect(router.state.location.pathname).toBe("/acme/support-bot/traces");
});

it("changes the slug and moves to the new URL", async () => {
  const bodies = recordPatches();
  const { user, router } = await renderName(
    { form: true, fixedNotice: false, onSlugFixed: vi.fn() },
    true,
  );

  const slug = screen.getByRole("textbox", { name: "Slug" });
  await user.clear(slug);
  await user.type(slug, "checkout-bot");
  await user.click(screen.getByRole("button", { name: "Save" }));

  await waitFor(() => {
    expect(router.state.location.pathname).toBe("/acme/checkout-bot/traces");
  });
  expect(bodies).toEqual([{ slug: "checkout-bot" }]);
});

it("checks the slug before sending", async () => {
  const bodies = recordPatches();
  const { user } = await renderName({ form: true, fixedNotice: false, onSlugFixed: vi.fn() }, true);

  const slug = screen.getByRole("textbox", { name: "Slug" });
  await user.clear(slug);
  await user.type(slug, "Bad Slug");
  await user.click(screen.getByRole("button", { name: "Save" }));

  const message = projectSlugError("Bad Slug");
  expect(message).toBeDefined();
  expect(await screen.findByText(message ?? "")).toBeInTheDocument();
  expect(bodies).toEqual([]);
});

it("shows a taken slug on its field", async () => {
  server.use(
    http.patch("/api/v1/projects/:project", () =>
      problemResponse(409, "conflict", {
        detail: "slug taken",
        errors: [{ field: "slug", message: "is taken" }],
      }),
    ),
  );
  const { user } = await renderName({ form: true, fixedNotice: false, onSlugFixed: vi.fn() }, true);

  const slug = screen.getByRole("textbox", { name: "Slug" });
  await user.clear(slug);
  await user.type(slug, "taken-slug");
  await user.click(screen.getByRole("button", { name: "Save" }));

  expect(await screen.findByText("This slug is taken.")).toBeInTheDocument();
});

it("reports a slug fixed refusal", async () => {
  server.use(
    http.patch("/api/v1/projects/:project", () =>
      problemResponse(409, "conflict", { detail: "slug fixed" }),
    ),
  );
  const onSlugFixed = vi.fn();
  const { user } = await renderName({ form: true, fixedNotice: false, onSlugFixed }, true);

  const slug = screen.getByRole("textbox", { name: "Slug" });
  await user.clear(slug);
  await user.type(slug, "checkout-bot");
  await user.click(screen.getByRole("button", { name: "Save" }));

  await waitFor(() => {
    expect(onSlugFixed).toHaveBeenCalledTimes(1);
  });
});

it("keeps Save disabled until something changes", async () => {
  await renderName({ form: true, fixedNotice: false, onSlugFixed: vi.fn() }, true);
  expect(screen.getByRole("button", { name: "Save" })).toBeDisabled();
});

it("shows the slug fixed message with Rename", async () => {
  await renderName({ form: false, fixedNotice: true, onSlugFixed: vi.fn() }, false);

  expect(screen.getByRole("button", { name: "Rename" })).toBeInTheDocument();
  expect(screen.queryByRole("form", { name: "Project name" })).toBeNull();
  expect(screen.getByRole("alert")).toHaveTextContent(SLUG_FIXED_MESSAGE);
});

it("renames from the dialog", async () => {
  const bodies = recordPatches();
  const { user } = await renderName(
    { form: false, fixedNotice: false, onSlugFixed: vi.fn() },
    false,
  );

  expect(screen.getByText(/Project:/)).toBeInTheDocument();
  expect(screen.getByText("Support bot")).toBeInTheDocument();
  await user.click(screen.getByRole("button", { name: "Rename" }));

  expect(await screen.findByRole("dialog", { name: "Rename project" })).toBeInTheDocument();
  expect(screen.getByRole("textbox", { name: "Name" })).toBeInTheDocument();
  expect(screen.queryByRole("textbox", { name: "Slug" })).toBeNull();
  const name = screen.getByRole("textbox", { name: "Name" });
  await user.clear(name);
  await user.type(name, "Checkout bot");
  await user.click(screen.getByRole("button", { name: "Save" }));

  await waitFor(() => {
    expect(screen.queryByRole("dialog")).toBeNull();
  });
  expect(bodies).toEqual([{ name: "Checkout bot" }]);
});

it("offers the slug in the dialog while it can change", async () => {
  const { user } = await renderName(
    { form: false, fixedNotice: false, onSlugFixed: vi.fn() },
    true,
  );

  await user.click(screen.getByRole("button", { name: "Rename" }));
  expect(await screen.findByRole("textbox", { name: "Slug" })).toHaveValue("support-bot");
});

it("keeps the dialog open while saving", async () => {
  let release!: () => void;
  const gate = new Promise<void>((resolve) => {
    release = resolve;
  });
  server.use(
    http.patch("/api/v1/projects/:project", async ({ request }) => {
      const body = (await request.json()) as Record<string, unknown>;
      await gate;
      return HttpResponse.json({ ...projectFixture, ...body });
    }),
  );
  const { user, router } = await renderName(
    { form: false, fixedNotice: false, onSlugFixed: vi.fn() },
    true,
  );

  await user.click(screen.getByRole("button", { name: "Rename" }));
  const slug = await screen.findByRole("textbox", { name: "Slug" });
  await user.clear(slug);
  await user.type(slug, "checkout-bot");
  await user.click(screen.getByRole("button", { name: "Save" }));

  expect(await screen.findByRole("button", { name: "Cancel" })).toBeDisabled();
  await user.keyboard("{Escape}");
  expect(screen.getByRole("dialog")).toBeInTheDocument();

  release();
  await waitFor(() => {
    expect(router.state.location.pathname).toBe("/acme/checkout-bot/traces");
  });
  expect(screen.queryByRole("dialog")).toBeNull();
});

it("cancel keeps the values", async () => {
  const bodies = recordPatches();
  const { user } = await renderName(
    { form: false, fixedNotice: false, onSlugFixed: vi.fn() },
    false,
  );

  await user.click(screen.getByRole("button", { name: "Rename" }));
  const name = await screen.findByRole("textbox", { name: "Name" });
  await user.clear(name);
  await user.type(name, "Checkout bot");
  await user.click(screen.getByRole("button", { name: "Cancel" }));
  await waitFor(() => {
    expect(screen.queryByRole("dialog")).toBeNull();
  });

  await user.click(screen.getByRole("button", { name: "Rename" }));
  expect(await screen.findByRole("textbox", { name: "Name" })).toHaveValue("Support bot");
  expect(bodies).toEqual([]);
});
