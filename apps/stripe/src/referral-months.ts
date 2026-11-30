import type pg from "pg";
import type Stripe from "stripe";

import { getCustomerOwner } from "./customer-metadata";

const KNOWN_REFERRAL_ERROR_REASONS = new Set([
  "subscription_requires_review",
  "subscription_changed_before_reward",
  "extension_not_confirmed",
]);

export type ReferralRewardRow = {
  referral_id: string;
  referrer_user_id: string;
  referred_user_id: string | null;
  stripe_customer_id: string | null;
  subscription_id: string | null;
  previous_end: string | number | null;
  target_end: string | number | null;
  attempts: number;
};

export type ReferralRewardState =
  | { kind: "pending" }
  | {
      kind: "prepared";
      subscriptionId: string;
      previousEnd: number;
      targetEnd: number;
    };

export type ReferralRewardTransition =
  | {
      outcome: "prepared";
      subscriptionId: string;
      previousEnd: number;
      targetEnd: number;
    }
  | {
      outcome: "applied";
      subscriptionId: string;
      previousEnd: number;
      targetEnd: number;
    }
  | {
      outcome: "reset_to_pending";
      reason:
        | "subscription_changed_before_reward"
        | "prepared_subscription_ineligible"
        | "prepared_subscription_missing";
      error: Error;
    }
  | {
      outcome: "deferred";
      reason:
        | "customer_ownership_unverifiable"
        | "subscription_requires_review"
        | "subscription_changed_before_reward"
        | "extension_not_confirmed"
        | "provider_or_database_error";
      error: unknown;
    }
  | {
      outcome: "terminal";
      reason:
        | "customer_deleted"
        | "customer_ownership_mismatch"
        | "extension_not_confirmed";
      clearPrepared: boolean;
      error: Error;
    };

export type ReferralErrorReporter = (
  error: unknown,
  options: {
    operation: string;
    level?: "warning" | "error";
    context?: Record<string, null | boolean | number | string>;
  },
) => void;

export type ReferralMonthProcessorDependencies = {
  pool: Pick<pg.Pool, "connect">;
  stripe: Pick<Stripe, "customers" | "subscriptions">;
  captureError: ReferralErrorReporter;
  now?: () => number;
};

export function addCalendarMonth(timestamp: number) {
  const date = new Date(timestamp * 1000);
  const day = date.getUTCDate();
  date.setUTCDate(1);
  date.setUTCMonth(date.getUTCMonth() + 1);
  const lastDay = new Date(
    Date.UTC(date.getUTCFullYear(), date.getUTCMonth() + 1, 0),
  ).getUTCDate();
  date.setUTCDate(Math.min(day, lastDay));
  return Math.floor(date.getTime() / 1000);
}

export function planReferralExtension(
  subscription: Stripe.Subscription,
  prices: string[],
  now: number,
) {
  const item = subscription.items.data[0];
  if (
    subscription.items.data.length !== 1 ||
    !item ||
    item.quantity !== 1 ||
    !prices.includes(item.price.id) ||
    !["month", "year"].includes(item.price.recurring?.interval ?? "") ||
    item.price.recurring?.interval_count !== 1 ||
    !["active", "trialing"].includes(subscription.status) ||
    subscription.cancel_at_period_end ||
    subscription.cancel_at ||
    subscription.schedule ||
    subscription.pending_update ||
    subscription.pause_collection ||
    subscription.billing_mode?.type === "flexible"
  ) {
    throw new Error("subscription_requires_review");
  }
  const previousEnd =
    subscription.status === "trialing"
      ? subscription.trial_end
      : item.current_period_end;
  if (!previousEnd || previousEnd <= now)
    throw new Error("subscription_requires_review");
  return { previousEnd, targetEnd: addCalendarMonth(previousEnd) };
}

