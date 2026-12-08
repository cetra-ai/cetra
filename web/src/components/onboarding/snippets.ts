export const PLACEHOLDER_KEY = "sk-cetra-…";

export const API_KEY_NOTE = "Create a secret key in Settings → API keys";

export const WAITING_LINE = "Waiting for the first trace…";

const CELL_ORIGIN = /^https:\/\/[a-z0-9]{1,63}\.cetra\.sh$/;
const CELL_SECRET_KEY = /^sk-cetra-[a-z0-9]{1,63}-[0-9A-Za-z]{32}$/;

/** Whether the SDK resolves `CETRA_BASE_URL` automatically from the key on a Cloud cell. */
export function sdkInfersBaseUrl(origin: string, key?: string): boolean {
  return CELL_ORIGIN.test(origin) || (key !== undefined && CELL_SECRET_KEY.test(key));
}

/** Raw OTLP/HTTP exporter settings. The endpoint is `<origin>/v1/traces`. */
export function otelSnippet(origin: string, key: string = PLACEHOLDER_KEY): string {
  return [
    `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT=${origin}/v1/traces`,
    `OTEL_EXPORTER_OTLP_TRACES_HEADERS="Authorization=Bearer%20${key}"`,
    "OTEL_EXPORTER_OTLP_TRACES_PROTOCOL=http/protobuf",
  ].join("\n");
}

/** The SDKs' environment (D-FR-4): the key never goes into source code. */
export function envSnippet(origin: string, key: string = PLACEHOLDER_KEY): string {
  if (sdkInfersBaseUrl(origin, key)) {
    return `export CETRA_API_KEY=${key}`;
  }
  return [`export CETRA_API_KEY=${key}`, `export CETRA_BASE_URL=${origin}`].join("\n");
}

function initComment(prefix: "#" | "//", cloud: boolean): string {
  return cloud
    ? `${prefix} reads CETRA_API_KEY`
    : `${prefix} reads CETRA_API_KEY and CETRA_BASE_URL`;
}

/** `cetra.init()` reads `CETRA_API_KEY` (and `CETRA_BASE_URL` when self-hosting). */
export function pythonSnippet(cloud: boolean = false): string {
  return ["import cetra", "", `cetra.init()  ${initComment("#", cloud)}`].join("\n");
}

/** `cetra.init()` reads the same variables as Python. */
export function typescriptSnippet(cloud: boolean = false): string {
  return [
    'import * as cetra from "@cetra-ai/sdk";',
    "",
    `cetra.init(); ${initComment("//", cloud)}`,
  ].join("\n");
}

/** Pass `cetra.aiTelemetry()` as the AI SDK's `experimental_telemetry`. */
export function vercelSnippet(cloud: boolean = false): string {
  return [
    'import { generateText } from "ai";',
    'import * as cetra from "@cetra-ai/sdk";',
    "",
    `cetra.init(); ${initComment("//", cloud)}`,
    "",
    "await generateText({",
    "  model,",
    '  prompt: "Hello",',
    "  experimental_telemetry: cetra.aiTelemetry(),",
    "});",
  ].join("\n");
}
