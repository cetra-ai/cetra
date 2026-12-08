import { screen, within } from "@testing-library/react";
import { HttpResponse, http } from "msw";
import { describe, expect, it, vi } from "vitest";
import { server } from "@/mocks/node";
import { problemResponse } from "@/test/problem";
import { renderApp } from "@/test/render";
import entitlementsFixture from "../../../../../fixtures/api/static/org-entitlements.json";
import offersFixture from "../../../../../fixtures/api/static/org-offers.json";
import usageFixture from "../../../../../fixtures/api/static/org-usage.json";

const PRO_CHECKOUT =
  "https://app.example.com/orgs/01900000-0000-7000-8000-000000000010/checkout?plan=pro&return=https%3A%2F%2Fapp.example.com%2Facme%2Fsettings%2Fplan";
const TEAMS_CHECKOUT =
  "https://app.example.com/orgs/01900000-0000-7000-8000-000000000010/checkout?add_on=teams&return=https%3A%2F%2Fapp.example.com%2Facme%2Fsettings%2Fplan";
const CREDITS_BUY =
  "https://app.example.com/orgs/01900000-0000-7000-8000-000000000010/checkout?credits=&return=https%3A%2F%2Fapp.example.com%2Facme%2Fsettings%2Fplan";
const BILLING = "https://app.example.com/orgs/01900000-0000-7000-8000-000000000010/billing";

/** An org on Free, with Free's limits in cetra-control's catalog. */
const FREE_ENTITLEMENTS = {
  features: [],
  plan: { id: "free", name: "Free", add_ons: [], source: "token" },
  limits: {
    units_included: 100000,
    units_cap: 100000,
    data_access_days: 30,
    max_seats: 1,
    max_projects: 1,
    max_alert_rules: 1,
    max_active_online_rules: 1,
    max_active_issue_sources: 1,
    max_annotation_queues: 1,
  },
  usage: { ...entitlementsFixture.usage, units: 50000, notice: "none" },
  upgrade_url: entitlementsFixture.upgrade_url,
};

function asFree() {
  server.use(
    http.get("/api/v1/orgs/:org/entitlements", () => HttpResponse.json(FREE_ENTITLEMENTS)),
  );
}

/** The offers answer with `body`. */
function answerOffers(body: Record<string, unknown>) {
  server.use(http.get("/api/v1/orgs/:org/offers", () => HttpResponse.json(body)));
}

/** Today's page: the offers answer 404 (self-hosted) or 503 (cetra-control unreachable). */
function withoutOffers(status: 404 | 503 = 404) {
  server.use(
    http.get("/api/v1/orgs/:org/offers", () =>
      problemResponse(status, status === 404 ? "not_found" : "busy"),
    ),
  );
}

/** The offers as the owner sees them, minus every checkout link (a member's view). */
const MEMBER_OFFERS = {
  ...offersFixture,
  can_buy: false,
  plans: offersFixture.plans.map((plan) => ({ ...plan, checkout_url: undefined })),
  add_ons: offersFixture.add_ons.map((addOn) => ({ ...addOn, checkout_url: undefined })),
  credits: { ...offersFixture.credits, buy_url: undefined },
};

async function limitsRow(label: RegExp) {
  const limits = await screen.findByRole("region", { name: "Limits" });
  return within(limits).getByRole("row", { name: label });
}

it("shows the month's units against the included units and the reset date", async () => {
  await renderApp("/acme/settings/plan");

  const page = within(await screen.findByRole("region", { name: "Usage this month" }));
  const meter = page.getByRole("meter", { name: "Units this month" });
  expect(meter).toHaveAttribute("aria-valuenow", "1240");
  expect(meter).toHaveAttribute("aria-valuemax", "200000");
  expect(page.getByText("1,240 of 200,000 units")).toBeInTheDocument();
  expect(page.getByText("Resets on 2026-02-01 (UTC).")).toBeInTheDocument();
  expect(page.queryByText(/Ingest pauses at/)).toBeNull();
  expect(await screen.findByRole("img", { name: "Daily units" })).toBeInTheDocument();
});

