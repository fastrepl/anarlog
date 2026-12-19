import { isRedirect } from "@tanstack/react-router";
import assert from "node:assert/strict";
import { createRequire } from "node:module";
import test from "node:test";
import { StrictMode, act, createElement } from "react";
import { createRoot } from "react-dom/client";

import { consumeDesktopAuthHandoff } from "./auth-route-privacy.ts";
import {
  issueDesktopAuthCode,
  pkceChallenge,
  redeemDesktopAuthCode,
} from "./desktop-auth-code.ts";
import {
  attemptDesktopAppOpen,
  buildDesktopAuthCallbackPath,
  buildDesktopAuthCodeDeeplink,
  buildDesktopAuthDeeplink,
  nextDesktopHandoff,
  resolveDesktopAuthCallbackMethod,
  useDesktopAppAutoOpen,
} from "./desktop-auth-handoff.ts";
import { completeOAuthCallback } from "./desktop-oauth-callback.ts";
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

test("builds an encoded desktop auth callback", () => {
  assert.equal(
    buildDesktopAuthDeeplink(
      "anarlog-staging",
      "fake access",
      "fake&refresh",
      "google",
    ),
    "anarlog-staging://auth/callback?access_token=fake+access&refresh_token=fake%26refresh&method=google",
  );
  assert.equal(
    buildDesktopAuthDeeplink("anarlog-staging", undefined, "fake-refresh"),
    null,
  );

  const nightly = buildDesktopAuthDeeplink(
    "anarlog-nightly",
    "access",
    "refresh",
  );
  assert.ok(nightly);
  assert.ok(nightly.startsWith("anarlog-nightly://auth/callback?"));
});

test("the code handoff never puts a session token in a URL", async () => {
  const dom = new JSDOM("", { url: "https://anarlog.so" });
  const previousWindow = globalThis.window;
  Object.defineProperty(globalThis, "window", {
    configurable: true,
    value: dom.window,
  });
  try {
    const tokens = {
      access_token: "header.payload.signature",
      refresh_token: "refresh-token-value",
    };
    const verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
    const challenge = pkceChallenge(verifier);
    const state = "8d58e770-3a95-41ba-bfa1-ec03633a3a55";
    const rows = new Map<
      string,
      { codeChallenge: string; sealedSession: Buffer }
    >();
    const store = {
      issue: async (row: {
        codeHash: Buffer;
        codeChallenge: string;
        sealedSession: Buffer;
      }) => {
        rows.set(row.codeHash.toString("hex"), row);
      },
      redeem: async (codeHash: Buffer) => {
        const row = rows.get(codeHash.toString("hex")) ?? null;
        rows.delete(codeHash.toString("hex"));
        return row;
      },
    };

    const callbackPath = buildDesktopAuthCallbackPath(
      tokens.access_token,
      tokens.refresh_token,
      "anarlog",
      "google",
      state,
      challenge,
    );
    const code = await issueDesktopAuthCode(store, tokens, challenge);
    const deeplink = buildDesktopAuthCodeDeeplink(
      "anarlog",
      code,
      "google",
      state,
      "DE",
    );

    for (const url of [callbackPath, deeplink]) {
      assert.equal(url.includes(tokens.access_token), false, url);
      assert.equal(url.includes(tokens.refresh_token), false, url);
      assert.equal(url.includes("access_token"), false, url);
      assert.equal(url.includes("refresh_token"), false, url);
    }
    const params = new URL(deeplink).searchParams;
    assert.equal(params.get("state"), state);
    assert.equal(params.get("country"), "DE");
    assert.deepEqual(
      await redeemDesktopAuthCode(store, params.get("code"), verifier),
      tokens,
    );
  } finally {
    Object.defineProperty(globalThis, "window", {
      configurable: true,
      value: previousWindow,
    });
    dom.window.close();
  }
});

test("hands the sign-in request's country to the desktop app", () => {
  const state = "8d58e770-3a95-41ba-bfa1-ec03633a3a55";
  const url = new URL(
    buildDesktopAuthDeeplink(
      "anarlog",
      "access",
      "refresh",
      undefined,
      state,
      "DE",
    )!,
  );
  assert.equal(url.searchParams.get("country"), "DE");
  assert.equal(url.searchParams.get("state"), state);
  const unknown = new URL(
    buildDesktopAuthDeeplink(
      "anarlog",
      "access",
      "refresh",
      undefined,
      state,
      null,
    )!,
  );
  assert.equal(unknown.searchParams.has("country"), false);
});

