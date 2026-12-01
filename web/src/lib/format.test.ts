import { describe, expect, it } from "vitest";
import {
  formatBytes,
  formatCost,
  formatDuration,
  formatRelative,
  formatRetention,
  formatSmartTimestamp,
  formatTimestamp,
  formatTokens,
  instantNs,
  nsBetween,
  shortId,
} from "@/lib/format";

const NS = 1;
const US = 1_000;
const MS = 1_000_000;
const SECOND = 1_000_000_000;

describe("formatDuration", () => {
  it("formats each bucket", () => {
    expect(formatDuration(0)).toBe("0ms");
    expect(formatDuration(850 * US)).toBe("850µs");
    expect(formatDuration(412 * MS)).toBe("412ms");
    expect(formatDuration(4.2 * SECOND)).toBe("4.20s");
    expect(formatDuration(12.3 * SECOND)).toBe("12.3s");
    expect(formatDuration(185 * SECOND)).toBe("3m 05s");
    expect(formatDuration((2 * 3600 + 14 * 60) * SECOND)).toBe("2h 14m");
  });

  it("keeps the boundaries in their buckets", () => {
    expect(formatDuration(999 * US)).toBe("999µs");
    expect(formatDuration(1 * MS)).toBe("1ms");
    expect(formatDuration(9.999 * SECOND)).toBe("10.00s");
    expect(formatDuration(59.9 * SECOND)).toBe("59.9s");
    expect(formatDuration(3600 * SECOND)).toBe("1h 00m");
  });

  it("reads durations from 48 hours as days and hours", () => {
    expect(formatDuration((47 * 3600 + 59 * 60) * SECOND)).toBe("47h 59m");
    expect(formatDuration(48 * 3600 * SECOND)).toBe("2d 0h");
    expect(formatDuration((13 * 24 + 7) * 3600 * SECOND)).toBe("13d 7h");
  });

  it("shows a positive sub-microsecond duration as 1µs", () => {
    expect(formatDuration(NS)).toBe("1µs");
  });
});

describe("formatTokens", () => {
  it("formats counts and an unknown value", () => {
    expect(formatTokens(undefined)).toBe("—");
    expect(formatTokens(0)).toBe("0");
    expect(formatTokens(999)).toBe("999");
    expect(formatTokens(12_300)).toBe("12.3k");
    expect(formatTokens(1_200_000)).toBe("1.2M");
  });
});

describe("formatCost", () => {
  it("formats money and never shows $0 for an unknown cost", () => {
    expect(formatCost(undefined)).toBe("—");
    expect(formatCost(0)).toBe("$0");
    expect(formatCost(0.00306)).toBe("$0.00306");
    expect(formatCost(1.2)).toBe("$1.20");
    expect(formatCost(1_200)).toBe("$1.2k");
  });
});

describe("formatBytes", () => {
  it("uses base 1000 and one decimal above bytes", () => {
    expect(formatBytes(0)).toBe("0 B");
    expect(formatBytes(999)).toBe("999 B");
    expect(formatBytes(1_000)).toBe("1.0 KB");
    expect(formatBytes(1_500)).toBe("1.5 KB");
    expect(formatBytes(3_500_000)).toBe("3.5 MB");
    expect(formatBytes(5_600_000)).toBe("5.6 MB");
    expect(formatBytes(2_500_000_000)).toBe("2.5 GB");
    expect(formatBytes(4_000_000_000_000)).toBe("4.0 TB");
  });

  it("rolls over when rounding reaches 1000 of the smaller unit", () => {
    expect(formatBytes(999_950)).toBe("1.0 MB");
  });
});

describe("formatTimestamp", () => {
  const stamp = "2026-01-01T10:00:04.200000000Z";

  it("formats UTC time and datetime with milliseconds", () => {
    expect(formatTimestamp(stamp, "utc", "time")).toBe("10:00:04.200");
    expect(formatTimestamp(stamp, "utc", "datetime")).toBe("2026-01-01 10:00:04.200");
  });

  it("applies a numeric offset before formatting UTC", () => {
    expect(formatTimestamp("2026-01-01T11:00:04.200+01:00", "utc", "time")).toBe("10:00:04.200");
  });

  it("formats local time from the same instant the clock uses", () => {
    const date = new Date(stamp);
    const clock = [date.getHours(), date.getMinutes(), date.getSeconds(), date.getMilliseconds()]
      .map((part, index) => String(part).padStart(index === 3 ? 3 : 2, "0"))
      .join(":");
    const [hours, minutes, seconds, millis] = clock.split(":");
    expect(formatTimestamp(stamp, "local", "time")).toBe(
      `${hours}:${minutes}:${seconds}.${millis}`,
    );
  });
});

