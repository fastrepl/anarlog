import { createFileRoute } from "@tanstack/react-router";

import { DirectionC } from "@/components/mocks/direction-c";

export const Route = createFileRoute("/mocks/c/")({
  component: DirectionC,
  head: () => ({
    meta: [
      { title: "Direction C (Notepad) · Anarlog mock" },
      { name: "robots", content: "noindex, nofollow" },
    ],
  }),
});
