import type pg from "pg";

export async function deliverSlackAlertOnce(
  pool: Pick<pg.Pool, "query">,
  key: string,
  post: () => Promise<void>,
) {
  if (!(await claimSlackAlert(pool, key))) {
    return false;
  }
  await post();
  return true;
}

export async function claimSlackAlert(
  pool: Pick<pg.Pool, "query">,
  key: string,
) {
  const claim = await pool.query(
    `INSERT INTO private.slack_alert_deliveries (alert_key)
     VALUES ($1) ON CONFLICT (alert_key) DO NOTHING RETURNING alert_key`,
    [key],
  );
  return claim.rows.length > 0;
}

export async function isSlackAlertClaimed(
  pool: Pick<pg.Pool, "query">,
  key: string,
) {
  const claim = await pool.query(
    "SELECT 1 FROM private.slack_alert_deliveries WHERE alert_key = $1",
    [key],
  );
  return claim.rows.length > 0;
}
