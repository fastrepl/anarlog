BEGIN;

CREATE TABLE private.llm_daily_spend (
  user_id uuid NOT NULL REFERENCES auth.users (id) ON DELETE CASCADE,
  day date NOT NULL,
  cost_usd numeric NOT NULL DEFAULT 0 CHECK (cost_usd >= 0),
  requests integer NOT NULL DEFAULT 0 CHECK (requests >= 0),
  PRIMARY KEY (user_id, day)
);
ALTER TABLE private.llm_daily_spend ENABLE ROW LEVEL SECURITY;
REVOKE ALL ON private.llm_daily_spend FROM PUBLIC, anon, authenticated;

CREATE OR REPLACE FUNCTION public.get_llm_spend_today(p_user_id uuid)
RETURNS numeric
LANGUAGE sql
STABLE
SECURITY DEFINER
SET search_path = ''
AS $$
  SELECT COALESCE(
    (
      SELECT spend.cost_usd
      FROM private.llm_daily_spend AS spend
      WHERE spend.user_id = p_user_id
        AND spend.day = (now() AT TIME ZONE 'utc')::date
    ),
    0
  );
$$;

REVOKE ALL ON FUNCTION public.get_llm_spend_today(uuid)
  FROM PUBLIC, anon, authenticated;
GRANT EXECUTE ON FUNCTION public.get_llm_spend_today(uuid)
  TO service_role;

CREATE OR REPLACE FUNCTION public.record_llm_spend(
  p_user_id uuid,
  p_cost_usd numeric
)
RETURNS void
LANGUAGE plpgsql
SECURITY DEFINER
SET search_path = ''
AS $$
DECLARE
  v_today date := (now() AT TIME ZONE 'utc')::date;
BEGIN
  IF p_user_id IS NULL OR p_cost_usd IS NULL OR p_cost_usd < 0 OR p_cost_usd > 1000 THEN
    RAISE EXCEPTION 'Invalid LLM spend' USING ERRCODE = '22023';
  END IF;

  INSERT INTO private.llm_daily_spend AS spend (user_id, day, cost_usd, requests)
  VALUES (p_user_id, v_today, p_cost_usd, 1)
  ON CONFLICT (user_id, day) DO UPDATE
  SET cost_usd = spend.cost_usd + EXCLUDED.cost_usd,
      requests = spend.requests + 1;

  DELETE FROM private.llm_daily_spend
  WHERE user_id = p_user_id
    AND day < v_today - 30;
END;
$$;

REVOKE ALL ON FUNCTION public.record_llm_spend(uuid, numeric)
  FROM PUBLIC, anon, authenticated;
GRANT EXECUTE ON FUNCTION public.record_llm_spend(uuid, numeric)
  TO service_role;

COMMIT;
