import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterEach, describe, expect, it } from "vitest";
import { Exit, type Io } from "../../node-cli/src/errors.js";
import { main } from "./cli.js";
import { VERSION } from "./version.js";

const tempDirs: string[] = [];

function makeTempDir(): string {
  const dir = mkdtempSync(join(tmpdir(), "agentwaste-cli-test-"));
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

function fakeIo(env: NodeJS.ProcessEnv = {}): {
  io: Io;
  stdout: string[];
  stderr: string[];
} {
  const stdout: string[] = [];
  const stderr: string[] = [];
  const io: Io = {
    stdout: (line) => stdout.push(line),
    stderr: (line) => stderr.push(line),
    env,
    cwd: "/",
  };
  return { io, stdout, stderr };
}

describe("agentwaste CLI", () => {
  it("VERSION equals package.json version and --version prints it", async () => {
    const pkg = JSON.parse(readFileSync(new URL("../package.json", import.meta.url), "utf8")) as {
      version: string;
    };
    expect(VERSION).toBe(pkg.version);

    const { io, stdout, stderr } = fakeIo();
    const code = await main(["--version"], io);
    expect(code).toBe(Exit.Ok);
    expect(stdout).toEqual([VERSION]);
    expect(stderr).toEqual([]);
  });

  it("--help and -h print agentwaste usage to stderr and exit 0", async () => {
    for (const flag of ["--help", "-h"]) {
      const { io, stdout, stderr } = fakeIo();
      const code = await main([flag], io);
      expect(code).toBe(Exit.Ok);
      expect(stdout).toEqual([]);
      const help = stderr.join("\n");
      expect(help).toContain("Usage: agentwaste [options]");
      expect(help).toContain("--version");
    }
  });

  it("unknown flag prints agentwaste error to stderr without stack trace and exits 2", async () => {
    const { io, stdout, stderr } = fakeIo();
    const code = await main(["--definitely-unknown"], io);
    expect(code).toBe(Exit.Usage);
    expect(stdout).toEqual([]);
    expect(stderr).toHaveLength(1);
    expect(stderr[0]).toMatch(/^agentwaste: /);
    expect(stderr[0]).not.toContain("\n    at ");
  });

  it("zero args runs the spend report against synthetic Claude Code and Codex logs", async () => {
    const homeDir = makeTempDir();
    const nowMs = Date.now();
    const claudeTs = new Date(nowMs - 2 * 3600_000).toISOString();
    const codexTs = new Date(nowMs - 3600_000).toISOString();

    const claudeDir = join(homeDir, ".claude", "projects", "demo-repo");
    mkdirSync(claudeDir, { recursive: true });
    writeFileSync(
      join(claudeDir, "sess-1.jsonl"),
      `${JSON.stringify({
        type: "assistant",
        sessionId: "claude-sess-1",
        cwd: "/work/demo-repo",
        requestId: "req-1",
        timestamp: claudeTs,
        message: {
          id: "msg-1",
          model: "claude-haiku-4-5",
          usage: {
            input_tokens: 10_000,
            output_tokens: 2_000,
            cache_read_input_tokens: 5_000,
            cache_creation_input_tokens: 0,
          },
        },
      })}\n`,
    );

    const codexDir = join(homeDir, ".codex", "sessions", "2026");
    mkdirSync(codexDir, { recursive: true });
    writeFileSync(
      join(codexDir, "rollout-1.jsonl"),
      [
        JSON.stringify({
          type: "session_meta",
          payload: {
            id: "codex-sess-1",
            cwd: "/work/demo-repo",
            model_provider: "openai",
          },
        }),
        JSON.stringify({
          type: "turn_context",
          payload: {
            cwd: "/work/demo-repo",
            model: "gpt-5.2",
          },
        }),
        JSON.stringify({
          type: "event_msg",
          timestamp: codexTs,
          payload: {
            type: "token_count",
            info: {
              total_token_usage: {
                input_tokens: 8_000,
                cached_input_tokens: 2_000,
                output_tokens: 1_500,
                total_tokens: 9_500,
              },
            },
          },
        }),
      ].join("\n"),
    );

    const { io, stdout, stderr } = fakeIo({ NO_COLOR: "1" });
    const code = await main([], io, {
      homeDir,
      now: () => nowMs,
      isTTY: false,
    });
    expect(code).toBe(Exit.Ok);
    expect(stderr).toEqual([]);
    const out = stdout.join("\n");
    expect(out).toContain("agentwaste · Last 7 days");
    expect(out).toContain("2 sessions, 2 turns");
    expect(out).toContain("claude-code");
    expect(out).toContain("codex");
    expect(out).toContain("demo-repo");
    expect(out.includes("\u001b")).toBe(false);
  });

  it("zero args picks up JSONL-only Antigravity and Cline fixtures without SQLite", async () => {
    const homeDir = makeTempDir();
    const nowMs = Date.now();
    const agTs = new Date(nowMs - 2 * 3600_000).toISOString();
    const clineTs = nowMs - 3600_000;

    const agDir = join(
      homeDir,
      ".gemini",
      "antigravity",
      "brain",
      "ag-conv-1",
      ".system_generated",
      "logs",
    );
    mkdirSync(agDir, { recursive: true });
    writeFileSync(
      join(agDir, "transcript.jsonl"),
      `${JSON.stringify({
        type: "PLANNER_RESPONSE",
        created_at: agTs,
        model: "gemini-2.5-pro",
        input_tokens: 12_000,
        output_tokens: 3_000,
        cache_read_tokens: 4_000,
      })}\n`,
    );

    const clineTaskDir = join(homeDir, ".cline", "data", "tasks", "cline-task-1");
    mkdirSync(clineTaskDir, { recursive: true });
    writeFileSync(
      join(clineTaskDir, "task_metadata.json"),
      JSON.stringify({
        model_usage: [
          {
            ts: clineTs - 1_000,
            model_id: "claude-sonnet-4-5",
            model_provider_id: "anthropic",
          },
        ],
      }),
    );
    writeFileSync(
      join(clineTaskDir, "ui_messages.json"),
      JSON.stringify([
        {
          type: "say",
          say: "api_req_started",
          ts: clineTs,
          text: JSON.stringify({
            tokensIn: 5_000,
            tokensOut: 1_200,
            cacheReads: 10_000,
            cacheWrites: 2_000,
            cost: 0.042,
          }),
        },
      ]),
    );

    const { io, stdout, stderr } = fakeIo({ NO_COLOR: "1" });
    const code = await main([], io, {
      homeDir,
      now: () => nowMs,
      isTTY: false,
    });
    expect(code).toBe(Exit.Ok);
    expect(stderr).toEqual([]);
    const out = stdout.join("\n");
    expect(out).toContain("agentwaste · Last 7 days");
    expect(out).toContain("2 sessions, 2 turns");
    expect(out).toContain("antigravity");
    expect(out).toContain("cline");
    expect(out.includes("\u001b")).toBe(false);
  });
});
