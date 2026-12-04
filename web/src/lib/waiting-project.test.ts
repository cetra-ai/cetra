import { act, renderHook } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";
import {
  claimWaitingProject,
  clearWaitingProject,
  readWaitingProject,
  setWaitingProject,
  useWaitingProject,
  WAITING_MAX_AGE_MS,
  waitingProjectKey,
} from "@/lib/waiting-project";

const USER = "01900000-0000-7000-8000-000000000100";
const OTHER_USER = "01900000-0000-7000-8000-000000000101";
const PROJECT = "01900000-0000-7000-8000-000000000001";
const OTHER_PROJECT = "01900000-0000-7000-8000-0000000000aa";

afterEach(() => {
  vi.restoreAllMocks();
});

it("reads back the project it set", () => {
  setWaitingProject(USER, PROJECT, 1000);
  expect(readWaitingProject(USER, 2000)).toEqual({ projectId: PROJECT, setAt: 1000 });
});

it("keeps the time when the same project is set again", () => {
  setWaitingProject(USER, PROJECT, 1000);
  setWaitingProject(USER, PROJECT, 5000);
  expect(readWaitingProject(USER, 5000)).toEqual({ projectId: PROJECT, setAt: 1000 });
});

it("replaces the entry with another project", () => {
  setWaitingProject(USER, PROJECT, 1000);
  setWaitingProject(USER, OTHER_PROJECT, 5000);
  expect(readWaitingProject(USER, 5000)).toEqual({ projectId: OTHER_PROJECT, setAt: 5000 });
});

it("keeps one entry per user", () => {
  setWaitingProject(USER, PROJECT, 1000);
  expect(readWaitingProject(OTHER_USER, 1000)).toBeUndefined();
  expect(waitingProjectKey(USER)).not.toBe(waitingProjectKey(OTHER_USER));
});

it("reads nothing 14 days after it was set", () => {
  setWaitingProject(USER, PROJECT, 1000);
  expect(readWaitingProject(USER, 1000 + WAITING_MAX_AGE_MS - 1)).toEqual({
    projectId: PROJECT,
    setAt: 1000,
  });
  expect(readWaitingProject(USER, 1000 + WAITING_MAX_AGE_MS)).toBeUndefined();
});

it("reads nothing from an invalid value", () => {
  const values = [
    "x",
    "{}",
    JSON.stringify({ project_id: "", set_at: 1 }),
    JSON.stringify({ project_id: "p", set_at: "1" }),
    JSON.stringify({ project_id: PROJECT }),
    "null",
  ];
  for (const value of values) {
    localStorage.setItem(waitingProjectKey(USER), value);
    expect(readWaitingProject(USER, 1)).toBeUndefined();
  }
});

it("claims the entry once", () => {
  setWaitingProject(USER, PROJECT, 1000);
  expect(claimWaitingProject(USER, PROJECT, 2000)).toBe(true);
  expect(readWaitingProject(USER, 2000)).toBeUndefined();
  expect(claimWaitingProject(USER, PROJECT, 2000)).toBe(false);
});

it("does not claim another project's entry", () => {
  setWaitingProject(USER, PROJECT, 1000);
  expect(claimWaitingProject(USER, OTHER_PROJECT, 2000)).toBe(false);
  expect(readWaitingProject(USER, 2000)).toEqual({ projectId: PROJECT, setAt: 1000 });
});

it("clears the entry", () => {
  setWaitingProject(USER, PROJECT, 1000);
  clearWaitingProject(USER);
  expect(readWaitingProject(USER, 1000)).toBeUndefined();
});

it("survives blocked storage", () => {
  vi.spyOn(Storage.prototype, "getItem").mockImplementation(() => {
    throw new Error("blocked");
  });
  vi.spyOn(Storage.prototype, "setItem").mockImplementation(() => {
    throw new Error("blocked");
  });
  vi.spyOn(Storage.prototype, "removeItem").mockImplementation(() => {
    throw new Error("blocked");
  });
  expect(readWaitingProject(USER)).toBeUndefined();
  expect(() => setWaitingProject(USER, PROJECT)).not.toThrow();
  expect(() => clearWaitingProject(USER)).not.toThrow();
  expect(claimWaitingProject(USER, PROJECT)).toBe(false);
});

it("useWaitingProject follows this tab's writes", () => {
  const { result } = renderHook(() => useWaitingProject(USER));
  expect(result.current).toBeUndefined();
  act(() => setWaitingProject(USER, PROJECT));
  expect(result.current?.projectId).toBe(PROJECT);
  act(() => {
    claimWaitingProject(USER, PROJECT);
  });
  expect(result.current).toBeUndefined();
  act(() => setWaitingProject(USER, PROJECT));
  act(() => clearWaitingProject(USER));
  expect(result.current).toBeUndefined();
});

it("useWaitingProject follows other tabs", () => {
  const { result } = renderHook(() => useWaitingProject(USER));
  localStorage.setItem(
    waitingProjectKey(USER),
    JSON.stringify({ project_id: PROJECT, set_at: Date.now() }),
  );
  act(() => {
    window.dispatchEvent(new StorageEvent("storage", { key: waitingProjectKey(USER) }));
  });
  expect(result.current?.projectId).toBe(PROJECT);
});

it("useWaitingProject reads nothing without a user", () => {
  setWaitingProject(USER, PROJECT);
  const { result } = renderHook(() => useWaitingProject(undefined));
  expect(result.current).toBeUndefined();
});
