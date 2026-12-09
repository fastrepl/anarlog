import type { AnyRouter } from "@tanstack/react-router";

// The template of the route a path renders, such as /blog/$slug, or undefined
// when the path renders a not-found page. Matches TanStack Router's own
// not-found rule, so a partial match like /blog/$slug/missing isn't a route.
export function routeTemplate(router: AnyRouter, pathname: string) {
  const [, params, route] = router.getMatchedRoutes(pathname);
  if (!route || (route.path !== "/" && params["**"] !== undefined)) {
    return undefined;
  }
  return route.fullPath;
}
