import { PGlite } from "@electric-sql/pglite";
import { describe, expect, it } from "bun:test";
import { readFileSync } from "node:fs";
import type Stripe from "stripe";

import { withDatabaseRetry } from "../database-retry";
import { createStripeSync } from "./create-stripe-sync";

describe("createStripeSync", () => {
  it("revalidates a subscription again when its database write recovers from a restart", async () => {
    const sync = createStripeSync({
      databaseUrl: "postgres://localhost/stripe_sync_test",
      stripeApiVersion: "2026-02-25.clover",
      stripeSecretKey: "test-secret",
      stripeWebhookSecret: "test-webhook-secret",
    });
    const eventCreated = 1_700_000_000;
    const webhookSubscription = {
      id: "sub_test",
      object: "subscription",
      status: "trialing",
    } as Stripe.Subscription;
    let currentSubscription = {
      ...webhookSubscription,
      status: "active",
    } as Stripe.Subscription;
    const upserts: Array<{
      subscriptions: Stripe.Subscription[];
      syncTimestamp?: string;
    }> = [];
    let recovering = true;

    sync.stripe.subscriptions.retrieve = (async (_id: string) => {
      return currentSubscription;
    }) as typeof sync.stripe.subscriptions.retrieve;
    sync.upsertSubscriptions = (async (
      subscriptions: Stripe.Subscription[],
      _backfillRelatedEntities?: boolean,
      syncTimestamp?: string,
    ) => {
      if (recovering) {
        recovering = false;
        currentSubscription = {
          ...currentSubscription,
          cancel_at_period_end: true,
        };
        throw Object.assign(new Error("database is recovering"), {
          code: "57P03",
        });
      }
      upserts.push({ subscriptions, syncTimestamp });
      return subscriptions;
    }) as typeof sync.upsertSubscriptions;

    try {
      await withDatabaseRetry(() =>
        sync.processEvent({
          id: "evt_subscription_updated",
          type: "customer.subscription.updated",
          created: eventCreated,
          data: { object: webhookSubscription },
        } as Stripe.Event),
      );
    } finally {
      await sync.postgresClient.pool.end();
    }

    expect(upserts[0]?.subscriptions).toEqual([currentSubscription]);
    expect(upserts[0]?.subscriptions[0]?.cancel_at_period_end).toBe(true);
    expect(new Date(upserts[0]?.syncTimestamp ?? 0).getTime()).toBeGreaterThan(
      eventCreated * 1_000,
    );
  });

  it("does not restore a revoked entitlement when a stale entitlement summary is redelivered", async () => {
    const db = new PGlite();
    await db.exec(`CREATE SCHEMA stripe;
CREATE FUNCTION set_updated_at() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN NEW.updated_at = now(); RETURN NEW; END; $$;`);
    for (const migration of [
      "20241201000037_stripe_add_features.sql",
      "20241201000038_stripe_active_entitlement.sql",
      "20250101000005_stripe_fix_entitlement_unique.sql",
    ]) {
      await db.exec(
        readFileSync(
          new URL(
            `../../../../supabase/migrations/${migration}`,
            import.meta.url,
          ),
          "utf8",
        ),
      );
    }
    await db.exec(
      "INSERT INTO stripe.features (id, lookup_key) VALUES ('feat_pro', 'hyprnote_pro')",
    );

    const sync = createStripeSync({
      databaseUrl: "postgres://localhost/stripe_sync_test",
      stripeApiVersion: "2026-02-25.clover",
      stripeSecretKey: "test-secret",
      stripeWebhookSecret: "test-webhook-secret",
    });
    sync.postgresClient.pool.query = ((text: string, params?: unknown[]) =>
      db.query(
        text,
        params,
      )) as unknown as typeof sync.postgresClient.pool.query;

    const pro = {
      id: "ent_pro",
      object: "entitlements.active_entitlement",
      feature: "feat_pro",
      livemode: false,
      lookup_key: "hyprnote_pro",
    } as Stripe.Entitlements.ActiveEntitlement;
    const list = (data: Stripe.Entitlements.ActiveEntitlement[]) => ({
      object: "list" as const,
      data,
      has_more: false,
      url: "/v1/entitlements/active_entitlements",
    });
    const currentEntitlements = new Map<
      string,
      Stripe.Entitlements.ActiveEntitlement[]
    >();
    sync.stripe.entitlements.activeEntitlements.list = (async (
      params: Stripe.Entitlements.ActiveEntitlementListParams,
    ) =>
      list(
        currentEntitlements.get(params.customer) ?? [],
      )) as unknown as typeof sync.stripe.entitlements.activeEntitlements.list;

    const summaryEvent = (
      id: string,
      created: number,
      entitlements: Stripe.Entitlements.ActiveEntitlement[],
    ) =>
      ({
        id,
        type: "entitlements.active_entitlement_summary.updated",
        created,
        data: {
          object: {
            object: "entitlements.active_entitlement_summary",
            customer: "cus_test",
            livemode: false,
            entitlements: list(entitlements),
          },
        },
      }) as unknown as Stripe.Event;
    const grant = summaryEvent("evt_grant", 1_700_000_000, [pro]);
    const revoke = summaryEvent("evt_revoke", 1_700_000_060, []);
    const activeLookupKeys = async () =>
      (
        await db.query<{ lookup_key: string }>(
          "SELECT lookup_key FROM stripe.active_entitlements WHERE customer = 'cus_test'",
        )
      ).rows.map((row) => row.lookup_key);

    try {
      currentEntitlements.set("cus_test", [pro]);
      await sync.processEvent(grant);
      expect(await activeLookupKeys()).toEqual(["hyprnote_pro"]);

      currentEntitlements.set("cus_test", []);
      await sync.processEvent(revoke);
      expect(await activeLookupKeys()).toEqual([]);

      await sync.processEvent(grant);
      expect(await activeLookupKeys()).toEqual([]);
    } finally {
      await sync.postgresClient.pool.end();
      await db.close();
    }
  });
});
