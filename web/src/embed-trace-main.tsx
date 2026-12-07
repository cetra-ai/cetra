import { createRoot, hydrateRoot } from "react-dom/client";
import { createAppQueryClient } from "@/api/client";
import {
  applyDensity,
  applyPalette,
  applyResolvedTheme,
  readStoredDensity,
  readStoredPalette,
  readStoredTheme,
  resolveTheme,
} from "@/components/theme-provider";
import { createEmbedTraceRouter, EmbedTraceApp, seedInitialShowcase } from "@/embed-trace-app";
import { isEmbedMode } from "@/lib/embed";
import { installEmbedBridge } from "@/lib/embed-bridge";
import { inheritParentFonts } from "@/lib/embed-fonts";
import type { EmbedTraceIssuesSnapshot } from "@/mocks/embed-dashboard-snapshot";
import { installEmbedTraceFetch } from "@/mocks/embed-trace-fetch";
import "./styles.css";

declare global {
  interface Window {
    __CETRA_EMBED_SSR__?: {
      path: string;
      now: number;
      issues?: EmbedTraceIssuesSnapshot;
    };
  }
}

function resolveInitialEmbedUrl(): URL {
  const current = new URL(window.location.href);
  const to = current.searchParams.get("to");
  if (to?.startsWith("/") && !to.startsWith("//")) {
    const target = new URL(to, window.location.origin);
    target.searchParams.set("embed", "1");
    const nextHref = `${target.pathname}${target.search}${target.hash}`;
    window.history.replaceState(null, "", nextHref);
    return target;
  }
  return current;
}

async function main(): Promise<void> {
  document.documentElement.dataset.embed = "true";
  applyResolvedTheme(resolveTheme(readStoredTheme()));
  applyPalette(readStoredPalette());
  applyDensity(readStoredDensity());
  inheritParentFonts();

  const targetUrl = resolveInitialEmbedUrl();
  isEmbedMode();

  const root = document.getElementById("root");
  if (!root) {
    throw new Error("Missing #root");
  }

  const ssr = window.__CETRA_EMBED_SSR__;
  const targetHref = `${targetUrl.pathname}${targetUrl.search}`;
  const canHydrate = ssr !== undefined && root.childNodes.length > 0 && ssr.path === targetHref;
  const now = canHydrate ? ssr.now : Date.now();
  const issues = ssr?.issues;

  installEmbedTraceFetch({ now, issues });

  const queryClient = createAppQueryClient();
  seedInitialShowcase(queryClient, targetUrl, now, issues);

  const router = createEmbedTraceRouter({ queryClient });
  installEmbedBridge(router);

  if (canHydrate) {
    // Match SSR's `<Matches>` structure (no client-only outer `<Suspense>`) so `hydrateRoot`
    // attaches directly onto the pre-rendered DOM with zero React #418 mismatch or repaint.
    router.ssr = { manifest: undefined };
    await router.load();
    hydrateRoot(root, <EmbedTraceApp queryClient={queryClient} router={router} />);
  } else {
    delete document.documentElement.dataset.ssr;
    createRoot(root).render(<EmbedTraceApp queryClient={queryClient} router={router} />);
  }
}

void main();
