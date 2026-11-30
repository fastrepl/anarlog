import { PGlite } from "@electric-sql/pglite";
import { describe, expect, test } from "bun:test";
import { readFileSync } from "node:fs";
import type pg from "pg";
import type Stripe from "stripe";

import {
  addCalendarMonth,
  applyPreparedReferralExtension,
  flushReferralAnalyticsEvents,
  planReferralExtension,
  processReferralMonthReward,
} from "./referral-months";

const epoch = (value: string) => Date.parse(value) / 1000;
const now = epoch("2026-10-05T00:00:00Z");
function subscription(interval = "month") {
  return {
    id: "sub_personal",
    customer: "cus_personal",
    status: "active",
    metadata: {},
    items: {
      data: [
        {
          quantity: 1,
          current_period_end: epoch("2026-10-31T09:00:00Z"),
          price: {
            id: "price_pro",
            recurring: { interval, interval_count: 1 },
          },
        },
      ],
    },
  } as unknown as Stripe.Subscription;
}

test("calendar extensions preserve paid time on monthly and annual plans, including leap-day boundaries", () => {
  for (const interval of ["month", "year"]) {
    const plan = planReferralExtension(
      subscription(interval),
      ["price_pro"],
      now,
    );
    expect(plan.targetEnd).toBe(epoch("2026-11-30T09:00:00Z"));
  }
  expect(addCalendarMonth(epoch("2028-01-31T09:00:00Z"))).toBe(
    epoch("2028-02-29T09:00:00Z"),
  );
});

test("a Stripe success followed by a database failure can be replayed without granting an extra month", async () => {
  let live = subscription();
  const plan = planReferralExtension(live, ["price_pro"], now);
  const update = async (
    _id: string,
    params: Stripe.SubscriptionUpdateParams,
  ) => {
    live = {
      ...live,
      status: "trialing",
      trial_end: params.trial_end as number,
      metadata: params.metadata as Record<string, string>,
    };
    return live;
  };
  const args = {
    prices: ["price_pro"],
    ...plan,
    referralId: "reward-1",
    now,
    update,
  };
  await applyPreparedReferralExtension({ ...args, subscription: live });
  // The persisted target survives a crash; the second attempt reads Stripe's receipt.
  await applyPreparedReferralExtension({
    ...args,
    subscription: live,
    update: async () => {
      throw new Error("must not issue a second reward");
    },
  });
  expect(live.trial_end).toBe(epoch("2026-11-30T09:00:00Z"));
  for (const id of ["reward-2", "reward-3"]) {
    await applyPreparedReferralExtension({
      subscription: live,
      prices: ["price_pro"],
      ...planReferralExtension(live, ["price_pro"], now),
      referralId: id,
      now,
      update,
    });
  }
  expect(live.trial_end).toBe(epoch("2027-01-30T09:00:00Z"));
});

test("changed, team-sized, canceled, scheduled and unsupported subscriptions cannot be automatically extended", async () => {
  for (const patch of [
    { cancel_at_period_end: true },
    { schedule: "sub_sched" },
    { status: "past_due" },
    { billing_mode: { type: "flexible" } },
    { items: { data: [{ ...subscription().items.data[0], quantity: 5 }] } },
  ]) {
    expect(() =>
      planReferralExtension(
        { ...subscription(), ...patch } as Stripe.Subscription,
        ["price_pro"],
        now,
      ),
    ).toThrow();
  }
  const original = planReferralExtension(subscription(), ["price_pro"], now);
  const changed = subscription();
  changed.items.data[0].current_period_end += 86400;
  await expect(
    applyPreparedReferralExtension({
      subscription: changed,
      prices: ["price_pro"],
      ...original,
      referralId: "a",
      now,
      update: async () => {
        throw new Error("must not change billing");
      },
    }),
  ).rejects.toThrow("subscription_changed_before_reward");
});

test("cardless trial referrals extend the existing trial without turning it into a paid extension", async () => {
  const trial = {
    ...subscription(),
    status: "trialing",
    trial_end: epoch("2026-10-08T09:00:00Z"),
    trial_settings: { end_behavior: { missing_payment_method: "pause" } },
  } as Stripe.Subscription;
  const plan = planReferralExtension(trial, ["price_pro"], now);
  const extended = await applyPreparedReferralExtension({
    subscription: trial,
    prices: ["price_pro"],
    ...plan,
    referralId: "trial-reward",
    now,
    update: async (_id, params) => ({
      ...trial,
      trial_end: params.trial_end as number,
      metadata: params.metadata as Record<string, string>,
    }),
  });
  expect(extended.trial_end).toBe(epoch("2026-11-08T09:00:00Z"));
  expect(extended.metadata.referral_extension).toBe("false");
  expect(extended.trial_settings?.end_behavior.missing_payment_method).toBe(
    "pause",
  );
  expect(() =>
    planReferralExtension({ ...trial, trial_end: now - 1 }, ["price_pro"], now),
  ).toThrow();
});

