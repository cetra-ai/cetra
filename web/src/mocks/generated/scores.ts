import type { Schema } from "@/api/types";

const DEFINED_AT = "2026-01-01T09:00:00.000000000Z";
export const POLICY_SCORE_DEFINITION_ID = "01900000-0000-7000-8000-000000570607";

/** Definitions of the generated scores, both "higher is better", so lists show their tones. */
export const SCORE_DEFINITIONS: Schema<"ScoreDefinition">[] = [
  {
    id: "01900000-0000-7000-8000-000000000611",
    name: "correctness",
    data_type: "numeric",
    categories: [],
    min_value: 0,
    max_value: 1,
    description: "How correct the answer is, from 0 to 1.",
    direction: "higher",
    created_at: DEFINED_AT,
    updated_at: DEFINED_AT,
  },
  {
    id: "01900000-0000-7000-8000-000000000612",
    name: "relevance",
    data_type: "boolean",
    categories: [],
    description: "Whether the answer is relevant.",
    direction: "higher",
    created_at: DEFINED_AT,
    updated_at: DEFINED_AT,
  },
  {
    id: "01900000-0000-7000-8000-000000000613",
    name: "exact",
    data_type: "boolean",
    categories: [],
    description: "Whether the answer matches the expected output.",
    direction: "higher",
    created_at: DEFINED_AT,
    updated_at: DEFINED_AT,
  },
  {
    id: "01900000-0000-7000-8000-000000000614",
    name: "quality",
    data_type: "numeric",
    categories: [],
    min_value: 0,
    max_value: 1,
    description: "How good the answer is, from 0 to 1.",
    direction: "higher",
    created_at: DEFINED_AT,
    updated_at: DEFINED_AT,
  },
  {
    id: "01900000-0000-7000-8000-000000000615",
    name: "tone",
    data_type: "categorical",
    categories: [
      { label: "neutral" },
      { label: "friendly" },
      { label: "formal" },
      { label: "curt" },
    ],
    description: "The tone of the answer.",
    direction: "none",
    created_at: DEFINED_AT,
    updated_at: DEFINED_AT,
  },
  {
    id: "01900000-0000-7000-8000-000000000616",
    name: "user_feedback",
    data_type: "boolean",
    categories: [],
    description: "Whether the end user marked the answer as helpful.",
    direction: "higher",
    created_at: DEFINED_AT,
    updated_at: DEFINED_AT,
  },
  {
    id: "01900000-0000-7000-8000-000000000617",
    name: "interruption",
    data_type: "numeric",
    categories: [],
    min_value: 0,
    max_value: 1,
    description: "How much the caller talked over the agent, from 0 to 1.",
    direction: "higher",
    created_at: DEFINED_AT,
    updated_at: DEFINED_AT,
  },
];

export const STORY_SCORE_DEFINITIONS: Schema<"ScoreDefinition">[] = [
  {
    id: "01900000-0000-7000-8000-000000570601",
    name: "tests_pass",
    data_type: "boolean",
    categories: [],
    description: "Whether the tests pass after the patch.",
    direction: "higher",
    created_at: DEFINED_AT,
    updated_at: DEFINED_AT,
  },
  {
    id: "01900000-0000-7000-8000-000000570602",
    name: "verdict",
    data_type: "categorical",
    categories: [{ label: "approve" }, { label: "request changes" }, { label: "reject" }],
    description: "Your review of the patch.",
    direction: "none",
    created_at: DEFINED_AT,
    updated_at: DEFINED_AT,
  },
  {
    id: "01900000-0000-7000-8000-000000570603",
    name: "resolved",
    data_type: "boolean",
    categories: [],
    description: "Whether the caller's request was handled.",
    direction: "higher",
    created_at: DEFINED_AT,
    updated_at: DEFINED_AT,
  },
  {
    id: "01900000-0000-7000-8000-000000570605",
    name: "schema_valid",
    data_type: "boolean",
    categories: [],
    description: "Whether the extracted invoice passes the schema check.",
    direction: "higher",
    created_at: DEFINED_AT,
    updated_at: DEFINED_AT,
  },
  {
    id: "01900000-0000-7000-8000-000000570606",
    name: "fields_correct",
    data_type: "categorical",
    categories: [{ label: "all" }, { label: "some" }, { label: "none" }],
    description: "How many fields match the invoice.",
    direction: "none",
    created_at: DEFINED_AT,
    updated_at: DEFINED_AT,
  },
  {
    id: POLICY_SCORE_DEFINITION_ID,
    name: "policy",
    data_type: "boolean",
    categories: [],
    description: "Whether the answer follows the support policy.",
    direction: "higher",
    created_at: DEFINED_AT,
    updated_at: DEFINED_AT,
  },
  {
    id: "01900000-0000-7000-8000-000000570608",
    name: "total",
    data_type: "boolean",
    categories: [],
    description: "Whether the extracted total matches the invoice.",
    direction: "higher",
    created_at: DEFINED_AT,
    updated_at: DEFINED_AT,
  },
  {
    id: "01900000-0000-7000-8000-000000570609",
    name: "vat_number",
    data_type: "boolean",
    categories: [],
    description: "Whether the extracted VAT number matches the invoice.",
    direction: "higher",
    created_at: DEFINED_AT,
    updated_at: DEFINED_AT,
  },
  {
    id: "01900000-0000-7000-8000-000000570610",
    name: "vendor",
    data_type: "boolean",
    categories: [],
    description: "Whether the extracted vendor matches the invoice.",
    direction: "higher",
    created_at: DEFINED_AT,
    updated_at: DEFINED_AT,
  },
  {
    id: "01900000-0000-7000-8000-000000570611",
    name: "date",
    data_type: "boolean",
    categories: [],
    description: "Whether the extracted date matches the invoice.",
    direction: "higher",
    created_at: DEFINED_AT,
    updated_at: DEFINED_AT,
  },
  {
    id: "01900000-0000-7000-8000-000000570612",
    name: "token_budget",
    data_type: "boolean",
    categories: [],
    description: "Whether the call stays within its input token budget.",
    direction: "higher",
    created_at: DEFINED_AT,
    updated_at: DEFINED_AT,
  },
  {
    id: "01900000-0000-7000-8000-000000570613",
    name: "latency_budget",
    data_type: "boolean",
    categories: [],
    description: "Whether the voice turn answers within its latency budget.",
    direction: "higher",
    created_at: DEFINED_AT,
    updated_at: DEFINED_AT,
  },
];

