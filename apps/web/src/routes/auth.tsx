import { useMutation } from "@tanstack/react-query";
import { createFileRoute, Link, redirect } from "@tanstack/react-router";
import { useRef, useState, type ReactNode } from "react";

import { ArrowLeft, Buildings, Envelope } from "@anlg/ui/components/icons";
import { cn } from "@anlg/utils";

import {
  AuthShell,
  authInputClassName,
  authNoticeClassName,
  authPrimaryButtonClassName,
  authSecondaryButtonClassName,
} from "@/components/auth-shell";
import { isTurnstileEnabled, Turnstile } from "@/components/turnstile";
import {
  createDesktopSession,
  doAuth,
  doMagicLinkAuth,
  doPasswordSignIn,
  doPasswordSignUp,
  doSsoAuth,
  fetchUser,
} from "@/functions/auth";
import { fetchLastSignInMethod } from "@/functions/auth-last-used";
import { authSearchSchema } from "@/functions/auth-search";
import {
  DEFAULT_DESKTOP_SCHEME,
  type DesktopScheme,
} from "@/functions/desktop-flow";
import { useMountEffect } from "@/hooks/useMountEffect";
import {
  resolveAuthFlowContext,
  shouldReuseBrowserSession,
  toAuthFlowSearch,
} from "@/lib/auth-flow-context";
import type { AuthSignInMethod } from "@/lib/auth-last-sign-in-method";
import {
  buildPostAuthDestination,
  sanitizeInternalReturnPath,
} from "@/lib/auth-redirect";
import {
  buildDesktopAuthCallbackPath,
  resolveDesktopAuthCallbackMethod,
} from "@/lib/desktop-auth-handoff";
import { capturePrivateRouteEvent } from "@/lib/private-route-analytics";
import { rememberAuthFlowContext } from "@/lib/root-auth-callback";

export const Route = createFileRoute("/auth")({
  ssr: false,
  validateSearch: authSearchSchema,
  component: Component,
  head: () => ({
    meta: [{ name: "robots", content: "noindex, nofollow" }],
  }),
  beforeLoad: async ({ search }) => {
    rememberAuthFlowContext(resolveAuthFlowContext(search));
    const [user, lastSignInMethod] = await Promise.all([
      shouldReuseBrowserSession(search) ? fetchUser() : null,
      fetchLastSignInMethod(),
    ]);

    if (user && search.flow === "web") {
      throw redirect({
        href: sanitizeInternalReturnPath(search.redirect),
      } as any);
    }

    return { existingUser: user, lastSignInMethod };
  },
});

type AuthView = "main" | "email" | "sso";
type OAuthProvider = "apple" | "azure" | "github" | "google";

const oauthProviderIcons: Record<OAuthProvider, string> = {
  apple: "/icons/auth/apple.svg",
  azure: "/icons/auth/microsoft.svg",
  github: "/icons/auth/github.svg",
  google: "/icons/auth/google.svg",
};

function getOAuthProviderName(provider: OAuthProvider) {
  return provider === "azure"
    ? "Microsoft"
    : provider.charAt(0).toUpperCase() + provider.slice(1);
}

