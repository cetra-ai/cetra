import assert from "node:assert/strict";
import { test } from "node:test";
import {
  buildEmbedSrc,
  DEFAULT_DEMO_BASE,
  EMBED_BLOCKED_EVENT,
  EMBED_NAVIGATE_EVENT,
  EMBED_READY_EVENT,
  EMBED_VISIBLE_EVENT,
  EXPLORE_EXAMPLE_ROUTES,
  FEATURE_COST_EMBED_ROUTE,
  HERO_EMBED_ROUTES,
  resolveDemoBase,
  SHOWCASE_EMBED_ROUTES,
} from "./embeds.mjs";
import { EXPLORE_EXAMPLES, PICTURES, STORIES } from "./stories.mjs";

const TEST_ORIGIN = "https://cetra.sh";

test("embed bridge event constants are defined", () => {
  assert.equal(DEFAULT_DEMO_BASE, "/demo");
  assert.equal(EMBED_NAVIGATE_EVENT, "cetra:navigate");
  assert.equal(EMBED_VISIBLE_EVENT, "cetra:embed-visible");
  assert.equal(EMBED_READY_EVENT, "cetra:embed-ready");
  assert.equal(EMBED_BLOCKED_EVENT, "cetra:embed-blocked");
});

test("every story has a valid hero embed route and trace showcase route", () => {
  const storyIds = STORIES.map((s) => s.id);
  assert.deepEqual(Object.keys(HERO_EMBED_ROUTES), storyIds);
  assert.deepEqual(Object.keys(SHOWCASE_EMBED_ROUTES.trace), storyIds);

  for (const id of storyIds) {
    for (const route of [HERO_EMBED_ROUTES[id], SHOWCASE_EMBED_ROUTES.trace[id]]) {
      assert.ok(route.path.startsWith("/acme/"), `${id}: path must start with /acme/`);
      const embedUrl = new URL(route.path, TEST_ORIGIN);
      assert.equal(embedUrl.searchParams.get("embed"), null);
    }
  }
});

test("every shared showcase chapter has a valid embed path", () => {
  const sharedChapters = PICTURES.filter((p) => p.shared !== undefined).map((p) => p.id);
  assert.deepEqual(sharedChapters, ["explore", "issues", "evaluate", "prompts", "alert"]);

  for (const id of sharedChapters.filter((chapter) => chapter !== "explore")) {
    const route = SHOWCASE_EMBED_ROUTES[id];
    assert.ok(route, `missing showcase route for ${id}`);
    assert.ok(route.path.startsWith("/acme/"), `${id}: path must start with /acme/`);
    const embedUrl = new URL(route.path, TEST_ORIGIN);
    assert.equal(embedUrl.searchParams.get("embed"), null);
  }

  const promptsEmbed = new URL(SHOWCASE_EMBED_ROUTES.prompts.path, TEST_ORIGIN);
  assert.equal(promptsEmbed.searchParams.get("autorun"), "1");
  assert.ok(promptsEmbed.searchParams.get("vars"));
  const alertsEmbed = new URL(SHOWCASE_EMBED_ROUTES.alert.path, TEST_ORIGIN);
  assert.equal(alertsEmbed.pathname, "/acme/support-bot/alerts");
  assert.equal(alertsEmbed.searchParams.get("rule"), null);

  const featureCostEmbed = new URL(FEATURE_COST_EMBED_ROUTE.path, TEST_ORIGIN);
  assert.equal(
    featureCostEmbed.pathname,
    "/acme/support-bot/dashboard/01900000-0000-7000-8000-000000570406",
  );
  assert.equal(featureCostEmbed.searchParams.get("widget"), "cost-by-feature");
  assert.equal(featureCostEmbed.searchParams.get("embed"), null);
});

