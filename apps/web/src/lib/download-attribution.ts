import { normalizePath } from "./analytics-sanitization.ts";
import { isTelemetryPrivateLocation } from "./auth-route-privacy.ts";
import {
  DOWNLOAD_ATTRIBUTION_STORAGE_KEY,
  readCookieConsent,
} from "./cookie-consent.ts";

// Coarse first-touch labels for a desktop download, handed to the app at its next sign-in.
// Stored only with analytics consent, and nothing in them identifies the visitor or the visit.
const DOWNLOAD_ATTRIBUTION_MAX_AGE_MS = 30 * 24 * 60 * 60 * 1000;
const LABEL_PATTERN = /^[a-z0-9][a-z0-9._-]{0,63}$/;
const PATTERNS = {
  utm_source: LABEL_PATTERN,
  utm_medium: LABEL_PATTERN,
  utm_campaign: LABEL_PATTERN,
  landing_path: /^\/[a-z0-9/._:-]{0,127}$/i,
  referrer_domain: /^[a-z0-9](?:[a-z0-9.-]{0,98}[a-z0-9])?$/,
};

export type DownloadAttribution = Partial<
  Record<keyof typeof PATTERNS, string>
>;

export const DOWNLOAD_ATTRIBUTION_KEYS = Object.keys(
  PATTERNS,
) as (keyof DownloadAttribution)[];

export function rememberDownloadAttribution(now = Date.now()) {
  const existing = readDownloadAttribution(now);
  if (existing || !readCookieConsent().analytics) {
    return existing;
  }

  const attribution = validAttribution(firstTouch());
  if (Object.keys(attribution).length === 0) {
    return null;
  }
  try {
    window.localStorage.setItem(
      DOWNLOAD_ATTRIBUTION_STORAGE_KEY,
      JSON.stringify({ attribution, createdAt: now }),
    );
    return attribution;
  } catch {
    return null;
  }
}

export function readDownloadAttribution(now = Date.now()) {
  if (typeof window === "undefined") {
    return null;
  }

  let stored: unknown = null;
  try {
    const raw = window.localStorage.getItem(DOWNLOAD_ATTRIBUTION_STORAGE_KEY);
    if (raw === null) {
      return null;
    }
    stored = JSON.parse(raw);
  } catch {}

  if (
    readCookieConsent().analytics &&
    typeof stored === "object" &&
    stored !== null &&
    "attribution" in stored &&
    "createdAt" in stored &&
    typeof stored.attribution === "object" &&
    stored.attribution !== null &&
    typeof stored.createdAt === "number" &&
    now - stored.createdAt >= 0 &&
    now - stored.createdAt < DOWNLOAD_ATTRIBUTION_MAX_AGE_MS
  ) {
    const attribution = validAttribution(stored.attribution);
    if (Object.keys(attribution).length > 0) {
      return attribution;
    }
  }

  forgetDownloadAttribution();
  return null;
}

export function forgetDownloadAttribution() {
  try {
    window.localStorage.removeItem(DOWNLOAD_ATTRIBUTION_STORAGE_KEY);
  } catch {}
}

// The page this tab's document first loaded, which client-side navigation leaves in place.
function firstTouch(): Record<string, unknown> {
  const [navigation] = performance.getEntriesByType?.("navigation") ?? [];
  let landing: URL;
  try {
    landing = new URL(navigation?.name || window.location.href);
  } catch {
    return {};
  }
  const touch: Record<string, unknown> = {};
  for (const key of ["utm_source", "utm_medium", "utm_campaign"] as const) {
    touch[key] = toLabel(landing.searchParams.get(key));
  }
  if (!isTelemetryPrivateLocation(landing.pathname, landing.search)) {
    touch.landing_path = normalizePath(landing.pathname);
  }
  try {
    const referrer = new URL(document.referrer);
    if (
      (referrer.protocol === "https:" || referrer.protocol === "http:") &&
      referrer.hostname !== landing.hostname
    ) {
      touch.referrer_domain = referrer.hostname.toLowerCase();
    }
  } catch {}
  return touch;
}

function toLabel(value: string | null) {
  if (!value || value.includes("@")) {
    return undefined;
  }
  return value
    .trim()
    .toLowerCase()
    .replace(/[^a-z0-9._-]+/g, "-")
    .replace(/^[._-]+|[._-]+$/g, "")
    .slice(0, 64);
}

// A UUID or a long hex id, even split by separators, could single out a visitor.
function hidesIdentifier(value: string) {
  return /[0-9a-f]{24,}/i.test(value.replace(/[._:/-]/g, ""));
}

function validAttribution(values: object): DownloadAttribution {
  const attribution: DownloadAttribution = {};
  for (const [key, pattern] of Object.entries(PATTERNS)) {
    const value: unknown = Reflect.get(values, key);
    if (
      typeof value === "string" &&
      pattern.test(value) &&
      !hidesIdentifier(value)
    ) {
      attribution[key as keyof DownloadAttribution] = value;
    }
  }
  return attribution;
}
