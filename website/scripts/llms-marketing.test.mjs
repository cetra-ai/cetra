import assert from "node:assert/strict";
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { describe, it } from "node:test";
import { findResult, formatEntry, loadBenchmarks } from "../src/marketing/data/benchmarks.mjs";
import { loadBlogPosts } from "../src/marketing/data/blog.mjs";
import { COMPETITORS, loadProduct, textProblems } from "../src/marketing/data/compare.mjs";
import { editorialFor } from "../src/marketing/data/compare-editorial.mjs";
import { loadIntegrations, MIGRATING_GROUP } from "../src/marketing/data/integrations.mjs";
import {
  OVERAGE_PER_100K,
  PLANS,
  SELF_HOSTED,
  TEAMS_ADDON,
} from "../src/marketing/data/pricing.mjs";
import {
  appendOrReplace,
  buildLlmsFullBlock,
  buildLlmsIndexBlock,
  MARKER,
  main,
} from "./llms-marketing.mjs";

function extractUrls(text) {
  return new Set(text.match(/https:\/\/[^\s),`"]+/g) ?? []);
}

function liveData() {
  return {
    benchmarks: loadBenchmarks(),
    plans: PLANS,
    teamsAddon: TEAMS_ADDON,
    selfHosted: SELF_HOSTED,
    overagePer100k: OVERAGE_PER_100K,
    integrationCount: loadIntegrations().filter((i) => i.group !== MIGRATING_GROUP).length,
    comparisons: COMPETITORS.map((slug) => ({
      slug,
      name: loadProduct(slug).name,
      hubSummary: editorialFor(slug).hubSummary,
    })),
    posts: loadBlogPosts(),
  };
}

describe("appendOrReplace", () => {
  it("appends cleanly when the marker is absent", () => {
    const out = appendOrReplace("# Docs\n\nIntro.\n", "## Marketing\n\nSummary.");
    assert.equal(out, `# Docs\n\nIntro.\n\n${MARKER}\n\n## Marketing\n\nSummary.\n`);
  });

  it("replaces an existing marked block idempotently on repeated calls", () => {
    const original = "# Docs\n\nIntro.\n";
    const first = appendOrReplace(original, "## Marketing\n\nFirst.");
    const second = appendOrReplace(first, "## Marketing\n\nFirst.");
    assert.equal(second, first);

    const updated = appendOrReplace(second, "## Marketing\n\nUpdated.");
    assert.equal(updated, `# Docs\n\nIntro.\n\n${MARKER}\n\n## Marketing\n\nUpdated.\n`);
    assert.equal(updated.split(MARKER).length - 1, 1);
  });

  it("handles empty content cleanly", () => {
    assert.equal(appendOrReplace("", "## Summary\n"), `${MARKER}\n\n## Summary\n`);
  });
});

describe("buildLlmsIndexBlock", () => {
  const data = liveData();
  const block = buildLlmsIndexBlock(data);

  it("includes links to all core marketing pages and 80 integrations", () => {
    for (const route of [
      "/pricing/",
      "/benchmarks/",
      "/self-hosting/",
      "/security/",
      "/integrations/",
      "/compare/",
      "/contact/",
      "/ai-agents/",
      "/coding-agents/",
      "/opentelemetry/",
      "/llm-evaluation/",
      "/mcp-server/",
    ]) {
      assert.match(block, new RegExp(route));
    }
    assert.equal(data.integrationCount, 80);
    assert.match(block, /\b80 integrations\b/);
    for (const c of data.comparisons) {
      assert.ok(block.includes(c.name), `missing competitor name ${c.name}`);
    }
    assert.ok(extractUrls(block).has("https://cetra.sh/blog/"));
  });

  it("has zero banned marketing words and keeps cetra lowercase", () => {
    assert.deepEqual(textProblems("llms-index", block), []);
  });
});

