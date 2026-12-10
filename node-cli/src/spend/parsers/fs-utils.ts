import type { Dirent } from "node:fs";
import { open, readdir, readFile, realpath, stat } from "node:fs/promises";
import { join, resolve } from "node:path";

export interface SqliteStatementLike {
  all(...params: unknown[]): unknown[];
}

export interface SqliteDbLike {
  prepare(sql: string): SqliteStatementLike;
  close(): void;
}

export function isRecord(v: unknown): v is Record<string, unknown> {
  return typeof v === "object" && v !== null && !Array.isArray(v);
}

export function nonNeg(v: unknown): number {
  return typeof v === "number" && Number.isFinite(v) && v > 0 ? v : 0;
}

export function nonEmptyStr(v: unknown): string | undefined {
  return typeof v === "string" && v.trim().length > 0 ? v.trim() : undefined;
}

export function extractReportedCost(cost: unknown): number | undefined {
  return typeof cost === "number" && Number.isFinite(cost) && cost > 0 ? cost : undefined;
}

function numericTimestampMs(n: number): number | undefined {
  if (!Number.isFinite(n) || n <= 0) return undefined;
  return n < 1e11 ? Math.round(n * 1000) : n;
}

export function parseTimestampMs(raw: unknown): number | undefined {
  if (typeof raw === "number") {
    return numericTimestampMs(raw);
  }
  if (typeof raw !== "string") return undefined;
  const s = raw.trim();
  if (s.length === 0) return undefined;
  if (/^\d+(?:\.\d+)?$/.test(s)) {
    return numericTimestampMs(Number(s));
  }
  if (/^\d{4}-\d{2}-\d{2} \d{2}:\d{2}:\d{2}(?:\.\d+)?$/.test(s)) {
    const ms = Date.parse(`${s.replace(" ", "T")}Z`);
    return Number.isFinite(ms) ? ms : undefined;
  }
  const ms = Date.parse(s);
  return Number.isFinite(ms) ? ms : undefined;
}

export async function dedupeDirs(dirs: (string | undefined)[]): Promise<string[]> {
  const seen = new Set<string>();
  const out: string[] = [];
  for (const dir of dirs) {
    if (!dir) continue;
    let resolved: string;
    try {
      resolved = await realpath(dir);
    } catch {
      resolved = resolve(dir);
    }
    if (!seen.has(resolved)) {
      seen.add(resolved);
      out.push(resolved);
    }
  }
  return out;
}

export async function collectFiles(
  rootDirs: string[],
  predicate: (fileName: string) => boolean,
  fromMs: number | null,
): Promise<string[]> {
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
          } else if (st.isFile() && predicate(entry.name)) {
            if (fromMs === null || st.mtimeMs >= fromMs) {
              files.push(fullPath);
            }
          }
        } catch {
          // broken symlink or EACCES
        }
      } else if (entry.isFile() && predicate(entry.name)) {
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

  for (const dir of rootDirs) {
    await walk(dir);
  }
  return files;
}

const FAST_LINE_READ_MAX_BYTES = 32 * 1024 * 1024;

export async function forEachLine(filePath: string, onLine: (line: string) => void): Promise<void> {
  let fh: Awaited<ReturnType<typeof open>> | undefined;
  try {
    const st = await stat(filePath);
    if (!st.isFile()) return;
    if (st.size <= FAST_LINE_READ_MAX_BYTES) {
      const content = await readFile(filePath, "utf8");
      let start = 0;
      while (start < content.length) {
        const nl = content.indexOf("\n", start);
        if (nl === -1) {
          const line = content.endsWith("\r") ? content.slice(start, -1) : content.slice(start);
          onLine(line);
          break;
        }
        const end = nl > start && content.charCodeAt(nl - 1) === 13 ? nl - 1 : nl;
        onLine(content.slice(start, end));
        start = nl + 1;
      }
      return;
    }

    fh = await open(filePath, "r");
    for await (const line of fh.readLines({ encoding: "utf8" })) {
      onLine(line);
    }
  } catch {
    // unreadable file or stream error
  } finally {
    if (fh) {
      try {
        await fh.close();
      } catch {
        // ignore close error
      }
    }
  }
}

export async function openReadOnlySqlite(dbPath: string): Promise<SqliteDbLike | null> {
  try {
    const st = await stat(dbPath);
    if (!st.isFile()) return null;
  } catch {
    return null;
  }

  try {
    const sqlite = await import("node:sqlite");
    return new sqlite.DatabaseSync(dbPath, { readOnly: true }) as unknown as SqliteDbLike;
  } catch {
    return null;
  }
}
