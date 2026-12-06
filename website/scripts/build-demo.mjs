import { execFileSync } from "node:child_process";
import { existsSync, mkdirSync, readdirSync, readFileSync, writeFileSync } from "node:fs";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const scriptsDir = dirname(fileURLToPath(import.meta.url));
const websiteDir = resolve(scriptsDir, "..");
const webDir = resolve(websiteDir, "../web");
const distDemoDir = resolve(webDir, "dist-demo");
const generatedDir = resolve(websiteDir, "src/generated");
const preloadOut = resolve(generatedDir, "demo-preload.json");

const DEMO_BASE = "/demo/";

execFileSync("pnpm", ["--dir", webDir, "run", "build:demo"], {
  stdio: "inherit",
  env: { ...process.env, CETRA_DEMO_BASE: DEMO_BASE },
});

function extractAssets(htmlPath) {
  const html = readFileSync(htmlPath, "utf8");
  const scripts = [...html.matchAll(/<script\b[^>]*\bsrc="([^"]+)"/g)].map((m) => m[1]);
  const styles = [...html.matchAll(/<link\b[^>]*rel="stylesheet"[^>]*\bhref="([^"]+)"/g)].map(
    (m) => m[1],
  );
  return { scripts, styles };
}

const embedTrace = extractAssets(resolve(distDemoDir, "embed-trace.html"));
const embedDashboard = extractAssets(resolve(distDemoDir, "embed.html"));

const embedAssetsDir = resolve(distDemoDir, "embed-assets");
if (existsSync(embedAssetsDir)) {
  const assetFiles = readdirSync(embedAssetsDir);
  const dashboardJs = assetFiles.find((f) => /^dashboard-view-[^.]+\.js$/.test(f));
  const dashboardCss = assetFiles.find((f) => /^dashboard-view-[^.]+\.css$/.test(f));
  if (dashboardJs) {
    embedDashboard.scripts.push(`${DEMO_BASE}embed-assets/${dashboardJs}`);
  }
  if (dashboardCss) {
    embedDashboard.styles.push(`${DEMO_BASE}embed-assets/${dashboardCss}`);
  }
}

mkdirSync(generatedDir, { recursive: true });
writeFileSync(preloadOut, `${JSON.stringify({ embedTrace, embedDashboard }, null, 2)}\n`);
console.log(
  `build-demo: wrote embedTrace (${embedTrace.scripts.length} js, ${embedTrace.styles.length} css) and embedDashboard (${embedDashboard.scripts.length} js, ${embedDashboard.styles.length} css) to src/generated/demo-preload.json`,
);
