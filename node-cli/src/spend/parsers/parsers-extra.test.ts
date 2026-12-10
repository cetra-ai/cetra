import { createHash } from "node:crypto";
import { mkdirSync, mkdtempSync, rmSync, symlinkSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { pathToFileURL } from "node:url";
import { afterEach, describe, expect, it } from "vitest";
import { forEachLine, parseTimestampMs } from "./fs-utils.js";
import { scanLocalAgents } from "./index.js";

let sqliteModule: typeof import("node:sqlite") | undefined;
try {
  sqliteModule = await import("node:sqlite");
} catch {
  sqliteModule = undefined;
}

const tempDirs: string[] = [];

function makeTempDir(prefix = "agentwaste-parsers-extra-"): string {
  const dir = mkdtempSync(join(tmpdir(), prefix));
  tempDirs.push(dir);
  return dir;
}

afterEach(() => {
  while (tempDirs.length > 0) {
    const dir = tempDirs.pop();
    if (dir) {
      rmSync(dir, { recursive: true, force: true });
    }
  }
});

describe("parsers-extra", () => {
  describe("parseTimestampMs", () => {
    it("parses seconds, milliseconds, SQLite CURRENT_TIMESTAMP as UTC, and ISO strings", () => {
      expect(parseTimestampMs(1_700_000_000)).toBe(1_700_000_000_000);
      expect(parseTimestampMs(1_700_000_000_123)).toBe(1_700_000_000_123);
      expect(parseTimestampMs("1700000000")).toBe(1_700_000_000_000);
      expect(parseTimestampMs("2026-05-01 12:30:45")).toBe(Date.parse("2026-05-01T12:30:45Z"));
      expect(parseTimestampMs("2026-05-01T12:30:45.500Z")).toBe(
        Date.parse("2026-05-01T12:30:45.500Z"),
      );
      expect(parseTimestampMs("")).toBeUndefined();
      expect(parseTimestampMs(0)).toBeUndefined();
      expect(parseTimestampMs("not-a-date")).toBeUndefined();
    });
  });

  describe("forEachLine", () => {
    it("handles CRLF, empty lines, trailing newlines, and missing trailing newlines", async () => {
      const dir = makeTempDir();
      const file = join(dir, "lines.txt");
      writeFileSync(file, "first\r\n\r\nsecond\nthird", "utf8");
      const lines: string[] = [];
      await forEachLine(file, (line) => lines.push(line));
      expect(lines).toEqual(["first", "", "second", "third"]);

      const trailingFile = join(dir, "trailing.txt");
      writeFileSync(trailingFile, "alpha\r\nbeta\n", "utf8");
      const trailingLines: string[] = [];
      await forEachLine(trailingFile, (line) => trailingLines.push(line));
      expect(trailingLines).toEqual(["alpha", "beta"]);

      const emptyFile = join(dir, "empty.txt");
      writeFileSync(emptyFile, "", "utf8");
      const emptyLines: string[] = [];
      await forEachLine(emptyFile, (line) => emptyLines.push(line));
      expect(emptyLines).toEqual([]);
    });
  });

  describe("antigravity", () => {
    it("parses PLANNER_RESPONSE lines, ignores non-planner lines and prompt text, and works with missing DB", async () => {
      const homeDir = makeTempDir();
      const customRoot = makeTempDir();
      const logDir = join(customRoot, "brain", "conv-1", ".system_generated", "logs");
      mkdirSync(logDir, { recursive: true });

      writeFileSync(
        join(logDir, "transcript.jsonl"),
        [
          JSON.stringify({
            type: "USER_INPUT",
            created_at: "2026-05-01T10:00:00Z",
            content: 'User mentioned "input_tokens" and "PLANNER_RESPONSE" in prompt',
            input_tokens: 999,
          }),
          JSON.stringify({
            type: "PLANNER_RESPONSE",
            created_at: "2026-05-01T10:01:00Z",
            model: "gemini-2.5-pro",
            input_tokens: 1200,
            output_tokens: 300,
            cache_read_tokens: 800,
            content: "never retained",
            thinking: "never retained",
          }),
          JSON.stringify({
            type: "PLANNER_RESPONSE",
            created_at: "2026-05-01T10:02:00Z",
            model: "claude-sonnet-4-6",
            input_tokens: 400,
            output_tokens: 100,
            cache_read_tokens: 0,
          }),
          JSON.stringify({
            type: "PLANNER_RESPONSE",
            created_at: "2026-05-01T10:03:00Z",
            model: "gemini-2.5-pro",
            input_tokens: 0,
            output_tokens: 0,
            cache_read_tokens: 0,
          }),
          "{broken json",
        ].join("\n"),
      );

      const res = await scanLocalAgents({
        homeDir,
        env: { ANTIGRAVITY_HOME: customRoot },
        agents: ["antigravity"],
        fromMs: Date.parse("2026-05-01T00:00:00Z"),
        toMs: Date.parse("2026-05-02T00:00:00Z"),
      });

      expect(res.events).toHaveLength(2);
      expect(res.events[0]).toEqual({
        agent: "antigravity",
        sessionId: "conv-1",
        timestampMs: Date.parse("2026-05-01T10:01:00Z"),
        model: "gemini-2.5-pro",
        provider: "gcp.gemini",
        isSubagent: false,
        tokens: {
          input: 1200,
          output: 300,
          cacheRead: 800,
          cacheWrite: 0,
        },
      });
      expect(res.events[1]).toEqual({
        agent: "antigravity",
        sessionId: "conv-1",
        timestampMs: Date.parse("2026-05-01T10:02:00Z"),
        model: "claude-sonnet-4-6",
        isSubagent: false,
        tokens: {
          input: 400,
          output: 100,
          cacheRead: 0,
          cacheWrite: 0,
        },
      });
    });

    it("degrades gracefully on corrupt conversation_summaries.db without throwing", async () => {
      const homeDir = makeTempDir();
      const agRoot = join(homeDir, ".gemini", "antigravity");
      const logDir = join(agRoot, "brain", "conv-corrupt", ".system_generated", "logs");
      mkdirSync(logDir, { recursive: true });
      writeFileSync(join(agRoot, "conversation_summaries.db"), "not a valid sqlite file", "utf8");
      writeFileSync(
        join(logDir, "transcript.jsonl"),
        `${JSON.stringify({
          type: "PLANNER_RESPONSE",
          created_at: "2026-05-01T12:00:00Z",
          model: "gemini-2.5-flash",
          input_tokens: 50,
          output_tokens: 25,
          cache_read_tokens: 0,
        })}\n`,
      );

      const res = await scanLocalAgents({
        homeDir,
        agents: ["antigravity"],
        fromMs: null,
        toMs: Date.parse("2026-05-02T00:00:00Z"),
      });

      expect(res.events).toHaveLength(1);
      expect(res.events[0]).toMatchObject({
        agent: "antigravity",
        sessionId: "conv-corrupt",
        isSubagent: false,
      });
      expect(res.events[0]?.cwd).toBeUndefined();
    });

    it.skipIf(!sqliteModule)(
      "reads conversation_summaries.db workspace_uris, rolls up parent_conversation_id subagents, and guards cycles",
      async () => {
        if (!sqliteModule) return;
        const homeDir = makeTempDir();
        const agRoot = join(homeDir, ".gemini", "antigravity");
        const brainDir = join(agRoot, "brain");
        mkdirSync(brainDir, { recursive: true });

        const dbPath = join(agRoot, "conversation_summaries.db");
        const db = new sqliteModule.DatabaseSync(dbPath);
        try {
          db.exec(`
            CREATE TABLE conversation_summaries (
              conversation_id TEXT PRIMARY KEY,
              workspace_uris TEXT,
              parent_conversation_id TEXT
            );
          `);
          const insert = db.prepare(
            "INSERT INTO conversation_summaries (conversation_id, workspace_uris, parent_conversation_id) VALUES (?, ?, ?)",
          );
          const repoHref = pathToFileURL("/work/antigravity-app").href;
          const cycleHrefA = pathToFileURL("/work/cycle-a").href;
          const cycleHrefB = pathToFileURL("/work/cycle-b").href;

          insert.run(
            "root-conv",
            JSON.stringify(["https://example.com/ignored", "file://[invalid", repoHref]),
            null,
          );
          insert.run("child-conv", null, "root-conv");
          insert.run("cyc-a", JSON.stringify([cycleHrefA]), "cyc-b");
          insert.run("cyc-b", JSON.stringify([cycleHrefB]), "cyc-a");
        } finally {
          db.close();
        }

        const writeTurn = (convId: string, tokens: number) => {
          const dir = join(brainDir, convId, ".system_generated", "logs");
          mkdirSync(dir, { recursive: true });
          writeFileSync(
            join(dir, "transcript.jsonl"),
            `${JSON.stringify({
              type: "PLANNER_RESPONSE",
              created_at: "2026-05-01T14:00:00Z",
              model: "gemini-2.5-pro",
              input_tokens: tokens,
              output_tokens: 10,
              cache_read_tokens: 0,
            })}\n`,
          );
        };

        writeTurn("root-conv", 100);
        writeTurn("child-conv", 200);
        writeTurn("cyc-a", 300);

        const res = await scanLocalAgents({
          homeDir,
          agents: ["antigravity"],
          fromMs: null,
          toMs: Date.parse("2026-05-02T00:00:00Z"),
        });

        expect(res.events).toHaveLength(3);
        const byInput = new Map(res.events.map((e) => [e.tokens.input, e]));

        expect(byInput.get(100)).toMatchObject({
          sessionId: "root-conv",
          cwd: "/work/antigravity-app",
          isSubagent: false,
        });
        expect(byInput.get(200)).toMatchObject({
          sessionId: "root-conv",
          cwd: "/work/antigravity-app",
          isSubagent: true,
        });
        expect(byInput.get(300)).toMatchObject({
          sessionId: "cyc-a",
          cwd: "/work/cycle-a",
          isSubagent: false,
        });
      },
    );

    it.skipIf(!sqliteModule)(
      "falls back to legacy conversation_summaries without parent_conversation_id and reads conversation_parents",
      async () => {
        if (!sqliteModule) return;
        const homeDir = makeTempDir();
        const agRoot = join(homeDir, ".gemini", "antigravity");
        const brainDir = join(agRoot, "brain");
        mkdirSync(brainDir, { recursive: true });

        const dbPath = join(agRoot, "conversation_summaries.db");
        const db = new sqliteModule.DatabaseSync(dbPath);
        try {
          db.exec(`
            CREATE TABLE conversation_summaries (
              conversation_id TEXT PRIMARY KEY,
              workspace_uris TEXT
            );
            CREATE TABLE conversation_parents (
              conversation_id TEXT PRIMARY KEY,
              parent_id TEXT
            );
          `);
          db.prepare(
            "INSERT INTO conversation_summaries (conversation_id, workspace_uris) VALUES (?, ?)",
          ).run("legacy-root", JSON.stringify([pathToFileURL("/work/legacy-ag").href]));
          db.prepare(
            "INSERT INTO conversation_parents (conversation_id, parent_id) VALUES (?, ?)",
          ).run("legacy-child", "legacy-root");
        } finally {
          db.close();
        }

        const dir = join(brainDir, "legacy-child", ".system_generated", "logs");
        mkdirSync(dir, { recursive: true });
        writeFileSync(
          join(dir, "transcript.jsonl"),
          `${JSON.stringify({
            type: "PLANNER_RESPONSE",
            created_at: "2026-05-01T15:00:00Z",
            model: "gemini-2.5-flash",
            input_tokens: 150,
            output_tokens: 30,
            cache_read_tokens: 0,
          })}\n`,
        );

        const res = await scanLocalAgents({
          homeDir,
          agents: ["antigravity"],
          fromMs: null,
          toMs: Date.parse("2026-05-02T00:00:00Z"),
        });

        expect(res.events).toHaveLength(1);
        expect(res.events[0]).toMatchObject({
          agent: "antigravity",
          sessionId: "legacy-root",
          cwd: "/work/legacy-ag",
          isSubagent: true,
        });
      },
    );
  });

  describe("pi, oh-my-pi, and openclaw", () => {
    it("parses Pi session header, model_change fallback, message turns, standalone usage, cost.total, and env overrides", async () => {
      const homeDir = makeTempDir();
      const agentDir = makeTempDir();
      const sessionDirOverride = makeTempDir();

      // Write a file under PI_CODING_AGENT_DIR/sessions that should be scanned when PI_CODING_AGENT_SESSION_DIR is unset
      const agentSessionsDir = join(agentDir, "sessions", "proj-1");
      mkdirSync(agentSessionsDir, { recursive: true });
      writeFileSync(
        join(agentSessionsDir, "pi-main.jsonl"),
        [
          JSON.stringify({
            type: "session",
            id: "sess-pi-1",
            cwd: "/work/pi-repo",
          }),
          JSON.stringify({
            type: "model_change",
            provider: "anthropic",
            modelId: "claude-sonnet-4-6",
          }),
          JSON.stringify({
            type: "message",
            timestamp: "2026-05-01T10:00:00Z",
            message: {
              role: "user",
              content: "hello",
            },
          }),
          JSON.stringify({
            type: "message",
            timestamp: "2026-05-01T10:01:00Z",
            message: {
              role: "assistant",
              usage: {
                input: 500,
                output: 120,
                cacheRead: 300,
                cacheWrite: 50,
                cost: { total: 0.0123 },
              },
            },
          }),
          JSON.stringify({
            type: "usage",
            timestamp: "2026-05-01T10:02:00Z",
            model: "gpt-5.2",
            provider: "openai",
            usage: {
              input: 200,
              output: 40,
              cacheRead: 0,
              cacheWrite: 0,
            },
          }),
        ].join("\n"),
      );

      const viaAgentDir = await scanLocalAgents({
        homeDir,
        env: { PI_CODING_AGENT_DIR: agentDir },
        agents: ["pi"],
        fromMs: null,
        toMs: Date.parse("2026-05-02T00:00:00Z"),
      });

      expect(viaAgentDir.events).toHaveLength(2);
      expect(viaAgentDir.events[0]).toEqual({
        agent: "pi",
        sessionId: "sess-pi-1",
        timestampMs: Date.parse("2026-05-01T10:01:00Z"),
        model: "claude-sonnet-4-6",
        provider: "anthropic",
        cwd: "/work/pi-repo",
        isSubagent: false,
        tokens: { input: 500, output: 120, cacheRead: 300, cacheWrite: 50 },
        reportedCostUsd: 0.0123,
      });
      expect(viaAgentDir.events[1]).toEqual({
        agent: "pi",
        sessionId: "sess-pi-1",
        timestampMs: Date.parse("2026-05-01T10:02:00Z"),
        model: "gpt-5.2",
        provider: "openai",
        cwd: "/work/pi-repo",
        isSubagent: false,
        tokens: { input: 200, output: 40, cacheRead: 0, cacheWrite: 0 },
      });

      // PI_CODING_AGENT_SESSION_DIR takes precedence over PI_CODING_AGENT_DIR and tests parentSession subagent flag
      writeFileSync(
        join(sessionDirOverride, "sub.jsonl"),
        [
          JSON.stringify({
            type: "session",
            id: "sess-pi-sub",
            parentSession: "sess-pi-1",
            cwd: "/work/pi-repo",
          }),
          JSON.stringify({
            type: "message",
            timestamp: "2026-05-01T11:00:00Z",
            message: {
              role: "assistant",
              responseModel: "claude-haiku-4-5",
              provider: "anthropic",
              usage: { input: 100, output: 20, cacheRead: 0, cacheWrite: 0 },
            },
          }),
        ].join("\n"),
      );

      const viaSessionDir = await scanLocalAgents({
        homeDir,
        env: {
          PI_CODING_AGENT_DIR: agentDir,
          PI_CODING_AGENT_SESSION_DIR: sessionDirOverride,
        },
        agents: ["pi"],
        fromMs: null,
        toMs: Date.parse("2026-05-02T00:00:00Z"),
      });

      expect(viaSessionDir.events).toHaveLength(1);
      expect(viaSessionDir.events[0]).toMatchObject({
        agent: "pi",
        sessionId: "sess-pi-sub",
        model: "claude-haiku-4-5",
        isSubagent: true,
      });
    });

    it("scans ~/.omp/agent/sessions for oh-my-pi and does not double-count PI_CODING_AGENT_DIR", async () => {
      const homeDir = makeTempDir();
      const sharedPiDir = makeTempDir();

      const piSessDir = join(sharedPiDir, "sessions");
      mkdirSync(piSessDir, { recursive: true });
      writeFileSync(
        join(piSessDir, "pi-only.jsonl"),
        `${JSON.stringify({
          type: "usage",
          timestamp: "2026-05-01T09:00:00Z",
          model: "gpt-5.2",
          usage: { input: 10, output: 5, cacheRead: 0, cacheWrite: 0 },
        })}\n`,
      );

      const ompSessDir = join(homeDir, ".omp", "agent", "sessions");
      mkdirSync(ompSessDir, { recursive: true });
      writeFileSync(
        join(ompSessDir, "omp-1.jsonl"),
        `${JSON.stringify({
          type: "usage",
          timestamp: "2026-05-01T09:05:00Z",
          model: "claude-sonnet-4-6",
          usage: { input: 70, output: 30, cacheRead: 0, cacheWrite: 0 },
        })}\n`,
      );

      const res = await scanLocalAgents({
        homeDir,
        env: { PI_CODING_AGENT_DIR: sharedPiDir },
        agents: ["pi", "oh-my-pi"],
        fromMs: null,
        toMs: Date.parse("2026-05-02T00:00:00Z"),
      });

      const piEvents = res.events.filter((e) => e.agent === "pi");
      const ompEvents = res.events.filter((e) => e.agent === "oh-my-pi");
      expect(piEvents).toHaveLength(1);
      expect(ompEvents).toHaveLength(1);
      expect(ompEvents[0]).toMatchObject({
        agent: "oh-my-pi",
        sessionId: "omp-1",
        tokens: { input: 70, output: 30, cacheRead: 0, cacheWrite: 0 },
      });
    });

    it("scans OPENCLAW_STATE_DIR and legacy ~/.clawdbot with dedupe and per-sessionsDir sessions.json enrichment", async () => {
      const homeDir = makeTempDir();
      const customState = join(homeDir, ".openclaw");
      const mainSessionsDir = join(customState, "agents", "coder", "sessions");
      const legacySessionsDir = join(homeDir, ".clawdbot", "agents", "helper", "sessions");
      mkdirSync(mainSessionsDir, { recursive: true });
      mkdirSync(legacySessionsDir, { recursive: true });

      // Symlink ~/.moltbot -> customState to verify directory deduplication
      symlinkSync(customState, join(homeDir, ".moltbot"));

      writeFileSync(
        join(mainSessionsDir, "sessions.json"),
        JSON.stringify({
          "agent:coder:main": {
            sessionId: "oc-main-id",
            sessionFile: "/tmp/ignored/main-file.jsonl",
            cwd: "/work/openclaw-main",
          },
          "agent:coder:subagent:1": {
            sessionId: "oc-sub-id",
            workspaceDir: "/work/openclaw-sub",
          },
          "agent:coder:spawned": {
            sessionId: "oc-spawned-id",
            spawnedBy: "oc-main-id",
            cwd: "/work/openclaw-spawned",
          },
        }),
      );

      writeFileSync(
        join(mainSessionsDir, "main-file.jsonl"),
        `${JSON.stringify({
          type: "usage",
          timestamp: "2026-05-01T10:00:00Z",
          model: "claude-sonnet-4-6",
          usage: { input: 100, output: 50, cacheRead: 0, cacheWrite: 0 },
        })}\n`,
      );

      writeFileSync(
        join(mainSessionsDir, "sub-file.jsonl"),
        [
          JSON.stringify({ type: "session", id: "oc-sub-id" }),
          JSON.stringify({
            type: "usage",
            timestamp: "2026-05-01T10:05:00Z",
            model: "claude-sonnet-4-6",
            usage: { input: 200, output: 60, cacheRead: 0, cacheWrite: 0 },
          }),
        ].join("\n"),
      );

      // Legacy ~/.clawdbot session with same sessionId stem should NOT inherit coder's sessions.json
      writeFileSync(
        join(legacySessionsDir, "oc-spawned-id.jsonl"),
        [
          JSON.stringify({ type: "session", id: "legacy-only-id", cwd: "/work/legacy-repo" }),
          JSON.stringify({
            type: "usage",
            timestamp: "2026-05-01T10:10:00Z",
            model: "gpt-5.2",
            usage: { input: 300, output: 70, cacheRead: 0, cacheWrite: 0 },
          }),
        ].join("\n"),
      );

      const res = await scanLocalAgents({
        homeDir,
        env: { OPENCLAW_STATE_DIR: customState },
        agents: ["openclaw"],
        fromMs: null,
        toMs: Date.parse("2026-05-02T00:00:00Z"),
      });

      expect(res.events).toHaveLength(3);
      const byInput = new Map(res.events.map((e) => [e.tokens.input, e]));

      expect(byInput.get(100)).toMatchObject({
        agent: "openclaw",
        sessionId: "main-file",
        cwd: "/work/openclaw-main",
        isSubagent: false,
      });
      expect(byInput.get(200)).toMatchObject({
        agent: "openclaw",
        sessionId: "oc-sub-id",
        cwd: "/work/openclaw-sub",
        isSubagent: true,
      });
      expect(byInput.get(300)).toMatchObject({
        agent: "openclaw",
        sessionId: "legacy-only-id",
        cwd: "/work/legacy-repo",
        isSubagent: false,
      });
    });
  });

  describe("qwen-code", () => {
    it("computes uncached input and output+thoughts across chats and archive subdirs", async () => {
      const homeDir = makeTempDir();
      const chatsDir = join(homeDir, ".qwen", "projects", "work-repo", "chats");
      const archiveDir = join(chatsDir, "archive");
      mkdirSync(chatsDir, { recursive: true });
      mkdirSync(archiveDir, { recursive: true });

      writeFileSync(
        join(chatsDir, "sess-1.jsonl"),
        [
          JSON.stringify({
            type: "user",
            timestamp: "2026-05-01T10:00:00Z",
            text: 'Prompt mentioning "usageMetadata"',
          }),
          JSON.stringify({
            type: "assistant",
            sessionId: "qwen-sess-1",
            cwd: "/work/qwen-app",
            timestamp: "2026-05-01T10:01:00Z",
            model: "qwen3-coder-plus",
            usageMetadata: {
              promptTokenCount: 1500,
              cachedContentTokenCount: 500,
              candidatesTokenCount: 200,
              thoughtsTokenCount: 100,
            },
          }),
        ].join("\n"),
      );

      writeFileSync(
        join(archiveDir, "archived-sess.jsonl"),
        `${JSON.stringify({
          timestamp: "2026-05-01T11:00:00Z",
          model: "qwen3-coder-plus",
          usageMetadata: {
            promptTokenCount: 400,
            cachedContentTokenCount: 600,
            candidatesTokenCount: 80,
          },
        })}\n`,
      );

      const res = await scanLocalAgents({
        homeDir,
        agents: ["qwen-code"],
        fromMs: Date.parse("2026-05-01T00:00:00Z"),
        toMs: Date.parse("2026-05-02T00:00:00Z"),
      });

      expect(res.events).toHaveLength(2);
      const bySession = new Map(res.events.map((e) => [e.sessionId, e]));

      expect(bySession.get("qwen-sess-1")).toEqual({
        agent: "qwen-code",
        sessionId: "qwen-sess-1",
        timestampMs: Date.parse("2026-05-01T10:01:00Z"),
        model: "qwen3-coder-plus",
        cwd: "/work/qwen-app",
        isSubagent: false,
        tokens: {
          input: 1000,
          output: 300,
          cacheRead: 500,
          cacheWrite: 0,
        },
      });

      expect(bySession.get("archived-sess")).toEqual({
        agent: "qwen-code",
        sessionId: "archived-sess",
        timestampMs: Date.parse("2026-05-01T11:00:00Z"),
        model: "qwen3-coder-plus",
        isSubagent: false,
        tokens: {
          input: 0,
          output: 80,
          cacheRead: 600,
          cacheWrite: 0,
        },
      });
    });
  });

  describe("cline, roo-code, and kilo-code", () => {
    it("parses Cline editor paths, CLINE_DATA_DIR, task_metadata model_usage, cost, and ignores request", async () => {
      const homeDir = makeTempDir();
      const xdgConfig = join(homeDir, "xdg-cfg");
      const clineDataDir = join(homeDir, "cline-cli-data");

      // Editor globalStorage task with task_metadata.json
      const editorTask = join(
        xdgConfig,
        "Cursor",
        "User",
        "globalStorage",
        "saoudrizwan.claude-dev",
        "tasks",
        "task-editor-1",
      );
      mkdirSync(editorTask, { recursive: true });
      writeFileSync(
        join(editorTask, "task_metadata.json"),
        JSON.stringify({
          model_usage: [
            {
              ts: "2026-05-01T10:00:00Z",
              model_id: "claude-sonnet-4-6",
              model_provider_id: "anthropic",
            },
            {
              ts: "2026-05-01T10:05:00Z",
              model_id: "gpt-5.2",
              model_provider_id: "openai",
            },
          ],
        }),
      );
      writeFileSync(
        join(editorTask, "ui_messages.json"),
        JSON.stringify([
          {
            ts: "2026-05-01T09:59:00Z",
            type: "say",
            say: "api_req_started",
            text: JSON.stringify({
              request: "secret user prompt with tokensIn: 999999",
              tokensIn: 100,
              tokensOut: 20,
              cacheReads: 50,
              cacheWrites: 10,
              cost: 0.0042,
            }),
          },
          {
            ts: "2026-05-01T10:06:00Z",
            type: "say",
            say: "api_req_started",
            text: JSON.stringify({
              request: "second secret prompt",
              tokensIn: 300,
              tokensOut: 40,
              cacheReads: 0,
              cacheWrites: 0,
            }),
          },
          {
            ts: "2026-05-01T10:07:00Z",
            type: "say",
            say: "text",
            text: "ignored non-api message",
          },
        ]),
      );

      // CLINE_DATA_DIR standalone CLI task without task_metadata.json -> "unknown"
      const cliTask = join(clineDataDir, "data", "tasks", "task-cli-1");
      mkdirSync(cliTask, { recursive: true });
      writeFileSync(
        join(cliTask, "ui_messages.json"),
        JSON.stringify([
          {
            ts: "2026-05-01T11:00:00Z",
            type: "say",
            say: "api_req_started",
            text: JSON.stringify({
              tokensIn: 500,
              tokensOut: 150,
            }),
          },
          {
            ts: "2026-05-01T11:01:00Z",
            type: "say",
            say: "api_req_started",
            text: JSON.stringify({ tokensIn: 0, tokensOut: 0 }),
          },
        ]),
      );

      const res = await scanLocalAgents({
        homeDir,
        env: { XDG_CONFIG_HOME: xdgConfig, CLINE_DATA_DIR: clineDataDir },
        agents: ["cline"],
        fromMs: Date.parse("2026-05-01T00:00:00Z"),
        toMs: Date.parse("2026-05-02T00:00:00Z"),
      });

      expect(res.events).toHaveLength(3);
      expect(res.events[0]).toEqual({
        agent: "cline",
        sessionId: "task-editor-1",
        timestampMs: Date.parse("2026-05-01T09:59:00Z"),
        model: "claude-sonnet-4-6",
        provider: "anthropic",
        isSubagent: false,
        tokens: { input: 100, output: 20, cacheRead: 50, cacheWrite: 10 },
        reportedCostUsd: 0.0042,
      });
      expect(res.events[1]).toEqual({
        agent: "cline",
        sessionId: "task-editor-1",
        timestampMs: Date.parse("2026-05-01T10:06:00Z"),
        model: "gpt-5.2",
        provider: "openai",
        isSubagent: false,
        tokens: { input: 300, output: 40, cacheRead: 0, cacheWrite: 0 },
      });
      expect(res.events[2]).toEqual({
        agent: "cline",
        sessionId: "task-cli-1",
        timestampMs: Date.parse("2026-05-01T11:00:00Z"),
        model: "unknown",
        isSubagent: false,
        tokens: { input: 500, output: 150, cacheRead: 0, cacheWrite: 0 },
      });
    });

    it("scans Roo Code (macOS/APPDATA) and Kilo Code extensions", async () => {
      const homeDir = makeTempDir();
      const appData = join(homeDir, "win-appdata");

      const rooTask = join(
        homeDir,
        "Library",
        "Application Support",
        "Code",
        "User",
        "globalStorage",
        "rooveterinaryinc.roo-cline",
        "tasks",
        "roo-1",
      );
      mkdirSync(rooTask, { recursive: true });
      writeFileSync(
        join(rooTask, "task_metadata.json"),
        JSON.stringify({
          model_usage: [{ ts: 1_777_629_600_000, model_id: "claude-opus-4-6" }],
        }),
      );
      writeFileSync(
        join(rooTask, "ui_messages.json"),
        JSON.stringify([
          {
            ts: "2026-05-01T10:00:00Z",
            type: "say",
            say: "api_req_started",
            text: JSON.stringify({ tokensIn: 250, tokensOut: 75 }),
          },
        ]),
      );

      const kiloTask = join(
        appData,
        "Windsurf",
        "User",
        "globalStorage",
        "kilocode.kilo-code",
        "tasks",
        "kilo-1",
      );
      mkdirSync(kiloTask, { recursive: true });
      writeFileSync(
        join(kiloTask, "ui_messages.json"),
        JSON.stringify([
          {
            ts: "2026-05-01T12:00:00Z",
            type: "say",
            say: "api_req_started",
            text: JSON.stringify({ tokensIn: 120, tokensOut: 30, cost: 0.002 }),
          },
        ]),
      );

      const res = await scanLocalAgents({
        homeDir,
        env: { APPDATA: appData },
        agents: ["roo-code", "kilo-code"],
        fromMs: null,
        toMs: Date.parse("2026-05-02T00:00:00Z"),
      });

      expect(res.events).toHaveLength(2);
      expect(res.events[0]).toMatchObject({
        agent: "roo-code",
        sessionId: "roo-1",
        model: "claude-opus-4-6",
        tokens: { input: 250, output: 75, cacheRead: 0, cacheWrite: 0 },
      });
      expect(res.events[1]).toMatchObject({
        agent: "kilo-code",
        sessionId: "kilo-1",
        model: "unknown",
        reportedCostUsd: 0.002,
      });
    });
  });

  describe("copilot", () => {
    it("ignores data.cost, subtracts cacheRead from inputTokens, prevents straddling shutdown double-count, and falls back to session.shutdown", async () => {
      const homeDir = makeTempDir();
      const copilotHome = join(homeDir, "copilot-home");

      // Session 1: straddles fromMs; assistant.usage is before fromMs, session.shutdown is inside window.
      // Because sawAssistantUsage is marked BEFORE [fromMs, toMs] filtering, shutdown fallback MUST NOT emit!
      const s1 = join(copilotHome, "session-state", "dir-straddle");
      mkdirSync(s1, { recursive: true });
      writeFileSync(join(s1, "workspace.yaml"), 'id: "ws-straddle"\ncwd: "/work/copilot-app"\r\n');
      writeFileSync(
        join(s1, "events.jsonl"),
        [
          JSON.stringify({
            type: "assistant.usage",
            timestamp: "2026-04-30T23:55:00Z",
            data: {
              model: "claude-sonnet-4-6",
              inputTokens: 1000,
              outputTokens: 200,
              cacheReadTokens: 400,
              cost: 1.5,
            },
          }),
          JSON.stringify({
            type: "session.shutdown",
            timestamp: "2026-05-01T00:05:00Z",
            data: {
              modelMetrics: {
                "claude-sonnet-4-6": {
                  usage: { inputTokens: 1000, outputTokens: 200, cacheReadTokens: 400 },
                },
              },
            },
          }),
        ].join("\n"),
      );

      // Session 2: assistant.usage inside window -> emits turn events without reportedCostUsd
      const s2 = join(copilotHome, "session-state", "dir-turns");
      mkdirSync(s2, { recursive: true });
      writeFileSync(join(s2, "workspace.yaml"), "id: 'ws-turns'\ncwd: '/work/copilot-turns'\n");
      writeFileSync(
        join(s2, "events.jsonl"),
        [
          JSON.stringify({
            type: "assistant.usage",
            timestamp: "2026-05-01T10:00:00Z",
            data: {
              model: "gpt-5.2",
              inputTokens: 1500,
              outputTokens: 300,
              cacheReadTokens: 500,
              cacheWriteTokens: 100,
              cost: 2,
            },
          }),
          JSON.stringify({
            type: "session.shutdown",
            timestamp: "2026-05-01T10:05:00Z",
            data: {
              modelMetrics: {
                "gpt-5.2": {
                  usage: { inputTokens: 1500, outputTokens: 300, cacheReadTokens: 500 },
                },
              },
            },
          }),
        ].join("\n"),
      );

      // Session 3: only session.shutdown (no assistant.usage) -> emits shutdown metrics
      const s3 = join(copilotHome, "session-state", "dir-shutdown-only");
      mkdirSync(s3, { recursive: true });
      writeFileSync(
        join(s3, "events.jsonl"),
        `${JSON.stringify({
          type: "session.shutdown",
          timestamp: "2026-05-01T11:00:00Z",
          data: {
            modelMetrics: {
              "claude-haiku-4-5": {
                usage: {
                  inputTokens: 400,
                  outputTokens: 80,
                  cacheReadTokens: 600,
                  cacheWriteTokens: 0,
                },
              },
            },
          },
        })}\n`,
      );

      const res = await scanLocalAgents({
        homeDir,
        env: { COPILOT_HOME: copilotHome },
        agents: ["copilot"],
        fromMs: Date.parse("2026-05-01T00:00:00Z"),
        toMs: Date.parse("2026-05-02T00:00:00Z"),
      });

      expect(res.events).toHaveLength(2);
      const bySession = new Map(res.events.map((e) => [e.sessionId, e]));

      expect(bySession.has("ws-straddle")).toBe(false);
      expect(bySession.get("ws-turns")).toEqual({
        agent: "copilot",
        sessionId: "ws-turns",
        timestampMs: Date.parse("2026-05-01T10:00:00Z"),
        model: "gpt-5.2",
        provider: "github_copilot",
        cwd: "/work/copilot-turns",
        isSubagent: false,
        tokens: { input: 1000, output: 300, cacheRead: 500, cacheWrite: 100 },
      });
      expect(bySession.get("ws-turns")?.reportedCostUsd).toBeUndefined();

      expect(bySession.get("dir-shutdown-only")).toEqual({
        agent: "copilot",
        sessionId: "dir-shutdown-only",
        timestampMs: Date.parse("2026-05-01T11:00:00Z"),
        model: "claude-haiku-4-5",
        provider: "github_copilot",
        isSubagent: false,
        tokens: { input: 0, output: 80, cacheRead: 600, cacheWrite: 0 },
      });
    });
  });

  describe("goose", () => {
    it("returns empty cleanly when sessions.db is missing or corrupt", async () => {
      const homeDir = makeTempDir();
      const missingRes = await scanLocalAgents({
        homeDir,
        agents: ["goose"],
        fromMs: null,
        toMs: Date.parse("2026-05-02T00:00:00Z"),
      });
      expect(missingRes.events).toEqual([]);

      const dbDir = join(homeDir, ".local", "share", "goose", "sessions");
      mkdirSync(dbDir, { recursive: true });
      writeFileSync(join(dbDir, "sessions.db"), "corrupt non-sqlite bytes", "utf8");

      const corruptRes = await scanLocalAgents({
        homeDir,
        agents: ["goose"],
        fromMs: null,
        toMs: Date.parse("2026-05-02T00:00:00Z"),
      });
      expect(corruptRes.events).toEqual([]);
    });

    it.skipIf(!sqliteModule)(
      "reads sessions.db with CURRENT_TIMESTAMP UTC, PRAGMA allowlist, zero-token skip, GOOSE_PATH_ROOT, and subagent rollup",
      async () => {
        if (!sqliteModule) return;
        const homeDir = makeTempDir();
        const gooseRoot = makeTempDir();
        const dbDir = join(gooseRoot, "data", "sessions");
        mkdirSync(dbDir, { recursive: true });

        const db = new sqliteModule.DatabaseSync(join(dbDir, "sessions.db"));
        try {
          db.exec(`
            CREATE TABLE sessions (
              id TEXT PRIMARY KEY,
              working_dir TEXT,
              created_at TEXT,
              updated_at TEXT,
              provider_name TEXT,
              model_config_json TEXT,
              parent_session_id TEXT,
              session_type TEXT,
              accumulated_input_tokens INTEGER,
              accumulated_output_tokens INTEGER,
              accumulated_cost REAL,
              secret_prompt TEXT
            );
          `);
          const insert = db.prepare(`
            INSERT INTO sessions (
              id, working_dir, created_at, updated_at, provider_name,
              model_config_json, parent_session_id, session_type,
              accumulated_input_tokens, accumulated_output_tokens, accumulated_cost, secret_prompt
            ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
          `);
          insert.run(
            "goose-main",
            "/work/goose-app",
            "2026-05-01 10:00:00",
            "2026-05-01 12:30:45",
            "anthropic",
            JSON.stringify({ model_name: "claude-sonnet-4-6" }),
            null,
            "user",
            1200,
            300,
            0.015,
            "do not select",
          );
          insert.run(
            "goose-child",
            "/work/goose-app",
            "2026-05-01 12:40:00",
            null,
            "openai",
            JSON.stringify({ model: "gpt-5.2" }),
            "goose-main",
            "subagent",
            400,
            100,
            null,
            "do not select",
          );
          insert.run(
            "goose-zero",
            "/work/goose-app",
            "2026-05-01 13:00:00",
            null,
            "anthropic",
            "{invalid json",
            null,
            "user",
            0,
            0,
            0,
            "ignored",
          );
        } finally {
          db.close();
        }

        const res = await scanLocalAgents({
          homeDir,
          env: { GOOSE_PATH_ROOT: gooseRoot },
          agents: ["goose"],
          fromMs: Date.parse("2026-05-01T00:00:00Z"),
          toMs: Date.parse("2026-05-02T00:00:00Z"),
        });

        expect(res.events).toHaveLength(2);
        expect(res.events[0]).toEqual({
          agent: "goose",
          sessionId: "goose-main",
          timestampMs: Date.parse("2026-05-01T12:30:45Z"),
          model: "claude-sonnet-4-6",
          provider: "anthropic",
          cwd: "/work/goose-app",
          isSubagent: false,
          tokens: { input: 1200, output: 300, cacheRead: 0, cacheWrite: 0 },
          reportedCostUsd: 0.015,
        });
        expect(res.events[1]).toEqual({
          agent: "goose",
          sessionId: "goose-main",
          timestampMs: Date.parse("2026-05-01T12:40:00Z"),
          model: "gpt-5.2",
          provider: "openai",
          cwd: "/work/goose-app",
          isSubagent: true,
          tokens: { input: 400, output: 100, cacheRead: 0, cacheWrite: 0 },
        });
      },
    );
  });

  describe("kimi", () => {
    it("parses StatusUpdate snake_case and camelCase, ignores usage.record, resolves MD5 work_dirs and .kimi-code subagents", async () => {
      const homeDir = makeTempDir();
      const kimiRoot = join(homeDir, ".kimi");
      const kimiCodeRoot = join(homeDir, "custom-kimi-code");

      const workPath = "/work/kimi-repo";
      const wsHash = createHash("md5").update(workPath).digest("hex");
      mkdirSync(kimiRoot, { recursive: true });
      writeFileSync(
        join(kimiRoot, "kimi.json"),
        JSON.stringify({ work_dirs: [{ path: workPath }] }),
      );

      const mainDir = join(kimiRoot, "sessions", wsHash, "kimi-sess-1");
      mkdirSync(mainDir, { recursive: true });
      writeFileSync(
        join(mainDir, "wire.jsonl"),
        [
          JSON.stringify({ type: "meta", model: "kimi-k2" }),
          JSON.stringify({
            type: "usage.record",
            timestamp: "2026-05-01T10:00:00Z",
            model: "kimi-k2",
            token_usage: { input_other: 9999, output: 9999 },
          }),
          JSON.stringify({
            type: "StatusUpdate",
            timestamp: "2026-05-01T10:01:00Z",
            payload: {
              token_usage: {
                input_other: 600,
                output: 150,
                input_cache_read: 200,
                input_cache_creation: 50,
              },
            },
          }),
          JSON.stringify({
            timestamp: "2026-05-01T10:02:00Z",
            message: {
              type: "StatusUpdate",
              payload: {
                model: "kimi-k2-turbo",
                usage: {
                  inputOther: 300,
                  output: 80,
                  inputCacheRead: 100,
                  inputCacheCreation: 20,
                },
              },
            },
          }),
        ].join("\n"),
      );

      const subDir = join(kimiCodeRoot, "sessions", wsHash, "kimi-sess-1", "agents", "sub-agent-1");
      mkdirSync(subDir, { recursive: true });
      writeFileSync(
        join(subDir, "wire.jsonl"),
        `${JSON.stringify({
          type: "StatusUpdate",
          timestamp: "2026-05-01T10:05:00Z",
          model: "kimi-k2",
          token_usage: { input_other: 90, output: 30 },
        })}\n`,
      );

      const res = await scanLocalAgents({
        homeDir,
        env: { KIMI_CODE_HOME: kimiCodeRoot },
        agents: ["kimi"],
        fromMs: Date.parse("2026-05-01T00:00:00Z"),
        toMs: Date.parse("2026-05-02T00:00:00Z"),
      });

      expect(res.events).toHaveLength(3);
      expect(res.events[0]).toEqual({
        agent: "kimi",
        sessionId: "kimi-sess-1",
        timestampMs: Date.parse("2026-05-01T10:01:00Z"),
        model: "kimi-k2",
        cwd: workPath,
        isSubagent: false,
        tokens: { input: 600, output: 150, cacheRead: 200, cacheWrite: 50 },
      });
      expect(res.events[1]).toEqual({
        agent: "kimi",
        sessionId: "kimi-sess-1",
        timestampMs: Date.parse("2026-05-01T10:02:00Z"),
        model: "kimi-k2-turbo",
        cwd: workPath,
        isSubagent: false,
        tokens: { input: 300, output: 80, cacheRead: 100, cacheWrite: 20 },
      });
      expect(res.events[2]).toEqual({
        agent: "kimi",
        sessionId: "kimi-sess-1",
        timestampMs: Date.parse("2026-05-01T10:05:00Z"),
        model: "kimi-k2",
        cwd: workPath,
        isSubagent: true,
        tokens: { input: 90, output: 30, cacheRead: 0, cacheWrite: 0 },
      });
    });
  });

  describe("factory-droid", () => {
    it("parses .settings.json with outputTokens + thinkingTokens and reads line-1 session_start from sibling .jsonl", async () => {
      const homeDir = makeTempDir();
      const sessDir = join(homeDir, ".factory", "sessions", "proj-a");
      mkdirSync(sessDir, { recursive: true });

      writeFileSync(
        join(sessDir, "droid-1.settings.json"),
        JSON.stringify({
          model: "claude-opus-4-6",
          tokenUsage: {
            inputTokens: 800,
            outputTokens: 150,
            thinkingTokens: 50,
            cacheReadTokens: 300,
            cacheCreationTokens: 100,
          },
        }),
      );
      writeFileSync(
        join(sessDir, "droid-1.jsonl"),
        [
          JSON.stringify({
            type: "session_start",
            cwd: "/work/droid-app",
            timestamp: "2026-05-01T14:00:00Z",
          }),
          JSON.stringify({ type: "message", content: "never read beyond line 1" }),
        ].join("\n"),
      );

      // Missing sibling .jsonl falls back to file mtime
      writeFileSync(
        join(sessDir, "droid-2.settings.json"),
        JSON.stringify({
          model: "gpt-5.2",
          tokenUsage: {
            inputTokens: 100,
            outputTokens: 25,
          },
        }),
      );

      const res = await scanLocalAgents({
        homeDir,
        agents: ["factory-droid"],
        fromMs: null,
        toMs: Date.now() + 60_000,
      });

      expect(res.events).toHaveLength(2);
      const bySession = new Map(res.events.map((e) => [e.sessionId, e]));

      expect(bySession.get("droid-1")).toEqual({
        agent: "factory-droid",
        sessionId: "droid-1",
        timestampMs: Date.parse("2026-05-01T14:00:00Z"),
        model: "claude-opus-4-6",
        cwd: "/work/droid-app",
        isSubagent: false,
        tokens: { input: 800, output: 200, cacheRead: 300, cacheWrite: 100 },
      });
      expect(bySession.get("droid-2")).toMatchObject({
        agent: "factory-droid",
        sessionId: "droid-2",
        model: "gpt-5.2",
        isSubagent: false,
        tokens: { input: 100, output: 25, cacheRead: 0, cacheWrite: 0 },
      });
      expect(bySession.get("droid-2")?.cwd).toBeUndefined();
    });
  });
});
