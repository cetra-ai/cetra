import { homedir } from "node:os";
import { type AgentId, ALL_AGENTS, type UsageEvent } from "../types.js";
import { scanAntigravity } from "./antigravity.js";
import { scanClaude } from "./claude.js";
import { scanCline, scanKiloCode, scanRooCode } from "./cline.js";
import { scanCodex } from "./codex.js";
import { scanCopilot } from "./copilot.js";
import { scanDroid } from "./droid.js";
import { nonEmptyStr } from "./fs-utils.js";
import { scanGemini } from "./gemini.js";
import { scanGoose } from "./goose.js";
import { scanKimi } from "./kimi.js";
import { scanOpencode } from "./opencode.js";
import { scanOhMyPi, scanOpenClaw, scanPi } from "./pi.js";
import { scanQwen } from "./qwen.js";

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
        case "antigravity":
          return scanAntigravity({ homeDir, env, fromMs: options.fromMs, toMs: options.toMs });
        case "pi":
          return scanPi({ homeDir, env, fromMs: options.fromMs, toMs: options.toMs });
        case "oh-my-pi":
          return scanOhMyPi({ homeDir, env, fromMs: options.fromMs, toMs: options.toMs });
        case "openclaw":
          return scanOpenClaw({ homeDir, env, fromMs: options.fromMs, toMs: options.toMs });
        case "qwen-code":
          return scanQwen({ homeDir, fromMs: options.fromMs, toMs: options.toMs });
        case "cline":
          return scanCline({ homeDir, env, fromMs: options.fromMs, toMs: options.toMs });
        case "roo-code":
          return scanRooCode({ homeDir, env, fromMs: options.fromMs, toMs: options.toMs });
        case "kilo-code":
          return scanKiloCode({ homeDir, env, fromMs: options.fromMs, toMs: options.toMs });
        case "copilot":
          return scanCopilot({ homeDir, env, fromMs: options.fromMs, toMs: options.toMs });
        case "goose":
          return scanGoose({ homeDir, env, fromMs: options.fromMs, toMs: options.toMs });
        case "kimi":
          return scanKimi({ homeDir, env, fromMs: options.fromMs, toMs: options.toMs });
        case "factory-droid":
          return scanDroid({ homeDir, fromMs: options.fromMs, toMs: options.toMs });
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
