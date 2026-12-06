import { type HttpHandler, HttpResponse, http } from "msw";
import projectFixture from "../../../fixtures/api/static/project.json";
import projectsFixture from "../../../fixtures/api/static/projects.json";
import activityFixture from "../../../fixtures/api/static/projects-activity.json";
import type { Profile } from "./generated/dataset";
import { CODING_STORY_PROFILE } from "./generated/story-coding";
import { EXTRACTION_STORY_PROFILE } from "./generated/story-extraction";
import { SUPPORT_STORY_PROFILE } from "./generated/story-support";
import { VOICE_STORY_PROFILE } from "./generated/story-voice";

/**
 * The story projects of the large mock's org (M16, design § 13): one project per story, each with
 * its own generated traces. The mock answers the project list, one project and the activity for
 * the three new projects; the support project and the playground keep the fixtures.
 */

export type StoryId = "support" | "coding" | "voice" | "extraction";

export type StoryProject = {
  story: StoryId;
  /** URL slug, as in `/acme/<slug>/traces`. */
  slug: string;
  /** The API's project ref, `acme/<slug>` (MSW hands `params.project` decoded). */
  ref: string;
  id: string;
  name: string;
};

export const STORY_PROJECTS: readonly [StoryProject, StoryProject, StoryProject, StoryProject] = [
  {
    story: "support",
    slug: "support-bot",
    ref: "acme/support-bot",
    id: "01900000-0000-7000-8000-000000000001",
    name: "Support bot",
  },
  {
    story: "coding",
    slug: "code-agent",
    ref: "acme/code-agent",
    id: "01900000-0000-7000-8000-000000000003",
    name: "Code agent",
  },
  {
    story: "voice",
    slug: "voice-desk",
    ref: "acme/voice-desk",
    id: "01900000-0000-7000-8000-000000000004",
    name: "Voice desk",
  },
  {
    story: "extraction",
    slug: "invoice-pipeline",
    ref: "acme/invoice-pipeline",
    id: "01900000-0000-7000-8000-000000000005",
    name: "Invoice pipeline",
  },
];

/** The org of the large mock: the API's `{org}` of its routes and the prefix of its project refs. */
export const MOCK_ORG = "acme";

/** The story's project. */
export function storyProject(story: StoryId): StoryProject {
  const project = STORY_PROJECTS.find((candidate) => candidate.story === story);
  if (!project) {
    // Unreachable: `STORY_PROJECTS` has one entry per `StoryId`.
    throw new Error(`no project for story ${story}`);
  }
  return project;
}

/** The project of an API ref (`acme/<slug>`), when it is a story project. */
export function projectOfRef(ref: string | undefined): StoryProject | undefined {
  return STORY_PROJECTS.find((project) => project.ref === ref);
}

/** The three story projects beside the fixtures' projects, in list order. */
const NEW_PROJECTS = STORY_PROJECTS.filter((project) => project.story !== "support");

const HOUR_MS = 3_600_000;
const DAY_MS = 24 * HOUR_MS;
const ACTIVITY_BUCKETS = 24;
/** The dataset draws a trace's age from 1 minute to 1 day (`ageOf`), so a trace is at least this old. */
const YOUNGEST_TRACE_MS = 60_000;
/** The share of a dataset's traces that are under a day old (`ageOf`). */
const TRACES_UNDER_A_DAY = 0.55;

/**
 * The traces each story's dataset has (`createDataset`'s `traces`). The coding project has more runs,
 * so its Coding agents dashboard has some in every bucket of a week.
 */
export const STORY_TRACE_COUNTS: Record<StoryId, number> = {
  support: 5_000,
  coding: 8_000,
  voice: 2_000,
  extraction: 2_000,
};

export const STORY_PROFILES: Record<StoryId, Profile> = {
  support: SUPPORT_STORY_PROFILE,
  coding: CODING_STORY_PROFILE,
  voice: VOICE_STORY_PROFILE,
  extraction: EXTRACTION_STORY_PROFILE,
};

type Activity = (typeof activityFixture.data)[number];

/**
 * `total` split over the buckets in the proportions of `weights`: each bucket gets the floor of its
 * share, and the last bucket the remainder, so the buckets sum to `total`.
 */
function scaled(total: number, weights: number[]): number[] {
  const sum = weights.reduce((acc, weight) => acc + weight, 0);
  const floors = weights.map((weight) => Math.floor((total * weight) / sum));
  const remainder = total - floors.reduce((acc, count) => acc + count, 0);
  return floors.map((count, i) => (i === floors.length - 1 ? count + remainder : count));
}

