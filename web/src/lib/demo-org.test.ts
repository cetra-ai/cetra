import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { Schema } from "@/api/types";
import {
  DEMO_MEMBERSHIP,
  DemoEventSource,
  installDemoOrg,
  isDemoApiPath,
  isDemoProjectRef,
  withDemoOrg,
} from "@/lib/demo-org";

const ORIGIN = location.origin;

let base: ReturnType<typeof vi.fn<typeof fetch>>;
let cleanup: (() => void) | undefined;

beforeEach(() => {
  vi.stubEnv("MODE", "production");
  base = vi.fn<typeof fetch>();
  vi.stubGlobal("fetch", base);
  cleanup = installDemoOrg();
});

afterEach(() => {
  cleanup?.();
  cleanup = undefined;
  vi.unstubAllGlobals();
  vi.unstubAllEnvs();
});

function me(orgs: Schema<"OrgMembership">[]): Schema<"Me"> {
  return {
    user: { id: "01900000-0000-7000-8000-000000000001", email: "a@example.com", name: "A" },
    orgs,
  } as unknown as Schema<"Me">;
}

const REAL_ORG: Schema<"OrgMembership"> = {
  id: "01900000-0000-7000-8000-000000000011",
  slug: "beta",
  name: "Beta",
  role: "member",
} as unknown as Schema<"OrgMembership">;

describe("isDemoProjectRef", () => {
  it("is true for a ref in the Demo org", () => {
    expect(isDemoProjectRef("demo/support-bot")).toBe(true);
  });

  it("is false for other refs", () => {
    expect(isDemoProjectRef("acme/demo")).toBe(false);
    expect(isDemoProjectRef("demox/p")).toBe(false);
    expect(isDemoProjectRef(undefined)).toBe(false);
  });
});

describe("isDemoApiPath", () => {
  it("is true for the Demo org's paths", () => {
    expect(isDemoApiPath("/api/v1/orgs/demo")).toBe(true);
    expect(isDemoApiPath("/api/v1/orgs/demo/projects")).toBe(true);
    expect(isDemoApiPath("/api/v1/projects/demo%2Fsupport-bot/traces")).toBe(true);
    expect(isDemoApiPath("/api/v1/projects/demo%2fsupport-bot")).toBe(true);
  });

  it("is false for other paths", () => {
    expect(isDemoApiPath("/api/v1/orgs/demo-co")).toBe(false);
    expect(isDemoApiPath("/api/v1/orgs/acme/projects")).toBe(false);
    expect(isDemoApiPath("/api/v1/projects/acme%2Fdemo/traces")).toBe(false);
    expect(isDemoApiPath("/api/v1/projects/demox%2Fp")).toBe(false);
    expect(isDemoApiPath("/api/v1/projects/%E0%A4%A")).toBe(false);
    expect(isDemoApiPath("/api/auth/me")).toBe(false);
    expect(isDemoApiPath("/api/v1/me")).toBe(false);
  });
});

describe("withDemoOrg", () => {
  it("appends the Demo membership last when the Demo org is on", () => {
    const result = withDemoOrg(me([REAL_ORG]));
    expect(result.orgs).toEqual([REAL_ORG, DEMO_MEMBERSHIP]);
  });

  it("does not add a second Demo membership", () => {
    const once = withDemoOrg(me([REAL_ORG]));
    expect(withDemoOrg(once).orgs).toHaveLength(2);
  });

  it("returns the same object when the Demo org is off", () => {
    vi.stubEnv("MODE", "test");
    const input = me([REAL_ORG]);
    expect(withDemoOrg(input)).toBe(input);
  });
});

