import { screen, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { HttpResponse, http } from "msw";
import { afterEach, expect, it, vi } from "vitest";
import { setCurrentConversation } from "@/lib/assistant/panel";
import { resetEmbedModeForTests } from "@/lib/embed";
import { assistantHandlers } from "@/mocks/assistant";
import { server } from "@/mocks/node";
import { STORAGE_PREFIX } from "@/product";
import { renderApp } from "@/test/render";

const STORY_CONVERSATION_ID = "01900000-0000-7000-8000-000000570801";

afterEach(() => {
  setCurrentConversation("acme/support-bot", undefined);
  resetEmbedModeForTests();
  localStorage.clear();
});

it("throws notFound when isEmbedMode() is false", async () => {
  resetEmbedModeForTests(false);

  await renderApp(`/acme/support-bot/embed/assistant?conversation=${STORY_CONVERSATION_ID}`);

  expect(screen.getByRole("heading", { name: "Page not found" })).toBeInTheDocument();
  expect(screen.queryByRole("region", { name: "Assistant" })).not.toBeInTheDocument();
});

it('renders AssistantPanel with layout="embed", hides the Close button, selects the conversation from ?conversation=, and shows Traces 7d context rather than /embed/assistant', async () => {
  resetEmbedModeForTests(true);
  server.use(...assistantHandlers(0));

  await renderApp(`/acme/support-bot/embed/assistant?conversation=${STORY_CONVERSATION_ID}`);

  const region = await screen.findByRole("region", { name: "Assistant" });
  expect(
    await within(region).findByText("Which of our prompts got worse this week?"),
  ).toBeInTheDocument();
  expect(within(region).getByRole("button", { name: "New chat" })).toBeInTheDocument();
  expect(
    within(region).queryByRole("button", { name: "Close the assistant" }),
  ).not.toBeInTheDocument();

  const contextList = within(region).getByRole("list", { name: "Page context" });
  expect(contextList).toHaveTextContent("Traces");
  expect(contextList).toHaveTextContent("7d");
  expect(contextList).not.toHaveTextContent("/embed/assistant");
  expect(
    localStorage.getItem(`${STORAGE_PREFIX}assistant.conversation.acme/support-bot`),
  ).toBeNull();
});

it("does not render TopBar, DemoBanner, or ProjectSidebar in embed mode", async () => {
  resetEmbedModeForTests(true);
  server.use(
    ...assistantHandlers(0),
    http.get("/api/auth/me", () =>
      HttpResponse.json({
        user: {
          id: "01900000-0000-7000-8000-000000000100",
          email: "ada@example.com",
          name: "Ada Example",
          is_instance_admin: false,
        },
        orgs: [
          {
            id: "01900000-0000-7000-8000-000000000010",
            slug: "acme",
            name: "Acme",
            role: "viewer",
            demo: true,
          },
        ],
      }),
    ),
  );

  await renderApp(`/acme/support-bot/embed/assistant?conversation=${STORY_CONVERSATION_ID}`);

  await screen.findByRole("region", { name: "Assistant" });
  expect(screen.queryByRole("navigation", { name: "Breadcrumb" })).not.toBeInTheDocument();
  expect(screen.queryByRole("status", { name: "Demo" })).not.toBeInTheDocument();
  expect(document.querySelector("[data-slot='sidebar']")).not.toBeInTheDocument();
  expect(screen.queryByRole("link", { name: "Traces" })).not.toBeInTheDocument();
});

it("blocks New chat in embed mode without creating a conversation", async () => {
  const user = userEvent.setup();
  const created = vi.fn();
  resetEmbedModeForTests(true);
  server.use(
    ...assistantHandlers(0),
    http.post("/api/v1/projects/:project/assistant/conversations", () => {
      created();
      return HttpResponse.json({}, { status: 201 });
    }),
  );

  await renderApp(`/acme/support-bot/embed/assistant?conversation=${STORY_CONVERSATION_ID}`);

  const region = await screen.findByRole("region", { name: "Assistant" });
  expect(
    await within(region).findByText("Which of our prompts got worse this week?"),
  ).toBeInTheDocument();

  await user.click(within(region).getByRole("button", { name: "New chat" }));

  expect(created).not.toHaveBeenCalled();
  expect(
    within(region).getByRole("button", {
      name: "Chats: Which of our prompts got worse this week?",
    }),
  ).toBeInTheDocument();
});
