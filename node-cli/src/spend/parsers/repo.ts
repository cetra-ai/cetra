import { existsSync, lstatSync, readFileSync, realpathSync } from "node:fs";
import { basename, dirname, join, resolve } from "node:path";

/** Resolve a linked git worktree's `.git` file back to the main repository root.
 *  Returns undefined when `.git` is not a linked worktree pointer (e.g. a submodule). */
function resolveWorktreeMainRoot(worktreeRoot: string, dotGitFile: string): string | undefined {
  let content: string;
  try {
    content = readFileSync(dotGitFile, "utf8");
  } catch {
    return undefined;
  }
  const match = /^gitdir:\s*(.+)$/m.exec(content);
  const rawTarget = match?.[1]?.trim();
  if (!rawTarget) return undefined;

  const gitDir = resolve(worktreeRoot, rawTarget);

  // Official git linked-worktree pointer: <gitDir>/commondir points to the shared .git dir.
  try {
    const commonRaw = readFileSync(join(gitDir, "commondir"), "utf8").trim();
    if (commonRaw.length > 0) {
      const commonDir = resolve(gitDir, commonRaw);
      if (basename(commonDir) === ".git") {
        return dirname(commonDir);
      }
    }
  } catch {
    // commondir absent (e.g. deleted main repo or older layout); fall back to path shape
  }

  // Fallback for standard `<main-repo>/.git/worktrees/<name>` layout.
  if (basename(dirname(gitDir)) === "worktrees" && basename(dirname(dirname(gitDir))) === ".git") {
    return dirname(dirname(dirname(gitDir)));
  }

  return undefined;
}

function canonicalDirName(dirPath: string): string | undefined {
  let target = dirPath;
  try {
    target = realpathSync(dirPath);
  } catch {
    // keep dirPath as-is
  }
  const name = basename(target);
  return name.length > 0 && name !== "/" ? name : undefined;
}

/** Resolve a clean display repo name from a session cwd (walking up to the nearest .git
 *  entry when accessible, resolving linked git worktrees back to their main repo root,
 *  stripping .claude/worktrees/<name>, falling back to basename(cwd), or "(unknown)"
 *  when absent). Caches per cwd so disk stat calls stay O(unique cwds). */
export function createRepoResolver(): (cwd?: string) => string {
  const cache = new Map<string, string>();

  return (cwd?: string): string => {
    if (!cwd || cwd.trim().length === 0) {
      return "(unknown)";
    }

    const cached = cache.get(cwd);
    if (cached !== undefined) {
      return cached;
    }

    let normalized = cwd.trim().replaceAll("\\", "/").replace(/\/+$/, "");
    normalized = normalized.replace(/\/\.claude\/worktrees\/[^/]+(?:\/.*)?$/, "");
    normalized = normalized.replace(/\/+$/, "");

    let resolved: string | undefined;

    if (normalized.length > 0 && existsSync(normalized)) {
      let cur = normalized;
      for (let depth = 0; depth < 8; depth++) {
        const dotGit = join(cur, ".git");
        try {
          const st = lstatSync(dotGit);
          const repoRoot = st.isFile() ? (resolveWorktreeMainRoot(cur, dotGit) ?? cur) : cur;
          resolved = canonicalDirName(repoRoot);
          break;
        } catch {
          // .git not present or inaccessible at this level
        }
        const parent = dirname(cur);
        if (parent === cur) {
          break;
        }
        cur = parent;
      }
    }

    if (resolved === undefined) {
      const base = basename(normalized);
      resolved = base.length > 0 ? base : "(unknown)";
    }

    cache.set(cwd, resolved);
    return resolved;
  };
}
