-- A deleted account keeps only its trial email and device hashes, so a new account on the
-- same email or device still can't start a second trial. The hashes lose their account
-- link when the account is deleted and are purged 12 months later.

ALTER TABLE private.pro_trial_identity_claims
  ALTER COLUMN user_id DROP NOT NULL,
  ALTER COLUMN created_at DROP NOT NULL,
  ADD COLUMN unlinked_at timestamptz;

CREATE FUNCTION private.unlink_deleted_user_trial_identity_claims()
RETURNS trigger
LANGUAGE plpgsql
SECURITY DEFINER
SET search_path = ''
AS $$
BEGIN
  UPDATE private.pro_trial_identity_claims
  SET user_id = NULL, created_at = NULL, unlinked_at = now()
  WHERE user_id = OLD.id;
  RETURN OLD;
END;
$$;

REVOKE ALL ON FUNCTION private.unlink_deleted_user_trial_identity_claims()
  FROM PUBLIC, anon, authenticated;

CREATE TRIGGER on_auth_user_deleted_unlink_trial_identity_claims
  AFTER DELETE ON auth.users
  FOR EACH ROW
  EXECUTE FUNCTION private.unlink_deleted_user_trial_identity_claims();

-- The trigger is installed first, so an account deleted while this migration runs is
-- unlinked either by the trigger or by this backfill.
UPDATE private.pro_trial_identity_claims AS claim
SET user_id = NULL, created_at = NULL, unlinked_at = now()
WHERE NOT EXISTS (
  SELECT 1 FROM auth.users AS auth_user WHERE auth_user.id = claim.user_id
);

ALTER TABLE private.pro_trial_identity_claims
  ADD CONSTRAINT pro_trial_identity_claims_linked_or_unlinked
  CHECK ((user_id IS NULL) = (unlinked_at IS NOT NULL));

CREATE INDEX pro_trial_identity_claims_user_id_idx
  ON private.pro_trial_identity_claims (user_id)
  WHERE user_id IS NOT NULL;

CREATE INDEX pro_trial_identity_claims_unlinked_at_idx
  ON private.pro_trial_identity_claims (unlinked_at)
  WHERE unlinked_at IS NOT NULL;

CREATE FUNCTION public.purge_unlinked_trial_identity_claims()
RETURNS integer
LANGUAGE plpgsql
SET search_path = ''
AS $$
DECLARE
  v_deleted integer;
BEGIN
  DELETE FROM private.pro_trial_identity_claims
  WHERE unlinked_at <= now() - interval '12 months';
  GET DIAGNOSTICS v_deleted = ROW_COUNT;
  RETURN v_deleted;
END;
$$;

REVOKE ALL ON FUNCTION public.purge_unlinked_trial_identity_claims()
  FROM PUBLIC, anon, authenticated;
GRANT EXECUTE ON FUNCTION public.purge_unlinked_trial_identity_claims()
  TO service_role;

-- Trial checks compare with IS DISTINCT FROM so an unlinked claim still blocks every account.

CREATE OR REPLACE FUNCTION public.can_start_trial(
  p_device_fingerprint text DEFAULT NULL
)
RETURNS boolean
LANGUAGE plpgsql
STABLE
SECURITY DEFINER
SET search_path = ''
AS $$
DECLARE
  v_user_id uuid := auth.uid();
  v_customer_id text;
  v_reserved_until timestamptz;
  v_email text;
  v_email_hash bytea;
  v_device_hash bytea;
BEGIN
  IF NOT EXISTS (
    SELECT 1
    FROM auth.users AS auth_user
    WHERE auth_user.id = v_user_id
      AND COALESCE(auth_user.is_anonymous, false) = false
      AND NOT EXISTS (
        SELECT 1
        FROM private.account_deletion_jobs AS deletion
        WHERE deletion.owner_user_id = auth_user.id
      )
  ) THEN
    RETURN false;
  END IF;

  SELECT private.normalize_trial_email(auth_user.email)
  INTO v_email
  FROM auth.users AS auth_user
  WHERE auth_user.id = v_user_id;

  IF v_email IS NOT NULL THEN
    v_email_hash := extensions.digest(v_email, 'sha256');
    IF EXISTS (
      SELECT 1
      FROM private.pro_trial_identity_claims AS claim
      WHERE claim.kind = 'email'
        AND claim.identity_hash = v_email_hash
        AND claim.user_id IS DISTINCT FROM v_user_id
    ) THEN
      RETURN false;
    END IF;
  END IF;

  IF p_device_fingerprint IS NOT NULL
    AND p_device_fingerprint <> '30406ea523c53def'
    AND p_device_fingerprint ~ '^[0-9a-f]{1,16}$'
  THEN
    v_device_hash := extensions.digest(p_device_fingerprint, 'sha256');
    IF EXISTS (
      SELECT 1
      FROM private.pro_trial_identity_claims AS claim
      WHERE claim.kind = 'device'
        AND claim.identity_hash = v_device_hash
        AND claim.user_id IS DISTINCT FROM v_user_id
    ) THEN
      RETURN false;
    END IF;
  END IF;

  SELECT profile.stripe_customer_id, profile.trial_reserved_until
  INTO v_customer_id, v_reserved_until
  FROM public.profiles AS profile
  WHERE profile.id = v_user_id;

  IF NOT FOUND OR v_reserved_until > now() THEN
    RETURN false;
  END IF;

  IF v_customer_id IS NULL THEN
    RETURN true;
  END IF;

  RETURN NOT EXISTS (
    SELECT 1
    FROM stripe.subscriptions AS subscription
    WHERE subscription.customer = v_customer_id
  );
END;
$$;

