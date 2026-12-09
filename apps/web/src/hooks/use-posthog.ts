import { useCallback, type MouseEvent } from "react";

import { env } from "@/env";
import {
  sanitizeAnalyticsEventName,
  sanitizeAnalyticsProperties,
} from "@/lib/analytics-sanitization";
import {
  isAdminPathname,
  isTelemetryPrivateLocation,
} from "@/lib/auth-route-privacy";
import { readCookieConsent } from "@/lib/cookie-consent";
import { desktopDownloadSections } from "@/lib/download";
import { rememberDownloadToken } from "@/lib/download-token";
import { hasGlobalPrivacyControl } from "@/lib/global-privacy-control";
import { reportDownloadConversion } from "@/lib/google-ads-conversion";
import {
  usePostHogClient,
  usePostHogOperation,
  usePostHogReady,
} from "@/providers/posthog";

/**
 * Hook for type-safe PostHog event tracking.
 * All callbacks are stable references that use the latest readiness state.
 */
export function useAnalytics() {
  const posthog = usePostHogClient();
  const analyticsReady = usePostHogReady();
  const runOrQueue = usePostHogOperation();

  const track = useCallback(
    (
      eventName: string,
      properties?: Record<string, any>,
      click?: MouseEvent<HTMLAnchorElement>,
    ) => {
      const downloadToken =
        eventName === "download_clicked" &&
        desktopDownloadSections.some(
          (section) => section.platform === properties?.platform,
        )
          ? rememberDownloadToken()
          : null;
      runOrQueue((client) => {
        client.capture(sanitizeAnalyticsEventName(eventName), {
          ...sanitizeAnalyticsProperties({
            ...properties,
            ...(downloadToken ? { download_token: downloadToken } : {}),
          }),
          surface: "web",
          analytics_schema_version: 1,
          app_version: env.VITE_APP_VERSION ?? "unknown",
        });
      });
      if (eventName === "download_clicked" && typeof window !== "undefined") {
        const analyticsWindow = window as Window & {
          gtag?: (...args: unknown[]) => void;
        };
        if (
          !import.meta.env.DEV &&
          readCookieConsent().marketing &&
          !hasGlobalPrivacyControl() &&
          !isAdminPathname(window.location.pathname) &&
          !isTelemetryPrivateLocation(
            window.location.pathname,
            window.location.search,
          )
        ) {
          const anchor = click?.currentTarget;
          const delayNavigation =
            click &&
            anchor &&
            !click.defaultPrevented &&
            click.button === 0 &&
            !click.metaKey &&
            !click.ctrlKey &&
            !click.shiftKey &&
            !click.altKey &&
            anchor.target !== "_blank";
          if (delayNavigation) click.preventDefault();
          const url = anchor?.href;
          reportDownloadConversion(
            analyticsWindow.gtag,
            delayNavigation
              ? () => {
                  if (url) window.location.assign(url);
                }
              : undefined,
          );
        }
      }
    },
    [runOrQueue],
  );

  const identify = useCallback(
    (_userId: string, _properties?: Record<string, any>) => undefined,
    [],
  );

  const reset = useCallback(() => {
    runOrQueue((client) => client.reset());
  }, [runOrQueue]);

  return {
    track,
    identify,
    reset,
    posthog,
    analyticsReady,
  };
}
