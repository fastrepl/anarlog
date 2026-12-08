import { normalizePath } from "./analytics-sanitization.ts";
import type { ConsentState } from "./cookie-consent.ts";

export const GOOGLE_TAG_ID = "google-tag";
export const GOOGLE_ANALYTICS_ID = "G-4CDGPKJ8JB";
export const GOOGLE_ADS_ID = "AW-18481972229";

type GoogleTagWindow = Window &
  typeof globalThis & {
    dataLayer?: unknown[];
    gtag?: (...args: unknown[]) => void;
  };

type GoogleTagState = {
  initialized: boolean;
  analyticsConfigured: boolean;
  adsConfigured: boolean;
};

const tagStateByWindow = new WeakMap<Window, GoogleTagState>();

function getGoogleTagState(win: Window): GoogleTagState {
  let state = tagStateByWindow.get(win);
  if (!state) {
    state = {
      initialized: false,
      analyticsConfigured: false,
      adsConfigured: false,
    };
    tagStateByWindow.set(win, state);
  }
  return state;
}

// Google Analytics otherwise reports the full referring address, which can
// carry a search, a profile or a token. Send only the referring site.
function referringSite(referrer: string) {
  try {
    return referrer ? new URL(referrer).origin : "";
  } catch {
    return "";
  }
}

const AD_CLICK_ID_PARAMETERS = ["gclid", "gbraid", "wbraid"];

// Google tags otherwise read the full address, which can carry codes, ids and
// campaign parameters. They get the page with identifier-like path segments
// masked and no query. Google Ads also gets its click ids, which it needs to
// credit a conversion.
function pageLocation({ clickIds }: { clickIds: boolean }) {
  const { origin, pathname, search } = window.location;
  const params = new URLSearchParams(search);
  const kept = new URLSearchParams();
  if (clickIds) {
    for (const key of AD_CLICK_ID_PARAMETERS) {
      const value = params.get(key);
      if (value) kept.set(key, value);
    }
  }
  const query = kept.toString();
  return `${origin}${normalizePath(pathname)}${query ? `?${query}` : ""}`;
}

export function googleAdsPageFields() {
  if (typeof window === "undefined") return {};
  return {
    page_location: pageLocation({ clickIds: true }),
    page_referrer: referringSite(document.referrer),
  };
}

// Enhanced measurement events such as scrolls read the page set here, so keep
// it at the current route after client-side navigation.
function setGooglePageLocation() {
  if (typeof window === "undefined") return;
  (window as GoogleTagWindow).gtag?.("set", {
    page_location: pageLocation({ clickIds: false }),
    page_referrer: referringSite(document.referrer),
  });
}

export function buildGoogleConsentState(consent: ConsentState) {
  const analyticsConsent = consent.analytics ? "granted" : "denied";
  const adsConsent = consent.marketing ? "granted" : "denied";
  return {
    analytics_storage: analyticsConsent,
    ad_storage: adsConsent,
    ad_user_data: adsConsent,
    // Marketing consent covers conversion measurement, never ad personalization.
    ad_personalization: "denied",
  } as const;
}

export function setGoogleAnalyticsDisabled(disabled: boolean) {
  if (typeof window === "undefined") return;
  (window as unknown as Record<string, unknown>)[
    `ga-disable-${GOOGLE_ANALYTICS_ID}`
  ] = disabled;
}

export function updateGoogleTagConsent(consent: ConsentState) {
  setGoogleAnalyticsDisabled(!consent.analytics);
  if (typeof window === "undefined") return;
  const analyticsWindow = window as GoogleTagWindow;
  analyticsWindow.gtag?.("consent", "update", buildGoogleConsentState(consent));
}

export function disableGoogleTag() {
  updateGoogleTagConsent({ analytics: false, marketing: false });
}

