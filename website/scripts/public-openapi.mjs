// Writes src/generated/openapi.json from crates/server/openapi.json for the public REST API
// reference: drops internal/UI-only routes, prunes unreferenced schemas, orders and labels tags
// resource-first, and sets default servers.
import { mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { dirname } from "node:path";
import { fileURLToPath } from "node:url";

const METHODS = ["get", "put", "post", "delete", "options", "head", "patch", "trace"];

const EXCLUDED_TAGS = new Set(["internal", "analytics", "auth", "assistant", "playground"]);
const EXCLUDED_OPERATIONS = new Set(["get_org_offers", "post_product_feedback"]);

// Resource-first sidebar order and human-readable labels for public API tags.
const TAG_ORDER = [
  ["traces", "Traces"],
  ["spans", "Spans"],
  ["sessions", "Sessions"],
  ["users", "Users"],
  ["scores", "Scores"],
  ["score_definitions", "Score definitions"],
  ["datasets", "Datasets"],
  ["experiments", "Experiments"],
  ["prompts", "Prompts"],
  ["evaluation", "Evaluation"],
  ["annotation_queues", "Annotation queues"],
  ["issues", "Issues"],
  ["alerts", "Alerts"],
  ["sql", "SQL"],
  ["dashboards", "Dashboards"],
  ["saved_views", "Saved views"],
  ["media", "Media"],
  ["schema", "Schema"],
  ["model_prices", "Model prices"],
  ["llm_connections", "LLM connections"],
  ["ingest", "Ingest"],
  ["projects", "Projects"],
  ["orgs", "Organizations"],
  ["deletions", "Deletions"],
  ["audit", "Audit"],
  ["admin", "Admin"],
];

const TAG_LABELS = new Map(TAG_ORDER);
const TAG_RANK = new Map(TAG_ORDER.map(([name], index) => [name, index]));

function isExcluded(operation) {
  if (!operation) return false;
  if (EXCLUDED_OPERATIONS.has(operation.operationId)) return true;
  return Array.isArray(operation.tags) && operation.tags.some((tag) => EXCLUDED_TAGS.has(tag));
}

function collectSchemaRefs(node, found) {
  if (!node || typeof node !== "object") return;
  if (Array.isArray(node)) {
    for (const item of node) collectSchemaRefs(item, found);
    return;
  }
  if (typeof node.$ref === "string" && node.$ref.startsWith("#/components/schemas/")) {
    found.add(node.$ref.slice("#/components/schemas/".length));
  }
  for (const value of Object.values(node)) {
    collectSchemaRefs(value, found);
  }
}

function pruneSchemas(spec) {
  const schemas = spec.components?.schemas;
  if (!schemas) return;
  const reachable = new Set();
  collectSchemaRefs(spec.paths, reachable);
  const queue = [...reachable];
  while (queue.length > 0) {
    const name = queue.pop();
    const schema = schemas[name];
    if (!schema) continue;
    const next = new Set();
    collectSchemaRefs(schema, next);
    for (const ref of next) {
      if (!reachable.has(ref)) {
        reachable.add(ref);
        queue.push(ref);
      }
    }
  }
  const kept = {};
  for (const [name, schema] of Object.entries(schemas)) {
    if (reachable.has(name)) kept[name] = schema;
  }
  spec.components.schemas = kept;
}

export function publicSpec(spec) {
  const copy = structuredClone(spec);
  const usedTags = new Set();
  const paths = {};
  for (const [path, item] of Object.entries(copy.paths ?? {})) {
    for (const method of METHODS) {
      if (isExcluded(item[method])) {
        delete item[method];
      } else if (item[method]?.tags) {
        item[method].tags = item[method].tags.map((name) => {
          const label = TAG_LABELS.get(name) ?? name;
          usedTags.add(label);
          return label;
        });
      }
    }
    if (METHODS.some((method) => item[method])) paths[path] = item;
  }
  copy.paths = paths;
  if (copy.tags) {
    copy.tags = copy.tags
      .filter((tag) => !EXCLUDED_TAGS.has(tag.name))
      .map((tag) => ({
        ...tag,
        _rank: TAG_RANK.get(tag.name) ?? TAG_ORDER.length,
        name: TAG_LABELS.get(tag.name) ?? tag.name,
      }))
      .filter((tag) => usedTags.size === 0 || usedTags.has(tag.name))
      .sort((a, b) => a._rank - b._rank)
      .map(({ _rank, ...tag }) => tag);
  }
  pruneSchemas(copy);
  if (!copy.servers || copy.servers.length === 0) {
    copy.servers = [
      { url: "https://eu1.cetra.sh", description: "cetra Cloud (EU)" },
      {
        url: "http://localhost:8080",
        description: "Self-hosted cetra (replace with your server URL)",
      },
    ];
  }
  return copy;
}

function countOperations(spec) {
  let count = 0;
  for (const item of Object.values(spec.paths ?? {})) {
    count += METHODS.filter((method) => item[method]).length;
  }
  return count;
}

function main() {
  const source = new URL("../../crates/server/openapi.json", import.meta.url);
  const target = new URL("../src/generated/openapi.json", import.meta.url);
  const spec = JSON.parse(readFileSync(source, "utf8"));
  const result = publicSpec(spec);
  mkdirSync(dirname(fileURLToPath(target)), { recursive: true });
  writeFileSync(target, `${JSON.stringify(result, null, 2)}\n`);
  const kept = countOperations(result);
  const dropped = countOperations(spec) - kept;
  console.log(`public-openapi: ${kept} operations kept, ${dropped} dropped`);
}

if (process.argv[1] === fileURLToPath(import.meta.url)) main();
