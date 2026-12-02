import { fireEvent, screen, waitFor, within } from "@testing-library/react";
import { HttpResponse, http } from "msw";
import { afterEach, beforeEach, expect, it } from "vitest";
import { server } from "@/mocks/node";
import { STORAGE_PREFIX } from "@/product";
import { openMenu, typeMessage } from "@/test/assistant";
import { problemResponse } from "@/test/problem";
import { renderApp } from "@/test/render";
import { recordRequests } from "@/test/requests";
import { turnStream } from "@/test/turn-stream";
import conversations from "../../../../fixtures/api/responses/assistant-conversations.json";
import meDocument from "../../../../fixtures/api/static/me.json";
import projectDocument from "../../../../fixtures/api/static/project.json";

const DESKTOP_WIDTH = window.innerWidth;
const DESKTOP_HEIGHT = window.innerHeight;
const PROJECT = "/api/v1/projects/:project";
const STATUS = "/api/v1/projects/:project/assistant";
const LIST = "/api/v1/projects/:project/assistant/conversations";
const ITEM = "/api/v1/projects/:project/assistant/conversations/:id";
const REF = "acme/support-bot";
const CURRENT_KEY = `${STORAGE_PREFIX}assistant.conversation.${REF}`;
const EXISTING_ID = "01900000-0000-7000-8000-000000001a01";
const NEW_ID = "01900000-0000-7000-8000-000000001a02";
const NEW_CHAT = {
  id: NEW_ID,
  title: "",
  message_count: 0,
  created_at: "2026-01-02T00:00:00.000000000Z",
  last_active_at: "2026-01-02T00:00:00.000000000Z",
};

beforeEach(() => {
  window.innerWidth = 1280;
});

afterEach(() => {
  window.innerWidth = DESKTOP_WIDTH;
  window.innerHeight = DESKTOP_HEIGHT;
  localStorage.clear();
});

/** The panel is the page's region named Assistant. */
function panel(): HTMLElement | null {
  return screen.queryByRole("region", { name: "Assistant" });
}

async function openPanelFromTopBar(user: Awaited<ReturnType<typeof renderApp>>["user"]) {
  await user.click(await screen.findByRole("button", { name: "Ask AI" }));
  return screen.findByRole("region", { name: "Assistant" });
}

it("opens the panel from the top bar and shows the connection notice", async () => {
  const { user } = await renderApp("/acme/support-bot/traces");

  const region = await openPanelFromTopBar(user);
  const disclosure = await within(region).findByText(/Answers use/);
  expect(disclosure).toHaveTextContent("OpenAI (gpt-4o)");
  expect(disclosure).not.toHaveTextContent("OpenAI (OpenAI");
  expect(within(region).getByText(/sent to that provider/)).toBeInTheDocument();
  expect(within(region).getByRole("button", { name: "Send" })).toBeDisabled();
});

it("names an OpenAI-compatible server in the connection notice", async () => {
  server.use(
    http.get(STATUS, () =>
      HttpResponse.json({
        usable: true,
        connection_name: "Gateway",
        adapter: "openai",
        base_url: "https://gw.example.com/v1",
        model: "gpt-4o",
      }),
    ),
  );
  const { user } = await renderApp("/acme/support-bot/traces");

  const region = await openPanelFromTopBar(user);
  expect(await within(region).findByText(/Answers use/)).toHaveTextContent("OpenAI-compatible");
});

it("keeps the typed text on an evaluator form when the panel opens and closes", async () => {
  const { user } = await renderApp("/acme/support-bot/evaluators/new");

  const name = (await screen.findAllByLabelText("Name"))[0] as HTMLElement;
  await user.type(name, "Latency judge");
  const region = await openPanelFromTopBar(user);
  await user.click(within(region).getByRole("button", { name: "Close the assistant" }));

  await waitFor(() => {
    expect(panel()).not.toBeInTheDocument();
  });
  expect(name).toHaveValue("Latency judge");
});

