/**
 * The tested examples of the README and the docs site (T13, D-W-6): every
 * function marked `// example:<name>` in examples.test-helpers.ts runs against
 * `startMemory`, and its body (dedented) must be byte-identical to every block
 * preceded by an `example:<name>` marker in README.md or in the site pages.
 * Optional leading `import` declarations from `@cetra-ai/sdk*` or peer
 * packages are validated and stripped before comparing the remaining body
 * byte-for-byte.
 */

import { existsSync, readdirSync, readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { isPatched as anthropicIsPatched } from "@arizeai/openinference-instrumentation-anthropic";
import { isPatched as openaiIsPatched } from "@arizeai/openinference-instrumentation-openai";
import ts from "typescript";
import { afterEach, beforeEach, describe, expect, it } from "vitest";

import {
  aiTelemetryExample,
  evalScore,
  instrumentManual,
  instrumentObserve,
  integrationAnthropic,
  integrationLangchain,
  integrationOpenai,
  metadataTags,
  privacyExportFilter,
  privacyMask,
  quickStart,
  quickstartNested,
  scoreExample,
  sessionsContext,
  withContextExample,
  withLlmSpanExample,
} from "./examples.test-helpers.js";
import { init, resetForTests } from "./runtime.js";
import { finished, type MemoryRuntime, startMemory } from "./testing.test-helpers.js";
import type { FetchLike } from "./web.js";

const README = new URL("../README.md", import.meta.url);
const SITE = new URL("../../../website/src/content/docs/", import.meta.url);
const EXAMPLES = new URL("./examples.test-helpers.ts", import.meta.url);
const PACKAGE = new URL("../package.json", import.meta.url);

const SDK_ENTRIES: Record<string, string> = {
  "@cetra-ai/sdk": "./index.ts",
  "@cetra-ai/sdk/openai": "./openai.ts",
  "@cetra-ai/sdk/anthropic": "./anthropic.ts",
  "@cetra-ai/sdk/langchain": "./langchain.ts",
  "@cetra-ai/sdk/browser": "./browser.ts",
};

/** A UUIDv7, which is what `score()` mints (D-F-2). */
const UUID7 = /^[0-9a-f]{8}-[0-9a-f]{4}-7[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/;

interface Example {
  readonly run: () => unknown;
  readonly assert: (memory: MemoryRuntime, result: unknown) => Promise<void> | void;
}

const EXAMPLES_BY_NAME: Record<string, Example> = {
  "quick-start": {
    run: quickStart,
    assert: async (memory) => {
      const [span] = await finished(memory.exporter);
      expect(span?.name).toBe("search_docs");
      expect(span?.attributes["cetra.span.kind"]).toBe("tool");
      expect(span?.attributes["cetra.input"]).toBe('{"query":"pricing"}');
      expect(span?.attributes["cetra.output"]).toBe("results for pricing");
    },
  },
  "with-llm-span": {
    run: withLlmSpanExample,
    assert: async (memory) => {
      const [span] = await finished(memory.exporter);
      expect(span?.name).toBe("chat");
      expect(span?.attributes["gen_ai.provider.name"]).toBe("openai");
      expect(span?.attributes["gen_ai.request.model"]).toBe("gpt-4o-mini");
      expect(span?.attributes["gen_ai.usage.input_tokens"]).toBe(12);
      expect(span?.attributes["gen_ai.usage.output_tokens"]).toBe(3);
    },
  },
  "with-context": {
    run: withContextExample,
    assert: async (memory) => {
      const [span] = await finished(memory.exporter);
      expect(span?.name).toBe("turn");
      expect(span?.attributes["cetra.session.id"]).toBe("chat-42");
      expect(span?.attributes["cetra.user.id"]).toBe("u-17");
      expect(span?.attributes["cetra.tags"]).toEqual(["beta"]);
    },
  },
  score: {
    run: scoreExample,
    // Scores go over REST, never as spans; the queue delivers in the
    // background (its send is what shutdown flushes afterwards).
    assert: (memory, result) => {
      expect(result).toMatch(UUID7);
      expect(memory.exporter.getFinishedSpans()).toEqual([]);
    },
  },
  // The harness has claimed init (it is once per process), so these calls build
  // the helper and patch the module without enabling it: what instrument.test.ts
  // asserts for each helper, with no provider call.
  "integration-openai": {
    run: integrationOpenai,
    assert: () => {
      expect(openaiIsPatched()).toBe(true);
    },
  },
  "integration-anthropic": {
    run: integrationAnthropic,
    assert: () => {
      expect(anthropicIsPatched()).toBe(true);
    },
  },
  "integration-langchain": {
    run: integrationLangchain,
    assert: async (memory) => {
      expect(await finished(memory.exporter)).toEqual([]);
    },
  },
  "ai-telemetry": {
    run: aiTelemetryExample,
    // The tracer `aiTelemetry()` hands out is the cetra provider's (scope
    // `ai`), so AI SDK spans flow to cetra. `sessionId` in the options rides
    // in the AI SDK's telemetry metadata; the `cetra.session.id` attribute
    // comes from `withContext`, as in the with-context example.
    assert: async (memory) => {
      const [span] = await finished(memory.exporter);
      expect(span?.name).toBe("ai.chat");
      expect(span?.instrumentationScope.name).toBe("ai");
    },
  },
  "quickstart-nested": {
    run: quickstartNested,
    assert: async (memory) => {
      const spans = await finished(memory.exporter);
      expect(spans.map((s) => s.name)).toEqual(["search_docs", "draft_answer", "answer_question"]);
      const [tool, llm, root] = spans;
      expect(tool?.attributes["cetra.span.kind"]).toBe("tool");
      expect(llm?.attributes["gen_ai.provider.name"]).toBe("openai");
      expect(llm?.attributes["gen_ai.request.model"]).toBe("gpt-4o-mini");
      expect(llm?.attributes["gen_ai.usage.input_tokens"]).toBe(42);
      expect(llm?.attributes["gen_ai.usage.output_tokens"]).toBe(18);
      expect(root?.attributes["cetra.span.kind"]).toBe("chain");
      expect(tool?.parentSpanContext?.spanId).toBe(root?.spanContext().spanId);
      expect(llm?.parentSpanContext?.spanId).toBe(root?.spanContext().spanId);
    },
  },
  "instrument-observe": {
    run: instrumentObserve,
    assert: async (memory) => {
      const spans = await finished(memory.exporter);
      expect(spans.map((s) => s.name)).toEqual(["fetch_context", "support_agent"]);
      const [retriever, agent] = spans;
      expect(retriever?.attributes["cetra.span.kind"]).toBe("retriever");
      expect(agent?.attributes["cetra.span.kind"]).toBe("agent");
      expect(agent?.attributes["cetra.output"]).toBe("Drafted answer using 3 passages.");
      expect(retriever?.parentSpanContext?.spanId).toBe(agent?.spanContext().spanId);
    },
  },
  "instrument-manual": {
    run: instrumentManual,
    assert: async (memory) => {
      const spans = await finished(memory.exporter);
      expect(spans.map((s) => s.name)).toEqual(["rerank_passages", "local_vllm_chat"]);
      const [rerank, llm] = spans;
      expect(rerank?.attributes["cetra.span.kind"]).toBe("reranker");
      expect(rerank?.attributes["cetra.metadata.reranker"]).toBe("bge-reranker-v2");
      expect(rerank?.attributes["cetra.output"]).toBe('["doc-4","doc-1"]');
      expect(llm?.attributes["gen_ai.provider.name"]).toBe("vllm");
      expect(llm?.attributes["gen_ai.request.model"]).toBe("llama-3.3-70b");
      expect(llm?.attributes["gen_ai.request.temperature"]).toBe(0.2);
      expect(llm?.attributes["gen_ai.usage.input_tokens"]).toBe(180);
      expect(llm?.attributes["gen_ai.usage.output_tokens"]).toBe(12);
      const ttft = llm?.attributes["cetra.ttft_ns"];
      expect(typeof ttft).toBe("number");
      expect(ttft as number).toBeGreaterThanOrEqual(0);
    },
  },
  "sessions-context": {
    run: sessionsContext,
    assert: async (memory) => {
      const [span] = await finished(memory.exporter);
      expect(span?.name).toBe("support_turn");
      expect(span?.attributes["cetra.span.kind"]).toBe("agent");
      expect(span?.attributes["cetra.session.id"]).toBe("sess-9041");
      expect(span?.attributes["cetra.user.id"]).toBe("usr_42");
      expect(span?.attributes["cetra.metadata.user.name"]).toBe("Ada Lovelace");
      expect(span?.attributes["cetra.metadata.user.plan"]).toBe("pro");
      expect(span?.attributes["cetra.metadata.user.country"]).toBe("GB");
      expect(span?.attributes["cetra.output"]).toBe("Handled: Can I schedule a weekly CSV export?");
    },
  },
  "metadata-tags": {
    run: metadataTags,
    assert: async (memory) => {
      const [span] = await finished(memory.exporter);
      expect(span?.name).toBe("retrieve_docs");
      expect(span?.attributes["cetra.span.kind"]).toBe("retriever");
      expect(span?.attributes["cetra.tags"]).toEqual(["support", "rag-v2"]);
      expect(span?.attributes["cetra.metadata.customer"]).toBe("acme");
      expect(span?.attributes["cetra.metadata.region"]).toBe("eu-west");
      expect(span?.attributes["cetra.metadata.index"]).toBe("docs-en");
      expect(span?.attributes["cetra.metadata.top_k"]).toBe(5);
      expect(span?.attributes["cetra.output"]).toBe('["export-csv.md","sql-api.md"]');
    },
  },
  // The harness has pre-claimed init() (D-F-15), so mask and exportFilter here
  // are type-checked and executed via their span calls without activating a
  // second runtime (their runtime semantics are covered by mask.test.ts and
  // processor.test.ts).
  "privacy-mask": {
    run: privacyMask,
    assert: async (memory) => {
      const [span] = await finished(memory.exporter);
      expect(span?.name).toBe("draft_reply");
      expect(span?.attributes["cetra.input"]).toBe(
        "Contact billing@acme.example for invoice #1042.",
      );
      expect(span?.attributes["cetra.output"]).toBe(
        "Sent receipt to Contact billing@acme.example for invoice #1042.",
      );
    },
  },
  "privacy-export-filter": {
    run: privacyExportFilter,
    assert: async (memory) => {
      const spans = await finished(memory.exporter);
      expect(spans.map((s) => s.name)).toEqual(["GET /healthz", "answer_question"]);
      expect(spans[0]?.attributes["cetra.span.kind"]).toBe("chain");
      expect(spans[1]?.attributes["cetra.span.kind"]).toBe("agent");
    },
  },
  "eval-score": {
    run: evalScore,
    assert: async (memory) => {
      const [span] = await finished(memory.exporter);
      expect(span?.name).toBe("answer_question");
      expect(span?.attributes["cetra.input"]).toBe("How do I export Parquet?");
      expect(span?.attributes["cetra.output"]).toBe(
        "Run `cetra query --format parquet -o out.parquet ...`.",
      );
    },
  },
};

describe("documented examples", () => {
  let memory: MemoryRuntime;

  beforeEach(async () => {
    await resetForTests();
    // The examples call init() themselves; init is once per process (D-F-15),
    // so the harness claims the first call and keeps the memory runtime. The
    // score example queues one score whose cleanup flush would otherwise POST
    // for real (to the refused 127.0.0.1:9) and retry the refusals: the stub
    // answers 200 without touching the network.
    init({ enabled: false });
    memory = startMemory(undefined, undefined, { fetch: okFetch });
  });

  afterEach(async () => {
    await resetForTests();
  }, 30_000);

  for (const [name, example] of Object.entries(EXAMPLES_BY_NAME)) {
    it(name, async () => {
      const result = await example.run();
      await example.assert(memory, result);
    }, 30_000);
  }

  it("matches every marked block byte for byte", () => {
    const blocks = [...pages()].flatMap(([path, text]) => markedBlocks(path, text));
    const bodies = markedBodies(readFileSync(EXAMPLES, "utf8"));
    const sdkExports = loadSdkExports();
    const allowedExternal = loadAllowedExternalPackages();
    expect(Object.keys(EXAMPLES_BY_NAME).sort()).toEqual([...bodies.keys()].sort());
    expect([...new Set(blocks.map((block) => block.name))].sort()).toEqual(
      [...bodies.keys()].sort(),
    );
    for (const block of blocks) {
      const { imports, body } = splitLeadingImports(block.code);
      validateLeadingImports(
        `${block.path} block "${block.name}"`,
        imports,
        sdkExports,
        allowedExternal,
      );
      expect(body, `${block.path} block "${block.name}"`).toBe(bodies.get(block.name));
    }
  }, 30_000);
});

describe("leading import verification", () => {
  it("returns the full block unchanged when there are no leading imports", () => {
    const legacy = 'init({ apiKey: "sk" });\nconsole.log("ok");';
    const { imports, body } = splitLeadingImports(legacy);
    expect(imports).toEqual([]);
    expect(body).toBe(legacy);
  });

  it("strips single-line, multi-line, type, default, and namespace imports while preserving leading comments", () => {
    const code = [
      'import cetra, { init } from "@cetra-ai/sdk";',
      "import {",
      "  withContext,",
      "  withLlmSpan,",
      '} from "@cetra-ai/sdk";',
      'import type { Span } from "@cetra-ai/sdk";',
      'import * as openai from "@cetra-ai/sdk/openai";',
      "",
      "// Keep this leading comment on the body",
      "init();",
    ].join("\n");
    const { imports, body } = splitLeadingImports(code);
    expect(imports).toHaveLength(4);
    expect(body).toBe("// Keep this leading comment on the body\ninit();");
  });

  it("accepts valid SDK, aliased, namespace, and peer package imports", () => {
    const sdkExports = loadSdkExports();
    const allowedExternal = loadAllowedExternalPackages();
    const code = [
      'import { init as initCetra, withContext } from "@cetra-ai/sdk";',
      'import type { SpanOptions } from "@cetra-ai/sdk";',
      'import { openai } from "@cetra-ai/sdk/openai";',
      'import * as cetra from "@cetra-ai/sdk";',
      'import OpenAI from "openai";',
      'import Anthropic from "@anthropic-ai/sdk";',
      'import { CallbackManager } from "@langchain/core/callbacks/manager";',
      "initCetra();",
    ].join("\n");
    const { imports } = splitLeadingImports(code);
    expect(() =>
      validateLeadingImports("valid-imports", imports, sdkExports, allowedExternal),
    ).not.toThrow();
  }, 30_000);

  it("rejects an unknown @cetra-ai/sdk export", () => {
    const sdkExports = loadSdkExports();
    const allowedExternal = loadAllowedExternalPackages();
    const { imports } = splitLeadingImports('import { doesNotExist } from "@cetra-ai/sdk";\n');
    expect(() =>
      validateLeadingImports("unknown-export", imports, sdkExports, allowedExternal),
    ).toThrow('unknown-export: "@cetra-ai/sdk" does not export "doesNotExist"');
  }, 30_000);

  it("rejects an unknown @cetra-ai/sdk/* subpath", () => {
    const sdkExports = loadSdkExports();
    const allowedExternal = loadAllowedExternalPackages();
    const { imports } = splitLeadingImports('import { foo } from "@cetra-ai/sdk/unknown";\n');
    expect(() =>
      validateLeadingImports("unknown-subpath", imports, sdkExports, allowedExternal),
    ).toThrow('unknown-subpath: unknown SDK entry point "@cetra-ai/sdk/unknown"');
  }, 30_000);

  it("rejects a default import from @cetra-ai/sdk", () => {
    const sdkExports = loadSdkExports();
    const allowedExternal = loadAllowedExternalPackages();
    const { imports } = splitLeadingImports('import cetra from "@cetra-ai/sdk";\n');
    expect(() =>
      validateLeadingImports("default-export", imports, sdkExports, allowedExternal),
    ).toThrow('default-export: "@cetra-ai/sdk" has no default export');
  }, 30_000);

  it("rejects an undeclared third-party package", () => {
    const sdkExports = loadSdkExports();
    const allowedExternal = loadAllowedExternalPackages();
    const { imports } = splitLeadingImports('import foo from "left-pad";\n');
    expect(() =>
      validateLeadingImports("undeclared-pkg", imports, sdkExports, allowedExternal),
    ).toThrow('undeclared-pkg: external import "left-pad" is not a declared peer package');
  }, 30_000);
});

/** The README and every Markdown or MDX page of the docs site, by path. */
function pages(): Map<string, string> {
  const found = new Map<string, string>([[fileURLToPath(README), readFileSync(README, "utf8")]]);
  const site = fileURLToPath(SITE);
  if (existsSync(site)) {
    for (const entry of readdirSync(site, { recursive: true, encoding: "utf8" }).sort()) {
      if (/\.mdx?$/.test(entry)) {
        found.set(`${site}${entry}`, readFileSync(`${site}${entry}`, "utf8"));
      }
    }
  }
  return found;
}

/** A `fetch` that answers 200 to everything; no request leaves the process. */
const okFetch: FetchLike = () =>
  Promise.resolve({ status: 200, ok: true, headers: { get: () => null } });

interface Block {
  readonly path: string;
  readonly name: string;
  readonly code: string;
}

/** The `ts` fenced blocks preceded by an `example:<name>` HTML or MDX comment. */
function markedBlocks(path: string, markdown: string): Block[] {
  const blocks: Block[] = [];
  const lines = markdown.split("\n");
  for (let i = 0; i < lines.length; i++) {
    const marker = /^(?:<!-- example:([a-z0-9-]+) -->|\{\/\* example:([a-z0-9-]+) \*\/\})$/.exec(
      lines[i] ?? "",
    );
    if (marker === null) {
      continue;
    }
    const name = marker[1] ?? marker[2] ?? "";
    if (lines[i + 1] !== "```ts") {
      throw new Error(`${path}: no ts fence after the "${name}" marker`);
    }
    const close = lines.indexOf("```", i + 2);
    if (close === -1) {
      throw new Error(`${path}: unterminated fence after the "${name}" marker`);
    }
    blocks.push({ path, name, code: lines.slice(i + 2, close).join("\n") });
  }
  return blocks;
}

/** The bodies of the functions marked `// example:<name>`, dedented. */
function markedBodies(source: string): Map<string, string> {
  const bodies = new Map<string, string>();
  const lines = source.split("\n");
  for (let i = 0; i < lines.length; i++) {
    const marker = /^\/\/ example:([a-z0-9-]+)$/.exec(lines[i] ?? "");
    if (marker === null) {
      continue;
    }
    const open = lines.findIndex((line, index) => index > i && line.startsWith("export "));
    if (open === -1) {
      throw new Error(`no exported function after the "${marker[1]}" marker`);
    }
    // Biome keeps the top-level closing brace at column 0; inner braces are
    // indented, so the first line that is exactly "}" closes the function.
    const close = lines.indexOf("}", open + 1);
    if (close === -1) {
      throw new Error(`unterminated function after the "${marker[1]}" marker`);
    }
    bodies.set(marker[1] ?? "", dedent(lines.slice(open + 1, close)));
  }
  return bodies;
}

/** Strip the body's common leading indentation (blank lines stay blank). */
function dedent(lines: string[]): string {
  const widths = lines
    .filter((line) => line.trim() !== "")
    .map((line) => line.length - line.trimStart().length);
  const width = widths.length > 0 ? Math.min(...widths) : 0;
  return lines.map((line) => line.slice(width)).join("\n");
}

let cachedSdkExports: Map<string, Set<string>> | undefined;

/** Exported symbol names (values and types) for each `@cetra-ai/sdk*` entry point, cached. */
function loadSdkExports(): Map<string, Set<string>> {
  if (cachedSdkExports !== undefined) {
    return cachedSdkExports;
  }
  const resolved = Object.entries(SDK_ENTRIES).map(
    ([entry, file]) => [entry, file, fileURLToPath(new URL(file, import.meta.url))] as const,
  );
  const program = ts.createProgram(
    resolved.map(([, , path]) => path),
    {
      strict: true,
      module: ts.ModuleKind.NodeNext,
      moduleResolution: ts.ModuleResolutionKind.NodeNext,
      skipLibCheck: true,
    },
  );
  const checker = program.getTypeChecker();
  const exportsByEntry = new Map<string, Set<string>>();
  for (const [entry, file, path] of resolved) {
    const source = program.getSourceFile(path);
    if (source === undefined) {
      throw new Error(`no source ${file}`);
    }
    const symbol = checker.getSymbolAtLocation(source);
    const names =
      symbol === undefined
        ? new Set<string>()
        : new Set(checker.getExportsOfModule(symbol).map((exported) => exported.getName()));
    exportsByEntry.set(entry, names);
  }
  cachedSdkExports = exportsByEntry;
  return exportsByEntry;
}

/** Package names declared in `peerDependencies` of `sdks/typescript/package.json`. */
function loadAllowedExternalPackages(): Set<string> {
  const pkg = JSON.parse(readFileSync(PACKAGE, "utf8")) as {
    peerDependencies?: Record<string, unknown>;
  };
  return new Set(Object.keys(pkg.peerDependencies ?? {}));
}

/** Split leading `import` declarations from a TS example block, leaving the remaining body. */
function splitLeadingImports(code: string): {
  readonly imports: readonly ts.ImportDeclaration[];
  readonly body: string;
} {
  const sourceFile = ts.createSourceFile("example.ts", code, ts.ScriptTarget.Latest, true);
  const imports: ts.ImportDeclaration[] = [];
  let bodyStart = 0;
  for (const statement of sourceFile.statements) {
    if (ts.isImportDeclaration(statement)) {
      imports.push(statement);
      bodyStart = statement.getEnd();
    } else {
      break;
    }
  }
  if (imports.length === 0) {
    return { imports, body: code };
  }
  // Drop the newline(s) between the last import and the first body statement/comment.
  const body = code.slice(bodyStart).replace(/^(?:\r?\n)+/, "");
  return { imports, body };
}

/** Validate that every leading import targets a real SDK export or a declared peer package. */
function validateLeadingImports(
  where: string,
  imports: readonly ts.ImportDeclaration[],
  sdkExports: ReadonlyMap<string, ReadonlySet<string>>,
  allowedExternal: ReadonlySet<string>,
): void {
  for (const decl of imports) {
    if (!ts.isStringLiteral(decl.moduleSpecifier)) {
      throw new Error(`${where}: non-literal import specifier`);
    }
    const spec = decl.moduleSpecifier.text;
    if (spec === "@cetra-ai/sdk" || spec.startsWith("@cetra-ai/sdk/")) {
      const exported = sdkExports.get(spec);
      if (exported === undefined) {
        throw new Error(`${where}: unknown SDK entry point "${spec}"`);
      }
      const clause = decl.importClause;
      if (clause === undefined) {
        continue;
      }
      if (clause.name !== undefined) {
        throw new Error(`${where}: "${spec}" has no default export`);
      }
      const bindings = clause.namedBindings;
      if (bindings !== undefined && ts.isNamedImports(bindings)) {
        for (const element of bindings.elements) {
          const importedName = element.propertyName?.text ?? element.name.text;
          if (!exported.has(importedName)) {
            throw new Error(`${where}: "${spec}" does not export "${importedName}"`);
          }
        }
      }
    } else {
      const matchesPeer = [...allowedExternal].some(
        (pkg) => spec === pkg || spec.startsWith(`${pkg}/`),
      );
      if (!matchesPeer) {
        throw new Error(`${where}: external import "${spec}" is not a declared peer package`);
      }
    }
  }
}
