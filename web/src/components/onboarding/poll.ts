/** How often the project's probe refetches while the first screen shows (D-FR-7). */
export const ONBOARDING_POLL_MS = 5_000;

let pollMs = ONBOARDING_POLL_MS;

export function onboardingPollMs(): number {
  return pollMs;
}

/** Tests pass a short interval. The route reads it on each render. */
export function setOnboardingPollMs(ms: number): void {
  pollMs = ms;
}

/** How often the waiting project's probe runs outside its first screen (D-FR-7, D-FR-8). */
export const WAITING_POLL_MS = 30_000;

let waitingMs = WAITING_POLL_MS;

export function waitingPollMs(): number {
  return waitingMs;
}

/** Tests pass a short interval. Read on each render. */
export function setWaitingPollMs(ms: number): void {
  waitingMs = ms;
}
