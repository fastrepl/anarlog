use anlg_api_auth::AuthContext;
use axum::{
    Extension, Json,
    extract::{Path, State},
    http::StatusCode,
};
use utoipa::OpenApi;

use sha2::{Digest, Sha256};

use super::gateway::{canonical_uuid, canonical_uuid_v4};
use super::{
    ListSessionShareAccessRequest, MAX_ACCESS_LIST_RESPONSE_BYTES, MAX_SNAPSHOT_RESPONSE_BYTES,
    MeetingRecapEmailRequest, SessionShareAccessRow, SharedNoteInvitationEmailRequest,
    SharedNotesState, WorkspaceInvitationEmailRequest,
};
use crate::error::{Result, SyncError};

#[utoipa::path(
    post,
    path = "/shared-notes/invitations/{invitation_id}/email",
    tag = "shared-notes",
    params(("invitation_id" = String, Path, description = "Session access invitation ID")),
    request_body = SharedNoteInvitationEmailRequest,
    responses(
        (status = 204, description = "Invitation email sent"),
        (status = 400, description = "Invalid invitation email request"),
        (status = 401, description = "Authentication required"),
        (status = 404, description = "Invitation unavailable"),
        (status = 429, description = "Daily email limit reached"),
        (status = 502, description = "Invitation email service unavailable")
    )
)]
pub(super) async fn send_shared_note_invitation_email(
    Extension(auth): Extension<AuthContext>,
    State(state): State<SharedNotesState>,
    Path(invitation_id): Path<String>,
    Json(input): Json<SharedNoteInvitationEmailRequest>,
) -> Result<StatusCode> {
    let invitation_id = canonical_uuid_v4(&invitation_id)
        .ok_or_else(|| SyncError::BadRequest("invalid invitation".to_string()))?;
    let share_id = canonical_uuid_v4(&input.share_id)
        .ok_or_else(|| SyncError::BadRequest("invalid share".to_string()))?;
    if input.invite_token.len() != 43
        || !input
            .invite_token
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    {
        return Err(SyncError::BadRequest(
            "invalid invitation token".to_string(),
        ));
    }
    let note_title = invitation_note_title(&input.note_title)?;
    let access = list_session_share_access_as_user(&state, &auth, &share_id).await?;
    let recipient = access
        .into_iter()
        .find(|row| {
            row.entry_type == "invitation"
                && row.entry_id == invitation_id
                && row.status == "pending"
        })
        .and_then(|row| row.user_email)
        .filter(|email| is_valid_invitation_email(email))
        .ok_or(SyncError::SharedNoteNotFound)?;
    let owner_email = auth
        .claims
        .email
        .as_deref()
        .filter(|email| is_valid_invitation_email(email))
        .ok_or(SyncError::InvitationEmailUnavailable)?;
    reserve_invitation_email(
        &state,
        &auth,
        "anarlog:shared-note-invitation:v1",
        &invitation_id,
    )
    .await?;
    let sender_name = if input.from_name.trim().is_empty() {
        owner_email
    } else {
        &input.from_name
    };
    let workspace_share_slug =
        get_session_share_workspace_slug_as_user(&state, &auth, &share_id).await?;
    let share_origin = workspace_share_origin(workspace_share_slug.as_deref())?;
    let invitation_url = format!(
        "{share_origin}/share/invite/{invitation_id}/#token={}",
        input.invite_token
    );
    let email_delivery = state
        .email_delivery
        .as_ref()
        .ok_or(SyncError::InvitationEmailUnavailable)?;
    email_delivery
        .send_invitation(
            &recipient,
            owner_email,
            sender_name,
            &note_title,
            &invitation_url,
            &invitation_id,
        )
        .await
        .map_err(|error| {
            tracing::warn!(%error, invitation_id, "shared-note invitation email failed");
            SyncError::InvitationEmailUnavailable
        })?;
    Ok(StatusCode::NO_CONTENT)
}

