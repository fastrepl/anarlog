import type pg from "pg";

export async function deliverSlackAlertOnce(
  pool: Pick<pg.Pool, "query">,
  keys: string[],
  post: () => Promise<void>,
) {
  if (!(await claimSlackAlert(pool, keys))) {
    return false;
  }
  await post();
  return true;
}

export async function claimSlackAlert(
  pool: Pick<pg.Pool, "query">,
  keys: string[],
) {
  const claim = await pool.query(
    `INSERT INTO private.slack_alert_deliveries (alert_key)
     SELECT unnest($1::text[])
     ON CONFLICT (alert_key) DO NOTHING RETURNING alert_key`,
    [keys],
  );
  return claim.rows.length === keys.length;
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
