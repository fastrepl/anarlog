-- Email-domain claims take effect only after ownership is proven with a DNS TXT
-- record, and public email providers cannot be claimed. Claims made before this
-- migration become pending_review: Require SSO keeps applying to the claiming
-- workspace's current members until the domain is verified by any workspace,
-- which replaces the claims of every other workspace. A pending claim no longer
-- applies to anyone else or enrolls new sign-ups. SCIM tokens act only on users
-- already in their workspace or on its verified domains.

BEGIN;

SET LOCAL lock_timeout = '30s';

ALTER TABLE public.workspace_verified_domains
  ADD COLUMN status text NOT NULL DEFAULT 'pending_review',
  ADD COLUMN verification_token text NOT NULL
    DEFAULT encode(extensions.gen_random_bytes(16), 'hex'),
  ADD COLUMN claimed_at timestamptz NOT NULL DEFAULT now(),
  ALTER COLUMN verified_at DROP NOT NULL,
  ALTER COLUMN verified_at DROP DEFAULT;

UPDATE public.workspace_verified_domains
SET
  claimed_at = verified_at,
  verified_at = NULL;

ALTER TABLE public.workspace_verified_domains
  ALTER COLUMN status SET DEFAULT 'unverified',
  ADD CONSTRAINT workspace_verified_domains_status_check CHECK (
    status IN ('unverified', 'pending_review', 'verified')
    AND (status = 'verified') = (verified_at IS NOT NULL)
  );

-- Several workspaces may hold an unproven claim; only one can hold an active one.
DROP INDEX public.workspace_verified_domains_domain_key;
CREATE UNIQUE INDEX workspace_verified_domains_domain_key
  ON public.workspace_verified_domains(domain)
  WHERE status <> 'unverified';

CREATE FUNCTION private.is_public_email_domain(p_domain text)
RETURNS boolean
LANGUAGE plpgsql
STABLE
SECURITY DEFINER
SET search_path = ''
AS $$
DECLARE
  v_parent text := lower(btrim(COALESCE(p_domain, '')));
BEGIN
  -- Provider subdomains (including private relay and per-user aliases) are public too.
  LOOP
    IF EXISTS (
      SELECT 1 FROM private.public_email_domains WHERE domain = v_parent
    ) THEN
      RETURN true;
    END IF;
    EXIT WHEN position('.' in v_parent) = 0;
    v_parent := substring(v_parent FROM position('.' in v_parent) + 1);
  END LOOP;
  RETURN false;
END;
$$;

REVOKE ALL ON FUNCTION private.is_public_email_domain(text)
  FROM PUBLIC, anon, authenticated;

DROP FUNCTION public.claim_workspace_domain(uuid, text);

CREATE FUNCTION public.claim_workspace_domain(
  p_workspace_id uuid,
  p_domain text
)
RETURNS TABLE (
  workspace_id uuid,
  domain text,
  status text,
  verification_token text
)
LANGUAGE plpgsql
SECURITY DEFINER
SET search_path = ''
AS $$
#variable_conflict use_column
DECLARE
  v_domain text := lower(btrim(p_domain));
  v_actor_id uuid;
BEGIN
  v_actor_id := private.require_workspace_manager(p_workspace_id);
  PERFORM private.require_workspace_capability(
    p_workspace_id,
    'enterprise.sso'
  );

  IF private.is_public_email_domain(v_domain) THEN
    RAISE EXCEPTION 'public email domains cannot be claimed'
      USING ERRCODE = '22023';
  END IF;

  IF EXISTS (
    SELECT 1
    FROM public.workspace_verified_domains AS claimed
    WHERE claimed.domain = v_domain
      AND claimed.workspace_id <> p_workspace_id
      AND claimed.status = 'verified'
  ) THEN
    RAISE EXCEPTION 'email domain is already used by another workspace'
      USING ERRCODE = '23505';
  END IF;

  INSERT INTO public.workspace_verified_domains (
    workspace_id,
    domain,
    created_by_user_id
  ) VALUES (
    p_workspace_id,
    v_domain,
    v_actor_id
  )
  ON CONFLICT (workspace_id, domain) DO NOTHING;

  RETURN QUERY
  SELECT
    claimed.workspace_id,
    claimed.domain,
    claimed.status,
    claimed.verification_token
  FROM public.workspace_verified_domains AS claimed
  WHERE claimed.workspace_id = p_workspace_id
    AND claimed.domain = v_domain;