it("measures against the cap and says when ingest pauses without an included value", async () => {
  server.use(
    http.get("/api/v1/orgs/:org/entitlements", () => {
      const { units_included: _omitted, ...limits } = entitlementsFixture.limits;
      return HttpResponse.json({
        ...entitlementsFixture,
        limits: { ...limits, units_cap: 250_000 },
      });
    }),
  );

  await renderApp("/acme/settings/plan");

  const page = within(await screen.findByRole("region", { name: "Usage this month" }));
  const meter = page.getByRole("meter", { name: "Units this month" });
  expect(meter).toHaveAttribute("aria-valuemax", "250000");
  expect(page.getByText("1,240 of 250,000 units")).toBeInTheDocument();
  expect(page.getByText("Ingest pauses at 250,000 units.")).toBeInTheDocument();
});

it("shows only the usage text when neither an included value nor a cap is set", async () => {
  server.use(
    http.get("/api/v1/orgs/:org/entitlements", () => {
      const { units_included: _omitted, ...limits } = entitlementsFixture.limits;
      return HttpResponse.json({ ...entitlementsFixture, limits });
    }),
  );

  await renderApp("/acme/settings/plan");

  const page = within(await screen.findByRole("region", { name: "Usage this month" }));
  expect(page.getByText("1,240 units")).toBeInTheDocument();
  expect(page.queryByRole("meter")).toBeNull();
});

it("shows the plan's main limits under its usage", async () => {
  asFree();
  await renderApp("/acme/settings/plan");

  const limits = within(await screen.findByLabelText("Plan limits"));
  expect(limits.getByText("30 days")).toBeInTheDocument();
  expect(limits.getAllByText("1")).toHaveLength(2);
});

it("writes whole years of data access as years", async () => {
  await renderApp("/acme/settings/plan");

  const limits = within(await screen.findByLabelText("Plan limits"));
  expect(limits.getByText("5 years")).toBeInTheDocument();
  expect(limits.getAllByText("Unlimited")).toHaveLength(2);
});

it("totals the daily usage", async () => {
  await renderApp("/acme/settings/plan");

  const totals = within(await screen.findByLabelText("Usage totals"));
  expect(totals.getByText("2,000")).toBeInTheDocument();
  expect(totals.getByText("50")).toBeInTheDocument();
  expect(totals.getByText("2,050")).toBeInTheDocument();
  expect(totals.getByText("5.6 MB")).toBeInTheDocument();
  expect(totals.getByText("$0.42")).toBeInTheDocument();
});

it("says when there is no usage this month", async () => {
  server.use(
    http.get("/api/v1/orgs/:org/usage", () => HttpResponse.json({ ...usageFixture, days: [] })),
  );

  await renderApp("/acme/settings/plan");

  expect(await screen.findByText("No usage this month.")).toBeInTheDocument();
  expect(screen.queryByLabelText("Usage totals")).toBeNull();
  expect(screen.queryByRole("img", { name: "Daily units" })).toBeNull();
});

it("shows the plan, features, limits and upgrade link", async () => {
  withoutOffers();
  await renderApp("/acme/settings/plan");

  expect(await screen.findByRole("heading", { name: "Plan", level: 1 })).toBeInTheDocument();
  const nav = within(screen.getByRole("list", { name: "Organization settings" }));
  expect(nav.getByRole("link", { name: "Plan" })).toHaveAttribute("aria-current", "page");

  expect(await screen.findByRole("heading", { name: "Pro + Teams" })).toBeInTheDocument();
  expect(screen.queryByText("Instance defaults apply.")).toBeNull();

  const limits = await screen.findByRole("region", { name: "Limits" });
  expect(screen.getByText("Project roles").closest("li")).toHaveTextContent("Included");
  expect(screen.getByText("Retention management").closest("li")).toHaveTextContent("Included");
  const sso = screen.getByText("SSO enforcement").closest("li");
  expect(sso).toHaveTextContent("Available with an enterprise licence");
  expect(sso).not.toHaveTextContent("Included");

  expect(
    within(limits).getByRole("row", { name: /Units per month \(included\)/ }),
  ).toHaveTextContent("200,000");
  expect(within(limits).getByRole("row", { name: /Monthly cap/ })).toHaveTextContent("unlimited");
  expect(within(limits).getByRole("row", { name: /Data access/ })).toHaveTextContent("1,825 days");
  expect(within(limits).getByRole("row", { name: /Seats/ })).toHaveTextContent("unlimited");
  expect(within(limits).getByRole("row", { name: /Annotation queues/ })).toHaveTextContent(
    "unlimited",
  );

  expect(await screen.findByRole("link", { name: "Manage plan" })).toHaveAttribute(
    "href",
    entitlementsFixture.upgrade_url,
  );
});

