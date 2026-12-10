import type { Dirent } from "node:fs";
import { readdir, stat } from "node:fs/promises";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import type { UsageEvent } from "../types.js";
import {
  forEachLine,
  isRecord,
  nonEmptyStr,
  nonNeg,
  openReadOnlySqlite,
  parseTimestampMs,
} from "./fs-utils.js";

export interface AntigravityScanOptions {
  homeDir: string;
  env: NodeJS.ProcessEnv;
  fromMs: number | null;
  toMs: number;
}

interface ConversationMeta {
  cwdMap: Map<string, string>;
  parentMap: Map<string, string>;
}

function extractFirstFileUriPath(rawUris: unknown): string | undefined {
  if (typeof rawUris !== "string") return undefined;
  let parsed: unknown;
  try {
    parsed = JSON.parse(rawUris);
  } catch {
    return undefined;
  }
  if (!Array.isArray(parsed)) return undefined;
  for (const uri of parsed) {
    if (typeof uri === "string" && uri.startsWith("file://")) {
      try {
        const path = nonEmptyStr(fileURLToPath(uri));
        if (path) return path;
      } catch {
        // ignore malformed file:// URI and continue
      }
    }
  }
  return undefined;
}

async function loadConversationMeta(dbPath: string): Promise<ConversationMeta> {
  const cwdMap = new Map<string, string>();
  const parentMap = new Map<string, string>();

  const db = await openReadOnlySqlite(dbPath);
  if (!db) {
    return { cwdMap, parentMap };
  }

  try {
    let rows: unknown[] = [];
    try {
      rows = db
        .prepare(
          "SELECT conversation_id, workspace_uris, parent_conversation_id FROM conversation_summaries",
        )
        .all();
    } catch {
      try {
        rows = db
          .prepare("SELECT conversation_id, workspace_uris FROM conversation_summaries")
          .all();
      } catch {
        rows = [];
      }
    }

    for (const row of rows) {
      if (!isRecord(row)) continue;
      const convId = nonEmptyStr(row.conversation_id);
      if (!convId) continue;

      const parentId = nonEmptyStr(row.parent_conversation_id);
      if (parentId && parentId !== convId) {
        parentMap.set(convId, parentId);
      }

      const cwd = extractFirstFileUriPath(row.workspace_uris);
      if (cwd) {
        cwdMap.set(convId, cwd);
      }
    }

    try {
      const parentRows = db
        .prepare("SELECT conversation_id, parent_id FROM conversation_parents")
        .all();
      for (const row of parentRows) {
        if (!isRecord(row)) continue;
        const convId = nonEmptyStr(row.conversation_id);
        const parentId = nonEmptyStr(row.parent_id);
        if (convId && parentId && parentId !== convId && !parentMap.has(convId)) {
          parentMap.set(convId, parentId);
        }
      }
    } catch {
      // conversation_parents table is optional
    }
  } catch {
    // ignore corrupt or incompatible DB
  } finally {
    try {
      db.close();
    } catch {
      // ignore close error
    }
  }

  return { cwdMap, parentMap };
}

function resolveMeta(
  id: string,
  meta: ConversationMeta,
): { rootId: string; isSubagent: boolean; cwd: string | undefined } {
  const { cwdMap, parentMap } = meta;
  const visited = new Set<string>([id]);
  let cur = id;
  let firstCwd = cwdMap.get(id);

  while (true) {
    const parent = parentMap.get(cur);
    if (!parent || parent === cur) break;
    if (visited.has(parent)) {
      return { rootId: id, isSubagent: false, cwd: cwdMap.get(id) };
    }
    visited.add(parent);
    cur = parent;
    if (firstCwd === undefined) {
      firstCwd = cwdMap.get(cur);
    }
  }

  return {
    rootId: cur,
    isSubagent: cur !== id,
    cwd: firstCwd ?? cwdMap.get(cur),
  };
}

export async function scanAntigravity(options: AntigravityScanOptions): Promise<UsageEvent[]> {
  const { homeDir, env, fromMs, toMs } = options;
  const rootDir = nonEmptyStr(env.ANTIGRAVITY_HOME) ?? join(homeDir, ".gemini", "antigravity");
  const brainDir = join(rootDir, "brain");

  let entries: Dirent[];
  try {
    entries = await readdir(brainDir, { withFileTypes: true });
  } catch {
    return [];
  }

  const meta = await loadConversationMeta(join(rootDir, "conversation_summaries.db"));
  const events: UsageEvent[] = [];

  for (const entry of entries) {
    if (!entry.isDirectory() && !entry.isSymbolicLink()) continue;
    const convId = entry.name;
    const transcriptPath = join(brainDir, convId, ".system_generated", "logs", "transcript.jsonl");

    try {
      const st = await stat(transcriptPath);
      if (!st.isFile()) continue;
      if (fromMs !== null && st.mtimeMs < fromMs) continue;
    } catch {
      continue;
    }

    const { rootId, isSubagent, cwd } = resolveMeta(convId, meta);

    await forEachLine(transcriptPath, (line) => {
      if (
        !line.includes('"PLANNER_RESPONSE"') ||
        (!line.includes('"input_tokens"') &&
          !line.includes('"output_tokens"') &&
          !line.includes('"cache_read_tokens"'))
      ) {
        return;
      }

      let obj: unknown;
      try {
        obj = JSON.parse(line);
      } catch {
        return;
      }
      if (!isRecord(obj) || obj.type !== "PLANNER_RESPONSE") return;

      const timestampMs = parseTimestampMs(obj.created_at);
      if (timestampMs === undefined) return;
      if (fromMs !== null && timestampMs < fromMs) return;
      if (timestampMs > toMs) return;

      const input = nonNeg(obj.input_tokens);
      const output = nonNeg(obj.output_tokens);
      const cacheRead = nonNeg(obj.cache_read_tokens);
      const cacheWrite = 0;

      if (input + output + cacheRead === 0) return;

      const model = nonEmptyStr(obj.model) ?? "unknown";
      const provider = model.startsWith("gemini") ? "gcp.gemini" : undefined;

      events.push({
        agent: "antigravity",
        sessionId: rootId,
        timestampMs,
        model,
        ...(provider !== undefined ? { provider } : {}),
        ...(cwd !== undefined ? { cwd } : {}),
        isSubagent,
        tokens: { input, output, cacheRead, cacheWrite },
      });
    });
  }

  return events;
}
