import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { type ParsedLocation, useRouter } from "@tanstack/react-router";
import { useRef, useSyncExternalStore } from "react";

import { CookieConsentBanner } from "@/components/cookie-consent-banner";
import { env } from "@/env";
import { useMountEffect } from "@/hooks/useMountEffect";
import {
  isAdminPathname,
  isTelemetryPrivateLocation,
} from "@/lib/auth-route-privacy";
import {
  createClarityFallback,
  disableClarity,
  type ClarityFunction,
} from "@/lib/clarity-queue";
import {
  applyConsentWithdrawal,
  getCookieConsent,
  getServerCookieConsent,
  readCookieConsent,
  subscribeCookieConsent,
  subscribeCookieConsentChange,
} from "@/lib/cookie-consent";
import { hasGlobalPrivacyControl } from "@/lib/global-privacy-control";
import {
  configureGoogleTag,
  disableGoogleTag,
  loadingGoogleTagForbids,
  updateGoogleTagConsent,
  updateGoogleTagRoute,
} from "@/lib/google-tag";
import { countAnonymousPageview } from "@/lib/page-count-beacon";
import { routeTemplate } from "@/lib/route-template";
import { runWhenIdle } from "@/lib/run-when-idle";
import { PostHogProvider } from "@/providers/posthog";
import { bootstrapBrowserTelemetry, stopBrowserTelemetry } from "@/telemetry";

const MICROSOFT_CLARITY_SCRIPT_ID = "microsoft-clarity-script";
const MICROSOFT_CLARITY_TAG_ID = "wcjttoibok";
const VISITOR_ID_SCRIPT_ID = "visitor-id-script";

type ClarityWindow = Window &
  typeof globalThis & {
    clarity?: ClarityFunction;
  };

function GoogleTagScript({
  analyticsEnabled,
  marketingEnabled,
}: {
  analyticsEnabled: boolean;
  marketingEnabled: boolean;
}) {
  const router = useRouter();

  useMountEffect(() => {
    if (
      typeof document === "undefined" ||
      import.meta.env.DEV ||
      hasGlobalPrivacyControl() ||
      isAdminPathname(window.location.pathname) ||
      isTelemetryPrivateLocation(
        window.location.pathname,
        window.location.search,
      )
    ) {
      return;
    }

    configureGoogleTag({ analyticsEnabled, marketingEnabled });
    // Going to an address a still-loading tag must not see loads that page in
    // full instead, so the tag's script never runs there.
    const unblock = router.history.block({
      blockerFn: ({ nextLocation, action }) => {
        if (!loadingGoogleTagForbids(nextLocation.href)) return false;
        if (action === "PUSH") {
          window.location.assign(nextLocation.href);
          return true;
        }
        if (action === "REPLACE") {
          window.location.replace(nextLocation.href);
          return true;
        }
        // Back and forward have already changed the address.
        window.stop();
        window.location.reload();
        return false;
      },
      enableBeforeUnload: false,
    });
    const unsubscribe = router.subscribe("onResolved", () =>
      updateGoogleTagRoute({ analyticsEnabled, marketingEnabled }),
    );
    return () => {
      unblock();
      unsubscribe();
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
      isAdminPathname(window.location.pathname) ||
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
      // A third-party script cannot be unloaded, so reload when consent is
      // withdrawn or when entering a private route.
      if (
        document.getElementById(VISITOR_ID_SCRIPT_ID) &&
        (!readCookieConsent().marketing ||
          isTelemetryPrivateLocation(
            window.location.pathname,
            window.location.search,
          ))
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
        {telemetryEnabled && <AnonymousPageCounter />}
        <ConsentWithdrawalGuard telemetryEnabled={telemetryEnabled} />
        <BrowserTelemetryRouteGuard
          key={analyticsEnabled ? "enabled" : "disabled"}
          enabled={analyticsEnabled}
        />
        {analyticsEnabled ? (
          <MicrosoftClarityScript />
        ) : (
          <DisableClarityGuard />
        )}
        {analyticsEnabled || marketingEnabled ? (
          <GoogleTagScript
            key={`${analyticsEnabled ? "a" : "no-a"}-${marketingEnabled ? "m" : "no-m"}`}
            analyticsEnabled={analyticsEnabled}
            marketingEnabled={marketingEnabled}
          />
        ) : (
          <DisableGoogleTagGuard />
        )}
        {marketingEnabled && <VisitorIdentificationScript />}
      </QueryClientProvider>
    </PostHogProvider>
  );
}

// Counts each settled page once by its route template (/invite/$code), never
// the address, so no code or id from a URL enters the pre-consent count. Only
// resolved navigations count, so a private page that is still on screen while
// the next one loads is never counted. Not-found pages count without a route.
function AnonymousPageCounter() {
  const router = useRouter();

  useMountEffect(() => {
    let countedPathname: string | undefined;
    const count = (location: ParsedLocation) => {
      if (
        location.pathname === countedPathname ||
        isTelemetryPrivateLocation(location.pathname, location.search)
      ) {
        return;
      }
      countedPathname = location.pathname;
      countAnonymousPageview(routeTemplate(router, location.pathname));
    };

    const { location, resolvedLocation } = router.state;
    if (resolvedLocation?.href === location.href) count(resolvedLocation);
    return router.subscribe("onResolved", ({ toLocation }) =>
      count(toLocation),
    );
  });

  return null;
}

function ConsentWithdrawalGuard({
  telemetryEnabled,
}: {
  telemetryEnabled: boolean;
}) {
  const telemetryEnabledRef = useRef(telemetryEnabled);
  telemetryEnabledRef.current = telemetryEnabled;

  useMountEffect(() =>
    subscribeCookieConsentChange((change) => {
      if (change.source !== "external") return;
      applyConsentWithdrawal(change, {
        analyticsActive: telemetryEnabledRef.current,
        marketingActive:
          telemetryEnabledRef.current ||
          Boolean(document.getElementById(VISITOR_ID_SCRIPT_ID)),
        stopTelemetry: stopBrowserTelemetry,
        disableAnalytics: disableMicrosoftClarity,
        updateGoogleConsent: (next) => {
          if (telemetryEnabledRef.current) updateGoogleTagConsent(next);
        },
        reload: () => window.location.reload(),
      });
    }),
  );

  return null;
}

function BrowserTelemetryRouteGuard({ enabled }: { enabled: boolean }) {
  useMountEffect(() => {
    if (!enabled) {
      stopBrowserTelemetry();
      return;
    }

    const cancelIdle = runWhenIdle(() => {
      void bootstrapBrowserTelemetry();
    });

    return () => {
      cancelIdle();
      stopBrowserTelemetry();
    };
  });

  return null;
}

function DisableClarityGuard() {
  useMountEffect(() => {
    disableMicrosoftClarity();
  });

  return null;
}

function DisableGoogleTagGuard() {
  useMountEffect(() => {
    disableGoogleTag();
  });

  return null;
}

function disableMicrosoftClarity() {
  if (typeof window === "undefined") {
    return;
  }

  disableClarity((window as ClarityWindow).clarity);
}
