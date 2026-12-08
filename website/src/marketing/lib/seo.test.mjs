import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import { PLANS } from "../data/pricing.mjs";
import {
  blogPostingSchema,
  breadcrumbSchema,
  docsBreadcrumbs,
  faqPageSchema,
  integrationSeoTitle,
  organizationSchema,
  parseIntegrationGroups,
  serializeJsonLd,
  softwareApplicationSchema,
  techArticleSchema,
  webPageSchema,
  websiteSchema,
} from "./seo.mjs";

test("serializeJsonLd escapes < so script tags cannot close prematurely", () => {
  const serialized = serializeJsonLd({ text: "</script><script>alert(1)</script>" });
  assert.ok(!serialized.includes("<"));
  assert.ok(serialized.includes("\\u003c/script>"));
  assert.deepEqual(JSON.parse(serialized), { text: "</script><script>alert(1)</script>" });
});

test("organizationSchema, websiteSchema, and softwareApplicationSchema emit expected shapes", () => {
  assert.deepEqual(organizationSchema(), {
    "@context": "https://schema.org",
    "@type": "Organization",
    name: "cetra",
    url: "https://cetra.sh",
    logo: "https://cetra.sh/favicon.svg",
    sameAs: ["https://github.com/cetra-ai/cetra", "https://x.com/cetra_sh"],
  });

  assert.deepEqual(websiteSchema(), {
    "@context": "https://schema.org",
    "@type": "WebSite",
    name: "cetra",
    url: "https://cetra.sh",
  });

  const app = softwareApplicationSchema({ plans: PLANS });
  assert.equal(app["@context"], "https://schema.org");
  assert.equal(app["@type"], "SoftwareApplication");
  assert.equal(app.name, "cetra");
  assert.equal(app.applicationCategory, "DeveloperApplication");
  assert.equal(app.operatingSystem, "Linux, macOS");
  assert.equal(app.url, "https://cetra.sh");
  assert.equal(app.license, "https://github.com/cetra-ai/cetra/blob/main/LICENSE");
  assert.deepEqual(app.offers, [
    {
      "@type": "Offer",
      name: "cetra Cloud Free",
      price: "0",
      priceCurrency: "USD",
      url: "https://cetra.sh/pricing/",
    },
    {
      "@type": "Offer",
      name: "cetra Cloud Starter",
      price: "30",
      priceCurrency: "USD",
      url: "https://cetra.sh/pricing/",
    },
    {
      "@type": "Offer",
      name: "cetra Cloud Pro",
      price: "150",
      priceCurrency: "USD",
      url: "https://cetra.sh/pricing/",
    },
    {
      "@type": "Offer",
      name: "Self-hosted (MIT)",
      price: "0",
      priceCurrency: "USD",
      url: "https://cetra.sh/self-hosting/",
    },
  ]);
});

test("faqPageSchema, webPageSchema, techArticleSchema, and breadcrumbSchema emit schema.org shapes", () => {
  assert.deepEqual(
    faqPageSchema([{ question: "What is a unit?", answerText: "One span or one score." }]),
    {
      "@context": "https://schema.org",
      "@type": "FAQPage",
      mainEntity: [
        {
          "@type": "Question",
          name: "What is a unit?",
          acceptedAnswer: { "@type": "Answer", text: "One span or one score." },
        },
      ],
    },
  );

  assert.deepEqual(
    webPageSchema({
      name: "Benchmarks · cetra",
      description: "Measured on 1M spans.",
      path: "/benchmarks/",
    }),
    {
      "@context": "https://schema.org",
      "@type": "WebPage",
      name: "Benchmarks · cetra",
      description: "Measured on 1M spans.",
      url: "https://cetra.sh/benchmarks/",
    },
  );

  assert.deepEqual(
    techArticleSchema({
      headline: "OpenAI tracing and observability",
      description: "Trace OpenAI calls.",
      path: "/docs/integrations/openai/",
    }),
    {
      "@context": "https://schema.org",
      "@type": "TechArticle",
      headline: "OpenAI tracing and observability",
      description: "Trace OpenAI calls.",
      url: "https://cetra.sh/docs/integrations/openai/",
      publisher: { "@type": "Organization", name: "cetra", url: "https://cetra.sh" },
    },
  );

  assert.deepEqual(
    breadcrumbSchema([
      { name: "Home", path: "/" },
      { name: "Pricing", path: "/pricing/" },
    ]),
    {
      "@context": "https://schema.org",
      "@type": "BreadcrumbList",
      itemListElement: [
        { "@type": "ListItem", position: 1, name: "Home", item: "https://cetra.sh/" },
        { "@type": "ListItem", position: 2, name: "Pricing", item: "https://cetra.sh/pricing/" },
      ],
    },
  );
});

test("parseIntegrationGroups covers all 141 routes with exact groups", () => {
  const mdx = readFileSync("src/content/docs/docs/integrations/index.mdx", "utf8");
  const groups = parseIntegrationGroups(mdx);
  assert.equal(groups.size, 141);
  assert.equal(groups.get("/docs/integrations/openai/"), "Providers");
  assert.equal(groups.get("/docs/integrations/litellm-proxy/"), "Gateways");
  assert.equal(groups.get("/docs/integrations/langgraph/"), "Frameworks");
  assert.equal(groups.get("/docs/integrations/mcp/"), "Apps and tools");
  assert.equal(groups.get("/docs/integrations/claude-code/"), "Coding agents");
  assert.equal(groups.get("/docs/integrations/openinference/"), "Instrumentation libraries");
  assert.equal(groups.get("/docs/integrations/from-langfuse/"), "Migrating");
  assert.equal(groups.get("/docs/integrations/from-phoenix/"), "Migrating");
  assert.equal(groups.get("/docs/integrations/from-langsmith/"), "Migrating");
});

