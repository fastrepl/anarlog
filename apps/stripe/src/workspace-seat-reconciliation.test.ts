import { describe, expect, test } from "bun:test";
import type Stripe from "stripe";

import {
  reconcileWorkspaceSeatEvent,
  type WorkspaceSeatEvent,
} from "./workspace-seat-reconciliation";

const event: WorkspaceSeatEvent = {
  id: "42",
  workspace_id: "workspace-1",
  customer_id: "cus_team",
  quantity: 3,
  occurred_at: new Date(1_750_000_500_000),
};

const inPeriodNow = () => 1_750_001_000;

function fixture() {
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
          quantity: 2,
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
  const customer = {
    id: "cus_team",
    metadata: { workspace_id: "workspace-1" },
  } as unknown as Stripe.Customer;
  const updates: Array<{
    id: string;
    params: Stripe.SubscriptionUpdateParams;
    options: Stripe.RequestOptions;
  }> = [];
  const expiredSessionIds: string[] = [];
  let openSessions: Array<{
    id: string;
    status: "open" | "complete" | "expired";
  }> = [];
  let failAfterUpdate = false;
  const api = {
    customers: { retrieve: async () => customer },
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
        if (failAfterUpdate)
          throw new Error("Connection lost after Stripe applied the update");
        return subscription;
      },
    },
    checkout: {
      sessions: {
        list: async () => ({ data: openSessions, has_more: false }),
        expire: async (id: string) => {
          expiredSessionIds.push(id);
          openSessions = openSessions.filter((session) => session.id !== id);
          return { id, status: "expired" };
        },
      },
    },
  } as unknown as Pick<Stripe, "customers" | "subscriptions" | "checkout">;
  return {
    subscription,
    customer,
    updates,
    expiredSessionIds,
    setOpenSessions: (
      sessions: Array<{ id: string; status: "open" | "complete" | "expired" }>,
    ) => {
      openSessions = sessions;
    },
    api,
    failAfterUpdate: () => {
      failAfterUpdate = true;
    },
  };
}

