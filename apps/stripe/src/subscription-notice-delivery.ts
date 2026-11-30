import type pg from "pg";

export type SubscriptionNoticePayload = {
  transactionalId: string;
  email: string;
  dataVariables: Record<string, string | number>;
};

export type SubscriptionNoticeDeliveryState =
  | "pending"
  | "sending"
  | "sent"
  | "retryable_failed"
  | "needs_review";

export type SubscriptionNoticeDeliveryOutcome =
  | { state: "sent"; key: string; alreadySent: boolean }
  | { state: "retryable_failed"; key: string; error: unknown }
  | { state: "needs_review"; key: string; attemptedAt: Date };

type DeliveryReceiptRow = {
  payload: SubscriptionNoticePayload;
  attempted_at: Date;
  sent_at: Date | null;
  needs_review: boolean;
};

function classifyPersistedReceipt(
  row: DeliveryReceiptRow,
): "sent" | "needs_review" | "sending" {
  if (row.sent_at) return "sent";
  if (row.needs_review) return "needs_review";
  return "sending";
}

export async function deliverSubscriptionNotice(
  pool: Pick<pg.Pool, "connect">,
  key: string,
  payload: SubscriptionNoticePayload,
  send: (message: SubscriptionNoticePayload, key: string) => Promise<void>,
): Promise<SubscriptionNoticeDeliveryOutcome> {
  const client = await pool.connect();
  let inTx = false;
  try {
    // Phase 1 (Pending | RetryableFailed -> Sending): durably record the
    // earliest attempt timestamp and latest unsent payload inside a transaction
    // before contacting Loops so crashes cannot lose the 23h dedup clock.
    await client.query("BEGIN");
    inTx = true;
    await client.query(
      `INSERT INTO private.subscription_email_deliveries (delivery_key, payload)
       VALUES ($1, $2) ON CONFLICT (delivery_key) DO NOTHING`,
      [key, JSON.stringify(payload)],
    );
    const {
      rows: [prepared],
    } = await client.query<DeliveryReceiptRow>(
      `SELECT payload, attempted_at, sent_at,
              attempted_at < clock_timestamp() - interval '23 hours' AS needs_review
       FROM private.subscription_email_deliveries
       WHERE delivery_key = $1
       FOR UPDATE`,
      [key],
    );
    const preparedState = classifyPersistedReceipt(prepared);
    if (preparedState === "sent") {
      await client.query("COMMIT");
      inTx = false;
      return { state: "sent", key, alreadySent: true };
    }
    if (preparedState === "needs_review") {
      await client.query("COMMIT");
      inTx = false;
      return {
        state: "needs_review",
        key,
        attemptedAt: prepared.attempted_at,
      };
    }
    // Supersede any unsent draft with newer event data while keeping the
    // original attempted_at so Loops' 24h idempotency window is never extended.
    await client.query(
      `UPDATE private.subscription_email_deliveries
       SET payload = $2
       WHERE delivery_key = $1 AND sent_at IS NULL`,
      [key, JSON.stringify(payload)],
    );
    await client.query("COMMIT");
    inTx = false;

    // Phase 2 (Sending -> Sent | RetryableFailed): hold the row lock across
    // the provider call so concurrent deliveries for the same key serialize.
    await client.query("BEGIN");
    inTx = true;
    const {
      rows: [locked],
    } = await client.query<DeliveryReceiptRow>(
      `SELECT payload, attempted_at, sent_at,
              attempted_at < clock_timestamp() - interval '23 hours' AS needs_review
       FROM private.subscription_email_deliveries
       WHERE delivery_key = $1
       FOR UPDATE`,
      [key],
    );
    const lockedState = classifyPersistedReceipt(locked);
    if (lockedState === "sent") {
      await client.query("COMMIT");
      inTx = false;
      return { state: "sent", key, alreadySent: true };
    }
    if (lockedState === "needs_review") {
      await client.query("COMMIT");
      inTx = false;
      return { state: "needs_review", key, attemptedAt: locked.attempted_at };
    }

    try {
      await send(locked.payload, key);
    } catch (error) {
      await client.query("ROLLBACK");
      inTx = false;
      return { state: "retryable_failed", key, error };
    }

    await client.query(
      "UPDATE private.subscription_email_deliveries SET sent_at = clock_timestamp() WHERE delivery_key = $1",
      [key],
    );
    await client.query("COMMIT");
    inTx = false;
    return { state: "sent", key, alreadySent: false };
  } finally {
    if (inTx) {
      try {
        await client.query("ROLLBACK");
        client.release();
      } catch (error) {
        client.release(
          error instanceof Error ? error : new Error("notice_rollback_failed"),
        );
      }
    } else {
      client.release();
    }
  }
}
