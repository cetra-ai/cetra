import { CONTROL } from "../errors.js";
import { ALL_AGENTS, type BucketSummary, type SpendReport } from "./types.js";

export interface RenderOptions {
  /** Enable ANSI styling. */
  color: boolean;
  /** CLI name shown in header ("cetra-cli spend" or "agentwaste"). */
  cliName: string;
  /** Show the 1-line cetra CTA footer (default true). */
  showCta?: boolean;
}

const MAX_KEY_CHARS = 36;
const REPO_ROW_LIMIT = 8;
const MODEL_ROW_LIMIT = 6;
const SPARK_BARS = ["▁", "▂", "▃", "▄", "▅", "▆", "▇", "█"] as const;
const CTA_TEXT =
  "Team dashboards, repo spend flow & live alerts -> https://cetra.sh/coding-agents/ (or: npx @cetra-ai/cli init)";

function clean(text: string): string {
  return text.replace(CONTROL, "");
}

function charLength(text: string): number {
  return Array.from(text).length;
}

function truncate(text: string, maxChars = MAX_KEY_CHARS): string {
  const points = Array.from(text);
  if (points.length <= maxChars) return text;
  return `${points.slice(0, maxChars - 1).join("")}…`;
}

function sanitizeKey(text: string): string {
  return truncate(clean(text), MAX_KEY_CHARS);
}

function addCommas(intPart: string): string {
  return intPart.replace(/\B(?=(\d{3})+(?!\d))/g, ",");
}

export function fmtInt(n: number): string {
  if (!Number.isFinite(n) || n <= 0) return "0";
  return addCommas(String(Math.round(n)));
}

export function fmtUsd(n: number): string {
  if (!Number.isFinite(n) || n <= 0) return "$0.00";
  if (n < 0.005) return "<$0.01";
  const [whole, frac] = n.toFixed(2).split(".");
  return `$${addCommas(whole ?? "0")}.${frac ?? "00"}`;
}

function fmtRatio(n: number): string {
  if (!Number.isFinite(n) || n <= 0) return "0:1";
  if (n >= 20) return `${fmtInt(n)}:1`;
  return `${n.toFixed(1)}:1`;
}

export function fmtTokens(n: number): string {
  if (!Number.isFinite(n) || n <= 0) return "0";
  if (n >= 1e9) return `${(n / 1e9).toFixed(1)}B`;
  if (n >= 1e6) return `${(n / 1e6).toFixed(1)}M`;
  if (n >= 1e3) return `${(n / 1e3).toFixed(1)}k`;
  return String(Math.round(n));
}

export function fmtPct(n: number): string {
  if (!Number.isFinite(n) || n <= 0) return "0%";
  return `${Math.round(n * 100)}%`;
}

export function sparkline(values: readonly number[]): string {
  if (values.length === 0) return "";
  let max = 0;
  for (const v of values) {
    if (Number.isFinite(v) && v > max) {
      max = v;
    }
  }
  if (max === 0) {
    return "▁".repeat(values.length);
  }
  let out = "";
  for (const v of values) {
    const safe = Number.isFinite(v) && v > 0 ? v : 0;
    const idx = Math.min(7, Math.max(0, Math.round((safe / max) * 7)));
    out += SPARK_BARS[idx] ?? "▁";
  }
  return out;
}

function rollupBuckets(rows: readonly BucketSummary[], limit?: number): BucketSummary[] {
  if (limit === undefined || rows.length <= limit) {
    return rows.map((row) => ({ ...row, key: sanitizeKey(row.key) }));
  }
  const top = rows.slice(0, limit).map((row) => ({ ...row, key: sanitizeKey(row.key) }));
  const rest = rows.slice(limit);

  let costUsd = 0;
  let turns = 0;
  let unpricedTurns = 0;
  let sessions = 0;
  let input = 0;
  let output = 0;
  let cacheRead = 0;
  let cacheWrite = 0;

  for (const row of rest) {
    costUsd += row.costUsd;
    turns += row.turns;
    unpricedTurns += row.unpricedTurns ?? 0;
    sessions += row.sessions;
    input += row.tokens.input;
    output += row.tokens.output;
    cacheRead += row.tokens.cacheRead;
    cacheWrite += row.tokens.cacheWrite;
  }

  top.push({
    key: `(+${rest.length} more)`,
    costUsd,
    turns,
    ...(unpricedTurns > 0 ? { unpricedTurns } : {}),
    sessions,
    tokens: { input, output, cacheRead, cacheWrite },
  });
  return top;
}

function fmtSpend(costUsd: number, turns: number, unpricedTurns = 0): string {
  if (turns > 0 && unpricedTurns >= turns) {
    return "n/a";
  }
  return unpricedTurns > 0 ? `${fmtUsd(costUsd)}+` : fmtUsd(costUsd);
}

