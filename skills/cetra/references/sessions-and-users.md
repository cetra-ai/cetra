<!-- Generated from website/src/content/docs/docs/tracing/sessions-and-users.mdx by website/scripts/skill-references.mjs. Do not edit: run `just docs-gen`. -->

# Sessions & users

Group multi-turn conversations into sessions, attribute spend and errors to end users, attach user metadata, and handle GDPR erasure.

Attach `session_id` and `user_id` to group multi-turn conversations into **Sessions** (`g` then `s`) and roll up spend, latency, errors, and scores per end user on **Users** (`g` then `u`).

## Attaching session and user IDs

Wrap each request or turn in `cetra.context()` (Python) or `withContext()` (TypeScript) to stamp `cetra.session.id` and `cetra.user.id` onto every span inside the block — including auto-instrumented LLM calls:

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

Both helpers support async code (`async with cetra.context(...)` / `withContext(..., async () => ...)`), and inner blocks override outer values. With the Vercel AI SDK, pass them via `aiTelemetry({ sessionId, userId })`.

- **Cross-service propagation:** pass `propagate=True` (Python) or `propagate: true` (TypeScript) to forward `session_id` and `user_id` across downstream services via W3C OpenTelemetry `baggage` (`tags` and `metadata` are never copied into baggage). Keep it off unless you need cross-service propagation, since baggage travels in outbound HTTP headers.

<details>
<summary>Plain OpenTelemetry & framework attribute aliases</summary>

When sending spans without a cetra SDK, cetra recognizes these attributes in precedence order:

- **`session_id`:** `cetra.session.id`, `session.id`, `gen_ai.conversation.id`, `traceloop.association.properties.session_id`, `ai.telemetry.metadata.sessionId`, `ai.settings.context.sessionId`, `langfuse.session.id`, `lmnr.association.properties.session_id`, `gcp.vertex.agent.session_id`, `mirascope.ops.session.id`
- **`user_id`:** `cetra.user.id`, `user.id`, `enduser.id`, `traceloop.association.properties.user_id`, `ai.telemetry.metadata.userId`, `ai.settings.context.userId`, `langfuse.user.id`, `lmnr.association.properties.user_id`, `enduser.pseudo.id`

</details>

## Enriching users with `user.*` metadata

Any metadata key prefixed with `user.` is promoted onto the user profile (read from the user's latest trace in the active window, up to 20 keys). Four keys get dedicated formatting in the **Users** UI:

| Key | UI display |
|---|---|
| `user.name` | Primary display name alongside `user_id` |
| `user.plan` | Colored plan pill |
| `user.email` | Subtitle under the display name |
| `user.country` | Two-letter ISO code (`FR`, `US`, `GB`) rendered with its flag |

## Sessions, Users, and GDPR erasure

Open any session to replay its turns chronologically alongside the selected turn's full trace, filter turns by **Failed** / **Scored** / **Uses tools**, or annotate the entire session from the header:

**Users** (`g` then `u`) rolls up traces with a non-null `user_id` into per-user cost, latency, error rate, and scores. `user_id` is also cetra's erasure key — project admins can delete all traces, spans, and scores for a user from the user detail page (**Delete user data…**) or **Settings → Data**.

**Note:** Use a stable, opaque account ID (like your database user ID) for `user_id` rather than a mutable email address. Attach display fields via `user.name` / `user.plan`, or omit PII entirely with [Privacy, masking & sampling](https://cetra.sh/docs/tracing/privacy-and-sampling/).

## Next steps

- [Metadata, tags & releases](https://cetra.sh/docs/tracing/metadata-tags-releases/) — slice traffic by tenant, environment, and release.
- [SQL analytics](https://cetra.sh/docs/tracing/sql-analytics/) — query the `sessions` and `traces` views for cohort analysis.
