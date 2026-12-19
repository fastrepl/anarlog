import type pg from "pg";

import {
  WorkspaceSeatQuarantineError,
  type WorkspaceSeatEvent,
  type WorkspaceSeatFollowUpReconciliation,
  type WorkspaceSeatReconciliationOptions,
  type WorkspaceSeatReconciliationOutcome,
} from "./workspace-seat-reconciliation";

const MAX_TRACKED_BOUNDARY_QUARANTINES = 10_000;
const reportedBoundaryQuarantines = new WeakMap<
  Pick<pg.Pool, "connect">,
  Map<string, number>
>();

function recordReportedBoundaryQuarantine(
  pool: Pick<pg.Pool, "connect">,
  eventId: string,
  boundaryTimestampMs: number,
) {
  let reported = reportedBoundaryQuarantines.get(pool);
  if (!reported) {
    reported = new Map<string, number>();
    reportedBoundaryQuarantines.set(pool, reported);
  }
  reported.delete(eventId);
  reported.set(eventId, boundaryTimestampMs);
  if (reported.size > MAX_TRACKED_BOUNDARY_QUARANTINES) {
    const oldest = reported.keys().next().value;
    if (oldest !== undefined) {
      reported.delete(oldest);
    }
  }
}

function clearReportedBoundaryQuarantine(
  pool: Pick<pg.Pool, "connect">,
  eventId: string,
) {
  reportedBoundaryQuarantines.get(pool)?.delete(eventId);
}

async function isLatestPrePeriodBoundaryEvent(
  client: Pick<pg.PoolClient, "query">,
  event: WorkspaceSeatEvent,
  boundaryOccurredAt: Date,
  releaseWorkspaceLock: boolean,
): Promise<boolean> {
  if (releaseWorkspaceLock) {
    await client.query("SAVEPOINT workspace_seat_boundary_check");
  }
  const lockResult = await client.query(
    "SELECT 1 FROM public.workspaces WHERE id = $1 FOR UPDATE",
    [event.workspace_id],
  );
  let isBoundaryEvent = false;
  if (lockResult.rows.length > 0) {
    const boundaryCheck = await client.query<{
      matches_workspace: boolean;
      has_later_pre_period_event: boolean;
    }>(
      `SELECT
         workspace.kind = 'shared'
           AND workspace.stripe_customer_id = $2 AS matches_workspace,
         EXISTS (
           SELECT 1
           FROM private.workspace_seat_billing_events AS later
           WHERE later.workspace_id = $1
             AND later.id > $3
             AND later.processed_at IS NULL
             AND later.occurred_at < $4::timestamptz
         ) AS has_later_pre_period_event
       FROM public.workspaces AS workspace
       WHERE workspace.id = $1`,
      [
        event.workspace_id,
        event.customer_id,
        event.id,
        boundaryOccurredAt.toISOString(),
      ],
    );
    const boundary = boundaryCheck.rows[0];
    isBoundaryEvent = Boolean(
      boundary?.matches_workspace && !boundary.has_later_pre_period_event,
    );
  }
  if (releaseWorkspaceLock) {
    await client.query("ROLLBACK TO SAVEPOINT workspace_seat_boundary_check");
    await client.query("RELEASE SAVEPOINT workspace_seat_boundary_check");
  }
  return isBoundaryEvent;
}

type QuarantinedOutcome = Extract<
  WorkspaceSeatReconciliationOutcome,
  { state: "quarantined_failed" }
>;

export type WorkspaceSeatEventTransition =
  | { state: "resolved"; quarantine?: QuarantinedOutcome }
  | { state: "waiting"; retryDelaySeconds: number }
  | {
      state: "boundary_waiting";
      retryDelaySeconds: number;
      boundaryTimestampMs: number;
      quarantine?: QuarantinedOutcome;
    }
  | { state: "boundary_rollover" }
  | { state: "failed"; error: unknown };

