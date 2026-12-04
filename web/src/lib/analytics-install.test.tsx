import { HttpResponse, http } from "msw";
import { afterEach, expect, it, vi } from "vitest";
import { startAnalytics, track, type WireEvent } from "@/lib/analytics";
import { installAnalytics } from "@/lib/analytics-install";
import { server } from "@/mocks/node";
import { problemResponse } from "@/test/problem";
import { renderApp } from "@/test/render";
import authConfig from "../../../fixtures/api/static/auth-config.json";

const uninstalls: Array<() => void> = [];

afterEach(() => {
  for (const uninstall of uninstalls.splice(0)) {
    uninstall();
  }
});

function analyticsOn(): void {
  server.use(
    http.get("/api/auth/config", () => HttpResponse.json({ ...authConfig, analytics: true })),
  );
}

/** The shared mocks are signed in: `/login` would redirect to `/` before it renders. */
function signedOut(): void {
  server.use(http.get("/api/auth/me", () => problemResponse(401, "unauthorized")));
}

it("installs nothing when analytics is off", async () => {
  const { router, queryClient } = await renderApp("/acme/support-bot/traces");
  const send = vi.fn(async (_events: WireEvent[]) => {});
  uninstalls.push(await installAnalytics(router, queryClient, { send, flushMs: 10 }));
  await router.navigate({
    to: "/$org/$project/sessions",
    params: { org: "acme", project: "support-bot" },
  });
  await new Promise((resolve) => setTimeout(resolve, 100));
  expect(send).not.toHaveBeenCalled();
});

it("turns analytics off when the server says so: a project event is dropped", async () => {
  const { router, queryClient } = await renderApp("/acme/support-bot/traces");
  const send = vi.fn(async (_events: WireEvent[]) => {});
  uninstalls.push(await installAnalytics(router, queryClient, { send, flushMs: 10 }));
  track({ name: "first_run.first_trace_seen" }, { projectId: "p1" });
  const stop = startAnalytics({ send, flushMs: 10 });
  stop();
  expect(send).not.toHaveBeenCalled();
});

it("sends page views by route template", async () => {
  analyticsOn();
  const { router, queryClient } = await renderApp("/acme/support-bot/traces");
  const sent: WireEvent[] = [];
  const send = vi.fn(async (events: WireEvent[]) => {
    sent.push(...events);
  });
  uninstalls.push(await installAnalytics(router, queryClient, { send, flushMs: 10 }));

  await vi.waitFor(() =>
    expect(sent).toContainEqual({
      name: "page.viewed",
      org: "acme",
      project: "support-bot",
      properties: { route: "/$org/$project/traces/" },
    }),
  );

  await router.navigate({
    to: "/$org/$project/sessions",
    params: { org: "acme", project: "support-bot" },
  });
  await vi.waitFor(() =>
    expect(sent).toContainEqual({
      name: "page.viewed",
      org: "acme",
      project: "support-bot",
      properties: { route: "/$org/$project/sessions/" },
    }),
  );

  for (const event of sent) {
    expect(JSON.stringify(event.properties ?? {})).not.toContain("acme");
    expect(JSON.stringify(event.properties ?? {})).not.toContain("support-bot");
  }
});

it("a search change is not a page view", async () => {
  analyticsOn();
  const { router, queryClient } = await renderApp("/acme/support-bot/traces");
  const sent: WireEvent[] = [];
  const send = vi.fn(async (events: WireEvent[]) => {
    sent.push(...events);
  });
  uninstalls.push(await installAnalytics(router, queryClient, { send, flushMs: 10 }));
  await vi.waitFor(() => expect(sent.filter((e) => e.name === "page.viewed")).toHaveLength(1));

  await router.navigate({
    to: "/$org/$project/traces",
    params: { org: "acme", project: "support-bot" },
    search: { search: "error" },
  });
  await new Promise((resolve) => setTimeout(resolve, 100));
  expect(sent.filter((e) => e.name === "page.viewed")).toHaveLength(1);
});

it("public pages send no page view", async () => {
  analyticsOn();
  signedOut();
  const { router, queryClient } = await renderApp("/login");
  const sent: WireEvent[] = [];
  const send = vi.fn(async (events: WireEvent[]) => {
    sent.push(...events);
  });
  uninstalls.push(await installAnalytics(router, queryClient, { send, flushMs: 10 }));
  await new Promise((resolve) => setTimeout(resolve, 100));
  expect(sent.filter((e) => e.name === "page.viewed")).toHaveLength(0);
});

it("the config failing leaves analytics off", async () => {
  server.use(http.get("/api/auth/config", () => HttpResponse.json({}, { status: 500 })));
  const { router, queryClient } = await renderApp("/acme/support-bot/traces");
  const send = vi.fn(async (_events: WireEvent[]) => {});
  uninstalls.push(await installAnalytics(router, queryClient, { send, flushMs: 10 }));
  await new Promise((resolve) => setTimeout(resolve, 100));
  expect(send).not.toHaveBeenCalled();
});
