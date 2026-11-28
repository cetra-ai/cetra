import { setupWorker } from "msw/browser";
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

export const worker = setupWorker(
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
);