function Component() {
  const {
    flow,
    scheme,
    desktop_state,
    code_challenge,
    redirect,
    provider,
    view: initialView,
  } = Route.useSearch();
  const { existingUser, lastSignInMethod } = Route.useRouteContext();
  const [view, setView] = useState<AuthView>(initialView ?? "main");
  const autoStartOAuth = flow === "desktop" && provider !== undefined;

  useMountEffect(() => {
    capturePrivateRouteEvent("auth_page_viewed", {
      flow,
      provider,
      view: initialView ?? "main",
    });
  });

  if (existingUser && flow === "desktop") {
    return (
      <AuthShell
        title={`Continue as ${existingUser.email} in Anarlog?`}
        description="This browser is already signed in. Continue only if you just started signing in from the Anarlog app."
      >
        <DesktopReauthView
          email={existingUser.email}
          scheme={scheme ?? DEFAULT_DESKTOP_SCHEME}
          desktop_state={desktop_state}
          code_challenge={code_challenge}
          callbackMethod={resolveDesktopAuthCallbackMethod(
            provider ?? initialView,
            lastSignInMethod,
          )}
          lastSignInMethod={lastSignInMethod}
        />
      </AuthShell>
    );
  }

  const showApple = !provider || provider === "apple";
  const showGoogle = !provider || provider === "google";
  const showMicrosoft = !provider || provider === "azure";
  const showGithub = !provider || provider === "github";
  const showEmail = !provider;

  return (
    <AuthShell title="Welcome to Anarlog" showEyebrow={false}>
      {view === "main" && (
        <>
          <div className="flex flex-col gap-3">
            {showGoogle && (
              <OAuthButton
                flow={flow}
                scheme={scheme}
                desktop_state={desktop_state}
                code_challenge={code_challenge}
                redirect={redirect}
                provider="google"
                autoStart={autoStartOAuth}
                isLastUsed={lastSignInMethod === "google"}
              />
            )}
            {showMicrosoft && (
              <OAuthButton
                flow={flow}
                scheme={scheme}
                desktop_state={desktop_state}
                code_challenge={code_challenge}
                redirect={redirect}
                provider="azure"
                autoStart={autoStartOAuth}
                isLastUsed={lastSignInMethod === "azure"}
              />
            )}
            {showEmail && (
              <AuthMethodButton isLastUsed={lastSignInMethod === "sso"}>
                <button
                  onClick={() => setView("sso")}
                  className={authSecondaryButtonClassName}
                >
                  <AuthProviderContent
                    icon={
                      <Buildings className="size-[18px]" aria-hidden="true" />
                    }
                  >
                    Sign in with SSO
                  </AuthProviderContent>
                </button>
              </AuthMethodButton>
            )}
            {showEmail && (
              <AuthMethodButton isLastUsed={lastSignInMethod === "email"}>
                <button
                  onClick={() => setView("email")}
                  className={authSecondaryButtonClassName}
                >
                  <AuthProviderContent
                    icon={
                      <Envelope className="size-[18px]" aria-hidden="true" />
                    }
                  >
                    Sign in with Email
                  </AuthProviderContent>
                </button>
              </AuthMethodButton>
            )}
            {showApple && (
              <OAuthButton
                flow={flow}
                scheme={scheme}
                desktop_state={desktop_state}
                code_challenge={code_challenge}
                redirect={redirect}
                provider="apple"
                autoStart={autoStartOAuth}
                isLastUsed={lastSignInMethod === "apple"}
              />
            )}
            {showGithub && (
              <OAuthButton
                flow={flow}
                scheme={scheme}
                desktop_state={desktop_state}
                code_challenge={code_challenge}
                redirect={redirect}
                provider="github"
                autoStart={autoStartOAuth}
                isLastUsed={lastSignInMethod === "github"}
              />
            )}
          </div>
          <LegalText />
        </>
      )}
      {view === "email" && (
        <EmailAuthView
          flow={flow}
          scheme={scheme}
          desktop_state={desktop_state}
          code_challenge={code_challenge}
          redirect={redirect}
          onBack={() => setView("main")}
        />
      )}
      {view === "sso" && (
        <SsoAuthView
          flow={flow}
          scheme={scheme}
          desktop_state={desktop_state}
          code_challenge={code_challenge}
          redirect={redirect}
          onBack={() => setView("main")}
        />
      )}
    </AuthShell>
  );
}

