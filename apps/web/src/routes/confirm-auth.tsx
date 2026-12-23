import { useMutation } from "@tanstack/react-query";
import { createFileRoute, Link, useNavigate } from "@tanstack/react-router";
import { useState } from "react";
import { z } from "zod";

import { ShieldCheck } from "@anlg/ui/components/icons";
import { cn } from "@anlg/utils";

import {
  AuthShell,
  authNoticeClassName,
  authPrimaryButtonClassName,
} from "@/components/auth-shell";
import { textActionClassName } from "@/components/controls";
import { exchangeOtpToken } from "@/functions/auth";
import {
  DEFAULT_DESKTOP_SCHEME,
  desktopSchemeSchema,
  desktopAuthStateSchema,
  desktopCodeChallengeSchema,
} from "@/functions/desktop-flow";
import {
  resolveAuthFlowContext,
  toAuthFlowSearch,
} from "@/lib/auth-flow-context";
import { authSignInMethods } from "@/lib/auth-last-sign-in-method";
import { buildPostAuthDestination } from "@/lib/auth-redirect";
import { buildDesktopAuthCallbackPath } from "@/lib/desktop-auth-handoff";
import { capturePrivateRouteEvent } from "@/lib/private-route-analytics";
import { forgetAuthFlowContext } from "@/lib/root-auth-callback";

const validateSearch = z.object({
  token_hash: z.string().min(1),
  type: z.enum([
    "email",
    "recovery",
    "magiclink",
    "signup",
    "invite",
    "email_change",
  ]),
  flow: z.enum(["desktop", "web"]).optional(),
  scheme: desktopSchemeSchema.optional(),
  desktop_state: desktopAuthStateSchema.optional(),
  code_challenge: desktopCodeChallengeSchema.optional(),
  redirect: z.string().optional(),
  redirect_to: z.string().max(2048).optional(),
  method: z.enum(authSignInMethods).optional(),
});

export const Route = createFileRoute("/confirm-auth")({
  beforeLoad: () => forgetAuthFlowContext(),
  validateSearch,
  component: Component,
  head: () => ({
    meta: [{ name: "robots", content: "noindex, nofollow" }],
  }),
});

function Component() {
  const search = Route.useSearch();
  const navigate = useNavigate();
  const [errorMessage, setErrorMessage] = useState("");
  const [noticeMessage, setNoticeMessage] = useState("");
  const context = resolveAuthFlowContext({
    flow: search.flow,
    scheme: search.scheme,
    desktop_state: search.desktop_state,
    code_challenge: search.code_challenge,
    redirect: search.redirect,
    redirectTo: search.redirect_to,
  });

  const confirmMutation = useMutation({
    mutationFn: () =>
      exchangeOtpToken({
        data: {
          token_hash: search.token_hash,
          type: search.type,
          flow: context.flow,
        },
      }),
    onSuccess: (result) => {
      if (!result.success) {
        if ("pendingEmailChange" in result && result.pendingEmailChange) {
          setNoticeMessage(
            "This link is confirmed. To finish changing your email, click the link in the email sent to your other address.",
          );
          return;
        }
        setErrorMessage(result.error);
        return;
      }

      capturePrivateRouteEvent("auth_completed", {
        method: "otp",
        action: search.type,
        flow: context.flow,
        new_account: result.createdAccount === true,
      });

      if (search.type === "recovery") {
        navigate({
          to: "/update-password/",
          search: toAuthFlowSearch(context),
        });
        return;
      }

      if (context.flow === "web") {
        window.location.href = buildPostAuthDestination({
          newAccount: result.newAccount,
          returnTo: context.redirect,
        });
        return;
      }

      window.location.href = buildDesktopAuthCallbackPath(
        result.access_token,
        result.refresh_token,
        context.scheme ?? DEFAULT_DESKTOP_SCHEME,
        search.method,
        context.desktop_state,
        context.code_challenge,
      );
    },
  });

  return (
    <AuthShell
      title="Continue securely"
      description="Confirm this action to continue with your account."
    >
      <div className="flex flex-col gap-4">
        <div className={authNoticeClassName}>
          <ShieldCheck className="mx-auto mb-2 size-5 text-[#4f4940]" />
          <p className="text-center text-sm leading-6 text-[#756b5d]">
            This extra step keeps automated email scanners from using your
            one-time link.
          </p>
        </div>

        {errorMessage && (
          <p className="text-center text-sm leading-6 text-red-700">
            {errorMessage}
          </p>
        )}

        {noticeMessage && (
          <p className="text-center text-sm leading-6 text-[#756b5d]">
            {noticeMessage}
          </p>
        )}

        {!noticeMessage && (
          <button
            type="button"
            onClick={() => {
              setErrorMessage("");
              confirmMutation.mutate();
            }}
            disabled={confirmMutation.isPending}
            className={authPrimaryButtonClassName}
          >
            {confirmMutation.isPending ? "Confirming..." : "Continue"}
          </button>
        )}

        <Link
          to="/auth/"
          search={toAuthFlowSearch(context)}
          className={cn([textActionClassName, "self-center"])}
        >
          Back to sign in
        </Link>
      </div>
    </AuthShell>
  );
}
