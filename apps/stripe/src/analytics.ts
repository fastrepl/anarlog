import { PostHog } from "posthog-node";
import Stripe from "stripe";
import { z } from "zod";

import {
  getBillingAnalyticsPayload,
  getDeclineClass,
} from "./analytics-payload";
import {
  getCustomerId,
  getStripeCustomer,
  getUserIdFromCustomer,
} from "./billing-bridge";
import { env } from "./env";
import { captureOperationalError } from "./error-reporting";
import { sendReferralOutcome } from "./referral-analytics";

const posthog = env.POSTHOG_API_KEY
  ? new PostHog(env.POSTHOG_API_KEY, {
      host: "https://us.i.posthog.com",
      flushAt: 1,
      flushInterval: 0,
    })
  : null;

const accountId = z.uuid();

export async function captureBillingEvent(event: Stripe.Event) {
  if (!posthog) {
    return;
  }

  const payload = getBillingAnalyticsPayload(event);
  if (!payload) {
    return;
  }

  const customerId = getCustomerId(event.data.object);
  if (!customerId) {
    return;
  }

  const customer = await getStripeCustomer(customerId);
  if (!customer) {
    return;
  }

  const userId = getUserIdFromCustomer(customer);
  if (!userId || !accountId.safeParse(userId).success) {
    return;
  }

  const properties =
    event.type === "invoice.payment_failed"
      ? {
          ...payload.properties,
          decline_class: await getFailedInvoiceDeclineClass(event.data.object),
        }
      : payload.properties;

  posthog.capture({
    distinctId: userId,
    event: payload.event,
    groups: {
      account: userId,
    },
    timestamp: new Date(event.created * 1000),
    properties: {
      ...properties,
      $insert_id: `stripe-event:${event.id}`,
      source: "stripe",
      surface: "stripe",
      analytics_schema_version: 1,
      stripe_event_id: event.id,
    },
  });
  await posthog.flush();
}

async function getFailedInvoiceDeclineClass(eventInvoice: Stripe.Invoice) {
  try {
    const { stripe } = await import("./integration/stripe");
    // The webhook awaits this optional lookup before acknowledging Stripe.
    const invoice = await stripe.invoices.retrieve(
      eventInvoice.id,
      { expand: ["payments.data.payment.payment_intent"] },
      { timeout: 1_000, maxNetworkRetries: 0 },
    );
    return getDeclineClass(invoice, eventInvoice.attempt_count);
  } catch (error) {
    captureOperationalError(error, {
      operation: "billing_analytics_decline_lookup",
      level: "warning",
    });
    return "unknown";
  }
}

export async function captureTrialEndingEmailSent({
  eventCreated,
  eventId,
  transactionalId,
  trialEnd,
  userId,
}: {
  eventCreated: number;
  eventId: string;
  transactionalId: string;
  trialEnd: number;
  userId: string | null;
}) {
  if (!posthog || !userId) {
    return;
  }

  posthog.capture({
    distinctId: userId,
    event: "trial_ending_email_sent",
    groups: {
      account: userId,
    },
    timestamp: new Date(eventCreated * 1000),
    properties: {
      $insert_id: `stripe-event:${eventId}:trial-ending-email-sent`,
      source: "loops",
      surface: "stripe",
      analytics_schema_version: 1,
      transactional_id: transactionalId,
      trial_end: trialEnd,
      days_until_trial_end: Math.max(
        0,
        Math.ceil((trialEnd - eventCreated) / 86_400),
      ),
    },
  });
  await posthog.flush();
}

export async function captureReferralOutcome({
  event,
  referralId,
  referrerUserId,
  referredUserId,
  timestamp,
}: {
  event: "referral_trial_started" | "referral_reward_applied";
  referralId: string;
  referrerUserId: string;
  referredUserId: string;
  timestamp: Date;
}) {
  return sendReferralOutcome({
    apiKey: env.POSTHOG_API_KEY,
    event,
    referralId,
    referrerUserId,
    referredUserId,
    timestamp,
  });
}