function DesktopReauthView({
  email,
  scheme,
  desktop_state,
  code_challenge,
  callbackMethod,
  lastSignInMethod,
}: {
  email: string;
  scheme: DesktopScheme;
  desktop_state?: string;
  code_challenge?: string;
  callbackMethod: AuthSignInMethod | undefined;
  lastSignInMethod: AuthSignInMethod | null;
}) {
  const continueMutation = useMutation({
    mutationFn: () => {
      capturePrivateRouteEvent("auth_started", {
        method: "desktop_reauth",
        flow: "desktop",
      });
      return createDesktopSession();
    },
    onSuccess: (result) => {
      if (result) {
        window.location.href = buildDesktopAuthCallbackPath(
          result.access_token,
          result.refresh_token,
          scheme,
          callbackMethod,
          desktop_state,
          code_challenge,
        );
      }
    },
    onError: () => {
      capturePrivateRouteEvent("auth_failed", {
        method: "desktop_reauth",
        flow: "desktop",
        failure_stage: "session_handoff",
      });
    },
  });

  const hasHandoffFailed =
    continueMutation.isError ||
    (continueMutation.isSuccess && !continueMutation.data);

  return (
    <div className="flex flex-col gap-4">
      {!hasHandoffFailed && (
        <>
          <button
            type="button"
            onClick={() => continueMutation.mutate()}
            disabled={continueMutation.isPending || continueMutation.isSuccess}
            className={authPrimaryButtonClassName}
          >
            {continueMutation.isPending || continueMutation.isSuccess
              ? "Continuing..."
              : "Continue"}
          </button>
          <Link
            to="/auth/"
            search={{
              ...toAuthFlowSearch({
                flow: "desktop",
                scheme,
                desktop_state,
                code_challenge,
              }),
              account: "switch",
            }}
            className={authSecondaryButtonClassName}
          >
            Use a different account
          </Link>
        </>
      )}
      {hasHandoffFailed && (
        <>
          <div className="text-center">
            <p className="mb-1 text-sm font-medium text-[#4f4940]">
              Signed in as {email}
            </p>
            <p className="text-sm text-[#8b8174]">
              Sign in with your provider to continue to the app
            </p>
          </div>
          <div className="flex flex-col gap-3">
            <OAuthButton
              flow="desktop"
              scheme={scheme}
              desktop_state={desktop_state}
              code_challenge={code_challenge}
              provider="apple"
              isLastUsed={lastSignInMethod === "apple"}
            />
            <OAuthButton
              flow="desktop"
              scheme={scheme}
              desktop_state={desktop_state}
              code_challenge={code_challenge}
              provider="google"
              isLastUsed={lastSignInMethod === "google"}
            />
            <OAuthButton
              flow="desktop"
              scheme={scheme}
              desktop_state={desktop_state}
              code_challenge={code_challenge}
              provider="azure"
              isLastUsed={lastSignInMethod === "azure"}
            />
            <OAuthButton
              flow="desktop"
              scheme={scheme}
              desktop_state={desktop_state}
              code_challenge={code_challenge}
              provider="github"
              isLastUsed={lastSignInMethod === "github"}
            />
            <SsoAuthView
              flow="desktop"
              scheme={scheme}
              desktop_state={desktop_state}
              code_challenge={code_challenge}
            />
          </div>
        </>
      )}
    </div>
  );
}

function LegalText() {
  return (
    <p className="mt-6 text-center text-xs leading-5 text-[#8b8174]">
      By signing up, you agree to our{" "}
      <a
        href="https://anarlog.so/terms"
        className="underline decoration-[#b9ae9f] underline-offset-2 hover:text-[#181613]"
      >
        Terms of Service
      </a>{" "}
      and{" "}
      <a
        href="https://anarlog.so/privacy"
        className="underline decoration-[#b9ae9f] underline-offset-2 hover:text-[#181613]"
      >
        Privacy Policy
      </a>
      .
    </p>
  );
}

type EmailMode = "password" | "magic-link";

function EmailAuthView({
  flow,
  scheme,
  desktop_state,
  code_challenge,
  redirect,
  onBack,
}: {
  flow: "desktop" | "web";
  scheme?: DesktopScheme;
  desktop_state?: string;
  code_challenge?: string;
  redirect?: string;
  onBack: () => void;
}) {
  const [mode, setMode] = useState<EmailMode>("password");

  return (
    <div className="flex flex-col gap-5">
      <button
        onClick={onBack}
        className="flex cursor-pointer items-center gap-1 self-start text-sm text-[#756b5d] transition-colors hover:text-[#181613]"
      >
        <ArrowLeft className="size-3.5" />
        Back
      </button>

      <div className="flex gap-1 rounded-full bg-[#f4efe6] p-1">
        <button
          onClick={() => setMode("password")}
          className={cn([
            "flex-1 cursor-pointer rounded-full py-2 text-sm font-medium transition-colors",
            mode === "password"
              ? "bg-white text-[#181613] shadow-sm"
              : "text-[#756b5d] hover:text-[#181613]",
          ])}
        >
          Password
        </button>
        <button
          onClick={() => setMode("magic-link")}
          className={cn([
            "flex-1 cursor-pointer rounded-full py-2 text-sm font-medium transition-colors",
            mode === "magic-link"
              ? "bg-white text-[#181613] shadow-sm"
              : "text-[#756b5d] hover:text-[#181613]",
          ])}
        >
          Magic link
        </button>
      </div>

      {mode === "password" && (
        <PasswordForm
          flow={flow}
          scheme={scheme}
          desktop_state={desktop_state}
          code_challenge={code_challenge}
          redirect={redirect}
        />
      )}
      {mode === "magic-link" && (
        <MagicLinkForm
          flow={flow}
          scheme={scheme}
          desktop_state={desktop_state}
          code_challenge={code_challenge}
          redirect={redirect}
        />
      )}

      <LegalText />
    </div>
  );
}

