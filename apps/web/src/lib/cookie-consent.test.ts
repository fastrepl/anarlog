import assert from "node:assert/strict";
import test from "node:test";

import {
  COOKIE_CONSENT_CHANNEL_NAME,
  COOKIE_CONSENT_NAME,
  COOKIE_CONSENT_SYNC_KEY,
  applyConsentWithdrawal,
  getCookieConsent,
  parseConsentCookie,
  refreshCookieConsent,
  resolveConsent,
  subscribeCookieConsent,
  subscribeCookieConsentChange,
} from "./cookie-consent.ts";

function consentCookie(categories: string[]) {
  return `other=1; ${COOKIE_CONSENT_NAME}=${encodeURIComponent(
    JSON.stringify({ categories, revision: 0 }),
  )}`;
}

test("non-essential categories stay denied without a valid stored choice", () => {
  for (const cookie of ["other=1", `${COOKIE_CONSENT_NAME}=not-json`]) {
    assert.deepEqual(parseConsentCookie(cookie), {
      analytics: false,
      marketing: false,
    });
  }
  assert.deepEqual(parseConsentCookie(consentCookie(["necessary"])), {
    analytics: false,
    marketing: false,
  });
});

test("stored categories grant only what the visitor accepted", () => {
  assert.deepEqual(
    parseConsentCookie(consentCookie(["necessary", "analytics"])),
    {
      analytics: true,
      marketing: false,
    },
  );
  assert.deepEqual(
    parseConsentCookie(consentCookie(["necessary", "analytics", "marketing"])),
    { analytics: true, marketing: true },
  );
});

test("Global Privacy Control overrides a stored acceptance", () => {
  assert.deepEqual(resolveConsent({ analytics: true, marketing: true }, true), {
    analytics: false,
    marketing: false,
  });
});

test("cross-tab consent sync updates subscribers via BroadcastChannel, storage, and focus/visibility", (t) => {
  const windowTarget = new EventTarget();
  const documentTarget = new EventTarget();
  const storage = new Map<string, string>();
  const channels = new Set<FakeBroadcastChannel>();

  class FakeBroadcastChannel extends EventTarget {
    name: string;
    closed = false;

    constructor(name: string) {
      super();
      this.name = name;
      channels.add(this);
    }

    postMessage(data: unknown) {
      for (const peer of channels) {
        if (peer !== this && !peer.closed && peer.name === this.name) {
          peer.dispatchEvent(new MessageEvent("message", { data }));
        }
      }
    }

    close() {
      this.closed = true;
      channels.delete(this);
    }
  }

  let cookieValue = consentCookie(["necessary", "analytics", "marketing"]);
  let visibilityState = "visible";

  const fakeWindow = Object.assign(windowTarget, {
    localStorage: {
      getItem: (key: string) => storage.get(key) ?? null,
      setItem: (key: string, value: string) => storage.set(key, value),
      removeItem: (key: string) => storage.delete(key),
    },
  });
  const fakeDocument = Object.defineProperties(documentTarget, {
    cookie: {
      configurable: true,
      get: () => cookieValue,
    },
    visibilityState: {
      configurable: true,
      get: () => visibilityState,
    },
  });

  const globals = [
    ["window", fakeWindow],
    ["document", fakeDocument],
    ["BroadcastChannel", FakeBroadcastChannel],
  ] as const;
  for (const [key, value] of globals) {
    const previous = Object.getOwnPropertyDescriptor(globalThis, key);
    Object.defineProperty(globalThis, key, { configurable: true, value });
    t.after(() => {
      if (previous) Object.defineProperty(globalThis, key, previous);
      else Reflect.deleteProperty(globalThis, key);
    });
  }

  const changes: Array<{
    analytics: boolean;
    marketing: boolean;
    source: string;
  }> = [];
  let storeNotifications = 0;

  const unsubStore = subscribeCookieConsent(() => {
    storeNotifications += 1;
  });
  const unsubChange = subscribeCookieConsentChange((change) => {
    changes.push({ ...change.next, source: change.source });
  });
  t.after(() => {
    unsubStore();
    unsubChange();
  });

  assert.deepEqual(getCookieConsent(), { analytics: true, marketing: true });

  // 1. Withdrawal broadcast from another tab via BroadcastChannel.
  const otherTabChannel = new FakeBroadcastChannel(COOKIE_CONSENT_CHANNEL_NAME);
  t.after(() => otherTabChannel.close());
  cookieValue = consentCookie(["necessary", "marketing"]);
  otherTabChannel.postMessage("sync-1");
  assert.deepEqual(getCookieConsent(), { analytics: false, marketing: true });
  assert.equal(storeNotifications, 1);

  // 2. Withdrawal signaled via localStorage storage event.
  cookieValue = consentCookie(["necessary"]);
  windowTarget.dispatchEvent(
    Object.assign(new Event("storage"), { key: COOKIE_CONSENT_SYNC_KEY }),
  );
  assert.deepEqual(getCookieConsent(), { analytics: false, marketing: false });
  assert.equal(storeNotifications, 2);

  // 3. Re-reading cookie on focus / pageshow / visibilitychange.
  cookieValue = consentCookie(["necessary", "analytics"]);
  windowTarget.dispatchEvent(new Event("focus"));
  assert.deepEqual(getCookieConsent(), { analytics: true, marketing: false });

  cookieValue = consentCookie(["necessary"]);
  windowTarget.dispatchEvent(new Event("pageshow"));
  assert.deepEqual(getCookieConsent(), { analytics: false, marketing: false });

  cookieValue = consentCookie(["necessary", "marketing"]);
  visibilityState = "hidden";
  documentTarget.dispatchEvent(new Event("visibilitychange"));
  assert.deepEqual(getCookieConsent(), { analytics: false, marketing: false });

  visibilityState = "visible";
  documentTarget.dispatchEvent(new Event("visibilitychange"));
  assert.deepEqual(getCookieConsent(), { analytics: false, marketing: true });

  // 4. Local refresh with broadcast writes storage marker and posts on channel.
  let peerReceived = 0;
  otherTabChannel.addEventListener("message", () => {
    peerReceived += 1;
  });
  cookieValue = consentCookie(["necessary"]);
  refreshCookieConsent({ broadcast: true });
  assert.equal(peerReceived, 1);
  assert.ok(storage.get(COOKIE_CONSENT_SYNC_KEY));
  assert.equal(changes.at(-1)?.source, "local");
});

