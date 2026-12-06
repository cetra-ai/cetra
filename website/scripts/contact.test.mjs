import assert from "node:assert/strict";
import { test } from "node:test";
import {
  buildMimeMessage,
  DEFAULT_FROM,
  DEFAULT_TO,
  encodeHeaderWord,
  handleContact,
  isAllowedOrigin,
  MAX_BODY_BYTES,
  MIN_ELAPSED_MS,
  parsePayload,
  readBodyBounded,
  sanitizeHeader,
  TURNSTILE_ACTION,
} from "./contact.mjs";

const NOW = 1_750_000_000_000;

function validPayload(overrides = {}) {
  return {
    topic: "cloud-enterprise",
    name: "Ada Lovelace",
    email: "ada@example.com",
    company: "Analytical Engines Ltd",
    message: "We would like to discuss enterprise volume pricing for our team.",
    startedAt: NOW - MIN_ELAPSED_MS - 500,
    "cf-turnstile-response": "valid-token",
    ...overrides,
  };
}

function makeRequest(payload, options = {}) {
  const {
    method = "POST",
    url = "https://cetra.sh/api/contact",
    origin = "https://cetra.sh",
    contentType = "application/json",
    ip = "203.0.113.10",
    headers = {},
    rawBody,
  } = options;
  const reqHeaders = new Headers(headers);
  if (origin !== null) reqHeaders.set("Origin", origin);
  if (contentType !== null) reqHeaders.set("Content-Type", contentType);
  if (ip !== null) reqHeaders.set("CF-Connecting-IP", ip);

  return new Request(url, {
    method,
    headers: reqHeaders,
    body: method === "GET" || method === "HEAD" ? undefined : (rawBody ?? JSON.stringify(payload)),
  });
}

function decodeRfc2047(headerValue) {
  const parts = headerValue.split("\r\n ");
  const decodedBytes = [];
  for (const part of parts) {
    const match = /^=\?UTF-8\?B\?([A-Za-z0-9+/=]+)\?=$/.exec(part);
    if (!match) return headerValue;
    decodedBytes.push(Buffer.from(match[1], "base64"));
  }
  return Buffer.concat(decodedBytes).toString("utf8");
}

test("GET /api/contact returns 405 with Allow: POST and empty body", async () => {
  const res = await handleContact(makeRequest(null, { method: "GET" }), {});
  assert.equal(res.status, 405);
  assert.equal(res.headers.get("Allow"), "POST");
  assert.equal(await res.text(), "");
});

test("isAllowedOrigin allows production, local dev, and matching preview hosts only", () => {
  assert.equal(isAllowedOrigin("https://cetra.sh", "cetra.sh"), true);
  assert.equal(isAllowedOrigin("http://localhost:4321", "localhost:4321"), true);
  assert.equal(isAllowedOrigin("http://127.0.0.1:4321", "127.0.0.1:4321"), true);
  assert.equal(
    isAllowedOrigin("https://pr-42-cetra-site.abc.workers.dev", "pr-42-cetra-site.abc.workers.dev"),
    true,
  );

  assert.equal(isAllowedOrigin(null, "cetra.sh"), false);
  assert.equal(isAllowedOrigin("", "cetra.sh"), false);
  assert.equal(isAllowedOrigin("not-a-url", "cetra.sh"), false);
  assert.equal(isAllowedOrigin("https://evil.example", "cetra.sh"), false);
  assert.equal(isAllowedOrigin("http://localhost:4321", "cetra.sh"), false);
  assert.equal(isAllowedOrigin("http://localhost:4321", "localhost.evil.com"), false);
  assert.equal(isAllowedOrigin("http://127.0.0.1:4321", "127.0.0.1.evil.com"), false);
  assert.equal(
    isAllowedOrigin("https://pr-42-cetra-site.abc.workers.dev", "pr-99-cetra-site.abc.workers.dev"),
    false,
  );
  assert.equal(
    isAllowedOrigin("https://evil-cetra-site.abc.workers.dev", "evil-cetra-site.abc.workers.dev"),
    false,
  );
});

test("handleContact rejects disallowed origin with 403 and non-JSON Content-Type with 415", async () => {
  const badOrigin = await handleContact(
    makeRequest(validPayload(), { origin: "https://evil.example" }),
    {},
    { now: () => NOW },
  );
  assert.equal(badOrigin.status, 403);
  assert.deepEqual(await badOrigin.json(), { ok: false, error: "Origin not allowed." });

  const badCt = await handleContact(
    makeRequest(validPayload(), { contentType: "text/plain" }),
    {},
    { now: () => NOW },
  );
  assert.equal(badCt.status, 415);
  assert.deepEqual(await badCt.json(), { ok: false, error: "Expected JSON body." });
});

