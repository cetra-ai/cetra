import { QueryClientProvider } from "@tanstack/react-query";
import { RouterProvider } from "@tanstack/react-router";
import { StrictMode } from "react";
import { createRoot } from "react-dom/client";
import "@fontsource-variable/inter";
import "@fontsource-variable/jetbrains-mono";
import { createAppQueryClient } from "@/api/client";
import {
  applyDensity,
  applyPalette,
  applyResolvedTheme,
  readStoredDensity,
  readStoredPalette,
  readStoredTheme,
  resolveTheme,
  ThemeProvider,
} from "@/components/theme-provider";
import { installAnalytics } from "@/lib/analytics-install";
import { demoOrgEnabled, installDemoOrg } from "@/lib/demo-org";
import { isEmbedMode } from "@/lib/embed";
import { createAppRouter } from "@/router";
import "./styles.css";

async function main(): Promise<void> {
  applyResolvedTheme(resolveTheme(readStoredTheme()));
  applyPalette(readStoredPalette());
  applyDensity(readStoredDensity());
  // The Demo org's requests are answered in the browser (D-C-35). The mock builds already mock every org.
  if (demoOrgEnabled()) {
    installDemoOrg();
  }

  const isMockBuild =
    import.meta.env.MODE === "demo" || (import.meta.env.DEV && import.meta.env.MODE !== "server");
  const embed = isMockBuild && isEmbedMode();

  // The dev server mocks the API unless it proxies a real server; the `demo` build (D-C-22) always
  // does. Both conditions are constants at build time, so the production build has no mocks.
  if (
    import.meta.env.MODE === "demo" ||
    (import.meta.env.DEV && import.meta.env.MODE !== "server")
  ) {
    if (embed) {
      const { installEmbedFetch } = await import("./mocks/embed-fetch");
      installEmbedFetch();
    } else {
      const { isCommonAssetRequest } = await import("msw");
      const { HttpNetworkFrame } = await import("msw/experimental");
      const [{ worker }, { readMockMode }] = await Promise.all([
        import("./mocks/browser"),
        import("./mocks/mock-mode"),
      ]);
      if (readMockMode() === "large") {
        const [
          { createDataset },
          { SUPPORT_STORY_PROFILE },
          { CODING_STORY_PROFILE },
          { VOICE_STORY_PROFILE },
          { EXTRACTION_STORY_PROFILE },
          { largeHandlers },
          { STORY_PROJECTS, projectHandlers },
        ] = await Promise.all([
          import("./mocks/generated/dataset"),
          import("./mocks/generated/story-support"),
          import("./mocks/generated/story-coding"),
          import("./mocks/generated/story-voice"),
          import("./mocks/generated/story-extraction"),
          import("./mocks/generated/handlers"),
          import("./mocks/projects"),
        ]);
        const profiles = {
          support: SUPPORT_STORY_PROFILE,
          coding: CODING_STORY_PROFILE,
          voice: VOICE_STORY_PROFILE,
          extraction: EXTRACTION_STORY_PROFILE,
        };
        const now = Date.now();
        worker.use(...projectHandlers);
        for (const project of STORY_PROJECTS) {
          const dataset = createDataset({
            seed: 1,
            now,
            // The coding project has more runs, so its Coding agents dashboard has some in every bucket of a week.
            traces: { support: 5_000, coding: 8_000, voice: 2_000, extraction: 2_000 }[
              project.story
            ],
            profile: profiles[project.story],
          });
          worker.use(
            ...largeHandlers(dataset, {
              project: project.ref,
              datasets: project.story === "support",
            }),
          );
        }
      }
      await worker.start({
        quiet: import.meta.env.MODE === "demo",
        // The document request for `/` is not an API call. Warn on anything else
        // that the fixtures do not cover. Common assets stay quiet, as with "warn".
        onUnhandledFrame({ frame, defaults }) {
          if (!(frame instanceof HttpNetworkFrame)) {
            defaults.warn();
            return;
          }
          const { request } = frame.data;
          if (request.mode === "navigate" || isCommonAssetRequest(request)) {
            return;
          }
          defaults.warn();
        },
      });
    }
  }

  const root = document.getElementById("root");
  if (!root) {
    throw new Error("Missing #root");
  }

  const queryClient = createAppQueryClient();
  const router = createAppRouter({ queryClient });
  if (
    (import.meta.env.MODE === "demo" ||
      (import.meta.env.DEV && import.meta.env.MODE !== "server")) &&
    embed
  ) {
    const { installEmbedBridge } = await import("./lib/embed-bridge");
    installEmbedBridge(router);
  } else {
    void installAnalytics(router, queryClient);
  }

  createRoot(root).render(
    <StrictMode>
      <QueryClientProvider client={queryClient}>
        <ThemeProvider>
          <RouterProvider router={router} />
        </ThemeProvider>
      </QueryClientProvider>
    </StrictMode>,
  );
}

void main();
