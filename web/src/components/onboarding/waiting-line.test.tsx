import { render, screen } from "@testing-library/react";
import { expect, it } from "vitest";
import { WAITING_LINE } from "@/components/onboarding/snippets";
import { WaitingLine } from "@/components/onboarding/waiting-line";

it("shows a spinner that stops under reduced motion while waiting", () => {
  render(<WaitingLine />);
  const status = screen.getByRole("status");
  expect(status).toHaveTextContent(WAITING_LINE);
  const icon = status.querySelector("svg");
  expect(icon).toHaveClass("animate-spin", "motion-reduce:animate-none");
  expect(icon).toHaveAttribute("aria-hidden", "true");
});

it("shows a check without a spinner once the first trace arrived", () => {
  render(<WaitingLine received />);
  const status = screen.getByRole("status");
  expect(status).toHaveTextContent("First trace received");
  expect(status).not.toHaveTextContent(WAITING_LINE);
  expect(status.querySelector(".animate-spin")).toBeNull();
});