#[utoipa::path(
    post,
    path = "/workspaces/invitations/{invitation_id}/email",
    tag = "shared-notes",
    params(("invitation_id" = String, Path, description = "Workspace invitation ID")),
    request_body = WorkspaceInvitationEmailRequest,
    responses(
        (status = 204, description = "Invitation email sent"),
        (status = 400, description = "Invalid invitation email request"),
        (status = 401, description = "Authentication required"),
        (status = 404, description = "Invitation unavailable"),
        (status = 429, description = "Daily email limit reached"),
        (status = 502, description = "Invitation email service unavailable")
    )
)]
pub(super) async fn send_workspace_invitation_email(
    Extension(auth): Extension<AuthContext>,
    State(state): State<SharedNotesState>,
    Path(invitation_id): Path<String>,
    Json(input): Json<WorkspaceInvitationEmailRequest>,
) -> Result<StatusCode> {
    let invitation_id = canonical_uuid_v4(&invitation_id)
        .ok_or_else(|| SyncError::BadRequest("invalid invitation".to_string()))?;
    let workspace_id = canonical_uuid_v4(&input.workspace_id)
        .ok_or_else(|| SyncError::BadRequest("invalid workspace".to_string()))?;
    if input.invite_token.len() != 43
        || !input
            .invite_token
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    {
        return Err(SyncError::BadRequest(
            "invalid invitation token".to_string(),
        ));
    }
    let workspace_name = invitation_note_title(&input.workspace_name)?;
    let recipient = list_workspace_invitations_as_user(&state, &auth, &workspace_id)
        .await?
        .into_iter()
        .find(|row| {
            row.invitation_id == invitation_id
                && row.accepted_at.is_none()
                && row.revoked_at.is_none()
                && chrono::DateTime::parse_from_rfc3339(&row.expires_at)
                    .is_ok_and(|expires_at| expires_at > chrono::Utc::now())
        })
        .map(|row| row.invitee_email)
        .filter(|email| is_valid_invitation_email(email))
        .ok_or(SyncError::SharedNoteNotFound)?;
    let owner_email = auth
        .claims
        .email
        .as_deref()
        .filter(|email| is_valid_invitation_email(email))
        .ok_or(SyncError::InvitationEmailUnavailable)?;
    reserve_invitation_email(
        &state,
        &auth,
        "anarlog:workspace-invitation:v1",
        &invitation_id,
    )
    .await?;
    let sender_name = if input.from_name.trim().is_empty() {
        owner_email
    } else {
        &input.from_name
    };
    let invitation_url = format!(
        "https://anarlog.so/team/invite/{invitation_id}/#token={}",
        input.invite_token
    );
    let email_delivery = state
        .email_delivery
        .as_ref()
        .ok_or(SyncError::InvitationEmailUnavailable)?;
    email_delivery
        .send_workspace_invitation(
            &recipient,
            owner_email,
            sender_name,
            &workspace_name,
            &invitation_url,
            &invitation_id,
        )
        .await
        .map_err(|error| {
            tracing::warn!(%error, invitation_id, "workspace invitation email failed");
            SyncError::InvitationEmailUnavailable
        })?;
    Ok(StatusCode::NO_CONTENT)
}

