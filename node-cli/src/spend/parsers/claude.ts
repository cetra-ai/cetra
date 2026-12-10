import type { Dirent } from "node:fs";
import { open, readdir, realpath, stat } from "node:fs/promises";
import { basename, join, resolve } from "node:path";
import type { UsageEvent } from "../types.js";

export interface ClaudeScanOptions {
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

async function dedupeDirs(dirs: (string | undefined)[]): Promise<string[]> {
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

async function collectJsonlFiles(rootDirs: string[], fromMs: number | null): Promise<string[]> {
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
          } else if (st.isFile() && entry.name.endsWith(".jsonl")) {
            if (fromMs === null || st.mtimeMs >= fromMs) {
              files.push(fullPath);
            }
          }
        } catch {
          // broken symlink or EACCES
        }
      } else if (entry.isFile() && entry.name.endsWith(".jsonl")) {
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

export async function scanClaude(options: ClaudeScanOptions): Promise<UsageEvent[]> {
  const { homeDir, env, fromMs, toMs } = options;
  const claudeConfigDir = nonEmptyStr(env.CLAUDE_CONFIG_DIR);
  const dirs = await dedupeDirs([
    claudeConfigDir ? join(claudeConfigDir, "projects") : undefined,
    join(homeDir, ".claude", "projects"),
    join(homeDir, ".config", "claude", "projects"),
  ]);

  const files = await collectJsonlFiles(dirs, fromMs);
  const events: UsageEvent[] = [];

  for (const file of files) {
    const dedup = new Map<string, UsageEvent>();
    let lineNo = 0;

    let fh: Awaited<ReturnType<typeof open>> | undefined;
    try {
      fh = await open(file, "r");
      for await (const line of fh.readLines({ encoding: "utf8" })) {
        lineNo += 1;
        const trimmed = line.trim();
        if (trimmed.length === 0) continue;

        let parsed: unknown;
        try {
          parsed = JSON.parse(trimmed);
        } catch {
          continue;
        }
        if (!isRecord(parsed)) continue;
        if (parsed.type !== "assistant") continue;
        if (parsed.isApiErrorMessage === true) continue;

        const msg = parsed.message;
        if (!isRecord(msg)) continue;
        const usage = msg.usage;
        if (!isRecord(usage)) continue;

        const model = nonEmptyStr(msg.model);
        if (!model || model === "<synthetic>") continue;

        const rawTs = parsed.timestamp;
        const timestampMs = typeof rawTs === "number" ? rawTs : Date.parse(String(rawTs ?? ""));
        if (!Number.isFinite(timestampMs)) continue;

        const input = nonNeg(usage.input_tokens);
        const output = nonNeg(usage.output_tokens);
        const cacheRead = nonNeg(usage.cache_read_input_tokens);
        const cacheCreation = isRecord(usage.cache_creation) ? usage.cache_creation : undefined;
        const cacheWrite5m = nonNeg(cacheCreation?.ephemeral_5m_input_tokens);
        const cacheWrite1hRaw = nonNeg(cacheCreation?.ephemeral_1h_input_tokens);
        const cacheWrite = Math.max(
          nonNeg(usage.cache_creation_input_tokens),
          cacheWrite5m + cacheWrite1hRaw,
        );
        const cacheWrite1h =
          cacheWrite1hRaw > 0 ? Math.min(cacheWrite, cacheWrite1hRaw) : undefined;

        const reqId = nonEmptyStr(parsed.requestId);
        const msgId = nonEmptyStr(msg.id);
        const key = reqId && msgId ? `${reqId}:${msgId}` : (msgId ?? `${file}:${lineNo}`);

        const prev = dedup.get(key);
        if (!prev || output >= prev.tokens.output) {
          const sessionId =
            nonEmptyStr(parsed.sessionId) ??
            nonEmptyStr(parsed.session_id) ??
            basename(file, ".jsonl");
          const cwd = nonEmptyStr(parsed.cwd);
          dedup.set(key, {
            agent: "claude-code",
            sessionId,
            timestampMs,
            model,
            provider: "anthropic",
            ...(cwd !== undefined ? { cwd } : {}),
            isSubagent: parsed.isSidechain === true,
            tokens: {
              input,
              output,
              cacheRead,
              cacheWrite,
              ...(cacheWrite1h !== undefined ? { cacheWrite1h } : {}),
            },
          });
        }
      }
    } catch {
      // unreadable file or stream error
    } finally {
      if (fh) {
        await fh.close().catch(() => {});
      }
    }

    for (const ev of dedup.values()) {
      if (fromMs !== null && ev.timestampMs < fromMs) continue;
      if (ev.timestampMs > toMs) continue;
      if (ev.tokens.input + ev.tokens.output + ev.tokens.cacheRead + ev.tokens.cacheWrite === 0) {
        continue;
      }
      events.push(ev);
    }
  }

  return events;
}