function bucketCells(
  row: BucketSummary,
  totalCostUsd: number,
): [string, string, string, string, string] {
  const allUnpriced = row.turns > 0 && (row.unpricedTurns ?? 0) >= row.turns;
  const share = allUnpriced ? "n/a" : totalCostUsd > 0 ? fmtPct(row.costUsd / totalCostUsd) : "0%";
  const totalIn = row.tokens.input + row.tokens.cacheRead + row.tokens.cacheWrite;
  const cacheRate = totalIn > 0 ? row.tokens.cacheRead / totalIn : 0;
  return [
    row.key,
    fmtSpend(row.costUsd, row.turns, row.unpricedTurns),
    share,
    fmtInt(row.turns),
    fmtPct(cacheRate),
  ];
}

function renderTextTable(
  headerName: string,
  rows: readonly BucketSummary[],
  totalCostUsd: number,
  styleHeader?: (line: string) => string,
): string {
  const headers: [string, string, string, string, string] = [
    headerName,
    "Spend",
    "Share",
    "Turns",
    "Cache",
  ];
  const body = rows.map((row) => bucketCells(row, totalCostUsd));
  const widths = [0, 1, 2, 3, 4].map((col) => {
    let w = charLength(headers[col] ?? "");
    for (const cells of body) {
      w = Math.max(w, charLength(cells[col] ?? ""));
    }
    return w;
  });

  const formatRow = (cells: readonly string[]): string =>
    cells
      .map((cell, idx) => {
        const pad = " ".repeat(Math.max(0, (widths[idx] ?? 0) - charLength(cell)));
        return idx === 0 ? cell + pad : pad + cell;
      })
      .join("  ")
      .replace(/ +$/, "");

  const ruleLine = widths.map((w) => "-".repeat(w)).join("  ");
  const headerLine = formatRow(headers);
  const lines = [
    styleHeader ? styleHeader(headerLine) : headerLine,
    ruleLine,
    ...body.map(formatRow),
  ];
  return lines.join("\n");
}

function escapeMdCell(text: string): string {
  return text.replaceAll("|", "\\|");
}

function renderMdTable(
  headerName: string,
  rows: readonly BucketSummary[],
  totalCostUsd: number,
): string {
  const lines = [
    `| ${headerName} | Spend | Share | Turns | Cache |`,
    "| --- | ---: | ---: | ---: | ---: |",
  ];
  for (const row of rows) {
    const [name, spend, share, turns, cache] = bucketCells(row, totalCostUsd);
    lines.push(`| ${escapeMdCell(name)} | ${spend} | ${share} | ${turns} | ${cache} |`);
  }
  return lines.join("\n");
}

interface Stylers {
  bold: (s: string) => string;
  dim: (s: string) => string;
  cyan: (s: string) => string;
  green: (s: string) => string;
  yellow: (s: string) => string;
}

function makeStylers(color: boolean): Stylers {
  if (!color) {
    const id = (s: string) => s;
    return { bold: id, dim: id, cyan: id, green: id, yellow: id };
  }
  return {
    bold: (s) => `\u001b[1m${s}\u001b[0m`,
    dim: (s) => `\u001b[2m${s}\u001b[0m`,
    cyan: (s) => `\u001b[36m${s}\u001b[0m`,
    green: (s) => `\u001b[32m${s}\u001b[0m`,
    yellow: (s) => `\u001b[33m${s}\u001b[0m`,
  };
}

function totalAllTokens(report: SpendReport): number {
  return (
    report.tokens.input + report.tokens.output + report.tokens.cacheRead + report.tokens.cacheWrite
  );
}

