import { readdir, readFile } from "node:fs/promises";
import path from "node:path";
import { fileURLToPath } from "node:url";

const distDir = fileURLToPath(new URL("../dist/", import.meta.url));
const problems = [];
// The lazy demo-org chunk (D-C-35), the only file that may hold the mock markers below.
const demoChunkPattern = /^assets\/demo-org-[\w-]+\.js$/;
const needles = [
  // Allowed only in the lazy demo-org chunk (D-C-35).
  "ada@example.com",
  "fixtures/api",
  "setupWorker",
  "mulberry32",
  "EXAMPLE0EXAMPLE0",
  // The banner of the `demo` build (D-C-22).
  "exploring a demo with sample data",
  "cetra:embed-ready",
  "installEmbedFetch",
];

let files = [];
try {
  files = await filesUnder(distDir);
} catch {
  problems.push("dist/ is missing");
}

const demoChunks = files.filter((file) =>
  demoChunkPattern.test(path.relative(distDir, file).split(path.sep).join("/")),
);
if (demoChunks.length !== 1) {
  problems.push(`no single assets/demo-org-*.js chunk (found ${demoChunks.length})`);
}
const demoChunk = demoChunks.length === 1 ? demoChunks[0] : undefined;

const indexPath = path.join(distDir, "index.html");
if (!files.includes(indexPath)) {
  problems.push("dist/index.html is missing");
} else {
  const html = await readFile(indexPath, "utf8");
  if (/https?:\/\//.test(html)) {
    problems.push("dist/index.html references an http:// or https:// URL");
  }
  if (html.includes("demo-org-")) {
    problems.push("dist/index.html preloads the demo-org chunk");
  }
}

for (const file of files) {
  const relative = path.relative(distDir, file);
  if (path.basename(file) === "mockServiceWorker.js") {
    problems.push(`${relative} is named mockServiceWorker.js`);
  }
  const text = (await readFile(file)).toString("utf8");
  if (file === demoChunk) {
    continue;
  }
  if (/(?:from\s*|import\s*)["'][^"']*demo-org-[\w-]+\.js["']/.test(text)) {
    problems.push(`${relative} imports the demo-org chunk statically`);
  }
  for (const needle of needles) {
    if (text.includes(needle)) {
      problems.push(`${relative} contains ${needle}`);
    }
  }
}

if (problems.length > 0) {
  for (const problem of problems) {
    console.error(problem);
  }
  process.exit(1);
}

async function filesUnder(dir) {
  const entries = await readdir(dir, { withFileTypes: true });
  const files = [];
  for (const entry of entries) {
    const entryPath = path.join(dir, entry.name);
    if (entry.isDirectory()) {
      files.push(...(await filesUnder(entryPath)));
    } else if (entry.isFile()) {
      files.push(entryPath);
    }
  }
  return files;
}
