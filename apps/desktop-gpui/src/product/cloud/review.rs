use std::sync::Arc;

use desktop_runtime::{Result, ServiceError, Services, SessionId};
use futures::future::BoxFuture;
use reqwest::StatusCode;
use serde_json::{Value, json};

use super::{
    CloudServices, Core,
    auth::AuthLease,
    host,
    panels::operation,
    transport::{Response, Transport, failure, first, text},
};
use crate::product::services::{Action, Mutation, Outcome, Request, Scope, Surface};

#[derive(Clone)]
pub struct ConflictReview {
    pub remote_revision: u64,
    pub local_title: String,
    pub remote_title: String,
    pub local_preview: Arc<[String]>,
    pub remote_preview: Arc<[String]>,
}

#[derive(Clone, Copy)]
pub enum ConflictDecision {
    KeepRemote,
    PublishLocal,
}

impl CloudServices {
    pub fn import_recovery_file(&self, request: Request) -> BoxFuture<'static, Result<Outcome>> {
        let this = self.clone();
        Box::pin(async move {
            this.runtime
                .service(move |services| async move {
                    let _guard = this
                        .core
                        .mutations
                        .try_lock()
                        .map_err(|_| ServiceError::Busy)?;
                    let code = host::import_recovery().await?;
                    if request.cancel.is_cancelled() {
                        return Err(ServiceError::Cancelled);
                    }
                    this.core
                        .perform(
                            Surface::CloudSync,
                            &request,
                            Mutation {
                                operation: operation(
                                    Action::ImportRecoveryKey,
                                    "Import recovery key",
                                ),
                                fields: Arc::from([(
                                    Arc::from("recovery_key"),
                                    Arc::from(code.as_str()),
                                )]),
                            },
                            &services,
                        )
                        .await
                })?
                .receive()
                .await
        })
    }

    pub fn conflict_review(
        &self,
        scope: Scope,
    ) -> BoxFuture<'static, Result<Option<ConflictReview>>> {
        let this = self.clone();
        Box::pin(async move {
            this.runtime
                .service(move |services| async move {
                    let lease = this.core.lease(&scope).await?;
                    let session = scope
                        .session_id
                        .as_ref()
                        .ok_or_else(|| failure("Select a meeting"))?;
                    let Some(state) = this.core.share_state(&services, &lease, session).await?
                    else {
                        return Ok(None);
                    };
                    let Some(remote) = state.conflict else {
                        return Ok(None);
                    };
                    let source = this.core.share_source(&services, &lease, &scope).await?;
                    Ok(Some(ConflictReview {
                        remote_revision: remote["contentRevision"]
                            .as_u64()
                            .ok_or_else(|| failure("Invalid remote revision"))?,
                        local_title: source.title,
                        remote_title: text(&remote, "title")?.into(),
                        local_preview: preview(&source.body)?,
                        remote_preview: preview(&remote["body"])?,
                    }))
                })?
                .receive()
                .await
        })
    }

    pub fn resolve_conflict(
        &self,
        scope: Scope,
        reviewed_revision: u64,
        decision: ConflictDecision,
    ) -> BoxFuture<'static, Result<()>> {
        let this = self.clone();
        Box::pin(async move {
            this.runtime
                .service(move |services| async move {
                    let _guard = this
                        .core
                        .mutations
                        .try_lock()
                        .map_err(|_| ServiceError::Busy)?;
                    let lease = this.core.lease(&scope).await?;
                    this.core
                        .resolve_share_conflict(
                            &services,
                            &lease,
                            &scope,
                            reviewed_revision,
                            decision,
                        )
                        .await?;
                    Ok(())
                })?
                .receive()
                .await
        })
    }
}

