export const PLACEHOLDER_KEY = "sk-cetra-…";

export const API_KEY_NOTE = "Create a secret key in Settings → API keys";

/** Removed in P4 with its last user, `panel.tsx`. */
export const API_KEY_ASK_NOTE = "Ask a project admin for a secret key";

export const WAITING_LINE = "Waiting for the first trace…";

/** Raw OTLP/HTTP exporter settings. The endpoint is `<origin>/v1/traces`. */
export function otelSnippet(origin: string, key: string = PLACEHOLDER_KEY): string {
  return [
    `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT=${origin}/v1/traces`,
    `OTEL_EXPORTER_OTLP_TRACES_HEADERS="Authorization=Bearer ${key}"`,
    "OTEL_EXPORTER_OTLP_TRACES_PROTOCOL=http/protobuf",
  ].join("\n");
}

/** The SDKs' environment (D-FR-4): the key never goes into source code. */
export function envSnippet(origin: string, key: string = PLACEHOLDER_KEY): string {
  return [`export CETRA_API_KEY=${key}`, `export CETRA_BASE_URL=${origin}`].join("\n");
}

/** `cetra.init()` reads `CETRA_API_KEY` and `CETRA_BASE_URL`. */
export function pythonSnippet(): string {
  return ["import cetra", "", "cetra.init()  # reads CETRA_API_KEY and CETRA_BASE_URL"].join("\n");
}

/** `cetra.init()` reads the same variables as Python. */
export function typescriptSnippet(): string {
  return [
    'import * as cetra from "@cetra-ai/sdk";',
    "",
    "cetra.init(); // reads CETRA_API_KEY and CETRA_BASE_URL",
  ].join("\n");
}

/** Pass `cetra.aiTelemetry()` as the AI SDK's `experimental_telemetry`. */
export function vercelSnippet(): string {
  return [
    'import { generateText } from "ai";',
    'import * as cetra from "@cetra-ai/sdk";',
    "",
    "cetra.init(); // reads CETRA_API_KEY and CETRA_BASE_URL",
    "",
    "await generateText({",
    "  model,",
    '  prompt: "Hello",',
    "  experimental_telemetry: cetra.aiTelemetry(),",
    "});",
  ].join("\n");
}
