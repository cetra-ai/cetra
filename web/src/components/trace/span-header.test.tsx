import { screen, within } from "@testing-library/react";
import { afterEach, expect, it } from "vitest";
import { resetEmbedModeForTests } from "@/lib/embed";
import { renderApp } from "@/test/render";

const TRACE = "a1000000000000000000000000000001";
const SPAN = "b100000000000014";

afterEach(() => {
  resetEmbedModeForTests();
});

async function header() {
  await renderApp(`/acme/support-bot/traces?mock=fixtures&trace=${TRACE}&span=${SPAN}`);
  const panel = await screen.findByRole("region", { name: "Span" });
  await within(panel).findAllByText("Duration");
  const span = within(panel)
    .getAllByRole("banner")
    .find((element) => within(element).queryByText("Duration"));
  if (!span) {
    throw new Error("the span panel has a header with the duration");
  }
  return span;
}

it("shows the start time and the span's attributes in the app", async () => {
  const span = await header();
  expect(within(span).getByText("Start time")).toBeInTheDocument();
  expect(within(span).getByText("service")).toBeInTheDocument();
});

it("keeps the duration, tokens and cost, and drops the rest, in a preview", async () => {
  resetEmbedModeForTests(true);
  const span = await header();
  expect(within(span).getByText("Duration")).toBeInTheDocument();
  expect(within(span).queryByText("Start time")).toBeNull();
  expect(within(span).queryByText("service")).toBeNull();
});
