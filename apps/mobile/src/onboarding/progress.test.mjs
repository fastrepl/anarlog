import { MutationObserver, QueryClient } from "@tanstack/react-query";
import assert from "node:assert/strict";
import { registerHooks } from "node:module";
import { test } from "node:test";

const storage = (globalThis.onboardingStorage = new Map());
globalThis.failedOnboardingWrites = 0;
registerHooks({
  resolve(specifier, context, next) {
    if (specifier === "@react-native-async-storage/async-storage")
      return {
        url: `data:text/javascript,${encodeURIComponent(`const s = globalThis.onboardingStorage;
          export default {
            getItem: async (key) => s.get(key) ?? null,
            setItem: async (key, value) => {
              if (globalThis.failedOnboardingWrites > 0) {
                globalThis.failedOnboardingWrites -= 1;
                throw new Error("Storage is unavailable");
              }
              s.set(key, value);
            },
            removeItem: async (key) => { s.delete(key); },
          };`)}`,
        shortCircuit: true,
      };
    return next(specifier, context);
  },
});

const { onboardingProgressWrite, readOnboardingProgress } =
  await import("./progress.ts");
const client = new QueryClient();
const save = (progress) =>
  new MutationObserver(client, onboardingProgressWrite).mutate(progress);

test("an updated install keeps opening home, and only an unfinished first sign-in resumes setup", async () => {
  storage.set("anarlog:auth:last-sign-in-method", "google");
  assert.equal(await readOnboardingProgress(), null);

  await save("started");
  assert.equal(await readOnboardingProgress(), "started");

  await save("microphone_skipped");
  assert.equal(await readOnboardingProgress(), "microphone_skipped");

  await save(null);
  assert.equal(await readOnboardingProgress(), null);
  assert.equal(storage.get("anarlog:auth:last-sign-in-method"), "google");
});

test("a failed Skip is retried without reopening setup that finished in the meantime", async () => {
  globalThis.failedOnboardingWrites = 1;
  await save("microphone_skipped");
  assert.equal(await readOnboardingProgress(), "microphone_skipped");

  await save("started");
  globalThis.failedOnboardingWrites = 1;
  await Promise.all([save("microphone_skipped"), save(null)]);
  assert.equal(await readOnboardingProgress(), null);

  await save("started");
  globalThis.failedOnboardingWrites = Infinity;
  await Promise.allSettled([save("microphone_skipped"), save(null)]);
  globalThis.failedOnboardingWrites = 0;
  assert.equal(await readOnboardingProgress(), null);
});
