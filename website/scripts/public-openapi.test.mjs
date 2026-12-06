import assert from "node:assert/strict";
import { test } from "node:test";
import { publicSpec } from "./public-openapi.mjs";

test("publicSpec drops internal and UI-only operations, prunes orphan schemas, and orders tags", () => {
  const spec = {
    openapi: "3.1.0",
    tags: [
      { name: "auth" },
      { name: "analytics" },
      { name: "orgs" },
      { name: "traces" },
      { name: "internal" },
    ],
    paths: {
      "/api/v1/projects/{project}/traces": {
        get: {
          tags: ["traces"],
          operationId: "list_traces",
          responses: {
            200: {
              content: {
                "application/json": { schema: { $ref: "#/components/schemas/TracePage" } },
              },
            },
          },
        },
        post: { tags: ["internal"], operationId: "internal_post" },
      },
      "/api/v1/orgs/{org}/offers": {
        get: { tags: ["orgs"], operationId: "get_org_offers" },
      },
      "/api/v1/orgs": {
        get: { tags: ["orgs"], operationId: "list_orgs" },
      },
      "/api/auth/login": {
        post: { tags: ["auth"], operationId: "post_login" },
      },
      "/api/v1/analytics/events": {
        post: { tags: ["analytics"], operationId: "post_analytics_events" },
      },
      "/api/internal/orgs": { put: { tags: ["internal"], operationId: "put_org" } },
    },
    components: {
      schemas: {
        TracePage: {
          type: "object",
          properties: {
            data: { type: "array", items: { $ref: "#/components/schemas/TraceSummary" } },
          },
        },
        TraceSummary: { type: "object" },
        InternalOrg: { type: "object" },
      },
    },
  };
  const before = structuredClone(spec);
  const result = publicSpec(spec);
  assert.deepEqual(Object.keys(result.paths), [
    "/api/v1/projects/{project}/traces",
    "/api/v1/orgs",
  ]);
  assert.deepEqual(Object.keys(result.paths["/api/v1/projects/{project}/traces"]), ["get"]);
  assert.deepEqual(result.paths["/api/v1/projects/{project}/traces"].get.tags, ["Traces"]);
  assert.deepEqual(result.paths["/api/v1/orgs"].get.tags, ["Organizations"]);
  assert.deepEqual(result.tags, [{ name: "Traces" }, { name: "Organizations" }]);
  assert.deepEqual(Object.keys(result.components.schemas).sort(), ["TracePage", "TraceSummary"]);
  assert.equal(result.servers[0].url, "https://eu1.cetra.sh");
  assert.equal(result.servers[1].url, "http://localhost:8080");
  assert.deepEqual(spec, before);
});

test("publicSpec keeps the servers the document has", () => {
  const servers = [{ url: "https://example.com" }];
  assert.deepEqual(publicSpec({ paths: {}, servers }).servers, servers);
});
