import type Stripe from "stripe";

import { getCustomerOwner } from "./customer-metadata";

const PAST_DUE_PERIOD_GRACE_SECONDS = 300;
const DEFERRED_RETRY_DELAY_SECONDS = 60;
const INVOICE_WAIT_BACKOFF_SECONDS = [
  { maxElapsedSeconds: 15 * 60, delaySeconds: DEFERRED_RETRY_DELAY_SECONDS },
  { maxElapsedSeconds: 60 * 60, delaySeconds: 5 * 60 },
  { maxElapsedSeconds: 6 * 60 * 60, delaySeconds: 15 * 60 },
] as const;
const MAX_INVOICE_WAIT_RETRY_DELAY_SECONDS = 60 * 60;

export type WorkspaceSeatEvent = {
  id: string;
  workspace_id: string;
  customer_id: string;
  quantity: number;
  occurred_at: Date;
  workspace_deleted?: boolean;
};

export type WorkspaceSeatQuarantineReason =
  | "customer_deleted"
  | "customer_ownership_mismatch"
  | "no_active_subscription"
  | "multiple_active_subscriptions"
  | "unsupported_subscription_configuration"
  | "historical_period_mismatch";

export type WorkspaceSeatFollowUpReconciliation = {
  occurredAt: Date;
  retryDelaySeconds: number;
};

export type WorkspaceSeatReconciliationOptions = {
  boundaryProrationAt?: Date;
};

export type WorkspaceSeatReconciliationOutcome =
  | {
      state: "applied";
      subscriptionId: string;
      quantity: number;
      prorationDate: number;
    }
  | {
      state: "deferred";
      reason: "waiting_for_subscription" | "waiting_for_invoice_payment";
      retryDelaySeconds: number;
      subscriptionId?: string;
    }
  | {
      state: "superseded_noop";
      reason:
        | "already_applied"
        | "quantity_unchanged"
        | "deleted_workspace_without_active_subscription";
      subscriptionId?: string;
    }
  | {
      state: "quarantined_failed";
      reason: WorkspaceSeatQuarantineReason;
      message: string;
      subscriptionId?: string;
      followUpReconciliation?: WorkspaceSeatFollowUpReconciliation;
    };

export class WorkspaceSeatQuarantineError extends Error {
  readonly reason: WorkspaceSeatQuarantineReason;
  readonly subscriptionId?: string;

  constructor(
    outcome: Extract<
      WorkspaceSeatReconciliationOutcome,
      { state: "quarantined_failed" }
    >,
  ) {
    super(outcome.message);
    this.name = "WorkspaceSeatQuarantineError";
    this.reason = outcome.reason;
    this.subscriptionId = outcome.subscriptionId;
  }
}

function isStripeResourceMissingError(error: unknown) {
  if (!error || typeof error !== "object") return false;
  const candidate = error as { code?: unknown; statusCode?: unknown };
  return candidate.code === "resource_missing" || candidate.statusCode === 404;
}

function isStripeCheckoutSessionTransitionError(error: unknown) {
  if (!error || typeof error !== "object") return false;
  const candidate = error as {
    type?: unknown;
    rawType?: unknown;
    statusCode?: unknown;
  };
  return (
    candidate.statusCode === 400 ||
    candidate.type === "StripeInvalidRequestError" ||
    candidate.type === "invalid_request_error" ||
    candidate.rawType === "invalid_request_error"
  );
}

async function inspectWorkspaceSubscriptions(
  customerId: string,
  stripe: Pick<Stripe, "subscriptions">,
) {
  const active: Stripe.Subscription[] = [];
  let hasSubscriptions = false;
  let hasIncompleteSubscription = false;
  let startingAfter: string | undefined;
  for (;;) {
    const page = await stripe.subscriptions.list({
      customer: customerId,
      status: "all",
      limit: 100,
      ...(startingAfter ? { starting_after: startingAfter } : {}),
    });
    hasSubscriptions ||= page.data.length > 0;
    hasIncompleteSubscription ||= page.data.some(
      (subscription) => subscription.status === "incomplete",
    );
    active.push(
      ...page.data.filter((subscription) =>
        ["active", "trialing", "past_due", "unpaid"].includes(
          subscription.status,
        ),
      ),
    );
    if (active.length > 1 || !page.has_more) break;
    const last = page.data.at(-1)?.id;
    if (!last || last === startingAfter)
      throw new Error("Invalid subscription pagination");
    startingAfter = last;
  }
  return { active, hasSubscriptions, hasIncompleteSubscription };
}

