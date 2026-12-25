import pg from "pg";

import { getStripeCustomer } from "./billing-bridge";
import { env } from "./env";
import { captureOperationalError } from "./error-reporting";
import { postSlackMessage } from "./new-customer-alert";
import { announceDeletedWorkspaces } from "./workspace-deletion-alert";
import { createWorkspaceSeatWorker } from "./workspace-seat-queue";

export function startWorkspaceDeletionAlertWorker() {
  const webhookUrl = env.SLACK_ALERT_ANARLOG_WEBHOOK_URL;
  if (!webhookUrl) {
    return async () => {};
  }
  const reportError = (error: unknown) =>
    captureOperationalError(error, {
      operation: "workspace_deletion_alert",
      level: "warning",
    });
  const pool = new pg.Pool({
    connectionString: env.DATABASE_URL,
    max: 1,
    connectionTimeoutMillis: 10_000,
    idleTimeoutMillis: 30_000,
  });
  pool.on("error", reportError);

  return createWorkspaceSeatWorker({
    pool,
    async processEvent() {
      await announceDeletedWorkspaces(pool, {
        getCustomer: getStripeCustomer,
        postSlackMessage: (text) => postSlackMessage(webhookUrl, text),
        reportError,
      });
      return false;
    },
    onWorkerError: reportError,
    intervalMs: 60_000,
  });
}
