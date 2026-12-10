import type { Dirent } from "node:fs";
import { readdir, readFile } from "node:fs/promises";
import { basename, join } from "node:path";
import type { AgentId, UsageEvent } from "../types.js";
import {
  collectFiles,
  dedupeDirs,
  extractReportedCost,
  forEachLine,
  isRecord,
  nonEmptyStr,
  nonNeg,
  parseTimestampMs,
} from "./fs-utils.js";

export interface PiScanOptions {
  homeDir: string;
  env: NodeJS.ProcessEnv;
  fromMs: number | null;
  toMs: number;
}

interface SessionMeta {
  cwd?: string;
  isSubagent: boolean;
}

async function loadOpenClawSessionMeta(
  sessionsDir: string,
): Promise<Map<string, SessionMeta> | undefined> {
  let raw: string;
  try {
    raw = await readFile(join(sessionsDir, "sessions.json"), "utf8");
  } catch {
    return undefined;
  }

  let parsed: unknown;
  try {
    parsed = JSON.parse(raw);
  } catch {
    return undefined;
  }
  if (!isRecord(parsed)) return undefined;

  const metaMap = new Map<string, SessionMeta>();
  for (const [key, entry] of Object.entries(parsed)) {
    if (!isRecord(entry)) continue;
    const cwd = nonEmptyStr(entry.cwd) ?? nonEmptyStr(entry.workspaceDir);
    const isSubagent = key.includes(":subagent:") || Boolean(nonEmptyStr(entry.spawnedBy));
    const meta: SessionMeta = {
      ...(cwd !== undefined ? { cwd } : {}),
      isSubagent,
    };

    const sid = nonEmptyStr(entry.sessionId);
    if (sid) {
      metaMap.set(sid, meta);
    }
    const sf = nonEmptyStr(entry.sessionFile);
    if (sf) {
      const stem = nonEmptyStr(basename(sf, ".jsonl"));
      if (stem) {
        metaMap.set(stem, meta);
      }
    }
  }

  return metaMap;
}

async function parsePiSessionFile(
  filePath: string,
  agent: AgentId,
  options: { fromMs: number | null; toMs: number },
  metaMap?: Map<string, SessionMeta>,
): Promise<UsageEvent[]> {
  const { fromMs, toMs } = options;
  const fileStem = basename(filePath, ".jsonl");
  let sessionId = fileStem;
  const initialMeta = metaMap?.get(fileStem);
  let cwd = initialMeta?.cwd;
  let isSubagent = initialMeta?.isSubagent ?? false;
  let currentModel: string | undefined;
  let currentProvider: string | undefined;

  const events: UsageEvent[] = [];

  await forEachLine(filePath, (line) => {
    const trimmed = line.trim();
    if (trimmed.length === 0) return;

    let obj: unknown;
    try {
      obj = JSON.parse(trimmed);
    } catch {
      return;
    }
    if (!isRecord(obj)) return;

    if (obj.type === "session") {
      sessionId = nonEmptyStr(obj.id) ?? sessionId;
      const idMeta = metaMap?.get(sessionId);
      cwd = nonEmptyStr(obj.cwd) ?? idMeta?.cwd ?? cwd;
      isSubagent =
        isSubagent || Boolean(nonEmptyStr(obj.parentSession)) || (idMeta?.isSubagent ?? false);
      return;
    }

    if (obj.type === "model_change") {
      currentModel = nonEmptyStr(obj.modelId) ?? currentModel;
      currentProvider = nonEmptyStr(obj.provider) ?? currentProvider;
      return;
    }

    let usage: Record<string, unknown>;
    let timestampMs: number | undefined;
    let model: string;
    let provider: string | undefined;

    if (obj.type === "message") {
      if (
        !isRecord(obj.message) ||
        obj.message.role !== "assistant" ||
        !isRecord(obj.message.usage)
      ) {
        return;
      }
      usage = obj.message.usage;
      timestampMs = parseTimestampMs(obj.timestamp) ?? parseTimestampMs(obj.message.timestamp);
      model =
        nonEmptyStr(obj.message.responseModel) ??
        nonEmptyStr(obj.message.model) ??
        currentModel ??
        "unknown";
      provider = nonEmptyStr(obj.message.provider) ?? currentProvider;
    } else if (obj.type === "usage") {
      if (!isRecord(obj.usage)) return;
      usage = obj.usage;
      timestampMs = parseTimestampMs(obj.timestamp);
      model = nonEmptyStr(obj.model) ?? currentModel ?? "unknown";
      provider = nonEmptyStr(obj.provider) ?? currentProvider;
    } else {
      return;
    }

    if (timestampMs === undefined) return;
    if (fromMs !== null && timestampMs < fromMs) return;
    if (timestampMs > toMs) return;

    const input = nonNeg(usage.input);
    const output = nonNeg(usage.output);
    const cacheRead = nonNeg(usage.cacheRead);
    const cacheWrite = nonNeg(usage.cacheWrite);
    const reportedCostUsd = isRecord(usage.cost)
      ? extractReportedCost(usage.cost.total)
      : undefined;

    if (input + output + cacheRead + cacheWrite === 0 && reportedCostUsd === undefined) {
      return;
    }

    events.push({
      agent,
      sessionId,
      timestampMs,
      model,
      ...(provider !== undefined ? { provider } : {}),
      ...(cwd !== undefined ? { cwd } : {}),
      isSubagent,
      tokens: { input, output, cacheRead, cacheWrite },
      ...(reportedCostUsd !== undefined ? { reportedCostUsd } : {}),
    });
  });

  return events;
}

