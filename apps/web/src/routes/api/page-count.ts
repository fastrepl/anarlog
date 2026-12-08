import { createFileRoute } from "@tanstack/react-router";

import { handlePageCountRequest } from "@/lib/page-count";
import { captureAnonymousWebEvent } from "@/lib/server-analytics";

export const Route = createFileRoute("/api/page-count")({
  server: {
    handlers: {
      POST: ({ request }) =>
        handlePageCountRequest(request, captureAnonymousWebEvent),
    },
  },
});
