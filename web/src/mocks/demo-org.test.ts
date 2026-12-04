import { describe, expect, it } from "vitest";
import dashboard from "../../../fixtures/api/static/dashboard.json";
import { demoFetch, mockPathOf } from "./demo-org";

const ORIGIN = location.origin;

describe("mockPathOf", () => {
  it("maps the Demo org path and its sub-paths to the mocks' org", () => {
    expect(mockPathOf("/api/v1/orgs/demo")).toBe("/api/v1/orgs/acme");
    expect(mockPathOf("/api/v1/orgs/demo/projects")).toBe("/api/v1/orgs/acme/projects");
  });

  it("maps a Demo project path and keeps the rest of the path", () => {
    expect(mockPathOf("/api/v1/projects/demo%2Fcode-agent/traces/abc")).toBe(
      "/api/v1/projects/acme%2Fcode-agent/traces/abc",
    );
  });

  it("returns other paths unchanged", () => {
    expect(mockPathOf("/api/v1/orgs/acme")).toBe("/api/v1/orgs/acme");
    expect(mockPathOf("/api/auth/me")).toBe("/api/auth/me");
    expect(mockPathOf("/api/v1/projects/%E0%A4%A/traces")).toBe("/api/v1/projects/%E0%A4%A/traces");
  });
});

describe("demoFetch", () => {
  it("names the Demo org cetra demo", async () => {
    const response = await demoFetch(new Request(`${ORIGIN}/api/v1/orgs/demo`));
    expect(await response.json()).toMatchObject({ slug: "demo", name: "cetra demo" });
  });

  it("answers the org home from now, not the fixtures", async () => {
    const response = await demoFetch(new Request(`${ORIGIN}/api/v1/orgs/demo/projects/activity`));
    const body = (await response.json()) as { to: string; data: { traces: number }[] };
    expect(Math.abs(Date.now() - Date.parse(body.to))).toBeLessThan(60_000);
    expect(body.data.some((entry) => entry.traces === 42)).toBe(false);
    const project = await demoFetch(new Request(`${ORIGIN}/api/v1/projects/demo%2Fsupport-bot`));
    const { last_ingest_at } = (await project.json()) as { last_ingest_at: string };
    expect(Date.now() - Date.parse(last_ingest_at)).toBeLessThan(120_000);
  });

  it("lists the four story projects of the Demo org", async () => {
    const response = await demoFetch(new Request(`${ORIGIN}/api/v1/orgs/demo/projects`));
    expect(response.status).toBe(200);
    const body = (await response.json()) as { data: { slug: string }[] };
    expect(body.data.map((project) => project.slug)).toEqual(
      expect.arrayContaining(["support-bot", "code-agent", "voice-desk", "invoice-pipeline"]),
    );
  });

  it("keeps a dashboard created in the Demo org in the next list", async () => {
    const created = await demoFetch(
      new Request(`${ORIGIN}/api/v1/projects/demo%2Fsupport-bot/dashboards`, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ name: dashboard.name, definition: dashboard.definition }),
      }),
    );
    expect(created.status).toBeGreaterThanOrEqual(200);
    expect(created.status).toBeLessThan(300);

    const list = await demoFetch(
      new Request(`${ORIGIN}/api/v1/projects/demo%2Fsupport-bot/dashboards`),
    );
    const body = (await list.json()) as { data: { name: string }[] };
    expect(body.data.map((item) => item.name)).toContain(dashboard.name);
  });

  it("answers an unknown path with 404 not_found", async () => {
    const response = await demoFetch(
      new Request(`${ORIGIN}/api/v1/projects/demo%2Fsupport-bot/no-such-route`),
    );
    expect(response.status).toBe(404);
    expect(await response.json()).toMatchObject({ code: "not_found" });
  });

  it("rejects with an AbortError when the signal is already aborted", async () => {
    const controller = new AbortController();
    controller.abort();
    await expect(
      demoFetch(new Request(`${ORIGIN}/api/v1/orgs/demo/projects`, { signal: controller.signal })),
    ).rejects.toMatchObject({ name: "AbortError" });
  });
});

describe("demoFetch links", () => {
  it("points the support story answer's links at the Demo org", async () => {
    const response = await demoFetch(
      new Request(
        `${ORIGIN}/api/v1/projects/demo%2Fsupport-bot/assistant/conversations/01900000-0000-7000-8000-000000570801`,
      ),
    );
    const text = JSON.stringify(await response.json());
    expect(text).toContain("(/demo/support-bot/traces?");
    expect(text).not.toContain("/{org}/");
  });
});
