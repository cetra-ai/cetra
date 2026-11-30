import { act, screen, within } from "@testing-library/react";
import { HttpResponse, http } from "msw";
import { expect, it } from "vitest";
import { server } from "@/mocks/node";
import { renderApp } from "@/test/render";

/**
 * The org home, reached in-app: opening the app on an org lands on a project's traces, so the
 * org home is entered from another page.
 */
async function openOrgHome(org = "acme") {
  const app = await renderApp("/account");
  await act(() => app.router.navigate({ to: "/$org", params: { org } }));
  return app;
}

it("shows initials and the instance admin badge", async () => {
  const { user } = await openOrgHome();

  expect(screen.getByText("AE")).toBeInTheDocument();
  await user.click(screen.getByRole("button", { name: "Ada Example" }));
  expect(screen.getByText("ada@example.com")).toBeInTheDocument();
  expect(screen.getByText("Instance admin")).toBeInTheDocument();
});

it("uses the email initial when the user has no name", async () => {
  server.use(
    http.get("/api/auth/me", () =>
      HttpResponse.json({
        user: {
          id: "01900000-0000-7000-8000-000000000100",
          email: "bob@example.com",
          is_instance_admin: false,
        },
        orgs: [
          {
            id: "01900000-0000-7000-8000-000000000010",
            slug: "acme",
            name: "Acme",
            role: "member",
          },
        ],
      }),
    ),
  );

  await renderApp("/");
  expect(screen.getByText("B")).toBeInTheDocument();
  expect(screen.queryByText("Instance admin")).not.toBeInTheDocument();
});

it("exposes the header, the projects list, and a keyboard-operable org menu", async () => {
  server.use(
    http.get("/api/auth/me", () =>
      HttpResponse.json({
        user: {
          id: "01900000-0000-7000-8000-000000000100",
          email: "ada@example.com",
          name: "Ada Example",
          is_instance_admin: true,
        },
        orgs: [
          {
            id: "01900000-0000-7000-8000-000000000010",
            slug: "acme",
            name: "Acme",
            role: "owner",
          },
          {
            id: "01900000-0000-7000-8000-000000000011",
            slug: "beta",
            name: "Beta",
            role: "member",
          },
        ],
      }),
    ),
    http.get("/api/v1/orgs/:org/projects", () =>
      HttpResponse.json({
        data: [
          {
            id: "01900000-0000-7000-8000-000000000001",
            org_id: "01900000-0000-7000-8000-000000000010",
            slug: "support-bot",
            name: "Support bot",
            role: "owner",
            retention_days: 30,
            created_at: "2026-01-01T09:00:00.000000000Z",
          },
        ],
        next_cursor: null,
      }),
    ),
  );

  const { router, user } = await openOrgHome();
  expect(screen.getByRole("banner")).toBeInTheDocument();
  expect(screen.getByRole("list", { name: "Projects" })).toBeInTheDocument();

  const trigger = screen.getByRole("button", { name: "Acme" });
  trigger.focus();
  await user.keyboard("{Enter}");
  await user.keyboard("{ArrowDown}");
  await user.keyboard("{Enter}");
  expect(router.state.location.pathname).toBe("/beta");
});

it("leaves the theme and account menus to the project sidebar on project pages", async () => {
  await renderApp("/acme/support-bot/traces");

  const header = screen.getByRole("banner");
  expect(within(header).queryByRole("button", { name: "Theme" })).toBeNull();
  expect(within(header).queryByRole("button", { name: "Ada Example" })).toBeNull();
});

it("keeps the theme and account menus in the top bar on project settings and org pages", async () => {
  const { router } = await renderApp("/acme/support-bot/settings/general");
  expect(within(screen.getByRole("banner")).getByRole("button", { name: "Theme" })).toBeVisible();
  expect(
    within(screen.getByRole("banner")).getByRole("button", { name: "Ada Example" }),
  ).toBeVisible();

  await act(() => router.navigate({ to: "/$org", params: { org: "acme" } }));
  expect(within(screen.getByRole("banner")).getByRole("button", { name: "Theme" })).toBeVisible();
});