#[utoipa::path(
    post,
    path = "/shared-notes/{share_id}/recap/email",
    tag = "shared-notes",
    params(("share_id" = String, Path, description = "Session share ID")),
    request_body = MeetingRecapEmailRequest,
    responses(
        (status = 204, description = "Meeting recap email sent"),
        (status = 400, description = "Invalid recap email request or a recipient without access to the note"),
        (status = 401, description = "Authentication required"),
        (status = 404, description = "Shared note unavailable"),
        (status = 429, description = "Daily email limit reached"),
        (status = 502, description = "Recap email service unavailable")
    )
)]
pub(super) async fn send_shared_note_recap_email(
    Extension(auth): Extension<AuthContext>,
    State(state): State<SharedNotesState>,
    Path(share_id): Path<String>,
    Json(input): Json<MeetingRecapEmailRequest>,
) -> Result<StatusCode> {
    let share_id = canonical_uuid_v4(&share_id)
        .ok_or_else(|| SyncError::BadRequest("invalid share".to_string()))?;
    let footer = input.footer;
    let recipients = recap_recipients(input.recipients)?;
    let actor_user_id = canonical_uuid(&auth.claims.sub).ok_or(SyncError::RecapEmailUnavailable)?;
    let owner_email = auth
        .claims
        .email
        .as_deref()
        .filter(|email| is_valid_invitation_email(email))
        .ok_or(SyncError::RecapEmailUnavailable)?;

    let snapshot = read_published_snapshot_as_user(&state, &auth, &share_id).await?;
    let allowed = list_recap_recipients_as_user(&state, &auth, &share_id, &recipients).await?;
    let has_access = |recipient: &str| {
        recipient.eq_ignore_ascii_case(owner_email)
            || allowed
                .iter()
                .any(|row| row.email.eq_ignore_ascii_case(recipient))
    };
    if !recipients.iter().all(|recipient| has_access(recipient)) {
        return Err(SyncError::RecapRecipientNotInvited);
    }

    let note_title = invitation_note_title(&snapshot.title)?;
    let note_body = anlg_tiptap::tiptap_json_to_md(&snapshot.body_json).map_err(|error| {
        tracing::warn!(%error, share_id, "published note could not be rendered for email");
        SyncError::RecapEmailUnavailable
    })?;
    let note_body = recap_note_body(&note_body)?;
    let delivery_key = email_delivery_key(
        [
            "anarlog:shared-note-recap:v1",
            share_id.as_str(),
            owner_email,
            &note_title,
            note_body,
            if footer { "footer" } else { "no-footer" },
        ]
        .into_iter()
        .chain(recipients.iter().map(String::as_str)),
    );
    reserve_email_delivery(&state, &actor_user_id, &delivery_key, recipients.len())
        .await
        .map_err(|error| match error {
            SyncError::EmailQuotaExceeded => error,
            _ => SyncError::RecapEmailUnavailable,
        })?;

    let email_delivery = state
        .email_delivery
        .as_ref()
        .ok_or(SyncError::RecapEmailUnavailable)?;
    email_delivery
        .send_recap(
            &recipients,
            owner_email,
            owner_email,
            &note_title,
            note_body,
            footer,
            &delivery_key,
        )
        .await
        .map_err(|error| {
            tracing::warn!(%error, share_id, "shared-note recap email failed");
            SyncError::RecapEmailUnavailable
        })?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(OpenApi)]
#[openapi(
    paths(send_shared_note_recap_email),
    components(schemas(MeetingRecapEmailRequest))
)]
struct RecapApiDoc;

pub(super) fn recap_openapi() -> utoipa::openapi::OpenApi {
    RecapApiDoc::openapi()
}

fn invitation_note_title(value: &str) -> Result<String> {
    if value.chars().any(char::is_control) {
        return Err(SyncError::BadRequest("invalid note title".to_string()));
    }
    let value = value.trim();
    if value.is_empty() {
        return Ok("Untitled note".to_string());
    }
    let mut title = value.chars().take(160).collect::<String>();
    if value.chars().count() > 160 {
        title.push('…');
    }
    Ok(title)
}

fn is_valid_invitation_email(value: &str) -> bool {
    value.len() <= 320
        && value.trim() == value
        && !value.chars().any(char::is_control)
        && value
            .split_once('@')
            .is_some_and(|(local, domain)| !local.is_empty() && domain.contains('.'))
}

fn recap_recipients(values: Vec<String>) -> Result<Vec<String>> {
    if values.is_empty() || values.len() > 20 {
        return Err(SyncError::BadRequest(
            "provide between 1 and 20 recipients".to_string(),
        ));
    }
    let mut recipients = Vec::with_capacity(values.len());
    for value in values {
        let value = value.trim().to_ascii_lowercase();
        if !is_valid_invitation_email(&value) {
            return Err(SyncError::BadRequest("invalid recipient".to_string()));
        }
        recipients.push(value);
    }
    recipients.sort();
    recipients.dedup();
    Ok(recipients)
}

fn recap_note_body(value: &str) -> Result<&str> {
    let value = value.trim();
    if value.is_empty()
        || value.len() > 100 * 1024
        || value
            .chars()
            .any(|character| character.is_control() && !matches!(character, '\n' | '\r' | '\t'))
    {
        return Err(SyncError::BadRequest("invalid recap body".to_string()));
    }
    Ok(value)
}

