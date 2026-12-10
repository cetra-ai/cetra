import { basename, join } from "node:path";
import type { UsageEvent } from "../types.js";
import {
  collectFiles,
  forEachLine,
  isRecord,
  nonEmptyStr,
  nonNeg,
  parseTimestampMs,
} from "./fs-utils.js";

export interface QwenScanOptions {
  homeDir: string;
  fromMs: number | null;
  toMs: number;
}

export async function scanQwen(options: QwenScanOptions): Promise<UsageEvent[]> {
  const { homeDir, fromMs, toMs } = options;
  const rootDir = join(homeDir, ".qwen", "projects");
  const files = await collectFiles([rootDir], (f) => f.endsWith(".jsonl"), fromMs);
  const events: UsageEvent[] = [];

  for (const filePath of files) {
    await forEachLine(filePath, (line) => {
      if (!line.includes('"usageMetadata"')) return;

      let obj: unknown;
      try {
        obj = JSON.parse(line);
      } catch {
        return;
      }
      if (!isRecord(obj) || !isRecord(obj.usageMetadata)) return;

      const timestampMs = parseTimestampMs(obj.timestamp);
      if (timestampMs === undefined) return;
      if (fromMs !== null && timestampMs < fromMs) return;
      if (timestampMs > toMs) return;

      const um = obj.usageMetadata;
      const prompt = nonNeg(um.promptTokenCount);
      const cached = nonNeg(um.cachedContentTokenCount);
      const candidates = nonNeg(um.candidatesTokenCount);
      const thoughts = nonNeg(um.thoughtsTokenCount);

      const input = Math.max(0, prompt - cached);
      const output = candidates + thoughts;
      const cacheRead = cached;
      const cacheWrite = 0;

      if (input + output + cacheRead === 0) return;

      const sessionId = nonEmptyStr(obj.sessionId) ?? basename(filePath, ".jsonl");
      const cwd = nonEmptyStr(obj.cwd);
      const model = nonEmptyStr(obj.model) ?? "unknown";

      events.push({
        agent: "qwen-code",
        sessionId,
        timestampMs,
        model,
        ...(cwd !== undefined ? { cwd } : {}),
        isSubagent: false,
        tokens: { input, output, cacheRead, cacheWrite },
      });
    });
  }

  return events;
}
