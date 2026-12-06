import assert from "node:assert/strict";
import { test } from "node:test";
import { signupUrl } from "./site.ts";

test("signupUrl appends ref to CLOUD.signup", () => {
  assert.equal(signupUrl("hero"), "https://app.cetra.sh/signup?ref=hero");
});

test("signupUrl preserves ?plan=pro and appends ref", () => {
  assert.equal(
    signupUrl("pricing-card", "?plan=pro"),
    "https://app.cetra.sh/signup?plan=pro&ref=pricing-card",
  );
});

test("signupUrl preserves multiple query params and appends ref", () => {
  assert.equal(
    signupUrl("pricing-teams", "?plan=pro&addons=teams"),
    "https://app.cetra.sh/signup?plan=pro&addons=teams&ref=pricing-teams",
  );
});

test("signupUrl accepts extraQuery without leading question mark", () => {
  assert.equal(
    signupUrl("pricing-card", "plan=starter"),
    "https://app.cetra.sh/signup?plan=starter&ref=pricing-card",
  );
});

test("signupUrl overrides an existing ref param", () => {
  assert.equal(
    signupUrl("override", "?plan=pro&ref=old"),
    "https://app.cetra.sh/signup?plan=pro&ref=override",
  );
});
