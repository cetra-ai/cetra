// The app tsconfig only includes the DOM types, so the builtins are suppressed here, as in
// src/test/contrast.test.ts.
// @ts-expect-error node builtin, available under Vitest
import { readFileSync } from "node:fs";
// @ts-expect-error node builtin, available under Vitest
import { dirname, join } from "node:path";
// @ts-expect-error node builtin, available under Vitest
import { fileURLToPath } from "node:url";
import { render } from "@testing-library/react";
import { describe, expect, it } from "vitest";
import { Skeleton } from "./skeleton";

const styles = readFileSync(
  join(dirname(fileURLToPath(import.meta.url)), "../../styles.css"),
  "utf8",
) as string;

describe("Skeleton", () => {
  it("uses the delayed skeleton animation, not the immediate pulse", () => {
    const { container } = render(<Skeleton className="h-8 w-full" />);
    const skeleton = container.querySelector('[data-slot="skeleton"]');
    expect(skeleton).toHaveClass("skeleton", "h-8", "w-full");
    expect(skeleton).not.toHaveClass("animate-pulse");
  });

  it("stays hidden for 300 ms before it pulses, with or without reduced motion", () => {
    const rules = [...styles.matchAll(/\.skeleton\s*\{([^}]*)\}/g)].map((match) => match[1]);
    expect(rules).toHaveLength(2);
    for (const rule of rules) {
      expect(rule).toContain("skeleton-wait 300ms step-end");
    }
    expect(rules[0]).toContain("skeleton-pulse 2s cubic-bezier(0.4, 0, 0.6, 1) 300ms infinite");
    expect(rules[1]).not.toContain("skeleton-pulse");
    expect(styles).toMatch(/@keyframes skeleton-wait\s*\{\s*from,\s*to\s*\{\s*visibility: hidden;/);
  });
});
