import assert from "node:assert/strict";
import { test } from "node:test";
import {
  buildTemEmail,
  DEFAULT_FROM,
  DEFAULT_TO,
  DELIVERY_ERROR,
  FROM_NAME,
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
const TEM_ENV = { SCALEWAY_TEM_SECRET_KEY: "scw-secret", SCALEWAY_TEM_PROJECT_ID: "project-1" };

/** Records every fetch call and answers with `respond(url, init)`. */
function recordingFetch(respond) {
  const calls = [];
  const fetchImpl = async (url, init) => {
    calls.push({ url: String(url), init });
    return respond(String(url), init);
  };
  return { calls, fetchImpl };
}

/** Runs `fn` with console.error/log/warn captured; returns the captured lines as one string. */
async function captureConsole(fn) {
  const lines = [];
  const saved = { error: console.error, log: console.log, warn: console.warn };
  for (const level of Object.keys(saved)) {
    console[level] = (...args) => lines.push(args.map((a) => JSON.stringify(a)).join(" "));
  }
  try {
    await fn();
  } finally {
    Object.assign(console, saved);
  }
  return lines.join("\n");
}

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

test("honeypot returns 200 without calling Turnstile or Scaleway", async () => {
  const { calls, fetchImpl } = recordingFetch(() => {
    throw new Error("should not call fetch");
  });
  const res = await handleContact(
    makeRequest(validPayload({ website: "https://spam.example" })),
    { ...TEM_ENV, TURNSTILE_SECRET: "secret", TURNSTILE_HOSTNAMES: "cetra.sh" },
    { now: () => NOW, fetchImpl },
  );
  assert.equal(res.status, 200);
  assert.deepEqual(await res.json(), { ok: true });
  assert.equal(calls.length, 0);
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

test("sanitizeHeader strips control characters", () => {
  assert.equal(
    sanitizeHeader("  Ada\r\nBcc: evil@example.com\x00\x7f  "),
    "AdaBcc: evil@example.com",
  );
});

test("buildTemEmail puts the visitor in Reply-To only and strips header injection", () => {
  const email = buildTemEmail({
    from: DEFAULT_FROM,
    to: DEFAULT_TO,
    projectId: "project-1",
    replyTo: "ada@example.com\r\nBcc: spy@evil.example",
    name: "Élodie\nBcc: spy@evil.example",
    company: "Société\rGénérale 🚀",
    topic: "security-review",
    message: "Line one\r\nLine two\rLine three",
  });
  assert.deepEqual(email.from, { email: "no-reply@cetra.sh", name: FROM_NAME });
  assert.deepEqual(email.to, [{ email: "hello@cetra.sh" }]);
  assert.equal(email.project_id, "project-1");
  assert.deepEqual(email.additional_headers, [
    { key: "Reply-To", value: "ada@example.comBcc: spy@evil.example" },
  ]);
  assert.equal(
    email.subject,
    "[cetra contact - security-review] ÉlodieBcc: spy@evil.example (SociétéGénérale 🚀)",
  );
  assert.equal(
    email.text,
    [
      "Topic: security-review",
      "Name: ÉlodieBcc: spy@evil.example",
      "Email: ada@example.comBcc: spy@evil.example",
      "Company: SociétéGénérale 🚀",
      "",
      "Line one\nLine two\nLine three",
    ].join("\n"),
  );
  assert.equal(JSON.stringify(email).includes("\\r"), false);
});

test("buildTemEmail truncates the subject to 160 code points and omits an empty company", () => {
  const email = buildTemEmail({
    from: DEFAULT_FROM,
    to: DEFAULT_TO,
    projectId: "p",
    replyTo: "ada@example.com",
    name: "🚀".repeat(200),
    company: "",
    topic: "general",
    message: "Hello there, a question.",
  });
  assert.equal(Array.from(email.subject).length, 160);
  assert.equal(email.subject.includes("("), false);
  assert.equal(email.text.includes("Company:"), false);
});

test("handleContact posts the email to Scaleway TEM with the key, region and Reply-To", async () => {
  const { calls, fetchImpl } = recordingFetch(
    () => new Response(JSON.stringify({ emails: [{ id: "e1", status: "new" }] }), { status: 200 }),
  );
  const res = await handleContact(makeRequest(validPayload()), TEM_ENV, {
    now: () => NOW,
    fetchImpl,
  });
  assert.equal(res.status, 200);
  assert.deepEqual(await res.json(), { ok: true });
  assert.equal(calls.length, 1);
  const [{ url, init }] = calls;
  assert.equal(url, "https://api.scaleway.com/transactional-email/v1alpha1/regions/fr-par/emails");
  assert.equal(init.method, "POST");
  assert.equal(init.headers["X-Auth-Token"], "scw-secret");
  assert.equal(init.headers["Content-Type"], "application/json");
  assert.ok(init.signal instanceof AbortSignal);
  const body = JSON.parse(init.body);
  assert.deepEqual(body.from, { email: DEFAULT_FROM, name: FROM_NAME });
  assert.deepEqual(body.to, [{ email: DEFAULT_TO }]);
  assert.equal(body.project_id, "project-1");
  assert.equal(
    body.subject,
    "[cetra contact - cloud-enterprise] Ada Lovelace (Analytical Engines Ltd)",
  );
  assert.ok(body.text.endsWith(validPayload().message));
  assert.deepEqual(body.additional_headers, [{ key: "Reply-To", value: "ada@example.com" }]);
  assert.equal(JSON.stringify(body.from).includes("ada@example.com"), false);
});

test("handleContact honours CONTACT_FROM, CONTACT_TO and SCALEWAY_TEM_REGION", async () => {
  const { calls, fetchImpl } = recordingFetch(() => new Response("{}", { status: 200 }));
  const res = await handleContact(
    makeRequest(validPayload()),
    {
      ...TEM_ENV,
      SCALEWAY_TEM_REGION: "nl-ams",
      CONTACT_FROM: "contact@cetra.sh",
      CONTACT_TO: "sales@cetra.sh",
    },
    { now: () => NOW, fetchImpl },
  );
  assert.equal(res.status, 200);
  assert.equal(
    calls[0].url,
    "https://api.scaleway.com/transactional-email/v1alpha1/regions/nl-ams/emails",
  );
  const body = JSON.parse(calls[0].init.body);
  assert.equal(body.from.email, "contact@cetra.sh");
  assert.deepEqual(body.to, [{ email: "sales@cetra.sh" }]);
});

test("handleContact dry-runs without the TEM secret key and rejects a missing project id", async () => {
  const { calls, fetchImpl } = recordingFetch(() => new Response("{}", { status: 200 }));
  const dryRes = await handleContact(
    makeRequest(validPayload()),
    { SCALEWAY_TEM_PROJECT_ID: "project-1" },
    { now: () => NOW, fetchImpl },
  );
  assert.equal(dryRes.status, 200);
  assert.deepEqual(await dryRes.json(), { ok: true, dryRun: true });

  const noProject = await handleContact(
    makeRequest(validPayload()),
    { SCALEWAY_TEM_SECRET_KEY: "scw-secret" },
    { now: () => NOW, fetchImpl },
  );
  assert.equal(noProject.status, 500);
  assert.equal((await noProject.json()).ok, false);
  assert.equal(calls.length, 0);
});

test("handleContact returns 502 on a non-2xx TEM answer and on a network error, logging no PII", async () => {
  const payload = validPayload({ message: "Please call me about the secret project Zeta." });
  let rejected;
  const rejectedLogs = await captureConsole(async () => {
    rejected = await handleContact(makeRequest(payload), TEM_ENV, {
      now: () => NOW,
      fetchImpl: async () =>
        new Response(JSON.stringify({ message: "domain not checked for ada@example.com" }), {
          status: 403,
        }),
    });
  });
  assert.equal(rejected.status, 502);
  assert.deepEqual(await rejected.json(), { ok: false, error: DELIVERY_ERROR });
  assert.match(rejectedLogs, /"status":403/);
  assert.match(rejectedLogs, /"bytes":\d+/);

  let thrown;
  const thrownLogs = await captureConsole(async () => {
    thrown = await handleContact(makeRequest(payload), TEM_ENV, {
      now: () => NOW,
      fetchImpl: async () => {
        throw new TypeError("connect failed for ada@example.com");
      },
    });
  });
  assert.equal(thrown.status, 502);
  assert.deepEqual(await thrown.json(), { ok: false, error: DELIVERY_ERROR });
  assert.match(thrownLogs, /"error":"TypeError"/);

  for (const logs of [rejectedLogs, thrownLogs]) {
    for (const secret of ["ada@example.com", "Ada Lovelace", "Zeta", "Analytical", "scw-secret"]) {
      assert.equal(logs.includes(secret), false, `logs leak ${secret}`);
    }
  }
});