export async function applyPreparedReferralExtension({
  subscription,
  prices,
  previousEnd,
  targetEnd,
  referralId,
  now,
  update,
}: {
  subscription: Stripe.Subscription;
  prices: string[];
  previousEnd: number;
  targetEnd: number;
  referralId: string;
  now: number;
  update: (
    id: string,
    params: Stripe.SubscriptionUpdateParams,
    options: Stripe.RequestOptions,
  ) => Promise<Stripe.Subscription>;
}) {
  if (subscription.metadata.referral_last_reward !== referralId) {
    const plan = planReferralExtension(subscription, prices, now);
    if (plan.previousEnd !== previousEnd || plan.targetEnd !== targetEnd)
      throw new Error("subscription_changed_before_reward");
    subscription = await update(
      subscription.id,
      {
        trial_end: targetEnd,
        proration_behavior: "none",
        metadata: {
          referral_extension:
            subscription.status === "active" ||
            subscription.metadata.referral_extension === "true"
              ? "true"
              : "false",
          referral_last_reward: referralId,
        },
      },
      { idempotencyKey: `referral-month:${referralId}` },
    );
  }
  if (
    subscription.trial_end !== targetEnd ||
    subscription.metadata.referral_last_reward !== referralId
  )
    throw new Error("extension_not_confirmed");
  return subscription;
}

export function deriveReferralRewardState(
  row: Pick<
    ReferralRewardRow,
    "subscription_id" | "previous_end" | "target_end"
  >,
): ReferralRewardState {
  if (
    row.subscription_id &&
    row.previous_end != null &&
    row.target_end != null
  ) {
    return {
      kind: "prepared",
      subscriptionId: row.subscription_id,
      previousEnd: Number(row.previous_end),
      targetEnd: Number(row.target_end),
    };
  }
  return { kind: "pending" };
}

function isStripeResourceMissingError(error: unknown) {
  if (!error || typeof error !== "object") return false;
  const candidate = error as { code?: unknown; statusCode?: unknown };
  return candidate.code === "resource_missing" || candidate.statusCode === 404;
}

function classifyFailureReason(
  error: unknown,
): Extract<ReferralRewardTransition, { outcome: "deferred" }>["reason"] {
  if (
    error instanceof Error &&
    KNOWN_REFERRAL_ERROR_REASONS.has(error.message)
  ) {
    return error.message as Extract<
      ReferralRewardTransition,
      { outcome: "deferred" }
    >["reason"];
  }
  return "provider_or_database_error";
}

