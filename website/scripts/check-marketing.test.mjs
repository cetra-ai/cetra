import assert from "node:assert/strict";
import { describe, it } from "node:test";
import { ALWAYS_NOINDEX, MARKETING_ROUTES } from "../src/marketing/routes.mjs";
import {
  checkDarkModeOptOut,
  checkOgImage,
  checkPage,
  checkSitemap,
  listedRoutes,
  pageWeight,
  stripBlocks,
  stripCodeTags,
} from "./check-marketing.mjs";

describe("stripBlocks", () => {
  it("removes blocks whose end tag has whitespace", () => {
    assert.equal(stripBlocks("a<script>x</script >b<style>y</style\n>c"), "abc");
  });
  it("removes a block revealed by removing another", () => {
    assert.equal(stripBlocks("a<scr<!-- c -->ipt>x</script>b"), "ab");
  });
  it("removes an end tag with attributes-like text before >", () => {
    assert.equal(stripBlocks("a<script>x</script\t\n bar>b"), "ab");
  });
  it("matches tags in any case and keeps lookalike tags", () => {
    assert.equal(stripBlocks("a<SCRIPT type='m'>x</Script>b<scripts>c"), "ab<scripts>c");
  });
  it("drops an unclosed block or comment to the end", () => {
    assert.equal(stripBlocks("a<style>x"), "a");
    assert.equal(stripBlocks("a<!-- x"), "a");
  });
});

describe("stripCodeTags", () => {
  it("replaces code blocks with spaces so adjacent words stay separate", () => {
    assert.equal(
      stripCodeTags("<p>Run <code>powerful Cetra</code>simply</p>"),
      "<p>Run  simply</p>",
    );
    assert.equal(stripCodeTags("foo<code>bar</code>baz"), "foo baz");
  });
});

// A valid page built from parts. Each part can be replaced by a test.
function page({
  htmlAttrs = 'lang="en"',
  title = "<title>T</title>",
  description = '<meta name="description" content="D">',
  canonical = '<link rel="canonical" href="https://cetra.sh/x/">',
  robots = '<meta name="robots" content="noindex">',
  ogImage = '<meta property="og:image" content="https://cetra.sh/og.png">',
  darkMode = '<meta name="darkreader-lock"><meta name="color-scheme" content="dark">',
  body = "<h1>A</h1>",
} = {}) {
  return `<!doctype html><html ${htmlAttrs}><head>${title}${description}${canonical}${robots}${ogImage}${darkMode}</head><body>${body}</body></html>`;
}

// Every built file the page links to, /og.png included.
const built = new Set(["/og.png"]);
const noindex = { noindex: true, distFiles: built };

describe("checkDarkModeOptOut", () => {
  it("accepts the lock with a dark or a light and dark scheme", () => {
    assert.deepEqual(checkDarkModeOptOut(page()), []);
    const both = '<meta name="darkreader-lock"><meta name="color-scheme" content="light dark">';
    assert.deepEqual(checkDarkModeOptOut(page({ darkMode: both })), []);
  });
  it("reports a missing lock and a missing scheme", () => {
    assert.deepEqual(checkDarkModeOptOut(page({ darkMode: "" })), [
      "darkreader-lock meta missing",
      "color-scheme meta must include dark",
    ]);
  });
  it("reports a light-only scheme", () => {
    const light = '<meta name="darkreader-lock"><meta name="color-scheme" content="light">';
    assert.deepEqual(checkDarkModeOptOut(page({ darkMode: light })), [
      "color-scheme meta must include dark",
    ]);
  });
  it("ignores metas inside a script", () => {
    const scripted =
      '<script>"<meta name=darkreader-lock>"</script><meta name="color-scheme" content="dark">';
    assert.deepEqual(checkDarkModeOptOut(page({ darkMode: scripted })), [
      "darkreader-lock meta missing",
    ]);
  });
  it("checkPage includes its findings", () => {
    assert.deepEqual(checkPage("/x/", page({ darkMode: "" }), noindex), [
      "darkreader-lock meta missing",
      "color-scheme meta must include dark",
    ]);
  });
});

