import assert from "node:assert/strict";
import test from "node:test";

import { COOKIE_CONSENT_NAME } from "./cookie-consent.ts";
import {
  countAnonymousPageview,
  countCookieBannerChoice,
} from "./page-count-beacon.ts";

test("page counts send nothing under Global Privacy Control or after a rejection, and only the consent status otherwise", (t) => {
  const requests: { url: string; init?: RequestInit }[] = [];
  let cookie = "other=1";
  let globalPrivacyControl = true;
  const stubs = {
    window: {},
    document: {
      get cookie() {
        return cookie;
      },
    },
    navigator: {
      get globalPrivacyControl() {
        return globalPrivacyControl;
      },
    },
    fetch: async (url: string, init?: RequestInit) => {
      requests.push({ url, init });
      return new Response(null, { status: 204 });
    },
  };
  for (const [name, value] of Object.entries(stubs)) {
    const original = Object.getOwnPropertyDescriptor(globalThis, name);
    Object.defineProperty(globalThis, name, { configurable: true, value });
    t.after(() => {
      if (original) Object.defineProperty(globalThis, name, original);
      else Reflect.deleteProperty(globalThis, name);
    });
  }

  countAnonymousPageview("/pricing/");
  countCookieBannerChoice({ acceptType: "necessary", acceptedCategories: [] });
  assert.equal(requests.length, 0);

  globalPrivacyControl = false;
  countAnonymousPageview("/pricing/");
  cookie = `${COOKIE_CONSENT_NAME}=${encodeURIComponent(JSON.stringify({ categories: ["necessary"] }))}`;
  countCookieBannerChoice({
    acceptType: "necessary",
    acceptedCategories: ["necessary"],
  });
  countAnonymousPageview("/download/");
  cookie = `${COOKIE_CONSENT_NAME}=${encodeURIComponent(JSON.stringify({ categories: ["necessary", "analytics"] }))}`;
  countAnonymousPageview("/blog/");

  assert.deepEqual(
    requests.map(({ url, init }) => {
      assert.equal(init?.credentials, "omit");
      assert.equal(init?.referrerPolicy, "no-referrer");
      return [url, JSON.parse(String(init?.body))];
    }),
    [
      [
        "/api/page-count",
        {
          type: "pageview",
          pathname: "/pricing/",
          analytics_consent: "pending",
          landing: true,
        },
      ],
      [
        "/api/page-count",
        {
          type: "banner_choice",
          choice: "reject_all",
          analytics: false,
          marketing: false,
        },
      ],
      [
        "/api/page-count",
        {
          type: "pageview",
          pathname: "/blog/",
          analytics_consent: "granted",
          landing: false,
        },
      ],
    ],
  );
});
