import { act, screen, waitFor } from "@testing-library/react";
import { HttpResponse, http } from "msw";
import { beforeEach, expect, it } from "vitest";
import { readLastProject, rememberLastProject } from "@/lib/last-project";
import { server } from "@/mocks/node";
import { problemResponse } from "@/test/problem";
import { renderApp } from "@/test/render";
import projectsFixture from "../../../../fixtures/api/static/projects.json";

beforeEach(() => {
  localStorage.clear();
});

/** Answers the project GET with `status` for `slug` only; other projects pass through to the default handler. */
function failProject(slug: string, status: 403 | 404) {
  server.use(
    http.get("/api/v1/projects/:project", ({ params }) =>
      decodeURIComponent(String(params.project)) === `acme/${slug}`
        ? problemResponse(status, status === 404 ? "not_found" : "forbidden")
        : undefined,
    ),
  );
}

it("opens the last project of the org on its traces", async () => {
  rememberLastProject("acme", { slug: "playground", name: "Playground" });

  const { router } = await renderApp("/acme");

  expect(router.state.location.pathname).toBe("/acme/playground/traces");
});

it("opens the first project when none is remembered", async () => {
  const { router } = await renderApp("/acme");

  expect(router.state.location.pathname).toBe("/acme/support-bot/traces");
});

it("opens the first project when the remembered one is gone", async () => {
  rememberLastProject("acme", { slug: "deleted-bot", name: "Deleted bot" });
  failProject("deleted-bot", 404);

  const { router } = await renderApp("/acme");

  expect(router.state.location.pathname).toBe("/acme/support-bot/traces");
});

it("opens the first project when the remembered one is no longer visible", async () => {
  rememberLastProject("acme", { slug: "deleted-bot", name: "Deleted bot" });
  failProject("deleted-bot", 403);

  const { router } = await renderApp("/acme");

  expect(router.state.location.pathname).toBe("/acme/support-bot/traces");
});

it("keeps the org home when the org has no projects", async () => {
  server.use(
    http.get("/api/v1/orgs/:org/projects", () =>
      HttpResponse.json({ data: [], next_cursor: null }),
    ),
  );

  const { router } = await renderApp("/acme");

  expect(router.state.location.pathname).toBe("/acme");
  expect(await screen.findByText("No projects yet")).toBeInTheDocument();
});

it("lands from / on the last project", async () => {
  rememberLastProject("acme", { slug: "playground", name: "Playground" });

  const { router } = await renderApp("/");

  expect(router.state.location.pathname).toBe("/acme/playground/traces");
});

it("shows the org home when navigating inside the app", async () => {
  rememberLastProject("acme", { slug: "playground", name: "Playground" });
  const { router } = await renderApp("/account");

  await act(() => router.navigate({ to: "/$org", params: { org: "acme" } }));

  expect(router.state.location.pathname).toBe("/acme");
  expect(await screen.findByRole("heading", { name: "Acme" })).toBeInTheDocument();
});

it("keeps deep links", async () => {
  rememberLastProject("acme", { slug: "playground", name: "Playground" });

  const { router } = await renderApp("/acme/support-bot/sessions");

  expect(router.state.location.pathname).toBe("/acme/support-bot/sessions");
});

it("records the project opened from a deep link", async () => {
  const playground = projectsFixture.data.find((project) => project.slug === "playground");
  server.use(
    http.get("/api/v1/projects/:project", ({ params }) =>
      decodeURIComponent(String(params.project)) === "acme/playground"
        ? HttpResponse.json(playground)
        : undefined,
    ),
  );

  await renderApp("/acme/playground/traces");

  await waitFor(() =>
    expect(readLastProject("acme")).toEqual({ slug: "playground", name: "Playground" }),
  );
});
