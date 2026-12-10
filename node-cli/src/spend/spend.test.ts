import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterEach, describe, expect, it } from "vitest";
import { main } from "../cli.js";
import { CliError, Exit, type Io } from "../errors.js";
import { analyzeSpend } from "./analyze.js";
import { spend } from "./index.js";
import { renderJson, renderMarkdown, renderTerminal, sparkline } from "./render.js";
import { ALL_AGENTS, type SpendReport, type UsageEvent } from "./types.js";

const tempDirs: string[] = [];

function makeTempDir(prefix = "agentwaste-spend-"): string {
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

function makeEvent(overrides: Partial<UsageEvent> = {}): UsageEvent {
  return {
    agent: "claude-code",
    sessionId: "sess-1",
    timestampMs: Date.parse("2026-05-05T12:00:00Z"),
    model: "claude-haiku-4-5",
    provider: "anthropic",
    cwd: "/work/alpha",
    isSubagent: false,
    tokens: {
      input: 1000,
      output: 500,
      cacheRead: 0,
      cacheWrite: 0,
    },
    ...overrides,
  };
}

function writeSyntheticHome(homeDir: string): { nowMs: number } {
  // Now: 2026-05-10T12:00:00Z
  const nowMs = Date.parse("2026-05-10T12:00:00Z");

  // 1. Claude Code logs:
  // - shared-sess (alpha): turn 1 at 2026-05-09T10:00:00Z, turn 2 at 2026-05-09T10:08:00Z (8m gap, >= 10k 5m cacheWrite -> cache-TTL drop!)
  // - claude-sub (alpha): subagent turn at 2026-05-10T08:00:00Z
  // - claude-old (beta): turn at 2026-05-01T10:00:00Z (outside 7d, inside all)
  const claudeDir = join(homeDir, ".claude", "projects", "alpha");
  mkdirSync(claudeDir, { recursive: true });
  const claudeLines = [
    JSON.stringify({
      type: "assistant",
      sessionId: "shared-sess",
      cwd: "/work/alpha",
      requestId: "r1",
      timestamp: "2026-05-09T10:00:00Z",
      message: {
        id: "m1",
        model: "claude-haiku-4-5",
        usage: {
          input_tokens: 10_000,
          output_tokens: 2_000,
          cache_read_input_tokens: 40_000,
          cache_creation_input_tokens: 0,
        },
      },
    }),
    JSON.stringify({
      type: "assistant",
      sessionId: "shared-sess",
      cwd: "/work/alpha",
      requestId: "r2",
      timestamp: "2026-05-09T10:08:00Z",
      message: {
        id: "m2",
        model: "claude-haiku-4-5",
        usage: {
          input_tokens: 5_000,
          output_tokens: 1_000,
          cache_read_input_tokens: 0,
          cache_creation_input_tokens: 100_000,
        },
      },
    }),
    JSON.stringify({
      type: "assistant",
      sessionId: "shared-sess",
      isSidechain: true,
      cwd: "/work/alpha",
      requestId: "r3",
      timestamp: "2026-05-10T08:00:00Z",
      message: {
        id: "m3",
        model: "claude-haiku-4-5",
        usage: {
          input_tokens: 20_000,
          output_tokens: 5_000,
          cache_read_input_tokens: 10_000,
          cache_creation_input_tokens: 0,
        },
      },
    }),
    JSON.stringify({
      type: "assistant",
      sessionId: "claude-old",
      cwd: "/work/beta",
      requestId: "r-old",
      timestamp: "2026-05-01T10:00:00Z",
      message: {
        id: "m-old",
        model: "claude-haiku-4-5",
        usage: {
          input_tokens: 10_000,
          output_tokens: 2_000,
          cache_read_input_tokens: 0,
          cache_creation_input_tokens: 0,
        },
      },
    }),
  ];
  writeFileSync(join(claudeDir, "session.jsonl"), `${claudeLines.join("\n")}\n`, "utf8");

  // 2. Codex log: same sessionId "shared-sess" to test distinct (agent, sessionId) counting!
  const codexDir = join(homeDir, ".codex", "sessions", "2026", "05", "10");
  mkdirSync(codexDir, { recursive: true });
  const codexLines = [
    JSON.stringify({
      type: "session_meta",
      timestamp: "2026-05-10T09:00:00Z",
      payload: {
        id: "shared-sess",
        cwd: "/work/Gamma",
        model_provider: "openai",
      },
    }),
    JSON.stringify({
      type: "turn_context",
      timestamp: "2026-05-10T09:00:01Z",
      payload: { model: "gpt-4o", cwd: "/work/Gamma" },
    }),
    JSON.stringify({
      type: "event_msg",
      timestamp: "2026-05-10T09:01:00Z",
      payload: {
        type: "token_count",
        info: {
          total_token_usage: {
            input_tokens: 50_000,
            cached_input_tokens: 20_000,
            cache_write_input_tokens: 0,
            output_tokens: 10_000,
            total_tokens: 60_000,
          },
        },
      },
    }),
  ];
  writeFileSync(join(codexDir, "rollout.jsonl"), `${codexLines.join("\n")}\n`, "utf8");

  // 3. Gemini CLI log: 2026-05-08T14:00:00Z
  const geminiChats = join(homeDir, ".gemini", "tmp", "proj-hash", "chats");
  mkdirSync(geminiChats, { recursive: true });
  writeFileSync(
    join(geminiChats, "session-1.json"),
    JSON.stringify({
      sessionId: "gem-1",
      cwd: "/work/alpha",
      startTime: "2026-05-08T14:00:00Z",
      messages: [
        {
          timestamp: "2026-05-08T14:00:00Z",
          model: "gemini-2.5-pro",
          tokens: {
            input: 30_000,
            cached: 10_000,
            output: 5_000,
            thoughts: 1_000,
          },
        },
      ],
    }),
    "utf8",
  );

  return { nowMs };
}

describe("spend command & engine", () => {
  it("aggregates multi-agent homeDir end-to-end across terminal, markdown, json, and filters", async () => {
    const homeDir = makeTempDir();
    const { nowMs } = writeSyntheticHome(homeDir);

    // Default 7d window -> JSON
    const jsonRes = fakeIo();
    const code = await spend(["--json"], jsonRes.io, {
      homeDir,
      now: () => nowMs,
      isTTY: false,
    });
    expect(code).toBe(Exit.Ok);
    expect(jsonRes.stderr).toEqual([]);
    const report = JSON.parse(jsonRes.stdout.join("\n")) as SpendReport;

    expect(report.windowLabel).toBe("Last 7 days");
    // Claude (3 turns, 1 session "shared-sess"), Codex (1 turn, 1 session "shared-sess"), Gemini (1 turn, "gem-1")
    expect(report.totalTurns).toBe(5);
    expect(report.totalSessions).toBe(3);
    expect(report.totalCostUsd).toBeGreaterThan(0);
    // 7d window across May 3..May 10 = 8 UTC calendar days
    expect(report.daily.length).toBe(8);
    expect(report.waste.cacheTtlDropsCount).toBe(1);
    expect(report.waste.cacheTtlExtraUsd).toBeCloseTo((100_000 * (1.25 - 0.1)) / 1e6, 10);
    expect(report.waste.topCacheTtlDrops[0]?.gapMinutes).toBe(8);
    expect(report.waste.subagentCostUsd).toBeGreaterThan(0);
    expect(report.waste.subagentShare).toBeGreaterThan(0);
    expect(report.waste.topSessions.length).toBe(3);

    // Terminal output (non-TTY, no ANSI)
    const termRes = fakeIo();
    await spend([], termRes.io, { homeDir, now: () => nowMs, isTTY: false });
    const termOut = termRes.stdout.join("\n");
    expect(termOut.includes("\u001b")).toBe(false);
    expect(termOut).toContain("cetra-cli spend · Last 7 days");
    expect(termOut).toContain("Daily (2026-05-03 .. 2026-05-10):");
    expect(termOut).toContain("By agent");
    expect(termOut).toContain("By repo");
    expect(termOut).toContain("By model");
    expect(termOut).toContain("Burn & waste signals");
    expect(termOut).toContain("Cache-TTL drops: 1 rebuild");
    expect(termOut).toContain("Subagent burn:");
    expect(termOut).toContain("Team dashboards, repo spend flow & live alerts ->");
    expect(termOut.includes("—")).toBe(false);

    // --anon anonymizes repo names everywhere (byRepo, topSessions, topCacheTtlDrops)
    const anonRes = fakeIo();
    await spend(["--json", "--anon"], anonRes.io, { homeDir, now: () => nowMs });
    const anonReport = JSON.parse(anonRes.stdout.join("\n")) as SpendReport;
    expect(anonReport.byRepo.map((r) => r.key)).toEqual(["repo-1", "repo-2"]);
    for (const s of anonReport.waste.topSessions) {
      expect(["repo-1", "repo-2"]).toContain(s.repo);
    }
    for (const d of anonReport.waste.topCacheTtlDrops) {
      expect(["repo-1", "repo-2"]).toContain(d.repo);
    }

    // --since all includes the May 1st claude-old turn
    const allRes = fakeIo();
    await spend(["--json", "--since", "all"], allRes.io, { homeDir, now: () => nowMs });
    const allReport = JSON.parse(allRes.stdout.join("\n")) as SpendReport;
    expect(allReport.windowLabel).toBe("All time");
    expect(allReport.totalTurns).toBe(6);
    expect(allReport.totalSessions).toBe(4);

    // --since 24h includes only turns >= May 9T12:00Z (subagent turn + codex turn)
    const h24Res = fakeIo();
    await spend(["--json", "--since", "24h"], h24Res.io, { homeDir, now: () => nowMs });
    const h24Report = JSON.parse(h24Res.stdout.join("\n")) as SpendReport;
    expect(h24Report.windowLabel).toBe("Last 24 hours");
    expect(h24Report.totalTurns).toBe(2);

    // --agent claude-code filters scanned agents
    const claudeOnlyRes = fakeIo();
    await spend(["--json", "--agent", "claude-code"], claudeOnlyRes.io, {
      homeDir,
      now: () => nowMs,
    });
    const claudeOnlyReport = JSON.parse(claudeOnlyRes.stdout.join("\n")) as SpendReport;
    expect(claudeOnlyReport.scannedAgents).toEqual(["claude-code"]);
    expect(claudeOnlyReport.totalTurns).toBe(3);

    // --repo exact case-insensitive filter
    const repoRes = fakeIo();
    await spend(["--json", "--repo", "gamma"], repoRes.io, { homeDir, now: () => nowMs });
    const repoReport = JSON.parse(repoRes.stdout.join("\n")) as SpendReport;
    expect(repoReport.totalTurns).toBe(1);
    expect(repoReport.byRepo.map((r) => r.key)).toEqual(["Gamma"]);

    // --markdown output
    const mdRes = fakeIo();
    await spend(["--markdown"], mdRes.io, { homeDir, now: () => nowMs });
    const mdOut = mdRes.stdout.join("\n");
    expect(mdOut).toContain("# Agent Spend Report (Last 7 days)");
    expect(mdOut).toContain("| Agent | Spend | Share | Turns | Cache |");
    expect(mdOut).toContain("_Generated with agentwaste (https://cetra.sh/coding-agents/)_");
    expect(mdOut.includes("—")).toBe(false);
  });

  it("short-circuits empty directory without sparkline, tables, or waste sections", async () => {
    const emptyHome = makeTempDir();
    const res = fakeIo();
    const code = await spend([], res.io, {
      homeDir: emptyHome,
      now: () => Date.parse("2026-05-10T12:00:00Z"),
      isTTY: false,
    });
    expect(code).toBe(Exit.Ok);
    const out = res.stdout.join("\n");
    expect(out).toContain(
      "No local coding-agent logs found for this window (checked all 16 agents)",
    );
    expect(out).not.toContain("Daily (");
    expect(out).not.toContain("By agent");
    expect(out).not.toContain("Burn & waste signals");

    const mdRes = fakeIo();
    await spend(["--markdown"], mdRes.io, {
      homeDir: emptyHome,
      now: () => Date.parse("2026-05-10T12:00:00Z"),
    });
    const mdOut = mdRes.stdout.join("\n");
    expect(mdOut).toContain("# Agent Spend Report (Last 7 days)");
    expect(mdOut).toContain(
      "No local coding-agent logs found for this window (checked all 16 agents)",
    );
    expect(mdOut).not.toContain("## By agent");

    const subsetEmptyRes = fakeIo();
    await spend(["--agent", "antigravity,cline"], subsetEmptyRes.io, {
      homeDir: emptyHome,
      now: () => Date.parse("2026-05-10T12:00:00Z"),
      isTTY: false,
    });
    expect(subsetEmptyRes.stdout.join("\n")).toContain(
      "No local coding-agent logs found for this window (checked antigravity, cline)",
    );

    const repoEmptyRes = fakeIo();
    await spend(["--repo", "nonexistent-repo"], repoEmptyRes.io, {
      homeDir: emptyHome,
      now: () => Date.parse("2026-05-10T12:00:00Z"),
      isTTY: false,
    });
    expect(repoEmptyRes.stdout.join("\n")).toContain(
      'No local coding-agent logs matched repo "nonexistent-repo" for this window (checked all 16 agents)',
    );

    const repoEmptyMdRes = fakeIo();
    await spend(["--markdown", "--repo", "nonexistent-repo"], repoEmptyMdRes.io, {
      homeDir: emptyHome,
      now: () => Date.parse("2026-05-10T12:00:00Z"),
    });
    expect(repoEmptyMdRes.stdout.join("\n")).toContain(
      'No local coding-agent logs matched repo "nonexistent-repo" for this window (checked all 16 agents)',
    );
  });

  it("includes Antigravity and Cline fixtures in end-to-end spend reports", async () => {
    const homeDir = makeTempDir();
    const nowMs = Date.parse("2026-05-10T12:00:00Z");

    const agDir = join(
      homeDir,
      ".gemini",
      "antigravity",
      "brain",
      "ag-1",
      ".system_generated",
      "logs",
    );
    mkdirSync(agDir, { recursive: true });
    writeFileSync(
      join(agDir, "transcript.jsonl"),
      `${JSON.stringify({
        type: "PLANNER_RESPONSE",
        created_at: "2026-05-09T12:00:00Z",
        model: "gemini-2.5-pro",
        input_tokens: 10_000,
        output_tokens: 1_000,
        cache_read_tokens: 2_000,
      })}\n`,
    );

    const clineTask = join(homeDir, ".cline", "data", "tasks", "cline-1");
    mkdirSync(clineTask, { recursive: true });
    writeFileSync(
      join(clineTask, "task_metadata.json"),
      JSON.stringify({
        model_usage: [
          {
            ts: "2026-05-09T13:00:00Z",
            model_id: "claude-sonnet-4-6",
            model_provider_id: "anthropic",
          },
        ],
      }),
    );
    writeFileSync(
      join(clineTask, "ui_messages.json"),
      JSON.stringify([
        {
          ts: "2026-05-09T13:01:00Z",
          type: "say",
          say: "api_req_started",
          text: JSON.stringify({ tokensIn: 5_000, tokensOut: 500, cost: 0.025 }),
        },
      ]),
    );

    const res = fakeIo();
    const code = await spend(["--json", "--agent", "antigravity,cline"], res.io, {
      homeDir,
      now: () => nowMs,
    });
    expect(code).toBe(Exit.Ok);
    const report = JSON.parse(res.stdout.join("\n")) as SpendReport;
    expect(report.scannedAgents).toEqual(["antigravity", "cline"]);
    expect(report.totalTurns).toBe(2);
    expect(report.totalSessions).toBe(2);
    expect(report.byAgent.map((a) => a.key).sort()).toEqual(["antigravity", "cline"]);
    expect(report.totalCostUsd).toBeGreaterThan(0.025);
  });

  it("rolls up >8 repos and >6 models with (+N more) and computes rollup Cache from summed tokens", () => {
    const events: UsageEvent[] = [];
    for (let i = 1; i <= 10; i++) {
      events.push(
        makeEvent({
          sessionId: `s-${i}`,
          cwd: `/work/repo-${String(i).padStart(2, "0")}`,
          model: i <= 8 ? `custom-model-${i}` : "claude-haiku-4-5",
          tokens: {
            input: 1_000,
            output: 500,
            cacheRead: i > 8 ? 3_000 : 1_000,
            cacheWrite: 0,
          },
          reportedCostUsd: 20 - i,
        }),
      );
    }

    const report = analyzeSpend(events, {
      windowLabel: "Last 7 days",
      fromMs: Date.parse("2026-05-03T12:00:00Z"),
      toMs: Date.parse("2026-05-10T12:00:00Z"),
      scannedAgents: ["claude-code"],
    });

    const out = renderTerminal(report, { color: false, cliName: "cetra-cli spend" });
    expect(out).toContain("(+2 more)");
    expect(out).toContain("(+3 more)");
    // Last 2 repos (i=9, i=10): each has input=1000, cacheRead=3000 -> totalIn=8000, cacheRead=6000 -> 75%
    expect(out).toMatch(/\(\+2 more\)\s+\$21\.00\s+\d+%\s+2\s+75%/);
  });

  it("handles 5m and 1h cache-TTL drops, provider case-insensitivity, subagent isolation, and omits zero waste bullets", () => {
    const t0 = Date.parse("2026-05-08T10:00:00Z");
    const events: UsageEvent[] = [
      // Anthropic provider mixed-case on non-claude agent triggers 5m TTL drop (>5m gap, >=10k 5m write)
      makeEvent({
        agent: "opencode",
        provider: "Anthropic",
        sessionId: "oc-1",
        timestampMs: t0,
        model: "claude-haiku-4-5",
        tokens: { input: 1000, output: 100, cacheRead: 0, cacheWrite: 0 },
      }),
      makeEvent({
        agent: "opencode",
        provider: "Anthropic",
        sessionId: "oc-1",
        timestampMs: t0 + 6 * 60_000,
        model: "claude-haiku-4-5",
        tokens: { input: 1000, output: 100, cacheRead: 0, cacheWrite: 20_000 },
      }),
      // 1h cache write after 10m gap (5m-60m) must NOT trigger a TTL drop
      makeEvent({
        agent: "claude-code",
        provider: "anthropic",
        sessionId: "cc-1h-ok",
        timestampMs: t0,
        model: "claude-haiku-4-5",
        tokens: { input: 1000, output: 100, cacheRead: 0, cacheWrite: 0 },
      }),
      makeEvent({
        agent: "claude-code",
        provider: "anthropic",
        sessionId: "cc-1h-ok",
        timestampMs: t0 + 10 * 60_000,
        model: "claude-haiku-4-5",
        tokens: {
          input: 1000,
          output: 100,
          cacheRead: 0,
          cacheWrite: 50_000,
          cacheWrite1h: 50_000,
        },
      }),
      // 1h cache write after >60m gap DOES trigger a TTL drop using 2x input vs cacheRead
      makeEvent({
        agent: "claude-code",
        provider: "anthropic",
        sessionId: "cc-1h-drop",
        timestampMs: t0,
        model: "claude-haiku-4-5",
        tokens: { input: 1000, output: 100, cacheRead: 0, cacheWrite: 0 },
      }),
      makeEvent({
        agent: "claude-code",
        provider: "anthropic",
        sessionId: "cc-1h-drop",
        timestampMs: t0 + 65 * 60_000,
        model: "claude-haiku-4-5",
        tokens: {
          input: 1000,
          output: 100,
          cacheRead: 0,
          cacheWrite: 40_000,
          cacheWrite1h: 40_000,
        },
      }),
      // Subagent turn in the middle of a parent idle gap must NOT mask parent TTL drop
      // and must NOT itself trigger a false-positive drop
      makeEvent({
        agent: "claude-code",
        provider: "anthropic",
        sessionId: "cc-sub-iso",
        timestampMs: t0,
        model: "claude-haiku-4-5",
        isSubagent: false,
        tokens: { input: 1000, output: 100, cacheRead: 0, cacheWrite: 0 },
      }),
      makeEvent({
        agent: "claude-code",
        provider: "anthropic",
        sessionId: "cc-sub-iso",
        timestampMs: t0 + 6 * 60_000,
        model: "claude-haiku-4-5",
        isSubagent: true,
        tokens: { input: 1000, output: 100, cacheRead: 0, cacheWrite: 30_000 },
      }),
      makeEvent({
        agent: "claude-code",
        provider: "anthropic",
        sessionId: "cc-sub-iso",
        timestampMs: t0 + 8 * 60_000,
        model: "claude-haiku-4-5",
        isSubagent: false,
        tokens: { input: 1000, output: 100, cacheRead: 0, cacheWrite: 15_000 },
      }),
    ];

    const withDrop = analyzeSpend(events, {
      windowLabel: "All time",
      fromMs: null,
      toMs: t0 + 70 * 60_000,
      scannedAgents: ["claude-code", "opencode"],
    });
    expect(withDrop.waste.cacheTtlDropsCount).toBe(3);
    const bySession = new Map(withDrop.waste.topCacheTtlDrops.map((d) => [d.sessionId, d]));
    expect(bySession.has("cc-1h-ok")).toBe(false);
    // claude-haiku-4-5: input=$1/1M -> 1h write=$2/1M, cacheRead=$0.10/1M -> 40k * 1.90 / 1M = 0.076
    expect(bySession.get("cc-1h-drop")?.rebuiltTokens).toBe(40_000);
    expect(bySession.get("cc-1h-drop")?.gapMinutes).toBe(65);
    expect(bySession.get("cc-1h-drop")?.estimatedExtraUsd).toBeCloseTo(
      (40_000 * (2.0 - 0.1)) / 1_000_000,
      10,
    );
    // opencode 5m write: cacheWrite=$1.25/1M, cacheRead=$0.10/1M -> 20k * 1.15 / 1M = 0.023
    expect(bySession.get("oc-1")?.estimatedExtraUsd).toBeCloseTo(
      (20_000 * (1.25 - 0.1)) / 1_000_000,
      10,
    );
    // cc-sub-iso: parent gap is 8m (not masked by subagent at +6m); subagent's 30k write is ignored
    expect(bySession.get("cc-sub-iso")?.rebuiltTokens).toBe(15_000);
    expect(bySession.get("cc-sub-iso")?.gapMinutes).toBe(8);
    expect(bySession.get("cc-sub-iso")?.estimatedExtraUsd).toBeCloseTo(
      (15_000 * (1.25 - 0.1)) / 1_000_000,
      10,
    );

    // Now test zero waste bullets omission: no TTL drops, no subagents, no unpriced models
    const cleanReport = analyzeSpend(
      [
        makeEvent({
          timestampMs: t0,
          isSubagent: false,
          tokens: { input: 1000, output: 100, cacheRead: 0, cacheWrite: 0 },
        }),
      ],
      {
        windowLabel: "All time",
        fromMs: null,
        toMs: t0 + 60_000,
        scannedAgents: ["claude-code"],
      },
    );
    const term = renderTerminal(cleanReport, { color: false, cliName: "cetra-cli spend" });
    expect(term).not.toContain("Cache-TTL drops");
    expect(term).not.toContain("Subagent burn");
    expect(term).not.toContain("Unpriced models");

    const md = renderMarkdown(cleanReport);
    expect(md).not.toContain("Cache-TTL drops");
    expect(md).not.toContain("Subagent burn");
    expect(md).not.toContain("Unpriced models");
  });

  it("handles division-by-zero safety, control-char stripping, truncation, and pipe escaping", () => {
    const t0 = Date.parse("2026-05-08T10:00:00Z");
    const longRepo = `my|repo-${"x".repeat(60)}\u001b[31m\n`;
    const weirdModel = "unknown-model-\u0007name";

    const report = analyzeSpend(
      [
        makeEvent({
          sessionId: "sess|\u001b[31m-1",
          timestampMs: t0,
          model: weirdModel,
          provider: "custom",
          cwd: `/tmp/${longRepo}`,
          tokens: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 },
        }),
      ],
      {
        windowLabel: "Last 7 days",
        fromMs: Date.parse("2026-05-03T10:00:00Z"),
        toMs: t0,
        scannedAgents: ["claude-code"],
        resolveRepo: () => longRepo,
      },
    );

    expect(report.totalCostUsd).toBe(0);
    expect(report.cacheHitRate).toBe(0);
    expect(report.waste.contextRereadRatio).toBe(0);
    expect(report.waste.subagentShare).toBe(0);
    expect(report.waste.topSessions[0]?.shareOfTotal).toBe(0);

    const json = renderJson(report);
    expect(json).not.toContain("NaN");

    const term = renderTerminal(report, { color: false, cliName: "cetra-cli spend" });
    expect(term.includes("\u001b")).toBe(false);
    expect(term.includes("\u0007")).toBe(false);
    expect(term).not.toContain("NaN");
    expect(term).toContain("…");

    const md = renderMarkdown(report);
    expect(md.includes("\u001b")).toBe(false);
    expect(md).toContain("my\\|repo-");

    // Sparkline edge cases
    expect(sparkline([])).toBe("");
    expect(sparkline([0, 0, 0])).toBe("▁▁▁");
  });

  it("rejects invalid CLI options with CliError(Exit.Usage) and prefixes cetra-cli via main()", async () => {
    const cases: string[][] = [
      ["--agent", ""],
      ["--agent", "nope"],
      ["--repo", ""],
      ["--repo", "   "],
      ["--since", "bad"],
      ["--json", "--markdown"],
      ["unexpected-positional"],
      ["--unknown-flag"],
    ];

    for (const args of cases) {
      await expect(spend(args, fakeIo().io)).rejects.toMatchObject({
        name: "CliError",
        code: Exit.Usage,
      });

      const res = fakeIo();
      const code = await main(["spend", ...args], res.io);
      expect(code).toBe(Exit.Usage);
      expect(res.stderr[0]?.startsWith("cetra-cli: ")).toBe(true);
    }

    // Also verify CliError instance check explicitly
    try {
      await spend(["--repo", ""], fakeIo().io);
      expect.unreachable("should throw CliError");
    } catch (err) {
      expect(err).toBeInstanceOf(CliError);
    }
  });

  it("prints help on stderr and respects NO_COLOR and TTY color settings", async () => {
    const helpRes = fakeIo();
    const helpCode = await spend(["--help"], helpRes.io);
    expect(helpCode).toBe(Exit.Ok);
    expect(helpRes.stdout).toEqual([]);
    expect(helpRes.stderr.join("\n")).toContain("Usage: cetra-cli spend [options]");
    expect(helpRes.stderr.join("\n")).toContain(`Comma-separated agents: ${ALL_AGENTS.join(", ")}`);

    const customHelpRes = fakeIo();
    await spend(["-h"], customHelpRes.io, { cliName: "agentwaste" });
    expect(customHelpRes.stderr.join("\n")).toContain("Usage: agentwaste [options]");

    const homeDir = makeTempDir();
    const { nowMs } = writeSyntheticHome(homeDir);

    // NO_COLOR=1 disables ANSI even when isTTY is true
    const noColorEnv = fakeIo({ NO_COLOR: "1" });
    await spend([], noColorEnv.io, { homeDir, now: () => nowMs, isTTY: true });
    expect(noColorEnv.stdout.join("\n").includes("\u001b")).toBe(false);

    // --no-color disables ANSI even when isTTY is true
    const noColorFlag = fakeIo();
    await spend(["--no-color"], noColorFlag.io, { homeDir, now: () => nowMs, isTTY: true });
    expect(noColorFlag.stdout.join("\n").includes("\u001b")).toBe(false);

    // TTY without NO_COLOR emits ANSI styling
    const ttyRes = fakeIo();
    await spend([], ttyRes.io, { homeDir, now: () => nowMs, isTTY: true });
    expect(ttyRes.stdout.join("\n").includes("\u001b")).toBe(true);
  });

  it("renders n/a for fully unpriced buckets and + suffix for mixed priced/unpriced totals", () => {
    const nowMs = Date.parse("2026-12-10T12:00:00Z");
    const report = analyzeSpend(
      [
        {
          agent: "claude-code",
          sessionId: "s1",
          timestampMs: nowMs - 10_000,
          model: "claude-sonnet-4-6",
          provider: "anthropic",
          cwd: "/repos/app-a",
          isSubagent: false,
          tokens: { input: 1_000_000, output: 0, cacheRead: 0, cacheWrite: 0 },
        },
        {
          agent: "antigravity",
          sessionId: "s2",
          timestampMs: nowMs - 5_000,
          model: "my-local-gguf-model",
          cwd: "/repos/app-b",
          isSubagent: false,
          tokens: { input: 50_000, output: 10_000, cacheRead: 0, cacheWrite: 0 },
        },
      ],
      {
        windowLabel: "Last 7 days",
        fromMs: nowMs - 86_400_000,
        toMs: nowMs,
        scannedAgents: ["claude-code", "antigravity"],
      },
    );

    expect(report.unpricedTurns).toBe(1);
    const term = renderTerminal(report, { cliName: "agentwaste", color: false, showCta: false });
    expect(term).toContain("Total (API equiv.): $3.00+ (2 sessions, 2 turns");
    expect(term).toMatch(/antigravity\s+n\/a\s+n\/a\s+1/);
    expect(term).toMatch(/app-b\s+n\/a\s+n\/a\s+1/);
    expect(term).toMatch(/my-local-gguf-model\s+n\/a\s+n\/a\s+1/);

    const md = renderMarkdown(report);
    expect(md).toContain("- **Total spend (API equiv.):** $3.00+");
    expect(md).toContain("| antigravity | n/a | n/a | 1 |");
  });

  it("computes uncached savings, peak day, context pressure, comma formatting, and subagent turn share", () => {
    const nowMs = Date.parse("2026-12-10T12:00:00Z");
    const day1 = Date.parse("2026-12-08T10:00:00Z");
    const day2 = Date.parse("2026-12-10T10:00:00Z");
    const report = analyzeSpend(
      [
        {
          agent: "antigravity",
          sessionId: "s1",
          timestampMs: day1,
          model: "gemini-4-neon-high",
          provider: "gcp.gemini",
          cwd: "/repos/my-app",
          isSubagent: false,
          tokens: { input: 100_000, output: 10_000, cacheRead: 200_000_000, cacheWrite: 0 },
        },
        {
          agent: "antigravity",
          sessionId: "s1",
          timestampMs: day2,
          model: "gemini-4-neon-high",
          provider: "gcp.gemini",
          cwd: "/repos/my-app",
          isSubagent: true,
          tokens: { input: 500_000_000, output: 100_000, cacheRead: 0, cacheWrite: 0 },
        },
      ],
      {
        windowLabel: "Last 7 days",
        fromMs: nowMs - 7 * 86_400_000,
        toMs: nowMs,
        scannedAgents: ["antigravity"],
      },
    );

    // Day 1: 0.1M * 3 + 200M * 0.15 + 0.01M * 15 = 0.3 + 30 + 0.15 = 30.45
    // Day 1 uncached: 200.1M * 3 + 0.01M * 15 = 600.45 -> savings = 570.00
    // Day 2: 500M * 3 + 0.1M * 15 = 1501.50
    expect(report.totalCostUsd).toBeCloseTo(1531.95, 2);
    expect(report.uncachedCostUsd).toBeCloseTo(2101.95, 2);
    expect(report.cacheSavingsUsd).toBeCloseTo(570, 2);
    expect(report.waste.subagentTurns).toBe(1);
    expect(report.waste.subagentTurnShare).toBeCloseTo(0.5, 5);
    expect(report.waste.turnsOver200k).toBe(2);
    expect(report.waste.maxContextTokens).toBe(500_000_000);

    const term = renderTerminal(report, { cliName: "agentwaste", color: false, showCta: false });
    expect(term).toContain("Total (API equiv.): $1,531.95");
    expect(term).toContain("Without prompt caching: $2,101.95 (saved $570.00 / 27%)");
    expect(term).toContain("peak 2026-12-10: $1,501.50 · avg $218.85/day");
    expect(term).toContain("Context pressure:");
    expect(term).toContain("100% of turns >200k");
    expect(term).toContain("Subagent burn: $1,501.50 (98% of spend, 50% of turns)");

    const md = renderMarkdown(report);
    expect(md).toContain("- **Total spend (API equiv.):** $1,531.95");
    expect(md).toContain("- **Without prompt caching:** $2,101.95 (saved $570.00 / 27%)");
  });
});
