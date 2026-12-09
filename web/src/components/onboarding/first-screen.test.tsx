import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import {
  createMemoryHistory,
  createRootRoute,
  createRouter,
  RouterProvider,
} from "@tanstack/react-router";
import { cleanup, render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { HttpResponse, http } from "msw";
import { type ComponentProps, type ReactNode, useState } from "react";
import { expect, it, vi } from "vitest";
import { projectRef } from "@/api/project-ref";
import type { Schema } from "@/api/types";
import { firstScreenPrompt, initCommand } from "@/components/onboarding/agent-prompt";
import { FirstScreen } from "@/components/onboarding/first-screen";
import { hasActiveKey } from "@/components/onboarding/key-in-place";
import { SLUG_HINT_COMMAND, SLUG_HINT_KEY } from "@/components/onboarding/project-name";
import { ProjectProvider } from "@/components/shell/project-context";
import { server } from "@/mocks/node";
import { problemResponse } from "@/test/problem";
import apiKeyCreated from "../../../../fixtures/api/static/api-key-created.json";
import apiKeys from "../../../../fixtures/api/static/api-keys.json";
import projectFixture from "../../../../fixtures/api/static/project.json";

const ORIGIN = "https://cell.example";
const PROPS = {
  origin: ORIGIN,
  org: "acme",
  project: "support-bot",
  projectName: "Support bot",
  canConnect: true,
  demo: false,
};
const SECRET = "sk-cetra-EXAMPLE0EXAMPLE0EXAMPLE0EXAMPLE0";

/** Renders the component with a root route for its links; returns the user and the query client. */
async function renderScreen(ui: ReactNode) {
  const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  const rootRoute = createRootRoute({ component: () => ui });
  const router = createRouter({
    routeTree: rootRoute,
    history: createMemoryHistory({ initialEntries: ["/"] }),
  });
  render(
    <QueryClientProvider client={queryClient}>
      <RouterProvider router={router} />
    </QueryClientProvider>,
  );
  await router.load();
  return { user: userEvent.setup(), queryClient };
}

/** Holds the created key as the traces page does, so the tests exercise the key area. */
function Harness(props: Omit<ComponentProps<typeof FirstScreen>, "createdKey" | "onKeyCreated">) {
  const [created, setCreated] = useState<string>();
  return <FirstScreen {...props} createdKey={created} onKeyCreated={setCreated} />;
}

/** Wraps the element in the project context of an admin, as the traces page does. */
function inProject(ui: ReactNode, slugChangeable = true) {
  return (
    <ProjectProvider
      value={{
        org: "acme",
        project: "support-bot",
        ref: projectRef("acme", "support-bot"),
        data: {
          ...projectFixture,
          role: "owner",
          slug_changeable: slugChangeable,
        } as Schema<"Project">,
      }}
    >
      {ui}
    </ProjectProvider>
  );
}

function stubClipboard() {
  const writeText = vi.fn().mockResolvedValue(undefined);
  Object.defineProperty(navigator, "clipboard", {
    configurable: true,
    value: { writeText },
  });
  return writeText;
}

const cached = (queryClient: QueryClient) =>
  JSON.stringify(
    queryClient
      .getMutationCache()
      .getAll()
      .map((mutation) => ({
        data: mutation.state.data ?? null,
        variables: mutation.state.variables ?? null,
      })),
  );

it("shows the command and the prompt to project admins", async () => {
  const { user } = await renderScreen(<FirstScreen {...PROPS} />);
  const writeText = stubClipboard();

  expect(
    screen.getByText(
      "npx @cetra-ai/cli@latest init --url https://cell.example --project acme/support-bot",
    ),
  ).toBeInTheDocument();
  await user.click(screen.getByRole("button", { name: "Copy init command" }));
  expect(writeText).toHaveBeenLastCalledWith(initCommand(ORIGIN, "acme", "support-bot"));
  await user.click(screen.getByRole("button", { name: "Copy prompt for your coding agent" }));
  expect(writeText).toHaveBeenLastCalledWith(firstScreenPrompt(ORIGIN, "acme", "support-bot"));
});

it("shows the project's name", async () => {
  await renderScreen(<FirstScreen {...PROPS} />);

  expect(screen.getByText(/Project:/)).toBeInTheDocument();
  expect(screen.getByText("Support bot")).toBeInTheDocument();
});

it("links to the migration pages", async () => {
  await renderScreen(<FirstScreen {...PROPS} />);

  const expected = [
    ["Langfuse", "https://cetra.sh/docs/integrations/from-langfuse/"],
    ["LangSmith", "https://cetra.sh/docs/integrations/from-langsmith/"],
    ["Phoenix", "https://cetra.sh/docs/integrations/from-phoenix/"],
    ["Laminar", "https://cetra.sh/docs/integrations/from-laminar/"],
    ["Opik", "https://cetra.sh/docs/integrations/from-opik/"],
    ["Helicone", "https://cetra.sh/docs/integrations/from-helicone/"],
    ["Braintrust", "https://cetra.sh/docs/integrations/from-braintrust/"],
  ] as const;
  for (const [name, href] of expected) {
    const link = screen.getByRole("link", { name });
    expect(link).toHaveAttribute("href", href);
    expect(link).toHaveAttribute("target", "_blank");
  }
});

it("hides the Demo column where the Demo org is off", async () => {
  await renderScreen(<FirstScreen {...PROPS} demo={false} />);

  expect(screen.queryByRole("heading", { name: "Explore the Demo org" })).toBeNull();
});

it("opens the Demo org's support-bot project", async () => {
  await renderScreen(<FirstScreen {...PROPS} demo />);

  expect(screen.getByRole("heading", { name: "Explore the Demo org" })).toBeInTheDocument();
  expect(screen.getByRole("link", { name: "Open the Demo org" })).toHaveAttribute(
    "href",
    "/demo/support-bot/traces",
  );
});

it("asks members to get an admin", async () => {
  const keyCalls: string[] = [];
  server.use(
    http.get("/api/v1/projects/:project/api-keys", () => {
      keyCalls.push("list");
      return HttpResponse.json(apiKeys);
    }),
  );
  const { user } = await renderScreen(<Harness {...PROPS} canConnect={false} />);

  expect(screen.getByText("Ask a project admin to connect the app.")).toBeInTheDocument();
  expect(screen.queryByRole("button", { name: "Copy init command" })).toBeNull();
  expect(screen.queryByRole("button", { name: "Copy prompt for your coding agent" })).toBeNull();
  expect(screen.queryByRole("button", { name: "Create a secret key" })).toBeNull();
  await user.click(screen.getByText("Manual setup"));
  expect(screen.getByText(/Bearer%20sk-cetra-…/)).toBeInTheDocument();
  expect(keyCalls).toEqual([]);
});

it("creates an ingest-only key in place", async () => {
  let created = false;
  let listedAfterCreate = 0;
  const bodies: unknown[] = [];
  server.use(
    http.get("/api/v1/projects/:project/api-keys", () => {
      if (created) {
        listedAfterCreate += 1;
      }
      return HttpResponse.json(created ? apiKeys : { data: [], next_cursor: null });
    }),
    http.post("/api/v1/projects/:project/api-keys", async ({ request }) => {
      bodies.push(await request.json());
      created = true;
      return HttpResponse.json(apiKeyCreated, { status: 201 });
    }),
  );
  const { user, queryClient } = await renderScreen(<Harness {...PROPS} />);

  await user.click(screen.getByText("Manual setup"));
  await user.click(await screen.findByRole("button", { name: "Create a secret key" }));

  expect(bodies).toEqual([{ kind: "secret", name: "First run", scopes: ["ingest"] }]);
  expect(await screen.findByLabelText("Secret key")).toHaveValue(SECRET);
  await waitFor(() => expect(listedAfterCreate).toBeGreaterThan(0));
  expect(screen.getByLabelText("Secret key")).toHaveValue(SECRET);
  expect(screen.queryByRole("button", { name: "Create a secret key" })).toBeNull();
  expect(screen.getByText(/Bearer%20sk-cetra-EXAMPLE0/)).toBeInTheDocument();
  await waitFor(() => {
    expect(cached(queryClient)).not.toContain("sk-cetra-EXAMPLE0");
  });
});

it("says when the project already has a key", async () => {
  const { user } = await renderScreen(<Harness {...PROPS} />);

  await user.click(screen.getByText("Manual setup"));
  expect(
    await screen.findByText(/This project has a key; it was shown once\./),
  ).toBeInTheDocument();
  expect(screen.getByRole("link", { name: "Settings → API keys" })).toHaveAttribute(
    "href",
    "/acme/support-bot/settings/api-keys",
  );
  expect(screen.queryByRole("button", { name: "Create a secret key" })).toBeNull();
});

it("offers the button when the only keys are public or expired", async () => {
  server.use(
    http.get("/api/v1/projects/:project/api-keys", () =>
      HttpResponse.json({
        data: [
          { ...apiKeys.data[0], kind: "public" },
          { ...apiKeys.data[0], expires_at: "2020-01-01T00:00:00.000000000Z" },
        ],
        next_cursor: null,
      }),
    ),
  );
  const { user } = await renderScreen(<Harness {...PROPS} />);

  await user.click(screen.getByText("Manual setup"));
  expect(await screen.findByRole("button", { name: "Create a secret key" })).toBeInTheDocument();
});

it("explains a refused creation", async () => {
  server.use(
    http.get("/api/v1/projects/:project/api-keys", () =>
      HttpResponse.json({ data: [], next_cursor: null }),
    ),
    http.post("/api/v1/projects/:project/api-keys", () => problemResponse(403, "forbidden")),
  );
  const { user } = await renderScreen(<Harness {...PROPS} />);

  await user.click(screen.getByText("Manual setup"));
  await user.click(await screen.findByRole("button", { name: "Create a secret key" }));

  expect(await screen.findByRole("alert")).toHaveTextContent(
    "Only project admins can create keys.",
  );
});

it("links to Settings when the keys cannot be listed", async () => {
  server.use(
    http.get("/api/v1/projects/:project/api-keys", () => problemResponse(500, "internal")),
  );
  const { user } = await renderScreen(<Harness {...PROPS} />);

  await user.click(screen.getByText("Manual setup"));
  expect(
    await screen.findByRole("link", { name: "Create a secret key in Settings → API keys" }),
  ).toHaveAttribute("href", "/acme/support-bot/settings/api-keys");
  expect(screen.queryByRole("button", { name: "Create a secret key" })).toBeNull();
});

it("leads with the setup key and offers no key button", async () => {
  const keyCalls: string[] = [];
  server.use(
    http.get("/api/v1/projects/:project/api-keys", () => {
      keyCalls.push("list");
      return HttpResponse.json(apiKeys);
    }),
  );
  const { user } = await renderScreen(<FirstScreen {...PROPS} secret={SECRET} />);

  const field = screen.getByLabelText("Secret key");
  expect(field).toHaveValue(SECRET);
  const command = screen.getByText(initCommand(ORIGIN, "acme", "support-bot"));
  expect(field.compareDocumentPosition(command) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
  expect(screen.queryByRole("button", { name: "Create a secret key" })).toBeNull();
  await user.click(screen.getByText("Manual setup"));
  expect(screen.getByText(new RegExp(`Bearer%20${SECRET}`))).toBeInTheDocument();
  expect(keyCalls).toEqual([]);
});

it("reports whether a key is active", () => {
  const now = Date.parse("2026-12-04T12:00:00Z");
  const key = (kind: Schema<"ApiKey">["kind"], expires_at?: string): Schema<"ApiKey"> => ({
    id: "01900000-0000-7000-8000-000000000200",
    kind,
    prefix: "sk-cetra-EXAMPL",
    scopes: ["ingest"],
    created_at: "2026-01-01T09:00:00.000000000Z",
    ...(expires_at === undefined ? {} : { expires_at }),
  });

  expect(hasActiveKey([], now)).toBe(false);
  expect(hasActiveKey([key("secret")], now)).toBe(true);
  expect(hasActiveKey([key("secret", "2027-01-01T00:00:00Z")], now)).toBe(true);
  expect(hasActiveKey([key("secret", "2026-01-01T00:00:00Z")], now)).toBe(false);
  expect(hasActiveKey([key("public")], now)).toBe(false);
});

it("shows the slug hints with the name form", async () => {
  server.use(
    http.get("/api/v1/projects/:project/api-keys", () =>
      HttpResponse.json({ data: [], next_cursor: null }),
    ),
  );
  const { user } = await renderScreen(
    inProject(
      <Harness {...PROPS} naming={{ form: true, fixedNotice: false, onSlugFixed: vi.fn() }} />,
    ),
  );

  await user.click(screen.getByText("Manual setup"));
  expect(screen.getByText(SLUG_HINT_COMMAND)).toBeInTheDocument();
  expect(await screen.findByRole("button", { name: "Create a secret key" })).toBeInTheDocument();
  expect(screen.getByText(SLUG_HINT_KEY)).toBeInTheDocument();
});

it("leaves the key hint out when the project has a key", async () => {
  const { user } = await renderScreen(
    inProject(
      <Harness {...PROPS} naming={{ form: true, fixedNotice: false, onSlugFixed: vi.fn() }} />,
    ),
  );

  await user.click(screen.getByText("Manual setup"));
  expect(
    await screen.findByText(/This project has a key; it was shown once\./),
  ).toBeInTheDocument();
  expect(screen.getByText(SLUG_HINT_COMMAND)).toBeInTheDocument();
  expect(screen.queryByText(SLUG_HINT_KEY)).toBeNull();
});

it("shows no hint without the form", async () => {
  const { user } = await renderScreen(
    inProject(
      <Harness {...PROPS} naming={{ form: false, fixedNotice: false, onSlugFixed: vi.fn() }} />,
      false,
    ),
  );

  await user.click(screen.getByText("Manual setup"));
  expect(screen.queryByText(SLUG_HINT_COMMAND)).toBeNull();
  expect(screen.queryByText(SLUG_HINT_KEY)).toBeNull();
  expect(screen.getByRole("button", { name: "Rename" })).toBeInTheDocument();

  cleanup();
  await renderScreen(<Harness {...PROPS} />);
  expect(screen.queryByText(SLUG_HINT_COMMAND)).toBeNull();
  expect(screen.queryByText(SLUG_HINT_KEY)).toBeNull();
  expect(screen.queryByRole("button", { name: "Rename" })).toBeNull();
});

it("reports the paths", async () => {
  const onPathChosen = vi.fn();
  const { user } = await renderScreen(<FirstScreen {...PROPS} demo onPathChosen={onPathChosen} />);
  stubClipboard();

  await user.click(screen.getByRole("button", { name: "Copy init command" }));
  await waitFor(() => {
    expect(onPathChosen).toHaveBeenLastCalledWith("cli");
  });
  await user.click(screen.getByRole("button", { name: "Copy prompt for your coding agent" }));
  await waitFor(() => {
    expect(onPathChosen).toHaveBeenLastCalledWith("agent_prompt");
  });
  await user.click(screen.getByText("Manual setup"));
  await user.click(screen.getByRole("button", { name: "Copy OTel env vars" }));
  await waitFor(() => {
    expect(onPathChosen).toHaveBeenLastCalledWith("manual");
  });
  await user.click(screen.getByRole("link", { name: "Langfuse" }));
  await waitFor(() => {
    expect(onPathChosen).toHaveBeenLastCalledWith("migration");
  });
  await user.click(screen.getByRole("link", { name: "Open the Demo org" }));
  await waitFor(() => {
    expect(onPathChosen).toHaveBeenLastCalledWith("demo");
  });
});

it("reports a created key as manual", async () => {
  const onPathChosen = vi.fn();
  server.use(
    http.get("/api/v1/projects/:project/api-keys", () =>
      HttpResponse.json({ data: [], next_cursor: null }),
    ),
    http.post("/api/v1/projects/:project/api-keys", () =>
      HttpResponse.json(apiKeyCreated, { status: 201 }),
    ),
  );
  const { user } = await renderScreen(<Harness {...PROPS} onPathChosen={onPathChosen} />);

  await user.click(screen.getByText("Manual setup"));
  await user.click(await screen.findByRole("button", { name: "Create a secret key" }));

  await waitFor(() => {
    expect(onPathChosen).toHaveBeenCalledTimes(1);
  });
  expect(onPathChosen).toHaveBeenCalledWith("manual");
});

it("reports nothing when the clipboard refuses", async () => {
  const onPathChosen = vi.fn();
  const { user } = await renderScreen(<FirstScreen {...PROPS} onPathChosen={onPathChosen} />);
  const writeText = vi.fn().mockRejectedValue(new Error("denied"));
  Object.defineProperty(navigator, "clipboard", {
    configurable: true,
    value: { writeText },
  });

  await user.click(screen.getByRole("button", { name: "Copy init command" }));
  await waitFor(() => {
    expect(writeText).toHaveBeenCalled();
  });
  expect(onPathChosen).not.toHaveBeenCalled();
});

it("omits CETRA_BASE_URL from SDK tabs on a cloud cell origin while keeping OTel", async () => {
  const { user } = await renderScreen(<FirstScreen {...PROPS} origin="https://eu1.cetra.sh" />);

  await user.click(screen.getByText("Manual setup"));
  expect(
    screen.getByText(/OTEL_EXPORTER_OTLP_TRACES_ENDPOINT=https:\/\/eu1\.cetra\.sh\/v1\/traces/),
  ).toBeInTheDocument();

  await user.click(screen.getByRole("tab", { name: "Python" }));
  expect(screen.getByText(/export CETRA_API_KEY=sk-cetra-…/)).toBeInTheDocument();
  expect(screen.getByText(/# reads CETRA_API_KEY/)).toBeInTheDocument();
  expect(screen.queryByText(/CETRA_BASE_URL/)).toBeNull();
});