describe("buildLlmsFullBlock", () => {
  const data = liveData();
  const block = buildLlmsFullBlock(data);

  it("includes all Cloud plans, Teams add-on, and self-hosted MIT details", () => {
    for (const term of [
      "Free",
      "Starter",
      "Pro",
      "Teams add-on",
      "MIT core",
      "$0",
      "$30",
      "$150",
      "$300",
    ]) {
      assert.ok(block.includes(term), `missing ${term}`);
    }
    assert.ok(block.includes(SELF_HOSTED.licence.name));
    assert.ok(block.includes(SELF_HOSTED.licence.support));
  });

  it("includes headline benchmark medians and metadata from loadBenchmarks()", () => {
    assert.ok(block.includes(data.benchmarks.date));
    assert.ok(block.includes(data.benchmarks.machine));
    assert.ok(block.includes(data.benchmarks.reproduce));
    for (const id of data.benchmarks.headline) {
      const result = findResult(data.benchmarks, id);
      const cetraFormatted = formatEntry(result.values.cetra, result.unit);
      assert.ok(block.includes(result.label), `missing label ${result.label}`);
      assert.ok(block.includes(cetraFormatted), `missing value ${cetraFormatted}`);
    }
  });

  it("includes confirmed sub-processors, DPA availability, contact URL, and security.txt disclosure", () => {
    for (const term of [
      "Hetzner",
      "OVH",
      "Cloudflare",
      "Stripe",
      "Data Processing Agreement (DPA)",
      "https://cetra.sh/contact/",
      "security@cetra.sh",
      "/.well-known/security.txt",
    ]) {
      assert.ok(block.includes(term), `missing ${term}`);
    }
  });

  it("includes all 9 competitor comparison entries", () => {
    assert.ok(block.includes("### Comparisons (https://cetra.sh/compare/)"));
    for (const slug of COMPETITORS) {
      const product = loadProduct(slug);
      assert.ok(
        block.includes(`https://cetra.sh/compare/${slug}/`),
        `missing https://cetra.sh/compare/${slug}/`,
      );
      assert.ok(block.includes(`cetra vs ${product.name}`), `missing cetra vs ${product.name}`);
    }
  });

  it("includes all 4 blog post entries", () => {
    assert.ok(block.includes("### Blog (https://cetra.sh/blog/)"));
    for (const post of data.posts) {
      assert.ok(
        block.includes(`https://cetra.sh/blog/${post.slug}/`),
        `missing https://cetra.sh/blog/${post.slug}/`,
      );
      assert.ok(block.includes(post.title), `missing blog title ${post.title}`);
    }
  });

  it("includes all 5 solution page entries", () => {
    assert.ok(block.includes("### Solutions"));
    for (const slug of [
      "ai-agents",
      "coding-agents",
      "opentelemetry",
      "llm-evaluation",
      "mcp-server",
    ]) {
      assert.ok(block.includes(`https://cetra.sh/${slug}/`), `missing https://cetra.sh/${slug}/`);
    }
  });

  it("has zero banned marketing words and keeps cetra lowercase", () => {
    assert.deepEqual(textProblems("llms-full", block), []);
  });
});

describe("main", () => {
  it("exits 1 when dist/llms.txt or dist/llms-full.txt is missing", () => {
    const dir = mkdtempSync(join(tmpdir(), "llms-missing-"));
    try {
      writeFileSync(join(dir, "llms.txt"), "# cetra\n");
      assert.equal(main(dir), 1);
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });

  it("updates llms.txt and llms-full.txt in place while leaving llms-small.txt untouched", () => {
    const dir = mkdtempSync(join(tmpdir(), "llms-ok-"));
    try {
      const smallInitial = "# cetra\n\n## Abridged\n";
      writeFileSync(join(dir, "llms.txt"), "# cetra\n");
      writeFileSync(join(dir, "llms-full.txt"), "# cetra full\n");
      writeFileSync(join(dir, "llms-small.txt"), smallInitial);

      assert.equal(main(dir), 0);

      const indexOut = readFileSync(join(dir, "llms.txt"), "utf8");
      const fullOut = readFileSync(join(dir, "llms-full.txt"), "utf8");
      const smallOut = readFileSync(join(dir, "llms-small.txt"), "utf8");

      const indexUrls = extractUrls(indexOut);
      const fullUrls = extractUrls(fullOut);
      assert.ok(indexOut.includes(MARKER));
      assert.ok(fullOut.includes(MARKER));
      assert.ok(indexUrls.has("https://cetra.sh/compare/"));
      assert.ok(indexUrls.has("https://cetra.sh/blog/"));
      for (const slug of [
        "ai-agents",
        "coding-agents",
        "opentelemetry",
        "llm-evaluation",
        "mcp-server",
      ]) {
        assert.ok(indexUrls.has(`https://cetra.sh/${slug}/`));
        assert.ok(fullUrls.has(`https://cetra.sh/${slug}/`));
      }
      for (const slug of COMPETITORS) {
        assert.ok(fullUrls.has(`https://cetra.sh/compare/${slug}/`));
      }
      for (const post of loadBlogPosts()) {
        assert.ok(fullUrls.has(`https://cetra.sh/blog/${post.slug}/`));
      }
      assert.equal(smallOut, smallInitial);

      // Re-running is idempotent.
      assert.equal(main(dir), 0);
      assert.equal(readFileSync(join(dir, "llms.txt"), "utf8"), indexOut);
      assert.equal(readFileSync(join(dir, "llms-full.txt"), "utf8"), fullOut);
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });
});
