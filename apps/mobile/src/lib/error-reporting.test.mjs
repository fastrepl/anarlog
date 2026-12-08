import assert from "node:assert/strict";
import { existsSync } from "node:fs";
import { registerHooks } from "node:module";
import { test } from "node:test";

const sourceRoot = new URL("../", import.meta.url);
const fixture = (globalThis.errorReportingFixture = {
  storage: new Map(),
  readError: null,
  starts: 0,
});
const mocks = {
  "@react-native-async-storage/async-storage": `const f = globalThis.errorReportingFixture;
    export default {
      getItem: async (key) => {
        if (f.readError) throw f.readError;
        return f.storage.get(key) ?? null;
      },
      setItem: async (key, value) => { f.storage.set(key, value); },
      removeItem: async (key) => { f.storage.delete(key); },
    };`,
  "@sentry/react-native": `const f = globalThis.errorReportingFixture;
    let client = null;
    export function init(options) { f.starts++; client = { getOptions: () => options }; }
    export function getClient() { return client; }
    export async function close() { client = null; }`,
  "@/lib/env": `export const env = { sentryDsn: 'synthetic-dsn', appVariant: 'stable' };`,
  "expo-constants": `export default { expoConfig: { version: 'test' } };`,
  "react-native": `export const Platform = { OS: 'ios' }; export const AppState = { currentState: 'active', addEventListener: () => ({ remove() {} }) };`,
  "expo-crypto": `export { randomUUID } from 'node:crypto';`,
};
registerHooks({
  resolve(specifier, context, next) {
    if (mocks[specifier])
      return {
        url: `data:text/javascript,${encodeURIComponent(mocks[specifier])}`,
        shortCircuit: true,
      };
    if (specifier.startsWith("@/"))
      return {
        url: new URL(`${specifier.slice(2)}.ts`, sourceRoot).href,
        shortCircuit: true,
      };
    if (
      specifier.startsWith(".") &&
      context.parentURL?.startsWith(sourceRoot.href)
    ) {
      const url = new URL(`${specifier}.ts`, context.parentURL);
      if (existsSync(url)) return { url: url.href, shortCircuit: true };
    }
    return next(specifier, context);
  },
});

test("error reporting starts once a failed privacy read recovers", async () => {
  globalThis.__DEV__ = false;
  fixture.storage.set(
    "anarlog:device-privacy",
    JSON.stringify({ analytics: true, errorReports: true }),
  );
  fixture.readError = new Error("storage unavailable");
  const { initializeErrorReporting } = await import("./error-reporting.ts");
  const { loadPrivacyPreferences } =
    await import("../settings/privacy-store.ts");

  await initializeErrorReporting();
  assert.equal(fixture.starts, 0);

  fixture.readError = null;
  await loadPrivacyPreferences();
  await new Promise(setImmediate);
  assert.equal(fixture.starts, 1);
});
