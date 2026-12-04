import type { Session, SupabaseClient } from "@supabase/supabase-js";
import { createServerFn } from "@tanstack/react-start";
import { z } from "zod";

import { getRequestAppOrigin } from "@/functions/app-origin";
import { rememberLastSignInMethod } from "@/functions/auth-last-used";
import { mintDesktopSessionForAuthenticatedUser } from "@/functions/auth-session";
import {
  desktopAuthStateSchema,
  desktopCodeChallengeSchema,
  desktopSchemeSchema,
} from "@/functions/desktop-flow";
import { ensureNewAccountTrial } from "@/functions/new-account-trial";
import {
  isConfirmedNewAccount,
  type NewAccountAuthMethod,
  shouldOfferNewAccountTrialCheckoutFallback,
} from "@/functions/new-account-trial-policy";
import {
  oauthProviderQueryParams,
  oauthProviderScopes,
} from "@/functions/oauth-provider";
import { claimPendingReferral } from "@/functions/referrals";
import {
  mapSsoAuthError,
  normalizeSsoDomain,
  sessionUsesSso,
  SSO_REQUIRED_MESSAGE,
} from "@/functions/sso-domain";
import {
  getSupabaseAdminClient,
  getSupabaseDesktopFlowClient,
  getSupabaseServerClient,
} from "@/functions/supabase";
import {
  authSignInMethods,
  resolveSignInMethod,
  shouldRememberOtpSignIn,
  type AuthSignInMethod,
} from "@/lib/auth-last-sign-in-method";
import { sanitizeInternalReturnPath } from "@/lib/auth-redirect";
import { captureOperationalError } from "@/lib/error-reporting";
import {
  clearServerAnalyticsIdentity,
  identifyServerUserFromRequest,
} from "@/lib/server-analytics";

const shared = z.object({
  flow: z.enum(["desktop", "web"]).default("desktop"),
  scheme: desktopSchemeSchema.optional(),
  desktop_state: desktopAuthStateSchema.optional(),
  code_challenge: desktopCodeChallengeSchema.optional(),
  redirect: z.string().optional(),
});

const captchaTokenOptions = (captchaToken: string | undefined) =>
  captchaToken ? { captchaToken } : {};

type Flow = z.infer<typeof shared>["flow"];

type FlowTokenResult =
  | { ok: true; access_token: string; refresh_token: string }
  | { ok: false; error: string };

const authSignInMethodSchema = z.enum(authSignInMethods);

function rememberSessionSignInMethod(
  session: Session,
  attemptedMethod?: AuthSignInMethod,
) {
  const method = resolveSignInMethod({
    attemptedMethod,
    provider: session.user.app_metadata.provider,
    usesSso: sessionUsesSso(session),
  });
  if (method) {
    rememberLastSignInMethod(method);
  }
}

async function rejectIfEmailRequiresSso(
  supabase: SupabaseClient,
  email: string,
): Promise<{ error: true; message: string } | null> {
  const { data, error } = await supabase.rpc("email_requires_sso", {
    p_email: email,
  });
  if (error || data !== true) {
    return null;
  }
  return { error: true, message: SSO_REQUIRED_MESSAGE };
}

async function prepareNewAccountTrial(
  flow: Flow,
  supabase: SupabaseClient,
  session: Session,
  method: NewAccountAuthMethod,
) {
  if (!isConfirmedNewAccount(session.user, method)) {
    return { createdAccount: false, needsTrialCheckout: false, session };
  }

  let result: Awaited<ReturnType<typeof ensureNewAccountTrial>>;
  try {
    await claimPendingReferral(supabase);
    if (flow === "desktop") {
      return { createdAccount: true, needsTrialCheckout: false, session };
    }
    result = await ensureNewAccountTrial(session.access_token);
  } catch (error) {
    captureOperationalError(error, {
      operation: "new_account_trial_start",
      context: {
        flow,
        method,
        user_id: session.user.id,
      },
    });
    return {
      createdAccount: true,
      needsTrialCheckout: shouldOfferNewAccountTrialCheckoutFallback({
        flow,
        method,
        user: session.user,
      }),
      session,
    };
  }

  if (flow !== "web" || result !== "started") {
    return { createdAccount: true, needsTrialCheckout: false, session };
  }

  const { data, error } = await supabase.auth.refreshSession({
    refresh_token: session.refresh_token,
  });
  if (error || !data.session) {
    captureOperationalError(
      error ?? new Error("New account trial session refresh failed"),
      {
        operation: "new_account_trial_session_refresh",
        context: {
          flow,
          method,
          user_id: session.user.id,
        },
      },
    );
    return { createdAccount: true, needsTrialCheckout: false, session };
  }

  return {
    createdAccount: true,
    needsTrialCheckout: false,
    session: data.session,
  };
}