END;
$$;

REVOKE ALL ON FUNCTION public.claim_workspace_domain(uuid, text)
  FROM PUBLIC, anon, authenticated;
GRANT EXECUTE ON FUNCTION public.claim_workspace_domain(uuid, text)
  TO authenticated;

-- Called by the API after it finds the claim's TXT record, or by an operator.
CREATE FUNCTION public.mark_workspace_domain_verified(
  p_workspace_id uuid,
  p_domain text,
  p_verification_token text
)
RETURNS TABLE (
  workspace_id uuid,
  domain text,
  status text
)
LANGUAGE plpgsql
SECURITY DEFINER
SET search_path = ''
AS $$
#variable_conflict use_column
DECLARE
  v_domain text := lower(btrim(p_domain));
BEGIN
  IF private.is_public_email_domain(v_domain) THEN
    RAISE EXCEPTION 'public email domains cannot be claimed'
      USING ERRCODE = '22023';
  END IF;

  -- Verifications of the same domain run one at a time.
  PERFORM pg_advisory_xact_lock(
    hashtextextended('workspace_verified_domains:' || v_domain, 0)
  );

  PERFORM 1
  FROM public.workspace_verified_domains AS claimed
  WHERE claimed.workspace_id = p_workspace_id
    AND claimed.domain = v_domain
    AND claimed.verification_token = p_verification_token
  FOR UPDATE;

  IF NOT FOUND THEN
    IF EXISTS (
      SELECT 1
      FROM public.workspace_verified_domains AS claimed
      WHERE claimed.domain = v_domain
        AND claimed.workspace_id <> p_workspace_id
        AND claimed.status = 'verified'
    ) THEN
      RAISE EXCEPTION 'email domain is already used by another workspace'
        USING ERRCODE = '23505';
    END IF;
    RAISE EXCEPTION 'domain claim not found'
      USING ERRCODE = 'P0002';
  END IF;

  -- Proven ownership replaces other workspaces' unproven claims.
  DELETE FROM public.workspace_verified_domains AS claimed
  WHERE claimed.domain = v_domain
    AND claimed.workspace_id <> p_workspace_id
    AND claimed.status <> 'verified';

  UPDATE public.workspace_verified_domains AS claimed
  SET
    status = 'verified',
    verified_at = COALESCE(claimed.verified_at, now())
  WHERE claimed.workspace_id = p_workspace_id
    AND claimed.domain = v_domain;

  RETURN QUERY
  SELECT claimed.workspace_id, claimed.domain, claimed.status
  FROM public.workspace_verified_domains AS claimed
  WHERE claimed.workspace_id = p_workspace_id
    AND claimed.domain = v_domain;
END;
$$;

REVOKE ALL ON FUNCTION public.mark_workspace_domain_verified(uuid, text, text)
  FROM PUBLIC, anon, authenticated;
GRANT EXECUTE ON FUNCTION public.mark_workspace_domain_verified(uuid, text, text)
  TO service_role;

CREATE OR REPLACE FUNCTION private.email_domain_requires_sso(p_email text)
RETURNS boolean
LANGUAGE sql
STABLE
SECURITY DEFINER
SET search_path = ''
AS $$
  SELECT EXISTS (
    SELECT 1
    FROM public.workspace_verified_domains AS claimed
    JOIN public.workspaces AS workspace
      ON workspace.id = claimed.workspace_id
    JOIN public.workspace_policies AS policy
      ON policy.workspace_id = claimed.workspace_id
    WHERE claimed.domain = lower(split_part(btrim(COALESCE(p_email, '')), '@', 2))
      AND position('@' in COALESCE(p_email, '')) > 0
      AND claimed.status = 'verified'
      AND workspace.deleted_at IS NULL
      AND workspace.kind = 'shared'
      AND policy.require_sso
      AND private.workspace_has_capability(
        claimed.workspace_id,
        'enterprise.sso'
      )
  );