export const ALL_SCORE_DEFINITIONS: Schema<"ScoreDefinition">[] = [
  ...SCORE_DEFINITIONS,
  ...STORY_SCORE_DEFINITIONS,
];

const SUPPORT_HERO_TRACE_ID = "a0000000000000000000000000000003";
const SUPPORT_HERO_ERROR_TRACE_ID = "a000000000000000000000000000000b";
/** The voice turn latency budget the voice preview's check holds the turn to, in seconds. */
const VOICE_LATENCY_BUDGET_S = 1.5;
const VOICE_AUDIO_TRACE_ID = "a000000000000000000000000000006e";
/** The coding showcase (`CODING_SHOWCASE`): its "write patch" read a whole fixture into the context. */
const CODING_HERO_TRACE_ID = "a0000000000000000000000000000004";
const MOCK_PROJECT_ID = "01900000-0000-7000-8000-000000000001";
const MOCK_EVALUATOR_ID = "01900000-0000-7000-8000-000000000501";
const MOCK_AUTHOR_ID = "01900000-0000-7000-8000-000000000101";

function scoreReason(traceId: string, name: string, value: Schema<"ScoreValue">): string {
  if (traceId === SUPPORT_HERO_ERROR_TRACE_ID) {
    if (name === "correctness") {
      return "Covers CSV export steps and the 100k row limit accurately after gpt-4.1 fallback.";
    }
    if (name === "relevance") {
      return "Directly answers the user's question despite the primary model rate limit.";
    }
  }
  if (traceId === CODING_HERO_TRACE_ID && name === "tests_pass") {
    return "Fails once, then 48 pass on the second attempt.";
  }
  if (traceId === SUPPORT_HERO_TRACE_ID) {
    if (name === "correctness") {
      return "Covers CSV export steps accurately, including the 100k row limit and API fallback.";
    }
    if (name === "relevance") {
      return "Directly answers the user's question with clear, actionable steps.";
    }
  }
  if (name === "correctness") {
    return value.data_type === "numeric" && value.value < 0.7
      ? "Misses a key detail from the retrieved documentation."
      : "Answer matches the retrieved documentation accurately.";
  }
  if (name === "relevance") {
    return value.data_type === "boolean" && !value.value
      ? "Does not directly address the user's request."
      : "Directly addresses the user's question.";
  }
  if (name === "tests_pass") {
    return value.data_type === "boolean" && !value.value
      ? "One or more regression tests failed."
      : "All unit tests pass after the change.";
  }
  if (name === "user_feedback") {
    return value.data_type === "boolean" && !value.value
      ? "User downvoted the response."
      : "User upvoted the response.";
  }
  return "Scored automatically from trace output.";
}

function deterministicScoreId(traceId: string, index: number): string {
  const tail = traceId.slice(-8).padStart(8, "0");
  const idx = index.toString(16).padStart(4, "0");
  return `01900000-0000-7000-8000-${tail}${idx}`;
}

/**
 * Builds the `Score[]` list for a resolved `TraceDetail` and query parameters (`target`, `span_id`),
 * shared by `largeHandlers` and the embed showcase fast-path so both return identical responses.
 */