it("toggles the panel with Ctrl+I", async () => {
  const { user } = await renderApp("/acme/support-bot/traces");
  await screen.findByRole("heading", { level: 1, name: "Traces" });

  await user.keyboard("{Control>}i{/Control}");
  expect(await screen.findByRole("region", { name: "Assistant" })).toBeInTheDocument();
  await user.keyboard("{Control>}i{/Control}");
  await waitFor(() => {
    expect(panel()).not.toBeInTheDocument();
  });
});

it("keeps the panel open when the user goes to a project settings page", async () => {
  const { user } = await renderApp("/acme/support-bot/traces");
  await openPanelFromTopBar(user);

  await user.click(await screen.findByRole("link", { name: "Settings" }));

  await waitFor(() => {
    expect(screen.queryByRole("heading", { level: 1, name: "Traces" })).not.toBeInTheDocument();
  });
  expect(panel()).toBeInTheDocument();
});

const WINDOW_KEY = `${STORAGE_PREFIX}assistant.window`;

it("drags the window by its header and remembers where it is", async () => {
  localStorage.setItem(WINDOW_KEY, JSON.stringify({ x: 100, y: 100, width: 420, height: 600 }));
  window.innerHeight = 900;
  const { user } = await renderApp("/acme/support-bot/traces");
  await user.click(await screen.findByRole("button", { name: "Ask AI" }));
  const frame = await screen.findByTestId("assistant-window");
  const header = within(frame).getByRole("region", { name: "Assistant" }).querySelector("header");
  if (header === null) {
    throw new Error("the panel has no header");
  }

  fireEvent.pointerDown(header, { button: 0, clientX: 200, clientY: 120 });
  fireEvent.pointerMove(window, { clientX: 260, clientY: 170 });
  fireEvent.pointerUp(window);
  fireEvent.pointerMove(window, { clientX: 400, clientY: 400 });

  await waitFor(() => {
    expect(frame).toHaveStyle({ left: "160px", top: "150px" });
  });
  expect(JSON.parse(localStorage.getItem(WINDOW_KEY) ?? "{}")).toMatchObject({ x: 160, y: 150 });
});

it("does not drag the window from a header button", async () => {
  localStorage.setItem(WINDOW_KEY, JSON.stringify({ x: 100, y: 100, width: 420, height: 600 }));
  window.innerHeight = 900;
  const { user } = await renderApp("/acme/support-bot/traces");
  await user.click(await screen.findByRole("button", { name: "Ask AI" }));
  const frame = await screen.findByTestId("assistant-window");

  const newChat = within(frame).getByRole("button", { name: "New chat" });
  fireEvent.pointerDown(newChat, { button: 0, clientX: 200, clientY: 120 });
  fireEvent.pointerMove(window, { clientX: 260, clientY: 170 });
  fireEvent.pointerUp(window);

  expect(frame).toHaveStyle({ left: "100px", top: "100px" });
});

it("uses the sheet on a narrow window", async () => {
  window.innerWidth = 800;
  const { user } = await renderApp("/acme/support-bot/traces");
  await openPanelFromTopBar(user);

  expect(screen.queryByTestId("assistant-window")).not.toBeInTheDocument();
  expect(panel()).toBeInTheDocument();
});

it("opens the panel in a window over the page on a wide window", async () => {
  const { user } = await renderApp("/acme/support-bot/traces");
  await openPanelFromTopBar(user);

  const frame = await screen.findByTestId("assistant-window");
  expect(within(frame).getByRole("region", { name: "Assistant" })).toBeInTheDocument();
  expect(screen.getByRole("heading", { level: 1, name: "Traces" })).toBeInTheDocument();
});

it("hides the button from viewers", async () => {
  server.use(http.get(PROJECT, () => HttpResponse.json({ ...projectDocument, role: "viewer" })));
  await renderApp("/acme/support-bot/traces");

  await screen.findByRole("heading", { level: 1, name: "Traces" });
  expect(screen.queryByRole("button", { name: "Ask AI" })).not.toBeInTheDocument();
});

