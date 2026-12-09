import { createFileRoute } from "@tanstack/react-router";

import { windowsBridgeFeed } from "@/lib/windows-bridge-feed";

export const Route = createFileRoute("/api/desktop/windows-bridge-feed")({
  server: {
    handlers: {
      GET: () => windowsBridgeFeed(),
    },
  },
});
