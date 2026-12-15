import { createMiddleware } from "@tanstack/react-start";

export const trailingSlashMiddleware = createMiddleware({
  type: "request",
}).server(({ next, request, pathname, serverFnMeta }) => {
  const lastSegment = pathname.slice(pathname.lastIndexOf("/") + 1);
  const isBarePagePath =
    (request.method === "GET" || request.method === "HEAD") &&
    !serverFnMeta &&
    pathname !== "/" &&
    !pathname.endsWith("/") &&
    pathname !== "/api" &&
    pathname !== "/oauth/callback" &&
    !pathname.startsWith("/api/") &&
    !pathname.startsWith("/_") &&
    !lastSegment.includes(".");

  if (isBarePagePath) {
    const url = new URL(request.url);
    url.pathname = `${pathname}/`;
    return new Response(null, {
      status: 308,
      headers: { Location: url.toString() },
    });
  }

  return next();
});
