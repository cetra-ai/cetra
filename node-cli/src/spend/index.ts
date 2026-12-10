import { parseOptions } from "../args.js";
import { CliError, Exit, type ExitCode, type Io } from "../errors.js";
import { sinceWindow } from "../since.js";
import { analyzeSpend } from "./analyze.js";
import { scanLocalAgents } from "./parsers/index.js";
import { renderJson, renderMarkdown, renderTerminal } from "./render.js";
import { type AgentId, ALL_AGENTS } from "./types.js";

export interface SpendCommandOptions {
  /** Binary / command display name in usage & header (default "cetra-cli spend"). */
  cliName?: string;
  /** Test seam for homeDir / now / isTTY. */
  homeDir?: string;
  now?: () => number;
  isTTY?: boolean;
}

const UNIT_WORDS: Record<string, string> = {
  s: "second",
  m: "minute",
  h: "hour",
  d: "day",
};

function nonEmptyStr(v: unknown): string | undefined {
  return typeof v === "string" && v.trim().length > 0 ? v.trim() : undefined;
}

function formatHelp(cliName: string): string {
  const lines: [string, string][] = [
    ["--since <DURATION>", "Window ending now (30m, 24h, 7d, 30d, or all). Default 7d"],
    ["--agent <LIST>", "Comma-separated agents: claude-code, codex, gemini-cli, opencode"],
    ["--repo <NAME>", "Filter to one repo name (case-insensitive exact match)"],
    ["--anon", "Anonymize repo names as repo-1, repo-2, ..."],
    ["--markdown", "Render a GitHub/Slack-ready Markdown report"],
    ["--json", "Print the SpendReport JSON on stdout"],
    ["--no-color", "Disable ANSI colors in terminal output"],
    ...(cliName === "agentwaste"
      ? ([["--version", "Print version and exit"]] as [string, string][])
      : []),
    ["-h, --help", "Show this help"],
  ];
  const width = Math.max(...lines.map(([flag]) => flag.length));
  const rows = lines.map(([flag, text]) => `  ${flag.padEnd(width)}  ${text}`);
  return [
    `Usage: ${cliName} [options]`,
    "",
    "Summarize local coding-agent spend and token waste (100% offline).",
    "",
    "Options:",
    ...rows,
  ].join("\n");
}

function parseAgents(raw: string): AgentId[] {
  if (raw.trim().length === 0) {
    throw new CliError(
      `--agent cannot be empty; expected one or more of: ${ALL_AGENTS.join(", ")}`,
      Exit.Usage,
    );
  }
  const out: AgentId[] = [];
  const seen = new Set<AgentId>();
  for (const part of raw.split(",")) {
    const name = part.trim();
    if (name.length === 0 || !ALL_AGENTS.includes(name as AgentId)) {
      throw new CliError(
        `unknown agent "${name}"; expected one or more of: ${ALL_AGENTS.join(", ")}`,
        Exit.Usage,
      );
    }
    const id = name as AgentId;
    if (!seen.has(id)) {
      seen.add(id);
      out.push(id);
    }
  }
  return out;
}

function parseSince(
  raw: string,
  nowMs: number,
): { fromMs: number | null; toMs: number; windowLabel: string } {
  if (raw === "all") {
    return { fromMs: null, toMs: nowMs, windowLabel: "All time" };
  }
  const win = sinceWindow(raw, new Date(nowMs));
  const fromMs = Date.parse(win.from);
  const toMs = Date.parse(win.to);
  if (raw === "1d" || raw === "24h") {
    return { fromMs, toMs, windowLabel: "Last 24 hours" };
  }
  const unit = raw.slice(-1);
  const count = Number(raw.slice(0, -1));
  const singular = UNIT_WORDS[unit] ?? "day";
  const word = count === 1 ? singular : `${singular}s`;
  return { fromMs, toMs, windowLabel: `Last ${count} ${word}` };
}

export async function spend(
  args: string[],
  io: Io,
  options?: SpendCommandOptions,
): Promise<ExitCode> {
  const cliName = options?.cliName ?? "cetra-cli spend";
  const { values, positionals } = parseOptions(args, {
    since: { type: "string" },
    agent: { type: "string" },
    repo: { type: "string" },
    anon: { type: "boolean" },
    markdown: { type: "boolean" },
    json: { type: "boolean" },
    "no-color": { type: "boolean" },
    help: { type: "boolean", short: "h" },
  });

  if (values.help === true) {
    io.stderr(formatHelp(cliName));
    return Exit.Ok;
  }

  if (positionals.length > 0) {
    throw new CliError(`unexpected argument: ${positionals[0]}`, Exit.Usage);
  }

  if (values.json === true && values.markdown === true) {
    throw new CliError("--json and --markdown cannot be used together", Exit.Usage);
  }

  let repoFilter: string | undefined;
  if (values.repo !== undefined) {
    const trimmed = values.repo.trim();
    if (trimmed.length === 0) {
      throw new CliError("--repo cannot be empty", Exit.Usage);
    }
    repoFilter = trimmed;
  }

  const agents = values.agent !== undefined ? parseAgents(values.agent) : undefined;

  const nowMs = options?.now?.() ?? Date.now();
  const { fromMs, toMs, windowLabel } = parseSince(values.since ?? "7d", nowMs);

  const homeDir = nonEmptyStr(options?.homeDir) ?? nonEmptyStr(io.env.HOME);
  const scanned = await scanLocalAgents({
    homeDir,
    env: io.env,
    agents,
    fromMs,
    toMs,
  });

  const report = analyzeSpend(scanned.events, {
    windowLabel,
    fromMs,
    toMs,
    scannedAgents: scanned.scannedAgents,
    repoFilter,
    anonymize: values.anon === true,
  });

  const color =
    !values["no-color"] && !io.env.NO_COLOR && (options?.isTTY ?? Boolean(process.stdout.isTTY));

  let output: string;
  if (values.json === true) {
    output = renderJson(report);
  } else if (values.markdown === true) {
    output = renderMarkdown(report);
  } else {
    output = renderTerminal(report, { color, cliName });
  }

  io.stdout(output);
  return Exit.Ok;
}
