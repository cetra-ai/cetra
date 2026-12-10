import type { Dirent } from "node:fs";
import { open, readdir, realpath, stat } from "node:fs/promises";
import { basename, join, resolve } from "node:path";
import type { UsageEvent } from "../types.js";

export interface CodexScanOptions {
  homeDir: string;
  env: NodeJS.ProcessEnv;
  fromMs: number | null;
  toMs: number;
}

interface TotalSnapshot {
  input: number;
  cachedInput: number;
  cacheWrite: number;
  output: number;
  total: number;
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

function isSubagentSource(source: unknown): boolean {
  if (typeof source === "string") {
    const s = source.trim().toLowerCase();
    return s === "subagent" || s === "fork";
  }
  if (isRecord(source)) {
    return Object.hasOwn(source, "subagent") || Object.hasOwn(source, "fork");
  }
  return false;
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

export async function scanCodex(options: CodexScanOptions): Promise<UsageEvent[]> {
  const { homeDir, env, fromMs, toMs } = options;
  const codexHome = nonEmptyStr(env.CODEX_HOME);
  const dirs = await dedupeDirs([
    codexHome ? join(codexHome, "sessions") : undefined,
    join(homeDir, ".codex", "sessions"),
  ]);

  const files = await collectJsonlFiles(dirs, fromMs);
  const events: UsageEvent[] = [];

  for (const file of files) {
    let sessionId = basename(file, ".jsonl");
    let cwd: string | undefined;
    let model = "unknown";
    let provider = "openai";
    let isSubagent = false;
    let prevTotal: TotalSnapshot | null = null;

    let fh: Awaited<ReturnType<typeof open>> | undefined;
    try {
      fh = await open(file, "r");
      for await (const line of fh.readLines({ encoding: "utf8" })) {
        const trimmed = line.trim();
        if (trimmed.length === 0) continue;

        let parsed: unknown;
        try {
          parsed = JSON.parse(trimmed);
        } catch {
          continue;
        }
        if (!isRecord(parsed)) continue;

        const payload = parsed.payload;
        if (!isRecord(payload)) continue;

        if (parsed.type === "session_meta") {
          sessionId = nonEmptyStr(payload.id) ?? nonEmptyStr(payload.session_id) ?? sessionId;
          cwd = nonEmptyStr(payload.cwd) ?? cwd;
          provider = nonEmptyStr(payload.model_provider) ?? provider;
          if (isSubagentSource(payload.source)) {
            isSubagent = true;
          }
          continue;
        }

        if (parsed.type === "turn_context") {
          cwd = nonEmptyStr(payload.cwd) ?? cwd;
          model = nonEmptyStr(payload.model) ?? model;
          continue;
        }

        if (
          parsed.type === "event_msg" &&
          payload.type === "token_count" &&
          isRecord(payload.info)
        ) {
          const info = payload.info;
          const tot = isRecord(info.total_token_usage) ? info.total_token_usage : undefined;
          const last = isRecord(info.last_token_usage) ? info.last_token_usage : undefined;

          let dIn = 0;
          let dCached = 0;
          let dWrite = 0;
          let dOut = 0;

          if (tot) {
            const cur: TotalSnapshot = {
              input: nonNeg(tot.input_tokens),
              cachedInput: nonNeg(tot.cached_input_tokens),
              cacheWrite: nonNeg(tot.cache_write_input_tokens),
              output: nonNeg(tot.output_tokens),
              total: nonNeg(tot.total_tokens),
            };
            if (
              prevTotal &&
              cur.total === prevTotal.total &&
              cur.input === prevTotal.input &&
              cur.output === prevTotal.output
            ) {
              continue;
            }
            if (
              prevTotal &&
              cur.total >= prevTotal.total &&
              cur.input >= prevTotal.input &&
              cur.output >= prevTotal.output
            ) {
              dIn = Math.max(0, cur.input - prevTotal.input);
              dCached = Math.max(0, cur.cachedInput - prevTotal.cachedInput);
              dWrite = Math.max(0, cur.cacheWrite - prevTotal.cacheWrite);
              dOut = Math.max(0, cur.output - prevTotal.output);
            } else if (last) {
              dIn = nonNeg(last.input_tokens);
              dCached = nonNeg(last.cached_input_tokens);
              dWrite = nonNeg(last.cache_write_input_tokens);
              dOut = nonNeg(last.output_tokens);
            } else {
              dIn = cur.input;
              dCached = cur.cachedInput;
              dWrite = cur.cacheWrite;
              dOut = cur.output;
            }
            prevTotal = cur;
          } else if (last) {
            dIn = nonNeg(last.input_tokens);
            dCached = nonNeg(last.cached_input_tokens);
            dWrite = nonNeg(last.cache_write_input_tokens);
            dOut = nonNeg(last.output_tokens);
          } else {
            continue;
          }

          const rawTs = parsed.timestamp;
          const timestampMs = typeof rawTs === "number" ? rawTs : Date.parse(String(rawTs ?? ""));
          if (!Number.isFinite(timestampMs)) continue;
          if (fromMs !== null && timestampMs < fromMs) continue;
          if (timestampMs > toMs) continue;

          const input = Math.max(0, dIn - dCached);
          const cacheRead = Math.max(0, dCached);
          const cacheWrite = Math.max(0, dWrite);
          const output = Math.max(0, dOut);

          if (input + output + cacheRead + cacheWrite === 0) continue;

          events.push({
            agent: "codex",
            sessionId,
            timestampMs,
            model,
            provider,
            ...(cwd !== undefined ? { cwd } : {}),
            isSubagent,
            tokens: { input, output, cacheRead, cacheWrite },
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
  }

  return events;
}