export function configureGoogleTag({
  analyticsEnabled,
  marketingEnabled,
}: {
  analyticsEnabled: boolean;
  marketingEnabled: boolean;
}) {
  if (typeof window === "undefined" || typeof document === "undefined") {
    return;
  }

  if (!analyticsEnabled && !marketingEnabled) {
    disableGoogleTag();
    return;
  }

  const analyticsWindow = window as GoogleTagWindow;
  const state = getGoogleTagState(window);
  analyticsWindow.dataLayer = analyticsWindow.dataLayer ?? [];
  analyticsWindow.gtag =
    analyticsWindow.gtag ??
    function gtag() {
      analyticsWindow.dataLayer?.push(arguments);
    };
  const gtag = analyticsWindow.gtag;

  const alreadyInitialized =
    state.initialized || Boolean(document.getElementById(GOOGLE_TAG_ID));
  gtag(
    "consent",
    alreadyInitialized ? "update" : "default",
    buildGoogleConsentState({
      analytics: analyticsEnabled,
      marketing: marketingEnabled,
    }),
  );

  if (!alreadyInitialized) {
    gtag("js", new Date());
    state.initialized = true;
  }

  setGoogleAnalyticsDisabled(!analyticsEnabled);
  setGooglePageLocation();

  if (analyticsEnabled) configureGoogleAnalytics(gtag);
  if (marketingEnabled) configureGoogleAds(gtag);
}

// Runs after each client-side navigation.
export function updateGoogleTagRoute({
  analyticsEnabled,
  marketingEnabled,
}: {
  analyticsEnabled: boolean;
  marketingEnabled: boolean;
}) {
  setGooglePageLocation();
  const gtag = (window as GoogleTagWindow).gtag;
  if (!gtag) return;
  if (analyticsEnabled) configureGoogleAnalytics(gtag);
  if (marketingEnabled) configureGoogleAds(gtag);
}

// Google's tags report the real address in pings that ignore page_location:
// Google Analytics' tag diagnostics send the path, and Google Ads' page-load
// ping sends the path and the referrer's path. So the tags load only once the
// current route has no identifier in its path, and Google Ads only when the
// referrer is a bare site or one of our own routes without an identifier.
function hasIdentifier(pathname: string) {
  return (
    normalizePath(pathname) !== pathname || /^\/invite(\/|$)/i.test(pathname)
  );
}

export function googleAdsBlocked() {
  if (typeof window === "undefined") return false;
  if (hasIdentifier(window.location.pathname)) return true;
  try {
    const referrer = new URL(document.referrer);
    return referrer.origin === window.location.origin
      ? hasIdentifier(referrer.pathname)
      : referrer.pathname !== "/";
  } catch {
    return false;
  }
}

function configureGoogleAnalytics(gtag: (...args: unknown[]) => void) {
  const state = getGoogleTagState(window);
  if (state.analyticsConfigured || hasIdentifier(window.location.pathname)) {
    return;
  }
  const pageReferrer = referringSite(document.referrer);
  gtag("config", GOOGLE_ANALYTICS_ID, {
    send_page_view: false,
    page_referrer: pageReferrer,
  });
  gtag("event", "page_view", {
    send_to: GOOGLE_ANALYTICS_ID,
    page_location: pageLocation({ clickIds: false }),
    page_path: normalizePath(window.location.pathname),
    page_referrer: pageReferrer,
  });
  state.analyticsConfigured = true;
  loadGoogleTagScript(GOOGLE_ANALYTICS_ID);
}

function configureGoogleAds(gtag: (...args: unknown[]) => void) {
  const state = getGoogleTagState(window);
  if (state.adsConfigured || googleAdsBlocked()) return;
  gtag("config", GOOGLE_ADS_ID, {
    send_page_view: false,
    ...googleAdsPageFields(),
  });
  state.adsConfigured = true;
  loadGoogleTagScript(GOOGLE_ADS_ID);
}

function loadGoogleTagScript(tagId: string) {
  if (document.getElementById(GOOGLE_TAG_ID)) return;
  const script = document.createElement("script");
  script.id = GOOGLE_TAG_ID;
  script.src = `https://www.googletagmanager.com/gtag/js?id=${tagId}`;
  script.async = true;
  document.head.appendChild(script);
}