describe("checkPage", () => {
  it("a valid page has no findings", () => {
    assert.deepEqual(checkPage("/x/", page(), noindex), []);
  });

  it("attributes in another order and data-astro-cid attributes are fine", () => {
    const html = page({
      htmlAttrs: 'data-astro-cid-x lang="en"',
      description: '<meta content="D" name="description" data-astro-cid-y>',
      canonical: '<link href="https://cetra.sh/x/" rel="canonical">',
      body: '<h1 class="astro-abc">A</h1>',
    });
    assert.deepEqual(checkPage("/x/", html, noindex), []);
  });

  it("missing lang", () => {
    assert.deepEqual(checkPage("/x/", page({ htmlAttrs: "" }), noindex), ['missing lang="en"']);
  });

  it("empty title", () => {
    assert.deepEqual(checkPage("/x/", page({ title: "<title></title>" }), noindex), [
      "title missing",
    ]);
  });

  it("missing description", () => {
    assert.deepEqual(checkPage("/x/", page({ description: "" }), noindex), ["description missing"]);
  });

  it("description of 161 characters", () => {
    const description = `<meta name="description" content="${"x".repeat(161)}">`;
    assert.deepEqual(checkPage("/x/", page({ description }), noindex), [
      "description is 161 characters, the limit is 160",
    ]);
  });

  it("description of 160 characters passes, and entities count as one character each", () => {
    const exact = `<meta name="description" content="${"x".repeat(160)}">`;
    assert.deepEqual(checkPage("/x/", page({ description: exact }), noindex), []);
    const entities = `<meta name="description" content="&amp;&#x27;${"x".repeat(158)}">`;
    assert.deepEqual(checkPage("/x/", page({ description: entities }), noindex), []);
  });

  it("wrong canonical", () => {
    const canonical = '<link rel="canonical" href="https://cetra.sh/y/">';
    assert.deepEqual(checkPage("/x/", page({ canonical }), noindex), [
      "canonical must be https://cetra.sh/x/",
    ]);
  });

  it("noindex expected", () => {
    assert.deepEqual(checkPage("/x/", page({ robots: "" }), noindex), ["noindex expected"]);
  });

  it("noindex not allowed", () => {
    assert.deepEqual(checkPage("/x/", page(), { noindex: false, distFiles: built }), [
      "noindex not allowed",
    ]);
  });

  it("two h1", () => {
    assert.deepEqual(checkPage("/x/", page({ body: "<h1>A</h1><h1>B</h1>" }), noindex), [
      "expected one h1, found 2",
    ]);
  });

  it("no h1", () => {
    assert.deepEqual(checkPage("/x/", page({ body: "<p>x</p>" }), noindex), [
      "expected one h1, found 0",
    ]);
  });

  it("h2 then h4 is a skip", () => {
    const body = "<h1>A</h1><h2>B</h2><h4>C</h4>";
    assert.deepEqual(checkPage("/x/", page({ body }), noindex), [
      "heading level skipped: h2 then h4",
    ]);
  });

  it("h3 then h2 is fine", () => {
    const body = "<h1>A</h1><h2>B</h2><h3>C</h3><h2>D</h2>";
    assert.deepEqual(checkPage("/x/", page({ body }), noindex), []);
  });

  it("img without alt", () => {
    const body = '<h1>A</h1><img src="/a.png">';
    assert.deepEqual(checkPage("/x/", page({ body }), noindex), ["image without alt"]);
  });

  it("img with empty alt is fine", () => {
    const body = '<h1>A</h1><img src="/a.png" alt="">';
    assert.deepEqual(checkPage("/x/", page({ body }), noindex), []);
  });

  it("empty link", () => {
    const body = '<h1>A</h1><a href="/x/"></a>';
    assert.deepEqual(
      checkPage("/x/", page({ body }), {
        noindex: true,
        distFiles: new Set(["/x/index.html", "/og.png"]),
      }),
      ["link without a name: /x/"],
    );
  });

  it("link named by aria-label", () => {
    const body = '<h1>A</h1><a href="#main" aria-label="Menu"></a><main id="main"></main>';
    assert.deepEqual(checkPage("/x/", page({ body }), noindex), []);
  });

  it("link named by aria-labelledby that points at text", () => {
    const body = '<h1>A</h1><span id="lbl">Home</span><a href="/x/" aria-labelledby="lbl"></a>';
    assert.deepEqual(
      checkPage("/x/", page({ body }), {
        noindex: true,
        distFiles: new Set(["/x/index.html", "/og.png"]),
      }),
      [],
    );
  });

  it("aria-labelledby that points at an empty element does not name the link", () => {
    const body = '<h1>A</h1><span id="lbl"></span><a href="/x/" aria-labelledby="lbl"></a>';
    assert.deepEqual(
      checkPage("/x/", page({ body }), {
        noindex: true,
        distFiles: new Set(["/x/index.html", "/og.png"]),
      }),
      ["link without a name: /x/"],
    );
  });

  it("button named by an inner svg aria-label", () => {
    const body = '<h1>A</h1><button type="button"><svg aria-label="Close"></svg></button>';
    assert.deepEqual(checkPage("/x/", page({ body }), noindex), []);
  });

  it("link named by an inner svg title", () => {
    const body = '<h1>A</h1><a href="/x/"><svg><title>Home</title></svg></a>';
    assert.deepEqual(
      checkPage("/x/", page({ body }), {
        noindex: true,
        distFiles: new Set(["/x/index.html", "/og.png"]),
      }),
      [],
    );
  });

  it("skip link target #main must exist", () => {
    const body = '<h1>A</h1><a href="#main">Skip to content</a>';
    assert.deepEqual(checkPage("/x/", page({ body }), noindex), ["missing id target: main"]);
  });

  it("aria-labelledby with a missing target", () => {
    const body = '<h1>A</h1><div aria-labelledby="nope"></div>';
    assert.deepEqual(checkPage("/x/", page({ body }), noindex), ["missing id target: nope"]);
  });

  it("aria-controls with a missing target", () => {
    const body =
      '<h1>A</h1><button type="button" aria-label="Open" aria-controls="panel"></button>';
    assert.deepEqual(checkPage("/x/", page({ body }), noindex), ["missing id target: panel"]);
  });

  it("aria-labelledby and aria-controls with existing targets pass", () => {
    const body =
      '<h1>A</h1><h2 id="t">T</h2><section aria-labelledby="t"></section>' +
      '<button type="button" aria-label="Open" aria-controls="p1 p2"></button>' +
      '<div id="p1"></div><div id="p2"></div>';
    assert.deepEqual(checkPage("/x/", page({ body }), noindex), []);
  });

  it("skip link with its target present", () => {
    const body = '<h1>A</h1><a href="#main">Skip to content</a><main id="main"></main>';
    assert.deepEqual(checkPage("/x/", page({ body }), noindex), []);
  });

  it("link named by an img alt", () => {
    const body = '<h1>A</h1><a href="/x/"><img src="/a.png" alt="Home"></a>';
    assert.deepEqual(
      checkPage("/x/", page({ body }), {
        noindex: true,
        distFiles: new Set(["/x/index.html", "/og.png"]),
      }),
      [],
    );
  });

  it("empty button", () => {
    const body = '<h1>A</h1><button type="button"></button>';
    assert.deepEqual(checkPage("/x/", page({ body }), noindex), ["button without a name"]);
  });

  it("broken internal link", () => {
    const body = '<h1>A</h1><a href="/nope/">Nope</a>';
    assert.deepEqual(checkPage("/x/", page({ body }), noindex), ["broken internal link: /nope/"]);
  });

  it("internal link ok", () => {
    const body = '<h1>A</h1><a href="/docs/">Docs</a><a href="/docs/#x">Docs</a>';
    const distFiles = new Set(["/docs/index.html", "/og.png"]);
    assert.deepEqual(checkPage("/x/", page({ body }), { noindex: true, distFiles }), []);
  });

  it("holding page links skipped before launch", () => {
    const body = '<h1>A</h1><a href="/">Home</a><a href="/#product">Product</a>';
    assert.deepEqual(checkPage("/x/", page({ body }), { ...noindex, launched: false }), []);
  });

  it("home links are checked after launch", () => {
    const body = '<h1>A</h1><a href="/">Home</a><a href="/#product">Product</a>';
    const options = { noindex: true, launched: true };
    assert.deepEqual(checkPage("/x/", page({ body }), { ...options, distFiles: new Set() }), [
      "broken internal link: /",
      "broken internal link: /#product",
      "og image /og.png not built",
    ]);
    const distFiles = new Set(["/index.html", "/og.png"]);
    assert.deepEqual(checkPage("/x/", page({ body }), { ...options, distFiles }), []);
  });

  it("external, mailto and in-page links not checked", () => {
    const body =
      '<h1>A</h1><a href="https://example.com/">E</a><a href="//cdn.example.com/x">C</a>' +
      '<a href="mailto:a@b.c">M</a><a href="#main">Main</a><main id="main"></main>';
    assert.deepEqual(checkPage("/x/", page({ body }), noindex), []);
  });

  it("href # not allowed", () => {
    const body = '<h1>A</h1><a href="#">Top</a>';
    assert.deepEqual(checkPage("/x/", page({ body }), noindex), ['href="#" not allowed']);
  });

  it("banned word", () => {
    const body = "<h1>A</h1><p>A powerful tool</p>";
    assert.deepEqual(checkPage("/x/", page({ body }), noindex), ["banned word: powerful"]);
  });

  it("capitalised name", () => {
    const body = "<h1>A</h1><p>Cetra runs</p>";
    assert.deepEqual(checkPage("/x/", page({ body }), noindex), ["write cetra in lower case"]);
  });

  it("banned word in the title", () => {
    assert.deepEqual(checkPage("/x/", page({ title: "<title>Powerful</title>" }), noindex), [
      "banned word: Powerful",
    ]);
  });

  it("capitalised name in the description", () => {
    const description = '<meta name="description" content="Cetra is here">';
    assert.deepEqual(checkPage("/x/", page({ description }), noindex), [
      "write cetra in lower case",
    ]);
  });

  it("banned word in an alt", () => {
    const body = '<h1>A</h1><img src="/a.png" alt="Simply">';
    assert.deepEqual(checkPage("/x/", page({ body }), noindex), ["banned word: Simply"]);
  });

  it("banned word and capitalised name in an aria-label", () => {
    const body = '<h1>A</h1><button type="button" aria-label="Seamless CETRA"></button>';
    assert.deepEqual(checkPage("/x/", page({ body }), noindex), [
      "banned word: Seamless",
      "write cetra in lower case",
    ]);
  });

  it("script and style content ignored", () => {
    const body =
      '<h1>A</h1><script>document.write("<h1>B</h1>")</script>' +
      '<style>p::after { content: "powerful"; }</style>';
    assert.deepEqual(checkPage("/x/", page({ body }), noindex), []);
  });

  it("ignores banned words and Cetra inside code blocks while catching prose outside", () => {
    const body = "<h1>A</h1><p>Use <code><span>Cetra</span> powerful simply</code> in config.</p>";
    assert.deepEqual(checkPage("/x/", page({ body }), noindex), []);
    const mixed = "<h1>A</h1><p>Use <code>Cetra simply</code> to do powerful work with Cetra.</p>";
    assert.deepEqual(checkPage("/x/", page({ body: mixed }), noindex), [
      "banned word: powerful",
      "write cetra in lower case",
    ]);
  });

  it("checks 404 without canonical when checkCanonical is false", () => {
    assert.deepEqual(
      checkPage("/404/", page({ canonical: "" }), { ...noindex, checkCanonical: false }),
      [],
    );
    assert.deepEqual(checkPage("/404/", page(), { ...noindex, checkCanonical: false }), [
      "canonical not allowed",
    ]);
    assert.deepEqual(
      checkPage("/404/", page({ canonical: "", robots: "" }), {
        ...noindex,
        checkCanonical: false,
      }),
      ["noindex expected"],
    );
  });

  it("og:image missing", () => {
    assert.deepEqual(checkPage("/x/", page({ ogImage: "" }), noindex), ["og:image missing"]);
  });

  it("og image file not built", () => {
    assert.deepEqual(checkPage("/x/", page(), { noindex: true, distFiles: new Set() }), [
      "og image /og.png not built",
    ]);
  });

  it("per-route og image passes when built and fails when absent", () => {
    const ogImage = '<meta property="og:image" content="https://cetra.sh/og/benchmarks.png">';
    assert.deepEqual(
      checkPage("/x/", page({ ogImage }), {
        noindex: true,
        distFiles: new Set(["/og/benchmarks.png"]),
      }),
      [],
    );
    assert.deepEqual(
      checkPage("/x/", page({ ogImage }), {
        noindex: true,
        distFiles: new Set(["/og.png"]),
      }),
      ["og image /og/benchmarks.png not built"],
    );
  });
});

