import { getResponse, type HttpHandler } from "msw";
import { createBaseBrowserHandlers } from "./browser-handlers";
import { largeHandlers } from "./generated/handlers";
import { createProjectHandlers } from "./projects";

export type FullMockModules = {
  getResponse: typeof getResponse;
  baseHandlers: HttpHandler[];
  largeHandlers: typeof largeHandlers;
};

/** Builds the full MSW mock layer (base + story project handlers, with the Demo org's dashboards) anchored at `now`. */
export function createFullMockModules(now: number): FullMockModules {
  return {
    getResponse,
    baseHandlers: [...createProjectHandlers(now), ...createBaseBrowserHandlers({ demo: true })],
    largeHandlers,
  };
}
