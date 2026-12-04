BEGIN;

SET LOCAL lock_timeout = '30s';

-- Of the given addresses, returns those a share manager can email a meeting
-- recap to without inviting them first: people with a grant or a pending
-- invitation, the share's managers, and, when the caller belongs to the
-- workspace the note is shared with, that workspace's members.
CREATE OR REPLACE FUNCTION private.list_session_share_recap_recipients(
  p_share_id uuid,
  p_emails text[]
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
  IF COALESCE(cardinality(p_emails), 0) NOT BETWEEN 1 AND 20 THEN
    RAISE EXCEPTION 'provide between 1 and 20 recipients'
      USING ERRCODE = '22023';
  END IF;

  IF NOT private.is_session_share_manager(p_share_id, v_actor_id) THEN
    RAISE EXCEPTION 'session access operation not permitted'
      USING ERRCODE = '42501';
  END IF;

  RETURN QUERY
  SELECT DISTINCT candidate.email
  FROM (
    SELECT lower(btrim(requested.email)) AS email
    FROM unnest(p_emails) AS requested (email)
  ) AS candidate
  JOIN public.session_shares AS share
    ON share.id = p_share_id
    AND share.deleted_at IS NULL
  WHERE EXISTS (
    SELECT 1
    FROM public.session_access_grants AS access_grant
    JOIN auth.users AS grantee
      ON grantee.id = access_grant.grantee_user_id
    WHERE access_grant.share_id = share.id
      AND access_grant.revoked_at IS NULL
      AND lower(btrim(grantee.email)) = candidate.email
  )
  OR EXISTS (
    SELECT 1
    FROM public.session_access_invitations AS invitation
    WHERE invitation.share_id = share.id
      AND invitation.invitee_email = candidate.email
      AND invitation.accepted_at IS NULL
      AND invitation.revoked_at IS NULL
      AND invitation.expires_at > now()
  )
  OR EXISTS (
    SELECT 1
    FROM public.workspace_memberships AS membership
    JOIN public.workspaces AS workspace
      ON workspace.id = membership.workspace_id
    JOIN auth.users AS member
      ON member.id = membership.user_id
    WHERE workspace.deleted_at IS NULL
      AND membership.deleted_at IS NULL
      AND member.email_confirmed_at IS NOT NULL
      AND COALESCE(member.is_anonymous, false) = false
      AND lower(btrim(member.email)) = candidate.email
      AND (
        (
          membership.workspace_id = share.workspace_id
          AND (
            membership.role IN ('owner', 'admin')
            OR membership.user_id = share.created_by_user_id
          )
        )
        OR (
          membership.workspace_id = share.general_workspace_id
          AND EXISTS (
            SELECT 1
            FROM public.workspace_memberships AS actor_membership
            WHERE actor_membership.workspace_id = share.general_workspace_id
              AND actor_membership.user_id = v_actor_id
              AND actor_membership.deleted_at IS NULL
          )
        )
      )
  );
END;
$$;

CREATE OR REPLACE FUNCTION public.list_session_share_recap_recipients(
  p_share_id uuid,
  p_emails text[]
)
RETURNS TABLE (email text)
LANGUAGE sql
STABLE
SECURITY INVOKER
SET search_path = ''
AS $$
  SELECT *
  FROM private.list_session_share_recap_recipients(p_share_id, p_emails);
$$;

REVOKE ALL ON FUNCTION private.list_session_share_recap_recipients(uuid, text[])
  FROM PUBLIC, anon, authenticated;
REVOKE ALL ON FUNCTION public.list_session_share_recap_recipients(uuid, text[])
  FROM PUBLIC, anon, authenticated;
GRANT EXECUTE ON FUNCTION private.list_session_share_recap_recipients(uuid, text[])
  TO authenticated;
GRANT EXECUTE ON FUNCTION public.list_session_share_recap_recipients(uuid, text[])
  TO authenticated;

COMMIT;
