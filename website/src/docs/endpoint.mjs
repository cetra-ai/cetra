export const PLACEHOLDER = "<CETRA_URL>";
export const COOKIE_NAME = "cetra_cell";
export const STORAGE_KEY = "cetra_docs_endpoint";
export const CLOUD_DOMAIN = "cetra.sh";
export const SELF_HOSTED_URL = "http://localhost:8080";

const CELL_RE = /^[a-z0-9]{1,63}$/;
const OPEN_FENCE_RE = /^ {0,3}(`{3,}|~{3,})(.*)$/;
const CLOSE_FENCE_RE = /^ {0,3}(`{3,}|~{3,})[ \t]*$/;

/**
 * Built-in options for the docs endpoint selector.
 * Empty `value` means keep `<CETRA_URL>` literal.
 */
export const PRESETS = [
  { value: "", label: "Endpoint: <CETRA_URL>" },
  { value: "https://eu1.cetra.sh", label: "Cloud EU (eu1.cetra.sh)" },
  { value: "https://us1.cetra.sh", label: "Cloud US (us1.cetra.sh)" },
  { value: SELF_HOSTED_URL, label: "Self-hosted (localhost:8080)" },
];

/** @param {unknown} value @returns {boolean} */
export function isValidCell(value) {
  return typeof value === "string" && CELL_RE.test(value);
}

/** @param {string} cell @returns {string | null} */
export function cellUrl(cell) {
  return isValidCell(cell) ? `https://${cell}.${CLOUD_DOMAIN}` : null;
}

/** @param {unknown} url @returns {string | null} */
function cloudCellFromUrl(url) {
  if (typeof url !== "string") return null;
  const prefix = "https://";
  const suffix = `.${CLOUD_DOMAIN}`;
  if (!url.startsWith(prefix) || !url.endsWith(suffix)) return null;
  const cell = url.slice(prefix.length, -suffix.length);
  return isValidCell(cell) ? cell : null;
}

/**
 * Whether `value` is safe to substitute for `<CETRA_URL>`:
 * `""`, `SELF_HOSTED_URL`, or `https://<valid-cell>.cetra.sh`.
 * @param {unknown} value
 * @returns {boolean}
 */
export function isAllowedEndpoint(value) {
  return value === "" || value === SELF_HOSTED_URL || cloudCellFromUrl(value) !== null;
}

/**
 * Extracts a valid cell label from a `document.cookie` string, or `null`.
 * Handles multiple cookies, whitespace around `;`, URL-decoding, and ignores invalid labels.
 * @param {string} cookieHeader
 * @returns {string | null}
 */
export function parseCellCookie(cookieHeader) {
  if (typeof cookieHeader !== "string" || !cookieHeader) return null;
  for (const part of cookieHeader.split(";")) {
    const eq = part.indexOf("=");
    if (eq === -1) continue;
    const name = part.slice(0, eq).trim();
    if (name !== COOKIE_NAME) continue;
    const raw = part.slice(eq + 1).trim();
    try {
      const value = decodeURIComponent(raw);
      if (isValidCell(value)) return value;
    } catch {
      // Ignore malformed percent-encoding and check any remaining cookies.
    }
  }
  return null;
}

/**
 * Resolves the active endpoint URL (or `""` for literal `<CETRA_URL>`).
 * Precedence:
 * 1. Valid `storedValue` (including `""` when the user explicitly chose placeholder).
 * 2. `cetra_cell` cookie -> `https://<cell>.cetra.sh`.
 * 3. `""` (literal `<CETRA_URL>`).
 * @param {{ cookieHeader: string, storedValue: string | null }} input
 * @returns {string}
 */
export function resolveEndpoint(input) {
  if (input.storedValue !== null && isAllowedEndpoint(input.storedValue)) {
    return input.storedValue;
  }
  const cell = parseCellCookie(input.cookieHeader);
  return (cell && cellUrl(cell)) ?? "";
}