test("buildEmbedSrc handles same-origin /demo base and external origins cleanly", () => {
  const sameOriginFull = new URL(
    buildEmbedSrc(DEFAULT_DEMO_BASE, SHOWCASE_EMBED_ROUTES.trace.extraction.path),
    TEST_ORIGIN,
  );
  assert.equal(sameOriginFull.pathname, "/demo/index.html");
  assert.equal(sameOriginFull.searchParams.get("to"), SHOWCASE_EMBED_ROUTES.trace.extraction.path);
  assert.equal(sameOriginFull.searchParams.get("embed"), "1");

  const sameOriginLite = new URL(
    buildEmbedSrc("https://cetra.sh/demo", HERO_EMBED_ROUTES.support.path, { lite: true }),
  );
  assert.equal(sameOriginLite.origin, TEST_ORIGIN);
  assert.equal(sameOriginLite.pathname, "/demo/embed.html");
  assert.equal(sameOriginLite.searchParams.get("to"), HERO_EMBED_ROUTES.support.path);
  assert.equal(sameOriginLite.searchParams.get("embed"), "1");

  const sameOriginTrace = new URL(
    buildEmbedSrc(DEFAULT_DEMO_BASE, HERO_EMBED_ROUTES.support.path, { lite: "trace" }),
    TEST_ORIGIN,
  );
  assert.equal(sameOriginTrace.pathname, "/demo/embed-trace.html");
  assert.equal(sameOriginTrace.searchParams.get("to"), HERO_EMBED_ROUTES.support.path);
  assert.equal(sameOriginTrace.searchParams.get("embed"), "1");

  assert.equal(
    buildEmbedSrc("https://demo.cetra.sh", "/acme/support-bot/sessions/sess-0142"),
    "https://demo.cetra.sh/acme/support-bot/sessions/sess-0142?embed=1",
  );
  assert.equal(
    buildEmbedSrc(
      "https://demo.cetra.sh/",
      "/acme/support-bot/traces/a0000000000000000000000000000003?mode=timeline",
    ),
    "https://demo.cetra.sh/acme/support-bot/traces/a0000000000000000000000000000003?mode=timeline&embed=1",
  );
});

test("resolveDemoBase defaults to same-origin /demo, honors ?demo= on localhost/127.0.0.1, and ignores ?demo= on cetra.sh", () => {
  assert.equal(resolveDemoBase("https://cetra.sh/"), "https://cetra.sh/demo");
  assert.equal(resolveDemoBase("http://100.120.253.82:4321/"), "http://100.120.253.82:4321/demo");
  assert.equal(
    resolveDemoBase("http://localhost:4321/?demo=http://127.0.0.1:4173/some/path/?foo=bar"),
    "http://127.0.0.1:4173",
  );
  assert.equal(
    resolveDemoBase("http://127.0.0.1:4321/?story=voice&demo=https://localhost:8443/"),
    "https://localhost:8443",
  );
  assert.equal(
    resolveDemoBase("https://cetra.sh/?demo=http://127.0.0.1:4173"),
    "https://cetra.sh/demo",
  );
  assert.equal(
    resolveDemoBase(
      "https://cetra.sh/?demo=http://127.0.0.1:4173",
      "https://staging-demo.cetra.sh/",
    ),
    "https://staging-demo.cetra.sh",
  );
});

test("resolveDemoBase normalizes buildDefault and rejects non-http/https schemes such as javascript:", () => {
  assert.equal(
    resolveDemoBase("https://cetra.sh/", "https://preview.cetra.sh/nested/path?x=1"),
    "https://preview.cetra.sh",
  );
  assert.equal(
    resolveDemoBase("http://localhost:4321/?demo=javascript:alert(1)"),
    "http://localhost:4321/demo",
  );
  assert.equal(
    resolveDemoBase("http://127.0.0.1:4321/?demo=data:text/html,hi", "https://custom.cetra.sh/"),
    "https://custom.cetra.sh",
  );
  assert.equal(
    resolveDemoBase("https://cetra.sh/", "javascript:alert(1)"),
    "https://cetra.sh/demo",
  );
  assert.equal(resolveDemoBase("not-a-url", ""), DEFAULT_DEMO_BASE);
});

test("every Explore example has a valid embed path", () => {
  assert.deepEqual(
    Object.keys(EXPLORE_EXAMPLE_ROUTES),
    EXPLORE_EXAMPLES.map((example) => example.id),
  );
  for (const route of Object.values(EXPLORE_EXAMPLE_ROUTES)) {
    assert.ok(route.path.startsWith("/acme/"));
    assert.equal(new URL(route.path, TEST_ORIGIN).searchParams.get("embed"), null);
  }
  assert.ok(EXPLORE_EXAMPLE_ROUTES.ask.path.includes("/embed/assistant"));
  const sql = new URL(EXPLORE_EXAMPLE_ROUTES.sql.path, TEST_ORIGIN);
  assert.equal(sql.pathname, "/acme/support-bot/sql");
  assert.equal(sql.searchParams.get("autorun"), "1");
  assert.match(sql.searchParams.get("query") ?? "", /^SELECT\n/);
  const search = new URL(EXPLORE_EXAMPLE_ROUTES.search.path, TEST_ORIGIN);
  assert.equal(search.searchParams.get("search"), "password");
});
