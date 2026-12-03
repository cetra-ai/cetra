/**
 * The tested examples of the README and the docs site (T13, D-W-6). Each
 * function marked with a `// example:<name>` comment has twin blocks in
 * README.md (preceded by an `example:<name>` HTML comment) and in the site
 * pages (preceded by an `example:<name>` MDX comment). examples.test.ts runs
 * every function against `startMemory` and checks the texts are
 * byte-identical (the body, dedented). Bodies therefore contain no `import`
 * statements: the pages show imports once, above the first block.
 *
 * Not part of the build (no entry imports this file); type-checked by
 * tsconfig.test.json only.
 */

import Anthropic from "@anthropic-ai/sdk";
import * as callbacksManager from "@langchain/core/callbacks/manager";
import OpenAI from "openai";

import { aiTelemetry } from "./ai.js";
import { anthropic } from "./anthropic.js";
import { withContext } from "./context.js";
import { langchain } from "./langchain.js";
import { withLlmSpan } from "./llm.js";
import { openai } from "./openai.js";
import { flush, init } from "./runtime.js";
import { score } from "./scores.js";
import { observe, withSpan } from "./span.js";

// example:quick-start
export async function quickStart(): Promise<void> {
  init({ apiKey: process.env.CETRA_API_KEY });
  const searchDocs = observe(({ query }: { query: string }) => `results for ${query}`, {
    kind: "tool",
    name: "search_docs",
  });
  searchDocs({ query: "pricing" });
  await flush();
}

// example:with-llm-span
export function withLlmSpanExample(): void {
  withLlmSpan(
    "chat",
    {
      provider: "openai",
      model: "gpt-4o-mini",
      inputMessages: [{ role: "user", content: "hi" }],
      params: { temperature: 0.2 },
    },
    (span) => {
      span.setOutputMessages([{ role: "assistant", content: "hello" }]);
      span.setUsage({ inputTokens: 12, outputTokens: 3 });
    },
  );
}

// example:with-context
export function withContextExample(): void {
  const turn = observe(({ question }: { question: string }) => `answered: ${question}`, {
    name: "turn",
  });
  withContext({ sessionId: "chat-42", userId: "u-17", tags: ["beta"] }, () =>
    turn({ question: "why?" }),
  );
}

// example:score
export function scoreExample(): string | undefined {
  // The returned id is yours to keep: pass it back as `scoreId` to update.
  const id = score({ name: "helpful", value: 0.8, sessionId: "chat-42", reason: "human review" });
  return id;
}

// example:ai-telemetry
export function aiTelemetryExample(): void {
  // Pass `telemetry` as `experimental_telemetry` to the Vercel AI SDK; the
  // tracer it hands out is the cetra one, so AI spans land in cetra.
  const telemetry = aiTelemetry({ sessionId: "chat-42", functionId: "chat" });
  telemetry.tracer?.startSpan("ai.chat").end();
}

// example:integration-openai
export function integrationOpenai(): void {
  init({ apiKey: process.env.CETRA_API_KEY, instrument: [openai(OpenAI)] });
}

// example:integration-anthropic
export function integrationAnthropic(): void {
  init({ apiKey: process.env.CETRA_API_KEY, instrument: [anthropic(Anthropic)] });
}

// example:integration-langchain
export function integrationLangchain(): void {
  init({ apiKey: process.env.CETRA_API_KEY, instrument: [langchain(callbacksManager)] });
}

// example:quickstart-nested
export async function quickstartNested(): Promise<void> {
  init({ apiKey: process.env.CETRA_API_KEY });

  const searchDocs = observe(
    (query: string) => [`WAL appends are fsynced before acknowledging writes (${query}).`],
    { kind: "tool", name: "search_docs" },
  );

  const answer = observe(
    (question: string) => {
      const docs = searchDocs(question);
      return withLlmSpan(
        "draft_answer",
        {
          provider: "openai",
          model: "gpt-4o-mini",
          inputMessages: [{ role: "user", content: `${question}\nContext: ${docs[0]}` }],
        },
        (span) => {
          const reply = `According to the docs: ${docs[0]}`;
          span.setOutputMessages([{ role: "assistant", content: reply }]);
          span.setUsage({ inputTokens: 42, outputTokens: 18 });
          return reply;
        },
      );
    },
    { name: "answer_question" },
  );

  answer("How does WAL durability work?");
  await flush();
}

