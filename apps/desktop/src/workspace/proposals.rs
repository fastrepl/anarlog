use std::sync::Arc;

use anlg_db_execute::TransactionStatement;
use desktop_runtime::{
    CancellationToken, DocumentId, DocumentSnapshot, MAX_DOCUMENT_BYTES, Result, RuntimeHandle,
    SaveDocument, ServiceError, SessionId,
};
use serde_json::{Value, json};

use crate::meeting::{model::failure, store::statement};

pub const MEMO: &str = "memo_replace";
pub const SUMMARY: &str = "summary_replace";
pub const SUMMARY_CREATE: &str = "summary_create";

#[derive(Clone, Debug, PartialEq)]
pub struct Proposal {
    pub id: Arc<str>,
    pub session_id: Arc<str>,
    pub kind: Arc<str>,
    pub target_id: Arc<str>,
    pub base_updated_at: Arc<str>,
    pub current: Arc<str>,
    pub proposed: Arc<str>,
    pub status: Arc<str>,
    pub source: Arc<str>,
}

impl Proposal {
    pub fn memo(&self) -> bool {
        self.kind.as_ref() == MEMO
    }

    fn decode(row: &Value) -> Self {
        let text = |key: &str| Arc::<str>::from(row[key].as_str().unwrap_or_default());
        Self {
            id: text("id"),
            session_id: text("session_id"),
            kind: text("kind"),
            target_id: text("target_id"),
            base_updated_at: text("base_updated_at"),
            current: text("current_markdown"),
            proposed: text("proposed_markdown"),
            status: text("status"),
            source: text("source"),
        }
    }
}

pub struct NewProposal {
    pub id: Arc<str>,
    pub session_id: Arc<str>,
    pub kind: &'static str,
    pub target_id: Arc<str>,
    pub current: String,
    pub proposed: String,
}

const COLUMNS: &str = "SELECT id, session_id, kind, target_id, base_updated_at, current_markdown, proposed_markdown, status, source FROM session_proposals";

async fn rows(runtime: &RuntimeHandle, sql: String, params: Vec<Value>) -> Result<Vec<Value>> {
    runtime
        .read(CancellationToken::new(), move |services| async move {
            services
                .executor
                .execute(sql, params)
                .await
                .map_err(failure)
        })?
        .receive()
        .await
}

pub async fn load(runtime: &RuntimeHandle, id: Arc<str>) -> Result<Option<Proposal>> {
    Ok(rows(
        runtime,
        format!("{COLUMNS} WHERE id = ? LIMIT 1"),
        vec![json!(id)],
    )
    .await?
    .first()
    .map(Proposal::decode))
}

pub async fn pending(runtime: &RuntimeHandle, session: Arc<str>) -> Result<Vec<Proposal>> {
    Ok(rows(
        runtime,
        format!(
            "{COLUMNS} WHERE session_id = ? AND status = 'pending' ORDER BY created_at DESC, id DESC"
        ),
        vec![json!(session)],
    )
    .await?
    .iter()
    .map(Proposal::decode)
    .collect())
}

async fn target_updated_at(
    runtime: &RuntimeHandle,
    target: &str,
    session: &str,
) -> Result<Option<String>> {
    let target = if target.is_empty() { session } else { target };
    Ok(rows(
        runtime,
        "SELECT updated_at FROM session_documents WHERE id = ? AND session_id = ? AND deleted_at IS NULL LIMIT 1".into(),
        vec![json!(target), json!(session)],
    )
    .await?
    .first()
    .and_then(|row| row["updated_at"].as_str().map(str::to_owned)))
}

async fn base_updated_at(runtime: &RuntimeHandle, proposal: &NewProposal) -> Result<Arc<str>> {
    Ok(
        target_updated_at(runtime, &proposal.target_id, &proposal.session_id)
            .await?
            .unwrap_or_default()
            .into(),
    )
}

