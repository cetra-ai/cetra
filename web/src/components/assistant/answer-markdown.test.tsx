import {
  createMemoryHistory,
  createRootRoute,
  createRouter,
  RouterProvider,
} from "@tanstack/react-router";
import { fireEvent, render, screen, within } from "@testing-library/react";
import type { ReactNode } from "react";
import { expect, it, vi } from "vitest";
import { AnswerMarkdown, parseMetrics } from "@/components/assistant/answer-markdown";

/** Renders `node` under a router, since app links are router links. */
async function renderWithRouter(node: ReactNode) {
  const router = createRouter({
    routeTree: createRootRoute({ component: () => node }),
    history: createMemoryHistory({ initialEntries: ["/"] }),
  });
  render(<RouterProvider router={router} />);
  await router.load();
}

const ANSWER = [
  "**kb-answer v13 got worse.**",
  "",
  "```metrics",
  "Correctness | 0.85 | 0.78 | worse",
  "Cost per answer | $0.0064 | $0.0065 | flat",
  "```",
  "",
  "> **Likely cause:** the old `pricing-2025.md`.",
  "",
  "[Build a dashboard](ask:Build%20a%20dashboard%20of%20quality) [Open the traces](/acme/support-bot/traces)",
].join("\n");

it("reads a metrics block, and refuses a line that does not read so", () => {
  expect(parseMetrics("Correctness | 0.85 | 0.78 | worse\n\nCost | $1 | $1 | flat")).toEqual([
    { label: "Correctness", before: "0.85", after: "0.78", tone: "worse" },
    { label: "Cost", before: "$1", after: "$1", tone: "flat" },
  ]);
  expect(parseMetrics("Correctness | 0.85 | 0.78")).toBeUndefined();
  expect(parseMetrics("Correctness | 0.85 | 0.78 | up")).toBeUndefined();
  expect(parseMetrics("")).toBeUndefined();
});

it("shows the headline, the metric tiles, the callout and the next steps", async () => {
  const onAsk = vi.fn();
  await renderWithRouter(<AnswerMarkdown text={ANSWER} onAsk={onAsk} />);

  expect(screen.getByText("kb-answer v13 got worse.").closest("p")).toHaveClass("font-semibold");
  const tiles = screen.getByRole("list", { name: "Metrics" });
  expect(within(tiles).getAllByRole("listitem")).toHaveLength(2);
  expect(within(tiles).getByText("0.78")).toHaveClass("text-status-error");
  expect(screen.getByText("Likely cause:").closest("blockquote")).not.toBeNull();

  fireEvent.click(screen.getByRole("button", { name: "Build a dashboard" }));
  expect(onAsk).toHaveBeenCalledWith("Build a dashboard of quality");
  expect(screen.getByRole("link", { name: "Open the traces" })).toHaveAttribute(
    "href",
    "/acme/support-bot/traces",
  );
});

it("shows a metrics block that does not parse as code, and an ask button disabled without onAsk", async () => {
  await renderWithRouter(
    <AnswerMarkdown text={"```metrics\nnot a metric\n```\n\n[Ask more](ask:More)"} />,
  );
  expect(screen.queryByRole("list", { name: "Metrics" })).toBeNull();
  expect(screen.getByText("not a metric")).toBeInTheDocument();
  expect(screen.getByRole("button", { name: "Ask more" })).toBeDisabled();
});

it("keeps a bold paragraph that is not the first as a plain paragraph", async () => {
  await renderWithRouter(<AnswerMarkdown text={"Intro.\n\n**Bold later.**"} />);
  expect(screen.getByText("Bold later.").closest("p")).not.toHaveClass("font-semibold");
});

it("follows an app link whose query holds encoded spaces, and refuses one whose path does", async () => {
  await renderWithRouter(
    <AnswerMarkdown
      text={
        "[Filtered](/acme/support-bot/traces?filter=tags%20%40%3E%20x) and [Bad](/%09/evil.example)"
      }
    />,
  );
  expect(screen.getByRole("link", { name: "Filtered" })).toHaveAttribute(
    "href",
    "/acme/support-bot/traces?filter=tags%20%40%3E%20x",
  );
  expect(screen.queryByRole("link", { name: "Bad" })).toBeNull();
});
