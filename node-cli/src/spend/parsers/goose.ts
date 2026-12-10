import { join } from "node:path";
import type { UsageEvent } from "../types.js";
import {
  dedupeDirs,
  extractReportedCost,
  isRecord,
  nonEmptyStr,
  nonNeg,
  openReadOnlySqlite,
  parseTimestampMs,
} from "./fs-utils.js";

export interface GooseScanOptions {
  homeDir: string;
  env: NodeJS.ProcessEnv;
  fromMs: number | null;
  toMs: number;
}

const ALLOWED_COLS = [
  "id",
  "working_dir",
  "created_at",
  "updated_at",
  "provider_name",
  "model_config_json",
  "parent_session_id",
  "session_type",
  "accumulated_input_tokens",
  "accumulated_output_tokens",
  "accumulated_cache_read_tokens",
  "accumulated_cache_write_tokens",
  "accumulated_cost",
] as const;

function parseGooseModel(raw: unknown): string {
  if (typeof raw !== "string") return "unknown";
  try {
    const cfg: unknown = JSON.parse(raw);
    if (isRecord(cfg)) {
      return nonEmptyStr(cfg.model_name) ?? nonEmptyStr(cfg.model) ?? "unknown";
    }
  } catch {
    // ignore malformed model_config_json
  }
  return "unknown";
}

export async function scanGoose(options: GooseScanOptions): Promise<UsageEvent[]> {
  const { homeDir, env, fromMs, toMs } = options;
  const gooseRoot = nonEmptyStr(env.GOOSE_PATH_ROOT);
  const appData = nonEmptyStr(env.APPDATA);

  const candidates = gooseRoot
    ? [join(gooseRoot, "data", "sessions", "sessions.db")]
    : [
        join(
          nonEmptyStr(env.XDG_DATA_HOME) ?? join(homeDir, ".local", "share"),
          "goose",
          "sessions",
          "sessions.db",
        ),
        ...(appData ? [join(appData, "Block", "goose", "data", "sessions", "sessions.db")] : []),
      ];

  const dbPaths = await dedupeDirs(candidates);
  const events: UsageEvent[] = [];

  for (const dbPath of dbPaths) {
    const db = await openReadOnlySqlite(dbPath);
    if (!db) continue;

    let queried = false;
    try {
      const tableInfo = db.prepare("PRAGMA table_info(sessions)").all();
      const existingCols = new Set<string>();
      for (const colRow of tableInfo) {
        if (isRecord(colRow) && typeof colRow.name === "string") {
          existingCols.add(colRow.name);
        }
      }

      if (
        !existingCols.has("id") ||
        !existingCols.has("accumulated_input_tokens") ||
        !existingCols.has("accumulated_output_tokens")
      ) {
        continue;
      }

      const selectedCols = ALLOWED_COLS.filter((col) => existingCols.has(col));
      const rows = db.prepare(`SELECT ${selectedCols.join(", ")} FROM sessions`).all();
      queried = true;

      for (const row of rows) {
        if (!isRecord(row)) continue;
        const id = nonEmptyStr(row.id);
        if (!id) continue;

        const timestampMs = parseTimestampMs(row.updated_at) ?? parseTimestampMs(row.created_at);
        if (timestampMs === undefined) continue;
        if (fromMs !== null && timestampMs < fromMs) continue;
        if (timestampMs > toMs) continue;

        const input = nonNeg(row.accumulated_input_tokens);
        const output = nonNeg(row.accumulated_output_tokens);
        const cacheRead = nonNeg(row.accumulated_cache_read_tokens);
        const cacheWrite = nonNeg(row.accumulated_cache_write_tokens);
        const reportedCostUsd = extractReportedCost(row.accumulated_cost);

        if (input + output + cacheRead + cacheWrite === 0 && reportedCostUsd === undefined) {
          continue;
        }

        const model = parseGooseModel(row.model_config_json);
        const parentId = nonEmptyStr(row.parent_session_id);
        const isSubagent = Boolean(parentId) || row.session_type === "subagent";
        const cwd = nonEmptyStr(row.working_dir);
        const provider = nonEmptyStr(row.provider_name);

        events.push({
          agent: "goose",
          sessionId: parentId ?? id,
          timestampMs,
          model,
          ...(provider !== undefined ? { provider } : {}),
          ...(cwd !== undefined ? { cwd } : {}),
          isSubagent,
          tokens: { input, output, cacheRead, cacheWrite },
          ...(reportedCostUsd !== undefined ? { reportedCostUsd } : {}),
        });
      }
    } catch {
      continue;
    } finally {
      try {
        db.close();
      } catch {
        // ignore close error
      }
    }

    if (queried) break;
  }

  return events;
}
