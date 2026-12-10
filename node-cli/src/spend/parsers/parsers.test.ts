import { mkdirSync, mkdtempSync, rmSync, symlinkSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterEach, describe, expect, it } from "vitest";
import { scanLocalAgents } from "./index.js";
import { createRepoResolver } from "./repo.js";

let sqliteModule: typeof import("node:sqlite") | undefined;
try {
  sqliteModule = await import("node:sqlite");
} catch {
  sqliteModule = undefined;
}

const tempDirs: string[] = [];

function makeTempDir(prefix = "agentwaste-parsers-"): string {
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

describe("parsers", () => {
  describe("claude-code", () => {
    it("deduplicates streaming blocks, skips invalid records, preserves 1h cache, and ignores corrupt lines", async () => {
      const homeDir = makeTempDir();
      const projDir = join(homeDir, ".claude", "projects", "my-repo");
      mkdirSync(projDir, { recursive: true });

      const jsonl = [
        // Corrupt JSON line
        "{not valid json",
        // User record (ignored)
        JSON.stringify({
          type: "user",
          timestamp: "2026-05-01T10:00:00Z",
          message: { role: "user", content: "hi" },
        }),
        // Synthetic model (ignored)
        JSON.stringify({
          type: "assistant",
          requestId: "req-syn",
          timestamp: "2026-05-01T10:00:01Z",
          message: {
            id: "msg-syn",
            model: "<synthetic>",
            usage: { input_tokens: 100, output_tokens: 50 },
          },
        }),
        // API error message (ignored)
        JSON.stringify({
          type: "assistant",
          isApiErrorMessage: true,
          requestId: "req-err",
          timestamp: "2026-05-01T10:00:02Z",
          message: {
            id: "msg-err",
            model: "claude-sonnet-4-5",
            usage: { input_tokens: 100, output_tokens: 50 },
          },
        }),
        // Invalid timestamp (ignored)
        JSON.stringify({
          type: "assistant",
          requestId: "req-bad-ts",
          timestamp: "not-a-timestamp",
          message: {
            id: "msg-bad-ts",
            model: "claude-sonnet-4-5",
            usage: { input_tokens: 100, output_tokens: 50 },
          },
        }),
        // 3 streaming blocks for the same requestId + message.id:
        // block 1: output 10
        JSON.stringify({
          type: "assistant",
          sessionId: "claude-sess-1",
          cwd: "/work/my-repo",
          requestId: "req-1",
          timestamp: "2026-05-01T10:01:00Z",
          message: {
            id: "msg-1",
            model: "claude-sonnet-4-5",
            usage: {
              input_tokens: 100,
              output_tokens: 10,
              cache_read_input_tokens: 500,
              cache_creation_input_tokens: 200,
              cache_creation: { ephemeral_1h_input_tokens: 150 },
            },
          },
        }),
        // block 2: output 35 (wins over 10)
        JSON.stringify({
          type: "assistant",
          sessionId: "claude-sess-1",
          cwd: "/work/my-repo",
          requestId: "req-1",
          timestamp: "2026-05-01T10:01:01Z",
          message: {
            id: "msg-1",
            model: "claude-sonnet-4-5",
            usage: {
              input_tokens: 100,
              output_tokens: 35,
              cache_read_input_tokens: 500,
              cache_creation_input_tokens: 200,
              cache_creation: { ephemeral_1h_input_tokens: 150 },
            },
          },
        }),
        // block 3: lower output 15 (does NOT overwrite 35)
        JSON.stringify({
          type: "assistant",
          sessionId: "claude-sess-1",
          cwd: "/work/my-repo",
          requestId: "req-1",
          timestamp: "2026-05-01T10:01:02Z",
          message: {
            id: "msg-1",
            model: "claude-sonnet-4-5",
            usage: {
              input_tokens: 100,
              output_tokens: 15,
              cache_read_input_tokens: 500,
              cache_creation_input_tokens: 200,
              cache_creation: { ephemeral_1h_input_tokens: 150 },
            },
          },
        }),
        // Corrupt later chunk with same key (empty model / invalid ts) MUST NOT overwrite valid block 2
        JSON.stringify({
          type: "assistant",
          sessionId: "claude-sess-1",
          requestId: "req-1",
          timestamp: "2026-05-01T10:01:03Z",
          message: {
            id: "msg-1",
            model: "   ",
            usage: { input_tokens: 999, output_tokens: 999 },
          },
        }),
        JSON.stringify({
          type: "assistant",
          sessionId: "claude-sess-1",
          requestId: "req-1",
          timestamp: "bad-ts",
          message: {
            id: "msg-1",
            model: "claude-sonnet-4-5",
            usage: { input_tokens: 999, output_tokens: 999 },
          },
        }),
        // Subagent turn
        JSON.stringify({
          type: "assistant",
          sessionId: "claude-sess-1",
          isSidechain: true,
          cwd: "/work/my-repo",
          requestId: "req-2",
          timestamp: "2026-05-01T10:02:00Z",
          message: {
            id: "msg-2",
            model: "claude-haiku-4-5",
            usage: {
              input_tokens: 50,
              output_tokens: 20,
              cache_read_input_tokens: 0,
              cache_creation_input_tokens: 0,
            },
          },
        }),
        // Zero-token record (skipped after dedup)
        JSON.stringify({
          type: "assistant",
          sessionId: "claude-sess-1",
          requestId: "req-zero",
          timestamp: "2026-05-01T10:03:00Z",
          message: {
            id: "msg-zero",
            model: "claude-haiku-4-5",
            usage: { input_tokens: 0, output_tokens: 0 },
          },
        }),
      ].join("\n");

      writeFileSync(join(projDir, "session.jsonl"), jsonl, "utf8");

      const result = await scanLocalAgents({
        homeDir,
        env: { CLAUDE_CONFIG_DIR: "" },
        agents: ["claude-code"],
        fromMs: null,
        toMs: Date.parse("2026-05-02T00:00:00Z"),
      });

      expect(result.scannedAgents).toEqual(["claude-code"]);
      expect(result.events).toHaveLength(2);

      const mainTurn = result.events[0];
      expect(mainTurn).toMatchObject({
        agent: "claude-code",
        sessionId: "claude-sess-1",
        model: "claude-sonnet-4-5",
        provider: "anthropic",
        cwd: "/work/my-repo",
        isSubagent: false,
        tokens: {
          input: 100,
          output: 35,
          cacheRead: 500,
          cacheWrite: 200,
          cacheWrite1h: 150,
        },
      });

      const subTurn = result.events[1];
      expect(subTurn).toMatchObject({
        agent: "claude-code",
        sessionId: "claude-sess-1",
        model: "claude-haiku-4-5",
        isSubagent: true,
        tokens: {
          input: 50,
          output: 20,
          cacheRead: 0,
          cacheWrite: 0,
        },
      });
      expect(subTurn?.tokens.cacheWrite1h).toBeUndefined();
    });

    it("supports CLAUDE_CONFIG_DIR and deduplicates symlinked directories", async () => {
      const homeDir = makeTempDir();
      const customConfig = makeTempDir();
      const projectsDir = join(customConfig, "projects");
      mkdirSync(projectsDir, { recursive: true });
      mkdirSync(join(homeDir, ".claude"), { recursive: true });
      symlinkSync(projectsDir, join(homeDir, ".claude", "projects"));

      writeFileSync(
        join(projectsDir, "s1.jsonl"),
        JSON.stringify({
          type: "assistant",
          requestId: "r1",
          timestamp: "2026-05-01T12:00:00Z",
          message: {
            id: "m1",
            model: "claude-haiku-4-5",
            usage: { input_tokens: 10, output_tokens: 5 },
          },
        }),
        "utf8",
      );

      const result = await scanLocalAgents({
        homeDir,
        env: { CLAUDE_CONFIG_DIR: customConfig },
        agents: ["claude-code"],
        fromMs: null,
        toMs: Date.parse("2026-05-02T00:00:00Z"),
      });

      expect(result.events).toHaveLength(1);
    });

    it("derives cacheWrite from ephemeral 5m/1h breakdown when cache_creation_input_tokens is 0", async () => {
      const homeDir = makeTempDir();
      const projDir = join(homeDir, ".claude", "projects", "my-repo");
      mkdirSync(projDir, { recursive: true });

      writeFileSync(
        join(projDir, "s-1h.jsonl"),
        JSON.stringify({
          type: "assistant",
          sessionId: "claude-1h-only",
          requestId: "r-1h",
          timestamp: "2026-05-01T12:00:00Z",
          message: {
            id: "m-1h",
            model: "claude-haiku-4-5",
            usage: {
              input_tokens: 100,
              output_tokens: 20,
              cache_read_input_tokens: 0,
              cache_creation_input_tokens: 0,
              cache_creation: {
                ephemeral_5m_input_tokens: 300,
                ephemeral_1h_input_tokens: 1200,
              },
            },
          },
        }),
        "utf8",
      );

      const result = await scanLocalAgents({
        homeDir,
        env: {},
        agents: ["claude-code"],
        fromMs: null,
        toMs: Date.parse("2026-05-02T00:00:00Z"),
      });

      expect(result.events).toHaveLength(1);
      expect(result.events[0]?.tokens).toEqual({
        input: 100,
        output: 20,
        cacheRead: 0,
        cacheWrite: 1500,
        cacheWrite1h: 1200,
      });
    });
  });

  describe("codex", () => {
    it("computes deltas, ignores duplicate totals, falls back to last_token_usage, defaults model before turn_context, and handles straddling windows", async () => {
      const homeDir = makeTempDir();
      const sessDir = join(homeDir, ".codex", "sessions", "2026", "05", "01");
      mkdirSync(sessDir, { recursive: true });

      const jsonl = [
        JSON.stringify({
          type: "session_meta",
          payload: {
            id: "codex-sess-1",
            cwd: "/work/codex-repo",
            model_provider: "openai",
            source: { subagent: { parent: "root" } },
          },
        }),
        // Token count BEFORE turn_context -> model defaults to "unknown", before window
        JSON.stringify({
          type: "event_msg",
          timestamp: "2026-05-01T09:00:00Z",
          payload: {
            type: "token_count",
            info: {
              total_token_usage: {
                input_tokens: 1000,
                cached_input_tokens: 200,
                cache_write_input_tokens: 0,
                output_tokens: 100,
                total_tokens: 1100,
              },
              last_token_usage: {
                input_tokens: 1000,
                cached_input_tokens: 200,
                cache_write_input_tokens: 0,
                output_tokens: 100,
              },
            },
          },
        }),
        // turn_context BEFORE fromMs sets model to "gpt-5"
        JSON.stringify({
          type: "turn_context",
          payload: {
            cwd: "/work/codex-repo/sub",
            model: "gpt-5",
          },
        }),
        // In-window event 1: cumulative total 1650 -> delta input=500, cached=100, out=50 => uncached=400
        JSON.stringify({
          type: "event_msg",
          timestamp: "2026-05-01T10:05:00Z",
          payload: {
            type: "token_count",
            info: {
              total_token_usage: {
                input_tokens: 1500,
                cached_input_tokens: 300,
                cache_write_input_tokens: 0,
                output_tokens: 150,
                total_tokens: 1650,
              },
              last_token_usage: {
                input_tokens: 500,
                cached_input_tokens: 100,
                cache_write_input_tokens: 0,
                output_tokens: 50,
              },
            },
          },
        }),
        // Duplicate snapshot (exact same total/input/output) -> ignored
        JSON.stringify({
          type: "event_msg",
          timestamp: "2026-05-01T10:05:05Z",
          payload: {
            type: "token_count",
            info: {
              total_token_usage: {
                input_tokens: 1500,
                cached_input_tokens: 300,
                cache_write_input_tokens: 0,
                output_tokens: 150,
                total_tokens: 1650,
              },
            },
          },
        }),
        // In-window event 2: delta input=250, cached=50, out=25 => uncached=200
        JSON.stringify({
          type: "event_msg",
          timestamp: "2026-05-01T10:10:00Z",
          payload: {
            type: "token_count",
            info: {
              total_token_usage: {
                input_tokens: 1750,
                cached_input_tokens: 350,
                cache_write_input_tokens: 0,
                output_tokens: 175,
                total_tokens: 1925,
              },
            },
          },
        }),
        // Event with only last_token_usage (no total_token_usage)
        JSON.stringify({
          type: "event_msg",
          timestamp: "2026-05-01T10:15:00Z",
          payload: {
            type: "token_count",
            info: {
              last_token_usage: {
                input_tokens: 300,
                cached_input_tokens: 100,
                cache_write_input_tokens: 20,
                output_tokens: 40,
              },
            },
          },
        }),
      ].join("\n");

      writeFileSync(join(sessDir, "rollout-1.jsonl"), jsonl, "utf8");

      // Straddling window: fromMs = 10:00:00Z (after first event at 09:00:00Z and turn_context)
      const straddle = await scanLocalAgents({
        homeDir,
        env: { CODEX_HOME: "" },
        agents: ["codex"],
        fromMs: Date.parse("2026-05-01T10:00:00Z"),
        toMs: Date.parse("2026-05-01T12:00:00Z"),
      });

      expect(straddle.events).toHaveLength(3);
      expect(straddle.events[0]).toMatchObject({
        agent: "codex",
        sessionId: "codex-sess-1",
        model: "gpt-5",
        provider: "openai",
        cwd: "/work/codex-repo/sub",
        isSubagent: true,
        tokens: {
          input: 400,
          output: 50,
          cacheRead: 100,
          cacheWrite: 0,
        },
      });
      expect(straddle.events[1]?.tokens).toEqual({
        input: 200,
        output: 25,
        cacheRead: 50,
        cacheWrite: 0,
      });
      expect(straddle.events[2]?.tokens).toEqual({
        input: 200,
        output: 40,
        cacheRead: 100,
        cacheWrite: 20,
      });

      // Full window: includes the 09:00 event before turn_context with model="unknown"
      const full = await scanLocalAgents({
        homeDir,
        env: {},
        agents: ["codex"],
        fromMs: null,
        toMs: Date.parse("2026-05-01T12:00:00Z"),
      });

      expect(full.events).toHaveLength(4);
      expect(full.events[0]?.model).toBe("unknown");
      expect(full.events[0]?.tokens).toEqual({
        input: 800,
        output: 100,
        cacheRead: 200,
        cacheWrite: 0,
      });
    });

    it("falls back to last_token_usage on counter reset even when total_tokens is omitted", async () => {
      const homeDir = makeTempDir();
      const sessDir = join(homeDir, ".codex", "sessions", "2026", "05", "02");
      mkdirSync(sessDir, { recursive: true });

      const jsonl = [
        JSON.stringify({
          type: "session_meta",
          payload: { id: "codex-reset", cwd: "/work/repo", model_provider: "openai" },
        }),
        JSON.stringify({
          type: "turn_context",
          payload: { model: "gpt-5" },
        }),
        JSON.stringify({
          type: "event_msg",
          timestamp: "2026-05-02T10:00:00Z",
          payload: {
            type: "token_count",
            info: {
              total_token_usage: {
                input_tokens: 1000,
                cached_input_tokens: 200,
                output_tokens: 100,
              },
            },
          },
        }),
        // Counter reset (input/output drop below prevTotal) with total_tokens omitted
        JSON.stringify({
          type: "event_msg",
          timestamp: "2026-05-02T10:05:00Z",
          payload: {
            type: "token_count",
            info: {
              total_token_usage: {
                input_tokens: 400,
                cached_input_tokens: 100,
                output_tokens: 50,
              },
              last_token_usage: {
                input_tokens: 400,
                cached_input_tokens: 100,
                output_tokens: 50,
              },
            },
          },
        }),
      ].join("\n");

      writeFileSync(join(sessDir, "rollout-reset.jsonl"), jsonl, "utf8");

      const res = await scanLocalAgents({
        homeDir,
        env: {},
        agents: ["codex"],
        fromMs: null,
        toMs: Date.parse("2026-05-03T00:00:00Z"),
      });

      expect(res.events).toHaveLength(2);
      expect(res.events[1]?.tokens).toEqual({
        input: 300,
        output: 50,
        cacheRead: 100,
        cacheWrite: 0,
      });
    });
  });

  describe("gemini-cli", () => {
    it("parses session-*.json, subtracts cached from input, and includes thoughts in output", async () => {
      const homeDir = makeTempDir();
      const chatsDir = join(homeDir, ".gemini", "tmp", "abc123", "chats");
      mkdirSync(chatsDir, { recursive: true });

      writeFileSync(
        join(chatsDir, "session-001.json"),
        JSON.stringify({
          sessionId: "gem-sess-1",
          projectHash: "abc123",
          startTime: "2026-05-01T11:00:00Z",
          messages: [
            {
              type: "user",
              timestamp: "2026-05-01T11:00:05Z",
            },
            {
              type: "gemini",
              model: "gemini-2.5-pro",
              timestamp: "2026-05-01T11:00:10Z",
              tokens: {
                input: 1000,
                cached: 400,
                output: 120,
                thoughts: 80,
              },
            },
          ],
        }),
        "utf8",
      );

      const result = await scanLocalAgents({
        homeDir,
        agents: ["gemini-cli"],
        fromMs: null,
        toMs: Date.parse("2026-05-02T00:00:00Z"),
      });

      expect(result.events).toHaveLength(1);
      expect(result.events[0]).toMatchObject({
        agent: "gemini-cli",
        sessionId: "gem-sess-1",
        model: "gemini-2.5-pro",
        provider: "gcp.gemini",
        cwd: "abc123",
        isSubagent: false,
        tokens: {
          input: 600,
          output: 200,
          cacheRead: 400,
          cacheWrite: 0,
        },
      });
    });
  });

  describe("opencode", () => {
    it("reads legacy JSON fallback when opencode.db is absent", async () => {
      const homeDir = makeTempDir();
      const msgDir = join(
        homeDir,
        ".local",
        "share",
        "opencode",
        "storage",
        "message",
        "oc-sess-1",
      );
      mkdirSync(msgDir, { recursive: true });

      writeFileSync(
        join(msgDir, "msg_1.json"),
        JSON.stringify({
          role: "assistant",
          sessionID: "oc-sess-1",
          modelID: "claude-sonnet-4-5",
          providerID: "anthropic",
          path: { cwd: "/work/oc-app" },
          time: { created: Date.parse("2026-05-01T14:00:00Z") },
          tokens: {
            input: 500,
            output: 100,
            reasoning: 25,
            cache: { read: 1000, write: 250 },
          },
          cost: 0.0123,
        }),
        "utf8",
      );

      // User message ignored
      writeFileSync(
        join(msgDir, "msg_2.json"),
        JSON.stringify({
          role: "user",
          time: { created: Date.parse("2026-05-01T14:01:00Z") },
          tokens: { input: 10, output: 0 },
        }),
        "utf8",
      );

      const result = await scanLocalAgents({
        homeDir,
        env: { XDG_DATA_HOME: "" },
        agents: ["opencode"],
        fromMs: null,
        toMs: Date.parse("2026-05-02T00:00:00Z"),
      });

      expect(result.events).toHaveLength(1);
      expect(result.events[0]).toMatchObject({
        agent: "opencode",
        sessionId: "oc-sess-1",
        model: "claude-sonnet-4-5",
        provider: "anthropic",
        cwd: "/work/oc-app",
        isSubagent: false,
        reportedCostUsd: 0.0123,
        tokens: {
          input: 500,
          output: 125,
          cacheRead: 1000,
          cacheWrite: 250,
        },
      });
    });

    it("degrades gracefully on corrupt opencode.db without throwing", async () => {
      const homeDir = makeTempDir();
      const ocDir = join(homeDir, ".local", "share", "opencode");
      mkdirSync(ocDir, { recursive: true });
      writeFileSync(join(ocDir, "opencode.db"), "this is not a sqlite file", "utf8");

      const result = await scanLocalAgents({
        homeDir,
        agents: ["opencode"],
        fromMs: null,
        toMs: Date.parse("2026-05-02T00:00:00Z"),
      });

      expect(result.events).toEqual([]);
    });

    it.skipIf(!sqliteModule)(
      "reads schema v2 without double-counting v1 tables and supports orphaned messages via LEFT JOIN",
      async () => {
        if (!sqliteModule) return;
        const xdg = makeTempDir();
        const ocDir = join(xdg, "opencode");
        mkdirSync(ocDir, { recursive: true });
        const dbPath = join(ocDir, "opencode.db");

        const db = new sqliteModule.DatabaseSync(dbPath);
        try {
          db.exec(`
            CREATE TABLE session_v2 (id TEXT PRIMARY KEY, directory TEXT, parent_id TEXT);
            CREATE TABLE session_message (
              id TEXT PRIMARY KEY,
              session_id TEXT,
              type TEXT,
              time_created INTEGER,
              data TEXT
            );
            CREATE TABLE session (id TEXT PRIMARY KEY, directory TEXT, parent_id TEXT);
            CREATE TABLE message (
              id TEXT PRIMARY KEY,
              session_id TEXT,
              time_created INTEGER,
              data TEXT
            );
          `);

          const t1 = Date.parse("2026-05-01T15:00:00Z");
          const t2 = Date.parse("2026-05-01T15:05:00Z");

          db.prepare("INSERT INTO session_v2 (id, directory, parent_id) VALUES (?, ?, ?)").run(
            "s-v2",
            "/work/v2-repo",
            "parent-1",
          );
          db.prepare(
            "INSERT INTO session_message (id, session_id, type, time_created, data) VALUES (?, ?, ?, ?, ?)",
          ).run(
            "m-v2-1",
            "s-v2",
            "assistant",
            t1,
            JSON.stringify({
              model: { id: "gpt-5", providerID: "openai" },
              tokens: { input: 200, output: 50, reasoning: 10, cache: { read: 100, write: 0 } },
              cost: 0.05,
            }),
          );
          // Orphaned message (no matching session_v2 row) -> falls back to d.path.cwd and isSubagent=false
          db.prepare(
            "INSERT INTO session_message (id, session_id, type, time_created, data) VALUES (?, ?, ?, ?, ?)",
          ).run(
            "m-v2-orphan",
            "s-missing",
            "assistant",
            t2,
            JSON.stringify({
              modelID: "claude-haiku-4-5",
              providerID: "anthropic",
              path: { cwd: "/work/orphan-repo" },
              tokens: { input: 100, output: 20, cache: { read: 0, write: 0 } },
            }),
          );
          // Corrupt row JSON -> skipped without aborting
          db.prepare(
            "INSERT INTO session_message (id, session_id, type, time_created, data) VALUES (?, ?, ?, ?, ?)",
          ).run("m-v2-corrupt", "s-v2", "assistant", t2, "{corrupt json");

          // Legacy v1 row in migrated DB (MUST NOT be double-counted when v2 tables exist)
          db.prepare("INSERT INTO session (id, directory, parent_id) VALUES (?, ?, ?)").run(
            "s-v1",
            "/work/v1-repo",
            null,
          );
          db.prepare(
            "INSERT INTO message (id, session_id, time_created, data) VALUES (?, ?, ?, ?)",
          ).run(
            "m-v1",
            "s-v1",
            t1,
            JSON.stringify({
              role: "assistant",
              modelID: "gpt-4o",
              tokens: { input: 9999, output: 9999 },
            }),
          );
        } finally {
          db.close();
        }

        const result = await scanLocalAgents({
          homeDir: makeTempDir(),
          env: { XDG_DATA_HOME: xdg },
          agents: ["opencode"],
          fromMs: null,
          toMs: Date.parse("2026-05-02T00:00:00Z"),
        });

        expect(result.events).toHaveLength(2);
        expect(result.events[0]).toMatchObject({
          agent: "opencode",
          sessionId: "s-v2",
          model: "gpt-5",
          provider: "openai",
          cwd: "/work/v2-repo",
          isSubagent: true,
          reportedCostUsd: 0.05,
          tokens: { input: 200, output: 60, cacheRead: 100, cacheWrite: 0 },
        });
        expect(result.events[1]).toMatchObject({
          agent: "opencode",
          sessionId: "s-missing",
          model: "claude-haiku-4-5",
          provider: "anthropic",
          cwd: "/work/orphan-repo",
          isSubagent: false,
          tokens: { input: 100, output: 20, cacheRead: 0, cacheWrite: 0 },
        });
      },
    );

    it.skipIf(!sqliteModule)(
      "reads schema v1 (message + session) when v2 tables are absent",
      async () => {
        if (!sqliteModule) return;
        const xdg = makeTempDir();
        const ocDir = join(xdg, "opencode");
        mkdirSync(ocDir, { recursive: true });
        const dbPath = join(ocDir, "opencode.db");

        const db = new sqliteModule.DatabaseSync(dbPath);
        try {
          db.exec(`
            CREATE TABLE session (id TEXT PRIMARY KEY, directory TEXT, parent_id TEXT);
            CREATE TABLE message (
              id TEXT PRIMARY KEY,
              session_id TEXT,
              time_created INTEGER,
              data TEXT
            );
          `);

          const t1 = Date.parse("2026-05-01T16:00:00Z");
          db.prepare("INSERT INTO session (id, directory, parent_id) VALUES (?, ?, ?)").run(
            "s-v1",
            "/work/v1-repo",
            null,
          );
          db.prepare(
            "INSERT INTO message (id, session_id, time_created, data) VALUES (?, ?, ?, ?)",
          ).run(
            "m-v1-assistant",
            "s-v1",
            t1,
            JSON.stringify({
              role: "assistant",
              modelID: "claude-sonnet-4-5",
              providerID: "anthropic",
              tokens: { input: 300, output: 75, cache: { read: 50, write: 25 } },
            }),
          );
          db.prepare(
            "INSERT INTO message (id, session_id, time_created, data) VALUES (?, ?, ?, ?)",
          ).run(
            "m-v1-user",
            "s-v1",
            t1,
            JSON.stringify({
              role: "user",
              tokens: { input: 50, output: 0 },
            }),
          );
        } finally {
          db.close();
        }

        const result = await scanLocalAgents({
          homeDir: makeTempDir(),
          env: { XDG_DATA_HOME: xdg },
          agents: ["opencode"],
          fromMs: null,
          toMs: Date.parse("2026-05-02T00:00:00Z"),
        });

        expect(result.events).toHaveLength(1);
        expect(result.events[0]).toMatchObject({
          agent: "opencode",
          sessionId: "s-v1",
          model: "claude-sonnet-4-5",
          provider: "anthropic",
          cwd: "/work/v1-repo",
          isSubagent: false,
          tokens: { input: 300, output: 75, cacheRead: 50, cacheWrite: 25 },
        });
      },
    );
  });

  describe("window filtering & missing directories", () => {
    it("filters events to [fromMs, toMs] inclusive and ignores missing directories", async () => {
      const homeDir = makeTempDir();
      const projDir = join(homeDir, ".claude", "projects", "p1");
      mkdirSync(projDir, { recursive: true });

      const tBefore = Date.parse("2026-05-01T09:59:59Z");
      const tStart = Date.parse("2026-05-01T10:00:00Z");
      const tEnd = Date.parse("2026-05-01T11:00:00Z");
      const tAfter = Date.parse("2026-05-01T11:00:01Z");

      const lines = [tBefore, tStart, tEnd, tAfter].map((ts, idx) =>
        JSON.stringify({
          type: "assistant",
          requestId: `req-${idx}`,
          timestamp: new Date(ts).toISOString(),
          message: {
            id: `msg-${idx}`,
            model: "claude-haiku-4-5",
            usage: { input_tokens: 10 + idx, output_tokens: 5 },
          },
        }),
      );
      writeFileSync(join(projDir, "window.jsonl"), lines.join("\n"), "utf8");

      const res = await scanLocalAgents({
        homeDir,
        fromMs: tStart,
        toMs: tEnd,
      });

      expect(res.events).toHaveLength(2);
      expect(res.events.map((e) => e.timestampMs)).toEqual([tStart, tEnd]);
    });
  });

  describe("createRepoResolver", () => {
    it("strips .claude/worktrees/<name> and walks up to nearest .git root", () => {
      const root = makeTempDir();
      const repoDir = join(root, "cetra");
      const subDir = join(repoDir, "crates", "server");
      const worktreeDir = join(repoDir, ".claude", "worktrees", "agentwaste", "node-cli");
      mkdirSync(join(repoDir, ".git"), { recursive: true });
      mkdirSync(subDir, { recursive: true });
      mkdirSync(worktreeDir, { recursive: true });

      const resolveRepo = createRepoResolver();
      expect(resolveRepo(undefined)).toBe("(unknown)");
      expect(resolveRepo("   ")).toBe("(unknown)");
      expect(resolveRepo(subDir)).toBe("cetra");
      expect(resolveRepo(worktreeDir)).toBe("cetra");
      expect(resolveRepo(join(repoDir, ".claude", "worktrees", "agentwaste"))).toBe("cetra");
      // Synthetic non-existent path falls back to basename after stripping worktrees
      expect(resolveRepo("/virtual/repos/my-service/.claude/worktrees/feat-1")).toBe("my-service");
      // Cached result for repeated lookup
      expect(resolveRepo(subDir)).toBe("cetra");
    });

    it("resolves linked git worktree .git files back to the main repo and preserves submodules", () => {
      const root = makeTempDir();
      const mainRepo = join(root, "cetra");
      const wtGitDir = join(mainRepo, ".git", "worktrees", "jolly-canyon");
      mkdirSync(wtGitDir, { recursive: true });
      writeFileSync(join(wtGitDir, "commondir"), "../..\n", "utf8");

      // External linked worktree (e.g. Orca / git worktree add)
      const externalWt = join(root, "worktrees", "jolly-canyon");
      mkdirSync(join(externalWt, "crates", "query"), { recursive: true });
      writeFileSync(join(externalWt, ".git"), `gitdir: ${wtGitDir}\n`, "utf8");

      // Linked worktree without commondir (falls back to .git/worktrees/<name> shape)
      const noCommonWt = join(root, "worktrees", "a1-m3-2");
      const noCommonGitDir = join(mainRepo, ".git", "worktrees", "a1-m3-2");
      mkdirSync(noCommonWt, { recursive: true });
      writeFileSync(join(noCommonWt, ".git"), `gitdir: ${noCommonGitDir}\n`, "utf8");

      // Git submodule (.git/modules/<name>) should NOT collapse into parent repo
      const submod = join(mainRepo, "vendor", "sublib");
      const submodGitDir = join(mainRepo, ".git", "modules", "vendor", "sublib");
      mkdirSync(submod, { recursive: true });
      mkdirSync(submodGitDir, { recursive: true });
      writeFileSync(join(submod, ".git"), `gitdir: ${submodGitDir}\n`, "utf8");

      // Symlink alias to mainRepo resolves to the same canonical repo name
      const alias = join(root, "cetra-link");
      symlinkSync(mainRepo, alias);

      const resolveRepo = createRepoResolver();
      expect(resolveRepo(externalWt)).toBe("cetra");
      expect(resolveRepo(join(externalWt, "crates", "query"))).toBe("cetra");
      expect(resolveRepo(noCommonWt)).toBe("cetra");
      expect(resolveRepo(submod)).toBe("sublib");
      expect(resolveRepo(alias)).toBe("cetra");
    });

    it.skipIf(!sqliteModule)(
      "resolves deleted OpenCode worktree directories via project.worktree",
      async () => {
        const homeDir = makeTempDir();
        const opencodeDir = join(homeDir, ".local", "share", "opencode");
        mkdirSync(opencodeDir, { recursive: true });
        const dbPath = join(opencodeDir, "opencode.db");
        const ts = Date.parse("2026-12-10T10:00:00Z");

        const db = new (sqliteModule as typeof import("node:sqlite")).DatabaseSync(dbPath);
        db.exec(`
          CREATE TABLE project (id TEXT PRIMARY KEY, worktree TEXT);
          CREATE TABLE session_v2 (id TEXT PRIMARY KEY, project_id TEXT, directory TEXT, parent_id TEXT);
          CREATE TABLE session_message (id TEXT PRIMARY KEY, session_id TEXT, type TEXT, time_created INTEGER, data TEXT);
        `);
        db.prepare("INSERT INTO project (id, worktree) VALUES (?, ?)").run(
          "proj-cetra",
          "/virtual/repos/cetra",
        );
        db.prepare("INSERT INTO project (id, worktree) VALUES (?, ?)").run("proj-global", "/");
        db.prepare(
          "INSERT INTO session_v2 (id, project_id, directory, parent_id) VALUES (?, ?, ?, ?)",
        ).run("s1", "proj-cetra", "/home/u/.local/share/opencode/worktree/af2370/a1-m3-2", null);
        db.prepare(
          "INSERT INTO session_v2 (id, project_id, directory, parent_id) VALUES (?, ?, ?, ?)",
        ).run("s2", "proj-global", "/virtual/repos/scratch", null);
        const msgData = JSON.stringify({
          model: { id: "claude-sonnet-4-6", providerID: "anthropic" },
          tokens: { input: 100, output: 50, reasoning: 0, cache: { read: 0, write: 0 } },
        });
        db.prepare(
          "INSERT INTO session_message (id, session_id, type, time_created, data) VALUES (?, ?, 'assistant', ?, ?)",
        ).run("m1", "s1", ts, msgData);
        db.prepare(
          "INSERT INTO session_message (id, session_id, type, time_created, data) VALUES (?, ?, 'assistant', ?, ?)",
        ).run("m2", "s2", ts + 1000, msgData);
        db.close();

        const res = await scanLocalAgents({
          homeDir,
          env: {},
          agents: ["opencode"],
          fromMs: ts - 1000,
          toMs: ts + 5000,
        });

        expect(res.events).toHaveLength(2);
        const bySession = new Map(res.events.map((e) => [e.sessionId, e]));
        const resolveRepo = createRepoResolver();
        expect(resolveRepo(bySession.get("s1")?.cwd)).toBe("cetra");
        expect(resolveRepo(bySession.get("s2")?.cwd)).toBe("scratch");
      },
    );
  });
});