test("readBodyBounded and handleContact enforce MAX_BODY_BYTES via Content-Length and streaming", async () => {
  const byHeader = await handleContact(
    makeRequest(validPayload(), {
      headers: { "Content-Length": String(MAX_BODY_BYTES + 1) },
    }),
    {},
    { now: () => NOW },
  );
  assert.equal(byHeader.status, 413);

  let cancelled = false;
  let pulled = 0;
  const stream = new ReadableStream({
    pull(controller) {
      pulled += 1;
      if (pulled <= 4) {
        controller.enqueue(new Uint8Array(6_000).fill(0x61));
      } else {
        controller.close();
      }
    },
    cancel() {
      cancelled = true;
    },
  });
  const streamedReq = new Request("https://cetra.sh/api/contact", {
    method: "POST",
    headers: {
      Origin: "https://cetra.sh",
      "Content-Type": "application/json",
    },
    body: stream,
    duplex: "half",
  });
  const byStream = await handleContact(streamedReq, {}, { now: () => NOW });
  assert.equal(byStream.status, 413);
  assert.equal(cancelled, true);
  assert.equal(pulled, 3);

  const invalidJson = await handleContact(
    makeRequest(null, { rawBody: "{not-json" }),
    {},
    { now: () => NOW },
  );
  assert.equal(invalidJson.status, 400);
});

test("readBodyBounded reassembles a 4-byte UTF-8 character split across two ReadableStream chunks", async () => {
  const emojiBytes = new TextEncoder().encode("Hello 🚀 world");
  // "Hello " is 6 bytes; "🚀" is bytes 6..10 (4 bytes); split right in the middle of "🚀".
  const chunk1 = emojiBytes.slice(0, 8);
  const chunk2 = emojiBytes.slice(8);

  const stream = new ReadableStream({
    start(controller) {
      controller.enqueue(chunk1);
      controller.enqueue(chunk2);
      controller.close();
    },
  });
  const req = new Request("https://cetra.sh/api/contact", {
    method: "POST",
    body: stream,
    duplex: "half",
  });

  const result = await readBodyBounded(req, MAX_BODY_BYTES);
  assert.deepEqual(result, { ok: true, text: "Hello 🚀 world" });
});

test("parsePayload validates timing, types, bounds, email, and topic", () => {
  assert.equal(parsePayload("[]", NOW).ok, false);
  assert.equal(
    parsePayload(JSON.stringify(validPayload({ startedAt: NOW - 500 })), NOW).status,
    400,
  );
  assert.equal(
    parsePayload(JSON.stringify(validPayload({ startedAt: NOW + 5000 })), NOW).status,
    400,
  );
  assert.equal(parsePayload(JSON.stringify(validPayload({ name: "   " })), NOW).status, 400);
  assert.equal(parsePayload(JSON.stringify(validPayload({ name: 42 })), NOW).status, 400);

  for (const badEmail of ["a,b@c.com", '"Spoof"<a@b.com>', "é@c.com", "no-tld@localhost", "bad"]) {
    const res = parsePayload(JSON.stringify(validPayload({ email: badEmail })), NOW);
    assert.equal(res.ok, false, `expected ${badEmail} to be rejected`);
    assert.equal(res.status, 400);
  }

  assert.equal(parsePayload(JSON.stringify(validPayload({ company: 123 })), NOW).status, 400);
  assert.equal(
    parsePayload(JSON.stringify(validPayload({ "cf-turnstile-response": 123 })), NOW).status,
    400,
  );
  assert.equal(parsePayload(JSON.stringify(validPayload({ topic: "unknown" })), NOW).status, 400);
  assert.equal(
    parsePayload(JSON.stringify(validPayload({ message: "too short" })), NOW).status,
    400,
  );

  const oversized = JSON.stringify(validPayload({ message: "x".repeat(MAX_BODY_BYTES) }));
  assert.equal(parsePayload(oversized, NOW).status, 413);
});

