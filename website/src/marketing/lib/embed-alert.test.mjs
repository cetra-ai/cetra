import assert from "node:assert/strict";
import { test } from "node:test";
import { armEmbedAlert, HOVER_DELAY_MS, IN_VIEW_DELAY_MS } from "./embed-alert.mjs";

/** A root with a dataset and pointer listeners, and an env whose timers and views run on demand. */
function setup({ canHover }) {
  const listeners = {};
  const root = {
    dataset: {},
    addEventListener: (name, listener) => {
      listeners[name] = [...(listeners[name] ?? []), listener];
    },
  };
  const timers = [];
  const views = [];
  const env = {
    canHover: () => canHover,
    observe: (element, onInView) => views.push({ element, onInView }),
    setTimeout: (callback, delay) => timers.push({ callback, delay }),
  };
  armEmbedAlert(root, env);
  const fire = (name) => {
    for (const listener of listeners[name] ?? []) listener();
  };
  return { root, timers, views, fire };
}

test("shows the alert a beat after the first hover, once", () => {
  const { root, timers, views, fire } = setup({ canHover: true });
  assert.equal(views.length, 0);
  assert.equal(root.dataset.embedAlert, undefined);
  fire("pointerenter");
  fire("pointerenter");
  assert.deepEqual(
    timers.map((timer) => timer.delay),
    [HOVER_DELAY_MS],
  );
  timers[0].callback();
  assert.equal(root.dataset.embedAlert, "shown");
});

test("on a screen without hover, shows it a few seconds after the preview is in view", () => {
  const { root, timers, views, fire } = setup({ canHover: false });
  fire("pointerenter");
  assert.equal(timers.length, 0);
  assert.equal(views.length, 1);
  assert.equal(views[0].element, root);
  views[0].onInView();
  assert.deepEqual(
    timers.map((timer) => timer.delay),
    [IN_VIEW_DELAY_MS],
  );
  timers[0].callback();
  assert.equal(root.dataset.embedAlert, "shown");
});
