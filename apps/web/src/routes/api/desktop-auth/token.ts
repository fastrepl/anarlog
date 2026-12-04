import { createFileRoute } from "@tanstack/react-router";

import { exchangeDesktopAuthCode } from "@/functions/desktop-auth-code";

export const Route = createFileRoute("/api/desktop-auth/token")({
  server: {
    handlers: {
      POST: ({ request }) => exchangeDesktopAuthCode(request),
    },
  },
});
