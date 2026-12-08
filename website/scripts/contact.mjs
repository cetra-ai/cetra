// Web-Standard handler for POST /api/contact (D-AO-13, D-W-33): zero Node built-ins and
// zero cloudflare:* imports so it runs both in the Cloudflare Worker (without nodejs_compat) and
// under `node --test`. Delivers through Scaleway Transactional Email's HTTP API. Never logs
// payload content, emails, keys, or other PII: only status codes and sizes.

export const CONTACT_TOPICS = /** @type {const} */ ([
  "self-hosted-licence",
  "cloud-enterprise",
  "security-review",
  "feedback",
  "general",
]);
export const MAX_BODY_BYTES = 16_384;
export const MIN_ELAPSED_MS = 1_500;
export const TURNSTILE_ACTION = "contact";
export const TURNSTILE_VERIFY_URL = "https://challenges.cloudflare.com/turnstile/v0/siteverify";
export const DEFAULT_FROM = "no-reply@cetra.sh";
export const FROM_NAME = "cetra.sh contact form";
export const DEFAULT_TO = "hello@cetra.sh";
export const DEFAULT_TEM_REGION = "fr-par";
export const DELIVERY_ERROR = "Could not deliver your message. Email hello@cetra.sh directly.";

const EMAIL_RE = /^[a-zA-Z0-9.!#$%&'*+/=?^_`{|}~-]+@[a-zA-Z0-9-]+(?:\.[a-zA-Z0-9-]+)+$/;
const LOCAL_HOST_RE = /^(localhost|127\.0\.0\.1)(:\d+)?$/;
const PREVIEW_HOST_RE = /^pr-\d+-cetra-site\.[a-z0-9-]+\.workers\.dev$/;

/**
 * Strips ASCII control chars (0x00-0x1f, 0x7f) without a control-char regex
 * (Biome lint/suspicious/noControlCharactersInRegex is an error).
 * @param {string} value
 * @returns {string}
 */
export function sanitizeHeader(value) {
  let out = "";
  for (const ch of value) {
    const code = ch.charCodeAt(0);
    if (code >= 0x20 && code !== 0x7f) out += ch;
  }
  return out.trim();
}

/**
 * @param {string | null} origin
 * @param {string} requestHost
 * @returns {boolean}
 */
export function isAllowedOrigin(origin, requestHost) {
  if (!origin) return false;
  let originUrl;
  try {
    originUrl = new URL(origin);
  } catch {
    return false;
  }
  if (originUrl.origin === "https://cetra.sh" && requestHost === "cetra.sh") {
    return true;
  }
  if (
    (originUrl.protocol === "http:" || originUrl.protocol === "https:") &&
    (originUrl.hostname === "localhost" || originUrl.hostname === "127.0.0.1") &&
    LOCAL_HOST_RE.test(requestHost)
  ) {
    return true;
  }
  if (
    originUrl.protocol === "https:" &&
    PREVIEW_HOST_RE.test(originUrl.hostname) &&
    originUrl.host === requestHost
  ) {
    return true;
  }
  return false;
}

/**
 * Reads `request.body` incrementally and aborts as soon as bytes exceed `maxBytes`
 * so arbitrarily large bodies cannot exhaust the 128 MB Worker isolate.
 * @param {Request} request
 * @param {number} [maxBytes]
 * @returns {Promise<{ ok: true, text: string } | { ok: false, status: 413, error: string }>}
 */
export async function readBodyBounded(request, maxBytes = MAX_BODY_BYTES) {
  const rawLength = request.headers.get("Content-Length");
  if (rawLength !== null) {
    const parsedLength = Number.parseInt(rawLength, 10);
    if (Number.isFinite(parsedLength) && parsedLength > maxBytes) {
      return { ok: false, status: 413, error: "Message is too large." };
    }
  }
  if (!request.body) return { ok: true, text: "" };

  const reader = request.body.getReader();
  /** @type {Uint8Array[]} */
  const chunks = [];
  let total = 0;
  try {
    while (true) {
      const { done, value } = await reader.read();
      if (done) break;
      if (value) {
        total += value.byteLength;
        if (total > maxBytes) {
          await reader.cancel().catch(() => {});
          return { ok: false, status: 413, error: "Message is too large." };
        }
        chunks.push(value);
      }
    }
  } finally {
    reader.releaseLock();
  }

  const combined = new Uint8Array(total);
  let offset = 0;
  for (const chunk of chunks) {
    combined.set(chunk, offset);
    offset += chunk.byteLength;
  }
  return { ok: true, text: new TextDecoder().decode(combined) };
}

/**
 * @param {string} rawText
 * @param {number} [nowMs]
 * @returns
 *   | { ok: true, honeypot: true }
 *   | { ok: true, honeypot: false, value: { name: string, email: string, company: string, topic: string, message: string, turnstileToken: string } }
 *   | { ok: false, status: number, error: string }
 */
export function parsePayload(rawText, nowMs = Date.now()) {
  if (new TextEncoder().encode(rawText).byteLength > MAX_BODY_BYTES) {
    return { ok: false, status: 413, error: "Message is too large." };
  }

  let data;
  try {
    data = JSON.parse(rawText);
  } catch {
    return { ok: false, status: 400, error: "Invalid request body." };
  }
  if (!data || typeof data !== "object" || Array.isArray(data)) {
    return { ok: false, status: 400, error: "Invalid request body." };
  }

  if (typeof data.website === "string" && data.website.trim() !== "") {
    return { ok: true, honeypot: true };
  }

  if (
    typeof data.startedAt !== "number" ||
    !Number.isFinite(data.startedAt) ||
    nowMs - data.startedAt < MIN_ELAPSED_MS
  ) {
    return { ok: false, status: 400, error: "Please wait a moment before sending." };
  }

  if (typeof data.name !== "string") {
    return { ok: false, status: 400, error: "Please enter your name." };
  }
  const name = data.name.trim();
  const nameLen = Array.from(name).length;
  if (nameLen < 1 || nameLen > 120) {
    return { ok: false, status: 400, error: "Name must be between 1 and 120 characters." };
  }

  if (typeof data.email !== "string") {
    return { ok: false, status: 400, error: "Please enter a valid email address." };
  }
  const email = data.email.trim();
  if (email.length < 3 || email.length > 254 || !EMAIL_RE.test(email)) {
    return { ok: false, status: 400, error: "Please enter a valid email address." };
  }

  if (data.company !== undefined && typeof data.company !== "string") {
    return { ok: false, status: 400, error: "Company must be text." };
  }
  const company = typeof data.company === "string" ? data.company.trim() : "";
  if (Array.from(company).length > 120) {
    return { ok: false, status: 400, error: "Company must be 120 characters or fewer." };
  }

  if (
    typeof data.topic !== "string" ||
    !(/** @type {readonly string[]} */ (CONTACT_TOPICS).includes(data.topic))
  ) {
    return { ok: false, status: 400, error: "Please choose a valid topic." };
  }

  if (typeof data.message !== "string") {
    return { ok: false, status: 400, error: "Please enter a message." };
  }
  const message = data.message.trim();
  const msgLen = Array.from(message).length;
  if (msgLen < 10 || msgLen > 4000) {
    return { ok: false, status: 400, error: "Message must be between 10 and 4000 characters." };
  }

  const rawToken = data["cf-turnstile-response"] ?? data.turnstileToken;
  if (rawToken !== undefined && typeof rawToken !== "string") {
    return { ok: false, status: 400, error: "Invalid verification token." };
  }
  const turnstileToken = typeof rawToken === "string" ? rawToken.trim() : "";
  if (turnstileToken.length > 2048) {
    return { ok: false, status: 400, error: "Invalid verification token." };
  }

  return {
    ok: true,
    honeypot: false,
    value: {
      name,
      email,
      company,
      topic: data.topic,
      message,
      turnstileToken,
    },
  };
}

/**
 * The Scaleway Transactional Email "create email" URL for a region.
 * @param {string} region
 * @returns {string}
 */
export function temEmailsUrl(region) {
  return `https://api.scaleway.com/transactional-email/v1alpha1/regions/${encodeURIComponent(region)}/emails`;
}

/**
 * Builds the JSON body of Scaleway TEM's `POST .../emails`. The visitor's address goes in
 * Reply-To only; From is a fixed sender on the verified cetra.sh domain.
 * @param {{ from: string, to: string, projectId: string, replyTo: string, name: string, company: string, topic: string, message: string }} opts
 */
export function buildTemEmail({ from, to, projectId, replyTo, name, company, topic, message }) {
  const safeReplyTo = sanitizeHeader(replyTo);
  const safeName = sanitizeHeader(name);
  const safeCompany = sanitizeHeader(company);
  const safeTopic = sanitizeHeader(topic);

  const rawSubject = `[cetra contact - ${safeTopic}] ${safeName}${safeCompany ? ` (${safeCompany})` : ""}`;
  const subject = Array.from(rawSubject).slice(0, 160).join("");

  const lines = [`Topic: ${safeTopic}`, `Name: ${safeName}`, `Email: ${safeReplyTo}`];
  if (safeCompany) lines.push(`Company: ${safeCompany}`);
  lines.push("", message.replace(/\r\n|\r/g, "\n"));

  return {
    from: { email: from, name: FROM_NAME },
    to: [{ email: to }],
    subject,
    text: lines.join("\n"),
    project_id: projectId,
    additional_headers: [{ key: "Reply-To", value: safeReplyTo }],
  };
}

/**
 * Sends one email through Scaleway TEM. Logs only the HTTP status or the error's class.
 * @param {{ secretKey: string, region: string, email: ReturnType<typeof buildTemEmail>, fetchImpl?: typeof fetch }} opts
 * @returns {Promise<boolean>}
 */
export async function sendTemEmail({ secretKey, region, email, fetchImpl = fetch }) {
  const body = JSON.stringify(email);
  const bytes = new TextEncoder().encode(body).byteLength;
  let response;
  try {
    response = await fetchImpl(temEmailsUrl(region), {
      method: "POST",
      headers: { "Content-Type": "application/json", "X-Auth-Token": secretKey },
      body,
      signal: AbortSignal.timeout(10_000),
    });
  } catch (err) {
    console.error("contact: TEM request failed", {
      error: err instanceof Error ? err.name : "unknown",
      bytes,
    });
    return false;
  }
  await response.body?.cancel().catch(() => {});
  if (!response.ok) {
    console.error("contact: TEM rejected the email", { status: response.status, bytes });
    return false;
  }
  return true;
}

/**
 * @param {{ secret: string, token: string, remoteIp?: string | null, allowedHostnames: readonly string[], fetchImpl?: typeof fetch }} opts
 * @returns {Promise<{ ok: true } | { ok: false, reason: string }>}
 */
export async function verifyTurnstile({
  secret,
  token,
  remoteIp,
  allowedHostnames,
  fetchImpl = fetch,
}) {
  if (!token) return { ok: false, reason: "missing-token" };

  const body = new URLSearchParams({ secret, response: token });
  if (remoteIp) body.set("remoteip", remoteIp);

  let data;
  try {
    const response = await fetchImpl(TURNSTILE_VERIFY_URL, {
      method: "POST",
      headers: { "Content-Type": "application/x-www-form-urlencoded" },
      body,
      signal: AbortSignal.timeout(10_000),
    });
    if (!response.ok) return { ok: false, reason: "verify-error" };
    data = await response.json();
  } catch {
    return { ok: false, reason: "verify-error" };
  }

  if (data?.success !== true) return { ok: false, reason: "verification-failed" };
  if (data?.action !== TURNSTILE_ACTION) return { ok: false, reason: "action-mismatch" };
  if (typeof data?.hostname !== "string" || !allowedHostnames.includes(data.hostname)) {
    return { ok: false, reason: "hostname-mismatch" };
  }
  return { ok: true };
}

/**
 * @param {number} status
 * @param {Record<string, unknown>} body
 * @returns {Response}
 */
function json(status, body) {
  return new Response(JSON.stringify(body), {
    status,
    headers: {
      "Content-Type": "application/json; charset=utf-8",
      "Cache-Control": "no-store",
    },
  });
}

/**
 * @param {Request} request
 * @param {Record<string, any>} env
 * @param {{ fetchImpl?: typeof fetch, now?: () => number }} [deps]
 * @returns {Promise<Response>}
 */
export async function handleContact(request, env, deps = {}) {
  const now = deps.now ?? (() => Date.now());
  if (request.method !== "POST") {
    return new Response(null, { status: 405, headers: { Allow: "POST" } });
  }

  const requestHost = new URL(request.url).host;
  if (!isAllowedOrigin(request.headers.get("Origin"), requestHost)) {
    return json(403, { ok: false, error: "Origin not allowed." });
  }

  if (!(request.headers.get("Content-Type") ?? "").toLowerCase().startsWith("application/json")) {
    return json(415, { ok: false, error: "Expected JSON body." });
  }

  if (env?.CONTACT_RATE_LIMIT?.limit) {
    const ip = request.headers.get("CF-Connecting-IP") || "unknown";
    const { success } = await env.CONTACT_RATE_LIMIT.limit({ key: `contact:${ip}` });
    if (!success) {
      return json(429, {
        ok: false,
        error: "Too many requests. Please wait a minute and try again.",
      });
    }
  }

  const body = await readBodyBounded(request, MAX_BODY_BYTES);
  if (!body.ok) return json(body.status, { ok: false, error: body.error });

  const parsed = parsePayload(body.text, now());
  if (!parsed.ok) return json(parsed.status, { ok: false, error: parsed.error });
  if (parsed.honeypot) return json(200, { ok: true });

  if (env?.TURNSTILE_SECRET) {
    const allowedHostnames = (env.TURNSTILE_HOSTNAMES ?? "")
      .split(",")
      .map((h) => h.trim())
      .filter(Boolean);
    if (allowedHostnames.length === 0) {
      return json(500, {
        ok: false,
        error: "Verification is misconfigured. Email hello@cetra.sh directly.",
      });
    }
    const res = await verifyTurnstile({
      secret: env.TURNSTILE_SECRET,
      token: parsed.value.turnstileToken,
      remoteIp: request.headers.get("CF-Connecting-IP"),
      allowedHostnames,
      fetchImpl: deps.fetchImpl,
    });
    if (!res.ok) {
      return json(400, { ok: false, error: "Verification failed. Please retry the check." });
    }
  }

  if (!env?.SCALEWAY_TEM_SECRET_KEY) return json(200, { ok: true, dryRun: true });
  if (!env.SCALEWAY_TEM_PROJECT_ID) {
    return json(500, {
      ok: false,
      error: "Email delivery is misconfigured. Email hello@cetra.sh directly.",
    });
  }

  const email = buildTemEmail({
    from: env.CONTACT_FROM || DEFAULT_FROM,
    to: env.CONTACT_TO || DEFAULT_TO,
    projectId: env.SCALEWAY_TEM_PROJECT_ID,
    replyTo: parsed.value.email,
    name: parsed.value.name,
    company: parsed.value.company,
    topic: parsed.value.topic,
    message: parsed.value.message,
  });
  const sent = await sendTemEmail({
    secretKey: env.SCALEWAY_TEM_SECRET_KEY,
    region: env.SCALEWAY_TEM_REGION || DEFAULT_TEM_REGION,
    email,
    fetchImpl: deps.fetchImpl,
  });
  if (!sent) return json(502, { ok: false, error: DELIVERY_ERROR });
  return json(200, { ok: true });
}