function buildAuthCallbackParams(
  data: {
    flow: Flow;
    scheme?: string;
    desktop_state?: string;
    code_challenge?: string;
    redirect?: string;
  },
  method?: AuthSignInMethod,
) {
  const params = new URLSearchParams({ flow: data.flow });
  if (data.scheme) params.set("scheme", data.scheme);
  if (data.desktop_state) params.set("desktop_state", data.desktop_state);
  if (data.code_challenge) params.set("code_challenge", data.code_challenge);
  if (data.redirect) {
    params.set("redirect", sanitizeInternalReturnPath(data.redirect));
  }
  if (method) params.set("method", method);
  return params;
}

const buildAuthCallbackUrl = (params: URLSearchParams) =>
  `${getRequestAppOrigin()}/callback/auth?${params.toString()}`;

function tokenSuccess(session: {
  access_token: string;
  refresh_token: string;
}): FlowTokenResult {
  return {
    ok: true,
    access_token: session.access_token,
    refresh_token: session.refresh_token,
  };
}

function tokenError(error: string): FlowTokenResult {
  return { ok: false, error };
}

async function resolveTokensForFlow({
  flow,
  session,
  email,
}: {
  flow: Flow;
  session: Session;
  email?: string;
}): Promise<FlowTokenResult> {
  if (flow === "web") {
    return tokenSuccess(session);
  }

  // Desktop normally mints a magic-link session. That is not an SSO method, so
  // hand the current tokens through when this sign-in already satisfied SSO.
  if (sessionUsesSso(session)) {
    return tokenSuccess(session);
  }

  const resolvedEmail = email ?? session.user.email;
  if (!resolvedEmail) {
    return tokenError("No email returned");
  }

  const desktopSession = await mintDesktopSessionFromEmail(resolvedEmail);
  if (!desktopSession) {
    return tokenError("Failed to create desktop session");
  }

  return tokenSuccess(desktopSession);
}

function toSuccessTokenResponse(result: FlowTokenResult, userId?: string) {
  if (!result.ok) {
    return { success: false as const, error: result.error };
  }
  return {
    success: true as const,
    access_token: result.access_token,
    refresh_token: result.refresh_token,
    userId,
  };
}

function toMutationTokenResponse(result: FlowTokenResult, userId?: string) {
  if (!result.ok) {
    return { error: true as const, message: result.error };
  }
  return {
    success: true as const,
    access_token: result.access_token,
    refresh_token: result.refresh_token,
    userId,
  };
}

async function mintDesktopSessionFromEmail(email: string) {
  try {
    const admin = getSupabaseAdminClient();
    const { data: linkData, error: linkError } =
      await admin.auth.admin.generateLink({
        type: "magiclink",
        email,
      });

    if (linkError || !linkData.properties?.hashed_token) {
      captureOperationalError(
        new Error("Desktop auth link generation failed"),
        {
          operation: "desktop_auth_link_generate",
        },
      );
      return null;
    }

    const supabase = getSupabaseDesktopFlowClient();
    const { data: authData, error } = await supabase.auth.verifyOtp({
      token_hash: linkData.properties.hashed_token,
      type: "email",
    });

    if (error || !authData.session) {
      captureOperationalError(new Error("Desktop auth verification failed"), {
        operation: "desktop_auth_otp_verify",
      });
      return null;
    }

    return {
      access_token: authData.session.access_token,
      refresh_token: authData.session.refresh_token,
    };
  } catch {
    captureOperationalError(new Error("Desktop auth session mint failed"), {
      operation: "desktop_auth_session_mint",
    });
    return null;
  }
}

