import assert from "node:assert/strict";
import { createRequire } from "node:module";
import test from "node:test";

import { sanitizeAnalyticsProperties } from "./analytics-sanitization.ts";
import { clearPostHogStorage, COOKIE_CONSENT_NAME } from "./cookie-consent.ts";
import { readDownloadToken, rememberDownloadToken } from "./download-token.ts";

const require = createRequire(import.meta.url);
const { JSDOM } = require("jsdom") as {
  JSDOM: new (
    html?: string,
    options?: { url?: string },
  ) => {
    window: Window & typeof globalThis & { close: () => void };
  };
};

const DAY_MS = 24 * 60 * 60 * 1000;

test("keeps a download token for 30 days only with analytics consent and without GPC", (t) => {
  const dom = new JSDOM("", { url: "https://anarlog.so/download" });
  const previous = {
    window: globalThis.window,
    document: globalThis.document,
    navigator: globalThis.navigator,
  };
  for (const [key, value] of Object.entries({
    window: dom.window,
    document: dom.window.document,
    navigator: dom.window.navigator,
  })) {
    Object.defineProperty(globalThis, key, { configurable: true, value });
  }

  try {
    const now = Date.now();
    assert.equal(rememberDownloadToken(now), null);
    assert.equal(dom.window.localStorage.length, 0);

    dom.window.document.cookie = `${COOKIE_CONSENT_NAME}=${encodeURIComponent(
      JSON.stringify({ categories: ["necessary", "analytics"] }),
    )}`;
    Object.defineProperty(dom.window.navigator, "globalPrivacyControl", {
      configurable: true,
      value: true,
    });
    assert.equal(rememberDownloadToken(now), null);
    assert.equal(dom.window.localStorage.length, 0);
    Reflect.deleteProperty(dom.window.navigator, "globalPrivacyControl");

    let draws = 0;
    t.mock.method(crypto, "getRandomValues", (bytes: Uint8Array) =>
      bytes.fill(draws++ === 0 ? 0xfb : 0x41),
    );
    const token = rememberDownloadToken(now);
    t.mock.restoreAll();
    assert.equal(token, "QUFBQUFBQUFBQUFBQUFBQQ");
    assert.equal(rememberDownloadToken(now + 29 * DAY_MS), token);
    assert.deepEqual(sanitizeAnalyticsProperties({ download_token: token }), {
      download_token: token,
    });

    assert.equal(readDownloadToken(now + 30 * DAY_MS), null);
    assert.equal(dom.window.localStorage.length, 0);
    assert.notEqual(rememberDownloadToken(now + 30 * DAY_MS), token);

    clearPostHogStorage();
    assert.equal(dom.window.localStorage.length, 0);
  } finally {
    dom.window.close();
    for (const [key, value] of Object.entries(previous)) {
      if (value === undefined) {
        Reflect.deleteProperty(globalThis, key);
      } else {
        Object.defineProperty(globalThis, key, { configurable: true, value });
      }
    }
  }
});
