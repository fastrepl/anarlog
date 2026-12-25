import { PGlite } from "@electric-sql/pglite";
import { expect, test } from "bun:test";
import { readFileSync } from "node:fs";
import type pg from "pg";
import type Stripe from "stripe";

import { announceDeletedWorkspaces } from "./workspace-deletion-alert";

test("announces billed workspaces deleted since rollout once, including those missed during a restart", async () => {
  const db = new PGlite();
  try {
    await db.exec(`
      CREATE SCHEMA private; CREATE ROLE anon; CREATE ROLE authenticated; CREATE ROLE service_role BYPASSRLS;
      CREATE TABLE public.workspaces (id text PRIMARY KEY, kind text, stripe_customer_id text, deleted_at timestamptz);
      INSERT INTO public.workspaces VALUES
        ('billed', 'shared', 'cus_billed', NULL),
        ('removed', 'shared', 'cus_removed', NULL),
        ('char', 'shared', 'cus_char', NULL),
        ('active', 'shared', 'cus_active', NULL),
        ('unbilled', 'shared', NULL, NULL),
        ('personal', 'personal', NULL, NULL),
        ('before', 'shared', 'cus_before', now() - interval '1 minute'),
        ('expired', 'shared', 'cus_expired', NULL);
    `);
    await db.exec(
      readFileSync(
        new URL(
          "../../../supabase/migrations/20261224070000_slack_alert_deliveries.sql",
          import.meta.url,
        ),
        "utf8",
      ),
    );
    const pool = {
      query: (sql: string, params: unknown[]) => db.query(sql, params),
    } as unknown as Pick<pg.Pool, "query">;
    const posts: string[] = [];
    const errors: unknown[] = [];
    const dependencies = {
      getCustomer: async (id: string) =>
        id === "cus_removed"
          ? null
          : ({
              id,
              name: "A & B",
              email: null,
              livemode: true,
              metadata: id === "cus_char" ? { autumn_id: "member-1" } : {},
            } as unknown as Stripe.Customer),
      postSlackMessage: async (text: string) => {
        posts.push(text);
        throw new Error("timed out");
      },
      reportError: (error: unknown) => errors.push(error),
    };

    await announceDeletedWorkspaces(pool, dependencies);
    expect(posts).toEqual([]);

    await db.exec(`
      UPDATE private.slack_alert_deliveries SET claimed_at = now() - interval '3 days';
      UPDATE public.workspaces SET deleted_at = now() - interval '5 days' WHERE id = 'before';
      UPDATE public.workspaces SET deleted_at = now() - interval '2 days' WHERE id = 'expired';
      UPDATE public.workspaces SET deleted_at = now() - interval '3 hours' WHERE id = 'billed';
      UPDATE public.workspaces SET deleted_at = now() - interval '2 hours' WHERE id = 'removed';
      UPDATE public.workspaces SET deleted_at = now() WHERE id IN ('char', 'unbilled', 'personal');
    `);
    await announceDeletedWorkspaces(pool, dependencies);
    await announceDeletedWorkspaces(pool, dependencies);

    expect(posts).toEqual([
      "<https://dashboard.stripe.com/customers/cus_billed|A &amp; B> (workspace) was deleted",
      "cus_removed (workspace) was deleted",
    ]);
    expect(errors).toHaveLength(2);
  } finally {
    await db.close();
  }
});
