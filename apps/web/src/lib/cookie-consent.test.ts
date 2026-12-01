import assert from "node:assert/strict";
import test from "node:test";

import {
  COOKIE_CONSENT_NAME,
  parseConsentCookie,
  resolveConsent,
} from "./cookie-consent.ts";

function consentCookie(categories: string[]) {
  return `other=1; ${COOKIE_CONSENT_NAME}=${encodeURIComponent(
    JSON.stringify({ categories, revision: 0 }),
  )}`;
}

test("non-essential categories stay denied without a valid stored choice", () => {
  for (const cookie of ["", "other=1", `${COOKIE_CONSENT_NAME}=not-json`]) {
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
