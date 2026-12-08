BEGIN;

SET LOCAL lock_timeout = '30s';

-- A device now receives the recovery key only after the user approves its
-- request on a device that already syncs and both devices show the same
-- verification code. Requests made before this carry no verification data,
-- so they are dropped; their devices register again after updating. The
-- previous API keeps registering while this runs, so lock first: no request
-- can land between the cleanup and the new NOT NULL columns.
LOCK TABLE public.e2ee_device_enrollment_requests IN ACCESS EXCLUSIVE MODE;

DELETE FROM public.e2ee_device_enrollment_requests;

ALTER TABLE public.e2ee_device_enrollment_requests
  ADD COLUMN platform text,
  ADD COLUMN commitment text NOT NULL,
  ADD COLUMN pickup_verifier text NOT NULL,
  ADD COLUMN approver_public_key text,
  ADD COLUMN reveal_nonce text,
  ADD COLUMN denied_at timestamptz,
  ADD CONSTRAINT e2ee_device_enrollment_platform_check CHECK (
    platform IS NULL OR platform IN ('macos', 'windows', 'linux', 'ios', 'android')
  ),
  ADD CONSTRAINT e2ee_device_enrollment_verification_check CHECK (
    commitment ~ '^[A-Za-z0-9_-]{43}$'
    AND pickup_verifier ~ '^[0-9a-f]{64}$'
    AND (approver_public_key IS NULL OR approver_public_key ~ '^[A-Za-z0-9_-]{43}$')
    AND (
      reveal_nonce IS NULL
      OR (approver_public_key IS NOT NULL AND reveal_nonce ~ '^[A-Za-z0-9_-]{43}$')
    )
  ),
  ADD CONSTRAINT e2ee_device_enrollment_approval_check CHECK (
    (sealed_at IS NULL OR reveal_nonce IS NOT NULL)
    AND (ephemeral_public_key IS NULL OR ephemeral_public_key = approver_public_key)
    AND (denied_at IS NULL OR (sealed_at IS NULL AND consumed_at IS NULL))
  );

-- The Sync API version deployed before this one calls the old signature. It
-- keeps first-device setup working and registers no request for an account
-- that already has a recovery key, so nothing joins without explicit approval.
-- Drop it once no deployed or rollback API calls it.
CREATE OR REPLACE FUNCTION public.register_e2ee_device_enrollment(
  p_actor_user_id uuid,
  p_device_fingerprint text,
  p_device_name text,
  p_recipient_public_key text,
  p_replace_device_fingerprint text DEFAULT NULL
)
RETURNS TABLE (
  allowed boolean,
  requires_existing_key boolean,
  request_id uuid,
  expires_at timestamptz,
  enrollment_status text,
  ephemeral_public_key text,
  nonce text,
  ciphertext text,
  device_count bigint
)
LANGUAGE sql
SECURITY DEFINER
SET search_path = ''
AS $$
  SELECT
    false,
    NOT EXISTS (
      SELECT 1
      FROM public.workspaces AS workspace
      WHERE workspace.id = p_actor_user_id
        AND workspace.owner_user_id = p_actor_user_id
        AND workspace.kind = 'personal'
        AND workspace.deleted_at IS NULL
        AND workspace.e2ee_key_id IS NOT NULL
    ),
    NULL::uuid,
    NULL::timestamptz,
    NULL::text,
    NULL::text,
    NULL::text,
    NULL::text,
    0::bigint;
$$;

REVOKE ALL ON FUNCTION public.register_e2ee_device_enrollment(uuid, text, text, text, text)
  FROM PUBLIC, anon, authenticated;
GRANT EXECUTE ON FUNCTION public.register_e2ee_device_enrollment(uuid, text, text, text, text)
  TO service_role;

CREATE FUNCTION public.register_e2ee_device_enrollment(
  p_actor_user_id uuid,
  p_device_fingerprint text,
  p_device_name text,
  p_platform text,
  p_recipient_public_key text,
  p_commitment text,
  p_pickup_token text,
  p_replace_device_fingerprint text DEFAULT NULL
)
RETURNS TABLE (
  allowed boolean,
  requires_existing_key boolean,
  conflict boolean,
  request_id uuid,
  expires_at timestamptz,
  enrollment_status text,
  approver_public_key text,
  ephemeral_public_key text,
  nonce text,
  ciphertext text,
  device_count bigint,
  upgrade_required boolean
)
LANGUAGE plpgsql
SECURITY DEFINER
SET search_path = ''
AS $$
DECLARE
  v_enrollment public.e2ee_device_enrollment_requests%ROWTYPE;
  v_pickup_verifier text;
  v_reuses_active_slot boolean;
  v_restarts boolean;