export async function scanPi(options: PiScanOptions): Promise<UsageEvent[]> {
  const { homeDir, env, fromMs, toMs } = options;
  const sessionDir = nonEmptyStr(env.PI_CODING_AGENT_SESSION_DIR);
  const agentDir = nonEmptyStr(env.PI_CODING_AGENT_DIR);

  const rootDir =
    sessionDir ??
    (agentDir ? join(agentDir, "sessions") : join(homeDir, ".pi", "agent", "sessions"));

  const files = await collectFiles([rootDir], (f) => f.endsWith(".jsonl"), fromMs);
  const events: UsageEvent[] = [];
  for (const file of files) {
    const fileEvents = await parsePiSessionFile(file, "pi", { fromMs, toMs });
    events.push(...fileEvents);
  }
  return events;
}

export async function scanOhMyPi(options: PiScanOptions): Promise<UsageEvent[]> {
  const { homeDir, fromMs, toMs } = options;
  const rootDir = join(homeDir, ".omp", "agent", "sessions");
  const files = await collectFiles([rootDir], (f) => f.endsWith(".jsonl"), fromMs);
  const events: UsageEvent[] = [];
  for (const file of files) {
    const fileEvents = await parsePiSessionFile(file, "oh-my-pi", { fromMs, toMs });
    events.push(...fileEvents);
  }
  return events;
}

export async function scanOpenClaw(options: PiScanOptions): Promise<UsageEvent[]> {
  const { homeDir, env, fromMs, toMs } = options;
  const stateDirs = await dedupeDirs([
    nonEmptyStr(env.OPENCLAW_STATE_DIR),
    join(homeDir, ".openclaw"),
    join(homeDir, ".clawdbot"),
    join(homeDir, ".moltbot"),
    join(homeDir, ".moldbot"),
  ]);

  const candidateSessionDirs: string[] = [];
  for (const stateDir of stateDirs) {
    const agentsDir = join(stateDir, "agents");
    let entries: Dirent[];
    try {
      entries = await readdir(agentsDir, { withFileTypes: true });
    } catch {
      continue;
    }
    for (const entry of entries) {
      if (!entry.isDirectory() && !entry.isSymbolicLink()) continue;
      candidateSessionDirs.push(join(agentsDir, entry.name, "sessions"));
    }
  }

  const sessionsDirs = await dedupeDirs(candidateSessionDirs);
  const events: UsageEvent[] = [];

  for (const sessionsDir of sessionsDirs) {
    const metaMap = await loadOpenClawSessionMeta(sessionsDir);
    const files = await collectFiles([sessionsDir], (f) => f.endsWith(".jsonl"), fromMs);
    for (const file of files) {
      const fileEvents = await parsePiSessionFile(file, "openclaw", { fromMs, toMs }, metaMap);
      events.push(...fileEvents);
    }
  }

  return events;
}