$$;

CREATE OR REPLACE FUNCTION private.session_blocked_for_required_sso(
  p_user_id uuid,
  p_claims jsonb
)
RETURNS boolean
LANGUAGE plpgsql
STABLE
SECURITY DEFINER
SET search_path = ''
AS $$
DECLARE
  v_email text;
BEGIN
  v_email := lower(btrim(COALESCE(p_claims ->> 'email', '')));

  IF v_email = '' OR position('@' in v_email) = 0 THEN
    SELECT lower(btrim(COALESCE(users.email, '')))
    INTO v_email
    FROM auth.users AS users
    WHERE users.id = p_user_id;
  END IF;

  IF v_email IS NULL OR position('@' in v_email) = 0 THEN
    RETURN false;
  END IF;

  IF NOT private.email_domain_requires_sso(v_email)
    -- Claims awaiting review keep applying to the workspace's own members only.
    AND NOT EXISTS (
      SELECT 1
      FROM public.workspace_verified_domains AS claimed
      JOIN public.workspace_memberships AS membership
        ON membership.workspace_id = claimed.workspace_id
      JOIN public.workspaces AS workspace
        ON workspace.id = claimed.workspace_id
      JOIN public.workspace_policies AS policy
        ON policy.workspace_id = claimed.workspace_id
      WHERE claimed.domain = split_part(v_email, '@', 2)
        AND claimed.status = 'pending_review'
        AND membership.user_id = p_user_id
        AND membership.deleted_at IS NULL
        AND workspace.deleted_at IS NULL
        AND workspace.kind = 'shared'
        AND policy.require_sso
        AND private.workspace_has_capability(
          claimed.workspace_id,
          'enterprise.sso'
        )
    )
  THEN
    RETURN false;
  END IF;

  RETURN NOT private.session_is_sso(COALESCE(p_claims, '{}'::jsonb));
END;
$$;

CREATE OR REPLACE FUNCTION private.capture_user_into_verified_domain_workspace()
RETURNS trigger
LANGUAGE plpgsql
SECURITY DEFINER
SET search_path = ''
AS $$
DECLARE
  v_email text := lower(COALESCE(NEW.email, ''));
  v_domain text;
  v_workspace_id uuid;
BEGIN
  IF v_email IS NULL OR position('@' in v_email) = 0 THEN
    RETURN NEW;
  END IF;

  v_domain := split_part(v_email, '@', 2);

  SELECT claimed.workspace_id
  INTO v_workspace_id
  FROM public.workspace_verified_domains AS claimed
  JOIN public.workspaces AS workspace
    ON workspace.id = claimed.workspace_id
  WHERE claimed.domain = v_domain
    AND claimed.status = 'verified'
    AND workspace.deleted_at IS NULL
    AND workspace.kind = 'shared'
    AND private.workspace_has_capability(
      claimed.workspace_id,
      'enterprise.sso'
    )
  LIMIT 1;

  IF v_workspace_id IS NULL THEN
    RETURN NEW;
  END IF;

  INSERT INTO public.workspace_memberships (
    workspace_id,
    user_id,
    role
  ) VALUES (
    v_workspace_id,
    NEW.id,
    'member'
  )
  ON CONFLICT DO NOTHING;

  RETURN NEW;
END;
$$;