impl Core {
    pub(super) async fn resolve_share_conflict(
        &self,
        services: &Services,
        lease: &AuthLease,
        scope: &Scope,
        reviewed_revision: u64,
        decision: ConflictDecision,
    ) -> Result<()> {
        let session = scope
            .session_id
            .as_ref()
            .ok_or_else(|| failure("Select a meeting"))?;
        let mut state = self
            .share_state(services, lease, session)
            .await?
            .ok_or(ServiceError::Conflict)?;
        let remote = state.conflict.as_ref().ok_or(ServiceError::Conflict)?;
        if remote["contentRevision"].as_u64() != Some(reviewed_revision) {
            return Err(ServiceError::Conflict);
        }
        if matches!(decision, ConflictDecision::KeepRemote) {
            let expected_revision =
                i64::try_from(reviewed_revision).map_err(|_| failure("Invalid remote revision"))?;
            let response = match self
                .rpc_with(
                    lease,
                    "acknowledge_session_share_web_edits",
                    json!({
                        "p_share_id": state.share_id,
                        "p_expected_content_revision": expected_revision,
                    }),
                    check_acknowledge_response,
                )
                .await
            {
                Ok(response) => response,
                Err(ServiceError::Conflict) => {
                    self.refresh_conflict_snapshot(
                        services,
                        lease,
                        session,
                        &mut state,
                        reviewed_revision,
                    )
                    .await;
                    lease.check()?;
                    return Err(ServiceError::Conflict);
                }
                Err(error) => return Err(error),
            };
            let row = first(&response)?;
            if row["share_id"].as_str() != Some(state.share_id.as_str())
                || row["acknowledged_content_revision"].as_u64() != Some(reviewed_revision)
            {
                self.refresh_conflict_snapshot(
                    services,
                    lease,
                    session,
                    &mut state,
                    reviewed_revision,
                )
                .await;
                lease.check()?;
                return Err(ServiceError::Conflict);
            }
        }
        let remote = state.conflict.as_ref().ok_or(ServiceError::Conflict)?;
        super::shared_view::persist_reviewed_snapshot(
            services.db.pool(),
            super::account(lease)?,
            session,
            &state.workspace_id,
            remote,
            reviewed_revision,
        )
        .await?;
        let remote_title = remote["title"].as_str().unwrap_or_default().to_owned();
        let remote_body = remote["body"].clone();
        state.revision = reviewed_revision;
        state.attachments = remote["attachments"]
            .as_array()
            .cloned()
            .ok_or_else(|| failure("Invalid attachment list"))?;
        state.pending = None;
        state.pending_local_baseline = None;
        state.conflict = None;
        // Keeping the web copy counts as publishing the current local content; publishing the
        // local copy must send it even if it has not changed since the last publish.
        state.source = match decision {
            ConflictDecision::KeepRemote => self
                .draft(services, lease, scope, &state)
                .await
                .ok()
                .as_ref()
                .map(super::sharing::fingerprint),
            ConflictDecision::PublishLocal => None,
        };
        state.kept_web_snapshot = match decision {
            ConflictDecision::KeepRemote => Some(super::sharing::KeptWebSnapshot {
                revision: reviewed_revision,
                title: remote_title,
                body: remote_body,
            }),
            ConflictDecision::PublishLocal => None,
        };
        self.save_share_state(services, lease, session, &state)
            .await?;
        if matches!(decision, ConflictDecision::PublishLocal) {
            self.publish(services, lease, scope, state).await?;
        }
        Ok(())
    }

    async fn refresh_conflict_snapshot(
        &self,
        services: &Services,
        lease: &AuthLease,
        session: &SessionId,
        state: &mut super::sharing::Publication,
        stale_revision: u64,
    ) {
        let response = match self
            .rpc(
                lease,
                "read_my_session_share_snapshot_v2",
                json!({ "p_share_id": state.share_id }),
            )
            .await
        {
            Ok(response) => response,
            Err(error) => {
                tracing::warn!(%error, share_id = %state.share_id, "failed to refresh share conflict snapshot");
                return;
            }
        };
        let Some([row]) = response.as_array().map(Vec::as_slice) else {
            return;
        };
        let snapshot = match super::shared_view::conflict_snapshot_from_row(row, &state.share_id) {
            Ok(snapshot) => snapshot,
            Err(error) => {
                tracing::warn!(%error, share_id = %state.share_id, "refreshed share conflict snapshot was invalid");
                return;
            }
        };
        let Some(fresh_revision) = snapshot["contentRevision"].as_u64() else {
            return;
        };
        if fresh_revision <= stale_revision {
            return;
        }
        if let Ok(account_id) = super::account(lease)
            && let Err(error) =
                super::shared_view::cache_snapshot(services.db.pool(), account_id, row).await
        {
            tracing::warn!(%error, share_id = %state.share_id, "failed to update shared cache during conflict refresh");
        }
        state.conflict = Some(snapshot);
        if let Err(error) = self.save_share_state(services, lease, session, state).await {
            tracing::warn!(%error, share_id = %state.share_id, "failed to save refreshed share conflict snapshot");
        }
    }
}

fn check_acknowledge_response(response: Response) -> Result<Value> {
    if !response.status.is_success()
        && (response.status == StatusCode::CONFLICT
            || response.body["code"].as_str() == Some("40001"))
    {
        return Err(ServiceError::Conflict);
    }
    Transport::checked(response)
}

fn preview(body: &Value) -> Result<Arc<[String]>> {
    let json =
        serde_json::to_string_pretty(body).map_err(|_| failure("Cannot display publication"))?;
    Ok(json
        .lines()
        .flat_map(|line| {
            let chars: Vec<char> = line.chars().collect();
            if chars.is_empty() {
                vec![String::new()]
            } else {
                chars
                    .chunks(160)
                    .map(|chunk| chunk.iter().collect())
                    .collect()
            }
        })
        .collect::<Vec<_>>()
        .into())
}
