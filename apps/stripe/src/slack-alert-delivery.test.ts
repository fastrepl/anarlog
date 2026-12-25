import { PGlite } from "@electric-sql/pglite";
import { expect, test } from "bun:test";
import { readFileSync } from "node:fs";
import type pg from "pg";

import { deliverSlackAlertOnce } from "./slack-alert-delivery";

test("an alert is attempted once even when Slack times out after accepting it", async () => {
  const db = new PGlite();
  try {
    await db.exec(
      "CREATE SCHEMA private; CREATE ROLE anon; CREATE ROLE authenticated; CREATE ROLE service_role BYPASSRLS;",
    );
    await db.exec(
      readFileSync(
        new URL(
          "../../../supabase/migrations/20261224070000_slack_alert_deliveries.sql",
          import.meta.url,
        ),
        "utf8",
      ),
    );
    await db.exec(
      "GRANT USAGE ON SCHEMA private TO service_role; SET ROLE service_role;",
    );
    const pool = {
      query: (sql: string, params: unknown[]) => db.query(sql, params),
    } as unknown as Pick<pg.Pool, "query">;
    let posts = 0;
    const post = async () => {
      posts += 1;
    };

    await expect(
      deliverSlackAlertOnce(pool, ["evt_1"], async () => {
        await post();
        throw new Error("timed out");
      }),
    ).rejects.toThrow("timed out");
    expect(await deliverSlackAlertOnce(pool, ["evt_1"], post)).toBe(false);
    expect(
      await deliverSlackAlertOnce(pool, ["evt_2", "trial-ended:sub_1"], post),
    ).toBe(true);
    expect(
      await deliverSlackAlertOnce(pool, ["evt_3", "trial-ended:sub_1"], post),
    ).toBe(false);
    expect(posts).toBe(2);
  } finally {
    await db.close();
  }
});
