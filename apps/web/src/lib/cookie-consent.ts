import { hasGlobalPrivacyControl } from "./global-privacy-control.ts";

export const COOKIE_CONSENT_NAME = "anlg_cookie_consent";
export const COOKIE_CONSENT_SYNC_KEY = "anlg_cookie_consent_sync";
export const COOKIE_CONSENT_CHANNEL_NAME = "anlg_cookie_consent";
export const DOWNLOAD_ATTRIBUTION_STORAGE_KEY = "anarlog.download-attribution";

export type ConsentState = { analytics: boolean; marketing: boolean };
export type ConsentChangeSource = "local" | "external";
export type ConsentChange = {
  previous: ConsentState;
  next: ConsentState;
  source: ConsentChangeSource;
};

const DENIED: ConsentState = { analytics: false, marketing: false };

function extractConsentCookieValue(cookieHeader: string): string | null {
  const prefix = `${COOKIE_CONSENT_NAME}=`;
  const raw = cookieHeader
    .split(";")
    .map((part) => part.trim())
    .find((part) => part.startsWith(prefix))
    ?.slice(prefix.length);
  return raw ?? null;
}

function parseConsentCategories(cookieHeader: string): unknown[] | null {
  const raw = extractConsentCookieValue(cookieHeader);
  if (!raw) return null;

  try {
    const value = JSON.parse(decodeURIComponent(raw)) as unknown;
    const categories =
      typeof value === "object" && value !== null
        ? Reflect.get(value, "categories")
        : undefined;
    return Array.isArray(categories) ? categories : null;
  } catch {
    return null;
  }
}

export function parseConsentCookie(cookieHeader: string): ConsentState {
  const categories = parseConsentCategories(cookieHeader);
  if (!categories) return DENIED;
  return {
    analytics: categories.includes("analytics"),
    marketing: categories.includes("marketing"),
  };
}

export type AnalyticsConsentStatus = "granted" | "denied" | "pending";

// "pending" means the banner has no stored answer, so it is still showing.
export function parseAnalyticsConsentStatus(
  cookieHeader: string,
): AnalyticsConsentStatus {
  const categories = parseConsentCategories(cookieHeader);
  if (!categories) return "pending";
  return categories.includes("analytics") ? "granted" : "denied";
}

export function resolveConsent(
  stored: ConsentState,
  globalPrivacyControl: boolean,
): ConsentState {
  return globalPrivacyControl ? DENIED : stored;
}

function consentEqual(a: ConsentState, b: ConsentState): boolean {
  return a.analytics === b.analytics && a.marketing === b.marketing;
}

function readRawConsentCookie(): string | null {
  if (typeof document === "undefined") return null;
  return extractConsentCookieValue(document.cookie);
}

export function readCookieConsent(): ConsentState {
  if (typeof document === "undefined") return DENIED;
  return resolveConsent(
    parseConsentCookie(document.cookie),
    hasGlobalPrivacyControl(),
  );
}

export function clearPostHogStorage() {
  if (typeof window === "undefined") return;
  try {
    for (const key of Object.keys(window.localStorage)) {
      if (key.startsWith("ph_") || key === DOWNLOAD_ATTRIBUTION_STORAGE_KEY) {
        window.localStorage.removeItem(key);
      }
    }
  } catch {}
}

export function applyConsentWithdrawal(
  change: ConsentChange,
  options: {
    analyticsActive: boolean;
    marketingActive: boolean;
    clearPostHogStorage?: () => void;
    stopTelemetry?: () => void;
    disableAnalytics?: () => void;
    updateGoogleConsent?: (next: ConsentState) => void;
    reload?: () => void;
  },
) {
  const analyticsWithdrawn =
    change.previous.analytics && !change.next.analytics;
  const marketingWithdrawn =
    change.previous.marketing && !change.next.marketing;

  if (!analyticsWithdrawn && !marketingWithdrawn) {
    return {
      analyticsWithdrawn: false,
      marketingWithdrawn: false,
      reloaded: false,
    };
  }

  if (analyticsWithdrawn) {
    (options.clearPostHogStorage ?? clearPostHogStorage)();
    options.stopTelemetry?.();
    options.disableAnalytics?.();
  }

  if (options.analyticsActive || options.marketingActive) {
    options.updateGoogleConsent?.({
      analytics: change.next.analytics && options.analyticsActive,
      marketing: change.next.marketing && options.marketingActive,
    });
  }

  const reloaded =
    (analyticsWithdrawn && options.analyticsActive) ||
    (marketingWithdrawn && options.marketingActive);
  if (reloaded) {
    options.reload?.();
  }

  return { analyticsWithdrawn, marketingWithdrawn, reloaded };
}

let snapshot: ConsentState | null = null;
let lastRawCookie: string | null = null;
const listeners = new Set<() => void>();
const changeListeners = new Set<(change: ConsentChange) => void>();
const syncListeners = new Set<(change: ConsentChange) => void>();
let activeChannel: BroadcastChannel | null = null;
let teardownCrossTabSync: (() => void) | null = null;

