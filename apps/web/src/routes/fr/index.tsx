import { createFileRoute } from "@tanstack/react-router";

import { LocalizedLanding } from "@/components/localized-landing";
import { landingHead } from "@/lib/landing";
import { fr } from "@/lib/landing/fr";

export const Route = createFileRoute("/fr/")({
  head: () => landingHead("/fr/", fr),
  component: () => <LocalizedLanding copy={fr} />,
});
