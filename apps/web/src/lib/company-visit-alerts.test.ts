import assert from "node:assert/strict";
import test from "node:test";

import {
  handleCompanyVisitWebhook,
  highIntentPath,
} from "./company-visit-alerts.ts";

const enabled = {
  VISITOR_ALERTS_ENABLED: "true",
  VISITOR_ID_WEBHOOK_SECRET: "test-secret",
  SLACK_VISITOR_ALERT_WEBHOOK_URL: "https://hooks.slack.test/services/x",
};

function visitRequest(body: unknown, secret = "test-secret") {
  return new Request("https://anarlog.so/api/webhooks/company-visit", {
    method: "POST",
    headers: { authorization: `Bearer ${secret}` },
    body: JSON.stringify(body),
  });
}

test("high-intent pages match marketing paths and self-hosting or Granola posts", () => {
  for (const page of [
    "https://anarlog.so/pricing/?utm_source=x",
    "/security",
    "/enterprise/",
    "/eu/",
    "/privacy/",
    "/download/apple-silicon",
    "/blog/selfhosted-ai-notetakers/",
    "/blog/is-granola-ai-safe",
  ]) {
    assert.notEqual(highIntentPath(page), null, page);
  }
  for (const page of [
    "/",
    "/blog/",
    "/about/",
    "/blog/meeting-notes-tips",
    "/pricingx",
  ]) {
    assert.equal(highIntentPath(page), null, page);
  }
  assert.equal(
    highIntentPath("https://anarlog.so/pricing/?email=a@b.c"),
    "/pricing",
  );
});

test("company visit webhook stays off until enabled and authorized", async () => {
  let calls = 0;
  const fetchImpl = (async () => {
    calls++;
    return new Response("ok");
  }) as typeof fetch;
  const body = { company: { name: "Acme" }, pages: ["/pricing"] };

  for (const environment of [
    {},
    { ...enabled, VISITOR_ALERTS_ENABLED: undefined },
    { ...enabled, SLACK_VISITOR_ALERT_WEBHOOK_URL: undefined },
  ]) {
    const response = await handleCompanyVisitWebhook(
      visitRequest(body),
      environment,
      fetchImpl,
    );
    assert.equal(response.status, 404);
  }
  const unauthorized = await handleCompanyVisitWebhook(
    visitRequest(body, "wrong"),
    enabled,
    fetchImpl,
  );
  assert.equal(unauthorized.status, 401);
  assert.equal(calls, 0);
});

test("company visit webhook alerts Slack with company data only", async () => {
  const posted: string[] = [];
  const fetchImpl = (async (_url: string, init?: RequestInit) => {
    posted.push(String(init?.body));
    return new Response("ok");
  }) as typeof fetch;

  const response = await handleCompanyVisitWebhook(
    visitRequest({
      visits: [
        {
          company: {
            name: "Acme <GmbH>",
            domain: "acme.de",
            country: "DE",
            contact_email: "jane@acme.de",
          },
          person: { name: "Jane Doe" },
          ip: "203.0.113.7",
          pages: [
            "/pricing/",
            "/pricing/?ref=jane@acme.de",
            "/blog/is-granola-ai-safe/",
          ],
        },
        { company: { name: "Browsing Co" }, pages: ["/", "/about/"] },
      ],
    }),
    enabled,
    fetchImpl,
  );

  assert.equal(response.status, 200);
  assert.deepEqual(await response.json(), { alerted: 1 });
  assert.equal(posted.length, 1);
  const { text } = JSON.parse(posted[0]) as { text: string };
  assert.match(text, /\*Acme &lt;GmbH&gt;\* \(acme\.de\)/);
  assert.equal(text.match(/• \/pricing/g)?.length, 1);
  assert.match(text, /• \/blog\/is-granola-ai-safe/);
  assert.doesNotMatch(text, /Browsing Co/);
  for (const personal of ["jane", "Jane Doe", "203.0.113.7"]) {
    assert.equal(text.includes(personal), false, personal);
  }
});

test("company visit webhook skips Slack when nothing is high intent", async () => {
  let calls = 0;
  const fetchImpl = (async () => {
    calls++;
    return new Response("ok");
  }) as typeof fetch;
  const response = await handleCompanyVisitWebhook(
    visitRequest({ company: { name: "Acme" }, pages: ["/about/"] }),
    enabled,
    fetchImpl,
  );
  assert.deepEqual(await response.json(), { alerted: 0 });
  assert.equal(calls, 0);
  const invalid = await handleCompanyVisitWebhook(
    visitRequest({ pages: ["/pricing"] }),
    enabled,
    fetchImpl,
  );
  assert.equal(invalid.status, 400);
});
