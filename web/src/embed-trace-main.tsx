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
import { installEmbedTraceFetch } from "@/mocks/embed-trace-fetch";
import "./styles.css";

declare global {
  interface Window {
    __CETRA_EMBED_SSR__?: { path: string; now: number };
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

/**
 * When embedded on the same origin (cetra.sh/demo/), copies the parent document's `@font-face`
 * rules for Inter Variable and JetBrains Mono Variable so the iframe reuses the exact cached
 * woff2 files without downloading ~88 KB of duplicate fonts.
 */
function inheritParentFonts(): void {
  if (document.getElementById("cetra-inherited-fonts")) {
    return;
  }
  try {
    if (window.parent === window || window.parent.location.origin !== window.location.origin) {
      return;
    }
    const rules: string[] = [];
    for (const sheet of Array.from(window.parent.document.styleSheets)) {
      let cssRules: CSSRuleList;
      try {
        cssRules = sheet.cssRules;
      } catch {
        continue;
      }
      for (const rule of Array.from(cssRules)) {
        if (
          rule instanceof CSSFontFaceRule &&
          (rule.cssText.includes("Inter Variable") ||
            rule.cssText.includes("JetBrains Mono Variable"))
        ) {
          rules.push(rule.cssText);
        }
      }
    }
    if (rules.length > 0) {
      const style = document.createElement("style");
      style.id = "cetra-inherited-fonts";
      style.textContent = rules.join("\n");
      document.head.appendChild(style);
    }
  } catch {
    // Cross-origin parent or blocked stylesheet access: fall back to system sans/mono.
  }
}

async function main(): Promise<void> {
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

  installEmbedTraceFetch({ now });

  const queryClient = createAppQueryClient();
  seedInitialShowcase(queryClient, targetUrl, now);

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
