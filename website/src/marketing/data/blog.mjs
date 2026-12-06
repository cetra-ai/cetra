import { existsSync, readdirSync, readFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { SITE_URL } from "../site.ts";
import { textProblems } from "./compare.mjs";

const ON_PREM = /\bon-prem(ise)?\b/i;

/**
 * Resolves `src/content/blog/` reliably in BOTH direct Node runs (from repo root or website/)
 * and Vite-bundled Astro chunks (where `import.meta.url` points into `.astro/` or `dist/chunks/`).
 * @param {string} [dir]
 * @returns {string}
 */
export function resolveBlogDir(dir = undefined) {
  if (dir) return dir;
  const fromModule = join(dirname(fileURLToPath(import.meta.url)), "../../content/blog");
  if (existsSync(fromModule)) return fromModule;
  return join(process.cwd(), "src/content/blog");
}

/**
 * @typedef {{
 *   slug: string,
 *   title: string,
 *   description: string,
 *   date: string,
 *   category: "Benchmarks" | "Architecture" | "Engineering" | "OpenTelemetry",
 *   author: string,
 *   ogTagline: string,
 *   body: string,
 *   readingMinutes: number,
 * }} BlogPostMeta
 */

export const BLOG_CATEGORIES = ["Benchmarks", "Architecture", "Engineering", "OpenTelemetry"];

/** @param {string} [dir] @returns {string[]} */
export function listBlogSlugs(dir = undefined) {
  const blogDir = resolveBlogDir(dir);
  return readdirSync(blogDir)
    .filter((file) => file.endsWith(".md"))
    .map((file) => file.slice(0, -3))
    .sort();
}

/**
 * Unquotes a flat YAML string value, handling double-quoted (`\"`, `\\`), single-quoted (`''`),
 * and unquoted values with optional trailing `# comment`.
 * @param {string} raw
 * @returns {string}
 */
function parseYamlStringValue(raw) {
  const val = raw.trim();
  if (val.startsWith('"')) {
    let out = "";
    let closed = false;
    for (let i = 1; i < val.length; i++) {
      const ch = val[i];
      if (ch === "\\" && i + 1 < val.length) {
        const next = val[i + 1];
        out += next === "n" ? "\n" : next === "t" ? "\t" : next === "r" ? "\r" : next;
        i++;
      } else if (ch === '"') {
        closed = true;
        break;
      } else {
        out += ch;
      }
    }
    if (!closed) throw new Error("Unclosed double-quoted frontmatter value");
    return out;
  }
  if (val.startsWith("'")) {
    let out = "";
    let closed = false;
    for (let i = 1; i < val.length; i++) {
      if (val[i] === "'" && val[i + 1] === "'") {
        out += "'";
        i++;
      } else if (val[i] === "'") {
        closed = true;
        break;
      } else {
        out += val[i];
      }
    }
    if (!closed) throw new Error("Unclosed single-quoted frontmatter value");
    return out;
  }
  return val.replace(/\s+#.*$/, "").trim();
}

/**
 * Parses simple flat YAML frontmatter (`--- ... ---`) + Markdown body without extra npm deps.
 * Handles optional UTF-8 BOM, CRLF/LF, splitting on the first `:` (`indexOf(":")`), and
 * unquoting double-quoted (`\"`, `\\`) and single-quoted (`''`) string values.
 * Throws an Error if frontmatter delimiters are missing or unclosed.
 * @param {string} raw
 * @returns {{ data: Record<string, string>, body: string }}
 */
export function parseFrontmatter(raw) {
  const normalized = (raw.startsWith("\uFEFF") ? raw.slice(1) : raw).replace(/\r\n/g, "\n");
  const lines = normalized.split("\n");
  if (lines[0]?.trim() !== "---") {
    throw new Error("Missing opening frontmatter delimiter");
  }
  const endIndex = lines.findIndex((line, idx) => idx > 0 && line.trim() === "---");
  if (endIndex === -1) {
    throw new Error("Unclosed frontmatter delimiter");
  }

  /** @type {Record<string, string>} */
  const data = {};
  for (const line of lines.slice(1, endIndex)) {
    const trimmed = line.trim();
    if (trimmed === "" || trimmed.startsWith("#")) continue;
    const colonIndex = line.indexOf(":");
    if (colonIndex === -1) {
      throw new Error(`Invalid frontmatter line: ${line}`);
    }
    const key = line.slice(0, colonIndex).trim();
    const value = parseYamlStringValue(line.slice(colonIndex + 1));
    data[key] = value;
  }

  const body = lines
    .slice(endIndex + 1)
    .join("\n")
    .replace(/^\n+/, "");
  return { data, body };
}

/**
 * Strips line-start fenced code blocks (3+ backticks or `~~~`, up to 3 leading spaces),
 * replacing each removed block with `replacement` when non-empty.
 * @param {string} markdown
 * @param {string} replacement
 * @returns {string}
 */
function stripFences(markdown, replacement) {
  const lines = markdown.replace(/\r\n/g, "\n").split("\n");
  const out = [];
  let fenceChar = null;
  let fenceLen = 0;
  for (const line of lines) {
    if (fenceChar === null) {
      const open = /^ {0,3}(`{3,}|~{3,})/.exec(line);
      if (open) {
        const marker = open[1];
        const rest = line.slice(open[0].length);
        if (marker[0] !== "`" || !rest.includes("`")) {
          fenceChar = marker[0];
          fenceLen = marker.length;
          if (replacement !== "") out.push(replacement);
          continue;
        }
      }
      out.push(line);
    } else {
      const close = new RegExp(`^ {0,3}${fenceChar}{${fenceLen},}\\s*$`);
      if (close.test(line)) {
        fenceChar = null;
        fenceLen = 0;
      }
    }
  }
  return out.join("\n");
}

/**
 * Strips line-start fenced code blocks (3+ backticks or `~~~`, up to 3 leading spaces) and
 * single-/double-backtick inline code spans, replacing each with `" "` so adjacent words do not merge.
 * @param {string} markdown
 * @returns {string}
 */
export function stripMarkdownCode(markdown) {
  return stripFences(markdown, " ").replace(/(`+)([\s\S]*?)\1/g, " ");
}

/**
 * Strips only fenced code blocks (preserving inline code and markdown lines) before scanning headings.
 * @param {string} markdown
 * @returns {string}
 */
export function stripFencedCode(markdown) {
  return stripFences(markdown, "");
}

/** Estimates reading time in minutes (~220 wpm, minimum 1). @param {string} markdown @returns {number} */
export function estimateReadingMinutes(markdown) {
  const words = markdown.trim().split(/\s+/).filter(Boolean).length;
  return Math.max(1, Math.round(words / 220));
}

/** Loads all posts sorted newest-first (then by slug ascending for ties). @param {string} [dir] @returns {BlogPostMeta[]} */
export function loadBlogPosts(dir = undefined) {
  const blogDir = resolveBlogDir(dir);
  return listBlogSlugs(blogDir)
    .map((slug) => {
      const raw = readFileSync(join(blogDir, `${slug}.md`), "utf8");
      const { data, body } = parseFrontmatter(raw);
      return {
        slug,
        title: data.title ?? "",
        description: data.description ?? "",
        date: data.date ?? "",
        category: /** @type {BlogPostMeta["category"]} */ (data.category ?? ""),
        author: data.author ?? "",
        ogTagline: data.ogTagline ?? "",
        body,
        readingMinutes: estimateReadingMinutes(body),
      };
    })
    .sort((a, b) => b.date.localeCompare(a.date) || a.slug.localeCompare(b.slug));
}

/** @param {string} s */
function isValidCalendarDate(s) {
  if (typeof s !== "string" || !/^\d{4}-\d{2}-\d{2}$/.test(s)) return false;
  const d = new Date(`${s}T00:00:00Z`);
  return !Number.isNaN(d.getTime()) && d.toISOString().slice(0, 10) === s;
}

/**
 * Validates one post:
 * - required non-empty strings: title, description, date, category, author, ogTagline
 * - valid real calendar date YYYY-MM-DD
 * - category in BLOG_CATEGORIES
 * - `[...title].length <= 90`, `[...description].length <= 160`, `[...ogTagline].length <= 120`
 * - scans `stripFencedCode(body)` headings: zero `# H1` headings; heading levels starting from `prevLevel = 1` never skip (`level > prevLevel + 1`)
 * - `textProblems` (banned words, lowercase `cetra`) + `/\bon-prem(ise)?\b/i` check on title, description, ogTagline, and `stripMarkdownCode(body)`
 * @param {BlogPostMeta} post
 * @returns {string[]}
 */
export function validateBlogPost(post) {
  const problems = [];
  for (const field of ["title", "description", "date", "category", "author", "ogTagline"]) {
    const val = post?.[field];
    if (typeof val !== "string" || val.trim() === "") {
      problems.push(`${field}: required`);
    }
  }

  if (
    typeof post?.date === "string" &&
    post.date.trim() !== "" &&
    !isValidCalendarDate(post.date)
  ) {
    problems.push("date: must be a valid YYYY-MM-DD calendar date");
  }

  if (
    typeof post?.category === "string" &&
    post.category.trim() !== "" &&
    !BLOG_CATEGORIES.includes(post.category)
  ) {
    problems.push(`category: must be one of ${BLOG_CATEGORIES.join(", ")}`);
  }

  if (typeof post?.title === "string" && [...post.title].length > 90) {
    problems.push(`title: ${[...post.title].length} characters, the limit is 90`);
  }
  if (typeof post?.description === "string" && [...post.description].length > 160) {
    problems.push(`description: ${[...post.description].length} characters, the limit is 160`);
  }
  if (typeof post?.ogTagline === "string" && [...post.ogTagline].length > 120) {
    problems.push(`ogTagline: ${[...post.ogTagline].length} characters, the limit is 120`);
  }

  const body = typeof post?.body === "string" ? post.body : "";
  const headingSource = stripFencedCode(body);
  let prevLevel = 1;
  for (const line of headingSource.split("\n")) {
    const match = /^(#{1,6})(?:\s+\S|\s*$)/.exec(line);
    if (!match) continue;
    const level = match[1].length;
    if (level === 1) {
      problems.push("body: # H1 headings are not allowed (start at ##)");
    } else if (level > prevLevel + 1) {
      problems.push(`body: heading level skipped from h${prevLevel} to h${level}`);
    }
    prevLevel = level;
  }

  const textFields = [
    ["title", post?.title ?? ""],
    ["description", post?.description ?? ""],
    ["ogTagline", post?.ogTagline ?? ""],
    ["body", stripMarkdownCode(body)],
  ];
  for (const [field, text] of textFields) {
    if (typeof text !== "string" || text === "") continue;
    problems.push(...textProblems(field, text));
    const onPrem = ON_PREM.exec(text);
    if (onPrem) {
      problems.push(`${field}: write self-hosted instead of ${onPrem[0]}`);
    }
  }

  return problems;
}

/** Escapes XML entities `&`, `<`, `>`, `"`, `'`. @param {string} text @returns {string} */
export function escapeXml(text) {
  return String(text)
    .replaceAll("&", "&amp;")
    .replaceAll("<", "&lt;")
    .replaceAll(">", "&gt;")
    .replaceAll('"', "&quot;")
    .replaceAll("'", "&apos;");
}

/**
 * Builds valid RSS 2.0 XML (`<?xml version="1.0" encoding="UTF-8"?>`, `<rss version="2.0" xmlns:atom="http://www.w3.org/2005/Atom">`):
 * - `<channel>` with `<title>cetra blog</title>`, `<link>`, `<description>`, `<language>en</language>`,
 *   deterministic `<lastBuildDate>` from `posts[0].date` when `posts.length > 0` (never `new Date()`),
 *   and `<atom:link href="..." rel="self" type="application/rss+xml" />`
 * - `<item>` per post with `<title>`, `<link>`, `<guid isPermaLink="true">`, `<pubDate>` (`new Date(\`${post.date}T00:00:00Z\`).toUTCString()`),
 *   `<description>`, and `<category>`
 * - Uses `new URL(..., siteUrl).href` for all URLs so trailing slashes never create `//rss.xml`.
 * @param {readonly BlogPostMeta[]} posts
 * @param {string} [siteUrl]
 * @returns {string}
 */
export function buildRssXml(posts, siteUrl = SITE_URL) {
  const blogUrl = new URL("/blog/", siteUrl).href;
  const selfUrl = new URL("/rss.xml", siteUrl).href;
  const lastBuildDate =
    posts.length > 0
      ? `    <lastBuildDate>${escapeXml(new Date(`${posts[0].date}T00:00:00Z`).toUTCString())}</lastBuildDate>\n`
      : "";

  const items = posts
    .map((post) => {
      const postUrl = new URL(`/blog/${post.slug}/`, siteUrl).href;
      const pubDate = new Date(`${post.date}T00:00:00Z`).toUTCString();
      return [
        "    <item>",
        `      <title>${escapeXml(post.title)}</title>`,
        `      <link>${escapeXml(postUrl)}</link>`,
        `      <guid isPermaLink="true">${escapeXml(postUrl)}</guid>`,
        `      <pubDate>${escapeXml(pubDate)}</pubDate>`,
        `      <description>${escapeXml(post.description)}</description>`,
        `      <category>${escapeXml(post.category)}</category>`,
        "    </item>",
      ].join("\n");
    })
    .join("\n");

  const description =
    "Engineering deep-dives, reproducible LLM observability benchmarks, OpenTelemetry guides and coding-agent cost tracking from the cetra team.";

  return [
    '<?xml version="1.0" encoding="UTF-8"?>',
    '<rss version="2.0" xmlns:atom="http://www.w3.org/2005/Atom">',
    "  <channel>",
    "    <title>cetra blog</title>",
    `    <link>${escapeXml(blogUrl)}</link>`,
    `    <description>${escapeXml(description)}</description>`,
    "    <language>en</language>",
    `${lastBuildDate}    <atom:link href="${escapeXml(selfUrl)}" rel="self" type="application/rss+xml" />`,
    ...(items ? [items] : []),
    "  </channel>",
    "</rss>",
    "",
  ].join("\n");
}