/**
 * Returns the option list to render for the selector, inserting a dynamic
 * `Cloud (<cell>.cetra.sh)` option before Self-hosted for each distinct valid
 * Cloud cell URL in `[activeEndpoint, detectedEndpoint]` not already in `PRESETS`
 * (e.g. `https://eu2.cetra.sh`), so a user on a non-preset cell can switch away
 * to Self-hosted or `<CETRA_URL>` and still switch back on later page loads.
 * @param {string} activeEndpoint
 * @param {string} [detectedEndpoint=""]
 * @returns {Array<{ value: string, label: string }>}
 */
export function optionsForEndpoint(activeEndpoint, detectedEndpoint = "") {
  const seen = new Set(PRESETS.map((preset) => preset.value));
  /** @type {Array<{ value: string, label: string }>} */
  const extra = [];
  for (const url of [activeEndpoint, detectedEndpoint]) {
    const cell = cloudCellFromUrl(url);
    if (!cell || seen.has(url)) continue;
    seen.add(url);
    extra.push({ value: url, label: `Cloud (${cell}.${CLOUD_DOMAIN})` });
  }
  if (extra.length === 0) return [...PRESETS];
  const selfHostedIdx = PRESETS.findIndex((preset) => preset.value === SELF_HOSTED_URL);
  return [...PRESETS.slice(0, selfHostedIdx), ...extra, ...PRESETS.slice(selfHostedIdx)];
}

/**
 * @param {string} markdown
 * @param {(line: string, index: number, lines: string[]) => boolean | void} onFenceLine
 * @returns {string[]}
 */
function scanMarkdownFences(markdown, onFenceLine) {
  const lines = markdown.split("\n");
  /** @type {{ char: string, len: number } | null} */
  let fence = null;
  for (let i = 0; i < lines.length; i++) {
    const line = lines[i];
    const trimmed = line.endsWith("\r") ? line.slice(0, -1) : line;
    if (fence === null) {
      const open = trimmed.match(OPEN_FENCE_RE);
      if (open) {
        const marker = open[1];
        if (marker[0] === "~" || !open[2].includes("`")) {
          fence = { char: marker[0], len: marker.length };
        }
      }
      continue;
    }
    const close = trimmed.match(CLOSE_FENCE_RE);
    if (close && close[1][0] === fence.char && close[1].length >= fence.len) {
      fence = null;
      continue;
    }
    if (onFenceLine(line, i, lines) === false) break;
  }
  return lines;
}

/**
 * Whether Markdown source contains `<CETRA_URL>` inside a CommonMark fenced code block.
 * Supports backtick (```) and tilde (~~~) fences indented up to 3 spaces, with closing
 * fence matching character and length >= opening fence.
 * @param {string} markdown
 * @returns {boolean}
 */
export function hasPlaceholderInCodeFence(markdown) {
  if (typeof markdown !== "string" || !markdown.includes(PLACEHOLDER)) return false;
  let found = false;
  scanMarkdownFences(markdown, (line) => {
    if (line.includes(PLACEHOLDER)) {
      found = true;
      return false;
    }
  });
  return found;
}

/**
 * Replaces `<CETRA_URL>` inside CommonMark fenced code blocks with `endpoint`,
 * leaving prose lines (such as "Replace `<CETRA_URL>` with…") untouched.
 * When `endpoint` is `""` or disallowed, returns `markdown` unchanged.
 * @param {string} markdown
 * @param {string} endpoint
 * @returns {string}
 */
export function replacePlaceholderInMarkdown(markdown, endpoint) {
  if (typeof markdown !== "string" || !endpoint || !isAllowedEndpoint(endpoint)) {
    return markdown;
  }
  if (!markdown.includes(PLACEHOLDER)) return markdown;
  let changed = false;
  const lines = scanMarkdownFences(markdown, (line, index, allLines) => {
    if (line.includes(PLACEHOLDER)) {
      allLines[index] = line.replaceAll(PLACEHOLDER, endpoint);
      changed = true;
    }
  });
  return changed ? lines.join("\n") : markdown;
}

