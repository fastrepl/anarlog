import { isShareRoutePathname } from "./share-route-privacy.ts";

const AUTH_HANDOFF_STORAGE_KEY = "anarlog.desktop-auth-handoff";
const AUTH_HANDOFF_MAX_AGE_MS = 5 * 60 * 1000;
const AUTH_CALLBACK_SEARCH_KEYS = [
  "access_token",
  "refresh_token",
  "code",
  "token_hash",
  "error",
] as const;
const AUTH_HANDOFF_SEARCH_KEYS = ["access_token", "refresh_token"] as const;
const AUTH_PRIVATE_PATHS = new Set([
  "/auth",
  "/callback/auth",
  "/confirm-auth",
  "/reset-password",
  "/update-password",
]);
const TELEMETRY_PRIVATE_PREFIXES = ["/app", "/oauth"] as const;

type SearchValue =
  | string
  | URLSearchParams
  | Record<string, unknown>
  | undefined;

export function isTelemetryPrivateLocation(
  pathname: string,
  search?: SearchValue,
) {
  const canonicalPathname = canonicalPath(pathname);
  if (
    isShareRoutePathname(canonicalPathname) ||
    AUTH_PRIVATE_PATHS.has(canonicalPathname) ||
    TELEMETRY_PRIVATE_PREFIXES.some(
      (prefix) =>
        canonicalPathname === prefix ||
        canonicalPathname.startsWith(`${prefix}/`),
    )
  ) {
    return true;
  }

  return (
    canonicalPathname === "/" &&
    AUTH_CALLBACK_SEARCH_KEYS.some((key) => hasSearchKey(search, key))
  );
}

export function prepareAuthRoutePrivacy(now = Date.now()) {
  if (typeof window === "undefined") {
    return;
  }

  const { hash, pathname, search } = window.location;
  if (!isTelemetryPrivateLocation(pathname, search)) {
    return;
  }

  const params = new URLSearchParams(search);
  const accessToken = params.get("access_token");
  const refreshToken = params.get("refresh_token");
  if (
    canonicalPath(pathname) !== "/callback/auth" ||
    !accessToken ||
    !refreshToken
  ) {
    return;
  }

  params.set("handoff", "stored");
  for (const key of AUTH_HANDOFF_SEARCH_KEYS) {
    params.delete(key);
  }

  const sanitizedSearch = params.toString();
  window.history.replaceState(
    window.history.state,
    "",
    `${pathname}${sanitizedSearch ? `?${sanitizedSearch}` : ""}${hash}`,
  );

  try {
    storeDesktopAuthHandoff(
      accessToken,
      refreshToken,
      now,
      params.get("desktop_state") ?? undefined,
    );
  } catch {}
}

export function storeDesktopAuthHandoff(
  accessToken: string,
  refreshToken: string,
  now = Date.now(),
  desktopState?: string,
) {
  if (typeof window === "undefined")
    throw new Error("Desktop handoff requires browser storage");
  window.sessionStorage.setItem(
    AUTH_HANDOFF_STORAGE_KEY,
    JSON.stringify({ accessToken, refreshToken, storedAt: now, desktopState }),
  );
}

export function consumeDesktopAuthHandoff(
  now = Date.now(),
  desktopState?: string,
) {
  if (typeof window === "undefined") {
    return null;
  }

  try {
    const stored = window.sessionStorage.getItem(AUTH_HANDOFF_STORAGE_KEY);
    if (!stored) {
      return null;
    }

    window.sessionStorage.removeItem(AUTH_HANDOFF_STORAGE_KEY);
    const parsed = JSON.parse(stored) as unknown;
    if (
      typeof parsed === "object" &&
      parsed !== null &&
      "accessToken" in parsed &&
      "refreshToken" in parsed &&
      "storedAt" in parsed &&
      typeof parsed.accessToken === "string" &&
      typeof parsed.refreshToken === "string" &&
      typeof parsed.storedAt === "number"
    ) {
      if (Reflect.get(parsed, "desktopState") !== desktopState) return null;
      const age = now - parsed.storedAt;
      if (age < 0 || age > AUTH_HANDOFF_MAX_AGE_MS) {
        return null;
      }

      return {
        accessToken: parsed.accessToken,
        refreshToken: parsed.refreshToken,
      };
    }
  } catch {
    return null;
  }

  return null;
}

// Admin pages load no third-party tags.
export function isAdminPathname(pathname: string) {
  return canonicalPath(pathname).startsWith("/admin");
}

// The router matches paths percent-decoded (each valid escape, even next to
// a malformed one; %2F stays data), case-insensitively, with repeated slashes
// collapsed and without trailing slashes, so /RESET-PASSWORD/ or
// //reset-password/ render the reset page. Compare the same way, or such an
// address would count as public.
function canonicalPath(pathname: string) {
  const path = decodePath(pathname)
    .toLowerCase()
    .replace(/\/{2,}/g, "/");
  return path.length > 1 ? path.replace(/\/+$/, "") : path;
}

function decodePath(pathname: string) {
  try {
    return decodeURI(pathname);
  } catch {
    return pathname.replace(/%[0-9a-f]{2}/gi, (escape) => {
      try {
        return decodeURI(escape);
      } catch {
        return escape;
      }
    });
  }
}

function hasSearchKey(search: SearchValue, key: string) {
  if (!search) {
    return false;
  }
  if (typeof search === "string") {
    return new URLSearchParams(search).has(key);
  }
  if (search instanceof URLSearchParams) {
    return search.has(key);
  }
  return key in search;
}