export async function evaluateReferralRewardTransition(
  reward: ReferralRewardRow,
  state: ReferralRewardState,
  priceIds: string[],
  stripe: Pick<Stripe, "customers" | "subscriptions">,
  now: () => number = () => Math.floor(Date.now() / 1000),
): Promise<ReferralRewardTransition> {
  if (!reward.stripe_customer_id) {
    if (state.kind === "prepared") {
      return {
        outcome: "reset_to_pending",
        reason: "prepared_subscription_missing",
        error: new Error("subscription_requires_review"),
      };
    }
    return {
      outcome: "deferred",
      reason: "subscription_requires_review",
      error: new Error("subscription_requires_review"),
    };
  }

  let customer: Stripe.Customer | Stripe.DeletedCustomer;
  try {
    customer = await stripe.customers.retrieve(reward.stripe_customer_id);
  } catch (error) {
    if (isStripeResourceMissingError(error)) {
      return {
        outcome: "terminal",
        reason: "customer_deleted",
        clearPrepared: true,
        error: new Error("customer_deleted"),
      };
    }
    throw error;
  }

  if (customer.deleted) {
    return {
      outcome: "terminal",
      reason: "customer_deleted",
      clearPrepared: true,
      error: new Error("customer_deleted"),
    };
  }
  const owner = getCustomerOwner(customer.metadata);
  if (owner === null) {
    return {
      outcome: "deferred",
      reason: "customer_ownership_unverifiable",
      error: new Error("customer_ownership_unverifiable"),
    };
  }
  if (owner.kind !== "user" || owner.id !== reward.referrer_user_id) {
    return {
      outcome: "terminal",
      reason: "customer_ownership_mismatch",
      clearPrepared: true,
      error: new Error("customer_ownership_mismatch"),
    };
  }

  if (state.kind === "pending") {
    const subscriptions = await stripe.subscriptions.list({
      customer: reward.stripe_customer_id,
      status: "all",
      limit: 100,
    });
    const eligible = subscriptions.data.filter(
      (s) => s.status === "active" || s.status === "trialing",
    );
    if (subscriptions.has_more || eligible.length !== 1) {
      return {
        outcome: "deferred",
        reason: "subscription_requires_review",
        error: new Error("subscription_requires_review"),
      };
    }
    const subscription = eligible[0];
    let plan: { previousEnd: number; targetEnd: number };
    try {
      plan = planReferralExtension(subscription, priceIds, now());
    } catch (error) {
      return {
        outcome: "deferred",
        reason: "subscription_requires_review",
        error,
      };
    }
    return {
      outcome: "prepared",
      subscriptionId: subscription.id,
      previousEnd: plan.previousEnd,
      targetEnd: plan.targetEnd,
    };
  }

  let subscription: Stripe.Subscription;
  try {
    subscription = await stripe.subscriptions.retrieve(state.subscriptionId);
  } catch (error) {
    if (isStripeResourceMissingError(error)) {
      return {
        outcome: "reset_to_pending",
        reason: "prepared_subscription_missing",
        error: new Error("subscription_changed_before_reward"),
      };
    }
    throw error;
  }

  const ownerCustomer =
    typeof subscription.customer === "string"
      ? subscription.customer
      : subscription.customer.id;
  if (ownerCustomer !== reward.stripe_customer_id) {
    return {
      outcome: "reset_to_pending",
      reason: "prepared_subscription_missing",
      error: new Error("subscription_changed_before_reward"),
    };
  }

  if (subscription.metadata.referral_last_reward === reward.referral_id) {
    if (subscription.trial_end === state.targetEnd) {
      return {
        outcome: "applied",
        subscriptionId: subscription.id,
        previousEnd: state.previousEnd,
        targetEnd: state.targetEnd,
      };
    }
    // Stripe already stamped this referral reward, so clearing prepared state
    // could grant a second month; mark terminal for operator inspection.
    return {
      outcome: "terminal",
      reason: "extension_not_confirmed",
      clearPrepared: false,
      error: new Error("extension_not_confirmed"),
    };
  }

  // Reward was not yet applied to Stripe; if the subscription changed or
  // canceled since Phase 1, clear stale prepared columns and re-evaluate.
  let currentPlan: { previousEnd: number; targetEnd: number };
  try {
    currentPlan = planReferralExtension(subscription, priceIds, now());
  } catch {
    return {
      outcome: "reset_to_pending",
      reason: "prepared_subscription_ineligible",
      error: new Error("subscription_changed_before_reward"),
    };
  }
  if (
    currentPlan.previousEnd !== state.previousEnd ||
    currentPlan.targetEnd !== state.targetEnd
  ) {
    return {
      outcome: "reset_to_pending",
      reason: "subscription_changed_before_reward",
      error: new Error("subscription_changed_before_reward"),
    };
  }

  const applied = await applyPreparedReferralExtension({
    subscription,
    prices: priceIds,
    previousEnd: state.previousEnd,
    targetEnd: state.targetEnd,
    referralId: reward.referral_id,
    now: now(),
    update: (id, params, options) =>
      stripe.subscriptions.update(id, params, options),
  });

  return {
    outcome: "applied",
    subscriptionId: applied.id,
    previousEnd: state.previousEnd,
    targetEnd: state.targetEnd,
  };
}