/**
 * Normalizes any `<CETRA_URL>` split across multiple sibling `Text` nodes inside a single
 * code line into one `Text` node, then returns mutable `{ node, template }` entries for
 * every `Text` node containing `<CETRA_URL>`.
 *
 * Works with any array of `{ nodeValue: string | null }` text-node objects so it can be
 * unit-tested in plain Node without a DOM.
 * @param {Array<{ nodeValue: string | null }>} textNodes
 * @returns {Array<{ node: { nodeValue: string | null }, template: string }>}
 */
export function collectLineTargets(textNodes) {
  /** @type {Array<{ node: { nodeValue: string | null }, start: number, end: number }>} */
  const entries = [];
  let offset = 0;
  let text = "";
  for (const node of textNodes) {
    const value = node.nodeValue ?? "";
    const start = offset;
    offset += value.length;
    entries.push({ node, start, end: offset });
    text += value;
  }
  if (!text.includes(PLACEHOLDER)) return [];

  /** @type {Array<[number, number]>} */
  const matches = [];
  let searchFrom = 0;
  while (true) {
    const start = text.indexOf(PLACEHOLDER, searchFrom);
    if (start === -1) break;
    const end = start + PLACEHOLDER.length;
    matches.push([start, end]);
    searchFrom = end;
  }

  for (let i = matches.length - 1; i >= 0; i--) {
    const [start, end] = matches[i];
    const firstIdx = entries.findIndex((entry) => entry.start <= start && start < entry.end);
    const lastIdx = entries.findIndex((entry) => entry.start < end && end <= entry.end);
    if (firstIdx === -1 || lastIdx === -1 || firstIdx === lastIdx) continue;

    const firstEntry = entries[firstIdx];
    const lastEntry = entries[lastIdx];
    const firstOff = start - firstEntry.start;
    const lastOff = end - lastEntry.start;

    let targetIdx = -1;
    for (let k = firstIdx + 1; k < lastIdx; k++) {
      if ((entries[k].node.nodeValue ?? "").length > 0) {
        targetIdx = k;
        break;
      }
    }

    const prefix = (firstEntry.node.nodeValue ?? "").slice(0, firstOff);
    const suffix = (lastEntry.node.nodeValue ?? "").slice(lastOff);

    if (targetIdx !== -1) {
      firstEntry.node.nodeValue = prefix;
      for (let k = firstIdx + 1; k < lastIdx; k++) {
        entries[k].node.nodeValue = k === targetIdx ? PLACEHOLDER : "";
      }
      lastEntry.node.nodeValue = suffix;
    } else {
      firstEntry.node.nodeValue = prefix + PLACEHOLDER;
      for (let k = firstIdx + 1; k < lastIdx; k++) {
        entries[k].node.nodeValue = "";
      }
      lastEntry.node.nodeValue = suffix;
    }
  }

  /** @type {Array<{ node: { nodeValue: string | null }, template: string }>} */
  const targets = [];
  for (const node of textNodes) {
    const value = node.nodeValue;
    if (value?.includes(PLACEHOLDER)) {
      targets.push({ node, template: value });
    }
  }
  return targets;
}

/**
 * Applies `endpoint` (or restores `PLACEHOLDER` when `endpoint === ""`) to collected
 * text-node targets and copy-button targets (`{ dataset: Record<string, string | undefined>, template: string }`).
 * Preserves Expressive Code's `\u007f` newline encoding in `dataset.code`.
 * @param {{
 *   textTargets: Array<{ node: { nodeValue: string | null }, template: string }>,
 *   copyTargets: Array<{ dataset: Record<string, string | undefined>, template: string }>,
 * }} targets
 * @param {string} endpoint
 */
export function applyEndpoint(targets, endpoint) {
  const replacement = endpoint && isAllowedEndpoint(endpoint) ? endpoint : PLACEHOLDER;
  for (const target of targets.textTargets) {
    target.node.nodeValue = target.template.replaceAll(PLACEHOLDER, replacement);
  }
  for (const target of targets.copyTargets) {
    target.dataset.code = target.template.replaceAll(PLACEHOLDER, replacement);
  }
}