pub async fn persist_chat(runtime: &RuntimeHandle, proposal: NewProposal) -> Result<()> {
    let base = base_updated_at(runtime, &proposal).await?;
    insert(runtime, proposal, &base, "pending").await
}

pub async fn persist_pending(
    runtime: &RuntimeHandle,
    proposal: NewProposal,
    base: &str,
) -> Result<()> {
    insert(runtime, proposal, base, "pending").await
}

async fn insert(
    runtime: &RuntimeHandle,
    proposal: NewProposal,
    base: &str,
    status: &'static str,
) -> Result<()> {
    let base = base.to_owned();
    runtime
        .submit(move |services| async move {
            services
                .executor
                .execute(
                    "INSERT INTO session_proposals (id, session_id, kind, target_id, base_updated_at, current_markdown, proposed_markdown, status, source) VALUES (?, ?, ?, ?, ?, ?, ?, ?, 'chat')".into(),
                    vec![
                        json!(proposal.id),
                        json!(proposal.session_id),
                        json!(proposal.kind),
                        json!(proposal.target_id),
                        json!(base),
                        json!(proposal.current),
                        json!(proposal.proposed),
                        json!(status),
                    ],
                )
                .await
                .map_err(failure)?;
            Ok(())
        })?
        .receive()
        .await
}

#[derive(Clone, Debug)]
pub struct Applied {
    pub before: DocumentSnapshot,
    pub after: DocumentSnapshot,
}

pub async fn apply(runtime: &RuntimeHandle, id: Arc<str>) -> Result<Option<Applied>> {
    let proposal = load(runtime, id.clone())
        .await?
        .ok_or_else(|| failure("Proposal not found"))?;
    match proposal.status.as_ref() {
        "applied" => return Ok(None),
        "pending" => {}
        status => return Err(failure(format!("Proposal is {status}"))),
    }
    if proposal.kind.as_ref() == SUMMARY_CREATE {
        return create_summary(runtime, &proposal).await.map(|()| None);
    }
    let target = if proposal.target_id.is_empty() {
        &proposal.session_id
    } else {
        &proposal.target_id
    };
    let stored = runtime
        .load_document(
            DocumentId(target.clone()),
            Some(SessionId(proposal.session_id.clone())),
            CancellationToken::new(),
        )?
        .receive()
        .await?;
    let base = match stored {
        Some(base) => {
            if base.updated_at != proposal.base_updated_at {
                return Err(stale());
            }
            base
        }
        None if proposal.memo() => {
            let session = SessionId(proposal.session_id.clone());
            runtime
                .open_session(session.clone(), CancellationToken::new())?
                .receive()
                .await?
                .note
                .unwrap_or_else(|| DocumentSnapshot::unsaved_note(session))
        }
        None => return Err(failure("Summary not found")),
    };
    if !matches!(base.body_format.as_ref(), "prosemirror_json" | "markdown") {
        return Err(ServiceError::Unsupported(
            "Document format is read-only.".into(),
        ));
    }
    let body = proposed_body(&proposal)?;
    let before = base.clone();
    let after = runtime
        .submit(move |services| async move {
            let saved_at: Arc<str> = chrono::Utc::now()
                .format("%Y-%m-%dT%H:%M:%S%.3fZ")
                .to_string()
                .into();
            let save = if base.is_unsaved() {
                statement(
                    "INSERT INTO session_documents (id, workspace_id, session_id, kind, body_format, body, created_by, updated_by, created_at, updated_at) SELECT ?1, workspace_id, id, 'note', 'prosemirror_json', ?2, owner_user_id, owner_user_id, ?4, ?4 FROM sessions WHERE id = ?3 AND deleted_at IS NULL AND NOT EXISTS (SELECT 1 FROM session_documents WHERE session_id = sessions.id AND kind = 'note' AND deleted_at IS NULL) ON CONFLICT(id) DO UPDATE SET kind = 'note', body_format = excluded.body_format, body = excluded.body, updated_by = excluded.updated_by, updated_at = excluded.updated_at, deleted_at = NULL WHERE session_documents.deleted_at IS NOT NULL AND session_documents.session_id = excluded.session_id",
                    vec![json!(base.id), json!(body), json!(base.session_id), json!(saved_at)],
                    Some(1),
                )
            } else {
                statement(
                    "UPDATE session_documents SET body = ?, body_format = 'prosemirror_json', updated_at = ? WHERE id = ? AND session_id = ? AND body = ? AND body_format = ? AND updated_at = ? AND deleted_at IS NULL AND EXISTS (SELECT 1 FROM sessions WHERE id = session_documents.session_id AND deleted_at IS NULL)",
                    vec![
                        json!(body),
                        json!(saved_at),
                        json!(base.id),
                        json!(base.session_id),
                        json!(base.body),
                        json!(base.body_format),
                        json!(base.updated_at),
                    ],
                    Some(1),
                )
            };
            services
                .executor
                .execute_transaction(vec![save, mark_applied(&id)])
                .await
                .map_err(apply_error)?;
            Ok(DocumentSnapshot {
                observed_seq: Some(services.observe_document(&base.id, &base.session_id)),
                body_format: "prosemirror_json".into(),
                body,
                updated_at: saved_at,
                ..base
            })
        })?
        .receive()
        .await?;
    Ok(Some(Applied { before, after }))
}

