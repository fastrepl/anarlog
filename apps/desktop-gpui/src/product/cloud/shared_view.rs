use std::collections::HashSet;

use anlg_attachment_sync_core::{TransferPaths, valid_sha256};
use desktop_runtime::{CancellationToken, Result, ServiceError, SessionId};
use reqwest::Method;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{Row as _, SqlitePool};
use uuid::Uuid;

use super::{
    CloudServices,
    attachments::{default_transfer_paths, link_cancel_tokens},
    auth::SecureAuthProvider,
    shared_attachments::purge_foreign_viewer_caches,
    sharing::validate_document,
    transport::{Transport, failure, text as json_text, uuid},
};

const MAX_SHARED_ATTACHMENTS: usize = 64;
const MAX_SHARED_TITLE_BYTES: usize = 4096;
const MAX_SHARED_BODY_BYTES: usize = 2 * 1024 * 1024;
const MAX_SHARED_ATTACHMENT_BYTES: u64 = anlg_e2ee::ATTACHMENT_BLOB_MAX_PLAINTEXT_BYTES;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SharedNoteAttachment {
    pub id: String,
    pub filename: String,
    pub content_type: String,
    pub size_bytes: u64,
    pub sha256: String,
}

#[derive(Clone, Debug)]
pub struct SharedSnapshot {
    pub share_id: String,
    pub title: String,
    pub body: Value,
    pub content_revision: u64,
    pub attachments: Vec<SharedNoteAttachment>,
    pub lease_id: String,
    pub lease_expires_at: Option<String>,
    pub published_at: Option<String>,
}

struct WebEditBase {
    content_revision: i64,
    title: String,
    body_json: String,
}

impl CloudServices {
    pub async fn refresh_shared(&self, share: String, cancel: CancellationToken) -> Result<()> {
        uuid(&share)?;
        let account = self
            .identity()
            .account_id
            .ok_or_else(|| failure("Sign in to open this shared note"))?;
        let this = self.clone();
        this.runtime
            .clone()
            .service(move |services| async move {
                let (cancel, _shutdown_bridge) =
                    link_cancel_tokens(&services.shutdown_requested, &cancel);
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => Err(ServiceError::Cancelled),
                    result = async {
                        let _share_guard = this
                            .core
                            .share_reconciliation
                            .lock(&account, &share)
                            .await;
                        let lease = this.core.auth.lease(&account, false).await?;
                        let response = this.core.rpc(&lease, "read_my_session_share_snapshot_v2", json!({"p_share_id": share})).await?;
                        let rows = response.as_array().ok_or_else(|| failure("Invalid shared-note snapshot"))?;
                        match rows.as_slice() {
                            [] => {
                                remove_cached_share(services.db.pool(), &account, &share, None).await?;
                                Ok(())
                            }
                            [row] if row["share_id"] == share.as_str() => {
                                cache_snapshot_with_source(
                                    services.db.pool(),
                                    &account,
                                    row,
                                    SnapshotSource::LockedByIdRead,
                                )
                                .await
                                .map(|_| ())
                            }
                            _ => Err(failure("Invalid shared-note snapshot")),
                        }
                    } => result,
                }
            })?
            .receive()
            .await
    }

    pub async fn reconcile_shared(&self, cancel: CancellationToken) -> Result<()> {
        let paths = default_transfer_paths(&self.core.vault);
        self.reconcile_shared_with_paths(paths, cancel).await
    }

    pub async fn reconcile_shared_with_paths(
        &self,
        paths: TransferPaths,
        cancel: CancellationToken,
    ) -> Result<()> {
        const PAGE: usize = 8;
        const MAX_BYTES: usize = 64 * 1024 * 1024;
        let account = self
            .identity()
            .account_id
            .ok_or_else(|| failure("Sign in to sync shared notes"))?;
        let this = self.clone();
        this.runtime
            .clone()
            .service(move |services| async move {
                let (cancel, _shutdown_bridge) =
                    link_cancel_tokens(&services.shutdown_requested, &cancel);
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => Err(ServiceError::Cancelled),
                    result = async {
                        let invalid = || failure("Invalid shared-note snapshot list");
                        let unwritable = |_| failure("Cannot update the shared-note cache");
                        let pool = services.db.pool();
                        let cached: Vec<(String, String)> = sqlx::query_as("SELECT share_id, cached_at FROM shared_session_cache WHERE viewer_user_id = ?")
                            .bind(&*account).fetch_all(pool).await.map_err(unwritable)?;
                        let lease = this.core.auth.lease(&account, false).await?;
                        let (mut rows, mut bytes, mut after) = (Vec::new(), 0, None::<String>);
                        loop {
                            let body = json!({"p_after_share_id": after, "p_limit": PAGE});
                            let page = this.core.rpc_page(&lease, "list_my_session_share_snapshot_page_v2", &body, None, Transport::checked).await?;
                            let page = page.as_array().filter(|page| page.len() <= PAGE).ok_or_else(invalid)?;
                            bytes += serde_json::to_vec(page).map_err(|_| invalid())?.len();
                            if bytes > MAX_BYTES {
                                return Err(failure("The shared-note list is too large"));
                            }
                            rows.extend(page.iter().cloned());
                            if page.len() < PAGE {
                                break;
                            }
                            let cursor = page.last().and_then(|row| row["share_id"].as_str())
                                .filter(|id| after.as_deref().is_none_or(|after| *id > after))
                                .ok_or_else(invalid)?;
                            after = Some(cursor.to_owned());
                        }
                        let shares = rows.iter().map(|row| row["share_id"].as_str()).collect::<Option<Vec<_>>>().ok_or_else(invalid)?;
                        for (share, cached_at) in cached.iter().filter(|(share, _)| !shares.contains(&share.as_str())) {
                            let _share_guard = this
                                .core
                                .share_reconciliation
                                .lock(&account, share)
                                .await;
                            remove_cached_share(pool, &account, share, Some(cached_at)).await?;
                        }
                        for (row, share_id) in rows.iter().zip(shares.iter()) {
                            let _share_guard = this
                                .core
                                .share_reconciliation
                                .lock(&account, share_id)
                                .await;
                            if cache_snapshot_with_source(
                                pool,
                                &account,
                                row,
                                SnapshotSource::List,
                            )
                            .await?
                                == CacheSnapshotOutcome::VerifyLegacyWebEditBase
                            {
                                let response = this
                                    .core
                                    .rpc(
                                        &lease,
                                        "read_my_session_share_snapshot_v2",
                                        json!({"p_share_id": share_id}),
                                    )
                                    .await?;
                                let fresh_rows = response
                                    .as_array()
                                    .ok_or_else(|| failure("Invalid shared-note snapshot"))?;
                                match fresh_rows.as_slice() {
                                    [] => {
                                        remove_cached_share(pool, &account, share_id, None).await?;
                                    }
                                    [fresh_row] if fresh_row["share_id"] == *share_id => {
                                        cache_snapshot_with_source(
                                            pool,
                                            &account,
                                            fresh_row,
                                            SnapshotSource::LockedByIdRead,
                                        )
                                        .await?;
                                    }
                                    _ => return Err(failure("Invalid shared-note snapshot")),
                                }
                            }
                        }
                        evict_orphaned_attachment_cache(pool, &account).await?;
                        purge_foreign_viewer_caches(
                            pool,
                            &this.core.download_control,
                            &paths,
                            &account,
                            &cancel,
                        )
                        .await?;
                        Ok(())
                    } => result,
                }
            })?
            .receive()
            .await
    }

    pub async fn claim_preview(
        &self,
        request: String,
        cancel: CancellationToken,
    ) -> Result<SharedSnapshot> {
        if cancel.is_cancelled() {
            return Err(ServiceError::Cancelled);
        }
        uuid(&request)?;
        let lease_id = Uuid::new_v4().to_string();
        let this = self.clone();
        this.runtime
            .clone()
            .service(move |_| async move {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => Err(ServiceError::Cancelled),
                    result = async {
                        let url = this.core.auth.transport.config.api.join("/shared-notes/handoffs/claim")
                            .map_err(|_| failure("Invalid shared-note endpoint"))?;
                        let value = Transport::checked(this.core.auth.transport.send(Method::POST, url, None,
                            Some(&json!({"requestId": request, "leaseId": lease_id})), &[]).await?)?;
                        let share_id = value["shareId"]
                            .as_str()
                            .ok_or_else(|| failure("Shared-note id is missing"))?;
                        uuid(share_id)?;
                        let body = document(value.get("body").ok_or_else(|| failure("Shared-note body is missing"))?)?;
                        let title = value["title"]
                            .as_str()
                            .ok_or_else(|| failure("Shared-note title is missing"))?
                            .to_owned();
                        let attachments = match value.get("attachments") {
                            Some(raw) => parse_attachments(raw)?,
                            None => Vec::new(),
                        };
                        let lease_expires_at = match value.get("leaseExpiresAt") {
                            None | Some(Value::Null) => None,
                            Some(Value::String(ts))
                                if chrono::DateTime::parse_from_rfc3339(ts).is_ok() =>
                            {
                                Some(ts.clone())
                            }
                            _ => return Err(failure("Invalid shared-note lease expiry")),
                        };
                        let published_at = value
                            .get("publishedAt")
                            .and_then(Value::as_str)
                            .map(str::to_owned);
                        Ok(SharedSnapshot {
                            share_id: share_id.to_owned(),
                            title,
                            body,
                            content_revision: value["contentRevision"].as_u64().unwrap_or(1),
                            attachments,
                            lease_id,
                            lease_expires_at,
                            published_at,
                        })
                    } => result,
                }
            })?
            .receive()
            .await
    }
}