function totalSubscribers() {
  return listeners.size + changeListeners.size + syncListeners.size;
}

function syncFromCookie(source: ConsentChangeSource): ConsentState {
  const previous = snapshot ?? DENIED;
  const previousRaw = lastRawCookie;
  const nextRaw = readRawConsentCookie();
  const next = readCookieConsent();
  const stateChanged = snapshot === null || !consentEqual(previous, next);
  const rawChanged = previousRaw !== nextRaw;

  snapshot = next;
  lastRawCookie = nextRaw;

  const change: ConsentChange = { previous, next, source };
  if (stateChanged) {
    for (const listener of changeListeners) listener(change);
    for (const listener of listeners) listener();
  }

  if (source === "external" && (stateChanged || rawChanged)) {
    for (const listener of syncListeners) listener(change);
  }

  return snapshot;
}

function broadcastCookieConsentChange() {
  if (typeof window === "undefined") return;
  const marker = `${Date.now()}:${Math.random().toString(36).slice(2)}`;
  try {
    window.localStorage.setItem(COOKIE_CONSENT_SYNC_KEY, marker);
  } catch {}
  if (typeof BroadcastChannel !== "undefined") {
    try {
      if (activeChannel) {
        activeChannel.postMessage(marker);
      } else {
        const channel = new BroadcastChannel(COOKIE_CONSENT_CHANNEL_NAME);
        channel.postMessage(marker);
        channel.close();
      }
    } catch {}
  }
}

function ensureCrossTabSync() {
  if (teardownCrossTabSync || typeof window === "undefined") return;

  if (snapshot === null) {
    snapshot = readCookieConsent();
    lastRawCookie = readRawConsentCookie();
  }

  const handleExternalSync = () => {
    syncFromCookie("external");
  };

  const handleStorage = (event: StorageEvent) => {
    if (event.key === null || event.key === COOKIE_CONSENT_SYNC_KEY) {
      handleExternalSync();
    }
  };

  const handleVisibilityChange = () => {
    if (
      typeof document !== "undefined" &&
      document.visibilityState !== "hidden"
    ) {
      handleExternalSync();
    }
  };

  let channel: BroadcastChannel | null = null;
  if (typeof BroadcastChannel !== "undefined") {
    try {
      channel = new BroadcastChannel(COOKIE_CONSENT_CHANNEL_NAME);
      channel.addEventListener("message", handleExternalSync);
      activeChannel = channel;
    } catch {}
  }

  const targetWindow = window;
  const targetDocument = typeof document !== "undefined" ? document : null;

  targetWindow.addEventListener("storage", handleStorage);
  targetWindow.addEventListener("focus", handleExternalSync);
  targetWindow.addEventListener("pageshow", handleExternalSync);
  targetDocument?.addEventListener("visibilitychange", handleVisibilityChange);

  teardownCrossTabSync = () => {
    if (channel) {
      channel.removeEventListener("message", handleExternalSync);
      try {
        channel.close();
      } catch {}
      if (activeChannel === channel) activeChannel = null;
    }
    targetWindow.removeEventListener("storage", handleStorage);
    targetWindow.removeEventListener("focus", handleExternalSync);
    targetWindow.removeEventListener("pageshow", handleExternalSync);
    targetDocument?.removeEventListener(
      "visibilitychange",
      handleVisibilityChange,
    );
    teardownCrossTabSync = null;
    snapshot = null;
    lastRawCookie = null;
  };
}

function releaseCrossTabSyncIfUnused() {
  if (totalSubscribers() === 0) {
    teardownCrossTabSync?.();
  }
}

export function getCookieConsent(): ConsentState {
  if (typeof document === "undefined") return DENIED;
  if (snapshot === null) {
    snapshot = readCookieConsent();
    lastRawCookie = readRawConsentCookie();
  }
  return snapshot;
}

export function getServerCookieConsent(): ConsentState {
  return DENIED;
}

export function refreshCookieConsent(options?: {
  broadcast?: boolean;
}): ConsentState {
  // Broadcast before notifying local listeners in case a withdrawal handler
  // immediately reloads this tab.
  if (options?.broadcast) {
    broadcastCookieConsentChange();
  }
  return syncFromCookie("local");
}

export function subscribeCookieConsent(listener: () => void) {
  ensureCrossTabSync();
  listeners.add(listener);
  syncFromCookie("external");
  return () => {
    listeners.delete(listener);
    releaseCrossTabSyncIfUnused();
  };
}

export function subscribeCookieConsentChange(
  listener: (change: ConsentChange) => void,
) {
  ensureCrossTabSync();
  changeListeners.add(listener);
  return () => {
    changeListeners.delete(listener);
    releaseCrossTabSyncIfUnused();
  };
}

export function subscribeCookieConsentSync(
  listener: (change: ConsentChange) => void,
) {
  ensureCrossTabSync();
  syncListeners.add(listener);
  return () => {
    syncListeners.delete(listener);
    releaseCrossTabSyncIfUnused();
  };
}
