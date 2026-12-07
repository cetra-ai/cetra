// Renders public/og.png, public/og/*.png (1200x630), public/favicon-48x48.png, and public/apple-touch-icon.png.
// Usage: pnpm --dir website exec node scripts/og-image.mjs [--icons-only | --only <filter>]
// Needs Chromium: `pnpm --dir website exec playwright install chromium` once.
import { mkdirSync, readFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { chromium } from "playwright";
import {
  findResult,
  formatEntry,
  lead,
  loadBenchmarks,
} from "../src/marketing/data/benchmarks.mjs";
import { loadBlogPosts } from "../src/marketing/data/blog.mjs";
import { COMPETITORS, loadProduct } from "../src/marketing/data/compare.mjs";
import { editorialFor } from "../src/marketing/data/compare-editorial.mjs";
import { loadIntegrations, MIGRATING_GROUP } from "../src/marketing/data/integrations.mjs";
import { formatMoney, formatUnits, PLANS } from "../src/marketing/data/pricing.mjs";

const SITE = dirname(dirname(fileURLToPath(import.meta.url)));

// Chromium blocks file:// fonts in a setContent page, so the fonts are inlined as data URIs.
const font = (family, file, weight) => {
  const data = readFileSync(join(SITE, "node_modules", file)).toString("base64");
  return `@font-face { font-family: "${family}"; src: url(data:font/woff2;base64,${data}) format("woff2"); font-weight: ${weight}; }`;
};
const FONTS = [
  font(
    "Space Grotesk",
    "@fontsource-variable/space-grotesk/files/space-grotesk-latin-wght-normal.woff2",
    "300 700",
  ),
  font(
    "JetBrains Mono",
    "@fontsource-variable/jetbrains-mono/files/jetbrains-mono-latin-wght-normal.woff2",
    "100 800",
  ),
].join("\n");

const rawLogo = readFileSync(join(SITE, "src/marketing/assets/cetra-logo-on-dark.svg"), "utf8");
const logo = rawLogo.replace("<svg ", '<svg style="height:52px;width:auto" ');
if (logo === rawLogo) throw Error("logo SVG did not match");

const b = loadBenchmarks();
const ingestResult = findResult(b, "ingest-rate");
const ingest = lead(ingestResult);
if (!ingest) throw Error("og-image: missing ingest lead");
const ingestLead = Math.floor(ingest.ratio);
const ingestRate = formatEntry(ingestResult.values.cetra, ingestResult.unit);
const idleRam = formatEntry(findResult(b, "idle-memory").values.cetra, "MiB");
const searchMs = formatEntry(findResult(b, "search-phrase").values.cetra, "ms");
const diskSize = formatEntry(findResult(b, "disk").values.cetra, "MiB");
const integrationCount = loadIntegrations(
  join(SITE, "src/content/docs/docs/integrations/index.mdx"),
).filter((i) => i.group !== MIGRATING_GROUP).length;

/** @type {readonly { file: string, eyebrow: string, title: string, tagline: string, domain: string }[]} */
const CARDS = [
  {
    file: "public/og.png",
    eyebrow: "OPEN-SOURCE · MIT CORE · SINGLE RUST BINARY",
    title: "Open-source LLM observability.",
    tagline: `${ingestRate} ingest · ${idleRam} RAM · One binary or cetra Cloud.`,
    domain: "cetra.sh",
  },
  {
    file: "public/og/benchmarks.png",
    eyebrow: "BENCHMARKS · 1 MILLION SPANS",
    title: `One binary, ${ingestLead}× the ingest.`,
    tagline: `${searchMs} search · ${diskSize} disk · ${idleRam} RAM · Reproducible on GitHub.`,
    domain: "cetra.sh/benchmarks",
  },
  {
    file: "public/og/pricing.png",
    eyebrow: "PRICING",
    title: "Free to start. Free to self-host.",
    tagline: `${formatUnits(PLANS[0].includedUnits)} free units/mo on Cloud · Paid from ${formatMoney(PLANS[1].priceMonthly)}/mo · MIT self-hosted with no limits.`,
    domain: "cetra.sh/pricing",
  },
  {
    file: "public/og/self-hosting.png",
    eyebrow: "SELF-HOSTING",
    title: "One binary on one machine.",
    tagline: "No ClickHouse, Postgres, Redis or MinIO. Binary, Docker or Helm.",
    domain: "cetra.sh/self-hosting",
  },
  {
    file: "public/og/security.png",
    eyebrow: "SECURITY",
    title: "Your data, where you decide.",
    tagline: "Self-hosted or EU/US Cloud · OIDC & SAML SSO · SCIM · Audit log.",
    domain: "cetra.sh/security",
  },
  {
    file: "public/og/integrations.png",
    eyebrow: "INTEGRATIONS",
    title: "Works with your stack.",
    tagline: `${integrationCount} integrations over OpenTelemetry HTTP and gRPC.`,
    domain: "cetra.sh/integrations",
  },
  {
    file: "public/og/docs.png",
    eyebrow: "DOCUMENTATION",
    title: "cetra documentation.",
    tagline: "Quickstart, OpenTelemetry integrations, evaluation, SQL analytics and self-hosting.",
    domain: "cetra.sh/docs",
  },
  {
    file: "public/og/contact.png",
    eyebrow: "CONTACT",
    title: "Talk to the cetra team.",
    tagline:
      "Self-hosted commercial licences, Cloud Enterprise, volume pricing and security reviews.",
    domain: "cetra.sh/contact",
  },
  {
    file: "public/og/compare.png",
    eyebrow: "COMPARE · 9 ALTERNATIVES",
    title: "How cetra compares.",
    tagline: "One Rust binary vs Langfuse, Phoenix, LangSmith, Braintrust, Laminar and more.",
    domain: "cetra.sh/compare",
  },
  ...COMPETITORS.map((slug) => {
    const product = loadProduct(slug);
    const editorial = editorialFor(slug);
    return {
      file: `public/og/compare-${slug}.png`,
      eyebrow: editorial.eyebrow.toUpperCase(),
      title: `cetra vs ${product.name}.`,
      tagline: editorial.ogTagline,
      domain: `cetra.sh/compare/${slug}`,
    };
  }),
  {
    file: "public/og/blog.png",
    eyebrow: "ENGINEERING BLOG",
    title: "Engineering notes from cetra.",
    tagline:
      "Reproducible benchmarks, Rust columnar storage, coding-agent spend and OpenTelemetry.",
    domain: "cetra.sh/blog",
  },
  ...loadBlogPosts().map((post) => ({
    file: `public/og/blog-${post.slug}.png`,
    eyebrow: `BLOG · ${post.category.toUpperCase()}`,
    title: post.title,
    tagline: post.ogTagline,
    domain: `cetra.sh/blog/${post.slug}`,
  })),
  {
    file: "public/og/solution-ai-agents.png",
    eyebrow: "SOLUTION · AI AGENTS",
    title: "Production AI agent observability.",
    tagline: "Trace multi-step tool calls, sessions and per-feature LLM spend in one binary.",
    domain: "cetra.sh/ai-agents",
  },
  {
    file: "public/og/solution-coding-agents.png",
    eyebrow: "SOLUTION · CODING AGENTS",
    title: "Coding-agent cost & trace tracking.",
    tagline: "Track Claude Code, Codex CLI, Gemini CLI and Copilot spend across your team.",
    domain: "cetra.sh/coding-agents",
  },
  {
    file: "public/og/solution-opentelemetry.png",
    eyebrow: "SOLUTION · OPENTELEMETRY",
    title: "OpenTelemetry-native LLM tracing.",
    tagline: "OTLP over HTTP & gRPC. GenAI, OpenInference and OpenLLMetry with zero lock-in.",
    domain: "cetra.sh/opentelemetry",
  },
  {
    file: "public/og/solution-llm-evaluation.png",
    eyebrow: "SOLUTION · EVALUATION",
    title: "Online LLM judges & experiments.",
    tagline: "Score live traffic with spend caps, cluster issues, test prompts and gate CI.",
    domain: "cetra.sh/llm-evaluation",
  },
  {
    file: "public/og/solution-mcp-server.png",
    eyebrow: "SOLUTION · MCP SERVER",
    title: "Debug production traces over MCP.",
    tagline: "Read-only Streamable HTTP MCP with SQL, trace search and issues for coding agents.",
    domain: "cetra.sh/mcp-server",
  },
];

function escapeHtml(text) {
  return text.replaceAll("&", "&amp;").replaceAll("<", "&lt;").replaceAll(">", "&gt;");
}

function renderCard({ eyebrow, title, tagline, domain }) {
  const h1Size = title.length > 68 ? 44 : title.length > 48 ? 52 : 66;
  return `<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8" />
<style>
${FONTS}
html, body {
  margin: 0;
  width: 1200px;
  height: 630px;
  background-color: #141414;
  background-image: radial-gradient(60% 65% at 88% 12%, rgba(45, 212, 191, 0.14), transparent 72%);
}
body {
  display: flex;
  flex-direction: column;
  justify-content: space-between;
  padding: 68px 80px;
  box-sizing: border-box;
}
.eyebrow {
  font: 500 18px/1.2 "JetBrains Mono";
  letter-spacing: 0.1em;
  color: #2dd4bf;
  margin: 0 0 18px;
}
h1 {
  font: 600 ${h1Size}px/1.05 "Space Grotesk";
  letter-spacing: -0.03em;
  color: #f5f5f4;
  margin: 0;
  max-width: 1020px;
}
.tagline {
  font: 400 28px/1.35 "Space Grotesk";
  color: #a8a29e;
  margin: 22px 0 0;
  max-width: 1020px;
}
.domain {
  font: 500 22px "JetBrains Mono";
  color: #2dd4bf;
  margin: 0;
}
svg { align-self: flex-start; }
</style>
</head>
<body>
${logo}
<div>
<p class="eyebrow">${escapeHtml(eyebrow)}</p>
<h1>${escapeHtml(title)}</h1>
<p class="tagline">${escapeHtml(tagline)}</p>
</div>
<p class="domain">${escapeHtml(domain)}</p>
</body>
</html>`;
}

const iconsOnly = process.argv.includes("--icons-only");
const onlyIdx = process.argv.indexOf("--only");
const onlyEq = process.argv.find((arg) => arg.startsWith("--only="));
const onlyFilter = onlyEq
  ? onlyEq.slice("--only=".length)
  : onlyIdx >= 0
    ? process.argv[onlyIdx + 1]
    : undefined;
if ((onlyIdx >= 0 || onlyEq !== undefined) && !onlyFilter) {
  throw Error("og-image: --only requires a non-empty filter");
}
const browser = await chromium.launch();
const faviconSvg = readFileSync(join(SITE, "public/favicon.svg"), "utf8");
const faviconDataUri = `data:image/svg+xml;base64,${Buffer.from(faviconSvg).toString("base64")}`;

const ICONS = [
  { file: "public/favicon-48x48.png", size: 48, background: "transparent", omitBackground: true },
  { file: "public/apple-touch-icon.png", size: 180, background: "#0f766e", omitBackground: false },
];

function renderIcon(size, background) {
  return `<!doctype html>
<html>
<head><meta charset="utf-8" /><style>
html, body { margin: 0; width: ${size}px; height: ${size}px; background: ${background}; }
img { display: block; width: ${size}px; height: ${size}px; }
</style></head>
<body><img src="${faviconDataUri}" width="${size}" height="${size}" alt="" /></body>
</html>`;
}

try {
  if (!iconsOnly) {
    const selectedCards = onlyFilter
      ? CARDS.filter((card) => card.file.includes(onlyFilter))
      : CARDS;
    if (onlyFilter && selectedCards.length === 0) {
      throw Error(`og-image: no cards matched --only ${onlyFilter}`);
    }
    const page = await browser.newPage({
      viewport: { width: 1200, height: 630 },
      deviceScaleFactor: 1,
    });
    for (const card of selectedCards) {
      const outPath = join(SITE, card.file);
      mkdirSync(dirname(outPath), { recursive: true });
      await page.setContent(renderCard(card));
      const headingFaces = await page.evaluate(
        async () => (await document.fonts.load('600 66px "Space Grotesk"')).length,
      );
      if (headingFaces === 0) throw Error("Space Grotesk font did not load");
      const monoFaces = await page.evaluate(
        async () => (await document.fonts.load('500 22px "JetBrains Mono"')).length,
      );
      if (monoFaces === 0) throw Error("JetBrains Mono font did not load");
      await page.screenshot({ path: outPath, type: "png" });
      console.log(`wrote ${card.file}`);
    }
    await page.close();
  }

  if (!onlyFilter) {
    for (const icon of ICONS) {
      const page = await browser.newPage({
        viewport: { width: icon.size, height: icon.size },
        deviceScaleFactor: 1,
      });
      await page.setContent(renderIcon(icon.size, icon.background));
      const outPath = join(SITE, icon.file);
      await page.screenshot({ path: outPath, type: "png", omitBackground: icon.omitBackground });
      await page.close();
      console.log(`wrote ${icon.file}`);
    }
  }
} finally {
  await browser.close();
}
