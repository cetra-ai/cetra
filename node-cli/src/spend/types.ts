export type AgentId =
  | "claude-code"
  | "codex"
  | "gemini-cli"
  | "opencode"
  | "antigravity"
  | "pi"
  | "oh-my-pi"
  | "openclaw"
  | "qwen-code"
  | "cline"
  | "roo-code"
  | "kilo-code"
  | "copilot"
  | "goose"
  | "kimi"
  | "factory-droid";

export const ALL_AGENTS: readonly AgentId[] = [
  "claude-code",
  "codex",
  "gemini-cli",
  "opencode",
  "antigravity",
  "pi",
  "oh-my-pi",
  "openclaw",
  "qwen-code",
  "cline",
  "roo-code",
  "kilo-code",
  "copilot",
  "goose",
  "kimi",
  "factory-droid",
] as const;

export interface TokenUsage {
  /** Uncached input tokens (never includes cacheRead or cacheWrite). */
  input: number;
  /** Output tokens (includes reasoning/thinking tokens when billed at output rate). */
  output: number;
  /** Prompt cache read tokens. */
  cacheRead: number;
  /** Prompt cache creation / write tokens (total of 5m + 1h when broken down). */
  cacheWrite: number;
  /** Subset of cacheWrite billed at Anthropic 1h ephemeral cache rate (2x input), if known. */
  cacheWrite1h?: number;
}

export interface UsageEvent {
  agent: AgentId;
  sessionId: string;
  /** Epoch milliseconds UTC (must be finite). */
  timestampMs: number;
  /** Raw model identifier from the agent log. */
  model: string;
  /** Optional provider hint (e.g. "anthropic", "openai", "gcp.gemini", "openrouter"). */
  provider?: string;
  /** Working directory from the session log, if present. */
  cwd?: string;
  /** True when the turn belongs to a forked/nested subagent (e.g. Claude isSidechain, OpenCode parent_id). */
  isSubagent: boolean;
  tokens: TokenUsage;
  /** Reported USD cost from the agent log when > 0; overrides table calculation. */
  reportedCostUsd?: number;
}

export interface PricedEvent extends UsageEvent {
  costUsd: number;
  /** True when cost came from reportedCostUsd or a matched price row; false when model was unpriced. */
  priced: boolean;
}

export interface BucketSummary {
  key: string;
  costUsd: number;
  turns: number;
  /** Number of turns in this bucket whose model had no price entry (omitted when 0). */
  unpricedTurns?: number;
  /** Distinct (agent, sessionId) pairs in this bucket. */
  sessions: number;
  tokens: TokenUsage;
}

export interface DailyBucket {
  /** YYYY-MM-DD in UTC. */
  date: string;
  costUsd: number;
  turns: number;
}

export interface CacheTtlDrop {
  sessionId: string;
  agent: AgentId;
  repo: string;
  gapMinutes: number;
  rebuiltTokens: number;
  estimatedExtraUsd: number;
}

export interface SessionBurn {
  sessionId: string;
  agent: AgentId;
  repo: string;
  costUsd: number;
  shareOfTotal: number;
  turns: number;
  subagentTurns: number;
  subagentCostUsd: number;
  topModel: string;
}

export interface WasteFindings {
  /** Number of intra-session main-thread gaps exceeding cache TTL (>5m for 5m writes, >60m for 1h writes) followed by >= 10k rebuilt cache tokens. */
  cacheTtlDropsCount: number;
  /** Estimated extra USD spent rebuilding expired caches (cache write minus cache read). */
  cacheTtlExtraUsd: number;
  topCacheTtlDrops: CacheTtlDrop[];
  /** Top 3 sessions by costUsd. */
  topSessions: SessionBurn[];
  /** Spend attributed to subagent turns. */
  subagentCostUsd: number;
  /** Share of total spend attributed to subagent turns (0..1, or 0 when totalCostUsd === 0). */
  subagentShare: number;
  /** Number of subagent turns. */
  subagentTurns: number;
  /** Share of total turns attributed to subagents (0..1, or 0 when totalTurns === 0). */
  subagentTurnShare: number;
  /** Average total input tokens (input + cacheRead + cacheWrite) per turn. */
  avgContextTokens: number;
  /** Maximum total input tokens on a single turn. */
  maxContextTokens: number;
  /** Number of turns whose total input tokens exceeded 200,000. */
  turnsOver200k: number;
  /** Ratio of total input tokens to output tokens (0 when output === 0). */
  inputOutputRatio: number;
  /** (cacheRead + cacheWrite) / (input + cacheRead + cacheWrite) when > 0, else 0. */
  contextRereadRatio: number;
  /** Sorted distinct model names that had tokens > 0 and no matching price row. */
  unpricedModels: string[];
}

export interface SpendReport {
  windowLabel: string;
  fromMs: number | null;
  toMs: number;
  totalCostUsd: number;
  /** Counterfactual USD spend if all cache reads and cache writes were billed at full input rate. */
  uncachedCostUsd: number;
  /** USD saved by prompt caching (uncachedCostUsd - totalCostUsd). */
  cacheSavingsUsd: number;
  /** Share of uncachedCostUsd saved by prompt caching (0 when uncachedCostUsd === 0). */
  cacheSavingsShare: number;
  totalTurns: number;
  /** Number of turns across the report whose model had no price entry (omitted when 0). */
  unpricedTurns?: number;
  /** Distinct (agent, sessionId) pairs. */
  totalSessions: number;
  tokens: TokenUsage;
  /** cacheRead / (input + cacheRead + cacheWrite) when > 0, else 0. */
  cacheHitRate: number;
  daily: DailyBucket[];
  byAgent: BucketSummary[];
  byRepo: BucketSummary[];
  byModel: BucketSummary[];
  waste: WasteFindings;
  scannedAgents: AgentId[];
  /** Active filters applied when generating this report (omitted when none are set). */
  filters?: {
    repo?: string;
  };
}
