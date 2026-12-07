import pg from "pg";

import { env } from "./env";
import { captureOperationalError } from "./error-reporting";
import { stripe } from "./integration/stripe";
import {
  createWorkspaceSeatWorker,
  processWorkspaceSeatEvent,
} from "./workspace-seat-queue";
import {
  reconcileWorkspaceSeatEvent,
  WorkspaceSeatQuarantineError,
} from "./workspace-seat-reconciliation";

export function startWorkspaceSeatWorker() {
  const pool = new pg.Pool({
    connectionString: env.DATABASE_URL,
    max: 1,
    connectionTimeoutMillis: 10_000,
    idleTimeoutMillis: 30_000,
  });
  pool.on("error", (error) => {
    captureOperationalError(error, { operation: "workspace_seat_connection" });
  });

  return createWorkspaceSeatWorker({
    pool,
    processEvent: () =>
      processWorkspaceSeatEvent(
        pool,
        (event, options) =>
          reconcileWorkspaceSeatEvent(event, stripe, undefined, options),
        (error, event) =>
          captureOperationalError(error, {
            operation: "workspace_seat_reconciliation",
            context: {
              event_id: event.id,
              occurred_at: event.occurred_at.toISOString(),
              ...(error instanceof WorkspaceSeatQuarantineError
                ? {
                    quarantine_reason: error.reason,
                    subscription_id: error.subscriptionId ?? null,
                  }
                : {}),
            },
          }),
      ),
    onWorkerError: (error) => {
      captureOperationalError(error, { operation: "workspace_seat_worker" });
    },
  });
}
