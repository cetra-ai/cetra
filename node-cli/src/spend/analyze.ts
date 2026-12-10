import { createRepoResolver } from "./parsers/repo.js";
import { lookupUnitPrices, priceUsage } from "./prices.js";
import type {
  AgentId,
  BucketSummary,
  CacheTtlDrop,
  DailyBucket,
  PricedEvent,
  SessionBurn,
  SpendReport,
  TokenUsage,
  UsageEvent,
} from "./types.js";

export interface AnalyzeOptions {
  windowLabel: string;
  fromMs: number | null;
  toMs: number;
  scannedAgents: AgentId[];
  /** Case-insensitive exact match on resolved repo name. */
  repoFilter?: string;
  /** When true, replace repo names with repo-1, repo-2, ... sorted by descending spend. */
  anonymize?: boolean;
  /** Optional custom repo resolver (for tests). */
  resolveRepo?: (cwd?: string) => string;
}

interface MutableTokens {
  input: number;
  output: number;
  cacheRead: number;
  cacheWrite: number;
  cacheWrite1h: number;
}

interface MutableBucket {
  key: string;
  costUsd: number;
  turns: number;
  unpricedTurns: number;
  sessions: Set<string>;
  tokens: MutableTokens;
}

interface ResolvedEvent {
  priced: PricedEvent;
  repo: string;
  sessionKey: string;
}

const MS_PER_DAY = 86_400_000;
const MAX_DENSE_DAILY_DAYS = 60;
const CACHE_TTL_5M_GAP_MS = 5 * 60_000;
const CACHE_TTL_1H_GAP_MS = 60 * 60_000;
const CACHE_TTL_MIN_REBUILD_TOKENS = 10_000;

function emptyTokens(): MutableTokens {
  return { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, cacheWrite1h: 0 };
}

function addTokens(acc: MutableTokens, t: TokenUsage): void {
  acc.input += t.input;
  acc.output += t.output;
  acc.cacheRead += t.cacheRead;
  acc.cacheWrite += t.cacheWrite;
  acc.cacheWrite1h += t.cacheWrite1h ?? 0;
}

function finalizeTokens(acc: MutableTokens): TokenUsage {
  const out: TokenUsage = {
    input: acc.input,
    output: acc.output,
    cacheRead: acc.cacheRead,
    cacheWrite: acc.cacheWrite,
  };
  if (acc.cacheWrite1h > 0) {
    out.cacheWrite1h = acc.cacheWrite1h;
  }
  return out;
}

function cmpAscii(a: string, b: string): number {
  return a < b ? -1 : a > b ? 1 : 0;
}

function recordBucket(map: Map<string, MutableBucket>, key: string, item: ResolvedEvent): void {
  let bucket = map.get(key);
  if (!bucket) {
    bucket = {
      key,
      costUsd: 0,
      turns: 0,
      unpricedTurns: 0,
      sessions: new Set(),
      tokens: emptyTokens(),
    };
    map.set(key, bucket);
  }
  bucket.costUsd += item.priced.costUsd;
  bucket.turns += 1;
  if (!item.priced.priced) {
    bucket.unpricedTurns += 1;
  }
  bucket.sessions.add(item.sessionKey);
  addTokens(bucket.tokens, item.priced.tokens);
}

function finalizeBuckets(map: Map<string, MutableBucket>): BucketSummary[] {
  const list: BucketSummary[] = [];
  for (const b of map.values()) {
    list.push({
      key: b.key,
      costUsd: b.costUsd,
      turns: b.turns,
      ...(b.unpricedTurns > 0 ? { unpricedTurns: b.unpricedTurns } : {}),
      sessions: b.sessions.size,
      tokens: finalizeTokens(b.tokens),
    });
  }
  list.sort((a, b) => b.costUsd - a.costUsd || b.turns - a.turns || cmpAscii(a.key, b.key));
  return list;
}

function utcDateString(ms: number): string {
  return new Date(ms).toISOString().slice(0, 10);
}

function utcDayMidnightMs(ms: number): number {
  const d = new Date(ms);
  return Date.UTC(d.getUTCFullYear(), d.getUTCMonth(), d.getUTCDate());
}

