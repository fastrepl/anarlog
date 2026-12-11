import { createFileRoute } from "@tanstack/react-router";

import { DirectionE } from "@/components/mocks/direction-e";

export const Route = createFileRoute("/mocks/e/")({
  component: DirectionE,
  head: () => ({
    meta: [
      { title: "Direction E (Clippings) · Anarlog mock" },
      { name: "robots", content: "noindex, nofollow" },
    ],
  }),
});