export function buildTraceScores(
  detail: Schema<"TraceDetail">,
  target: string | null,
  spanId: string | null,
): Schema<"Score">[] {
  const traceId = detail.trace.trace_id;
  const timestamp = detail.trace.end_time ?? detail.trace.start_time;
  const scores: Schema<"Score">[] = [];

  if (target !== "span") {
    detail.trace.scores.forEach((summary, index) => {
      scores.push({
        score_id: deterministicScoreId(traceId, index + 1),
        project_id: MOCK_PROJECT_ID,
        target: { type: "trace", trace_id: traceId },
        name: summary.name,
        value: summary.value,
        source: summary.source,
        reason: scoreReason(traceId, summary.name, summary.value),
        ...(summary.source === "human"
          ? { author_user_id: MOCK_AUTHOR_ID }
          : { evaluator_id: MOCK_EVALUATOR_ID }),
        created_at: timestamp,
        updated_at: timestamp,
        ingest_time: timestamp,
        deleted: false,
      });
    });
    // The voice audio turn (the site's voice preview) breaks its latency budget.
    if (traceId === VOICE_AUDIO_TRACE_ID) {
      scores.push({
        score_id: deterministicScoreId(traceId, 50),
        project_id: MOCK_PROJECT_ID,
        target: { type: "trace", trace_id: traceId },
        name: "latency_budget",
        value: { data_type: "boolean", value: false },
        source: "check",
        reason: `${(detail.trace.duration_ns / 1e9).toFixed(1)} s turn, budget ${VOICE_LATENCY_BUDGET_S} s.`,
        evaluator_id: MOCK_EVALUATOR_ID,
        created_at: timestamp,
        updated_at: timestamp,
        ingest_time: timestamp,
        deleted: false,
      });
    }
  }

  if (target !== "trace" && spanId) {
    const matchedSpan = detail.spans.find((row) => row.span.span_id === spanId)?.span;
    if (traceId === CODING_HERO_TRACE_ID && matchedSpan?.name === "write patch") {
      scores.push({
        score_id: deterministicScoreId(traceId, 101),
        project_id: MOCK_PROJECT_ID,
        target: { type: "span", trace_id: traceId, span_id: spanId },
        name: "token_budget",
        value: { data_type: "boolean", value: false },
        source: "check",
        reason: "95.4k tokens, budget 20k.",
        evaluator_id: MOCK_EVALUATOR_ID,
        created_at: timestamp,
        updated_at: timestamp,
        ingest_time: timestamp,
        deleted: false,
      });
    }
    if (
      matchedSpan &&
      (matchedSpan.name === "draft answer" ||
        matchedSpan.name === "draft answer (sonnet-4-5)" ||
        matchedSpan.name === "draft answer (fallback, gpt-4.1)")
    ) {
      if (
        traceId === SUPPORT_HERO_ERROR_TRACE_ID &&
        matchedSpan.name === "draft answer (sonnet-4-5)"
      ) {
        scores.push({
          score_id: deterministicScoreId(traceId, 101),
          project_id: MOCK_PROJECT_ID,
          target: { type: "span", trace_id: traceId, span_id: spanId },
          name: "provider_error",
          value: { data_type: "categorical", value: { label: "rate_limit_429" } },
          source: "check",
          reason: "Anthropic claude-sonnet-4-5 returned 429 rate_limit_exceeded after 1.12 s.",
          evaluator_id: MOCK_EVALUATOR_ID,
          created_at: timestamp,
          updated_at: timestamp,
          ingest_time: timestamp,
          deleted: false,
        });
      } else {
        scores.push(
          {
            score_id: deterministicScoreId(traceId, 101),
            project_id: MOCK_PROJECT_ID,
            target: { type: "span", trace_id: traceId, span_id: spanId },
            name: "tone",
            value: { data_type: "categorical", value: { label: "friendly" } },
            source: "llm_judge",
            reason: "Concise, polite, and easy to scan.",
            evaluator_id: MOCK_EVALUATOR_ID,
            created_at: timestamp,
            updated_at: timestamp,
            ingest_time: timestamp,
            deleted: false,
          },
          {
            score_id: deterministicScoreId(traceId, 102),
            project_id: MOCK_PROJECT_ID,
            target: { type: "span", trace_id: traceId, span_id: spanId },
            name: "quality",
            value: { data_type: "numeric", value: 0.94 },
            source: "llm_judge",
            reason: "Every claim is grounded in the retrieved support docs.",
            evaluator_id: MOCK_EVALUATOR_ID,
            created_at: timestamp,
            updated_at: timestamp,
            ingest_time: timestamp,
            deleted: false,
          },
        );
      }
    }
  }

  return scores;
}
