import type * as CookieConsentApi from "vanilla-cookieconsent";

import { useMountEffect } from "@/hooks/useMountEffect";
import {
  COOKIE_CONSENT_NAME,
  clearPostHogStorage,
  refreshCookieConsent,
  subscribeCookieConsentSync,
} from "@/lib/cookie-consent";
import { hasGlobalPrivacyControl } from "@/lib/global-privacy-control";
import { countCookieBannerChoice } from "@/lib/page-count-beacon";
import { ANALYTICS_IDENTITY_COOKIE } from "@/lib/private-route-analytics-identity";

let runningConsent: typeof CookieConsentApi | null = null;

export function openCookiePreferences() {
  runningConsent?.showPreferences();
}

function buildConfig(
  CookieConsent: typeof CookieConsentApi,
): CookieConsentApi.CookieConsentConfig {
  const gpcNotice = hasGlobalPrivacyControl()
    ? [
        {
          title: "Global Privacy Control",
          description:
            "Your browser sends a Global Privacy Control signal, so we treat it as a rejection: analytics, marketing, and anonymous page counts stay off on this site whatever you select here.",
        },
      ]
    : [];

  return {
    cookie: { name: COOKIE_CONSENT_NAME, expiresAfterDays: 182 },
    respectGpc: true,
    manageScriptTags: false,
    guiOptions: {
      consentModal: {
        layout: "box",
        position: "bottom left",
        equalWeightButtons: true,
        flipButtons: false,
      },
      preferencesModal: {
        layout: "box",
        equalWeightButtons: true,
        flipButtons: false,
      },
    },
    categories: {
      necessary: { enabled: true, readOnly: true },
      analytics: {
        autoClear: {
          cookies: [
            { name: /^_ga/ },
            { name: /^_cl(ck|sk)$/ },
            { name: /^ph_/ },
            { name: ANALYTICS_IDENTITY_COOKIE },
          ],
          reloadPage: true,
        },
      },
      marketing: {
        autoClear: {
          cookies: [{ name: /^_gcl/ }, { name: /^_lf/ }],
          reloadPage: true,
        },
      },
    },
    onFirstConsent: () => {
      countCookieBannerChoice(CookieConsent.getUserPreferences());
      refreshCookieConsent({ broadcast: true });
    },
    onConsent: () => refreshCookieConsent(),
    onChange: () => {
      if (!CookieConsent.acceptedCategory("analytics")) clearPostHogStorage();
      refreshCookieConsent({ broadcast: true });
    },
    language: {
      default: "en",
      translations: {
        en: {
          consentModal: {
            title: "Cookies on Anarlog",
            description:
              "We use necessary cookies to run this site. With your permission we also use analytics cookies to understand how the site is used, and marketing cookies to measure our ads and see which companies visit. No optional cookies or scripts load until you choose. Until you answer, we count page views anonymously, without cookies or anything that identifies you; if you reject, we count that answer once and stop.",
            acceptAllBtn: "Accept all",
            acceptNecessaryBtn: "Reject all",
            showPreferencesBtn: "Manage preferences",
            footer: '<a href="/privacy/">Privacy policy</a>',
          },
          preferencesModal: {
            title: "Cookie preferences",
            acceptAllBtn: "Accept all",
            acceptNecessaryBtn: "Reject all",
            savePreferencesBtn: "Save preferences",
            closeIconLabel: "Close",
            sections: [
              ...gpcNotice,
              {
                title: "Necessary",
                description:
                  "Sign-in, security, remembering this choice, and remembering a referral link you opened. Always on.",
                linkedCategory: "necessary",
              },
              {
                title: "Analytics",
                description:
                  "PostHog, Google Analytics, Microsoft Clarity, Honeycomb, and Sentry: page views, clicks, masked session replays, performance traces, and error reports that help us improve the site.",
                linkedCategory: "analytics",
              },
              {
                title: "Marketing",
                description:
                  "Google Ads conversion measurement and a company-level visitor identification service that tells us which organizations visit, not who you are.",
                linkedCategory: "marketing",
              },
              {
                title: "Anonymous page counts",
                description:
                  "Until you answer this banner, your browser tells our server which page you open (its route, without identifiers from the address) and whether it's the first page since the site loaded in that tab. When you answer, it sends your answer once. If you accept analytics, the page counts continue; if you reject analytics, no more page counts are sent. We count these in PostHog without cookies, a visitor identifier, or your IP address, so a count can't be tied to you or to your other page views. If your browser sends Global Privacy Control, nothing is sent at all.",
              },
              {
                title: "More information",
                description:
                  'See our <a href="/privacy/">privacy policy</a> for details, or email team@fastrepl.com.',
              },
            ],
          },
        },
      },
    },
  };
}

export function CookieConsentBanner() {
  useMountEffect(() => {
    let cancelled = false;
    const unsubscribeSync = subscribeCookieConsentSync(({ previous, next }) => {
      if (cancelled || !runningConsent) return;
      const withdrawn =
        (previous.analytics && !next.analytics) ||
        (previous.marketing && !next.marketing);
      if (withdrawn) return;
      runningConsent.reset(false);
      void runningConsent.run(buildConfig(runningConsent)).catch(() => {});
    });

    void Promise.all([
      import("vanilla-cookieconsent"),
      import("vanilla-cookieconsent/dist/cookieconsent.css"),
    ])
      .then(async ([CookieConsent]) => {
        if (cancelled) return;
        runningConsent = CookieConsent;
        await CookieConsent.run(buildConfig(CookieConsent));
      })
      .catch(() => undefined);

    return () => {
      cancelled = true;
      unsubscribeSync();
      runningConsent?.reset(false);
      runningConsent = null;
    };
  });

  return null;
}
