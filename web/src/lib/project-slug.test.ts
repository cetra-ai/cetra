import { describe, expect, it } from "vitest";
import { projectSlugError } from "./project-slug";

const SHAPE =
  "Use 2 to 48 lowercase letters, digits and single dashes, starting and ending with a letter or digit.";

describe("projectSlugError", () => {
  it("accepts a valid slug", () => {
    for (const slug of ["bot", "support-bot", "a1", "a".repeat(48)]) {
      expect(projectSlugError(slug)).toBeUndefined();
    }
  });

  it("asks for a slug when it is empty", () => {
    expect(projectSlugError("")).toBe("Enter a slug.");
  });

  it("rejects a slug outside the shape rules", () => {
    for (const slug of ["a", "a".repeat(49), "-bot", "bot-", "a--b", "Bot", "b_t", "bot "]) {
      expect(projectSlugError(slug)).toBe(SHAPE);
    }
  });

  it("rejects the reserved slug settings", () => {
    expect(projectSlugError("settings")).toBe('"settings" is reserved. Choose another slug.');
  });
});
