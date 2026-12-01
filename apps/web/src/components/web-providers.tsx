import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { useSyncExternalStore } from "react";

import { CookieConsentBanner } from "@/components/cookie-consent-banner";
import { env } from "@/env";
import { useMountEffect } from "@/hooks/useMountEffect";
import { isTelemetryPrivateLocation } from "@/lib/auth-route-privacy";
import {
  createClarityFallback,
  disableClarity,
  type ClarityFunction,
} from "@/lib/clarity-queue";
import {
  getCookieConsent,
  getServerCookieConsent,
  subscribeCookieConsent,
} from "@/lib/cookie-consent";
import { hasGlobalPrivacyControl } from "@/lib/global-privacy-control";
import { runWhenIdle } from "@/lib/run-when-idle";
import { PostHogProvider } from "@/providers/posthog";
import { bootstrapBrowserTelemetry, stopBrowserTelemetry } from "@/telemetry";

const GOOGLE_TAG_ID = "google-tag";
const GOOGLE_ANALYTICS_ID = "G-4CDGPKJ8JB";
const GOOGLE_ADS_ID = "AW-18481972229";
const MICROSOFT_CLARITY_SCRIPT_ID = "microsoft-clarity-script";
const MICROSOFT_CLARITY_TAG_ID = "wcjttoibok";
const VISITOR_ID_SCRIPT_ID = "visitor-id-script";

type ClarityWindow = Window &
  typeof globalThis & {
    clarity?: ClarityFunction;
  };

type AnalyticsWindow = Window &
  typeof globalThis & {
    dataLayer?: unknown[];
    gtag?: (...args: unknown[]) => void;
  };

function GoogleAnalyticsScript({ adsEnabled }: { adsEnabled: boolean }) {
  useMountEffect(() => {
    if (
      typeof document === "undefined" ||
      import.meta.env.DEV ||
      hasGlobalPrivacyControl() ||
      window.location.pathname.startsWith("/admin") ||
      isTelemetryPrivateLocation(
        window.location.pathname,
        window.location.search,
      )
    ) {
      return;
    }

    const analyticsWindow = window as AnalyticsWindow;
    analyticsWindow.dataLayer = analyticsWindow.dataLayer ?? [];
    analyticsWindow.gtag =
      analyticsWindow.gtag ??
      function gtag() {
        analyticsWindow.dataLayer?.push(arguments);
      };
    const gtag = analyticsWindow.gtag;
    const adsConsent = adsEnabled ? "granted" : "denied";
    gtag(
      "consent",
      document.getElementById(GOOGLE_TAG_ID) ? "update" : "default",
      {
        analytics_storage: "granted",
        ad_storage: adsConsent,
        ad_user_data: adsConsent,
        ad_personalization: adsConsent,
      },
    );
    gtag("js", new Date());
    gtag("config", GOOGLE_ANALYTICS_ID, {
      send_page_view: false,
    });
    if (adsEnabled) {
      gtag("config", GOOGLE_ADS_ID, {
        send_page_view: false,
      });
    }

    setGoogleAnalyticsDisabled(false);

    if (!document.getElementById(GOOGLE_TAG_ID)) {
      gtag("event", "page_view", {
        page_location: `${window.location.origin}${window.location.pathname}`,
        page_path: window.location.pathname,
      });

      const script = document.createElement("script");
      script.id = GOOGLE_TAG_ID;
      script.src = `https://www.googletagmanager.com/gtag/js?id=${GOOGLE_ANALYTICS_ID}`;
      script.async = true;
      document.head.appendChild(script);
    }

    return () => {
      setGoogleAnalyticsDisabled(true);
    };
  });

  return null;
}

