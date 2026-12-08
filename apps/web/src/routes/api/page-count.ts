import { createFileRoute } from "@tanstack/react-router";

import { handlePageCountRequest } from "@/lib/page-count";
import { routeTemplate } from "@/lib/route-template";
import { captureAnonymousWebEvent } from "@/lib/server-analytics";

let router: ReturnType<typeof loadRouter> | undefined;

function loadRouter() {
  return import("@/router").then(({ getRouter }) => getRouter());
}

function matchRoute(pathname: string) {
  router ??= loadRouter();
  return router.then((router) => routeTemplate(router, pathname));
}

export const Route = createFileRoute("/api/page-count")({
  server: {
    handlers: {
      POST: ({ request }) =>
        handlePageCountRequest(request, captureAnonymousWebEvent, matchRoute),
    },
  },
});