CREATE OR REPLACE FUNCTION public.set_workspace_policy(
  p_workspace_id uuid,
  p_allowed_share_scopes text[],
  p_default_share_scope text,
  p_retention_days integer,
  p_model_training_opt_out boolean,
  p_consent_notification_enabled boolean,
  p_require_sso boolean
)
RETURNS TABLE (
  workspace_id uuid,
  allowed_share_scopes text[],
  default_share_scope text,
  retention_days integer,
  model_training_opt_out boolean,
  consent_notification_enabled boolean,
  require_sso boolean
)
LANGUAGE plpgsql
SECURITY DEFINER
SET search_path = ''
AS $$
#variable_conflict use_column
DECLARE
  v_existing public.workspace_policies%ROWTYPE;
BEGIN
  PERFORM private.require_workspace_manager(p_workspace_id);
  PERFORM private.require_workspace_capability(
    p_workspace_id,
    'team.manage_policies'
  );

  SELECT policy.*
  INTO v_existing
  FROM public.workspace_policies AS policy
  WHERE policy.workspace_id = p_workspace_id;

  IF COALESCE(p_require_sso, false)
    AND NOT COALESCE(v_existing.require_sso, false)
  THEN
    PERFORM private.require_workspace_capability(
      p_workspace_id,
      'enterprise.sso'
    );
  END IF;

  IF p_retention_days IS NOT NULL
    AND p_retention_days IS DISTINCT FROM v_existing.retention_days
  THEN
    PERFORM private.require_workspace_capability(
      p_workspace_id,
      'enterprise.retention'
    );
  END IF;

  IF COALESCE(p_require_sso, false)
    AND NOT COALESCE(v_existing.require_sso, false)
    AND NOT EXISTS (
      SELECT 1
      FROM public.workspace_verified_domains AS claimed
      WHERE claimed.workspace_id = p_workspace_id
        AND claimed.status <> 'unverified'
    )
  THEN
    RAISE EXCEPTION 'verify an email domain before requiring SSO'
      USING ERRCODE = '22023';
  END IF;

  INSERT INTO public.workspace_policies (
    workspace_id,
    allowed_share_scopes,
    default_share_scope,
    retention_days,
    model_training_opt_out,
    consent_notification_enabled,
    require_sso,
    updated_at
  ) VALUES (
    p_workspace_id,
    p_allowed_share_scopes,
    p_default_share_scope,
    p_retention_days,
    COALESCE(p_model_training_opt_out, true),
    COALESCE(p_consent_notification_enabled, true),
    COALESCE(p_require_sso, false),
    now()
  )
  ON CONFLICT (workspace_id) DO UPDATE SET
    allowed_share_scopes = EXCLUDED.allowed_share_scopes,
    default_share_scope = EXCLUDED.default_share_scope,
    retention_days = EXCLUDED.retention_days,
    model_training_opt_out = EXCLUDED.model_training_opt_out,
    consent_notification_enabled = EXCLUDED.consent_notification_enabled,
    require_sso = EXCLUDED.require_sso,
    updated_at = now();

  RETURN QUERY
  SELECT
    policy.workspace_id,
    policy.allowed_share_scopes,
    policy.default_share_scope,
    policy.retention_days,
    policy.model_training_opt_out,
    policy.consent_notification_enabled,
    policy.require_sso
  FROM public.workspace_policies AS policy
  WHERE policy.workspace_id = p_workspace_id;
END;
$$;

CREATE OR REPLACE FUNCTION public.set_workspace_email_auto_join(p_workspace_id uuid, p_enabled boolean)
RETURNS void
LANGUAGE plpgsql
SECURITY DEFINER
SET search_path = ''
AS $$
DECLARE
  v_domain text;