/// Server-derived key for one email on the current UTC day, so a retry is sent and counted once.
fn email_delivery_key<'a>(parts: impl IntoIterator<Item = &'a str>) -> String {
    let mut hasher = Sha256::new();
    let mut add = |part: &str| {
        hasher.update((part.len() as u64).to_be_bytes());
        hasher.update(part.as_bytes());
    };
    add(&chrono::Utc::now().date_naive().to_string());
    parts.into_iter().for_each(add);
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

async fn read_published_snapshot_as_user(
    state: &SharedNotesState,
    auth: &AuthContext,
    share_id: &str,
) -> Result<PublishedSnapshotRow> {
    let mut response = state
        .client
        .post(format!(
            "{}/rest/v1/rpc/read_my_session_share_snapshot_v2",
            state.config.supabase_url
        ))
        .query(&[("select", "title,body_json")])
        .header("apikey", &state.config.supabase_service_role_key)
        .bearer_auth(&auth.token)
        .json(&PublishedSnapshotRequest {
            p_share_id: share_id,
        })
        .send()
        .await
        .map_err(|error| {
            tracing::warn!(%error, "published shared-note read failed");
            SyncError::RecapEmailUnavailable
        })?;
    let status = response.status();
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|error| {
        tracing::warn!(%error, "published shared-note response failed");
        SyncError::RecapEmailUnavailable
    })? {
        if bytes.len().saturating_add(chunk.len()) > MAX_SNAPSHOT_RESPONSE_BYTES {
            return Err(SyncError::RecapEmailUnavailable);
        }
        bytes.extend_from_slice(&chunk);
    }
    if !status.is_success() {
        tracing::warn!(%status, "published shared-note read was rejected");
        return Err(SyncError::RecapEmailUnavailable);
    }
    let mut rows: Vec<PublishedSnapshotRow> = serde_json::from_slice(&bytes).map_err(|error| {
        tracing::warn!(%error, "published shared-note response was invalid");
        SyncError::RecapEmailUnavailable
    })?;
    if rows.len() > 1 {
        return Err(SyncError::RecapEmailUnavailable);
    }
    rows.pop().ok_or(SyncError::SharedNoteNotFound)
}

#[derive(serde::Serialize)]
struct PublishedSnapshotRequest<'a> {
    p_share_id: &'a str,
}

#[derive(serde::Deserialize)]
struct PublishedSnapshotRow {
    title: String,
    body_json: serde_json::Value,
}

async fn reserve_invitation_email(
    state: &SharedNotesState,
    auth: &AuthContext,
    kind: &str,
    invitation_id: &str,
) -> Result<()> {
    let actor_user_id =
        canonical_uuid(&auth.claims.sub).ok_or(SyncError::InvitationEmailUnavailable)?;
    let delivery_key = email_delivery_key([kind, invitation_id]);
    reserve_email_delivery(state, &actor_user_id, &delivery_key, 1)
        .await
        .map_err(|error| match error {
            SyncError::EmailQuotaExceeded => error,
            _ => SyncError::InvitationEmailUnavailable,
        })
}

async fn reserve_email_delivery(
    state: &SharedNotesState,
    actor_user_id: &str,
    delivery_key: &str,
    recipient_count: usize,
) -> Result<()> {
    let response = state
        .client
        .post(format!(
            "{}/rest/v1/rpc/reserve_account_email",
            state.config.supabase_url
        ))
        .header("apikey", &state.config.supabase_service_role_key)
        .bearer_auth(&state.config.supabase_service_role_key)
        .json(&ReserveEmailRequest {
            p_actor_user_id: actor_user_id,
            p_delivery_key: delivery_key,
            p_recipient_count: recipient_count,
        })
        .send()
        .await
        .map_err(|error| {
            tracing::warn!(%error, "email quota check failed");
            SyncError::Upstream
        })?;
    let status = response.status();
    if status.is_success() {
        return Ok(());
    }
    let code = response
        .json::<PostgrestError>()
        .await
        .ok()
        .map(|error| error.code);
    if code.as_deref() == Some("54000") {
        return Err(SyncError::EmailQuotaExceeded);
    }
    tracing::warn!(%status, ?code, "email quota check was rejected");
    Err(SyncError::Upstream)
}