it("says instance defaults apply and lists unlimited limits", async () => {
  withoutOffers();
  server.use(
    http.get("/api/v1/orgs/:org/entitlements", () =>
      HttpResponse.json({
        features: [],
        plan: { name: "Self-hosted", add_ons: [], source: "defaults" },
        limits: {},
        usage: { ...entitlementsFixture.usage, units: 0, notice: "none" },
      }),
    ),
  );

  await renderApp("/acme/settings/plan");

  expect(await screen.findByRole("heading", { name: "Self-hosted" })).toBeInTheDocument();
  expect(screen.getByText("Instance defaults apply.")).toBeInTheDocument();
  await screen.findByRole("region", { name: "Limits" });
  expect(screen.getAllByText("unlimited")).toHaveLength(9);
});

it("warns about the grace period", async () => {
  server.use(
    http.get("/api/v1/orgs/:org/entitlements", () =>
      HttpResponse.json({
        ...entitlementsFixture,
        plan: {
          ...entitlementsFixture.plan,
          status: "grace",
          expires_at: "2026-02-05T00:00:00.000000000Z",
          grace_ends_at: "2026-02-12T00:00:00.000000000Z",
        },
      }),
    ),
  );

  await renderApp("/acme/settings/plan");

  expect(
    await screen.findByText(
      "This plan expired on 2026-02-05. It stays in effect until 2026-02-12.",
    ),
  ).toBeInTheDocument();
});

it("labels the upgrade button Upgrade on Free", async () => {
  withoutOffers();
  server.use(
    http.get("/api/v1/orgs/:org/entitlements", () =>
      HttpResponse.json({
        ...entitlementsFixture,
        plan: { id: "free", name: "Free", add_ons: [], source: "token" },
        limits: { units_included: 100000, units_cap: 100000 },
        usage: { ...entitlementsFixture.usage, units: 50000, notice: "none" },
      }),
    ),
  );

  await renderApp("/acme/settings/plan");

  expect(await screen.findByRole("heading", { name: "Free" })).toBeInTheDocument();
  expect(await screen.findByRole("link", { name: "Upgrade" })).toHaveAttribute(
    "href",
    entitlementsFixture.upgrade_url,
  );
  expect(screen.getByText("50,000 of 100,000 units")).toBeInTheDocument();
});

it("has no upgrade link without an upgrade URL", async () => {
  withoutOffers();
  server.use(
    http.get("/api/v1/orgs/:org/entitlements", () => {
      const { upgrade_url: _omitted, ...rest } = entitlementsFixture;
      return HttpResponse.json(rest);
    }),
  );

  await renderApp("/acme/settings/plan");

  expect(await screen.findByRole("heading", { name: "Pro + Teams" })).toBeInTheDocument();
  await screen.findByRole("region", { name: "Limits" });
  expect(screen.queryByRole("link", { name: "Upgrade" })).toBeNull();
  expect(screen.queryByRole("link", { name: "Manage plan" })).toBeNull();
});

it("shows the audit retention: the instance default, kept forever, or the days", async () => {
  const retention = (limits: object) =>
    server.use(
      http.get("/api/v1/orgs/:org/entitlements", () =>
        HttpResponse.json({ ...entitlementsFixture, limits }),
      ),
    );

  withoutOffers();
  retention({ ...entitlementsFixture.limits });
  const first = await renderApp("/acme/settings/plan");
  expect(await screen.findByRole("heading", { name: "Pro + Teams" })).toBeInTheDocument();
  expect(await limitsRow(/Audit retention/)).toHaveTextContent("Instance default");
  first.unmount();

  withoutOffers();
  retention({ ...entitlementsFixture.limits, audit_retention_days: 0 });
  const forever = await renderApp("/acme/settings/plan");
  expect(await screen.findByRole("heading", { name: "Pro + Teams" })).toBeInTheDocument();
  expect(await limitsRow(/Audit retention/)).toHaveTextContent("Kept forever");
  forever.unmount();

  withoutOffers();
  retention({ ...entitlementsFixture.limits, audit_retention_days: 400 });
  await renderApp("/acme/settings/plan");
  expect(await screen.findByRole("heading", { name: "Pro + Teams" })).toBeInTheDocument();
  expect(await limitsRow(/Audit retention/)).toHaveTextContent("400 days");
});

