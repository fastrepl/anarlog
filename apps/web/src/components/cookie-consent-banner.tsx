import type * as CookieConsentApi from "vanilla-cookieconsent";

import { useMountEffect } from "@/hooks/useMountEffect";
import {
  COOKIE_CONSENT_NAME,
  refreshCookieConsent,
} from "@/lib/cookie-consent";
import { hasGlobalPrivacyControl } from "@/lib/global-privacy-control";
import { ANALYTICS_IDENTITY_COOKIE } from "@/lib/private-route-analytics-identity";

let runningConsent: typeof CookieConsentApi | null = null;

export function openCookiePreferences() {
  runningConsent?.showPreferences();
}

function clearPostHogStorage() {
  try {
    for (const key of Object.keys(window.localStorage)) {
      if (key.startsWith("ph_")) window.localStorage.removeItem(key);
    }
  } catch {}
}

function buildConfig(
  CookieConsent: typeof CookieConsentApi,
): CookieConsentApi.CookieConsentConfig {
  const gpcNotice = hasGlobalPrivacyControl()
    ? [
        {
          title: "Global Privacy Control",
          description:
            "Your browser sends a Global Privacy Control signal, so we treat it as a rejection: analytics and marketing stay off on this site whatever you select here.",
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
    onConsent: refreshCookieConsent,
    onChange: () => {
      if (!CookieConsent.acceptedCategory("analytics")) clearPostHogStorage();
      refreshCookieConsent();
    },
    language: {
      default: "en",
      translations: {
        en: {
          consentModal: {
            title: "Cookies on Anarlog",
            description:
              "We use necessary cookies to run this site. With your permission we also use analytics cookies to understand how the site is used, and marketing cookies to measure our ads and see which companies visit. Nothing optional loads until you choose.",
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
                  "Sign-in, security, and remembering this choice. Always on.",
                linkedCategory: "necessary",
              },
              {
                title: "Analytics",
                description:
                  "PostHog, Google Analytics, and Microsoft Clarity: page views, clicks, and masked session replays that help us improve the site.",
                linkedCategory: "analytics",
              },
              {
                title: "Marketing",
                description:
                  "Google Ads conversion measurement and a company-level visitor identification service that tells us which organizations visit, not who you are.",
                linkedCategory: "marketing",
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
      runningConsent?.reset(false);
      runningConsent = null;
    };
  });

  return null;
}
