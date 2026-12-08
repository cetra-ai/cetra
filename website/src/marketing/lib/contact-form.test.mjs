import assert from "node:assert/strict";
import { test } from "node:test";
import { NETWORK_ERROR, submitOutcome } from "./contact-form.mjs";

test("a 2xx answer with ok: true is sent, including a dry run", () => {
  assert.deepEqual(submitOutcome(true, { ok: true }), { sent: true });
  assert.deepEqual(submitOutcome(true, { ok: true, dryRun: true }), { sent: true });
});

test("an error that already names the email is shown as is", () => {
  const error = "Could not deliver your message. Email hello@cetra.sh directly.";
  assert.deepEqual(submitOutcome(false, { ok: false, error }), { sent: false, message: error });
});

test("an error without the email gets the direct-email fallback", () => {
  assert.deepEqual(
    submitOutcome(false, { ok: false, error: "Verification failed. Please retry the check." }),
    {
      sent: false,
      message:
        "Verification failed. Please retry the check. You can also email hello@cetra.sh directly.",
    },
  );
});

test("a non-JSON body, a missing ok or a 2xx with ok: false is not sent", () => {
  const generic = {
    sent: false,
    message: "Could not send your message. You can also email hello@cetra.sh directly.",
  };
  assert.deepEqual(submitOutcome(false, null), generic);
  assert.deepEqual(submitOutcome(true, {}), generic);
  assert.deepEqual(submitOutcome(true, { ok: "yes" }), generic);
  assert.deepEqual(submitOutcome(true, { ok: false, error: 42 }), generic);
});

test("the network error offers the direct email", () => {
  assert.ok(NETWORK_ERROR.includes("hello@cetra.sh"));
});
