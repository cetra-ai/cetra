import { setupWorker } from "msw/browser";
import { createBaseBrowserHandlers } from "./browser-handlers";

export const worker = setupWorker(...createBaseBrowserHandlers());
