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

// Inject the site's exact `/_astro/*.woff2` @font-face rules directly into all demo HTML entries
// (`embed-trace.html`, `embed.html`, and `index.html`) right before `</head>` so every same-origin
// preview reuses the parent's cached Inter Variable & JetBrains Mono Variable files on frame 0
// with zero JS race and zero duplicate font downloads.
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

  if (fontRules) {
    const fontStyle = `<style id="cetra-inherited-fonts">${fontRules}</style>`;
    for (const file of ["embed-trace.html", "embed.html", "index.html"]) {
      const targetPath = resolve(dstDir, file);
      if (existsSync(targetPath)) {
        const html = readFileSync(targetPath, "utf8");
        writeFileSync(targetPath, html.replace("</head>", `${fontStyle}</head>`));
      }
    }
  }
}

console.log(`copy-demo: copied web/dist-demo -> website/dist/demo (without mockServiceWorker.js)`);
