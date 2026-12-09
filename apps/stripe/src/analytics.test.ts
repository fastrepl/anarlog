import { describe, expect, it } from "bun:test";
import type Stripe from "stripe";

import {
  getBillingAnalyticsPayload,
  getDeclineClass,
} from "./analytics-payload";

const event = (
  type: Stripe.Event.Type,
  object: Record<string, unknown>,
  previousAttributes?: Record<string, unknown>,
) =>
  ({
    id: "evt_test",
    type,
    data: { object, previous_attributes: previousAttributes },
  }) as unknown as Stripe.Event;

describe("getBillingAnalyticsPayload", () => {
  const subscription = {
    status: "active",
    metadata: {},
    cancel_at_period_end: false,
    trial_end: null,
    items: { data: [] },
  };

  it("tracks a trial created from checkout", () => {
    const payload = getBillingAnalyticsPayload(
      event("customer.subscription.created", {
        status: "trialing",
        metadata: { checkout_type: "trial", source: "settings" },
        cancel_at_period_end: false,
        trial_end: 123,
        items: {
          data: [
            {
              price: {
                id: "price_pro",
                recurring: { interval: "month" },
              },
            },
          ],
        },
      }),
    );

    expect(payload).toEqual({
      event: "trial_started",
      properties: {
        plan: "pro",
        status: "trialing",
        interval: "month",
        price_id: "price_pro",
        checkout_type: "trial",
        entry_source: "settings",
        cancel_at_period_end: false,
        trial_end: 123,
      },
    });
  });

  it.each([
    [{ status: "trialing" }, false, "subscription_activated"],
    [{ cancel_at_period_end: false }, true, "subscription_cancel_scheduled"],
    [{ cancel_at_period_end: true }, false, "subscription_resumed"],
    [{ items: { data: [] } }, false, "subscription_plan_changed"],
  ] as const)(
    "classifies subscription updates as %s",
    (previousAttributes, cancelAtPeriodEnd, expectedEvent) => {
      const payload = getBillingAnalyticsPayload(
        event(
          "customer.subscription.updated",
          { ...subscription, cancel_at_period_end: cancelAtPeriodEnd },
          previousAttributes,
        ),
      );

      expect(payload?.event).toBe(expectedEvent);
    },
  );

  it("ignores zero-dollar trial invoices", () => {
    expect(
      getBillingAnalyticsPayload(
        event("invoice.paid", {
          amount_paid: 0,
          amount_due: 0,
          currency: "usd",
          billing_reason: "subscription_create",
          attempt_count: 0,
        }),
      ),
    ).toBeNull();
  });
});

describe("getDeclineClass", () => {
  const payment = (
    paymentIntent: Record<string, unknown>,
    { status = "open", isDefault = true } = {},
  ) => ({
    is_default: isDefault,
    status,
    payment: { type: "payment_intent", payment_intent: paymentIntent },
  });
  const invoiceWith = (...payments: ReturnType<typeof payment>[]) =>
    ({
      status: "open",
      attempt_count: 1,
      payments: { data: payments },
    }) as unknown as Stripe.Invoice;
  const failedPayment = (lastPaymentError: Record<string, unknown>) =>
    payment({
      status: "requires_payment_method",
      payment_method: null,
      last_payment_error: lastPaymentError,
    });
  const paidPayment = (isDefault: boolean) =>
    payment(
      {
        status: "succeeded",
        payment_method: "pm_paid",
        last_payment_error: null,
      },
      { status: "paid", isDefault },
    );
  const declined = (lastPaymentError: Record<string, unknown>) =>
    invoiceWith(failedPayment(lastPaymentError));
  const expiredCard = failedPayment({
    type: "card_error",
    code: "expired_card",
  });
  const card = (declineCode: string) =>
    declined({
      type: "card_error",
      code: "card_declined",
      decline_code: declineCode,
    });
  const error = (type: string, code: string) => declined({ type, code });

  it.each([
    ["insufficient_funds", "insufficient_funds", card("insufficient_funds")],
    [
      "card_velocity_exceeded",
      "insufficient_funds",
      card("card_velocity_exceeded"),
    ],
    ["expired_card code", "expired_card", error("card_error", "expired_card")],
    [
      "authentication_required",
      "authentication_required",
      card("authentication_required"),
    ],
    [
      "payment_intent_authentication_failure code",
      "authentication_required",
      error("invalid_request_error", "payment_intent_authentication_failure"),
    ],
    [
      "incorrect_cvc code",
      "incorrect_details",
      error("card_error", "incorrect_cvc"),
    ],
    ["invalid_expiry_year", "incorrect_details", card("invalid_expiry_year")],
    ["stolen_card", "fraud_suspected", card("stolen_card")],
    ["fraudulent", "fraud_suspected", card("fraudulent")],
    [
      "processing_error code",
      "processing_error",
      error("card_error", "processing_error"),
    ],
    ["try_again_later", "processing_error", card("try_again_later")],
    ["do_not_honor", "generic_decline", card("do_not_honor")],
    ["an unmapped decline code", "generic_decline", card("new_issuer_code")],
    [
      "an unmapped card error",
      "generic_decline",
      error("card_error", "card_decline_rate_limit_exceeded"),
    ],
    [
      "a non-card payment error",
      "other",
      error("invalid_request_error", "payment_method_unactivated"),
    ],
    ["an invoice without payments", "no_payment_method", invoiceWith()],
    [
      "a payment intent without a payment method",
      "no_payment_method",
      invoiceWith(
        payment({
          status: "requires_payment_method",
          payment_method: null,
          last_payment_error: null,
        }),
      ),
    ],
    [
      "two open payments without an error",
      "unknown",
      invoiceWith(
        payment({
          status: "requires_confirmation",
          payment_method: "pm_default",
          last_payment_error: null,
        }),
        payment(
          {
            status: "requires_payment_method",
            payment_method: null,
            last_payment_error: null,
          },
          { isDefault: false },
        ),
      ),
    ],
    [
      "a failed default payment listed after a paid one",
      "expired_card",
      invoiceWith(paidPayment(false), expiredCard),
    ],
    [
      "a failed default payment listed before a paid one",
      "expired_card",
      invoiceWith(expiredCard, paidPayment(false)),
    ],
    [
      "an invoice paid since the failure",
      "unknown",
      invoiceWith(paidPayment(true)),
    ],
    [
      "a paid invoice without payment entries",
      "unknown",
      { ...invoiceWith(), status: "paid" },
    ],
    [
      "an invoice already on a later attempt",
      "unknown",
      { ...invoiceWith(expiredCard), attempt_count: 2 },
    ],
  ] as const)("maps %s to %s", (_label, expected, invoice) => {
    expect(getDeclineClass(invoice, 1)).toBe(expected);
  });
});

