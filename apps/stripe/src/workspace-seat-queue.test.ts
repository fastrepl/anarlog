import { PGlite } from "@electric-sql/pglite";
import { afterAll, describe, expect, test } from "bun:test";
import pg from "pg";
import type Stripe from "stripe";

import {
  createWorkspaceSeatWorker,
  processWorkspaceSeatEvent,
} from "./workspace-seat-queue";
import {
  reconcileWorkspaceSeatEvent,
  WorkspaceSeatQuarantineError,
} from "./workspace-seat-reconciliation";

const url = process.env.SEAT_BILLING_TEST_DATABASE_URL;
if (
  url &&
  !["127.0.0.1", "localhost", "[::1]"].includes(new URL(url).hostname)
) {
  throw new Error("Seat queue tests require an isolated local database");
}
const pool = url ? new pg.Pool({ connectionString: url, max: 4 }) : undefined;
afterAll(async () => {
  await pool?.end();
});

async function createPgliteSeatQueuePool() {
  const db = new PGlite();
  await db.exec(`
    CREATE SCHEMA private;
    CREATE TABLE public.workspaces (
      id uuid PRIMARY KEY,
      kind text NOT NULL DEFAULT 'shared',
      stripe_customer_id text,
      seat_limit integer,
      deleted_at timestamptz
    );
    CREATE TABLE public.workspace_memberships (
      workspace_id uuid NOT NULL REFERENCES public.workspaces (id),
      user_id uuid NOT NULL,
      deleted_at timestamptz,
      PRIMARY KEY (workspace_id, user_id)
    );
    CREATE FUNCTION private.workspace_seat_usage(p_workspace_id uuid)
    RETURNS TABLE (seat_limit integer, used_seats integer)
    LANGUAGE sql STABLE
    AS $$
      SELECT workspace.seat_limit, CASE WHEN workspace.deleted_at IS NULL
        THEN count(membership.user_id)::integer ELSE 0 END
      FROM public.workspaces AS workspace
      LEFT JOIN public.workspace_memberships AS membership
        ON membership.workspace_id = workspace.id AND membership.deleted_at IS NULL
      WHERE workspace.id = p_workspace_id
      GROUP BY workspace.id;
    $$;
    CREATE TABLE private.workspace_seat_billing_events (
      id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
      workspace_id uuid NOT NULL,
      customer_id text NOT NULL,
      quantity integer NOT NULL CHECK (quantity >= 0),
      occurred_at timestamptz NOT NULL DEFAULT clock_timestamp(),
      processed_at timestamptz,
      attempts integer NOT NULL DEFAULT 0,
      next_attempt_at timestamptz NOT NULL DEFAULT now()
    );
  `);
  const pglitePool = {
    connect: async () => ({
      query: (sql: string, params?: unknown[]) => db.query(sql, params),
      release() {},
    }),
  } as unknown as Pick<pg.Pool, "connect">;
  return { db, pool: pglitePool };
}

