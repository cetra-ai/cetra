import { existsSync, lstatSync } from "node:fs";
import { basename, dirname, join } from "node:path";

/** Resolve a clean display repo name from a session cwd (walking up to the nearest .git
 *  entry when accessible, stripping .claude/worktrees/<name>, falling back to basename(cwd),
 *  or "(unknown)" when absent). Caches per cwd so disk stat calls stay O(unique cwds). */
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
        try {
          lstatSync(join(cur, ".git"));
          const name = basename(cur);
          if (name.length > 0 && name !== "/") {
            resolved = name;
          }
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
