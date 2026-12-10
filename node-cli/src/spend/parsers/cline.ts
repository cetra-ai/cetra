import type { Dirent } from "node:fs";
import { readdir, readFile, stat } from "node:fs/promises";
import { join } from "node:path";
import type { UsageEvent } from "../types.js";
import {
  dedupeDirs,
  extractReportedCost,
  isRecord,
  nonEmptyStr,
  nonNeg,
  parseTimestampMs,
} from "./fs-utils.js";

export interface ClineFamilyScanOptions {
  homeDir: string;
  env: NodeJS.ProcessEnv;
  fromMs: number | null;
  toMs: number;
}

type ClineFamilyAgent = "cline" | "roo-code" | "kilo-code";

interface ModelUsageEntry {
  ts: number;
  model: string;
  provider?: string;
}

const EDITORS = ["Code", "Code - Insiders", "Cursor", "Windsurf", "VSCodium", "Positron"] as const;

const EXTENSION_IDS: Record<ClineFamilyAgent, string> = {
  cline: "saoudrizwan.claude-dev",
  "roo-code": "rooveterinaryinc.roo-cline",
  "kilo-code": "kilocode.kilo-code",
};

async function collectTasksDirs(
  agent: ClineFamilyAgent,
  homeDir: string,
  env: NodeJS.ProcessEnv,
): Promise<string[]> {
  const extId = EXTENSION_IDS[agent];
  const xdgConfig = nonEmptyStr(env.XDG_CONFIG_HOME) ?? join(homeDir, ".config");
  const appData = nonEmptyStr(env.APPDATA);

  const candidates: (string | undefined)[] = [];
  for (const editor of EDITORS) {
    candidates.push(join(xdgConfig, editor, "User", "globalStorage", extId, "tasks"));
    candidates.push(
      join(
        homeDir,
        "Library",
        "Application Support",
        editor,
        "User",
        "globalStorage",
        extId,
        "tasks",
      ),
    );
    if (appData) {
      candidates.push(join(appData, editor, "User", "globalStorage", extId, "tasks"));
    }
  }

  if (agent === "cline") {
    const clineDataDir = nonEmptyStr(env.CLINE_DATA_DIR);
    if (clineDataDir) {
      candidates.push(join(clineDataDir, "data", "tasks"));
      candidates.push(join(clineDataDir, "tasks"));
    }
    candidates.push(join(homeDir, ".cline", "data", "tasks"));
  }

  return dedupeDirs(candidates);
}

async function loadModelUsage(taskDir: string): Promise<ModelUsageEntry[]> {
  let raw: string;
  try {
    raw = await readFile(join(taskDir, "task_metadata.json"), "utf8");
  } catch {
    return [];
  }

  let parsed: unknown;
  try {
    parsed = JSON.parse(raw);
  } catch {
    return [];
  }

  if (!isRecord(parsed) || !Array.isArray(parsed.model_usage)) {
    return [];
  }

  const out: ModelUsageEntry[] = [];
  for (const entry of parsed.model_usage) {
    if (!isRecord(entry)) continue;
    const model = nonEmptyStr(entry.model_id);
    if (!model) continue;
    const provider = nonEmptyStr(entry.model_provider_id);
    out.push({
      ts: parseTimestampMs(entry.ts) ?? 0,
      model,
      ...(provider !== undefined ? { provider } : {}),
    });
  }

  out.sort((a, b) => a.ts - b.ts);
  return out;
}

function matchModelUsage(
  entries: readonly ModelUsageEntry[],
  timestampMs: number,
): ModelUsageEntry | undefined {
  if (entries.length === 0) return undefined;
  let matched: ModelUsageEntry | undefined;
  for (const entry of entries) {
    if (entry.ts <= timestampMs) {
      matched = entry;
    } else {
      break;
    }
  }
  return matched ?? entries[0];
}

async function scanClineFamily(
  agent: ClineFamilyAgent,
  options: ClineFamilyScanOptions,
): Promise<UsageEvent[]> {
  const { homeDir, env, fromMs, toMs } = options;
  const tasksDirs = await collectTasksDirs(agent, homeDir, env);
  const events: UsageEvent[] = [];

  for (const tasksDir of tasksDirs) {
    let entries: Dirent[];
    try {
      entries = await readdir(tasksDir, { withFileTypes: true });
    } catch {
      continue;
    }

    for (const entry of entries) {
      if (!entry.isDirectory() && !entry.isSymbolicLink()) continue;
      const taskId = entry.name;
      const taskDir = join(tasksDir, taskId);
      const uiPath = join(taskDir, "ui_messages.json");

      try {
        const st = await stat(uiPath);
        if (!st.isFile()) continue;
        if (fromMs !== null && st.mtimeMs < fromMs) continue;
      } catch {
        continue;
      }

      let rawMessages: string;
      try {
        rawMessages = await readFile(uiPath, "utf8");
      } catch {
        continue;
      }

      let messages: unknown;
      try {
        messages = JSON.parse(rawMessages);
      } catch {
        continue;
      }
      if (!Array.isArray(messages)) continue;

      const modelUsage = await loadModelUsage(taskDir);

      for (const msg of messages) {
        if (
          !isRecord(msg) ||
          msg.type !== "say" ||
          msg.say !== "api_req_started" ||
          typeof msg.text !== "string"
        ) {
          continue;
        }

        let info: unknown;
        try {
          info = JSON.parse(msg.text);
        } catch {
          continue;
        }
        if (!isRecord(info)) continue;

        const timestampMs = parseTimestampMs(msg.ts);
        if (timestampMs === undefined) continue;
        if (fromMs !== null && timestampMs < fromMs) continue;
        if (timestampMs > toMs) continue;

        const input = nonNeg(info.tokensIn);
        const output = nonNeg(info.tokensOut);
        const cacheRead = nonNeg(info.cacheReads);
        const cacheWrite = nonNeg(info.cacheWrites);
        const reportedCostUsd = extractReportedCost(info.cost);

        if (input + output + cacheRead + cacheWrite === 0 && reportedCostUsd === undefined) {
          continue;
        }

        const matched = matchModelUsage(modelUsage, timestampMs);
        const model = matched?.model ?? "unknown";
        const provider = matched?.provider;

        events.push({
          agent,
          sessionId: taskId,
          timestampMs,
          model,
          ...(provider !== undefined ? { provider } : {}),
          isSubagent: false,
          tokens: { input, output, cacheRead, cacheWrite },
          ...(reportedCostUsd !== undefined ? { reportedCostUsd } : {}),
        });
      }
    }
  }

  return events;
}

export async function scanCline(options: ClineFamilyScanOptions): Promise<UsageEvent[]> {
  return scanClineFamily("cline", options);
}

export async function scanRooCode(options: ClineFamilyScanOptions): Promise<UsageEvent[]> {
  return scanClineFamily("roo-code", options);
}

export async function scanKiloCode(options: ClineFamilyScanOptions): Promise<UsageEvent[]> {
  return scanClineFamily("kilo-code", options);
}
