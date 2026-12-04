-- One-time codes for the browser-to-app sign-in handoff. Each row holds a session sealed with a
-- key derived from the code, so the table alone can't produce a usable session. Rows expire after
-- five minutes and are removed when redeemed.
CREATE TABLE private.desktop_auth_codes (
  code_hash bytea PRIMARY KEY,
  code_challenge text NOT NULL,
  sealed_session bytea NOT NULL,
  created_at timestamptz NOT NULL,
  expires_at timestamptz NOT NULL,
  CONSTRAINT desktop_auth_codes_code_hash_check CHECK (
    octet_length(code_hash) = 32
  ),
  CONSTRAINT desktop_auth_codes_code_challenge_check CHECK (
    code_challenge ~ '^[A-Za-z0-9_-]{43}$'
  ),
  CONSTRAINT desktop_auth_codes_sealed_session_check CHECK (
    octet_length(sealed_session) BETWEEN 29 AND 16384
  ),
  CONSTRAINT desktop_auth_codes_ttl_check CHECK (
    expires_at = created_at + interval '5 minutes'
  )
);

CREATE INDEX desktop_auth_codes_expires_at_idx
  ON private.desktop_auth_codes (expires_at);

ALTER TABLE private.desktop_auth_codes ENABLE ROW LEVEL SECURITY;

REVOKE ALL ON TABLE private.desktop_auth_codes
  FROM PUBLIC, anon, authenticated, service_role;

CREATE OR REPLACE FUNCTION public.issue_desktop_auth_code(
  p_code_hash bytea,
  p_code_challenge text,
  p_sealed_session bytea
)
RETURNS void
LANGUAGE plpgsql
SECURITY DEFINER
SET search_path = ''
AS $$
DECLARE
  v_created_at timestamptz := clock_timestamp();
BEGIN
  DELETE FROM private.desktop_auth_codes
  WHERE expires_at <= v_created_at;

  INSERT INTO private.desktop_auth_codes (
    code_hash,
    code_challenge,
    sealed_session,
    created_at,
    expires_at
  ) VALUES (
    p_code_hash,
    p_code_challenge,
    p_sealed_session,
    v_created_at,
    v_created_at + interval '5 minutes'
  );
END;
$$;

CREATE OR REPLACE FUNCTION public.redeem_desktop_auth_code(p_code_hash bytea)
RETURNS TABLE (
  code_challenge text,
  sealed_session bytea
)
LANGUAGE sql
SECURITY DEFINER
SET search_path = ''
AS $$
  WITH redeemed AS (
    DELETE FROM private.desktop_auth_codes AS code
    WHERE code.code_hash = p_code_hash
    RETURNING code.code_challenge, code.sealed_session, code.expires_at
  )
  SELECT redeemed.code_challenge, redeemed.sealed_session
  FROM redeemed
  WHERE redeemed.expires_at > clock_timestamp();
$$;

REVOKE ALL ON FUNCTION public.issue_desktop_auth_code(bytea, text, bytea)
  FROM PUBLIC, anon, authenticated;
GRANT EXECUTE ON FUNCTION public.issue_desktop_auth_code(bytea, text, bytea)
  TO service_role;

REVOKE ALL ON FUNCTION public.redeem_desktop_auth_code(bytea)
  FROM PUBLIC, anon, authenticated;
GRANT EXECUTE ON FUNCTION public.redeem_desktop_auth_code(bytea)
  TO service_role;
