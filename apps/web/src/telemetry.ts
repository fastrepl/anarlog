import { env } from "./env.ts";
import { normalizePath } from "./lib/analytics-sanitization.ts";
import { isTelemetryPrivateLocation } from "./lib/auth-route-privacy.ts";
import { readCookieConsent } from "./lib/cookie-consent.ts";
import { hasGlobalPrivacyControl } from "./lib/global-privacy-control.ts";

type BrowserTelemetrySdk = Pick<
  import("@honeycombio/opentelemetry-web").HoneycombWebSDK,
  "start" | "shutdown"
>;
type HoneycombWebSdkOptions = ConstructorParameters<
  typeof import("@honeycombio/opentelemetry-web").HoneycombWebSDK
>[0];
type WebAutoInstrumentationsOptions = Parameters<
  typeof import("@opentelemetry/auto-instrumentations-web").getWebAutoInstrumentations
>[0];
type BrowserTelemetryModules = {
  HoneycombWebSDK: new (options: HoneycombWebSdkOptions) => BrowserTelemetrySdk;
  getWebAutoInstrumentations: (
    options: WebAutoInstrumentationsOptions,
  ) => ReturnType<
    typeof import("@opentelemetry/auto-instrumentations-web").getWebAutoInstrumentations
  >;
};

type SpanAttributes = Record<string, unknown>;
type EndingSpan = {
  attributes: SpanAttributes;
  events: { attributes?: SpanAttributes }[];
};

let telemetryGeneration = 0;

declare global {
  interface Window {
    __anarlogWebOtelSdk?: BrowserTelemetrySdk;
  }
}

function escapeRegExp(value: string): string {
  return value.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
}

function normalizeUrl(value: string): string {
  return value.replace(/\/v1\/traces\/?$/, "").replace(/\/$/, "");
}

function buildUrlPrefixPattern(value: string): RegExp {
  return new RegExp(`^${escapeRegExp(normalizeUrl(value))}(?:$|[/?#])`);
}

function getOrigin(value: string | undefined): string | null {
  try {
    if (!value) {
      return null;
    }
    return new URL(value).origin;
  } catch {
    return null;
  }
}

function getCollectorTraceUrlPattern(endpoint: string): RegExp {
  return new RegExp(
    `^${escapeRegExp(`${normalizeUrl(endpoint)}/v1/traces`)}(?:$|[?#])`,
  );
}

function getIgnoredUrls(endpoint: string): RegExp[] {
  const ignoredUrls = [getCollectorTraceUrlPattern(endpoint)];

  if (env.VITE_SENTRY_DSN) {
    const sentryOrigin = getOrigin(env.VITE_SENTRY_DSN);
    if (sentryOrigin) {
      ignoredUrls.push(buildUrlPrefixPattern(sentryOrigin));
    }
  }

  if (env.VITE_POSTHOG_HOST) {
    ignoredUrls.push(buildUrlPrefixPattern(env.VITE_POSTHOG_HOST));
  }
  if (env.VITE_API_URL) {
    ignoredUrls.push(
      buildUrlPrefixPattern(
        new URL("/shared-notes/", env.VITE_API_URL).toString(),
      ),
    );
  }

  return ignoredUrls;
}

function getPropagationTargets(): string[] {
  if (typeof window === "undefined") {
    return [];
  }

  const targets = new Set<string>();

  for (const value of [env.VITE_API_URL, env.VITE_SUPABASE_URL]) {
    const origin = getOrigin(value);
    if (origin && origin !== window.location.origin) {
      targets.add(origin);
    }
  }

  return [...targets];
}

// Honeycomb's browser SDK records full page and request URLs, the referrer,
// error text and DOM selectors. Keep each URL to its http(s) origin and route,
// with identifier-like path segments masked, and drop everything else.
const DROPPED_ATTRIBUTES = new Set([
  "http.status_text",
  "target_xpath",
  "target_element",
  "lcp.element",
  "inp.element",
  "inp.interaction_target",
  "cls.largest_shift_target",
  "cls.element",
]);
const PATH_ATTRIBUTES = new Set(["page.route", "url.path", "http.target"]);
const URL_VALUE = /^(https?|data|blob|file|wss?|[a-z-]+-extension):/i;

function scrubUrl(value: string) {
  try {
    const url = new URL(value, document.baseURI);
    return /^https?:$/.test(url.protocol)
      ? `${url.origin}${normalizePath(url.pathname)}`
      : undefined;
  } catch {
    return undefined;
  }
}

