BEGIN;

SET LOCAL lock_timeout = '30s';

-- Addresses a share manager can email a meeting recap to without inviting
-- them first: people with a grant or a pending invitation, the share's
-- managers, and members of the workspace the note is shared with.
CREATE OR REPLACE FUNCTION private.list_session_share_recap_recipients(
  p_share_id uuid
)
RETURNS TABLE (email text)
LANGUAGE plpgsql
STABLE
SECURITY DEFINER
SET search_path = ''
AS $$
DECLARE
  v_actor_id uuid := private.require_permanent_user();
BEGIN
  IF NOT private.is_session_share_manager(p_share_id, v_actor_id) THEN
    RAISE EXCEPTION 'session access operation not permitted'
      USING ERRCODE = '42501';
  END IF;

  RETURN QUERY
  SELECT DISTINCT recipient.email
  FROM (
    SELECT lower(btrim(grantee.email)) AS email
    FROM public.session_access_grants AS access_grant
    JOIN auth.users AS grantee
      ON grantee.id = access_grant.grantee_user_id
    WHERE access_grant.share_id = p_share_id
      AND access_grant.revoked_at IS NULL

    UNION ALL

    SELECT invitation.invitee_email
    FROM public.session_access_invitations AS invitation
    WHERE invitation.share_id = p_share_id
      AND invitation.accepted_at IS NULL
      AND invitation.revoked_at IS NULL
      AND invitation.expires_at > now()

    UNION ALL

    SELECT lower(btrim(member.email))
    FROM public.session_shares AS share
    JOIN public.workspace_memberships AS membership
      ON membership.workspace_id = share.workspace_id
      OR membership.workspace_id = share.general_workspace_id
    JOIN public.workspaces AS workspace
      ON workspace.id = membership.workspace_id
    JOIN auth.users AS member
      ON member.id = membership.user_id
    WHERE share.id = p_share_id
      AND share.deleted_at IS NULL
      AND workspace.deleted_at IS NULL
      AND membership.deleted_at IS NULL
      AND member.email_confirmed_at IS NOT NULL
      AND COALESCE(member.is_anonymous, false) = false
      AND (
        membership.workspace_id = share.general_workspace_id
        OR membership.role IN ('owner', 'admin')
        OR membership.user_id = share.created_by_user_id
      )
  ) AS recipient
  WHERE recipient.email IS NOT NULL;
END;
$$;

CREATE OR REPLACE FUNCTION public.list_session_share_recap_recipients(
  p_share_id uuid
)
RETURNS TABLE (email text)
LANGUAGE sql
STABLE
SECURITY INVOKER
SET search_path = ''
AS $$
  SELECT *
  FROM private.list_session_share_recap_recipients(p_share_id);
$$;

REVOKE ALL ON FUNCTION private.list_session_share_recap_recipients(uuid)
  FROM PUBLIC, anon, authenticated;
REVOKE ALL ON FUNCTION public.list_session_share_recap_recipients(uuid)
  FROM PUBLIC, anon, authenticated;
GRANT EXECUTE ON FUNCTION private.list_session_share_recap_recipients(uuid)
  TO authenticated;
GRANT EXECUTE ON FUNCTION public.list_session_share_recap_recipients(uuid)
  TO authenticated;

COMMIT;
