import { fireEvent, render, screen } from "@testing-library/react";
import { expect, it } from "vitest";
import { JsonView } from "@/components/payload/json-view";

const NESTED = {
  shown: { inner: { leaf: "needle" } },
  hidden: { mid: { secret: "no" } },
};

it("collapses past the default depth and expands one node", () => {
  render(<JsonView value={NESTED} />);
  expect(screen.queryByText("needle")).not.toBeInTheDocument();
  expect(screen.getAllByText("{…} 1 key")).toHaveLength(2);
  fireEvent.click(screen.getByRole("button", { name: "Expand inner" }));
  expect(screen.getByText("needle")).toBeInTheDocument();
  expect(screen.queryByText("no")).not.toBeInTheDocument();
  fireEvent.click(screen.getByRole("button", { name: "Collapse inner" }));
  expect(screen.queryByText("needle")).not.toBeInTheDocument();
});

it("auto-expands ancestors of a search match", () => {
  render(<JsonView value={NESTED} />);
  fireEvent.change(screen.getByRole("textbox", { name: "Search JSON" }), {
    target: { value: "needle" },
  });
  expect(screen.getByText("needle")).toBeInTheDocument();
  expect(screen.queryByText("no")).not.toBeInTheDocument();
  expect(document.querySelector("mark")).toHaveTextContent("needle");
});

it("truncates a long string until it is expanded", () => {
  const text = "a".repeat(250);
  render(<JsonView value={text} />);
  const button = screen.getByRole("button", { name: /250 chars/ });
  expect(button).toHaveTextContent(`${"a".repeat(200)}… (250 chars)`);
  expect(screen.queryByText(text)).not.toBeInTheDocument();
  fireEvent.click(button);
  expect(screen.getByText(text)).toBeInTheDocument();
});

it("renders a media reference as a chip", () => {
  render(<JsonView value="media://abc123" />);
  expect(screen.getByText("abc123")).toBeInTheDocument();
  expect(screen.getByText("file")).toBeInTheDocument();
  expect(screen.queryByRole("link")).not.toBeInTheDocument();
  expect(screen.queryByRole("button", { name: /chars/ })).not.toBeInTheDocument();
});

it("hides the toolbar and root chevron for small flat objects", () => {
  render(<JsonView value={{ org: "acme", plan: "pro", requested_rows: 250_000 }} />);
  expect(screen.getByText("org")).toBeInTheDocument();
  expect(screen.getByText("acme")).toBeInTheDocument();
  expect(screen.getByText("250000")).toBeInTheDocument();
  expect(screen.queryByRole("button", { name: "Expand all" })).not.toBeInTheDocument();
  expect(screen.queryByRole("button", { name: "Collapse all" })).not.toBeInTheDocument();
  expect(screen.queryByRole("textbox", { name: "Search JSON" })).not.toBeInTheDocument();
  expect(screen.queryByRole("button", { name: /Collapse value/ })).not.toBeInTheDocument();
});

it("collapses nested keys without hiding top-level keys on Collapse all", () => {
  render(<JsonView value={NESTED} showCopy={false} />);
  expect(screen.queryByRole("button", { name: /Copy JSON/ })).not.toBeInTheDocument();
  fireEvent.click(screen.getByRole("button", { name: "Collapse all" }));
  expect(screen.getByRole("button", { name: "Expand shown" })).toBeInTheDocument();
  expect(screen.getByRole("button", { name: "Expand hidden" })).toBeInTheDocument();
});