test("honeypot returns 200 without calling Turnstile or sending email", async () => {
  let fetchCalled = false;
  let mailSent = false;
  const res = await handleContact(
    makeRequest(validPayload({ website: "https://spam.example" })),
    {
      TURNSTILE_SECRET: "secret",
      TURNSTILE_HOSTNAMES: "cetra.sh",
      CONTACT_MAIL: {
        send: async () => {
          mailSent = true;
        },
      },
    },
    {
      now: () => NOW,
      fetchImpl: async () => {
        fetchCalled = true;
        throw new Error("should not call fetch");
      },
      createEmailMessage: () => ({}),
    },
  );
  assert.equal(res.status, 200);
  assert.deepEqual(await res.json(), { ok: true });
  assert.equal(fetchCalled, false);
  assert.equal(mailSent, false);
});

test("rate limiter returning { success: false } triggers 429 before parsing or sending", async () => {
  let seenKey = "";
  const res = await handleContact(
    makeRequest(null, { rawBody: "{broken-json", ip: "198.51.100.7" }),
    {
      CONTACT_RATE_LIMIT: {
        limit: async ({ key }) => {
          seenKey = key;
          return { success: false };
        },
      },
    },
    { now: () => NOW },
  );
  assert.equal(seenKey, "contact:198.51.100.7");
  assert.equal(res.status, 429);
});

test("Turnstile siteverify enforces success, action, hostname, remoteip, and config", async () => {
  let capturedForm;
  const okFetch = async (_url, init) => {
    capturedForm = new URLSearchParams(init.body.toString());
    return new Response(
      JSON.stringify({ success: true, action: TURNSTILE_ACTION, hostname: "cetra.sh" }),
      { status: 200 },
    );
  };
  const okRes = await handleContact(
    makeRequest(validPayload(), { ip: "203.0.113.55" }),
    { TURNSTILE_SECRET: "sec", TURNSTILE_HOSTNAMES: "cetra.sh, www.cetra.sh" },
    { now: () => NOW, fetchImpl: okFetch },
  );
  assert.equal(okRes.status, 200);
  assert.equal(capturedForm.get("secret"), "sec");
  assert.equal(capturedForm.get("response"), "valid-token");
  assert.equal(capturedForm.get("remoteip"), "203.0.113.55");

  const misconfigured = await handleContact(
    makeRequest(validPayload()),
    { TURNSTILE_SECRET: "sec", TURNSTILE_HOSTNAMES: "  " },
    { now: () => NOW },
  );
  assert.equal(misconfigured.status, 500);

  const missingToken = await handleContact(
    makeRequest(validPayload({ "cf-turnstile-response": "" })),
    { TURNSTILE_SECRET: "sec", TURNSTILE_HOSTNAMES: "cetra.sh" },
    { now: () => NOW },
  );
  assert.equal(missingToken.status, 400);

  for (const verifyBody of [
    { success: false, action: TURNSTILE_ACTION, hostname: "cetra.sh" },
    { success: true, action: "login", hostname: "cetra.sh" },
    { success: true, action: TURNSTILE_ACTION, hostname: "evil.example" },
  ]) {
    const failed = await handleContact(
      makeRequest(validPayload()),
      { TURNSTILE_SECRET: "sec", TURNSTILE_HOSTNAMES: "cetra.sh" },
      {
        now: () => NOW,
        fetchImpl: async () => new Response(JSON.stringify(verifyBody), { status: 200 }),
      },
    );
    assert.equal(failed.status, 400);
  }

  const non200 = await handleContact(
    makeRequest(validPayload()),
    { TURNSTILE_SECRET: "sec", TURNSTILE_HOSTNAMES: "cetra.sh" },
    {
      now: () => NOW,
      fetchImpl: async () => new Response("error", { status: 503 }),
    },
  );
  assert.equal(non200.status, 400);

  const rejected = await handleContact(
    makeRequest(validPayload()),
    { TURNSTILE_SECRET: "sec", TURNSTILE_HOSTNAMES: "cetra.sh" },
    {
      now: () => NOW,
      fetchImpl: async () => {
        throw new Error("network down");
      },
    },
  );
  assert.equal(rejected.status, 400);
});

