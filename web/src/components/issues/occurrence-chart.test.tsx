import { expect, it } from "vitest";
import { occurrenceMarks } from "@/components/issues/occurrence-chart";

const DAY = 86_400_000;
const FROM = Date.UTC(2026, 10, 21);

it("marks the days the issue was resolved and regressed, inside the 14 days only", () => {
  const events = [
    { kind: "regressed", at: new Date(FROM + 11 * DAY + 5_000).toISOString() },
    {
      kind: "state_changed",
      to_value: "resolved",
      at: new Date(FROM + 8 * DAY + 9_000).toISOString(),
    },
    { kind: "state_changed", to_value: "ignored", at: new Date(FROM + 9 * DAY).toISOString() },
    { kind: "created", at: new Date(FROM - 3 * DAY).toISOString() },
    { kind: "regressed", at: new Date(FROM - DAY).toISOString() },
  ];
  expect(occurrenceMarks(events, FROM)).toEqual([
    { time: FROM + 8 * DAY, label: "Resolved" },
    { time: FROM + 11 * DAY, label: "Regressed" },
  ]);
  expect(occurrenceMarks([], FROM)).toEqual([]);
});
