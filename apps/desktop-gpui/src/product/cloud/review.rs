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
        match decision {
            ConflictDecision::KeepRemote => {
                // Capture the desktop baseline once BEFORE modifying cache, journal, or sync state
                // so a flush/read failure leaves the conflict intact and both markers agree on the
                // exact same local snapshot.
                let source = self.share_source(services, lease, scope).await?;
                let attachments = remote["attachments"]
                    .as_array()
                    .cloned()
                    .ok_or_else(|| failure("Invalid attachment list"))?;
                let projected_body = self
                    .project_local_body(services, session, &source.body, &attachments)
                    .await?;
                let baseline_hash = crate::product::sharing::comments::hash_share_projection(
                    &source.title,
                    &projected_body,
                );
                state.revision = reviewed_revision;
                state.attachments = attachments;
                state.pending = None;
                state.pending_summary_id = None;
                state.conflict = None;
                let draft = Self::draft_from_projected_body(&source, projected_body, &state)?;
                state.source = Some(super::sharing::fingerprint(&draft));
                self.commit_publication_receipt(
                    services,
                    lease,
                    session,
                    &state,
                    &remote,
                    &baseline_hash,
                    true,
                )
                .await?;
            }
            ConflictDecision::PublishLocal => {
                // Keep the reviewed snapshot and retryable mutation intact until the snapshot PUT
                // succeeds; a failed PUT leaves the conflict review retryable, and a newer 409
                // replaces the reviewed snapshot with the newer conflict.
                let attachments = remote["attachments"]
                    .as_array()
                    .cloned()
                    .ok_or_else(|| failure("Invalid attachment list"))?;
                self.publish_conflict_resolution(
                    services,
                    lease,
                    scope,
                    state,
                    reviewed_revision,
                    attachments,
                )
                .await?;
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