BEGIN
  IF p_actor_user_id IS NULL
    OR p_device_fingerprint IS NULL
    OR p_device_fingerprint !~ '^[A-Za-z0-9_-]{8,128}$'
    OR p_recipient_public_key IS NULL
    OR p_recipient_public_key !~ '^[A-Za-z0-9_-]{43}$'
    OR (p_commitment IS NULL) <> (p_pickup_token IS NULL)
    OR p_commitment !~ '^[A-Za-z0-9_-]{43}$'
    OR p_pickup_token !~ '^[A-Za-z0-9_-]{43}$'
    OR (
      p_platform IS NOT NULL
      AND p_platform NOT IN ('macos', 'windows', 'linux', 'ios', 'android')
    )
    OR (
      p_device_name IS NOT NULL
      AND octet_length(NULLIF(TRIM(p_device_name), '')) NOT BETWEEN 1 AND 128
    )
    OR (
      p_replace_device_fingerprint IS NOT NULL
      AND (
        p_replace_device_fingerprint !~ '^[A-Za-z0-9_-]{8,128}$'
        OR p_replace_device_fingerprint = p_device_fingerprint
      )
    )
  THEN
    RAISE EXCEPTION 'E2EE device enrollment is invalid' USING ERRCODE = '22023';
  END IF;

  v_pickup_verifier := encode(sha256(convert_to(p_pickup_token, 'UTF8')), 'hex');

  PERFORM pg_advisory_xact_lock(hashtextextended('sync_devices:' || p_actor_user_id::text, 0));

  DELETE FROM public.e2ee_device_enrollment_requests AS enrollment
  WHERE enrollment.user_id = p_actor_user_id
    AND enrollment.expires_at <= now();

  IF NOT EXISTS (
    SELECT 1
    FROM public.workspaces AS workspace
    WHERE workspace.id = p_actor_user_id
      AND workspace.owner_user_id = p_actor_user_id
      AND workspace.kind = 'personal'
      AND workspace.deleted_at IS NULL
      AND workspace.e2ee_key_id IS NOT NULL
  ) THEN
    RETURN QUERY
    SELECT
      false,
      true,
      false,
      NULL::uuid,
      NULL::timestamptz,
      NULL::text,
      NULL::text,
      NULL::text,
      NULL::text,
      NULL::text,
      private.sync_device_slot_count(p_actor_user_id),
      false;
    RETURN;
  END IF;

  -- Clients without explicit approval can still set up the first device.
  IF p_commitment IS NULL THEN
    RETURN QUERY
    SELECT
      false,
      false,
      false,
      NULL::uuid,
      NULL::timestamptz,
      NULL::text,
      NULL::text,
      NULL::text,
      NULL::text,
      NULL::text,
      private.sync_device_slot_count(p_actor_user_id),
      true;
    RETURN;
  END IF;

  SELECT enrollment.*
  INTO v_enrollment
  FROM public.e2ee_device_enrollment_requests AS enrollment
  WHERE enrollment.user_id = p_actor_user_id
    AND enrollment.recipient_public_key = p_recipient_public_key
  FOR UPDATE;

  -- Only the holder of the enrollment key can read or change its request.
  IF FOUND
    AND (
      v_enrollment.pickup_verifier <> v_pickup_verifier
      OR v_enrollment.device_fingerprint <> p_device_fingerprint
    )
  THEN
    RETURN QUERY
    SELECT
      false,
      false,
      true,
      NULL::uuid,
      NULL::timestamptz,
      NULL::text,
      NULL::text,
      NULL::text,
      NULL::text,
      NULL::text,
      private.sync_device_slot_count(p_actor_user_id),
      false;
    RETURN;
  END IF;

  IF FOUND AND v_enrollment.consumed_at IS NULL THEN
    -- A new commitment means the device restarted its verification, so an
    -- approval in progress or a package it hasn't opened starts over.
    v_restarts := v_enrollment.denied_at IS NULL
      AND v_enrollment.commitment <> p_commitment;

    UPDATE public.e2ee_device_enrollment_requests AS enrollment
    SET device_name = COALESCE(NULLIF(TRIM(p_device_name), ''), enrollment.device_name),
        platform = COALESCE(p_platform, enrollment.platform),
        commitment = CASE WHEN v_restarts THEN p_commitment ELSE enrollment.commitment END,
        approver_public_key = CASE WHEN v_restarts THEN NULL ELSE enrollment.approver_public_key END,
        reveal_nonce = CASE WHEN v_restarts THEN NULL ELSE enrollment.reveal_nonce END,
        sealed_at = CASE WHEN v_restarts THEN NULL ELSE enrollment.sealed_at END,
        ephemeral_public_key = CASE WHEN v_restarts THEN NULL ELSE enrollment.ephemeral_public_key END,
        nonce = CASE WHEN v_restarts THEN NULL ELSE enrollment.nonce END,
        ciphertext = CASE WHEN v_restarts THEN NULL ELSE enrollment.ciphertext END
    WHERE enrollment.id = v_enrollment.id
    RETURNING enrollment.*
    INTO v_enrollment;

    RETURN QUERY
    SELECT
      true,
      false,
      false,
      v_enrollment.id,
      v_enrollment.expires_at,
      CASE
        WHEN v_enrollment.denied_at IS NOT NULL THEN 'denied'
        WHEN v_enrollment.sealed_at IS NOT NULL THEN 'sealed'
        ELSE 'pending'
      END,
      v_enrollment.approver_public_key,
      v_enrollment.ephemeral_public_key,
      v_enrollment.nonce,
      v_enrollment.ciphertext,
      private.sync_device_slot_count(p_actor_user_id),
      false;
    RETURN;
  END IF;

  DELETE FROM public.e2ee_device_enrollment_requests AS enrollment
  WHERE enrollment.user_id = p_actor_user_id
    AND (
      enrollment.device_fingerprint = p_device_fingerprint
      OR enrollment.recipient_public_key = p_recipient_public_key
    );

  SELECT EXISTS (
    SELECT 1
    FROM public.sync_devices AS device
    WHERE device.user_id = p_actor_user_id
      AND device.device_fingerprint = p_device_fingerprint
  )
  INTO v_reuses_active_slot;

  IF NOT v_reuses_active_slot
    AND p_replace_device_fingerprint IS NOT NULL
  THEN
    DELETE FROM public.sync_devices AS device
    WHERE device.user_id = p_actor_user_id
      AND device.device_fingerprint = p_replace_device_fingerprint;

    DELETE FROM public.e2ee_device_enrollment_requests AS enrollment
    WHERE enrollment.user_id = p_actor_user_id
      AND enrollment.device_fingerprint = p_replace_device_fingerprint;
  END IF;

  INSERT INTO public.e2ee_device_enrollment_requests (
    user_id,
    device_fingerprint,
    device_name,
    platform,
    recipient_public_key,
    commitment,
    pickup_verifier
  )
  VALUES (
    p_actor_user_id,
    p_device_fingerprint,
    NULLIF(TRIM(p_device_name), ''),
    p_platform,
    p_recipient_public_key,
    p_commitment,
    v_pickup_verifier
  )
  RETURNING *
  INTO v_enrollment;

  RETURN QUERY
  SELECT
    true,
    false,
    false,
    v_enrollment.id,
    v_enrollment.expires_at,
    'pending'::text,
    NULL::text,
    NULL::text,
    NULL::text,
    NULL::text,
    private.sync_device_slot_count(p_actor_user_id),
    false;
