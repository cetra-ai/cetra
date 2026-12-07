import { execFileSync } from "node:child_process";
import { readFileSync, rmSync, writeFileSync } from "node:fs";
import { dirname, resolve } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const scriptsDir = dirname(fileURLToPath(import.meta.url));
const webDir = resolve(scriptsDir, "..");
const ssrOutDir = resolve(webDir, ".ssr-tmp");
const traceHtmlPath = resolve(webDir, "dist-demo/embed-trace.html");
const embedHtmlPath = resolve(webDir, "dist-demo/embed.html");

// Matches HERO_EMBED_ROUTES.support.path in website/src/marketing/data/embeds.mjs with embed=1.
const HERO_TRACE_PATH =
  "/acme/support-bot/traces/a000000000000000000000000000000b?mode=timeline&span=0000000b00000009&embed=1";

try {
  const viteBin = resolve(webDir, "node_modules/.bin/vite");
  execFileSync(
    viteBin,
    ["build", "--mode", "embed-trace", "--ssr", "src/embed-trace-ssr.tsx", "--outDir", ".ssr-tmp"],
    { cwd: webDir, stdio: "inherit", env: process.env },
  );

  const ssrModuleUrl = pathToFileURL(resolve(ssrOutDir, "embed-trace-ssr.js")).href;
  const { renderEmbedTraceHtml, buildEmbedDashboardsSnapshot, buildEmbedTraceIssuesSnapshot } =
    await import(ssrModuleUrl);

  const now = Date.now();
  const issues = buildEmbedTraceIssuesSnapshot(now);
  const rendered = await renderEmbedTraceHtml(HERO_TRACE_PATH, now, issues);
  if (
    rendered.includes("Switched to client rendering") ||
    !rendered.includes("support-agent") ||
    !rendered.includes("classify intent") ||
    !rendered.includes("RateLimitError: rate_limit_exceeded") ||
    !rendered.includes("span-issue-trend")
  ) {
    throw new Error("prerender-embed-trace: rendered HTML is missing expected hero trace content");
  }

  const placeholder = '<div id="root"></div>';

  const traceHtml = readFileSync(traceHtmlPath, "utf8");
  if (!traceHtml.includes(placeholder)) {
    throw new Error(`prerender-embed-trace: ${placeholder} not found in ${traceHtmlPath}`);
  }
  const ssrMeta = JSON.stringify({ path: HERO_TRACE_PATH, now, issues }).replaceAll("<", "\\u003c");
  const readyScript = `<script>window.__CETRA_EMBED_SSR__=${ssrMeta};try{if(window.parent&&window.parent!==window){window.parent.postMessage({type:"cetra:embed-ready",href:window.__CETRA_EMBED_SSR__.path},"*");}}catch{}</script>`;
  writeFileSync(
    traceHtmlPath,
    traceHtml.replace(placeholder, `<div id="root">${rendered}</div>${readyScript}`),
  );
  console.log(
    `prerender-embed-trace: injected ${(rendered.length / 1024).toFixed(1)} KB of SSR HTML into dist-demo/embed-trace.html`,
  );

  const snapshot = buildEmbedDashboardsSnapshot(now, issues);
  const dashboardCount = Object.keys(snapshot.dashboards).length;
  const queryCount = Object.keys(snapshot.queries).length;
  if (dashboardCount < 3 || queryCount < 6) {
    throw new Error(
      `prerender-embed-trace: unexpected dashboard snapshot (${dashboardCount} dashboards, ${queryCount} queries)`,
    );
  }
  const embedHtml = readFileSync(embedHtmlPath, "utf8");
  if (!embedHtml.includes(placeholder)) {
    throw new Error(`prerender-embed-trace: ${placeholder} not found in ${embedHtmlPath}`);
  }
  const serializedSnapshot = JSON.stringify(snapshot).replaceAll("<", "\\u003c");
  const snapshotScript = `<script>window.__CETRA_EMBED_DASHBOARDS__=${serializedSnapshot};</script>`;
  writeFileSync(embedHtmlPath, embedHtml.replace(placeholder, `${snapshotScript}${placeholder}`));
  console.log(
    `prerender-embed-trace: injected ${dashboardCount} dashboards & ${queryCount} queries (${(serializedSnapshot.length / 1024).toFixed(1)} KB) into dist-demo/embed.html`,
  );
} finally {
  rmSync(ssrOutDir, { recursive: true, force: true });
}
