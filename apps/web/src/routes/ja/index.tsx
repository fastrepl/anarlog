import { createFileRoute } from "@tanstack/react-router";

import { LocalizedLanding } from "@/components/localized-landing";
import { landingHead } from "@/lib/landing";
import { ja } from "@/lib/landing/ja";

export const Route = createFileRoute("/ja/")({
  head: () => landingHead("/ja/", ja),
  component: () => <LocalizedLanding copy={ja} />,
});