async function persistReferralRewardTransition(
  client: Pick<pg.PoolClient, "query">,
  reward: ReferralRewardRow,
  transition: ReferralRewardTransition,
) {
  switch (transition.outcome) {
    case "prepared":
      // Commit the absolute target before contacting Stripe so replays cannot
      // grant an extra month.
      await client.query(
        `UPDATE private.referral_month_rewards
         SET subscription_id = $2, previous_end = $3, target_end = $4
         WHERE referral_id = $1 AND applied_at IS NULL`,
        [
          reward.referral_id,
          transition.subscriptionId,
          transition.previousEnd,
          transition.targetEnd,
        ],
      );
      return;
    case "applied":
      await client.query(
        "UPDATE private.referral_month_rewards SET applied_at=now(),last_error=NULL WHERE referral_id=$1",
        [reward.referral_id],
      );
      await client.query(
        `INSERT INTO private.referral_events(event_key,kind,referrer_user_id,referred_user_id,referral_id,details)
         VALUES ($1,'referral_reward_applied',$2,$3,$4,$5) ON CONFLICT DO NOTHING`,
        [
          `reward:${reward.referral_id}`,
          reward.referrer_user_id,
          reward.referred_user_id,
          reward.referral_id,
          JSON.stringify({
            previous_end: transition.previousEnd,
            target_end: transition.targetEnd,
            subscription_id: transition.subscriptionId,
            months: 1,
          }),
        ],
      );
      return;
    case "reset_to_pending":
      await client.query(
        `UPDATE private.referral_month_rewards
         SET subscription_id = NULL,
             previous_end = NULL,
             target_end = NULL,
             attempts = attempts + 1,
             last_error = $2,
             next_attempt_at = CASE
               WHEN attempts = 0 THEN clock_timestamp()
               ELSE clock_timestamp() + make_interval(secs => LEAST(21600, 60 * power(2, LEAST(attempts, 9))::integer))
             END
         WHERE referral_id = $1 AND applied_at IS NULL`,
        [reward.referral_id, transition.reason],
      );
      await client.query(
        `INSERT INTO private.referral_events(event_key,kind,referrer_user_id,referral_id,details)
         VALUES ($1,'referral_reward_retry',$2,$3,$4) ON CONFLICT DO NOTHING`,
        [
          `retry:${reward.referral_id}:${reward.attempts + 1}:${Date.now()}`,
          reward.referrer_user_id,
          reward.referral_id,
          JSON.stringify({
            reason: transition.reason,
            action: "reset_to_pending",
          }),
        ],
      );
      return;
    case "deferred":
      await client.query(
        `UPDATE private.referral_month_rewards
         SET attempts = attempts + 1,
             last_error = $2,
             next_attempt_at = clock_timestamp() + make_interval(secs => LEAST(21600, 60 * power(2, LEAST(attempts, 9))::integer))
         WHERE referral_id = $1 AND applied_at IS NULL`,
        [reward.referral_id, transition.reason],
      );
      await client.query(
        `INSERT INTO private.referral_events(event_key,kind,referrer_user_id,referral_id,details)
         VALUES ($1,'referral_reward_retry',$2,$3,$4) ON CONFLICT DO NOTHING`,
        [
          `retry:${reward.referral_id}:${reward.attempts + 1}:${Date.now()}`,
          reward.referrer_user_id,
          reward.referral_id,
          JSON.stringify({ reason: transition.reason }),
        ],
      );
      return;
    case "terminal":
      await client.query(
        `UPDATE private.referral_month_rewards
         SET subscription_id = CASE WHEN $3 THEN NULL ELSE subscription_id END,
             previous_end = CASE WHEN $3 THEN NULL ELSE previous_end END,
             target_end = CASE WHEN $3 THEN NULL ELSE target_end END,
             attempts = attempts + 1,
             last_error = $2,
             next_attempt_at = 'infinity'::timestamptz
         WHERE referral_id = $1 AND applied_at IS NULL`,
        [
          reward.referral_id,
          `terminal:${transition.reason}`,
          transition.clearPrepared,
        ],
      );
      await client.query(
        `INSERT INTO private.referral_events(event_key,kind,referrer_user_id,referral_id,details)
         VALUES ($1,'referral_reward_terminal',$2,$3,$4) ON CONFLICT DO NOTHING`,
        [
          `terminal:${reward.referral_id}`,
          reward.referrer_user_id,
          reward.referral_id,
          JSON.stringify({ reason: transition.reason }),
        ],
      );
      return;
    default: {
      const exhaustive: never = transition;
      throw new Error(`Unhandled referral reward transition: ${exhaustive}`);
    }
  }
}

