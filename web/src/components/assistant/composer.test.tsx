import { render, screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, expect, it, vi } from "vitest";
import { Composer } from "@/components/assistant/composer";
import { resetEmbedModeForTests } from "@/lib/embed";

afterEach(() => {
  resetEmbedModeForTests();
});

function renderComposer() {
  const onSend = vi.fn();
  render(
    <Composer
      value="Which prompts got worse?"
      onChange={() => {}}
      onSend={onSend}
      onStop={() => {}}
      streaming={false}
      context={{ page: "traces" }}
      onRemove={() => {}}
    />,
  );
  return onSend;
}

it("sends on click and on Enter", async () => {
  const user = userEvent.setup();
  const onSend = renderComposer();
  await user.click(screen.getByRole("button", { name: "Send" }));
  await user.type(screen.getByLabelText("Message the assistant"), "{Enter}");
  expect(onSend).toHaveBeenCalledTimes(2);
});

it("sends nothing in embed mode", async () => {
  resetEmbedModeForTests(true);
  const user = userEvent.setup();
  const onSend = renderComposer();
  await user.click(screen.getByRole("button", { name: "Send" }));
  await user.type(screen.getByLabelText("Message the assistant"), "{Enter}");
  expect(onSend).not.toHaveBeenCalled();
});