describe("workspace seat queue state transitions and worker shutdown", () => {
  test("quarantined historical mismatch and superseded no-op resolve without head-of-line blocking later workspace events", async () => {
    const { db, pool: localPool } = await createPgliteSeatQueuePool();
    const workspace = crypto.randomUUID();
    const errors: unknown[] = [];
    const seen: number[] = [];
    try {
      await db.query(
        "INSERT INTO public.workspaces (id, kind, stripe_customer_id, seat_limit) VALUES ($1, 'shared', 'cus_team', 4)",
        [workspace],
      );
      await db.query(
        `INSERT INTO private.workspace_seat_billing_events (workspace_id, customer_id, quantity)
         VALUES ($1, 'cus_team', 3), ($1, 'cus_team', 0), ($1, 'cus_team', 4)`,
        [workspace],
      );

      await processWorkspaceSeatEvent(
        localPool,
        async (event) => {
          seen.push(event.quantity);
          return {
            state: "quarantined_failed",
            reason: "historical_period_mismatch",
            message:
              "Workspace seat event needs historical invoice reconciliation",
            subscriptionId: "sub_team",
            followUpReconciliation: {
              occurredAt: new Date(1_750_003_000_000),
              retryDelaySeconds: 0,
            },
          };
        },
        (error) => errors.push(error),
      );
      await processWorkspaceSeatEvent(
        localPool,
        async (event) => {
          seen.push(event.quantity);
          return {
            state: "superseded_noop",
            reason: "deleted_workspace_without_active_subscription",
          };
        },
        (error) => errors.push(error),
      );
      await processWorkspaceSeatEvent(
        localPool,
        async (event) => {
          seen.push(event.quantity);
          return {
            state: "applied",
            subscriptionId: "sub_team",
            quantity: event.quantity,
            prorationDate: 1_750_003_500,
          };
        },
        (error) => errors.push(error),
      );

      expect(seen).toEqual([3, 0, 4]);
      expect(errors).toHaveLength(1);
      expect(errors[0]).toBeInstanceOf(WorkspaceSeatQuarantineError);
      const rows = (
        await db.query<{
          quantity: number;
          attempts: number;
          processed_at: Date | null;
        }>(
          "SELECT quantity, attempts, processed_at FROM private.workspace_seat_billing_events WHERE workspace_id = $1 ORDER BY id",
          [workspace],
        )
      ).rows;
      expect(rows.map((r) => Boolean(r.processed_at))).toEqual([
        true,
        true,
        true,
      ]);
      expect(rows.map((r) => r.attempts)).toEqual([1, 0, 0]);
    } finally {
      await db.close();
    }
  });

  test("quarantined cross-period seat removal reconciles Stripe quantity after payment settles without another membership change", async () => {
    const { db, pool: localPool } = await createPgliteSeatQueuePool();
    const workspace = crypto.randomUUID();
    const errors: Array<{ error: unknown; occurredAt: Date }> = [];
    const updates: Array<{
      id: string;
      params: Stripe.SubscriptionUpdateParams;
      options: Stripe.RequestOptions;
    }> = [];
    const subscription = {
      id: "sub_team",
      status: "past_due",
      start_date: 1_750_000_000,
      schedule: null,
      metadata: {},
      items: {
        data: [
          {
            id: "si_team",
            quantity: 3,
            current_period_start: 1_750_000_000,
            current_period_end: 1_750_003_000,
            price: {
              recurring: {
                interval: "month",
                interval_count: 1,
                usage_type: "licensed",
              },
            },
          },
        ],
      },
    } as unknown as Stripe.Subscription;
    const stripeApi = {
      customers: {
        retrieve: async () =>
          ({
            id: "cus_team",
            metadata: { workspace_id: workspace },
          }) as unknown as Stripe.Customer,
      },
      subscriptions: {
        list: async () => ({ data: [subscription], has_more: false }),
        update: async (
          id: string,
          params: Stripe.SubscriptionUpdateParams,
          options: Stripe.RequestOptions,
        ) => {
          updates.push({ id, params, options });
          subscription.items.data[0].quantity = params.items![0].quantity!;
          Object.assign(subscription.metadata, params.metadata);
          return subscription;
        },
      },
      checkout: {
        sessions: {
          list: async () => ({ data: [], has_more: false }),
          expire: async () => {
            throw new Error("must not expire checkout sessions");
          },
        },
      },
    } as unknown as Pick<Stripe, "customers" | "subscriptions" | "checkout">;

    let currentTime = 1_750_001_000;
    const runOnce = () =>
      processWorkspaceSeatEvent(
        localPool,
        (event, options) =>
          reconcileWorkspaceSeatEvent(
            event,
            stripeApi,
            () => currentTime,
            options,
          ),
        (error, event) => errors.push({ error, occurredAt: event.occurred_at }),
      );

    try {
      await db.query(
        "INSERT INTO public.workspaces (id, kind, stripe_customer_id, seat_limit) VALUES ($1, 'shared', 'cus_team', 3)",
        [workspace],
      );
      await db.query(
        `INSERT INTO public.workspace_memberships (workspace_id, user_id, deleted_at)
         VALUES ($1, $2, NULL), ($1, $3, NULL), ($1, $4, now())`,
        [
          workspace,
          crypto.randomUUID(),
          crypto.randomUUID(),
          crypto.randomUUID(),
        ],
      );
      await db.query(
        `INSERT INTO private.workspace_seat_billing_events (workspace_id, customer_id, quantity, occurred_at)
         VALUES ($1, 'cus_team', 2, to_timestamp($2))`,
        [workspace, 1_750_000_500],
      );

      // Period 1 while past_due: removal defers without updating Stripe.
      expect(await runOnce()).toBe(true);
      expect(updates).toHaveLength(0);
      expect(errors).toHaveLength(0);

      // Billing period rolls over while still past_due at 3 seats.
      subscription.items.data[0].current_period_start = 1_750_003_000;
      subscription.items.data[0].current_period_end = 1_750_006_000;
      currentTime = 1_750_003_500;
      await db.query(
        "UPDATE private.workspace_seat_billing_events SET next_attempt_at = now() WHERE workspace_id = $1",
        [workspace],
      );

      // Historical event quarantines for audit/telemetry while preserving original occurred_at.
      expect(await runOnce()).toBe(true);
      expect(updates).toHaveLength(0);
      expect(errors).toHaveLength(1);
      expect(errors[0].error).toBeInstanceOf(WorkspaceSeatQuarantineError);
      expect(errors[0].occurredAt).toEqual(new Date(1_750_000_500_000));

      const waitingRows = (
        await db.query<{ occurred_at: Date; processed_at: Date | null }>(
          "SELECT occurred_at, processed_at FROM private.workspace_seat_billing_events WHERE workspace_id = $1",
          [workspace],
        )
      ).rows;
      expect(waitingRows).toEqual([
        { occurred_at: new Date(1_750_000_500_000), processed_at: null },
      ]);

      // Follow-up waits while invoice remains unpaid without repeating quarantine alerts.
      await db.query(
        "UPDATE private.workspace_seat_billing_events SET next_attempt_at = now() WHERE workspace_id = $1 AND processed_at IS NULL",
        [workspace],
      );
      expect(await runOnce()).toBe(true);
      expect(updates).toHaveLength(0);
      expect(errors).toHaveLength(1);

      // Payment clears with Stripe still reporting 3 seats and no new membership edits.
      subscription.status = "active";
      currentTime = 1_750_004_000;
      await db.query(
        "UPDATE private.workspace_seat_billing_events SET next_attempt_at = now() WHERE workspace_id = $1 AND processed_at IS NULL",
        [workspace],
      );

      expect(await runOnce()).toBe(true);
      expect(await runOnce()).toBe(false);
      expect(subscription.items.data[0].quantity).toBe(2);
      expect(updates).toHaveLength(1);
      expect(updates[0].params.items).toEqual([{ id: "si_team", quantity: 2 }]);
      expect(updates[0].params.proration_date).toBe(1_750_003_000);
      expect(errors).toHaveLength(1);

      const rows = (
        await db.query<{
          id: string;
          quantity: number;
          attempts: number;
          occurred_at: Date;
          processed_at: Date | null;
        }>(
          "SELECT id, quantity, attempts, occurred_at, processed_at FROM private.workspace_seat_billing_events WHERE workspace_id = $1 ORDER BY id",
          [workspace],
        )
      ).rows;
      expect(rows).toHaveLength(1);
      expect(rows[0].quantity).toBe(2);
      expect(rows[0].attempts).toBe(1);
      expect(rows[0].occurred_at).toEqual(new Date(1_750_000_500_000));
      expect(rows[0].processed_at).not.toBeNull();
      expect(updates[0].options.idempotencyKey).toBe(
        `workspace-seat-${workspace}-${rows[0].id}-boundary-1750003000`,
      );
    } finally {
      await db.close();
    }
  });

  test("pre-renewal seat removal reconciles at period start before a pending post-renewal addition", async () => {
    const { db, pool: localPool } = await createPgliteSeatQueuePool();
    const workspace = crypto.randomUUID();
    const errors: Array<{ error: unknown; occurredAt: Date }> = [];
    const updates: Array<{
      id: string;
      params: Stripe.SubscriptionUpdateParams;
      options: Stripe.RequestOptions;
    }> = [];
    const subscription = {
      id: "sub_team",
      status: "active",
      start_date: 1_750_000_000,
      schedule: null,
      metadata: {},
      items: {
        data: [
          {
            id: "si_team",
            quantity: 3,
            current_period_start: 1_750_003_000,
            current_period_end: 1_750_006_000,
            price: {
              recurring: {
                interval: "month",
                interval_count: 1,
                usage_type: "licensed",
              },
            },
          },
        ],
      },
    } as unknown as Stripe.Subscription;
    const stripeApi = {
      customers: {
        retrieve: async () =>
          ({
            id: "cus_team",
            metadata: { workspace_id: workspace },
          }) as unknown as Stripe.Customer,
      },
      subscriptions: {
        list: async () => ({ data: [subscription], has_more: false }),
        update: async (
          id: string,
          params: Stripe.SubscriptionUpdateParams,
          options: Stripe.RequestOptions,
        ) => {
          updates.push({ id, params, options });
          subscription.items.data[0].quantity = params.items![0].quantity!;
          Object.assign(subscription.metadata, params.metadata);
          return subscription;
        },
      },
      checkout: {
        sessions: {
          list: async () => ({ data: [], has_more: false }),
          expire: async () => {
            throw new Error("must not expire checkout sessions");
          },
        },
      },
    } as unknown as Pick<Stripe, "customers" | "subscriptions" | "checkout">;

    const runOnce = () =>
      processWorkspaceSeatEvent(
        localPool,
        (event, options) =>
          reconcileWorkspaceSeatEvent(
            event,
            stripeApi,
            () => 1_750_004_500,
            options,
          ),
        (error, event) => errors.push({ error, occurredAt: event.occurred_at }),
      );

    try {
      await db.query(
        "INSERT INTO public.workspaces (id, kind, stripe_customer_id, seat_limit) VALUES ($1, 'shared', 'cus_team', 3)",
        [workspace],
      );
      // Current live membership already reflects the post-renewal addition back to 3 seats.
      await db.query(
        `INSERT INTO public.workspace_memberships (workspace_id, user_id, deleted_at)
         VALUES ($1, $2, NULL), ($1, $3, NULL), ($1, $4, NULL)`,
        [
          workspace,
          crypto.randomUUID(),
          crypto.randomUUID(),
          crypto.randomUUID(),
        ],
      );
      await db.query(
        `INSERT INTO private.workspace_seat_billing_events (workspace_id, customer_id, quantity, occurred_at)
         VALUES ($1, 'cus_team', 4, to_timestamp($2)),
                ($1, 'cus_team', 2, to_timestamp($3)),
                ($1, 'cus_team', 3, to_timestamp($4))`,
        [workspace, 1_750_000_200, 1_750_000_500, 1_750_004_000],
      );

      while (await runOnce()) {
        // Drain every event for the workspace in queue order.
      }

      const rows = (
        await db.query<{
          id: string;
          quantity: number;
          occurred_at: Date;
          processed: boolean;
        }>(
          "SELECT id, quantity, occurred_at, processed_at IS NOT NULL AS processed FROM private.workspace_seat_billing_events WHERE workspace_id = $1 ORDER BY id",
          [workspace],
        )
      ).rows;
      expect(rows).toEqual([
        {
          id: rows[0].id,
          quantity: 4,
          occurred_at: new Date(1_750_000_200_000),
          processed: true,
        },
        {
          id: rows[1].id,
          quantity: 2,
          occurred_at: new Date(1_750_000_500_000),
          processed: true,
        },
        {
          id: rows[2].id,
          quantity: 3,
          occurred_at: new Date(1_750_004_000_000),
          processed: true,
        },
      ]);
      expect(
        updates.map((update) => ({
          quantity: update.params.items?.[0]?.quantity,
          proration_date: update.params.proration_date,
          idempotencyKey: update.options.idempotencyKey,
        })),
      ).toEqual([
        {
          quantity: 2,
          proration_date: 1_750_003_000,
          idempotencyKey: `workspace-seat-${workspace}-${rows[1].id}-boundary-1750003000`,
        },
        {
          quantity: 3,
          proration_date: 1_750_004_000,
          idempotencyKey: `workspace-seat-${workspace}-${rows[2].id}`,
        },
      ]);
      expect(subscription.items.data[0].quantity).toBe(3);
      expect(errors).toHaveLength(2);
      expect(
        errors.every(
          (entry) => entry.error instanceof WorkspaceSeatQuarantineError,
        ),
      ).toBe(true);
      expect(errors.map((entry) => entry.occurredAt)).toEqual([
        new Date(1_750_000_200_000),
        new Date(1_750_000_500_000),
      ]);
    } finally {
      await db.close();
    }
  });

  test("boundary rollover after a cached pre-renewal Stripe failure preserves occurred_at and uses a distinct idempotency key", async () => {
    const { db, pool: localPool } = await createPgliteSeatQueuePool();
    const workspace = crypto.randomUUID();
    const errors: Array<{ error: unknown; occurredAt: Date }> = [];
    const seenKeys = new Map<string, number | undefined>();
    const appliedUpdates: Array<{
      quantity: number | undefined;
      proration_date: number | undefined;
      idempotencyKey: string | undefined;
    }> = [];
    const subscription = {
      id: "sub_team",
      status: "active",
      start_date: 1_750_000_000,
      schedule: null,
      metadata: {},
      items: {
        data: [
          {
            id: "si_team",
            quantity: 3,
            current_period_start: 1_750_000_000,
            current_period_end: 1_750_003_000,
            price: {
              recurring: {
                interval: "month",
                interval_count: 1,
                usage_type: "licensed",
              },
            },
          },
        ],
      },
    } as unknown as Stripe.Subscription;
    let failPreRenewal = true;
    const stripeApi = {
      customers: {
        retrieve: async () =>
          ({
            id: "cus_team",
            metadata: { workspace_id: workspace },
          }) as unknown as Stripe.Customer,
      },
      subscriptions: {
        list: async () => ({ data: [subscription], has_more: false }),
        update: async (
          _id: string,
          params: Stripe.SubscriptionUpdateParams,
          options: Stripe.RequestOptions,
        ) => {
          const key = options.idempotencyKey;
          if (key) {
            if (
              seenKeys.has(key) &&
              seenKeys.get(key) !== params.proration_date
            ) {
              throw new Error(
                "Keys for idempotent requests can only be used with the same parameters they were first used with",
              );
            }
            seenKeys.set(key, params.proration_date);
          }
          if (failPreRenewal) {
            failPreRenewal = false;
            throw new Error(
              "Stripe temporary failure cached for pre-renewal key",
            );
          }
          appliedUpdates.push({
            quantity: params.items?.[0]?.quantity,
            proration_date: params.proration_date,
            idempotencyKey: key,
          });
          subscription.items.data[0].quantity = params.items![0].quantity!;
          Object.assign(subscription.metadata, params.metadata);
          return subscription;
        },
      },
      checkout: {
        sessions: {
          list: async () => ({ data: [], has_more: false }),
          expire: async () => {
            throw new Error("must not expire checkout sessions");
          },
        },
      },
    } as unknown as Pick<Stripe, "customers" | "subscriptions" | "checkout">;

    let currentTime = 1_750_001_000;
    const runOnce = () =>
      processWorkspaceSeatEvent(
        localPool,
        (event, options) =>
          reconcileWorkspaceSeatEvent(
            event,
            stripeApi,
            () => currentTime,
            options,
          ),
        (error, event) => errors.push({ error, occurredAt: event.occurred_at }),
      );

    try {
      await db.query(
        "INSERT INTO public.workspaces (id, kind, stripe_customer_id, seat_limit) VALUES ($1, 'shared', 'cus_team', 3)",
        [workspace],
      );
      await db.query(
        `INSERT INTO private.workspace_seat_billing_events (workspace_id, customer_id, quantity, occurred_at)
         VALUES ($1, 'cus_team', 2, to_timestamp($2)),
                ($1, 'cus_team', 4, to_timestamp($3))`,
        [workspace, 1_750_000_500, 1_750_004_000],
      );

      // Period 1 attempt fails on Stripe and caches the original idempotency key.
      expect(await runOnce()).toBe(true);
      expect(appliedUpdates).toHaveLength(0);
      expect(errors).toHaveLength(1);
      expect(errors[0].occurredAt).toEqual(new Date(1_750_000_500_000));

      // Period rolls over before retry; boundary reconciliation must use a new key
      // while keeping occurred_at immutable, then apply the post-renewal event.
      subscription.items.data[0].current_period_start = 1_750_003_000;
      subscription.items.data[0].current_period_end = 1_750_006_000;
      currentTime = 1_750_004_500;
      await db.query(
        "UPDATE private.workspace_seat_billing_events SET next_attempt_at = now() WHERE workspace_id = $1",
        [workspace],
      );

      expect(await runOnce()).toBe(true);
      expect(await runOnce()).toBe(true);
      expect(await runOnce()).toBe(false);

      const rows = (
        await db.query<{
          id: string;
          quantity: number;
          occurred_at: Date;
          processed_at: Date | null;
        }>(
          "SELECT id, quantity, occurred_at, processed_at FROM private.workspace_seat_billing_events WHERE workspace_id = $1 ORDER BY id",
          [workspace],
        )
      ).rows;
      expect(rows[0].occurred_at).toEqual(new Date(1_750_000_500_000));
      expect(rows[0].processed_at).not.toBeNull();
      expect(rows[1].occurred_at).toEqual(new Date(1_750_004_000_000));
      expect(rows[1].processed_at).not.toBeNull();

      expect(appliedUpdates).toEqual([
        {
          quantity: 2,
          proration_date: 1_750_003_000,
          idempotencyKey: `workspace-seat-${workspace}-${rows[0].id}-boundary-1750003000`,
        },
        {
          quantity: 4,
          proration_date: 1_750_004_000,
          idempotencyKey: `workspace-seat-${workspace}-${rows[1].id}`,
        },
      ]);
      expect(appliedUpdates[0].idempotencyKey).not.toBe(
        `workspace-seat-${workspace}-${rows[0].id}`,
      );
      expect(errors).toHaveLength(2);
      expect(errors[1].error).toBeInstanceOf(WorkspaceSeatQuarantineError);
      expect(errors[1].occurredAt).toEqual(new Date(1_750_000_500_000));
    } finally {
      await db.close();
    }
  });

  test("boundary check locks the workspace in a separate statement before checking pre-renewal events committed during the lock wait", async () => {
    const { db } = await createPgliteSeatQueuePool();
    const workspace = crypto.randomUUID();
    const errors: Array<{ error: unknown; occurredAt: Date }> = [];
    const updates: Array<{
      id: string;
      params: Stripe.SubscriptionUpdateParams;
    }> = [];
    const boundaryQueries: string[] = [];
    let injectedConcurrentEvent = false;
    let reinsertAfterSavepoint = false;
    const observingPool = {
      connect: async () => ({
        query: async (sql: string, params?: unknown[]) => {
          if (
            sql.includes("FROM public.workspaces") &&
            !sql.includes("LEFT JOIN")
          ) {
            boundaryQueries.push(sql);
          }
          const res = await db.query(sql, params);
          // Simulate a concurrent membership transaction that held the workspace
          // lock, inserted a pre-renewal removal back to 3 seats, and committed
          // while the worker waited on SELECT ... FROM public.workspaces FOR UPDATE.
          if (
            !injectedConcurrentEvent &&
            sql.includes("FROM public.workspaces") &&
            sql.includes("FOR UPDATE") &&
            !sql.includes("workspace_seat_billing_events")
          ) {
            injectedConcurrentEvent = true;
            reinsertAfterSavepoint = true;
            await db.query(
              `INSERT INTO private.workspace_seat_billing_events (workspace_id, customer_id, quantity, occurred_at)
               VALUES ($1, 'cus_team', 3, to_timestamp($2))`,
              [workspace, 1_750_002_900],
            );
          } else if (
            reinsertAfterSavepoint &&
            sql.includes("RELEASE SAVEPOINT")
          ) {
            // Single-connection PGlite rolls back the simulated concurrent insert
            // along with the worker's read-only savepoint; restore the committed
            // row so the next worker pass drains it as on real Postgres.
            reinsertAfterSavepoint = false;
            await db.query(
              `INSERT INTO private.workspace_seat_billing_events (workspace_id, customer_id, quantity, occurred_at)
               VALUES ($1, 'cus_team', 3, to_timestamp($2))`,
              [workspace, 1_750_002_900],
            );
          }
          return res;
        },
        release() {},
      }),
    } as unknown as Pick<pg.Pool, "connect">;

    const subscription = {
      id: "sub_team",
      status: "active",
      start_date: 1_750_000_000,
      schedule: null,
      metadata: {},
      items: {
        data: [
          {
            id: "si_team",
            quantity: 3,
            current_period_start: 1_750_003_000,
            current_period_end: 1_750_006_000,
            price: {
              recurring: {
                interval: "month",
                interval_count: 1,
                usage_type: "licensed",
              },
            },
          },
        ],
      },
    } as unknown as Stripe.Subscription;
    const stripeApi = {
      customers: {
        retrieve: async () =>
          ({
            id: "cus_team",
            metadata: { workspace_id: workspace },
          }) as unknown as Stripe.Customer,
      },
      subscriptions: {
        list: async () => ({ data: [subscription], has_more: false }),
        update: async (id: string, params: Stripe.SubscriptionUpdateParams) => {
          updates.push({ id, params });
          subscription.items.data[0].quantity = params.items![0].quantity!;
          return subscription;
        },
      },
      checkout: {
        sessions: {
          list: async () => ({ data: [], has_more: false }),
          expire: async () => {
            throw new Error("must not expire checkout sessions");
          },
        },
      },
    } as unknown as Pick<Stripe, "customers" | "subscriptions" | "checkout">;

    const runOnce = () =>
      processWorkspaceSeatEvent(
        observingPool,
        (event, options) =>
          reconcileWorkspaceSeatEvent(
            event,
            stripeApi,
            () => 1_750_003_500,
            options,
          ),
        (error, event) => errors.push({ error, occurredAt: event.occurred_at }),
      );

    try {
      await db.query(
        "INSERT INTO public.workspaces (id, kind, stripe_customer_id, seat_limit) VALUES ($1, 'shared', 'cus_team', 3)",
        [workspace],
      );
      await db.query(
        `INSERT INTO private.workspace_seat_billing_events (workspace_id, customer_id, quantity, occurred_at)
         VALUES ($1, 'cus_team', 4, to_timestamp($2))`,
        [workspace, 1_750_000_200],
      );

      // Stale qty=4 must observe the concurrent pre-renewal qty=3 event after
      // acquiring the workspace lock and retire without updating Stripe.
      expect(await runOnce()).toBe(true);
      expect(await runOnce()).toBe(true);
      expect(await runOnce()).toBe(false);

      expect(injectedConcurrentEvent).toBe(true);
      expect(boundaryQueries).toHaveLength(2);
      expect(boundaryQueries[0]).toContain("FOR UPDATE");
      expect(boundaryQueries[0]).not.toContain("workspace_seat_billing_events");
      expect(boundaryQueries[1]).toContain("workspace_seat_billing_events");
      expect(boundaryQueries[1]).not.toContain("FOR UPDATE");
      expect(updates).toHaveLength(0);
      expect(errors).toHaveLength(1);
      expect(errors[0].error).toBeInstanceOf(WorkspaceSeatQuarantineError);
      expect(errors[0].occurredAt).toEqual(new Date(1_750_000_200_000));
    } finally {
      await db.close();
    }
  });

  test("repeated invoice waits do not starve newer paid workspaces and preserve per-workspace ordering", async () => {
    const { db, pool: localPool } = await createPgliteSeatQueuePool();
    const waitingA = crypto.randomUUID();
    const waitingB = crypto.randomUUID();
    const paid = crypto.randomUUID();
    const errors: unknown[] = [];
    const seen: Array<{ workspaceId: string; quantity: number }> = [];
    let waitingPaid = false;

    const runOnce = () =>
      processWorkspaceSeatEvent(
        localPool,
        async (event) => {
          seen.push({
            workspaceId: event.workspace_id,
            quantity: event.quantity,
          });
          if (event.workspace_id === paid) {
            return {
              state: "applied",
              subscriptionId: "sub_paid",
              quantity: event.quantity,
              prorationDate: 1_750_000_500,
            };
          }
          if (!waitingPaid) {
            // Reconciling takes longer than the retry delay so waitingA becomes
            // due again before waitingB finishes.
            await new Promise((resolve) => setTimeout(resolve, 60));
            return {
              state: "deferred",
              reason: "waiting_for_invoice_payment",
              retryDelaySeconds: 0.02,
              subscriptionId: `sub_${event.workspace_id}`,
            };
          }
          return {
            state: "applied",
            subscriptionId: `sub_${event.workspace_id}`,
            quantity: event.quantity,
            prorationDate: 1_750_000_500,
          };
        },
        (error) => errors.push(error),
      );

    try {
      await db.query(
        `INSERT INTO public.workspaces (id, kind, stripe_customer_id, seat_limit)
         VALUES ($1, 'shared', 'cus_wait_a', 2),
                ($2, 'shared', 'cus_wait_b', 2),
                ($3, 'shared', 'cus_paid', 2)`,
        [waitingA, waitingB, paid],
      );
      await db.query(
        `INSERT INTO private.workspace_seat_billing_events (workspace_id, customer_id, quantity, next_attempt_at)
         VALUES ($1, 'cus_wait_a', 2, now() - interval '10 seconds'),
                ($1, 'cus_wait_a', 3, now() - interval '9 seconds'),
                ($2, 'cus_wait_b', 2, now() - interval '8 seconds'),
                ($3, 'cus_paid', 4, now() - interval '1 second')`,
        [waitingA, waitingB, paid],
      );

      // waitingA and waitingB defer; by the time waitingB finishes, waitingA's
      // head is due again, yet the newer paid workspace must run before waitingA retries.
      expect(await runOnce()).toBe(true);
      expect(await runOnce()).toBe(true);
      expect(await runOnce()).toBe(true);
      expect(seen).toEqual([
        { workspaceId: waitingA, quantity: 2 },
        { workspaceId: waitingB, quantity: 2 },
        { workspaceId: paid, quantity: 4 },
      ]);

      const midState = (
        await db.query<{
          workspace_id: string;
          quantity: number;
          processed: boolean;
        }>(
          "SELECT workspace_id, quantity, processed_at IS NOT NULL AS processed FROM private.workspace_seat_billing_events ORDER BY id",
        )
      ).rows;
      expect(midState).toEqual([
        { workspace_id: waitingA, quantity: 2, processed: false },
        { workspace_id: waitingA, quantity: 3, processed: false },
        { workspace_id: waitingB, quantity: 2, processed: false },
        { workspace_id: paid, quantity: 4, processed: true },
      ]);

      // Once unpaid invoices clear, waitingA's queued events still apply in strict order.
      waitingPaid = true;
      await db.query(
        "UPDATE private.workspace_seat_billing_events SET next_attempt_at = now() WHERE processed_at IS NULL",
      );
      expect(await runOnce()).toBe(true);
      expect(await runOnce()).toBe(true);
      expect(await runOnce()).toBe(true);
      expect(await runOnce()).toBe(false);

      expect(
        seen
          .filter((item) => item.workspaceId === waitingA)
          .map((i) => i.quantity),
      ).toEqual([2, 2, 3]);
      expect(errors).toHaveLength(0);
    } finally {
      await db.close();
    }
  });

  test("abandoned checkout events on a soft-deleted workspace expire open checkout sessions before resolving as superseded_noop", async () => {
    const { db, pool: localPool } = await createPgliteSeatQueuePool();
    const workspace = crypto.randomUUID();
    const errors: unknown[] = [];
    const expiredSessions: string[] = [];
    let openSessions = [{ id: "cs_open_abandoned", status: "open" }];
    const stripeApi = {
      customers: {
        retrieve: async () =>
          ({
            id: "cus_abandoned",
            metadata: { workspace_id: workspace },
          }) as unknown as Stripe.Customer,
      },
      subscriptions: {
        list: async () => ({ data: [], has_more: false }),
        update: async () => {
          throw new Error("must not update Stripe without a subscription");
        },
      },
      checkout: {
        sessions: {
          list: async () => ({ data: openSessions, has_more: false }),
          expire: async (id: string) => {
            expiredSessions.push(id);
            openSessions = openSessions.filter((session) => session.id !== id);
            return { id, status: "expired" };
          },
        },
      },
    } as unknown as Pick<Stripe, "customers" | "subscriptions" | "checkout">;

    const runOnce = () =>
      processWorkspaceSeatEvent(
        localPool,
        (event) => reconcileWorkspaceSeatEvent(event, stripeApi),
        (error) => errors.push(error),
      );

    try {
      await db.query(
        "INSERT INTO public.workspaces (id, kind, stripe_customer_id, deleted_at) VALUES ($1, 'shared', 'cus_abandoned', now())",
        [workspace],
      );
      await db.query(
        `INSERT INTO private.workspace_seat_billing_events (workspace_id, customer_id, quantity)
         VALUES ($1, 'cus_abandoned', 2), ($1, 'cus_abandoned', 0)`,
        [workspace],
      );

      expect(await runOnce()).toBe(true);
      expect(expiredSessions).toEqual(["cs_open_abandoned"]);
      expect(await runOnce()).toBe(true);
      expect(await runOnce()).toBe(false);
      expect(errors).toHaveLength(0);

      const rows = (
        await db.query<{
          quantity: number;
          attempts: number;
          processed: boolean;
        }>(
          "SELECT quantity, attempts, processed_at IS NOT NULL AS processed FROM private.workspace_seat_billing_events WHERE workspace_id = $1 ORDER BY id",
          [workspace],
        )
      ).rows;
      expect(rows).toEqual([
        { quantity: 2, attempts: 0, processed: true },
        { quantity: 0, attempts: 0, processed: true },
      ]);
    } finally {
      await db.close();
    }
  });

  test("checkout completing concurrently during deleted-workspace session expiry defers and reconciles the created subscription to zero", async () => {
    const { db, pool: localPool } = await createPgliteSeatQueuePool();
    const workspace = crypto.randomUUID();
    const errors: unknown[] = [];
    const updates: Array<{
      id: string;
      params: Stripe.SubscriptionUpdateParams;
    }> = [];
    const subscriptions: Stripe.Subscription[] = [];
    let openSessions = [{ id: "cs_open_race", status: "open" }];
    const stripeApi = {
      customers: {
        retrieve: async () =>
          ({
            id: "cus_race",
            metadata: { workspace_id: workspace },
          }) as unknown as Stripe.Customer,
      },
      subscriptions: {
        list: async () => ({ data: subscriptions, has_more: false }),
        update: async (id: string, params: Stripe.SubscriptionUpdateParams) => {
          updates.push({ id, params });
          subscriptions[0].items.data[0].quantity = params.items![0].quantity!;
          Object.assign(subscriptions[0].metadata, params.metadata);
          return subscriptions[0];
        },
      },
      checkout: {
        sessions: {
          list: async () => ({ data: openSessions, has_more: false }),
          expire: async (id: string) => {
            // Simulate checkout completing right before expire runs.
            openSessions = openSessions.filter((session) => session.id !== id);
            subscriptions.push({
              id: "sub_race",
              status: "active",
              start_date: 1_750_001_000,
              schedule: null,
              metadata: {},
              items: {
                data: [
                  {
                    id: "si_race",
                    quantity: 2,
                    current_period_start: 1_750_001_000,
                    current_period_end: 1_750_004_000,
                    price: {
                      recurring: {
                        interval: "month",
                        interval_count: 1,
                        usage_type: "licensed",
                      },
                    },
                  },
                ],
              },
            } as unknown as Stripe.Subscription);
            throw Object.assign(
              new Error(
                "This Checkout Session cannot be expired because its status is 'complete'",
              ),
              {
                type: "StripeInvalidRequestError",
                rawType: "invalid_request_error",
                statusCode: 400,
              },
            );
          },
        },
      },
    } as unknown as Pick<Stripe, "customers" | "subscriptions" | "checkout">;

    const runOnce = () =>
      processWorkspaceSeatEvent(
        localPool,
        (event) =>
          reconcileWorkspaceSeatEvent(event, stripeApi, () => 1_750_001_500),
        (error) => errors.push(error),
      );

    try {
      await db.query(
        "INSERT INTO public.workspaces (id, kind, stripe_customer_id, deleted_at) VALUES ($1, 'shared', 'cus_race', to_timestamp($2))",
        [workspace, 1_750_000_800],
      );
      await db.query(
        `INSERT INTO private.workspace_seat_billing_events (workspace_id, customer_id, quantity, occurred_at)
         VALUES ($1, 'cus_race', 2, to_timestamp($2)),
                ($1, 'cus_race', 0, to_timestamp($3))`,
        [workspace, 1_750_000_500, 1_750_000_800],
      );

      // First attempt hits concurrent completion during expire and defers instead of discarding.
      expect(await runOnce()).toBe(true);
      expect(updates).toHaveLength(0);
      expect(errors).toHaveLength(0);

      const deferredRows = (
        await db.query<{ quantity: number; processed: boolean }>(
          "SELECT quantity, processed_at IS NOT NULL AS processed FROM private.workspace_seat_billing_events WHERE workspace_id = $1 ORDER BY id",
          [workspace],
        )
      ).rows;
      expect(deferredRows).toEqual([
        { quantity: 2, processed: false },
        { quantity: 0, processed: false },
      ]);

      // Retry sees the newly created subscription and reconciles it to 0 seats.
      await db.query(
        "UPDATE private.workspace_seat_billing_events SET next_attempt_at = now() WHERE workspace_id = $1 AND processed_at IS NULL",
        [workspace],
      );
      expect(await runOnce()).toBe(true);
      expect(await runOnce()).toBe(true);
      expect(await runOnce()).toBe(false);
      expect(errors).toHaveLength(0);
      expect(subscriptions[0].items.data[0].quantity).toBe(0);
      expect(
        updates.map((update) => ({
          id: update.id,
          quantity: update.params.items?.[0]?.quantity,
          proration_date: update.params.proration_date,
        })),
      ).toEqual([
        { id: "sub_race", quantity: 0, proration_date: 1_750_001_000 },
      ]);
    } finally {
      await db.close();
    }
  });

  test("workspace seat worker stop awaits an in-flight run before ending the pool", async () => {
    const started = Promise.withResolvers<void>();
    const finishRun = Promise.withResolvers<void>();
    const events: string[] = [];
    const stop = createWorkspaceSeatWorker({
      pool: {
        end: async () => {
          events.push("pool_ended");
        },
      },
      processEvent: async () => {
        events.push("process_started");
        started.resolve();
        await finishRun.promise;
        events.push("process_finished");
        return true;
      },
      onWorkerError: (error) => {
        throw error;
      },
      intervalMs: 10,
    });

    await started.promise;
    let stopResolved = false;
    const stopping = stop().then(() => {
      stopResolved = true;
    });
    await Promise.resolve();
    expect(stopResolved).toBe(false);
    expect(events).toEqual(["process_started"]);

    finishRun.resolve();
    await stopping;
    expect(stopResolved).toBe(true);
    expect(events).toEqual([
      "process_started",
      "process_finished",
      "pool_ended",
    ]);
  });
});

