// @ts-expect-error node builtin, available under Vitest
import { readFileSync } from "node:fs";
// @ts-expect-error node builtin, available under Vitest
import { dirname, join } from "node:path";
// @ts-expect-error node builtin, available under Vitest
import { fileURLToPath } from "node:url";
import { expect, it } from "vitest";
import { firstScreenPrompt, initCommand } from "./agent-prompt";

const ORIGIN = "https://cell.example";

it("builds the init command", () => {
  expect(initCommand(ORIGIN, "acme", "support-bot")).toBe(
    "npx @cetra-ai/cli@latest init --url https://cell.example --project acme/support-bot",
  );
});

it("has the agent run init and follow its prompt", () => {
  const lines = firstScreenPrompt(ORIGIN, "acme", "support-bot").split("\n");
  expect(lines[0]).toBe("Add cetra tracing to this app.");
  expect(lines[2]).toBe("1. Run this in the app's directory:");
  expect(lines[3]).toBe(
    "   npx @cetra-ai/cli@latest init --url https://cell.example --project acme/support-bot",
  );
  expect(lines[5]).toBe("2. When it ends, it prints a prompt for you. Follow it.");
  expect(lines[lines.length - 1]).toBe("Never paste the API key into code or chat.");
});

it("never contains a key", () => {
  const prompt = firstScreenPrompt(ORIGIN, "acme", "support-bot");
  expect(prompt).not.toMatch(/sk-cetra-/);
  expect(prompt).not.toContain("CETRA_API_KEY=");
});

it("is the prompt the coding-agent page shows", () => {
  const page = readFileSync(
    join(
      dirname(fileURLToPath(import.meta.url)),
      "../../../../website/src/content/docs/docs/get-started/coding-agent.mdx",
    ),
    "utf8",
  );
  expect(
    page.includes(`\`\`\`text\n${firstScreenPrompt("<SERVER_URL>", "<ORG>", "<PROJECT>")}\n\`\`\``),
  ).toBe(true);
});
