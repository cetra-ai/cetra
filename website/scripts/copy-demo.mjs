import { cpSync, existsSync, rmSync } from "node:fs";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const scriptsDir = dirname(fileURLToPath(import.meta.url));
const websiteDir = resolve(scriptsDir, "..");
const srcDir = resolve(websiteDir, "../web/dist-demo");
const dstDir = resolve(websiteDir, "dist/demo");

if (!existsSync(srcDir)) {
  throw new Error(`copy-demo: missing ${srcDir}; run pnpm run gen:demo first`);
}

rmSync(dstDir, { recursive: true, force: true });
cpSync(srcDir, dstDir, {
  recursive: true,
  filter: (source) => !source.endsWith("/mockServiceWorker.js"),
});
console.log(`copy-demo: copied web/dist-demo -> website/dist/demo (without mockServiceWorker.js)`);