function buildDaily(items: ResolvedEvent[], fromMs: number | null, toMs: number): DailyBucket[] {
  const byDate = new Map<string, { costUsd: number; turns: number }>();
  for (const item of items) {
    const date = utcDateString(item.priced.timestampMs);
    const cur = byDate.get(date);
    if (cur) {
      cur.costUsd += item.priced.costUsd;
      cur.turns += 1;
    } else {
      byDate.set(date, { costUsd: item.priced.costUsd, turns: 1 });
    }
  }

  if (
    fromMs !== null &&
    Number.isFinite(fromMs) &&
    Number.isFinite(toMs) &&
    toMs >= fromMs &&
    Math.ceil((toMs - fromMs) / MS_PER_DAY) <= MAX_DENSE_DAILY_DAYS
  ) {
    const startDay = utcDayMidnightMs(fromMs);
    const endDay = utcDayMidnightMs(toMs);
    const dense: DailyBucket[] = [];
    for (let day = startDay; day <= endDay; day += MS_PER_DAY) {
      const date = utcDateString(day);
      const bucket = byDate.get(date);
      dense.push({
        date,
        costUsd: bucket?.costUsd ?? 0,
        turns: bucket?.turns ?? 0,
      });
    }
    return dense;
  }

  const sparse: DailyBucket[] = [];
  for (const [date, bucket] of byDate.entries()) {
    sparse.push({ date, costUsd: bucket.costUsd, turns: bucket.turns });
  }
  sparse.sort((a, b) => cmpAscii(a.date, b.date));
  return sparse;
}

function isCacheTtlCandidate(event: PricedEvent): boolean {
  return event.agent === "claude-code" || event.provider?.toLowerCase() === "anthropic";
}

function pickTopModel(events: ResolvedEvent[]): string {
  const stats = new Map<string, { costUsd: number; turns: number }>();
  for (const { priced } of events) {
    const cur = stats.get(priced.model);
    if (cur) {
      cur.costUsd += priced.costUsd;
      cur.turns += 1;
    } else {
      stats.set(priced.model, { costUsd: priced.costUsd, turns: 1 });
    }
  }
  let bestModel = "unknown";
  let bestCost = -1;
  let bestTurns = -1;
  for (const [model, s] of stats.entries()) {
    if (
      s.costUsd > bestCost ||
      (s.costUsd === bestCost && s.turns > bestTurns) ||
      (s.costUsd === bestCost && s.turns === bestTurns && cmpAscii(model, bestModel) < 0)
    ) {
      bestModel = model;
      bestCost = s.costUsd;
      bestTurns = s.turns;
    }
  }
  return bestModel;
}

