import { Hono } from "hono";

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

export const webhook = new Hono<AppBindings>();

webhook.post("/stripe", async (c) => {
  const stripeEvent = c.get("stripeEvent");
  const rawBody = c.get("stripeRawBody");
  const signature = c.get("stripeSignature");

  try {
    await withDatabaseRetry(() =>
      stripeSync.processWebhook(rawBody, signature),
    );
  } catch (error) {
    if (env.NODE_ENV !== "production") {
      console.error(error);
    } else {
      if (
        error instanceof Error &&
        error.message === "Unhandled webhook event"
      ) {
        captureOperationalError(error, {
          operation: "stripe_webhook_unhandled_event",
          level: "warning",
          tags: {
            webhook: "stripe",
            event_type: stripeEvent.type,
            api_version: stripeEvent.api_version ?? "unknown",
          },
        });
      } else {
        captureOperationalError(error, {
          operation: "stripe_webhook_process",
          tags: {
            event_type: stripeEvent.type,
          },
          context: {
            api_version: stripeEvent.api_version,
          },
        });
        return c.json({ error: "stripe_sync_failed" }, 500);
      }
    }
  }

  try {
    await syncBillingBridge(stripeEvent);
  } catch (error) {
    captureOperationalError(error, {
      operation: "billing_bridge_sync",
      tags: { event_type: stripeEvent.type },
    });
    return c.json({ error: "billing_bridge_sync_failed" }, 500);
  }

  try {
    await scheduleReplacedPersonalPlanCancellation(stripeEvent);
  } catch (error) {
    captureOperationalError(error, {
      operation: "personal_plan_transition",
      tags: { event_type: stripeEvent.type },
    });
    return c.json({ error: "personal_plan_transition_failed" }, 500);
  }

  try {
    await enableAutomaticTaxForEvent(stripeEvent);
  } catch (error) {
    captureOperationalError(error, {
      operation: "automatic_tax_enable",
      level: "warning",
      tags: { event_type: stripeEvent.type },
    });
  }

  try {
    await recordReferralTrial(stripeEvent);
    await issueReferralReward(stripeEvent);
  } catch (error) {
    captureOperationalError(error, {
      operation: "referral_reward_issue",
      tags: { event_type: stripeEvent.type },
    });
    return c.json({ error: "referral_reward_failed" }, 500);
  }

  try {
    await captureBillingEvent(stripeEvent);
  } catch (error) {
    captureOperationalError(error, {
      operation: "billing_analytics_capture",
      level: "warning",
      tags: {
        event_type: stripeEvent.type,
      },
    });
  }

  try {
    const acknowledgment = await sendSubscriptionAcknowledgment(stripeEvent);
    if (acknowledgment?.state === "needs_review") {
      captureOperationalError(
        new Error(
          `Subscription email delivery requires review: ${acknowledgment.key}`,
        ),
        {
          operation: "subscription_acknowledgment_needs_review",
          tags: { event_type: stripeEvent.type },
          context: { delivery_key: acknowledgment.key },
        },
      );
    } else if (acknowledgment?.state === "retryable_failed") {
      captureOperationalError(acknowledgment.error, {
        operation: "subscription_acknowledgment_send",
        tags: { event_type: stripeEvent.type },
        context: { delivery_key: acknowledgment.key },
      });
      return c.json({ error: "subscription_acknowledgment_failed" }, 500);
    }
  } catch (error) {
    captureOperationalError(error, {
      operation: "subscription_acknowledgment_send",
      tags: { event_type: stripeEvent.type },
    });
    return c.json({ error: "subscription_acknowledgment_failed" }, 500);
  }

  try {
    await sendSubscriptionWelcomeEmail(stripeEvent);
  } catch (error) {
    captureOperationalError(error, {
      operation: "subscription_welcome_email_send",
      tags: {
        event_type: stripeEvent.type,
      },
    });
  }

  try {
    const receipt = await sendTrialEndingEmail(stripeEvent);
    if (receipt) {
      try {
        await captureTrialEndingEmailSent({
          eventCreated: stripeEvent.created,
          eventId: stripeEvent.id,
          ...receipt,
        });
      } catch (error) {
        captureOperationalError(error, {
          operation: "trial_email_analytics_capture",
          level: "warning",
          tags: {
            event_type: stripeEvent.type,
          },
        });
      }
    }
  } catch (error) {
    captureOperationalError(error, {
      operation: "trial_email_send",
      tags: {
        event_type: stripeEvent.type,
      },
    });
  }

  try {
    await sendNewCustomerAlert(stripeEvent);
  } catch (error) {
    captureOperationalError(error, {
      operation: "new_customer_alert_send",
      level: "warning",
      tags: {
        event_type: stripeEvent.type,
      },
    });
  }

  return c.json({ ok: true }, 200);
});
