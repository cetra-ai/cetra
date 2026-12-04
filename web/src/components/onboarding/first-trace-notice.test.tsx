import { act, screen, waitFor, within } from "@testing-library/react";
import { HttpResponse, http } from "msw";
import { expect, it, vi } from "vitest";
import { startAnalytics, type WireEvent } from "@/lib/analytics";
import { readWaitingProject, setWaitingProject } from "@/lib/waiting-project";
import { createDataset } from "@/mocks/generated/dataset";
import { server } from "@/mocks/node";
import { savedViewHandlers } from "@/mocks/saved-views";
import { ADA_ID, BOB_ID } from "@/test/fixtures";
import { renderApp } from "@/test/render";
import { recordUrls } from "@/test/requests";
import projectFixture from "../../../../fixtures/api/static/project.json";
import { setWaitingPollMs, WAITING_POLL_MS } from "./poll";

const NEW_ID = "01900000-0000-7000-8000-0000000000aa";
const PROJECT_ID = projectFixture.id;

const NOTICE = { name: "First trace arrived" };

function trace() {
  const trace = createDataset({ seed: 1, now: Date.now(), traces: 1 }).traces[0];
  if (!trace) {
    throw new Error("missing trace");
  }
  return trace;
}

function found(row = trace()) {
  return () => HttpResponse.json({ data: [row], next_cursor: null });
}

function empty() {
  return () => HttpResponse.json({ data: [], next_cursor: null });
}

function failed(status: number) {
  return () => HttpResponse.json({ detail: "failed" }, { status });
}

/**
 * Answers the probe of `NEW_ID` with the given answers in turn; the last one repeats. Counts the
 * probes. Other projects' probes fall through to the default mocks.
 */
function probes(...answers: Array<() => Response>) {
  let count = 0;
  server.use(
    http.get("/api/v1/projects/:project/traces", ({ params }) => {
      if (params.project !== NEW_ID) {
        return undefined;
      }
      const answer = answers[Math.min(count, answers.length - 1)];
      count += 1;
      return answer?.();
    }),
  );
  return () => count;
}

/** The project read of `NEW_ID`, answering `status` for the first `failures` reads. */
function newProjectRead(failures = 0) {
  let reads = 0;
  server.use(
    http.get("/api/v1/projects/:project", ({ params }) => {
      if (params.project !== NEW_ID) {
        return undefined;
      }
      reads += 1;
      if (reads <= failures) {
        return HttpResponse.json({ detail: "failed" }, { status: 500 });
      }
      return HttpResponse.json({ ...projectFixture, id: NEW_ID, slug: "new-app", name: "New app" });
    }),
  );
  return () => reads;
}

function countFor(urls: URL[], id: string): number {
  return urls.filter((url) => url.pathname.includes(id)).length;
}

