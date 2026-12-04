import { render } from "@testing-library/react";
import { expect, it } from "vitest";
import {
  highlightMatches,
  SearchHighlightContext,
  SearchHighlighted,
  snippetAround,
} from "@/components/search-highlight";

function marked(node: ReturnType<typeof highlightMatches>): string[] {
  const { container } = render(<>{node}</>);
  return Array.from(container.querySelectorAll("mark")).map((mark) => mark.textContent ?? "");
}

it("marks every case-insensitive occurrence of the whole search text", () => {
  expect(marked(highlightMatches("SSO or sso, then Sso", "sso"))).toEqual(["SSO", "sso", "Sso"]);
  expect(marked(highlightMatches("reset my password", "my password"))).toEqual(["my password"]);
});

it("marks nothing for an empty search or no match", () => {
  expect(highlightMatches("text", undefined)).toBe("text");
  expect(highlightMatches("text", "  ")).toBe("text");
  expect(highlightMatches("text", "nope")).toBe("text");
});

it("starts a long text shortly before its first match, on a word", () => {
  const text = "SSO comes with the Team plan. Starter has email and password, and Google sign-in.";
  expect(snippetAround(text, "password")).toBe("…has email and password, and Google sign-in.");
  expect(snippetAround("I forgot my password.", "password")).toBe("I forgot my password.");
  expect(snippetAround(text, "nope")).toBe(text);
  expect(snippetAround(text, undefined)).toBe(text);
});

it("highlights the list's search from the context", () => {
  const { container } = render(
    <SearchHighlightContext.Provider value="password">
      <SearchHighlighted text="I forgot my password." />
    </SearchHighlightContext.Provider>,
  );
  expect(container.querySelector("mark")?.textContent).toBe("password");
});
