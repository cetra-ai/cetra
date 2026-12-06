import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import {
  createMemoryHistory,
  createRootRoute,
  createRouter,
  RouterProvider,
} from "@tanstack/react-router";
import { render, screen } from "@testing-library/react";
import { expect, it } from "vitest";
import type { Schema } from "@/api/types";
import { contextLine, Transcript } from "@/components/assistant/transcript";
import { ProjectProvider } from "@/components/shell/project-context";
import type { Bubble } from "@/lib/assistant/transcript";

it("reads a question's context as one line", () => {
  expect(contextLine({ page: "traces", range: "7d" })).toBe("on Traces · Last 7 days");
  expect(contextLine({ page: "traces", query: "SELECT 1" })).toContain("on Traces · ");
  expect(contextLine(undefined)).toBe("");
});

it("mutes the narration before a step, and offers to copy the answer after it", async () => {
  const bubbles: Bubble[] = [
    {
      role: "user",
      seq: 1,
      text: "Which prompt got worse?",
      context: { page: "traces", range: "7d" },
    },
    {
      role: "assistant",
      status: "complete",
      seqs: [2, 3, 4],
      feedbackSeq: 4,
      blocks: [
        { type: "text", text: "I'll compare the releases." },
        {
          type: "step",
          step: {
            id: "call_1",
            name: "query_sql",
            arguments: { query: "SELECT 1" },
            result: { ok: true, rows: 2, size_bytes: 10 },
          },
        },
        { type: "text", text: "**v13 got worse.**" },
      ],
    } as Bubble,
  ];
  const router = createRouter({
    routeTree: createRootRoute({
      component: () => (
        <ProjectProvider
          value={{
            org: "acme",
            project: "support-bot",
            ref: "acme/support-bot",
            data: {} as Schema<"Project">,
          }}
        >
          <Transcript
            org="acme"
            project="support-bot"
            conversationId="c1"
            bubbles={bubbles}
            empty={null}
          />
        </ProjectProvider>
      ),
    }),
    history: createMemoryHistory({ initialEntries: ["/"] }),
  });
  render(
    <QueryClientProvider client={new QueryClient()}>
      <RouterProvider router={router} />
    </QueryClientProvider>,
  );
  await router.load();

  expect(await screen.findByText("on Traces · Last 7 days")).toBeInTheDocument();
  expect(screen.getByText("I'll compare the releases.").closest("[data-narration]")).not.toBeNull();
  expect(screen.getByText("v13 got worse.").closest("[data-narration]")).toBeNull();
  expect(screen.getByRole("button", { name: "Copy answer" })).toBeInTheDocument();
});