END;
$$;

REVOKE ALL ON FUNCTION public.register_e2ee_device_enrollment(uuid, text, text, text, text, text, text, text)
  FROM PUBLIC, anon, authenticated;
GRANT EXECUTE ON FUNCTION public.register_e2ee_device_enrollment(uuid, text, text, text, text, text, text, text)
  TO service_role;

-- The approving device adds a fresh public key once the request's key and
-- commitment are fixed; it later seals with that key. The first approving
-- device to start owns the request.
CREATE FUNCTION public.start_e2ee_device_enrollment_approval(
  p_actor_user_id uuid,
  p_request_id uuid,
  p_approver_public_key text
)
RETURNS TABLE (result text)
LANGUAGE plpgsql
SECURITY DEFINER
SET search_path = ''
AS $$
DECLARE
  v_result text;
BEGIN
  IF p_actor_user_id IS NULL
    OR p_request_id IS NULL
    OR p_approver_public_key IS NULL
    OR p_approver_public_key !~ '^[A-Za-z0-9_-]{43}$'
  THEN
    RAISE EXCEPTION 'E2EE device enrollment approval is invalid' USING ERRCODE = '22023';
  END IF;

  PERFORM pg_advisory_xact_lock(hashtextextended('sync_devices:' || p_actor_user_id::text, 0));

  DELETE FROM public.e2ee_device_enrollment_requests AS enrollment
  WHERE enrollment.user_id = p_actor_user_id
    AND enrollment.expires_at <= now();

  UPDATE public.e2ee_device_enrollment_requests AS enrollment
  SET approver_public_key = p_approver_public_key
  WHERE enrollment.user_id = p_actor_user_id
    AND enrollment.id = p_request_id
    AND enrollment.approver_public_key IS NULL
    AND enrollment.sealed_at IS NULL
    AND enrollment.denied_at IS NULL
    AND enrollment.consumed_at IS NULL;

  IF FOUND THEN
    v_result := 'started';
  ELSE
    SELECT CASE
      WHEN enrollment.approver_public_key = p_approver_public_key
        AND enrollment.sealed_at IS NULL
        AND enrollment.denied_at IS NULL
      THEN 'started'
      ELSE 'conflict'
    END
    INTO v_result
    FROM public.e2ee_device_enrollment_requests AS enrollment
    WHERE enrollment.user_id = p_actor_user_id
      AND enrollment.id = p_request_id;

    v_result := COALESCE(v_result, 'unavailable');
  END IF;

  RETURN QUERY SELECT v_result;
