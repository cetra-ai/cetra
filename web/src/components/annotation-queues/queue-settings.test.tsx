import { screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { HttpResponse, http } from "msw";
import { expect, it } from "vitest";
import { server } from "@/mocks/node";
import { renderApp } from "@/test/render";
import { serveAnnotationDefinitions } from "@/test/score-definitions";
import queueFixture from "../../../../fixtures/api/static/annotation-queue.json";
import projectFixture from "../../../../fixtures/api/static/project.json";

it("leaves Edit and Delete queue disabled for a viewer", async () => {
  const user = userEvent.setup();
  server.use(
    http.get("/api/v1/projects/:project", () =>
      HttpResponse.json({ ...projectFixture, role: "viewer" }),
    ),
  );
  await renderApp(`/acme/support-bot/annotation-queues/${queueFixture.id}`);

  await user.click(await screen.findByRole("tab", { name: "Settings" }));

  expect(await screen.findByRole("button", { name: "Edit" })).toBeDisabled();
  expect(screen.getByRole("button", { name: "Delete queue" })).toBeDisabled();
});

it("lists attached score definitions in review order", async () => {
  const user = userEvent.setup();
  server.use(
    http.get("/api/v1/projects/:project/annotation-queues/:id", () =>
      HttpResponse.json({
        ...queueFixture,
        definition_ids: [
          "01900000-0000-7000-8000-000000000601",
          "01900000-0000-7000-8000-000000000602",
          "01900000-0000-7000-8000-000000000603",
        ],
      }),
    ),
  );
  serveAnnotationDefinitions();
  await renderApp(`/acme/support-bot/annotation-queues/${queueFixture.id}`);

  await user.click(await screen.findByRole("tab", { name: "Settings" }));

  expect(await screen.findByText("helpfulness")).toBeInTheDocument();
  expect(screen.getByText("resolved")).toBeInTheDocument();
  expect(screen.getByText("tone")).toBeInTheDocument();
  expect(screen.getByText("3 in review order")).toBeInTheDocument();
});
