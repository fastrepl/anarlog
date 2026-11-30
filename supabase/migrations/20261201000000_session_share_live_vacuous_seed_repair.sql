BEGIN;

SET LOCAL lock_timeout = '30s';

-- Treat legacy vacuous empty Yjs updates (`0000`) and empty compacted states
-- as unseeded under the per-share append lock so the first real seed from the
-- saved snapshot succeeds atomically while concurrent seeds still see
-- `not_empty`. Sequence numbers continue monotonically past any vacuous rows so
-- peers already holding a poll cursor never miss the seed.
CREATE OR REPLACE FUNCTION private.append_session_share_live_update(
  p_share_id uuid,
  p_actor_user_id uuid,
  p_update_hex text,
  p_require_empty boolean
)
RETURNS TABLE (
  outcome text,
  seq bigint
)
LANGUAGE plpgsql
SECURITY DEFINER
SET search_path = ''
AS $$
DECLARE
  v_update bytea;
  v_max_update_seq bigint;
  v_compacted_seq bigint;
  v_seq bigint;
BEGIN
  IF p_share_id IS NULL
    OR p_actor_user_id IS NULL
    OR p_update_hex IS NULL
    OR p_update_hex !~ '^[0-9a-fA-F]+$'
    OR length(p_update_hex) % 2 <> 0
    OR length(p_update_hex) > 2 * 1048576
    OR p_require_empty IS NULL
  THEN
    RAISE EXCEPTION 'invalid live document update'
      USING ERRCODE = '22023';
  END IF;

  PERFORM 1
  FROM private.resolve_session_share_live_access(p_share_id, p_actor_user_id)
    AS access
  WHERE access.capability = 'editor';

  IF NOT FOUND THEN
    RAISE EXCEPTION 'live document edit not permitted'
      USING ERRCODE = '42501';
  END IF;

  v_update := decode(p_update_hex, 'hex');

  PERFORM pg_advisory_xact_lock(hashtext('session_share_live:' || p_share_id::text));

  IF p_require_empty AND (
    EXISTS (
      SELECT 1
      FROM public.session_share_live_documents AS document
      WHERE document.share_id = p_share_id
        AND octet_length(document.state) > 0
        AND document.state <> decode('0000', 'hex')
    )
    OR EXISTS (
      SELECT 1
      FROM public.session_share_live_updates AS live_update
      WHERE live_update.share_id = p_share_id
        AND live_update.update <> decode('0000', 'hex')
    )
  ) THEN
    RETURN QUERY SELECT 'not_empty'::text, NULL::bigint;
    RETURN;
  END IF;

  SELECT COALESCE(max(live_update.seq), 0)
  INTO v_max_update_seq
  FROM public.session_share_live_updates AS live_update
  WHERE live_update.share_id = p_share_id;

  SELECT document.compacted_through_seq
  INTO v_compacted_seq
  FROM public.session_share_live_documents AS document
  WHERE document.share_id = p_share_id;

  v_seq := GREATEST(v_max_update_seq, COALESCE(v_compacted_seq, 0)) + 1;

  INSERT INTO public.session_share_live_updates (
    share_id,
    seq,
    update,
    actor_user_id
  ) VALUES (
    p_share_id,
    v_seq,
    v_update,
    p_actor_user_id
  );

  RETURN QUERY SELECT 'appended'::text, v_seq;
END;
$$;

COMMIT;
