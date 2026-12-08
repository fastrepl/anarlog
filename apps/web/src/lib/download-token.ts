import { readCookieConsent } from "./cookie-consent.ts";

// Joins a desktop download click to the app's first sign-in through the
// desktop auth callback. Stored only with analytics consent.
const DOWNLOAD_TOKEN_STORAGE_KEY = "anarlog.download-token";
const DOWNLOAD_TOKEN_MAX_AGE_MS = 30 * 24 * 60 * 60 * 1000;
const DOWNLOAD_TOKEN_PATTERN = /^[A-Za-z0-9_-]{22}$/;

export function rememberDownloadToken(now = Date.now()) {
  const existing = readDownloadToken(now);
  if (existing || !readCookieConsent().analytics) {
    return existing;
  }

  // 128 random bits as base64url. Analytics sanitization drops values that
  // start with "-" or "_", so draw again until the first character is alphanumeric.
  let token: string;
  do {
    token = btoa(
      String.fromCharCode(...crypto.getRandomValues(new Uint8Array(16))),
    )
      .replaceAll("+", "-")
      .replaceAll("/", "_")
      .replace(/=+$/, "");
  } while (!/^[A-Za-z0-9]/.test(token));
  try {
    window.localStorage.setItem(
      DOWNLOAD_TOKEN_STORAGE_KEY,
      JSON.stringify({ token, createdAt: now }),
    );
    return token;
  } catch {
    return null;
  }
}

export function readDownloadToken(now = Date.now()) {
  if (typeof window === "undefined") {
    return null;
  }

  let stored: unknown = null;
  try {
    const raw = window.localStorage.getItem(DOWNLOAD_TOKEN_STORAGE_KEY);
    if (raw === null) {
      return null;
    }
    stored = JSON.parse(raw);
  } catch {}

  if (
    readCookieConsent().analytics &&
    typeof stored === "object" &&
    stored !== null &&
    "token" in stored &&
    "createdAt" in stored &&
    typeof stored.token === "string" &&
    typeof stored.createdAt === "number" &&
    DOWNLOAD_TOKEN_PATTERN.test(stored.token) &&
    now - stored.createdAt >= 0 &&
    now - stored.createdAt < DOWNLOAD_TOKEN_MAX_AGE_MS
  ) {
    return stored.token;
  }

  forgetDownloadToken();
  return null;
}

export function forgetDownloadToken() {
  try {
    window.localStorage.removeItem(DOWNLOAD_TOKEN_STORAGE_KEY);
  } catch {}
}
