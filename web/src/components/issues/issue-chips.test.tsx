import { screen, within } from "@testing-library/react";
import { HttpResponse, http } from "msw";
import { afterEach, describe, expect, it } from "vitest";
import { server } from "@/mocks/node";
import { renderApp } from "@/test/render";

const TRACE = "a1000000000000000000000000000001";
const OPEN = "01900000-0000-7000-8000-0000000000a1";
const RESOLVED = "01900000-0000-7000-8000-0000000000a2";
const LONG = "01900000-0000-7000-8000-0000000000a3";
const LONG_TITLE = "The payments tool timed out while retrying the order after a reset";

const BASE = {
  project_id: "01900000-0000-7000-8000-000000000001",
  target: { type: "trace", trace_id: TRACE },
  deleted: false,
  created_at: "2026-01-01T10:11:00.000000000Z",
  updated_at: "2026-01-01T10:11:00.000000000Z",
  ingest_time: "2026-01-01T10:11:00.000000000Z",
};

function issueScore(issueId: string, index: number, spanId?: string) {
  return {
    ...BASE,
    score_id: `01900000-0000-7000-8000-0000000003${index}0`,
    name: `issue:${issueId}`,
    value: { data_type: "numeric", value: 1 },
    source: "issue",
    ...(spanId === undefined ? {} : { metadata: { "cetra.issue.span_id": spanId } }),
  };
}

function issue(id: string, title: string, state: string) {
  return {
    id,
    project_id: BASE.project_id,
    source_id: "01900000-0000-7000-8000-0000000000b1",
    source_name: "Errors",
    kind: "error",
    score_name: `issue:${id}`,
    title,
    description: null,
    state,
    regressed: false,
    merged_into: null,
    merged_from: [],
    first_seen: 1,
    last_seen: 2,
    count: 1,
    users: 1,
  };
}

/**
 * Answers the trace's issue scores with `issueIds` (each from the span `spans` gives it at the same
 * position, if any), and the issues named with `issues`.
 */
function serveTraceIssues(
  issueIds: string[],
  issues: { id: string }[],
  spans: (string | undefined)[] = [],
) {
  server.use(
    http.get("/api/v1/projects/:project/scores", ({ request }) => {
      const url = new URL(request.url);
      const data =
        url.searchParams.get("source") === "issue"
          ? issueIds.map((id, index) => issueScore(id, index, spans[index]))
          : [];
      return HttpResponse.json({ data, next_cursor: null });
    }),
    http.get("/api/v1/projects/:project/issues", ({ request }) => {
      const ids = new URL(request.url).searchParams.get("ids")?.split(",") ?? [];
      const data = issues.filter((item) => ids.includes(item.id));
      return HttpResponse.json({ data, next_cursor: null });
    }),
  );
}

afterEach(() => {
  server.resetHandlers();
});

describe("issue chips on a trace", () => {
  it("shows one chip per issue of the trace, linked to the issue page", async () => {
    serveTraceIssues(
      [OPEN, RESOLVED],
      [issue(OPEN, "Tool timeout", "open"), issue(RESOLVED, "Bad JSON from the model", "resolved")],
    );
    await renderApp(`/acme/support-bot/traces/${TRACE}`);
    const header = await screen.findByRole("region", { name: "Trace" });

    const open = await within(header).findByRole("link", { name: "Tool timeout" });
    expect(open).toHaveAttribute("href", `/acme/support-bot/issues/${OPEN}`);
    const resolved = within(header).getByRole("link", { name: "Bad JSON from the model" });
    expect(resolved).toHaveAttribute("href", `/acme/support-bot/issues/${RESOLVED}`);
  });

  it("cuts a title longer than 40 characters to 39 and an ellipsis", async () => {
    serveTraceIssues([LONG], [issue(LONG, LONG_TITLE, "open")]);
    await renderApp(`/acme/support-bot/traces/${TRACE}`);
    const header = await screen.findByRole("region", { name: "Trace" });

    const chip = await within(header).findByRole("link", { name: `${LONG_TITLE.slice(0, 39)}…` });
    expect(chip).toHaveAttribute("title", LONG_TITLE);
    expect(within(header).queryByText(LONG_TITLE)).not.toBeInTheDocument();
  });

  it("renders no chips when the trace has no issue scores", async () => {
    serveTraceIssues([], []);
    await renderApp(`/acme/support-bot/traces/${TRACE}`);
    const header = await screen.findByRole("region", { name: "Trace" });

    expect(within(header).queryByRole("link", { name: /issue/i })).not.toBeInTheDocument();
    expect(within(header).queryByRole("link", { name: "Tool timeout" })).not.toBeInTheDocument();
  });
});

const LLM_SPAN = "b100000000000012";
const ROOT_SPAN = "b100000000000011";

/** An issue seen first an hour ago, with counts over the last 24 hours. */
function recentIssue(id: string, title: string, state: string) {
  return {
    ...issue(id, title, state),
    first_seen: new Date(Date.now() - 60 * 60 * 1000).toISOString(),
    count: 37,
    users: 12,
  };
}

describe("issue cards on a span", () => {
  it("shows the issues whose occurrence came from the open span, with counts and a 14-day trend", async () => {
    serveTraceIssues(
      [OPEN, RESOLVED],
      [recentIssue(OPEN, "Tool timeout", "open"), recentIssue(RESOLVED, "Bad JSON", "resolved")],
      [LLM_SPAN, ROOT_SPAN],
    );
    server.use(
      http.get("/api/v1/projects/:project/issues/:id/occurrences", () =>
        HttpResponse.json({
          days: [{ day: new Date().toISOString().slice(0, 10), count: 37, users: 12 }],
          examples: [],
        }),
      ),
    );
    await renderApp(`/acme/support-bot/traces/${TRACE}?span=${LLM_SPAN}`);

    const cards = await screen.findByRole("list", { name: "Issues of this span" });
    const card = within(cards).getByRole("link", { name: /Tool timeout/ });
    expect(card).toHaveAttribute("href", `/acme/support-bot/issues/${OPEN}`);
    expect(card).toHaveTextContent("37 in 24 h · 12 users · first seen 1h ago");
    expect(within(cards).queryByText("Bad JSON")).not.toBeInTheDocument();
    const trend = await within(card).findByTestId("span-issue-trend");
    expect(trend.children).toHaveLength(14);
  });

  it("shows a state badge on an issue that is not open", async () => {
    serveTraceIssues([RESOLVED], [recentIssue(RESOLVED, "Bad JSON", "resolved")], [ROOT_SPAN]);
    await renderApp(`/acme/support-bot/traces/${TRACE}?span=${ROOT_SPAN}`);

    const cards = await screen.findByRole("list", { name: "Issues of this span" });
    expect(within(cards).getByText("Resolved")).toBeInTheDocument();
  });

  it("shows no card for an occurrence that names no span, and keeps the trace chip", async () => {
    serveTraceIssues([OPEN], [recentIssue(OPEN, "Tool timeout", "open")]);
    await renderApp(`/acme/support-bot/traces/${TRACE}?span=${LLM_SPAN}`);
    const header = await screen.findByRole("region", { name: "Trace" });

    expect(await within(header).findByRole("link", { name: "Tool timeout" })).toBeInTheDocument();
    expect(screen.queryByRole("list", { name: "Issues of this span" })).not.toBeInTheDocument();
  });
});
