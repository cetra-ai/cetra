import { fireEvent, screen, waitFor } from "@testing-library/react";
import { HttpResponse, http } from "msw";
import { expect, it } from "vitest";
import { orgEntitlementsQuery } from "@/api/queries-settings";
import { server } from "@/mocks/node";
import { renderApp } from "@/test/render";
import entitlementsFixture from "../../../../fixtures/api/static/org-entitlements.json";

const ownerMe = {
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
      id: "01900000-0000-7000-8000-000000000020",
      slug: "globex",
      name: "Globex",
      role: "owner",
    },
  ],
};

const DISMISS_KEY = "cetra.usage-banner.acme";

/** Entitlements on top of the fixture, with this plan, usage and limits (no spread of its limits). */
function entitlementsWith({
  plan = { id: "pro", name: "Pro" },
  notice,
  units,
  limits,
  month = "2026-01",
}: {
  plan?: { id?: string; name: string };
  notice: "none" | "warning" | "reached";
  units: number;
  limits: Record<string, number>;
  month?: string;
}) {
  const { id: _fixtureId, ...planRest } = entitlementsFixture.plan;
  return {
    ...entitlementsFixture,
    plan: { ...planRest, name: plan.name, ...(plan.id === undefined ? {} : { id: plan.id }) },
    limits,
    usage: { ...entitlementsFixture.usage, notice, units, month },
  };
}

function serve(body: object) {
  server.use(http.get("/api/v1/orgs/:org/entitlements", () => HttpResponse.json(body)));
}

it("warns on Free at 85% and says new spans are dropped", async () => {
  serve(
    entitlementsWith({
      plan: { id: "free", name: "Free" },
      notice: "warning",
      units: 85000,
      limits: { units_included: 100000, units_cap: 100000 },
    }),
  );

  await renderApp("/acme/support-bot/dashboard");

  expect(await screen.findByRole("status", { name: "Usage" })).toHaveTextContent(
    "You've used 85% of your Free plan's 100,000 units this month. New spans are dropped once you reach them.",
  );
  expect(screen.getByRole("link", { name: "Upgrade" })).toHaveAttribute(
    "href",
    entitlementsFixture.upgrade_url,
  );
  expect(screen.getByRole("button", { name: "Dismiss" })).toBeInTheDocument();
});

it("says Free's included units are used up at 100%, and cannot be dismissed", async () => {
  serve(
    entitlementsWith({
      plan: { id: "free", name: "Free" },
      notice: "reached",
      units: 100000,
      limits: { units_included: 100000, units_cap: 100000 },
    }),
  );

  await renderApp("/acme/support-bot/dashboard");

  expect(await screen.findByRole("status", { name: "Usage" })).toHaveTextContent(
    "You've used all 100,000 units of your Free plan this month. New spans are being dropped until 2026-02-01 (UTC).",
  );
  expect(screen.queryByRole("button", { name: "Dismiss" })).toBeNull();
});

it("says a spend cap stops new spans on a paid plan, with Manage plan", async () => {
  serve(
    entitlementsWith({
      plan: { id: "starter", name: "Starter" },
      notice: "warning",
      units: 170000,
      limits: { units_included: 200000, units_cap: 200000 },
    }),
  );

  await renderApp("/acme/support-bot/dashboard");

  expect(await screen.findByRole("status", { name: "Usage" })).toHaveTextContent(
    "You've used 85% of your Starter plan's 200,000 units this month. Your spend cap stops new spans once you reach them.",
  );
  expect(screen.getByRole("link", { name: "Manage plan" })).toBeInTheDocument();
});

it("says the spend cap is reached on a paid plan at 100%, and cannot be dismissed", async () => {
  serve(
    entitlementsWith({
      plan: { id: "starter", name: "Starter" },
      notice: "reached",
      units: 200000,
      limits: { units_included: 200000, units_cap: 200000 },
    }),
  );

  await renderApp("/acme/support-bot/dashboard");

  expect(await screen.findByRole("status", { name: "Usage" })).toHaveTextContent(
    "You've reached your spend cap on the Starter plan this month. New spans are being dropped until 2026-02-01 (UTC). Raise your spend cap to keep ingesting.",
  );
  expect(screen.getByRole("link", { name: "Manage plan" })).toBeInTheDocument();
  expect(screen.queryByRole("button", { name: "Dismiss" })).toBeNull();
});

it("says extra units are billed as overage on a paid plan at 85%", async () => {
  serve(
    entitlementsWith({
      plan: { id: "starter", name: "Starter" },
      notice: "warning",
      units: 170000,
      limits: { units_included: 200000 },
    }),
  );

  await renderApp("/acme/support-bot/dashboard");

  expect(await screen.findByRole("status", { name: "Usage" })).toHaveTextContent(
    "You've used 85% of your Starter plan's 200,000 units this month. Additional units are billed as overage.",
  );
  expect(screen.getByRole("link", { name: "Manage plan" })).toBeInTheDocument();
});

it("says a Pro plan's included units are used, with overage, and can be dismissed", async () => {
  serve(
    entitlementsWith({
      notice: "reached",
      units: 400000,
      limits: { units_included: 400000, units_cap: 1000000 },
    }),
  );

  await renderApp("/acme/support-bot/dashboard");

  expect(await screen.findByRole("status", { name: "Usage" })).toHaveTextContent(
    "You've used all 400,000 units included in your Pro plan this month. Additional units are billed as overage.",
  );
  expect(screen.getByRole("button", { name: "Dismiss" })).toBeInTheDocument();
});

