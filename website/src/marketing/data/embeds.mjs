/**
 * Where the embedded previews load the mock UI from: the `cetra-web-demo` Worker (D-C-22),
 * opened only with `?embed=1` inside the site's iframes. The site never links to it (D-W-30).
 * `PUBLIC_DEMO_URL` overrides it at build time (LiveEmbed.astro).
 */
export const DEFAULT_DEMO_ORIGIN = "https://demo.cetra.sh";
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
 * Resolves the demo origin (`parsed.origin`, never a trailing slash or path) for an embed host.
 * Allows `?demo=<origin>` override ONLY when `pageUrl` is served on `localhost` or `127.0.0.1`
 * and the override parses as an `http:` or `https:` URL. Otherwise returns `parsed.origin` of
 * `buildDefault` (if valid `http:`/`https:`) or `DEFAULT_DEMO_ORIGIN`.
 * @param {string} pageUrl
 * @param {string} [buildDefault]
 * @returns {string}
 */
export function resolveDemoOrigin(pageUrl, buildDefault = DEFAULT_DEMO_ORIGIN) {
  try {
    const page = new URL(pageUrl);
    if (page.hostname === "localhost" || page.hostname === "127.0.0.1") {
      const override = parseHttpOrigin(page.searchParams.get("demo") ?? undefined);
      if (override !== null) return override;
    }
  } catch {
    // Fall through to buildDefault when pageUrl cannot be parsed.
  }
  return parseHttpOrigin(buildDefault) ?? DEFAULT_DEMO_ORIGIN;
}

/**
 * Appends `embed=1` to `origin + path` cleanly without clobbering existing search params.
 * When `options.lite` is `"trace"`, routes through `/embed-trace.html?to=<path>&embed=1` (1 JS + 1
 * CSS trace-only entry with zero waterfall). When `true`, routes through `/embed.html?to=<path>&embed=1`
 * (minimal trace + dashboard entry).
 * @param {string} origin
 * @param {string} path
 * @param {{ lite?: boolean | "trace" }} [options]
 * @returns {string}
 */
export function buildEmbedSrc(origin, path, options) {
  const url = new URL(path, origin);
  if (options?.lite) {
    const target = `${url.pathname}${url.search}${url.hash}`;
    const entry = options.lite === "trace" ? "/embed-trace.html" : "/embed.html";
    const liteUrl = new URL(entry, origin);
    liteUrl.searchParams.set("to", target);
    liteUrl.searchParams.set("embed", "1");
    return liteUrl.toString();
  }
  url.searchParams.set("embed", "1");
  return url.toString();
}
