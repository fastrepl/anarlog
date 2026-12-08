import assert from "node:assert/strict";
import { existsSync } from "node:fs";
import { registerHooks } from "node:module";
import { test } from "node:test";

const root = new URL("../", import.meta.url);
const fixture = (globalThis.privacyStoreFixture = {
  storage: new Map(),
  readError: null,
});
const mocks = {
  "@react-native-async-storage/async-storage": `const f = globalThis.privacyStoreFixture;
    export default {
      getItem: async (key) => {
        if (f.readError) throw f.readError;
        return f.storage.get(key) ?? null;
      },
      setItem: async (key, value) => { f.storage.set(key, value); },
      removeItem: async (key) => { f.storage.delete(key); },
    };`,
};
registerHooks({
  resolve(specifier, context, next) {
    if (mocks[specifier])
      return {
        url: `data:text/javascript,${encodeURIComponent(mocks[specifier])}`,
        shortCircuit: true,
      };
    if (specifier.startsWith(".") && context.parentURL?.startsWith(root.href)) {
      const url = new URL(`${specifier}.ts`, context.parentURL);
      if (existsSync(url)) return { url: url.href, shortCircuit: true };
    }
    return next(specifier, context);
  },
});

const { getPrivacyPreferences, setPrivacyPreference, usageDataHeaders } =
  await import("./privacy-store.ts");

test("a failed privacy read keeps usage data off, never overwrites saved choices, and reads them once storage recovers", async () => {
  const saved = JSON.stringify({
    analytics: false,
    errorReports: false,
    aiConsentedRecipients: ["stt:anarlog"],
  });
  fixture.storage.set("anarlog:device-privacy", saved);
  fixture.readError = new Error("storage unavailable");

  assert.deepEqual(await usageDataHeaders(), { "x-anarlog-usage-data": "off" });
  assert.equal(getPrivacyPreferences().errorReports, false);
  await assert.rejects(setPrivacyPreference("appLock", true));
  assert.equal(fixture.storage.get("anarlog:device-privacy"), saved);

  fixture.readError = null;
  assert.deepEqual(await usageDataHeaders(), { "x-anarlog-usage-data": "off" });
  assert.deepEqual(getPrivacyPreferences().aiConsentedRecipients, [
    "stt:anarlog",
  ]);
});