test("stores credentials before returning a token-free HTTP callback URL", () => {
  const dom = new JSDOM("", { url: "https://anarlog.so" });
  const previousWindow = globalThis.window;
  Object.defineProperty(globalThis, "window", {
    configurable: true,
    value: dom.window,
  });
  try {
    const state = "8d58e770-3a95-41ba-bfa1-ec03633a3a55";
    const path = buildDesktopAuthCallbackPath(
      "fake access",
      "fake&refresh",
      "anarlog-staging",
      "email",
      state,
    );
    const url = new URL(path, dom.window.location.origin);
    assert.equal(url.searchParams.has("access_token"), false);
    assert.equal(url.searchParams.has("refresh_token"), false);
    assert.equal(url.searchParams.get("scheme"), "anarlog-staging");
    assert.equal(url.searchParams.get("desktop_state"), state);
    assert.equal(url.searchParams.get("method"), "email");
    assert.deepEqual(consumeDesktopAuthHandoff(Date.now(), state), {
      accessToken: "fake access",
      refreshToken: "fake&refresh",
    });
    assert.equal(consumeDesktopAuthHandoff(), null);
    Object.defineProperty(dom.window, "sessionStorage", {
      get() {
        throw new Error("storage unavailable");
      },
    });
    assert.throws(
      () => buildDesktopAuthCallbackPath("access", "refresh"),
      /storage unavailable/,
    );
  } finally {
    dom.window.close();
    restoreGlobal("window", previousWindow);
  }
});

test("the OAuth callback stores the exchanged session before its token-free redirect", async () => {
  const dom = new JSDOM("", { url: "https://anarlog.so/auth/" });
  const previousWindow = globalThis.window;
  Object.defineProperty(globalThis, "window", {
    configurable: true,
    value: dom.window,
  });
  const state = "8d58e770-3a95-41ba-bfa1-ec03633a3a55";
  const finish = () =>
    completeOAuthCallback({
      search: {
        code: "oauth-code",
        flow: "desktop",
        scheme: "anarlog-staging",
        desktop_state: state,
        method: "google",
      },
      exchangeOAuthCode: async ({ data }) => {
        assert.equal(data.code, "oauth-code");
        return {
          success: true,
          access_token: "route-access",
          refresh_token: "route-refresh",
          newAccount: false,
          createdAccount: false,
          userId: "user",
        };
      },
      capturePrivateRouteEvent: () => {},
    });
  try {
    await assert.rejects(finish(), (error: unknown) => {
      assert.ok(isRedirect(error));
      assert.equal(error.options.to, "/callback/auth/");
      assert.deepEqual(error.options.search, {
        flow: "desktop",
        handoff: "stored",
        scheme: "anarlog-staging",
        method: "google",
        desktop_state: state,
      });
      assert.deepEqual(consumeDesktopAuthHandoff(Date.now(), state), {
        accessToken: "route-access",
        refreshToken: "route-refresh",
      });
      return true;
    });
    Object.defineProperty(dom.window, "sessionStorage", {
      get() {
        throw new Error("storage unavailable");
      },
    });
    await assert.rejects(finish(), /storage unavailable/);
  } finally {
    dom.window.close();
    restoreGlobal("window", previousWindow);
  }
});

test("prefers the requested desktop sign-in method over a remembered method", () => {
  assert.equal(resolveDesktopAuthCallbackMethod("github", "google"), "github");
  assert.equal(resolveDesktopAuthCallbackMethod(undefined, "google"), "google");
  assert.equal(resolveDesktopAuthCallbackMethod(undefined, null), undefined);
});

test("attempts the external protocol through an anchor navigation", () => {
  const events: string[] = [];
  const link = {
    href: "",
    hidden: false,
    rel: "",
    tabIndex: 0,
    click: () => events.push("click"),
    remove: () => events.push("remove"),
  };
  const documentRef = {
    createElement: (tagName: string) => {
      events.push(`create:${tagName}`);
      return link;
    },
    body: {
      append: (element: unknown) => {
        assert.equal(element, link);
        events.push("append");
      },
    },
  } as unknown as Document;

  attemptDesktopAppOpen("anarlog-staging://auth/callback", documentRef);

  assert.equal(link.href, "anarlog-staging://auth/callback");
  assert.equal(link.rel, "noreferrer");
  assert.equal(link.hidden, true);
  assert.equal(link.tabIndex, -1);
  assert.deepEqual(events, ["create:a", "append", "click", "remove"]);
});

