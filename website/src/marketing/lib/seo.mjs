export const SITE_URL = "https://cetra.sh";
export const GITHUB_URL = "https://github.com/cetra-ai/cetra";
export const X_URL = "https://x.com/cetra_sh";
export const LICENSE_URL = "https://github.com/cetra-ai/cetra/blob/main/LICENSE";

/**
 * Escapes "<" so serialized JSON-LD can never prematurely close a <script> tag.
 * @param {unknown} data
 * @returns {string}
 */
export function serializeJsonLd(data) {
  return JSON.stringify(data).replaceAll("<", "\\u003c");
}

export function organizationSchema() {
  return {
    "@context": "https://schema.org",
    "@type": "Organization",
    name: "cetra",
    url: SITE_URL,
    logo: `${SITE_URL}/favicon.svg`,
    sameAs: [GITHUB_URL, X_URL],
  };
}

export function websiteSchema() {
  return {
    "@context": "https://schema.org",
    "@type": "WebSite",
    name: "cetra",
    url: SITE_URL,
  };
}

/**
 * SoftwareApplication with Cloud offers from `plans` plus the free Self-hosted MIT offer.
 * @param {{ plans: readonly { name: string, priceMonthly: number }[] }} opts
 */
export function softwareApplicationSchema({ plans }) {
  return {
    "@context": "https://schema.org",
    "@type": "SoftwareApplication",
    name: "cetra",
    applicationCategory: "DeveloperApplication",
    operatingSystem: "Linux, macOS",
    url: SITE_URL,
    license: LICENSE_URL,
    offers: [
      ...plans.map((p) => ({
        "@type": "Offer",
        name: `cetra Cloud ${p.name}`,
        price: String(p.priceMonthly),
        priceCurrency: "USD",
        url: `${SITE_URL}/pricing/`,
      })),
      {
        "@type": "Offer",
        name: "Self-hosted (MIT)",
        price: "0",
        priceCurrency: "USD",
        url: `${SITE_URL}/self-hosting/`,
      },
    ],
  };
}

/** @param {readonly { question: string, answerText: string }[]} items */
export function faqPageSchema(items) {
  return {
    "@context": "https://schema.org",
    "@type": "FAQPage",
    mainEntity: items.map((item) => ({
      "@type": "Question",
      name: item.question,
      acceptedAnswer: { "@type": "Answer", text: item.answerText },
    })),
  };
}

/** @param {readonly { name: string, path: string }[]} crumbs */
export function breadcrumbSchema(crumbs) {
  return {
    "@context": "https://schema.org",
    "@type": "BreadcrumbList",
    itemListElement: crumbs.map((c, i) => ({
      "@type": "ListItem",
      position: i + 1,
      name: c.name,
      item: new URL(c.path, SITE_URL).href,
    })),
  };
}

/** @param {{ name: string, description: string, path: string }} opts */
export function webPageSchema({ name, description, path }) {
  return {
    "@context": "https://schema.org",
    "@type": "WebPage",
    name,
    description,
    url: new URL(path, SITE_URL).href,
  };
}

/** @param {{ headline: string, description: string, path: string }} opts */
export function techArticleSchema({ headline, description, path }) {
  return {
    "@context": "https://schema.org",
    "@type": "TechArticle",
    headline,
    description,
    url: new URL(path, SITE_URL).href,
    publisher: { "@type": "Organization", name: "cetra", url: SITE_URL },
  };
}

/**
 * @param {{
 *   headline: string,
 *   description: string,
 *   path: string,
 *   datePublished: string,
 *   image: string,
 *   authorName?: string,
 * }} opts
 */
export function blogPostingSchema({
  headline,
  description,
  path,
  datePublished,
  image,
  authorName = "cetra team",
}) {
  return {
    "@context": "https://schema.org",
    "@type": "BlogPosting",
    headline,
    description,
    url: new URL(path, SITE_URL).href,
    image: new URL(image, SITE_URL).href,
    datePublished,
    dateModified: datePublished,
    author: { "@type": "Organization", name: authorName, url: SITE_URL },
    publisher: {
      "@type": "Organization",
      name: "cetra",
      url: SITE_URL,
      logo: { "@type": "ImageObject", url: `${SITE_URL}/apple-touch-icon.png` },
    },
    mainEntityOfPage: { "@type": "WebPage", "@id": new URL(path, SITE_URL).href },
  };
}

