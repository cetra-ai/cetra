// Web-Standard handler for POST /api/contact (D-AO-13, Design D3): zero Node built-ins and
// zero cloudflare:* imports so it runs both in the Cloudflare Worker (without nodejs_compat) and
// under `node --test`. Never logs payload content, emails, or other PII.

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
export const DEFAULT_FROM = "contact@cetra.sh";
export const DEFAULT_TO = "hello@cetra.sh";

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
 * Encodes a Uint8Array as Base64 using pure Web Standards (zero Node built-ins).
 * @param {Uint8Array} bytes
 * @returns {string}
 */
function bytesToBase64(bytes) {
  let binary = "";
  for (const b of bytes) binary += String.fromCharCode(b);
  return btoa(binary);
}

/**
 * RFC 2047 UTF-8 Base64 header encoder: returns plain ASCII unchanged; when non-ASCII
 * characters are present, chunks on Unicode code-point boundaries so each chunk is
 * <= 39 UTF-8 bytes (<= 52 Base64 chars -> <= 64 chars per `=?UTF-8?B?...?=` token,
 * keeping even the first `Subject: ` line <= 73 chars and strictly within RFC 2047 §2's
 * 75-char limit) and joins with `\r\n `.
 * @param {string} value
 * @returns {string}
 */
export function encodeHeaderWord(value) {
  let ascii = true;
  for (let i = 0; i < value.length; i++) {
    if (value.charCodeAt(i) > 0x7e) {
      ascii = false;
      break;
    }
  }
  if (ascii) return value;
  const encoder = new TextEncoder();
  const words = [];
  /** @type {number[]} */
  let chunk = [];
  for (const cp of value) {
    const encoded = encoder.encode(cp);
    if (chunk.length > 0 && chunk.length + encoded.length > 39) {
      words.push(`=?UTF-8?B?${bytesToBase64(new Uint8Array(chunk))}?=`);
      chunk = [];
    }
    for (const b of encoded) chunk.push(b);
  }
  if (chunk.length > 0) {
    words.push(`=?UTF-8?B?${bytesToBase64(new Uint8Array(chunk))}?=`);
  }
  return words.join("\r\n ");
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
 * @param {{ from: string, to: string, replyTo: string, name: string, company: string, topic: string, message: string, date?: Date, messageId?: string }} opts
 * @returns {string}
 */
export function buildMimeMessage({
  from,
  to,
  replyTo,
  name,
  company,
  topic,
  message,
  date = new Date(),
  messageId,
}) {
  const safeFrom = sanitizeHeader(from);
  const safeTo = sanitizeHeader(to);
  const safeReplyTo = sanitizeHeader(replyTo);
  const safeName = sanitizeHeader(name);
  const safeCompany = sanitizeHeader(company);
  const safeTopic = sanitizeHeader(topic);

  const rawSubject = `[cetra contact - ${safeTopic}] ${safeName}${safeCompany ? ` (${safeCompany})` : ""}`;
  const truncatedSubject = Array.from(rawSubject).slice(0, 160).join("");
  const subject = encodeHeaderWord(truncatedSubject);
  const id = sanitizeHeader(messageId ?? `<${crypto.randomUUID()}@cetra.sh>`);

  const normalizedMessage = message.replace(/\r\n|\r/g, "\n").replace(/\n/g, "\r\n");
  const bodyLines = [`Topic: ${safeTopic}`, `Name: ${safeName}`, `Email: ${safeReplyTo}`];
  if (safeCompany) bodyLines.push(`Company: ${safeCompany}`);
  bodyLines.push("", normalizedMessage);
  const plainBody = bodyLines.join("\r\n");

  const b64Body = bytesToBase64(new TextEncoder().encode(plainBody));
  const wrappedBodyLines = [];
  for (let i = 0; i < b64Body.length; i += 76) {
    wrappedBodyLines.push(b64Body.slice(i, i + 76));
  }

  const headers = [
    `From: ${safeFrom}`,
    `To: ${safeTo}`,
    `Reply-To: ${safeReplyTo}`,
    `Subject: ${subject}`,
    `Date: ${date.toUTCString()}`,
    `Message-ID: ${id}`,
    "MIME-Version: 1.0",
    "Content-Type: text/plain; charset=utf-8",
    "Content-Transfer-Encoding: base64",
  ];

  return `${headers.join("\r\n")}\r\n\r\n${wrappedBodyLines.join("\r\n")}`;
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
 * @param {{ createEmailMessage?: (from: string, to: string, raw: string) => unknown, fetchImpl?: typeof fetch, now?: () => number }} [deps]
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

  const from = env?.CONTACT_FROM || DEFAULT_FROM;
  const to = env?.CONTACT_TO || DEFAULT_TO;
  const rawMime = buildMimeMessage({
    from,
    to,
    replyTo: parsed.value.email,
    name: parsed.value.name,
    company: parsed.value.company,
    topic: parsed.value.topic,
    message: parsed.value.message,
    date: new Date(now()),
  });

  if (env?.CONTACT_MAIL?.send && deps.createEmailMessage) {
    try {
      await env.CONTACT_MAIL.send(deps.createEmailMessage(from, to, rawMime));
    } catch {
      return json(502, {
        ok: false,
        error: "Could not deliver your message. Email hello@cetra.sh directly.",
      });
    }
    return json(200, { ok: true });
  }

  return json(200, { ok: true, dryRun: true });
}
