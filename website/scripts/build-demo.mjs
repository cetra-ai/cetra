import { execFileSync } from "node:child_process";
import { mkdirSync, readFileSync, writeFileSync } from "node:fs";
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

const embedTraceHtml = readFileSync(resolve(distDemoDir, "embed-trace.html"), "utf8");
const scripts = [...embedTraceHtml.matchAll(/<script\b[^>]*\bsrc="([^"]+)"/g)].map((m) => m[1]);
const styles = [
  ...embedTraceHtml.matchAll(/<link\b[^>]*rel="stylesheet"[^>]*\bhref="([^"]+)"/g),
].map((m) => m[1]);

mkdirSync(generatedDir, { recursive: true });
writeFileSync(preloadOut, `${JSON.stringify({ scripts, styles }, null, 2)}\n`);
console.log(
  `build-demo: wrote ${scripts.length} script(s) and ${styles.length} stylesheet(s) to src/generated/demo-preload.json`,
);