test("integrationSeoTitle formats each group and ignores non-subpage routes", () => {
  assert.equal(
    integrationSeoTitle("/docs/integrations/openai/", "OpenAI", "Providers"),
    "OpenAI tracing and observability",
  );
  assert.equal(
    integrationSeoTitle("/docs/integrations/langgraph/", "LangGraph", "Frameworks"),
    "LangGraph tracing and observability",
  );
  assert.equal(
    integrationSeoTitle("/docs/integrations/litellm-proxy/", "LiteLLM Proxy", "Gateways"),
    "LiteLLM Proxy tracing and observability",
  );
  assert.equal(
    integrationSeoTitle("/docs/integrations/mcp/", "MCP", "Apps and tools"),
    "MCP tracing and observability",
  );
  assert.equal(
    integrationSeoTitle(
      "/docs/integrations/openinference/",
      "OpenInference",
      "Instrumentation libraries",
    ),
    "OpenInference tracing and observability",
  );
  assert.equal(
    integrationSeoTitle("/docs/integrations/claude-code/", "Claude Code", "Coding agents"),
    "Claude Code cost tracking and tracing",
  );
  assert.equal(
    integrationSeoTitle(
      "/docs/integrations/from-langfuse/",
      "Migrating from Langfuse",
      "Migrating",
    ),
    "Migrate from Langfuse to cetra",
  );
  assert.equal(
    integrationSeoTitle(
      "/docs/integrations/from-phoenix/",
      "Migrating from Arize Phoenix",
      "Migrating",
    ),
    "Migrate from Arize Phoenix to cetra",
  );
  assert.equal(
    integrationSeoTitle(
      "/docs/integrations/from-langsmith/",
      "Migrating from LangSmith",
      "Migrating",
    ),
    "Migrate from LangSmith to cetra",
  );
  assert.equal(integrationSeoTitle("/docs/integrations/", "Integrations", "Providers"), null);
  assert.equal(integrationSeoTitle("/docs/integrations/openai/", "OpenAI", undefined), null);
  assert.equal(
    integrationSeoTitle("/docs/tracing/sql-analytics/", "SQL analytics", "Providers"),
    null,
  );
});

test("docsBreadcrumbs builds valid ancestors and skips non-existent folder prefixes", () => {
  assert.deepEqual(docsBreadcrumbs("/docs/", "Overview"), [
    { name: "Home", path: "/" },
    { name: "Docs", path: "/docs/" },
  ]);

  assert.deepEqual(docsBreadcrumbs("/docs/tracing/sql-analytics/", "SQL analytics"), [
    { name: "Home", path: "/" },
    { name: "Docs", path: "/docs/" },
    { name: "SQL analytics", path: "/docs/tracing/sql-analytics/" },
  ]);

  assert.deepEqual(docsBreadcrumbs("/docs/integrations/openai/", "OpenAI"), [
    { name: "Home", path: "/" },
    { name: "Docs", path: "/docs/" },
    { name: "Integrations", path: "/docs/integrations/" },
    { name: "OpenAI", path: "/docs/integrations/openai/" },
  ]);

  assert.deepEqual(docsBreadcrumbs("/docs/reference/python/tracing/", "Tracing"), [
    { name: "Home", path: "/" },
    { name: "Docs", path: "/docs/" },
    { name: "Reference", path: "/docs/reference/" },
    { name: "Python SDK", path: "/docs/reference/python/" },
    { name: "Tracing", path: "/docs/reference/python/tracing/" },
  ]);
});

test("blogPostingSchema emits BlogPosting JSON-LD with absolute URLs and raster logo", () => {
  assert.deepEqual(
    blogPostingSchema({
      headline: "Benchmarking LLM observability at 1M spans",
      description: "Reproducible 1M-span benchmark results.",
      path: "/blog/1m-span-llm-observability-benchmark/",
      datePublished: "2026-12-05",
      image: "/og/blog-1m-span-llm-observability-benchmark.png",
    }),
    {
      "@context": "https://schema.org",
      "@type": "BlogPosting",
      headline: "Benchmarking LLM observability at 1M spans",
      description: "Reproducible 1M-span benchmark results.",
      url: "https://cetra.sh/blog/1m-span-llm-observability-benchmark/",
      image: "https://cetra.sh/og/blog-1m-span-llm-observability-benchmark.png",
      datePublished: "2026-12-05",
      dateModified: "2026-12-05",
      author: { "@type": "Organization", name: "cetra team", url: "https://cetra.sh" },
      publisher: {
        "@type": "Organization",
        name: "cetra",
        url: "https://cetra.sh",
        logo: { "@type": "ImageObject", url: "https://cetra.sh/apple-touch-icon.png" },
      },
      mainEntityOfPage: {
        "@type": "WebPage",
        "@id": "https://cetra.sh/blog/1m-span-llm-observability-benchmark/",
      },
    },
  );
});
