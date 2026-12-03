/** The first screen's command (D-FR-3). `origin` is the browser's origin. */
export function initCommand(origin: string, org: string, project: string): string {
  return `npx @cetra-ai/cli@latest init --url ${origin} --project ${org}/${project}`;
}

/**
 * The prompt the first screen copies (D-FR-3 amendment): the agent runs `init`, the user approves it
 * in the browser, and the agent follows the prompt `init` prints (`node-cli/src/prompt.ts`), which
 * alone knows the env file, the skill and the traces URL. It never contains a key.
 */
export function firstScreenPrompt(origin: string, org: string, project: string): string {
  return [
    "Add cetra tracing to this app.",
    "",
    "1. Run this in the app's directory:",
    `   ${initCommand(origin, org, project)}`,
    "   It waits until I approve it in my browser, for up to 15 minutes: run it in the background or with a long timeout, and read its output. If no browser page opened, give me the URL and the code it prints.",
    "2. When it ends, it prints a prompt for you. Follow it.",
    "",
    "Never paste the API key into code or chat.",
  ].join("\n");
}
