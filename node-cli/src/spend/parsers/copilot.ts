import type { Dirent } from "node:fs";
import { readdir, readFile, stat } from "node:fs/promises";
import { join } from "node:path";
import type { UsageEvent } from "../types.js";
import { forEachLine, isRecord, nonEmptyStr, nonNeg, parseTimestampMs } from "./fs-utils.js";

export interface CopilotScanOptions {
  homeDir: string;
  env: NodeJS.ProcessEnv;
  fromMs: number | null;
  toMs: number;
}

function unquoteYamlScalar(raw: string): string | undefined {
  const trimmed = raw.trim();
  if (trimmed.length >= 2) {
    const first = trimmed[0];
    const last = trimmed[trimmed.length - 1];
    if ((first === '"' && last === '"') || (first === "'" && last === "'")) {
      return nonEmptyStr(trimmed.slice(1, -1));
    }
  }
  return nonEmptyStr(trimmed);
}

async function readWorkspaceYaml(sessionDir: string): Promise<{ id?: string; cwd?: string }> {
  try {
    const raw = await readFile(join(sessionDir, "workspace.yaml"), "utf8");
    let id: string | undefined;
    let cwd: string | undefined;
    for (const rawLine of raw.split("\n")) {
      const line = rawLine.endsWith("\r") ? rawLine.slice(0, -1) : rawLine;
      const idMatch = /^id:\s*(.+)$/.exec(line);
      if (idMatch?.[1]) {
        id = unquoteYamlScalar(idMatch[1]);
        continue;
      }
      const cwdMatch = /^cwd:\s*(.+)$/.exec(line);
      if (cwdMatch?.[1]) {
        cwd = unquoteYamlScalar(cwdMatch[1]);
      }
    }
    return { id, cwd };
  } catch {
    return {};
  }
}

export async function scanCopilot(options: CopilotScanOptions): Promise<UsageEvent[]> {
  const { homeDir, env, fromMs, toMs } = options;
  const copilotHome = nonEmptyStr(env.COPILOT_HOME) ?? join(homeDir, ".copilot");
  const sessionStateDir = join(copilotHome, "session-state");

  let entries: Dirent[];
  try {
    entries = await readdir(sessionStateDir, { withFileTypes: true });
  } catch {
    return [];
  }

  const events: UsageEvent[] = [];

  for (const entry of entries) {
    if (!entry.isDirectory() && !entry.isSymbolicLink()) continue;
    const dirName = entry.name;
    const sessionDir = join(sessionStateDir, dirName);
    const eventsPath = join(sessionDir, "events.jsonl");

    try {
      const st = await stat(eventsPath);
      if (!st.isFile()) continue;
      if (fromMs !== null && st.mtimeMs < fromMs) continue;
    } catch {
      continue;
    }

    const ws = await readWorkspaceYaml(sessionDir);
    const sessionId = ws.id ?? dirName;
    const cwd = ws.cwd;

    let sawAssistantUsage = false;
    const turnEvents: UsageEvent[] = [];
    const shutdownEvents: UsageEvent[] = [];

    await forEachLine(eventsPath, (line) => {
      let obj: unknown;
      try {
        obj = JSON.parse(line);
      } catch {
        return;
      }
      if (!isRecord(obj)) return;

      if (obj.type === "assistant.usage" && isRecord(obj.data)) {
        // Mark before [fromMs, toMs] filtering so straddling sessions never fall back to session.shutdown.
        sawAssistantUsage = true;

        const timestampMs = parseTimestampMs(obj.timestamp);
        if (timestampMs === undefined) return;
        if (fromMs !== null && timestampMs < fromMs) return;
        if (timestampMs > toMs) return;

        // Ignore data.cost: Copilot records a premium-request multiplier, not USD.
        const d = obj.data;
        const cacheRead = nonNeg(d.cacheReadTokens);
        const rawIn = nonNeg(d.inputTokens);
        const input = Math.max(0, rawIn - cacheRead);
        const output = nonNeg(d.outputTokens);
        const cacheWrite = nonNeg(d.cacheWriteTokens);

        if (input + output + cacheRead + cacheWrite === 0) return;

        turnEvents.push({
          agent: "copilot",
          sessionId,
          timestampMs,
          model: nonEmptyStr(d.model) ?? "unknown",
          provider: "github_copilot",
          ...(cwd !== undefined ? { cwd } : {}),
          isSubagent: false,
          tokens: { input, output, cacheRead, cacheWrite },
        });
        return;
      }

      if (
        obj.type === "session.shutdown" &&
        isRecord(obj.data) &&
        isRecord(obj.data.modelMetrics)
      ) {
        const timestampMs = parseTimestampMs(obj.timestamp);
        if (timestampMs === undefined) return;
        if (fromMs !== null && timestampMs < fromMs) return;
        if (timestampMs > toMs) return;

        for (const [modelKey, metric] of Object.entries(obj.data.modelMetrics)) {
          if (!isRecord(metric) || !isRecord(metric.usage)) continue;
          const u = metric.usage;
          const cacheRead = nonNeg(u.cacheReadTokens);
          const rawIn = nonNeg(u.inputTokens);
          const input = Math.max(0, rawIn - cacheRead);
          const output = nonNeg(u.outputTokens);
          const cacheWrite = nonNeg(u.cacheWriteTokens);

          if (input + output + cacheRead + cacheWrite === 0) continue;

          shutdownEvents.push({
            agent: "copilot",
            sessionId,
            timestampMs,
            model: nonEmptyStr(modelKey) ?? "unknown",
            provider: "github_copilot",
            ...(cwd !== undefined ? { cwd } : {}),
            isSubagent: false,
            tokens: { input, output, cacheRead, cacheWrite },
          });
        }
      }
    });

    events.push(...(sawAssistantUsage ? turnEvents : shutdownEvents));
  }

  return events;
}
