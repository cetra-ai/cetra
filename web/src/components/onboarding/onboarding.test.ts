import { expect, it } from "vitest";
import {
  API_KEY_NOTE,
  envSnippet,
  otelSnippet,
  PLACEHOLDER_KEY,
  pythonSnippet,
  sdkInfersBaseUrl,
  typescriptSnippet,
  vercelSnippet,
} from "@/components/onboarding/snippets";
import { onboardingShown, tracesNeedOnboarding } from "@/components/onboarding/state";

const ORIGIN = "https://cetra.example";

it("builds the OTel endpoint from the origin", () => {
  const snippet = otelSnippet(ORIGIN);
  expect(snippet).toContain(`OTEL_EXPORTER_OTLP_TRACES_ENDPOINT=${ORIGIN}/v1/traces`);
  expect(snippet).toContain(
    'OTEL_EXPORTER_OTLP_TRACES_HEADERS="Authorization=Bearer%20sk-cetra-…"',
  );
  expect(snippet).toContain("OTEL_EXPORTER_OTLP_TRACES_PROTOCOL=http/protobuf");
});

it("sets the SDK key and URL through the environment", () => {
  expect(envSnippet(ORIGIN)).toBe(
    `export CETRA_API_KEY=${PLACEHOLDER_KEY}\nexport CETRA_BASE_URL=${ORIGIN}`,
  );
  const key = "sk-cetra-EXAMPLE0EXAMPLE0EXAMPLE0EXAMPLE0";
  expect(envSnippet(ORIGIN, key)).toContain(`export CETRA_API_KEY=${key}`);
});

it("keeps the key out of the code", () => {
  for (const snippet of [pythonSnippet(), typescriptSnippet(), vercelSnippet()]) {
    expect(snippet).not.toContain("sk-cetra");
    expect(snippet).toContain("CETRA_API_KEY");
    expect(snippet).toContain("CETRA_BASE_URL");
  }
  expect(pythonSnippet()).toContain("cetra.init()");
  expect(typescriptSnippet()).toContain("cetra.init();");
  expect(vercelSnippet()).toContain("experimental_telemetry: cetra.aiTelemetry()");
});

it("fills a real key into the env lines only", () => {
  const key = "sk-cetra-EXAMPLE0EXAMPLE0EXAMPLE0EXAMPLE0";
  expect(otelSnippet(ORIGIN, key)).toContain(`Authorization=Bearer%20${key}`);
  expect(envSnippet(ORIGIN, key)).toContain(key);
  expect(pythonSnippet()).not.toContain(key);
  expect(PLACEHOLDER_KEY).toBe("sk-cetra-…");
  expect(API_KEY_NOTE).toBe("Create a secret key in Settings → API keys");
});

it("detects cloud cells from origin or key and omits CETRA_BASE_URL from SDK snippets", () => {
  const cloudOrigin = "https://eu1.cetra.sh";
  const cloudKey = `sk-cetra-eu1-${"A".repeat(32)}`;
  const plainKey = "sk-cetra-EXAMPLE0EXAMPLE0EXAMPLE0EXAMPLE0";

  expect(sdkInfersBaseUrl(cloudOrigin, PLACEHOLDER_KEY)).toBe(true);
  expect(sdkInfersBaseUrl(ORIGIN, cloudKey)).toBe(true);
  expect(sdkInfersBaseUrl(ORIGIN, plainKey)).toBe(false);
  expect(sdkInfersBaseUrl("http://eu1.cetra.sh", plainKey)).toBe(false);
  expect(sdkInfersBaseUrl("https://eu1.cetra.sh:8443", plainKey)).toBe(false);
  expect(sdkInfersBaseUrl("https://a.b.cetra.sh", plainKey)).toBe(false);
  expect(sdkInfersBaseUrl("https://eu-1.cetra.sh", plainKey)).toBe(false);
  expect(sdkInfersBaseUrl("https://cetra.sh", plainKey)).toBe(false);
  expect(sdkInfersBaseUrl(ORIGIN, "sk-cetra-test")).toBe(false);
  expect(sdkInfersBaseUrl(ORIGIN, `sk-cetra-EU1-${"A".repeat(32)}`)).toBe(false);

  expect(envSnippet(cloudOrigin)).toBe(`export CETRA_API_KEY=${PLACEHOLDER_KEY}`);
  expect(envSnippet(ORIGIN, cloudKey)).toBe(`export CETRA_API_KEY=${cloudKey}`);

  expect(pythonSnippet(true)).toContain("# reads CETRA_API_KEY");
  expect(typescriptSnippet(true)).toContain("// reads CETRA_API_KEY");
  expect(vercelSnippet(true)).toContain("// reads CETRA_API_KEY");
  for (const snippet of [pythonSnippet(true), typescriptSnippet(true), vercelSnippet(true)]) {
    expect(snippet).toContain("reads CETRA_API_KEY");
    expect(snippet).not.toContain("CETRA_BASE_URL");
  }

  const otel = otelSnippet(cloudOrigin, cloudKey);
  expect(otel).toContain(`OTEL_EXPORTER_OTLP_TRACES_ENDPOINT=${cloudOrigin}/v1/traces`);
  expect(otel).toContain(`Authorization=Bearer%20${cloudKey}`);
});

it("keeps onboarding for a preset and drops it when the list is constrained", () => {
  const open = { kind: "preset", preset: "24h" } as const;
  expect(tracesNeedOnboarding({}, open)).toBe(true);
  expect(tracesNeedOnboarding({}, { kind: "preset", preset: "7d" })).toBe(true);
  expect(tracesNeedOnboarding({ filter: "status = 'error'" }, open)).toBe(false);
  expect(tracesNeedOnboarding({ search: "refund" }, open)).toBe(false);
  expect(tracesNeedOnboarding({ eval: 1 }, open)).toBe(false);
  expect(tracesNeedOnboarding({ exp: 1 }, open)).toBe(false);
  expect(
    tracesNeedOnboarding(
      {},
      { kind: "absolute", from: "2026-01-01T00:00:00.000Z", to: "2026-01-02T00:00:00.000Z" },
    ),
  ).toBe(false);
});

it("shows onboarding only when the all-time probe found no trace", () => {
  expect(onboardingShown(true, 0, false)).toBe(true);
  expect(onboardingShown(true, 1, false)).toBe(false);
  expect(onboardingShown(true, undefined, false)).toBe(false);
  expect(onboardingShown(false, 0, false)).toBe(false);
});

it("shows onboarding when the probe failed, and not while it loads", () => {
  expect(onboardingShown(true, undefined, true)).toBe(true);
  expect(onboardingShown(true, 1, true)).toBe(true);
  expect(onboardingShown(false, undefined, true)).toBe(false);
});
