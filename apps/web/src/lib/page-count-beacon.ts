import { parseAnalyticsConsentStatus } from "./cookie-consent.ts";
import { hasGlobalPrivacyControl } from "./global-privacy-control.ts";
import type { PageCountPayload } from "./page-count.ts";

const PAGE_COUNT_ENDPOINT = "/api/page-count";

let landingCounted = false;

function canCount() {
  return typeof window !== "undefined" && !hasGlobalPrivacyControl();
}

function sendPageCount(payload: PageCountPayload) {
  void fetch(PAGE_COUNT_ENDPOINT, {
    method: "POST",
    body: JSON.stringify(payload),
    credentials: "omit",
    keepalive: true,
    referrerPolicy: "no-referrer",
  }).catch(() => {});
}

export function countAnonymousPageview(pathname: string | undefined) {
  if (!canCount()) return;
  const analyticsConsent = parseAnalyticsConsentStatus(document.cookie);
  // After an explicit rejection only the banner answer itself was counted.
  if (analyticsConsent === "denied") return;
  sendPageCount({
    type: "pageview",
    pathname,
    analytics_consent: analyticsConsent,
    landing: !landingCounted,
  });
  landingCounted = true;
}

export function countCookieBannerChoice({
  acceptType,
  acceptedCategories,
}: {
  acceptType: "all" | "custom" | "necessary";
  acceptedCategories: string[];
}) {
  if (!canCount()) return;
  sendPageCount({
    type: "banner_choice",
    choice:
      acceptType === "all"
        ? "accept_all"
        : acceptType === "necessary"
          ? "reject_all"
          : "custom",
    analytics: acceptedCategories.includes("analytics"),
    marketing: acceptedCategories.includes("marketing"),
  });
}