async function createReferralDb() {
  const db = new PGlite();
  await db.exec(`CREATE SCHEMA auth; CREATE SCHEMA private; CREATE SCHEMA stripe; CREATE SCHEMA extensions;
    CREATE ROLE anon; CREATE ROLE authenticated; CREATE ROLE service_role BYPASSRLS; CREATE ROLE supabase_auth_admin;
    CREATE TABLE auth.users(id uuid PRIMARY KEY,is_anonymous boolean DEFAULT false,created_at timestamptz DEFAULT now(),email_confirmed_at timestamptz DEFAULT now());
    CREATE FUNCTION auth.uid() RETURNS uuid LANGUAGE sql AS $$ SELECT nullif(current_setting('test.uid',true),'')::uuid $$;
    CREATE FUNCTION extensions.gen_random_bytes(n integer) RETURNS bytea LANGUAGE sql AS $$ SELECT decode(substr(md5(random()::text),1,n*2),'hex') $$;
    CREATE TABLE public.profiles(id uuid PRIMARY KEY REFERENCES auth.users(id),stripe_customer_id text);
    CREATE TABLE private.account_deletion_jobs(owner_user_id uuid);
    CREATE TABLE public.workspaces(id uuid, stripe_customer_id text,kind text,deleted_at timestamptz,created_at timestamptz);
    CREATE TABLE public.workspace_memberships(workspace_id uuid,user_id uuid,deleted_at timestamptz);
    CREATE TABLE stripe.subscriptions(id text PRIMARY KEY,customer text,status text,metadata jsonb DEFAULT '{}',trial_end jsonb,default_payment_method text);
    CREATE TABLE stripe.subscription_items(id text,subscription text,price text);
    CREATE TABLE stripe.customers(id text,email text,name text,invoice_settings jsonb,default_source text);
    CREATE FUNCTION public.custom_access_token_hook(event jsonb) RETURNS jsonb LANGUAGE sql AS $$ SELECT event $$;
    GRANT USAGE ON SCHEMA auth,public,private TO authenticated,supabase_auth_admin;
    GRANT EXECUTE ON FUNCTION auth.uid() TO authenticated;`);
  for (const migration of [
    "20260812160000_referrals.sql",
    "20260911120000_referrals_workspace_eligibility.sql",
    "20261005020924_referral_reward_fourteen_dollars.sql",
    "20261005060000_referral_trial_months.sql",
    "20261005135631_referral_trial_inviter_eligibility.sql",
  ]) {
    await db.exec(
      readFileSync(
        new URL(`../../../supabase/migrations/${migration}`, import.meta.url),
        "utf8",
      ),
    );
  }
  await db.exec(
    "UPDATE private.referral_program SET price_ids=ARRAY['price_pro'],enabled=true",
  );
  return db;
}

