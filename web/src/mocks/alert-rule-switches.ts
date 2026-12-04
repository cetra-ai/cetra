/**
 * The enabled flags the mocked alert rules were switched to, by rule id. The mocked PATCH writes
 * them and the story rules' GETs read them, so a toggle in the mock UI (and the site's previews)
 * sticks until the page reloads instead of snapping back on the refetch.
 */
const switched = new Map<string, boolean>();

/** Records `enabled` for rule `id` when the PATCH body carries a boolean. */
export function switchAlertRule(id: string, enabled: unknown): void {
  if (typeof enabled === "boolean") {
    switched.set(id, enabled);
  }
}

/** The rule with the enabled flag it was switched to, or as it is when never switched. */
export function withSwitch<T extends { id: string; enabled: boolean }>(rule: T): T {
  const enabled = switched.get(rule.id);
  return enabled === undefined ? rule : { ...rule, enabled };
}

/** Forgets every switch (tests). */
export function resetAlertRuleSwitches(): void {
  switched.clear();
}
