import { createFileRoute } from "@tanstack/react-router";

import { LocalizedLanding } from "@/components/localized-landing";
import { landingHead } from "@/lib/landing";
import { nl } from "@/lib/landing/nl";

export const Route = createFileRoute("/nl/")({
  head: () => landingHead("/nl/", nl),
  component: () => <LocalizedLanding copy={nl} />,
});
