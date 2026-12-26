import { useMutation } from "@tanstack/react-query";
import { createFileRoute, Link } from "@tanstack/react-router";
import { useState } from "react";
import { z } from "zod";

import { ArrowLeft } from "@anlg/ui/components/icons";
import { cn } from "@anlg/utils";

import {
  AuthShell,
  authNoticeClassName,
  authPrimaryButtonClassName,
} from "@/components/auth-shell";
import { fieldClassName, textActionClassName } from "@/components/controls";
import { isTurnstileEnabled, Turnstile } from "@/components/turnstile";
import { doPasswordResetRequest } from "@/functions/auth";
import { flowSearchSchema } from "@/functions/desktop-flow";
import { toAuthFlowSearch } from "@/lib/auth-flow-context";

const validateSearch = flowSearchSchema({
  redirect: z.string().optional(),
});

export const Route = createFileRoute("/reset-password")({
  validateSearch,
  component: Component,
  head: () => ({
    meta: [{ name: "robots", content: "noindex, nofollow" }],
  }),
});

function Component() {
  const context = Route.useSearch();
  const [email, setEmail] = useState("");
  const [submitted, setSubmitted] = useState(false);
  const [errorMessage, setErrorMessage] = useState("");
  const [captchaToken, setCaptchaToken] = useState<string>();
  const [captchaWidgetKey, setCaptchaWidgetKey] = useState(0);

  const resetMutation = useMutation({
    mutationFn: (captchaToken: string | undefined) =>
      doPasswordResetRequest({
        data: {
          email,
          ...context,
          ...(captchaToken ? { captchaToken } : {}),
        },
      }),
    onSuccess: (result) => {
      if (result && "error" in result && result.error) {
        setErrorMessage(
          (result as { error: boolean; message: string }).message,
        );
        return;
      }
      setSubmitted(true);
    },
  });

  const handleSubmit = (e: React.FormEvent) => {
    e.preventDefault();
    setErrorMessage("");
    const submittedCaptchaToken = captchaToken;
    setCaptchaToken(undefined);
    setCaptchaWidgetKey((key) => key + 1);
    resetMutation.mutate(submittedCaptchaToken);
  };

  return (
    <AuthShell
      title="Reset your password"
      description="We’ll send a reset link to the email on your account."
    >
      {submitted ? (
        <div className={authNoticeClassName}>
          <p className="font-medium text-[#4f4940]">Check your email</p>
          <p className="mt-1 text-sm leading-6 text-[#756b5d]">
            We sent a password reset link to {email}
          </p>
        </div>
      ) : (
        <form onSubmit={handleSubmit} className="flex flex-col gap-3">
          <input
            type="email"
            value={email}
            onChange={(e) => setEmail(e.target.value)}
            placeholder="Email"
            required
            className={fieldClassName}
          />
          <Turnstile key={captchaWidgetKey} onToken={setCaptchaToken} />
          {errorMessage && (
            <p className="text-center text-sm text-red-700">{errorMessage}</p>
          )}
          <button
            type="submit"
            disabled={
              resetMutation.isPending ||
              !email ||
              (isTurnstileEnabled && !captchaToken)
            }
            className={authPrimaryButtonClassName}
          >
            {resetMutation.isPending ? "Sending..." : "Send reset link"}
          </button>
        </form>
      )}

      <Link
        to="/auth/"
        search={toAuthFlowSearch(context)}
        className={cn([textActionClassName, "mx-auto mt-5 flex w-fit"])}
      >
        <ArrowLeft className="size-3.5" />
        Back to sign in
      </Link>
    </AuthShell>
  );
}