/**
 * A story project's activity over the org home's window, anchored at `now` and computed from its
 * profile without building the dataset: the dataset's ages put `TRACES_UNDER_A_DAY` of its traces
 * evenly in the last day, so the window's traces, errors (`errorRate`) and cost (the profile's
 * mean tokens at its price) are those expectations, split over the hourly buckets by the time each
 * one covers. `last_ingest_at` is the youngest trace's time.
 */
function activityOf(project: StoryProject, now: number): Activity {
  const profile = STORY_PROFILES[project.story];
  const windowStart = Math.floor(now / HOUR_MS) * HOUR_MS - (ACTIVITY_BUCKETS - 1) * HOUR_MS;
  const rate = (STORY_TRACE_COUNTS[project.story] * TRACES_UNDER_A_DAY) / DAY_MS;
  const covered = (i: number) => {
    const start = windowStart + i * HOUR_MS;
    return Math.max(0, Math.min(start + HOUR_MS, now) - Math.max(start, now - DAY_MS));
  };
  const weights = Array.from({ length: ACTIVITY_BUCKETS }, (_, i) => covered(i));
  const traces = Math.round(rate * weights.reduce((acc, weight) => acc + weight, 0));
  const errors = Math.round(traces * profile.errorRate);
  const meanCost =
    ((profile.tokens.inMin + profile.tokens.inSpan / 2) * profile.price.input +
      (profile.tokens.outMin + profile.tokens.outSpan / 2) * profile.price.output) /
    1_000_000;
  const perBucketTraces = scaled(traces, weights);
  const perBucketErrors = scaled(errors, perBucketTraces);
  return {
    project_id: project.id,
    traces,
    errors,
    cost_usd: Math.round(traces * meanCost * 10_000) / 10_000,
    last_ingest_at: new Date(now - YOUNGEST_TRACE_MS).toISOString(),
    buckets: perBucketTraces.map((count, i) => ({
      traces: count,
      errors: perBucketErrors[i] ?? 0,
    })),
  };
}

const projectsHandler = http.get("/api/v1/orgs/:org/projects", ({ params }) => {
  if (params.org !== MOCK_ORG) {
    return undefined;
  }
  return HttpResponse.json({
    data: [
      ...projectsFixture.data,
      ...NEW_PROJECTS.map((project) => ({
        ...projectsFixture.data[0],
        id: project.id,
        slug: project.slug,
        name: project.name,
      })),
    ],
    next_cursor: null,
  });
});

/** The JSON payload returned for `GET /api/v1/projects/:project` on a story project. */
export function storyProjectPayload(project: StoryProject, now: number) {
  return {
    ...projectFixture,
    id: project.id,
    slug: project.slug,
    name: project.name,
    last_ingest_at: new Date(now - YOUNGEST_TRACE_MS).toISOString(),
  };
}

/**
 * The story projects' handlers, anchored at `now`. Each answers only what it adds and returns
 * nothing otherwise, so the fixtures answer the rest. Not registered here: the large mock and the
 * embed dispatcher install them.
 */
export function createProjectHandlers(now: number): HttpHandler[] {
  const projectHandler = http.get("/api/v1/projects/:project", ({ params }) => {
    const project = projectOfRef(String(params.project));
    if (!project) {
      return undefined;
    }
    return HttpResponse.json(storyProjectPayload(project, now));
  });

  const activityHandler = http.get("/api/v1/orgs/:org/projects/activity", ({ params }) => {
    if (params.org !== MOCK_ORG) {
      return undefined;
    }
    const windowStart = Math.floor(now / HOUR_MS) * HOUR_MS - (ACTIVITY_BUCKETS - 1) * HOUR_MS;
    const stories = new Set(STORY_PROJECTS.map((project) => project.id));
    return HttpResponse.json({
      from: new Date(windowStart).toISOString(),
      to: new Date(now + 1).toISOString(),
      // The fixture's projects that have no story (the playground: no traces) keep their entry.
      data: [
        ...activityFixture.data.filter((entry) => !stories.has(entry.project_id)),
        ...STORY_PROJECTS.map((project) => activityOf(project, now)),
      ],
      unavailable: [],
    });
  });

  return [projectsHandler, projectHandler, activityHandler];
}
