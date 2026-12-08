import Stripe from "stripe";

type BillingAnalyticsPayload = {
  event: string;
  properties: Record<string, boolean | number | string | null>;
};

export function getBillingAnalyticsPayload(
  event: Stripe.Event,
): BillingAnalyticsPayload | null {
  switch (event.type) {
    case "checkout.session.completed": {
      const session = event.data.object as Stripe.Checkout.Session;
      return {
        event: "checkout_completed",
        properties: {
          checkout_type: session.metadata?.["checkout_type"] ?? "paid",
          entry_source: session.metadata?.["source"] ?? "unknown",
          amount_total: session.amount_total,
          currency: session.currency,
        },
      };
    }
    case "checkout.session.expired": {
      const session = event.data.object as Stripe.Checkout.Session;
      return {
        event: "checkout_abandoned",
        properties: {
          checkout_type: session.metadata?.["checkout_type"] ?? "paid",
          entry_source: session.metadata?.["source"] ?? "unknown",
        },
      };
    }
    case "customer.subscription.created": {
      const subscription = event.data.object as Stripe.Subscription;
      return subscriptionPayload(
        subscription.status === "trialing"
          ? "trial_started"
          : "subscription_activated",
        subscription,
      );
    }
    case "customer.subscription.updated": {
      const subscription = event.data.object as Stripe.Subscription;
      const previous = event.data.previous_attributes as
        | {
            status?: string;
            cancel_at_period_end?: boolean;
            items?: unknown;
          }
        | undefined;

      if (
        subscription.status === "active" &&
        previous?.status === "trialing" &&
        subscription.metadata?.referral_extension !== "true"
      ) {
        return subscriptionPayload("subscription_activated", subscription);
      }
      if (
        previous?.cancel_at_period_end === false &&
        subscription.cancel_at_period_end
      ) {
        return subscriptionPayload(
          "subscription_cancel_scheduled",
          subscription,
        );
      }
      if (
        previous?.cancel_at_period_end === true &&
        !subscription.cancel_at_period_end
      ) {
        return subscriptionPayload("subscription_resumed", subscription);
      }
      if (previous?.items !== undefined) {
        return subscriptionPayload("subscription_plan_changed", subscription);
      }

      return null;
    }
    case "customer.subscription.deleted":
      return subscriptionPayload(
        "subscription_canceled",
        event.data.object as Stripe.Subscription,
      );
    case "invoice.paid": {
      const invoice = event.data.object as Stripe.Invoice;
      if (invoice.amount_paid <= 0) {
        return null;
      }
      return invoicePayload("subscription_payment_succeeded", invoice);
    }
    case "invoice.payment_failed":
      return invoicePayload(
        "subscription_payment_failed",
        event.data.object as Stripe.Invoice,
      );
    default:
      return null;
  }
}

function subscriptionPayload(
  event: string,
  subscription: Stripe.Subscription,
): BillingAnalyticsPayload {
  const price = subscription.items.data[0]?.price;
  return {
    event,
    properties: {
      plan: "pro",
      status: subscription.status,
      interval: price?.recurring?.interval ?? "unknown",
      price_id: price?.id ?? "unknown",
      checkout_type: subscription.metadata?.["checkout_type"] ?? "unknown",
      entry_source: subscription.metadata?.["source"] ?? "unknown",
      cancel_at_period_end: subscription.cancel_at_period_end,
      trial_end: subscription.trial_end,
    },
  };
}

function invoicePayload(
  event: string,
  invoice: Stripe.Invoice,
): BillingAnalyticsPayload {
  return {
    event,
    properties: getInvoiceAnalyticsProperties(invoice),
  };
}

export function getInvoiceAnalyticsProperties(invoice: Stripe.Invoice) {
  return {
    plan: "pro",
    amount_paid: invoice.amount_paid,
    amount_due: invoice.amount_due,
    currency: invoice.currency,
    billing_reason: invoice.billing_reason,
    attempt_count: invoice.attempt_count,
    stripe_invoice_id: invoice.id,
  };
}

const DECLINE_CODES_BY_CLASS = {
  insufficient_funds: [
    "insufficient_funds",
    "card_velocity_exceeded",
    "withdrawal_count_limit_exceeded",
  ],
  expired_card: ["expired_card"],
  authentication_required: [
    "authentication_required",
    "authentication_not_handled",
    "mobile_device_authentication_required",
    "payment_intent_authentication_failure",
  ],
  incorrect_details: [
    "incorrect_address",
    "incorrect_cvc",
    "incorrect_number",
    "incorrect_pin",
    "incorrect_zip",
    "invalid_cvc",
    "invalid_expiry_month",
    "invalid_expiry_year",
    "invalid_number",
    "invalid_pin",
  ],
  fraud_suspected: [
    "fraudulent",
    "lost_card",
    "merchant_blacklist",
    "pickup_card",
    "security_violation",
    "stolen_card",
  ],
  processing_error: [
    "approve_with_id",
    "issuer_not_available",
    "processing_error",
    "reenter_transaction",
    "try_again_later",
  ],
  generic_decline: [
    "call_issuer",
    "card_declined",
    "card_not_supported",
    "currency_not_supported",
    "do_not_honor",
    "generic_decline",
    "not_permitted",
    "restricted_card",
    "transaction_not_allowed",
  ],
};

const declineClassByCode = new Map(
  Object.entries(DECLINE_CODES_BY_CLASS).flatMap(([declineClass, codes]) =>
    codes.map((code) => [code, declineClass] as const),
  ),
);

// Expects `payments.data.payment.payment_intent` expanded. Only the class
// leaves this function: decline codes, messages and card details stay here.
// The invoice is retrieved after the webhook, so it is "unknown" once paid or
// when its retry count differs from the event's. Stripe doesn't count every
// manual retry, so the class is best-effort. An invoice can hold several
// payments, so only an unpaid attempt with an error is classified.
export function getDeclineClass(
  invoice: Stripe.Invoice,
  eventAttemptCount: number,
) {
  if (
    invoice.status === "paid" ||
    invoice.attempt_count !== eventAttemptCount
  ) {
    return "unknown";
  }

  const payments = invoice.payments?.data ?? [];
  if (payments.length === 0) {
    return "no_payment_method";
  }

  const openIntents = payments.flatMap(({ is_default, status, payment }) =>
    status === "open" &&
    typeof payment.payment_intent === "object" &&
    payment.payment_intent.status !== "succeeded"
      ? [{ isDefault: is_default, intent: payment.payment_intent }]
      : [],
  );
  const failed = openIntents.filter(({ intent }) => intent.last_payment_error);
  if (failed.length === 0) {
    return openIntents.length === 1 && !openIntents[0]?.intent.payment_method
      ? "no_payment_method"
      : "unknown";
  }

  const attempt =
    failed.length === 1 ? failed[0] : failed.find(({ isDefault }) => isDefault);
  const error = attempt?.intent.last_payment_error;
  if (!error) {
    return "unknown";
  }

  return (
    declineClassByCode.get(error.decline_code ?? "") ??
    declineClassByCode.get(error.code ?? "") ??
    (error.type === "card_error" ? "generic_decline" : "other")
  );
}
