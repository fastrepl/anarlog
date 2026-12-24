import type pg from "pg";

export async function deliverSlackAlertOnce(
  pool: Pick<pg.Pool, "query">,
  key: string,
  post: () => Promise<void>,
) {
  const claim = await pool.query(
    `INSERT INTO private.slack_alert_deliveries (alert_key)
     VALUES ($1) ON CONFLICT (alert_key) DO NOTHING RETURNING alert_key`,
    [key],
  );
  if (claim.rows.length === 0) {
    return false;
  }
  await post();
  return true;
}
