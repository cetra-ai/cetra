import { findResult, formatEntry } from "./benchmarks.mjs";

/**
 * @typedef {{ question: string, answerText: string, link?: { label: string, href: string } }} FaqItem
 */

/**
 * Returns the 7 homepage FAQ items with live benchmark figures interpolated.
 * @param {import("./benchmarks.mjs").Benchmarks} b
 * @returns {FaqItem[]}
 */
export function homeFaqItems(b) {
  const ingest = findResult(b, "ingest-rate");
  const lag = findResult(b, "visibility-lag");

  return [
    {
      question: "Will one machine handle my traffic?",
      answerText: `cetra is built for analytical queries over many spans. Recent spans stay in memory; older ones go to compressed columnar files that queries scan in parallel, on local disk or in S3. On the benchmark machine it took in ${formatEntry(ingest.values.cetra, ingest.unit)} with no rejected span, and new spans showed in the trace list after about ${formatEntry(lag.values.cetra, lag.unit)} while ingesting at 21,000 spans/s.`,
      link: { label: "See the benchmarks", href: "/benchmarks/" },
    },
    {
      question: "What's included in the single binary?",
      answerText:
        "cetra ships with organizations and projects, roles, OpenID Connect sign-in, API keys, LLM judges, annotation queues, datasets, experiments, prompts and a playground, issue detection, alerts, an AI assistant, a SQL console and an MCP server. One binary is how it is packaged, not a limit on what it does.",
    },
    {
      question: "What if the project stops?",
      answerText:
        "The core and storage format are MIT-licensed, and your traces sit on your own disk or S3 bucket with export built in.",
    },
    {
      question: "Cloud or self-hosted?",
      answerText:
        "Self-host when traces must stay in your infrastructure, or when you don't want a usage bill. Use cetra Cloud when you don't want to run anything. The software is the same.",
    },
    {
      question: "Which features are on the Free plan?",
      answerText:
        "All of the product: prompts, the playground, annotation queues, issues, the assistant, evaluations and alerts, with limits on how many you set up. Features that call an LLM use your own LLM connection, so your provider bills those tokens. Self-hosted cetra has all of them with no limits. Single sign-on and project roles are the paid Teams add-on.",
    },
    {
      question: "Which frameworks work?",
      answerText:
        "Anything that sends OpenTelemetry, with helpers for OpenAI, Anthropic, LangChain, LlamaIndex, the Vercel AI SDK, the OpenAI Agents SDK and more.",
      link: { label: "See the integrations", href: "/docs/integrations/" },
    },
    {
      question: "Can it trace my coding agents?",
      answerText:
        "Yes. Claude Code, Codex, Gemini CLI, GitHub Copilot, Qwen Code, Pi, OpenClaw, OpenCode, Goose and Oh My Pi send their traces to cetra, and all 10 are supported by cetra agents setup (writing config or printing the setup lines; Codex also asks you to trust its hook once). You see API-equivalent cost per person, and per repository and branch where the agent reports them.",
      link: { label: "Set up Claude Code", href: "/docs/integrations/claude-code/" },
    },
  ];
}

/** @type {readonly FaqItem[]} */
export const PRICING_FAQ = [
  {
    question: "What is a unit?",
    answerText:
      "One span or one score sent to cetra. A trace with 20 spans is 20 units. Scores from your LLM judges count too; the spans of the judge calls do not.",
  },
  {
    question: "How do volume discounts work?",
    answerText:
      "Usage above your plan's included units is tiered automatically each month: $4 per 100,000 units up to 10M, $3 per 100,000 from 10M to 50M, and $2 per 100,000 above 50M. You can set a hard spend cap on any paid plan so ingestion stops at your limit.",
  },
  {
    question: "What happens at the limit?",
    answerText:
      "On Free, cetra stops accepting new spans and scores for the rest of the month and tells you why. On paid plans, ingestion continues and the extra units are billed, unless you set a spend cap.",
  },
  {
    question: 'What does "history" mean?',
    answerText:
      "How far back you can see your data. Older data is hidden, and an upgrade shows it again. It is deleted 30 days after it leaves the window.",
  },
  {
    question: "Who counts as a seat?",
    answerText: "Owners, admins and members. Viewers are free and unlimited.",
  },
  {
    question: "Is self-hosted cetra limited?",
    answerText:
      "No. Without a licence key it has every core feature and no limits on volume, seats or retention. The licence adds single sign-on with OpenID Connect or SAML, project roles, audit logs, SCIM and email support.",
  },
];
