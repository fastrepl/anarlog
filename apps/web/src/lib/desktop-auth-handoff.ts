import type { DesktopScheme } from "@/functions/desktop-flow";
import type { AuthSignInMethod } from "@/lib/auth-last-sign-in-method";

import { useMountEffect } from "../hooks/useMountEffect.ts";
import { storeDesktopAuthHandoff } from "./auth-route-privacy.ts";
import {
  DOWNLOAD_ATTRIBUTION_KEYS,
  type DownloadAttribution,
  forgetDownloadAttribution,
} from "./download-attribution.ts";

const autoOpenAttempts = new WeakMap<Document, Set<string>>();

export type DesktopHandoff =
  | { status: "connecting" }
  | { status: "ready"; deeplink: string }
  | { status: "failed" };

export function nextDesktopHandoff(
  state: DesktopHandoff,
  deeplink: string | null,
): DesktopHandoff {
  switch (state.status) {
    case "connecting":
      return deeplink ? { status: "ready", deeplink } : { status: "failed" };
    case "ready":
    case "failed":
      return state;
  }
}

export function resolveDesktopAuthCallbackMethod(
  requestedMethod: AuthSignInMethod | undefined,
  rememberedMethod: AuthSignInMethod | null,
) {
  return requestedMethod ?? rememberedMethod ?? undefined;
}

export function buildDesktopAuthCodeDeeplink(
  scheme: DesktopScheme,
  code: string,
  method?: AuthSignInMethod,
  desktopState?: string,
  country?: string | null,
  attribution?: DownloadAttribution | null,
) {
  const params = new URLSearchParams({ code });
  if (method) params.set("method", method);
  if (desktopState) params.set("state", desktopState);
  if (country) params.set("country", country);
  for (const [key, value] of Object.entries(attribution ?? {})) {
    if (value) params.set(key, value);
  }
  return `${scheme}://auth/callback?${params.toString()}`;
}

export function buildDesktopAuthDeeplink(
  scheme: DesktopScheme,
  accessToken: string | undefined,
  refreshToken: string | undefined,
  method?: AuthSignInMethod,
  desktopState?: string,
  country?: string | null,
) {
  if (!accessToken || !refreshToken) {
    return null;
  }

  const params = new URLSearchParams({
    access_token: accessToken,
    refresh_token: refreshToken,
  });
  if (method) {
    params.set("method", method);
  }
  if (desktopState) params.set("state", desktopState);
  if (country) params.set("country", country);
  return `${scheme}://auth/callback?${params.toString()}`;
}

export function buildDesktopAuthCallbackPath(
  accessToken: string,
  refreshToken: string,
  scheme?: DesktopScheme,
  method?: AuthSignInMethod,
  desktopState?: string,
  codeChallenge?: string,
) {
  storeDesktopAuthHandoff(accessToken, refreshToken, Date.now(), desktopState);
  const params = new URLSearchParams({
    flow: "desktop",
    handoff: "stored",
  });
  if (scheme) {
    params.set("scheme", scheme);
  }
  if (method) {
    params.set("method", method);
  }
  if (desktopState) params.set("desktop_state", desktopState);
  if (codeChallenge) params.set("code_challenge", codeChallenge);
  return `/callback/auth?${params.toString()}`;
}

export function attemptDesktopAppOpen(
  deeplink: string,
  documentRef: Document = document,
) {
  const link = documentRef.createElement("a");
  link.href = deeplink;
  link.rel = "noreferrer";
  link.hidden = true;
  link.tabIndex = -1;
  documentRef.body.append(link);
  link.click();
  link.remove();
}

export function useDesktopAppAutoOpen(deeplink: string) {
  useMountEffect(() => {
    const attempts = autoOpenAttempts.get(document) ?? new Set<string>();
    autoOpenAttempts.set(document, attempts);

    if (attempts.has(deeplink)) {
      return;
    }

    attempts.add(deeplink);
    attemptDesktopAppOpen(deeplink);
    const params = new URL(deeplink).searchParams;
    if (DOWNLOAD_ATTRIBUTION_KEYS.some((key) => params.has(key))) {
      forgetDownloadAttribution();
    }
  });
}

export function getDesktopAppOpenLinkProps(deeplink: string) {
  return {
    href: deeplink,
    rel: "noreferrer",
  } as const;
}