it("clamps the percentage between 80 and 99", async () => {
  const limits = { units_included: 100000 };
  serve(entitlementsWith({ notice: "warning", units: 79000, limits }));

  const first = await renderApp("/acme/support-bot/dashboard");
  expect(await screen.findByRole("status", { name: "Usage" })).toHaveTextContent(
    "You've used 80% of your Pro plan's 100,000 units",
  );
  first.unmount();

  serve(entitlementsWith({ notice: "warning", units: 99900, limits }));
  await renderApp("/acme/support-bot/dashboard");
  expect(await screen.findByRole("status", { name: "Usage" })).toHaveTextContent(
    "You've used 99% of your Pro plan's 100,000 units",
  );
});

it("stays dismissed after a reload, and stores the month and level", async () => {
  serve(
    entitlementsWith({
      plan: { id: "free", name: "Free" },
      notice: "warning",
      units: 85000,
      limits: { units_included: 100000, units_cap: 100000 },
    }),
  );

  const first = await renderApp("/acme/support-bot/dashboard");
  fireEvent.click(await screen.findByRole("button", { name: "Dismiss" }));

  await waitFor(() => expect(screen.queryByRole("status", { name: "Usage" })).toBeNull());
  expect(localStorage.getItem(DISMISS_KEY)).toBe("2026-01.warning");
  first.unmount();

  const second = await renderApp("/acme/support-bot/dashboard");
  await waitFor(() =>
    expect(second.queryClient.getQueryState(orgEntitlementsQuery("acme").queryKey)?.status).toBe(
      "success",
    ),
  );
  expect(screen.queryByRole("status", { name: "Usage" })).toBeNull();
});

it("shows again when the notice moves to reached on a plan with overage", async () => {
  localStorage.setItem(DISMISS_KEY, "2026-01.warning");
  serve(entitlementsWith({ notice: "reached", units: 400000, limits: { units_included: 400000 } }));

  await renderApp("/acme/support-bot/dashboard");

  expect(await screen.findByRole("status", { name: "Usage" })).toBeInTheDocument();
});

it("shows again in a new month", async () => {
  localStorage.setItem(DISMISS_KEY, "2025-12.warning");
  serve(
    entitlementsWith({
      notice: "warning",
      units: 170000,
      limits: { units_included: 200000 },
      month: "2026-01",
    }),
  );

  await renderApp("/acme/support-bot/dashboard");

  expect(await screen.findByRole("status", { name: "Usage" })).toBeInTheDocument();
});

it("says the org's units without a named plan when no included value is set", async () => {
  serve(entitlementsWith({ notice: "warning", units: 80000, limits: { units_cap: 100000 } }));

  const first = await renderApp("/acme/support-bot/dashboard");
  expect(await screen.findByRole("status", { name: "Usage" })).toHaveTextContent(
    "This organization has used 80% of its monthly units.",
  );
  first.unmount();

  serve(entitlementsWith({ notice: "reached", units: 100000, limits: { units_cap: 100000 } }));
  await renderApp("/acme/support-bot/dashboard");
  expect(await screen.findByRole("status", { name: "Usage" })).toHaveTextContent(
    "This organization used all units included in its plan; additional units are billed as overage.",
  );
});

it("is hidden for members", async () => {
  server.use(
    http.get("/api/auth/me", () =>
      HttpResponse.json({ ...ownerMe, orgs: [{ ...ownerMe.orgs[0], role: "member" }] }),
    ),
    http.get("/api/v1/orgs/:org/entitlements", () =>
      HttpResponse.json(
        entitlementsWith({ notice: "warning", units: 170000, limits: { units_included: 200000 } }),
      ),
    ),
  );

  await renderApp("/acme/support-bot/dashboard");

  expect(await screen.findByRole("heading", { name: "Dashboard" })).toBeInTheDocument();
  expect(screen.queryByRole("status", { name: "Usage" })).toBeNull();
});

it("another org does not inherit the dismissal", async () => {
  localStorage.setItem(DISMISS_KEY, "2026-01.warning");
  server.use(http.get("/api/auth/me", () => HttpResponse.json(ownerMe)));
  serve(
    entitlementsWith({
      plan: { id: "free", name: "Free" },
      notice: "warning",
      units: 85000,
      limits: { units_included: 100000, units_cap: 100000 },
    }),
  );

  await renderApp("/globex/support-bot/dashboard");

  expect(await screen.findByRole("status", { name: "Usage" })).toHaveTextContent(
    "You've used 85% of your Free plan's 100,000 units this month.",
  );
});

it("is hidden when no notice applies", async () => {
  const { queryClient } = await renderApp("/acme/support-bot/dashboard");

  expect(await screen.findByRole("heading", { name: "Dashboard" })).toBeInTheDocument();
  await waitFor(() =>
    expect(queryClient.getQueryState(orgEntitlementsQuery("acme").queryKey)?.status).toBe(
      "success",
    ),
  );
  expect(screen.queryByRole("status", { name: "Usage" })).toBeNull();
});

it("shows the text without a link on a self-hosted instance", async () => {
  const { upgrade_url: _omitted, ...rest } = entitlementsWith({
    plan: { id: "free", name: "Free" },
    notice: "warning",
    units: 85000,
    limits: { units_included: 100000, units_cap: 100000 },
  });
  serve(rest);

  await renderApp("/acme/support-bot/dashboard");

  expect(await screen.findByRole("status", { name: "Usage" })).toHaveTextContent(
    "You've used 85% of your Free plan's 100,000 units this month.",
  );
  expect(screen.queryByRole("link", { name: "Upgrade" })).toBeNull();
});