test("withdrawing consent in another tab tears down active trackers and reloads only active public tabs", () => {
  const calls: string[] = [];

  // Analytics withdrawn on an active public page -> full teardown + reload.
  const analyticsResult = applyConsentWithdrawal(
    {
      previous: { analytics: true, marketing: false },
      next: { analytics: false, marketing: false },
      source: "external",
    },
    {
      analyticsActive: true,
      marketingActive: true,
      clearPostHogStorage: () => calls.push("clearPostHog"),
      stopTelemetry: () => calls.push("stopTelemetry"),
      disableAnalytics: () => calls.push("disableAnalytics"),
      updateGoogleConsent: (next) =>
        calls.push(`google:${next.analytics}:${next.marketing}`),
      reload: () => calls.push("reload"),
    },
  );
  assert.deepEqual(analyticsResult, {
    analyticsWithdrawn: true,
    marketingWithdrawn: false,
    reloaded: true,
  });
  assert.deepEqual(calls, [
    "clearPostHog",
    "stopTelemetry",
    "disableAnalytics",
    "google:false:false",
    "reload",
  ]);

  // Marketing withdrawn on an active public page -> updates Google consent + reloads.
  calls.length = 0;
  const marketingResult = applyConsentWithdrawal(
    {
      previous: { analytics: false, marketing: true },
      next: { analytics: false, marketing: false },
      source: "external",
    },
    {
      analyticsActive: true,
      marketingActive: true,
      clearPostHogStorage: () => calls.push("clearPostHog"),
      stopTelemetry: () => calls.push("stopTelemetry"),
      disableAnalytics: () => calls.push("disableAnalytics"),
      updateGoogleConsent: (next) =>
        calls.push(`google:${next.analytics}:${next.marketing}`),
      reload: () => calls.push("reload"),
    },
  );
  assert.deepEqual(marketingResult, {
    analyticsWithdrawn: false,
    marketingWithdrawn: true,
    reloaded: true,
  });
  assert.deepEqual(calls, ["google:false:false", "reload"]);

  // Private route (no active trackers) -> tears down state without reloading.
  calls.length = 0;
  const privateResult = applyConsentWithdrawal(
    {
      previous: { analytics: true, marketing: true },
      next: { analytics: false, marketing: false },
      source: "external",
    },
    {
      analyticsActive: false,
      marketingActive: false,
      clearPostHogStorage: () => calls.push("clearPostHog"),
      stopTelemetry: () => calls.push("stopTelemetry"),
      disableAnalytics: () => calls.push("disableAnalytics"),
      updateGoogleConsent: (next) =>
        calls.push(`google:${next.analytics}:${next.marketing}`),
      reload: () => calls.push("reload"),
    },
  );
  assert.equal(privateResult.reloaded, false);
  assert.equal(calls.includes("reload"), false);

  // Granting consent never triggers withdrawal teardown or reload.
  calls.length = 0;
  const grantResult = applyConsentWithdrawal(
    {
      previous: { analytics: false, marketing: false },
      next: { analytics: true, marketing: true },
      source: "external",
    },
    {
      analyticsActive: true,
      marketingActive: true,
      reload: () => calls.push("reload"),
    },
  );
  assert.deepEqual(grantResult, {
    analyticsWithdrawn: false,
    marketingWithdrawn: false,
    reloaded: false,
  });
  assert.deepEqual(calls, []);
});
