import { useMutation } from "@tanstack/react-query";
import {
  createFileRoute,
  Link,
  redirect,
  useNavigate,
} from "@tanstack/react-router";
import { useState } from "react";
import { z } from "zod";

import { cn } from "@anlg/utils";

import { AuthShell, authPrimaryButtonClassName } from "@/components/auth-shell";
import { fieldClassName, textActionClassName } from "@/components/controls";
import { doUpdatePassword, fetchUser } from "@/functions/auth";
import { flowSearchSchema } from "@/functions/desktop-flow";
import { toAuthFlowSearch } from "@/lib/auth-flow-context";
import { buildDesktopAuthCallbackPath } from "@/lib/desktop-auth-handoff";

const validateSearch = flowSearchSchema({
  redirect: z.string().optional(),
});

export const Route = createFileRoute("/update-password")({
  validateSearch,
  component: Component,
  head: () => ({
    meta: [{ name: "robots", content: "noindex, nofollow" }],
  }),
  beforeLoad: async ({ search }) => {
    const user = await fetchUser();
    if (!user) {
      throw redirect({
        to: "/auth/",
        search: toAuthFlowSearch(search),
      });
    }
  },
});

function Component() {
  const context = Route.useSearch();
  const navigate = useNavigate();
  const [password, setPassword] = useState("");
  const [confirmPassword, setConfirmPassword] = useState("");
  const [errorMessage, setErrorMessage] = useState("");

  const updateMutation = useMutation({
    mutationFn: () =>
      doUpdatePassword({ data: { password, flow: context.flow } }),
    onSuccess: (result) => {
      if (result && "error" in result && result.error) {
        setErrorMessage(
          (result as { error: boolean; message: string }).message,
        );
        return;
      }
      if (result && "success" in result && result.success) {
        if (
          context.flow === "desktop" &&
          "access_token" in result &&
          "refresh_token" in result &&
          result.access_token &&
          result.refresh_token
        ) {
          window.location.href = buildDesktopAuthCallbackPath(
            result.access_token,
            result.refresh_token,
            context.scheme,
            undefined,
            context.desktop_state,
            context.code_challenge,
          );
          return;
        }

        navigate({
          to: "/auth/",
          search: toAuthFlowSearch(context),
        });
      }
    },
  });

  const handleSubmit = (e: React.FormEvent) => {
    e.preventDefault();
    setErrorMessage("");

    if (password !== confirmPassword) {
      setErrorMessage("Passwords do not match");
      return;
    }
    if (password.length < 6) {
      setErrorMessage("Password must be at least 6 characters");
      return;
    }

    updateMutation.mutate();
  };

  return (
    <AuthShell
      title="Choose a new password"
      description="Use at least six characters, then you’ll be ready to sign in."
    >
      <form onSubmit={handleSubmit} className="flex flex-col gap-3">
        <input
          type="password"
          value={password}
          onChange={(e) => setPassword(e.target.value)}
          placeholder="New password"
          required
          className={fieldClassName}
        />
        <input
          type="password"
          value={confirmPassword}
          onChange={(e) => setConfirmPassword(e.target.value)}
          placeholder="Confirm new password"
          required
          className={fieldClassName}
        />
        {errorMessage && (
          <p className="text-center text-sm text-red-700">{errorMessage}</p>
        )}
        <button
          type="submit"
          disabled={updateMutation.isPending || !password || !confirmPassword}
          className={authPrimaryButtonClassName}
        >
          {updateMutation.isPending ? "Updating..." : "Update password"}
        </button>
      </form>

      <Link
        to="/auth/"
        search={toAuthFlowSearch(context)}
        className={cn([textActionClassName, "mx-auto mt-5 flex w-fit"])}
      >
        Back to sign in
      </Link>
    </AuthShell>
  );
}
