import { screen, within } from "@testing-library/react";
import { afterEach, describe, expect, it } from "vitest";
import { resetEmbedModeForTests } from "@/lib/embed";
import { renderApp } from "@/test/render";

const TRACE = "a1000000000000000000000000000001";

describe("trace header previous and next", () => {
  it("has no previous or next buttons on the full page, which has no list", async () => {
    await renderApp(`/acme/support-bot/traces/${TRACE}`);
    const header = await screen.findByRole("region", { name: "Trace" });
    expect(
      within(header).queryByRole("button", { name: "Previous trace" }),
    ).not.toBeInTheDocument();
    expect(within(header).queryByRole("button", { name: "Next trace" })).not.toBeInTheDocument();
  });
});

describe("trace header in a preview", () => {
  afterEach(() => {
    resetEmbedModeForTests();
  });

  it("shows the start time and the delete button in the app", async () => {
    await renderApp(`/acme/support-bot/traces/${TRACE}`);
    const header = await screen.findByRole("region", { name: "Trace" });
    expect(within(header).getByText("Start time")).toBeInTheDocument();
    expect(within(header).getByRole("button", { name: "Delete trace" })).toBeInTheDocument();
  });

  it("keeps the duration and spans, and drops the start time, ids and delete, in a preview", async () => {
    resetEmbedModeForTests(true);
    await renderApp(`/acme/support-bot/traces/${TRACE}`);
    const header = await screen.findByRole("region", { name: "Trace" });
    expect(within(header).getByText("Duration")).toBeInTheDocument();
    expect(within(header).getByText("Spans")).toBeInTheDocument();
    expect(within(header).queryByText("Start time")).toBeNull();
    expect(within(header).queryByRole("button", { name: "Delete trace" })).toBeNull();
    expect(within(header).queryByText(/LLM calls/)).toBeNull();
  });
});