describe("referral reward state machine", () => {
  test("canceling or changing a prepared subscription clears prepared columns and applies to the replacement subscription", async () => {
    const db = await createReferralDb();
    try {
      const referrer = "00000000-0000-0000-0000-000000000011";
      const friend = "00000000-0000-0000-0000-000000000012";
      const referralId = "00000000-0000-0000-0000-000000000013";
      await db.query("INSERT INTO auth.users(id) VALUES ($1),($2)", [
        referrer,
        friend,
      ]);
      await db.query(
        "INSERT INTO public.profiles(id,stripe_customer_id) VALUES ($1,'cus_ref'),($2,'cus_friend')",
        [referrer, friend],
      );
      await db.query(
        `INSERT INTO private.referral_invites(id,referrer_user_id,slot,code,referred_user_id,claimed_at,reward_policy)
         VALUES ($1,$2,1,'aaaaaaaaaaaaaaaaaaaaaaaa',$3,now(),'trial_month')`,
        [referralId, referrer, friend],
      );
      await db.query(
        "INSERT INTO private.referral_month_rewards(referral_id) VALUES ($1)",
        [referralId],
      );

      let sub1 = {
        ...subscription(),
        id: "sub_1",
        customer: "cus_ref",
      } as Stripe.Subscription;
      let sub2: Stripe.Subscription | undefined;
      const subscriptions = new Map<string, Stripe.Subscription>([
        ["sub_1", sub1],
      ]);
      const stripe = {
        customers: {
          retrieve: async (id: string) => ({
            id,
            metadata: { userId: referrer },
          }),
        },
        subscriptions: {
          list: async () => ({
            data: [...subscriptions.values()],
            has_more: false,
          }),
          retrieve: async (id: string) => subscriptions.get(id)!,
          update: async (
            id: string,
            params: Stripe.SubscriptionUpdateParams,
          ) => {
            const current = subscriptions.get(id)!;
            const updated = {
              ...current,
              status: "trialing",
              trial_end: params.trial_end as number,
              metadata: params.metadata as Record<string, string>,
            } as Stripe.Subscription;
            subscriptions.set(id, updated);
            return updated;
          },
        },
      } as unknown as Pick<Stripe, "customers" | "subscriptions">;
      const pool = {
        connect: async () => ({
          query: (sql: string, params?: unknown[]) => db.query(sql, params),
          release() {},
        }),
      } as unknown as Pick<pg.Pool, "connect">;
      const errors: unknown[] = [];

      // Phase 1: prepares sub_1.
      expect(
        await processReferralMonthReward({
          pool,
          stripe,
          captureError: (e) => errors.push(e),
          now: () => now,
        }),
      ).toBe(true);

      // Between Phase 1 and Phase 2, sub_1 cancels and sub_2 replaces it.
      sub1 = { ...sub1, status: "canceled" } as Stripe.Subscription;
      subscriptions.set("sub_1", sub1);
      sub2 = {
        ...subscription(),
        id: "sub_2",
        customer: "cus_ref",
      } as Stripe.Subscription;
      sub2.items.data[0].current_period_end = epoch("2026-11-15T09:00:00Z");
      subscriptions.set("sub_2", sub2);

      // Phase 2 resets stale prepared columns instead of wedging forever.
      expect(
        await processReferralMonthReward({
          pool,
          stripe,
          captureError: (e) => errors.push(e),
          now: () => now,
        }),
      ).toBe(true);
      const afterReset = (
        await db.query<{
          subscription_id: string | null;
          previous_end: string | null;
          target_end: string | null;
          applied_at: Date | null;
        }>(
          "SELECT subscription_id, previous_end, target_end, applied_at FROM private.referral_month_rewards WHERE referral_id = $1",
          [referralId],
        )
      ).rows[0];
      expect(afterReset).toEqual({
        subscription_id: null,
        previous_end: null,
        target_end: null,
        applied_at: null,
      });

      // Re-prepares sub_2, then applies cleanly to sub_2.
      expect(
        await processReferralMonthReward({
          pool,
          stripe,
          captureError: (e) => errors.push(e),
          now: () => now,
        }),
      ).toBe(true);
      expect(
        await processReferralMonthReward({
          pool,
          stripe,
          captureError: (e) => errors.push(e),
          now: () => now,
        }),
      ).toBe(true);

      const finalRow = (
        await db.query<{
          subscription_id: string;
          applied_at: Date | null;
          last_error: string | null;
        }>(
          "SELECT subscription_id, applied_at, last_error FROM private.referral_month_rewards WHERE referral_id = $1",
          [referralId],
        )
      ).rows[0];
      expect(finalRow.subscription_id).toBe("sub_2");
      expect(finalRow.applied_at).not.toBeNull();
      expect(finalRow.last_error).toBeNull();
      expect(subscriptions.get("sub_2")?.trial_end).toBe(
        epoch("2026-12-15T09:00:00Z"),
      );
    } finally {
      await db.close();
    }
  });

  test("retry persistence stays inside the locked transaction via savepoint, locked referrers do not starve others, and analytics flush deduplicates concurrent workers", async () => {
    const db = await createReferralDb();
    try {
      const refA = "00000000-0000-0000-0000-000000000021";
      const refB = "00000000-0000-0000-0000-000000000022";
      const friendA = "00000000-0000-0000-0000-000000000023";
      const friendB = "00000000-0000-0000-0000-000000000024";
      const rewardA = "00000000-0000-0000-0000-000000000025";
      const rewardB = "00000000-0000-0000-0000-000000000026";
      await db.query("INSERT INTO auth.users(id) VALUES ($1),($2),($3),($4)", [
        refA,
        refB,
        friendA,
        friendB,
      ]);
      await db.query(
        "INSERT INTO public.profiles(id,stripe_customer_id) VALUES ($1,'cus_a'),($2,'cus_b')",
        [refA, refB],
      );
      await db.query(
        `INSERT INTO private.referral_invites(id,referrer_user_id,slot,code,referred_user_id,claimed_at,reward_policy)
         VALUES ($1,$2,1,'bbbbbbbbbbbbbbbbbbbbbbbb',$3,now(),'trial_month'),
                ($4,$5,1,'cccccccccccccccccccccccc',$6,now(),'trial_month')`,
        [rewardA, refA, friendA, rewardB, refB, friendB],
      );
      await db.query(
        `INSERT INTO private.referral_month_rewards(referral_id, created_at, next_attempt_at)
         VALUES ($1, now() - interval '2 minutes', now() - interval '2 minutes'),
                ($2, now() - interval '1 minute', now() - interval '1 minute')`,
        [rewardA, rewardB],
      );

      // 1. Non-starving claim: simulate another worker holding refA's advisory lock.
      const subB = {
        ...subscription(),
        id: "sub_b",
        customer: "cus_b",
      } as Stripe.Subscription;
      let lockRefA = true;
      const recordedTxOps: string[] = [];
      let failStripeOnRefA = false;
      const pool = {
        query: (sql: string, params?: unknown[]) => db.query(sql, params),
        connect: async () => ({
          query: async (sql: string, params?: unknown[]) => {
            const trimmed = sql.trim();
            if (
              trimmed.startsWith("BEGIN") ||
              trimmed.startsWith("COMMIT") ||
              trimmed.startsWith("ROLLBACK") ||
              trimmed.startsWith("SAVEPOINT")
            ) {
              recordedTxOps.push(trimmed);
            }
            if (
              lockRefA &&
              sql.includes("pg_try_advisory_xact_lock") &&
              params?.[0] === refA
            ) {
              return { rows: [{ locked: false }] };
            }
            return db.query(sql, params);
          },
          release() {},
        }),
      } as unknown as Pick<pg.Pool, "connect" | "query">;

      const stripe = {
        customers: {
          retrieve: async (id: string) => {
            if (id === "cus_a" && failStripeOnRefA) {
              throw new Error("Stripe transient 503");
            }
            return {
              id,
              metadata: { userId: id === "cus_a" ? refA : refB },
            };
          },
        },
        subscriptions: {
          list: async () => ({ data: [subB], has_more: false }),
          retrieve: async () => subB,
          update: async (
            _id: string,
            params: Stripe.SubscriptionUpdateParams,
          ) => ({
            ...subB,
            status: "trialing",
            trial_end: params.trial_end as number,
            metadata: params.metadata as Record<string, string>,
          }),
        },
      } as unknown as Pick<Stripe, "customers" | "subscriptions">;

      // Worker skips locked refA and prepares refB instead of returning false.
      expect(
        await processReferralMonthReward({
          pool,
          stripe,
          captureError: () => {},
          now: () => now,
        }),
      ).toBe(true);
      const refBRow = (
        await db.query<{ subscription_id: string | null }>(
          "SELECT subscription_id FROM private.referral_month_rewards WHERE referral_id = $1",
          [rewardB],
        )
      ).rows[0];
      expect(refBRow.subscription_id).toBe("sub_b");

      // 2. Lock safety on failure: retry UPDATE/INSERT uses ROLLBACK TO SAVEPOINT
      //    and COMMIT without a bare ROLLBACK releasing the advisory lock first.
      lockRefA = false;
      failStripeOnRefA = true;
      recordedTxOps.length = 0;
      expect(
        await processReferralMonthReward({
          pool,
          stripe,
          captureError: () => {},
          now: () => now,
        }),
      ).toBe(false);
      expect(recordedTxOps).toEqual([
        "BEGIN",
        "SAVEPOINT referral_reward_work",
        "ROLLBACK TO SAVEPOINT referral_reward_work",
        "COMMIT",
      ]);

      // 3. Atomic analytics flush: two concurrent flushers emit once total.
      await db.query(
        `INSERT INTO private.referral_events(event_key, kind, referrer_user_id, referred_user_id, referral_id, occurred_at)
         VALUES ('trial:concurrent', 'referral_trial_started', $1, $2, $3, now() - interval '1 minute')`,
        [refA, friendA, rewardA],
      );
      const emitted: string[] = [];
      const gate = Promise.withResolvers<void>();
      let calls = 0;
      const flushOnce = () =>
        flushReferralAnalyticsEvents({
          pool,
          captureReferralOutcome: async ({ referralId }) => {
            calls += 1;
            emitted.push(referralId);
            await gate.promise;
            return true;
          },
          captureError: (error) => {
            throw error;
          },
        });
      const firstFlush = flushOnce();
      const secondFlush = flushOnce();
      gate.resolve();
      await Promise.all([firstFlush, secondFlush]);
      expect(calls).toBe(1);
      expect(emitted).toEqual([rewardA]);
    } finally {
      await db.close();
    }
  });

  test("missing or conflicting customer metadata defers without clearing prepared targets and recovers once restored, while a verified different owner terminates", async () => {
    const db = await createReferralDb();
    try {
      const refA = "00000000-0000-0000-0000-000000000031";
      const refB = "00000000-0000-0000-0000-000000000032";
      const otherUser = "00000000-0000-0000-0000-000000000033";
      const friendA = "00000000-0000-0000-0000-000000000034";
      const friendB = "00000000-0000-0000-0000-000000000035";
      const rewardA = "00000000-0000-0000-0000-000000000036";
      const rewardB = "00000000-0000-0000-0000-000000000037";
      await db.query(
        "INSERT INTO auth.users(id) VALUES ($1),($2),($3),($4),($5)",
        [refA, refB, otherUser, friendA, friendB],
      );
      await db.query(
        "INSERT INTO public.profiles(id,stripe_customer_id) VALUES ($1,'cus_a'),($2,'cus_b')",
        [refA, refB],
      );
      await db.query(
        `INSERT INTO private.referral_invites(id,referrer_user_id,slot,code,referred_user_id,claimed_at,reward_policy)
         VALUES ($1,$2,1,'dddddddddddddddddddddddd',$3,now(),'trial_month'),
                ($4,$5,1,'eeeeeeeeeeeeeeeeeeeeeeee',$6,now(),'trial_month')`,
        [rewardA, refA, friendA, rewardB, refB, friendB],
      );
      await db.query(
        `INSERT INTO private.referral_month_rewards(referral_id, created_at, next_attempt_at)
         VALUES ($1, now() - interval '2 minutes', now() - interval '2 minutes'),
                ($2, now() - interval '1 minute', now() - interval '1 minute')`,
        [rewardA, rewardB],
      );

      const metadataByCustomer = new Map<string, Record<string, string>>([
        ["cus_a", { userId: refA }],
        ["cus_b", { userId: refB }],
      ]);
      const subscriptions = new Map<string, Stripe.Subscription>([
        [
          "sub_a",
          {
            ...subscription(),
            id: "sub_a",
            customer: "cus_a",
          } as Stripe.Subscription,
        ],
        [
          "sub_b",
          {
            ...subscription(),
            id: "sub_b",
            customer: "cus_b",
          } as Stripe.Subscription,
        ],
      ]);
      const stripe = {
        customers: {
          retrieve: async (id: string) => ({
            id,
            metadata: metadataByCustomer.get(id) ?? {},
          }),
        },
        subscriptions: {
          list: async ({ customer }: { customer: string }) => ({
            data: [...subscriptions.values()].filter(
              (sub) => sub.customer === customer,
            ),
            has_more: false,
          }),
          retrieve: async (id: string) => subscriptions.get(id)!,
          update: async (
            id: string,
            params: Stripe.SubscriptionUpdateParams,
          ) => {
            const current = subscriptions.get(id)!;
            const updated = {
              ...current,
              status: "trialing",
              trial_end: params.trial_end as number,
              metadata: params.metadata as Record<string, string>,
            } as Stripe.Subscription;
            subscriptions.set(id, updated);
            return updated;
          },
        },
      } as unknown as Pick<Stripe, "customers" | "subscriptions">;
      const pool = {
        connect: async () => ({
          query: (sql: string, params?: unknown[]) => db.query(sql, params),
          release() {},
        }),
      } as unknown as Pick<pg.Pool, "connect">;
      const runOnce = () =>
        processReferralMonthReward({
          pool,
          stripe,
          captureError: () => {},
          now: () => now,
        });

      // Phase 1: prepare rewardA (keep rewardB due after rewardA).
      expect(await runOnce()).toBe(true);
      const preparedA = (
        await db.query<{
          subscription_id: string | null;
          previous_end: string | null;
          target_end: string | null;
        }>(
          "SELECT subscription_id, previous_end, target_end FROM private.referral_month_rewards WHERE referral_id = $1",
          [rewardA],
        )
      ).rows[0];
      expect(preparedA.subscription_id).toBe("sub_a");
      expect(preparedA.previous_end).not.toBeNull();
      expect(preparedA.target_end).not.toBeNull();

      // Missing owner metadata defers without clearing the prepared target.
      metadataByCustomer.set("cus_a", {});
      expect(await runOnce()).toBe(false);
      const afterMissing = (
        await db.query<{
          subscription_id: string | null;
          previous_end: string | null;
          target_end: string | null;
          applied_at: Date | null;
          attempts: number;
          last_error: string | null;
          retryable: boolean;
        }>(
          `SELECT subscription_id, previous_end, target_end, applied_at, attempts, last_error,
                  next_attempt_at < 'infinity'::timestamptz AS retryable
           FROM private.referral_month_rewards WHERE referral_id = $1`,
          [rewardA],
        )
      ).rows[0];
      expect(afterMissing).toEqual({
        subscription_id: "sub_a",
        previous_end: preparedA.previous_end,
        target_end: preparedA.target_end,
        applied_at: null,
        attempts: 1,
        last_error: "customer_ownership_unverifiable",
        retryable: true,
      });

      // Conflicting owner metadata also defers without clearing the prepared target.
      await db.query(
        "UPDATE private.referral_month_rewards SET next_attempt_at = now() - interval '2 minutes' WHERE referral_id = $1",
        [rewardA],
      );
      metadataByCustomer.set("cus_a", { userId: refA, user_id: otherUser });
      expect(await runOnce()).toBe(false);
      const afterConflicting = (
        await db.query<{
          subscription_id: string | null;
          previous_end: string | null;
          target_end: string | null;
          applied_at: Date | null;
          attempts: number;
          last_error: string | null;
          retryable: boolean;
        }>(
          `SELECT subscription_id, previous_end, target_end, applied_at, attempts, last_error,
                  next_attempt_at < 'infinity'::timestamptz AS retryable
           FROM private.referral_month_rewards WHERE referral_id = $1`,
          [rewardA],
        )
      ).rows[0];
      expect(afterConflicting).toEqual({
        subscription_id: "sub_a",
        previous_end: preparedA.previous_end,
        target_end: preparedA.target_end,
        applied_at: null,
        attempts: 2,
        last_error: "customer_ownership_unverifiable",
        retryable: true,
      });

      // Once metadata is restored, Phase 2 applies directly from the preserved target.
      await db.query(
        "UPDATE private.referral_month_rewards SET next_attempt_at = now() - interval '2 minutes' WHERE referral_id = $1",
        [rewardA],
      );
      metadataByCustomer.set("cus_a", { userId: refA });
      expect(await runOnce()).toBe(true);
      const appliedA = (
        await db.query<{
          subscription_id: string | null;
          applied_at: Date | null;
          last_error: string | null;
        }>(
          "SELECT subscription_id, applied_at, last_error FROM private.referral_month_rewards WHERE referral_id = $1",
          [rewardA],
        )
      ).rows[0];
      expect(appliedA.subscription_id).toBe("sub_a");
      expect(appliedA.applied_at).not.toBeNull();
      expect(appliedA.last_error).toBeNull();
      expect(subscriptions.get("sub_a")?.trial_end).toBe(
        Number(preparedA.target_end),
      );

      // Prepare rewardB, then change cus_b to a verified different user: must terminate and clear prepared target.
      expect(await runOnce()).toBe(true);
      metadataByCustomer.set("cus_b", { userId: otherUser });
      expect(await runOnce()).toBe(true);
      const terminalB = (
        await db.query<{
          subscription_id: string | null;
          previous_end: string | null;
          target_end: string | null;
          applied_at: Date | null;
          last_error: string | null;
          terminal: boolean;
        }>(
          `SELECT subscription_id, previous_end, target_end, applied_at, last_error,
                  next_attempt_at = 'infinity'::timestamptz AS terminal
           FROM private.referral_month_rewards WHERE referral_id = $1`,
          [rewardB],
        )
      ).rows[0];
      expect(terminalB).toEqual({
        subscription_id: null,
        previous_end: null,
        target_end: null,
        applied_at: null,
        last_error: "terminal:customer_ownership_mismatch",
        terminal: true,
      });
      expect(await runOnce()).toBe(false);
    } finally {
      await db.close();
    }
  });
});