// example:instrument-observe
export async function instrumentObserve(): Promise<void> {
  init({ apiKey: process.env.CETRA_API_KEY });

  const fetchContext = observe(
    (query: string, topK: number = 3) =>
      Array.from({ length: topK }, (_, i) => `passage-${i} for ${query}`),
    { kind: "retriever", name: "fetch_context" },
  );

  const handleTicket = observe(
    (question: string) => {
      const passages = fetchContext(question);
      return `Drafted answer using ${passages.length} passages.`;
    },
    { kind: "agent", name: "support_agent" },
  );

  handleTicket("How do I rotate an API key?");
  await flush();
}

// example:instrument-manual
export async function instrumentManual(): Promise<void> {
  init({ apiKey: process.env.CETRA_API_KEY });

  withSpan("rerank_passages", { kind: "reranker", input: { count: 10 } }, (span) => {
    const topDocs = ["doc-4", "doc-1"];
    span.setMetadata({ reranker: "bge-reranker-v2" });
    span.setOutput(topDocs);
  });

  withLlmSpan(
    "local_vllm_chat",
    {
      provider: "vllm",
      model: "llama-3.3-70b",
      inputMessages: [{ role: "user", content: "Summarize doc-4 in one sentence." }],
      params: { temperature: 0.2 },
    },
    (span) => {
      span.recordFirstToken();
      span.setOutputMessages([{ role: "assistant", content: "doc-4 explains key rotation." }]);
      span.setUsage({ inputTokens: 180, outputTokens: 12 });
    },
  );

  await flush();
}

// example:sessions-context
export async function sessionsContext(): Promise<void> {
  init({ apiKey: process.env.CETRA_API_KEY });

  const reply = observe((message: string) => `Handled: ${message}`, {
    kind: "agent",
    name: "support_turn",
  });

  withContext(
    {
      sessionId: "sess-9041",
      userId: "usr_42",
      metadata: {
        "user.name": "Ada Lovelace",
        "user.plan": "pro",
        "user.country": "GB",
      },
    },
    () => reply("Can I schedule a weekly CSV export?"),
  );

  await flush();
}

// example:metadata-tags
export async function metadataTags(): Promise<void> {
  init({
    apiKey: process.env.CETRA_API_KEY,
    environment: "production",
    release: "2026.12.03",
  });

  withContext(
    {
      tags: ["support", "rag-v2"],
      metadata: { customer: "acme", region: "eu-west" },
    },
    () => {
      withSpan("retrieve_docs", { kind: "retriever", input: "export traces" }, (span) => {
        span.setMetadata({ index: "docs-en", top_k: 5 });
        span.setOutput(["export-csv.md", "sql-api.md"]);
      });
    },
  );

  await flush();
}

// example:privacy-mask
export async function privacyMask(): Promise<void> {
  const EMAIL = /[A-Z0-9._%+-]+@[A-Z0-9.-]+\.[A-Z]{2,}/gi;

  function redact(value: unknown): unknown {
    if (typeof value === "string") {
      return value.replace(EMAIL, "[email]");
    }
    if (Array.isArray(value)) {
      return value.map(redact);
    }
    if (value !== null && typeof value === "object") {
      return Object.fromEntries(Object.entries(value).map(([k, v]) => [k, redact(v)]));
    }
    return value;
  }

  init({ apiKey: process.env.CETRA_API_KEY, mask: redact });

  const draftReply = observe((prompt: string) => `Sent receipt to ${prompt}`, {
    name: "draft_reply",
  });

  draftReply("Contact billing@acme.example for invoice #1042.");
  await flush();
}

// example:privacy-export-filter
export async function privacyExportFilter(): Promise<void> {
  init({
    apiKey: process.env.CETRA_API_KEY,
    useGlobalProvider: true,
    exportFilter: (span) => span.name !== "GET /healthz",
  });

  withSpan("GET /healthz", { kind: "chain" }, () => "ok");
  withSpan("answer_question", { kind: "agent" }, () => "done");
  await flush();
}

// example:eval-score
export async function evalScore(): Promise<void> {
  init({ apiKey: process.env.CETRA_API_KEY });

  const traceId = withSpan("answer_question", { input: "How do I export Parquet?" }, (span) => {
    span.setOutput("Run `cetra query --format parquet -o out.parquet ...`.");
    return span.traceId;
  });

  const scoreId = score({
    name: "helpfulness",
    value: 0.9,
    traceId,
    reason: "Answered with the exact CLI flag",
  });

  // Reuse the returned UUIDv7 to update the same score later
  score({
    scoreId,
    name: "helpfulness",
    value: 1.0,
    traceId,
    reason: "Verified by reviewer",
  });

  await flush();
}
