import type { AnyRouter } from "@tanstack/react-router";

export function routeTemplate(router: AnyRouter, pathname: string) {
  const [, params, route] = router.getMatchedRoutes(pathname);
  if (!route || (route.path !== "/" && params["**"] !== undefined)) {
    return undefined;
  }
  return route.fullPath;
}
