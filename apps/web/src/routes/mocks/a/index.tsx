import { createFileRoute } from "@tanstack/react-router";

import { DirectionA } from "@/components/mocks/direction-a";

export const Route = createFileRoute("/mocks/a/")({
  component: DirectionA,
  head: () => ({
    meta: [
      { title: "Direction A (Plain record) · Anarlog mock" },
      { name: "robots", content: "noindex, nofollow" },
    ],
  }),
});