export function analyzeSpend(events: UsageEvent[], options: AnalyzeOptions): SpendReport {
  const resolveRepo = options.resolveRepo ?? createRepoResolver();
  const filterLower = options.repoFilter?.toLowerCase();

  const items: ResolvedEvent[] = [];
  for (const event of events) {
    const repo = resolveRepo(event.cwd);
    if (filterLower !== undefined && repo.toLowerCase() !== filterLower) {
      continue;
    }
    const priced = priceUsage(event);
    items.push({
      priced,
      repo,
      sessionKey: `${priced.agent}\0${priced.sessionId}`,
    });
  }

  let totalCostUsd = 0;
  let totalUncachedUsd = 0;
  let totalUnpricedTurns = 0;
  let subagentCostUsd = 0;
  let subagentTurns = 0;
  let maxContextTokens = 0;
  let turnsOver200k = 0;
  const totalTokensAcc = emptyTokens();
  const sessionGroups = new Map<string, ResolvedEvent[]>();
  const agentMap = new Map<string, MutableBucket>();
  const repoMap = new Map<string, MutableBucket>();
  const modelMap = new Map<string, MutableBucket>();
  const unpricedSet = new Set<string>();

  for (const item of items) {
    const { priced, repo, sessionKey } = item;
    totalCostUsd += priced.costUsd;
    if (!priced.priced) {
      totalUnpricedTurns += 1;
    }
    const turnInput = priced.tokens.input + priced.tokens.cacheRead + priced.tokens.cacheWrite;
    if (turnInput > maxContextTokens) {
      maxContextTokens = turnInput;
    }
    if (turnInput > 200_000) {
      turnsOver200k += 1;
    }
    if (priced.priced) {
      let cacheDeltaUsd = 0;
      if (priced.tokens.cacheRead > 0 || priced.tokens.cacheWrite > 0) {
        const unit = lookupUnitPrices(priced.model, priced.provider, priced.timestampMs, turnInput);
        if (unit) {
          const w1h = Math.min(priced.tokens.cacheWrite, priced.tokens.cacheWrite1h ?? 0);
          const w5m = priced.tokens.cacheWrite - w1h;
          const rate1h = unit.input > 0 ? unit.input * 2 : unit.cacheWrite;
          cacheDeltaUsd =
            (priced.tokens.cacheRead * (unit.input - unit.cacheRead) +
              w5m * (unit.input - unit.cacheWrite) +
              w1h * (unit.input - rate1h)) /
            1_000_000;
        }
      }
      totalUncachedUsd += Math.max(0, priced.costUsd + cacheDeltaUsd);
    }
    if (priced.isSubagent) {
      subagentCostUsd += priced.costUsd;
      subagentTurns += 1;
    }
    addTokens(totalTokensAcc, priced.tokens);

    recordBucket(agentMap, priced.agent, item);
    recordBucket(repoMap, repo, item);
    recordBucket(modelMap, priced.model, item);

    let group = sessionGroups.get(sessionKey);
    if (!group) {
      group = [];
      sessionGroups.set(sessionKey, group);
    }
    group.push(item);

    const tokSum =
      priced.tokens.input +
      priced.tokens.output +
      priced.tokens.cacheRead +
      priced.tokens.cacheWrite;
    if (!priced.priced && tokSum > 0) {
      unpricedSet.add(priced.model);
    }
  }

  const tokens = finalizeTokens(totalTokensAcc);
  const totalInput = tokens.input + tokens.cacheRead + tokens.cacheWrite;
  const cacheHitRate = totalInput > 0 ? tokens.cacheRead / totalInput : 0;
  const contextRereadRatio =
    totalInput > 0 ? (tokens.cacheRead + tokens.cacheWrite) / totalInput : 0;
  const subagentShare = totalCostUsd > 0 ? subagentCostUsd / totalCostUsd : 0;

  const byAgent = finalizeBuckets(agentMap);
  let byRepo = finalizeBuckets(repoMap);
  const byModel = finalizeBuckets(modelMap);
  const daily = buildDaily(items, options.fromMs, options.toMs);

  const allDrops: CacheTtlDrop[] = [];
  const allSessions: SessionBurn[] = [];

  for (const group of sessionGroups.values()) {
    group.sort((a, b) => a.priced.timestampMs - b.priced.timestampMs);

    const first = group[0];
    if (!first) continue;

    let sessionRepo = "(unknown)";
    let sessionCostUsd = 0;
    let subagentTurns = 0;
    let sessionSubagentCostUsd = 0;

    for (const item of group) {
      if (sessionRepo === "(unknown)" && item.repo !== "(unknown)") {
        sessionRepo = item.repo;
      }
      sessionCostUsd += item.priced.costUsd;
      if (item.priced.isSubagent) {
        subagentTurns += 1;
        sessionSubagentCostUsd += item.priced.costUsd;
      }
    }

    allSessions.push({
      sessionId: first.priced.sessionId,
      agent: first.priced.agent,
      repo: sessionRepo,
      costUsd: sessionCostUsd,
      shareOfTotal: totalCostUsd > 0 ? sessionCostUsd / totalCostUsd : 0,
      turns: group.length,
      subagentTurns,
      subagentCostUsd: sessionSubagentCostUsd,
      topModel: pickTopModel(group),
    });

    const mainTurns = group.filter((item) => !item.priced.isSubagent);
    for (let i = 1; i < mainTurns.length; i++) {
      const prev = mainTurns[i - 1]?.priced;
      const currItem = mainTurns[i];
      if (!prev || !currItem) continue;
      const curr = currItem.priced;

      if (!isCacheTtlCandidate(curr)) continue;

      const gapMs = curr.timestampMs - prev.timestampMs;
      const w1h = Math.min(curr.tokens.cacheWrite, curr.tokens.cacheWrite1h ?? 0);
      const w5m = curr.tokens.cacheWrite - w1h;

      const is1hDrop = w1h >= CACHE_TTL_MIN_REBUILD_TOKENS && gapMs > CACHE_TTL_1H_GAP_MS;
      const is5mDrop =
        !is1hDrop && w5m >= CACHE_TTL_MIN_REBUILD_TOKENS && gapMs > CACHE_TTL_5M_GAP_MS;
      if (!is1hDrop && !is5mDrop) continue;

      const currTotalInput = curr.tokens.input + curr.tokens.cacheRead + curr.tokens.cacheWrite;
      const unit = lookupUnitPrices(curr.model, curr.provider, curr.timestampMs, currTotalInput);
      if (unit === undefined) continue;

      if (is1hDrop) {
        const rate1h = unit.input > 0 ? unit.input * 2 : unit.cacheWrite;
        if (rate1h > unit.cacheRead) {
          allDrops.push({
            sessionId: curr.sessionId,
            agent: curr.agent,
            repo: currItem.repo,
            gapMinutes: Math.round(gapMs / 60_000),
            rebuiltTokens: w1h,
            estimatedExtraUsd: (w1h * (rate1h - unit.cacheRead)) / 1_000_000,
          });
        }
      } else if (unit.cacheWrite > unit.cacheRead) {
        allDrops.push({
          sessionId: curr.sessionId,
          agent: curr.agent,
          repo: currItem.repo,
          gapMinutes: Math.round(gapMs / 60_000),
          rebuiltTokens: w5m,
          estimatedExtraUsd: (w5m * (unit.cacheWrite - unit.cacheRead)) / 1_000_000,
        });
      }
    }
  }

  let cacheTtlExtraUsd = 0;
  for (const drop of allDrops) {
    cacheTtlExtraUsd += drop.estimatedExtraUsd;
  }
  allDrops.sort(
    (a, b) => b.estimatedExtraUsd - a.estimatedExtraUsd || b.rebuiltTokens - a.rebuiltTokens,
  );
  let topCacheTtlDrops = allDrops.slice(0, 3);

  allSessions.sort(
    (a, b) =>
      b.costUsd - a.costUsd ||
      b.turns - a.turns ||
      cmpAscii(a.sessionId, b.sessionId) ||
      cmpAscii(a.agent, b.agent),
  );
  let topSessions = allSessions.slice(0, 3);

  if (options.anonymize) {
    const anonMap = new Map<string, string>();
    let idx = 1;
    for (const bucket of byRepo) {
      if (bucket.key !== "(unknown)") {
        anonMap.set(bucket.key, `repo-${idx++}`);
      }
    }
    const mapRepo = (repo: string): string => anonMap.get(repo) ?? repo;
    byRepo = byRepo.map((b) => ({ ...b, key: mapRepo(b.key) }));
    topSessions = topSessions.map((s) => ({ ...s, repo: mapRepo(s.repo) }));
    topCacheTtlDrops = topCacheTtlDrops.map((d) => ({ ...d, repo: mapRepo(d.repo) }));
  }

  const unpricedModels = Array.from(unpricedSet).sort(cmpAscii);
  const cacheSavingsUsd = totalUncachedUsd - totalCostUsd;
  const cacheSavingsShare = totalUncachedUsd > 0 ? cacheSavingsUsd / totalUncachedUsd : 0;
  const subagentTurnShare = items.length > 0 ? subagentTurns / items.length : 0;
  const avgContextTokens = items.length > 0 ? Math.round(totalInput / items.length) : 0;
  const inputOutputRatio = tokens.output > 0 ? totalInput / tokens.output : 0;

  return {
    windowLabel: options.windowLabel,
    fromMs: options.fromMs,
    toMs: options.toMs,
    totalCostUsd,
    uncachedCostUsd: totalUncachedUsd,
    cacheSavingsUsd,
    cacheSavingsShare,
    totalTurns: items.length,
    ...(totalUnpricedTurns > 0 ? { unpricedTurns: totalUnpricedTurns } : {}),
    totalSessions: sessionGroups.size,
    tokens,
    cacheHitRate,
    daily,
    byAgent,
    byRepo,
    byModel,
    waste: {
      cacheTtlDropsCount: allDrops.length,
      cacheTtlExtraUsd,
      topCacheTtlDrops,
      topSessions,
      subagentCostUsd,
      subagentShare,
      subagentTurns,
      subagentTurnShare,
      avgContextTokens,
      maxContextTokens,
      turnsOver200k,
      inputOutputRatio,
      contextRereadRatio,
      unpricedModels,
    },
    scannedAgents: [...options.scannedAgents],
    ...(options.repoFilter !== undefined ? { filters: { repo: options.repoFilter } } : {}),
  };
}
