import assert from "node:assert/strict";
import { registerHooks } from "node:module";
import { test } from "node:test";

const storage = (globalThis.onboardingStorage = new Map());
registerHooks({
  resolve(specifier, context, next) {
    if (specifier === "@react-native-async-storage/async-storage")
      return {
        url: `data:text/javascript,${encodeURIComponent(`const s = globalThis.onboardingStorage;
          export default {
            getItem: async (key) => s.get(key) ?? null,
            setItem: async (key, value) => { s.set(key, value); },
            removeItem: async (key) => { s.delete(key); },
          };`)}`,
        shortCircuit: true,
      };
    return next(specifier, context);
  },
});

const { readOnboardingProgress, saveOnboardingProgress } =
  await import("./progress.ts");

test("an updated install keeps opening home, and only an unfinished first sign-in resumes setup", async () => {
  storage.set("anarlog:auth:last-sign-in-method", "google");
  assert.equal(await readOnboardingProgress(), null);

  await saveOnboardingProgress("started");
  assert.equal(await readOnboardingProgress(), "started");

  await saveOnboardingProgress("microphone_skipped");
  assert.equal(await readOnboardingProgress(), "microphone_skipped");

  await saveOnboardingProgress(null);
  assert.equal(await readOnboardingProgress(), null);
  assert.equal(storage.get("anarlog:auth:last-sign-in-method"), "google");
});