BEGIN
  PERFORM private.require_workspace_member(p_workspace_id);
  PERFORM 1 FROM public.workspaces
  WHERE id = p_workspace_id AND owner_user_id = auth.uid()
  FOR UPDATE;
  IF NOT FOUND THEN
    RAISE EXCEPTION 'only the workspace owner can configure email auto-join' USING ERRCODE = '42501';
  END IF;

  IF p_enabled IS NOT TRUE THEN
    DELETE FROM public.workspace_email_auto_join WHERE workspace_id = p_workspace_id;
    RETURN;
  END IF;

  PERFORM private.require_workspace_capability(p_workspace_id, 'team.manage_members');
  v_domain := private.email_auto_join_domain(auth.uid());
  IF v_domain IS NULL THEN
    RAISE EXCEPTION 'a verified work email is required for email auto-join' USING ERRCODE = '22023';
  END IF;
  IF EXISTS (
    SELECT 1 FROM public.workspace_verified_domains
    WHERE domain = v_domain AND workspace_id <> p_workspace_id
      AND status <> 'unverified'
  ) THEN
    RAISE EXCEPTION 'email domain is already used by another workspace' USING ERRCODE = '22023';
  END IF;

  BEGIN
    INSERT INTO public.workspace_email_auto_join (workspace_id, domain, enabled_by_user_id)
    VALUES (p_workspace_id, v_domain, auth.uid())
    ON CONFLICT (workspace_id) DO UPDATE
    SET domain = EXCLUDED.domain, enabled_by_user_id = EXCLUDED.enabled_by_user_id;
  EXCEPTION WHEN unique_violation THEN
    RAISE EXCEPTION 'email domain is already used by another workspace' USING ERRCODE = '22023';
  END;
END;
$$;

CREATE OR REPLACE FUNCTION private.auto_join_email_workspace()
RETURNS trigger
LANGUAGE plpgsql
SECURITY DEFINER
SET search_path = ''
AS $$
DECLARE
  v_domain text := private.email_auto_join_domain(NEW.id);
  v_workspace_id uuid;
BEGIN
  DELETE FROM public.workspace_email_auto_join
  WHERE enabled_by_user_id = NEW.id AND domain IS DISTINCT FROM v_domain;
  IF v_domain IS NULL THEN RETURN NEW; END IF;

  SELECT workspace_id INTO v_workspace_id
  FROM public.workspace_email_auto_join WHERE domain = v_domain;
  IF v_workspace_id IS NULL THEN RETURN NEW; END IF;

  -- Invitation acceptance and membership changes take this same lock.
  PERFORM 1 FROM public.workspaces WHERE id = v_workspace_id FOR UPDATE;
  IF NOT EXISTS (
    SELECT 1 FROM public.workspaces AS workspace
    JOIN public.workspace_email_auto_join AS joining ON joining.workspace_id = workspace.id
    WHERE workspace.id = v_workspace_id
      AND workspace.kind = 'shared' AND workspace.deleted_at IS NULL
      AND joining.domain = v_domain
      AND joining.enabled_by_user_id = workspace.owner_user_id
      AND private.email_auto_join_domain(workspace.owner_user_id) = v_domain
      AND private.workspace_has_capability(workspace.id, 'team.manage_members')
  ) OR EXISTS (
    -- A removed member must use an explicit invitation to rejoin.
    SELECT 1 FROM public.workspace_memberships
    WHERE workspace_id = v_workspace_id AND user_id = NEW.id
  ) OR EXISTS (
    SELECT 1 FROM public.workspace_verified_domains
    WHERE domain = v_domain AND workspace_id <> v_workspace_id
      AND status <> 'unverified'
  ) THEN
    RETURN NEW;
  END IF;

  INSERT INTO public.workspace_memberships (workspace_id, user_id, role)
  VALUES (v_workspace_id, NEW.id, 'member') ON CONFLICT DO NOTHING;
  UPDATE public.workspace_invitations
  SET accepted_at = now(), invitee_user_id = NEW.id, updated_at = now()
  WHERE workspace_id = v_workspace_id AND invitee_email = lower(btrim(NEW.email))
    AND accepted_at IS NULL AND revoked_at IS NULL AND expires_at > now();
  RETURN NEW;
END;
$$;