export function nextWorkspaceSeatEventTransition(
  outcome: WorkspaceSeatReconciliationOutcome,
  boundary?: {
    followUp: WorkspaceSeatFollowUpReconciliation;
    reported: boolean;
    outcome?: WorkspaceSeatReconciliationOutcome;
  },
): WorkspaceSeatEventTransition {
  if (outcome.state === "applied" || outcome.state === "superseded_noop") {
    return { state: "resolved" };
  }
  if (outcome.state === "deferred") {
    return { state: "waiting", retryDelaySeconds: outcome.retryDelaySeconds };
  }
  if (outcome.state !== "quarantined_failed") {
    const exhaustive: never = outcome;
    throw new Error(`Unhandled workspace seat outcome: ${exhaustive}`);
  }
  if (!boundary) return { state: "resolved", quarantine: outcome };
  const boundaryTimestampMs = boundary.followUp.occurredAt.getTime();
  const quarantine = boundary.reported ? undefined : outcome;
  if (boundary.followUp.retryDelaySeconds > 0) {
    return {
      state: "boundary_waiting",
      retryDelaySeconds: boundary.followUp.retryDelaySeconds,
      boundaryTimestampMs,
      quarantine,
    };
  }
  const boundaryOutcome =
    boundary.outcome as WorkspaceSeatReconciliationOutcome;
  if (
    boundaryOutcome.state === "applied" ||
    boundaryOutcome.state === "superseded_noop"
  ) {
    return { state: "resolved", quarantine };
  }
  if (boundaryOutcome.state === "deferred") {
    return {
      state: "boundary_waiting",
      retryDelaySeconds: boundaryOutcome.retryDelaySeconds,
      boundaryTimestampMs,
      quarantine,
    };
  }
  if (boundaryOutcome.state !== "quarantined_failed") {
    const exhaustive: never = boundaryOutcome;
    throw new Error(`Unhandled workspace seat boundary outcome: ${exhaustive}`);
  }
  const nextFollowUp = boundaryOutcome.followUpReconciliation;
  if (nextFollowUp && nextFollowUp.occurredAt.getTime() > boundaryTimestampMs) {
    return { state: "boundary_rollover" };
  }
  if (nextFollowUp && nextFollowUp.retryDelaySeconds > 0) {
    return {
      state: "boundary_waiting",
      retryDelaySeconds: nextFollowUp.retryDelaySeconds,
      boundaryTimestampMs,
      quarantine: boundary.reported ? undefined : boundaryOutcome,
    };
  }
  return { state: "resolved", quarantine: boundaryOutcome };
}

const RETRY_AT = "clock_timestamp() + make_interval(secs => $2)";
const TRANSITION_UPDATES = {
  resolved: "processed_at = now()",
  waiting: `next_attempt_at = ${RETRY_AT}`,
  boundary_waiting: `next_attempt_at = ${RETRY_AT}`,
  boundary_rollover: "next_attempt_at = now()",
  failed:
    "next_attempt_at = clock_timestamp() + make_interval(secs => LEAST(3600, 15 * power(2, LEAST(attempts, 8))::integer))",
} satisfies Record<WorkspaceSeatEventTransition["state"], string>;

async function applyWorkspaceSeatEventTransition(
  client: Pick<pg.PoolClient, "query">,
  event: WorkspaceSeatEvent,
  transition: WorkspaceSeatEventTransition,
) {
  const failure =
    transition.state === "failed"
      ? { error: transition.error }
      : "quarantine" in transition && transition.quarantine
        ? { error: new WorkspaceSeatQuarantineError(transition.quarantine) }
        : undefined;
  await client.query(
    `UPDATE private.workspace_seat_billing_events SET ${failure ? "attempts = attempts + 1, " : ""}${TRANSITION_UPDATES[transition.state]} WHERE id = $1`,
    "retryDelaySeconds" in transition
      ? [event.id, transition.retryDelaySeconds]
      : [event.id],
  );
  return failure;
}

