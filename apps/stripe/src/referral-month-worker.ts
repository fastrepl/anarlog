import pg from "pg";
import type Stripe from "stripe";

import { captureReferralOutcome } from "./analytics";
import { getCustomerOwner, isAutumnManagedCustomer } from "./customer-metadata";
import { env } from "./env";
import { captureOperationalError } from "./error-reporting";
import { stripe } from "./integration/stripe";
import {
  flushReferralAnalyticsEvents,
  processReferralMonthReward,
} from "./referral-months";

const pool = new pg.Pool({
  connectionString: env.DATABASE_URL,
  max: 3,
  connectionTimeoutMillis: 10_000,
});
pool.on("error", (error) =>
  captureOperationalError(error, { operation: "referral_database" }),
);

export async function recordReferralTrial(event: Stripe.Event) {
  if (event.type !== "customer.subscription.created") return;
  const subscription = event.data.object as Stripe.Subscription;
  if (
    subscription.status !== "trialing" ||
    !subscription.trial_start ||
    !subscription.trial_end ||
    subscription.metadata.referral_extension === "true"
  )
    return;
  const config = await pool.query(
    "SELECT enabled, activated_at, price_ids FROM private.referral_program WHERE id",
  );
  const program = config.rows[0];
  if (
    !program?.activated_at ||
    subscription.items.data.length !== 1 ||
    !program.price_ids.includes(subscription.items.data[0].price.id)
  )
    return;
  const customerId =
    typeof subscription.customer === "string"
      ? subscription.customer
      : subscription.customer.id;
  const customer = await stripe.customers.retrieve(customerId);
  if (customer.deleted || isAutumnManagedCustomer(customer.metadata)) return;
  const owner = getCustomerOwner(customer.metadata);
  if (owner?.kind !== "user") return;
  await pool.query(
    `INSERT INTO private.referral_trial_starts
    (referred_user_id, subscription_id, stripe_event_id, started_at, ends_at)
    VALUES ($1,$2,$3,to_timestamp($4),to_timestamp($5)) ON CONFLICT DO NOTHING`,
    [
      owner.id,
      subscription.id,
      event.id,
      subscription.trial_start,
      subscription.trial_end,
    ],
  );
}

async function processReward() {
  return processReferralMonthReward({
    pool,
    stripe,
    captureError: captureOperationalError,
  });
}

export async function flushReferralAnalytics() {
  return flushReferralAnalyticsEvents({
    pool,
    captureReferralOutcome,
    captureError: captureOperationalError,
  });
}

export function startReferralMonthWorker() {
  let stopped = false;
  let timer: ReturnType<typeof setTimeout> | undefined;
  let running: Promise<void>;
  const run = async () => {
    try {
      for (let count = 0; count < 20 && !stopped; count++)
        if (!(await processReward())) break;
      await flushReferralAnalytics();
    } catch (error) {
      captureOperationalError(error, { operation: "referral_month_worker" });
    }
    if (!stopped)
      timer = setTimeout(() => {
        running = run();
      }, 15_000);
  };
  running = run();
  return async () => {
    stopped = true;
    clearTimeout(timer);
    await running;
    await pool.end();
  };
}
