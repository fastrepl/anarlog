//! Network halves of shipping's shared-note routes (`shared-notes/deeplink.ts`): an account
//! link refreshes the durable shared-note cache the shared-note view reads, and a handoff link
//! claims a one-time preview snapshot without signing in.

use std::collections::HashSet;

use anlg_attachment_sync_core::{TransferPaths, valid_sha256};
use desktop_runtime::{CancellationToken, Result, ServiceError};
use reqwest::Method;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::SqlitePool;
use uuid::Uuid;

use super::{
    CloudServices,
    attachments::default_transfer_paths,
    auth::SecureAuthProvider,
    shared_attachments::purge_foreign_viewer_caches,
    sharing::validate_document,
    transport::{Transport, failure, uuid},
};

const MAX_SHARED_ATTACHMENTS: usize = 64;
const MAX_SHARED_TITLE_BYTES: usize = 4096;
const MAX_SHARED_BODY_BYTES: usize = 2 * 1024 * 1024;
const MAX_SHARED_ATTACHMENT_BYTES: u64 = anlg_e2ee::ATTACHMENT_BLOB_MAX_PLAINTEXT_BYTES;

/// One attachment entry in a shared note's manifest (`attachments` / `attachments_json`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SharedNoteAttachment {
    pub id: String,
    pub filename: String,
    pub content_type: String,
    pub size_bytes: u64,
    pub sha256: String,
}

/// A preview claimed from a handoff link.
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

pub type PreviewSnapshot = SharedSnapshot;

struct WebEditBase {
    content_revision: i64,
    title: String,
    body_json: String,
}

impl CloudServices {
    /// `openAccountSharedNote`: reads the account's copy of `share` and stores it in the local
    /// cache, or removes the cached copy when access is gone.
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
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => Err(ServiceError::Cancelled),
                    result = async {
                        let lease = this.core.auth.lease(&account, false).await?;
                        let response = this.core.rpc(&lease, "read_my_session_share_snapshot_v2", json!({"p_share_id": share})).await?;
                        let rows = response.as_array().ok_or_else(|| failure("Invalid shared-note snapshot"))?;
                        match rows.as_slice() {
                            [] => {
                                remove_cached_share(services.db.pool(), &account, &share, None).await?;
                                Ok(())
                            }
                            [row] if row["share_id"] == share.as_str() => {
                                cache_snapshot(services.db.pool(), &account, row).await
                            }
                            _ => Err(failure("Invalid shared-note snapshot")),
                        }
                    } => result,
                }
            })?
            .receive()
            .await
    }

    /// `syncDurableSharedNoteCache`: refreshes every note shared with the account, removes
    /// cached notes it can no longer open, reconciles `shared_session_attachment_cache`, and
    /// purges foreign-viewer caches. Rows cached while the list loads are kept.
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
                            remove_cached_share(pool, &account, share, Some(cached_at)).await?;
                        }
                        for row in &rows {
                            cache_snapshot(pool, &account, row).await?;
                        }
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

    /// `claimSharedNoteHandoff`: the anonymous, one-time preview behind a handoff link.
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
    }
    tx.commit().await.map_err(unwritable)?;
    Ok(())
}

pub(crate) async fn reconcile_attachment_cache_tx(
    conn: &mut sqlx::SqliteConnection,
    viewer_user_id: &str,
    share_id: &str,
    access_version: i64,
    attachments: &[SharedNoteAttachment],
) -> std::result::Result<(), sqlx::Error> {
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
    .bind(viewer_user_id)
    .bind(share_id)
    .execute(&mut *conn)
    .await?;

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
                 WHEN shared_session_attachment_cache.sha256 = excluded.sha256
                   AND shared_session_attachment_cache.size_bytes = excluded.size_bytes
                   AND shared_session_attachment_cache.cache_id <> ''
                   AND shared_session_attachment_cache.availability IN ('present', 'delete_pending')
                 THEN shared_session_attachment_cache.cache_id
                 ELSE ''
               END,
               availability = CASE
                 WHEN shared_session_attachment_cache.sha256 = excluded.sha256
                   AND shared_session_attachment_cache.size_bytes = excluded.size_bytes
                   AND shared_session_attachment_cache.cache_id <> ''
                   AND shared_session_attachment_cache.availability IN ('present', 'delete_pending')
                 THEN 'present'
                 ELSE 'pending'
               END,
               access_version = excluded.access_version,
               claim_token = '',
               attempt_count = 0,
               next_attempt_at = excluded.updated_at,
               last_attempt_at = NULL,
               last_error = '',
               updated_at = excluded.updated_at",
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

async fn cache_snapshot(pool: &SqlitePool, account: &str, row: &Value) -> Result<()> {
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
    sqlx::query(
        "INSERT INTO shared_session_cache
          (share_id, viewer_user_id, workspace_id, session_id, schema_version, content_revision, title,
           body_json, attachments_json, capability, manage_access, access_version, web_editable,
           web_edit_base_content_revision, web_edit_base_title, web_edit_base_body_json,
           published_at, cached_at)
         VALUES (?, ?, ?, ?, 1, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
         ON CONFLICT(viewer_user_id, share_id) DO UPDATE SET
          workspace_id = excluded.workspace_id, session_id = excluded.session_id,
          content_revision = excluded.content_revision, title = excluded.title,
          body_json = excluded.body_json, attachments_json = excluded.attachments_json,
          capability = excluded.capability, manage_access = excluded.manage_access,
          access_version = excluded.access_version, web_editable = excluded.web_editable,
          web_edit_base_content_revision = excluded.web_edit_base_content_revision,
          web_edit_base_title = excluded.web_edit_base_title,
          web_edit_base_body_json = excluded.web_edit_base_body_json,
          published_at = excluded.published_at, cached_at = excluded.cached_at",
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

    reconcile_attachment_cache_tx(&mut tx, account, share_id, access_version, &attachments)
        .await
        .map_err(unwritable)?;

    tx.commit().await.map_err(unwritable)?;
    Ok(())
}