it("lists the audit log as a feature the plan does not include", async () => {
  withoutOffers();
  await renderApp("/acme/settings/plan");

  expect(await screen.findByRole("heading", { name: "Pro + Teams" })).toBeInTheDocument();
  await screen.findByRole("region", { name: "Features" });
  const audit = screen.getByText("Audit log", { selector: "li > span" }).closest("li");
  expect(audit).toHaveTextContent("Available with Enterprise or an enterprise licence");
  expect(audit).not.toHaveTextContent("Included");
});

it("shows the cards with prices, points and the recommended badge", async () => {
  asFree();
  await renderApp("/acme/settings/plan");

  const pro = await screen.findByRole("article", { name: "Pro" });
  expect(within(pro).getByText("$150")).toBeInTheDocument();
  expect(within(pro).getByText("Priority support")).toBeInTheDocument();
  expect(within(pro).getByText("Eligible for Teams add-on")).toBeInTheDocument();
  expect(within(pro).getByText("Recommended")).toBeInTheDocument();

  const starter = screen.getByRole("article", { name: "Starter" });
  expect(within(starter).getByText("$30")).toBeInTheDocument();
  expect(
    within(starter).getByText("200,000 units included, then pay as you go"),
  ).toBeInTheDocument();
  expect(within(starter).queryByText("Recommended")).toBeNull();

  const free = screen.getByRole("article", { name: "Free" });
  expect(within(free).getByText("Current plan")).toBeInTheDocument();
});

it("the cards list cetra-control's points and no You gain line", async () => {
  asFree();
  await renderApp("/acme/settings/plan");

  const pro = await screen.findByRole("article", { name: "Pro" });
  expect(within(pro).getByText("5 years of data")).toBeInTheDocument();
  expect(pro).not.toHaveTextContent("You gain");
});

it("upgrade buttons go to the checkout link in the same tab", async () => {
  asFree();
  await renderApp("/acme/settings/plan");

  const upgrade = await screen.findByRole("link", { name: "Upgrade to Pro" });
  expect(upgrade).toHaveAttribute("href", PRO_CHECKOUT);
  expect(upgrade).not.toHaveAttribute("target");
});

it("a member who is not an owner reads Ask an owner to upgrade", async () => {
  asFree();
  answerOffers(MEMBER_OFFERS);
  await renderApp("/acme/settings/plan");

  expect(await screen.findAllByText("Ask an owner to upgrade.")).toHaveLength(2);
  expect(screen.queryByRole("link", { name: /Upgrade to/ })).toBeNull();
});

it("the current plan's card says so and has no button", async () => {
  asFree();
  await renderApp("/acme/settings/plan");

  const free = await screen.findByRole("article", { name: "Free" });
  expect(within(free).getByText("Current plan")).toBeInTheDocument();
  expect(within(free).queryByRole("link")).toBeNull();
  expect(within(free).queryByRole("button")).toBeNull();
});

it("the comparison adds the features cetra-control has no row for", async () => {
  asFree();
  await renderApp("/acme/settings/plan");

  const table = within(await screen.findByRole("table", { name: "Compare plans" }));
  const roles = table.getByRole("row", { name: /Project roles/ });
  expect(
    within(roles)
      .getAllByRole("cell")
      .map((cell) => cell.textContent),
  ).toEqual(["No", "No", "Teams add-on"]);
  expect(table.getAllByRole("row", { name: /Retention management/ })).toHaveLength(1);
  expect(table.getByRole("row", { name: /Audit log/ })).toHaveTextContent("NoNoNo");
  expect(table.queryByRole("row", { name: /Single sign-on/ })).toBeNull();
  expect(
    screen.getByText(/SCIM provisioning and Audit log come with the Enterprise plan/),
  ).toBeInTheDocument();
  expect(screen.getByRole("link", { name: "Talk to us" })).toHaveAttribute(
    "href",
    "mailto:hello@cetra.sh",
  );
});