export const doAuth = createServerFn({ method: "POST" })
  .validator(
    shared.extend({
      provider: z.enum(["apple", "azure", "google", "github"]),
    }),
  )
  .handler(async ({ data }) => {
    const supabase = getSupabaseServerClient();
    const params = buildAuthCallbackParams(data, data.provider);

    const { data: authData, error } = await supabase.auth.signInWithOAuth({
      provider: data.provider,
      options: {
        redirectTo: buildAuthCallbackUrl(params),
        queryParams: oauthProviderQueryParams(data.provider),
        scopes: oauthProviderScopes(data.provider),
      },
    });

    if (error) {
      return { error: true, message: error.message };
    }

    return { success: true, url: authData.url };
  });

export const doSsoAuth = createServerFn({ method: "POST" })
  .validator(
    shared.extend({
      domain: z.string().trim().min(1).max(320),
    }),
  )
  .handler(async ({ data }) => {
    const domain = normalizeSsoDomain(data.domain);
    if (!domain) {
      return {
        error: true,
        message: "Enter a company domain or work email.",
      };
    }

    const supabase = getSupabaseServerClient();
    const params = buildAuthCallbackParams(data, "sso");

    const { data: authData, error } = await supabase.auth.signInWithSSO({
      domain,
      options: {
        redirectTo: buildAuthCallbackUrl(params),
      },
    });

    if (error) {
      return { error: true, message: mapSsoAuthError(error.message) };
    }

    return { success: true, url: authData.url };
  });

export const doMagicLinkAuth = createServerFn({ method: "POST" })
  .validator(
    shared.extend({
      email: z.string().email(),
      captchaToken: z.string().min(1).max(4096).optional(),
    }),
  )
  .handler(async ({ data }) => {
    const supabase = getSupabaseServerClient();
    const blocked = await rejectIfEmailRequiresSso(supabase, data.email);
    if (blocked) {
      return blocked;
    }
    const params = buildAuthCallbackParams(data, "email");

    const { error } = await supabase.auth.signInWithOtp({
      email: data.email,
      options: {
        ...captchaTokenOptions(data.captchaToken),
        emailRedirectTo: buildAuthCallbackUrl(params),
      },
    });

    if (error) {
      return { error: true, message: error.message };
    }

    return { success: true };
  });

export const fetchUser = createServerFn({ method: "GET" }).handler(async () => {
  const supabase = getSupabaseServerClient();
  const { data, error: _error } = await supabase.auth.getUser();

  if (!data.user?.email) {
    return null;
  }

  return {
    id: data.user.id,
    email: data.user.email,
  };
});

export const signOutFn = createServerFn({ method: "POST" }).handler(
  async () => {
    const supabase = getSupabaseServerClient();
    const { error } = await supabase.auth.signOut({ scope: "local" });

    if (error) {
      return { success: false, message: error.message };
    }

    clearServerAnalyticsIdentity();
    return { success: true };
  },
);

export const signOutEverywhereFn = createServerFn({ method: "POST" }).handler(
  async () => {
    const supabase = getSupabaseServerClient();
    const { error } = await supabase.auth.signOut({ scope: "global" });

    if (error) {
      return { success: false, message: error.message };
    }

    clearServerAnalyticsIdentity();
    return { success: true };
  },
);

