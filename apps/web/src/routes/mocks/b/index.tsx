import { createFileRoute } from "@tanstack/react-router";

import { DirectionB } from "@/components/mocks/direction-b";

export const Route = createFileRoute("/mocks/b/")({
  component: DirectionB,
  head: () => ({
    meta: [
      { title: "Direction B (Notebook) · Anarlog mock" },
      { name: "robots", content: "noindex, nofollow" },
    ],
  }),
});
