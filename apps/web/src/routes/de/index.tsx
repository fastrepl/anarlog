import { createFileRoute } from "@tanstack/react-router";

import { LocalizedLanding } from "@/components/localized-landing";
import { landingHead } from "@/lib/landing";
import { de } from "@/lib/landing/de";

export const Route = createFileRoute("/de/")({
  head: () => landingHead("/de/", de),
  component: () => <LocalizedLanding copy={de} />,
});
