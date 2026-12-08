// Binds the signed-in account id, or null when no account is signed in.
export const ACCOUNT_SCOPE_CTE = "account_scope(user_id) AS (SELECT ?)";

// Notes another account created or synced on this device stay hidden until it
// signs in again. Notes never tied to an account stay visible to every account.
export function visibleToAccount(session: string): string {
  return `(
  (SELECT user_id FROM account_scope) IS NULL
  OR ${session}.owner_user_id IN ('', '00000000-0000-0000-0000-000000000000', (SELECT user_id FROM account_scope))
  OR ${session}.workspace_id = (SELECT user_id FROM account_scope)
  OR ${session}.workspace_id IN (
    SELECT library_workspace_id FROM local_library_connections
    WHERE account_user_id = (SELECT user_id FROM account_scope)
  )
  OR ${session}.owner_user_id = (
    SELECT json_extract(value_json, '$.workspace_id') FROM app_settings
    WHERE id = 'cloudsync_workspace_binding'
      AND COALESCE(json_extract(value_json, '$.account_user_id'), (SELECT user_id FROM account_scope))
        = (SELECT user_id FROM account_scope)
  )
)`;
}
