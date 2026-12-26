import * as Sentry from "@sentry/bun";
import { Hono } from "hono";
import { bodyLimit } from "hono/body-limit";
import { cors } from "hono/cors";
import { logger } from "hono/logger";

import { startBillingApi, drainBillingRuntime } from "./billing-runtime";
import { env } from "./env";
import { captureOperationalError, sanitizeErrorEvent } from "./error-reporting";
import type { AppBindings } from "./hono-bindings";
import { verifyStripeWebhook } from "./middleware";
import { startReferralMonthWorker } from "./referral-month-worker";
import { routes } from "./routes";
import { drainServer } from "./shutdown";
import { startSubscriptionNoticeWorker } from "./subscription-notice-runtime";
import { startWorkspaceDeletionAlertWorker } from "./workspace-deletion-alert-worker";
import { startWorkspaceSeatWorker } from "./workspace-seat-worker";

Sentry.init({
  dsn: Bun.env.BILLING_SENTRY_DSN ?? Bun.env.SENTRY_DSN,
  environment: env.NODE_ENV,
  enabled: env.NODE_ENV === "production",
  release: Bun.env.APP_VERSION
    ? `anarlog-billing@${Bun.env.APP_VERSION}`
    : undefined,
  sendDefaultPii: false,
  beforeSend: sanitizeErrorEvent,
  initialScope: {
    tags: {
      "service.name": "billing",
      "service.namespace": "anarlog",
      "anarlog.surface": "billing",
    },
  },
});

const app = new Hono<AppBindings>();

app.use(logger());
app.use(bodyLimit({ maxSize: 1024 * 1024 * 5 }));

const corsMiddleware = cors({
  origin: "*",
  allowHeaders: ["content-type", "stripe-signature"],
  allowMethods: ["GET", "POST", "OPTIONS"],
});

app.use("*", corsMiddleware);

app.use("/webhook/stripe", verifyStripeWebhook);

app.route("/", routes);

app.onError((err, c) => {
  captureOperationalError(err, {
    operation: "http_request",
    context: { method: c.req.method },
  });
  return c.json({ error: "internal_server_error" }, 500);
});

app.notFound((c) => c.text("not_found", 404));

const stopSeatWorker = startWorkspaceSeatWorker();
const stopReferralWorker = startReferralMonthWorker();
const stopNoticeWorker = startSubscriptionNoticeWorker();
const stopWorkspaceDeletionAlerts = startWorkspaceDeletionAlertWorker();
const stopWorkers = async () => {
  await Promise.all([
    stopSeatWorker(),
    stopReferralWorker(),
    stopNoticeWorker(),
    stopWorkspaceDeletionAlerts(),
  ]);
};
const server = Bun.serve({
  port: Bun.env.BILLING_API_BINARY ? 8788 : env.PORT,
  hostname: Bun.env.BILLING_API_BINARY ? "127.0.0.1" : "0.0.0.0",
  fetch: app.fetch,
});
const api = Bun.env.BILLING_API_BINARY
  ? startBillingApi(Bun.env.BILLING_API_BINARY, env.PORT)
  : undefined;
let shuttingDown = false;
if (api) {
  void api.exited.then(async () => {
    if (shuttingDown) return;
    shuttingDown = true;
    captureOperationalError(new Error("Billing API exited unexpectedly"), {
      operation: "billing_api_exit",
    });
    try {
      await drainServer(server, stopWorkers);
    } finally {
      await Sentry.flush(2000);
      process.exit(1);
    }
  });
}
for (const signal of ["SIGTERM", "SIGINT", "SIGUSR1"] as const) {
  process.on(signal, () => {
    if (shuttingDown) return;
    shuttingDown = true;
    void (async () => {
      let exitCode = 0;
      try {
        if (api) {
          await drainBillingRuntime(api, () =>
            drainServer(server, stopWorkers),
          );
        } else {
          await drainServer(server, stopWorkers);
        }
      } catch (error) {
        exitCode = 1;
        captureOperationalError(error, { operation: "server_shutdown" });
      }
      await Sentry.flush(2000);
      process.exit(exitCode);
    })();
  });
}
