import { type HttpHandler, HttpResponse, http } from "msw";
import projectsFixture from "../../../fixtures/api/static/projects.json";
import activityFixture from "../../../fixtures/api/static/projects-activity.json";
import {
  MOCK_ORG,
  projectOfRef,
  STORY_PROFILES,
  STORY_PROJECTS,
  STORY_TRACE_COUNTS,
  type StoryId,
  type StoryProject,
  storyProject,
  storyProjectPayload,
  YOUNGEST_TRACE_MS,
} from "./projects-data";

export {
  MOCK_ORG,
  projectOfRef,
  STORY_PROFILES,
  STORY_PROJECTS,
  STORY_TRACE_COUNTS,
  type StoryId,
  type StoryProject,
  storyProject,
  storyProjectPayload,
};

/** The three story projects beside the fixtures' projects, in list order. */
const NEW_PROJECTS = STORY_PROJECTS.filter((project) => project.story !== "support");

const HOUR_MS = 3_600_000;
const DAY_MS = 24 * HOUR_MS;
const ACTIVITY_BUCKETS = 24;
/** The share of a dataset's traces that are under a day old (`ageOf`). */
const TRACES_UNDER_A_DAY = 0.55;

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
