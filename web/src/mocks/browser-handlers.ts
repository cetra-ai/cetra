import type { HttpHandler } from "msw";
import { assistantHandlers } from "./assistant";
import { dashboardHandlers, seedDashboards } from "./dashboards";
import { demoOverviews, demoTemplateDashboards } from "./demo-dashboards";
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

/**
 * The base browser mock handlers shared by the Service Worker (`browser.ts`) and embed fetch
 * (`embed-fetch.ts`). With `demo`, the Demo org's dashboards are added: each story project's own
 * Overview and the template dashboards (`demo-dashboards.ts`); without it, the Overview is the
 * preset, as the docs' screenshots show it.
 */
export function createBaseBrowserHandlers({
  demo = false,
}: {
  demo?: boolean;
} = {}): HttpHandler[] {
  return [
    ...(import.meta.env.DEV ? planScenarioHandlers() : []),
    ...fixtureStreamHandlers(),
    ...playgroundHandlers,
    ...savedViewHandlers(seedSavedViews()),
    ...(demo
      ? dashboardHandlers(
          [...seedDashboards(), ...storyDashboards(), ...demoTemplateDashboards()],
          undefined,
          demoOverviews(),
        )
      : dashboardHandlers([...seedDashboards(), ...storyDashboards()])),
    ...sqlHandlers,
    ...assistantHandlers(),
    ...writeHandlers,
    ...storyPromptHandlers,
    ...storyConnectionHandlers,
    ...fallbackHandlers,
    ...handlers,
  ];
}
