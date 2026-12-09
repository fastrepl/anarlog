-- A 7-day trial reached "7 days before the end" the moment it started, so the
-- trial-ending reminder went out on day 0. Send it no earlier than 24 hours
-- after the trial starts, and skip it when that leaves less than a day before
-- Stripe's own 3-day reminder (customer.subscription.trial_will_end). Trials of
-- 8 days or more keep the 7-days-before-end timing.
--
-- Trials that started before this migration already got their reminder under
-- the old timing, and Loops forgets an idempotency key after 24 hours, so they
-- keep the old anchor instead of getting a second reminder on day 1.
CREATE TABLE private.trial_reminder_cutover (
  id boolean PRIMARY KEY DEFAULT true CHECK (id),
  short_trials_from timestamptz NOT NULL DEFAULT clock_timestamp()
);
INSERT INTO private.trial_reminder_cutover DEFAULT VALUES;
ALTER TABLE private.trial_reminder_cutover ENABLE ROW LEVEL SECURITY;
REVOKE ALL ON private.trial_reminder_cutover FROM PUBLIC, anon, authenticated;

CREATE OR REPLACE FUNCTION public.list_due_trial_reminders(
  p_now timestamptz DEFAULT clock_timestamp(),
  p_window_seconds integer DEFAULT 82800
)
RETURNS TABLE (
  subscription_id text,
  customer_email text,
  customer_name text,
  trial_end bigint
)
LANGUAGE plpgsql
SECURITY DEFINER
SET search_path = ''
AS $$
BEGIN
  IF p_now IS NULL
    OR p_window_seconds IS NULL
    OR p_window_seconds < 300
    OR p_window_seconds > 86400
  THEN
    RAISE EXCEPTION 'invalid trial reminder window'
      USING ERRCODE = '22023';
  END IF;

  RETURN QUERY
  SELECT
    subscription.id,
    btrim(customer.email),
    customer.name,
    trial.ending_at_epoch
  FROM stripe.subscriptions AS subscription
  JOIN stripe.customers AS customer
    ON customer.id = subscription.customer
  CROSS JOIN LATERAL (
    SELECT
      CASE
        WHEN jsonb_typeof(subscription.trial_end) = 'number'
        THEN (subscription.trial_end #>> '{}')::bigint
      END AS ending_at_epoch,
      CASE
        WHEN jsonb_typeof(subscription.trial_start) = 'number'
        THEN (subscription.trial_start #>> '{}')::bigint
      END AS starting_at_epoch
  ) AS trial
  CROSS JOIN LATERAL (
    SELECT CASE
      WHEN to_timestamp(trial.starting_at_epoch) < (
        SELECT cutover.short_trials_from
        FROM private.trial_reminder_cutover AS cutover
      )
      THEN to_timestamp(trial.ending_at_epoch) - interval '7 days'
      ELSE GREATEST(
        to_timestamp(trial.ending_at_epoch) - interval '7 days',
        to_timestamp(trial.starting_at_epoch) + interval '24 hours'
      )
    END AS remind_at
  ) AS reminder
  WHERE subscription.status = 'trialing'
    AND COALESCE(subscription.metadata->>'referral_extension','false') <> 'true'
    AND trial.ending_at_epoch IS NOT NULL
    AND NULLIF(btrim(customer.email), '') IS NOT NULL
    AND subscription.default_payment_method IS NULL
    AND customer.invoice_settings ->> 'default_payment_method' IS NULL
    AND customer.default_source IS NULL
    AND to_timestamp(trial.ending_at_epoch) > p_now
    AND reminder.remind_at
      <= to_timestamp(trial.ending_at_epoch) - interval '4 days'
    AND reminder.remind_at <= p_now
    AND reminder.remind_at > p_now - make_interval(secs => p_window_seconds)
  ORDER BY subscription.id;
END;
$$;
