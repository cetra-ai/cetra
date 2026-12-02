import { expect, it } from "vitest";
import { cn } from "./cn";

it("keeps named type-scale classes alongside text colours", () => {
  expect(cn("text-body text-foreground/60")).toBe("text-body text-foreground/60");
  expect(cn("text-caption text-muted-foreground", "text-destructive")).toBe(
    "text-caption text-destructive",
  );
  expect(cn("bg-foreground text-caption text-background", "max-w-xs text-body")).toBe(
    "bg-foreground text-background max-w-xs text-body",
  );
});

it("resolves conflicts between named type-scale classes", () => {
  expect(cn("text-caption", "text-body")).toBe("text-body");
  expect(cn("text-ui", "text-heading")).toBe("text-heading");
});