it("says the assistant is off in the organization, with a link for admins", async () => {
  server.use(http.get(STATUS, () => HttpResponse.json({ usable: false, reason: "disabled" })));
  const { user } = await renderApp("/acme/support-bot/traces");

  const region = await openPanelFromTopBar(user);
  expect(
    await within(region).findByText("The assistant is off in this organization."),
  ).toBeInTheDocument();
  expect(within(region).getByRole("link", { name: "Turn it on" })).toHaveAttribute(
    "href",
    "/acme/settings/assistant",
  );
});

it("hides the admin link from members", async () => {
  server.use(
    http.get(STATUS, () => HttpResponse.json({ usable: false, reason: "disabled" })),
    http.get("/api/auth/me", () =>
      HttpResponse.json({
        ...meDocument,
        orgs: meDocument.orgs.map((org) => ({ ...org, role: "member" })),
      }),
    ),
  );
  const { user } = await renderApp("/acme/support-bot/traces");

  const region = await openPanelFromTopBar(user);
  expect(
    await within(region).findByText("The assistant is off in this organization."),
  ).toBeInTheDocument();
  expect(within(region).queryByRole("link", { name: "Turn it on" })).not.toBeInTheDocument();
});

it("explains a deleted connection to org admins", async () => {
  server.use(http.get(STATUS, () => HttpResponse.json({ usable: false, reason: "no_connection" })));
  const { user } = await renderApp("/acme/support-bot/traces");

  const region = await openPanelFromTopBar(user);
  expect(
    await within(region).findByText("The assistant's LLM connection was deleted."),
  ).toBeInTheDocument();
  expect(within(region).getByRole("link", { name: "Turn it on" })).toBeInTheDocument();
});

it("explains the restore mode and offers no link", async () => {
  server.use(http.get(STATUS, () => HttpResponse.json({ usable: false, reason: "restore_mode" })));
  const { user } = await renderApp("/acme/support-bot/traces");

  const region = await openPanelFromTopBar(user);
  expect(
    await within(region).findByText(
      "The assistant is paused while this server is in restore mode.",
    ),
  ).toBeInTheDocument();
  expect(within(region).queryByRole("link")).not.toBeInTheDocument();
});

it("explains that the assistant is for members when the status is forbidden", async () => {
  server.use(http.get(STATUS, () => HttpResponse.json({ usable: false, reason: "forbidden" })));
  const { user } = await renderApp("/acme/support-bot/traces");

  const region = await openPanelFromTopBar(user);
  expect(
    await within(region).findByText(
      "The assistant is for members, admins and owners of this project.",
    ),
  ).toBeInTheDocument();
});

it("creates a chat and selects it", async () => {
  let created = false;
  server.use(
    http.post(LIST, () => {
      created = true;
      return HttpResponse.json(NEW_CHAT, { status: 201 });
    }),
    http.get(LIST, () =>
      HttpResponse.json({
        data: created ? [NEW_CHAT, ...conversations.data] : conversations.data,
        next_cursor: null,
      }),
    ),
  );
  const requests = recordRequests();
  const { user } = await renderApp("/acme/support-bot/traces");
  const region = await openPanelFromTopBar(user);

  await user.click(within(region).getByRole("button", { name: "New chat" }));

  await waitFor(() => {
    expect(localStorage.getItem(CURRENT_KEY)).toBe(NEW_ID);
  });
  requests.stop();
  // The traces page sends its own POSTs (its charts); only the assistant's are counted.
  expect(
    requests.calls
      .filter((call) => call.method === "POST" && call.path.includes("/assistant/"))
      .map((call) => call.path),
  ).toEqual([`/api/v1/projects/${encodeURIComponent(REF)}/assistant/conversations`]);
});