#[derive(serde::Serialize)]
struct ReserveEmailRequest<'a> {
    p_actor_user_id: &'a str,
    p_delivery_key: &'a str,
    p_recipient_count: usize,
}

#[derive(serde::Deserialize)]
struct PostgrestError {
    code: String,
}

/// The given addresses the caller may email a recap to without inviting them first.
async fn list_recap_recipients_as_user(
    state: &SharedNotesState,
    auth: &AuthContext,
    share_id: &str,
    recipients: &[String],
) -> Result<Vec<RecapRecipientRow>> {
    let mut response = state
        .client
        .post(format!(
            "{}/rest/v1/rpc/list_session_share_recap_recipients",
            state.config.supabase_url
        ))
        .header("apikey", &state.config.supabase_service_role_key)
        .bearer_auth(&auth.token)
        .json(&ListRecapRecipientsRequest {
            p_share_id: share_id,
            p_emails: recipients,
        })
        .send()
        .await
        .map_err(|error| {
            tracing::warn!(%error, "recap recipient lookup failed");
            SyncError::RecapEmailUnavailable
        })?;
    let status = response.status();
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|error| {
        tracing::warn!(%error, "recap recipient response failed");
        SyncError::RecapEmailUnavailable
    })? {
        if bytes.len().saturating_add(chunk.len()) > MAX_ACCESS_LIST_RESPONSE_BYTES {
            return Err(SyncError::RecapEmailUnavailable);
        }
        bytes.extend_from_slice(&chunk);
    }
    if !status.is_success() {
        return Err(SyncError::SharedNoteNotFound);
    }
    serde_json::from_slice(&bytes).map_err(|error| {
        tracing::warn!(%error, "recap recipient response was invalid");
        SyncError::RecapEmailUnavailable
    })
}

#[derive(serde::Serialize)]
struct ListRecapRecipientsRequest<'a> {
    p_share_id: &'a str,
    p_emails: &'a [String],
}

#[derive(serde::Deserialize)]
struct RecapRecipientRow {
    email: String,
}

async fn list_session_share_access_as_user(
    state: &SharedNotesState,
    auth: &AuthContext,
    share_id: &str,
) -> Result<Vec<SessionShareAccessRow>> {
    let mut response = state
        .client
        .post(format!(
            "{}/rest/v1/rpc/list_session_share_access",
            state.config.supabase_url
        ))
        .header("apikey", &state.config.supabase_service_role_key)
        .bearer_auth(&auth.token)
        .json(&ListSessionShareAccessRequest {
            p_share_id: share_id,
        })
        .send()
        .await
        .map_err(|error| {
            tracing::warn!(%error, "shared-note access verification failed");
            SyncError::InvitationEmailUnavailable
        })?;
    let status = response.status();
    if response
        .content_length()
        .is_some_and(|length| length > MAX_ACCESS_LIST_RESPONSE_BYTES as u64)
    {
        return Err(SyncError::InvitationEmailUnavailable);
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|error| {
        tracing::warn!(%error, "shared-note access verification response failed");
        SyncError::InvitationEmailUnavailable
    })? {
        if bytes.len().saturating_add(chunk.len()) > MAX_ACCESS_LIST_RESPONSE_BYTES {
            return Err(SyncError::InvitationEmailUnavailable);
        }
        bytes.extend_from_slice(&chunk);
    }
    if !status.is_success() {
        return Err(SyncError::SharedNoteNotFound);
    }
    serde_json::from_slice(&bytes).map_err(|error| {
        tracing::warn!(%error, "shared-note access verification response was invalid");
        SyncError::InvitationEmailUnavailable
    })
}

