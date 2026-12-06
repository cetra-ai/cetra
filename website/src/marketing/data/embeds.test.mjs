import assert from "node:assert/strict";
import { test } from "node:test";
import {
  buildEmbedSrc,
  DEFAULT_DEMO_ORIGIN,
  EMBED_BLOCKED_EVENT,
  EMBED_NAVIGATE_EVENT,
  EMBED_READY_EVENT,
  EMBED_VISIBLE_EVENT,
  EXPLORE_EXAMPLE_ROUTES,
  FEATURE_COST_EMBED_ROUTE,
  HERO_EMBED_ROUTES,
  resolveDemoOrigin,
  SHOWCASE_EMBED_ROUTES,
} from "./embeds.mjs";
import { EXPLORE_EXAMPLES, PICTURES, STORIES } from "./stories.mjs";

test("embed bridge event constants are defined", () => {
  assert.equal(DEFAULT_DEMO_ORIGIN, "https://demo.cetra.sh");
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
      const embedUrl = new URL(route.path, DEFAULT_DEMO_ORIGIN);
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
    const embedUrl = new URL(route.path, DEFAULT_DEMO_ORIGIN);
    assert.equal(embedUrl.searchParams.get("embed"), null);
  }

  const promptsEmbed = new URL(SHOWCASE_EMBED_ROUTES.prompts.path, DEFAULT_DEMO_ORIGIN);
  assert.equal(promptsEmbed.searchParams.get("autorun"), "1");
  assert.ok(promptsEmbed.searchParams.get("vars"));
  const alertsEmbed = new URL(SHOWCASE_EMBED_ROUTES.alert.path, DEFAULT_DEMO_ORIGIN);
  assert.equal(alertsEmbed.pathname, "/acme/support-bot/alerts");
  assert.equal(alertsEmbed.searchParams.get("rule"), null);

  const featureCostEmbed = new URL(FEATURE_COST_EMBED_ROUTE.path, DEFAULT_DEMO_ORIGIN);
  assert.equal(
    featureCostEmbed.pathname,
    "/acme/support-bot/dashboard/01900000-0000-7000-8000-000000570406",
  );
  assert.equal(featureCostEmbed.searchParams.get("widget"), "cost-by-feature");
  assert.equal(featureCostEmbed.searchParams.get("embed"), null);
});

test("buildEmbedSrc appends embed=1 while preserving existing query parameters", () => {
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
  const extractionSrc = new URL(
    buildEmbedSrc(DEFAULT_DEMO_ORIGIN, SHOWCASE_EMBED_ROUTES.trace.extraction.path),
  );
  assert.equal(extractionSrc.searchParams.get("embed"), "1");
  assert.equal(extractionSrc.searchParams.get("filter"), "tags @> ['batch-1119']");
  assert.equal(extractionSrc.searchParams.get("cols"), "status,input,output");

  const liteSrc = new URL(
    buildEmbedSrc(DEFAULT_DEMO_ORIGIN, HERO_EMBED_ROUTES.support.path, { lite: true }),
  );
  assert.equal(liteSrc.origin, DEFAULT_DEMO_ORIGIN);
  assert.equal(liteSrc.pathname, "/embed.html");
  assert.equal(liteSrc.searchParams.get("to"), HERO_EMBED_ROUTES.support.path);
  assert.equal(liteSrc.searchParams.get("embed"), "1");

  const traceLiteSrc = new URL(
    buildEmbedSrc(DEFAULT_DEMO_ORIGIN, HERO_EMBED_ROUTES.support.path, { lite: "trace" }),
  );
  assert.equal(traceLiteSrc.origin, DEFAULT_DEMO_ORIGIN);
  assert.equal(traceLiteSrc.pathname, "/embed-trace.html");
  assert.equal(traceLiteSrc.searchParams.get("to"), HERO_EMBED_ROUTES.support.path);
  assert.equal(traceLiteSrc.searchParams.get("embed"), "1");
});

test("resolveDemoOrigin honors ?demo= on localhost and 127.0.0.1, normalizes trailing slashes/paths to origin, and ignores ?demo= on cetra.sh", () => {
  assert.equal(
    resolveDemoOrigin("http://localhost:4321/?demo=http://127.0.0.1:4173/some/path/?foo=bar"),
    "http://127.0.0.1:4173",
  );
  assert.equal(
    resolveDemoOrigin("http://127.0.0.1:4321/?story=voice&demo=https://localhost:8443/"),
    "https://localhost:8443",
  );
  assert.equal(
    resolveDemoOrigin("https://cetra.sh/?demo=http://127.0.0.1:4173"),
    DEFAULT_DEMO_ORIGIN,
  );
  assert.equal(
    resolveDemoOrigin(
      "https://cetra.sh/?demo=http://127.0.0.1:4173",
      "https://staging-demo.cetra.sh/",
    ),
    "https://staging-demo.cetra.sh",
  );
});

test("resolveDemoOrigin normalizes buildDefault and rejects non-http/https schemes such as javascript:", () => {
  assert.equal(
    resolveDemoOrigin("https://cetra.sh/", "https://preview.cetra.sh/nested/path?x=1"),
    "https://preview.cetra.sh",
  );
  assert.equal(
    resolveDemoOrigin("http://localhost:4321/?demo=javascript:alert(1)"),
    DEFAULT_DEMO_ORIGIN,
  );
  assert.equal(
    resolveDemoOrigin("http://127.0.0.1:4321/?demo=data:text/html,hi", "https://custom.cetra.sh/"),
    "https://custom.cetra.sh",
  );
  assert.equal(resolveDemoOrigin("https://cetra.sh/", "javascript:alert(1)"), DEFAULT_DEMO_ORIGIN);
  assert.equal(resolveDemoOrigin("not-a-url", ""), DEFAULT_DEMO_ORIGIN);
});

test("every Explore example has a valid embed path", () => {
  assert.deepEqual(
    Object.keys(EXPLORE_EXAMPLE_ROUTES),
    EXPLORE_EXAMPLES.map((example) => example.id),
  );
  for (const route of Object.values(EXPLORE_EXAMPLE_ROUTES)) {
    assert.ok(route.path.startsWith("/acme/"));
    assert.equal(new URL(route.path, DEFAULT_DEMO_ORIGIN).searchParams.get("embed"), null);
  }
  assert.ok(EXPLORE_EXAMPLE_ROUTES.ask.path.includes("/embed/assistant"));
  const sql = new URL(EXPLORE_EXAMPLE_ROUTES.sql.path, DEFAULT_DEMO_ORIGIN);
  assert.equal(sql.pathname, "/acme/support-bot/sql");
  assert.equal(sql.searchParams.get("autorun"), "1");
  assert.match(sql.searchParams.get("query") ?? "", /^SELECT\n/);
  const search = new URL(EXPLORE_EXAMPLE_ROUTES.search.path, DEFAULT_DEMO_ORIGIN);
  assert.equal(search.searchParams.get("search"), "password");
});
