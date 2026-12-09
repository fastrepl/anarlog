-- Read-only login for the analytics warehouse sync: the analytics schema, the Stripe mirror
-- without payment client secrets, and profiles. Its password is set outside migrations.
DO $$
BEGIN
  IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'analytics_reader') THEN
    CREATE ROLE analytics_reader LOGIN NOINHERIT;
  END IF;
END
$$;

ALTER ROLE analytics_reader SET default_transaction_read_only = on;

GRANT USAGE ON SCHEMA analytics, stripe, public TO analytics_reader;
GRANT SELECT ON analytics.users TO analytics_reader;
GRANT SELECT ON public.profiles TO analytics_reader;

CREATE POLICY profiles_select_analytics_reader ON public.profiles
  FOR SELECT TO analytics_reader USING (true);

DO $$
DECLARE
  relation record;
BEGIN
  FOR relation IN
    SELECT c.oid, c.relname
    FROM pg_class c
    JOIN pg_namespace n ON n.oid = c.relnamespace
    WHERE n.nspname = 'stripe' AND c.relkind IN ('r', 'p', 'v', 'm')
  LOOP
    IF EXISTS (
      SELECT 1 FROM pg_attribute
      WHERE attrelid = relation.oid AND attname = 'client_secret' AND NOT attisdropped
    ) THEN
      EXECUTE format(
        'GRANT SELECT (%s) ON stripe.%I TO analytics_reader',
        (
          SELECT string_agg(quote_ident(attname), ', ' ORDER BY attnum)
          FROM pg_attribute
          WHERE attrelid = relation.oid AND attnum > 0 AND NOT attisdropped AND attname <> 'client_secret'
        ),
        relation.relname
      );
    ELSE
      EXECUTE format('GRANT SELECT ON stripe.%I TO analytics_reader', relation.relname);
    END IF;
  END LOOP;
END
$$;