fn proposed_body(proposal: &Proposal) -> Result<Arc<str>> {
    let body = anlg_tiptap::md_to_tiptap_json(&proposal.proposed)
        .map_err(failure)?
        .to_string();
    if body.len() > MAX_DOCUMENT_BYTES {
        return Err(ServiceError::Unsupported(
            "Document exceeds the 16 MiB save limit; original preserved.".into(),
        ));
    }
    Ok(body.into())
}

fn mark_applied(id: &str) -> TransactionStatement {
    statement(
        "UPDATE session_proposals SET status = 'applied', updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now') WHERE id = ? AND status = 'pending'",
        vec![json!(id)],
        Some(1),
    )
}

fn apply_error(error: anlg_db_execute::Error) -> ServiceError {
    match error {
        anlg_db_execute::Error::UnexpectedRowsAffected { .. } => stale(),
        error => failure(error),
    }
}

pub async fn apply_direct(
    runtime: &RuntimeHandle,
    proposal: NewProposal,
    base: &str,
    base_body: &str,
) -> Result<Applied> {
    let before = runtime
        .load_document(
            DocumentId(proposal.target_id.clone()),
            Some(SessionId(proposal.session_id.clone())),
            CancellationToken::new(),
        )?
        .receive()
        .await?
        .ok_or_else(|| failure("Summary not found"))?;
    if base.is_empty() || before.updated_at.as_ref() != base || before.body.as_ref() != base_body {
        return Err(stale());
    }
    let body: Arc<str> = anlg_tiptap::md_to_tiptap_json(&proposal.proposed)
        .map_err(failure)?
        .to_string()
        .into();
    let after = runtime
        .save_document(SaveDocument {
            base: before.clone(),
            body,
        })?
        .receive()
        .await
        .map_err(|error| match error {
            ServiceError::Conflict => stale(),
            error => error,
        })?;
    crate::log_err!(insert(runtime, proposal, base, "applied").await);
    Ok(Applied { before, after })
}

pub async fn revert(runtime: &RuntimeHandle, applied: &Applied) -> Result<()> {
    let current = runtime
        .load_document(
            applied.after.id.clone(),
            Some(applied.after.session_id.clone()),
            CancellationToken::new(),
        )?
        .receive()
        .await?
        .ok_or_else(|| failure("Summary not found"))?;
    if current.updated_at != applied.after.updated_at || current.body != applied.after.body {
        return Err(newer_edits());
    }
    let body = if applied.before.body_format.as_ref() == "markdown" {
        anlg_tiptap::md_to_tiptap_json(&applied.before.body)
            .map_err(failure)?
            .to_string()
            .into()
    } else {
        applied.before.body.clone()
    };
    runtime
        .save_document(SaveDocument {
            base: applied.after.clone(),
            body,
        })?
        .receive()
        .await
        .map_err(|error| match error {
            ServiceError::Conflict => newer_edits(),
            error => error,
        })?;
    Ok(())
}

