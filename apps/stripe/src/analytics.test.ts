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
  const invoiceWith = (paymentIntent?: Record<string, unknown>) =>
    ({
      payments: {
        data: paymentIntent
          ? [
              {
                payment: {
                  type: "payment_intent",
                  payment_intent: paymentIntent,
                },
              },
            ]
          : [],
      },
    }) as unknown as Stripe.Invoice;
  const declined = (lastPaymentError: Record<string, unknown>) =>
    invoiceWith({ payment_method: null, last_payment_error: lastPaymentError });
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
      invoiceWith({ payment_method: null, last_payment_error: null }),
    ],
  ] as const)("maps %s to %s", (_label, expected, invoice) => {
    expect(getDeclineClass(invoice)).toBe(expected);
  });
});

it("sends subscription_payment_failed with only a decline class, even when the Stripe lookup fails", async () => {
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
    mock.module("./src/integration/stripe", () => ({ stripe: {
      customers: { async retrieve(id) { return { id, metadata: { userId: "user_1" } }; } },
      invoices: { async retrieve(id, params) {
        assert.deepEqual(params, { expand: ["payments.data.payment.payment_intent"] });
        if (id === "in_unreachable") throw new Error("Stripe unavailable");
        return { id, payments: { data: [failedPayment] } };
      } },
    } }));
    const { captureBillingEvent } = await import("./src/analytics");
    const invoice = { customer: "cus_1", amount_paid: 0, amount_due: 2000, currency: "usd", billing_reason: "subscription_cycle", attempt_count: 2 };
    for (const id of ["in_declined", "in_unreachable"]) {
      await captureBillingEvent({ id: "evt_" + id, created: 1, type: "invoice.payment_failed", data: { object: { ...invoice, id } } });
    }
    const expected = (id, declineClass) => ({
      plan: "pro", amount_paid: 0, amount_due: 2000, currency: "usd", billing_reason: "subscription_cycle",
      attempt_count: 2, stripe_invoice_id: id, decline_class: declineClass, $insert_id: "stripe-event:evt_" + id,
      source: "stripe", surface: "stripe", analytics_schema_version: 1, stripe_event_id: "evt_" + id,
    });
    assert.deepEqual(captured.map((message) => message.properties), [
      expected("in_declined", "fraud_suspected"),
      expected("in_unreachable", "unknown"),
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
