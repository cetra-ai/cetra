// The cetra-site Worker (D-W-3, D-AO-13): /mcp is the docs MCP server and /api/contact handles
// contact form submissions; every other path is a static asset (assets.run_worker_first).
import { EmailMessage } from "cloudflare:email";
import { handleContact } from "../scripts/contact.mjs";
import { handle as handleMcp } from "../scripts/docs-mcp.mjs";

export default {
  async fetch(request, env) {
    const url = new URL(request.url);
    if (url.pathname === "/mcp") return handleMcp(request, env.ASSETS);
    if (url.pathname === "/api/contact") {
      return handleContact(request, env, {
        createEmailMessage: (from, to, raw) => new EmailMessage(from, to, raw),
      });
    }
    return env.ASSETS.fetch(request);
  },
};