export async function processReferralMonthReward(
  deps: ReferralMonthProcessorDependencies,
) {
  const now = deps.now ?? (() => Math.floor(Date.now() / 1000));
  const client = await deps.pool.connect();
  let inTx = false;
  let referralId: string | undefined;
  try {
    const config = (
      await client.query<{
        enabled: boolean;
        activated_at: Date | null;
        price_ids: string[];
      }>(
        "SELECT enabled, activated_at, price_ids FROM private.referral_program WHERE id",
      )
    ).rows[0];
    if (!config?.enabled) return false;

    await client.query(`INSERT INTO private.referral_month_rewards(referral_id)
      SELECT i.id FROM private.referral_invites i JOIN private.referral_trial_starts t ON t.referred_user_id = i.referred_user_id
      WHERE i.reward_policy = 'trial_month' AND t.started_at >= i.claimed_at - interval '5 minutes'
        AND NOT EXISTS (SELECT 1 FROM private.referral_month_rewards r WHERE r.referral_id=i.id)
      ON CONFLICT DO NOTHING`);
    await client.query(`INSERT INTO private.referral_events(event_key,kind,referrer_user_id,referred_user_id,referral_id,occurred_at,details)
      SELECT 'trial:' || i.id, 'referral_trial_started', i.referrer_user_id, i.referred_user_id, i.id, t.started_at,
        jsonb_build_object('subscription_id',t.subscription_id,'stripe_event_id',t.stripe_event_id)
      FROM private.referral_invites i JOIN private.referral_trial_starts t ON t.referred_user_id = i.referred_user_id
      WHERE i.reward_policy = 'trial_month'
        AND NOT EXISTS (SELECT 1 FROM private.referral_events e WHERE e.event_key='trial:' || i.id) ON CONFLICT DO NOTHING`);

    const skippedReferrers: string[] = [];
    let reward: ReferralRewardRow | undefined;
    for (;;) {
      await client.query("BEGIN");
      inTx = true;
      const result = await client.query<ReferralRewardRow>(
        `SELECT r.referral_id, i.referrer_user_id, i.referred_user_id, p.stripe_customer_id,
                r.subscription_id, r.previous_end, r.target_end, r.attempts
         FROM private.referral_month_rewards r
         JOIN private.referral_invites i ON i.id = r.referral_id
         LEFT JOIN public.profiles p ON p.id = i.referrer_user_id
         WHERE r.applied_at IS NULL
           AND r.next_attempt_at <= clock_timestamp()
           AND NOT (i.referrer_user_id = ANY($1::uuid[]))
           AND NOT EXISTS (
             SELECT 1
             FROM private.referral_month_rewards earlier
             JOIN private.referral_invites other ON other.id = earlier.referral_id
             WHERE other.referrer_user_id = i.referrer_user_id
               AND earlier.applied_at IS NULL
               AND earlier.next_attempt_at < 'infinity'::timestamptz
               AND (earlier.created_at, earlier.referral_id) < (r.created_at, r.referral_id)
           )
         ORDER BY r.next_attempt_at, r.created_at, r.referral_id
         LIMIT 1
         FOR UPDATE OF r SKIP LOCKED`,
        [skippedReferrers],
      );
      const candidate = result.rows[0];
      if (!candidate) {
        await client.query("COMMIT");
        inTx = false;
        return false;
      }
      const lock = (
        await client.query<{ locked: boolean }>(
          "SELECT pg_try_advisory_xact_lock(hashtextextended($1,180003)) AS locked",
          [candidate.referrer_user_id],
        )
      ).rows[0];
      if (lock?.locked) {
        reward = candidate;
        break;
      }
      // Another worker holds this referrer's advisory lock; release this
      // transaction and inspect other referrers instead of starving the queue.
      await client.query("ROLLBACK");
      inTx = false;
      skippedReferrers.push(candidate.referrer_user_id);
    }

    referralId = reward.referral_id;
    await client.query("SAVEPOINT referral_reward_work");
    let transition: ReferralRewardTransition;
    try {
      const state = deriveReferralRewardState(reward);
      transition = await evaluateReferralRewardTransition(
        reward,
        state,
        config.price_ids,
        deps.stripe,
        now,
      );
      await persistReferralRewardTransition(client, reward, transition);
      await client.query("COMMIT");
      inTx = false;
    } catch (error) {
      // Keep the row lock and transaction-scoped advisory lock held while
      // recording failure/retry state by rolling back only to the savepoint.
      await client.query("ROLLBACK TO SAVEPOINT referral_reward_work");
      transition = {
        outcome: "deferred",
        reason: classifyFailureReason(error),
        error,
      };
      await persistReferralRewardTransition(client, reward, transition);
      await client.query("COMMIT");
      inTx = false;
      deps.captureError(error, {
        operation: "referral_month_reward",
        context: { referral_id: referralId },
      });
      return false;
    }

    if (transition.outcome === "reset_to_pending") {
      deps.captureError(transition.error, {
        operation: "referral_month_reward",
        level: "warning",
        context: {
          referral_id: referralId,
          transition: transition.outcome,
          reason: transition.reason,
        },
      });
      return reward.attempts === 0;
    }
    if (transition.outcome === "deferred") {
      deps.captureError(transition.error, {
        operation: "referral_month_reward",
        context: {
          referral_id: referralId,
          transition: transition.outcome,
          reason: transition.reason,
        },
      });
      return false;
    }
    if (transition.outcome === "terminal") {
      deps.captureError(transition.error, {
        operation: "referral_month_reward",
        context: {
          referral_id: referralId,
          transition: transition.outcome,
          reason: transition.reason,
        },
      });
      return true;
    }
    return true;
  } catch (error) {
    deps.captureError(error, {
      operation: "referral_month_reward",
      context: { referral_id: referralId ?? null },
    });
    return false;
  } finally {
    if (inTx) {
      try {
        await client.query("ROLLBACK");
        client.release();
      } catch (error) {
        client.release(
          error instanceof Error ? error : new Error("referral_unlock_failed"),
        );
      }
    } else {
      client.release();
    }
  }
}

