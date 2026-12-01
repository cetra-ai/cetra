import type { HttpHandler } from "msw";
import { assistantHandlers } from "./assistant";
import { dashboardHandlers, seedDashboards } from "./dashboards";
import { fallbackHandlers } from "./fallbacks";
import { handlers } from "./handlers";
import { planScenarioHandlers } from "./plan-scenario";
import { playgroundHandlers } from "./playground";
import { savedViewHandlers, seedSavedViews } from "./saved-views";
import { sqlHandlers } from "./sql";
import { fixtureStreamHandlers } from "./sse";
import { storyPromptHandlers } from "./stories-prompts";
import { storyConnectionHandlers } from "./story-connections";
import { storyDashboards } from "./story-dashboards";
import { writeHandlers } from "./writes";

/** The base browser mock handlers shared by the Service Worker (`browser.ts`) and embed fetch (`embed-fetch.ts`). */
export function createBaseBrowserHandlers(): HttpHandler[] {
  return [
    ...(import.meta.env.DEV ? planScenarioHandlers() : []),
    ...fixtureStreamHandlers(),
    ...playgroundHandlers,
    ...savedViewHandlers(seedSavedViews()),
    ...dashboardHandlers([...seedDashboards(), ...storyDashboards()]),
    ...sqlHandlers,
    ...assistantHandlers(),
    ...writeHandlers,
    ...storyPromptHandlers,
    ...storyConnectionHandlers,
    ...fallbackHandlers,
    ...handlers,
  ];
}
