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
    sharing::{ConflictSource, EditorFlush, MutationSession},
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
                    if request.cancel.is_cancelled() || services.shutdown_requested.is_cancelled() {
                        return Err(ServiceError::Cancelled);
                    }
                    if this.core.mutations.try_lock().is_err() {
                        return Err(ServiceError::Busy);
                    }
                    let code = tokio::select! {
                        biased;
                        _ = request.cancel.cancelled() => return Err(ServiceError::Cancelled),
                        _ = services.shutdown_requested.cancelled() => {
                            return Err(ServiceError::Cancelled);
                        }
                        code = host::import_recovery() => code?,
                    };
                    let guard = this
                        .core
                        .mutations
                        .try_lock()
                        .map_err(|_| ServiceError::Busy)?;
                    if request.cancel.is_cancelled() || services.shutdown_requested.is_cancelled() {
                        return Err(ServiceError::Cancelled);
                    }
                    let mut mutation_session = MutationSession::locked(guard);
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
                            &mut EditorFlush::ok(),
                            &mut mutation_session,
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
                    let mut flush = EditorFlush::run(this.core.host.as_ref(), session).await;
                    let (local_title, local_preview) = match this
                        .core
                        .conflict_source_for_summary(
                            &services,
                            &lease,
                            &scope,
                            state.summary_id.as_deref(),
                            &mut flush,
                        )
                        .await?
                    {
                        ConflictSource::Available(source) => (source.title, preview(&source.body)?),
                        ConflictSource::RecordedSummaryDeleted { title } => (
                            title,
                            Arc::from([String::from(
                                "Original desktop summary is no longer available.",
                            )]),
                        ),
                    };
                    Ok(Some(ConflictReview {
                        remote_revision: remote["contentRevision"]
                            .as_u64()
                            .ok_or_else(|| failure("Invalid remote revision"))?,
                        local_title,
                        remote_title: text(&remote, "title")?.into(),
                        local_preview,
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
        let runtime = self.runtime.clone();
        Box::pin(async move {
            runtime
                .service(move |services| async move {
                    if services.shutdown_requested.is_cancelled() {
                        return Err(ServiceError::Cancelled);
                    }
                    if this.core.mutations.try_lock().is_err() {
                        return Err(ServiceError::Busy);
                    }
                    let ticket = this.core.sync.begin_ticket();
                    let mut flush = if let Some(session) = &scope.session_id {
                        tokio::select! {
                            biased;
                            _ = services.shutdown_requested.cancelled() => {
                                return Err(ServiceError::Cancelled);
                            }
                            _ = ticket.cancelled() => return Err(ServiceError::Cancelled),
                            flush = EditorFlush::run(this.core.host.as_ref(), session) => flush,
                        }
                    } else {
                        EditorFlush::ok()
                    };
                    let guard = this
                        .core
                        .mutations
                        .try_lock()
                        .map_err(|_| ServiceError::Busy)?;
                    if services.shutdown_requested.is_cancelled()
                        || ticket.check(&this.core.sync).is_err()
                    {
                        return Err(ServiceError::Cancelled);
                    }
                    let mut mutation_session = MutationSession::interactive(
                        guard,
                        None,
                        Some(&ticket),
                        scope.account_id.clone(),
                    );
                    let lease = this.core.lease(&scope).await?;
                    let result = this
                        .core
                        .resolve_share_conflict(
                            &services,
                            &lease,
                            &scope,
                            reviewed_revision,
                            decision,
                            &mut flush,
                            &mut mutation_session,
                        )
                        .await;
                    let follow_up = mutation_session.take_auto_publish_follow_up();
                    drop(mutation_session);
                    if let Some(follow_up) = follow_up {
                        this.schedule_auto_publish_follow_up(&services, follow_up, Some(&ticket));
                    }
                    result
                })?
                .receive()
                .await
        })
    }
}

impl Core {
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn resolve_share_conflict<'a>(
        &'a self,
        services: &Services,
        lease: &AuthLease,
        scope: &Scope,
        reviewed_revision: u64,
        decision: ConflictDecision,
        flush: &mut EditorFlush,
        mutation_session: &mut MutationSession<'a>,
    ) -> Result<()> {
        let session = scope
            .session_id
            .as_ref()
            .ok_or_else(|| failure("Select a meeting"))?;
        let viewer = super::account(lease)?.to_owned();
        let initial_state = self
            .share_state(services, lease, session)
            .await?
            .ok_or(ServiceError::Conflict)?;
        let mut share_guard = Some(
            self.share_reconciliation
                .lock(&viewer, &initial_state.share_id)
                .await,
        );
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
        let attachments = remote["attachments"]
            .as_array()
            .cloned()
            .ok_or_else(|| failure("Invalid attachment list"))?;
        match decision {
            ConflictDecision::KeepRemote => {
                // Capture the desktop baseline once BEFORE acknowledging remotely or modifying
                // cache, journal, or sync state so a flush/read failure leaves the conflict intact
                // and both markers agree on the exact same local snapshot.
                let captured_local = match self
                    .conflict_source_for_summary(
                        services,
                        lease,
                        scope,
                        state.summary_id.as_deref(),
                        flush,
                    )
                    .await?
                {
                    ConflictSource::Available(source) => {
                        let projected_body = self
                            .project_local_body(services, session, &source.body, &attachments)
                            .await?;
                        let baseline_hash =
                            crate::product::sharing::comments::hash_share_projection(
                                &source.title,
                                &projected_body,
                            );
                        Some((source, projected_body, baseline_hash))
                    }
                    ConflictSource::RecordedSummaryDeleted { .. } => None,
                };
                let expected_revision = i64::try_from(reviewed_revision)
                    .map_err(|_| failure("Invalid remote revision"))?;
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
                let remote_title = remote["title"].as_str().unwrap_or_default().to_owned();
                let remote_body = remote["body"].clone();
                state.revision = reviewed_revision;
                state.attachments = attachments;
                state.pending = None;
                state.pending_local_baseline = None;
                state.pending_summary_id = None;
                state.conflict = None;
                let baseline_hash = match captured_local {
                    Some((source, projected_body, baseline_hash)) => {
                        let draft =
                            Self::draft_from_projected_body(&source, projected_body, &state)?;
                        state.source = Some(super::sharing::fingerprint(&draft));
                        baseline_hash
                    }
                    None => {
                        state.source = None;
                        crate::product::sharing::comments::hash_share_projection(
                            &remote_title,
                            &remote_body,
                        )
                    }
                };
                state.kept_web_snapshot = Some(super::sharing::KeptWebSnapshot {
                    revision: reviewed_revision,
                    title: remote_title,
                    body: remote_body,
                });
                self.commit_publication_receipt(
                    services,
                    lease,
                    session,
                    &mut state,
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
                self.publish_conflict_resolution_locked(
                    services,
                    lease,
                    scope,
                    state,
                    reviewed_revision,
                    attachments,
                    &mut share_guard,
                    flush,
                    mutation_session,
                )
                .await?;
            }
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
