import assert from "node:assert/strict";
import { test } from "node:test";
import {
  buildRssXml,
  escapeXml,
  estimateReadingMinutes,
  listBlogSlugs,
  loadBlogPosts,
  parseFrontmatter,
  stripFencedCode,
  stripMarkdownCode,
  validateBlogPost,
} from "./blog.mjs";

const makeValidPost = (overrides = {}) => ({
  slug: "test-post",
  title: "Valid post title",
  description: "Concise one-sentence summary of the article.",
  date: "2026-12-05",
  category: "Engineering",
  author: "cetra team",
  ogTagline: "Concise social card tagline.",
  body: "## Section one\n\nSome prose with cetra in lowercase.\n\n### Subsection\n\nMore prose.\n",
  readingMinutes: 4,
  ...overrides,
});

test("loadBlogPosts loads all 4 launch articles sorted deterministically and all validate", () => {
  const slugs = listBlogSlugs();
  assert.deepEqual(slugs, [
    "1m-span-llm-observability-benchmark",
    "opentelemetry-genai-openinference-openllmetry-guide",
    "replacing-seven-containers-with-one-rust-binary",
    "tracking-coding-agent-spend-across-engineering-teams",
  ]);

  const posts = loadBlogPosts();
  assert.equal(posts.length, 4);
  assert.deepEqual(
    posts.map((p) => p.slug),
    [
      "1m-span-llm-observability-benchmark",
      "replacing-seven-containers-with-one-rust-binary",
      "tracking-coding-agent-spend-across-engineering-teams",
      "opentelemetry-genai-openinference-openllmetry-guide",
    ],
  );

  for (const post of posts) {
    assert.deepEqual(validateBlogPost(post), [], post.slug);
    assert.ok(post.readingMinutes >= 3, `${post.slug} readingMinutes=${post.readingMinutes}`);
  }
});

test("parseFrontmatter handles colons in quoted strings, CRLF, BOM, and escaped quotes", () => {
  const raw =
    "\uFEFF---\r\ntitle: \"OTLP: part 1 \\\"quoted\\\" \\\\ path\"\r\ndescription: 'It''s a test: with colons'\r\ndate: 2026-12-05 # comment\r\n---\r\n\r\n## Heading\r\n\r\nBody text.\r\n";
  const { data, body } = parseFrontmatter(raw);
  assert.equal(data.title, 'OTLP: part 1 "quoted" \\ path');
  assert.equal(data.description, "It's a test: with colons");
  assert.equal(data.date, "2026-12-05");
  assert.equal(body, "## Heading\n\nBody text.\n");
});

test("parseFrontmatter throws on missing or unclosed delimiters", () => {
  assert.throws(() => parseFrontmatter("title: missing\n---\nbody"), /Missing opening/);
  assert.throws(() => parseFrontmatter("---\ntitle: unclosed\nbody"), /Unclosed frontmatter/);
});

test("stripMarkdownCode replaces fences and inline spans with spaces without merging words", () => {
  const md = "foo`bar`baz\n```bash\n# comment\npowerful Cetra on-prem\n```\nend`x`done";
  const stripped = stripMarkdownCode(md);
  assert.equal(stripped, "foo baz\n \nend done");
  assert.ok(!stripped.includes("foobaz"));
  assert.ok(!stripped.includes("enddone"));
  assert.ok(!stripped.includes("powerful"));
});

test("comments inside bash or python fences do not trigger # H1 errors in validateBlogPost", () => {
  const post = makeValidPost({
    body: "## Setup\n\n```bash\n# 1. Install cetra\necho ok\n```\n\n```python\n# Run query\nprint('ok')\n```\n",
  });
  assert.deepEqual(validateBlogPost(post), []);
  assert.ok(!stripFencedCode(post.body).includes("# 1. Install"));
});

