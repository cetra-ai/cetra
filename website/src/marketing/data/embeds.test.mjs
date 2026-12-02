import assert from "node:assert/strict";
import { test } from "node:test";
import {
  buildEmbedSrc,
  buildFullDemoUrl,
  CODING_COST_EMBED_ROUTE,
  DEFAULT_DEMO_ORIGIN,
  EMBED_BLOCKED_EVENT,
  EMBED_NAVIGATE_EVENT,
  EMBED_READY_EVENT,
  EMBED_VISIBLE_EVENT,
  HERO_EMBED_ROUTES,
  resolveDemoOrigin,
  SHOWCASE_EMBED_ROUTES,
} from "./embeds.mjs";
import { PICTURES, STORIES } from "./stories.mjs";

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
      assert.ok(route.demoPath.startsWith("/acme/"), `${id}: demoPath must start with /acme/`);
      const embedUrl = new URL(route.path, DEFAULT_DEMO_ORIGIN);
      const demoUrl = new URL(route.demoPath, DEFAULT_DEMO_ORIGIN);
      assert.equal(embedUrl.searchParams.get("embed"), null);
      assert.equal(demoUrl.searchParams.get("embed"), null);
    }
  }
});

test("every shared showcase chapter has a valid embed path and non-embed demoPath", () => {
  const sharedChapters = PICTURES.filter((p) => p.shared !== undefined).map((p) => p.id);
  assert.deepEqual(sharedChapters, ["explore", "issues", "evaluate", "prompts", "alert"]);

  for (const id of sharedChapters) {
    const route = SHOWCASE_EMBED_ROUTES[id];
    assert.ok(route, `missing showcase route for ${id}`);
    assert.ok(route.path.startsWith("/acme/"), `${id}: path must start with /acme/`);
    assert.ok(route.demoPath.startsWith("/acme/"), `${id}: demoPath must start with /acme/`);
    const embedUrl = new URL(route.path, DEFAULT_DEMO_ORIGIN);
    const demoUrl = new URL(route.demoPath, DEFAULT_DEMO_ORIGIN);
    assert.equal(embedUrl.searchParams.get("embed"), null);
    assert.equal(demoUrl.searchParams.get("embed"), null);
  }

  assert.ok(SHOWCASE_EMBED_ROUTES.explore.path.includes("/embed/assistant"));
  assert.equal(SHOWCASE_EMBED_ROUTES.explore.demoPath, "/acme/support-bot/traces?range=7d");
  const promptsEmbed = new URL(SHOWCASE_EMBED_ROUTES.prompts.path, DEFAULT_DEMO_ORIGIN);
  assert.equal(promptsEmbed.searchParams.get("autorun"), "1");
  assert.ok(promptsEmbed.searchParams.get("vars"));
  const promptsDemo = new URL(SHOWCASE_EMBED_ROUTES.prompts.demoPath, DEFAULT_DEMO_ORIGIN);
  assert.equal(promptsDemo.searchParams.get("autorun"), null);
  assert.equal(promptsDemo.searchParams.get("vars"), null);
  const alertsEmbed = new URL(SHOWCASE_EMBED_ROUTES.alert.path, DEFAULT_DEMO_ORIGIN);
  assert.equal(alertsEmbed.pathname, "/acme/support-bot/alerts");
  assert.equal(alertsEmbed.searchParams.get("rule"), null);

  const codingCostEmbed = new URL(CODING_COST_EMBED_ROUTE.path, DEFAULT_DEMO_ORIGIN);
  assert.equal(
    codingCostEmbed.pathname,
    "/acme/code-agent/dashboard/01900000-0000-7000-8000-000000570405",
  );
  assert.equal(codingCostEmbed.searchParams.get("widget"), "cost-per-repository");
  assert.equal(codingCostEmbed.searchParams.get("embed"), null);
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
});

test("buildFullDemoUrl combines origin and demoPath without embed=1", () => {
  assert.equal(
    buildFullDemoUrl("https://demo.cetra.sh/", "/acme/support-bot/traces?range=7d"),
    "https://demo.cetra.sh/acme/support-bot/traces?range=7d",
  );
  assert.equal(
    buildFullDemoUrl("http://127.0.0.1:4173", SHOWCASE_EMBED_ROUTES.evaluate.demoPath),
    "http://127.0.0.1:4173/acme/invoice-pipeline/experiments/compare?ids=01900000-0000-7000-8000-000000570931,01900000-0000-7000-8000-000000570932",
  );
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