describe("installDemoOrg", () => {
  it("answers the Demo org's project list from the mocks, without the base fetch", async () => {
    const response = await fetch(`${ORIGIN}/api/v1/orgs/demo/projects`);
    expect(response.status).toBe(200);
    const body = (await response.json()) as { data: { slug: string }[] };
    expect(body.data.map((project) => project.slug)).toEqual(
      expect.arrayContaining(["support-bot", "code-agent", "voice-desk", "invoice-pipeline"]),
    );
    expect(base).not.toHaveBeenCalled();
  });

  it("answers a Demo project's traces from the mocks", async () => {
    const response = await fetch(`${ORIGIN}/api/v1/projects/demo%2Fsupport-bot/traces?limit=5`);
    expect(response.status).toBe(200);
    expect(base).not.toHaveBeenCalled();
  });

  it("answers an unknown Demo route with 404 not_found, without the base fetch", async () => {
    const response = await fetch(`${ORIGIN}/api/v1/projects/demo%2Fsupport-bot/no-such-route`);
    expect(response.status).toBe(404);
    expect(await response.json()).toMatchObject({ code: "not_found" });
    expect(base).not.toHaveBeenCalled();
  });

  it("adds the Demo membership to a GET /api/auth/me answer", async () => {
    base.mockResolvedValueOnce(
      new Response(JSON.stringify(me([REAL_ORG])), {
        status: 200,
        headers: { "Content-Type": "application/json" },
      }),
    );
    const response = await fetch(`${ORIGIN}/api/auth/me`);
    expect(response.status).toBe(200);
    const body = (await response.json()) as Schema<"Me">;
    expect(body.orgs).toEqual([REAL_ORG, DEMO_MEMBERSHIP]);
  });

  it("passes a non-JSON 200 on /api/auth/me through unchanged", async () => {
    base.mockResolvedValueOnce(
      new Response("not json", {
        status: 200,
        headers: { "Content-Type": "text/plain", "Content-Length": "8" },
      }),
    );
    const response = await fetch(`${ORIGIN}/api/auth/me`);
    expect(response.status).toBe(200);
    expect(await response.text()).toBe("not json");
    expect(response.headers.get("content-type")).toBe("text/plain");
    expect(response.headers.get("content-length")).toBeNull();
  });

  it("returns the base answer itself for a 401 on /api/auth/me", async () => {
    const unauthorized = new Response(null, { status: 401 });
    base.mockResolvedValueOnce(unauthorized);
    const response = await fetch(`${ORIGIN}/api/auth/me`);
    expect(response).toBe(unauthorized);
  });

  it("returns the base answer itself for a 204 on /api/auth/me", async () => {
    const empty = new Response(null, { status: 204 });
    base.mockResolvedValueOnce(empty);
    const response = await fetch(`${ORIGIN}/api/auth/me`);
    expect(response).toBe(empty);
  });

  it("sends other requests to the base fetch untouched", async () => {
    base.mockResolvedValue(new Response("{}", { status: 200 }));
    await fetch(`${ORIGIN}/api/v1/orgs/acme/projects`);
    await fetch("https://example.com/api/v1/orgs/demo/projects");
    await fetch(`${ORIGIN}/api/auth/me`, { method: "POST" });
    expect(base).toHaveBeenCalledTimes(3);
  });

  it("restores the previous fetch when cleaned up", () => {
    expect(globalThis.fetch).not.toBe(base);
    cleanup?.();
    cleanup = undefined;
    expect(globalThis.fetch).toBe(base);
  });
});

describe("DemoEventSource", () => {
  const url = `${ORIGIN}/api/v1/projects/acme%2Fx/traces/stream`;

  it("dispatches open, the events, then error when the body ends", async () => {
    base.mockResolvedValueOnce(
      new Response('event: trace\ndata: {"a":1}\n\n', {
        headers: { "Content-Type": "text/event-stream" },
      }),
    );
    const events: { type: string; data?: unknown }[] = [];
    const source = new DemoEventSource(url);
    source.addEventListener("open", () => events.push({ type: "open" }));
    source.addEventListener("trace", (event) =>
      events.push({ type: "trace", data: (event as MessageEvent).data }),
    );
    source.addEventListener("error", () => events.push({ type: "error" }));

    await vi.waitFor(() => {
      expect(events.at(-1)?.type).toBe("error");
    });
    expect(events).toEqual([
      { type: "open" },
      { type: "trace", data: '{"a":1}' },
      { type: "error" },
    ]);
  });

  it("dispatches no error when closed while the body stays open", async () => {
    base.mockResolvedValueOnce(
      new Response(new ReadableStream<Uint8Array>({ start() {} }), {
        headers: { "Content-Type": "text/event-stream" },
      }),
    );
    const errors: string[] = [];
    const source = new DemoEventSource(url);
    source.addEventListener("error", () => errors.push("error"));
    await vi.waitFor(() => {
      expect(base).toHaveBeenCalled();
    });
    source.close();
    await new Promise((resolve) => {
      setTimeout(resolve, 10);
    });
    expect(errors).toEqual([]);
  });

  it("dispatches error without open for a failed answer", async () => {
    base.mockResolvedValueOnce(new Response(null, { status: 404 }));
    const types: string[] = [];
    const source = new DemoEventSource(url);
    source.addEventListener("open", () => types.push("open"));
    source.addEventListener("error", () => types.push("error"));
    await vi.waitFor(() => {
      expect(types).toEqual(["error"]);
    });
  });
});