test("validateBlogPost catches banned words, capitalization, on-prem, headings, lengths, dates and category", () => {
  assert.ok(
    validateBlogPost(makeValidPost({ body: "## Intro\n\nA powerful feature.\n" })).some((p) =>
      p.includes("banned word powerful"),
    ),
  );
  assert.ok(
    validateBlogPost(makeValidPost({ body: "## Intro\n\nSimply use it.\n" })).some((p) =>
      p.includes("banned word simply"),
    ),
  );
  assert.ok(
    validateBlogPost(makeValidPost({ body: "## Intro\n\nCetra runs fast.\n" })).some((p) =>
      p.includes("write cetra in lower case"),
    ),
  );
  assert.ok(
    validateBlogPost(makeValidPost({ body: "## Intro\n\nDeploy on-prem today.\n" })).some((p) =>
      p.includes("write self-hosted"),
    ),
  );
  assert.ok(
    validateBlogPost(makeValidPost({ body: "# Top heading\n\nBody.\n" })).some((p) =>
      p.includes("# H1 headings are not allowed"),
    ),
  );
  assert.ok(
    validateBlogPost(makeValidPost({ body: "### Skipped from h1\n\nBody.\n" })).some((p) =>
      p.includes("skipped from h1 to h3"),
    ),
  );
  assert.ok(
    validateBlogPost(makeValidPost({ body: "## Ok\n\n#### Skipped\n" })).some((p) =>
      p.includes("skipped from h2 to h4"),
    ),
  );
  assert.ok(
    validateBlogPost(makeValidPost({ title: "a".repeat(91) })).some((p) =>
      p.includes("limit is 90"),
    ),
  );
  assert.ok(
    validateBlogPost(makeValidPost({ description: "a".repeat(161) })).some((p) =>
      p.includes("limit is 160"),
    ),
  );
  assert.ok(
    validateBlogPost(makeValidPost({ ogTagline: "a".repeat(121) })).some((p) =>
      p.includes("limit is 120"),
    ),
  );
  assert.ok(
    validateBlogPost(makeValidPost({ date: "2026-02-30" })).some((p) =>
      p.includes("valid YYYY-MM-DD"),
    ),
  );
  assert.ok(
    validateBlogPost(makeValidPost({ category: "Product" })).some((p) =>
      p.includes("category: must be one of"),
    ),
  );
});

test("estimateReadingMinutes enforces minimum 1 and scales around 220 wpm", () => {
  assert.equal(estimateReadingMinutes("short"), 1);
  assert.equal(estimateReadingMinutes(Array(660).fill("word").join(" ")), 3);
});

test("buildRssXml emits valid RSS 2.0 XML, escapes entities, avoids //rss.xml and handles empty posts", () => {
  const posts = loadBlogPosts();
  const xml = buildRssXml(posts, "https://cetra.sh/");

  assert.ok(xml.startsWith('<?xml version="1.0" encoding="UTF-8"?>'));
  assert.ok(xml.includes('<rss version="2.0" xmlns:atom="http://www.w3.org/2005/Atom">'));
  assert.ok(xml.includes("<title>cetra blog</title>"));
  assert.ok(xml.includes("<link>https://cetra.sh/blog/</link>"));
  assert.ok(
    xml.includes(
      '<atom:link href="https://cetra.sh/rss.xml" rel="self" type="application/rss+xml" />',
    ),
  );
  assert.ok(!xml.includes("//rss.xml"));
  assert.ok(
    xml.includes(
      `<lastBuildDate>${new Date("2026-12-05T00:00:00Z").toUTCString()}</lastBuildDate>`,
    ),
  );

  for (const post of posts) {
    assert.ok(
      xml.includes(`<link>https://cetra.sh/blog/${post.slug}/</link>`),
      `missing link for ${post.slug}`,
    );
    assert.ok(xml.includes(`<guid isPermaLink="true">https://cetra.sh/blog/${post.slug}/</guid>`));
    assert.ok(
      xml.includes(`<pubDate>${new Date(`${post.date}T00:00:00Z`).toUTCString()}</pubDate>`),
    );
  }

  const escapedXml = buildRssXml([
    makeValidPost({
      title: "A < B & C > \"D\" 'E'",
      description: "Desc with & and <tags>",
    }),
  ]);
  assert.ok(escapedXml.includes("A &lt; B &amp; C &gt; &quot;D&quot; &apos;E&apos;"));
  assert.ok(escapedXml.includes("Desc with &amp; and &lt;tags&gt;"));
  assert.equal(escapeXml("&<>\"'"), "&amp;&lt;&gt;&quot;&apos;");

  const emptyXml = buildRssXml([], "https://cetra.sh");
  assert.ok(!emptyXml.includes("<lastBuildDate>"));
  assert.ok(!emptyXml.includes("<item>"));
  assert.ok(emptyXml.includes("<channel>"));
});