END;
$$;

REVOKE ALL ON FUNCTION public.start_e2ee_device_enrollment_approval(uuid, uuid, text)
  FROM PUBLIC, anon, authenticated;
GRANT EXECUTE ON FUNCTION public.start_e2ee_device_enrollment_approval(uuid, uuid, text)
  TO service_role;

-- The requesting device reveals its committed nonce only after it has the
-- approver's key, and only with the pickup token for its enrollment key.
CREATE FUNCTION public.reveal_e2ee_device_enrollment_nonce(
  p_actor_user_id uuid,
  p_request_id uuid,
  p_pickup_token text,
  p_nonce text
)
RETURNS TABLE (result text)
LANGUAGE plpgsql
SECURITY DEFINER
SET search_path = ''
AS $$
DECLARE
  v_pickup_verifier text;
  v_result text;
BEGIN
  IF p_actor_user_id IS NULL
    OR p_request_id IS NULL
    OR p_pickup_token IS NULL
    OR p_pickup_token !~ '^[A-Za-z0-9_-]{43}$'
    OR p_nonce IS NULL
    OR p_nonce !~ '^[A-Za-z0-9_-]{43}$'
  THEN
    RAISE EXCEPTION 'E2EE device enrollment nonce is invalid' USING ERRCODE = '22023';
  END IF;

  v_pickup_verifier := encode(sha256(convert_to(p_pickup_token, 'UTF8')), 'hex');

  PERFORM pg_advisory_xact_lock(hashtextextended('sync_devices:' || p_actor_user_id::text, 0));

  DELETE FROM public.e2ee_device_enrollment_requests AS enrollment
  WHERE enrollment.user_id = p_actor_user_id
    AND enrollment.expires_at <= now();

  UPDATE public.e2ee_device_enrollment_requests AS enrollment
  SET reveal_nonce = p_nonce
  WHERE enrollment.user_id = p_actor_user_id
    AND enrollment.id = p_request_id
    AND enrollment.pickup_verifier = v_pickup_verifier
    AND enrollment.approver_public_key IS NOT NULL
    AND enrollment.reveal_nonce IS NULL
    AND enrollment.sealed_at IS NULL
    AND enrollment.denied_at IS NULL
    AND enrollment.consumed_at IS NULL;

  IF FOUND THEN
    v_result := 'revealed';
  ELSE
    SELECT CASE
      WHEN enrollment.reveal_nonce = p_nonce THEN 'revealed'
      ELSE 'conflict'
    END
    INTO v_result
    FROM public.e2ee_device_enrollment_requests AS enrollment
    WHERE enrollment.user_id = p_actor_user_id
      AND enrollment.id = p_request_id
      AND enrollment.pickup_verifier = v_pickup_verifier
      AND enrollment.denied_at IS NULL;

    v_result := COALESCE(v_result, 'unavailable');
  END IF;

  RETURN QUERY SELECT v_result;
END;
$$;

REVOKE ALL ON FUNCTION public.reveal_e2ee_device_enrollment_nonce(uuid, uuid, text, text)
  FROM PUBLIC, anon, authenticated;
GRANT EXECUTE ON FUNCTION public.reveal_e2ee_device_enrollment_nonce(uuid, uuid, text, text)
  TO service_role;

CREATE FUNCTION public.deny_e2ee_device_enrollment(
  p_actor_user_id uuid,
  p_request_id uuid
)
RETURNS TABLE (result text)
LANGUAGE plpgsql
SECURITY DEFINER
SET search_path = ''
AS $$
DECLARE
  v_result text;
