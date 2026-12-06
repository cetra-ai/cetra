import type { RangeState } from "@/lib/time-range";
import { WAITING_MAX_AGE_MS } from "@/lib/waiting-project";

/** An empty list with no filter, search, custom range, or eval/experiment toggle. */
export function tracesNeedOnboarding(
  search: { filter?: string; search?: string; eval?: 1; exp?: 1 },
  range: RangeState,
): boolean {
  return (
    search.filter === undefined &&
    search.search === undefined &&
    search.eval === undefined &&
    search.exp === undefined &&
    range.kind === "preset"
  );
}

/**
 * Onboarding replaces an empty list only when the list is unconstrained and the all-time
 * probe found no trace, or the probe failed (the state is unknown, and onboarding was the
 * old behaviour). `probeRows` is undefined while the probe loads.
 */
export function onboardingShown(
  needs: boolean,
  probeRows: number | undefined,
  probeFailed: boolean,
): boolean {
  return needs && (probeFailed || probeRows === 0);
}

/** Whether a project created at `createdAt` (RFC 3339) is younger than `WAITING_MAX_AGE_MS` at `now` (D-FR-7, D-FR-8); false for an unreadable date. */
export function isNewProject(createdAt: string, now: number): boolean {
  const created = Date.parse(createdAt);
  return Number.isFinite(created) && now - created < WAITING_MAX_AGE_MS;
}

/** The arrival's heading on the traces page (D-FR-7). */
export const FIRST_TRACE_ARRIVED = "Your first trace arrived";
/** The arrival's heading for a project neither waited on nor new. */
export const TRACES_ARRIVED = "Traces arrived";
