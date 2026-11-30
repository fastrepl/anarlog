import type pg from "pg";

import {
  WorkspaceSeatQuarantineError,
  type WorkspaceSeatEvent,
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
  // Acquire the workspace row lock in a separate statement first so the next
  // query takes a fresh READ COMMITTED snapshot after waiting for concurrent
  // membership transactions to commit.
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
  let inTx = false;
  let pendingBoundaryTracking:
    | { action: "record"; eventId: string; boundaryTimestampMs: number }
    | { action: "clear"; eventId: string }
    | undefined;
  try {
    await client.query("BEGIN");
    inTx = true;
    // Only the oldest unfinished change per workspace is eligible, even when
    // another machine holds its row lock or it is waiting for a retry.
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
        switch (outcome.state) {
          case "applied":
          case "superseded_noop":
            await client.query(
              "UPDATE private.workspace_seat_billing_events SET processed_at = now() WHERE id = $1",
              [event.id],
            );
            pendingBoundaryTracking = { action: "clear", eventId: event.id };
            break;
          case "deferred":
            // Expected waits keep per-workspace ordering intact without
            // counting as failures or spamming error reporting.
            await client.query(
              "UPDATE private.workspace_seat_billing_events SET next_attempt_at = clock_timestamp() + make_interval(secs => $2) WHERE id = $1",
              [event.id, outcome.retryDelaySeconds],
            );
            break;
          case "quarantined_failed": {
            const followUp = outcome.followUpReconciliation;
            let handledBoundary = false;
            if (
              followUp &&
              followUp.occurredAt.getTime() > event.occurred_at.getTime()
            ) {
              const boundaryTimestampMs = followUp.occurredAt.getTime();
              const isBoundaryEvent = await isLatestPrePeriodBoundaryEvent(
                client,
                event,
                followUp.occurredAt,
                followUp.retryDelaySeconds === 0,
              );
              if (isBoundaryEvent) {
                handledBoundary = true;
                const alreadyReported =
                  reportedBoundaryQuarantines.get(pool)?.get(event.id) ===
                  boundaryTimestampMs;

                if (followUp.retryDelaySeconds > 0) {
                  // Keep this row in place with its original occurred_at and
                  // lower id ahead of pending post-period events until the
                  // invoice settles.
                  await client.query(
                    alreadyReported
                      ? "UPDATE private.workspace_seat_billing_events SET next_attempt_at = clock_timestamp() + make_interval(secs => $2) WHERE id = $1"
                      : "UPDATE private.workspace_seat_billing_events SET attempts = attempts + 1, next_attempt_at = clock_timestamp() + make_interval(secs => $2) WHERE id = $1",
                    [event.id, followUp.retryDelaySeconds],
                  );
                  pendingBoundaryTracking = {
                    action: "record",
                    eventId: event.id,
                    boundaryTimestampMs,
                  };
                  if (!alreadyReported) {
                    reportError(
                      new WorkspaceSeatQuarantineError(outcome),
                      event,
                    );
                  }
                } else {
                  const boundaryOutcome = await reconcile(event, {
                    boundaryProrationAt: followUp.occurredAt,
                  });
                  switch (boundaryOutcome.state) {
                    case "applied":
                    case "superseded_noop":
                      await client.query(
                        alreadyReported
                          ? "UPDATE private.workspace_seat_billing_events SET processed_at = now() WHERE id = $1"
                          : "UPDATE private.workspace_seat_billing_events SET attempts = attempts + 1, processed_at = now() WHERE id = $1",
                        [event.id],
                      );
                      pendingBoundaryTracking = {
                        action: "clear",
                        eventId: event.id,
                      };
                      if (!alreadyReported) {
                        reportError(
                          new WorkspaceSeatQuarantineError(outcome),
                          event,
                        );
                      }
                      break;
                    case "deferred":
                      await client.query(
                        alreadyReported
                          ? "UPDATE private.workspace_seat_billing_events SET next_attempt_at = clock_timestamp() + make_interval(secs => $2) WHERE id = $1"
                          : "UPDATE private.workspace_seat_billing_events SET attempts = attempts + 1, next_attempt_at = clock_timestamp() + make_interval(secs => $2) WHERE id = $1",
                        [event.id, boundaryOutcome.retryDelaySeconds],
                      );
                      pendingBoundaryTracking = {
                        action: "record",
                        eventId: event.id,
                        boundaryTimestampMs,
                      };
                      if (!alreadyReported) {
                        reportError(
                          new WorkspaceSeatQuarantineError(outcome),
                          event,
                        );
                      }
                      break;
                    case "quarantined_failed": {
                      const nextFollowUp =
                        boundaryOutcome.followUpReconciliation;
                      if (
                        nextFollowUp &&
                        nextFollowUp.occurredAt.getTime() > boundaryTimestampMs
                      ) {
                        // A newer period boundary began between calls; re-run
                        // the boundary check against that period on the next tick.
                        await client.query(
                          "UPDATE private.workspace_seat_billing_events SET next_attempt_at = now() WHERE id = $1",
                          [event.id],
                        );
                      } else if (
                        nextFollowUp &&
                        nextFollowUp.retryDelaySeconds > 0
                      ) {
                        await client.query(
                          alreadyReported
                            ? "UPDATE private.workspace_seat_billing_events SET next_attempt_at = clock_timestamp() + make_interval(secs => $2) WHERE id = $1"
                            : "UPDATE private.workspace_seat_billing_events SET attempts = attempts + 1, next_attempt_at = clock_timestamp() + make_interval(secs => $2) WHERE id = $1",
                          [event.id, nextFollowUp.retryDelaySeconds],
                        );
                        pendingBoundaryTracking = {
                          action: "record",
                          eventId: event.id,
                          boundaryTimestampMs,
                        };
                        if (!alreadyReported) {
                          reportError(
                            new WorkspaceSeatQuarantineError(boundaryOutcome),
                            event,
                          );
                        }
                      } else {
                        await client.query(
                          "UPDATE private.workspace_seat_billing_events SET attempts = attempts + 1, processed_at = now() WHERE id = $1",
                          [event.id],
                        );
                        pendingBoundaryTracking = {
                          action: "clear",
                          eventId: event.id,
                        };
                        reportError(
                          new WorkspaceSeatQuarantineError(boundaryOutcome),
                          event,
                        );
                      }
                      break;
                    }
                    default: {
                      const exhaustive: never = boundaryOutcome;
                      throw new Error(
                        `Unhandled workspace seat boundary outcome: ${exhaustive}`,
                      );
                    }
                  }
                }
              }
            }
            if (!handledBoundary) {
              // Resolve terminal mismatches so later seat changes for the
              // workspace are not head-of-line blocked forever.
              await client.query(
                "UPDATE private.workspace_seat_billing_events SET attempts = attempts + 1, processed_at = now() WHERE id = $1",
                [event.id],
              );
              pendingBoundaryTracking = { action: "clear", eventId: event.id };
              reportError(new WorkspaceSeatQuarantineError(outcome), event);
            }
            break;
          }
          default: {
            const exhaustive: never = outcome;
            throw new Error(`Unhandled workspace seat outcome: ${exhaustive}`);
          }
        }
      } catch (error) {
        await client.query(
          `UPDATE private.workspace_seat_billing_events
           SET attempts = attempts + 1,
               next_attempt_at = clock_timestamp() + make_interval(secs => LEAST(3600, 15 * power(2, LEAST(attempts, 8))::integer))
           WHERE id = $1`,
          [event.id],
        );
        reportError(error, event);
      }
    }
    await client.query("COMMIT");
    inTx = false;
    if (pendingBoundaryTracking) {
      if (pendingBoundaryTracking.action === "record") {
        recordReportedBoundaryQuarantine(
          pool,
          pendingBoundaryTracking.eventId,
          pendingBoundaryTracking.boundaryTimestampMs,
        );
      } else {
        clearReportedBoundaryQuarantine(pool, pendingBoundaryTracking.eventId);
      }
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
