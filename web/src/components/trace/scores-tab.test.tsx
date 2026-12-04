import { fireEvent, screen, within } from "@testing-library/react";
import { HttpResponse, http } from "msw";
import { afterEach, describe, expect, it } from "vitest";
import { resetEmbedModeForTests } from "@/lib/embed";
import { server } from "@/mocks/node";
import { renderApp } from "@/test/render";

const TRACE = "a1000000000000000000000000000001";
const SPAN = "b100000000000014";

describe("scores tab", () => {
  afterEach(() => {
    resetEmbedModeForTests();
  });

  it("keeps only the name, value and reason columns in a preview", async () => {
    resetEmbedModeForTests(true);
    await renderApp(`/acme/support-bot/traces?mock=fixtures&trace=${TRACE}&span=${SPAN}`);
    const panel = await screen.findByRole("region", { name: "Span" });
    fireEvent.mouseDown(within(panel).getByRole("tab", { name: "Scores" }));
    expect(await within(panel).findByText("tone")).toBeInTheDocument();
    const headers = within(within(panel).getByRole("tabpanel")).getAllByRole("columnheader");
    expect([...new Set(headers.map((header) => header.textContent))]).toEqual([
      "Name",
      "Value",
      "Reason",
    ]);
  });

  it("lists the trace and span scores for the selected span", async () => {
    await renderApp(`/acme/support-bot/traces?mock=fixtures&trace=${TRACE}&span=${SPAN}`);
    const panel = await screen.findByRole("region", { name: "Span" });
    fireEvent.mouseDown(within(panel).getByRole("tab", { name: "Scores" }));

    expect(await within(panel).findByText("tone")).toBeInTheDocument();
    const scores = within(panel).getByRole("tabpanel");
    expect(within(scores).getByText("friendly")).toBeInTheDocument();
    expect(within(scores).getByRole("heading", { name: "On this trace" })).toBeInTheDocument();
    expect(within(scores).getAllByText("helpfulness")).toHaveLength(2);
    expect(within(scores).getByText("0.900")).toBeInTheDocument();
    expect(within(scores).getByText("0.500")).toBeInTheDocument();
    expect(within(scores).getAllByText("llm_judge").length).toBeGreaterThan(0);
    expect(within(scores).getByText("api")).toBeInTheDocument();
    expect(within(scores).getByText("Resolved the question with tool data.")).toBeInTheDocument();
  });

  it("links an evaluator score to its judge trace only", async () => {
    await renderApp(`/acme/support-bot/traces?mock=fixtures&trace=${TRACE}&span=${SPAN}`);
    const panel = await screen.findByRole("region", { name: "Span" });
    fireEvent.mouseDown(within(panel).getByRole("tab", { name: "Scores" }));
    expect(await within(panel).findByText("tone")).toBeInTheDocument();

    // Only the helpfulness score from the LLM judge carries a judge trace; the human, API and
    // span-level judge scores do not.
    const links = within(panel).getAllByRole("link", { name: "View judge trace" });
    expect(links).toHaveLength(1);
    expect(links[0]).toHaveAttribute(
      "href",
      "/acme/support-bot/traces/a1000000000000000000000000000005",
    );
  });

  it("does not list issue occurrences", async () => {
    const base = {
      project_id: "01900000-0000-7000-8000-000000000001",
      target: { type: "trace", trace_id: TRACE },
      deleted: false,
      created_at: "2026-01-01T10:11:00.000000000Z",
      updated_at: "2026-01-01T10:11:00.000000000Z",
      ingest_time: "2026-01-01T10:11:00.000000000Z",
    };
    server.use(
      http.get("/api/v1/projects/:project/scores", () =>
        HttpResponse.json({
          data: [
            {
              ...base,
              score_id: "01900000-0000-7000-8000-0000000003f1",
              name: "issue:4f2a9c",
              value: { data_type: "numeric", value: 1 },
              source: "issue",
            },
            {
              ...base,
              score_id: "01900000-0000-7000-8000-0000000003f2",
              name: "accuracy",
              value: { data_type: "numeric", value: 0.5 },
              source: "api",
            },
          ],
          next_cursor: null,
        }),
      ),
    );
    await renderApp(`/acme/support-bot/traces?mock=fixtures&trace=${TRACE}`);
    const panel = await screen.findByRole("region", { name: "Span" });
    fireEvent.mouseDown(within(panel).getByRole("tab", { name: "Scores" }));

    expect(await within(panel).findByText("accuracy")).toBeInTheDocument();
    expect(within(panel).queryByText("issue:4f2a9c")).not.toBeInTheDocument();
  });

  it("says there are no scores when both groups are empty", async () => {
    server.use(
      http.get("/api/v1/projects/:project/scores", () =>
        HttpResponse.json({ data: [], next_cursor: null }),
      ),
    );
    await renderApp(`/acme/support-bot/traces?mock=fixtures&trace=${TRACE}`);
    const panel = await screen.findByRole("region", { name: "Span" });
    fireEvent.mouseDown(within(panel).getByRole("tab", { name: "Scores" }));
    expect(await within(panel).findByText("No scores")).toBeInTheDocument();
  });
});