function scrubAttributes(attributes: SpanAttributes | undefined) {
  if (!attributes) return;
  for (const [key, value] of Object.entries(attributes)) {
    if (
      DROPPED_ATTRIBUTES.has(key) ||
      /(^|\.)(search|hash|query|fragment)$|referrer/i.test(key)
    ) {
      delete attributes[key];
    } else if (typeof value !== "string") {
      continue;
    } else if (PATH_ATTRIBUTES.has(key)) {
      const path = URL_VALUE.test(value)
        ? scrubUrl(value)?.replace(/^https?:\/\/[^/]+/, "")
        : normalizePath(value.split(/[?#]/, 1)[0]);
      if (path) attributes[key] = path;
      else delete attributes[key];
    } else if (/(^|[._])url$|^url\.full$/i.test(key) || URL_VALUE.test(value)) {
      const url = scrubUrl(value);
      if (url) attributes[key] = url;
      else delete attributes[key];
    }
  }
}

export const urlScrubbingSpanProcessor = {
  onStart() {},
  onEnding(span: EndingSpan) {
    scrubAttributes(span.attributes);
    for (const event of span.events) scrubAttributes(event.attributes);
  },
  onEnd() {},
  forceFlush: () => Promise.resolve(),
  shutdown: () => Promise.resolve(),
};

function canStartBrowserTelemetry(): boolean {
  return (
    typeof window !== "undefined" &&
    !hasGlobalPrivacyControl() &&
    readCookieConsent().analytics &&
    !isTelemetryPrivateLocation(
      window.location.pathname,
      window.location.search,
    )
  );
}

async function loadBrowserTelemetryModules(): Promise<BrowserTelemetryModules> {
  const [{ HoneycombWebSDK }, { getWebAutoInstrumentations }] =
    await Promise.all([
      import("@honeycombio/opentelemetry-web"),
      import("@opentelemetry/auto-instrumentations-web"),
    ]);
  return { HoneycombWebSDK, getWebAutoInstrumentations };
}

export async function bootstrapBrowserTelemetry(options?: {
  deploymentEnvironment?: string;
  endpoint?: string;
  loadModules?: () => Promise<BrowserTelemetryModules>;
}) {
  if (!canStartBrowserTelemetry()) {
    return;
  }

  const endpoint = options?.endpoint ?? env.VITE_OTEL_EXPORTER_OTLP_ENDPOINT;

  if (!endpoint || window.__anarlogWebOtelSdk) {
    return;
  }

  const generation = telemetryGeneration;
  const { HoneycombWebSDK, getWebAutoInstrumentations } = await (
    options?.loadModules ?? loadBrowserTelemetryModules
  )();

  if (
    generation !== telemetryGeneration ||
    !canStartBrowserTelemetry() ||
    window.__anarlogWebOtelSdk
  ) {
    return;
  }

  const ignoreUrls = getIgnoredUrls(endpoint);
  const propagateTraceHeaderCorsUrls = getPropagationTargets();

  const sdk = new HoneycombWebSDK({
    endpoint: normalizeUrl(endpoint),
    // Sentry owns error reporting, with its own sanitizer.
    globalErrorsInstrumentationConfig: { enabled: false },
    entryPageAttributes: { hash: false, referrer: false },
    spanProcessors: [urlScrubbingSpanProcessor],
    instrumentations: [
      getWebAutoInstrumentations({
        "@opentelemetry/instrumentation-fetch": {
          ignoreUrls,
          propagateTraceHeaderCorsUrls,
        },
        "@opentelemetry/instrumentation-xml-http-request": {
          ignoreUrls,
          propagateTraceHeaderCorsUrls,
        },
      }),
    ],
    resourceAttributes: {
      "entry_page.path": normalizePath(window.location.pathname),
      "deployment.environment":
        options?.deploymentEnvironment ??
        (import.meta.env.DEV ? "development" : "production"),
      "service.namespace": "anarlog",
    },
    sampleRate: env.VITE_OTEL_SAMPLE_RATE,
    serviceName: "web",
    serviceVersion: env.VITE_APP_VERSION,
    skipOptionsValidation: true,
  });

  sdk.start();
  window.__anarlogWebOtelSdk = sdk;
}

export function stopBrowserTelemetry() {
  telemetryGeneration += 1;
  if (typeof window === "undefined" || !window.__anarlogWebOtelSdk) {
    return;
  }

  const sdk = window.__anarlogWebOtelSdk;
  window.__anarlogWebOtelSdk = undefined;
  void sdk.shutdown().catch(() => {});
}
