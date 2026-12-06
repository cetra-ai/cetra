import { beforeEach, expect, it } from "vitest";
import { server } from "@/mocks/node";
import {
  createProjectHandlers,
  projectOfRef,
  STORY_PROFILES,
  STORY_TRACE_COUNTS,
  storyProject,
} from "@/mocks/projects";

const NOW = Date.parse("2026-12-03T10:20:30.000Z");

beforeEach(() => {
  server.use(...createProjectHandlers(NOW));
});

async function get(path: string) {
  const response = await fetch(new URL(path, window.location.origin));
  return { status: response.status, body: (await response.json()) as Record<string, unknown> };
}

type Row = { id: string; slug: string; name: string };
type Activity = {
  project_id: string;
  traces: number;
  errors: number;
  cost_usd: number;
  buckets: { traces: number; errors: number }[];
};

it("the project list adds the story projects", async () => {
  const list = await get("/api/v1/orgs/acme/projects");
  const rows = list.body.data as Row[];
  expect(rows.map((row) => [row.slug, row.name])).toEqual([
    ["support-bot", "Support bot"],
    ["playground", "Playground"],
    ["code-agent", "Code agent"],
    ["voice-desk", "Voice desk"],
    ["invoice-pipeline", "Invoice pipeline"],
  ]);
  expect(rows.slice(2).map((row) => row.id)).toEqual([
    "01900000-0000-7000-8000-000000000003",
    "01900000-0000-7000-8000-000000000004",
    "01900000-0000-7000-8000-000000000005",
  ]);
});

it("a story project resolves by ref", async () => {
  const project = await get("/api/v1/projects/acme%2Fvoice-desk");
  expect(project.status).toBe(200);
  expect(project.body).toMatchObject({
    id: "01900000-0000-7000-8000-000000000004",
    slug: "voice-desk",
    name: "Voice desk",
  });
});

it("a story project has the last ingest a minute before now", async () => {
  for (const slug of ["support-bot", "code-agent"]) {
    const project = await get(`/api/v1/projects/acme%2F${slug}`);
    expect(project.body).toMatchObject({ slug, last_ingest_at: "2026-12-03T10:19:30.000Z" });
  }
});

it("other projects keep the fixture", async () => {
  const project = await get("/api/v1/projects/acme%2Fplayground");
  expect(project.body.last_ingest_at).toBeUndefined();
});

it("activity is anchored at now and covers the story projects", async () => {
  const activity = await get("/api/v1/orgs/acme/projects/activity");
  expect(activity.body).toMatchObject({
    from: "2026-12-02T11:00:00.000Z",
    to: "2026-12-03T10:20:30.001Z",
    unavailable: [],
  });
  const entries = activity.body.data as (Activity & { last_ingest_at?: string })[];
  // The playground's fixture entry, then the four stories.
  expect(entries).toHaveLength(5);
  expect(entries[0]?.traces).toBe(0);
  for (const [i, story] of (["support", "coding", "voice", "extraction"] as const).entries()) {
    const entry = entries[i + 1];
    expect(entry?.project_id).toBe(storyProject(story).id);
    expect(entry?.last_ingest_at).toBe("2026-12-03T10:19:30.000Z");
    expect(entry?.buckets).toHaveLength(24);
    const traces = entry?.buckets.reduce((sum, bucket) => sum + bucket.traces, 0);
    const errors = entry?.buckets.reduce((sum, bucket) => sum + bucket.errors, 0);
    expect(traces).toBe(entry?.traces);
    expect(errors).toBe(entry?.errors);
    // About the dataset's 55% of traces under a day old, not the fixture's 42.
    const expected = STORY_TRACE_COUNTS[story] * 0.55;
    expect(entry?.traces).toBeGreaterThan(expected * 0.9);
    expect(entry?.traces).toBeLessThan(expected * 1.05);
    expect(entry?.errors).toBeCloseTo((entry?.traces ?? 0) * STORY_PROFILES[story].errorRate, -1);
    expect(entry?.cost_usd).toBeGreaterThan(0);
  }
});

it("the activity moves with now", async () => {
  server.use(...createProjectHandlers(NOW + 3_600_000));
  const activity = await get("/api/v1/orgs/acme/projects/activity");
  expect(activity.body.from).toBe("2026-12-02T12:00:00.000Z");
});

it("storyProject and projectOfRef map the stories to their projects", () => {
  expect(storyProject("voice").slug).toBe("voice-desk");
  expect(projectOfRef("acme/invoice-pipeline")?.story).toBe("extraction");
  expect(projectOfRef("acme/playground")).toBeUndefined();
  expect(projectOfRef(undefined)).toBeUndefined();
});
