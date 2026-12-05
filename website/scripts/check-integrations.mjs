// Integrations check (IN2.8): every integration page has exactly one row in the index, and
// every index row points to an existing integration page.
// Prints `path:line: message` per finding and exits 1 when there is any.
import { readdirSync, readFileSync } from "node:fs";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

const ROW = /^\| \[([^\]]+)\]\(\/docs\/integrations\/([a-z0-9-]+)\/\) \|(.*)\|\s*$/;

/** `slugs` is the set of `.mdx` integration slugs (excluding `index`). */
export function checkIndex(indexText, slugs) {
  const findings = [];
  const rows = new Map();
  indexText.split("\n").forEach((line, i) => {
    const m = line.match(ROW);
    if (!m) return;
    const slug = m[2];
    const lineNo = i + 1;
    const seen = rows.get(slug) ?? 0;
    rows.set(slug, seen + 1);
    if (seen > 0) findings.push(`index.mdx:${lineNo}: duplicate row for ${slug}`);
    if (!slugs.has(slug)) {
      findings.push(`index.mdx:${lineNo}: no page for ${slug}`);
    }
  });
  for (const slug of slugs) {
    const n = rows.get(slug) ?? 0;
    if (n === 0) findings.push(`${slug}.mdx:1: has ${n} rows in the index, expected 1`);
  }
  return findings;
}

export function main(root) {
  const slugs = new Set();
  for (const entry of readdirSync(root)) {
    if (!/\.mdx$/.test(entry) || entry === "index.mdx") continue;
    slugs.add(entry.replace(/\.mdx$/, ""));
  }
  const findings = checkIndex(readFileSync(join(root, "index.mdx"), "utf8"), slugs);
  for (const f of findings) console.error(f);
  return findings.length === 0 ? 0 : 1;
}

if (process.argv[1] === fileURLToPath(import.meta.url)) {
  process.exit(main("src/content/docs/docs/integrations"));
}
