-- Account rows for the analytics warehouse sync, without emails or credentials.
CREATE SCHEMA IF NOT EXISTS analytics;
REVOKE ALL ON SCHEMA analytics FROM PUBLIC, anon, authenticated;

CREATE VIEW analytics.users AS
SELECT
  u.id,
  u.created_at,
  u.updated_at,
  u.confirmed_at,
  u.last_sign_in_at,
  u.deleted_at,
  u.is_anonymous,
  u.is_sso_user,
  u.raw_app_meta_data ->> 'provider' AS provider,
  lower(split_part(u.email, '@', 2)) IN ('fastrepl.com', 'hyprnote.com', 'anarlog.so') AS is_internal
FROM auth.users u;

REVOKE ALL ON analytics.users FROM PUBLIC, anon, authenticated;
