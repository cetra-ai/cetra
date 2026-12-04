import { STORAGE_PREFIX } from "@/product";

/**
 * How long the waiting project is kept, and the age under which a project's first screen sets it
 * (D-FR-7, D-FR-8): 14 days.
 */
export const WAITING_MAX_AGE_MS = 14 * 24 * 60 * 60 * 1000;

/** The project a user waits on for a first trace (D-FR-8): its id (slugs can change) and when it was set (epoch ms). */
export type WaitingProject = { projectId: string; setAt: number };

/** The `localStorage` key of a user's waiting project. */
export function waitingProjectKey(userId: string): string {
  return `${STORAGE_PREFIX}first_run.waiting.${userId}`;
}

function parseWaitingProject(raw: string | null, now: number): WaitingProject | undefined {
  if (!raw) {
    return undefined;
  }
  try {
    const parsed: unknown = JSON.parse(raw);
    if (!parsed || typeof parsed !== "object") {
      return undefined;
    }
    const { project_id: projectId, set_at: setAt } = parsed as Record<string, unknown>;
    if (
      typeof projectId !== "string" ||
      projectId === "" ||
      typeof setAt !== "number" ||
      !Number.isFinite(setAt)
    ) {
      return undefined;
    }
    if (now - setAt >= WAITING_MAX_AGE_MS) {
      return undefined;
    }
    return { projectId, setAt };
  } catch {
    return undefined;
  }
}

/** The user's waiting project, or undefined when none is stored, it is invalid, or it was set 14 days ago or more. */
export function readWaitingProject(
  userId: string,
  now: number = Date.now(),
): WaitingProject | undefined {
  let raw: string | null;
  try {
    raw = localStorage.getItem(waitingProjectKey(userId));
  } catch {
    return undefined;
  }
  return parseWaitingProject(raw, now);
}

/** Makes `projectId` the user's waiting project, unless it already is (its time is then kept). */
export function setWaitingProject(userId: string, projectId: string, now: number = Date.now()): void {
  if (readWaitingProject(userId, now)?.projectId === projectId) {
    return;
  }
  try {
    localStorage.setItem(
      waitingProjectKey(userId),
      JSON.stringify({ project_id: projectId, set_at: now }),
    );
  } catch {
    // Storage can be blocked or full; the waiting project is then simply not remembered.
  }
}

/**
 * Re-reads the entry and, only when it still holds `projectId`, removes it and returns true: the
 * caller then shows the arrival and sends the event. Otherwise returns false and changes nothing.
 */
export function claimWaitingProject(
  userId: string,
  projectId: string,
  now: number = Date.now(),
): boolean {
  if (readWaitingProject(userId, now)?.projectId !== projectId) {
    return false;
  }
  try {
    localStorage.removeItem(waitingProjectKey(userId));
  } catch {
    // Storage can be blocked; the caller still acts once in this tab.
  }
  return true;
}

/** Removes the user's waiting project (sign-out). */
export function clearWaitingProject(userId: string): void {
  try {
    localStorage.removeItem(waitingProjectKey(userId));
  } catch {
    // Storage can be blocked; there is nothing to clear.
  }
}
