import { PGlite } from "@electric-sql/pglite";
import { expect, test } from "bun:test";
import { readFileSync } from "node:fs";
import type pg from "pg";

import { deliverSubscriptionNotice } from "./subscription-notice-delivery";

test("durable receipts survive repeated events, retry the same payload, and stop uncertain sends after Loops expires", async () => {
  const db = new PGlite();
  await db.exec(
    "CREATE SCHEMA private; CREATE ROLE anon; CREATE ROLE authenticated; CREATE ROLE service_role BYPASSRLS;",
  );
  await db.exec(
    readFileSync(
      new URL(
        "../../../supabase/migrations/20261021045443_subscription_email_deliveries.sql",
        import.meta.url,
      ),
      "utf8",
    ),
  );
  const pool = {
    connect: async () => ({
      query: (sql: string, params: unknown[]) => db.query(sql, params),
      release() {},
    }),
  } as unknown as Pick<pg.Pool, "connect">;
  const payload: Parameters<typeof deliverSubscriptionNotice>[2] = {
    transactionalId: "draft",
    email: "owner@example.com",
    dataVariables: { price: "USD 120" },
  };
  const deliveries: unknown[] = [];
  const requests: Array<{ key: string; body: typeof payload }> = [];
  const providerKeys = new Set<string>();
  const send = async (body: typeof payload, key: string) => {
    requests.push({ key, body });
    if (!providerKeys.has(key)) {
      deliveries.push(body);
      providerKeys.add(key);
    }
  };
  try {
    expect(
      await deliverSubscriptionNotice(pool, "ack:sub", payload, send),
    ).toEqual({ state: "sent", key: "ack:sub", alreadySent: false });
    await db.exec(
      "UPDATE private.subscription_email_deliveries SET attempted_at = now() - interval '90 days'",
    );
    expect(
      await deliverSubscriptionNotice(pool, "ack:sub", payload, send),
    ).toEqual({ state: "sent", key: "ack:sub", alreadySent: true });
    expect(deliveries).toHaveLength(1);

    // Uncertain send after provider already accepted the key: retry resends the
    // frozen payload and keeps the original receipt intact instead of recording
    // a newer recipient email as sent.
    const uncertainFailure = await deliverSubscriptionNotice(
      pool,
      "renewal:sub:1",
      payload,
      async (body, key) => {
        await send(body, key);
        throw new Error("response lost");
      },
    );
    expect(uncertainFailure.state).toBe("retryable_failed");
    const {
      rows: [beforeLostRetry],
    } = await db.query<{ attempted_at: Date }>(
      "SELECT attempted_at FROM private.subscription_email_deliveries WHERE delivery_key = 'renewal:sub:1'",
    );
    expect(
      await deliverSubscriptionNotice(
        pool,
        "renewal:sub:1",
        { ...payload, email: "changed@example.com" },
        send,
      ),
    ).toEqual({ state: "sent", key: "renewal:sub:1", alreadySent: false });
    expect(deliveries).toHaveLength(2);
    expect(deliveries[1]).toEqual(payload);
    expect(requests.at(-1)).toEqual({ key: "renewal:sub:1", body: payload });
    const {
      rows: [sentReceipt],
    } = await db.query<{
      payload: typeof payload;
      attempted_at: Date;
      sent_at: Date | null;
    }>(
      "SELECT payload, attempted_at, sent_at FROM private.subscription_email_deliveries WHERE delivery_key = 'renewal:sub:1'",
    );
    expect(sentReceipt.payload).toEqual(payload);
    expect(sentReceipt.attempted_at.getTime()).toBe(
      beforeLostRetry.attempted_at.getTime(),
    );
    expect(sentReceipt.sent_at).not.toBeNull();

    // Ambiguous provider failure after an attempt starts also keeps the frozen
    // payload and original attempted_at on retry.
    const failedAttempt = await deliverSubscriptionNotice(
      pool,
      "renewal:sub:fresh",
      payload,
      async () => {
        throw new Error("provider unavailable");
      },
    );
    expect(failedAttempt.state).toBe("retryable_failed");
    const {
      rows: [beforeRetry],
    } = await db.query<{ attempted_at: Date }>(
      "SELECT attempted_at FROM private.subscription_email_deliveries WHERE delivery_key = 'renewal:sub:fresh'",
    );
    expect(
      await deliverSubscriptionNotice(
        pool,
        "renewal:sub:fresh",
        { ...payload, email: "updated@example.com" },
        send,
      ),
    ).toEqual({ state: "sent", key: "renewal:sub:fresh", alreadySent: false });
    const {
      rows: [afterRetry],
    } = await db.query<{ payload: typeof payload; attempted_at: Date }>(
      "SELECT payload, attempted_at FROM private.subscription_email_deliveries WHERE delivery_key = 'renewal:sub:fresh'",
    );
    expect(afterRetry.attempted_at.getTime()).toBe(
      beforeRetry.attempted_at.getTime(),
    );
    expect(afterRetry.payload).toEqual(payload);
    expect(requests.at(-1)).toEqual({
      key: "renewal:sub:fresh",
      body: payload,
    });
    expect(deliveries).toHaveLength(3);
    expect(deliveries[2]).toEqual(payload);

    // Past the 23h window without confirmation: escalate cleanly to needs_review
    // without resending or throwing.
    await db.exec(
      "INSERT INTO private.subscription_email_deliveries VALUES ('uncertain', '{}', now() - interval '24 hours', null)",
    );
    const escalated = await deliverSubscriptionNotice(
      pool,
      "uncertain",
      payload,
      send,
    );
    expect(escalated.state).toBe("needs_review");
    expect(deliveries).toHaveLength(3);

    await db.exec("SET ROLE anon");
    await expect(
      db.query("SELECT * FROM private.subscription_email_deliveries"),
    ).rejects.toThrow();
  } finally {
    await db.close();
  }
});
