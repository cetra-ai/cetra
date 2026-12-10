import { createHash } from "node:crypto";
import { readFile } from "node:fs/promises";
import { basename, dirname, join, relative } from "node:path";
import type { UsageEvent } from "../types.js";
import {
  collectFiles,
  dedupeDirs,
  forEachLine,
  isRecord,
  nonEmptyStr,
  nonNeg,
  parseTimestampMs,
} from "./fs-utils.js";

export interface KimiScanOptions {
  homeDir: string;
  env: NodeJS.ProcessEnv;
  fromMs: number | null;
  toMs: number;
}

async function loadWorkDirMap(configPath: string, wsMap: Map<string, string>): Promise<void> {
  let raw: string;
  try {
    raw = await readFile(configPath, "utf8");
  } catch {
    return;
  }

  let doc: unknown;
  try {
    doc = JSON.parse(raw);
  } catch {
    return;
  }

  if (!isRecord(doc) || !Array.isArray(doc.work_dirs)) return;

  for (const entry of doc.work_dirs) {
    if (!isRecord(entry)) continue;
    const p = nonEmptyStr(entry.path);
    if (!p) continue;
    const md5 = createHash("md5").update(p).digest("hex");
    wsMap.set(md5, p);
    const hash = nonEmptyStr(entry.hash);
    if (hash) wsMap.set(hash, p);
    const id = nonEmptyStr(entry.id);
    if (id) wsMap.set(id, p);
  }
}

function parseKimiSessionLocation(
  sessionsRoot: string,
  filePath: string,
): { wsHash?: string; sessionId: string; isSubagent: boolean } {
  const parts = relative(sessionsRoot, filePath).split(/[\\/]+/);
  if (parts.length === 3 && parts[2] === "wire.jsonl" && parts[0] && parts[1]) {
    return { wsHash: parts[0], sessionId: parts[1], isSubagent: false };
  }
  if (
    parts.length === 5 &&
    parts[2] === "agents" &&
    parts[4] === "wire.jsonl" &&
    parts[0] &&
    parts[1]
  ) {
    return { wsHash: parts[0], sessionId: parts[1], isSubagent: true };
  }
  return { sessionId: basename(dirname(filePath)) || "unknown", isSubagent: false };
}

export async function scanKimi(options: KimiScanOptions): Promise<UsageEvent[]> {
  const { homeDir, env, fromMs, toMs } = options;
  const kimiRoot = nonEmptyStr(env.KIMI_DATA_DIR) ?? join(homeDir, ".kimi");
  const kimiCodeRoot = nonEmptyStr(env.KIMI_CODE_HOME) ?? join(homeDir, ".kimi-code");

  const wsMap = new Map<string, string>();
  await loadWorkDirMap(join(kimiRoot, "kimi.json"), wsMap);
  if (kimiCodeRoot !== kimiRoot) {
    await loadWorkDirMap(join(kimiCodeRoot, "kimi.json"), wsMap);
  }

  const sessionRoots = await dedupeDirs([
    join(kimiRoot, "sessions"),
    join(kimiCodeRoot, "sessions"),
  ]);

  const events: UsageEvent[] = [];

  for (const sessionsRoot of sessionRoots) {
    const files = await collectFiles([sessionsRoot], (f) => f === "wire.jsonl", fromMs);

    for (const filePath of files) {
      const { wsHash, sessionId, isSubagent } = parseKimiSessionLocation(sessionsRoot, filePath);
      const cwd = wsHash ? wsMap.get(wsHash) : undefined;
      let currentModel: string | undefined;

      await forEachLine(filePath, (line) => {
        if (!line.includes("StatusUpdate") && !line.includes('"model"')) return;

        let obj: unknown;
        try {
          obj = JSON.parse(line);
        } catch {
          return;
        }
        if (!isRecord(obj) || obj.type === "usage.record") return;

        let payload: Record<string, unknown>;
        if (obj.type === "StatusUpdate") {
          payload = isRecord(obj.payload) ? obj.payload : obj;
        } else if (isRecord(obj.message) && obj.message.type === "StatusUpdate") {
          payload = isRecord(obj.message.payload) ? obj.message.payload : obj.message;
        } else {
          const lineModel = nonEmptyStr(obj.model);
          if (lineModel) {
            currentModel = lineModel;
          }
          return;
        }

        const tu = isRecord(payload.token_usage)
          ? payload.token_usage
          : isRecord(payload.usage)
            ? payload.usage
            : undefined;
        if (!tu) return;

        const timestampMs = parseTimestampMs(obj.timestamp) ?? parseTimestampMs(payload.timestamp);
        if (timestampMs === undefined) return;
        if (fromMs !== null && timestampMs < fromMs) return;
        if (timestampMs > toMs) return;

        const input = nonNeg(tu.input_other ?? tu.inputOther);
        const output = nonNeg(tu.output);
        const cacheRead = nonNeg(tu.input_cache_read ?? tu.inputCacheRead);
        const cacheWrite = nonNeg(tu.input_cache_creation ?? tu.inputCacheCreation);

        if (input + output + cacheRead + cacheWrite === 0) return;

        const model =
          nonEmptyStr(payload.model) ?? nonEmptyStr(obj.model) ?? currentModel ?? "unknown";

        events.push({
          agent: "kimi",
          sessionId,
          timestampMs,
          model,
          ...(cwd !== undefined ? { cwd } : {}),
          isSubagent,
          tokens: { input, output, cacheRead, cacheWrite },
        });
      });
    }
  }

  return events;
}