async function expireOpenCheckoutSessions(
  customerId: string,
  stripe: Pick<Stripe, "checkout">,
): Promise<"all_expired" | "concurrent_transition"> {
  const openSessionIds: string[] = [];
  let startingAfter: string | undefined;
  for (;;) {
    const page = await stripe.checkout.sessions.list({
      customer: customerId,
      status: "open",
      limit: 100,
      ...(startingAfter ? { starting_after: startingAfter } : {}),
    });
    for (const session of page.data) {
      openSessionIds.push(session.id);
    }
    if (!page.has_more) break;
    const last = page.data.at(-1)?.id;
    if (!last || last === startingAfter)
      throw new Error("Invalid checkout session pagination");
    startingAfter = last;
  }

  let hadConcurrentTransition = false;
  for (const sessionId of openSessionIds) {
    try {
      const expired = await stripe.checkout.sessions.expire(sessionId);
      if (expired.status !== "expired") {
        hadConcurrentTransition = true;
      }
    } catch (error) {
      if (isStripeCheckoutSessionTransitionError(error)) {
        hadConcurrentTransition = true;
        continue;
      }
      throw error;
    }
  }

  return hadConcurrentTransition ? "concurrent_transition" : "all_expired";
}

function invoiceWaitRetryDelaySeconds(elapsedSeconds: number) {
  for (const step of INVOICE_WAIT_BACKOFF_SECONDS) {
    if (elapsedSeconds < step.maxElapsedSeconds) {
      return step.delaySeconds;
    }
  }
  return MAX_INVOICE_WAIT_RETRY_DELAY_SECONDS;
}

