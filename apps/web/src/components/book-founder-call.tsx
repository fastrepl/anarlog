import { buttonVariants } from "@anlg/ui/components/ui/button";

import {
  BOOK_CALL_URL,
  ENTERPRISE_EVENTS,
  type EnterpriseCtaLocation,
  type EnterpriseSurface,
} from "@/lib/enterprise";
import { useAnalytics } from "@/providers/posthog";

export function BookFounderCall({
  location,
  page,
}: {
  location: EnterpriseCtaLocation;
  page: EnterpriseSurface;
}) {
  const { track } = useAnalytics();

  return (
    <a
      href={BOOK_CALL_URL}
      target="_blank"
      rel="noopener noreferrer"
      onClick={() =>
        track(ENTERPRISE_EVENTS.ctaClicked, {
          cta: "book_call",
          location,
          page,
        })
      }
      className={buttonVariants({ size: "lg" })}
    >
      Book a call with the founder
    </a>
  );
}