function SsoAuthView({
  flow,
  scheme,
  desktop_state,
  code_challenge,
  redirect,
  onBack,
}: {
  flow: "desktop" | "web";
  scheme?: DesktopScheme;
  desktop_state?: string;
  code_challenge?: string;
  redirect?: string;
  onBack?: () => void;
}) {
  const [domain, setDomain] = useState("");
  const ssoMutation = useMutation({
    mutationFn: () => {
      capturePrivateRouteEvent("auth_started", {
        method: "sso",
        flow,
      });
      return doSsoAuth({
        data: {
          domain,
          flow,
          scheme,
          desktop_state,
          code_challenge,
          redirect,
        },
      });
    },
    onSuccess: (result) => {
      if (result?.url) {
        window.location.href = result.url;
        return;
      }
      capturePrivateRouteEvent("auth_failed", {
        method: "sso",
        flow,
        failure_stage: "provider",
      });
    },
    onError: () => {
      capturePrivateRouteEvent("auth_failed", {
        method: "sso",
        flow,
        failure_stage: "request",
      });
    },
  });

  return (
    <div className="flex flex-col gap-5">
      {onBack ? (
        <button
          onClick={onBack}
          className="flex cursor-pointer items-center gap-1 self-start text-sm text-[#756b5d] transition-colors hover:text-[#181613]"
        >
          <ArrowLeft className="size-3.5" />
          Back
        </button>
      ) : null}
      <form
        className="flex flex-col gap-3"
        onSubmit={(event) => {
          event.preventDefault();
          if (domain.trim()) ssoMutation.mutate();
        }}
      >
        <input
          type="text"
          autoComplete="organization"
          placeholder="you@company.com"
          value={domain}
          onChange={(event) => setDomain(event.target.value)}
          className={authInputClassName}
        />
        <button
          type="submit"
          disabled={!domain.trim() || ssoMutation.isPending}
          className={authPrimaryButtonClassName}
        >
          Continue with SSO
        </button>
        {ssoMutation.data &&
        "error" in ssoMutation.data &&
        ssoMutation.data.error ? (
          <p className="text-sm text-red-700">{ssoMutation.data.message}</p>
        ) : null}
      </form>
      {onBack ? <LegalText /> : null}
    </div>
  );
}

