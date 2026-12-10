import { homedir } from "node:os";
import { type AgentId, ALL_AGENTS, type UsageEvent } from "../types.js";
import { scanClaude } from "./claude.js";
import { scanCodex } from "./codex.js";
import { scanGemini } from "./gemini.js";
import { scanOpencode } from "./opencode.js";

export interface ScanOptions {
  /** Override home directory (for tests). Defaults to env.HOME ?? os.homedir(). */
  homeDir?: string;
  /** Process env (for CLAUDE_CONFIG_DIR, CODEX_HOME, XDG_DATA_HOME, HOME). */
  env?: NodeJS.ProcessEnv;
  /** Filter to specific agents. Defaults to ALL_AGENTS. */
  agents?: readonly AgentId[];
  /** Include events with timestampMs >= fromMs (null = all time). */
  fromMs: number | null;
  /** Include events with timestampMs <= toMs. */
  toMs: number;
}

export interface ScanResult {
  events: UsageEvent[];
  scannedAgents: AgentId[];
}

function nonEmptyStr(v: unknown): string | undefined {
  return typeof v === "string" && v.trim().length > 0 ? v.trim() : undefined;
}

export async function scanLocalAgents(options: ScanOptions): Promise<ScanResult> {
  const env = options.env ?? (options.homeDir !== undefined ? {} : process.env);
  const homeDir = nonEmptyStr(options.homeDir) ?? nonEmptyStr(env.HOME) ?? homedir();
  const scannedAgents: AgentId[] = options.agents ? [...options.agents] : [...ALL_AGENTS];

  const perAgent = await Promise.all(
    scannedAgents.map((agent) => {
      switch (agent) {
        case "claude-code":
          return scanClaude({ homeDir, env, fromMs: options.fromMs, toMs: options.toMs });
        case "codex":
          return scanCodex({ homeDir, env, fromMs: options.fromMs, toMs: options.toMs });
        case "gemini-cli":
          return scanGemini({ homeDir, fromMs: options.fromMs, toMs: options.toMs });
        case "opencode":
          return scanOpencode({ homeDir, env, fromMs: options.fromMs, toMs: options.toMs });
        default: {
          const _exhaustive: never = agent;
          return _exhaustive;
        }
      }
    }),
  );

  return {
    events: perAgent.flat(),
    scannedAgents,
  };
}
