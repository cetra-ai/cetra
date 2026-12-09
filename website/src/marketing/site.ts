// Every URL and repeated string of the marketing site, in one place (design §3 "Links out").

export const SITE_URL = "https://cetra.sh";
export const GITHUB_REPO = "cetra-ai/cetra";
export const GITHUB_URL = `https://github.com/${GITHUB_REPO}`;
export const X_HANDLE = "@cetra_sh";
export const X_URL = "https://x.com/cetra_sh";
export const LICENSE_URL = `${GITHUB_URL}/blob/main/LICENSE`;
export const DOCS_URL = "/docs/";
export const STATUS_URL = "https://status.cetra.sh";
export const CONTACT_EMAIL = "hello@cetra.sh";
export const SECURITY_EMAIL = "security@cetra.sh";

/** Below this the header shows "GitHub" without a number. */
export const MIN_STARS_SHOWN = 50;

/**
 * The cloud. Sources: the control plane's routes `/signup` and `/login` on `app.cetra.sh`
 * (cetra-control `web/src/routes/`), the status page `status.cetra.sh` (cetra-control docs).
 */
export const CLOUD = {
  signup: "https://app.cetra.sh/signup",
  login: "https://app.cetra.sh/login",
  /** The legal pages; `cetra.sh/privacy` and `cetra.sh/terms` redirect there (`public/_redirects`). */
  privacy: "https://app.cetra.sh/privacy",
  terms: "https://app.cetra.sh/terms",
  /** The regions the cloud offers today (design §9.4; us1 from D-Q-121 in cetra-control). */
  regions: ["EU (eu1)", "US (us1)"],
} as const;

/**
 * Builds an attributed cetra Cloud sign-up URL, preserving any plan/addon query
 * string (e.g. `?plan=pro&addons=teams`) and appending `ref=<surface>`.
 */
export function signupUrl(ref: string, extraQuery = ""): string {
  const url = new URL(CLOUD.signup);
  if (extraQuery) {
    const cleaned = extraQuery.startsWith("?") ? extraQuery.slice(1) : extraQuery;
    for (const [key, value] of new URLSearchParams(cleaned)) {
      url.searchParams.set(key, value);
    }
  }
  url.searchParams.set("ref", ref);
  return url.href;
}

/** The self-host install commands shown in the copy box (docs: /docs/self-hosting/deploy/). */
export const INSTALL_COMMANDS = [
  {
    label: "macOS / Linux",
    command: "curl -fsSL https://cetra.sh/install.sh | sh",
  },
  {
    label: "Docker",
    command:
      "docker run -p 127.0.0.1:8080:8080 -p 127.0.0.1:4318:4318 -v cetra-data:/data -e CETRA_PUBLIC_URL=http://localhost:8080 ghcr.io/cetra-ai/cetra:latest",
  },
] as const;

export interface NavItem {
  label: string;
  href: string;
  /** Shown only when this marketing route exists (routes.mjs). Absent: always shown. */
  route?: string;
}

export interface SolutionNavItem extends NavItem {
  desc: string;
}

export const SOLUTIONS_NAV: SolutionNavItem[] = [
  {
    label: "AI agents",
    desc: "Traces, sessions & cost for production agents",
    href: "/ai-agents/",
    route: "/ai-agents/",
  },
  {
    label: "Coding agents",
    desc: "Spend, MCP tools & audit across 14 agents",
    href: "/coding-agents/",
    route: "/coding-agents/",
  },
  {
    label: "LLM evaluation",
    desc: "Budgeted judges, issues & CI gates",
    href: "/llm-evaluation/",
    route: "/llm-evaluation/",
  },
  {
    label: "OpenTelemetry",
    desc: "Zero-rewrite OTLP HTTP & gRPC backend",
    href: "/opentelemetry/",
    route: "/opentelemetry/",
  },
  {
    label: "MCP server",
    desc: "Let Claude Code & Cursor debug prod",
    href: "/mcp-server/",
    route: "/mcp-server/",
  },
  {
    label: "Self-hosting",
    desc: "One MIT Rust binary on one machine",
    href: "/self-hosting/",
    route: "/self-hosting/",
  },
];

export const NAV: NavItem[] = [
  { label: "Pricing", href: "/pricing/", route: "/pricing/" },
  { label: "Integrations", href: "/integrations/", route: "/integrations/" },
  { label: "Benchmarks", href: "/benchmarks/", route: "/benchmarks/" },
  { label: "Compare", href: "/compare/", route: "/compare/" },
  { label: "Docs", href: DOCS_URL },
];

export interface FooterColumn {
  title: string;
  links: NavItem[];
}

export const FOOTER: FooterColumn[] = [
  {
    title: "Product",
    links: [
      { label: "Pricing", href: "/pricing/", route: "/pricing/" },
      { label: "Self-hosting", href: "/self-hosting/", route: "/self-hosting/" },
      { label: "Security", href: "/security/", route: "/security/" },
      { label: "Integrations", href: "/integrations/", route: "/integrations/" },
      { label: "Benchmarks", href: "/benchmarks/", route: "/benchmarks/" },
      { label: "Compare", href: "/compare/", route: "/compare/" },
    ],
  },
  {
    title: "Solutions",
    links: [
      { label: "AI agents", href: "/ai-agents/", route: "/ai-agents/" },
      { label: "Coding agents", href: "/coding-agents/", route: "/coding-agents/" },
      { label: "OpenTelemetry", href: "/opentelemetry/", route: "/opentelemetry/" },
      { label: "LLM evaluation", href: "/llm-evaluation/", route: "/llm-evaluation/" },
      { label: "MCP server", href: "/mcp-server/", route: "/mcp-server/" },
    ],
  },
  {
    title: "Developers",
    links: [
      { label: "Docs", href: DOCS_URL },
      { label: "Quick start", href: "/docs/get-started/quickstart/" },
      { label: "Self-hosting guide", href: "/docs/self-hosting/deploy/" },
      { label: "API reference", href: "/docs/reference/api/overview/" },
      { label: "Blog", href: "/blog/", route: "/blog/" },
      { label: "GitHub", href: GITHUB_URL },
    ],
  },
  {
    title: "Company",
    links: [
      { label: "Contact", href: "/contact/", route: "/contact/" },
      { label: "X (Twitter)", href: X_URL },
      { label: "Status", href: STATUS_URL },
      { label: "Licence", href: LICENSE_URL },
      { label: "Privacy", href: CLOUD.privacy },
      { label: "Terms", href: CLOUD.terms },
    ],
  },
];
