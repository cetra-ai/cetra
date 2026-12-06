/**
 * Where the embedded previews load the mock UI from: same-origin `/demo` bundled into the site
 * build (`website/dist/demo/`), opened only with `?embed=1` inside the site's iframes. The site
 * never links to it (D-W-30). `PUBLIC_DEMO_URL` can override it at build time (LiveEmbed.astro).
 */
export const DEFAULT_DEMO_BASE = "/demo";
export const EMBED_NAVIGATE_EVENT = "cetra:navigate";
export const EMBED_VISIBLE_EVENT = "cetra:embed-visible";
export const EMBED_READY_EVENT = "cetra:embed-ready";
export const EMBED_BLOCKED_EVENT = "cetra:embed-blocked";

/** @typedef {{ path: string }} EmbedRoute */

/** @type {Record<"support" | "coding" | "voice" | "extraction", EmbedRoute>} */
export const HERO_EMBED_ROUTES = {
  support: {
    path: "/acme/support-bot/traces/a000000000000000000000000000000b?mode=timeline&span=0000000b00000009",
  },
  coding: {
    path: "/acme/code-agent/traces/a0000000000000000000000000000004?mode=timeline&span=000000040000000a",
  },
  voice: {
    path: "/acme/voice-desk/traces/a0000000000000000000000000000005?mode=timeline",
  },
  extraction: {
    path: "/acme/invoice-pipeline/traces/a0000000000000000000000000000006?mode=timeline",
  },
};

/** The verdicts under the two answers: v2 dodges the question, v3 says what's missing. */
const PLAYGROUND_VERDICTS = encodeURIComponent(
  JSON.stringify([
    "-Misses the scheduling question",
    "+Says what's missing, offers the workaround",
  ]),
);

const PLAYGROUND_VARS = encodeURIComponent(
  JSON.stringify({
    product: "cetra",
    language: "English",
    question: "Can I schedule it every week?",
  }),
);

/**
 * The query the SQL example runs: the web mock (`PREVIEW_SQL` in web/src/mocks/sql.ts) answers this
 * text, whitespace collapsed, with the numbers the assistant's answer quotes. Keep the two in step.
 */
const EXPLORE_SQL = [
  "SELECT",
  "  CASE WHEN release = 'v2.14' THEN 'v2.14' ELSE 'before v2.14' END AS release,",
  "  count(*) AS answers,",
  "  round(avg(score('correctness')), 2) AS correctness,",
  "  round(avg(cost_total), 4) AS cost_per_answer",
  "FROM traces",
  "GROUP BY 1",
  "ORDER BY 1 DESC",
].join("\n");

/**
 * The Explore chapter's examples, keyed like `EXPLORE_EXAMPLES` in `stories.mjs`: the assistant, the
 * SQL console running the same question, and a full-text search.
 * @type {Record<"ask" | "sql" | "search", EmbedRoute>}
 */
export const EXPLORE_EXAMPLE_ROUTES = {
  ask: {
    path: "/acme/support-bot/embed/assistant?conversation=01900000-0000-7000-8000-000000570801",
  },
  sql: {
    path: `/acme/support-bot/sql?range=7d&autorun=1&query=${encodeURIComponent(EXPLORE_SQL)}`,
  },
  search: {
    path: "/acme/support-bot/traces?range=7d&search=password&cols=name,input,output",
  },
};

/**
 * Showcase routes keyed by chapter id (matching `PICTURES` in `stories.mjs`); the Explore chapter's are
 * `EXPLORE_EXAMPLE_ROUTES`.
 * `trace` varies by active story; the other five chapters are shared across stories.
 * @type {{
 *   trace: Record<"support" | "coding" | "voice" | "extraction", EmbedRoute>,
 *   issues: EmbedRoute,
 *   evaluate: EmbedRoute,
 *   prompts: EmbedRoute,
 *   alert: EmbedRoute,
 * }}
 */
export const SHOWCASE_EMBED_ROUTES = {
  trace: {
    support: {
      path: "/acme/support-bot/sessions/sess-0142?focus=conversation",
    },
    coding: {
      path: "/acme/code-agent/traces/a0000000000000000000000000000004?mode=tree&span=0000000400000008&metrics=cost&focus=tree&collapse=000000040000000b&tab=scores",
    },
    voice: {
      path: "/acme/voice-desk/traces/a000000000000000000000000000006e?mode=timeline&span=0000006e00000008&focus=tree&tab=chat",
    },
    extraction: {
      path: "/acme/invoice-pipeline/traces?filter=tags+%40%3E+%5B%27batch-1119%27%5D&cols=status,input,output&focus=table",
    },
  },
  issues: {
    path: "/acme/support-bot/issues/01900000-0000-7000-8000-000000570105",
  },
  evaluate: {
    path: "/acme/invoice-pipeline/experiments/compare?ids=01900000-0000-7000-8000-000000570931,01900000-0000-7000-8000-000000570932&only=changed",
  },
  prompts: {
    path: `/acme/support-bot/playground?prompt=support-reply&version=2&compare=3&vars=${PLAYGROUND_VARS}&autorun=1&layout=runs&verdicts=${PLAYGROUND_VERDICTS}`,
  },
  alert: {
    path: "/acme/support-bot/alerts",
  },
};

