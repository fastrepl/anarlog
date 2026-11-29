use std::sync::Arc;

use desktop_runtime::{Result, ServiceError, Services};
use futures::future::BoxFuture;
use serde_json::Value;

use super::{
    CloudServices, Core,
    auth::AuthLease,
    host,
    panels::operation,
    transport::{failure, text},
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
        let remote = state
            .conflict
            .as_ref()
            .cloned()
            .ok_or(ServiceError::Conflict)?;
        if remote["contentRevision"].as_u64() != Some(reviewed_revision) {
            return Err(ServiceError::Conflict);
        }
        let viewer = super::account(lease)?;
        let share_id = state.share_id.clone();
        match decision {
            ConflictDecision::KeepRemote => {
                super::sharing::persist_resolved_snapshot(
                    services,
                    viewer,
                    session,
                    &state.workspace_id,
                    &remote,
                )
                .await?;
                state.revision = reviewed_revision;
                state.attachments = remote["attachments"]
                    .as_array()
                    .cloned()
                    .ok_or_else(|| failure("Invalid attachment list"))?;
                state.pending = None;
                state.conflict = None;
                // Keeping the web copy counts as publishing the current local content so later
                // owner edits resume auto-publishing against the reviewed revision.
                let baseline_hash = match self.share_source(services, lease, scope).await {
                    Ok(source) => {
                        let hash = self
                            .projected_local_hash(
                                services,
                                session,
                                &source.title,
                                &source.body,
                                &state.attachments,
                            )
                            .await;
                        let draft = self.draft(services, lease, scope, &state).await.ok();
                        state.source = draft.as_ref().map(super::sharing::fingerprint);
                        hash
                    }
                    Err(_) => {
                        state.source = None;
                        crate::product::sharing::comments::hash_share_projection(
                            remote["title"].as_str().unwrap_or_default(),
                            &remote["body"],
                        )
                    }
                };
                self.save_share_state(services, lease, session, &state)
                    .await?;
                self.upsert_sync_state(
                    services,
                    viewer,
                    &share_id,
                    session.0.as_ref(),
                    reviewed_revision,
                    &baseline_hash,
                    "clean",
                )
                .await?;
            }
            ConflictDecision::PublishLocal => {
                // Only clear durable conflict state once the desktop publish actually succeeds;
                // a failed or re-conflicted publish must leave auto-publishing blocked.
                state.revision = reviewed_revision;
                state.attachments = remote["attachments"]
                    .as_array()
                    .cloned()
                    .ok_or_else(|| failure("Invalid attachment list"))?;
                state.pending = None;
                state.conflict = None;
                state.source = None;
                self.save_share_state(services, lease, session, &state)
                    .await?;
                self.publish(services, lease, scope, state).await?;
            }
        }
        Ok(())
    }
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
