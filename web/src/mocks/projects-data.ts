import projectFixture from "../../../fixtures/api/static/project.json";
import type { Profile } from "./generated/dataset";
import { CODING_STORY_PROFILE } from "./generated/story-coding";
import { EXTRACTION_STORY_PROFILE } from "./generated/story-extraction";
import { SUPPORT_STORY_PROFILE } from "./generated/story-support";
import { VOICE_STORY_PROFILE } from "./generated/story-voice";

/**
 * Pure story project metadata and profiles, with zero `msw` imports so the embed showcase
 * fast-path never pulls MSW (~320 kB) into the Hero preview bundle.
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

/** The dataset draws a trace's age from 1 minute to 1 day (`ageOf`), so a trace is at least this old. */
export const YOUNGEST_TRACE_MS = 60_000;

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