export const exchangeOAuthCode = createServerFn({ method: "POST" })
  .validator(
    z.object({
      code: z.string(),
      flow: z.enum(["desktop", "web"]).default("web"),
      type: z
        .enum([
          "email",
          "recovery",
          "magiclink",
          "signup",
          "invite",
          "email_change",
        ])
        .optional(),
      method: authSignInMethodSchema.optional(),
    }),
  )
  .handler(async ({ data }) => {
    const supabase = getSupabaseServerClient();
    const { data: authData, error } =
      await supabase.auth.exchangeCodeForSession(data.code);

    if (error || !authData.session) {
      return {
        success: false,
        error: mapSsoAuthError(error?.message || "Unknown error"),
      };
    }

    await identifyServerUserFromRequest(authData.session.user.id, {
      method: "oauth",
      flow: data.flow,
    });
    const trial = await prepareNewAccountTrial(
      data.flow,
      supabase,
      authData.session,
      "oauth",
    );
    const tokens = await resolveTokensForFlow({
      flow: data.flow,
      session: trial.session,
    });
    const response = toSuccessTokenResponse(tokens, authData.session.user.id);
    if (!response.success) {
      return response;
    }
    if (!data.type || shouldRememberOtpSignIn(data.type)) {
      rememberSessionSignInMethod(authData.session, data.method);
    }
    return {
      ...response,
      newAccount: trial.needsTrialCheckout,
      createdAccount: trial.createdAccount,
    };
  });

export const doPasswordSignUp = createServerFn({ method: "POST" })
  .validator(
    shared.extend({
      name: z.string().trim().min(1).max(100),
      email: z.string().email(),
      password: z.string().min(6),
      captchaToken: z.string().min(1).max(4096).optional(),
    }),
  )
  .handler(async ({ data }) => {
    const supabase = getSupabaseServerClient();
    const blocked = await rejectIfEmailRequiresSso(supabase, data.email);
    if (blocked) {
      return blocked;
    }
    const params = buildAuthCallbackParams(data, "email");

    const { data: authData, error } = await supabase.auth.signUp({
      email: data.email,
      password: data.password,
      options: {
        ...captchaTokenOptions(data.captchaToken),
        data: {
          full_name: data.name,
          name: data.name,
        },
        emailRedirectTo: buildAuthCallbackUrl(params),
      },
    });

    if (error) {
      return { error: true, message: error.message };
    }

    if (authData.session) {
      const trial = await prepareNewAccountTrial(
        data.flow,
        supabase,
        authData.session,
        "password-signup",
      );
      const tokens = await resolveTokensForFlow({
        flow: data.flow,
        session: trial.session,
        email: data.email,
      });
      const response = toMutationTokenResponse(
        tokens,
        authData.session.user.id,
      );
      if (!response.success) {
        return response;
      }
      rememberSessionSignInMethod(authData.session, "email");
      return {
        ...response,
        newAccount: trial.needsTrialCheckout,
        createdAccount: trial.createdAccount,
      };
    }

    return {
      success: true,
      needsConfirmation: true,
      userId: authData.user?.id,
    };
  });

export const doPasswordSignIn = createServerFn({ method: "POST" })
  .validator(
    shared.extend({
      email: z.string().email(),
      password: z.string().min(1),
      captchaToken: z.string().min(1).max(4096).optional(),
    }),
  )
  .handler(async ({ data }) => {
    const supabase = getSupabaseServerClient();
    const blocked = await rejectIfEmailRequiresSso(supabase, data.email);
    if (blocked) {
      return blocked;
    }

    const { data: authData, error } = await supabase.auth.signInWithPassword({
      email: data.email,
      password: data.password,
      options: captchaTokenOptions(data.captchaToken),
    });

    if (error) {
      return { error: true, message: error.message };
    }

    if (!authData.session) {
      return { error: true, message: "No session returned" };
    }

    const tokens = await resolveTokensForFlow({
      flow: data.flow,
      session: authData.session,
      email: data.email,
    });
    const response = toMutationTokenResponse(tokens, authData.session.user.id);
    if (response.success) {
      rememberSessionSignInMethod(authData.session, "email");
    }
    return response;
  });