/**
 * Valid indexable parent routes under /docs/ (non-existent folder prefixes like /docs/tracing/
 * are intentionally omitted so BreadcrumbList never emits 404 URLs).
 */
export const DOCS_PARENT_LABELS = {
  "/docs/": "Docs",
  "/docs/evaluation/": "Evaluation",
  "/docs/integrations/": "Integrations",
  "/docs/reference/": "Reference",
  "/docs/reference/python/": "Python SDK",
  "/docs/reference/typescript/": "TypeScript SDK",
  "/docs/reference/api/": "REST API",
};

/**
 * Builds valid BreadcrumbList entries for any /docs/... pathname (trailing slash normalized).
 * - Always starts with { name: "Home", path: "/" }.
 * - Includes each strictly-shorter ancestor prefix present in DOCS_PARENT_LABELS, in depth order.
 * - Ends with the current page: for "/docs/", ends at { name: "Docs", path: "/docs/" } (no duplicate "Overview");
 *   for any other valid DOCS_PARENT_LABELS exact match, uses its label; otherwise uses { name: pageTitle, path: normalized }.
 * @param {string} pathname
 * @param {string} pageTitle
 * @returns {{ name: string, path: string }[]}
 */
export function docsBreadcrumbs(pathname, pageTitle) {
  const normalized = pathname.endsWith("/") ? pathname : `${pathname}/`;
  /** @type {{ name: string, path: string }[]} */
  const crumbs = [{ name: "Home", path: "/" }];
  /** @type {Record<string, string>} */
  const labels = DOCS_PARENT_LABELS;
  const segments = normalized.split("/").filter(Boolean);
  let prefix = "/";
  for (let i = 0; i < segments.length - 1; i++) {
    prefix += `${segments[i]}/`;
    const label = labels[prefix];
    if (label) {
      crumbs.push({ name: label, path: prefix });
    }
  }
  const exactLabel = labels[normalized];
  crumbs.push({
    name: exactLabel ?? pageTitle,
    path: normalized,
  });
  return crumbs;
}

/**
 * Maps an integration docs page pathname + raw title + group to a sentence-case SEO title
 * (without " | cetra"). Returns null if pathname is not an integration subpage or group is absent.
 * - group === "Coding agents" -> `${rawTitle} cost tracking and tracing`
 * - group === "Migrating" -> `Migrate ${rawTitle.replace(/^Migrating\s+/i, "")} to cetra`
 * - all other groups -> `${rawTitle} tracing and observability`
 * @param {string} pathname
 * @param {string} rawTitle
 * @param {string | undefined} group
 * @returns {string | null}
 */
export function integrationSeoTitle(pathname, rawTitle, group) {
  const normalized = pathname.endsWith("/") ? pathname : `${pathname}/`;
  if (
    !normalized.startsWith("/docs/integrations/") ||
    normalized === "/docs/integrations/" ||
    !group
  ) {
    return null;
  }
  if (group === "Coding agents") {
    return `${rawTitle} cost tracking and tracing`;
  }
  if (group === "Migrating") {
    return `Migrate ${rawTitle.replace(/^Migrating\s+/i, "")} to cetra`;
  }
  return `${rawTitle} tracing and observability`;
}

const INTEGRATION_ROW = /^\| \[[^\]]+\]\((\/docs\/integrations\/[a-z0-9-]+\/)\) \|/;

/**
 * Parses `website/src/content/docs/docs/integrations/index.mdx` table rows under `## <Group>`
 * headings into a Map<href, group> covering all 136 integration/migration pages.
 * @param {string} mdx
 * @returns {Map<string, string>}
 */
export function parseIntegrationGroups(mdx) {
  /** @type {Map<string, string>} */
  const groups = new Map();
  let group = "";
  for (const line of mdx.split(/\r?\n/)) {
    if (line.startsWith("## ")) {
      group = line.slice(3).trim();
    } else if (group !== "" && line.startsWith("| [")) {
      const match = INTEGRATION_ROW.exec(line);
      if (match) {
        groups.set(match[1], group);
      }
    }
  }
  return groups;
}
