import { createFileRoute } from "@tanstack/react-router";
import { json } from "@tanstack/react-start";

import {
  WINDOWS_BRIDGE_FEED,
  withRangedAsset,
} from "@/lib/windows-bridge-feed";

export const Route = createFileRoute("/api/desktop/windows-bridge-feed")({
  server: {
    handlers: {
      GET: async () => {
        const response = await fetch(WINDOWS_BRIDGE_FEED);
        if (response.status === 204) return new Response(null, { status: 204 });
        if (!response.ok) return new Response(null, { status: 502 });
        return json(withRangedAsset(await response.json()), {
          headers: { "Cache-Control": "no-store" },
        });
      },
    },
  },
});