describe.skipIf(!pool)("durable seat queue (isolated Postgres)", () => {
  test.each(["checkout", "failure"] as const)(
    "%s retry deadline starts after reconciliation finishes",
    async (outcome) => {
      const workspace = crypto.randomUUID();
      const errors: unknown[] = [];
      let finishedAt: Date | undefined;
      try {
        await pool!.query(
          "INSERT INTO private.workspace_seat_billing_events (workspace_id, customer_id, quantity) VALUES ($1, 'cus_waiting', 1)",
          [workspace],
        );
        await processWorkspaceSeatEvent(
          pool!,
          async () => {
            await pool!.query("SELECT pg_sleep(0.2)");
            const result = await pool!.query(
              "SELECT clock_timestamp() AS finished_at",
            );
            finishedAt = result.rows[0].finished_at;
            if (outcome === "failure") throw new Error("Stripe request failed");
            return {
              state: "deferred",
              reason: "waiting_for_subscription",
              retryDelaySeconds: 60,
            };
          },
          (error) => errors.push(error),
        );
        const result = await pool!.query(
          "SELECT next_attempt_at FROM private.workspace_seat_billing_events WHERE workspace_id = $1",
          [workspace],
        );
        expect(
          result.rows[0].next_attempt_at.getTime() - finishedAt!.getTime(),
        ).toBeGreaterThanOrEqual(outcome === "checkout" ? 60_000 : 15_000);
        expect(errors).toHaveLength(outcome === "checkout" ? 0 : 1);
      } finally {
        await pool!.query(
          "DELETE FROM private.workspace_seat_billing_events WHERE workspace_id = $1",
          [workspace],
        );
      }
    },
  );
  test("checkout waits stay pending and block later seats without reporting an error", async () => {
    const workspace = crypto.randomUUID();
    const errors: unknown[] = [];
    try {
      await pool!.query(
        "INSERT INTO private.workspace_seat_billing_events (workspace_id, customer_id, quantity) VALUES ($1, 'cus_waiting', 1), ($1, 'cus_waiting', 2)",
        [workspace],
      );
      await processWorkspaceSeatEvent(
        pool!,
        async () => ({
          state: "deferred",
          reason: "waiting_for_subscription",
          retryDelaySeconds: 60,
        }),
        (error) => errors.push(error),
      );
      const state = await pool!.query(
        "SELECT attempts, processed_at, next_attempt_at > now() AS backed_off FROM private.workspace_seat_billing_events WHERE workspace_id = $1 ORDER BY id",
        [workspace],
      );
      expect(state.rows[0]).toMatchObject({
        attempts: 0,
        processed_at: null,
        backed_off: true,
      });
      expect(state.rows[1].processed_at).toBeNull();
      expect(
        await processWorkspaceSeatEvent(
          pool!,
          async () => {
            throw new Error("overtook checkout");
          },
          (error) => errors.push(error),
        ),
      ).toBe(false);
      await pool!.query(
        "UPDATE private.workspace_seat_billing_events SET next_attempt_at = now() WHERE workspace_id = $1",
        [workspace],
      );
      const quantities: number[] = [];
      const consume = () =>
        processWorkspaceSeatEvent(
          pool!,
          async (event) => {
            quantities.push(event.quantity);
            return {
              state: "applied",
              subscriptionId: "sub_team",
              quantity: event.quantity,
              prorationDate: 1_750_000_500,
            };
          },
          (error) => errors.push(error),
        );
      await consume();
      await consume();
      expect(quantities).toEqual([1, 2]);
      expect(await consume()).toBe(false);
      expect(errors).toHaveLength(0);
    } finally {
      await pool!.query(
        "DELETE FROM private.workspace_seat_billing_events WHERE workspace_id = $1",
        [workspace],
      );
    }
  });

  test("concurrent workers cannot overtake a workspace event; failures persist and retry in order", async () => {
    const workspace = crypto.randomUUID();
    const another = crypto.randomUUID();
    const seen: number[] = [];
    const errors: unknown[] = [];
    try {
      await pool!.query(
        `INSERT INTO private.workspace_seat_billing_events (workspace_id, customer_id, quantity)
        VALUES ($1, 'cus_test', 2), ($1, 'cus_test', 3), ($2, 'cus_other', 1)`,
        [workspace, another],
      );
      let release!: () => void;
      let acquired!: () => void;
      const barrier = new Promise<void>((resolve) => {
        release = resolve;
      });
      const started = new Promise<void>((resolve) => {
        acquired = resolve;
      });
      const first = processWorkspaceSeatEvent(
        pool!,
        async (event) => {
          expect(event.workspace_id).toBe(workspace);
          seen.push(event.quantity);
          acquired();
          await barrier;
          throw new Error("Stripe unavailable");
        },
        (error) => errors.push(error),
      );
      await started;
      try {
        // The other workspace can proceed, but quantity 3 must wait behind 2.
        await processWorkspaceSeatEvent(
          pool!,
          async (event) => {
            expect(event.workspace_id).toBe(another);
            return {
              state: "applied",
              subscriptionId: "sub_other",
              quantity: event.quantity,
              prorationDate: 1_750_000_500,
            };
          },
          (error) => errors.push(error),
        );
      } finally {
        release();
      }
      await first;
      expect(errors).toHaveLength(1);
      expect(
        await processWorkspaceSeatEvent(
          pool!,
          async () => {
            throw new Error("overtook retry");
          },
          (error) => errors.push(error),
        ),
      ).toBe(false);
      const state = await pool!.query(
        `SELECT attempts, processed_at, next_attempt_at > now() AS backed_off
        FROM private.workspace_seat_billing_events WHERE workspace_id = $1 ORDER BY id`,
        [workspace],
      );
      expect(state.rows[0]).toMatchObject({
        attempts: 1,
        processed_at: null,
        backed_off: true,
      });
      await pool!.query(
        "UPDATE private.workspace_seat_billing_events SET next_attempt_at = now() WHERE workspace_id = $1",
        [workspace],
      );
      const consume = async () =>
        processWorkspaceSeatEvent(
          pool!,
          async (event) => {
            seen.push(event.quantity);
            return {
              state: "applied",
              subscriptionId: "sub_test",
              quantity: event.quantity,
              prorationDate: 1_750_000_500,
            };
          },
          (error) => errors.push(error),
        );
      await consume();
      await consume();
      expect(seen).toEqual([2, 2, 3]);
      expect(await consume()).toBe(false);
      expect(errors).toHaveLength(1);
    } finally {
      await pool!.query(
        "DELETE FROM private.workspace_seat_billing_events WHERE workspace_id = ANY($1::uuid[])",
        [[workspace, another]],
      );
    }
  });
  test("concurrent member additions capture successive quantities", async () => {
    const suffix = crypto.randomUUID();
    const names = ["owner", "first", "second"].map(
      (name) => `${name}-${suffix}`,
    );
    const setup = await pool!.connect();
    let workspace: string | undefined;
    let users: string[] = [];
    try {
      users = names.map(() => crypto.randomUUID());
      for (let index = 0; index < users.length; index++) {
        await setup.query(
          "INSERT INTO auth.users (id, email, email_confirmed_at, created_at, updated_at) VALUES ($1, $2, now(), now(), now())",
          [users[index], `${names[index]}@example.com`],
        );
      }
      await setup.query(
        "SELECT set_config('request.jwt.claim.sub', $1, false)",
        [users[0]],
      );
      await setup.query("SET ROLE authenticated");
      const created = await setup.query(
        "SELECT workspace_id FROM public.create_workspace('Concurrent billing test')",
      );
      workspace = created.rows[0].workspace_id;
      await setup.query("RESET ROLE");
      await setup.query(
        "UPDATE public.workspaces SET stripe_customer_id = $2, seat_limit = 1 WHERE id = $1",
        [workspace, `cus_concurrency_${suffix}`],
      );
      await Promise.all(
        users
          .slice(1)
          .map((user) =>
            pool!.query(
              "INSERT INTO public.workspace_memberships (workspace_id, user_id, role) VALUES ($1, $2, 'member')",
              [workspace, user],
            ),
          ),
      );
      const events = await setup.query(
        "SELECT quantity FROM private.workspace_seat_billing_events WHERE workspace_id = $1 ORDER BY id",
        [workspace],
      );
      expect(events.rows.map((row) => row.quantity)).toEqual([1, 2, 3]);
    } finally {
      await setup.query("RESET ROLE");
      await setup.query(
        "SELECT set_config('request.jwt.claim.sub', '', false)",
      );
      if (workspace) {
        await setup.query("DELETE FROM public.workspaces WHERE id = $1", [
          workspace,
        ]);
        await setup.query(
          "DELETE FROM private.workspace_seat_billing_events WHERE workspace_id = $1",
          [workspace],
        );
      }
      await setup.query(
        "DELETE FROM public.workspaces WHERE owner_user_id = ANY($1::uuid[])",
        [users],
      );
      await setup.query("DELETE FROM auth.users WHERE id = ANY($1::uuid[])", [
        users,
      ]);
      setup.release();
    }
  });

  test("pre-renewal membership edit committing during workspace lock wait prevents stale renewal proration", async () => {
    const suffix = crypto.randomUUID();
    const owner = crypto.randomUUID();
    const customerId = `cus_renewal_race_${suffix}`;
    const setup = await pool!.connect();
    const membershipTx = await pool!.connect();
    let workspace: string | undefined;
    let membershipInTx = false;
    try {
      await setup.query(
        "INSERT INTO auth.users (id, email, email_confirmed_at, created_at, updated_at) VALUES ($1, $2, now(), now(), now())",
        [owner, `renewal-race-${suffix}@example.com`],
      );
      await setup.query(
        "SELECT set_config('request.jwt.claim.sub', $1, false)",
        [owner],
      );
      await setup.query("SET ROLE authenticated");
      const created = await setup.query(
        "SELECT workspace_id FROM public.create_workspace('Renewal lock race test')",
      );
      workspace = created.rows[0].workspace_id;
      await setup.query("RESET ROLE");
      await setup.query(
        "UPDATE public.workspaces SET stripe_customer_id = $2, seat_limit = 3 WHERE id = $1",
        [workspace, customerId],
      );
      await setup.query(
        "DELETE FROM private.workspace_seat_billing_events WHERE workspace_id = $1",
        [workspace],
      );
      await setup.query(
        `INSERT INTO private.workspace_seat_billing_events (workspace_id, customer_id, quantity, occurred_at)
         VALUES ($1, $2, 4, to_timestamp($3))`,
        [workspace, customerId, 1_750_000_200],
      );

      // Hold the workspace lock as an in-flight pre-renewal membership edit
      // that removes a seat back down to Stripe's renewed quantity of 3.
      const membershipPid = (
        await membershipTx.query<{ pid: number }>(
          "SELECT pg_backend_pid() AS pid",
        )
      ).rows[0].pid;
      await membershipTx.query("BEGIN");
      membershipInTx = true;
      await membershipTx.query(
        "SELECT 1 FROM public.workspaces WHERE id = $1 FOR UPDATE",
        [workspace],
      );
      await membershipTx.query(
        `INSERT INTO private.workspace_seat_billing_events (workspace_id, customer_id, quantity, occurred_at)
         VALUES ($1, $2, 3, to_timestamp($3))`,
        [workspace, customerId, 1_750_002_900],
      );

      const updates: Array<{
        quantity: number | undefined;
        proration_date: number | undefined;
      }> = [];
      const errors: unknown[] = [];
      const subscription = {
        id: "sub_renewal_race",
        status: "active",
        start_date: 1_750_000_000,
        schedule: null,
        metadata: {},
        items: {
          data: [
            {
              id: "si_renewal_race",
              quantity: 3,
              current_period_start: 1_750_003_000,
              current_period_end: 1_750_006_000,
              price: {
                recurring: {
                  interval: "month",
                  interval_count: 1,
                  usage_type: "licensed",
                },
              },
            },
          ],
        },
      } as unknown as Stripe.Subscription;
      const stripeApi = {
        customers: {
          retrieve: async () =>
            ({
              id: customerId,
              metadata: { workspace_id: workspace },
            }) as unknown as Stripe.Customer,
        },
        subscriptions: {
          list: async () => ({ data: [subscription], has_more: false }),
          update: async (
            _id: string,
            params: Stripe.SubscriptionUpdateParams,
          ) => {
            updates.push({
              quantity: params.items?.[0]?.quantity,
              proration_date: params.proration_date,
            });
            subscription.items.data[0].quantity = params.items![0].quantity!;
            return subscription;
          },
        },
        checkout: {
          sessions: {
            list: async () => ({ data: [], has_more: false }),
            expire: async () => {
              throw new Error("must not expire checkout sessions");
            },
          },
        },
      } as unknown as Pick<Stripe, "customers" | "subscriptions" | "checkout">;

      const workerPromise = processWorkspaceSeatEvent(
        pool!,
        (event, options) =>
          reconcileWorkspaceSeatEvent(
            event,
            stripeApi,
            () => 1_750_003_500,
            options,
          ),
        (error) => errors.push(error),
      );

      // Wait until the worker's boundary lock query is actively blocked on the
      // workspace row lock before committing the pre-renewal membership edit.
      const deadline = Date.now() + 5_000;
      let workerBlocked = false;
      while (Date.now() < deadline) {
        const waiting = await setup.query<{ waiting: boolean }>(
          `SELECT EXISTS (
             SELECT 1
             FROM pg_stat_activity
             WHERE $1 = ANY(pg_blocking_pids(pid))
           ) AS waiting`,
          [membershipPid],
        );
        if (waiting.rows[0]?.waiting) {
          workerBlocked = true;
          break;
        }
        await new Promise((resolve) => setTimeout(resolve, 10));
      }
      expect(workerBlocked).toBe(true);

      await membershipTx.query("COMMIT");
      membershipInTx = false;

      expect(await workerPromise).toBe(true);
      expect(
        await processWorkspaceSeatEvent(
          pool!,
          (event, options) =>
            reconcileWorkspaceSeatEvent(
              event,
              stripeApi,
              () => 1_750_003_500,
              options,
            ),
          (error) => errors.push(error),
        ),
      ).toBe(true);
      expect(
        await processWorkspaceSeatEvent(
          pool!,
          (event, options) =>
            reconcileWorkspaceSeatEvent(
              event,
              stripeApi,
              () => 1_750_003_500,
              options,
            ),
          (error) => errors.push(error),
        ),
      ).toBe(false);

      expect(updates).toHaveLength(0);
      expect(errors).toHaveLength(1);
      expect(errors[0]).toBeInstanceOf(WorkspaceSeatQuarantineError);
    } finally {
      if (membershipInTx) {
        await membershipTx.query("ROLLBACK").catch(() => {});
      }
      membershipTx.release();
      await setup.query("RESET ROLE");
      await setup.query(
        "SELECT set_config('request.jwt.claim.sub', '', false)",
      );
      if (workspace) {
        await setup.query("DELETE FROM public.workspaces WHERE id = $1", [
          workspace,
        ]);
        await setup.query(
          "DELETE FROM private.workspace_seat_billing_events WHERE workspace_id = $1",
          [workspace],
        );
      }
      await setup.query(
        "DELETE FROM public.workspaces WHERE owner_user_id = $1",
        [owner],
      );
      await setup.query("DELETE FROM auth.users WHERE id = $1", [owner]);
      setup.release();
    }
  });
});