it("sends subscription_payment_failed with only a decline class for account owners, even when the Stripe lookup fails", async () => {
  const child = Bun.spawn(
    [
      process.execPath,
      "--eval",
      `
    import { mock } from "bun:test";
    import assert from "node:assert/strict";
    const captured = [];
    mock.module("posthog-node", () => ({ PostHog: class {
      capture(message) { captured.push(message); }
      async flush() {}
    } }));
    mock.module("./src/env", () => ({ env: { POSTHOG_API_KEY: "phc_test" } }));
    const reported = [];
    mock.module("./src/error-reporting", () => ({
      captureOperationalError(_error, { operation }) { reported.push(operation); },
    }));
    const failedPayment = {
      payment: { type: "payment_intent", payment_intent: {
        id: "pi_declined",
        payment_method: null,
        last_payment_error: {
          type: "card_error",
          code: "card_declined",
          decline_code: "stolen_card",
          message: "Your card was declined.",
          payment_method: { id: "pm_card", type: "card", card: {
            brand: "visa", country: "US", fingerprint: "fp_card", last4: "4242", wallet: null,
          } },
        },
      } },
    };
    const owners = { cus_account: "a8b5c1d2-3e4f-4a5b-9c6d-7e8f9a0b1c2d", cus_email: "person@example.com" };
    const lookups = [];
    mock.module("./src/integration/stripe", () => ({ stripe: {
      customers: { async retrieve(id) { return { id, metadata: { userId: owners[id] } }; } },
      invoices: { async retrieve(id, params) {
        lookups.push(id);
        assert.deepEqual(params, { expand: ["payments.data.payment.payment_intent"] });
        if (id === "in_unreachable") throw new Error("Stripe unavailable");
        const attempt_count = id === "in_retried" ? 3 : 2;
        return { id, status: "open", attempt_count, payments: { data: [{ is_default: true, status: "open", ...failedPayment }] } };
      } },
    } }));
    const { captureBillingEvent } = await import("./src/analytics");
    const invoice = { customer: "cus_account", amount_paid: 0, amount_due: 2000, currency: "usd", billing_reason: "subscription_cycle", attempt_count: 2 };
    const send = (id, type, object) => captureBillingEvent({ id: "evt_" + id, created: 1, type, data: { object: { ...invoice, id, ...object } } });
    await send("in_declined", "invoice.payment_failed");
    await send("in_unreachable", "invoice.payment_failed");
    await send("in_retried", "invoice.payment_failed");
    await send("in_not_an_account", "invoice.payment_failed", { customer: "cus_email" });
    await send("in_paid", "invoice.paid", { amount_paid: 2000 });
    assert.deepEqual(lookups, ["in_declined", "in_unreachable", "in_retried"]);
    assert.deepEqual(captured.map((message) => message.distinctId), Array(4).fill(owners.cus_account));
    assert.equal(captured[3].event, "subscription_payment_succeeded");
    assert.equal("decline_class" in captured[3].properties, false);
    const expected = (id, declineClass) => ({
      plan: "pro", amount_paid: 0, amount_due: 2000, currency: "usd", billing_reason: "subscription_cycle",
      attempt_count: 2, stripe_invoice_id: id, decline_class: declineClass, $insert_id: "stripe-event:evt_" + id,
      source: "stripe", surface: "stripe", analytics_schema_version: 1, stripe_event_id: "evt_" + id,
    });
    assert.deepEqual(captured.slice(0, 3).map((message) => message.properties), [
      expected("in_declined", "fraud_suspected"),
      expected("in_unreachable", "unknown"),
      expected("in_retried", "unknown"),
    ]);
    const sent = JSON.stringify(captured);
    for (const cardData of ["4242", "visa", "fp_card", "pm_card", "stolen_card", "Your card was declined."]) {
      assert.ok(!sent.includes(cardData), cardData);
    }
    assert.deepEqual(reported, ["billing_analytics_decline_lookup"]);
  `,
    ],
    {
      cwd: new URL("..", import.meta.url).pathname,
      stdout: "pipe",
      stderr: "pipe",
    },
  );
  const [code, stderr] = await Promise.all([
    child.exited,
    new Response(child.stderr).text(),
  ]);
  expect(stderr).toBe("");
  expect(code).toBe(0);
});

