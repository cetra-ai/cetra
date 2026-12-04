import { act, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { HttpResponse, http } from "msw";
import { expect, it } from "vitest";
import type { Schema } from "@/api/types";
import { deltaText } from "@/lib/experiments";
import { server } from "@/mocks/node";
import { problemResponse } from "@/test/problem";
import { renderApp } from "@/test/render";
import comparisonFixture from "../../../../../../fixtures/api/static/experiment-comparison.json";

const BASELINE_ID = "01900000-0000-7000-8000-000000000e01";
const CANDIDATE_ID = "01900000-0000-7000-8000-000000000e02";
const COMPARE_URL = `/acme/support-bot/experiments/compare?ids=${BASELINE_ID},${CANDIDATE_ID}`;
const COMPARE_PATH = "/api/v1/projects/:project/experiments/compare";

function fixtureRow(index: number) {
  const row = comparisonFixture.rows[index];
  if (!row) {
    throw new Error(`the comparison fixture has no row ${index}`);
  }
  return row;
}

function candidateScore(name: string) {
  const score = comparisonFixture.experiments[1]?.scores.find(
    (candidate) => candidate.name === name,
  );
  if (!score) {
    throw new Error(`the comparison fixture has no candidate score ${name}`);
  }
  return score;
}

it("shows the scores with deltas", async () => {
  await renderApp(COMPARE_URL);

  const table = await screen.findByRole("table", { name: "Scores" });
  expect(within(table).getByText("Baseline")).toBeInTheDocument();
  expect(within(table).getByRole("link", { name: "candidate" })).toBeInTheDocument();
  for (const [name, entry] of Object.entries(comparisonFixture.deltas[0]?.scores ?? {})) {
    const score = candidateScore(name);
    const text = deltaText(entry.delta, score.data_type as Schema<"ScoreSummary">["data_type"]);
    expect(within(table).getAllByText(text).length).toBeGreaterThan(0);
    expect(within(table).getAllByText("versus baseline").length).toBeGreaterThan(0);
    expect(within(table).getAllByTitle(`${entry.regressed} regressed`).length).toBeGreaterThan(0);
  }
  expect(within(table).queryByText(/^n = /)).toBeNull();
  expect(screen.getByText("items · 3 compared")).toBeInTheDocument();
});

it("shows a column header on one line, with the metadata the name does not hold", async () => {
  await renderApp(COMPARE_URL);

  const table = await screen.findByRole("table", { name: "Scores" });
  const header = within(table)
    .getByRole("link", { name: "candidate" })
    .closest("th") as HTMLElement;
  expect(within(header).getByTitle("model")).toHaveTextContent("· gpt-5-mini");
  expect(within(header).getByTitle("prompt")).toHaveTextContent("· v2");
});

it("bolds a score row that changed, and mutes one that did not", async () => {
  server.use(
    http.get(COMPARE_PATH, () =>
      HttpResponse.json({
        ...comparisonFixture,
        deltas: comparisonFixture.deltas.map((entry) => ({
          ...entry,
          scores: {
            ...entry.scores,
            quality: { delta: 0, n_compared: 3, improved: 0, regressed: 0 },
          },
        })),
      }),
    ),
  );
  await renderApp(COMPARE_URL);

  const table = await screen.findByRole("table", { name: "Scores" });
  const exact = within(table).getByRole("cell", { name: "exact" });
  const quality = within(table).getByRole("cell", { name: "quality" });
  expect(exact).toHaveClass("font-semibold");
  expect(exact.closest("tr")).toHaveAttribute("data-changed");
  expect(quality.closest("tr")).not.toHaveAttribute("data-changed");
  expect(quality.closest("tr")).toHaveClass("text-muted-foreground");
  expect(within(quality.closest("tr") as HTMLElement).getByText("no change")).toBeInTheDocument();
  expect(within(exact.closest("tr") as HTMLElement).queryByText("no change")).toBeNull();
});

it("leaves out a regressed count of zero", async () => {
  server.use(
    http.get(COMPARE_PATH, () =>
      HttpResponse.json({
        ...comparisonFixture,
        deltas: comparisonFixture.deltas.map((entry) => ({
          ...entry,
          scores: {
            ...entry.scores,
            exact: { delta: 0.2, n_compared: 3, improved: 2, regressed: 0 },
          },
        })),
      }),
    ),
  );
  await renderApp(COMPARE_URL);

  const table = await screen.findByRole("table", { name: "Scores" });
  const row = within(table).getByRole("cell", { name: "exact" }).closest("tr") as HTMLElement;
  expect(within(row).getByTitle("2 improved")).toHaveTextContent("▲ 2");
  expect(within(row).queryByTitle("0 regressed")).toBeNull();
});

it("marks regressed cells with a down arrow and a red tint", async () => {
  await renderApp(COMPARE_URL);

  const table = await screen.findByRole("table", { name: "Items" });
  const regressedRow = within(table)
    .getByText(/Can I export my traces/)
    .closest("tr") as HTMLElement;
  const plainRow = within(table)
    .getByText(/Which plans include SSO/)
    .closest("tr") as HTMLElement;
  const marker = within(regressedRow).getByTitle("Regressed");
  expect(marker).toHaveTextContent("▼");
  expect(within(marker).getByText("Regressed")).toHaveClass("sr-only");
  expect(marker.closest("td")).toHaveClass("bg-status-error/10");
  expect(within(plainRow).queryByTitle("Regressed")).toBeNull();
  expect(within(plainRow).queryByTitle("Improved")).toBeNull();
});

it("marks improved cells with an up arrow and a green tint", async () => {
  const improvedRow = comparisonFixture.rows[2];
  const candidate = improvedRow?.cells.find((cell) => cell.experiment_id === CANDIDATE_ID);
  if (!improvedRow || !candidate) {
    throw new Error("the comparison fixture has no candidate cell for the third item");
  }
  server.use(
    http.get(COMPARE_PATH, () =>
      HttpResponse.json({
        ...comparisonFixture,
        rows: comparisonFixture.rows.map((row) =>
          row === improvedRow
            ? {
                ...row,
                cells: row.cells.map((cell) =>
                  cell === candidate ? { ...cell, improved: true } : cell,
                ),
              }
            : row,
        ),
        deltas: comparisonFixture.deltas.map((entry) => ({ ...entry, improved_items: 1 })),
      }),
    ),
  );

  await renderApp(COMPARE_URL);

  const table = await screen.findByRole("table", { name: "Items" });
  const row = within(table)
    .getByText(/Which plans include SSO/)
    .closest("tr") as HTMLElement;
  const marker = within(row).getByTitle("Improved");
  expect(marker).toHaveTextContent("▲");
  expect(marker.closest("td")).toHaveClass("bg-status-ok/10");
});

it("passes the threshold and the only filter", async () => {
  const user = userEvent.setup();
  const requested: URLSearchParams[] = [];
  server.use(
    http.get(COMPARE_PATH, ({ request }) => {
      requested.push(new URL(request.url).searchParams);
      return HttpResponse.json(comparisonFixture);
    }),
  );
  const { router } = await renderApp(COMPARE_URL);
  await screen.findByRole("table", { name: "Items" });

  const input = screen.getByRole("spinbutton", { name: "Regression threshold" });
  await user.clear(input);
  await user.type(input, "0.25");
  await user.click(screen.getByRole("button", { name: "Regressed" }));

  await waitFor(() =>
    expect(
      requested.some(
        (params) => params.get("threshold") === "0.25" && params.get("only") === "regressed",
      ),
    ).toBe(true),
  );
  await waitFor(() => expect(router.state.location.href).toContain("threshold=0.25"));
  expect(router.state.location.href).toContain("only=regressed");
});

it("reads the threshold and the only filter from the URL", async () => {
  const requested: URLSearchParams[] = [];
  server.use(
    http.get(COMPARE_PATH, ({ request }) => {
      requested.push(new URL(request.url).searchParams);
      return HttpResponse.json(comparisonFixture);
    }),
  );

  await renderApp(`${COMPARE_URL}&threshold=0.25&only=regressed`);

  await screen.findByRole("table", { name: "Items" });
  expect(requested.at(-1)?.get("threshold")).toBe("0.25");
  expect(requested.at(-1)?.get("only")).toBe("regressed");
  expect(screen.getByRole("spinbutton", { name: "Regression threshold" })).toHaveValue(0.25);
  expect(screen.getByRole("button", { name: "Regressed" })).toHaveAttribute("aria-pressed", "true");
});

it("updates the threshold field when the URL changes", async () => {
  const { router } = await renderApp(COMPARE_URL);
  const input = await screen.findByRole("spinbutton", { name: "Regression threshold" });

  await act(() =>
    router.navigate({
      to: "/$org/$project/experiments/compare",
      params: { org: "acme", project: "support-bot" },
      search: { ids: `${BASELINE_ID},${CANDIDATE_ID}`, threshold: 0.4 },
    }),
  );

  await waitFor(() => expect(input).toHaveValue(0.4));
});

it("says so when the regressed filter has no rows and no next page", async () => {
  server.use(
    http.get(COMPARE_PATH, () =>
      HttpResponse.json({ ...comparisonFixture, rows: [], next_cursor: null }),
    ),
  );

  await renderApp(`${COMPARE_URL}&only=regressed`);

  expect(await screen.findByText("No regressions at this threshold")).toBeInTheDocument();
  expect(screen.queryByRole("button", { name: "Load more" })).toBeNull();
});

it("shows Load more instead of the empty message when a page has a cursor", async () => {
  server.use(
    http.get(COMPARE_PATH, () =>
      HttpResponse.json({ ...comparisonFixture, rows: [], next_cursor: "page-2" }),
    ),
  );

  await renderApp(`${COMPARE_URL}&only=regressed`);

  expect(await screen.findByRole("button", { name: "Load more" })).toBeInTheDocument();
  expect(screen.queryByText("No regressions at this threshold")).toBeNull();
});

it("marks an out-of-range threshold", async () => {
  const user = userEvent.setup();
  await renderApp(COMPARE_URL);
  const input = await screen.findByRole("spinbutton", { name: "Regression threshold" });

  await user.clear(input);
  await user.type(input, "2000");

  expect(input).toHaveAttribute("aria-invalid", "true");
  expect(screen.getByText("Between 0 and 1000")).toBeInTheDocument();
});

it("keeps the rows and shows the error when Load more fails", async () => {
  const user = userEvent.setup();
  server.use(
    http.get(COMPARE_PATH, ({ request }) => {
      if (new URL(request.url).searchParams.get("cursor")) {
        return problemResponse(500, "internal", { detail: "the next page broke" });
      }
      return HttpResponse.json({ ...comparisonFixture, next_cursor: "page-2" });
    }),
  );
  await renderApp(COMPARE_URL);
  await screen.findByRole("table", { name: "Items" });

  await user.click(screen.getByRole("button", { name: "Load more" }));

  expect(await screen.findByRole("alert")).toHaveTextContent("the next page broke");
  expect(screen.getByRole("table", { name: "Items" })).toBeInTheDocument();
});

it("shows the version warning with experiment names", async () => {
  const warning = `experiments use different dataset versions: ${BASELINE_ID} at version 1, ${CANDIDATE_ID} at version 2`;
  server.use(
    http.get(COMPARE_PATH, () => HttpResponse.json({ ...comparisonFixture, warnings: [warning] })),
  );

  await renderApp(COMPARE_URL);

  expect(
    await screen.findByText(
      "experiments use different dataset versions: baseline at version 1, candidate at version 2",
    ),
  ).toHaveAttribute("role", "status");
});

it("shows the item-set warnings with experiment names and singular grammar", async () => {
  const left = `${CANDIDATE_ID}: 1 items are left out of the deltas (missing or failed in one of the two)`;
  const missing = "1 items have no result in the baseline";
  const plural = `${CANDIDATE_ID}: 2 items are left out of the deltas`;
  server.use(
    http.get(COMPARE_PATH, () =>
      HttpResponse.json({ ...comparisonFixture, warnings: [missing, left, plural] }),
    ),
  );

  await renderApp(COMPARE_URL);

  expect(
    await screen.findByText(
      "candidate: 1 item is left out of the deltas (missing or failed in one of the two)",
    ),
  ).toHaveAttribute("role", "status");
  expect(screen.getByText("1 item has no result in the baseline")).toHaveAttribute(
    "role",
    "status",
  );
  expect(screen.getByText("candidate: 2 items are left out of the deltas")).toHaveAttribute(
    "role",
    "status",
  );
});

it("matches cells by experiment id", async () => {
  // Only the candidate has a cell for this item; it is listed first to rule out matching by position.
  const candidateCell = fixtureRow(1).cells.find((cell) => cell.experiment_id === CANDIDATE_ID);
  const candidateOnly = { ...fixtureRow(1), cells: candidateCell ? [candidateCell] : [] };
  server.use(
    http.get(COMPARE_PATH, () =>
      HttpResponse.json({ ...comparisonFixture, rows: [candidateOnly] }),
    ),
  );

  await renderApp(COMPARE_URL);

  const table = await screen.findByRole("table", { name: "Items" });
  const row = within(table)
    .getByText(/Can I export my traces/)
    .closest("tr") as HTMLElement;
  expect(within(row).getByText("Not run")).toBeInTheDocument();
  expect(within(row).getByText(/"answer":"No\./)).toBeInTheDocument();
});

it("explains a refused comparison", async () => {
  server.use(
    http.get(COMPARE_PATH, () =>
      problemResponse(400, "invalid_request", {
        detail: "the experiments belong to different datasets",
      }),
    ),
  );

  await renderApp(COMPARE_URL);

  expect(
    await screen.findByText("the experiments belong to different datasets"),
  ).toBeInTheDocument();
  expect(
    screen
      .getAllByRole("link", { name: "Experiments" })
      .some((link) => link.getAttribute("href") === "/acme/support-bot/experiments"),
  ).toBe(true);
});

it("explains a hidden experiment", async () => {
  server.use(
    http.get(COMPARE_PATH, () =>
      problemResponse(404, "not_found", { detail: "no such experiment" }),
    ),
  );

  await renderApp(COMPARE_URL);

  expect(
    await screen.findByText(
      "One of these experiments was not found. It may have been deleted or be outside your plan's data window.",
    ),
  ).toBeInTheDocument();
});

it("asks for a selection without ids", async () => {
  await renderApp("/acme/support-bot/experiments/compare");

  expect(await screen.findByText("Pick experiments to compare")).toBeInTheDocument();
  expect(screen.getByRole("link", { name: "Go to Experiments" })).toHaveAttribute(
    "href",
    "/acme/support-bot/experiments",
  );
});

it("shows an item's changed scores only, and counts the baseline's passing scores", async () => {
  await renderApp(COMPARE_URL);

  const table = await screen.findByRole("table", { name: "Items" });
  const changed = within(table)
    .getByText(/Can I export my traces/)
    .closest("tr") as HTMLElement;
  const [, baseline, candidate] = within(changed).getAllByRole("cell").slice(2) as HTMLElement[];
  expect(within(baseline as HTMLElement).getByText("quality 0.500")).toBeInTheDocument();
  expect(within(baseline as HTMLElement).getByText("1 pass")).toBeInTheDocument();
  expect(within(baseline as HTMLElement).queryByText(/^exact/)).toBeNull();
  expect(within(candidate as HTMLElement).getByText("exact pass → fail")).toBeInTheDocument();
  expect(within(candidate as HTMLElement).getByText("quality 0.500 → 0.000")).toBeInTheDocument();

  const same = within(table)
    .getByText(/Which plans include SSO/)
    .closest("tr") as HTMLElement;
  expect(within(same).getByText("no change")).toBeInTheDocument();
  expect(within(same).queryByText(/→/)).toBeNull();
});

it("is not the experiment page", async () => {
  await renderApp(COMPARE_URL);

  expect(await screen.findByRole("heading", { name: "Compare experiments" })).toBeInTheDocument();
});

it("sets the only filter from the improved and regressed counts", async () => {
  const user = userEvent.setup();
  const { router } = await renderApp(COMPARE_URL);
  await screen.findByRole("table", { name: "Items" });

  await user.click(screen.getByRole("button", { name: "1 regressed" }));

  await waitFor(() => expect(router.state.location.href).toContain("only=regressed"));
  expect(screen.getByRole("button", { name: "Regressed" })).toHaveAttribute("aria-pressed", "true");
});

it("opens the item from a row click and steps with the arrow keys", async () => {
  const user = userEvent.setup();
  const { router } = await renderApp(COMPARE_URL);
  const table = await screen.findByRole("table", { name: "Items" });

  await user.click(within(table).getByText(/Can I export my traces/));

  const dialog = await screen.findByRole("dialog");
  expect(within(dialog).getByRole("region", { name: "Input" })).toBeInTheDocument();
  expect(new URL(router.state.location.href, "http://app.test").searchParams.get("item")).toBe(
    fixtureRow(1).dataset_item_id,
  );

  await user.keyboard("{ArrowDown}");

  await waitFor(() =>
    expect(new URL(router.state.location.href, "http://app.test").searchParams.get("item")).toBe(
      fixtureRow(2).dataset_item_id,
    ),
  );
});

it("shows the output diff in a candidate column of the item view", async () => {
  const user = userEvent.setup();
  await renderApp(`${COMPARE_URL}&item=${fixtureRow(1).dataset_item_id}`);

  const dialog = await screen.findByRole("dialog");
  const toggle = within(dialog).getAllByRole("button", { name: "Diff vs baseline" })[0];
  expect(toggle).toHaveAttribute("aria-pressed", "false");
  await user.click(toggle as HTMLElement);
  expect(toggle).toHaveAttribute("aria-pressed", "true");
});

it("closes the item view and drops the item from the URL", async () => {
  const user = userEvent.setup();
  const { router } = await renderApp(`${COMPARE_URL}&item=${fixtureRow(0).dataset_item_id}`);

  await screen.findByRole("dialog");
  await user.keyboard("{Escape}");

  await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
  expect(
    new URL(router.state.location.href, "http://app.test").searchParams.get("item"),
  ).toBeNull();
});