describe("membership-driven Team billing", () => {
  test("waits for first checkout without updating Stripe, then reconciles the original event", async () => {
    const f = fixture();
    const list = f.api.subscriptions.list;
    f.api.subscriptions.list = (async () => ({
      data: [],
      has_more: false,
    })) as unknown as typeof list;
    expect(
      await reconcileWorkspaceSeatEvent(event, f.api, inPeriodNow),
    ).toEqual({
      state: "deferred",
      reason: "waiting_for_subscription",
      retryDelaySeconds: 60,
    });
    expect(f.updates).toHaveLength(0);
    f.api.subscriptions.list = list;
    expect(
      await reconcileWorkspaceSeatEvent(event, f.api, inPeriodNow),
    ).toEqual({
      state: "applied",
      subscriptionId: "sub_team",
      quantity: 3,
      prorationDate: 1_750_000_500,
    });
    expect(f.updates).toHaveLength(1);
    expect(f.updates[0].params.proration_date).toBe(1_750_000_500);
  });

  test("waits for incomplete checkout and resumes after payment", async () => {
    const f = fixture();
    f.subscription.status = "incomplete";
    expect(
      await reconcileWorkspaceSeatEvent(event, f.api, inPeriodNow),
    ).toEqual({
      state: "deferred",
      reason: "waiting_for_subscription",
      retryDelaySeconds: 60,
    });
    expect(f.updates).toHaveLength(0);
    f.subscription.status = "active";
    expect(
      await reconcileWorkspaceSeatEvent(event, f.api, inPeriodNow),
    ).toEqual({
      state: "applied",
      subscriptionId: "sub_team",
      quantity: 3,
      prorationDate: 1_750_000_500,
    });
    expect(f.updates).toHaveLength(1);
  });

  test("expired checkout quarantines with an actionable reconciliation error", async () => {
    const f = fixture();
    f.subscription.status = "incomplete_expired";
    expect(
      await reconcileWorkspaceSeatEvent(event, f.api, inPeriodNow),
    ).toEqual({
      state: "quarantined_failed",
      reason: "no_active_subscription",
      message: "Expected exactly one current workspace subscription",
    });
    expect(f.updates).toHaveLength(0);
  });

  test("soft-deleting a workspace with a canceled subscription expires open checkout sessions before resolving as superseded_noop", async () => {
    const f = fixture();
    f.subscription.status = "canceled";
    f.setOpenSessions([{ id: "cs_recheckout", status: "open" }]);
    expect(
      await reconcileWorkspaceSeatEvent(
        { ...event, quantity: 0 },
        f.api,
        inPeriodNow,
      ),
    ).toEqual({
      state: "superseded_noop",
      reason: "deleted_workspace_without_active_subscription",
    });
    expect(f.expiredSessionIds).toEqual(["cs_recheckout"]);
    expect(f.updates).toHaveLength(0);
  });

  test("deleted workspace defers if a subscription appears between the initial scan and checkout session sweep", async () => {
    const f = fixture();
    let listCalls = 0;
    f.api.subscriptions.list = (async () => {
      listCalls++;
      return {
        data: listCalls === 1 ? [] : [f.subscription],
        has_more: false,
      };
    }) as unknown as typeof f.api.subscriptions.list;
    expect(
      await reconcileWorkspaceSeatEvent(
        { ...event, quantity: 0, workspace_deleted: true },
        f.api,
        inPeriodNow,
      ),
    ).toEqual({
      state: "deferred",
      reason: "waiting_for_subscription",
      retryDelaySeconds: 60,
    });
    expect(f.updates).toHaveLength(0);
  });

  test("adds a member at the join time and accrues proration without an immediate invoice", async () => {
    const f = fixture();
    await reconcileWorkspaceSeatEvent(event, f.api, inPeriodNow);
    expect(f.updates).toEqual([
      {
        id: "sub_team",
        params: {
          items: [{ id: "si_team", quantity: 3 }],
          metadata: { anarlog_seat_event_id: "workspace-1:42" },
          proration_date: 1_750_000_500,
          proration_behavior: "create_prorations",
        },
        options: { idempotencyKey: "workspace-seat-workspace-1-42" },
      },
    ]);
  });

  test.each(["past_due", "unpaid"] as const)(
    "%s changes wait for payment, then bill every transition at its original time",
    async (status) => {
      const f = fixture();
      f.subscription.status = status;
      const removal = { ...event, quantity: 1 };
      expect(
        await reconcileWorkspaceSeatEvent(removal, f.api, inPeriodNow),
      ).toEqual({
        state: "deferred",
        reason: "waiting_for_invoice_payment",
        retryDelaySeconds: 60,
        subscriptionId: "sub_team",
      });
      expect(
        await reconcileWorkspaceSeatEvent(event, f.api, inPeriodNow),
      ).toEqual({
        state: "deferred",
        reason: "waiting_for_invoice_payment",
        retryDelaySeconds: 60,
        subscriptionId: "sub_team",
      });
      expect(f.updates).toHaveLength(0);
      expect(f.subscription.items.data[0].quantity).toBe(2);
      f.subscription.status = "active";
      await reconcileWorkspaceSeatEvent(removal, f.api, inPeriodNow);
      await reconcileWorkspaceSeatEvent(
        {
          ...event,
          id: "43",
          quantity: 3,
          occurred_at: new Date(1_750_000_900_000),
        },
        f.api,
        inPeriodNow,
      );
      expect(f.updates.map((u) => u.params.proration_behavior)).toEqual([
        "create_prorations",
        "create_prorations",
      ]);
      expect(f.updates.map((u) => u.params.proration_date)).toEqual([
        1_750_000_500, 1_750_000_900,
      ]);
      expect(f.updates.map((u) => u.params.items![0].quantity)).toEqual([1, 3]);
    },
  );

  test("past_due deferral crossing a billing period boundary quarantines with current-period follow-up", async () => {
    const f = fixture();
    f.subscription.status = "past_due";
    expect(
      await reconcileWorkspaceSeatEvent(event, f.api, inPeriodNow),
    ).toEqual({
      state: "deferred",
      reason: "waiting_for_invoice_payment",
      retryDelaySeconds: 60,
      subscriptionId: "sub_team",
    });
    // Past-due grace expires before Stripe advances current_period_end:
    // quarantine the historical event and defer its next-period follow-up.
    expect(
      await reconcileWorkspaceSeatEvent(event, f.api, () => 1_750_003_400),
    ).toEqual({
      state: "quarantined_failed",
      reason: "historical_period_mismatch",
      message: "Workspace seat event needs historical invoice reconciliation",
      subscriptionId: "sub_team",
      followUpReconciliation: {
        occurredAt: new Date(1_750_003_000_000),
        retryDelaySeconds: 60,
      },
    });
    expect(
      await reconcileWorkspaceSeatEvent(
        { ...event, id: "43", occurred_at: new Date(1_750_003_000_000) },
        f.api,
        () => 1_750_003_460,
      ),
    ).toEqual({
      state: "deferred",
      reason: "waiting_for_invoice_payment",
      retryDelaySeconds: 60,
      subscriptionId: "sub_team",
    });
    // Longer invoice waits apply bounded increasing retry delays.
    expect(
      await reconcileWorkspaceSeatEvent(
        { ...event, id: "43", occurred_at: new Date(1_750_003_000_000) },
        f.api,
        () => 1_750_004_200,
      ),
    ).toEqual({
      state: "deferred",
      reason: "waiting_for_invoice_payment",
      retryDelaySeconds: 300,
      subscriptionId: "sub_team",
    });
    expect(
      await reconcileWorkspaceSeatEvent(
        { ...event, id: "43", occurred_at: new Date(1_750_003_000_000) },
        f.api,
        () => 1_750_010_200,
      ),
    ).toEqual({
      state: "deferred",
      reason: "waiting_for_invoice_payment",
      retryDelaySeconds: 900,
      subscriptionId: "sub_team",
    });
    expect(
      await reconcileWorkspaceSeatEvent(
        { ...event, id: "43", occurred_at: new Date(1_750_003_000_000) },
        f.api,
        () => 1_750_030_000,
      ),
    ).toEqual({
      state: "deferred",
      reason: "waiting_for_invoice_payment",
      retryDelaySeconds: 3600,
      subscriptionId: "sub_team",
    });
    // Period rolls over while past_due; event occurred in the previous period.
    f.subscription.items.data[0].current_period_start = 1_750_003_000;
    f.subscription.items.data[0].current_period_end = 1_750_006_000;
    expect(
      await reconcileWorkspaceSeatEvent(event, f.api, () => 1_750_003_500),
    ).toEqual({
      state: "quarantined_failed",
      reason: "historical_period_mismatch",
      message: "Workspace seat event needs historical invoice reconciliation",
      subscriptionId: "sub_team",
      followUpReconciliation: {
        occurredAt: new Date(1_750_003_000_000),
        retryDelaySeconds: 60,
      },
    });
    expect(
      await reconcileWorkspaceSeatEvent(event, f.api, () => 1_750_004_200),
    ).toEqual({
      state: "quarantined_failed",
      reason: "historical_period_mismatch",
      message: "Workspace seat event needs historical invoice reconciliation",
      subscriptionId: "sub_team",
      followUpReconciliation: {
        occurredAt: new Date(1_750_003_000_000),
        retryDelaySeconds: 300,
      },
    });
    expect(f.updates).toHaveLength(0);
  });

  test("canceled subscription history is paginated before deciding uniqueness", async () => {
    const f = fixture();
    const cursors: Array<string | undefined> = [];
    f.api.subscriptions.list = (async (
      params: Stripe.SubscriptionListParams,
    ) => {
      cursors.push(params.starting_after);
      return params.starting_after
        ? { data: [f.subscription], has_more: false }
        : {
            data: [{ ...f.subscription, id: "sub_old", status: "canceled" }],
            has_more: true,
          };
    }) as typeof f.api.subscriptions.list;
    await reconcileWorkspaceSeatEvent(event, f.api, inPeriodNow);
    expect(cursors).toEqual([undefined, "sub_old"]);
    expect(f.updates).toHaveLength(1);
  });

  test("a second current subscription on a later page is quarantined", async () => {
    const f = fixture();
    f.api.subscriptions.list = (async (
      params: Stripe.SubscriptionListParams,
    ) => ({
      data: [
        {
          ...f.subscription,
          id: params.starting_after ? "sub_second" : "sub_first",
        },
      ],
      has_more: !params.starting_after,
    })) as typeof f.api.subscriptions.list;
    expect(
      await reconcileWorkspaceSeatEvent(event, f.api, inPeriodNow),
    ).toEqual({
      state: "quarantined_failed",
      reason: "multiple_active_subscriptions",
      message: "Expected exactly one current workspace subscription",
    });
    expect(f.updates).toHaveLength(0);
  });

  test("annual plans preserve their existing renewal schedule", async () => {
    const f = fixture();
    f.subscription.items.data[0].price.recurring!.interval = "year";
    await reconcileWorkspaceSeatEvent(event, f.api, inPeriodNow);
    expect(f.updates).toHaveLength(1);
    expect(f.updates[0].params.proration_behavior).toBe("create_prorations");
  });

  test("a retry after a successful Stripe write cannot charge twice", async () => {
    const f = fixture();
    f.failAfterUpdate();
    await expect(
      reconcileWorkspaceSeatEvent(event, f.api, inPeriodNow),
    ).rejects.toThrow("Connection lost");
    // Even an external quantity edit after the uncertain write cannot replay it.
    f.subscription.items.data[0].quantity = 4;
    expect(
      await reconcileWorkspaceSeatEvent(event, f.api, inPeriodNow),
    ).toEqual({
      state: "superseded_noop",
      reason: "already_applied",
      subscriptionId: "sub_team",
    });
    expect(f.updates).toHaveLength(1);
  });

  test("unchanged quantity does not create invoice items", async () => {
    const f = fixture();
    expect(
      await reconcileWorkspaceSeatEvent(
        { ...event, quantity: 2 },
        f.api,
        inPeriodNow,
      ),
    ).toEqual({
      state: "superseded_noop",
      reason: "quantity_unchanged",
      subscriptionId: "sub_team",
    });
    expect(f.updates).toHaveLength(0);
  });

  test("pre-checkout reconciliation starts at the first paid period", async () => {
    const f = fixture();
    await reconcileWorkspaceSeatEvent(
      { ...event, occurred_at: new Date(1_749_999_000_000) },
      f.api,
      inPeriodNow,
    );
    expect(f.updates[0].params.proration_date).toBe(f.subscription.start_date);
  });

  test("historical changes cannot silently move into a later invoice period", async () => {
    const f = fixture();
    f.subscription.items.data[0].current_period_start = 1_750_003_000;
    f.subscription.items.data[0].current_period_end = 1_750_006_000;
    expect(
      await reconcileWorkspaceSeatEvent(event, f.api, () => 1_750_003_500),
    ).toEqual({
      state: "quarantined_failed",
      reason: "historical_period_mismatch",
      message: "Workspace seat event needs historical invoice reconciliation",
      subscriptionId: "sub_team",
      followUpReconciliation: {
        occurredAt: new Date(1_750_003_000_000),
        retryDelaySeconds: 0,
      },
    });
    expect(f.updates).toHaveLength(0);

    expect(
      await reconcileWorkspaceSeatEvent(event, f.api, () => 1_750_003_500, {
        boundaryProrationAt: new Date(1_750_003_000_000),
      }),
    ).toEqual({
      state: "applied",
      subscriptionId: "sub_team",
      quantity: 3,
      prorationDate: 1_750_003_000,
    });
    expect(f.updates).toEqual([
      {
        id: "sub_team",
        params: {
          items: [{ id: "si_team", quantity: 3 }],
          metadata: { anarlog_seat_event_id: "workspace-1:42" },
          proration_date: 1_750_003_000,
          proration_behavior: "create_prorations",
        },
        options: {
          idempotencyKey: "workspace-seat-workspace-1-42-boundary-1750003000",
        },
      },
    ]);
  });

  test("quarantines personal or conflicting customer ownership", async () => {
    const f = fixture();
    f.customer.metadata = { user_id: "someone" };
    expect(
      await reconcileWorkspaceSeatEvent(event, f.api, inPeriodNow),
    ).toEqual({
      state: "quarantined_failed",
      reason: "customer_ownership_mismatch",
      message: "Workspace billing customer ownership mismatch",
    });
    expect(f.updates).toHaveLength(0);
  });

  test("quarantines scheduled or multi-item subscriptions", async () => {
    const f = fixture();
    f.subscription.schedule = "sub_sched";
    expect(
      await reconcileWorkspaceSeatEvent(event, f.api, inPeriodNow),
    ).toEqual({
      state: "quarantined_failed",
      reason: "unsupported_subscription_configuration",
      message: "Unsupported workspace seat subscription configuration",
      subscriptionId: "sub_team",
    });
    f.subscription.schedule = null;
    f.subscription.items.data.push(f.subscription.items.data[0]);
    expect(
      await reconcileWorkspaceSeatEvent(event, f.api, inPeriodNow),
    ).toEqual({
      state: "quarantined_failed",
      reason: "unsupported_subscription_configuration",
      message: "Unsupported workspace seat subscription configuration",
      subscriptionId: "sub_team",
    });
    expect(f.updates).toHaveLength(0);
  });
});
