import { createFileRoute } from "@tanstack/react-router";

import { windowsBridgeResponse } from "@/lib/windows-bridge-feed";

export const Route = createFileRoute("/api/desktop/windows-bridge-feed")({
  server: {
    handlers: {
      GET: () => windowsBridgeResponse(),
    },
  },
});