it("a chat that cannot be created drops the question, and picking a chat sends nothing", async () => {
  server.use(http.post(LIST, () => problemResponse(500, "internal_error")));
  const requests = recordRequests();
  const { user } = await renderApp("/acme/support-bot/traces");
  const region = await openPanelFromTopBar(user);

  await typeMessage(user, region, "Which traces failed?");
  await user.click(within(region).getByRole("button", { name: "Send" }));
  expect(await within(region).findByText("The chat could not be created.")).toBeInTheDocument();

  await openMenu(user, within(region).getByRole("button", { name: "Chats: New chat" }));
  await user.click(await screen.findByRole("menuitem", { name: /Why did checkout errors spike/ }));

  await waitFor(() => {
    expect(localStorage.getItem(CURRENT_KEY)).toBe(EXISTING_ID);
  });
  requests.stop();
  expect(
    requests.calls.filter((call) => call.method === "POST" && call.path.endsWith("/turns")),
  ).toEqual([]);
});

it("renames and deletes the selected chat", async () => {
  localStorage.setItem(CURRENT_KEY, EXISTING_ID);
  let title = conversations.data[0]?.title ?? "";
  server.use(
    http.get(LIST, () =>
      HttpResponse.json({
        data: [{ ...conversations.data[0], title }],
        next_cursor: null,
      }),
    ),
    http.patch(ITEM, async ({ request }) => {
      const body = (await request.json()) as { title: string };
      title = body.title;
      return HttpResponse.json({ ...conversations.data[0], title });
    }),
    http.delete(ITEM, () => new HttpResponse(null, { status: 204 })),
  );
  const requests = recordRequests();
  const { user } = await renderApp("/acme/support-bot/traces");
  const region = await openPanelFromTopBar(user);

  await openMenu(
    user,
    await within(region).findByRole("button", { name: "Chats: Why did checkout errors spike?" }),
  );
  await user.click(await screen.findByRole("menuitem", { name: "Rename" }));
  const titleField = await screen.findByRole("textbox", { name: "Title" });
  await user.clear(titleField);
  await user.type(titleField, "Checkout errors");
  await user.click(screen.getByRole("button", { name: "Rename" }));

  await waitFor(() => {
    expect(requests.calls.find((call) => call.method === "PATCH")?.body).toEqual({
      title: "Checkout errors",
    });
  });

  await openMenu(
    user,
    await within(region).findByRole("button", { name: "Chats: Checkout errors" }),
  );
  await user.click(await screen.findByRole("menuitem", { name: "Delete" }));
  await user.click(await screen.findByRole("button", { name: "Delete" }));

  await waitFor(() => {
    expect(localStorage.getItem(CURRENT_KEY)).toBeNull();
  });
  requests.stop();
  expect(requests.calls.filter((call) => call.method === "DELETE")).toEqual([
    {
      method: "DELETE",
      path: `/api/v1/projects/${encodeURIComponent(REF)}/assistant/conversations/${EXISTING_ID}`,
    },
  ]);
});

it("an empty chat offers questions for the page, and a click asks one in a new chat", async () => {
  const turns: unknown[] = [];
  server.use(
    http.post(LIST, () => HttpResponse.json(NEW_CHAT, { status: 201 })),
    http.get(LIST, () => HttpResponse.json({ data: [NEW_CHAT], next_cursor: null })),
    http.get(ITEM, () => HttpResponse.json({ ...NEW_CHAT, messages: [] })),
    http.post(`${ITEM}/turns`, async ({ request }) => {
      turns.push(await request.json());
      return turnStream([]);
    }),
  );
  const { user } = await renderApp("/acme/support-bot/dashboard");
  const region = await openPanelFromTopBar(user);

  expect(
    await within(region).findByRole("heading", { name: "Ask about Support bot" }),
  ).toBeInTheDocument();
  const suggestions = within(region).getByRole("list", { name: "Suggested questions" });
  expect(within(suggestions).getAllByRole("button")).toHaveLength(3);
  expect(within(region).getByRole("textbox", { name: "Message the assistant" })).toHaveAttribute(
    "placeholder",
    "Ask about this dashboard…",
  );
  expect(within(region).getByRole("list", { name: "Page context" })).toHaveTextContent("Dashboard");

  await user.click(
    within(suggestions).getByRole("button", { name: "Which models cost the most?" }),
  );
  await waitFor(() => {
    expect(turns).toHaveLength(1);
  });
  expect(turns[0]).toMatchObject({
    message: "Which models cost the most?",
    context: { page: "dashboard" },
  });
});