function sleep(ms: number): Promise<void> {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

it("shows the notice when the waiting project's first trace arrives", async () => {
  savedViewHandlers([]);
  setWaitingPollMs(20);
  newProjectRead();
  probes(found());
  setWaitingProject(ADA_ID, NEW_ID);
  const sent: WireEvent[] = [];
  const stop = startAnalytics({
    send: async (events) => {
      sent.push(...events);
    },
    flushMs: 10,
  });
  try {
    await renderApp("/account");
    const notice = await screen.findByRole("region", NOTICE);
    expect(within(notice).getByRole("status")).toHaveTextContent(
      "Your first trace arrived in New app",
    );
    expect(readWaitingProject(ADA_ID)).toBeUndefined();
    await vi.waitFor(() =>
      expect(sent.filter((event) => event.name === "first_run.first_trace_seen")).toHaveLength(1),
    );
    expect(sent).toContainEqual({ name: "first_run.first_trace_seen", project: NEW_ID });
  } finally {
    stop();
    setWaitingPollMs(WAITING_POLL_MS);
  }
});

it("opens the project's traces with the trace", async () => {
  savedViewHandlers([]);
  setWaitingPollMs(20);
  newProjectRead();
  const row = trace();
  probes(found(row));
  setWaitingProject(ADA_ID, NEW_ID);
  try {
    const { router, user } = await renderApp("/account");
    await user.click(await screen.findByRole("button", { name: "Open it" }));
    expect(router.state.location.pathname).toBe("/acme/new-app/traces");
    expect(router.state.location.search).toMatchObject({ trace: row.trace_id });
    expect(screen.queryByRole("region", NOTICE)).toBeNull();
  } finally {
    setWaitingPollMs(WAITING_POLL_MS);
  }
});

it("closes", async () => {
  savedViewHandlers([]);
  setWaitingPollMs(20);
  newProjectRead();
  probes(found());
  setWaitingProject(ADA_ID, NEW_ID);
  try {
    const { user } = await renderApp("/account");
    await user.click(await screen.findByRole("button", { name: "Close" }));
    expect(screen.queryByRole("region", NOTICE)).toBeNull();
    expect(readWaitingProject(ADA_ID)).toBeUndefined();
  } finally {
    setWaitingPollMs(WAITING_POLL_MS);
  }
});

it("shows nothing while the probe finds no trace", async () => {
  savedViewHandlers([]);
  setWaitingPollMs(20);
  const count = probes(empty());
  setWaitingProject(ADA_ID, NEW_ID);
  try {
    await renderApp("/account");
    // Several empty answers, however slow the machine.
    await waitFor(() => expect(count()).toBeGreaterThan(2));
    expect(screen.queryByRole("region", NOTICE)).toBeNull();
    expect(readWaitingProject(ADA_ID)?.projectId).toBe(NEW_ID);
  } finally {
    setWaitingPollMs(WAITING_POLL_MS);
  }
});

it("keeps polling after a server error", async () => {
  savedViewHandlers([]);
  setWaitingPollMs(20);
  newProjectRead();
  probes(failed(500), found());
  setWaitingProject(ADA_ID, NEW_ID);
  try {
    await renderApp("/account");
    expect(await screen.findByRole("region", NOTICE)).toBeInTheDocument();
  } finally {
    setWaitingPollMs(WAITING_POLL_MS);
  }
});

it("stops on 401 and keeps the entry", async () => {
  savedViewHandlers([]);
  setWaitingPollMs(20);
  const count = probes(failed(401));
  setWaitingProject(ADA_ID, NEW_ID);
  try {
    const { router } = await renderApp("/account");
    await sleep(100);
    expect(count()).toBe(1);
    expect(router.state.location.pathname).toBe("/account");
    expect(readWaitingProject(ADA_ID)?.projectId).toBe(NEW_ID);
  } finally {
    setWaitingPollMs(WAITING_POLL_MS);
  }
});

it("resumes after the next signed-in visit", async () => {
  savedViewHandlers([]);
  setWaitingPollMs(20);
  newProjectRead();
  const count = probes(failed(401), found());
  setWaitingProject(ADA_ID, NEW_ID);
  try {
    const { router } = await renderApp("/account");
    await sleep(100);
    expect(count()).toBe(1);
    await act(async () => {
      await router.navigate({ to: "/device" });
    });
    await act(async () => {
      await router.navigate({ to: "/account" });
    });
    expect(await screen.findByRole("region", NOTICE)).toBeInTheDocument();
  } finally {
    setWaitingPollMs(WAITING_POLL_MS);
  }
});

it("clears the entry on 404", async () => {
  savedViewHandlers([]);
  setWaitingPollMs(20);
  probes(failed(404));
  setWaitingProject(ADA_ID, NEW_ID);
  try {
    await renderApp("/account");
    await waitFor(() => expect(readWaitingProject(ADA_ID)).toBeUndefined());
    expect(screen.queryByRole("region", NOTICE)).toBeNull();
  } finally {
    setWaitingPollMs(WAITING_POLL_MS);
  }
});

it("clears the entry on 403", async () => {
  savedViewHandlers([]);
  setWaitingPollMs(20);
  probes(failed(403));
  setWaitingProject(ADA_ID, NEW_ID);
  try {
    await renderApp("/account");
    await waitFor(() => expect(readWaitingProject(ADA_ID)).toBeUndefined());
    expect(screen.queryByRole("region", NOTICE)).toBeNull();
  } finally {
    setWaitingPollMs(WAITING_POLL_MS);
  }
});

it("retries when the project cannot be read", async () => {
  savedViewHandlers([]);
  setWaitingPollMs(20);
  // The project read fails until the test lets it through, so the first poll cannot show the notice.
  let readable = false;
  let reads = 0;
  server.use(
    http.get("/api/v1/projects/:project", ({ params }) => {
      if (params.project !== NEW_ID) {
        return undefined;
      }
      reads += 1;
      if (!readable) {
        return HttpResponse.json({ detail: "failed" }, { status: 500 });
      }
      return HttpResponse.json({ ...projectFixture, id: NEW_ID, slug: "new-app", name: "New app" });
    }),
  );
  probes(found());
  setWaitingProject(ADA_ID, NEW_ID);
  try {
    await renderApp("/account");
    await waitFor(() => expect(reads).toBeGreaterThanOrEqual(1));
    await sleep(50);
    expect(screen.queryByRole("region", NOTICE)).toBeNull();
    readable = true;
    expect(await screen.findByRole("region", NOTICE)).toBeInTheDocument();
  } finally {
    setWaitingPollMs(WAITING_POLL_MS);
  }
});

it("does not poll on the waiting project's own traces page", async () => {
  savedViewHandlers([]);
  setWaitingPollMs(20);
  setWaitingProject(ADA_ID, PROJECT_ID);
  const recording = recordUrls();
  try {
    await renderApp("/acme/support-bot/traces");
    expect(await screen.findByRole("grid", { name: "Traces" })).toBeInTheDocument();
    await sleep(100);
    expect(countFor(recording.urls, PROJECT_ID)).toBe(0);
  } finally {
    recording.stop();
    setWaitingPollMs(WAITING_POLL_MS);
  }
});

it("does not poll on the device and setup pages", async () => {
  savedViewHandlers([]);
  setWaitingPollMs(20);
  setWaitingProject(ADA_ID, NEW_ID);
  for (const url of ["/device", "/setup/workspace"]) {
    const recording = recordUrls();
    try {
      const { router } = await renderApp(url);
      await sleep(100);
      expect(countFor(recording.urls, NEW_ID)).toBe(0);
      expect(router.state.location.pathname).toBe(url);
    } finally {
      recording.stop();
    }
  }
  setWaitingPollMs(WAITING_POLL_MS);
});

it("ignores another user's entry", async () => {
  savedViewHandlers([]);
  setWaitingPollMs(20);
  setWaitingProject(BOB_ID, NEW_ID);
  const recording = recordUrls();
  try {
    await renderApp("/account");
    await sleep(100);
    expect(countFor(recording.urls, NEW_ID)).toBe(0);
  } finally {
    recording.stop();
    setWaitingPollMs(WAITING_POLL_MS);
  }
});

/** Hides or shows the tab and tells TanStack's focus manager, which listens on `window`. */
function setVisibility(state: "hidden" | "visible") {
  Object.defineProperty(document, "visibilityState", { value: state, configurable: true });
  window.dispatchEvent(new Event("visibilitychange"));
}

it("pauses while the tab is hidden", async () => {
  savedViewHandlers([]);
  setWaitingPollMs(20);
  const count = probes(empty());
  setWaitingProject(ADA_ID, NEW_ID);
  try {
    await renderApp("/account");
    await vi.waitFor(() => expect(count()).toBeGreaterThanOrEqual(1));
    setVisibility("hidden");
    await sleep(30);
    const paused = count();
    await sleep(100);
    expect(count()).toBe(paused);
  } finally {
    delete (document as { visibilityState?: string }).visibilityState;
    setWaitingPollMs(WAITING_POLL_MS);
  }
});

it("probes at once when the tab shows again", async () => {
  savedViewHandlers([]);
  const count = probes(empty());
  setWaitingProject(ADA_ID, NEW_ID);
  try {
    await renderApp("/account");
    await vi.waitFor(() => expect(count()).toBe(1));
    setVisibility("hidden");
    await sleep(30);
    setVisibility("visible");
    await vi.waitFor(() => expect(count()).toBeGreaterThanOrEqual(2), { timeout: 100 });
  } finally {
    delete (document as { visibilityState?: string }).visibilityState;
  }
});