async fn list_workspace_invitations_as_user(
    state: &SharedNotesState,
    auth: &AuthContext,
    workspace_id: &str,
) -> Result<Vec<WorkspaceInvitationRow>> {
    let mut response = state
        .client
        .post(format!(
            "{}/rest/v1/rpc/list_workspace_invitations",
            state.config.supabase_url
        ))
        .header("apikey", &state.config.supabase_service_role_key)
        .bearer_auth(&auth.token)
        .json(&ListWorkspaceInvitationsRequest {
            p_workspace_id: workspace_id,
        })
        .send()
        .await
        .map_err(|error| {
            tracing::warn!(%error, "workspace invitation verification failed");
            SyncError::InvitationEmailUnavailable
        })?;
    let status = response.status();
    if response
        .content_length()
        .is_some_and(|length| length > MAX_ACCESS_LIST_RESPONSE_BYTES as u64)
    {
        return Err(SyncError::InvitationEmailUnavailable);
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|error| {
        tracing::warn!(%error, "workspace invitation verification response failed");
        SyncError::InvitationEmailUnavailable
    })? {
        if bytes.len().saturating_add(chunk.len()) > MAX_ACCESS_LIST_RESPONSE_BYTES {
            return Err(SyncError::InvitationEmailUnavailable);
        }
        bytes.extend_from_slice(&chunk);
    }
    if !status.is_success() {
        return Err(SyncError::SharedNoteNotFound);
    }
    serde_json::from_slice(&bytes).map_err(|error| {
        tracing::warn!(%error, "workspace invitation verification response was invalid");
        SyncError::InvitationEmailUnavailable
    })
}

#[derive(serde::Serialize)]
struct ListWorkspaceInvitationsRequest<'a> {
    p_workspace_id: &'a str,
}

#[derive(serde::Deserialize)]
struct WorkspaceInvitationRow {
    invitation_id: String,
    invitee_email: String,
    accepted_at: Option<String>,
    revoked_at: Option<String>,
    expires_at: String,
}

async fn get_session_share_workspace_slug_as_user(
    state: &SharedNotesState,
    auth: &AuthContext,
    share_id: &str,
) -> Result<Option<String>> {
    let mut response = state
        .client
        .post(format!(
            "{}/rest/v1/rpc/get_session_share_workspace_slug",
            state.config.supabase_url
        ))
        .header("apikey", &state.config.supabase_service_role_key)
        .bearer_auth(&auth.token)
        .json(&GetSessionShareWorkspaceSlugRequest {
            p_share_id: share_id,
        })
        .send()
        .await
        .map_err(|error| {
            tracing::warn!(%error, "shared-note workspace subdomain lookup failed");
            SyncError::InvitationEmailUnavailable
        })?;
    let status = response.status();
    if response
        .content_length()
        .is_some_and(|length| length > 1024)
    {
        return Err(SyncError::InvitationEmailUnavailable);
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|error| {
        tracing::warn!(%error, "shared-note workspace subdomain response failed");
        SyncError::InvitationEmailUnavailable
    })? {
        if bytes.len().saturating_add(chunk.len()) > 1024 {
            return Err(SyncError::InvitationEmailUnavailable);
        }
        bytes.extend_from_slice(&chunk);
    }
    if !status.is_success() {
        return Err(SyncError::SharedNoteNotFound);
    }
    let mut rows: Vec<SessionShareWorkspaceSlugRow> =
        serde_json::from_slice(&bytes).map_err(|error| {
            tracing::warn!(%error, "shared-note workspace subdomain response was invalid");
            SyncError::InvitationEmailUnavailable
        })?;
    if rows.len() != 1 {
        return Err(SyncError::InvitationEmailUnavailable);
    }
    Ok(rows.pop().and_then(|row| row.workspace_share_slug))
}

#[derive(serde::Serialize)]
struct GetSessionShareWorkspaceSlugRequest<'a> {
    p_share_id: &'a str,
}

#[derive(serde::Deserialize)]
struct SessionShareWorkspaceSlugRow {
    workspace_share_slug: Option<String>,
}

fn workspace_share_origin(slug: Option<&str>) -> Result<String> {
    let Some(slug) = slug else {
        return Ok("https://anarlog.so".to_string());
    };
    let reserved = [
        "admin", "api", "app", "assets", "auth", "cdn", "dev", "docs", "mail", "staging", "static",
        "status", "support", "www",
    ];
    if !(3..=63).contains(&slug.len())
        || !slug
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        || !slug
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        || !slug
            .as_bytes()
            .last()
            .is_some_and(u8::is_ascii_alphanumeric)
        || reserved.contains(&slug)
    {
        return Err(SyncError::InvitationEmailUnavailable);
    }
    Ok(format!("https://{slug}.anarlog.so"))
}
