import {
  DEFAULT_DESKTOP_SCHEME,
  desktopSchemeSchema,
  desktopAuthStateSchema,
  desktopCodeChallengeSchema,
  type DesktopScheme,
} from "../functions/desktop-flow.ts";
import { sanitizeInternalReturnPath } from "./auth-redirect.ts";

export type AuthFlowContext = {
  flow: "desktop" | "web";
  scheme?: DesktopScheme;
  desktop_state?: string;
  code_challenge?: string;
  redirect?: string;
};

export function shouldReuseBrowserSession(search: {
  provider?: string;
  view?: string;
  account?: string;
}) {
  return (
    search.provider === undefined &&
    search.view === undefined &&
    search.account === undefined
  );
}

export function resolveAuthFlowContext({
  flow,
  scheme,
  desktop_state,
  code_challenge,
  redirect,
  redirectTo,
}: {
  flow?: "desktop" | "web";
  scheme?: DesktopScheme;
  desktop_state?: string;
  code_challenge?: string;
  redirect?: string;
  redirectTo?: string;
}): AuthFlowContext {
  const redirectContext = parseAuthCallbackUrl(redirectTo);
  const resolvedFlow = flow ?? redirectContext?.flow ?? "web";
  const resolvedScheme =
    scheme ??
    redirectContext?.scheme ??
    (resolvedFlow === "desktop" ? DEFAULT_DESKTOP_SCHEME : undefined);
  const resolvedRedirect = redirect ?? redirectContext?.redirect;
  const resolvedCodeChallenge =
    code_challenge ?? redirectContext?.code_challenge;

  return {
    flow: resolvedFlow,
    ...((desktop_state ?? redirectContext?.desktop_state)
      ? { desktop_state: desktop_state ?? redirectContext?.desktop_state }
      : {}),
    ...(resolvedCodeChallenge ? { code_challenge: resolvedCodeChallenge } : {}),
    ...(resolvedScheme ? { scheme: resolvedScheme } : {}),
    ...(resolvedRedirect
      ? { redirect: sanitizeInternalReturnPath(resolvedRedirect) }
      : {}),
  };
}

export function toAuthFlowSearch(context: AuthFlowContext) {
  if (context.flow === "desktop") {
    return {
      flow: "desktop" as const,
      scheme: context.scheme ?? DEFAULT_DESKTOP_SCHEME,
      ...(context.desktop_state
        ? { desktop_state: context.desktop_state }
        : {}),
      ...(context.code_challenge
        ? { code_challenge: context.code_challenge }
        : {}),
      redirect: context.redirect,
    };
  }

  return {
    flow: "web" as const,
    scheme: context.scheme,
    ...(context.desktop_state ? { desktop_state: context.desktop_state } : {}),
    ...(context.code_challenge
      ? { code_challenge: context.code_challenge }
      : {}),
    redirect: context.redirect,
  };
}

function parseAuthCallbackUrl(
  value: string | undefined,
): AuthFlowContext | null {
  if (!value) {
    return null;
  }

  try {
    const url = new URL(value);
    if (
      (url.protocol !== "https:" && url.protocol !== "http:") ||
      canonicalPath(url.pathname) !== "/callback/auth"
    ) {
      return null;
    }

    const parsedFlow = url.searchParams.get("flow");
    const flow = parsedFlow === "desktop" ? "desktop" : "web";
    const parsedScheme = desktopSchemeSchema.safeParse(
      url.searchParams.get("scheme"),
    );
    const redirect = url.searchParams.get("redirect") ?? undefined;
    const state = desktopAuthStateSchema.safeParse(
      url.searchParams.get("desktop_state"),
    );
    const codeChallenge = desktopCodeChallengeSchema.safeParse(
      url.searchParams.get("code_challenge"),
    );

    return {
      flow,
      ...(state.success ? { desktop_state: state.data } : {}),
      ...(codeChallenge.success ? { code_challenge: codeChallenge.data } : {}),
      ...(parsedScheme.success ? { scheme: parsedScheme.data } : {}),
      ...(redirect ? { redirect } : {}),
    };
  } catch {
    return null;
  }
}

function canonicalPath(pathname: string) {
  return pathname.length > 1 ? pathname.replace(/\/+$/, "") : pathname;
}
