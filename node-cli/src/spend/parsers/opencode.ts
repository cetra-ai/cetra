import type { Dirent } from "node:fs";
import { readdir, readFile, realpath, stat } from "node:fs/promises";
import { basename, dirname, join } from "node:path";
import type { UsageEvent } from "../types.js";

export interface OpencodeScanOptions {
  homeDir: string;
  env: NodeJS.ProcessEnv;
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

function extractTokens(dTokens: Record<string, unknown>) {
  const dCache = isRecord(dTokens.cache) ? dTokens.cache : undefined;
  return {
    input: nonNeg(dTokens.input),
    output: nonNeg(dTokens.output) + nonNeg(dTokens.reasoning),
    cacheRead: nonNeg(dCache?.read),
    cacheWrite: nonNeg(dCache?.write),
  };
}

function extractReportedCost(cost: unknown): number | undefined {
  return typeof cost === "number" && Number.isFinite(cost) && cost > 0 ? cost : undefined;
}

async function collectJsonFiles(rootDir: string, fromMs: number | null): Promise<string[]> {
  const files: string[] = [];
  const visitedDirs = new Set<string>();

  async function walk(dir: string): Promise<void> {
    let realDir: string;
    try {
      realDir = await realpath(dir);
    } catch {
      return;
    }
    if (visitedDirs.has(realDir)) return;
    visitedDirs.add(realDir);

    let entries: Dirent[];
    try {
      entries = await readdir(dir, { withFileTypes: true });
    } catch {
      return;
    }

    for (const entry of entries) {
      const fullPath = join(dir, entry.name);
      if (entry.isDirectory()) {
        await walk(fullPath);
      } else if (entry.isSymbolicLink()) {
        try {
          const st = await stat(fullPath);
          if (st.isDirectory()) {
            await walk(fullPath);
          } else if (st.isFile() && entry.name.endsWith(".json")) {
            if (fromMs === null || st.mtimeMs >= fromMs) {
              files.push(fullPath);
            }
          }
        } catch {
          // broken symlink or EACCES
        }
      } else if (entry.isFile() && entry.name.endsWith(".json")) {
        if (fromMs === null) {
          files.push(fullPath);
        } else {
          try {
            const st = await stat(fullPath);
            if (st.mtimeMs >= fromMs) {
              files.push(fullPath);
            }
          } catch {
            // unreadable
          }
        }
      }
    }
  }

  await walk(rootDir);
  return files;
}

interface SqliteRow {
  session_id: unknown;
  time_created: unknown;
  data: unknown;
  directory: unknown;
  parent_id: unknown;
  project_worktree?: unknown;
}

function tableHasColumn(
  db: { prepare(sql: string): { all(): unknown[] } },
  table: "session_v2" | "session" | "project",
  column: string,
): boolean {
  try {
    const cols = db.prepare(`PRAGMA table_info(${table})`).all() as Array<{ name?: unknown }>;
    return cols.some((c) => c.name === column);
  } catch {
    return false;
  }
}

async function scanOpencodeSqlite(
  dbPath: string,
  fromMs: number | null,
  toMs: number,
): Promise<UsageEvent[]> {
  let DatabaseSync: typeof import("node:sqlite").DatabaseSync;
  try {
    ({ DatabaseSync } = await import("node:sqlite"));
  } catch {
    return [];
  }

  let db: InstanceType<typeof DatabaseSync> | undefined;
  try {
    db = new DatabaseSync(dbPath, { readOnly: true });
    const tableRows = db
      .prepare("SELECT name FROM sqlite_master WHERE type = 'table'")
      .all() as Array<{ name?: unknown }>;
    const tables = new Set<string>();
    for (const row of tableRows) {
      if (typeof row.name === "string") {
        tables.add(row.name);
      }
    }

    const hasV2 = tables.has("session_message") && tables.has("session_v2");
    const hasV1 = tables.has("message") && tables.has("session");
    const hasProjectWorktree = tables.has("project") && tableHasColumn(db, "project", "worktree");

    let rows: SqliteRow[] = [];
    let requireAssistantRole = false;

    if (hasV2) {
      const joinProject = hasProjectWorktree && tableHasColumn(db, "session_v2", "project_id");
      const selectCols = joinProject
        ? "m.session_id, m.time_created, m.data, s.directory, s.parent_id, p.worktree AS project_worktree"
        : "m.session_id, m.time_created, m.data, s.directory, s.parent_id";
      const fromClause = joinProject
        ? "session_message m LEFT JOIN session_v2 s ON m.session_id = s.id LEFT JOIN project p ON s.project_id = p.id"
        : "session_message m LEFT JOIN session_v2 s ON m.session_id = s.id";
      const sql =
        fromMs !== null
          ? `SELECT ${selectCols} FROM ${fromClause} WHERE m.type = 'assistant' AND m.time_created <= ? AND m.time_created >= ?`
          : `SELECT ${selectCols} FROM ${fromClause} WHERE m.type = 'assistant' AND m.time_created <= ?`;
      rows = (fromMs !== null
        ? db.prepare(sql).all(toMs, fromMs)
        : db.prepare(sql).all(toMs)) as unknown as SqliteRow[];
    } else if (hasV1) {
      requireAssistantRole = true;
      const joinProject = hasProjectWorktree && tableHasColumn(db, "session", "project_id");
      const selectCols = joinProject
        ? "m.session_id, m.time_created, m.data, s.directory, s.parent_id, p.worktree AS project_worktree"
        : "m.session_id, m.time_created, m.data, s.directory, s.parent_id";
      const fromClause = joinProject
        ? "message m LEFT JOIN session s ON m.session_id = s.id LEFT JOIN project p ON s.project_id = p.id"
        : "message m LEFT JOIN session s ON m.session_id = s.id";
      const sql =
        fromMs !== null
          ? `SELECT ${selectCols} FROM ${fromClause} WHERE m.time_created <= ? AND m.time_created >= ?`
          : `SELECT ${selectCols} FROM ${fromClause} WHERE m.time_created <= ?`;
      rows = (fromMs !== null
        ? db.prepare(sql).all(toMs, fromMs)
        : db.prepare(sql).all(toMs)) as unknown as SqliteRow[];
    }

    const events: UsageEvent[] = [];
    for (const row of rows) {
      if (typeof row.time_created !== "number" || !Number.isFinite(row.time_created)) {
        continue;
      }
      const timestampMs = row.time_created;
      if (fromMs !== null && timestampMs < fromMs) continue;
      if (timestampMs > toMs) continue;

      if (typeof row.data !== "string") continue;
      let d: unknown;
      try {
        d = JSON.parse(row.data);
      } catch {
        continue;
      }
      if (!isRecord(d)) continue;
      if (requireAssistantRole && d.role !== "assistant") continue;

      const dTokens = isRecord(d.tokens) ? d.tokens : undefined;
      if (!dTokens) continue;
      const tokens = extractTokens(dTokens);
      if (tokens.input + tokens.output + tokens.cacheRead + tokens.cacheWrite === 0) {
        continue;
      }

      const dModel = isRecord(d.model) ? d.model : undefined;
      const model = nonEmptyStr(dModel?.id) ?? nonEmptyStr(d.modelID) ?? "unknown";
      const provider = nonEmptyStr(dModel?.providerID) ?? nonEmptyStr(d.providerID);
      const dPath = isRecord(d.path) ? d.path : undefined;
      const rawProjectWorktree = nonEmptyStr(row.project_worktree);
      const projectWorktree =
        rawProjectWorktree && rawProjectWorktree !== "/" ? rawProjectWorktree : undefined;
      const cwd =
        projectWorktree ??
        nonEmptyStr(row.directory) ??
        nonEmptyStr(dPath?.root) ??
        nonEmptyStr(dPath?.cwd);
      const sessionId =
        nonEmptyStr(row.session_id) ??
        nonEmptyStr(d.sessionID) ??
        nonEmptyStr(d.sessionId) ??
        "unknown";
      const reportedCostUsd = extractReportedCost(d.cost);
      const isSubagent = nonEmptyStr(row.parent_id) !== undefined;

      events.push({
        agent: "opencode",
        sessionId,
        timestampMs,
        model,
        ...(provider !== undefined ? { provider } : {}),
        ...(cwd !== undefined ? { cwd } : {}),
        isSubagent,
        tokens,
        ...(reportedCostUsd !== undefined ? { reportedCostUsd } : {}),
      });
    }

    return events;
  } catch {
    return [];
  } finally {
    try {
      db?.close();
    } catch {
      // ignore close error
    }
  }
}

async function scanOpencodeLegacyJson(
  dataDir: string,
  fromMs: number | null,
  toMs: number,
): Promise<UsageEvent[]> {
  const messageDir = join(dataDir, "storage", "message");
  const files = await collectJsonFiles(messageDir, fromMs);
  const events: UsageEvent[] = [];

  for (const file of files) {
    let raw: string;
    try {
      raw = await readFile(file, "utf8");
    } catch {
      continue;
    }

    let d: unknown;
    try {
      d = JSON.parse(raw);
    } catch {
      continue;
    }
    if (!isRecord(d)) continue;
    if (d.role !== "assistant") continue;
    if (!isRecord(d.tokens)) continue;

    const dTime = isRecord(d.time) ? d.time : undefined;
    const rawCreated = dTime?.created;
    const timestampMs =
      typeof rawCreated === "number" ? rawCreated : Date.parse(String(rawCreated ?? ""));
    if (!Number.isFinite(timestampMs)) continue;
    if (fromMs !== null && timestampMs < fromMs) continue;
    if (timestampMs > toMs) continue;

    const tokens = extractTokens(d.tokens);
    if (tokens.input + tokens.output + tokens.cacheRead + tokens.cacheWrite === 0) {
      continue;
    }

    const sessionId =
      nonEmptyStr(d.sessionID) ?? nonEmptyStr(d.sessionId) ?? basename(dirname(file));
    const dModel = isRecord(d.model) ? d.model : undefined;
    const model = nonEmptyStr(d.modelID) ?? nonEmptyStr(dModel?.id) ?? "unknown";
    const provider = nonEmptyStr(d.providerID) ?? nonEmptyStr(dModel?.providerID);
    const dPath = isRecord(d.path) ? d.path : undefined;
    const cwd = nonEmptyStr(dPath?.cwd) ?? nonEmptyStr(dPath?.root);
    const reportedCostUsd = extractReportedCost(d.cost);

    events.push({
      agent: "opencode",
      sessionId,
      timestampMs,
      model,
      ...(provider !== undefined ? { provider } : {}),
      ...(cwd !== undefined ? { cwd } : {}),
      isSubagent: false,
      tokens,
      ...(reportedCostUsd !== undefined ? { reportedCostUsd } : {}),
    });
  }

  return events;
}

export async function scanOpencode(options: OpencodeScanOptions): Promise<UsageEvent[]> {
  const { homeDir, env, fromMs, toMs } = options;
  const xdgDataHome = nonEmptyStr(env.XDG_DATA_HOME);
  const dataDir = join(xdgDataHome ?? join(homeDir, ".local", "share"), "opencode");
  const dbPath = join(dataDir, "opencode.db");

  let dbExists = false;
  try {
    dbExists = (await stat(dbPath)).isFile();
  } catch {
    dbExists = false;
  }

  if (dbExists) {
    return scanOpencodeSqlite(dbPath, fromMs, toMs);
  }

  return scanOpencodeLegacyJson(dataDir, fromMs, toMs);
}
