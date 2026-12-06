import type { Schema } from "@/api/types";
import type { CountBucket } from "@/components/charts/count-bar-chart";
import { epochMs } from "@/lib/metrics";

/** Days the occurrence chart shows, the last one included (D-IC-16). */
export const OCCURRENCE_DAYS = 14;

const DAY_MS = 24 * 60 * 60 * 1000;

/**
 * The period of the chart: the start of the UTC day `OCCURRENCE_DAYS - 1` days before the day
 * of `now`, up to `now`. `fromMs` is the first bucket's start.
 */
export function occurrenceWindow(now: number): { from: string; to: string; fromMs: number } {
  const date = new Date(now);
  const today = Date.UTC(date.getUTCFullYear(), date.getUTCMonth(), date.getUTCDate());
  const fromMs = today - (OCCURRENCE_DAYS - 1) * DAY_MS;
  return { from: new Date(fromMs).toISOString(), to: date.toISOString(), fromMs };
}

/** One bucket per day from `fromMs`, oldest first. A day the API leaves out counts zero. */
export function occurrenceBuckets(
  days: readonly Pick<Schema<"IssueDay">, "day" | "count">[],
  fromMs: number,
): CountBucket[] {
  const counts = new Map<number, number>();
  for (const day of days) {
    const time = epochMs(day.day);
    if (time !== undefined) {
      counts.set(time, day.count);
    }
  }
  return Array.from({ length: OCCURRENCE_DAYS }, (_, index) => {
    const time = fromMs + index * DAY_MS;
    return { time, count: counts.get(time) ?? 0 };
  });
}

/** A day of the chart when the issue was resolved, or when it happened again after that. */
export type OccurrenceMark = { time: number; label: "Resolved" | "Regressed" };

/**
 * The marks of `events` on the chart's days from `fromMs`: a change to `resolved` is "Resolved",
 * a `regressed` event "Regressed", each on its UTC day. Events outside the 14 days are left out.
 */
export function occurrenceMarks(
  events: readonly Pick<Schema<"IssueEvent">, "kind" | "at" | "to_value">[],
  fromMs: number,
): OccurrenceMark[] {
  const toMs = fromMs + OCCURRENCE_DAYS * DAY_MS;
  const marks: OccurrenceMark[] = [];
  for (const event of events) {
    const label =
      event.kind === "regressed"
        ? "Regressed"
        : event.kind === "state_changed" && event.to_value === "resolved"
          ? "Resolved"
          : undefined;
    const at = epochMs(event.at);
    if (label === undefined || at === undefined || at < fromMs || at >= toMs) {
      continue;
    }
    const time = Math.floor(at / DAY_MS) * DAY_MS;
    if (!marks.some((mark) => mark.time === time && mark.label === label)) {
      marks.push({ time, label });
    }
  }
  return marks.sort((left, right) => left.time - right.time);
}
