import { hasGlobalPrivacyControl } from "./global-privacy-control.ts";

export const COOKIE_CONSENT_NAME = "anlg_cookie_consent";

export type ConsentState = { analytics: boolean; marketing: boolean };

const DENIED: ConsentState = { analytics: false, marketing: false };

export function parseConsentCookie(cookieHeader: string): ConsentState {
  const prefix = `${COOKIE_CONSENT_NAME}=`;
  const raw = cookieHeader
    .split(";")
    .map((part) => part.trim())
    .find((part) => part.startsWith(prefix))
    ?.slice(prefix.length);
  if (!raw) return DENIED;

  try {
    const value = JSON.parse(decodeURIComponent(raw)) as unknown;
    const categories =
      typeof value === "object" && value !== null
        ? Reflect.get(value, "categories")
        : undefined;
    if (!Array.isArray(categories)) return DENIED;
    return {
      analytics: categories.includes("analytics"),
      marketing: categories.includes("marketing"),
    };
  } catch {
    return DENIED;
  }
}

export function resolveConsent(
  stored: ConsentState,
  globalPrivacyControl: boolean,
): ConsentState {
  return globalPrivacyControl ? DENIED : stored;
}

let snapshot: ConsentState | null = null;
const listeners = new Set<() => void>();

export function getCookieConsent(): ConsentState {
  if (typeof document === "undefined") return DENIED;
  snapshot ??= resolveConsent(
    parseConsentCookie(document.cookie),
    hasGlobalPrivacyControl(),
  );
  return snapshot;
}

export function getServerCookieConsent(): ConsentState {
  return DENIED;
}

export function refreshCookieConsent() {
  snapshot = null;
  for (const listener of listeners) listener();
}

export function subscribeCookieConsent(listener: () => void) {
  listeners.add(listener);
  return () => {
    listeners.delete(listener);
  };
}
