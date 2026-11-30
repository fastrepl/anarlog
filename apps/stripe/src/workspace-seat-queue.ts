import type pg from "pg";

import {
  WorkspaceSeatQuarantineError,
  type WorkspaceSeatEvent,
  type WorkspaceSeatReconciliationOutcome,
} from "./workspace-seat-reconciliation";

export async function processWorkspaceSeatEvent(
  pool: Pick<pg.Pool, "connect">,
  reconcile: (
    event: WorkspaceSeatEvent,
  ) => Promise<WorkspaceSeatReconciliationOutcome>,
  reportError: (error: unknown, event: WorkspaceSeatEvent) => void,
) {
  const client = await pool.connect();
  let event: WorkspaceSeatEvent | undefined;
  let inTx = false;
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
            let reanchoredInPlace = false;
            if (
              outcome.followUpReconciliation &&
              outcome.followUpReconciliation.occurredAt.getTime() >
                event.occurred_at.getTime()
            ) {
              // Lock the workspace row using the same lock as membership triggers
              // so a concurrent membership update cannot commit another pre-period
              // event while we decide whether this row carries the boundary count.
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
                 WHERE workspace.id = $1
                 FOR UPDATE`,
                [
                  event.workspace_id,
                  event.customer_id,
                  event.id,
                  outcome.followUpReconciliation.occurredAt.toISOString(),
                ],
              );
              const boundary = boundaryCheck.rows[0];
              if (
                boundary?.matches_workspace &&
                !boundary.has_later_pre_period_event
              ) {
                // Re-anchor this row in place so it keeps its lower id ahead of
                // any pending post-period events and preserves the exact seat
                // count in effect at the period boundary.
                await client.query(
                  `UPDATE private.workspace_seat_billing_events
                   SET attempts = attempts + 1,
                       occurred_at = $2::timestamptz,
                       next_attempt_at = CASE
                         WHEN $3::integer > 0
                           THEN clock_timestamp() + make_interval(secs => $3::integer)
                         ELSE now()
                       END
                   WHERE id = $1`,
                  [
                    event.id,
                    outcome.followUpReconciliation.occurredAt.toISOString(),
                    outcome.followUpReconciliation.retryDelaySeconds,
                  ],
                );
                reanchoredInPlace = true;
              }
            }
            if (!reanchoredInPlace) {
              // Resolve terminal mismatches so later seat changes for the
              // workspace are not head-of-line blocked forever.
              await client.query(
                "UPDATE private.workspace_seat_billing_events SET attempts = attempts + 1, processed_at = now() WHERE id = $1",
                [event.id],
              );
            }
            reportError(new WorkspaceSeatQuarantineError(outcome), event);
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