function PasswordForm({
  flow,
  scheme,
  desktop_state,
  code_challenge,
  redirect,
}: {
  flow: "desktop" | "web";
  scheme?: DesktopScheme;
  desktop_state?: string;
  code_challenge?: string;
  redirect?: string;
}) {
  const [name, setName] = useState("");
  const [email, setEmail] = useState("");
  const [password, setPassword] = useState("");
  const [confirmPassword, setConfirmPassword] = useState("");
  const [isSignUp, setIsSignUp] = useState(false);
  const [errorMessage, setErrorMessage] = useState("");
  const [submitted, setSubmitted] = useState(false);
  const [captchaToken, setCaptchaToken] = useState<string>();
  const [captchaWidgetKey, setCaptchaWidgetKey] = useState(0);

  const signInMutation = useMutation({
    mutationFn: (captchaToken: string | undefined) => {
      capturePrivateRouteEvent("auth_started", {
        method: "password",
        action: "sign_in",
        flow,
      });
      return doPasswordSignIn({
        data: {
          email,
          password,
          flow,
          scheme,
          desktop_state,
          code_challenge,
          redirect,
          ...(captchaToken ? { captchaToken } : {}),
        },
      });
    },
    onSuccess: (result) => {
      if (result && "error" in result && result.error) {
        capturePrivateRouteEvent("auth_failed", {
          method: "password",
          action: "sign_in",
          flow,
          failure_stage: "provider",
        });
        setErrorMessage(
          (result as { error: boolean; message: string }).message,
        );
        return;
      }
      if (
        result &&
        "success" in result &&
        result.success &&
        "access_token" in result
      ) {
        capturePrivateRouteEvent("auth_completed", {
          method: "password",
          action: "sign_in",
          flow,
          new_account:
            "createdAccount" in result && result.createdAccount === true,
        });
        handlePasswordSuccess(
          result.access_token as string,
          result.refresh_token as string,
          flow,
          scheme,
          desktop_state,
          code_challenge,
          redirect,
          false,
        );
      }
    },
    onError: () => {
      capturePrivateRouteEvent("auth_failed", {
        method: "password",
        action: "sign_in",
        flow,
        failure_stage: "request",
      });
    },
  });

  const signUpMutation = useMutation({
    mutationFn: (captchaToken: string | undefined) => {
      capturePrivateRouteEvent("auth_started", {
        method: "password",
        action: "sign_up",
        flow,
      });
      return doPasswordSignUp({
        data: {
          name,
          email,
          password,
          flow,
          scheme,
          desktop_state,
          code_challenge,
          redirect,
          ...(captchaToken ? { captchaToken } : {}),
        },
      });
    },
    onSuccess: (result) => {
      if (result && "error" in result && result.error) {
        capturePrivateRouteEvent("auth_failed", {
          method: "password",
          action: "sign_up",
          flow,
          failure_stage: "provider",
        });
        setErrorMessage(
          (result as { error: boolean; message: string }).message,
        );
        return;
      }
      if (result && "success" in result && result.success) {
        if ("needsConfirmation" in result && result.needsConfirmation) {
          capturePrivateRouteEvent("auth_confirmation_sent", {
            method: "password",
            action: "sign_up",
            flow,
          });
          setSubmitted(true);
          return;
        }
        if ("access_token" in result) {
          capturePrivateRouteEvent("auth_completed", {
            method: "password",
            action: "sign_up",
            flow,
            new_account:
              "createdAccount" in result && result.createdAccount === true,
          });
          handlePasswordSuccess(
            result.access_token as string,
            result.refresh_token as string,
            flow,
            scheme,
            desktop_state,
            code_challenge,
            redirect,
            "newAccount" in result && result.newAccount,
          );
        }
      }
    },
    onError: () => {
      capturePrivateRouteEvent("auth_failed", {
        method: "password",
        action: "sign_up",
        flow,
        failure_stage: "request",
      });
    },
  });

  const isPending = signInMutation.isPending || signUpMutation.isPending;

  const handleSubmit = (e: React.FormEvent) => {
    e.preventDefault();
    setErrorMessage("");

    if (isSignUp) {
      if (password !== confirmPassword) {
        capturePrivateRouteEvent("auth_failed", {
          method: "password",
          action: "sign_up",
          flow,
          failure_stage: "validation",
        });
        setErrorMessage("Passwords do not match");
        return;
      }
      if (password.length < 6) {
        capturePrivateRouteEvent("auth_failed", {
          method: "password",
          action: "sign_up",
          flow,
          failure_stage: "validation",
        });
        setErrorMessage("Password must be at least 6 characters");
        return;
      }
    }

    const submittedCaptchaToken = captchaToken;
    setCaptchaToken(undefined);
    setCaptchaWidgetKey((key) => key + 1);

    if (isSignUp) {
      signUpMutation.mutate(submittedCaptchaToken);
    } else {
      signInMutation.mutate(submittedCaptchaToken);
    }
  };

  if (submitted) {
    return (
      <div className={authNoticeClassName}>
        <p className="font-medium text-[#4f4940]">Check your email</p>
        <p className="mt-1 text-sm text-[#756b5d]">
          We sent a confirmation link to {email}
        </p>
      </div>
    );
  }

  return (
    <form onSubmit={handleSubmit} className="flex flex-col gap-3">
      {isSignUp && (
        <input
          type="text"
          value={name}
          onChange={(e) => setName(e.target.value)}
          placeholder="Name"
          autoComplete="name"
          required
          className={authInputClassName}
        />
      )}
      <input
        type="email"
        value={email}
        onChange={(e) => setEmail(e.target.value)}
        placeholder="Email"
        required
        className={authInputClassName}
      />
      <input
        type="password"
        value={password}
        onChange={(e) => setPassword(e.target.value)}
        placeholder="Password"
        required
        className={authInputClassName}
      />
      {isSignUp && (
        <input
          type="password"
          value={confirmPassword}
          onChange={(e) => setConfirmPassword(e.target.value)}
          placeholder="Confirm password"
          required
          className={authInputClassName}
        />
      )}
      <Turnstile key={captchaWidgetKey} onToken={setCaptchaToken} />
      {errorMessage && (
        <p className="text-center text-sm text-red-700">{errorMessage}</p>
      )}
      <button
        type="submit"
        disabled={
          isPending ||
          !email ||
          !password ||
          (isSignUp && (!name.trim() || !confirmPassword)) ||
          (isTurnstileEnabled && !captchaToken)
        }
        className={authPrimaryButtonClassName}
      >
        {isPending ? "Loading..." : isSignUp ? "Create account" : "Sign in"}
      </button>
      <div className="flex flex-col items-center gap-1">
        <button
          type="button"
          onClick={() => {
            setIsSignUp(!isSignUp);
            setErrorMessage("");
            setName("");
            setConfirmPassword("");
          }}
          className="cursor-pointer text-sm text-[#756b5d] transition-colors hover:text-[#181613] hover:underline"
        >
          {isSignUp
            ? "Already have an account? Sign in"
            : "Don't have an account? Sign up"}
        </button>
        {!isSignUp && (
          <Link
            to="/reset-password/"
            search={toAuthFlowSearch({
              flow,
              scheme,
              desktop_state,
              code_challenge,
              redirect,
            })}
            className="text-sm text-[#756b5d] transition-colors hover:text-[#181613] hover:underline"
          >
            Forgot password?
          </Link>
        )}
      </div>
    </form>
  );
}

