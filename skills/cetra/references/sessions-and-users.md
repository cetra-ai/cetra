<!-- Generated from website/src/content/docs/docs/tracing/sessions-and-users.mdx by website/scripts/skill-references.mjs. Do not edit: run `just docs-gen`. -->

# Sessions & users

Group multi-turn conversations into sessions, attribute spend and errors to end users, attach user metadata, and handle GDPR erasure.

A single trace captures one request-response cycle. Real LLM applications — chat assistants, voice desks, coding agents — span multiple turns and repeat visits from the same customer. Attaching `session_id` and `user_id` lets cetra stitch turns into conversations and roll up cost, latency, errors, and quality scores per end user without extra storage tables or separate API calls.

## Attaching session and user IDs

Wrap each request or turn in `cetra.context()` (Python) or `withContext()` (TypeScript). cetra stamps `cetra.session.id` and `cetra.user.id` onto every span created inside the block, including spans emitted by auto-instrumented LLM libraries.

**Python**

```python
import cetra

cetra.init()

@cetra.observe(kind="agent", name="support_turn")
def reply(message: str) -> str:
    return f"Handled: {message}"

with cetra.context(
    session_id="sess-9041",
    user_id="usr_42",
    metadata={
        "user.name": "Ada Lovelace",
        "user.plan": "pro",
        "user.country": "GB",
    },
):
    reply("Can I schedule a weekly CSV export?")

cetra.flush()
```

**TypeScript**

```ts
import { flush, init, observe, withContext } from "@cetra-ai/sdk";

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
```

Both helpers support async code (`async with cetra.context(...)` in Python; `withContext(..., async () => ...)` in TypeScript via Node's `AsyncLocalStorage`). Nested context blocks merge, with inner `session_id` and `user_id` overriding outer values.

If you use the Vercel AI SDK in TypeScript, pass `sessionId` and `userId` through `aiTelemetry({ sessionId, userId })` into `experimental_telemetry`.

### Propagating across services

By default, `session_id` and `user_id` stay inside the current process. If your application calls downstream microservices that also run a cetra SDK and you want their spans to inherit the same session and user, pass `propagate=True` (Python) or `propagate: true` (TypeScript):

- cetra writes `cetra.session.id` and `cetra.user.id` into W3C OpenTelemetry `baggage`, and downstream cetra SDK services read them automatically when local context does not set them.
- `tags` and `metadata` are never copied into baggage, even when `propagate` is enabled.
- Keep `propagate` off unless you need cross-service propagation: W3C `baggage` travels in outbound HTTP headers, which can reach third-party APIs if your HTTP client propagates context globally.

### Plain OpenTelemetry and framework aliases

If you send traces directly over OTLP or through an existing instrumentation library, cetra normalizes the standard aliases automatically (first non-empty string wins):

| Field | Accepted attributes (in precedence order) |
|---|---|
| `session_id` | `cetra.session.id`, `session.id` (OpenInference), `gen_ai.conversation.id` (OTel GenAI), `traceloop.association.properties.session_id`, `ai.telemetry.metadata.sessionId`, `ai.settings.context.sessionId`, `langfuse.session.id`, `lmnr.association.properties.session_id`, `gcp.vertex.agent.session_id`, `mirascope.ops.session.id` |
| `user_id` | `cetra.user.id`, `user.id` (OpenInference), `enduser.id` (OTel), `traceloop.association.properties.user_id`, `ai.telemetry.metadata.userId`, `ai.settings.context.userId`, `langfuse.user.id`, `lmnr.association.properties.user_id`, `enduser.pseudo.id` |

Context keys read from framework metadata namespaces (such as `ai.telemetry.metadata.sessionId`) are consumed into the top-level column and not duplicated in `metadata`.

## Enriching users with `user.*` metadata

Any metadata key prefixed with `user.` is promoted onto the user profile. cetra reads the user's **latest trace** in the active window, strips the `user.` prefix, and keeps up to 20 keys per user.

Four keys receive dedicated formatting in the **Users** UI:

| Metadata key | How the UI displays it |
|---|---|
| `user.name` | Primary display name alongside the raw `user_id` |
| `user.plan` | Colored plan pill in the table, drawer, and user header |
| `user.email` | Subtitle under the display name in the user drawer and detail page |
| `user.country` | Two-letter uppercase ISO code (for example `FR`, `US`, `GB`) rendered with its flag |

Any other `user.<key>` (such as `user.org` or `user.cohort`) appears as a `key: value` pill in the user drawer and detail page, and in the optional `Metadata` table column.

## Inspecting sessions

Sessions are derived views computed directly from traces that have a non-null `session_id` (traces without a `session_id` do not appear on **Sessions**). A trace takes its `session_id` from its root span first, falling back to the first child span that sets one.

On **Sessions** (`g` then `s`), you get a summary strip (`Sessions`, `Avg turns`, `Avg duration`, `Error rate`, `Cost`, `Tokens`), a 24-bucket volume chart, quick presets (`Errors`, `Slow`, `Expensive`), and columns for turn count, first message, duration, tokens, cost, errors, and session-level scores.

Open a session to replay the full conversation in chronological order (`start_time ASC`, up to 1,000 turns per session):

- Switch between **Chat** and **Compact** density, search turns, or filter down to turns that **Failed**, are **Scored**, or **Uses tools**.
- Each turn displays step chips (`tool`, `retriever`, `guardrail`, and `llm` when expanded) and opens its full trace in the right-hand split pane when clicked.
- Annotate or queue the entire session from the session header when quality depends on multi-turn context rather than a single reply.

## Tracking users and spend

**Users** (`g` then `u`) aggregates traces with a non-null `user_id` over the selected time window (filters apply to traces before grouping by `user_id`; anonymous traces stay visible on **Traces**, **Spans**, and **Sessions**).

- The summary strip shows active users, traces, error rate, p95 latency, cost, and tokens with period-over-period deltas, plus a **Top by cost** bar highlighting the five highest-spend users.
- Each row includes a 24-bucket activity sparkline, trace and session counts, traces per session, tokens, cost, error rate, average trace scores, and first/last seen timestamps.
- Click a user for a quick drawer of their recent sessions, scores, and `user.*` metadata, or open the full user page (defaulting to a 30-day window) with **Overview** charts, **Sessions** (up to 100), **Traces**, and a shortcut to the project dashboard pre-filtered to `user_id = '<id>'`.

## Privacy and GDPR erasure

`user_id` is cetra's erasure key. Because every span, trace, and score linked to a user carries that `user_id`, project admins can delete all stored data for a specific user from the user detail page (**Delete user data…**) or from **Settings → Data**.

**Note:** Use a stable, opaque account identifier (such as your database user ID or a pseudonymous hash) for `user_id` rather than a mutable email address. If you need a human-readable label in the UI, attach it via `user.name` or `user.plan` metadata, or omit PII entirely and pair `user_id` with [Privacy, masking & sampling](https://cetra.sh/docs/tracing/privacy-and-sampling/).

## Next steps

- [Metadata, tags & releases](https://cetra.sh/docs/tracing/metadata-tags-releases/) — slice traffic by tenant, feature flag, environment, and deployment version.
- [SQL analytics](https://cetra.sh/docs/tracing/sql-analytics/) — query the `sessions` and `traces` views directly for cohort and retention analysis.
- [Privacy, masking & sampling](https://cetra.sh/docs/tracing/privacy-and-sampling/) — redact PII before spans leave your application.
