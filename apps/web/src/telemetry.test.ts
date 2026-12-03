import assert from "node:assert/strict";
import test from "node:test";

import { COOKIE_CONSENT_NAME } from "./lib/cookie-consent.ts";
import {
  bootstrapBrowserTelemetry,
  stopBrowserTelemetry,
} from "./telemetry.ts";

function consentCookie(categories: string[]) {
  return `${COOKIE_CONSENT_NAME}=${encodeURIComponent(
    JSON.stringify({ categories, revision: 0 }),
  )}`;
}

test("browser tracing stays off without analytics consent and aborts when revoked or stopped mid-import", async (t) => {
  let cookieValue = "";
  const fakeWindow = {
    location: {
      origin: "https://anarlog.so",
      pathname: "/pricing",
      search: "",
    },
    __anarlogWebOtelSdk: undefined as
      | { start: () => void; shutdown: () => Promise<void> }
      | undefined,
  };
  const fakeDocument = {
    get cookie() {
      return cookieValue;
    },
  };

  for (const [key, value] of [
    ["window", fakeWindow],
    ["document", fakeDocument],
  ] as const) {
    const previous = Object.getOwnPropertyDescriptor(globalThis, key);
    Object.defineProperty(globalThis, key, { configurable: true, value });
    t.after(() => {
      if (previous) Object.defineProperty(globalThis, key, previous);
      else Reflect.deleteProperty(globalThis, key);
    });
  }
  t.after(() => {
    stopBrowserTelemetry();
  });

  let loads = 0;
  let starts = 0;
  let shutdowns = 0;

  class FakeSdk {
    start() {
      starts += 1;
    }

    async shutdown() {
      shutdowns += 1;
    }
  }

  const fakeModules = {
    HoneycombWebSDK: FakeSdk,
    getWebAutoInstrumentations: () => [],
  };

  // 1. No analytics consent -> does not even load the SDK.
  await bootstrapBrowserTelemetry({
    deploymentEnvironment: "production",
    endpoint: "https://otel.example.com",
    loadModules: async () => {
      loads += 1;
      return fakeModules;
    },
  });
  assert.equal(loads, 0);
  assert.equal(starts, 0);
  assert.equal(fakeWindow.__anarlogWebOtelSdk, undefined);

  // 2. Analytics consent revoked while dynamic SDK import is in flight -> does not start.
  cookieValue = consentCookie(["necessary", "analytics"]);
  let releaseImport!: () => void;
  const revokedBootstrap = bootstrapBrowserTelemetry({
    deploymentEnvironment: "production",
    endpoint: "https://otel.example.com",
    loadModules: () =>
      new Promise((resolve) => {
        loads += 1;
        releaseImport = () => resolve(fakeModules);
      }),
  });
  cookieValue = consentCookie(["necessary"]);
  releaseImport();
  await revokedBootstrap;
  assert.equal(loads, 1);
  assert.equal(starts, 0);
  assert.equal(fakeWindow.__anarlogWebOtelSdk, undefined);

  // 3. stopBrowserTelemetry() called while dynamic SDK import is in flight -> does not start.
  cookieValue = consentCookie(["necessary", "analytics"]);
  const stoppedBootstrap = bootstrapBrowserTelemetry({
    deploymentEnvironment: "production",
    endpoint: "https://otel.example.com",
    loadModules: () =>
      new Promise((resolve) => {
        loads += 1;
        releaseImport = () => resolve(fakeModules);
      }),
  });
  stopBrowserTelemetry();
  releaseImport();
  await stoppedBootstrap;
  assert.equal(loads, 2);
  assert.equal(starts, 0);
  assert.equal(fakeWindow.__anarlogWebOtelSdk, undefined);

  // 4. Analytics consent stays granted -> starts SDK and stopBrowserTelemetry shuts it down.
  await bootstrapBrowserTelemetry({
    deploymentEnvironment: "production",
    endpoint: "https://otel.example.com",
    loadModules: async () => {
      loads += 1;
      return fakeModules;
    },
  });
  assert.equal(starts, 1);
  assert.ok(fakeWindow.__anarlogWebOtelSdk);

  stopBrowserTelemetry();
  assert.equal(fakeWindow.__anarlogWebOtelSdk, undefined);
  assert.equal(shutdowns, 1);
});