pub fn newer_edits() -> ServiceError {
    failure(
        "Couldn't undo this change. The summary has newer edits; its version history keeps earlier versions.",
    )
}

async fn create_summary(runtime: &RuntimeHandle, proposal: &Proposal) -> Result<()> {
    if proposal.target_id.is_empty() {
        return Err(failure("Summary not found"));
    }
    let body = proposed_body(proposal)?;
    let (proposal_id, id, session) = (
        proposal.id.clone(),
        proposal.target_id.clone(),
        proposal.session_id.clone(),
    );
    runtime
        .submit(move |services| async move {
            services
                .executor
                .execute_transaction(vec![
                    statement(
                        "INSERT INTO session_documents (id, session_id, workspace_id, kind, title, body_format, body) SELECT ?, id, workspace_id, 'summary', 'Summary', 'prosemirror_json', ? FROM sessions WHERE id = ? AND deleted_at IS NULL AND NOT EXISTS (SELECT 1 FROM session_documents WHERE session_id = sessions.id AND kind IN ('summary', 'template_output') AND deleted_at IS NULL)",
                        vec![json!(id), json!(body), json!(session)],
                        Some(1),
                    ),
                    mark_applied(&proposal_id),
                ])
                .await
                .map_err(apply_error)?;
            Ok(())
        })?
        .receive()
        .await
}

fn stale() -> ServiceError {
    failure("This proposal is stale. The meeting changed after it was created.")
}