function MicrosoftClarityScript() {
  useMountEffect(() => {
    if (
      typeof document === "undefined" ||
      import.meta.env.DEV ||
      hasGlobalPrivacyControl() ||
      window.location.pathname.startsWith("/admin") ||
      isTelemetryPrivateLocation(
        window.location.pathname,
        window.location.search,
      )
    ) {
      return;
    }

    const cancelIdle = runWhenIdle(() => {
      const clarityWindow = window as ClarityWindow;
      clarityWindow.clarity = clarityWindow.clarity ?? createClarityFallback();

      clarityWindow.clarity("consentv2", {
        ad_Storage: "denied",
        analytics_Storage: "granted",
      });
      clarityWindow.clarity("start");

      if (document.getElementById(MICROSOFT_CLARITY_SCRIPT_ID)) {
        return;
      }

      const script = document.createElement("script");
      script.id = MICROSOFT_CLARITY_SCRIPT_ID;
      script.async = true;
      script.src = `https://www.clarity.ms/tag/${MICROSOFT_CLARITY_TAG_ID}`;
      document.head.appendChild(script);
    });

    return () => {
      cancelIdle();
      disableMicrosoftClarity();
    };
  });

  return null;
}

function VisitorIdentificationScript() {
  useMountEffect(() => {
    const src = env.VITE_VISITOR_ID_SCRIPT_URL;
    if (
      !src ||
      typeof document === "undefined" ||
      import.meta.env.DEV ||
      hasGlobalPrivacyControl() ||
      isTelemetryPrivateLocation(
        window.location.pathname,
        window.location.search,
      )
    ) {
      return;
    }

    const cancelIdle = runWhenIdle(() => {
      if (document.getElementById(VISITOR_ID_SCRIPT_ID)) return;
      const script = document.createElement("script");
      script.id = VISITOR_ID_SCRIPT_ID;
      script.async = true;
      script.src = src;
      document.head.appendChild(script);
    });

    return () => {
      cancelIdle();
      // A third-party script cannot be unloaded, so reload into the private
      // route to keep /app, /oauth, and auth pages free of it.
      if (
        document.getElementById(VISITOR_ID_SCRIPT_ID) &&
        isTelemetryPrivateLocation(
          window.location.pathname,
          window.location.search,
        )
      ) {
        window.location.reload();
      }
    };
  });

  return null;
}

export function WebProviders({
  children,
  queryClient,
  telemetryEnabled,
}: {
  children: React.ReactNode;
  queryClient: QueryClient;
  telemetryEnabled: boolean;
}) {
  const consent = useSyncExternalStore(
    subscribeCookieConsent,
    getCookieConsent,
    getServerCookieConsent,
  );
  const analyticsEnabled = telemetryEnabled && consent.analytics;
  const marketingEnabled = telemetryEnabled && consent.marketing;

  return (
    <PostHogProvider enabled={analyticsEnabled}>
      <QueryClientProvider client={queryClient}>
        {children}
        {telemetryEnabled && <CookieConsentBanner />}
        <BrowserTelemetryRouteGuard
          key={analyticsEnabled ? "enabled" : "disabled"}
          enabled={analyticsEnabled}
        />
        {analyticsEnabled ? (
          <>
            <MicrosoftClarityScript />
            <GoogleAnalyticsScript
              key={marketingEnabled ? "ads" : "no-ads"}
              adsEnabled={marketingEnabled}
            />
          </>
        ) : (
          <PrivateAnalyticsGuard />
        )}
        {marketingEnabled && <VisitorIdentificationScript />}
      </QueryClientProvider>
    </PostHogProvider>
  );
}

function BrowserTelemetryRouteGuard({ enabled }: { enabled: boolean }) {
  useMountEffect(() => {
    if (!enabled) {
      stopBrowserTelemetry();
      return;
    }

    return runWhenIdle(() => {
      void bootstrapBrowserTelemetry();
    });
  });

  return null;
}

function PrivateAnalyticsGuard() {
  useMountEffect(() => {
    setGoogleAnalyticsDisabled(true);
    disableMicrosoftClarity();
  });

  return null;
}

function setGoogleAnalyticsDisabled(disabled: boolean) {
  if (typeof window === "undefined") {
    return;
  }
  (window as unknown as Record<string, unknown>)[
    `ga-disable-${GOOGLE_ANALYTICS_ID}`
  ] = disabled;
}

function disableMicrosoftClarity() {
  if (typeof window === "undefined") {
    return;
  }

  disableClarity((window as ClarityWindow).clarity);
}
