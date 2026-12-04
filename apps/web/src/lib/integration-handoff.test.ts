import assert from "node:assert/strict";
import { createRequire } from "node:module";
import test from "node:test";

import { prepareIntegrationRoutePrivacy } from "./integration-handoff.ts";

const require = createRequire(import.meta.url);
const { JSDOM } = require("jsdom") as {
  JSDOM: new (
    html?: string,
    options?: { url?: string },
  ) => {
    window: Window & typeof globalThis & { close: () => void };
  };
};

test("drops a desktop link's connect-session token instead of keeping it for the connect flow", () => {
  const dom = new JSDOM("", {
    url: "https://anarlog.so/app/integration?flow=desktop&scheme=anarlog&action=connect&integration_id=slack&handoff=nango#session_token=minted-by-another-account",
  });
  const previousWindow = globalThis.window;

  Object.defineProperty(globalThis, "window", {
    configurable: true,
    value: dom.window,
  });

  try {
    prepareIntegrationRoutePrivacy();
    assert.equal(
      dom.window.location.href,
      "https://anarlog.so/app/integration?flow=desktop&scheme=anarlog&action=connect&integration_id=slack&handoff=nango",
    );
    assert.equal(dom.window.sessionStorage.length, 0);
    assert.equal(dom.window.localStorage.length, 0);
  } finally {
    dom.window.close();
    restoreGlobal("window", previousWindow);
  }
});

function restoreGlobal(key: string, value: unknown) {
  if (value === undefined) {
    Reflect.deleteProperty(globalThis, key);
    return;
  }

  Object.defineProperty(globalThis, key, {
    configurable: true,
    value,
  });
}
