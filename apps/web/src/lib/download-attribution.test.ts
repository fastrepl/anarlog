import assert from "node:assert/strict";
import { createRequire } from "node:module";
import test from "node:test";

import { clearPostHogStorage, COOKIE_CONSENT_NAME } from "./cookie-consent.ts";
import {
  readDownloadAttribution,
  rememberDownloadAttribution,
} from "./download-attribution.ts";

const require = createRequire(import.meta.url);
const { JSDOM } = require("jsdom") as {
  JSDOM: new (
    html?: string,
    options?: { url?: string; referrer?: string },
  ) => {
    window: Window & typeof globalThis & { close: () => void };
  };
};

const DAY_MS = 24 * 60 * 60 * 1000;

function withPage(url: string, referrer: string, run: () => void) {
  const dom = new JSDOM("", referrer ? { url, referrer } : { url });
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
    run();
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
}

function acceptAnalytics() {
  document.cookie = `${COOKIE_CONSENT_NAME}=${encodeURIComponent(
    JSON.stringify({ categories: ["necessary", "analytics"] }),
  )}`;
}

test("keeps first-touch labels for 30 days only with analytics consent and without GPC", () => {
  withPage(
    "https://anarlog.so/blog/why-local?utm_source=Newsletter&utm_medium=email&utm_campaign=Launch%20Week&ref=alice",
    "https://news.ycombinator.com/item?id=42",
    () => {
      const now = Date.now();
      assert.equal(rememberDownloadAttribution(now), null);
      assert.equal(window.localStorage.length, 0);

      acceptAnalytics();
      Object.defineProperty(navigator, "globalPrivacyControl", {
        configurable: true,
        value: true,
      });
      assert.equal(rememberDownloadAttribution(now), null);
      assert.equal(window.localStorage.length, 0);
      Reflect.deleteProperty(navigator, "globalPrivacyControl");

      const labels = {
        utm_source: "newsletter",
        utm_medium: "email",
        utm_campaign: "launch-week",
        landing_path: "/blog/why-local",
        referrer_domain: "news.ycombinator.com",
      };
      assert.deepEqual(rememberDownloadAttribution(now), labels);
      assert.deepEqual(
        JSON.parse(
          window.localStorage.getItem("anarlog.download-attribution") ?? "{}",
        ).attribution,
        labels,
      );
      assert.deepEqual(readDownloadAttribution(now + 29 * DAY_MS), labels);

      assert.equal(readDownloadAttribution(now + 30 * DAY_MS), null);
      assert.equal(window.localStorage.length, 0);

      rememberDownloadAttribution(now);
      clearPostHogStorage();
      assert.equal(window.localStorage.length, 0);
    },
  );
});

test("drops labels that could identify the visitor or a private page", () => {
  withPage(
    "https://anarlog.so/share/link/AbC123xyz?utm_source=alice%40example.com&utm_medium=8d58e770-3a95-41ba-bfa1-ec03633a3a55&utm_campaign=x",
    "https://anarlog.so/pricing",
    () => {
      acceptAnalytics();
      assert.deepEqual(rememberDownloadAttribution(), { utm_campaign: "x" });
    },
  );
  withPage("https://anarlog.so/", "", () => {
    acceptAnalytics();
    window.localStorage.setItem(
      "anarlog.download-attribution",
      JSON.stringify({
        attribution: {
          utm_source: "Alice Smith",
          landing_path: "/download",
          download_token: "Qx7-vR2_kL9mN4pZ8sT1wA",
        },
        createdAt: Date.now(),
      }),
    );
    assert.deepEqual(readDownloadAttribution(), { landing_path: "/download" });

    window.localStorage.setItem(
      "anarlog.download-attribution",
      JSON.stringify({
        attribution: { utm_source: "Alice Smith" },
        createdAt: Date.now(),
      }),
    );
    assert.deepEqual(rememberDownloadAttribution(), { landing_path: "/" });
  });
});