pub async fn decline(runtime: &RuntimeHandle, id: Arc<str>) -> Result<()> {
    runtime
        .submit(move |services| async move {
            services
                .executor
                .execute(
                    "UPDATE session_proposals SET status = 'declined', updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now') WHERE id = ? AND status = 'pending'".into(),
                    vec![json!(id)],
                )
                .await
                .map_err(failure)?;
            Ok(())
        })?
        .receive()
        .await
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn sql(runtime: &RuntimeHandle, sql: &'static str) {
        runtime
            .submit(move |services| async move {
                services
                    .executor
                    .execute_transaction(vec![statement(sql, vec![], None)])
                    .await
                    .map_err(failure)
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn apply_replaces_the_target_once_and_refuses_stale_or_declined_proposals() {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("proposals.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();
        sql(
            &runtime,
            "INSERT INTO sessions (id, title) VALUES ('s', 'Sync')",
        )
        .await;
        sql(&runtime, r#"INSERT INTO session_documents (id, session_id, kind, title, body, updated_at) VALUES ('d', 's', 'summary', 'Summary', '{"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"Old"}]}]}', '2026-11-01T00:00:00.000Z')"#).await;
        let propose = |id: &'static str| NewProposal {
            id: id.into(),
            session_id: "s".into(),
            kind: SUMMARY,
            target_id: "d".into(),
            current: "Old".into(),
            proposed: format!("New from {id}"),
        };
        persist_chat(&runtime, propose("p1")).await.unwrap();
        persist_chat(&runtime, propose("p2")).await.unwrap();
        persist_chat(&runtime, propose("p3")).await.unwrap();
        assert_eq!(pending(&runtime, "s".into()).await.unwrap().len(), 3);

        decline(&runtime, "p3".into()).await.unwrap();
        apply(&runtime, "p1".into()).await.unwrap();
        apply(&runtime, "p1".into()).await.unwrap();
        let stale = apply(&runtime, "p2".into()).await.unwrap_err().to_string();
        assert!(stale.contains("stale"), "{stale}");
        let declined = apply(&runtime, "p3".into()).await.unwrap_err().to_string();
        assert_eq!(declined, "Proposal is declined");

        let body = rows(
            &runtime,
            "SELECT body FROM session_documents WHERE id = 'd'".into(),
            vec![],
        )
        .await
        .unwrap()[0]["body"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(body.contains("New from p1"), "{body}");
        let left = pending(&runtime, "s".into()).await.unwrap();
        assert_eq!(
            left.iter().map(|p| p.id.as_ref()).collect::<Vec<_>>(),
            ["p2"]
        );
        runtime.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn apply_refuses_a_proposal_after_the_summary_is_edited() {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("proposals.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();
        sql(
            &runtime,
            "INSERT INTO sessions (id, title) VALUES ('s', 'Sync')",
        )
        .await;
        sql(&runtime, r#"INSERT INTO session_documents (id, session_id, kind, title, body, updated_at) VALUES ('d', 's', 'summary', 'Summary', '{"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"Old"}]}]}', '2026-11-01T00:00:00.000Z')"#).await;
        persist_chat(
            &runtime,
            NewProposal {
                id: "p".into(),
                session_id: "s".into(),
                kind: SUMMARY,
                target_id: "d".into(),
                current: "Old".into(),
                proposed: "From the agent".into(),
            },
        )
        .await
        .unwrap();

        let base = runtime
            .load_document(
                DocumentId("d".into()),
                Some(SessionId("s".into())),
                CancellationToken::new(),
            )
            .unwrap()
            .receive()
            .await
            .unwrap()
            .unwrap();
        runtime
            .save_document(SaveDocument {
                base,
                body: r#"{"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"Edited by hand"}]}]}"#.into(),
            })
            .unwrap()
            .receive()
            .await
            .unwrap();

        let stale = apply(&runtime, "p".into()).await.unwrap_err().to_string();
        assert!(stale.contains("stale"), "{stale}");
        let body = rows(
            &runtime,
            "SELECT body FROM session_documents WHERE id = 'd'".into(),
            vec![],
        )
        .await
        .unwrap()[0]["body"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(body.contains("Edited by hand"), "{body}");
        assert_eq!(pending(&runtime, "s".into()).await.unwrap().len(), 1);
        runtime.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn a_failed_status_write_leaves_the_document_unchanged_and_the_edit_still_applies() {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("proposals.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();
        sql(
            &runtime,
            "INSERT INTO sessions (id, title) VALUES ('s', 'Sync'), ('empty', 'Empty memo')",
        )
        .await;
        sql(&runtime, r#"INSERT INTO session_documents (id, session_id, kind, title, body, updated_at) VALUES ('d', 's', 'summary', 'Summary', '{"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"Old"}]}]}', '2026-11-01T00:00:00.000Z'), ('s', 's', 'note', '', '{"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"Old"}]}]}', '2026-11-01T00:00:00.000Z')"#).await;
        for (id, session, kind, target) in [
            ("summary", "s", SUMMARY, "d"),
            ("memo", "s", MEMO, "s"),
            ("unsaved-memo", "empty", MEMO, "empty"),
        ] {
            let proposal = NewProposal {
                id: id.into(),
                session_id: session.into(),
                kind,
                target_id: target.into(),
                current: "Old".into(),
                proposed: "From the agent".into(),
            };
            persist_chat(&runtime, proposal).await.unwrap();
            let document = || {
                rows(
                    &runtime,
                    "SELECT * FROM session_documents WHERE id = ?".into(),
                    vec![json!(target)],
                )
            };
            let before = document().await.unwrap();
            sql(&runtime, "CREATE TRIGGER fail_status BEFORE UPDATE OF status ON session_proposals BEGIN SELECT RAISE(ABORT, 'status write failed'); END").await;
            let error = apply(&runtime, id.into()).await.unwrap_err().to_string();
            assert!(error.contains("status write failed"), "{id}: {error}");
            assert_eq!(document().await.unwrap(), before, "{id}");
            sql(&runtime, "DROP TRIGGER fail_status").await;

            let applied = apply(&runtime, id.into()).await.unwrap().unwrap();
            let after = document().await.unwrap();
            assert_eq!(after[0]["body"], json!(applied.after.body), "{id}");
            assert!(applied.after.body.contains("From the agent"), "{id}");
            let proposal = load(&runtime, id.into()).await.unwrap().unwrap();
            assert_eq!(proposal.status.as_ref(), "applied", "{id}");
        }
        runtime.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn revert_restores_the_replaced_summary_only_while_the_edit_is_the_latest() {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("proposals.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();
        sql(
            &runtime,
            "INSERT INTO sessions (id, title) VALUES ('s', 'Sync')",
        )
        .await;
        let original = r#"{"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","marks":[{"type":"bold"}],"text":"Old"}]}]}"#;
        sql(&runtime, r#"INSERT INTO session_documents (id, session_id, kind, title, body, updated_at) VALUES ('d', 's', 'summary', 'Summary', '{"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","marks":[{"type":"bold"}],"text":"Old"}]}]}', '2026-11-01T00:00:00.000Z')"#).await;
        let body = || async {
            rows(
                &runtime,
                "SELECT body FROM session_documents WHERE id = 'd'".into(),
                vec![],
            )
            .await
            .unwrap()[0]["body"]
                .as_str()
                .unwrap()
                .to_owned()
        };
        let propose = |id: &'static str| NewProposal {
            id: id.into(),
            session_id: "s".into(),
            kind: SUMMARY,
            target_id: "d".into(),
            current: "**Old**".into(),
            proposed: format!("New from {id}"),
        };

        persist_chat(&runtime, propose("p1")).await.unwrap();
        let applied = apply(&runtime, "p1".into()).await.unwrap().unwrap();
        assert!(apply(&runtime, "p1".into()).await.unwrap().is_none());
        assert!(body().await.contains("New from p1"));
        revert(&runtime, &applied).await.unwrap();
        assert_eq!(body().await, original);

        persist_chat(&runtime, propose("p2")).await.unwrap();
        let applied = apply(&runtime, "p2".into()).await.unwrap().unwrap();
        let base = runtime
            .load_document(
                DocumentId("d".into()),
                Some(SessionId("s".into())),
                CancellationToken::new(),
            )
            .unwrap()
            .receive()
            .await
            .unwrap()
            .unwrap();
        runtime
            .save_document(SaveDocument {
                base,
                body: r#"{"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"Edited by hand"}]}]}"#.into(),
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
        let refused = revert(&runtime, &applied).await.unwrap_err().to_string();
        assert!(refused.contains("newer edits"), "{refused}");
        assert!(body().await.contains("Edited by hand"));
        runtime.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn apply_creates_a_first_summary_once_and_refuses_when_one_exists() {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("proposals.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();
        sql(
            &runtime,
            "INSERT INTO sessions (id, title) VALUES ('s', 'Sync')",
        )
        .await;
        sql(&runtime, r#"INSERT INTO session_documents (id, session_id, kind, title, body, updated_at) VALUES ('s', 's', 'note', '', '{"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"Memo"}]}]}', '2026-11-01T00:00:00.000Z')"#).await;
        sql(&runtime, "INSERT INTO session_proposals (id, session_id, kind, target_id, proposed_markdown, source) VALUES ('p1', 's', 'summary_create', 'new-1', '## Decisions

- Ship Friday', 'mcp'), ('p2', 's', 'summary_create', 'new-2', 'Second draft', 'mcp'), ('p3', 's', 'summary_create', 'new-3', 'Third draft', 'mcp')").await;

        decline(&runtime, "p3".into()).await.unwrap();
        apply(&runtime, "p1".into()).await.unwrap();
        apply(&runtime, "p1".into()).await.unwrap();
        let stale = apply(&runtime, "p2".into()).await.unwrap_err().to_string();
        assert!(stale.contains("stale"), "{stale}");

        let documents = rows(
            &runtime,
            "SELECT id, kind, title, body_format, body FROM session_documents WHERE session_id = 's' ORDER BY id".into(),
            vec![],
        )
        .await
        .unwrap();
        assert_eq!(documents.len(), 2, "{documents:?}");
        assert_eq!(documents[0]["id"], "new-1");
        assert_eq!(documents[0]["kind"], "summary");
        assert_eq!(documents[0]["title"], "Summary");
        assert_eq!(documents[0]["body_format"], "prosemirror_json");
        assert!(
            documents[0]["body"]
                .as_str()
                .unwrap()
                .contains("Ship Friday")
        );
        assert!(documents[1]["body"].as_str().unwrap().contains("Memo"));
        let statuses = rows(
            &runtime,
            "SELECT id, status FROM session_proposals ORDER BY id".into(),
            vec![],
        )
        .await
        .unwrap()
        .iter()
        .map(|row| row["status"].as_str().unwrap().to_owned())
        .collect::<Vec<_>>();
        assert_eq!(statuses, ["applied", "pending", "declined"]);
        decline(&runtime, "p2".into()).await.unwrap();
        assert!(pending(&runtime, "s".into()).await.unwrap().is_empty());
        runtime.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn apply_refuses_an_oversized_first_summary_without_writing() {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("proposals.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();
        sql(
            &runtime,
            "INSERT INTO sessions (id, title) VALUES ('s', 'Sync')",
        )
        .await;
        let proposed = "a".repeat(MAX_DOCUMENT_BYTES);
        runtime
            .submit(move |services| async move {
                services
                    .executor
                    .execute(
                        "INSERT INTO session_proposals (id, session_id, kind, target_id, proposed_markdown, source) VALUES ('p', 's', 'summary_create', 'agent-summary', ?, 'cli')".into(),
                        vec![json!(proposed)],
                    )
                    .await
                    .map_err(failure)?;
                Ok(())
            })
            .unwrap()
            .receive()
            .await
            .unwrap();

        let error = apply(&runtime, "p".into()).await.unwrap_err().to_string();
        assert!(error.contains("16 MiB"), "{error}");
        let summaries = rows(
            &runtime,
            "SELECT id FROM session_documents WHERE session_id = 's'".into(),
            vec![],
        )
        .await
        .unwrap();
        assert!(summaries.is_empty(), "{summaries:?}");
        assert_eq!(pending(&runtime, "s".into()).await.unwrap().len(), 1);
        runtime.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn apply_refuses_a_first_summary_after_summary_generation_creates_one() {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("proposals.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();
        sql(
            &runtime,
            "INSERT INTO sessions (id, title) VALUES ('s', 'Sync')",
        )
        .await;
        sql(&runtime, "INSERT INTO session_proposals (id, session_id, kind, target_id, proposed_markdown, source) VALUES ('p', 's', 'summary_create', 'agent-summary', 'From the agent', 'mcp')").await;

        let (base, _) = crate::meeting::context::load_summary(
            &runtime,
            SessionId("s".into()),
            None,
            Some(None),
            false,
        )
        .await
        .unwrap()
        .unwrap();
        runtime
            .save_document(SaveDocument {
                base,
                body: r#"{"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"Generated"}]}]}"#.into(),
            })
            .unwrap()
            .receive()
            .await
            .unwrap();

        let stale = apply(&runtime, "p".into()).await.unwrap_err().to_string();
        assert!(stale.contains("stale"), "{stale}");
        let summaries = rows(
            &runtime,
            "SELECT id, body FROM session_documents WHERE session_id = 's' AND kind IN ('summary', 'template_output')".into(),
            vec![],
        )
        .await
        .unwrap();
        assert_eq!(summaries.len(), 1, "{summaries:?}");
        assert_ne!(summaries[0]["id"], "agent-summary");
        assert!(summaries[0]["body"].as_str().unwrap().contains("Generated"));
        assert_eq!(pending(&runtime, "s".into()).await.unwrap().len(), 1);
        runtime.shutdown().await.unwrap();
    }
}