function handlePasswordSuccess(
  accessToken: string,
  refreshToken: string,
  flow: "desktop" | "web",
  scheme?: DesktopScheme,
  desktop_state?: string,
  code_challenge?: string,
  redirectPath?: string,
  newAccount = false,
) {
  if (flow === "desktop") {
    window.location.href = buildDesktopAuthCallbackPath(
      accessToken,
      refreshToken,
      scheme,
      "email",
      desktop_state,
      code_challenge,
    );
  } else {
    window.location.href = buildPostAuthDestination({
      newAccount,
      returnTo: redirectPath,
    });
  }
}

function MagicLinkForm({
  flow,
  scheme,
  desktop_state,
  code_challenge,
  redirect,
}: {
  flow: "desktop" | "web";
  scheme?: DesktopScheme;
  desktop_state?: string;
  code_challenge?: string;
  redirect?: string;
}) {
  const [email, setEmail] = useState("");
  const [submitted, setSubmitted] = useState(false);
  const [errorMessage, setErrorMessage] = useState("");
  const [captchaToken, setCaptchaToken] = useState<string>();
  const [captchaWidgetKey, setCaptchaWidgetKey] = useState(0);

  const magicLinkMutation = useMutation({
    mutationFn: ({
      email,
      captchaToken,
    }: {
      email: string;
      captchaToken?: string;
    }) => {
      capturePrivateRouteEvent("auth_started", {
        method: "magic_link",
        flow,
      });
      return doMagicLinkAuth({
        data: {
          email,
          flow,
          scheme,
          desktop_state,
          code_challenge,
          redirect,
          ...(captchaToken ? { captchaToken } : {}),
        },
      });
    },
    onSuccess: (result) => {
      if (result && !("error" in result)) {
        setSubmitted(true);
      } else {
        capturePrivateRouteEvent("auth_failed", {
          method: "magic_link",
          flow,
          failure_stage: "provider",
        });
        setErrorMessage(
          result &&
            "message" in result &&
            typeof result.message === "string" &&
            result.message.trim()
            ? result.message
            : "Failed to send magic link. Please try again.",
        );
      }
    },
    onError: () => {
      capturePrivateRouteEvent("auth_failed", {
        method: "magic_link",
        flow,
        failure_stage: "request",
      });
      setErrorMessage("Failed to send magic link. Please try again.");
    },
  });

  if (submitted) {
    return (
      <div className={authNoticeClassName}>
        <p className="font-medium text-[#4f4940]">Check your email</p>
        <p className="mt-1 text-sm text-[#756b5d]">
          We sent a magic link to {email}
        </p>
      </div>
    );
  }

  return (
    <form
      onSubmit={(e) => {
        e.preventDefault();
        if (email) {
          setErrorMessage("");
          const submittedCaptchaToken = captchaToken;
          setCaptchaToken(undefined);
          setCaptchaWidgetKey((key) => key + 1);
          magicLinkMutation.mutate({
            email,
            ...(submittedCaptchaToken
              ? { captchaToken: submittedCaptchaToken }
              : {}),
          });
        }
      }}
      className="flex flex-col gap-3"
    >
      <input
        type="email"
        value={email}
        onChange={(e) => setEmail(e.target.value)}
        placeholder="Enter your email"
        required
        className={authInputClassName}
      />
      <Turnstile key={captchaWidgetKey} onToken={setCaptchaToken} />
      {errorMessage && (
        <p className="text-center text-sm text-red-700">{errorMessage}</p>
      )}
      <button
        type="submit"
        disabled={
          magicLinkMutation.isPending ||
          !email ||
          (isTurnstileEnabled && !captchaToken)
        }
        className={authPrimaryButtonClassName}
      >
        {magicLinkMutation.isPending ? "Sending..." : "Send magic link"}
      </button>
    </form>
  );
}