/**
 * Live widget embed for the "See what every feature costs." card in AgentEra.
 * @type {EmbedRoute}
 */
export const FEATURE_COST_EMBED_ROUTE = {
  path: "/acme/support-bot/dashboard/01900000-0000-7000-8000-000000570406?range=7d&widget=cost-by-feature",
};

/**
 * @param {string | undefined} value
 * @returns {string | null}
 */
function parseHttpOrigin(value) {
  if (typeof value !== "string" || value.trim() === "") return null;
  try {
    const parsed = new URL(value);
    if (parsed.protocol !== "http:" && parsed.protocol !== "https:") return null;
    return parsed.origin;
  } catch {
    return null;
  }
}

/**
 * @param {string | undefined} value
 * @returns {string | null}
 */
function parseSafeRelativeBase(value) {
  if (typeof value !== "string") return null;
  const trimmed = value.trim();
  if (!trimmed.startsWith("/") || trimmed.startsWith("//")) return null;
  const normalized = trimmed.replace(/\/+$/, "");
  return normalized === "" ? null : normalized;
}

/**
 * Resolves the demo base URL for an embed host:
 * - Allows `?demo=<origin>` override ONLY when `pageUrl` is served on `localhost` or `127.0.0.1`
 *   and the override parses as an `http:` or `https:` URL.
 * - Otherwise honors `buildDefault` if it is a valid `http:`/`https:` origin (e.g. `PUBLIC_DEMO_URL`)
 *   or a same-origin relative path (default `"/demo"`, resolved against `pageUrl` when parseable).
 * @param {string} pageUrl
 * @param {string} [buildDefault]
 * @returns {string}
 */
export function resolveDemoBase(pageUrl, buildDefault = DEFAULT_DEMO_BASE) {
  let page = null;
  try {
    page = new URL(pageUrl);
    if (page.hostname === "localhost" || page.hostname === "127.0.0.1") {
      const override = parseHttpOrigin(page.searchParams.get("demo") ?? undefined);
      if (override !== null) return override;
    }
  } catch {
    // Fall through to buildDefault when pageUrl cannot be parsed.
  }
  const externalOrigin = parseHttpOrigin(buildDefault);
  if (externalOrigin !== null) return externalOrigin;
  const relative = parseSafeRelativeBase(buildDefault) ?? DEFAULT_DEMO_BASE;
  return page !== null ? `${page.origin}${relative}` : relative;
}

/**
 * Builds the iframe `src` for `base + path` with `embed=1`:
 * - For path-prefixed bases (such as `"/demo"` or `"https://cetra.sh/demo"`), routes through the
 *   static HTML entry (`embed-trace.html`, `embed.html`, or `index.html`) with `?to=<path>&embed=1`
 *   so every embed hits a real static file under `/demo/` with zero SPA 404 fallback.
 * - For root origins (such as `"https://demo.cetra.sh"`), routes `lite: "trace"` through
 *   `/embed-trace.html`, `lite: true` through `/embed.html`, and full routes directly.
 * @param {string} base
 * @param {string} path
 * @param {{ lite?: boolean | "trace" }} [options]
 * @returns {string}
 */
export function buildEmbedSrc(base, path, options) {
  const relativeBase = parseSafeRelativeBase(base);
  if (relativeBase !== null) {
    const parsedTarget = new URL(path, "https://cetra.invalid");
    const target = `${parsedTarget.pathname}${parsedTarget.search}${parsedTarget.hash}`;
    const entry =
      options?.lite === "trace" ? "embed-trace.html" : options?.lite ? "embed.html" : "index.html";
    const params = new URLSearchParams();
    params.set("to", target);
    params.set("embed", "1");
    return `${relativeBase}/${entry}?${params.toString()}`;
  }

  const baseUrl = new URL(base);
  const basePath = baseUrl.pathname.replace(/\/+$/, "");
  const url = new URL(path, baseUrl.origin);
  const target = `${url.pathname}${url.search}${url.hash}`;

  if (basePath !== "" || options?.lite) {
    const entry =
      options?.lite === "trace" ? "embed-trace.html" : options?.lite ? "embed.html" : "index.html";
    const entryUrl = new URL(`${basePath}/${entry}`, baseUrl.origin);
    entryUrl.searchParams.set("to", target);
    entryUrl.searchParams.set("embed", "1");
    return entryUrl.toString();
  }

  url.searchParams.set("embed", "1");
  return url.toString();
}
