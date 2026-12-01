import { render, screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { TIME_ZONE_STORAGE_KEY } from "@/lib/settings";
import { TimeText } from "./time-text";

const VALUE = "2026-11-19T11:51:23.072000000Z";

beforeEach(() => {
  localStorage.setItem(TIME_ZONE_STORAGE_KEY, "utc");
});

afterEach(() => {
  vi.restoreAllMocks();
});

it("keeps the milliseconds in the time and datetime styles", () => {
  render(
    <>
      <TimeText value={VALUE} style="time" />
      <TimeText value={VALUE} style="datetime" />
    </>,
  );

  expect(screen.getByText("11:51:23.072")).toBeInTheDocument();
  expect(screen.getByText("2026-11-19 11:51:23.072")).toBeInTheDocument();
});

it("uses the chart axis formats in the minute and date-minute styles", () => {
  render(
    <>
      <TimeText value={VALUE} style="minute" />
      <TimeText value={VALUE} style="date-minute" />
    </>,
  );

  expect(screen.getByText("11:51")).toBeInTheDocument();
  expect(screen.getByText("11-19 11:51")).toBeInTheDocument();
  for (const time of document.querySelectorAll("time")) {
    expect(time).toHaveAttribute("dateTime", VALUE);
  }
});

it("shows an unparsable value as it is", () => {
  render(<TimeText value="not a time" style="date-minute" />);

  expect(screen.getByText("not a time")).toBeInTheDocument();
});

it("formats smart timestamps by recency and keeps the full RFC 3339 tooltip", async () => {
  vi.spyOn(Date, "now").mockReturnValue(Date.parse("2026-11-20T18:00:00.000Z"));
  const user = userEvent.setup();
  render(
    <>
      <TimeText value="2026-11-20T09:05:07.123000000Z" style="smart" />
      <TimeText value={VALUE} style="smart" />
      <TimeText value="2025-11-19T11:51:23.072000000Z" style="smart" />
    </>,
  );

  expect(screen.getByText("09:05:07")).toBeInTheDocument();
  const sameYear = screen.getByText("Nov 19, 11:51");
  expect(sameYear).toBeInTheDocument();
  expect(sameYear).toHaveAttribute("dateTime", VALUE);
  expect(screen.getByText("2025-11-19 11:51")).toBeInTheDocument();

  await user.hover(sameYear);
  const tooltip = await screen.findByRole("tooltip");
  expect(tooltip).toHaveTextContent(VALUE);
});
