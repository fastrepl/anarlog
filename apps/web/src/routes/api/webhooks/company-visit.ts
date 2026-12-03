import { createFileRoute } from "@tanstack/react-router";

import { handleCompanyVisitWebhook } from "@/lib/company-visit-alerts";

export const Route = createFileRoute("/api/webhooks/company-visit")({
  server: {
    handlers: {
      POST: ({ request }) => handleCompanyVisitWebhook(request),
    },
  },
});
