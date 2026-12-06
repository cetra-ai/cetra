import { createMemoryHistory } from "@tanstack/react-router";
import { renderToString } from "react-dom/server";
import { createAppQueryClient } from "@/api/client";
import { createEmbedTraceRouter, EmbedTraceApp, seedInitialShowcase } from "@/embed-trace-app";

/**
 * Build-time SSR renderer for `embed-trace.html` (`scripts/prerender-embed-trace.mjs`): renders
 * the real `TraceViewCore` into static HTML so the Hero iframe paints crisp real DOM immediately
 * before `embed-trace.js` finishes downloading and hydrates it in place.
 */
export async function renderEmbedTraceHtml(path: string, now: number): Promise<string> {
  const queryClient = createAppQueryClient();
  const url = new URL(path, "https://cetra.sh");
  seedInitialShowcase(queryClient, url, now);

  const history = createMemoryHistory({
    initialEntries: [`${url.pathname}${url.search}${url.hash}`],
  });
  const router = createEmbedTraceRouter({ queryClient, history });
  await router.load();

  return renderToString(<EmbedTraceApp queryClient={queryClient} router={router} />);
}