export async function processWorkspaceSeatEvent(
  pool: Pick<pg.Pool, "connect">,
  reconcile: (
    event: WorkspaceSeatEvent,
    options?: WorkspaceSeatReconciliationOptions,
  ) => Promise<WorkspaceSeatReconciliationOutcome>,
  reportError: (error: unknown, event: WorkspaceSeatEvent) => void,
) {
  const client = await pool.connect();
  let event: WorkspaceSeatEvent | undefined;
  let transition: WorkspaceSeatEventTransition | undefined;
  let inTx = false;
  try {
    await client.query("BEGIN");
    inTx = true;
    const result = await client.query<WorkspaceSeatEvent>(`
      SELECT
        event.id,
        event.workspace_id,
        event.customer_id,
        event.quantity,
        event.occurred_at,
        workspace.deleted_at IS NOT NULL AS workspace_deleted
      FROM private.workspace_seat_billing_events AS event
      LEFT JOIN public.workspaces AS workspace
        ON workspace.id = event.workspace_id
      WHERE event.processed_at IS NULL AND event.next_attempt_at <= now()
        AND NOT EXISTS (
          SELECT 1 FROM private.workspace_seat_billing_events AS earlier
          WHERE earlier.workspace_id = event.workspace_id
            AND earlier.id < event.id AND earlier.processed_at IS NULL
        )
      ORDER BY event.next_attempt_at, event.id LIMIT 1 FOR UPDATE OF event SKIP LOCKED
    `);
    event = result.rows[0];
    if (event) {
      try {
        const outcome = await reconcile(event);
        const followUp =
          outcome.state === "quarantined_failed"
            ? outcome.followUpReconciliation
            : undefined;
        const boundary =
          followUp &&
          followUp.occurredAt.getTime() > event.occurred_at.getTime() &&
          (await isLatestPrePeriodBoundaryEvent(
            client,
            event,
            followUp.occurredAt,
            followUp.retryDelaySeconds === 0,
          ))
            ? {
                followUp,
                reported:
                  reportedBoundaryQuarantines.get(pool)?.get(event.id) ===
                  followUp.occurredAt.getTime(),
                outcome:
                  followUp.retryDelaySeconds > 0
                    ? undefined
                    : await reconcile(event, {
                        boundaryProrationAt: followUp.occurredAt,
                      }),
              }
            : undefined;
        const next = nextWorkspaceSeatEventTransition(outcome, boundary);
        const failure = await applyWorkspaceSeatEventTransition(
          client,
          event,
          next,
        );
        transition = next;
        if (failure) reportError(failure.error, event);
      } catch (error) {
        await applyWorkspaceSeatEventTransition(client, event, {
          state: "failed",
          error,
        });
        reportError(error, event);
      }
    }
    await client.query("COMMIT");
    inTx = false;
    if (event && transition?.state === "boundary_waiting") {
      recordReportedBoundaryQuarantine(
        pool,
        event.id,
        transition.boundaryTimestampMs,
      );
    } else if (event && transition?.state === "resolved") {
      clearReportedBoundaryQuarantine(pool, event.id);
    }
    return Boolean(event);
  } catch (error) {
    if (inTx) {
      try {
        await client.query("ROLLBACK");
        inTx = false;
      } catch (rollbackError) {
        client.release(
          rollbackError instanceof Error
            ? rollbackError
            : new Error("workspace_seat_rollback_failed"),
        );
        throw error;
      }
    }
    throw error;
  } finally {
    if (!inTx) {
      client.release();
    }
  }
}

export function createWorkspaceSeatWorker({
  pool,
  processEvent,
  onWorkerError,
  intervalMs = 15_000,
  maxBatchSize = 100,
}: {
  pool: Pick<pg.Pool, "end">;
  processEvent: () => Promise<boolean>;
  onWorkerError: (error: unknown) => void;
  intervalMs?: number;
  maxBatchSize?: number;
}) {
  let state: "running" | "stopping" | "stopped" = "running";
  let timer: ReturnType<typeof setTimeout> | undefined;
  let inFlight: Promise<void> = Promise.resolve();
  let stopPromise: Promise<void> | undefined;

  const scheduleNext = () => {
    if (state !== "running") return;
    timer = setTimeout(() => {
      timer = undefined;
      if (state !== "running") return;
      inFlight = run();
    }, intervalMs);
  };

  const run = async () => {
    try {
      for (
        let count = 0;
        count < maxBatchSize && state === "running";
        count++
      ) {
        if (!(await processEvent())) break;
      }
    } catch (error) {
      onWorkerError(error);
    } finally {
      scheduleNext();
    }
  };

  inFlight = run();

  return () => {
    if (stopPromise) return stopPromise;
    state = "stopping";
    if (timer !== undefined) {
      clearTimeout(timer);
      timer = undefined;
    }
    stopPromise = (async () => {
      try {
        await inFlight;
      } finally {
        state = "stopped";
        await pool.end();
      }
    })();
    return stopPromise;
  };
}