function AuthProviderContent({
  icon,
  children,
}: {
  icon: ReactNode;
  children: ReactNode;
}) {
  return (
    <span className="inline-flex items-center gap-3">
      <span className="flex size-[18px] items-center justify-center overflow-hidden">
        {icon}
      </span>
      <span>{children}</span>
    </span>
  );
}

function AuthMethodButton({
  isLastUsed,
  children,
}: {
  isLastUsed: boolean;
  children: ReactNode;
}) {
  return (
    <div className={cn(["relative", isLastUsed && "pt-1"])}>
      {children}
      {isLastUsed && (
        <span className="border-surface bg-fg text-surface pointer-events-none absolute top-0 right-4 rounded-full border-2 px-2 py-0.5 text-[10px] leading-3 font-medium">
          Last used
        </span>
      )}
    </div>
  );
}

function OAuthButton({
  flow,
  scheme,
  desktop_state,
  code_challenge,
  redirect,
  provider,
  autoStart = false,
  isLastUsed = false,
}: {
  flow: "desktop" | "web";
  scheme?: DesktopScheme;
  desktop_state?: string;
  code_challenge?: string;
  redirect?: string;
  provider: OAuthProvider;
  autoStart?: boolean;
  isLastUsed?: boolean;
}) {
  const oauthMutation = useMutation({
    mutationFn: (provider: OAuthProvider) => {
      capturePrivateRouteEvent("auth_started", {
        method: "oauth",
        provider,
        flow,
      });
      return doAuth({
        data: {
          provider,
          flow,
          scheme,
          desktop_state,
          code_challenge,
          redirect,
        },
      });
    },
    onSuccess: (result) => {
      if (result?.url) {
        window.location.href = result.url;
      } else {
        capturePrivateRouteEvent("auth_failed", {
          method: "oauth",
          provider,
          flow,
          failure_stage: "provider",
        });
      }
    },
    onError: () => {
      capturePrivateRouteEvent("auth_failed", {
        method: "oauth",
        provider,
        flow,
        failure_stage: "request",
      });
    },
  });
  const { mutate, isPending } = oauthMutation;
  const hasAutoStartedRef = useRef(false);

  useMountEffect(() => {
    if (autoStart && !hasAutoStartedRef.current) {
      hasAutoStartedRef.current = true;
      mutate(provider);
    }
  });

  return (
    <AuthMethodButton isLastUsed={isLastUsed}>
      <button
        onClick={() => mutate(provider)}
        disabled={isPending}
        className={authSecondaryButtonClassName}
      >
        <AuthProviderContent
          icon={
            <img
              src={oauthProviderIcons[provider]}
              className="size-[18px] object-contain"
              alt=""
            />
          }
        >
          Sign in with {getOAuthProviderName(provider)}
        </AuthProviderContent>
      </button>
    </AuthMethodButton>
  );
}
