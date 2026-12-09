import { z } from "zod";

import { isTelemetryPrivateLocation } from "./auth-route-privacy.ts";

const MAX_BODY_LENGTH = 1024;
const BOT_USER_AGENT =
  /bot|crawl|spider|slurp|headless|lighthouse|preview|curl|wget|python|http-client/i;

const pageCountSchema = z.discriminatedUnion("type", [
  z.object({
    type: z.literal("pageview"),
    pathname: z
      .string()
      .max(256)
      .regex(/^\/[^?#\s]*$/)
      .optional(),
    analytics_consent: z.enum(["granted", "denied", "pending"]),
    landing: z.boolean(),
  }),
  z.object({
    type: z.literal("banner_choice"),
    choice: z.enum(["accept_all", "reject_all", "custom"]),
    analytics: z.boolean(),
    marketing: z.boolean(),
  }),
]);

export type PageCountPayload = z.infer<typeof pageCountSchema>;

type AnonymousEvent = {
  event: string;
  properties: Record<string, string | boolean>;
};

function parsePayload(body: string): PageCountPayload | null {
  try {
    return pageCountSchema.safeParse(JSON.parse(body)).data ?? null;
  } catch {
    return null;
  }
}

function toAnonymousEvent(
  payload: PageCountPayload,
  route: string | undefined,
): AnonymousEvent {
  if (payload.type === "banner_choice") {
    return {
      event: "cookie_banner_choice",
      properties: {
        choice: payload.choice,
        analytics: payload.analytics,
        marketing: payload.marketing,
      },
    };
  }
  return {
    event: "anonymous_pageview",
    properties: {
      // PostHog path properties allow :param, not TanStack's $param.
      ...(route && { $pathname: route.replaceAll("$", ":") }),
      analytics_consent: payload.analytics_consent,
      landing: payload.landing,
    },
  };
}

// Only the schema fields above reach the event. The request's IP address,
// cookies, and referrer are never read, and the User-Agent is read only to
// drop obvious bots.
export async function handlePageCountRequest(
  request: Request,
  capture: (event: AnonymousEvent) => Promise<void>,
  matchRoute: (pathname: string) => Promise<string | undefined>,
) {
  const headers = { "cache-control": "no-store" };
  const noContent = () => new Response(null, { status: 204, headers });
  if (
    request.headers.get("sec-gpc") === "1" ||
    BOT_USER_AGENT.test(request.headers.get("user-agent") ?? "")
  ) {
    return noContent();
  }

  const body = await request.text().catch(() => "");
  if (body.length > MAX_BODY_LENGTH) {
    return new Response("Payload too large", { status: 413, headers });
  }

  const payload = parsePayload(body);
  if (!payload) {
    return new Response("Invalid payload", { status: 400, headers });
  }
  let route: string | undefined;
  if (payload.type === "pageview") {
    if (payload.analytics_consent === "denied") return noContent();
    // Clients send route templates such as /invite/$code, older ones the raw
    // path. Only the template of the route it matches is recorded, so no value
    // from an address is forwarded; an unknown path is counted without one.
    if (payload.pathname) {
      route = await matchRoute(payload.pathname).catch(() => undefined);
      if (
        isTelemetryPrivateLocation(payload.pathname) ||
        (route && isTelemetryPrivateLocation(route))
      ) {
        return noContent();
      }
    }
  }

  await capture(toAnonymousEvent(payload, route)).catch(() => {});
  return noContent();
}
