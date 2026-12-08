-- Email auto-join adds members only on a domain the workspace has verified with
-- a DNS TXT record. An auto-join setting on a domain that is not verified stays
-- in place but adds nobody until the domain is verified. Verified-domain
-- enrollment and SCIM act only on accounts with a confirmed email that are not
-- anonymous.

BEGIN;

SET LOCAL lock_timeout = '30s';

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
  IF NOT EXISTS (
    SELECT 1 FROM public.workspace_verified_domains
    WHERE domain = v_domain AND workspace_id = p_workspace_id
      AND status = 'verified'
  ) THEN
    RAISE EXCEPTION 'verify the email domain before enabling email auto-join' USING ERRCODE = '22023';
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
    JOIN public.workspace_verified_domains AS claimed
      ON claimed.workspace_id = workspace.id AND claimed.domain = joining.domain
    WHERE workspace.id = v_workspace_id
      AND workspace.kind = 'shared' AND workspace.deleted_at IS NULL
      AND joining.domain = v_domain
      AND joining.enabled_by_user_id = workspace.owner_user_id
      AND claimed.status = 'verified'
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
  IF v_email IS NULL OR position('@' in v_email) = 0
    OR NEW.email_confirmed_at IS NULL
    OR COALESCE(NEW.is_anonymous, false)
  THEN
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

  -- Email auto-join, which runs after this trigger, skips existing members.
  IF FOUND THEN
    UPDATE public.workspace_invitations
    SET accepted_at = now(), invitee_user_id = NEW.id, updated_at = now()
    WHERE workspace_id = v_workspace_id AND invitee_email = lower(btrim(NEW.email))
      AND accepted_at IS NULL AND revoked_at IS NULL AND expires_at > now();
  END IF;

  RETURN NEW;
END;
$$;

-- Sign-ups are captured when their email is confirmed, not when the account is created.
DROP TRIGGER IF EXISTS on_auth_user_domain_capture ON auth.users;
CREATE TRIGGER on_auth_user_domain_capture
  AFTER INSERT OR UPDATE OF email, email_confirmed_at, is_anonymous ON auth.users
  FOR EACH ROW
  EXECUTE FUNCTION private.capture_user_into_verified_domain_workspace();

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
  WHERE lower(users.email) = lower(btrim(p_email))
    AND users.email_confirmed_at IS NOT NULL
    AND NOT COALESCE(users.is_anonymous, false);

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

COMMIT;
