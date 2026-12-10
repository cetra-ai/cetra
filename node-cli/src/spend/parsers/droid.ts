import { open, readFile, stat } from "node:fs/promises";
import { basename, dirname, join } from "node:path";
import type { UsageEvent } from "../types.js";
import { collectFiles, isRecord, nonEmptyStr, nonNeg, parseTimestampMs } from "./fs-utils.js";

export interface DroidScanOptions {
  homeDir: string;
  fromMs: number | null;
  toMs: number;
}

async function readFirstLine(filePath: string): Promise<string | undefined> {
  let fh: Awaited<ReturnType<typeof open>> | undefined;
  try {
    fh = await open(filePath, "r");
    for await (const line of fh.readLines({ encoding: "utf8" })) {
      const trimmed = line.trim();
      if (trimmed.length > 0) {
        return trimmed;
      }
    }
  } catch {
    // missing or unreadable session jsonl
  } finally {
    if (fh) {
      try {
        await fh.close();
      } catch {
        // ignore close error
      }
    }
  }
  return undefined;
}

export async function scanDroid(options: DroidScanOptions): Promise<UsageEvent[]> {
  const { homeDir, fromMs, toMs } = options;
  const root = join(homeDir, ".factory", "sessions");
  const files = await collectFiles([root], (f) => f.endsWith(".settings.json"), fromMs);
  const events: UsageEvent[] = [];

  for (const filePath of files) {
    const sessionId = basename(filePath, ".settings.json");

    let raw: string;
    try {
      raw = await readFile(filePath, "utf8");
    } catch {
      continue;
    }

    let obj: unknown;
    try {
      obj = JSON.parse(raw);
    } catch {
      continue;
    }
    if (!isRecord(obj) || !isRecord(obj.tokenUsage)) continue;

    const tu = obj.tokenUsage;
    const input = nonNeg(tu.inputTokens);
    const output = nonNeg(tu.outputTokens) + nonNeg(tu.thinkingTokens);
    const cacheRead = nonNeg(tu.cacheReadTokens);
    const cacheWrite = nonNeg(tu.cacheCreationTokens);

    if (input + output + cacheRead + cacheWrite === 0) continue;

    let cwd: string | undefined;
    let startTs: number | undefined;
    const firstLine = await readFirstLine(join(dirname(filePath), `${sessionId}.jsonl`));
    if (firstLine !== undefined) {
      try {
        const start: unknown = JSON.parse(firstLine);
        if (isRecord(start) && start.type === "session_start") {
          cwd = nonEmptyStr(start.cwd);
          startTs = parseTimestampMs(start.timestamp);
        }
      } catch {
        // ignore malformed session_start line
      }
    }

    let timestampMs = startTs;
    if (timestampMs === undefined) {
      try {
        timestampMs = (await stat(filePath)).mtimeMs;
      } catch {
        continue;
      }
    }
    if (fromMs !== null && timestampMs < fromMs) continue;
    if (timestampMs > toMs) continue;

    events.push({
      agent: "factory-droid",
      sessionId,
      timestampMs,
      model: nonEmptyStr(obj.model) ?? "unknown",
      ...(cwd !== undefined ? { cwd } : {}),
      isSubagent: false,
      tokens: { input, output, cacheRead, cacheWrite },
    });
  }

  return events;
}
