import { normalizePath } from "./analytics-sanitization.ts";
import {
  isAdminPathname,
  isTelemetryPrivateLocation,
} from "./auth-route-privacy.ts";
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
  consent: ConsentState;
  analyticsConfigured: boolean;
  adsConfigured: boolean;
  loadingTags: Set<string>;
  loadedTags: Set<string>;
};

const tagStateByWindow = new WeakMap<Window, GoogleTagState>();

function getGoogleTagState(win: Window): GoogleTagState {
  let state = tagStateByWindow.get(win);
  if (!state) {
    state = {
      initialized: false,
      consent: { analytics: false, marketing: false },
      analyticsConfigured: false,
      adsConfigured: false,
      loadingTags: new Set(),
      loadedTags: new Set(),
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

// Google Ads reads these from the address itself to credit a conversion. They
// are the only query keys it may see, so it stays off when any other is there.
const AD_CLICK_PARAMETERS = [
  "gclid",
  "gbraid",
  "wbraid",
  "dclid",
  "gclsrc",
  "gad_source",
  "gad_campaignid",
];

// Google Analytics' site search reads these from the address itself and
// reports their values as search terms.
const SITE_SEARCH_PARAMETERS = ["q", "s", "search", "query", "keyword"];

// Google tags otherwise read the full address, which can carry codes, ids and
// campaign parameters. They get the page with identifier-like path segments
// masked and no query. Google Ads also gets its click parameters, which it
// needs to credit a conversion.
function pageLocation({ clickIds }: { clickIds: boolean }) {
  const { origin, pathname, search } = window.location;
  const params = new URLSearchParams(search);
  const kept = new URLSearchParams();
  if (clickIds) {
    for (const key of AD_CLICK_PARAMETERS) {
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
  getGoogleTagState(window).consent = consent;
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

  const alreadyInitialized = state.initialized;
  state.consent = { analytics: analyticsEnabled, marketing: marketingEnabled };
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
// their sampled diagnostics send the path, Google Analytics' site search sends
// the search terms, and Google Ads' page-load ping sends the path, the query
// and the referrer's path. So each tag loads, and is configured once its
// script has loaded, only while the address has no identifier in its path and
// is neither private nor an admin page. Google Analytics also waits for an
// address without site-search terms, and Google Ads for one whose query holds
// only its click parameters and a referrer that is a bare site or one of our
// own routes without an identifier.
function hasIdentifier(pathname: string) {
  return (
    normalizePath(pathname) !== pathname || /^\/invite(\/|$)/i.test(pathname)
  );
}

function currentAddress() {
  return new URL(window.location.href);
}

function routeBlocked({ pathname, search }: URL) {
  return (
    hasIdentifier(pathname) ||
    isAdminPathname(pathname) ||
    isTelemetryPrivateLocation(pathname, search)
  );
}

function googleAnalyticsBlocked(address: URL) {
  return (
    routeBlocked(address) ||
    [...address.searchParams.keys()].some((key) =>
      SITE_SEARCH_PARAMETERS.includes(key.toLowerCase()),
    )
  );
}

function googleAdsRouteBlocked(address: URL) {
  if (
    routeBlocked(address) ||
    [...address.searchParams.keys()].some(
      (key) => !AD_CLICK_PARAMETERS.includes(key),
    )
  ) {
    return true;
  }
  try {
    const referrer = new URL(document.referrer);
    return referrer.origin === address.origin
      ? hasIdentifier(referrer.pathname)
      : referrer.pathname !== "/";
  } catch {
    return false;
  }
}

// True when Google Ads can't take a conversion here: it isn't configured or
// loading on this page, or the consent or the address doesn't allow it.
export function googleAdsBlocked() {
  if (typeof window === "undefined") return false;
  const state = getGoogleTagState(window);
  return (
    !state.consent.marketing ||
    googleAdsRouteBlocked(currentAddress()) ||
    (!state.adsConfigured && !state.loadingTags.has(GOOGLE_ADS_ID))
  );
}

// Runs the callback once Google Ads' script has loaded or failed, right away
// when it isn't loading, so a conversion made while it loads isn't lost.
export function whenGoogleAdsReady(callback: () => void) {
  if (
    typeof window === "undefined" ||
    !getGoogleTagState(window).loadingTags.has(GOOGLE_ADS_ID)
  ) {
    callback();
    return;
  }
  const script = document.getElementById(`${GOOGLE_TAG_ID}-${GOOGLE_ADS_ID}`);
  script?.addEventListener("load", callback, { once: true });
  script?.addEventListener("error", callback, { once: true });
}

// A tag script still loading runs Google's diagnostics against whatever address
// the page has once it arrives, so it must not arrive at an address that tag
// must not see.
export function loadingGoogleTagForbids(href: string) {
  if (typeof window === "undefined") return false;
  const state = getGoogleTagState(window);
  const address = new URL(href, window.location.href);
  return (
    (state.loadingTags.has(GOOGLE_ANALYTICS_ID) &&
      googleAnalyticsBlocked(address)) ||
    (state.loadingTags.has(GOOGLE_ADS_ID) && googleAdsRouteBlocked(address))
  );
}

function configureGoogleAnalytics(gtag: (...args: unknown[]) => void) {
  const state = getGoogleTagState(window);
  const blocked = () =>
    state.analyticsConfigured ||
    !state.consent.analytics ||
    googleAnalyticsBlocked(currentAddress());
  if (blocked()) return;
  loadGoogleTagScript(GOOGLE_ANALYTICS_ID, () => {
    if (blocked()) return;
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
  });
}

function configureGoogleAds(gtag: (...args: unknown[]) => void) {
  const state = getGoogleTagState(window);
  const blocked = () =>
    state.adsConfigured ||
    !state.consent.marketing ||
    googleAdsRouteBlocked(currentAddress());
  if (blocked()) return;
  loadGoogleTagScript(GOOGLE_ADS_ID, () => {
    if (blocked()) return;
    gtag("config", GOOGLE_ADS_ID, {
      send_page_view: false,
      ...googleAdsPageFields(),
    });
    state.adsConfigured = true;
  });
}

// Each tag gets its own script, so its configuration is read only after the
// script has loaded, by which time the visitor may be on another route.
function loadGoogleTagScript(tagId: string, onLoad: () => void) {
  const state = getGoogleTagState(window);
  if (state.loadedTags.has(tagId)) {
    onLoad();
    return;
  }
  const id = `${GOOGLE_TAG_ID}-${tagId}`;
  let script = document.getElementById(id) as HTMLScriptElement | null;
  if (!script) {
    script = document.createElement("script");
    script.id = id;
    script.src = `https://www.googletagmanager.com/gtag/js?id=${tagId}`;
    script.async = true;
    state.loadingTags.add(tagId);
    script.addEventListener(
      "load",
      () => {
        state.loadingTags.delete(tagId);
        state.loadedTags.add(tagId);
      },
      { once: true },
    );
    script.addEventListener("error", () => state.loadingTags.delete(tagId), {
      once: true,
    });
    document.head.appendChild(script);
  }
  script.addEventListener("load", onLoad, { once: true });
}
