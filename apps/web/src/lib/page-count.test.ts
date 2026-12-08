import {
  createRootRoute,
  createRoute,
  createRouter,
} from "@tanstack/react-router";
import assert from "node:assert/strict";
import test from "node:test";

import { handlePageCountRequest } from "./page-count.ts";
import { routeTemplate } from "./route-template.ts";
import { sendServerAnalytics } from "./server-analytics-capture.ts";

const BROWSER_USER_AGENT =
  "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

const rootRoute = createRootRoute();
const pricingRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: "pricing",
});
const router = createRouter({
  routeTree: rootRoute.addChildren([
    pricingRoute.addChildren([
      createRoute({ getParentRoute: () => pricingRoute, path: "/" }),
    ]),
    createRoute({ getParentRoute: () => rootRoute, path: "blog/$slug" }),
    createRoute({ getParentRoute: () => rootRoute, path: "invite/$code" }),
    createRoute({ getParentRoute: () => rootRoute, path: "share/$shareId" }),
  ]),
  trailingSlash: "always",
});
const matchRoute = async (pathname: string) => routeTemplate(router, pathname);

function pageCountRequest(body: unknown, headers: Record<string, string> = {}) {
  return new Request("https://anarlog.so/api/page-count", {
    method: "POST",
    headers: { "user-agent": BROWSER_USER_AGENT, ...headers },
    body: typeof body === "string" ? body : JSON.stringify(body),
  });
}

test("page counts reach PostHog with no identifier, IP address, or unlisted field", async () => {
  const sent: { properties: Record<string, unknown>; event: string }[] = [];
  const fetcher: typeof fetch = async (_url, init) => {
    sent.push(JSON.parse(String(init?.body)));
    return Response.json({ status: 1 });
  };
  const capture = (event: {
    event: string;
    properties: Record<string, unknown>;
  }) =>
    sendServerAnalytics({
      ...event,
      apiKey: "test-api-key",
      host: "https://posthog.example.test",
      appVersion: "1.0.0",
      timestamp: new Date("2026-12-08T00:00:00.000Z"),
      surface: "web",
      fetcher,
    });
  const requestIdentity = {
    "x-forwarded-for": "203.0.113.7",
    cookie: "anlg_cookie_consent=x; ph_phc_test_posthog=visitor-cookie",
    referer: "https://anarlog.so/pricing/?utm_source=newsletter",
  };

  for (const body of [
    {
      type: "pageview",
      pathname: "/pricing/",
      analytics_consent: "pending",
      landing: true,
      ip: "203.0.113.7",
      email: "visitor@example.com",
      distinct_id: "visitor-id",
    },
    {
      type: "banner_choice",
      choice: "reject_all",
      analytics: false,
      marketing: false,
      $pathname: "/pricing/",
    },
  ]) {
    const response = await handlePageCountRequest(
      pageCountRequest(body, requestIdentity),
      capture,
      matchRoute,
    );
    assert.equal(response.status, 204);
  }

  const anonymousFields = {
    $process_person_profile: false,
    $geoip_disable: true,
    surface: "web",
    analytics_schema_version: 1,
    app_version: "1.0.0",
  };
  const [pageview, choice] = sent.map(
    ({ event, properties: { distinct_id, $insert_id, ...properties } }) => {
      assert.equal(distinct_id, $insert_id);
      return { event, distinct_id, properties };
    },
  );
  assert.deepEqual(pageview.properties, {
    $pathname: "/pricing/",
    analytics_consent: "pending",
    landing: true,
    ...anonymousFields,
  });
  assert.equal(pageview.event, "anonymous_pageview");
  assert.deepEqual(choice.properties, {
    choice: "reject_all",
    analytics: false,
    marketing: false,
    ...anonymousFields,
  });
  assert.equal(choice.event, "cookie_banner_choice");
  assert.notEqual(pageview.distinct_id, choice.distinct_id);
  for (const value of ["203.0.113.7", "visitor", "utm_source"]) {
    assert.ok(!JSON.stringify(sent).includes(value), value);
  }
});

test("page counts drop GPC, rejected, bot, private-route, and query-string requests before PostHog", async () => {
  const captured: unknown[] = [];
  const capture = async (event: unknown) => {
    captured.push(event);
  };
  const pageview = {
    type: "pageview",
    pathname: "/pricing/",
    analytics_consent: "granted",
    landing: false,
  };

  for (const [request, status] of [
    [pageCountRequest(pageview, { "sec-gpc": "1" }), 204],
    [pageCountRequest({ ...pageview, analytics_consent: "denied" }), 204],
    [pageCountRequest(pageview, { "user-agent": "Googlebot/2.1" }), 204],
    [pageCountRequest({ ...pageview, pathname: "/app/account/" }), 204],
    [pageCountRequest({ ...pageview, pathname: "/share/abc/" }), 204],
    [pageCountRequest({ ...pageview, pathname: "//reset-password/" }), 204],
    [pageCountRequest({ ...pageview, pathname: "/callback//auth/" }), 204],
    [pageCountRequest({ ...pageview, pathname: "/?code=secret" }), 400],
    [pageCountRequest("not json"), 400],
  ] as const) {
    const response = await handlePageCountRequest(request, capture, matchRoute);
    assert.equal(response.status, status);
  }
  assert.deepEqual(captured, []);
});

test("page counts record only the template of a known route, never a value from the address", async () => {
  const sent: { properties: Record<string, unknown> }[] = [];
  const fetcher: typeof fetch = async (_url, init) => {
    sent.push(JSON.parse(String(init?.body)));
    return Response.json({ status: 1 });
  };
  const capture = (event: {
    event: string;
    properties: Record<string, unknown>;
  }) =>
    sendServerAnalytics({
      ...event,
      apiKey: "test-api-key",
      host: "https://posthog.example.test",
      appVersion: "1.0.0",
      timestamp: new Date("2026-12-08T00:00:00.000Z"),
      surface: "web",
      fetcher,
    });
  const pageview = {
    type: "pageview",
    analytics_consent: "pending",
    landing: true,
  };

  for (const pathname of [
    "/invite/$code",
    "/invite/0123456789abcdef01234567/",
    "/blog/example-person-27/",
    "/blog/example-person-27/missing/",
    "/alice-example/",
    undefined,
  ]) {
    const response = await handlePageCountRequest(
      pageCountRequest({ ...pageview, pathname }),
      capture,
      matchRoute,
    );
    assert.equal(response.status, 204);
  }
  assert.deepEqual(
    sent.map(({ properties }) => [properties.$pathname, properties.landing]),
    [
      ["/invite/:code", true],
      ["/invite/:code", true],
      ["/blog/:slug", true],
      [undefined, true],
      [undefined, true],
      [undefined, true],
    ],
  );
});
