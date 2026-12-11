import type { PostHog } from "posthog-js";
import {
  createContext,
  type MouseEvent,
  useCallback,
  useContext,
  useEffect,
  useRef,
  useState,
} from "react";

import { env } from "../env";
import {
  sanitizeAnalyticsEventName,
  sanitizeAnalyticsProperties,
  sanitizePostHogEvent,
  sanitizePostHogPersistence,
} from "../lib/analytics-sanitization";
import {
  isAdminPathname,
  isTelemetryPrivateLocation,
} from "../lib/auth-route-privacy";
import { readCookieConsent } from "../lib/cookie-consent";
import { desktopDownloadSections } from "../lib/download";
import { rememberDownloadAttribution } from "../lib/download-attribution";
import { hasGlobalPrivacyControl } from "../lib/global-privacy-control";
import { reportDownloadConversion } from "../lib/google-ads-conversion";
import { getPostHogPersistenceName } from "../lib/private-route-analytics-identity";
import { runWhenIdle } from "../lib/run-when-idle";

const isDev = import.meta.env.DEV;
type PendingAnalyticsOperation = (client: PostHog) => void;

const PostHogContext = createContext<{
  analyticsReady: boolean;
  client: PostHog | null;
  runOrQueue: (operation: PendingAnalyticsOperation) => void;
}>({
  analyticsReady: false,
  client: null,
  runOrQueue: () => {},
});

export function usePostHogReady() {
  return useContext(PostHogContext).analyticsReady;
}

export function usePostHogClient() {
  return useContext(PostHogContext).client;
}

export function usePostHogOperation() {
  return useContext(PostHogContext).runOrQueue;
}

export function PostHogProvider({
  children,
  enabled,
}: {
  children: React.ReactNode;
  enabled: boolean;
}) {
  const didInitRef = useRef(false);
  const routeDisabledRef = useRef(false);
  const clientRef = useRef<PostHog | null>(null);
  const pendingOperationsRef = useRef<PendingAnalyticsOperation[]>([]);
  const [isInitialized, setIsInitialized] = useState(false);
  const globalPrivacyControl = hasGlobalPrivacyControl();
  const analyticsAvailable =
    typeof window !== "undefined" &&
    Boolean(env.VITE_POSTHOG_API_KEY) &&
    !isDev &&
    !globalPrivacyControl &&
    enabled &&
    !isTelemetryPrivateLocation(
      window.location.pathname,
      window.location.search,
    );
  const analyticsReady = analyticsAvailable && isInitialized;
  const analyticsStatusRef = useRef<"disabled" | "pending" | "ready">(
    analyticsAvailable ? "pending" : "disabled",
  );
  analyticsStatusRef.current = analyticsAvailable
    ? analyticsReady
      ? "ready"
      : "pending"
    : "disabled";

  const runOrQueue = useCallback((operation: PendingAnalyticsOperation) => {
    const client = clientRef.current;
    if (analyticsStatusRef.current === "ready" && client) {
      operation(client);
    } else if (analyticsStatusRef.current === "pending") {
      pendingOperationsRef.current.push(operation);
    }
  }, []);

  useEffect(() => {
    const existingClient = clientRef.current;
    const apiKey = env.VITE_POSTHOG_API_KEY;

    if (!analyticsAvailable || !apiKey) {
      pendingOperationsRef.current = [];
      if (globalPrivacyControl && existingClient) {
        existingClient.opt_out_capturing();
      } else if (existingClient) {
        existingClient.set_config({
          autocapture: false,
          capture_pageview: false,
          disable_session_recording: true,
        });
        existingClient.stopSessionRecording();
        routeDisabledRef.current = true;
      }
      setIsInitialized(false);
      return;
    }

    let cancelled = false;

    const enableClient = (client: PostHog) => {
      if (cancelled) return;

      clientRef.current = client;
      if (!didInitRef.current) {
        client.init(apiKey, {
          api_host: env.VITE_POSTHOG_HOST,
          persistence_name: getPostHogPersistenceName(apiKey),
          autocapture: true,
          capture_pageview: "history_change",
          mask_all_element_attributes: true,
          mask_all_text: true,
          session_recording: {
            maskAllInputs: true,
            maskTextSelector: "*",
          },
          before_send: (event) => {
            // Capture has just stored the visit's referrer for later requests.
            sanitizePostHogPersistence(client, window.location.origin);
            return isTelemetryPrivateLocation(
              window.location.pathname,
              window.location.search,
            )
              ? null
              : sanitizePostHogEvent(event, window.location.origin, apiKey);
          },
        });
        sanitizePostHogPersistence(client, window.location.origin);
        didInitRef.current = true;
      } else if (routeDisabledRef.current) {
        client.set_config({
          autocapture: true,
          capture_pageview: "history_change",
          disable_session_recording: false,
        });
        client.startSessionRecording();
        routeDisabledRef.current = false;
        // The history change that left the private route ran while pageview
        // capture was disabled, so record the public destination explicitly.
        client.capture("$pageview");
      }

      analyticsStatusRef.current = "ready";
      const pendingOperations = pendingOperationsRef.current.splice(0);
      for (const operation of pendingOperations) {
        operation(client);
      }
      setIsInitialized(true);
    };

    if (existingClient) {
      enableClient(existingClient);
      return () => {
        cancelled = true;
      };
    }

    const cancelIdle = runWhenIdle(() => {
      void import("posthog-js")
        .then(({ default: client }) => {
          enableClient(client);
        })
        .catch(() => {
          if (!cancelled) {
            analyticsStatusRef.current = "disabled";
            pendingOperationsRef.current = [];
          }
        });
    });

    return () => {
      cancelled = true;
      cancelIdle();
    };
  }, [analyticsAvailable, globalPrivacyControl]);

  return (
    <PostHogContext.Provider
      value={{
        analyticsReady,
        client: clientRef.current,
        runOrQueue,
      }}
    >
      {children}
    </PostHogContext.Provider>
  );
}

/**
 * Hook for type-safe PostHog event tracking.
 * All callbacks are stable references that use the latest readiness state.
 */
export function useAnalytics() {
  const {
    analyticsReady,
    client: posthog,
    runOrQueue,
  } = useContext(PostHogContext);

  const track = useCallback(
    (
      eventName: string,
      properties?: Record<string, any>,
      click?: MouseEvent<HTMLAnchorElement>,
    ) => {
      if (
        eventName === "download_clicked" &&
        desktopDownloadSections.some(
          (section) => section.platform === properties?.platform,
        )
      ) {
        rememberDownloadAttribution();
      }
      runOrQueue((client) => {
        client.capture(sanitizeAnalyticsEventName(eventName), {
          ...sanitizeAnalyticsProperties(properties ?? {}),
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