export async function reconcileWorkspaceSeatEvent(
  event: WorkspaceSeatEvent,
  stripe: Pick<Stripe, "customers" | "subscriptions" | "checkout">,
  now: () => number = () => Math.floor(Date.now() / 1000),
  options?: WorkspaceSeatReconciliationOptions,
): Promise<WorkspaceSeatReconciliationOutcome> {
  let customer: Stripe.Customer | Stripe.DeletedCustomer;
  try {
    customer = await stripe.customers.retrieve(event.customer_id);
  } catch (error) {
    if (isStripeResourceMissingError(error)) {
      return {
        state: "quarantined_failed",
        reason: "customer_deleted",
        message: "Workspace billing customer was deleted",
      };
    }
    throw error;
  }

  if (customer.deleted) {
    return {
      state: "quarantined_failed",
      reason: "customer_deleted",
      message: "Workspace billing customer was deleted",
    };
  }
  const owner = getCustomerOwner(customer.metadata);
  if (owner?.kind !== "workspace" || owner.id !== event.workspace_id) {
    return {
      state: "quarantined_failed",
      reason: "customer_ownership_mismatch",
      message: "Workspace billing customer ownership mismatch",
    };
  }

  const { active, hasSubscriptions, hasIncompleteSubscription } =
    await inspectWorkspaceSubscriptions(event.customer_id, stripe);

  if (active.length === 0 && !hasIncompleteSubscription) {
    if (event.quantity === 0 || event.workspace_deleted) {
      // Close any payable Checkout session before retiring a deleted
      // workspace's queue events, and re-check subscriptions in case a session
      // completed concurrently so the created subscription gets reconciled to 0.
      const checkoutSweep = await expireOpenCheckoutSessions(
        event.customer_id,
        stripe,
      );
      if (checkoutSweep === "concurrent_transition") {
        return {
          state: "deferred",
          reason: "waiting_for_subscription",
          retryDelaySeconds: DEFERRED_RETRY_DELAY_SECONDS,
        };
      }
      const rechecked = await inspectWorkspaceSubscriptions(
        event.customer_id,
        stripe,
      );
      if (rechecked.active.length > 0 || rechecked.hasIncompleteSubscription) {
        return {
          state: "deferred",
          reason: "waiting_for_subscription",
          retryDelaySeconds: DEFERRED_RETRY_DELAY_SECONDS,
        };
      }
      return {
        state: "superseded_noop",
        reason: "deleted_workspace_without_active_subscription",
      };
    }
    if (!hasSubscriptions) {
      return {
        state: "deferred",
        reason: "waiting_for_subscription",
        retryDelaySeconds: DEFERRED_RETRY_DELAY_SECONDS,
      };
    }
    return {
      state: "quarantined_failed",
      reason: "no_active_subscription",
      message: "Expected exactly one current workspace subscription",
    };
  }
  if (active.length === 0 && hasIncompleteSubscription) {
    return {
      state: "deferred",
      reason: "waiting_for_subscription",
      retryDelaySeconds: DEFERRED_RETRY_DELAY_SECONDS,
    };
  }
  if (active.length > 1) {
    return {
      state: "quarantined_failed",
      reason: "multiple_active_subscriptions",
      message: "Expected exactly one current workspace subscription",
    };
  }

  const subscription = active[0];
  const item = subscription.items.data[0];
  if (
    subscription.items.data.length !== 1 ||
    !item.price.recurring ||
    item.price.recurring.usage_type !== "licensed" ||
    item.price.recurring.interval_count !== 1 ||
    !["month", "year"].includes(item.price.recurring.interval) ||
    subscription.schedule
  ) {
    return {
      state: "quarantined_failed",
      reason: "unsupported_subscription_configuration",
      message: "Unsupported workspace seat subscription configuration",
      subscriptionId: subscription.id,
    };
  }

  // A retry after Stripe succeeded but the database commit failed is a no-op.
  if (
    subscription.metadata.anarlog_seat_event_id ===
    `${event.workspace_id}:${event.id}`
  ) {
    return {
      state: "superseded_noop",
      reason: "already_applied",
      subscriptionId: subscription.id,
    };
  }
  if (item.quantity === event.quantity) {
    return {
      state: "superseded_noop",
      reason: "quantity_unchanged",
      subscriptionId: subscription.id,
    };
  }

  const effectiveOccurredAt = options?.boundaryProrationAt ?? event.occurred_at;
  const occurredAt = Math.floor(effectiveOccurredAt.getTime() / 1000);
  // Never silently reprice a historical change in a later billing period.
  // A pre-checkout event may be applied at the subscription's first period start.
  const prorationDate = Math.max(occurredAt, subscription.start_date);
  const currentTime = now();
  const isPastDueOrUnpaid =
    subscription.status === "past_due" || subscription.status === "unpaid";

  if (prorationDate < item.current_period_start) {
    const followUpTimestamp =
      isPastDueOrUnpaid &&
      currentTime >= item.current_period_end + PAST_DUE_PERIOD_GRACE_SECONDS
        ? item.current_period_end
        : item.current_period_start;
    return {
      state: "quarantined_failed",
      reason: "historical_period_mismatch",
      message: "Workspace seat event needs historical invoice reconciliation",
      subscriptionId: subscription.id,
      followUpReconciliation: {
        occurredAt: new Date(followUpTimestamp * 1000),
        retryDelaySeconds: isPastDueOrUnpaid
          ? invoiceWaitRetryDelaySeconds(
              Math.max(0, currentTime - followUpTimestamp),
            )
          : 0,
      },
    };
  }

  if (prorationDate >= item.current_period_end) {
    if (isPastDueOrUnpaid) {
      return {
        state: "deferred",
        reason: "waiting_for_invoice_payment",
        retryDelaySeconds: invoiceWaitRetryDelaySeconds(
          Math.max(0, currentTime - prorationDate),
        ),
        subscriptionId: subscription.id,
      };
    }
    return {
      state: "quarantined_failed",
      reason: "historical_period_mismatch",
      message: "Workspace seat event needs historical invoice reconciliation",
      subscriptionId: subscription.id,
    };
  }

  // Preserve the invoiced quantity baseline until payment settles. The durable
  // queue then replays every change at its original time, with valid credits.
  if (isPastDueOrUnpaid) {
    if (
      currentTime >=
      item.current_period_end + PAST_DUE_PERIOD_GRACE_SECONDS
    ) {
      return {
        state: "quarantined_failed",
        reason: "historical_period_mismatch",
        message: "Workspace seat event needs historical invoice reconciliation",
        subscriptionId: subscription.id,
        followUpReconciliation: {
          occurredAt: new Date(item.current_period_end * 1000),
          retryDelaySeconds: invoiceWaitRetryDelaySeconds(
            Math.max(0, currentTime - item.current_period_end),
          ),
        },
      };
    }
    return {
      state: "deferred",
      reason: "waiting_for_invoice_payment",
      retryDelaySeconds: invoiceWaitRetryDelaySeconds(
        Math.max(0, currentTime - prorationDate),
      ),
      subscriptionId: subscription.id,
    };
  }

  const idempotencyKey = options?.boundaryProrationAt
    ? `workspace-seat-${event.workspace_id}-${event.id}-boundary-${prorationDate}`
    : `workspace-seat-${event.workspace_id}-${event.id}`;

  await stripe.subscriptions.update(
    subscription.id,
    {
      items: [{ id: item.id, quantity: event.quantity }],
      metadata: { anarlog_seat_event_id: `${event.workspace_id}:${event.id}` },
      proration_date: prorationDate,
      proration_behavior: "create_prorations",
    },
    { idempotencyKey },
  );

  return {
    state: "applied",
    subscriptionId: subscription.id,
    quantity: event.quantity,
    prorationDate,
  };
}