it("the comparison marks the org's plan and what it already has", async () => {
  await renderApp("/acme/settings/plan");

  const table = within(await screen.findByRole("table", { name: "Compare plans" }));
  expect(table.getByRole("columnheader", { name: /^Pro\s*Your plan$/ })).toBeInTheDocument();
  const roles = table.getByRole("row", { name: /Project roles/ });
  expect(within(roles).getAllByRole("cell").at(-1)).toHaveTextContent("Yes");
});

it("the comparison starts collapsed", async () => {
  await renderApp("/acme/settings/plan");

  const title = await screen.findByRole("heading", { name: "Compare all features" });
  expect(title.closest("details")).not.toHaveAttribute("open");
});

it("the Teams card offers the add-on on Pro", async () => {
  server.use(
    http.get("/api/v1/orgs/:org/entitlements", () =>
      HttpResponse.json({
        ...entitlementsFixture,
        plan: { id: "pro", name: "Pro", add_ons: [], source: "token" },
      }),
    ),
  );
  await renderApp("/acme/settings/plan");

  expect(await screen.findByRole("link", { name: "Add Teams" })).toHaveAttribute(
    "href",
    TEAMS_CHECKOUT,
  );
});

it("a paid card below the current plan reads Switch to", async () => {
  server.use(
    http.get("/api/v1/orgs/:org/entitlements", () =>
      HttpResponse.json({
        ...entitlementsFixture,
        plan: { id: "pro", name: "Pro", add_ons: [], source: "token" },
      }),
    ),
  );
  await renderApp("/acme/settings/plan");

  const starter = await screen.findByRole("article", { name: "Starter" });
  const starterCheckout = offersFixture.plans.find((plan) => plan.id === "starter")?.checkout_url;
  expect(within(starter).getByRole("link", { name: "Switch to Starter" })).toHaveAttribute(
    "href",
    starterCheckout,
  );
});

it("the Teams card says Included and links to billing when the plan has it", async () => {
  server.use(
    http.get("/api/v1/orgs/:org/entitlements", () =>
      HttpResponse.json({
        ...entitlementsFixture,
        plan: { id: "pro", name: "Pro", add_ons: ["teams"], source: "token" },
      }),
    ),
  );
  await renderApp("/acme/settings/plan");

  const teams = await screen.findByRole("article", { name: "Teams" });
  expect(within(teams).getByText("Included")).toBeInTheDocument();
  expect(within(teams).getByText("Active on your Pro plan.")).toBeInTheDocument();
  expect(within(teams).getByRole("link", { name: "Manage in billing" })).toHaveAttribute(
    "href",
    BILLING,
  );
  expect(within(teams).queryByRole("link", { name: /Add Teams/ })).toBeNull();
});

it("the Teams card offers Get Pro + Teams directly on Free", async () => {
  asFree();
  await renderApp("/acme/settings/plan");

  const teams = await screen.findByRole("article", { name: "Teams" });
  expect(within(teams).getByText("Requires Pro.")).toBeInTheDocument();
  expect(within(teams).getByRole("link", { name: "Get Pro + Teams" })).toHaveAttribute(
    "href",
    TEAMS_CHECKOUT,
  );
});

it("a non-owner on Pro without Teams reads Ask an owner to add Teams", async () => {
  server.use(
    http.get("/api/v1/orgs/:org/entitlements", () =>
      HttpResponse.json({
        ...entitlementsFixture,
        plan: { id: "pro", name: "Pro", add_ons: [], source: "token" },
      }),
    ),
  );
  answerOffers(MEMBER_OFFERS);
  await renderApp("/acme/settings/plan");

  const teams = await screen.findByRole("article", { name: "Teams" });
  expect(within(teams).getByText("Ask an owner to add Teams.")).toBeInTheDocument();
  expect(within(teams).queryByRole("link", { name: /Add Teams/ })).toBeNull();
});

it("Free has no Buy credits", async () => {
  asFree();
  await renderApp("/acme/settings/plan");

  const credits = await screen.findByRole("region", { name: "Usage credits" });
  expect(within(credits).queryByRole("link", { name: "Buy credits" })).toBeNull();
  expect(within(credits).getByRole("link", { name: "See your balance" })).toBeInTheDocument();
});