describe("checkOgImage", () => {
  it("passes for /og/benchmarks.png when present in distFiles", () => {
    const ogImage = '<meta property="og:image" content="https://cetra.sh/og/benchmarks.png">';
    assert.deepEqual(checkOgImage(page({ ogImage }), new Set(["/og/benchmarks.png"])), []);
  });

  it("fails when the referenced og image path is absent from distFiles", () => {
    const ogImage = '<meta property="og:image" content="https://cetra.sh/og/benchmarks.png">';
    assert.deepEqual(checkOgImage(page({ ogImage }), new Set(["/og.png"])), [
      "og image /og/benchmarks.png not built",
    ]);
  });

  it("fails when og:image is missing, non-local, or inside a script", () => {
    assert.deepEqual(checkOgImage(page({ ogImage: "" }), new Set(["/og.png"])), [
      "og:image missing",
    ]);
    assert.deepEqual(
      checkOgImage(
        page({ ogImage: '<meta property="og:image" content="https://example.com/og.png">' }),
        new Set(["/og.png"]),
      ),
      ["og:image missing"],
    );
    assert.deepEqual(
      checkOgImage(
        page({
          ogImage:
            '<script>"<meta property=\\"og:image\\" content=\\"https://cetra.sh/og.png\\">"</script>',
        }),
        new Set(["/og.png"]),
      ),
      ["og:image missing"],
    );
  });
});