test("sanitizeHeader and encodeHeaderWord prevent header injection and respect RFC 2047 bounds", () => {
  assert.equal(
    sanitizeHeader("  Ada\r\nBcc: evil@example.com\x00\x7f  "),
    "AdaBcc: evil@example.com",
  );
  assert.equal(encodeHeaderWord("Plain ASCII subject"), "Plain ASCII subject");

  const nonAscii = "Élodie 日本語テスト 🚀🔥✨ — Enterprise inquiry for cetra observability";
  const encoded = encodeHeaderWord(nonAscii);
  const words = encoded.split("\r\n ");
  assert.ok(words.length > 1);
  for (const word of words) {
    assert.ok(word.length <= 64, `encoded-word exceeds 64 chars: ${word.length}`);
    assert.ok(word.length <= 75, `encoded-word exceeds RFC 2047 75 chars: ${word.length}`);
  }
  assert.ok(`Subject: ${words[0]}`.length <= 76);
  assert.equal(decodeRfc2047(encoded), nonAscii);
});

test("buildMimeMessage emits safe headers and wraps Base64 body cleanly", () => {
  const longParagraph = `Bonjour 🌍 — ${"a".repeat(2_000)}`;
  const raw = buildMimeMessage({
    from: DEFAULT_FROM,
    to: DEFAULT_TO,
    replyTo: "ada@example.com\r\nBcc: spy@evil.example",
    name: "Élodie\nBcc: spy@evil.example",
    company: "Société\rGénérale 🚀",
    topic: "security-review",
    message: longParagraph,
    date: new Date("2026-12-06T00:00:00Z"),
    messageId: "<test-id@cetra.sh>",
  });

  const [headerBlock, bodyBlock] = raw.split("\r\n\r\n");
  const headerLines = headerBlock.split("\r\n");
  assert.ok(headerLines.includes("From: contact@cetra.sh"));
  assert.ok(headerLines.includes("To: hello@cetra.sh"));
  assert.ok(headerLines.includes("Reply-To: ada@example.comBcc: spy@evil.example"));
  assert.ok(headerLines.includes("MIME-Version: 1.0"));
  assert.ok(headerLines.includes("Content-Type: text/plain; charset=utf-8"));
  assert.ok(headerLines.includes("Content-Transfer-Encoding: base64"));
  assert.equal(
    headerLines.some((line) => line.startsWith("Bcc:")),
    false,
  );

  const subjectLine = headerBlock.split(/\r\n(?! )/).find((line) => line.startsWith("Subject: "));
  assert.ok(subjectLine);
  assert.ok(subjectLine.split("\r\n")[0].length <= 76);
  assert.equal(
    decodeRfc2047(subjectLine.slice("Subject: ".length)),
    "[cetra contact - security-review] ÉlodieBcc: spy@evil.example (SociétéGénérale 🚀)",
  );

  const bodyLines = bodyBlock.split("\r\n");
  for (const line of bodyLines) {
    assert.ok(line.length <= 76);
  }
  const decodedBody = Buffer.from(bodyLines.join(""), "base64").toString("utf8");
  assert.ok(decodedBody.includes("Topic: security-review\r\n"));
  assert.ok(decodedBody.includes("Company: SociétéGénérale 🚀\r\n"));
  assert.ok(decodedBody.endsWith(longParagraph));
});

test("handleContact sends EmailMessage when CONTACT_MAIL is bound, handles send errors, and dry-runs when unbound", async () => {
  let sentMsg;
  const sentRes = await handleContact(
    makeRequest(validPayload()),
    {
      CONTACT_MAIL: {
        send: async (msg) => {
          sentMsg = msg;
        },
      },
    },
    {
      now: () => NOW,
      createEmailMessage: (from, to, raw) => ({ from, to, raw }),
    },
  );
  assert.equal(sentRes.status, 200);
  assert.deepEqual(await sentRes.json(), { ok: true });
  assert.equal(sentMsg.from, DEFAULT_FROM);
  assert.equal(sentMsg.to, DEFAULT_TO);
  assert.ok(sentMsg.raw.includes("Reply-To: ada@example.com\r\n"));

  const failRes = await handleContact(
    makeRequest(validPayload()),
    {
      CONTACT_MAIL: {
        send: async () => {
          throw new Error("smtp error with ada@example.com");
        },
      },
    },
    {
      now: () => NOW,
      createEmailMessage: (from, to, raw) => ({ from, to, raw }),
    },
  );
  assert.equal(failRes.status, 502);
  const failBody = await failRes.json();
  assert.equal(failBody.ok, false);
  assert.equal(failBody.error.includes("ada@example.com"), false);

  const dryRes = await handleContact(makeRequest(validPayload()), {}, { now: () => NOW });
  assert.equal(dryRes.status, 200);
  assert.deepEqual(await dryRes.json(), { ok: true, dryRun: true });
});
