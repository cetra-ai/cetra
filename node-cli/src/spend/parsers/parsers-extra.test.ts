import { mkdirSync, mkdtempSync, rmSync, symlinkSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { pathToFileURL } from "node:url";
import { afterEach, describe, expect, it } from "vitest";
import { parseTimestampMs } from "./fs-utils.js";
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
});
