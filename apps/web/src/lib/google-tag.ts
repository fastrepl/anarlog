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

  if (analyticsEnabled && !state.analyticsConfigured) {
    const pageReferrer = referringSite(document.referrer);
    gtag("config", GOOGLE_ANALYTICS_ID, {
      send_page_view: false,
      page_referrer: pageReferrer,
    });
    gtag("event", "page_view", {
      send_to: GOOGLE_ANALYTICS_ID,
      page_location: `${window.location.origin}${window.location.pathname}`,
      page_path: window.location.pathname,
      page_referrer: pageReferrer,
    });
    state.analyticsConfigured = true;
  }

  if (marketingEnabled && !state.adsConfigured) {
    gtag("config", GOOGLE_ADS_ID, {
      send_page_view: false,
    });
    state.adsConfigured = true;
  }

  if (!document.getElementById(GOOGLE_TAG_ID)) {
    const primaryTagId = analyticsEnabled ? GOOGLE_ANALYTICS_ID : GOOGLE_ADS_ID;
    const script = document.createElement("script");
    script.id = GOOGLE_TAG_ID;
    script.src = `https://www.googletagmanager.com/gtag/js?id=${primaryTagId}`;
    script.async = true;
    document.head.appendChild(script);
  }
}