function buildWasteLines(report: SpendReport, forMarkdown: boolean): string[] {
  const w = report.waste;
  const lines: string[] = [];
  const label = (text: string): string => (forMarkdown ? `**${text}**` : text);

  if (w.cacheTtlDropsCount > 0) {
    const topDrop = w.topCacheTtlDrops[0];
    const topHint = topDrop
      ? ` (top: ${sanitizeKey(topDrop.repo)} ${fmtInt(topDrop.gapMinutes)}m gap, +${fmtUsd(topDrop.estimatedExtraUsd)} extra)`
      : "";
    lines.push(
      `- ${label("Cache-TTL drops:")} ${fmtInt(w.cacheTtlDropsCount)} rebuild${w.cacheTtlDropsCount === 1 ? "" : "s"}, ~${fmtUsd(w.cacheTtlExtraUsd)} estimated extra${topHint}`,
    );
  }

  if (w.avgContextTokens > 0) {
    const details: string[] = [];
    if (w.turnsOver200k > 0 && report.totalTurns > 0) {
      details.push(`${fmtPct(w.turnsOver200k / report.totalTurns)} of turns >200k`);
    }
    if (w.inputOutputRatio >= 1) {
      details.push(`${fmtRatio(w.inputOutputRatio)} input/output`);
    }
    const detailText = details.length > 0 ? ` (${details.join(", ")})` : "";
    lines.push(
      `- ${label("Context pressure:")} ${fmtTokens(w.avgContextTokens)} avg / ${fmtTokens(w.maxContextTokens)} peak input per turn${detailText}`,
    );
  }

  if (w.topSessions.length > 0) {
    lines.push(`- ${label("Top sessions:")}`);
    for (const [idx, sess] of w.topSessions.entries()) {
      const sid = sanitizeKey(sess.sessionId);
      const repo = sanitizeKey(sess.repo);
      const model = sanitizeKey(sess.topModel);
      const subInfo =
        sess.subagentTurns > 0
          ? `, ${fmtInt(sess.subagentTurns)} subagent turns (${fmtUsd(sess.subagentCostUsd)})`
          : "";
      lines.push(
        `  ${idx + 1}. ${sid} (${sess.agent}, ${repo}, ${model}): ${fmtUsd(sess.costUsd)} (${fmtPct(sess.shareOfTotal)}, ${fmtInt(sess.turns)} turns${subInfo})`,
      );
    }
  }

  if (w.subagentCostUsd > 0) {
    const turnPart = w.subagentTurns > 0 ? `, ${fmtPct(w.subagentTurnShare)} of turns` : "";
    lines.push(
      `- ${label("Subagent burn:")} ${fmtUsd(w.subagentCostUsd)} (${fmtPct(w.subagentShare)} of spend${turnPart})`,
    );
  }

  lines.push(
    `- ${label("Context re-read ratio:")} ${fmtPct(w.contextRereadRatio)} of input tokens came from or wrote to cache`,
  );

  if (w.unpricedModels.length > 0) {
    const models = w.unpricedModels.map((m) => sanitizeKey(m)).join(", ");
    lines.push(`- ${label("Unpriced models (excluded from USD):")} ${models}`);
  }

  return lines;
}

function emptyWindowMessage(report: SpendReport, forMarkdown = false): string {
  const checked =
    report.scannedAgents.length === ALL_AGENTS.length
      ? `all ${ALL_AGENTS.length} agents`
      : report.scannedAgents.join(", ");
  const sinceHint = forMarkdown ? "`--since 30d` or `--since all`" : "--since 30d or --since all";
  if (report.filters?.repo) {
    return `No local coding-agent logs matched repo "${sanitizeKey(report.filters.repo)}" for this window (checked ${checked}). Try ${sinceHint}.`;
  }
  return `No local coding-agent logs found for this window (checked ${checked}). Try ${sinceHint}.`;
}

function dailyDateRangeLabel(report: SpendReport): string {
  const first = report.daily[0];
  const last = report.daily[report.daily.length - 1];
  if (!first || !last) return "";
  return first.date === last.date ? first.date : `${first.date} .. ${last.date}`;
}

function formatUncachedSummary(report: SpendReport): string | undefined {
  if (
    report.uncachedCostUsd <= 0 ||
    (report.tokens.cacheRead === 0 && report.tokens.cacheWrite === 0)
  ) {
    return undefined;
  }
  const uncachedLabel = fmtSpend(report.uncachedCostUsd, report.totalTurns, report.unpricedTurns);
  if (report.cacheSavingsUsd >= 0.005) {
    return `${uncachedLabel} (saved ${fmtUsd(report.cacheSavingsUsd)} / ${fmtPct(report.cacheSavingsShare)})`;
  }
  if (report.cacheSavingsUsd <= -0.005) {
    return `${uncachedLabel} (+${fmtUsd(-report.cacheSavingsUsd)} cache-write overhead)`;
  }
  return uncachedLabel;
}

function formatDailyStats(report: SpendReport): string {
  if (report.daily.length < 2) return "";
  let peak = report.daily[0];
  for (const d of report.daily) {
    if (!peak || d.costUsd > peak.costUsd || (d.costUsd === peak.costUsd && d.turns > peak.turns)) {
      peak = d;
    }
  }
  if (!peak || peak.costUsd <= 0) return "";
  const parts = [`peak ${peak.date}: ${fmtUsd(peak.costUsd)}`];
  if (report.fromMs !== null && report.toMs - report.fromMs >= 2 * 86_400_000) {
    const windowDays = Math.max(1, (report.toMs - report.fromMs) / 86_400_000);
    parts.push(`avg ${fmtUsd(report.totalCostUsd / windowDays)}/day`);
  }
  return `  (${parts.join(" · ")})`;
}