it("answers the webhook promptly when the decline lookup is slow", async () => {
  const child = Bun.spawn(
    [
      process.execPath,
      "--eval",
      `
    import { mock } from "bun:test";
    import assert from "node:assert/strict";
    import { Hono } from "hono";
    import Stripe from "stripe";
    const invoiceLookups = [];
    let releaseInvoice;
    const invoiceHeld = new Promise((resolve) => { releaseInvoice = resolve; });
    const stripeApi = Bun.serve({
      hostname: "127.0.0.1",
      port: 0,
      async fetch(request) {
        const { pathname } = new URL(request.url);
        if (pathname.startsWith("/v1/invoices/")) {
          invoiceLookups.push(pathname);
          await invoiceHeld;
          return Response.json({ id: "in_slow", object: "invoice" });
        }
        return Response.json({ id: "cus_account", object: "customer", metadata: { userId: "a8b5c1d2-3e4f-4a5b-9c6d-7e8f9a0b1c2d" } });
      },
    });
    mock.module("./src/integration/stripe", () => ({
      stripe: new Stripe("sk_test_local", { host: "127.0.0.1", port: stripeApi.port, protocol: "http" }),
    }));
    const captured = [];
    mock.module("posthog-node", () => ({ PostHog: class {
      capture(message) { captured.push(message); }
      async flush() {}
    } }));
    mock.module("./src/env", () => ({ env: { NODE_ENV: "production", POSTHOG_API_KEY: "phc_test" } }));
    mock.module("./src/integration/stripe-sync", () => ({ stripeSync: { async processWebhook() {} } }));
    mock.module("./src/error-reporting", () => ({ captureOperationalError() {} }));
    for (const [path, names] of [
      ["automatic-tax", ["enableAutomaticTaxForEvent"]],
      ["new-customer-alert", ["sendNewCustomerAlert"]],
      ["personal-plan-transition", ["scheduleReplacedPersonalPlanCancellation"]],
      ["referral-rewards", ["issueReferralReward"]],
      ["referral-month-worker", ["recordReferralTrial"]],
      ["subscription-notices", ["sendSubscriptionAcknowledgment"]],
      ["subscription-welcome-email", ["sendSubscriptionWelcomeEmail"]],
      ["trial-emails", ["sendTrialEndingEmail"]],
    ]) mock.module("./src/" + path, () => Object.fromEntries(names.map(name => [name, async () => {}])));
    const { webhook } = await import("./src/routes/webhook");
    const event = { id: "evt_slow", created: 1, type: "invoice.payment_failed", data: { object: { id: "in_slow", customer: "cus_account", amount_paid: 0, amount_due: 2000, currency: "usd", billing_reason: "subscription_cycle", attempt_count: 1 } } };
    const app = new Hono();
    app.use("*", async (c, next) => {
      c.set("stripeEvent", event);
      c.set("stripeRawBody", JSON.stringify(event));
      c.set("stripeSignature", "verified-signature");
      await next();
    });
    app.route("/webhook", webhook);
    const started = performance.now();
    const response = await app.request("/webhook/stripe", { method: "POST" });
    const elapsed = performance.now() - started;
    releaseInvoice();
    stripeApi.stop(true);
    assert.equal(response.status, 200);
    assert.ok(elapsed < 2500, "webhook took " + Math.round(elapsed) + "ms");
    assert.equal(invoiceLookups.length, 1);
    assert.deepEqual(captured.map((message) => message.properties.decline_class), ["unknown"]);
  `,
    ],
    {
      cwd: new URL("..", import.meta.url).pathname,
      stdout: "pipe",
      stderr: "pipe",
      timeout: 10_000,
    },
  );
  const [code, stderr] = await Promise.all([
    child.exited,
    new Response(child.stderr).text(),
  ]);
  expect(stderr).toBe("");
  expect(code).toBe(0);
}, 15_000);
