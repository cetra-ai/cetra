import type { Dirent } from "node:fs";
import { readdir, readFile, stat } from "node:fs/promises";
import { basename, join } from "node:path";
import type { UsageEvent } from "../types.js";

export interface GeminiScanOptions {
  homeDir: string;
  fromMs: number | null;
  toMs: number;
}

function isRecord(v: unknown): v is Record<string, unknown> {
  return typeof v === "object" && v !== null && !Array.isArray(v);
}

function nonNeg(v: unknown): number {
  return typeof v === "number" && Number.isFinite(v) && v > 0 ? v : 0;
}

function nonEmptyStr(v: unknown): string | undefined {
  return typeof v === "string" && v.trim().length > 0 ? v.trim() : undefined;
}

export async function scanGemini(options: GeminiScanOptions): Promise<UsageEvent[]> {
  const { homeDir, fromMs, toMs } = options;
  const tmpRoot = join(homeDir, ".gemini", "tmp");

  let projectEntries: Dirent[];
  try {
    projectEntries = await readdir(tmpRoot, { withFileTypes: true });
  } catch {
    return [];
  }

  const events: UsageEvent[] = [];

  for (const projectEntry of projectEntries) {
    if (!projectEntry.isDirectory() && !projectEntry.isSymbolicLink()) continue;
    const chatsDir = join(tmpRoot, projectEntry.name, "chats");

    let chatEntries: Dirent[];
    try {
      chatEntries = await readdir(chatsDir, { withFileTypes: true });
    } catch {
      continue;
    }

    for (const chatEntry of chatEntries) {
      if (!chatEntry.name.startsWith("session-") || !chatEntry.name.endsWith(".json")) {
        continue;
      }
      const filePath = join(chatsDir, chatEntry.name);

      try {
        const st = await stat(filePath);
        if (!st.isFile()) continue;
        if (fromMs !== null && st.mtimeMs < fromMs) continue;
      } catch {
        continue;
      }

      let raw: string;
      try {
        raw = await readFile(filePath, "utf8");
      } catch {
        continue;
      }

      let doc: unknown;
      try {
        doc = JSON.parse(raw);
      } catch {
        continue;
      }
      if (!isRecord(doc)) continue;
      if (!Array.isArray(doc.messages)) continue;

      const sessionId = nonEmptyStr(doc.sessionId) ?? basename(filePath, ".json");
      const cwd = nonEmptyStr(doc.cwd) ?? nonEmptyStr(doc.projectHash);
      const docStartTime = doc.startTime;

      for (const msg of doc.messages) {
        if (!isRecord(msg)) continue;
        if (!isRecord(msg.tokens)) continue;

        const model = nonEmptyStr(msg.model);
        if (!model) continue;

        const rawTs = msg.timestamp ?? docStartTime;
        const timestampMs = typeof rawTs === "number" ? rawTs : Date.parse(String(rawTs ?? ""));
        if (!Number.isFinite(timestampMs)) continue;
        if (fromMs !== null && timestampMs < fromMs) continue;
        if (timestampMs > toMs) continue;

        const tokens = msg.tokens;
        const rawInput = nonNeg(tokens.input);
        const cacheRead = nonNeg(tokens.cached);
        const input = Math.max(0, rawInput - cacheRead);
        const output = nonNeg(tokens.output) + nonNeg(tokens.thoughts);
        const cacheWrite = 0;

        if (input + output + cacheRead + cacheWrite === 0) continue;

        events.push({
          agent: "gemini-cli",
          sessionId,
          timestampMs,
          model,
          provider: "gcp.gemini",
          ...(cwd !== undefined ? { cwd } : {}),
          isSubagent: false,
          tokens: { input, output, cacheRead, cacheWrite },
        });
      }
    }
  }

  return events;
}
