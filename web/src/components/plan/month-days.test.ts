import { describe, expect, it } from "vitest";
import type { Schema } from "@/api/types";
import { monthDays } from "./month-days";

type UsageDay = Schema<"OrgUsage">["days"][number];

function used(day: string, units: number): UsageDay {
  return {
    day,
    spans: units,
    scores: 0,
    units,
    bytes: 0,
    judge_input_tokens: 0,
    judge_output_tokens: 0,
    judge_cost_usd: 0,
  };
}

describe("monthDays", () => {
  it("fills every day of the month before the reset, keeping the days with usage", () => {
    const days = monthDays([used("2026-11-22", 101)], "2026-12-01T00:00:00Z");
    expect(days).toHaveLength(30);
    expect(days[0]?.day).toBe("2026-11-01");
    expect(days.at(-1)?.day).toBe("2026-11-30");
    expect(days.find((row) => row.day === "2026-11-22")?.units).toBe(101);
    expect(days.filter((row) => row.units > 0)).toHaveLength(1);
  });

  it("handles February and a reset in the next year", () => {
    expect(monthDays([], "2026-03-01T00:00:00Z")).toHaveLength(28);
    const december = monthDays([], "2027-01-01T00:00:00Z");
    expect(december).toHaveLength(31);
    expect(december[0]?.day).toBe("2026-12-01");
  });

  it("leaves out days outside the month", () => {
    const days = monthDays([used("2026-01-03", 5)], "2026-12-01T00:00:00Z");
    expect(days.some((row) => row.day === "2026-01-03")).toBe(false);
  });

  it("returns the days as they are when the reset date cannot be read", () => {
    const rows = [used("2026-01-02", 3)];
    expect(monthDays(rows, "soon")).toBe(rows);
  });
});
