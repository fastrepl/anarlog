-- Workspaces that can manage members can claim and verify an email domain, so
-- email auto-join works without Enterprise. Domain capture, Require SSO and
-- SCIM keep their Enterprise checks. The auto-join setting also reports whether
-- the owner's email domain is verified for the workspace.

BEGIN;

SET LOCAL lock_timeout = '30s';

CREATE OR REPLACE FUNCTION public.claim_workspace_domain(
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
    'team.manage_members'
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

DROP FUNCTION public.get_workspace_email_auto_join(uuid);

CREATE FUNCTION public.get_workspace_email_auto_join(p_workspace_id uuid)
RETURNS TABLE (domain text, enabled boolean, verified boolean)
LANGUAGE plpgsql
STABLE
SECURITY DEFINER
SET search_path = ''
AS $$
DECLARE
  v_domain text;
BEGIN
  PERFORM private.require_workspace_member(p_workspace_id);
  IF NOT EXISTS (
    SELECT 1 FROM public.workspaces
    WHERE id = p_workspace_id AND owner_user_id = auth.uid()
  ) THEN
    RAISE EXCEPTION 'only the workspace owner can configure email auto-join' USING ERRCODE = '42501';
  END IF;

  v_domain := private.email_auto_join_domain(auth.uid());

  RETURN QUERY SELECT
    v_domain,
    EXISTS (
      SELECT 1 FROM public.workspace_email_auto_join AS joining
      WHERE joining.workspace_id = p_workspace_id
    ),
    EXISTS (
      SELECT 1 FROM public.workspace_verified_domains AS claimed
      WHERE claimed.workspace_id = p_workspace_id
        AND claimed.domain = v_domain
        AND claimed.status = 'verified'
    );
END;
$$;

REVOKE ALL ON FUNCTION public.get_workspace_email_auto_join(uuid) FROM PUBLIC, anon, authenticated;
GRANT EXECUTE ON FUNCTION public.get_workspace_email_auto_join(uuid) TO authenticated;

COMMIT;
