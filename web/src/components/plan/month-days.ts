import type { Schema } from "@/api/types";
import { day } from "./usage-meter";

type UsageDay = Schema<"OrgUsage">["days"][number];

/**
 * Every day of the month that ends the day before `resetsAt` (UTC), with the usage of the days that
 * have some and zeros elsewhere, so one day of usage is one thin bar, not the whole width. Days
 * outside that month are left out of the chart. With a `resetsAt` that cannot be read, the days as
 * they are.
 */
export function monthDays(days: UsageDay[], resetsAt: string): UsageDay[] {
  const end = Date.parse(`${day(resetsAt)}T00:00:00Z`);
  if (Number.isNaN(end)) {
    return days;
  }
  const last = new Date(end - 86_400_000);
  const first = Date.UTC(last.getUTCFullYear(), last.getUTCMonth(), 1);
  const byDay = new Map(days.map((row) => [row.day, row]));
  const rows: UsageDay[] = [];
  for (let time = first; time < end; time += 86_400_000) {
    const date = new Date(time).toISOString().slice(0, 10);
    rows.push(
      byDay.get(date) ?? {
        day: date,
        spans: 0,
        scores: 0,
        units: 0,
        bytes: 0,
        judge_input_tokens: 0,
        judge_output_tokens: 0,
        judge_cost_usd: 0,
      },
    );
  }
  return rows;
}