BEGIN
  IF p_actor_user_id IS NULL OR p_request_id IS NULL THEN
    RAISE EXCEPTION 'E2EE device enrollment is invalid' USING ERRCODE = '22023';
  END IF;

  PERFORM pg_advisory_xact_lock(hashtextextended('sync_devices:' || p_actor_user_id::text, 0));

  DELETE FROM public.e2ee_device_enrollment_requests AS enrollment
  WHERE enrollment.user_id = p_actor_user_id
    AND enrollment.expires_at <= now();

  UPDATE public.e2ee_device_enrollment_requests AS enrollment
  SET denied_at = COALESCE(enrollment.denied_at, now())
  WHERE enrollment.user_id = p_actor_user_id
    AND enrollment.id = p_request_id
    AND enrollment.sealed_at IS NULL
    AND enrollment.consumed_at IS NULL;

  IF FOUND THEN
    v_result := 'denied';
  ELSE
    SELECT 'conflict'
    INTO v_result
    FROM public.e2ee_device_enrollment_requests AS enrollment
    WHERE enrollment.user_id = p_actor_user_id
      AND enrollment.id = p_request_id;

    v_result := COALESCE(v_result, 'unavailable');
  END IF;

  RETURN QUERY SELECT v_result;
END;
$$;

REVOKE ALL ON FUNCTION public.deny_e2ee_device_enrollment(uuid, uuid)
  FROM PUBLIC, anon, authenticated;
GRANT EXECUTE ON FUNCTION public.deny_e2ee_device_enrollment(uuid, uuid)
  TO service_role;

-- Sealing needs a completed verification exchange, no denial, and the
-- approver's key, so a client that seals without the user's approval has
-- nothing to seal.
CREATE OR REPLACE FUNCTION public.seal_e2ee_device_enrollment(
  p_actor_user_id uuid,
  p_request_id uuid,
  p_ephemeral_public_key text,
  p_nonce text,
  p_ciphertext text
)
RETURNS TABLE (result text)
LANGUAGE plpgsql
SECURITY DEFINER
SET search_path = ''
AS $$
DECLARE
  v_result text;
BEGIN
  IF p_actor_user_id IS NULL
    OR p_request_id IS NULL
    OR p_ephemeral_public_key IS NULL
    OR p_ephemeral_public_key !~ '^[A-Za-z0-9_-]{43}$'
    OR p_nonce IS NULL
    OR p_nonce !~ '^[A-Za-z0-9_-]{32}$'
    OR p_ciphertext IS NULL
    OR p_ciphertext !~ '^[A-Za-z0-9_-]+$'
    OR octet_length(p_ciphertext) NOT BETWEEN 64 AND 2048
  THEN
    RAISE EXCEPTION 'E2EE device enrollment package is invalid' USING ERRCODE = '22023';
  END IF;

  PERFORM pg_advisory_xact_lock(hashtextextended('sync_devices:' || p_actor_user_id::text, 0));

  DELETE FROM public.e2ee_device_enrollment_requests AS enrollment
  WHERE enrollment.user_id = p_actor_user_id
    AND enrollment.expires_at <= now();

  UPDATE public.e2ee_device_enrollment_requests AS enrollment
  SET ephemeral_public_key = p_ephemeral_public_key,
      nonce = p_nonce,
      ciphertext = p_ciphertext,
      sealed_at = now()
  WHERE enrollment.user_id = p_actor_user_id
    AND enrollment.id = p_request_id
    AND enrollment.reveal_nonce IS NOT NULL
    AND enrollment.approver_public_key = p_ephemeral_public_key
    AND enrollment.denied_at IS NULL
    AND enrollment.sealed_at IS NULL
    AND enrollment.consumed_at IS NULL;

  IF FOUND THEN
    v_result := 'sealed';
  ELSE
    SELECT CASE
      WHEN enrollment.ephemeral_public_key = p_ephemeral_public_key
        AND enrollment.nonce = p_nonce
        AND enrollment.ciphertext = p_ciphertext
        AND enrollment.consumed_at IS NULL
      THEN 'sealed'
      ELSE 'conflict'
    END
    INTO v_result
    FROM public.e2ee_device_enrollment_requests AS enrollment
    WHERE enrollment.user_id = p_actor_user_id
      AND enrollment.id = p_request_id;

    v_result := COALESCE(v_result, 'unavailable');
  END IF;

  RETURN QUERY SELECT v_result;
END;
$$;

COMMIT;
