-- Loops' Supabase contact sync receives every auth.users change from this trigger. The
-- endpoint URL and its secret header come from Supabase Vault, so they can change without a
-- migration. Nothing is sent while either Vault secret is missing.

CREATE EXTENSION IF NOT EXISTS pg_net WITH SCHEMA extensions;

CREATE FUNCTION private.sync_auth_user_to_loops()
RETURNS trigger
LANGUAGE plpgsql
SECURITY DEFINER
SET search_path = ''
AS $$
DECLARE
  endpoint_url text;
  endpoint_secret text;
BEGIN
  SELECT
    max(decrypted_secret) FILTER (WHERE name = 'loops_supabase_webhook_url'),
    max(decrypted_secret) FILTER (WHERE name = 'loops_supabase_webhook_secret')
  INTO endpoint_url, endpoint_secret
  FROM vault.decrypted_secrets
  WHERE name IN ('loops_supabase_webhook_url', 'loops_supabase_webhook_secret');

  IF NULLIF(btrim(endpoint_url), '') IS NULL
    OR NULLIF(btrim(endpoint_secret), '') IS NULL
  THEN
    RAISE LOG 'Loops contact sync skipped: its Vault secrets are not set';
    RETURN NULL;
  END IF;

  PERFORM net.http_post(
    url := btrim(endpoint_url),
    body := jsonb_build_object(
      'old_record', OLD,
      'record', NEW,
      'type', TG_OP,
      'table', TG_TABLE_NAME,
      'schema', TG_TABLE_SCHEMA
    ),
    headers := jsonb_build_object(
      'Content-Type', 'application/json',
      'Loops-Secret', btrim(endpoint_secret)
    ),
    timeout_milliseconds := 5000
  );

  RETURN NULL;
END;
$$;

REVOKE ALL ON FUNCTION private.sync_auth_user_to_loops()
  FROM PUBLIC, anon, authenticated;

DROP TRIGGER IF EXISTS loops ON auth.users;

CREATE TRIGGER on_auth_user_changed_sync_loops
  AFTER INSERT OR UPDATE OR DELETE ON auth.users
  FOR EACH ROW
  EXECUTE FUNCTION private.sync_auth_user_to_loops();
