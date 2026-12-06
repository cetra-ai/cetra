import { cpSync, existsSync, readdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const scriptsDir = dirname(fileURLToPath(import.meta.url));
const websiteDir = resolve(scriptsDir, "..");
const srcDir = resolve(websiteDir, "../web/dist-demo");
const dstDir = resolve(websiteDir, "dist/demo");
const astroAssetsDir = resolve(websiteDir, "dist/_astro");

if (!existsSync(srcDir)) {
  throw new Error(`copy-demo: missing ${srcDir}; run pnpm run gen:demo first`);
}

rmSync(dstDir, { recursive: true, force: true });
cpSync(srcDir, dstDir, {
  recursive: true,
  filter: (source) => !source.endsWith("/mockServiceWorker.js"),
});

// Inject the site's exact `/_astro/*.woff2` @font-face rules directly into `embed-trace.html` so
// the Hero iframe reuses the parent's cached Inter Variable & JetBrains Mono Variable files on
// frame 0 with zero JS race and zero duplicate font downloads.
if (existsSync(astroAssetsDir)) {
  const astroFiles = readdirSync(astroAssetsDir);
  const interLatin = astroFiles.find((f) => /^inter-latin-wght-normal\.[^.]+\.woff2$/.test(f));
  const monoLatin = astroFiles.find((f) =>
    /^jetbrains-mono-latin-wght-normal\.[^.]+\.woff2$/.test(f),
  );
  const fontRules = [
    interLatin
      ? `@font-face{font-family:"Inter Variable";font-style:normal;font-display:swap;font-weight:100 900;src:url("/_astro/${interLatin}") format("woff2-variations");}`
      : "",
    monoLatin
      ? `@font-face{font-family:"JetBrains Mono Variable";font-style:normal;font-display:swap;font-weight:100 800;src:url("/_astro/${monoLatin}") format("woff2-variations");}`
      : "",
  ]
    .filter(Boolean)
    .join("");

  const embedTracePath = resolve(dstDir, "embed-trace.html");
  if (fontRules && existsSync(embedTracePath)) {
    const html = readFileSync(embedTracePath, "utf8");
    const fontStyle = `<style id="cetra-inherited-fonts">${fontRules}</style>`;
    writeFileSync(embedTracePath, html.replace("</head>", `${fontStyle}</head>`));
  }
}

console.log(`copy-demo: copied web/dist-demo -> website/dist/demo (without mockServiceWorker.js)`);
