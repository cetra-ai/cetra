import { createReadStream, existsSync, readFileSync, statSync } from "node:fs";
import { extname, normalize, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { brotliCompressSync, gzipSync } from "node:zlib";
import sitemap from "@astrojs/sitemap";
import starlight from "@astrojs/starlight";
import { defineConfig } from "astro/config";
import starlightLinksValidator from "starlight-links-validator";
import starlightLlmsTxt from "starlight-llms-txt";
import starlightOpenAPI, { openAPISidebarGroups } from "starlight-openapi";
import starlightSidebarTopics from "starlight-sidebar-topics";
import { ALWAYS_NOINDEX, MARKETING_ROUTES } from "./src/marketing/routes.mjs";

const DEMO_DIST_DIR = resolve(fileURLToPath(new URL("../web/dist-demo", import.meta.url)));
const DEMO_MIME = {
  ".html": "text/html; charset=utf-8",
  ".js": "text/javascript; charset=utf-8",
  ".css": "text/css; charset=utf-8",
  ".svg": "image/svg+xml",
  ".ico": "image/x-icon",
  ".png": "image/png",
  ".webp": "image/webp",
  ".woff2": "font/woff2",
  ".json": "application/json; charset=utf-8",
};
const DEMO_COMPRESSIBLE = new Set([".html", ".js", ".css", ".svg", ".json"]);

/** Serves `../web/dist-demo` at `/demo/*` with Brotli/gzip during `astro dev` (same-origin preview). */
function serveDemoInDev() {
  const cache = new Map();
  return {
    name: "cetra-serve-demo-dev",
    configureServer(server) {
      server.middlewares.use((req, res, next) => {
        const rawUrl = req.url ?? "";
        const [pathname] = rawUrl.split("?");
        if (!pathname.startsWith("/demo/")) {
          next();
          return;
        }
        let rel;
        try {
          rel = normalize(decodeURIComponent(pathname.slice("/demo/".length))).replace(
            /^(\.\.[/\\])+/,
            "",
          );
        } catch {
          next();
          return;
        }
        const filePath = resolve(DEMO_DIST_DIR, rel === "" ? "index.html" : rel);
        if (
          !filePath.startsWith(`${DEMO_DIST_DIR}/`) ||
          !existsSync(filePath) ||
          statSync(filePath).isDirectory()
        ) {
          next();
          return;
        }
        const ext = extname(filePath);
        const contentType = DEMO_MIME[ext] ?? "application/octet-stream";
        const isHashed = /\/(assets|embed-assets|embed-trace-assets)\//.test(filePath);
        const cacheControl = isHashed ? "public, max-age=31536000, immutable" : "no-cache";
        const accept = String(req.headers["accept-encoding"] ?? "");
        const enc = DEMO_COMPRESSIBLE.has(ext)
          ? accept.includes("br")
            ? "br"
            : accept.includes("gzip")
              ? "gzip"
              : ""
          : "";
        if (enc) {
          const stat = statSync(filePath);
          const key = `${filePath}:${stat.mtimeMs}:${enc}`;
          let body = cache.get(key);
          if (!body) {
            const raw = readFileSync(filePath);
            body = enc === "br" ? brotliCompressSync(raw) : gzipSync(raw);
            cache.set(key, body);
          }
          res.writeHead(200, {
            "Content-Type": contentType,
            "Content-Encoding": enc,
            "Content-Length": body.length,
            "Cache-Control": cacheControl,
            Vary: "Accept-Encoding",
          });
          res.end(req.method === "HEAD" ? undefined : body);
          return;
        }
        const stat = statSync(filePath);
        res.writeHead(200, {
          "Content-Type": contentType,
          "Content-Length": stat.size,
          "Cache-Control": cacheControl,
        });
        if (req.method === "HEAD") res.end();
        else createReadStream(filePath).pipe(res);
      });
    },
  };
}

// The site is cetra.sh: the landing page at `/` (src/pages/index.astro) and the
// documentation under `/docs/` (src/content/docs/docs/), D-W-2.
export default defineConfig({
  site: "https://cetra.sh",
  trailingSlash: "always",
  vite: {
    plugins: [serveDemoInDev()],
  },
  integrations: [
    // Starlight adds its own sitemap unless one is present; this one leaves out noindex pages.
    sitemap({
      filter: (page) => !ALWAYS_NOINDEX.includes(new URL(page).pathname),
    }),
    starlight({
      title: "cetra",
      description:
        "Open-source LLM observability and evaluation that runs as one binary on one machine.",
      favicon: "/favicon.svg",
      disable404Route: true,
      // The docs have their own light and dark themes: Dark Reader turns itself off, and browsers'
      // automatic dark mode skips the pages before Starlight's theme script sets `color-scheme`.
      head: [
        { tag: "meta", attrs: { name: "darkreader-lock" } },
        { tag: "meta", attrs: { name: "color-scheme", content: "light dark" } },
        {
          tag: "link",
          attrs: { rel: "icon", href: "/favicon-48x48.png", type: "image/png", sizes: "48x48" },
        },
        {
          tag: "link",
          attrs: { rel: "apple-touch-icon", href: "/apple-touch-icon.png", sizes: "180x180" },
        },
      ],
      customCss: ["./src/styles/custom.css"],
      components: {
        // Docs SEO titles, default OG image, and JSON-LD structured data.
        Head: "./src/components/Head.astro",
        // "On this page" as wide as the left sidebar (Starlight's grows with the window).
        TwoColumnContent: "./src/components/TwoColumnContent.astro",
        // Title actions: copy or view the page as Markdown (D-AO-12).
        PageTitle: "./src/components/PageTitle.astro",
        // The site's header bar, with the docs' search and theme switch.
        Header: "./src/components/Header.astro",
        // Contextual conversion bar on integration docs pages.
        Footer: "./src/components/Footer.astro",
      },
      social: [
        { icon: "github", label: "GitHub", href: "https://github.com/cetra-ai/cetra" },
        { icon: "x.com", label: "X", href: "https://x.com/cetra_sh" },
      ],
      editLink: { baseUrl: "https://github.com/cetra-ai/cetra/edit/main/website/" },
      // CI checks out one commit; git dates would all be the same.
      lastUpdated: false,
      plugins: [
        starlightLinksValidator({
          exclude: ({ link }) => {
            const pathname = link.split(/[?#]/, 1)[0];
            return pathname === "/rss.xml" || MARKETING_ROUTES.includes(pathname);
          },
        }),
        starlightLlmsTxt({
          projectName: "cetra",
          description:
            "Open-source LLM observability and evaluation that runs as one binary on one machine. Traces over OpenTelemetry, scores, evaluators, datasets, experiments and alerts.",
        }),
        starlightOpenAPI([
          {
            base: "docs/reference/api",
            schema: "./src/generated/openapi.json",
            sidebar: {
              label: "Endpoints",
              collapsed: true,
              operations: { badges: true },
            },
          },
        ]),
        starlightSidebarTopics(
          [
            {
              label: "Docs",
              link: "/docs/",
              icon: "open-book",
              items: [
                { label: "Overview", link: "/docs/" },
                {
                  label: "Get started",
                  items: [
                    { label: "Quickstart", link: "/docs/get-started/quickstart/" },
                    { label: "Instrument your app", link: "/docs/get-started/instrument/" },
                    { label: "Navigating the UI", link: "/docs/get-started/ui/" },
                  ],
                },
                {
                  label: "Concepts",
                  items: [
                    { label: "Data model", link: "/docs/concepts/data-model/" },
                    { label: "How cetra works", link: "/docs/concepts/how-cetra-works/" },
                    {
                      label: "OpenTelemetry & semantic conventions",
                      link: "/docs/concepts/conventions/",
                    },
                  ],
                },
                {
                  label: "Tracing & Analytics",
                  items: [
                    { label: "Inspecting traces", link: "/docs/tracing/inspecting-traces/" },
                    { label: "Sessions & users", link: "/docs/tracing/sessions-and-users/" },
                    {
                      label: "Metadata, tags & releases",
                      link: "/docs/tracing/metadata-tags-releases/",
                    },
                    {
                      label: "Search, filters & saved views",
                      link: "/docs/tracing/search-and-filters/",
                    },
                    { label: "SQL analytics", link: "/docs/tracing/sql-analytics/" },
                    { label: "Dashboards", link: "/docs/tracing/dashboards/" },
                    { label: "Cost & tokens", link: "/docs/tracing/cost-and-tokens/" },
                    { label: "Media", link: "/docs/tracing/media/" },
                    {
                      label: "Privacy, masking & sampling",
                      link: "/docs/tracing/privacy-and-sampling/",
                    },
                  ],
                },
                {
                  label: "Evaluation",
                  items: [
                    { label: "Evaluation overview", link: "/docs/evaluation/" },
                    {
                      label: "Scores & human annotation",
                      link: "/docs/evaluation/scores-and-annotation/",
                    },
                    { label: "Evaluators & LLM judges", link: "/docs/evaluation/evaluators/" },
                    {
                      label: "Online evaluation & issues",
                      link: "/docs/evaluation/online-evaluation-and-issues/",
                    },
                    {
                      label: "Prompts & Playground",
                      link: "/docs/evaluation/prompts-and-playground/",
                    },
                    {
                      label: "Datasets & experiments",
                      link: "/docs/evaluation/datasets-and-experiments/",
                    },
                  ],
                },
                {
                  label: "Platform & Support",
                  items: [
                    { label: "Alerts", link: "/docs/platform/alerts/" },
                    {
                      label: "MCP server, Assistant & AI docs",
                      link: "/docs/platform/ai-and-mcp/",
                    },
                    {
                      label: "Organizations, roles & credentials",
                      link: "/docs/platform/organizations-and-access/",
                    },
                    {
                      label: "Enterprise SSO, SCIM & audit log",
                      link: "/docs/platform/enterprise-sso-and-audit/",
                    },
                    {
                      label: "Data retention & deletion",
                      link: "/docs/platform/data-retention-and-deletion/",
                    },
                    { label: "Plans & licence", link: "/docs/platform/plans-and-licence/" },
                    {
                      label: "Troubleshooting & support",
                      link: "/docs/platform/troubleshooting-and-support/",
                    },
                    { label: "Changelog", link: "/docs/platform/changelog/" },
                  ],
                },
                {
                  label: "Self-hosting",
                  items: [
                    { label: "Deploy", link: "/docs/self-hosting/deploy/" },
                    { label: "Configure", link: "/docs/self-hosting/configure/" },
                    { label: "Operate", link: "/docs/self-hosting/operate/" },
                    {
                      label: "Security & telemetry",
                      link: "/docs/self-hosting/security-and-telemetry/",
                    },
                  ],
                },
              ],
            },
            {
              label: "Integrations",
              link: "/docs/integrations/",
              icon: "puzzle",
              items: [
                { label: "All integrations", link: "/docs/integrations/" },
                {
                  label: "Providers",
                  collapsed: true,
                  items: [
                    { label: "Amazon Bedrock", link: "/docs/integrations/bedrock/" },
                    { label: "Anthropic", link: "/docs/integrations/anthropic/" },
                    { label: "Azure OpenAI", link: "/docs/integrations/azure-openai/" },
                    { label: "Baidu Qianfan", link: "/docs/integrations/qianfan/" },
                    { label: "Baseten", link: "/docs/integrations/baseten/" },
                    { label: "BytePlus ModelArk", link: "/docs/integrations/byteplus/" },
                    { label: "Cerebras", link: "/docs/integrations/cerebras/" },
                    {
                      label: "Cloudflare Workers AI",
                      link: "/docs/integrations/cloudflare-workers-ai/",
                    },
                    { label: "Cohere", link: "/docs/integrations/cohere/" },
                    { label: "CometAPI", link: "/docs/integrations/cometapi/" },
                    { label: "Databricks", link: "/docs/integrations/databricks/" },
                    { label: "DeepInfra", link: "/docs/integrations/deepinfra/" },
                    { label: "DeepSeek", link: "/docs/integrations/deepseek/" },
                    { label: "Doubleword", link: "/docs/integrations/doubleword/" },
                    { label: "Fireworks AI", link: "/docs/integrations/fireworks/" },
                    { label: "Google Gen AI", link: "/docs/integrations/google-genai/" },
                    { label: "Groq", link: "/docs/integrations/groq/" },
                    {
                      label: "Hugging Face Inference Providers",
                      link: "/docs/integrations/hugging-face/",
                    },
                    { label: "Hyperbolic", link: "/docs/integrations/hyperbolic/" },
                    { label: "IBM watsonx.ai", link: "/docs/integrations/watsonx/" },
                    { label: "LiteLLM", link: "/docs/integrations/litellm/" },
                    { label: "MiniMax", link: "/docs/integrations/minimax/" },
                    { label: "Mistral AI", link: "/docs/integrations/mistral/" },
                    { label: "Moonshot AI (Kimi)", link: "/docs/integrations/moonshot/" },
                    { label: "Nebius AI Studio", link: "/docs/integrations/nebius/" },
                    { label: "Novita AI", link: "/docs/integrations/novita/" },
                    { label: "NVIDIA NIM", link: "/docs/integrations/nvidia-nim/" },
                    { label: "Ollama", link: "/docs/integrations/ollama/" },
                    { label: "OpenAI", link: "/docs/integrations/openai/" },
                    { label: "OpenRouter", link: "/docs/integrations/openrouter/" },
                    { label: "Perplexity", link: "/docs/integrations/perplexity/" },
                    {
                      label: "Qwen (Alibaba Cloud Model Studio)",
                      link: "/docs/integrations/qwen/",
                    },
                    { label: "SambaNova", link: "/docs/integrations/sambanova/" },
                    { label: "Sarvam AI", link: "/docs/integrations/sarvam/" },
                    { label: "Together AI", link: "/docs/integrations/together/" },
                    { label: "Vertex AI", link: "/docs/integrations/vertex-ai/" },
                    { label: "vLLM", link: "/docs/integrations/vllm/" },
                    { label: "Volcengine Ark", link: "/docs/integrations/volcengine/" },
                    { label: "xAI", link: "/docs/integrations/xai/" },
                    { label: "Z.ai (GLM)", link: "/docs/integrations/z-ai/" },
                  ],
                },
                {
                  label: "Gateways",
                  collapsed: true,
                  items: [
                    { label: "Bifrost", link: "/docs/integrations/bifrost/" },
                    {
                      label: "Cloudflare AI Gateway",
                      link: "/docs/integrations/cloudflare-ai-gateway/",
                    },
                    { label: "Envoy AI Gateway", link: "/docs/integrations/envoy-ai-gateway/" },
                    { label: "Helicone", link: "/docs/integrations/helicone/" },
                    { label: "Kong AI Gateway", link: "/docs/integrations/kong/" },
                    { label: "LiteLLM Proxy", link: "/docs/integrations/litellm-proxy/" },
                    { label: "Portkey", link: "/docs/integrations/portkey/" },
                    { label: "TrueFoundry", link: "/docs/integrations/truefoundry/" },
                    { label: "Vercel AI Gateway", link: "/docs/integrations/vercel-ai-gateway/" },
                  ],
                },
                {
                  label: "Frameworks",
                  items: [
                    { label: "AG2", link: "/docs/integrations/ag2/" },
                    { label: "Agent Spec", link: "/docs/integrations/agent-spec/" },
                    { label: "Agno", link: "/docs/integrations/agno/" },
                    { label: "aisuite", link: "/docs/integrations/aisuite/" },
                    { label: "Atomic Agents", link: "/docs/integrations/atomic-agents/" },
                    { label: "AutoGen", link: "/docs/integrations/autogen/" },
                    { label: "Bedrock AgentCore", link: "/docs/integrations/bedrock-agentcore/" },
                    { label: "BeeAI Framework", link: "/docs/integrations/beeai/" },
                    { label: "Claude Agent SDK", link: "/docs/integrations/claude-agent-sdk/" },
                    { label: "Cloudflare Agents", link: "/docs/integrations/cloudflare-agents/" },
                    { label: "CrewAI", link: "/docs/integrations/crewai/" },
                    { label: "Deep Agents", link: "/docs/integrations/deepagents/" },
                    { label: "DSPy", link: "/docs/integrations/dspy/" },
                    { label: "eve", link: "/docs/integrations/eve/" },
                    { label: "Flue", link: "/docs/integrations/flue/" },
                    { label: "Google ADK", link: "/docs/integrations/google-adk/" },
                    { label: "Graphite", link: "/docs/integrations/graphite/" },
                    { label: "Guardrails AI", link: "/docs/integrations/guardrails/" },
                    { label: "Haystack", link: "/docs/integrations/haystack/" },
                    { label: "Instructor", link: "/docs/integrations/instructor/" },
                    { label: "LangChain", link: "/docs/integrations/langchain/" },
                    { label: "LangGraph", link: "/docs/integrations/langgraph/" },
                    { label: "LlamaIndex", link: "/docs/integrations/llama-index/" },
                    { label: "Mastra", link: "/docs/integrations/mastra/" },
                    {
                      label: "Microsoft Agent Framework",
                      link: "/docs/integrations/agent-framework/",
                    },
                    { label: "Mirascope", link: "/docs/integrations/mirascope/" },
                    {
                      label: "NVIDIA NeMo Agent Toolkit",
                      link: "/docs/integrations/nemo-agent-toolkit/",
                    },
                    { label: "OpenAI Agents SDK", link: "/docs/integrations/openai-agents/" },
                    { label: "OpenHands", link: "/docs/integrations/openhands/" },
                    { label: "Pydantic AI", link: "/docs/integrations/pydantic-ai/" },
                    { label: "Semantic Kernel", link: "/docs/integrations/semantic-kernel/" },
                    { label: "smolagents", link: "/docs/integrations/smolagents/" },
                    { label: "Strands Agents", link: "/docs/integrations/strands/" },
                    { label: "TanStack AI", link: "/docs/integrations/tanstack-ai/" },
                    { label: "Temporal", link: "/docs/integrations/temporal/" },
                    { label: "Vercel AI SDK", link: "/docs/integrations/vercel-ai-sdk/" },
                    { label: "VoltAgent", link: "/docs/integrations/voltagent/" },
                    { label: "Spring AI", link: "/docs/integrations/spring-ai/" },
                    { label: "LangChain4j", link: "/docs/integrations/langchain4j/" },
                    {
                      label: "Quarkus LangChain4j",
                      link: "/docs/integrations/quarkus-langchain4j/",
                    },
                    { label: "Koog", link: "/docs/integrations/koog/" },
                    {
                      label: "Microsoft.Extensions.AI",
                      link: "/docs/integrations/extensions-ai/",
                    },
                    { label: "Genkit Go", link: "/docs/integrations/genkit-go/" },
                    { label: "openai-go", link: "/docs/integrations/openai-go/" },
                    { label: "ruby_llm", link: "/docs/integrations/ruby-llm/" },
                    { label: "rig", link: "/docs/integrations/rig/" },
                    { label: "Arconia", link: "/docs/integrations/arconia/" },
                  ],
                },
                {
                  label: "Apps and tools",
                  collapsed: true,
                  items: [
                    {
                      label: "Azure AI Evaluation",
                      link: "/docs/integrations/azure-ai-evaluation/",
                    },
                    { label: "Browser Use", link: "/docs/integrations/browser-use/" },
                    { label: "Cleanlab", link: "/docs/integrations/cleanlab/" },
                    { label: "Cognee", link: "/docs/integrations/cognee/" },
                    { label: "EverOS", link: "/docs/integrations/everos/" },
                    { label: "Gradio", link: "/docs/integrations/gradio/" },
                    {
                      label: "Harbor and Terminal-Bench",
                      link: "/docs/integrations/harbor/",
                    },
                    { label: "Langflow", link: "/docs/integrations/langflow/" },
                    { label: "LiveKit Agents", link: "/docs/integrations/livekit-agents/" },
                    { label: "LobeChat", link: "/docs/integrations/lobechat/" },
                    { label: "MCP", link: "/docs/integrations/mcp/" },
                    { label: "n8n", link: "/docs/integrations/n8n/" },
                    { label: "OpenLIT", link: "/docs/integrations/openlit/" },
                    { label: "Pipecat", link: "/docs/integrations/pipecat/" },
                    { label: "Pixeltable", link: "/docs/integrations/pixeltable/" },
                    { label: "Prompt Flow", link: "/docs/integrations/prompt-flow/" },
                    { label: "Promptfoo", link: "/docs/integrations/promptfoo/" },
                    { label: "Ragas", link: "/docs/integrations/ragas/" },
                    { label: "Stagehand", link: "/docs/integrations/stagehand/" },
                    { label: "UQLM", link: "/docs/integrations/uqlm/" },
                    { label: "Vector databases", link: "/docs/integrations/vector-databases/" },
                  ],
                },
                {
                  label: "Coding agents",
                  items: [
                    { label: "Claude Code", link: "/docs/integrations/claude-code/" },
                    { label: "Codex CLI", link: "/docs/integrations/codex/" },
                    { label: "Gemini CLI", link: "/docs/integrations/gemini-cli/" },
                    { label: "Qwen Code", link: "/docs/integrations/qwen-code/" },
                    { label: "Pi", link: "/docs/integrations/pi/" },
                    { label: "OpenClaw", link: "/docs/integrations/openclaw/" },
                    { label: "OpenCode", link: "/docs/integrations/opencode/" },
                    { label: "Goose", link: "/docs/integrations/goose/" },
                    { label: "Oh My Pi", link: "/docs/integrations/oh-my-pi/" },
                    { label: "Augment Code", link: "/docs/integrations/augment-code/" },
                    { label: "Devin SDK", link: "/docs/integrations/devin-sdk/" },
                    { label: "Omnigent", link: "/docs/integrations/omnigent/" },
                    { label: "GitHub Copilot", link: "/docs/integrations/copilot/" },
                    { label: "Hermes Agent", link: "/docs/integrations/hermes-agent/" },
                  ],
                },
                {
                  label: "Instrumentation libraries",
                  items: [
                    { label: "OpenInference", link: "/docs/integrations/openinference/" },
                    { label: "OpenLLMetry", link: "/docs/integrations/openllmetry/" },
                    {
                      label: "OpenTelemetry GenAI",
                      link: "/docs/integrations/opentelemetry-genai/",
                    },
                  ],
                },
                {
                  label: "Migrating",
                  items: [
                    { label: "From Arize Phoenix", link: "/docs/integrations/from-phoenix/" },
                    { label: "From Braintrust", link: "/docs/integrations/from-braintrust/" },
                    { label: "From Helicone", link: "/docs/integrations/from-helicone/" },
                    { label: "From Laminar", link: "/docs/integrations/from-laminar/" },
                    { label: "From Langfuse", link: "/docs/integrations/from-langfuse/" },
                    { label: "From LangSmith", link: "/docs/integrations/from-langsmith/" },
                    { label: "From Opik", link: "/docs/integrations/from-opik/" },
                  ],
                },
              ],
            },
            {
              label: "Reference",
              id: "reference",
              link: "/docs/reference/",
              icon: "document",
              items: [
                { label: "Overview", link: "/docs/reference/" },
                {
                  label: "Python SDK",
                  items: [
                    { label: "Install and configure", link: "/docs/reference/python/" },
                    { label: "Tracing", link: "/docs/reference/python/tracing/" },
                    { label: "Context", link: "/docs/reference/python/context/" },
                    {
                      label: "Scores, datasets and experiments",
                      link: "/docs/reference/python/scores-datasets-experiments/",
                    },
                    { label: "OpenTelemetry", link: "/docs/reference/python/opentelemetry/" },
                    { label: "API", link: "/docs/reference/python/api/" },
                  ],
                },
                {
                  label: "TypeScript SDK",
                  items: [
                    { label: "Install and configure", link: "/docs/reference/typescript/" },
                    { label: "Tracing", link: "/docs/reference/typescript/tracing/" },
                    { label: "Context", link: "/docs/reference/typescript/context/" },
                    {
                      label: "Scores, datasets and experiments",
                      link: "/docs/reference/typescript/scores-datasets-experiments/",
                    },
                    { label: "OpenTelemetry", link: "/docs/reference/typescript/opentelemetry/" },
                    { label: "Runtimes", link: "/docs/reference/typescript/runtimes/" },
                    { label: "API", link: "/docs/reference/typescript/api/" },
                  ],
                },
                {
                  label: "REST API",
                  items: [
                    { label: "Overview", link: "/docs/reference/api/overview/" },
                    ...openAPISidebarGroups,
                  ],
                },
                { label: "OTLP endpoint", link: "/docs/reference/otlp/" },
                { label: "CLI", link: "/docs/reference/cli/" },
                { label: "cetra-cli", link: "/docs/reference/cetra-cli/" },
                { label: "Span attributes", link: "/docs/reference/attributes/" },
                { label: "Filter language", link: "/docs/reference/filter-language/" },
                { label: "SQL schema", link: "/docs/reference/sql-schema/" },
              ],
            },
          ],
          { topics: { reference: ["/docs/reference/api/**"] } },
        ),
      ],
    }),
  ],
});