it("shows Features and Limits only without offers", async () => {
  let release: () => void = () => undefined;
  const gate = new Promise<void>((resolve) => {
    release = resolve;
  });
  server.use(
    http.get("/api/v1/orgs/:org/offers", async () => {
      await gate;
      return HttpResponse.json(offersFixture);
    }),
  );
  await renderApp("/acme/settings/plan");

  expect(await screen.findByRole("heading", { name: "Pro + Teams" })).toBeInTheDocument();
  expect(screen.queryByRole("region", { name: "Features" })).toBeNull();
  expect(screen.queryByRole("region", { name: "Limits" })).toBeNull();
  expect(screen.queryByRole("link", { name: /Manage plan|Upgrade/ })).toBeNull();

  release();
  expect(await screen.findByRole("table", { name: "Compare plans" })).toBeInTheDocument();
  expect(screen.queryByRole("region", { name: "Features" })).toBeNull();
  expect(screen.queryByRole("region", { name: "Limits" })).toBeNull();
});

it("the Teams card offers upgrading to Pro on Starter", async () => {
  server.use(
    http.get("/api/v1/orgs/:org/entitlements", () =>
      HttpResponse.json({
        ...entitlementsFixture,
        plan: { id: "starter", name: "Starter", add_ons: [], source: "token" },
      }),
    ),
  );
  await renderApp("/acme/settings/plan");

  const teams = await screen.findByRole("article", { name: "Teams" });
  expect(within(teams).getByText("Requires Pro.")).toBeInTheDocument();
  expect(within(teams).getByRole("link", { name: "Upgrade to Pro to add Teams" })).toHaveAttribute(
    "href",
    PRO_CHECKOUT,
  );
  expect(within(teams).queryByRole("link", { name: /^Add Teams$/ })).toBeNull();
});

it("credits show Q's tier rows, Buy credits and See your balance", async () => {
  await renderApp("/acme/settings/plan");

  const credits = await screen.findByRole("region", { name: "Usage credits" });
  expect(within(credits).getByRole("cell", { name: "Up to 10M" })).toBeInTheDocument();
  expect(within(credits).getByRole("cell", { name: "$4 per 100k" })).toBeInTheDocument();
  expect(within(credits).getByRole("link", { name: "Buy credits" })).toHaveAttribute(
    "href",
    CREDITS_BUY,
  );
  expect(within(credits).getByRole("link", { name: "See your balance" })).toHaveAttribute(
    "href",
    BILLING,
  );
  const enterprise = screen.getByRole("region", { name: "Enterprise" });
  expect(within(enterprise).getByRole("link", { name: "Contact sales" })).toHaveAttribute(
    "href",
    "https://cetra.sh/contact/?topic=cloud-enterprise",
  );
});

it("the comparison table lists cetra-control's rows", async () => {
  await renderApp("/acme/settings/plan");

  const table = await screen.findByRole("table", { name: "Compare plans" });
  expect(within(table).getByRole("row", { name: /Units included/ })).toHaveTextContent("400,000");
  expect(within(table).getByRole("row", { name: /Teams add-on/ })).toHaveTextContent("Add-on");
});

it("Manage card and invoices goes to the billing page", async () => {
  await renderApp("/acme/settings/plan");

  expect(await screen.findByRole("link", { name: "Manage card and invoices" })).toHaveAttribute(
    "href",
    BILLING,
  );
});

it("usage says it is counted live, and warns with a link to the plans", async () => {
  server.use(
    http.get("/api/v1/orgs/:org/entitlements", () =>
      HttpResponse.json({
        ...entitlementsFixture,
        usage: { ...entitlementsFixture.usage, units: 170000, notice: "warning" },
      }),
    ),
  );
  await renderApp("/acme/settings/plan");

  const usage = within(await screen.findByRole("region", { name: "Usage this month" }));
  expect(usage.getByText("Counted live on this server.")).toBeInTheDocument();
  const alert = usage.getByRole("alert");
  expect(alert).toHaveTextContent(
    "You've used 85% of your Pro plan's 200,000 units this month. Additional units are billed as overage.",
  );
  expect(within(alert).getByRole("link", { name: "Manage plan" })).toHaveAttribute(
    "href",
    "#plans",
  );
});

