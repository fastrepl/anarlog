import { createFileRoute } from "@tanstack/react-router";

import { DirectionD } from "@/components/mocks/direction-d";

export const Route = createFileRoute("/mocks/d/")({
  component: DirectionD,
  head: () => ({
    meta: [
      { title: "Direction D (Letter) · Anarlog mock" },
      { name: "robots", content: "noindex, nofollow" },
    ],
  }),
});