export async function flushReferralAnalyticsEvents(deps: {
  pool: Pick<pg.Pool, "query">;
  captureReferralOutcome: (args: {
    event: "referral_trial_started" | "referral_reward_applied";
    referralId: string;
    referrerUserId: string;
    referredUserId: string;
    timestamp: Date;
  }) => Promise<boolean>;
  captureError: ReferralErrorReporter;
  limit?: number;
}) {
  const limit = deps.limit ?? 20;
  for (let count = 0; count < limit; count++) {
    // Atomically lease one due event with SKIP LOCKED before talking to PostHog
    // so concurrent workers cannot emit duplicate analytics events.
    const claimed = (
      await deps.pool.query<{
        id: string;
        kind: "referral_trial_started" | "referral_reward_applied";
        referral_id: string;
        referrer_user_id: string;
        referred_user_id: string;
        occurred_at: Date;
      }>(
        `WITH candidate AS (
           SELECT id
           FROM private.referral_events
           WHERE kind IN ('referral_trial_started', 'referral_reward_applied')
             AND NOT (details ? 'analytics_delivered_at')
             AND COALESCE((details->>'analytics_retry_at')::timestamptz, occurred_at) <= clock_timestamp()
           ORDER BY occurred_at, id
           LIMIT 1
           FOR UPDATE SKIP LOCKED
         )
         UPDATE private.referral_events e
         SET details = e.details || jsonb_build_object(
           'analytics_retry_at',
           clock_timestamp() + interval '1 minute'
         )
         FROM candidate
         WHERE e.id = candidate.id
         RETURNING e.id, e.kind, e.referral_id, e.referrer_user_id, e.referred_user_id, e.occurred_at`,
      )
    ).rows[0];
    if (!claimed) return;
    try {
      const delivered = await deps.captureReferralOutcome({
        event: claimed.kind,
        referralId: claimed.referral_id,
        referrerUserId: claimed.referrer_user_id,
        referredUserId: claimed.referred_user_id,
        timestamp: claimed.occurred_at,
      });
      if (!delivered) {
        await deps.pool.query(
          `UPDATE private.referral_events
           SET details = details - 'analytics_retry_at'
           WHERE id = $1 AND NOT (details ? 'analytics_delivered_at')`,
          [claimed.id],
        );
        return;
      }
      await deps.pool.query(
        `UPDATE private.referral_events
         SET details = (details - 'analytics_retry_at') || jsonb_build_object('analytics_delivered_at', clock_timestamp())
         WHERE id = $1`,
        [claimed.id],
      );
    } catch (error) {
      await deps.pool.query(
        `UPDATE private.referral_events
         SET details = details || jsonb_build_object('analytics_retry_at', clock_timestamp() + interval '1 minute')
         WHERE id = $1 AND NOT (details ? 'analytics_delivered_at')`,
        [claimed.id],
      );
      deps.captureError(error, { operation: "referral_analytics" });
    }
  }
}