export const exchangeOtpToken = createServerFn({ method: "POST" })
  .validator(
    z.object({
      token_hash: z.string(),
      type: z.enum([
        "email",
        "recovery",
        "magiclink",
        "signup",
        "invite",
        "email_change",
      ]),
      flow: z.enum(["desktop", "web"]).default("web"),
    }),
  )
  .handler(async ({ data }) => {
    const supabase = getSupabaseServerClient();
    const { data: authData, error } = await supabase.auth.verifyOtp({
      token_hash: data.token_hash,
      type: data.type,
    });

    // Secure email change: the first of the two confirmations is accepted
    // without a session; only the second one completes the change.
    if (!error && !authData.session && data.type === "email_change") {
      return {
        success: false,
        pendingEmailChange: true,
        error: "Waiting for the confirmation from your other email address.",
      };
    }

    if (error || !authData.session) {
      return {
        success: false,
        error: mapSsoAuthError(error?.message || "Unknown error"),
      };
    }

    const trial = await prepareNewAccountTrial(
      data.flow,
      supabase,
      authData.session,
      data.type,
    );

    const shouldMintDesktopSession =
      data.flow === "desktop" &&
      data.type !== "recovery" &&
      data.type !== "email_change";
    const flow: Flow = shouldMintDesktopSession ? "desktop" : "web";
    const tokens = await resolveTokensForFlow({
      flow,
      session: trial.session,
    });
    const response = toSuccessTokenResponse(tokens, authData.session.user.id);
    if (!response.success) {
      return response;
    }
    if (shouldRememberOtpSignIn(data.type)) {
      rememberSessionSignInMethod(authData.session, "email");
    }
    return {
      ...response,
      newAccount: trial.needsTrialCheckout,
      createdAccount: trial.createdAccount,
    };
  });

export const createDesktopSession = createServerFn({ method: "POST" }).handler(
  async () => {
    const supabase = getSupabaseServerClient();
    const { data: sessionData } = await supabase.auth.getSession();
    if (sessionData.session && sessionUsesSso(sessionData.session)) {
      return {
        access_token: sessionData.session.access_token,
        refresh_token: sessionData.session.refresh_token,
      };
    }
    return mintDesktopSessionForAuthenticatedUser({
      getUser: () => supabase.auth.getUser(),
      mintSession: mintDesktopSessionFromEmail,
    });
  },
);

export const doPasswordResetRequest = createServerFn({ method: "POST" })
  .validator(
    z.object({
      email: z.string().email(),
      flow: z.enum(["desktop", "web"]).default("web"),
      scheme: desktopSchemeSchema.optional(),
      desktop_state: desktopAuthStateSchema.optional(),
      code_challenge: desktopCodeChallengeSchema.optional(),
      redirect: z.string().optional(),
      captchaToken: z.string().min(1).max(4096).optional(),
    }),
  )
  .handler(async ({ data }) => {
    const supabase = getSupabaseServerClient();
    const blocked = await rejectIfEmailRequiresSso(supabase, data.email);
    if (blocked) {
      return blocked;
    }
    const params = buildAuthCallbackParams(data);
    params.set("type", "recovery");

    const { error } = await supabase.auth.resetPasswordForEmail(data.email, {
      ...captchaTokenOptions(data.captchaToken),
      redirectTo: buildAuthCallbackUrl(params),
    });

    if (error) {
      return { error: true, message: error.message };
    }

    return { success: true };
  });

export const doUpdatePassword = createServerFn({ method: "POST" })
  .validator(
    z.object({
      password: z.string().min(6),
      flow: z.enum(["desktop", "web"]).default("web"),
    }),
  )
  .handler(async ({ data }) => {
    const supabase = getSupabaseServerClient();

    const { data: authData, error } = await supabase.auth.updateUser({
      password: data.password,
    });

    if (error) {
      return { error: true, message: error.message };
    }

    if (data.flow === "desktop" && authData.user.email) {
      const session = await mintDesktopSessionFromEmail(authData.user.email);
      if (session) {
        return {
          success: true,
          access_token: session.access_token,
          refresh_token: session.refresh_token,
        };
      }
    }

    return { success: true };
  });

export const updateUserEmail = createServerFn({ method: "POST" })
  .validator(z.object({ email: z.email() }))
  .handler(async ({ data }) => {
    const supabase = getSupabaseServerClient();

    const { data: userData, error: userError } = await supabase.auth.getUser();
    if (userError || !userData.user) {
      return { success: false, error: "Not authenticated" };
    }

    const { error } = await supabase.auth.updateUser({
      email: data.email,
    });

    if (error) {
      return { success: false, error: error.message };
    }

    return {
      success: true,
      message:
        "A confirmation email has been sent to your new email address. Please check your inbox and click the link to confirm the change.",
    };
  });