test("attempts automatic opening once under StrictMode and remounts", async () => {
  const dom = new JSDOM('<div id="root"></div>', {
    url: "https://anarlog.so",
  });
  const previousWindow = globalThis.window;
  const previousDocument = globalThis.document;
  const previousNavigator = globalThis.navigator;
  const previousActEnvironment = Reflect.get(
    globalThis,
    "IS_REACT_ACT_ENVIRONMENT",
  );
  const deeplink = "anarlog-staging://auth/callback?access_token=a";
  const attempts: string[] = [];

  Object.defineProperty(globalThis, "window", {
    configurable: true,
    value: dom.window,
  });
  Object.defineProperty(globalThis, "document", {
    configurable: true,
    value: dom.window.document,
  });
  Object.defineProperty(globalThis, "navigator", {
    configurable: true,
    value: dom.window.navigator,
  });
  Object.defineProperty(globalThis, "IS_REACT_ACT_ENVIRONMENT", {
    configurable: true,
    value: true,
  });

  const handleClick = (event: Event) => {
    const target = event.target;
    if (
      target instanceof dom.window.HTMLAnchorElement &&
      target.href.startsWith("anarlog-staging:")
    ) {
      attempts.push(target.getAttribute("href") ?? "");
      event.preventDefault();
    }
  };
  document.addEventListener("click", handleClick);

  function AutoOpenProbe() {
    useDesktopAppAutoOpen(deeplink);
    return null;
  }

  const rootElement = document.getElementById("root");
  assert.ok(rootElement);
  let root = createRoot(rootElement);

  try {
    await act(async () => {
      root.render(
        createElement(StrictMode, null, createElement(AutoOpenProbe)),
      );
    });

    assert.deepEqual(attempts, [deeplink]);

    await act(async () => {
      root.unmount();
    });
    root = createRoot(rootElement);
    await act(async () => {
      root.render(
        createElement(StrictMode, null, createElement(AutoOpenProbe)),
      );
    });

    assert.deepEqual(attempts, [deeplink]);
  } finally {
    await act(async () => {
      root.unmount();
    });
    dom.window.close();
    restoreGlobal("window", previousWindow);
    restoreGlobal("document", previousDocument);
    restoreGlobal("navigator", previousNavigator);
    restoreGlobal("IS_REACT_ACT_ENVIRONMENT", previousActEnvironment);
  }
});

test("hands download labels to the desktop app and forgets them once a hand-off carries them", async () => {
  const dom = new JSDOM('<div id="root"></div>', {
    url: "https://anarlog.so/download?utm_source=Newsletter&utm_campaign=Launch%20Week",
    referrer: "https://news.ycombinator.com/item?id=1",
  });
  const previousWindow = globalThis.window;
  const previousDocument = globalThis.document;
  const previousNavigator = globalThis.navigator;
  const previousActEnvironment = Reflect.get(
    globalThis,
    "IS_REACT_ACT_ENVIRONMENT",
  );
  for (const [key, value] of Object.entries({
    window: dom.window,
    document: dom.window.document,
    navigator: dom.window.navigator,
    IS_REACT_ACT_ENVIRONMENT: true,
  })) {
    Object.defineProperty(globalThis, key, { configurable: true, value });
  }
  dom.window.document.cookie = `anlg_cookie_consent=${encodeURIComponent(
    JSON.stringify({ categories: ["necessary", "analytics"] }),
  )}`;
  dom.window.document.addEventListener("click", (event) =>
    event.preventDefault(),
  );

  assert.ok(rememberDownloadAttribution());
  const deeplink = buildDesktopAuthCodeDeeplink(
    "anarlog-staging",
    "code",
    undefined,
    "8d58e770-3a95-41ba-bfa1-ec03633a3a55",
    null,
    readDownloadAttribution(),
  );
  assert.deepEqual(Object.fromEntries(new URL(deeplink).searchParams), {
    code: "code",
    state: "8d58e770-3a95-41ba-bfa1-ec03633a3a55",
    utm_source: "newsletter",
    utm_campaign: "launch-week",
    landing_path: "/download",
    referrer_domain: "news.ycombinator.com",
  });

  function AutoOpenProbe({ link }: { link: string }) {
    useDesktopAppAutoOpen(link);
    return null;
  }
  const rootElement = dom.window.document.getElementById("root");
  assert.ok(rootElement);
  const root = createRoot(rootElement);
  try {
    await act(async () => {
      root.render(
        createElement(AutoOpenProbe, {
          key: "unlabelled",
          link: buildDesktopAuthCodeDeeplink("anarlog-staging", "other-code"),
        }),
      );
    });
    assert.ok(readDownloadAttribution());

    await act(async () => {
      root.render(
        createElement(AutoOpenProbe, { key: "labelled", link: deeplink }),
      );
    });
    assert.equal(readDownloadAttribution(), null);
    assert.equal(dom.window.localStorage.length, 0);
  } finally {
    await act(async () => {
      root.unmount();
    });
    dom.window.close();
    restoreGlobal("window", previousWindow);
    restoreGlobal("document", previousDocument);
    restoreGlobal("navigator", previousNavigator);
    restoreGlobal("IS_REACT_ACT_ENVIRONMENT", previousActEnvironment);
  }
});

test("the desktop handoff page leaves connecting once, to ready or retry", () => {
  const link = "anarlog://auth/callback?code=one-time";
  const rows = [
    [{ status: "connecting" }, link, { status: "ready", deeplink: link }],
    [{ status: "connecting" }, null, { status: "failed" }],
    [
      { status: "ready", deeplink: link },
      null,
      { status: "ready", deeplink: link },
    ],
    [
      { status: "ready", deeplink: link },
      "other",
      { status: "ready", deeplink: link },
    ],
    [{ status: "failed" }, link, { status: "failed" }],
    [{ status: "failed" }, null, { status: "failed" }],
  ] as const;
  for (const [state, deeplink, next] of rows) {
    assert.deepEqual(nextDesktopHandoff(state, deeplink), next);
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
