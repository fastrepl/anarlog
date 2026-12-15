-- Email auto-join adds people on every email domain the workspace has verified
-- with a DNS TXT record, not only on the primary owner's email domain. The TXT
-- record proves the team owns a domain, so the owner's own mailbox no longer
-- has to be on it: auto-join stays on when the owner changes email, and the
-- owner can turn it on before any domain is verified. Nobody joins until one is.
-- Workspace managers can list and remove their domain claims.

BEGIN;

SET LOCAL lock_timeout = '30s';

-- The setting is now one on/off row per workspace; the domains come from
-- workspace_verified_domains, where only one workspace can hold a verified claim.
ALTER TABLE public.workspace_email_auto_join DROP COLUMN domain;

CREATE OR REPLACE FUNCTION public.set_workspace_email_auto_join(p_workspace_id uuid, p_enabled boolean)
RETURNS void
LANGUAGE plpgsql
SECURITY DEFINER
SET search_path = ''
AS $$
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
  INSERT INTO public.workspace_email_auto_join (workspace_id, enabled_by_user_id)
  VALUES (p_workspace_id, auth.uid())
  ON CONFLICT (workspace_id) DO UPDATE
  SET enabled_by_user_id = EXCLUDED.enabled_by_user_id;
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
  IF v_domain IS NULL THEN RETURN NEW; END IF;

  SELECT claimed.workspace_id INTO v_workspace_id
  FROM public.workspace_verified_domains AS claimed
  JOIN public.workspace_email_auto_join AS joining ON joining.workspace_id = claimed.workspace_id
  WHERE claimed.domain = v_domain AND claimed.status = 'verified';
  IF v_workspace_id IS NULL THEN RETURN NEW; END IF;

  -- Invitation acceptance and membership changes take this same lock.
  PERFORM 1 FROM public.workspaces WHERE id = v_workspace_id FOR UPDATE;
  IF NOT EXISTS (
    SELECT 1 FROM public.workspaces AS workspace
    JOIN public.workspace_email_auto_join AS joining ON joining.workspace_id = workspace.id
    JOIN public.workspace_verified_domains AS claimed ON claimed.workspace_id = workspace.id
    WHERE workspace.id = v_workspace_id
      AND workspace.kind = 'shared' AND workspace.deleted_at IS NULL
      AND joining.enabled_by_user_id = workspace.owner_user_id
      AND claimed.domain = v_domain
      AND claimed.status = 'verified'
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

CREATE FUNCTION public.list_workspace_domains(p_workspace_id uuid)
RETURNS TABLE (domain text, status text)
LANGUAGE plpgsql
STABLE
SECURITY DEFINER
SET search_path = ''
AS $$
#variable_conflict use_column
BEGIN
  PERFORM private.require_workspace_manager(p_workspace_id);
  PERFORM private.require_workspace_capability(
    p_workspace_id,
    'team.manage_members'
  );

  RETURN QUERY
  SELECT claimed.domain, claimed.status
  FROM public.workspace_verified_domains AS claimed
  WHERE claimed.workspace_id = p_workspace_id
  ORDER BY claimed.claimed_at, claimed.domain;
END;
$$;

REVOKE ALL ON FUNCTION public.list_workspace_domains(uuid)
  FROM PUBLIC, anon, authenticated;
GRANT EXECUTE ON FUNCTION public.list_workspace_domains(uuid)
  TO authenticated;

CREATE FUNCTION public.remove_workspace_domain(
  p_workspace_id uuid,
  p_domain text
)
RETURNS void
LANGUAGE plpgsql
SECURITY DEFINER
SET search_path = ''
AS $$
DECLARE
  v_domain text := lower(btrim(p_domain));
BEGIN
  PERFORM private.require_workspace_manager(p_workspace_id);
  PERFORM private.require_workspace_capability(
    p_workspace_id,
    'team.manage_members'
  );

  -- Waits for a verification of the same domain, so the guard sees its result.
  PERFORM pg_advisory_xact_lock(
    hashtextextended('workspace_verified_domains:' || v_domain, 0)
  );

  -- Removing a claim that Require SSO relies on would quietly stop enforcing it.
  IF EXISTS (
    SELECT 1
    FROM public.workspace_verified_domains AS claimed
    JOIN public.workspace_policies AS policy
      ON policy.workspace_id = claimed.workspace_id
    WHERE claimed.workspace_id = p_workspace_id
      AND claimed.domain = v_domain
      AND claimed.status <> 'unverified'
      AND policy.require_sso
  ) THEN
    RAISE EXCEPTION 'turn off Require SSO before removing a verified email domain'
      USING ERRCODE = '22023';
  END IF;

  DELETE FROM public.workspace_verified_domains AS claimed
  WHERE claimed.workspace_id = p_workspace_id
    AND claimed.domain = v_domain;
END;
$$;

REVOKE ALL ON FUNCTION public.remove_workspace_domain(uuid, text)
  FROM PUBLIC, anon, authenticated;
GRANT EXECUTE ON FUNCTION public.remove_workspace_domain(uuid, text)
  TO authenticated;

COMMIT;