/** A sitemap listing the given routes, as @astrojs/sitemap writes them. */
function sitemapOf(routes) {
  const locs = routes.map((route) => `<url><loc>https://cetra.sh${route}</loc></url>`).join("");
  return `<?xml version="1.0" encoding="UTF-8"?><urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">${locs}</urlset>`;
}

const indexable = MARKETING_ROUTES.filter((route) => !ALWAYS_NOINDEX.includes(route));

describe("checkSitemap", () => {
  it("a sitemap with every indexable route and no noindex page has no findings", () => {
    assert.deepEqual(checkSitemap(sitemapOf(indexable), true), []);
  });

  it("a noindex page listed is reported", () => {
    const xml = sitemapOf([...indexable, ...ALWAYS_NOINDEX]);
    assert.deepEqual(checkSitemap(xml, true), [`sitemap lists noindex page ${ALWAYS_NOINDEX[0]}`]);
  });

  it("/404/ and /404.html in sitemap are reported", () => {
    assert.deepEqual(checkSitemap(sitemapOf([...indexable, "/404/"]), true), [
      "sitemap lists noindex page /404/",
    ]);
    assert.deepEqual(checkSitemap(sitemapOf([...indexable, "/404.html"]), true), [
      "sitemap lists noindex page /404.html",
    ]);
  });

  it("a missing marketing route is reported when launched", () => {
    const xml = sitemapOf(indexable.filter((route) => route !== "/pricing/"));
    assert.deepEqual(checkSitemap(xml, true), ["sitemap misses /pricing/"]);
  });

  it("a missing marketing route is not reported before launch", () => {
    const xml = sitemapOf(indexable.filter((route) => route !== "/pricing/"));
    assert.deepEqual(checkSitemap(xml, false), []);
  });
});

