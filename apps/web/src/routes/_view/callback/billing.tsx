import { createFileRoute, redirect } from "@tanstack/react-router";
import { useEffect, useState } from "react";
import { z } from "zod";

import { Check, Copy } from "@anlg/ui/components/icons";
import { cn } from "@anlg/utils";

import {
  DEFAULT_DESKTOP_SCHEME,
  desktopSchemeSchema,
} from "@/functions/desktop-flow";
import {
  buildBillingRefreshDeeplink,
  checkoutSourceSchema,
} from "@/lib/checkout-source";
import { useAnalytics } from "@/providers/posthog";

const validateSearch = z.object({
  scheme: desktopSchemeSchema.optional(),
  checkout: z.enum(["trial", "paid", "canceled", "failed"]).optional(),
  checkout_type: z.enum(["trial", "paid"]).optional(),
  source: checkoutSourceSchema.optional(),
});

export const Route = createFileRoute("/_view/callback/billing")({
  validateSearch,
  beforeLoad: async ({ search }) => {
    if (!search.scheme) {
      throw redirect({ to: "/app/account/" } as any);
    }
  },
  component: Component,
  head: () => ({
    meta: [{ name: "robots", content: "noindex, nofollow" }],
  }),
});

function Component() {
  const {
    scheme = DEFAULT_DESKTOP_SCHEME,
    checkout,
    checkout_type: checkoutType,
    source,
  } = Route.useSearch();
  const { track } = useAnalytics();
  const [copied, setCopied] = useState(false);

  const deeplink = buildBillingRefreshDeeplink({
    scheme,
    checkout,
    checkoutType,
    source,
  });

  const handleDeeplink = () => {
    window.location.href = deeplink;
  };

  const handleCopy = async () => {
    await navigator.clipboard.writeText(deeplink);
    setCopied(true);
    setTimeout(() => setCopied(false), 2000);
  };

  useEffect(() => {
    if (checkout === "canceled" || checkout === "failed") {
      track(`checkout_${checkout}`, {
        checkout_type: checkoutType ?? "unknown",
        entry_source: source ?? "unknown",
      });
    }

    const timer = setTimeout(() => {
      window.location.href = deeplink;
    }, 250);
    return () => clearTimeout(timer);
  }, [checkout, checkoutType, deeplink, source, track]);

  return (
    <div className="flex min-h-screen items-center justify-center bg-linear-to-b from-white via-stone-50/20 to-white p-6">
      <div className="flex w-full max-w-md flex-col gap-8 text-center">
        <div className="flex flex-col gap-3">
          <h1 className="font-sans text-3xl tracking-tight text-stone-700">
            Returning to Anarlog
          </h1>
          <p className="text-neutral-600">
            Click the button below if the app does not open automatically
          </p>
        </div>

        <div className="flex flex-col gap-4">
          <button
            onClick={handleDeeplink}
            className={cn([
              "flex h-12 w-full cursor-pointer items-center justify-center text-base font-medium transition-transform",
              "rounded-full bg-linear-to-t from-stone-600 to-stone-500 text-white shadow-md hover:scale-[102%] hover:shadow-lg active:scale-[98%]",
            ])}
          >
            Open Anarlog
          </button>

          <button
            onClick={handleCopy}
            className={cn([
              "flex w-full cursor-pointer flex-col items-center gap-3 p-4 text-left transition-[scale,background-color]",
              "rounded-lg border border-stone-100 bg-stone-50 hover:bg-stone-100 active:scale-[99%]",
            ])}
          >
            <p className="text-sm text-stone-500">
              Button not working? Copy the link instead
            </p>
            <span
              className={cn([
                "flex h-10 w-full items-center justify-center gap-2 text-sm font-medium",
                "rounded-full bg-linear-to-t from-neutral-200 to-neutral-100 text-neutral-900 shadow-xs",
              ])}
            >
              {copied ? (
                <>
                  <Check className="size-4" />
                  Copied!
                </>
              ) : (
                <>
                  <Copy className="size-4" />
                  Copy URL
                </>
              )}
            </span>
          </button>
        </div>
      </div>
    </div>
  );
}
