<!-- Generated from website/src/content/docs/docs/reference/typescript/runtimes.mdx by website/scripts/skill-references.mjs. Do not edit: run `just docs-gen`. -->

# Runtimes (TypeScript)

Run the TypeScript SDK on Cloudflare Workers and serverless platforms, collect browser feedback and review runtime limits.

Use `@cetra-ai/sdk` on edge runtimes, serverless functions, and browsers.

## Edge runtimes and serverless

The SDK uses one transport everywhere: OTLP protobuf over `fetch`, gzip-compressed with `CompressionStream` when available.

On **Cloudflare Workers**, enable Node compatibility so `AsyncLocalStorage` is available for `withContext`:

```toml
compatibility_flags = ["nodejs_compat"]
```

In serverless environments (Workers, AWS Lambda, Vercel Functions), flush explicitly before the invocation ends because `beforeExit` does not fire when a runtime freezes or terminates a container:

```ts
import { flush } from "@cetra-ai/sdk";

export default {
  async fetch(request, env, ctx) {
    const response = handle(request);
    ctx.waitUntil(flush());
    return response;
  },
};
```

## Browser feedback

`@cetra-ai/sdk/browser` has zero OpenTelemetry dependencies. It submits end-user feedback scores with a project public key (`pk-cetra-…`) and never throws:

```ts
import { feedback } from "@cetra-ai/sdk/browser";

const { ok } = await feedback({
  publicKey: "pk-cetra-eu1-…",
  traceId, // 32 lowercase hex chars
  value: 1,
});
```

On cetra Cloud, `feedback()` infers `https://<cell>.cetra.sh` from a `pk-cetra-<cell>-…` key; pass `baseUrl` when self-hosting (or to override the target URL).

## Known limits

- **Zero arguments and `undefined`:** Calling an `observe()`-wrapped function with no arguments records no input; returning `undefined` records no output. Return `null` explicitly if you want a JSON `null` recorded.
- **`bigint` and safe integers:** `bigint` values serialize as decimal strings in JSON payloads. `setUsage()` only accepts safe non-negative integers (`Number.isSafeInteger`); invalid values are skipped and logged at debug level.
- **Resource attributes:** Only `OTEL_SERVICE_NAME` is read from the environment (`OTEL_RESOURCE_ATTRIBUTES` is not parsed).
- **Abandoned generators:** A generator or async generator that is never exhausted or closed via `return()` leaves its span unexported.
- **Explicit flushing:** The SDK installs no signal handlers and `beforeExit` does not run on `process.exit()` or frozen serverless invocations. Call `await flush()` (or `ctx.waitUntil(flush())` on Workers).
