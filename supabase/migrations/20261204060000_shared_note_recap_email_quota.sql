BEGIN;

SET LOCAL lock_timeout = '30s';

-- Meeting recap emails each account sent today (UTC), so every API machine
-- enforces the same daily quota. Rows from earlier days are pruned on the
-- account's next send.
CREATE TABLE public.shared_note_recap_email_deliveries (
  user_id uuid NOT NULL REFERENCES auth.users (id) ON DELETE CASCADE,
  sent_on date NOT NULL,
  delivery_key text NOT NULL,
  recipient_count integer NOT NULL,
  created_at timestamptz NOT NULL DEFAULT now(),
  PRIMARY KEY (user_id, sent_on, delivery_key),
  CONSTRAINT shared_note_recap_email_deliveries_key_check CHECK (
    delivery_key ~ '^[0-9a-f]{64}$'
  ),
  CONSTRAINT shared_note_recap_email_deliveries_recipient_count_check CHECK (
    recipient_count BETWEEN 1 AND 20
  )
);

ALTER TABLE public.shared_note_recap_email_deliveries ENABLE ROW LEVEL SECURITY;

REVOKE ALL ON TABLE public.shared_note_recap_email_deliveries
  FROM PUBLIC, anon, authenticated;

-- Counts one recap delivery against the account's daily quota of 50 sends
-- and 200 recipients. Retrying a delivery with the same key on the same day
-- is not counted again.
CREATE OR REPLACE FUNCTION public.reserve_shared_note_recap_email(
  p_actor_user_id uuid,
  p_delivery_key text,
  p_recipient_count integer
)
RETURNS void
LANGUAGE plpgsql
SECURITY DEFINER
SET search_path = ''
AS $$
DECLARE
  v_today date := (now() AT TIME ZONE 'UTC')::date;
  v_sends integer;
  v_recipients integer;
BEGIN
  IF p_actor_user_id IS NULL
    OR p_delivery_key IS NULL
    OR p_delivery_key !~ '^[0-9a-f]{64}$'
    OR p_recipient_count IS NULL
    OR p_recipient_count NOT BETWEEN 1 AND 20
  THEN
    RAISE EXCEPTION 'invalid recap email delivery'
      USING ERRCODE = '22023';
  END IF;

  PERFORM pg_advisory_xact_lock(
    hashtextextended('shared-note-recap-email:' || p_actor_user_id::text, 0)
  );

  DELETE FROM public.shared_note_recap_email_deliveries AS delivery
  WHERE delivery.user_id = p_actor_user_id
    AND delivery.sent_on < v_today;

  IF EXISTS (
    SELECT 1
    FROM public.shared_note_recap_email_deliveries AS delivery
    WHERE delivery.user_id = p_actor_user_id
      AND delivery.sent_on = v_today
      AND delivery.delivery_key = p_delivery_key
  ) THEN
    RETURN;
  END IF;

  SELECT count(*), COALESCE(sum(delivery.recipient_count), 0)
  INTO v_sends, v_recipients
  FROM public.shared_note_recap_email_deliveries AS delivery
  WHERE delivery.user_id = p_actor_user_id
    AND delivery.sent_on = v_today;

  IF v_sends >= 50 OR v_recipients + p_recipient_count > 200 THEN
    RAISE EXCEPTION 'recap email quota exhausted'
      USING ERRCODE = '54000';
  END IF;

  INSERT INTO public.shared_note_recap_email_deliveries (
    user_id,
    sent_on,
    delivery_key,
    recipient_count
  ) VALUES (
    p_actor_user_id,
    v_today,
    p_delivery_key,
    p_recipient_count
  );
END;
$$;

REVOKE ALL ON FUNCTION public.reserve_shared_note_recap_email(uuid, text, integer)
  FROM PUBLIC, anon, authenticated;
GRANT EXECUTE ON FUNCTION public.reserve_shared_note_recap_email(uuid, text, integer)
  TO service_role;

COMMIT;
