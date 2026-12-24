import type pg from "pg";
import type Stripe from "stripe";

import { isAutumnManagedCustomer } from "./customer-metadata";
import { customerLink } from "./new-customer-alert";
import { claimSlackAlert, deliverSlackAlertOnce } from "./slack-alert-delivery";

const BASELINE_KEY = "workspace-deletion-alerts-started";

export async function announceDeletedWorkspaces(
  pool: Pick<pg.Pool, "query">,
  dependencies: {
    getCustomer: (customerId: string) => Promise<Stripe.Customer | null>;
    postSlackMessage: (text: string) => Promise<void>;
    reportError: (error: unknown) => void;
  },
) {
  await claimSlackAlert(pool, [BASELINE_KEY]);
  const { rows } = await pool.query<{
    id: string;
    stripe_customer_id: string;
  }>(
    `SELECT workspace.id, workspace.stripe_customer_id
     FROM public.workspaces AS workspace
     JOIN private.slack_alert_deliveries AS baseline
       ON baseline.alert_key = $1
     WHERE workspace.kind = 'shared'
       AND workspace.stripe_customer_id IS NOT NULL
       AND workspace.deleted_at > GREATEST(
         baseline.claimed_at, now() - interval '1 day'
       )
       AND NOT EXISTS (
         SELECT 1 FROM private.slack_alert_deliveries AS delivery
         WHERE delivery.alert_key = 'workspace-deleted:' || workspace.id
       )
     ORDER BY workspace.deleted_at`,
    [BASELINE_KEY],
  );
  for (const workspace of rows) {
    try {
      const customer = await dependencies.getCustomer(
        workspace.stripe_customer_id,
      );
      if (customer && isAutumnManagedCustomer(customer.metadata)) {
        continue;
      }
      const account = customer
        ? customerLink(customer, customer)
        : workspace.stripe_customer_id;
      await deliverSlackAlertOnce(
        pool,
        [`workspace-deleted:${workspace.id}`],
        () =>
          dependencies.postSlackMessage(`${account} (workspace) was deleted`),
      );
    } catch (error) {
      dependencies.reportError(error);
    }
  }
}
