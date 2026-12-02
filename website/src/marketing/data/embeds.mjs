export const DEFAULT_DEMO_ORIGIN = "https://demo.cetra.sh";
export const EMBED_NAVIGATE_EVENT = "cetra:navigate";
export const EMBED_VISIBLE_EVENT = "cetra:embed-visible";
export const EMBED_READY_EVENT = "cetra:embed-ready";
export const EMBED_BLOCKED_EVENT = "cetra:embed-blocked";

/** @typedef {{ path: string, demoPath: string }} EmbedRoute */

/** @type {Record<"support" | "coding" | "voice" | "extraction", EmbedRoute>} */
export const HERO_EMBED_ROUTES = {
  support: {
    path: "/acme/support-bot/traces/a000000000000000000000000000000b?mode=timeline&span=0000000b00000009",
    demoPath:
      "/acme/support-bot/traces/a000000000000000000000000000000b?mode=timeline&span=0000000b00000009",
  },
  coding: {
    path: "/acme/code-agent/traces/a0000000000000000000000000000004?mode=timeline&span=0000000400000009",
    demoPath:
      "/acme/code-agent/traces/a0000000000000000000000000000004?mode=timeline&span=0000000400000009",
  },
  voice: {
    path: "/acme/voice-desk/traces/a0000000000000000000000000000005?mode=timeline",
    demoPath: "/acme/voice-desk/traces/a0000000000000000000000000000005?mode=timeline",
  },
  extraction: {
    path: "/acme/invoice-pipeline/traces/a0000000000000000000000000000006?mode=timeline",
    demoPath: "/acme/invoice-pipeline/traces/a0000000000000000000000000000006?mode=timeline",
  },
};

const PLAYGROUND_VARS = encodeURIComponent(
  JSON.stringify({
    product: "cetra",
    language: "English",
    question: "Can I schedule it every week?",
  }),
);

/**
 * Showcase routes keyed by chapter id (matching `PICTURES` in `stories.mjs`).
 * `trace` varies by active story; the other five chapters are shared across stories.
 * @type {{
 *   trace: Record<"support" | "coding" | "voice" | "extraction", EmbedRoute>,
 *   explore: EmbedRoute,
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
      demoPath: "/acme/support-bot/sessions/sess-0142",
    },
    coding: {
      path: "/acme/code-agent/traces/a0000000000000000000000000000004?mode=transcript&focus=transcript",
      demoPath: "/acme/code-agent/traces/a0000000000000000000000000000004?mode=transcript",
    },
    voice: {
      path: "/acme/voice-desk/traces/a000000000000000000000000000006e?span=0000006e00000008&focus=chat",
      demoPath: "/acme/voice-desk/traces/a000000000000000000000000000006e?span=0000006e00000008",
    },
    extraction: {
      path: "/acme/invoice-pipeline/traces?filter=tags+%40%3E+%5B%27batch-1119%27%5D&cols=status,input,output&focus=table",
      demoPath:
        "/acme/invoice-pipeline/traces?filter=tags+%40%3E+%5B%27batch-1119%27%5D&cols=status,input,output",
    },
  },
  explore: {
    path: "/acme/support-bot/embed/assistant?conversation=01900000-0000-7000-8000-000000570801",
    demoPath: "/acme/support-bot/traces?range=7d",
  },
  issues: {
    path: "/acme/support-bot/issues/01900000-0000-7000-8000-000000570105",
    demoPath: "/acme/support-bot/issues/01900000-0000-7000-8000-000000570105",
  },
  evaluate: {
    path: "/acme/invoice-pipeline/experiments/compare?ids=01900000-0000-7000-8000-000000570931,01900000-0000-7000-8000-000000570932",
    demoPath:
      "/acme/invoice-pipeline/experiments/compare?ids=01900000-0000-7000-8000-000000570931,01900000-0000-7000-8000-000000570932",
  },
  prompts: {
    path: `/acme/support-bot/playground?prompt=support-reply&version=2&compare=3&vars=${PLAYGROUND_VARS}&autorun=1`,
    demoPath: "/acme/support-bot/playground?prompt=support-reply&version=2&compare=3",
  },
  alert: {
    path: "/acme/support-bot/alerts",
    demoPath: "/acme/support-bot/alerts",
  },
};

/**
 * Live widget embed for the "See what your coding agents cost." card in AgentEra.
 * @type {EmbedRoute}
 */
export const CODING_COST_EMBED_ROUTE = {
  path: "/acme/code-agent/dashboard/01900000-0000-7000-8000-000000570405?range=7d&widget=cost-per-repository",
  demoPath: "/acme/code-agent/dashboard/01900000-0000-7000-8000-000000570405?range=7d",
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
 * @param {string} origin
 * @param {string} path
 * @returns {string}
 */
export function buildEmbedSrc(origin, path) {
  const url = new URL(path, origin);
  url.searchParams.set("embed", "1");
  return url.toString();
}

/**
 * Returns the full non-embed demo URL (`origin + demoPath`).
 * @param {string} origin
 * @param {string} demoPath
 * @returns {string}
 */
export function buildFullDemoUrl(origin, demoPath) {
  return new URL(demoPath, origin).toString();
}