pub(crate) fn parse_attachments(value: &Value) -> Result<Vec<SharedNoteAttachment>> {
    let owned;
    let array = match value {
        Value::Array(items) => items,
        Value::String(raw) => {
            owned = serde_json::from_str::<Value>(raw)
                .map_err(|_| failure("Invalid shared-note attachments"))?;
            owned
                .as_array()
                .ok_or_else(|| failure("Invalid shared-note attachments"))?
        }
        Value::Null => return Ok(Vec::new()),
        _ => return Err(failure("Invalid shared-note attachments")),
    };
    if array.len() > MAX_SHARED_ATTACHMENTS {
        return Err(failure("Too many shared-note attachments"));
    }
    let mut seen = HashSet::with_capacity(array.len());
    let mut attachments = Vec::with_capacity(array.len());
    for entry in array {
        let attachment: SharedNoteAttachment = serde_json::from_value(entry.clone())
            .map_err(|_| failure("Invalid shared-note attachment"))?;
        validate_shared_attachment(&attachment)?;
        if !seen.insert(attachment.id.clone()) {
            return Err(failure("Duplicate shared-note attachment"));
        }
        attachments.push(attachment);
    }
    Ok(attachments)
}

pub(crate) fn validate_shared_attachment(attachment: &SharedNoteAttachment) -> Result<()> {
    let parsed_id = Uuid::parse_str(&attachment.id)
        .map_err(|_| failure("Invalid shared-note attachment id"))?;
    if parsed_id.to_string() != attachment.id
        || parsed_id.get_version() != Some(uuid::Version::Random)
    {
        return Err(failure("Invalid shared-note attachment id"));
    }
    if attachment.filename.is_empty()
        || attachment.filename.len() > 1024
        || attachment.filename.trim() != attachment.filename
        || attachment.content_type.is_empty()
        || attachment.content_type.len() > 512
        || attachment.content_type.trim() != attachment.content_type
        || attachment.size_bytes > MAX_SHARED_ATTACHMENT_BYTES
        || !valid_sha256(&attachment.sha256)
    {
        return Err(failure("Invalid shared-note attachment"));
    }
    Ok(())
}

fn document(value: &Value) -> Result<Value> {
    let body = match value.as_str() {
        Some(text) => {
            serde_json::from_str(text).map_err(|_| failure("Invalid shared-note document"))?
        }
        None => value.clone(),
    };
    validate_document(&body)?;
    if body.to_string().len() > MAX_SHARED_BODY_BYTES {
        return Err(failure("Shared-note document exceeds size limit"));
    }
    Ok(body)
}

fn parse_web_edit_base(
    row: &Value,
    content_revision: i64,
    manage_access: bool,
) -> Result<Option<WebEditBase>> {
    let revision = row
        .get("web_edit_base_content_revision")
        .filter(|v| !v.is_null());
    let title = row.get("web_edit_base_title").filter(|v| !v.is_null());
    let body = row.get("web_edit_base_body_json").filter(|v| !v.is_null());
    match (revision, title, body) {
        (None, None, None) => Ok(None),
        (Some(rev_val), Some(title_val), Some(body_val)) => {
            let base_revision = rev_val
                .as_i64()
                .filter(|rev| manage_access && *rev >= 1 && *rev < content_revision)
                .ok_or_else(|| failure("Invalid shared-note web edit base"))?;
            let base_title = title_val
                .as_str()
                .map(str::trim)
                .filter(|t| t.len() <= MAX_SHARED_TITLE_BYTES)
                .ok_or_else(|| failure("Invalid shared-note web edit base"))?
                .to_owned();
            let base_body = document(body_val)?;
            Ok(Some(WebEditBase {
                content_revision: base_revision,
                title: base_title,
                body_json: base_body.to_string(),
            }))
        }
        _ => Err(failure("Invalid shared-note web edit base")),
    }
}