CREATE OR REPLACE FUNCTION public.reserve_pro_trial(
  p_channel text,
  p_device_fingerprint text DEFAULT NULL
)
RETURNS TABLE (
  reservation_id uuid,
  reserved_until timestamptz
)
LANGUAGE plpgsql
SECURITY DEFINER
SET search_path = ''
AS $$
DECLARE
  v_user_id uuid := auth.uid();
  v_customer_id text;
  v_reservation_id uuid;
  v_reservation_channel text;
  v_reserved_until timestamptz;
  v_email text;
  v_email_hash bytea;
  v_device_hash bytea;
  v_inserted_email boolean := false;
  v_inserted_device boolean := false;
BEGIN
  IF v_user_id IS NULL
    OR p_channel IS NULL
    OR p_channel NOT IN ('native', 'web')
  THEN
    RETURN;
  END IF;

  PERFORM pg_catalog.pg_advisory_xact_lock(
    pg_catalog.hashtextextended(v_user_id::text, 170001)
  );

  IF NOT EXISTS (
    SELECT 1
    FROM auth.users AS auth_user
    WHERE auth_user.id = v_user_id
      AND COALESCE(auth_user.is_anonymous, false) = false
      AND NOT EXISTS (
        SELECT 1
        FROM private.account_deletion_jobs AS deletion
        WHERE deletion.owner_user_id = auth_user.id
      )
  ) THEN
    RETURN;
  END IF;

  SELECT
    profile.stripe_customer_id,
    profile.trial_reservation_id,
    profile.trial_reservation_channel,
    profile.trial_reserved_until
  INTO
    v_customer_id,
    v_reservation_id,
    v_reservation_channel,
    v_reserved_until
  FROM public.profiles AS profile
  WHERE profile.id = v_user_id
  FOR UPDATE;

  IF NOT FOUND THEN
    RETURN;
  END IF;

  IF v_customer_id IS NOT NULL AND EXISTS (
    SELECT 1
    FROM stripe.subscriptions AS subscription
    WHERE subscription.customer = v_customer_id
  ) THEN
    RETURN;
  END IF;

  IF v_reserved_until > now() THEN
    IF v_reservation_channel = p_channel THEN
      RETURN QUERY SELECT v_reservation_id, v_reserved_until;
    END IF;
    RETURN;
  END IF;

  SELECT private.normalize_trial_email(auth_user.email)
  INTO v_email
  FROM auth.users AS auth_user
  WHERE auth_user.id = v_user_id;

  IF v_email IS NOT NULL THEN
    v_email_hash := extensions.digest(v_email, 'sha256');
    IF EXISTS (
      SELECT 1
      FROM private.pro_trial_identity_claims AS claim
      WHERE claim.kind = 'email'
        AND claim.identity_hash = v_email_hash
        AND claim.user_id IS DISTINCT FROM v_user_id
    ) THEN
      RETURN;
    END IF;
  END IF;

  IF p_device_fingerprint IS NOT NULL
    AND p_device_fingerprint <> '30406ea523c53def'
    AND p_device_fingerprint ~ '^[0-9a-f]{1,16}$'
  THEN
    v_device_hash := extensions.digest(p_device_fingerprint, 'sha256');
    IF EXISTS (
      SELECT 1
      FROM private.pro_trial_identity_claims AS claim
      WHERE claim.kind = 'device'
        AND claim.identity_hash = v_device_hash
        AND claim.user_id IS DISTINCT FROM v_user_id
    ) THEN
      RETURN;
    END IF;
  END IF;

  IF v_email_hash IS NOT NULL THEN
    INSERT INTO private.pro_trial_identity_claims (
      kind,
      identity_hash,
      user_id
    )
    VALUES ('email', v_email_hash, v_user_id)
    ON CONFLICT (kind, identity_hash) DO NOTHING;
    v_inserted_email := FOUND;
  END IF;

  IF v_device_hash IS NOT NULL THEN
    INSERT INTO private.pro_trial_identity_claims (
      kind,
      identity_hash,
      user_id
    )
    VALUES ('device', v_device_hash, v_user_id)
    ON CONFLICT (kind, identity_hash) DO NOTHING;
    v_inserted_device := FOUND;
  END IF;

  IF (
    v_email_hash IS NOT NULL
    AND EXISTS (
      SELECT 1
      FROM private.pro_trial_identity_claims AS claim
      WHERE claim.kind = 'email'
        AND claim.identity_hash = v_email_hash
        AND claim.user_id IS DISTINCT FROM v_user_id
    )
  ) OR (
    v_device_hash IS NOT NULL
    AND EXISTS (
      SELECT 1
      FROM private.pro_trial_identity_claims AS claim
      WHERE claim.kind = 'device'
        AND claim.identity_hash = v_device_hash
        AND claim.user_id IS DISTINCT FROM v_user_id
    )
  ) THEN
    IF v_inserted_email THEN
      DELETE FROM private.pro_trial_identity_claims
      WHERE kind = 'email'
        AND identity_hash = v_email_hash
        AND user_id = v_user_id;
    END IF;

    IF v_inserted_device THEN
      DELETE FROM private.pro_trial_identity_claims
      WHERE kind = 'device'
        AND identity_hash = v_device_hash
        AND user_id = v_user_id;
    END IF;

    RETURN;
  END IF;

  v_reservation_id := gen_random_uuid();
  v_reserved_until := now() + interval '25 hours';

  UPDATE public.profiles
  SET
    trial_reservation_id = v_reservation_id,
    trial_reservation_channel = p_channel,
    trial_reserved_until = v_reserved_until
  WHERE id = v_user_id;

  RETURN QUERY SELECT v_reservation_id, v_reserved_until;
END;
$$;