export function renderTerminal(report: SpendReport, options: RenderOptions): string {
  const s = makeStylers(options.color);
  const showCta = options.showCta !== false;
  const header = s.bold(`${clean(options.cliName)} · ${report.windowLabel}`);

  if (report.totalTurns === 0) {
    const parts = [header, "", emptyWindowMessage(report)];
    if (showCta) {
      parts.push("", s.dim(CTA_TEXT));
    }
    return parts.join("\n");
  }

  const totalTok = totalAllTokens(report);
  const totalSpendLabel = fmtSpend(report.totalCostUsd, report.totalTurns, report.unpricedTurns);
  const parts: string[] = [
    header,
    `Total (API equiv.): ${s.bold(totalSpendLabel)} (${fmtInt(report.totalSessions)} sessions, ${fmtInt(report.totalTurns)} turns, ${fmtTokens(totalTok)} tokens, ${fmtPct(report.cacheHitRate)} cache hit)`,
  ];

  const uncachedSummary = formatUncachedSummary(report);
  if (uncachedSummary) {
    parts.push(`Without prompt caching: ${s.green(uncachedSummary)}`);
  }

  if (report.daily.length > 0) {
    const range = dailyDateRangeLabel(report);
    const bars = sparkline(report.daily.map((d) => d.costUsd));
    parts.push(`Daily (${range}): ${s.cyan(bars)}${formatDailyStats(report)}`);
  }

  parts.push(
    "",
    s.bold("By agent"),
    renderTextTable("Agent", rollupBuckets(report.byAgent), report.totalCostUsd, s.dim),
    "",
    s.bold("By repo"),
    renderTextTable(
      "Repo",
      rollupBuckets(report.byRepo, REPO_ROW_LIMIT),
      report.totalCostUsd,
      s.dim,
    ),
    "",
    s.bold("By model"),
    renderTextTable(
      "Model",
      rollupBuckets(report.byModel, MODEL_ROW_LIMIT),
      report.totalCostUsd,
      s.dim,
    ),
    "",
    s.yellow("Burn & waste signals"),
    ...buildWasteLines(report, false),
  );

  if (showCta) {
    parts.push("", s.dim(CTA_TEXT));
  }

  return parts.join("\n").replace(/\n+$/, "");
}

export function renderMarkdown(report: SpendReport): string {
  const header = `# Agent Spend Report (${report.windowLabel})`;

  if (report.totalTurns === 0) {
    return `${header}\n\n${emptyWindowMessage(report, true)}`;
  }

  const totalTok = totalAllTokens(report);
  const totalSpendLabel = fmtSpend(report.totalCostUsd, report.totalTurns, report.unpricedTurns);
  const uncachedSummary = formatUncachedSummary(report);
  const parts: string[] = [
    header,
    "",
    `- **Total spend (API equiv.):** ${totalSpendLabel}`,
    ...(uncachedSummary ? [`- **Without prompt caching:** ${uncachedSummary}`] : []),
    `- **Sessions / Turns:** ${fmtInt(report.totalSessions)} / ${fmtInt(report.totalTurns)}`,
    `- **Tokens:** ${fmtTokens(totalTok)} (${fmtTokens(report.tokens.input)} input, ${fmtTokens(report.tokens.cacheRead)} cache read, ${fmtTokens(report.tokens.cacheWrite)} cache write, ${fmtTokens(report.tokens.output)} output)`,
    `- **Cache hit rate:** ${fmtPct(report.cacheHitRate)}`,
  ];

  if (report.daily.length > 0) {
    const range = dailyDateRangeLabel(report);
    const bars = sparkline(report.daily.map((d) => d.costUsd));
    const stats = formatDailyStats(report).trim();
    parts.push(`- **Daily trend:** \`${bars}\` (${range})${stats ? ` ${stats}` : ""}`);
  }

  parts.push(
    "",
    "## By agent",
    "",
    renderMdTable("Agent", rollupBuckets(report.byAgent), report.totalCostUsd),
    "",
    "## By repo",
    "",
    renderMdTable("Repo", rollupBuckets(report.byRepo, REPO_ROW_LIMIT), report.totalCostUsd),
    "",
    "## By model",
    "",
    renderMdTable("Model", rollupBuckets(report.byModel, MODEL_ROW_LIMIT), report.totalCostUsd),
    "",
    "## Burn & waste signals",
    "",
    ...buildWasteLines(report, true),
    "",
    "_Generated with agentwaste (https://cetra.sh/coding-agents/)_",
  );

  return parts.join("\n").replace(/\n+$/, "");
}

export function renderJson(report: SpendReport): string {
  return JSON.stringify(report, null, 2);
}