const PROVISIONAL_WEB_EDIT_BASE_PREFIX: &str = "gpui.share_cache.provisional_web_edit_base.";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct WebEditBaseMarker {
    #[serde(default)]
    provisional_revision: Option<i64>,
    #[serde(default)]
    confirmed_cleared_through: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CachedWebEditBase {
    Absent,
    Provisional,
    Confirmed,
    ConfirmedCleared,
}

impl WebEditBaseMarker {
    fn base_at(self, rev: i64, has_base: bool, clean_ack: Option<i64>) -> CachedWebEditBase {
        let confirmed_cleared =
            self.confirmed_cleared_through >= rev || clean_ack.is_some_and(|ack| ack >= rev);
        if self.provisional_revision == Some(rev) && !confirmed_cleared {
            CachedWebEditBase::Provisional
        } else if has_base {
            CachedWebEditBase::Confirmed
        } else if confirmed_cleared {
            CachedWebEditBase::ConfirmedCleared
        } else {
            CachedWebEditBase::Absent
        }
    }
}

fn provisional_web_edit_base_key(account: &str, share_id: &str) -> String {
    format!("{PROVISIONAL_WEB_EDIT_BASE_PREFIX}{account}.{share_id}")
}

async fn read_web_edit_base_marker_tx(
    conn: &mut sqlx::SqliteConnection,
    account: &str,
    share_id: &str,
) -> std::result::Result<WebEditBaseMarker, sqlx::Error> {
    let raw: Option<String> =
        sqlx::query_scalar("SELECT value_json FROM app_settings WHERE id = ?")
            .bind(provisional_web_edit_base_key(account, share_id))
            .fetch_optional(&mut *conn)
            .await?;
    Ok(raw
        .as_deref()
        .map(str::trim)
        .and_then(|value| {
            serde_json::from_str::<WebEditBaseMarker>(value)
                .ok()
                .or_else(|| {
                    value.parse::<i64>().ok().map(|rev| WebEditBaseMarker {
                        provisional_revision: Some(rev),
                        confirmed_cleared_through: 0,
                    })
                })
        })
        .unwrap_or_default())
}

async fn write_web_edit_base_marker_tx(
    conn: &mut sqlx::SqliteConnection,
    account: &str,
    share_id: &str,
    marker: WebEditBaseMarker,
) -> std::result::Result<(), sqlx::Error> {
    if marker.provisional_revision.is_none() && marker.confirmed_cleared_through <= 0 {
        return clear_provisional_web_edit_base_tx(conn, account, share_id).await;
    }
    let encoded = serde_json::to_string(&marker).unwrap_or_else(|_| "{}".to_owned());
    sqlx::query(
        "INSERT INTO app_settings (id, value_json, updated_at)
         VALUES (?, ?, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
         ON CONFLICT(id) DO UPDATE SET
           value_json = excluded.value_json,
           updated_at = excluded.updated_at",
    )
    .bind(provisional_web_edit_base_key(account, share_id))
    .bind(encoded)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

pub(super) async fn mark_provisional_web_edit_base_tx(
    conn: &mut sqlx::SqliteConnection,
    account: &str,
    share_id: &str,
    content_revision: i64,
) -> std::result::Result<(), sqlx::Error> {
    let mut marker = read_web_edit_base_marker_tx(conn, account, share_id).await?;
    marker.provisional_revision = Some(content_revision);
    write_web_edit_base_marker_tx(conn, account, share_id, marker).await
}

async fn clear_provisional_revision_only_tx(
    conn: &mut sqlx::SqliteConnection,
    account: &str,
    share_id: &str,
) -> std::result::Result<(), sqlx::Error> {
    let mut marker = read_web_edit_base_marker_tx(conn, account, share_id).await?;
    if marker.provisional_revision.take().is_some() {
        write_web_edit_base_marker_tx(conn, account, share_id, marker).await?;
    }
    Ok(())
}

pub(super) async fn clear_provisional_web_edit_base_tx(
    conn: &mut sqlx::SqliteConnection,
    account: &str,
    share_id: &str,
) -> std::result::Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM app_settings WHERE id = ?")
        .bind(provisional_web_edit_base_key(account, share_id))
        .execute(&mut *conn)
        .await?;
    Ok(())
}

pub(super) async fn clear_provisional_web_edit_base_up_to_tx(
    conn: &mut sqlx::SqliteConnection,
    account: &str,
    share_id: &str,
    content_revision: i64,
) -> std::result::Result<(), sqlx::Error> {
    let mut marker = read_web_edit_base_marker_tx(conn, account, share_id).await?;
    if marker
        .provisional_revision
        .is_some_and(|provisional_rev| provisional_rev <= content_revision)
    {
        marker.provisional_revision = None;
    }
    marker.confirmed_cleared_through = marker.confirmed_cleared_through.max(content_revision);
    write_web_edit_base_marker_tx(conn, account, share_id, marker).await
}

pub(super) async fn clear_provisional_web_edit_bases_for_viewer_tx(
    conn: &mut sqlx::SqliteConnection,
    viewer: &str,
) -> std::result::Result<(), sqlx::Error> {
    let prefix = format!("{PROVISIONAL_WEB_EDIT_BASE_PREFIX}{viewer}.");
    sqlx::query("DELETE FROM app_settings WHERE substr(id, 1, length(?)) = ?")
        .bind(&prefix)
        .bind(&prefix)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

async fn remove_cached_share(
    pool: &SqlitePool,
    account: &str,
    share_id: &str,
    expected_cached_at: Option<&str>,
) -> Result<()> {
    let unwritable = |_| failure("Cannot update the shared-note cache");
    let mut tx = pool
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(unwritable)?;
    let deleted = match expected_cached_at {
        Some(cached_at) => sqlx::query(
            "DELETE FROM shared_session_cache WHERE viewer_user_id = ? AND share_id = ? AND cached_at = ?",
        )
        .bind(account)
        .bind(share_id)
        .bind(cached_at)
        .execute(&mut *tx)
        .await
        .map_err(unwritable)?
        .rows_affected(),
        None => sqlx::query(
            "DELETE FROM shared_session_cache WHERE viewer_user_id = ? AND share_id = ?",
        )
        .bind(account)
        .bind(share_id)
        .execute(&mut *tx)
        .await
        .map_err(unwritable)?
        .rows_affected(),
    };
    if deleted > 0 || expected_cached_at.is_none() {
        sqlx::query(
            "UPDATE shared_session_attachment_cache
             SET availability = 'delete_pending',
                 claim_token = '',
                 attempt_count = 0,
                 next_attempt_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now'),
                 last_error = '',
                 updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
             WHERE viewer_user_id = ? AND share_id = ?",
        )
        .bind(account)
        .bind(share_id)
        .execute(&mut *tx)
        .await
        .map_err(unwritable)?;
        sqlx::query(
            "DELETE FROM session_share_activation WHERE viewer_user_id = ? AND share_id = ?",
        )
        .bind(account)
        .bind(share_id)
        .execute(&mut *tx)
        .await
        .map_err(unwritable)?;
        sqlx::query(
            "DELETE FROM session_share_sync_state WHERE viewer_user_id = ? AND share_id = ?",
        )
        .bind(account)
        .bind(share_id)
        .execute(&mut *tx)
        .await
        .map_err(unwritable)?;
        clear_provisional_web_edit_base_tx(&mut tx, account, share_id)
            .await
            .map_err(unwritable)?;
    }
    tx.commit().await.map_err(unwritable)?;
    Ok(())
}

pub(crate) async fn evict_orphaned_attachment_cache(
    pool: &SqlitePool,
    account: &str,
) -> Result<u64> {
    let unwritable = |_| failure("Cannot update the shared-note cache");
    let updated = sqlx::query(
        "UPDATE shared_session_attachment_cache
         SET availability = 'delete_pending',
             claim_token = '',
             attempt_count = 0,
             next_attempt_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now'),
             last_error = '',
             updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
         WHERE viewer_user_id = ?
           AND availability NOT IN ('delete_pending', 'deleting')
           AND NOT EXISTS (
             SELECT 1
             FROM shared_session_cache AS cache
             WHERE cache.viewer_user_id = shared_session_attachment_cache.viewer_user_id
               AND cache.share_id = shared_session_attachment_cache.share_id
           )",
    )
    .bind(account)
    .execute(pool)
    .await
    .map_err(unwritable)?;
    Ok(updated.rows_affected())
}

pub(crate) async fn reconcile_attachment_cache_tx(
    conn: &mut sqlx::SqliteConnection,
    viewer_user_id: &str,
    share_id: &str,
    access_version: i64,
    attachments: &[SharedNoteAttachment],
) -> std::result::Result<(), sqlx::Error> {
    if attachments.is_empty() {
        sqlx::query(
            "UPDATE shared_session_attachment_cache
             SET availability = 'delete_pending',
                 cache_generation = cache_generation + 1,
                 claim_token = '',
                 attempt_count = 0,
                 next_attempt_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now'),
                 last_error = '',
                 updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
             WHERE viewer_user_id = ?
               AND share_id = ?
               AND availability NOT IN ('delete_pending', 'deleting')",
        )
        .bind(viewer_user_id)
        .bind(share_id)
        .execute(&mut *conn)
        .await?;
    } else {
        let placeholders = vec!["?"; attachments.len()].join(", ");
        let sql = format!(
            "UPDATE shared_session_attachment_cache
             SET availability = 'delete_pending',
                 cache_generation = cache_generation + 1,
                 claim_token = '',
                 attempt_count = 0,
                 next_attempt_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now'),
                 last_error = '',
                 updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
             WHERE viewer_user_id = ?
               AND share_id = ?
               AND availability NOT IN ('delete_pending', 'deleting')
               AND attachment_id NOT IN ({placeholders})"
        );
        let mut query = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(viewer_user_id)
            .bind(share_id);
        for attachment in attachments {
            query = query.bind(&attachment.id);
        }
        query.execute(&mut *conn).await?;
    }

    for attachment in attachments {
        sqlx::query(
            "INSERT INTO shared_session_attachment_cache (
               viewer_user_id,
               share_id,
               attachment_id,
               filename,
               content_type,
               size_bytes,
               sha256,
               availability,
               access_version,
               updated_at
             ) VALUES (?, ?, ?, ?, ?, ?, ?, 'pending', ?, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
             ON CONFLICT(viewer_user_id, share_id, attachment_id) DO UPDATE SET
               filename = excluded.filename,
               content_type = excluded.content_type,
               size_bytes = excluded.size_bytes,
               sha256 = excluded.sha256,
               cache_id = CASE
                 WHEN shared_session_attachment_cache.filename = excluded.filename
                   AND shared_session_attachment_cache.content_type = excluded.content_type
                   AND shared_session_attachment_cache.size_bytes = excluded.size_bytes
                   AND shared_session_attachment_cache.sha256 = excluded.sha256
                   AND shared_session_attachment_cache.access_version = excluded.access_version
                   AND shared_session_attachment_cache.cache_id <> ''
                   AND shared_session_attachment_cache.availability = 'delete_pending'
                 THEN shared_session_attachment_cache.cache_id
                 ELSE ''
               END,
               availability = CASE
                 WHEN shared_session_attachment_cache.filename = excluded.filename
                   AND shared_session_attachment_cache.content_type = excluded.content_type
                   AND shared_session_attachment_cache.size_bytes = excluded.size_bytes
                   AND shared_session_attachment_cache.sha256 = excluded.sha256
                   AND shared_session_attachment_cache.access_version = excluded.access_version
                   AND shared_session_attachment_cache.cache_id <> ''
                   AND shared_session_attachment_cache.availability = 'delete_pending'
                 THEN 'present'
                 ELSE 'pending'
               END,
               cache_generation = shared_session_attachment_cache.cache_generation + 1,
               access_version = excluded.access_version,
               claim_token = '',
               attempt_count = 0,
               next_attempt_at = excluded.updated_at,
               last_attempt_at = NULL,
               last_error = '',
               updated_at = excluded.updated_at
             WHERE shared_session_attachment_cache.filename <> excluded.filename
                OR shared_session_attachment_cache.content_type <> excluded.content_type
                OR shared_session_attachment_cache.size_bytes <> excluded.size_bytes
                OR shared_session_attachment_cache.sha256 <> excluded.sha256
                OR shared_session_attachment_cache.access_version <> excluded.access_version
                OR shared_session_attachment_cache.availability IN ('delete_pending', 'deleting')
                OR (shared_session_attachment_cache.availability = 'present'
                    AND shared_session_attachment_cache.cache_id = '')",
        )
        .bind(viewer_user_id)
        .bind(share_id)
        .bind(&attachment.id)
        .bind(&attachment.filename)
        .bind(&attachment.content_type)
        .bind(attachment.size_bytes as i64)
        .bind(&attachment.sha256)
        .bind(access_version)
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

#[allow(dead_code)]
pub(super) async fn persist_published_snapshot_with_attachments(
    pool: &SqlitePool,
    account: &str,
    session: &SessionId,
    workspace: &str,
    value: &Value,
    attachments: &[SharedNoteAttachment],
) -> Result<()> {
    let share_id = json_text(value, "shareId")?;
    let content_revision = value["contentRevision"]
        .as_i64()
        .filter(|rev| *rev > 0)
        .ok_or_else(|| failure("Invalid published revision"))?;
    let access_version = value["accessVersion"]
        .as_i64()
        .filter(|ver| *ver > 0)
        .ok_or_else(|| failure("Invalid published snapshot"))?;
    let published_at = json_text(value, "publishedAt")?;
    let body_json =
        serde_json::to_string(&value["body"]).map_err(|_| failure("Cannot persist snapshot"))?;
    let attachments_json =
        serde_json::to_string(attachments).map_err(|_| failure("Cannot persist snapshot"))?;

    let unwritable =
        |_| failure("Share published but local receipt could not be saved. Retry to reconcile");
    let mut tx = pool
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(unwritable)?;
    let written = sqlx::query(
        "INSERT INTO shared_session_cache
          (share_id, viewer_user_id, workspace_id, session_id, schema_version, content_revision,
           title, body_json, capability, manage_access, access_version, published_at,
           attachments_json, web_editable)
         VALUES (?, ?, ?, ?, 1, ?, ?, ?, 'editor', 1, ?, ?, ?, ?)
         ON CONFLICT(viewer_user_id, share_id) DO UPDATE SET
           content_revision = excluded.content_revision,
           title = excluded.title,
           body_json = excluded.body_json,
           access_version = excluded.access_version,
           published_at = excluded.published_at,
           attachments_json = excluded.attachments_json,
           web_editable = excluded.web_editable
         WHERE shared_session_cache.content_revision <= excluded.content_revision
           AND shared_session_cache.web_edit_base_content_revision IS NULL",
    )
    .bind(share_id)
    .bind(account)
    .bind(workspace)
    .bind(session.0.as_ref())
    .bind(content_revision)
    .bind(value["title"].as_str().unwrap_or_default())
    .bind(&body_json)
    .bind(access_version)
    .bind(published_at)
    .bind(&attachments_json)
    .bind(value["webEditable"].as_bool().unwrap_or(false))
    .execute(&mut *tx)
    .await
    .map_err(unwritable)?;

    if written.rows_affected() == 0 {
        return Err(failure(
            "A newer or edited shared cache exists. Its draft was retained; reconcile it before publishing again",
        ));
    }

    clear_provisional_web_edit_base_up_to_tx(&mut tx, account, share_id, content_revision)
        .await
        .map_err(unwritable)?;
    reconcile_attachment_cache_tx(&mut tx, account, share_id, access_version, attachments)
        .await
        .map_err(unwritable)?;
    tx.commit().await.map_err(unwritable)?;
    Ok(())
}

#[allow(dead_code)]
pub(super) async fn persist_reviewed_snapshot(
    pool: &SqlitePool,
    account: &str,
    session: &SessionId,
    workspace: &str,
    value: &Value,
    reviewed_revision: u64,
) -> Result<()> {
    let share_id = json_text(value, "shareId")?;
    let content_revision = value["contentRevision"]
        .as_u64()
        .filter(|rev| *rev == reviewed_revision && *rev > 0)
        .ok_or(ServiceError::Conflict)?;
    let reviewed_i64 =
        i64::try_from(content_revision).map_err(|_| failure("Invalid published revision"))?;
    let access_version = value["accessVersion"]
        .as_i64()
        .filter(|ver| *ver > 0)
        .ok_or_else(|| failure("Invalid published snapshot"))?;
    let published_at = json_text(value, "publishedAt")?;
    let body_json =
        serde_json::to_string(&value["body"]).map_err(|_| failure("Cannot persist snapshot"))?;
    let attachments_raw = value["attachments"].to_string();
    let parsed_attachments = parse_attachments(&value["attachments"]).ok();

    let unwritable =
        |_| failure("Share published but local receipt could not be saved. Retry to reconcile");
    let mut tx = pool
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(unwritable)?;
    let written = sqlx::query(
        "INSERT INTO shared_session_cache
          (share_id, viewer_user_id, workspace_id, session_id, schema_version, content_revision,
           title, body_json, capability, manage_access, access_version, published_at,
           attachments_json, web_editable, web_edit_base_content_revision,
           web_edit_base_title, web_edit_base_body_json)
         VALUES (?, ?, ?, ?, 1, ?, ?, ?, 'editor', 1, ?, ?, ?, ?, NULL, NULL, NULL)
         ON CONFLICT(viewer_user_id, share_id) DO UPDATE SET
           content_revision = excluded.content_revision,
           title = excluded.title,
           body_json = excluded.body_json,
           access_version = excluded.access_version,
           published_at = excluded.published_at,
           attachments_json = excluded.attachments_json,
           web_editable = excluded.web_editable,
           web_edit_base_content_revision = NULL,
           web_edit_base_title = NULL,
           web_edit_base_body_json = NULL
         WHERE (
           shared_session_cache.content_revision <= excluded.content_revision
           AND shared_session_cache.web_edit_base_content_revision IS NULL
         ) OR (
           shared_session_cache.content_revision <= ?
           AND shared_session_cache.web_edit_base_content_revision IS NOT NULL
         )",
    )
    .bind(share_id)
    .bind(account)
    .bind(workspace)
    .bind(session.0.as_ref())
    .bind(reviewed_i64)
    .bind(value["title"].as_str().unwrap_or_default())
    .bind(&body_json)
    .bind(access_version)
    .bind(published_at)
    .bind(&attachments_raw)
    .bind(value["webEditable"].as_bool().unwrap_or(false))
    .bind(reviewed_i64)
    .execute(&mut *tx)
    .await
    .map_err(unwritable)?;

    if written.rows_affected() == 0 {
        return Err(failure(
            "A newer or edited shared cache exists. Its draft was retained; reconcile it before publishing again",
        ));
    }

    clear_provisional_web_edit_base_up_to_tx(&mut tx, account, share_id, reviewed_i64)
        .await
        .map_err(unwritable)?;

    if let Some(attachments) = parsed_attachments.as_deref() {
        reconcile_attachment_cache_tx(&mut tx, account, share_id, access_version, attachments)
            .await
            .map_err(unwritable)?;
    }

    tx.commit().await.map_err(unwritable)?;
    Ok(())
}

pub(super) fn conflict_snapshot_from_row(row: &Value, expected_share_id: &str) -> Result<Value> {
    let share_id = row["share_id"]
        .as_str()
        .filter(|value| *value == expected_share_id)
        .ok_or_else(|| failure("Invalid shared-note snapshot"))?;
    uuid(share_id)?;
    if row["schema_version"] != 1 {
        return Err(failure("Invalid shared-note snapshot"));
    }
    let content_revision = row["content_revision"]
        .as_u64()
        .filter(|value| *value > 0)
        .ok_or_else(|| failure("Invalid shared-note snapshot"))?;
    let access_version = row["access_version"]
        .as_u64()
        .filter(|value| *value > 0)
        .ok_or_else(|| failure("Invalid shared-note snapshot"))?;
    let published_at = row["published_at"]
        .as_str()
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| failure("Invalid shared-note snapshot"))?;
    let title = row["title"]
        .as_str()
        .map(str::trim)
        .filter(|value| value.len() <= MAX_SHARED_TITLE_BYTES)
        .ok_or_else(|| failure("Invalid shared-note snapshot"))?;
    let body = document(&row["body_json"])?;
    let attachments = match row.get("attachments_json") {
        Some(raw) => parse_attachments(raw)?,
        None => Vec::new(),
    };
    let attachments_value = serde_json::to_value(&attachments)
        .map_err(|_| failure("Invalid shared-note attachments"))?;
    let web_editable = row["web_editable"]
        .as_bool()
        .ok_or_else(|| failure("Invalid shared-note snapshot"))?;
    Ok(json!({
        "shareId": share_id,
        "schemaVersion": 1,
        "contentRevision": content_revision,
        "accessVersion": access_version,
        "publishedAt": published_at,
        "title": title,
        "body": body,
        "attachments": attachments_value,
        "webEditable": web_editable,
    }))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SnapshotSource {
    List,
    LockedByIdRead,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CacheSnapshotOutcome {
    Applied,
    VerifyLegacyWebEditBase,
}

enum WebEditBaseRefresh {
    Keep,
    Clear,
    SetFromAuthoritative,
    VerifyViaLockedRead,
}

enum CacheSnapshotTransition {
    Insert,
    AdvanceContent,
    RefreshMetadata { web_edit_base: WebEditBaseRefresh },
    IgnoreStale,
}

struct ExistingCacheSnapshot {
    content_revision: i64,
    access_version: i64,
    web_edit_base: CachedWebEditBase,
}

fn decide_cache_snapshot_transition(
    existing: Option<ExistingCacheSnapshot>,
    incoming_content_revision: i64,
    incoming_access_version: i64,
    incoming_has_web_edit_base: bool,
    source: SnapshotSource,
) -> CacheSnapshotTransition {
    let Some(existing) = existing else {
        return CacheSnapshotTransition::Insert;
    };
    if existing.content_revision < incoming_content_revision {
        return CacheSnapshotTransition::AdvanceContent;
    }
    if existing.content_revision == incoming_content_revision
        && existing.access_version <= incoming_access_version
    {
        let web_edit_base = match (existing.web_edit_base, incoming_has_web_edit_base) {
            (CachedWebEditBase::Provisional | CachedWebEditBase::Absent, true) => match source {
                SnapshotSource::LockedByIdRead => WebEditBaseRefresh::SetFromAuthoritative,
                SnapshotSource::List => WebEditBaseRefresh::VerifyViaLockedRead,
            },
            (CachedWebEditBase::Provisional | CachedWebEditBase::Confirmed, false) => {
                WebEditBaseRefresh::Clear
            }
            _ => WebEditBaseRefresh::Keep,
        };
        return CacheSnapshotTransition::RefreshMetadata { web_edit_base };
    }
    CacheSnapshotTransition::IgnoreStale
}

pub(super) async fn cache_snapshot(pool: &SqlitePool, account: &str, row: &Value) -> Result<()> {
    cache_snapshot_with_source(pool, account, row, SnapshotSource::List)
        .await
        .map(|_| ())
}

async fn cache_snapshot_with_source(
    pool: &SqlitePool,
    account: &str,
    row: &Value,
    source: SnapshotSource,
) -> Result<CacheSnapshotOutcome> {
    let text = |key: &str| {
        row[key]
            .as_str()
            .filter(|value| !value.trim().is_empty())
            .ok_or_else(|| failure("Invalid shared-note snapshot"))
    };
    let number = |key: &str| {
        row[key]
            .as_i64()
            .filter(|value| *value > 0)
            .ok_or_else(|| failure("Invalid shared-note snapshot"))
    };
    let share_id = text("share_id")?;
    uuid(share_id)?;
    let workspace_id = text("workspace_id")?;
    let session_id = text("session_id")?;
    let capability = text("capability")?;
    if !matches!(capability, "viewer" | "commenter" | "editor") || row["schema_version"] != 1 {
        return Err(failure("Invalid shared-note snapshot"));
    }
    let content_revision = number("content_revision")?;
    let access_version = number("access_version")?;
    let manage_access = row["manage_access"].as_bool() == Some(true);
    let web_editable = row["web_editable"].as_bool() == Some(true);
    let title = row["title"].as_str().unwrap_or_default().trim();
    if title.len() > MAX_SHARED_TITLE_BYTES {
        return Err(failure("Invalid shared-note snapshot"));
    }
    let body = document(&row["body_json"])?;
    let attachments = match row.get("attachments_json") {
        Some(raw) => parse_attachments(raw)?,
        None => Vec::new(),
    };
    let attachments_json = serde_json::to_string(&attachments)
        .map_err(|_| failure("Invalid shared-note attachments"))?;
    let web_edit_base = parse_web_edit_base(row, content_revision, manage_access)?;
    let published_at = text("published_at")?;

    let unwritable = |_| failure("Cannot update the shared-note cache");
    let mut tx = pool
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(unwritable)?;
    let marker = read_web_edit_base_marker_tx(&mut tx, account, share_id)
        .await
        .map_err(unwritable)?;
    let acknowledged_clean_rev: Option<i64> = sqlx::query_scalar(
        "SELECT acknowledged_content_revision
         FROM session_share_sync_state
         WHERE viewer_user_id = ? AND share_id = ? AND status = 'clean'",
    )
    .bind(account)
    .bind(share_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(unwritable)?;
    let existing_state = sqlx::query(
        "SELECT content_revision, access_version,
                web_edit_base_content_revision IS NOT NULL AS has_web_edit_base
         FROM shared_session_cache
         WHERE viewer_user_id = ? AND share_id = ?",
    )
    .bind(account)
    .bind(share_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(unwritable)?
    .map(|existing| {
        let rev = existing.try_get::<i64, _>("content_revision").unwrap_or(0);
        let access_ver = existing.try_get::<i64, _>("access_version").unwrap_or(0);
        let has_base = existing
            .try_get::<bool, _>("has_web_edit_base")
            .unwrap_or(false);
        ExistingCacheSnapshot {
            content_revision: rev,
            access_version: access_ver,
            web_edit_base: marker.base_at(rev, has_base, acknowledged_clean_rev),
        }
    });

    let mut outcome = CacheSnapshotOutcome::Applied;
    match decide_cache_snapshot_transition(
        existing_state,
        content_revision,
        access_version,
        web_edit_base.is_some(),
        source,
    ) {
        CacheSnapshotTransition::Insert => {
            sqlx::query(
                "INSERT INTO shared_session_cache
                  (share_id, viewer_user_id, workspace_id, session_id, schema_version, content_revision, title,
                   body_json, attachments_json, capability, manage_access, access_version, web_editable,
                   web_edit_base_content_revision, web_edit_base_title, web_edit_base_body_json,
                   published_at, cached_at)
                 VALUES (?, ?, ?, ?, 1, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))",
            )
            .bind(share_id)
            .bind(account)
            .bind(workspace_id)
            .bind(session_id)
            .bind(content_revision)
            .bind(title)
            .bind(body.to_string())
            .bind(&attachments_json)
            .bind(capability)
            .bind(manage_access)
            .bind(access_version)
            .bind(web_editable)
            .bind(web_edit_base.as_ref().map(|base| base.content_revision))
            .bind(web_edit_base.as_ref().map(|base| base.title.as_str()))
            .bind(web_edit_base.as_ref().map(|base| base.body_json.as_str()))
            .bind(published_at)
            .execute(&mut *tx)
            .await
            .map_err(unwritable)?;
            if manage_access && web_edit_base.is_none() {
                clear_provisional_web_edit_base_up_to_tx(
                    &mut tx,
                    account,
                    share_id,
                    content_revision,
                )
                .await
                .map_err(unwritable)?;
            } else {
                clear_provisional_revision_only_tx(&mut tx, account, share_id)
                    .await
                    .map_err(unwritable)?;
            }
            reconcile_attachment_cache_tx(&mut tx, account, share_id, access_version, &attachments)
                .await
                .map_err(unwritable)?;
        }
        CacheSnapshotTransition::AdvanceContent => {
            sqlx::query(
                "UPDATE shared_session_cache
                 SET workspace_id = ?, session_id = ?, content_revision = ?, title = ?,
                     body_json = ?, attachments_json = ?, capability = ?, manage_access = ?,
                     access_version = ?, web_editable = ?,
                     web_edit_base_content_revision = ?, web_edit_base_title = ?,
                     web_edit_base_body_json = ?, published_at = ?,
                     cached_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
                 WHERE viewer_user_id = ? AND share_id = ? AND content_revision < ?",
            )
            .bind(workspace_id)
            .bind(session_id)
            .bind(content_revision)
            .bind(title)
            .bind(body.to_string())
            .bind(&attachments_json)
            .bind(capability)
            .bind(manage_access)
            .bind(access_version)
            .bind(web_editable)
            .bind(web_edit_base.as_ref().map(|base| base.content_revision))
            .bind(web_edit_base.as_ref().map(|base| base.title.as_str()))
            .bind(web_edit_base.as_ref().map(|base| base.body_json.as_str()))
            .bind(published_at)
            .bind(account)
            .bind(share_id)
            .bind(content_revision)
            .execute(&mut *tx)
            .await
            .map_err(unwritable)?;
            if manage_access && web_edit_base.is_none() {
                clear_provisional_web_edit_base_up_to_tx(
                    &mut tx,
                    account,
                    share_id,
                    content_revision,
                )
                .await
                .map_err(unwritable)?;
            } else {
                clear_provisional_revision_only_tx(&mut tx, account, share_id)
                    .await
                    .map_err(unwritable)?;
            }
            reconcile_attachment_cache_tx(&mut tx, account, share_id, access_version, &attachments)
                .await
                .map_err(unwritable)?;
        }
        CacheSnapshotTransition::RefreshMetadata {
            web_edit_base: base_refresh,
        } => {
            match base_refresh {
                WebEditBaseRefresh::SetFromAuthoritative => {
                    sqlx::query(
                        "UPDATE shared_session_cache
                         SET capability = ?, manage_access = ?, access_version = ?, web_editable = ?,
                             web_edit_base_content_revision = ?,
                             web_edit_base_title = ?,
                             web_edit_base_body_json = ?,
                             cached_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
                         WHERE viewer_user_id = ? AND share_id = ? AND content_revision = ?",
                    )
                    .bind(capability)
                    .bind(manage_access)
                    .bind(access_version)
                    .bind(web_editable)
                    .bind(web_edit_base.as_ref().map(|base| base.content_revision))
                    .bind(web_edit_base.as_ref().map(|base| base.title.as_str()))
                    .bind(web_edit_base.as_ref().map(|base| base.body_json.as_str()))
                    .bind(account)
                    .bind(share_id)
                    .bind(content_revision)
                    .execute(&mut *tx)
                    .await
                    .map_err(unwritable)?;
                    clear_provisional_revision_only_tx(&mut tx, account, share_id)
                        .await
                        .map_err(unwritable)?;
                }
                WebEditBaseRefresh::Clear => {
                    sqlx::query(
                        "UPDATE shared_session_cache
                         SET capability = ?, manage_access = ?, access_version = ?, web_editable = ?,
                             web_edit_base_content_revision = NULL,
                             web_edit_base_title = NULL,
                             web_edit_base_body_json = NULL,
                             cached_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
                         WHERE viewer_user_id = ? AND share_id = ? AND content_revision = ?",
                    )
                    .bind(capability)
                    .bind(manage_access)
                    .bind(access_version)
                    .bind(web_editable)
                    .bind(account)
                    .bind(share_id)
                    .bind(content_revision)
                    .execute(&mut *tx)
                    .await
                    .map_err(unwritable)?;
                    if manage_access {
                        clear_provisional_web_edit_base_up_to_tx(
                            &mut tx,
                            account,
                            share_id,
                            content_revision,
                        )
                        .await
                        .map_err(unwritable)?;
                    } else {
                        clear_provisional_revision_only_tx(&mut tx, account, share_id)
                            .await
                            .map_err(unwritable)?;
                    }
                }
                WebEditBaseRefresh::Keep => {
                    sqlx::query(
                        "UPDATE shared_session_cache
                         SET capability = ?, manage_access = ?, access_version = ?, web_editable = ?,
                             cached_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
                         WHERE viewer_user_id = ? AND share_id = ? AND content_revision = ?",
                    )
                    .bind(capability)
                    .bind(manage_access)
                    .bind(access_version)
                    .bind(web_editable)
                    .bind(account)
                    .bind(share_id)
                    .bind(content_revision)
                    .execute(&mut *tx)
                    .await
                    .map_err(unwritable)?;
                    if manage_access && web_edit_base.is_none() {
                        clear_provisional_web_edit_base_up_to_tx(
                            &mut tx,
                            account,
                            share_id,
                            content_revision,
                        )
                        .await
                        .map_err(unwritable)?;
                    } else if marker
                        .provisional_revision
                        .is_some_and(|rev| rev <= content_revision)
                    {
                        clear_provisional_revision_only_tx(&mut tx, account, share_id)
                            .await
                            .map_err(unwritable)?;
                    }
                }
                WebEditBaseRefresh::VerifyViaLockedRead => {
                    sqlx::query(
                        "UPDATE shared_session_cache
                         SET capability = ?, manage_access = ?, access_version = ?, web_editable = ?,
                             cached_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
                         WHERE viewer_user_id = ? AND share_id = ? AND content_revision = ?",
                    )
                    .bind(capability)
                    .bind(manage_access)
                    .bind(access_version)
                    .bind(web_editable)
                    .bind(account)
                    .bind(share_id)
                    .bind(content_revision)
                    .execute(&mut *tx)
                    .await
                    .map_err(unwritable)?;
                    outcome = CacheSnapshotOutcome::VerifyLegacyWebEditBase;
                }
            }
            reconcile_attachment_cache_tx(&mut tx, account, share_id, access_version, &attachments)
                .await
                .map_err(unwritable)?;
        }
        CacheSnapshotTransition::IgnoreStale => {
            tx.commit().await.map_err(unwritable)?;
            return Ok(CacheSnapshotOutcome::Applied);
        }
    }

    tx.commit().await.map_err(unwritable)?;
    Ok(outcome)
}

#[cfg(test)]
mod tests {
    use desktop_runtime::{Profile, RuntimeHandle};
    use serde_json::{Value, json};

    use super::*;

    const ACCOUNT: &str = "180dc97e-633a-4766-9184-799f89db530b";
    const SHARE: &str = "73d1e15a-9117-4260-8c78-5081a0c5012e";

    fn marker(
        provisional_revision: Option<i64>,
        confirmed_cleared_through: i64,
    ) -> WebEditBaseMarker {
        WebEditBaseMarker {
            provisional_revision,
            confirmed_cleared_through,
        }
    }

    fn existing(web_edit_base: CachedWebEditBase) -> Option<ExistingCacheSnapshot> {
        Some(ExistingCacheSnapshot {
            content_revision: 3,
            access_version: 1,
            web_edit_base,
        })
    }

    fn refresh(transition: CacheSnapshotTransition) -> &'static str {
        match transition {
            CacheSnapshotTransition::Insert => "insert",
            CacheSnapshotTransition::AdvanceContent => "advance",
            CacheSnapshotTransition::IgnoreStale => "ignore",
            CacheSnapshotTransition::RefreshMetadata { web_edit_base } => match web_edit_base {
                WebEditBaseRefresh::Keep => "keep",
                WebEditBaseRefresh::Clear => "clear",
                WebEditBaseRefresh::SetFromAuthoritative => "set",
                WebEditBaseRefresh::VerifyViaLockedRead => "verify",
            },
        }
    }

    #[test]
    fn web_edit_base_state_from_columns_and_marker() {
        use CachedWebEditBase::*;
        let cases = [
            (marker(None, 0), false, None, Absent),
            (marker(None, 0), true, None, Confirmed),
            (marker(Some(3), 0), false, None, Provisional),
            (marker(Some(3), 0), true, None, Provisional),
            (marker(Some(2), 0), false, None, Absent),
            (marker(None, 3), false, None, ConfirmedCleared),
            (marker(None, 2), false, None, Absent),
            (marker(None, 0), false, Some(3), ConfirmedCleared),
            (marker(None, 0), false, Some(2), Absent),
            (marker(Some(3), 3), false, None, ConfirmedCleared),
            (marker(Some(3), 0), false, Some(3), ConfirmedCleared),
            (marker(Some(3), 3), true, None, Confirmed),
            (marker(None, 3), true, Some(3), Confirmed),
        ];
        for (marker, has_base, clean_ack, expected) in cases {
            assert_eq!(
                marker.base_at(3, has_base, clean_ack),
                expected,
                "{marker:?} base={has_base} ack={clean_ack:?}"
            );
        }
    }

    #[test]
    fn same_revision_refresh_transitions_follow_cached_web_edit_base() {
        use CachedWebEditBase::*;
        use SnapshotSource::*;
        let cases = [
            (Absent, true, List, "verify"),
            (Absent, true, LockedByIdRead, "set"),
            (Absent, false, List, "keep"),
            (Provisional, true, List, "verify"),
            (Provisional, true, LockedByIdRead, "set"),
            (Provisional, false, List, "clear"),
            (Confirmed, true, List, "keep"),
            (Confirmed, false, List, "clear"),
            (Confirmed, false, LockedByIdRead, "clear"),
            (ConfirmedCleared, true, List, "keep"),
            (ConfirmedCleared, true, LockedByIdRead, "keep"),
            (ConfirmedCleared, false, List, "keep"),
        ];
        for (base, incoming, source, expected) in cases {
            assert_eq!(
                refresh(decide_cache_snapshot_transition(
                    existing(base),
                    3,
                    1,
                    incoming,
                    source
                )),
                expected,
                "{base:?} incoming={incoming}"
            );
        }
        assert_eq!(
            refresh(decide_cache_snapshot_transition(None, 3, 1, true, List)),
            "insert"
        );
        assert_eq!(
            refresh(decide_cache_snapshot_transition(
                existing(Confirmed),
                4,
                1,
                false,
                List
            )),
            "advance"
        );
        assert_eq!(
            refresh(decide_cache_snapshot_transition(
                existing(Provisional),
                2,
                1,
                true,
                LockedByIdRead
            )),
            "ignore"
        );
        assert_eq!(
            refresh(decide_cache_snapshot_transition(
                existing(Provisional),
                3,
                0,
                true,
                LockedByIdRead
            )),
            "ignore"
        );
    }

    fn snapshot(manage_access: bool, with_base: bool) -> Value {
        let mut row = json!({
            "share_id": SHARE,
            "workspace_id": ACCOUNT,
            "session_id": "session-1",
            "schema_version": 1,
            "content_revision": 3,
            "title": "Web Title",
            "body_json": {"type": "doc", "content": [{"type": "paragraph"}]},
            "attachments_json": [],
            "capability": "editor",
            "manage_access": manage_access,
            "access_version": 1,
            "web_editable": true,
            "published_at": "2026-07-21T12:00:00Z"
        });
        if with_base {
            row["web_edit_base_content_revision"] = json!(2);
            row["web_edit_base_title"] = json!("Base Title");
            row["web_edit_base_body_json"] =
                json!({"type": "doc", "content": [{"type": "paragraph"}]});
        }
        row
    }

    async fn start_runtime(directory: &tempfile::TempDir) -> RuntimeHandle {
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("shared_view.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();
        runtime
    }

    async fn apply(
        runtime: &RuntimeHandle,
        row: Value,
        source: SnapshotSource,
    ) -> (CacheSnapshotOutcome, Option<i64>, WebEditBaseMarker) {
        runtime
            .service(move |services| async move {
                let pool = services.db.pool();
                let outcome = cache_snapshot_with_source(pool, ACCOUNT, &row, source)
                    .await
                    .unwrap();
                let base: Option<i64> = sqlx::query_scalar(
                    "SELECT web_edit_base_content_revision FROM shared_session_cache
                     WHERE viewer_user_id = ? AND share_id = ?",
                )
                .bind(ACCOUNT)
                .bind(SHARE)
                .fetch_one(pool)
                .await
                .unwrap();
                let mut conn = pool.acquire().await.unwrap();
                let marker = read_web_edit_base_marker_tx(&mut conn, ACCOUNT, SHARE)
                    .await
                    .unwrap();
                Ok((outcome, base, marker))
            })
            .unwrap()
            .receive()
            .await
            .unwrap()
    }

    async fn mark_provisional(runtime: &RuntimeHandle) {
        runtime
            .service(|services| async move {
                let mut conn = services.db.pool().acquire().await.unwrap();
                mark_provisional_web_edit_base_tx(&mut conn, ACCOUNT, SHARE, 3)
                    .await
                    .unwrap();
                Ok(())
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn provisional_base_is_verified_by_locked_read_and_owner_clear_is_not_resurrected() {
        let directory = tempfile::tempdir().unwrap();
        let runtime = start_runtime(&directory).await;

        apply(&runtime, snapshot(false, false), SnapshotSource::List).await;
        mark_provisional(&runtime).await;

        let (outcome, base, _) = apply(&runtime, snapshot(true, true), SnapshotSource::List).await;
        assert_eq!(outcome, CacheSnapshotOutcome::VerifyLegacyWebEditBase);
        assert_eq!(base, None);

        let (outcome, base, marker_after) = apply(
            &runtime,
            snapshot(true, true),
            SnapshotSource::LockedByIdRead,
        )
        .await;
        assert_eq!(outcome, CacheSnapshotOutcome::Applied);
        assert_eq!(base, Some(2));
        assert_eq!(marker_after.provisional_revision, None);

        let (outcome, base, marker_after) =
            apply(&runtime, snapshot(true, false), SnapshotSource::List).await;
        assert_eq!(outcome, CacheSnapshotOutcome::Applied);
        assert_eq!(base, None);
        assert_eq!(marker_after, marker(None, 3));

        for source in [SnapshotSource::List, SnapshotSource::LockedByIdRead] {
            let (outcome, base, _) = apply(&runtime, snapshot(true, true), source).await;
            assert_eq!(outcome, CacheSnapshotOutcome::Applied);
            assert_eq!(base, None);
        }
        runtime.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn clean_acknowledgement_wins_over_a_provisional_base_at_the_same_revision() {
        let directory = tempfile::tempdir().unwrap();
        let runtime = start_runtime(&directory).await;

        apply(&runtime, snapshot(false, false), SnapshotSource::List).await;
        mark_provisional(&runtime).await;
        runtime
            .service(|services| async move {
                sqlx::query(
                    "INSERT INTO session_share_sync_state
                       (viewer_user_id, share_id, session_id, acknowledged_content_revision,
                        baseline_source_hash, status)
                     VALUES (?, ?, 'session-1', 3, ?, 'clean')",
                )
                .bind(ACCOUNT)
                .bind(SHARE)
                .bind("0".repeat(64))
                .execute(services.db.pool())
                .await
                .unwrap();
                Ok(())
            })
            .unwrap()
            .receive()
            .await
            .unwrap();

        let (outcome, base, marker_after) =
            apply(&runtime, snapshot(true, true), SnapshotSource::List).await;
        assert_eq!(outcome, CacheSnapshotOutcome::Applied);
        assert_eq!(base, None);
        assert_eq!(marker_after.provisional_revision, None);
        runtime.shutdown().await.unwrap();
    }
}
