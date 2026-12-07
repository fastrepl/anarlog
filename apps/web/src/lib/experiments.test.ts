import assert from "node:assert/strict";
import test from "node:test";

import {
  EXPERIMENTS,
  createExperimentSubscription,
  experimentProperties,
  resolveExperimentVariant,
} from "./experiments.ts";

test("resolves declared variants and falls back to control", () => {
  assert.equal(
    resolveExperimentVariant("downloadLayout", undefined),
    "control",
  );
  assert.equal(resolveExperimentVariant("downloadLayout", false), "control");
  assert.equal(resolveExperimentVariant("downloadLayout", "bogus"), "control");
  assert.equal(
    resolveExperimentVariant("downloadLayout", "three-column"),
    "three-column",
  );
  assert.equal(
    resolveExperimentVariant("downloadLayout", "control"),
    "control",
  );
});

test("every experiment lists control first with a unique flag key", () => {
  const flags = new Set<string>();
  for (const { flag, variants } of Object.values(EXPERIMENTS)) {
    assert.equal(variants[0], "control");
    assert.ok(/^web-[a-z0-9-]+$/.test(flag), flag);
    assert.ok(!flags.has(flag), `duplicate flag ${flag}`);
    flags.add(flag);
  }
});

test("experiment properties are analytics-safe tokens", () => {
  assert.deepEqual(experimentProperties("downloadLayout", "three-column"), {
    experiment: "web-download-layout",
    variant: "three-column",
  });
});

test("activates experiment variant when analytics client becomes ready in-place after consent", () => {
  const preConsent = createExperimentSubscription("downloadLayout", null);
  assert.deepEqual(preConsent.getSnapshot(), {
    variant: "control",
    ready: false,
  });

  let flagsCallback: (() => void) | null = null;
  let unsubscribed = false;
  const postConsent = createExperimentSubscription("downloadLayout", {
    onFeatureFlags: (cb) => {
      flagsCallback = cb;
      return () => {
        unsubscribed = true;
        flagsCallback = null;
      };
    },
    getFeatureFlag: (flag) =>
      flag === "web-download-layout" ? "three-column" : undefined,
  });

  let updates = 0;
  const unsubscribe = postConsent.subscribe(() => {
    updates += 1;
  });
  assert.deepEqual(postConsent.getSnapshot(), {
    variant: "control",
    ready: false,
  });

  assert.ok(flagsCallback);
  (flagsCallback as () => void)();
  assert.equal(updates, 1);
  assert.deepEqual(postConsent.getSnapshot(), {
    variant: "three-column",
    ready: true,
  });

  unsubscribe();
  assert.equal(unsubscribed, true);
});