it("does not show the org banner on the Plan page", async () => {
  server.use(
    http.get("/api/v1/orgs/:org/entitlements", () =>
      HttpResponse.json({
        ...entitlementsFixture,
        usage: { ...entitlementsFixture.usage, units: 170000, notice: "warning" },
      }),
    ),
  );
  await renderApp("/acme/settings/plan");

  await screen.findByRole("region", { name: "Usage this month" });
  expect(screen.queryByRole("status", { name: "Usage" })).toBeNull();
  expect(screen.getAllByText(/You've used 85%/)).toHaveLength(1);
});

it("shows no outbound Upgrade button while the offers load", async () => {
  let release: () => void = () => undefined;
  const gate = new Promise<void>((resolve) => {
    release = resolve;
  });
  server.use(
    http.get("/api/v1/orgs/:org/offers", async () => {
      await gate;
      return HttpResponse.json(offersFixture);
    }),
  );
  await renderApp("/acme/settings/plan");

  expect(await screen.findByRole("heading", { name: "Pro + Teams" })).toBeInTheDocument();
  expect(screen.queryByRole("link", { name: /Manage plan|Upgrade/ })).toBeNull();

  release();
  expect(await screen.findByRole("heading", { name: "Change plan" })).toBeInTheDocument();
});

describe("without offers", () => {
  it.each([404, 503] as const)(
    "falls back to today's page when the offers answer %i",
    async (status) => {
      withoutOffers(status);
      await renderApp("/acme/settings/plan");

      expect(await screen.findByRole("region", { name: "Limits" })).toBeInTheDocument();
      expect(screen.queryByRole("heading", { name: "Change plan" })).toBeNull();
      expect(screen.queryByRole("table", { name: "Compare plans" })).toBeNull();
      const manage = screen.getByRole("link", { name: "Manage plan" });
      expect(manage).toHaveAttribute("href", entitlementsFixture.upgrade_url);
      expect(manage).toHaveAttribute("target", "_blank");
    },
  );
});

describe("after Stripe Checkout", () => {
  it("says the plan updates and shows the new plan", async () => {
    let calls = 0;
    server.use(
      http.get("/api/v1/orgs/:org/entitlements", () => {
        calls += 1;
        return HttpResponse.json(
          calls === 1
            ? FREE_ENTITLEMENTS
            : {
                ...FREE_ENTITLEMENTS,
                plan: {
                  id: "starter",
                  name: "Starter",
                  add_ons: [],
                  source: "token",
                  status: "active",
                },
              },
        );
      }),
    );
    await renderApp("/acme/settings/plan?checkout=done");

    expect(
      await screen.findByText("Thanks. Your new plan applies as soon as the payment is confirmed."),
    ).toBeInTheDocument();
    expect(
      await screen.findByText("Your plan is now Starter.", {}, { timeout: 5000 }),
    ).toBeInTheDocument();
  }, 15_000);

  it("says nothing changed after a cancelled checkout", async () => {
    await renderApp("/acme/settings/plan?checkout=cancelled");

    expect(await screen.findByText("Checkout was cancelled. Nothing changed.")).toBeInTheDocument();
  });

  it("a failed poll after checkout keeps the page", async () => {
    let calls = 0;
    server.use(
      http.get("/api/v1/orgs/:org/entitlements", () => {
        calls += 1;
        return calls === 1
          ? HttpResponse.json(FREE_ENTITLEMENTS)
          : HttpResponse.json({ title: "Server error", status: 500 }, { status: 500 });
      }),
    );
    await renderApp("/acme/settings/plan?checkout=done");

    expect(await screen.findByRole("heading", { name: "Change plan" })).toBeInTheDocument();
    // The poll runs every 2 s: wait for a few failed polls.
    await new Promise((resolve) => setTimeout(resolve, 2500));
    expect(calls).toBeGreaterThan(1);
    expect(screen.getByRole("heading", { name: "Change plan" })).toBeInTheDocument();
    expect(
      screen.getByText("Thanks. Your new plan applies as soon as the payment is confirmed."),
    ).toBeInTheDocument();
  }, 15_000);

  it("after 60 s unchanged, says payment received", async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true });
    try {
      asFree();
      await renderApp("/acme/settings/plan?checkout=done");

      expect(
        await screen.findByText(
          "Thanks. Your new plan applies as soon as the payment is confirmed.",
        ),
      ).toBeInTheDocument();
      await vi.advanceTimersByTimeAsync(61_000);
      expect(await screen.findByText(/^Payment received\./)).toBeInTheDocument();
    } finally {
      vi.useRealTimers();
    }
  });
});