CREATE OR REPLACE FUNCTION public.scim_apply_user(
  p_token text,
  p_email text,
  p_active boolean
)
RETURNS TABLE (
  user_id uuid,
  workspace_id uuid,
  active boolean
)
LANGUAGE plpgsql
SECURITY DEFINER
SET search_path = ''
AS $$
#variable_conflict use_column
DECLARE
  v_provider public.workspace_identity_providers%ROWTYPE;
  v_user_id uuid;
  v_domain_status text;
BEGIN
  IF p_token IS NULL OR octet_length(p_token) < 32 THEN
    RAISE EXCEPTION 'invalid scim token'
      USING ERRCODE = '42501';
  END IF;

  SELECT provider.*
  INTO v_provider
  FROM public.workspace_identity_providers AS provider
  WHERE provider.scim_token_hash = extensions.digest(p_token, 'sha256');

  IF NOT FOUND OR NOT private.workspace_has_capability(
    v_provider.workspace_id,
    'enterprise.scim'
  ) THEN
    RAISE EXCEPTION 'invalid scim token'
      USING ERRCODE = '42501';
  END IF;

  SELECT users.id
  INTO v_user_id
  FROM auth.users AS users
  WHERE lower(users.email) = lower(btrim(p_email));

  SELECT claimed.status
  INTO v_domain_status
  FROM public.workspace_verified_domains AS claimed
  WHERE claimed.workspace_id = v_provider.workspace_id
    AND claimed.domain = lower(split_part(btrim(p_email), '@', 2));

  -- Users outside this workspace's directory get the same answer as unknown ones.
  IF v_user_id IS NULL OR NOT (
    COALESCE(v_domain_status = 'verified', false)
    OR EXISTS (
      SELECT 1
      FROM public.workspace_memberships AS membership
      WHERE membership.workspace_id = v_provider.workspace_id
        AND membership.user_id = v_user_id
    )
  ) THEN
    RAISE EXCEPTION 'scim user not found'
      USING ERRCODE = 'P0002';
  END IF;

  IF COALESCE(p_active, false) THEN
    INSERT INTO public.workspace_memberships (
      workspace_id,
      user_id,
      role
    ) VALUES (
      v_provider.workspace_id,
      v_user_id,
      'member'
    )
    ON CONFLICT DO NOTHING;

    UPDATE public.workspace_memberships AS membership
    SET
      deleted_at = NULL,
      updated_at = now()
    WHERE membership.workspace_id = v_provider.workspace_id
      AND membership.user_id = v_user_id
      AND membership.deleted_at IS NOT NULL;
  ELSE
    UPDATE public.workspace_memberships AS membership
    SET
      deleted_at = now(),
      updated_at = now()
    WHERE membership.workspace_id = v_provider.workspace_id
      AND membership.user_id = v_user_id
      AND membership.deleted_at IS NULL;

    -- Only accounts on the workspace's own email domain are signed out of sync.
    IF COALESCE(v_domain_status IN ('verified', 'pending_review'), false) THEN
      DELETE FROM public.sync_devices AS device
      WHERE device.user_id = v_user_id;
    END IF;
  END IF;

  RETURN QUERY
  SELECT
    v_user_id,
    v_provider.workspace_id,
    COALESCE(p_active, false);
END;
$$;

-- The token is checked before the account, so callers without a valid token
-- get the same answer for every id.
CREATE OR REPLACE FUNCTION public.scim_apply_user_id(
  p_token text,
  p_user_id uuid,
  p_active boolean
)
RETURNS TABLE (
  user_id uuid,
  workspace_id uuid,
  active boolean
)
LANGUAGE plpgsql
SECURITY DEFINER
SET search_path = ''
AS $$
DECLARE
  v_email text;
BEGIN
  SELECT users.email
  INTO v_email
  FROM auth.users AS users
  WHERE users.id = p_user_id;

  RETURN QUERY
  SELECT applied.user_id, applied.workspace_id, applied.active
  FROM public.scim_apply_user(p_token, v_email, p_active) AS applied;
END;
$$;

COMMIT;
