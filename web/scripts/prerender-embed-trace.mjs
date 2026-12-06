import { execFileSync } from "node:child_process";
import { readFileSync, rmSync, writeFileSync } from "node:fs";
import { dirname, resolve } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const scriptsDir = dirname(fileURLToPath(import.meta.url));
const webDir = resolve(scriptsDir, "..");
const ssrOutDir = resolve(webDir, ".ssr-tmp");
const htmlPath = resolve(webDir, "dist-demo/embed-trace.html");

// Matches HERO_EMBED_ROUTES.support.path in website/src/marketing/data/embeds.mjs with embed=1.
const HERO_TRACE_PATH =
  "/acme/support-bot/traces/a000000000000000000000000000000b?mode=timeline&span=0000000b00000009&embed=1";

try {
  execFileSync(
    "pnpm",
    [
      "--dir",
      webDir,
      "exec",
      "vite",
      "build",
      "--mode",
      "embed-trace",
      "--ssr",
      "src/embed-trace-ssr.tsx",
      "--outDir",
      ".ssr-tmp",
    ],
    { stdio: "inherit", env: process.env },
  );

  const ssrModuleUrl = pathToFileURL(resolve(ssrOutDir, "embed-trace-ssr.js")).href;
  const { renderEmbedTraceHtml } = await import(ssrModuleUrl);

  const now = Date.now();
  const rendered = await renderEmbedTraceHtml(HERO_TRACE_PATH, now);
  if (
    rendered.includes("Switched to client rendering") ||
    !rendered.includes("support-agent") ||
    !rendered.includes("classify intent")
  ) {
    throw new Error("prerender-embed-trace: rendered HTML is missing expected hero trace content");
  }

  const html = readFileSync(htmlPath, "utf8");
  const placeholder = '<div id="root"></div>';
  if (!html.includes(placeholder)) {
    throw new Error(`prerender-embed-trace: ${placeholder} not found in ${htmlPath}`);
  }

  const ssrMeta = JSON.stringify({ path: HERO_TRACE_PATH, now }).replaceAll("<", "\\u003c");
  const readyScript = `<script>window.__CETRA_EMBED_SSR__=${ssrMeta};try{if(window.parent&&window.parent!==window){window.parent.postMessage({type:"cetra:embed-ready",href:window.__CETRA_EMBED_SSR__.path},"*");}}catch{}</script>`;

  const nextHtml = html.replace(placeholder, `<div id="root">${rendered}</div>${readyScript}`);
  writeFileSync(htmlPath, nextHtml);
  console.log(
    `prerender-embed-trace: injected ${(rendered.length / 1024).toFixed(1)} KB of SSR HTML into dist-demo/embed-trace.html`,
  );
} finally {
  rmSync(ssrOutDir, { recursive: true, force: true });
}
