CREATE TABLE private.slack_alert_deliveries (
    alert_key text PRIMARY KEY,
    claimed_at timestamptz NOT NULL DEFAULT clock_timestamp()
);
ALTER TABLE private.slack_alert_deliveries ENABLE ROW LEVEL SECURITY;
REVOKE ALL ON private.slack_alert_deliveries FROM PUBLIC, anon, authenticated;
GRANT SELECT, INSERT, DELETE ON private.slack_alert_deliveries TO service_role;