describe("formatSmartTimestamp", () => {
  const nowMs = Date.parse("2026-11-20T18:00:00.000Z");

  it("formats same-day instants as HH:MM:SS", () => {
    expect(formatSmartTimestamp("2026-11-20T09:05:07.123000000Z", "utc", nowMs)).toBe("09:05:07");
  });

  it("formats same-year different-day instants as Mon D, HH:MM", () => {
    expect(formatSmartTimestamp("2026-11-19T11:51:23.072000000Z", "utc", nowMs)).toBe(
      "Nov 19, 11:51",
    );
    expect(formatSmartTimestamp("2026-03-04T07:09:00.000Z", "utc", nowMs)).toBe("Mar 4, 07:09");
  });

  it("formats previous-year instants as YYYY-MM-DD HH:MM", () => {
    expect(formatSmartTimestamp("2025-11-19T11:51:23.072000000Z", "utc", nowMs)).toBe(
      "2025-11-19 11:51",
    );
  });

  it("respects the UTC vs local calendar day boundary", () => {
    const stamp = "2026-11-19T23:30:00.000Z";
    const midnightUtcNow = Date.parse("2026-11-20T00:30:00.000Z");
    expect(formatSmartTimestamp(stamp, "utc", midnightUtcNow)).toBe("Nov 19, 23:30");

    const date = new Date(stamp);
    const ref = new Date(midnightUtcNow);
    const pad2 = (n: number) => String(n).padStart(2, "0");
    const sameLocalDay =
      date.getFullYear() === ref.getFullYear() &&
      date.getMonth() === ref.getMonth() &&
      date.getDate() === ref.getDate();
    const months = [
      "Jan",
      "Feb",
      "Mar",
      "Apr",
      "May",
      "Jun",
      "Jul",
      "Aug",
      "Sep",
      "Oct",
      "Nov",
      "Dec",
    ];
    const expectedLocal = sameLocalDay
      ? `${pad2(date.getHours())}:${pad2(date.getMinutes())}:${pad2(date.getSeconds())}`
      : `${months[date.getMonth()]} ${date.getDate()}, ${pad2(date.getHours())}:${pad2(date.getMinutes())}`;
    expect(formatSmartTimestamp(stamp, "local", midnightUtcNow)).toBe(expectedLocal);
  });

  it("returns invalid inputs unchanged", () => {
    expect(formatSmartTimestamp("not-a-timestamp", "utc", nowMs)).toBe("not-a-timestamp");
  });
});

describe("formatRelative", () => {
  const start = Date.parse("2026-01-01T00:00:00.000Z");

  it("uses minutes, hours, days, and just now", () => {
    expect(formatRelative("2026-01-01T00:00:00.000Z", start + 3 * 60_000)).toBe("3m ago");
    expect(formatRelative("2026-01-01T00:00:00.000Z", start + 2 * 3_600_000)).toBe("2h ago");
    expect(formatRelative("2026-01-01T00:00:00.000Z", start + 5 * 86_400_000)).toBe("5d ago");
    expect(formatRelative("2026-01-01T00:00:00.000Z", start + 30_000)).toBe("just now");
    expect(formatRelative("2026-01-01T00:03:00.000Z", start)).toBe("in 3m");
  });
});

describe("ids and nanosecond differences", () => {
  it("keeps a one-nanosecond gap", () => {
    const earlier = "2026-01-01T00:00:00.000000000Z";
    const later = "2026-01-01T00:00:00.000000001Z";
    expect(nsBetween(earlier, later)).toBe(1);
    expect(nsBetween(later, earlier)).toBe(-1);
  });

  it("shortens an id to eight characters", () => {
    expect(shortId("0123456789abcdef")).toBe("01234567");
    expect(shortId("01900000-0000-7000-8000-000000000100")).toBe("01900000");
  });

  it("keeps free-form ids whole, up to 40 characters", () => {
    expect(shortId("sess-02-1")).toBe("sess-02-1");
    expect(shortId("s".repeat(41))).toBe(`${"s".repeat(40)}…`);
  });

  it("documents instantNs as a layout number", () => {
    const earlier = instantNs("2026-01-01T00:00:00.000000000Z");
    const later = instantNs("2026-01-01T00:00:00.000001000Z");
    expect(later - earlier).toBeGreaterThanOrEqual(500);
    expect(later - earlier).toBeLessThanOrEqual(1_500);
  });
});

describe("formatRetention", () => {
  it("labels a missing retention as forever, not as a default", () => {
    expect(formatRetention(null)).toBe("Forever");
    expect(formatRetention(undefined)).toBe("Forever");
  });

  it("counts days", () => {
    expect(formatRetention(1)).toBe("1 day");
    expect(formatRetention(30)).toBe("30 days");
  });
});