describe("pageWeight", () => {
  it("page weight sums html, css and js", () => {
    const html =
      '<html lang="en"><head><link rel="stylesheet" href="/_astro/b.css"></head>' +
      '<body><script type="module" src="/_astro/a.js"></script><h1>A</h1></body></html>';
    const weight = pageWeight(html, (path) => Buffer.alloc(path.endsWith(".css") ? 100 : 200));
    assert.equal(weight, Buffer.byteLength(html) + 300);
  });
});

describe("pageWeight with asset URLs", () => {
  it("strips the query and fragment, and counts modulepreload links", () => {
    const html =
      '<html lang="en"><head><link rel="stylesheet" href="/_astro/b.css?v=1#x">' +
      '<link rel="modulepreload" href="/_astro/c.js"></head>' +
      '<body><script type="module" src="/_astro/a.js?v=2"></script></body></html>';
    const requested = [];
    const weight = pageWeight(html, (path) => {
      requested.push(path);
      return Buffer.alloc(10);
    });
    assert.deepEqual(requested, ["/_astro/b.css", "/_astro/c.js", "/_astro/a.js"]);
    assert.equal(weight, Buffer.byteLength(html) + 30);
  });
});

describe("listedRoutes", () => {
  const distFiles = new Set([
    "/index.html",
    "/styleguide/index.html",
    "/docs/index.html",
    "/docs/a/index.html",
    "/404.html",
  ]);

  it("lists the built non-docs pages, and / only after launch", () => {
    assert.deepEqual(listedRoutes(distFiles, false), ["/styleguide/"]);
  });

  it("includes the home page after launch", () => {
    assert.deepEqual(listedRoutes(distFiles, true), ["/", "/styleguide/"]);
  });
});
