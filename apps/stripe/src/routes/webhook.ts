import { type Context, Hono } from "hono";
import type Stripe from "stripe";

import { captureBillingEvent, captureTrialEndingEmailSent } from "../analytics";
import { enableAutomaticTaxForEvent } from "../automatic-tax";
import { syncBillingBridge } from "../billing-bridge";
import { withDatabaseRetry } from "../database-retry";
import { env } from "../env";
import { captureOperationalError } from "../error-reporting";
import type { AppBindings } from "../hono-bindings";
import { stripeSync } from "../integration/stripe-sync";
import { sendNewCustomerAlert } from "../new-customer-alert";
import { scheduleReplacedPersonalPlanCancellation } from "../personal-plan-transition";
import { recordReferralTrial } from "../referral-month-worker";
import { issueReferralReward } from "../referral-rewards";
import { sendSubscriptionAcknowledgment } from "../subscription-notices";
import { sendSubscriptionWelcomeEmail } from "../subscription-welcome-email";
import { sendTrialEndingEmail } from "../trial-emails";

type Report = Parameters<typeof captureOperationalError>[1];

type StageOutcome =
  | { kind: "next" }
  | { kind: "dev_log"; error: unknown }
  | { kind: "swallow"; error: unknown; report: Report }
  | { kind: "fatal"; error: unknown; report: Report; response: string };

type Stage = {
  run: (c: Context<AppBindings>) => Promise<StageOutcome>;
  fail: (error: unknown, event: Stripe.Event) => StageOutcome;
};

const next: StageOutcome = { kind: "next" };

const step =
  (run: (event: Stripe.Event) => Promise<unknown>) =>
  async (c: Context<AppBindings>) => {
    await run(c.var.stripeEvent);
    return next;
  };

const fatal =
  (operation: string, response: string, extra?: Omit<Report, "operation">) =>
  (error: unknown, event: Stripe.Event): StageOutcome => ({
    kind: "fatal",
    error,
    response,
    report: { operation, tags: { event_type: event.type }, ...extra },
  });

const swallow =
  (operation: string, extra?: Omit<Report, "operation">) =>
  (error: unknown, event: Stripe.Event): StageOutcome => ({
    kind: "swallow",
    error,
    report: { operation, tags: { event_type: event.type }, ...extra },
  });

const stages: Stage[] = [
  {
    run: (c) =>
      withDatabaseRetry(() =>
        stripeSync.processWebhook(c.var.stripeRawBody, c.var.stripeSignature),
      ).then(() => next),
    fail: (error, event) => {
      if (env.NODE_ENV !== "production") return { kind: "dev_log", error };
      if (
        error instanceof Error &&
        error.message === "Unhandled webhook event"
      ) {
        return swallow("stripe_webhook_unhandled_event", {
          level: "warning",
          tags: {
            webhook: "stripe",
            event_type: event.type,
            api_version: event.api_version ?? "unknown",
          },
        })(error, event);
      }
      return fatal("stripe_webhook_process", "stripe_sync_failed", {
        context: { api_version: event.api_version },
      })(error, event);
    },
  },
  {
    run: step(syncBillingBridge),
    fail: fatal("billing_bridge_sync", "billing_bridge_sync_failed"),
  },
  {
    run: step(scheduleReplacedPersonalPlanCancellation),
    fail: fatal("personal_plan_transition", "personal_plan_transition_failed"),
  },
  {
    run: step(enableAutomaticTaxForEvent),
    fail: swallow("automatic_tax_enable", { level: "warning" }),
  },
  {
    run: step(recordReferralTrial),
    fail: fatal("referral_reward_issue", "referral_reward_failed"),
  },
  {
    run: step(issueReferralReward),
    fail: fatal("referral_reward_issue", "referral_reward_failed"),
  },
  {
    run: step(captureBillingEvent),
    fail: swallow("billing_analytics_capture", { level: "warning" }),
  },
  {
    run: async (c) => {
      const event = c.var.stripeEvent;
      const acknowledgment = await sendSubscriptionAcknowledgment(event);
      if (acknowledgment?.state === "needs_review") {
        return swallow("subscription_acknowledgment_needs_review", {
          context: { delivery_key: acknowledgment.key },
        })(
          new Error(
            `Subscription email delivery requires review: ${acknowledgment.key}`,
          ),
          event,
        );
      }
      if (acknowledgment?.state === "retryable_failed") {
        return fatal(
          "subscription_acknowledgment_send",
          "subscription_acknowledgment_failed",
          { context: { delivery_key: acknowledgment.key } },
        )(acknowledgment.error, event);
      }
      return next;
    },
    fail: fatal(
      "subscription_acknowledgment_send",
      "subscription_acknowledgment_failed",
    ),
  },
  {
    run: step(sendSubscriptionWelcomeEmail),
    fail: swallow("subscription_welcome_email_send"),
  },
  {
    run: async (c) => {
      const event = c.var.stripeEvent;
      const receipt = await sendTrialEndingEmail(event);
      if (!receipt) return next;
      try {
        await captureTrialEndingEmailSent({
          eventCreated: event.created,
          eventId: event.id,
          ...receipt,
        });
        return next;
      } catch (error) {
        return swallow("trial_email_analytics_capture", { level: "warning" })(
          error,
          event,
        );
      }
    },
    fail: swallow("trial_email_send"),
  },
  {
    run: step(sendNewCustomerAlert),
    fail: swallow("new_customer_alert_send", { level: "warning" }),
  },
];

export const webhook = new Hono<AppBindings>();

webhook.post("/stripe", async (c) => {
  for (const stage of stages) {
    const outcome = await stage
      .run(c)
      .catch((error) => stage.fail(error, c.var.stripeEvent));
    switch (outcome.kind) {
      case "next":
        break;
      case "dev_log":
        console.error(outcome.error);
        break;
      case "swallow":
        captureOperationalError(outcome.error, outcome.report);
        break;
      case "fatal":
        captureOperationalError(outcome.error, outcome.report);
        return c.json({ error: outcome.response }, 500);
      default:
        return outcome satisfies never;
    }
  }

  return c.json({ ok: true }, 200);
});
