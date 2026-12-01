use std::{
    collections::HashMap,
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use desktop_runtime::{Profile, RuntimeHandle, SessionId};
use futures::future::BoxFuture;
use serde_json::{Value, json};
use tokio::sync::Mutex;
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{body_json, method, path},
};
use zeroize::Zeroizing;

use crate::{
    editor::comment_anchors::CommentAnchor,
    product::{
        cloud::{CloudHost, CloudServices, SecretNames, auth::SecureStore, transport::CloudConfig},
        sharing::comments::{
            AutoPublishOutcome, ManagedShareSnapshotInput, ReconciliationOutcome, WebEditBase,
            WebEditOutcome, hash_share_projection,
        },
    },
};

const ACCOUNT: &str = "180dc97e-633a-4766-9184-799f89db530b";
const SHARE: &str = "73d1e15a-9117-4260-8c78-5081a0c5012e";
const COMMENT_1: &str = "11111111-1111-4111-8111-111111111111";
const COMMENT_2: &str = "22222222-2222-4222-8222-222222222222";
const MUTATION_1: &str = "33333333-3333-4333-8333-333333333333";
const MUTATION_2: &str = "44444444-4444-4444-8444-444444444444";
const ATT_SHARED: &str = "55555555-5555-4555-8555-555555555555";
const ATT_LOCAL: &str = "66666666-6666-4666-8666-666666666666";

#[derive(Clone, Default)]
struct MemoryStore(Arc<Mutex<HashMap<String, Zeroizing<String>>>>);

impl SecureStore for MemoryStore {
    fn read(
        &self,
        key: String,
    ) -> BoxFuture<'static, desktop_runtime::Result<Option<Zeroizing<String>>>> {
        let this = self.clone();
        Box::pin(async move { Ok(this.0.lock().await.get(&key).cloned()) })
    }
    fn write(
        &self,
        key: String,
        value: Zeroizing<String>,
    ) -> BoxFuture<'static, desktop_runtime::Result<()>> {
        let this = self.clone();
        Box::pin(async move {
            this.0.lock().await.insert(key, value);
            Ok(())
        })
    }
    fn remove(&self, key: String) -> BoxFuture<'static, desktop_runtime::Result<()>> {
        let this = self.clone();
        Box::pin(async move {
            this.0.lock().await.remove(&key);
            Ok(())
        })
    }
}

struct FixtureHost;

impl CloudHost for FixtureHost {
    fn open_url(&self, _: reqwest::Url) -> BoxFuture<'static, desktop_runtime::Result<()>> {
        Box::pin(async { Ok(()) })
    }
    fn copy_text(&self, _: Zeroizing<String>) -> BoxFuture<'static, desktop_runtime::Result<()>> {
        Box::pin(async { Ok(()) })
    }
    fn export_recovery(
        &self,
        _: Zeroizing<String>,
    ) -> BoxFuture<'static, desktop_runtime::Result<()>> {
        Box::pin(async { Ok(()) })
    }
    fn flush_editor(&self, _: SessionId) -> BoxFuture<'static, desktop_runtime::Result<()>> {
        Box::pin(async { Ok(()) })
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn session_json(expiry: u64, token: &str) -> Value {
    json!({
        "access_token": token,
        "refresh_token": "fixture-refresh",
        "token_type": "bearer",
        "expires_at": expiry,
        "expires_in": 3600,
        "user": {
            "id": ACCOUNT,
            "email": "fixture@example.invalid",
            "is_anonymous": false,
            "aud": "authenticated",
            "role": "authenticated",
            "app_metadata": {},
            "user_metadata": {},
            "created_at": "2026-01-01T00:00:00Z"
        }
    })
}

fn config(server: &MockServer, namespace: &str) -> CloudConfig {
    CloudConfig {
        supabase: server.uri().parse().unwrap(),
        api: server.uri().parse().unwrap(),
        web: server.uri().parse().unwrap(),
        anon_key: "fixture-anon".into(),
        callback: "anarlog-dev://auth/callback".parse().unwrap(),
        secrets: SecretNames::Sandbox(namespace.into()),
        device_fingerprint: "fixture-device".into(),
        device_name: "Fixture device".into(),
    }
}

async fn fixture_cloud(runtime: &RuntimeHandle, server: &MockServer) -> CloudServices {
    let store = Arc::new(MemoryStore::default());
    store
        .write(
            "fixture:session".into(),
            Zeroizing::new(session_json(now() + 3600, "fixture-token").to_string()),
        )
        .await
        .unwrap();
    CloudServices::new(
        runtime.clone(),
        config(server, "fixture"),
        store,
        Arc::new(FixtureHost),
    )
    .await
    .unwrap()
}

fn doc(text: &str) -> Value {
    json!({
        "type": "doc",
        "content": [{"type": "paragraph", "content": [{"type": "text", "text": text}]}]
    })
}

fn published_snapshot_json(revision: u64, title: &str, body: Value, attachments: Value) -> Value {
    json!({
        "shareId": SHARE,
        "schemaVersion": 1,
        "contentRevision": revision,
        "title": title,
        "body": body,
        "attachments": attachments,
        "webEditable": true,
        "accessVersion": 1,
        "publishedAt": "2026-07-21T12:00:00Z"
    })
}

#[tokio::test]
async fn anchored_and_unanchored_comments_create_list_and_delete() {
    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("comments.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let cloud = fixture_cloud(&runtime, &server).await;

    let anchor = CommentAnchor {
        quote_exact: "ship it".into(),
        quote_prefix: "Let's ".into(),
        quote_suffix: " today".into(),
        from_hint: Some(7),
        to_hint: Some(14),
    };

    // Anchored create sends all 5 p_anchor_* fields non-null.
    let anchored_row = json!({
        "comment_id": COMMENT_1,
        "is_author": true,
        "snapshot_content_revision": 3,
        "body": "Looks great!",
        "anchor_quote_exact": "ship it",
        "anchor_quote_prefix": "Let's ",
        "anchor_quote_suffix": " today",
        "anchor_from_hint": 7,
        "anchor_to_hint": 14,
        "created_at": "2026-07-21T10:00:00Z"
    });
    let create_anchored = Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/create_session_share_comment"))
        .and(body_json(json!({
            "p_share_id": SHARE,
            "p_body": "Looks great!",
            "p_anchor_quote_exact": "ship it",
            "p_anchor_quote_prefix": "Let's ",
            "p_anchor_quote_suffix": " today",
            "p_anchor_from_hint": 7,
            "p_anchor_to_hint": 14
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([anchored_row])))
        .expect(1)
        .mount_as_scoped(&server)
        .await;

    let created_anchored = cloud
        .create_comment(
            SHARE.into(),
            "  Looks great!  ".into(),
            Some(anchor.clone()),
        )
        .await
        .unwrap();
    assert_eq!(created_anchored.comment_id.as_ref(), COMMENT_1);
    assert_eq!(created_anchored.anchor, Some(anchor));
    assert!(created_anchored.is_author);
    drop(create_anchored);

    // Unanchored create sends all 5 p_anchor_* fields explicitly null.
    let unanchored_row = json!({
        "comment_id": COMMENT_2,
        "is_author": false,
        "snapshot_content_revision": 3,
        "body": "General feedback",
        "anchor_quote_exact": null,
        "anchor_quote_prefix": null,
        "anchor_quote_suffix": null,
        "anchor_from_hint": null,
        "anchor_to_hint": null,
        "created_at": "2026-07-21T10:05:00Z"
    });
    let create_unanchored = Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/create_session_share_comment"))
        .and(body_json(json!({
            "p_share_id": SHARE,
            "p_body": "General feedback",
            "p_anchor_quote_exact": null,
            "p_anchor_quote_prefix": null,
            "p_anchor_quote_suffix": null,
            "p_anchor_from_hint": null,
            "p_anchor_to_hint": null
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([unanchored_row])))
        .expect(1)
        .mount_as_scoped(&server)
        .await;

    let created_unanchored = cloud
        .create_comment(SHARE.into(), "General feedback".into(), None)
        .await
        .unwrap();
    assert_eq!(created_unanchored.comment_id.as_ref(), COMMENT_2);
    assert!(created_unanchored.anchor.is_none());
    drop(create_unanchored);

    // Invalid partial hint (only from_hint without to_hint) is rejected before network.
    let invalid = cloud
        .create_comment(
            SHARE.into(),
            "bad".into(),
            Some(CommentAnchor {
                quote_exact: "x".into(),
                quote_prefix: "".into(),
                quote_suffix: "".into(),
                from_hint: Some(1),
                to_hint: None,
            }),
        )
        .await;
    assert!(invalid.is_err());

    // List reverses newest-first server pages into chronological order.
    Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/list_session_share_comments"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!([unanchored_row, anchored_row])),
        )
        .expect(1)
        .mount(&server)
        .await;
    let listed = cloud.list_comments(SHARE.into()).await.unwrap();
    assert_eq!(listed.len(), 2);
    assert_eq!(listed[0].comment_id.as_ref(), COMMENT_1);
    assert!(listed[0].anchor.is_some());
    assert_eq!(listed[1].comment_id.as_ref(), COMMENT_2);
    assert!(listed[1].anchor.is_none());

    // Delete comment calls delete_session_share_comment RPC.
    Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/delete_session_share_comment"))
        .and(body_json(json!({"p_comment_id": COMMENT_1})))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            json!([{"comment_id": COMMENT_1, "deleted_at": "2026-07-21T10:10:00Z"}]),
        ))
        .expect(1)
        .mount(&server)
        .await;
    cloud.delete_comment(COMMENT_1.into()).await.unwrap();

    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn web_edit_cas_saves_and_handles_409_conflict() {
    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("web_edit.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let cloud = fixture_cloud(&runtime, &server).await;

    let initial_body = doc("Initial");
    let attachments = json!([{
        "id": ATT_SHARED,
        "filename": "notes.pdf",
        "contentType": "application/pdf",
        "sizeBytes": 42,
        "sha256": "a".repeat(64)
    }]);

    // Seed shared_session_cache row at revision 2.
    let initial_body_str = initial_body.to_string();
    let attachments_str = attachments.to_string();
    runtime
        .service(move |services| async move {
            sqlx::query(
                "INSERT INTO shared_session_cache
                  (share_id, viewer_user_id, workspace_id, session_id, schema_version, content_revision,
                   title, body_json, attachments_json, capability, manage_access, access_version, web_editable, published_at)
                 VALUES (?, ?, ?, 'remote-session', 1, 2, 'Initial', ?, ?, 'editor', 0, 1, 1, '2026-07-21T10:00:00Z')",
            )
            .bind(SHARE)
            .bind(ACCOUNT)
            .bind(ACCOUNT)
            .bind(initial_body_str)
            .bind(attachments_str)
            .execute(services.db.pool())
            .await
            .unwrap();
            Ok(())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();

    let updated_body = doc("Edited by collaborator");
    let saved_snap =
        published_snapshot_json(3, "Edited title", updated_body.clone(), attachments.clone());

    let save_mock = Mock::given(method("PUT"))
        .and(path(format!("/sync/shares/{SHARE}/web-edit")))
        .and(body_json(json!({
            "baseRevision": 2,
            "mutationId": MUTATION_1,
            "title": "Edited title",
            "body": updated_body,
            "attachmentIds": [ATT_SHARED]
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(saved_snap))
        .expect(1)
        .mount_as_scoped(&server)
        .await;

    let outcome = cloud
        .edit_shared_note_cas(
            SHARE.into(),
            2,
            MUTATION_1.into(),
            "  Edited title  ".into(),
            updated_body.clone(),
            vec![ATT_SHARED.into()],
        )
        .await
        .unwrap();
    match outcome {
        WebEditOutcome::Saved(snapshot) => {
            assert_eq!(snapshot.content_revision, 3);
            assert_eq!(snapshot.title, "Edited title");
        }
        WebEditOutcome::Conflict(_) => panic!("expected saved outcome"),
    }
    drop(save_mock);

    // Verify local cache updated to revision 3.
    let cached_rev: i64 = runtime
        .service(|services| async move {
            Ok(sqlx::query_scalar(
                "SELECT content_revision FROM shared_session_cache WHERE viewer_user_id = ? AND share_id = ?",
            )
            .bind(ACCOUNT)
            .bind(SHARE)
            .fetch_one(services.db.pool())
            .await
            .unwrap())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!(cached_rev, 3);

    // Now simulate a 409 Conflict with a newer revision 4 snapshot.
    let remote_body = doc("Remote concurrent edit");
    let conflict_snap =
        published_snapshot_json(4, "Remote title", remote_body.clone(), attachments);
    let conflict_mock = Mock::given(method("PUT"))
        .and(path(format!("/sync/shares/{SHARE}/web-edit")))
        .and(body_json(json!({
            "baseRevision": 3,
            "mutationId": MUTATION_2,
            "title": "Stale title",
            "body": updated_body,
            "attachmentIds": [ATT_SHARED]
        })))
        .respond_with(ResponseTemplate::new(409).set_body_json(json!({
            "code": "snapshot_conflict",
            "snapshot": conflict_snap
        })))
        .expect(1)
        .mount_as_scoped(&server)
        .await;

    let conflict = cloud
        .edit_shared_note_cas(
            SHARE.into(),
            3,
            MUTATION_2.into(),
            "Stale title".into(),
            updated_body,
            vec![ATT_SHARED.into()],
        )
        .await
        .unwrap();
    match conflict {
        WebEditOutcome::Conflict(snapshot) => {
            assert_eq!(snapshot.content_revision, 4);
            assert_eq!(snapshot.title, "Remote title");
        }
        WebEditOutcome::Saved(_) => panic!("expected conflict outcome"),
    }
    drop(conflict_mock);

    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn reconcile_managed_share_snapshot_imports_clean_web_edits_and_acknowledges() {
    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("reconcile_clean.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let cloud = fixture_cloud(&runtime, &server).await;

    let sha = "b".repeat(64);
    let local_base_doc = json!({
        "type": "doc",
        "content": [
            {"type": "paragraph", "content": [{"type": "text", "text": "Base text"}]},
            {"type": "fileAttachment", "attrs": {"attachmentId": ATT_LOCAL, "name": "deck.pdf"}}
        ]
    });
    let shared_base_doc = json!({
        "type": "doc",
        "content": [
            {"type": "paragraph", "content": [{"type": "text", "text": "Base text"}]},
            {"type": "fileAttachment", "attrs": {"sharedAttachmentId": ATT_SHARED}}
        ]
    });
    let web_edited_doc = json!({
        "type": "doc",
        "content": [
            {"type": "paragraph", "content": [{"type": "text", "text": "Collaborator web edit"}]},
            {"type": "fileAttachment", "attrs": {"sharedAttachmentId": ATT_SHARED}}
        ]
    });
    let shared_attachments = vec![json!({
        "id": ATT_SHARED,
        "filename": "deck.pdf",
        "contentType": "application/pdf",
        "sizeBytes": 1024,
        "sha256": sha
    })];

    let note = runtime
        .create_note("Original Title".into())
        .unwrap()
        .receive()
        .await
        .unwrap();
    let session_id = note.summary.id.clone();

    let sid = session_id.0.to_string();
    let local_base_str = local_base_doc.to_string();
    let shared_base_str = shared_base_doc.to_string();
    let web_edited_str = web_edited_doc.to_string();
    let shared_att_str = Value::Array(shared_attachments.clone()).to_string();
    let sha_clone = sha.clone();
    runtime
        .service(move |services| async move {
            sqlx::query("INSERT INTO workspaces (id, owner_user_id) VALUES (?, ?)")
                .bind(ACCOUNT)
                .bind(ACCOUNT)
                .execute(services.db.pool())
                .await
                .unwrap();
            sqlx::query("UPDATE sessions SET workspace_id = ?, owner_user_id = ? WHERE id = ?")
                .bind(ACCOUNT)
                .bind(ACCOUNT)
                .bind(&sid)
                .execute(services.db.pool())
                .await
                .unwrap();
            sqlx::query(
                "INSERT INTO session_documents (id, session_id, workspace_id, kind, body_format, body)
                 VALUES ('sum-1', ?, ?, 'summary', 'prosemirror_json', ?)",
            )
            .bind(&sid)
            .bind(ACCOUNT)
            .bind(local_base_str)
            .execute(services.db.pool())
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO session_attachments (id, workspace_id, session_id, filename, content_type, size_bytes, sha256)
                 VALUES (?, ?, ?, 'deck.pdf', 'application/pdf', 1024, ?)",
            )
            .bind(ATT_LOCAL)
            .bind(ACCOUNT)
            .bind(&sid)
            .bind(sha_clone)
            .execute(services.db.pool())
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO shared_session_cache
                  (share_id, viewer_user_id, workspace_id, session_id, schema_version, content_revision,
                   title, body_json, attachments_json, capability, manage_access, access_version, web_editable,
                   web_edit_base_content_revision, web_edit_base_title, web_edit_base_body_json, published_at)
                 VALUES (?, ?, ?, ?, 1, 2, 'Web Edited Title', ?, ?, 'editor', 1, 1, 1,
                         1, 'Original Title', ?, '2026-07-21T12:00:00Z')",
            )
            .bind(SHARE)
            .bind(ACCOUNT)
            .bind(ACCOUNT)
            .bind(&sid)
            .bind(web_edited_str)
            .bind(shared_att_str)
            .bind(shared_base_str)
            .execute(services.db.pool())
            .await
            .unwrap();
            Ok(())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();

    Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/acknowledge_session_share_web_edits"))
        .and(body_json(json!({
            "p_share_id": SHARE,
            "p_expected_content_revision": 2
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
            "share_id": SHARE,
            "acknowledged_content_revision": 2,
            "was_pending": true
        }])))
        .expect(1)
        .mount(&server)
        .await;

    let outcome = cloud
        .reconcile_managed_share_snapshot(ManagedShareSnapshotInput {
            account_id: ACCOUNT.into(),
            share_id: SHARE.into(),
            session_id: session_id.0.to_string(),
            workspace_id: ACCOUNT.into(),
            content_revision: 2,
            title: "Web Edited Title".into(),
            body: web_edited_doc.clone(),
            attachments: shared_attachments,
            web_edit_base: Some(WebEditBase {
                content_revision: 1,
                title: "Original Title".into(),
                body: shared_base_doc,
            }),
        })
        .await
        .unwrap();
    assert_eq!(outcome, ReconciliationOutcome::Imported);

    let sid = session_id.0.to_string();
    let (imported_title, imported_body, sync_status, ack_rev, baseline_hash, base_cleared): (
        String,
        String,
        String,
        i64,
        String,
        Option<i64>,
    ) = runtime
        .service(move |services| async move {
            let title: String = sqlx::query_scalar("SELECT title FROM sessions WHERE id = ?")
                .bind(&sid)
                .fetch_one(services.db.pool())
                .await
                .unwrap();
            let body: String =
                sqlx::query_scalar("SELECT body FROM session_documents WHERE id = 'sum-1'")
                    .fetch_one(services.db.pool())
                    .await
                    .unwrap();
            let (status, ack_rev, hash): (String, i64, String) = sqlx::query_as(
                "SELECT status, acknowledged_content_revision, baseline_source_hash
                 FROM session_share_sync_state WHERE viewer_user_id = ? AND share_id = ?",
            )
            .bind(ACCOUNT)
            .bind(SHARE)
            .fetch_one(services.db.pool())
            .await
            .unwrap();
            let web_base: Option<i64> = sqlx::query_scalar(
                "SELECT web_edit_base_content_revision FROM shared_session_cache
                 WHERE viewer_user_id = ? AND share_id = ?",
            )
            .bind(ACCOUNT)
            .bind(SHARE)
            .fetch_one(services.db.pool())
            .await
            .unwrap();
            Ok((title, body, status, ack_rev, hash, web_base))
        })
        .unwrap()
        .receive()
        .await
        .unwrap();

    assert_eq!(imported_title, "Web Edited Title");
    assert!(imported_body.contains("Collaborator web edit"));
    // Local attachmentId and desktop display attrs restored, sharedAttachmentId stripped.
    let imported_json: Value = serde_json::from_str(&imported_body).unwrap();
    assert_eq!(
        imported_json["content"][1]["attrs"],
        json!({"attachmentId": ATT_LOCAL, "name": "deck.pdf"})
    );
    assert!(!imported_body.contains(ATT_SHARED));
    assert_eq!(sync_status, "clean");
    assert_eq!(ack_rev, 2);
    assert_eq!(
        baseline_hash,
        hash_share_projection("Web Edited Title", &web_edited_doc)
    );
    assert_eq!(base_cleared, None);

    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn reconcile_managed_share_snapshot_flags_conflict_without_clobbering_local_edits() {
    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("reconcile_conflict.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let cloud = fixture_cloud(&runtime, &server).await;

    let note = runtime
        .create_note("Local Diverged Title".into())
        .unwrap()
        .receive()
        .await
        .unwrap();
    let session_id = note.summary.id.clone();
    let local_body = doc("Local diverged summary edit");
    let base_body = doc("Shared base text");
    let web_body = doc("Collaborator web edit");

    let sid = session_id.0.to_string();
    let local_body_str = local_body.to_string();
    runtime
        .service(move |services| async move {
            sqlx::query("INSERT INTO workspaces (id, owner_user_id) VALUES (?, ?)")
                .bind(ACCOUNT)
                .bind(ACCOUNT)
                .execute(services.db.pool())
                .await
                .unwrap();
            sqlx::query("UPDATE sessions SET workspace_id = ?, owner_user_id = ? WHERE id = ?")
                .bind(ACCOUNT)
                .bind(ACCOUNT)
                .bind(&sid)
                .execute(services.db.pool())
                .await
                .unwrap();
            sqlx::query(
                "INSERT INTO session_documents (id, session_id, workspace_id, kind, body_format, body)
                 VALUES ('sum-conflict', ?, ?, 'summary', 'prosemirror_json', ?)",
            )
            .bind(&sid)
            .bind(ACCOUNT)
            .bind(local_body_str)
            .execute(services.db.pool())
            .await
            .unwrap();
            Ok(())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();

    let outcome = cloud
        .reconcile_managed_share_snapshot(ManagedShareSnapshotInput {
            account_id: ACCOUNT.into(),
            share_id: SHARE.into(),
            session_id: session_id.0.to_string(),
            workspace_id: ACCOUNT.into(),
            content_revision: 3,
            title: "Web Title".into(),
            body: web_body,
            attachments: vec![],
            web_edit_base: Some(WebEditBase {
                content_revision: 2,
                title: "Base Title".into(),
                body: base_body,
            }),
        })
        .await
        .unwrap();
    assert_eq!(outcome, ReconciliationOutcome::Conflict);

    // Local edits must remain untouched and session_share_sync_state must record 'conflict'.
    let sid = session_id.0.to_string();
    let (title, body, sync_status): (String, String, String) = runtime
        .service(move |services| async move {
            let title: String = sqlx::query_scalar("SELECT title FROM sessions WHERE id = ?")
                .bind(&sid)
                .fetch_one(services.db.pool())
                .await
                .unwrap();
            let body: String =
                sqlx::query_scalar("SELECT body FROM session_documents WHERE id = 'sum-conflict'")
                    .fetch_one(services.db.pool())
                    .await
                    .unwrap();
            let status: String = sqlx::query_scalar(
                "SELECT status FROM session_share_sync_state WHERE viewer_user_id = ? AND share_id = ?",
            )
            .bind(ACCOUNT)
            .bind(SHARE)
            .fetch_one(services.db.pool())
            .await
            .unwrap();
            Ok((title, body, status))
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!(title, "Local Diverged Title");
    assert!(body.contains("Local diverged summary edit"));
    assert_eq!(sync_status, "conflict");

    // Owner auto-publish refuses to overwrite while status == 'conflict' and conflict journal is open.
    let auto = cloud
        .publish_managed_share_if_changed(session_id)
        .await
        .unwrap();
    assert_eq!(auto, AutoPublishOutcome::Conflict);

    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn owner_auto_publish_publishes_clean_changes_and_skips_when_unchanged() {
    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("auto_publish.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let cloud = fixture_cloud(&runtime, &server).await;

    let note = runtime
        .create_note("Owner Note".into())
        .unwrap()
        .receive()
        .await
        .unwrap();
    let session_id = note.summary.id.clone();
    let updated_body = doc("Updated owner summary");

    let sid = session_id.0.to_string();
    let updated_str = updated_body.to_string();
    let initial_cached_doc = doc("Old summary");
    let initial_cached = initial_cached_doc.to_string();
    let initial_baseline = hash_share_projection("Owner Note", &initial_cached_doc);
    runtime
        .service(move |services| async move {
            sqlx::query("INSERT INTO workspaces (id, owner_user_id) VALUES (?, ?)")
                .bind(ACCOUNT)
                .bind(ACCOUNT)
                .execute(services.db.pool())
                .await
                .unwrap();
            sqlx::query("UPDATE sessions SET workspace_id = ?, owner_user_id = ? WHERE id = ?")
                .bind(ACCOUNT)
                .bind(ACCOUNT)
                .bind(&sid)
                .execute(services.db.pool())
                .await
                .unwrap();
            sqlx::query(
                "INSERT INTO session_documents (id, session_id, workspace_id, kind, body_format, body)
                 VALUES ('sum-auto', ?, ?, 'summary', 'prosemirror_json', ?)",
            )
            .bind(&sid)
            .bind(ACCOUNT)
            .bind(updated_str)
            .execute(services.db.pool())
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO shared_session_cache
                  (share_id, viewer_user_id, workspace_id, session_id, schema_version, content_revision,
                   title, body_json, attachments_json, capability, manage_access, access_version, web_editable, published_at)
                 VALUES (?, ?, ?, ?, 1, 1, 'Owner Note', ?, '[]', 'editor', 1, 1, 1, '2026-07-21T10:00:00Z')",
            )
            .bind(SHARE)
            .bind(ACCOUNT)
            .bind(ACCOUNT)
            .bind(&sid)
            .bind(initial_cached)
            .execute(services.db.pool())
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO session_share_sync_state
                   (viewer_user_id, share_id, session_id, acknowledged_content_revision, baseline_source_hash, status, updated_at)
                 VALUES (?, ?, ?, 1, ?, 'clean', '2026-07-21T10:00:00Z')",
            )
            .bind(ACCOUNT)
            .bind(SHARE)
            .bind(&sid)
            .bind(initial_baseline)
            .execute(services.db.pool())
            .await
            .unwrap();
            Ok(())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();

    Mock::given(method("PUT"))
        .and(path(format!("/sync/shares/{SHARE}/snapshot")))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(published_snapshot_json(
                2,
                "Owner Note",
                updated_body,
                json!([]),
            )),
        )
        .expect(1)
        .mount(&server)
        .await;

    let first = cloud
        .publish_managed_share_if_changed(session_id.clone())
        .await
        .unwrap();
    assert_eq!(first, AutoPublishOutcome::Published);

    // Calling again with no content change skips publishing (mock expects exactly 1 PUT).
    let second = cloud
        .publish_managed_share_if_changed(session_id)
        .await
        .unwrap();
    assert_eq!(second, AutoPublishOutcome::Unchanged);

    runtime.shutdown().await.unwrap();
}

struct FailingFlushHost;

impl CloudHost for FailingFlushHost {
    fn open_url(&self, _: reqwest::Url) -> BoxFuture<'static, desktop_runtime::Result<()>> {
        Box::pin(async { Ok(()) })
    }
    fn copy_text(&self, _: Zeroizing<String>) -> BoxFuture<'static, desktop_runtime::Result<()>> {
        Box::pin(async { Ok(()) })
    }
    fn export_recovery(
        &self,
        _: Zeroizing<String>,
    ) -> BoxFuture<'static, desktop_runtime::Result<()>> {
        Box::pin(async { Ok(()) })
    }
    fn flush_editor(&self, _: SessionId) -> BoxFuture<'static, desktop_runtime::Result<()>> {
        Box::pin(async {
            Err(desktop_runtime::ServiceError::Failed(
                "Finish composition and loading before flushing the editor".into(),
            ))
        })
    }
}

async fn seed_owner_summary(
    runtime: &RuntimeHandle,
    title: &str,
    summary_body: &Value,
    doc_id: &str,
) -> SessionId {
    let note = runtime
        .create_note(title.into())
        .unwrap()
        .receive()
        .await
        .unwrap();
    let session_id = note.summary.id.clone();
    let sid = session_id.0.to_string();
    let body_str = summary_body.to_string();
    let doc_id = doc_id.to_owned();
    runtime
        .service(move |services| async move {
            sqlx::query("INSERT OR IGNORE INTO workspaces (id, owner_user_id) VALUES (?, ?)")
                .bind(ACCOUNT)
                .bind(ACCOUNT)
                .execute(services.db.pool())
                .await
                .unwrap();
            sqlx::query("UPDATE sessions SET workspace_id = ?, owner_user_id = ? WHERE id = ?")
                .bind(ACCOUNT)
                .bind(ACCOUNT)
                .bind(&sid)
                .execute(services.db.pool())
                .await
                .unwrap();
            sqlx::query(
                "INSERT INTO session_documents (id, session_id, workspace_id, kind, body_format, body)
                 VALUES (?, ?, ?, 'summary', 'prosemirror_json', ?)",
            )
            .bind(doc_id)
            .bind(&sid)
            .bind(ACCOUNT)
            .bind(body_str)
            .execute(services.db.pool())
            .await
            .unwrap();
            Ok(())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    session_id
}

#[tokio::test]
async fn owner_auto_publish_blocks_unacknowledged_web_revisions_without_journal() {
    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("auto_guard.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let cloud = fixture_cloud(&runtime, &server).await;

    let local_body = doc("Owner edited locally on second device");
    let collab_body = doc("Collaborator saved rev 8");
    let session_id = seed_owner_summary(&runtime, "Plan", &local_body, "sum-guard").await;

    // Mock server expects 0 PUTs across all unacknowledged-revision cases.
    Mock::given(method("PUT"))
        .and(path(format!("/sync/shares/{SHARE}/snapshot")))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&server)
        .await;

    // Case 1: second device has no local journal and no sync state, cached rev 8 is web_editable.
    let sid = session_id.0.to_string();
    let collab_str = collab_body.to_string();
    runtime
        .service(move |services| async move {
            sqlx::query(
                "INSERT INTO shared_session_cache
                  (share_id, viewer_user_id, workspace_id, session_id, schema_version, content_revision,
                   title, body_json, attachments_json, capability, manage_access, access_version, web_editable, published_at)
                 VALUES (?, ?, ?, ?, 1, 8, 'Plan', ?, '[]', 'editor', 1, 1, 1, '2026-07-21T10:00:00Z')",
            )
            .bind(SHARE)
            .bind(ACCOUNT)
            .bind(ACCOUNT)
            .bind(&sid)
            .bind(collab_str)
            .execute(services.db.pool())
            .await
            .unwrap();
            Ok(())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();

    assert_eq!(
        cloud
            .publish_managed_share_if_changed(session_id.clone())
            .await
            .unwrap(),
        AutoPublishOutcome::Skipped
    );

    // Case 2: sync state only acknowledged rev 7 while cache is at rev 8.
    let sid = session_id.0.to_string();
    let old_hash = hash_share_projection("Plan", &doc("Rev 7"));
    runtime
        .service(move |services| async move {
            sqlx::query(
                "INSERT INTO session_share_sync_state
                   (viewer_user_id, share_id, session_id, acknowledged_content_revision, baseline_source_hash, status, updated_at)
                 VALUES (?, ?, ?, 7, ?, 'clean', '2026-07-21T09:00:00Z')",
            )
            .bind(ACCOUNT)
            .bind(SHARE)
            .bind(&sid)
            .bind(old_hash)
            .execute(services.db.pool())
            .await
            .unwrap();
            Ok(())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();

    assert_eq!(
        cloud
            .publish_managed_share_if_changed(session_id.clone())
            .await
            .unwrap(),
        AutoPublishOutcome::Skipped
    );

    // Case 3: cache carries pending web_edit_base_content_revision = 7.
    let base_str = doc("Rev 7").to_string();
    runtime
        .service(move |services| async move {
            sqlx::query(
                "UPDATE shared_session_cache
                 SET web_edit_base_content_revision = 7,
                     web_edit_base_title = 'Plan',
                     web_edit_base_body_json = ?
                 WHERE viewer_user_id = ? AND share_id = ?",
            )
            .bind(base_str)
            .bind(ACCOUNT)
            .bind(SHARE)
            .execute(services.db.pool())
            .await
            .unwrap();
            Ok(())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();

    assert_eq!(
        cloud
            .publish_managed_share_if_changed(session_id)
            .await
            .unwrap(),
        AutoPublishOutcome::Conflict
    );

    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn reconcile_defers_without_import_or_ack_when_editor_flush_fails() {
    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("reconcile_flush_fail.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();

    let store = Arc::new(MemoryStore::default());
    store
        .write(
            "fixture:session".into(),
            Zeroizing::new(session_json(now() + 3600, "fixture-token").to_string()),
        )
        .await
        .unwrap();
    let cloud = CloudServices::new(
        runtime.clone(),
        config(&server, "fixture"),
        store,
        Arc::new(FailingFlushHost),
    )
    .await
    .unwrap();

    let base_body = doc("Persisted base text");
    let web_body = doc("Remote collaborator text");
    let session_id = seed_owner_summary(&runtime, "Base Title", &base_body, "sum-ime").await;
    let sid = session_id.0.to_string();
    let web_str = web_body.to_string();
    let base_str = base_body.to_string();
    runtime
        .service(move |services| async move {
            sqlx::query(
                "INSERT INTO shared_session_cache
                  (share_id, viewer_user_id, workspace_id, session_id, schema_version, content_revision,
                   title, body_json, attachments_json, capability, manage_access, access_version, web_editable,
                   web_edit_base_content_revision, web_edit_base_title, web_edit_base_body_json, published_at)
                 VALUES (?, ?, ?, ?, 1, 2, 'Remote Title', ?, '[]', 'editor', 1, 1, 1,
                         1, 'Base Title', ?, '2026-07-21T12:00:00Z')",
            )
            .bind(SHARE)
            .bind(ACCOUNT)
            .bind(ACCOUNT)
            .bind(&sid)
            .bind(web_str)
            .bind(base_str)
            .execute(services.db.pool())
            .await
            .unwrap();
            Ok(())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();

    Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/acknowledge_session_share_web_edits"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&server)
        .await;

    let outcome = cloud
        .reconcile_managed_share_snapshot(ManagedShareSnapshotInput {
            account_id: ACCOUNT.into(),
            share_id: SHARE.into(),
            session_id: session_id.0.to_string(),
            workspace_id: ACCOUNT.into(),
            content_revision: 2,
            title: "Remote Title".into(),
            body: web_body,
            attachments: vec![],
            web_edit_base: Some(WebEditBase {
                content_revision: 1,
                title: "Base Title".into(),
                body: base_body,
            }),
        })
        .await
        .unwrap();
    assert_eq!(outcome, ReconciliationOutcome::Deferred);

    let sid = session_id.0.to_string();
    let (title, body, pending_base): (String, String, Option<i64>) = runtime
        .service(move |services| async move {
            let title: String = sqlx::query_scalar("SELECT title FROM sessions WHERE id = ?")
                .bind(&sid)
                .fetch_one(services.db.pool())
                .await
                .unwrap();
            let body: String =
                sqlx::query_scalar("SELECT body FROM session_documents WHERE id = 'sum-ime'")
                    .fetch_one(services.db.pool())
                    .await
                    .unwrap();
            let pending_base: Option<i64> = sqlx::query_scalar(
                "SELECT web_edit_base_content_revision FROM shared_session_cache
                 WHERE viewer_user_id = ? AND share_id = ?",
            )
            .bind(ACCOUNT)
            .bind(SHARE)
            .fetch_one(services.db.pool())
            .await
            .unwrap();
            Ok((title, body, pending_base))
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!(title, "Base Title");
    assert!(body.contains("Persisted base text"));
    assert_eq!(pending_base, Some(1));

    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn owner_auto_publish_resumes_after_keep_desktop_and_keep_web_copy() {
    use crate::product::{cloud::ConflictDecision, services::Scope};

    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("conflict_resume.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let cloud = fixture_cloud(&runtime, &server).await;

    let body_v1 = doc("Owner edit v1");
    let session_id = seed_owner_summary(&runtime, "Owner Title", &body_v1, "sum-resume").await;

    // Seed clean baseline at rev 3 (both journal and cache).
    let sid = session_id.0.to_string();
    let rev3_body = doc("Rev 3 shared");
    let rev3_str = rev3_body.to_string();
    let rev3_hash = hash_share_projection("Owner Title", &rev3_body);
    let journal = json!({
        "share_id": SHARE,
        "workspace_id": ACCOUNT,
        "revision": 3,
        "pending": null,
        "conflict": null,
        "attachments": [],
        "source": null
    })
    .to_string();
    runtime
        .service(move |services| async move {
            sqlx::query("INSERT INTO app_settings (id, value_json) VALUES (?, ?)")
                .bind(format!("gpui.share.{ACCOUNT}.{sid}"))
                .bind(journal)
                .execute(services.db.pool())
                .await
                .unwrap();
            sqlx::query(
                "INSERT INTO shared_session_cache
                  (share_id, viewer_user_id, workspace_id, session_id, schema_version, content_revision,
                   title, body_json, attachments_json, capability, manage_access, access_version, web_editable, published_at)
                 VALUES (?, ?, ?, ?, 1, 3, 'Owner Title', ?, '[]', 'editor', 1, 1, 1, '2026-07-21T10:00:00Z')",
            )
            .bind(SHARE)
            .bind(ACCOUNT)
            .bind(ACCOUNT)
            .bind(&sid)
            .bind(rev3_str)
            .execute(services.db.pool())
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO session_share_sync_state
                   (viewer_user_id, share_id, session_id, acknowledged_content_revision, baseline_source_hash, status, updated_at)
                 VALUES (?, ?, ?, 3, ?, 'clean', '2026-07-21T10:00:00Z')",
            )
            .bind(ACCOUNT)
            .bind(SHARE)
            .bind(&sid)
            .bind(rev3_hash)
            .execute(services.db.pool())
            .await
            .unwrap();
            Ok(())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();

    // 1. Auto-publish hits 409 because collaborator moved server to rev 4.
    let remote_rev4 = published_snapshot_json(4, "Collab Rev 4", doc("Collab v4"), json!([]));
    let conflict_4 = Mock::given(method("PUT"))
        .and(path(format!("/sync/shares/{SHARE}/snapshot")))
        .respond_with(ResponseTemplate::new(409).set_body_json(json!({
            "code": "snapshot_conflict",
            "snapshot": remote_rev4
        })))
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    assert_eq!(
        cloud
            .publish_managed_share_if_changed(session_id.clone())
            .await
            .unwrap(),
        AutoPublishOutcome::Conflict
    );
    drop(conflict_4);

    // Unresolved conflict remains blocked with 0 network calls.
    assert_eq!(
        cloud
            .publish_managed_share_if_changed(session_id.clone())
            .await
            .unwrap(),
        AutoPublishOutcome::Conflict
    );

    // 2. Owner resolves via KeepDesktop (PublishLocal) -> rev 5 succeeds.
    let scope = Scope {
        account_id: Some(ACCOUNT.into()),
        session_id: Some(session_id.clone()),
        ..Scope::default()
    };
    let keep_desktop_mock = Mock::given(method("PUT"))
        .and(path(format!("/sync/shares/{SHARE}/snapshot")))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(published_snapshot_json(
                5,
                "Owner Title",
                body_v1,
                json!([]),
            )),
        )
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    cloud
        .resolve_conflict(scope.clone(), 4, ConflictDecision::PublishLocal)
        .await
        .unwrap();
    drop(keep_desktop_mock);

    // Next owner edit auto-publishes cleanly -> rev 6.
    let body_v2 = doc("Owner edit v2 after KeepDesktop");
    let body_v2_str = body_v2.to_string();
    runtime
        .service(move |services| async move {
            sqlx::query("UPDATE session_documents SET body = ? WHERE id = 'sum-resume'")
                .bind(body_v2_str)
                .execute(services.db.pool())
                .await
                .unwrap();
            Ok(())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();

    let after_desktop_mock = Mock::given(method("PUT"))
        .and(path(format!("/sync/shares/{SHARE}/snapshot")))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(published_snapshot_json(
                6,
                "Owner Title",
                body_v2,
                json!([]),
            )),
        )
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    assert_eq!(
        cloud
            .publish_managed_share_if_changed(session_id.clone())
            .await
            .unwrap(),
        AutoPublishOutcome::Published
    );
    drop(after_desktop_mock);

    // 3. Another edit hits 409 (remote rev 7); owner resolves via KeepWebCopy (KeepRemote).
    let body_v3 = doc("Owner edit v3 conflicting");
    let body_v3_str = body_v3.to_string();
    runtime
        .service(move |services| async move {
            sqlx::query("UPDATE session_documents SET body = ? WHERE id = 'sum-resume'")
                .bind(body_v3_str)
                .execute(services.db.pool())
                .await
                .unwrap();
            Ok(())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();

    let remote_rev7 = published_snapshot_json(7, "Collab Rev 7", doc("Collab v7"), json!([]));
    let conflict_7 = Mock::given(method("PUT"))
        .and(path(format!("/sync/shares/{SHARE}/snapshot")))
        .respond_with(ResponseTemplate::new(409).set_body_json(json!({
            "code": "snapshot_conflict",
            "snapshot": remote_rev7
        })))
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    assert_eq!(
        cloud
            .publish_managed_share_if_changed(session_id.clone())
            .await
            .unwrap(),
        AutoPublishOutcome::Conflict
    );
    drop(conflict_7);

    let ack_7 = Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/acknowledge_session_share_web_edits"))
        .and(body_json(json!({
            "p_share_id": SHARE,
            "p_expected_content_revision": 7
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
            "share_id": SHARE,
            "acknowledged_content_revision": 7,
            "was_pending": true
        }])))
        .expect(1)
        .mount_as_scoped(&server)
        .await;

    cloud
        .resolve_conflict(scope, 7, ConflictDecision::KeepRemote)
        .await
        .unwrap();
    drop(ack_7);

    // Without further edits, KeepRemote counts current local content as baseline -> Unchanged.
    assert_eq!(
        cloud
            .publish_managed_share_if_changed(session_id.clone())
            .await
            .unwrap(),
        AutoPublishOutcome::Unchanged
    );

    // Subsequent edit after KeepWebCopy resumes auto-publishing -> rev 8.
    let body_v4 = doc("Owner edit v4 after KeepWebCopy");
    let body_v4_str = body_v4.to_string();
    runtime
        .service(move |services| async move {
            sqlx::query("UPDATE session_documents SET body = ? WHERE id = 'sum-resume'")
                .bind(body_v4_str)
                .execute(services.db.pool())
                .await
                .unwrap();
            Ok(())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();

    let after_web_mock = Mock::given(method("PUT"))
        .and(path(format!("/sync/shares/{SHARE}/snapshot")))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(published_snapshot_json(
                8,
                "Owner Title",
                body_v4,
                json!([]),
            )),
        )
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    assert_eq!(
        cloud
            .publish_managed_share_if_changed(session_id)
            .await
            .unwrap(),
        AutoPublishOutcome::Published
    );
    drop(after_web_mock);

    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn serialized_shared_note_save_rebases_queued_edit_and_preserves_close_conflict() {
    use std::time::Duration;

    use crate::product::sharing::comments::SharedNoteDraft;

    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("serialized_save.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let cloud = fixture_cloud(&runtime, &server).await;

    let initial_str = doc("Initial").to_string();
    runtime
        .service(move |services| async move {
            sqlx::query(
                "INSERT INTO shared_session_cache
                  (share_id, viewer_user_id, workspace_id, session_id, schema_version, content_revision,
                   title, body_json, attachments_json, capability, manage_access, access_version, web_editable, published_at)
                 VALUES (?, ?, ?, 'remote-session', 1, 4, 'Initial', ?, '[]', 'editor', 0, 1, 1, '2026-07-21T10:00:00Z')",
            )
            .bind(SHARE)
            .bind(ACCOUNT)
            .bind(ACCOUNT)
            .bind(initial_str)
            .execute(services.db.pool())
            .await
            .unwrap();
            Ok(())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();

    struct CapturingSaveResponder {
        started: Option<Arc<std::sync::atomic::AtomicBool>>,
        mutations: Arc<std::sync::Mutex<Vec<String>>>,
        template: ResponseTemplate,
    }

    impl wiremock::Respond for CapturingSaveResponder {
        fn respond(&self, request: &wiremock::Request) -> ResponseTemplate {
            let body: Value = request.body_json().unwrap();
            if let Some(mutation_id) = body["mutationId"].as_str() {
                self.mutations.lock().unwrap().push(mutation_id.to_owned());
            }
            if let Some(started) = &self.started {
                started.store(true, std::sync::atomic::Ordering::SeqCst);
            }
            self.template.clone()
        }
    }

    let body_a = doc("Edit A");
    let body_b = doc("Edit A+B");
    let save_a_started = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let seen_mutations = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));

    // First save is delayed so Edit B arrives while A is in flight; B must rebase onto rev 5
    // with a fresh mutationId even after the view drops.
    let save_a = Mock::given(method("PUT"))
        .and(path(format!("/sync/shares/{SHARE}/web-edit")))
        .and(wiremock::matchers::body_partial_json(json!({
            "baseRevision": 4,
            "body": body_a
        })))
        .respond_with(CapturingSaveResponder {
            started: Some(save_a_started.clone()),
            mutations: seen_mutations.clone(),
            template: ResponseTemplate::new(200)
                .set_delay(Duration::from_millis(120))
                .set_body_json(published_snapshot_json(
                    5,
                    "Title A",
                    body_a.clone(),
                    json!([]),
                )),
        })
        .expect(1)
        .mount_as_scoped(&server)
        .await;

    let save_b = Mock::given(method("PUT"))
        .and(path(format!("/sync/shares/{SHARE}/web-edit")))
        .and(wiremock::matchers::body_partial_json(json!({
            "baseRevision": 5,
            "body": body_b
        })))
        .respond_with(CapturingSaveResponder {
            started: None,
            mutations: seen_mutations.clone(),
            template: ResponseTemplate::new(200).set_body_json(published_snapshot_json(
                6,
                "Title B",
                body_b.clone(),
                json!([]),
            )),
        })
        .expect(1)
        .mount_as_scoped(&server)
        .await;

    cloud.enqueue_shared_note_save(
        ACCOUNT.into(),
        SHARE.into(),
        4,
        SharedNoteDraft {
            title: "Title A".into(),
            body: body_a,
            attachment_ids: vec![],
            editor_revision: Some(1),
            generation: 1,
        },
    );
    let started_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while !save_a_started.load(std::sync::atomic::Ordering::SeqCst) {
        assert!(
            tokio::time::Instant::now() < started_deadline,
            "first save A did not enter flight"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    // Simulate typing B while A is in flight and immediately closing the tab (view dropped).
    cloud.enqueue_shared_note_save(
        ACCOUNT.into(),
        SHARE.into(),
        4,
        SharedNoteDraft {
            title: "Title B".into(),
            body: body_b,
            attachment_ids: vec![],
            editor_revision: Some(2),
            generation: 2,
        },
    );

    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let snap = cloud.shared_note_save_snapshot(ACCOUNT, SHARE);
        if !snap.saving && snap.latest_revision == Some(6) {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "queued edit B did not finish saving against rev 5"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let mutations = seen_mutations.lock().unwrap().clone();
    assert_eq!(mutations.len(), 2);
    assert_ne!(
        mutations[0], mutations[1],
        "rebased edit B must allocate a fresh mutationId"
    );
    drop(save_a);
    drop(save_b);

    // Genuine close-time 409 conflict preserves the unsaved draft and remote snapshot for recovery.
    let body_c = doc("Unsaved close edit C");
    let remote_rev7 = published_snapshot_json(7, "Remote Rev 7", doc("Remote edit"), json!([]));
    let conflict_c = Mock::given(method("PUT"))
        .and(path(format!("/sync/shares/{SHARE}/web-edit")))
        .and(wiremock::matchers::body_partial_json(json!({
            "baseRevision": 6,
            "body": body_c
        })))
        .respond_with(ResponseTemplate::new(409).set_body_json(json!({
            "code": "snapshot_conflict",
            "snapshot": remote_rev7
        })))
        .expect(1)
        .mount_as_scoped(&server)
        .await;

    cloud.enqueue_shared_note_save(
        ACCOUNT.into(),
        SHARE.into(),
        6,
        SharedNoteDraft {
            title: "Unsaved Title C".into(),
            body: body_c.clone(),
            attachment_ids: vec![],
            editor_revision: Some(3),
            generation: 3,
        },
    );

    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    let recovery = loop {
        let snap = cloud.shared_note_save_snapshot(ACCOUNT, SHARE);
        if let Some(conflict) = snap.conflict {
            break conflict;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "close-time conflict was not preserved"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert_eq!(recovery.draft.title, "Unsaved Title C");
    assert_eq!(recovery.draft.body, body_c);
    assert_eq!(recovery.remote.content_revision, 7);
    assert_eq!(recovery.remote.title, "Remote Rev 7");
    drop(conflict_c);

    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn debounced_auto_publish_coalesces_repeated_saves_and_publishes_once() {
    use std::time::Duration;

    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("debounce_coalesce.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let cloud = fixture_cloud(&runtime, &server).await;

    let updated_body = doc("Coalesced owner edit");
    let session_id = seed_owner_summary(&runtime, "Owner Note", &updated_body, "sum-deb").await;
    let sid = session_id.0.to_string();
    let old_doc = doc("Old summary");
    let old_str = old_doc.to_string();
    let old_hash = hash_share_projection("Owner Note", &old_doc);
    runtime
        .service(move |services| async move {
            sqlx::query(
                "INSERT INTO shared_session_cache
                  (share_id, viewer_user_id, workspace_id, session_id, schema_version, content_revision,
                   title, body_json, attachments_json, capability, manage_access, access_version, web_editable, published_at)
                 VALUES (?, ?, ?, ?, 1, 1, 'Owner Note', ?, '[]', 'editor', 1, 1, 1, '2026-07-21T10:00:00Z')",
            )
            .bind(SHARE)
            .bind(ACCOUNT)
            .bind(ACCOUNT)
            .bind(&sid)
            .bind(old_str)
            .execute(services.db.pool())
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO session_share_sync_state
                   (viewer_user_id, share_id, session_id, acknowledged_content_revision, baseline_source_hash, status, updated_at)
                 VALUES (?, ?, ?, 1, ?, 'clean', '2026-07-21T10:00:00Z')",
            )
            .bind(ACCOUNT)
            .bind(SHARE)
            .bind(&sid)
            .bind(old_hash)
            .execute(services.db.pool())
            .await
            .unwrap();
            Ok(())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();

    let publish_mock = Mock::given(method("PUT"))
        .and(path(format!("/sync/shares/{SHARE}/snapshot")))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(published_snapshot_json(
                2,
                "Owner Note",
                updated_body,
                json!([]),
            )),
        )
        .expect(1)
        .mount_as_scoped(&server)
        .await;

    cloud.schedule_managed_share_auto_publish(session_id.clone(), Duration::from_millis(60));
    tokio::time::sleep(Duration::from_millis(20)).await;
    cloud.schedule_managed_share_auto_publish(session_id.clone(), Duration::from_millis(60));
    tokio::time::sleep(Duration::from_millis(20)).await;
    cloud.schedule_managed_share_auto_publish(session_id, Duration::from_millis(60));

    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let rev: i64 = runtime
            .service(|services| async move {
                Ok(sqlx::query_scalar(
                    "SELECT content_revision FROM shared_session_cache WHERE viewer_user_id = ? AND share_id = ?",
                )
                .bind(ACCOUNT)
                .bind(SHARE)
                .fetch_one(services.db.pool())
                .await
                .unwrap())
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
        if rev == 2 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "debounced auto-publish did not fire"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    drop(publish_mock);

    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn coordinator_preserves_newer_base_attachments_after_sync_and_conflict_reload() {
    use std::time::Duration;

    use crate::product::sharing::comments::SharedNoteDraft;

    const ATT_SHARED_2: &str = "77777777-7777-4777-8777-777777777777";

    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("stale_attachments.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let cloud = fixture_cloud(&runtime, &server).await;

    let initial_str = doc("Initial").to_string();
    runtime
        .service(move |services| async move {
            sqlx::query(
                "INSERT INTO shared_session_cache
                  (share_id, viewer_user_id, workspace_id, session_id, schema_version, content_revision,
                   title, body_json, attachments_json, capability, manage_access, access_version, web_editable, published_at)
                 VALUES (?, ?, ?, 'remote-session', 1, 4, 'Initial', ?, '[]', 'editor', 0, 1, 1, '2026-07-21T10:00:00Z')",
            )
            .bind(SHARE)
            .bind(ACCOUNT)
            .bind(ACCOUNT)
            .bind(initial_str)
            .execute(services.db.pool())
            .await
            .unwrap();
            Ok(())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();

    // 1. Save revision 4 -> 5 with NO attachments (populates receipt cache for rev 5).
    let save_rev5 = Mock::given(method("PUT"))
        .and(path(format!("/sync/shares/{SHARE}/web-edit")))
        .and(wiremock::matchers::body_partial_json(json!({
            "baseRevision": 4,
            "attachmentIds": []
        })))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(published_snapshot_json(
                5,
                "Rev 5",
                doc("Rev 5"),
                json!([]),
            )),
        )
        .expect(1)
        .mount_as_scoped(&server)
        .await;

    cloud.enqueue_shared_note_save(
        ACCOUNT.into(),
        SHARE.into(),
        4,
        SharedNoteDraft {
            title: "Rev 5".into(),
            body: doc("Rev 5"),
            attachment_ids: vec![],
            editor_revision: Some(1),
            generation: 1,
        },
    );
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let snap = cloud.shared_note_save_snapshot(ACCOUNT, SHARE);
        if !snap.saving && snap.latest_revision == Some(5) {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    drop(save_rev5);

    // 2. Owner publishes revision 6 with a PDF attachment (`ATT_SHARED`) and sync loads it.
    //    Next edit against rev 6 MUST send `[ATT_SHARED]` instead of reusing rev 5's `[]`.
    let att6 = json!([{
        "id": ATT_SHARED,
        "filename": "deck.pdf",
        "contentType": "application/pdf",
        "sizeBytes": 128,
        "sha256": "a".repeat(64)
    }]);
    let save_rev7 = Mock::given(method("PUT"))
        .and(path(format!("/sync/shares/{SHARE}/web-edit")))
        .and(wiremock::matchers::body_partial_json(json!({
            "baseRevision": 6,
            "attachmentIds": [ATT_SHARED]
        })))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(published_snapshot_json(
                7,
                "Rev 7",
                doc("Rev 7"),
                att6,
            )),
        )
        .expect(1)
        .mount_as_scoped(&server)
        .await;

    cloud.enqueue_shared_note_save(
        ACCOUNT.into(),
        SHARE.into(),
        6,
        SharedNoteDraft {
            title: "Rev 7".into(),
            body: doc("Rev 7"),
            attachment_ids: vec![ATT_SHARED.into()],
            editor_revision: Some(2),
            generation: 2,
        },
    );
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let snap = cloud.shared_note_save_snapshot(ACCOUNT, SHARE);
        if !snap.saving && snap.latest_revision == Some(7) {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    drop(save_rev7);

    // 3. Conflict returns revision 8 with a new attachment (`ATT_SHARED_2`); after conflict
    //    reload (`clear_shared_note_conflict`), next edit against rev 8 preserves `[ATT_SHARED_2]`.
    let att8 = json!([{
        "id": ATT_SHARED_2,
        "filename": "diagram.png",
        "contentType": "image/png",
        "sizeBytes": 256,
        "sha256": "c".repeat(64)
    }]);
    let conflict_rev8 = Mock::given(method("PUT"))
        .and(path(format!("/sync/shares/{SHARE}/web-edit")))
        .respond_with(ResponseTemplate::new(409).set_body_json(json!({
            "code": "snapshot_conflict",
            "snapshot": published_snapshot_json(8, "Remote 8", doc("Remote 8"), att8.clone())
        })))
        .expect(1)
        .mount_as_scoped(&server)
        .await;

    cloud.enqueue_shared_note_save(
        ACCOUNT.into(),
        SHARE.into(),
        7,
        SharedNoteDraft {
            title: "Stale".into(),
            body: doc("Stale"),
            attachment_ids: vec![ATT_SHARED.into()],
            editor_revision: Some(3),
            generation: 3,
        },
    );
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while cloud
        .shared_note_save_snapshot(ACCOUNT, SHARE)
        .conflict
        .is_none()
    {
        assert!(tokio::time::Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    drop(conflict_rev8);

    cloud.clear_shared_note_conflict(ACCOUNT, SHARE);
    let save_rev9 = Mock::given(method("PUT"))
        .and(path(format!("/sync/shares/{SHARE}/web-edit")))
        .and(wiremock::matchers::body_partial_json(json!({
            "baseRevision": 8,
            "attachmentIds": [ATT_SHARED_2]
        })))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(published_snapshot_json(
                9,
                "Rev 9",
                doc("Rev 9"),
                att8,
            )),
        )
        .expect(1)
        .mount_as_scoped(&server)
        .await;

    cloud.enqueue_shared_note_save(
        ACCOUNT.into(),
        SHARE.into(),
        8,
        SharedNoteDraft {
            title: "Rev 9".into(),
            body: doc("Rev 9"),
            attachment_ids: vec![ATT_SHARED_2.into()],
            editor_revision: Some(4),
            generation: 4,
        },
    );
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let snap = cloud.shared_note_save_snapshot(ACCOUNT, SHARE);
        if !snap.saving && snap.latest_revision == Some(9) {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    drop(save_rev9);

    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn keep_web_copy_fails_closed_when_desktop_baseline_capture_fails() {
    use std::sync::atomic::{AtomicBool, Ordering};

    use crate::product::{cloud::ConflictDecision, services::Scope};

    struct ToggleFlushHost {
        fail: Arc<AtomicBool>,
    }

    impl CloudHost for ToggleFlushHost {
        fn open_url(&self, _: reqwest::Url) -> BoxFuture<'static, desktop_runtime::Result<()>> {
            Box::pin(async { Ok(()) })
        }
        fn copy_text(
            &self,
            _: Zeroizing<String>,
        ) -> BoxFuture<'static, desktop_runtime::Result<()>> {
            Box::pin(async { Ok(()) })
        }
        fn export_recovery(
            &self,
            _: Zeroizing<String>,
        ) -> BoxFuture<'static, desktop_runtime::Result<()>> {
            Box::pin(async { Ok(()) })
        }
        fn flush_editor(&self, _: SessionId) -> BoxFuture<'static, desktop_runtime::Result<()>> {
            let fail = self.fail.load(Ordering::SeqCst);
            Box::pin(async move {
                if fail {
                    Err(desktop_runtime::ServiceError::Failed(
                        "Finish composition before flushing".into(),
                    ))
                } else {
                    Ok(())
                }
            })
        }
    }

    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("keep_web_fail_closed.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();

    let store = Arc::new(MemoryStore::default());
    store
        .write(
            "fixture:session".into(),
            Zeroizing::new(session_json(now() + 3600, "fixture-token").to_string()),
        )
        .await
        .unwrap();
    let fail_flush = Arc::new(AtomicBool::new(true));
    let cloud = CloudServices::new(
        runtime.clone(),
        config(&server, "fixture"),
        store,
        Arc::new(ToggleFlushHost {
            fail: fail_flush.clone(),
        }),
    )
    .await
    .unwrap();

    let local_body = doc("Desktop local diverged body");
    let remote_body = doc("Collaborator web copy to keep");
    let session_id = seed_owner_summary(&runtime, "Owner Title", &local_body, "sum-kwc").await;
    let sid = session_id.0.to_string();
    let remote_rev4 = published_snapshot_json(4, "Web Title", remote_body.clone(), json!([]));
    let journal = json!({
        "share_id": SHARE,
        "workspace_id": ACCOUNT,
        "revision": 3,
        "pending": null,
        "conflict": remote_rev4,
        "attachments": [],
        "source": null
    })
    .to_string();
    let remote_str = remote_body.to_string();
    let base_str = doc("Base rev 3").to_string();
    let base_hash = hash_share_projection("Owner Title", &doc("Base rev 3"));
    runtime
        .service(move |services| async move {
            sqlx::query("INSERT INTO app_settings (id, value_json) VALUES (?, ?)")
                .bind(format!("gpui.share.{ACCOUNT}.{sid}"))
                .bind(journal)
                .execute(services.db.pool())
                .await
                .unwrap();
            sqlx::query(
                "INSERT INTO shared_session_cache
                  (share_id, viewer_user_id, workspace_id, session_id, schema_version, content_revision,
                   title, body_json, attachments_json, capability, manage_access, access_version, web_editable,
                   web_edit_base_content_revision, web_edit_base_title, web_edit_base_body_json, published_at)
                 VALUES (?, ?, ?, ?, 1, 4, 'Web Title', ?, '[]', 'editor', 1, 1, 1,
                         3, 'Owner Title', ?, '2026-07-21T12:00:00Z')",
            )
            .bind(SHARE)
            .bind(ACCOUNT)
            .bind(ACCOUNT)
            .bind(&sid)
            .bind(remote_str)
            .bind(base_str)
            .execute(services.db.pool())
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO session_share_sync_state
                   (viewer_user_id, share_id, session_id, acknowledged_content_revision, baseline_source_hash, status, updated_at)
                 VALUES (?, ?, ?, 3, ?, 'conflict', '2026-07-21T12:00:00Z')",
            )
            .bind(ACCOUNT)
            .bind(SHARE)
            .bind(&sid)
            .bind(base_hash)
            .execute(services.db.pool())
            .await
            .unwrap();
            Ok(())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();

    // No snapshot PUT may happen when KeepRemote fails or when unchanged desktop runs auto-publish.
    Mock::given(method("PUT"))
        .and(path(format!("/sync/shares/{SHARE}/snapshot")))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&server)
        .await;

    let scope = Scope {
        account_id: Some(ACCOUNT.into()),
        session_id: Some(session_id.clone()),
        ..Scope::default()
    };

    // KeepRemote while flush fails MUST fail closed before acknowledging remotely and preserve
    // conflict across journal, cache, and sync state so auto-publish cannot overwrite the web copy.
    let no_ack = Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/acknowledge_session_share_web_edits"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount_as_scoped(&server)
        .await;
    assert!(
        cloud
            .resolve_conflict(scope.clone(), 4, ConflictDecision::KeepRemote)
            .await
            .is_err()
    );
    drop(no_ack);
    let sid = session_id.0.to_string();
    let (sync_status, base_rev, has_conflict): (String, Option<i64>, bool) = runtime
        .service(move |services| async move {
            let status: String = sqlx::query_scalar(
                "SELECT status FROM session_share_sync_state WHERE viewer_user_id = ? AND share_id = ?",
            )
            .bind(ACCOUNT)
            .bind(SHARE)
            .fetch_one(services.db.pool())
            .await
            .unwrap();
            let base_rev: Option<i64> = sqlx::query_scalar(
                "SELECT web_edit_base_content_revision FROM shared_session_cache
                 WHERE viewer_user_id = ? AND share_id = ?",
            )
            .bind(ACCOUNT)
            .bind(SHARE)
            .fetch_one(services.db.pool())
            .await
            .unwrap();
            let raw_journal: String =
                sqlx::query_scalar("SELECT value_json FROM app_settings WHERE id = ?")
                    .bind(format!("gpui.share.{ACCOUNT}.{sid}"))
                    .fetch_one(services.db.pool())
                    .await
                    .unwrap();
            let parsed: Value = serde_json::from_str(&raw_journal).unwrap();
            Ok((status, base_rev, !parsed["conflict"].is_null()))
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!(sync_status, "conflict");
    assert_eq!(base_rev, Some(3));
    assert!(has_conflict);
    assert_eq!(
        cloud
            .publish_managed_share_if_changed(session_id.clone())
            .await
            .unwrap(),
        AutoPublishOutcome::Conflict
    );

    // Once flush recovers, retrying KeepRemote captures the desktop baseline for both sync-state
    // and publication fingerprint and marks the desktop copy clean without a spurious publish.
    fail_flush.store(false, Ordering::SeqCst);
    let ack_4 = Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/acknowledge_session_share_web_edits"))
        .and(body_json(json!({
            "p_share_id": SHARE,
            "p_expected_content_revision": 4
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
            "share_id": SHARE,
            "acknowledged_content_revision": 4,
            "was_pending": true
        }])))
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    cloud
        .resolve_conflict(scope, 4, ConflictDecision::KeepRemote)
        .await
        .unwrap();
    drop(ack_4);
    assert_eq!(
        cloud
            .publish_managed_share_if_changed(session_id)
            .await
            .unwrap(),
        AutoPublishOutcome::Unchanged
    );

    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn keep_desktop_remains_retryable_until_put_succeeds_and_updates_on_newer_conflict() {
    use desktop_runtime::ServiceError;

    use crate::product::{cloud::ConflictDecision, services::Scope};

    struct RecordingResponder {
        mutations: Arc<std::sync::Mutex<Vec<String>>>,
        template: ResponseTemplate,
    }

    impl wiremock::Respond for RecordingResponder {
        fn respond(&self, request: &wiremock::Request) -> ResponseTemplate {
            let body: Value = request.body_json().unwrap();
            if let Some(id) = body["mutationId"].as_str() {
                self.mutations.lock().unwrap().push(id.to_owned());
            }
            self.template.clone()
        }
    }

    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("keep_desktop_retry.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let cloud = fixture_cloud(&runtime, &server).await;

    let local_body = doc("Owner desktop copy");
    let session_id = seed_owner_summary(&runtime, "Owner Title", &local_body, "sum-kd").await;
    let sid = session_id.0.to_string();
    let remote_rev4 = published_snapshot_json(4, "Web Rev 4", doc("Web 4"), json!([]));
    let journal = json!({
        "share_id": SHARE,
        "workspace_id": ACCOUNT,
        "revision": 3,
        "pending": null,
        "conflict": remote_rev4,
        "attachments": [],
        "source": null
    })
    .to_string();
    let rev3_hash = hash_share_projection("Owner Title", &doc("Base 3"));
    runtime
        .service(move |services| async move {
            sqlx::query("INSERT INTO app_settings (id, value_json) VALUES (?, ?)")
                .bind(format!("gpui.share.{ACCOUNT}.{sid}"))
                .bind(journal)
                .execute(services.db.pool())
                .await
                .unwrap();
            sqlx::query(
                "INSERT INTO session_share_sync_state
                   (viewer_user_id, share_id, session_id, acknowledged_content_revision, baseline_source_hash, status, updated_at)
                 VALUES (?, ?, ?, 3, ?, 'conflict', '2026-07-21T12:00:00Z')",
            )
            .bind(ACCOUNT)
            .bind(SHARE)
            .bind(&sid)
            .bind(rev3_hash)
            .execute(services.db.pool())
            .await
            .unwrap();
            Ok(())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();

    let scope = Scope {
        account_id: Some(ACCOUNT.into()),
        session_id: Some(session_id.clone()),
        ..Scope::default()
    };

    // 1. First KeepDesktop PUT fails with 500 -> conflict review MUST remain retryable at rev 4
    //    and auto-publish MUST stay blocked.
    let fail_rev4 = Mock::given(method("PUT"))
        .and(path(format!("/sync/shares/{SHARE}/snapshot")))
        .and(wiremock::matchers::body_partial_json(json!({
            "baseRevision": 4
        })))
        .respond_with(ResponseTemplate::new(500).set_body_json(json!({"error": "transient"})))
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    assert!(
        cloud
            .resolve_conflict(scope.clone(), 4, ConflictDecision::PublishLocal)
            .await
            .is_err()
    );
    drop(fail_rev4);

    let review_after_500 = cloud.conflict_review(scope.clone()).await.unwrap().unwrap();
    assert_eq!(review_after_500.remote_revision, 4);
    assert_eq!(
        cloud
            .publish_managed_share_if_changed(session_id.clone())
            .await
            .unwrap(),
        AutoPublishOutcome::Conflict
    );

    // 2. Retry hits 409 with a NEWER remote conflict (rev 5) -> reviewed snapshot updates to rev 5.
    let remote_rev5 = published_snapshot_json(5, "Web Rev 5", doc("Web 5"), json!([]));
    let conflict_rev5 = Mock::given(method("PUT"))
        .and(path(format!("/sync/shares/{SHARE}/snapshot")))
        .and(wiremock::matchers::body_partial_json(json!({
            "baseRevision": 4
        })))
        .respond_with(ResponseTemplate::new(409).set_body_json(json!({
            "code": "snapshot_conflict",
            "snapshot": remote_rev5
        })))
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    assert!(matches!(
        cloud
            .resolve_conflict(scope.clone(), 4, ConflictDecision::PublishLocal)
            .await,
        Err(ServiceError::Conflict)
    ));
    drop(conflict_rev5);

    let review_rev5 = cloud.conflict_review(scope.clone()).await.unwrap().unwrap();
    assert_eq!(review_rev5.remote_revision, 5);
    assert!(matches!(
        cloud
            .resolve_conflict(scope.clone(), 4, ConflictDecision::PublishLocal)
            .await,
        Err(ServiceError::Conflict)
    ));

    // 3. KeepDesktop for rev 5 fails once with 500, then succeeds on retry reusing the EXACT
    //    same idempotent `mutationId`, clearing conflict review and restoring clean sync state.
    let mutations = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let fail_rev5 = Mock::given(method("PUT"))
        .and(path(format!("/sync/shares/{SHARE}/snapshot")))
        .and(wiremock::matchers::body_partial_json(json!({
            "baseRevision": 5
        })))
        .respond_with(RecordingResponder {
            mutations: mutations.clone(),
            template: ResponseTemplate::new(500).set_body_json(json!({"error": "retry me"})),
        })
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    assert!(
        cloud
            .resolve_conflict(scope.clone(), 5, ConflictDecision::PublishLocal)
            .await
            .is_err()
    );
    drop(fail_rev5);

    let ok_rev6 = Mock::given(method("PUT"))
        .and(path(format!("/sync/shares/{SHARE}/snapshot")))
        .and(wiremock::matchers::body_partial_json(json!({
            "baseRevision": 5
        })))
        .respond_with(RecordingResponder {
            mutations: mutations.clone(),
            template: ResponseTemplate::new(200).set_body_json(published_snapshot_json(
                6,
                "Owner Title",
                local_body,
                json!([]),
            )),
        })
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    cloud
        .resolve_conflict(scope.clone(), 5, ConflictDecision::PublishLocal)
        .await
        .unwrap();
    drop(ok_rev6);

    let seen = mutations.lock().unwrap().clone();
    assert_eq!(seen.len(), 2);
    assert_eq!(
        seen[0], seen[1],
        "retrying KeepDesktop after a failed PUT must reuse the saved retryable mutationId"
    );
    assert!(cloud.conflict_review(scope).await.unwrap().is_none());
    assert_eq!(
        cloud
            .publish_managed_share_if_changed(session_id)
            .await
            .unwrap(),
        AutoPublishOutcome::Unchanged
    );

    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn publication_receipt_commits_cache_journal_and_sync_state_atomically() {
    struct RecordingResponder {
        mutations: Arc<std::sync::Mutex<Vec<String>>>,
        template: ResponseTemplate,
    }

    impl wiremock::Respond for RecordingResponder {
        fn respond(&self, request: &wiremock::Request) -> ResponseTemplate {
            let body: Value = request.body_json().unwrap();
            if let Some(id) = body["mutationId"].as_str() {
                self.mutations.lock().unwrap().push(id.to_owned());
            }
            self.template.clone()
        }
    }

    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("atomic_receipt.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let cloud = fixture_cloud(&runtime, &server).await;

    let updated_body = doc("Owner edited body");
    let old_body = doc("Old body");
    let session_id = seed_owner_summary(&runtime, "Owner Note", &updated_body, "sum-atomic").await;
    let sid = session_id.0.to_string();
    let old_str = old_body.to_string();
    let old_hash = hash_share_projection("Owner Note", &old_body);
    let journal = json!({
        "share_id": SHARE,
        "workspace_id": ACCOUNT,
        "revision": 4,
        "pending": null,
        "conflict": null,
        "attachments": [],
        "source": null
    })
    .to_string();
    runtime
        .service(move |services| async move {
            sqlx::query("INSERT INTO app_settings (id, value_json) VALUES (?, ?)")
                .bind(format!("gpui.share.{ACCOUNT}.{sid}"))
                .bind(journal)
                .execute(services.db.pool())
                .await
                .unwrap();
            sqlx::query(
                "INSERT INTO shared_session_cache
                  (share_id, viewer_user_id, workspace_id, session_id, schema_version, content_revision,
                   title, body_json, attachments_json, capability, manage_access, access_version, web_editable, published_at)
                 VALUES (?, ?, ?, ?, 1, 4, 'Owner Note', ?, '[]', 'editor', 1, 1, 1, '2026-07-21T10:00:00Z')",
            )
            .bind(SHARE)
            .bind(ACCOUNT)
            .bind(ACCOUNT)
            .bind(&sid)
            .bind(old_str)
            .execute(services.db.pool())
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO session_share_sync_state
                   (viewer_user_id, share_id, session_id, acknowledged_content_revision, baseline_source_hash, status, updated_at)
                 VALUES (?, ?, ?, 4, ?, 'clean', '2026-07-21T10:00:00Z')",
            )
            .bind(ACCOUNT)
            .bind(SHARE)
            .bind(&sid)
            .bind(old_hash)
            .execute(services.db.pool())
            .await
            .unwrap();
            // Inject a simulated failure on the sync-state write to verify full rollback.
            sqlx::query(
                "CREATE TRIGGER fail_sync_state_write
                 BEFORE UPDATE ON session_share_sync_state
                 BEGIN SELECT RAISE(ABORT, 'simulated sync_state failure'); END",
            )
            .execute(services.db.pool())
            .await
            .unwrap();
            Ok(())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();

    let mutations = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let put_mock = Mock::given(method("PUT"))
        .and(path(format!("/sync/shares/{SHARE}/snapshot")))
        .respond_with(RecordingResponder {
            mutations: mutations.clone(),
            template: ResponseTemplate::new(200).set_body_json(published_snapshot_json(
                5,
                "Owner Note",
                updated_body,
                json!([]),
            )),
        })
        .expect(2)
        .mount_as_scoped(&server)
        .await;

    // 1. Sync-state write fails -> entire transaction rolls back so cache, journal, and sync state
    //    all remain at rev 4 with `pending` intact.
    assert!(
        cloud
            .publish_managed_share_if_changed(session_id.clone())
            .await
            .is_err()
    );
    let sid = session_id.0.to_string();
    let (cache_rev, journal_rev, has_pending, ack_rev): (i64, u64, bool, i64) = runtime
        .service(move |services| async move {
            let cache_rev: i64 = sqlx::query_scalar(
                "SELECT content_revision FROM shared_session_cache WHERE viewer_user_id = ? AND share_id = ?",
            )
            .bind(ACCOUNT)
            .bind(SHARE)
            .fetch_one(services.db.pool())
            .await
            .unwrap();
            let raw_journal: String =
                sqlx::query_scalar("SELECT value_json FROM app_settings WHERE id = ?")
                    .bind(format!("gpui.share.{ACCOUNT}.{sid}"))
                    .fetch_one(services.db.pool())
                    .await
                    .unwrap();
            let parsed: Value = serde_json::from_str(&raw_journal).unwrap();
            let ack_rev: i64 = sqlx::query_scalar(
                "SELECT acknowledged_content_revision FROM session_share_sync_state
                 WHERE viewer_user_id = ? AND share_id = ?",
            )
            .bind(ACCOUNT)
            .bind(SHARE)
            .fetch_one(services.db.pool())
            .await
            .unwrap();
            Ok((
                cache_rev,
                parsed["revision"].as_u64().unwrap(),
                !parsed["pending"].is_null(),
                ack_rev,
            ))
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!(cache_rev, 4);
    assert_eq!(journal_rev, 4);
    assert!(has_pending);
    assert_eq!(ack_rev, 4);

    // 2. Remove simulated failure; retry replays the SAME mutationId and commits all three at rev 5.
    runtime
        .service(|services| async move {
            sqlx::query("DROP TRIGGER fail_sync_state_write")
                .execute(services.db.pool())
                .await
                .unwrap();
            Ok(())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();

    assert_eq!(
        cloud
            .publish_managed_share_if_changed(session_id.clone())
            .await
            .unwrap(),
        AutoPublishOutcome::Published
    );
    drop(put_mock);

    let seen = mutations.lock().unwrap().clone();
    assert_eq!(seen.len(), 2);
    assert_eq!(
        seen[0], seen[1],
        "retry after rolled-back receipt commit must replay the exact same mutationId"
    );
    let sid = session_id.0.to_string();
    let (cache_rev, journal_rev, ack_rev): (i64, u64, i64) = runtime
        .service(move |services| async move {
            let cache_rev: i64 = sqlx::query_scalar(
                "SELECT content_revision FROM shared_session_cache WHERE viewer_user_id = ? AND share_id = ?",
            )
            .bind(ACCOUNT)
            .bind(SHARE)
            .fetch_one(services.db.pool())
            .await
            .unwrap();
            let raw_journal: String =
                sqlx::query_scalar("SELECT value_json FROM app_settings WHERE id = ?")
                    .bind(format!("gpui.share.{ACCOUNT}.{sid}"))
                    .fetch_one(services.db.pool())
                    .await
                    .unwrap();
            let parsed: Value = serde_json::from_str(&raw_journal).unwrap();
            let ack_rev: i64 = sqlx::query_scalar(
                "SELECT acknowledged_content_revision FROM session_share_sync_state
                 WHERE viewer_user_id = ? AND share_id = ?",
            )
            .bind(ACCOUNT)
            .bind(SHARE)
            .fetch_one(services.db.pool())
            .await
            .unwrap();
            Ok((cache_rev, parsed["revision"].as_u64().unwrap(), ack_rev))
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!((cache_rev, journal_rev, ack_rev), (5, 5, 5));

    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn outbound_desktop_publish_translates_local_attachment_ids_to_shared_ids() {
    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("outbound_att_map.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let cloud = fixture_cloud(&runtime, &server).await;

    let sha = "d".repeat(64);
    let local_base_doc = json!({
        "type": "doc",
        "content": [
            {"type": "paragraph", "content": [{"type": "text", "text": "Base text"}]},
            {"type": "image", "attrs": {"attachmentId": ATT_LOCAL}}
        ]
    });
    let shared_base_doc = json!({
        "type": "doc",
        "content": [
            {"type": "paragraph", "content": [{"type": "text", "text": "Base text"}]},
            {"type": "image", "attrs": {"sharedAttachmentId": ATT_SHARED}}
        ]
    });
    let web_edited_doc = json!({
        "type": "doc",
        "content": [
            {"type": "paragraph", "content": [{"type": "text", "text": "Web edited text"}]},
            {"type": "image", "attrs": {"sharedAttachmentId": ATT_SHARED}}
        ]
    });
    let shared_attachments = vec![json!({
        "id": ATT_SHARED,
        "filename": "whiteboard.png",
        "contentType": "image/png",
        "sizeBytes": 2048,
        "sha256": sha
    })];

    let session_id = seed_owner_summary(&runtime, "Design", &local_base_doc, "sum-img").await;
    let sid = session_id.0.to_string();
    let web_str = web_edited_doc.to_string();
    let base_str = shared_base_doc.to_string();
    let att_str = Value::Array(shared_attachments.clone()).to_string();
    let sha_clone = sha.clone();
    runtime
        .service(move |services| async move {
            sqlx::query(
                "INSERT INTO session_attachments (id, workspace_id, session_id, filename, content_type, size_bytes, sha256)
                 VALUES (?, ?, ?, 'whiteboard.png', 'image/png', 2048, ?)",
            )
            .bind(ATT_LOCAL)
            .bind(ACCOUNT)
            .bind(&sid)
            .bind(sha_clone)
            .execute(services.db.pool())
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO shared_session_cache
                  (share_id, viewer_user_id, workspace_id, session_id, schema_version, content_revision,
                   title, body_json, attachments_json, capability, manage_access, access_version, web_editable,
                   web_edit_base_content_revision, web_edit_base_title, web_edit_base_body_json, published_at)
                 VALUES (?, ?, ?, ?, 1, 2, 'Design', ?, ?, 'editor', 1, 1, 1,
                         1, 'Design', ?, '2026-07-21T12:00:00Z')",
            )
            .bind(SHARE)
            .bind(ACCOUNT)
            .bind(ACCOUNT)
            .bind(&sid)
            .bind(web_str)
            .bind(att_str)
            .bind(base_str)
            .execute(services.db.pool())
            .await
            .unwrap();
            Ok(())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();

    let ack_mock = Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/acknowledge_session_share_web_edits"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
            "share_id": SHARE,
            "acknowledged_content_revision": 2,
            "was_pending": true
        }])))
        .expect(1)
        .mount_as_scoped(&server)
        .await;

    // 1. Import web edit -> local SQLite stores `attachmentId = ATT_LOCAL`.
    assert_eq!(
        cloud
            .reconcile_managed_share_snapshot(ManagedShareSnapshotInput {
                account_id: ACCOUNT.into(),
                share_id: SHARE.into(),
                session_id: session_id.0.to_string(),
                workspace_id: ACCOUNT.into(),
                content_revision: 2,
                title: "Design".into(),
                body: web_edited_doc,
                attachments: shared_attachments.clone(),
                web_edit_base: Some(WebEditBase {
                    content_revision: 1,
                    title: "Design".into(),
                    body: shared_base_doc,
                }),
            })
            .await
            .unwrap(),
        ReconciliationOutcome::Imported
    );
    drop(ack_mock);

    // 2. Owner makes a text edit locally while keeping the imported image as `attachmentId`.
    let owner_local_edited = json!({
        "type": "doc",
        "content": [
            {"type": "paragraph", "content": [{"type": "text", "text": "Owner follow-up edit"}]},
            {"type": "image", "attrs": {"attachmentId": ATT_LOCAL}}
        ]
    });
    let expected_outbound_body = json!({
        "type": "doc",
        "content": [
            {"type": "paragraph", "content": [{"type": "text", "text": "Owner follow-up edit"}]},
            {"type": "image", "attrs": {"sharedAttachmentId": ATT_SHARED}}
        ]
    });
    let owner_local_str = owner_local_edited.to_string();
    runtime
        .service(move |services| async move {
            sqlx::query("UPDATE session_documents SET body = ? WHERE id = 'sum-img'")
                .bind(owner_local_str)
                .execute(services.db.pool())
                .await
                .unwrap();
            Ok(())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();

    // 3. Outbound desktop-publish PUT MUST carry `sharedAttachmentId: ATT_SHARED` (NOT local ID).
    let put_mock = Mock::given(method("PUT"))
        .and(path(format!("/sync/shares/{SHARE}/snapshot")))
        .and(wiremock::matchers::body_partial_json(json!({
            "baseRevision": 2,
            "body": expected_outbound_body,
            "attachmentIds": [ATT_SHARED]
        })))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(published_snapshot_json(
                3,
                "Design",
                expected_outbound_body.clone(),
                Value::Array(shared_attachments),
            )),
        )
        .expect(1)
        .mount_as_scoped(&server)
        .await;

    assert_eq!(
        cloud
            .publish_managed_share_if_changed(session_id)
            .await
            .unwrap(),
        AutoPublishOutcome::Published
    );
    drop(put_mock);

    // Local SQLite storage keeps the local `attachmentId` intact.
    let stored_local: String = runtime
        .service(|services| async move {
            Ok(
                sqlx::query_scalar("SELECT body FROM session_documents WHERE id = 'sum-img'")
                    .fetch_one(services.db.pool())
                    .await
                    .unwrap(),
            )
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert!(stored_local.contains(ATT_LOCAL));
    assert!(!stored_local.contains(ATT_SHARED));

    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn stale_reconciliation_snapshot_older_than_acknowledged_revision_does_not_record_conflict() {
    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("stale_reconcile.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let cloud = fixture_cloud(&runtime, &server).await;

    let base_doc = doc("Rev 1 base");
    let rev2_doc = doc("Stale Rev 2 body");
    let rev3_doc = doc("Fresh Rev 3 body");
    let session_id = seed_owner_summary(&runtime, "Base Title", &base_doc, "sum-stale").await;
    let sid = session_id.0.to_string();
    let journal = json!({
        "share_id": SHARE,
        "workspace_id": ACCOUNT,
        "revision": 1,
        "pending": null,
        "conflict": null,
        "attachments": [],
        "source": null
    })
    .to_string();
    runtime
        .service(move |services| async move {
            sqlx::query("INSERT INTO app_settings (id, value_json) VALUES (?, ?)")
                .bind(format!("gpui.share.{ACCOUNT}.{sid}"))
                .bind(journal)
                .execute(services.db.pool())
                .await
                .unwrap();
            Ok(())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();

    let ack_rev3 = Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/acknowledge_session_share_web_edits"))
        .and(body_json(json!({
            "p_share_id": SHARE,
            "p_expected_content_revision": 3
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
            "share_id": SHARE,
            "acknowledged_content_revision": 3,
            "was_pending": true
        }])))
        .expect(1)
        .mount_as_scoped(&server)
        .await;

    // 1. Newer rev 3 imports cleanly -> sync_state becomes clean at ack rev 3.
    assert_eq!(
        cloud
            .reconcile_managed_share_snapshot(ManagedShareSnapshotInput {
                account_id: ACCOUNT.into(),
                share_id: SHARE.into(),
                session_id: session_id.0.to_string(),
                workspace_id: ACCOUNT.into(),
                content_revision: 3,
                title: "Rev 3 Title".into(),
                body: rev3_doc,
                attachments: vec![],
                web_edit_base: Some(WebEditBase {
                    content_revision: 1,
                    title: "Base Title".into(),
                    body: base_doc.clone(),
                }),
            })
            .await
            .unwrap(),
        ReconciliationOutcome::Imported
    );
    drop(ack_rev3);

    // 2. Out-of-order older snapshot rev 2 (also based on rev 1) arrives afterward -> MUST return
    //    UpToDate without writing status='conflict' or a stale conflict payload.
    assert_eq!(
        cloud
            .reconcile_managed_share_snapshot(ManagedShareSnapshotInput {
                account_id: ACCOUNT.into(),
                share_id: SHARE.into(),
                session_id: session_id.0.to_string(),
                workspace_id: ACCOUNT.into(),
                content_revision: 2,
                title: "Rev 2 Title".into(),
                body: rev2_doc,
                attachments: vec![],
                web_edit_base: Some(WebEditBase {
                    content_revision: 1,
                    title: "Base Title".into(),
                    body: base_doc,
                }),
            })
            .await
            .unwrap(),
        ReconciliationOutcome::UpToDate
    );

    let sid = session_id.0.to_string();
    let (status, ack_rev, local_body, has_conflict): (String, i64, String, bool) = runtime
        .service(move |services| async move {
            let (status, ack_rev): (String, i64) = sqlx::query_as(
                "SELECT status, acknowledged_content_revision FROM session_share_sync_state
                 WHERE viewer_user_id = ? AND share_id = ?",
            )
            .bind(ACCOUNT)
            .bind(SHARE)
            .fetch_one(services.db.pool())
            .await
            .unwrap();
            let body: String =
                sqlx::query_scalar("SELECT body FROM session_documents WHERE id = 'sum-stale'")
                    .fetch_one(services.db.pool())
                    .await
                    .unwrap();
            let raw_journal: String =
                sqlx::query_scalar("SELECT value_json FROM app_settings WHERE id = ?")
                    .bind(format!("gpui.share.{ACCOUNT}.{sid}"))
                    .fetch_one(services.db.pool())
                    .await
                    .unwrap();
            let parsed: Value = serde_json::from_str(&raw_journal).unwrap();
            Ok((status, ack_rev, body, !parsed["conflict"].is_null()))
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!(status, "clean");
    assert_eq!(ack_rev, 3);
    assert!(local_body.contains("Fresh Rev 3 body"));
    assert!(!has_conflict);

    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn reconcile_aborts_when_active_account_differs_from_snapshot_account() {
    const ACCOUNT_B: &str = "99999999-9999-4999-8999-999999999999";

    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("reconcile_account_mismatch.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();

    // Sign CloudServices into ACCOUNT_B while passing a snapshot captured under ACCOUNT (A).
    let store = Arc::new(MemoryStore::default());
    let mut session_b = session_json(now() + 3600, "token-b");
    session_b["user"]["id"] = json!(ACCOUNT_B);
    store
        .write(
            "fixture:session".into(),
            Zeroizing::new(session_b.to_string()),
        )
        .await
        .unwrap();
    let cloud = CloudServices::new(
        runtime.clone(),
        config(&server, "fixture"),
        store,
        Arc::new(FixtureHost),
    )
    .await
    .unwrap();

    let base_doc = doc("Account A local base");
    let web_doc = doc("Account A web edit");
    let session_id = seed_owner_summary(&runtime, "Base Title", &base_doc, "sum-acct").await;

    Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/acknowledge_session_share_web_edits"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&server)
        .await;

    let outcome = cloud
        .reconcile_managed_share_snapshot(ManagedShareSnapshotInput {
            account_id: ACCOUNT.into(),
            share_id: SHARE.into(),
            session_id: session_id.0.to_string(),
            workspace_id: ACCOUNT.into(),
            content_revision: 2,
            title: "Account A Web Title".into(),
            body: web_doc,
            attachments: vec![],
            web_edit_base: Some(WebEditBase {
                content_revision: 1,
                title: "Base Title".into(),
                body: base_doc,
            }),
        })
        .await
        .unwrap();
    assert_eq!(outcome, ReconciliationOutcome::Skipped);

    // Local document untouched and NO sync state written under ACCOUNT_B or ACCOUNT.
    let (local_body, sync_rows): (String, i64) = runtime
        .service(|services| async move {
            let body: String =
                sqlx::query_scalar("SELECT body FROM session_documents WHERE id = 'sum-acct'")
                    .fetch_one(services.db.pool())
                    .await
                    .unwrap();
            let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM session_share_sync_state")
                .fetch_one(services.db.pool())
                .await
                .unwrap();
            Ok((body, count))
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert!(local_body.contains("Account A local base"));
    assert_eq!(sync_rows, 0);

    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn auto_publish_retries_deferred_reconciliation_once_editor_flush_recovers() {
    use std::sync::atomic::{AtomicBool, Ordering};

    struct ToggleFlushHost(Arc<AtomicBool>);

    impl CloudHost for ToggleFlushHost {
        fn open_url(&self, _: reqwest::Url) -> BoxFuture<'static, desktop_runtime::Result<()>> {
            Box::pin(async { Ok(()) })
        }
        fn copy_text(
            &self,
            _: Zeroizing<String>,
        ) -> BoxFuture<'static, desktop_runtime::Result<()>> {
            Box::pin(async { Ok(()) })
        }
        fn export_recovery(
            &self,
            _: Zeroizing<String>,
        ) -> BoxFuture<'static, desktop_runtime::Result<()>> {
            Box::pin(async { Ok(()) })
        }
        fn flush_editor(&self, _: SessionId) -> BoxFuture<'static, desktop_runtime::Result<()>> {
            let fail = self.0.load(Ordering::SeqCst);
            Box::pin(async move {
                if fail {
                    Err(desktop_runtime::ServiceError::Failed(
                        "Finish composition before flushing".into(),
                    ))
                } else {
                    Ok(())
                }
            })
        }
    }

    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("autopub_deferred_retry.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();

    let store = Arc::new(MemoryStore::default());
    store
        .write(
            "fixture:session".into(),
            Zeroizing::new(session_json(now() + 3600, "fixture-token").to_string()),
        )
        .await
        .unwrap();
    let fail_flush = Arc::new(AtomicBool::new(true));
    let cloud = CloudServices::new(
        runtime.clone(),
        config(&server, "fixture"),
        store,
        Arc::new(ToggleFlushHost(fail_flush.clone())),
    )
    .await
    .unwrap();

    let base_body = doc("Base content");
    let web_body = doc("Collaborator web edit");
    let session_id = seed_owner_summary(&runtime, "Base Title", &base_body, "sum-def-ap").await;
    let sid = session_id.0.to_string();
    let web_str = web_body.to_string();
    let base_str = base_body.to_string();
    runtime
        .service(move |services| async move {
            sqlx::query(
                "INSERT INTO shared_session_cache
                  (share_id, viewer_user_id, workspace_id, session_id, schema_version, content_revision,
                   title, body_json, attachments_json, capability, manage_access, access_version, web_editable,
                   web_edit_base_content_revision, web_edit_base_title, web_edit_base_body_json, published_at)
                 VALUES (?, ?, ?, ?, 1, 2, 'Web Title', ?, '[]', 'editor', 1, 1, 1,
                         1, 'Base Title', ?, '2026-07-21T12:00:00Z')",
            )
            .bind(SHARE)
            .bind(ACCOUNT)
            .bind(ACCOUNT)
            .bind(&sid)
            .bind(web_str)
            .bind(base_str)
            .execute(services.db.pool())
            .await
            .unwrap();
            Ok(())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();

    // While flush fails, auto-publish defers without acknowledging.
    assert_eq!(
        cloud
            .publish_managed_share_if_changed(session_id.clone())
            .await
            .unwrap(),
        AutoPublishOutcome::Skipped
    );

    // Once flush recovers, auto-publish retries reconciliation against the pending web_edit_base,
    // importing and acknowledging the web revision instead of staying stuck at Conflict.
    fail_flush.store(false, Ordering::SeqCst);
    let ack_mock = Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/acknowledge_session_share_web_edits"))
        .and(body_json(json!({
            "p_share_id": SHARE,
            "p_expected_content_revision": 2
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
            "share_id": SHARE,
            "acknowledged_content_revision": 2,
            "was_pending": true
        }])))
        .expect(1)
        .mount_as_scoped(&server)
        .await;

    assert_eq!(
        cloud
            .publish_managed_share_if_changed(session_id)
            .await
            .unwrap(),
        AutoPublishOutcome::Unchanged
    );
    drop(ack_mock);

    let imported_body: String = runtime
        .service(|services| async move {
            Ok(
                sqlx::query_scalar("SELECT body FROM session_documents WHERE id = 'sum-def-ap'")
                    .fetch_one(services.db.pool())
                    .await
                    .unwrap(),
            )
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert!(imported_body.contains("Collaborator web edit"));

    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn reconcile_attachment_only_revision_updates_journal_manifest_for_next_auto_publish() {
    use wiremock::matchers::body_partial_json;

    const REC_ATT: &str = "77777777-7777-4777-8777-777777777777";

    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("reconcile_att_manifest.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let cloud = fixture_cloud(&runtime, &server).await;

    let body_v1 = doc("Unchanged note text");
    let session_id = seed_owner_summary(&runtime, "Sync Title", &body_v1, "sum-att").await;
    let sid = session_id.0.to_string();
    let body_v1_str = body_v1.to_string();
    let hash_v1 = hash_share_projection("Sync Title", &body_v1);
    let journal_v4 = json!({
        "share_id": SHARE,
        "workspace_id": ACCOUNT,
        "revision": 4,
        "pending": null,
        "conflict": null,
        "attachments": [],
        "source": null,
        "summary_id": "sum-att"
    })
    .to_string();
    runtime
        .service(move |services| async move {
            sqlx::query("INSERT INTO app_settings (id, value_json) VALUES (?, ?)")
                .bind(format!("gpui.share.{ACCOUNT}.{sid}"))
                .bind(journal_v4)
                .execute(services.db.pool())
                .await
                .unwrap();
            sqlx::query(
                "INSERT INTO shared_session_cache
                  (share_id, viewer_user_id, workspace_id, session_id, schema_version, content_revision,
                   title, body_json, attachments_json, capability, manage_access, access_version, web_editable, published_at)
                 VALUES (?, ?, ?, ?, 1, 4, 'Sync Title', ?, '[]', 'editor', 1, 1, 1, '2026-07-21T12:00:00Z')",
            )
            .bind(SHARE)
            .bind(ACCOUNT)
            .bind(ACCOUNT)
            .bind(&sid)
            .bind(body_v1_str)
            .execute(services.db.pool())
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO session_share_sync_state
                   (viewer_user_id, share_id, session_id, acknowledged_content_revision, baseline_source_hash, status, updated_at)
                 VALUES (?, ?, ?, 4, ?, 'clean', '2026-07-21T12:00:00Z')",
            )
            .bind(ACCOUNT)
            .bind(SHARE)
            .bind(&sid)
            .bind(hash_v1)
            .execute(services.db.pool())
            .await
            .unwrap();
            Ok(())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();

    // Another device shares a recording at rev 5 without changing note text.
    let recording_att = json!({
        "id": REC_ATT,
        "filename": "recording.m4a",
        "contentType": "audio/mp4",
        "sizeBytes": 4096,
        "sha256": "c".repeat(64)
    });
    assert_eq!(
        cloud
            .reconcile_managed_share_snapshot(ManagedShareSnapshotInput {
                account_id: ACCOUNT.into(),
                share_id: SHARE.into(),
                session_id: session_id.0.to_string(),
                workspace_id: ACCOUNT.into(),
                content_revision: 5,
                title: "Sync Title".into(),
                body: body_v1.clone(),
                attachments: vec![recording_att.clone()],
                web_edit_base: None,
            })
            .await
            .unwrap(),
        ReconciliationOutcome::UpToDate
    );

    // Sync state and publication journal must advance atomically with the new attachment manifest.
    let sid = session_id.0.to_string();
    let (ack_rev, journal_rev, journal_atts): (i64, u64, Vec<Value>) = runtime
        .service(move |services| async move {
            let ack_rev: i64 = sqlx::query_scalar(
                "SELECT acknowledged_content_revision FROM session_share_sync_state
                 WHERE viewer_user_id = ? AND share_id = ?",
            )
            .bind(ACCOUNT)
            .bind(SHARE)
            .fetch_one(services.db.pool())
            .await
            .unwrap();
            let raw: String =
                sqlx::query_scalar("SELECT value_json FROM app_settings WHERE id = ?")
                    .bind(format!("gpui.share.{ACCOUNT}.{sid}"))
                    .fetch_one(services.db.pool())
                    .await
                    .unwrap();
            let parsed: Value = serde_json::from_str(&raw).unwrap();
            Ok((
                ack_rev,
                parsed["revision"].as_u64().unwrap(),
                parsed["attachments"].as_array().cloned().unwrap(),
            ))
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!(ack_rev, 5);
    assert_eq!(journal_rev, 5);
    assert_eq!(journal_atts.len(), 1);
    assert_eq!(journal_atts[0]["id"], REC_ATT);

    // Edit text locally and reflect rev 5 in cache: next auto-publish MUST send [REC_ATT] on baseRevision 5.
    let body_v2 = doc("Edited text on Device A");
    let body_v2_str = body_v2.to_string();
    let att_json_str = Value::Array(vec![recording_att.clone()]).to_string();
    runtime
        .service(move |services| async move {
            sqlx::query("UPDATE session_documents SET body = ? WHERE id = 'sum-att'")
                .bind(body_v2_str)
                .execute(services.db.pool())
                .await
                .unwrap();
            sqlx::query(
                "UPDATE shared_session_cache
                 SET content_revision = 5, attachments_json = ?
                 WHERE viewer_user_id = ? AND share_id = ?",
            )
            .bind(att_json_str)
            .bind(ACCOUNT)
            .bind(SHARE)
            .execute(services.db.pool())
            .await
            .unwrap();
            Ok(())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();

    let put_with_rec = Mock::given(method("PUT"))
        .and(path(format!("/sync/shares/{SHARE}/snapshot")))
        .and(body_partial_json(json!({
            "baseRevision": 5,
            "attachmentIds": [REC_ATT]
        })))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(published_snapshot_json(
                6,
                "Sync Title",
                body_v2.clone(),
                json!([recording_att]),
            )),
        )
        .expect(1)
        .mount_as_scoped(&server)
        .await;

    assert_eq!(
        cloud
            .publish_managed_share_if_changed(session_id.clone())
            .await
            .unwrap(),
        AutoPublishOutcome::Published
    );
    drop(put_with_rec);

    // Unsharing elsewhere at rev 7 (same text, empty attachments) updates journal to [] so next publish drops REC_ATT.
    assert_eq!(
        cloud
            .reconcile_managed_share_snapshot(ManagedShareSnapshotInput {
                account_id: ACCOUNT.into(),
                share_id: SHARE.into(),
                session_id: session_id.0.to_string(),
                workspace_id: ACCOUNT.into(),
                content_revision: 7,
                title: "Sync Title".into(),
                body: body_v2,
                attachments: vec![],
                web_edit_base: None,
            })
            .await
            .unwrap(),
        ReconciliationOutcome::UpToDate
    );

    let body_v3 = doc("Second edit after unshare");
    let body_v3_str = body_v3.to_string();
    runtime
        .service(move |services| async move {
            sqlx::query("UPDATE session_documents SET body = ? WHERE id = 'sum-att'")
                .bind(body_v3_str)
                .execute(services.db.pool())
                .await
                .unwrap();
            sqlx::query(
                "UPDATE shared_session_cache
                 SET content_revision = 7, attachments_json = '[]'
                 WHERE viewer_user_id = ? AND share_id = ?",
            )
            .bind(ACCOUNT)
            .bind(SHARE)
            .execute(services.db.pool())
            .await
            .unwrap();
            Ok(())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();

    let put_without_rec = Mock::given(method("PUT"))
        .and(path(format!("/sync/shares/{SHARE}/snapshot")))
        .and(body_partial_json(json!({
            "baseRevision": 7,
            "attachmentIds": []
        })))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(published_snapshot_json(
                8,
                "Sync Title",
                body_v3,
                json!([]),
            )),
        )
        .expect(1)
        .mount_as_scoped(&server)
        .await;

    assert_eq!(
        cloud
            .publish_managed_share_if_changed(session_id)
            .await
            .unwrap(),
        AutoPublishOutcome::Published
    );
    drop(put_without_rec);

    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn keep_web_copy_keeps_conflict_open_when_attachment_metadata_read_fails() {
    use crate::product::{cloud::ConflictDecision, services::Scope};

    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("keep_web_att_meta_err.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let cloud = fixture_cloud(&runtime, &server).await;

    let sha = "d".repeat(64);
    let local_body = json!({
        "type": "doc",
        "content": [
            {"type": "paragraph", "content": [{"type": "text", "text": "Desktop copy with file"}]},
            {"type": "fileAttachment", "attrs": {"attachmentId": ATT_LOCAL, "name": "deck.pdf"}}
        ]
    });
    let shared_att = json!({
        "id": ATT_SHARED,
        "filename": "deck.pdf",
        "contentType": "application/pdf",
        "sizeBytes": 1024,
        "sha256": sha
    });
    let remote_body = json!({
        "type": "doc",
        "content": [
            {"type": "paragraph", "content": [{"type": "text", "text": "Collaborator web copy"}]},
            {"type": "fileAttachment", "attrs": {"sharedAttachmentId": ATT_SHARED, "name": "deck.pdf"}}
        ]
    });
    let session_id = seed_owner_summary(&runtime, "Owner Title", &local_body, "sum-att-err").await;
    let sid = session_id.0.to_string();
    let remote_rev4 =
        published_snapshot_json(4, "Web Title", remote_body.clone(), json!([shared_att]));
    let journal = json!({
        "share_id": SHARE,
        "workspace_id": ACCOUNT,
        "revision": 3,
        "pending": null,
        "conflict": remote_rev4,
        "attachments": [shared_att],
        "source": null
    })
    .to_string();
    let remote_str = remote_body.to_string();
    let att_str = json!([shared_att]).to_string();
    let base_str = doc("Base rev 3").to_string();
    let base_hash = hash_share_projection("Owner Title", &doc("Base rev 3"));
    let sha_clone = sha.clone();
    runtime
        .service(move |services| async move {
            sqlx::query(
                "INSERT INTO session_attachments (id, workspace_id, session_id, filename, content_type, size_bytes, sha256)
                 VALUES (?, ?, ?, 'deck.pdf', 'application/pdf', 1024, ?)",
            )
            .bind(ATT_LOCAL)
            .bind(ACCOUNT)
            .bind(&sid)
            .bind(sha_clone)
            .execute(services.db.pool())
            .await
            .unwrap();
            sqlx::query("INSERT INTO app_settings (id, value_json) VALUES (?, ?)")
                .bind(format!("gpui.share.{ACCOUNT}.{sid}"))
                .bind(journal)
                .execute(services.db.pool())
                .await
                .unwrap();
            sqlx::query(
                "INSERT INTO shared_session_cache
                  (share_id, viewer_user_id, workspace_id, session_id, schema_version, content_revision,
                   title, body_json, attachments_json, capability, manage_access, access_version, web_editable,
                   web_edit_base_content_revision, web_edit_base_title, web_edit_base_body_json, published_at)
                 VALUES (?, ?, ?, ?, 1, 4, 'Web Title', ?, ?, 'editor', 1, 1, 1,
                         3, 'Owner Title', ?, '2026-07-21T12:00:00Z')",
            )
            .bind(SHARE)
            .bind(ACCOUNT)
            .bind(ACCOUNT)
            .bind(&sid)
            .bind(remote_str)
            .bind(att_str)
            .bind(base_str)
            .execute(services.db.pool())
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO session_share_sync_state
                   (viewer_user_id, share_id, session_id, acknowledged_content_revision, baseline_source_hash, status, updated_at)
                 VALUES (?, ?, ?, 3, ?, 'conflict', '2026-07-21T12:00:00Z')",
            )
            .bind(ACCOUNT)
            .bind(SHARE)
            .bind(&sid)
            .bind(base_hash)
            .execute(services.db.pool())
            .await
            .unwrap();
            sqlx::query("ALTER TABLE session_attachments RENAME TO session_attachments_unavailable")
                .execute(services.db.pool())
                .await
                .unwrap();
            Ok(())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();

    Mock::given(method("PUT"))
        .and(path(format!("/sync/shares/{SHARE}/snapshot")))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&server)
        .await;

    let scope = Scope {
        account_id: Some(ACCOUNT.into()),
        session_id: Some(session_id.clone()),
        ..Scope::default()
    };

    // Metadata read failure must keep the conflict open (and not acknowledge remotely) instead of
    // recording untranslated markers.
    let no_ack = Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/acknowledge_session_share_web_edits"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount_as_scoped(&server)
        .await;
    assert!(
        cloud
            .resolve_conflict(scope.clone(), 4, ConflictDecision::KeepRemote)
            .await
            .is_err()
    );
    drop(no_ack);
    let sid = session_id.0.to_string();
    let (status, base_rev, has_conflict): (String, Option<i64>, bool) = runtime
        .service(move |services| async move {
            let status: String = sqlx::query_scalar(
                "SELECT status FROM session_share_sync_state WHERE viewer_user_id = ? AND share_id = ?",
            )
            .bind(ACCOUNT)
            .bind(SHARE)
            .fetch_one(services.db.pool())
            .await
            .unwrap();
            let base_rev: Option<i64> = sqlx::query_scalar(
                "SELECT web_edit_base_content_revision FROM shared_session_cache
                 WHERE viewer_user_id = ? AND share_id = ?",
            )
            .bind(ACCOUNT)
            .bind(SHARE)
            .fetch_one(services.db.pool())
            .await
            .unwrap();
            let raw: String =
                sqlx::query_scalar("SELECT value_json FROM app_settings WHERE id = ?")
                    .bind(format!("gpui.share.{ACCOUNT}.{sid}"))
                    .fetch_one(services.db.pool())
                    .await
                    .unwrap();
            let parsed: Value = serde_json::from_str(&raw).unwrap();
            Ok((status, base_rev, !parsed["conflict"].is_null()))
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!(status, "conflict");
    assert_eq!(base_rev, Some(3));
    assert!(has_conflict);
    assert_eq!(
        cloud
            .publish_managed_share_if_changed(session_id.clone())
            .await
            .unwrap(),
        AutoPublishOutcome::Conflict
    );

    // Restoring metadata lets KeepRemote translate L -> S and record matching markers so
    // auto-publish does not overwrite the web copy.
    runtime
        .service(|services| async move {
            sqlx::query(
                "ALTER TABLE session_attachments_unavailable RENAME TO session_attachments",
            )
            .execute(services.db.pool())
            .await
            .unwrap();
            Ok(())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();

    let ack_4 = Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/acknowledge_session_share_web_edits"))
        .and(body_json(json!({
            "p_share_id": SHARE,
            "p_expected_content_revision": 4
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
            "share_id": SHARE,
            "acknowledged_content_revision": 4,
            "was_pending": true
        }])))
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    cloud
        .resolve_conflict(scope, 4, ConflictDecision::KeepRemote)
        .await
        .unwrap();
    drop(ack_4);
    assert_eq!(
        cloud
            .publish_managed_share_if_changed(session_id)
            .await
            .unwrap(),
        AutoPublishOutcome::Unchanged
    );

    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn reconcile_discards_stale_conflict_when_newer_revision_commits_first() {
    use sqlx::{Connection as _, sqlite::SqliteConnectOptions};
    use std::time::Duration;
    use tokio::sync::Notify;

    struct NotifyFlushHost(Arc<Notify>);

    impl CloudHost for NotifyFlushHost {
        fn open_url(&self, _: reqwest::Url) -> BoxFuture<'static, desktop_runtime::Result<()>> {
            Box::pin(async { Ok(()) })
        }
        fn copy_text(
            &self,
            _: Zeroizing<String>,
        ) -> BoxFuture<'static, desktop_runtime::Result<()>> {
            Box::pin(async { Ok(()) })
        }
        fn export_recovery(
            &self,
            _: Zeroizing<String>,
        ) -> BoxFuture<'static, desktop_runtime::Result<()>> {
            Box::pin(async { Ok(()) })
        }
        fn flush_editor(&self, _: SessionId) -> BoxFuture<'static, desktop_runtime::Result<()>> {
            let notify = self.0.clone();
            Box::pin(async move {
                notify.notify_waiters();
                Ok(())
            })
        }
    }

    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let db_path = directory.path().join("reconcile_race.sqlite");
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: db_path.clone(),
    })
    .unwrap();
    ready.receive().await.unwrap();

    let flush_done = Arc::new(Notify::new());
    let store = Arc::new(MemoryStore::default());
    store
        .write(
            "fixture:session".into(),
            Zeroizing::new(session_json(now() + 3600, "fixture-token").to_string()),
        )
        .await
        .unwrap();
    let cloud = CloudServices::new(
        runtime.clone(),
        config(&server, "fixture"),
        store,
        Arc::new(NotifyFlushHost(flush_done.clone())),
    )
    .await
    .unwrap();

    let rev1_doc = doc("Base rev 1");
    let local_diverged_doc = doc("Desktop diverged edit from rev 1");
    let rev2_doc = doc("Stale rev 2 edit");
    let rev3_doc = doc("Fresh rev 3 edit");
    // Seed the local desktop copy with content that ALREADY diverged from `rev1_doc` so stale
    // rev 2 fails `local_matches_base || sync_matches_base` and actually enters
    // `record_reconciliation_conflict_if_current` (not the import transaction).
    let session_id =
        seed_owner_summary(&runtime, "Base Title", &local_diverged_doc, "sum-race").await;
    let sid = session_id.0.to_string();
    let hash1 = hash_share_projection("Base Title", &rev1_doc);
    let journal_v1 = json!({
        "share_id": SHARE,
        "workspace_id": ACCOUNT,
        "revision": 1,
        "pending": null,
        "conflict": null,
        "attachments": [],
        "source": null,
        "summary_id": "sum-race"
    })
    .to_string();
    runtime
        .service(move |services| async move {
            sqlx::query("INSERT INTO app_settings (id, value_json) VALUES (?, ?)")
                .bind(format!("gpui.share.{ACCOUNT}.{sid}"))
                .bind(journal_v1)
                .execute(services.db.pool())
                .await
                .unwrap();
            sqlx::query(
                "INSERT INTO session_share_sync_state
                   (viewer_user_id, share_id, session_id, acknowledged_content_revision, baseline_source_hash, status, updated_at)
                 VALUES (?, ?, ?, 1, ?, 'clean', '2026-07-21T12:00:00Z')",
            )
            .bind(ACCOUNT)
            .bind(SHARE)
            .bind(&sid)
            .bind(hash1)
            .execute(services.db.pool())
            .await
            .unwrap();
            Ok(())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();

    // Hold a WAL write lock on a separate connection with rev 3's uncommitted updates so rev 2's
    // pre-transaction reads see clean rev 1 + Base rev 1, then pause on BEGIN IMMEDIATE until
    // rev 3 commits first.
    let mut writer =
        sqlx::SqliteConnection::connect_with(&SqliteConnectOptions::new().filename(&db_path))
            .await
            .unwrap();
    sqlx::query("BEGIN IMMEDIATE")
        .execute(&mut writer)
        .await
        .unwrap();
    let sid = session_id.0.to_string();
    let rev3_str = rev3_doc.to_string();
    let hash3 = hash_share_projection("Rev 3 Title", &rev3_doc);
    let journal_v3 = json!({
        "share_id": SHARE,
        "workspace_id": ACCOUNT,
        "revision": 3,
        "pending": null,
        "conflict": null,
        "attachments": [],
        "source": null,
        "summary_id": "sum-race"
    })
    .to_string();
    sqlx::query("UPDATE sessions SET title = 'Rev 3 Title' WHERE id = ?")
        .bind(&sid)
        .execute(&mut writer)
        .await
        .unwrap();
    sqlx::query("UPDATE session_documents SET body = ? WHERE id = 'sum-race'")
        .bind(&rev3_str)
        .execute(&mut writer)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE session_share_sync_state
         SET acknowledged_content_revision = 3, baseline_source_hash = ?, status = 'clean'
         WHERE viewer_user_id = ? AND share_id = ?",
    )
    .bind(&hash3)
    .bind(ACCOUNT)
    .bind(SHARE)
    .execute(&mut writer)
    .await
    .unwrap();
    sqlx::query("UPDATE app_settings SET value_json = ? WHERE id = ?")
        .bind(&journal_v3)
        .bind(format!("gpui.share.{ACCOUNT}.{sid}"))
        .execute(&mut writer)
        .await
        .unwrap();

    let flush_wait = flush_done.notified();
    let cloud_rev2 = cloud.clone();
    let sid_rev2 = session_id.0.to_string();
    let rev1_for_rev2 = rev1_doc.clone();
    let rev2_task = tokio::spawn(async move {
        cloud_rev2
            .reconcile_managed_share_snapshot(ManagedShareSnapshotInput {
                account_id: ACCOUNT.into(),
                share_id: SHARE.into(),
                session_id: sid_rev2,
                workspace_id: ACCOUNT.into(),
                content_revision: 2,
                title: "Rev 2 Title".into(),
                body: rev2_doc,
                attachments: vec![],
                web_edit_base: Some(WebEditBase {
                    content_revision: 1,
                    title: "Base Title".into(),
                    body: rev1_for_rev2,
                }),
            })
            .await
    });

    flush_wait.await;
    // Let rev 2 finish its WAL reads of clean rev 1 and park on BEGIN IMMEDIATE.
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert!(
        !rev2_task.is_finished(),
        "rev 2 reconciliation should be waiting on the write lock after reading clean rev 1"
    );

    // Commit rev 3 first, then let rev 2 proceed.
    sqlx::query("COMMIT").execute(&mut writer).await.unwrap();
    writer.close().await.unwrap();

    let outcome = rev2_task.await.unwrap().unwrap();
    assert_eq!(outcome, ReconciliationOutcome::UpToDate);

    let sid = session_id.0.to_string();
    let (status, ack_rev, local_body, has_conflict): (String, i64, String, bool) = runtime
        .service(move |services| async move {
            let (status, ack_rev): (String, i64) = sqlx::query_as(
                "SELECT status, acknowledged_content_revision FROM session_share_sync_state
                 WHERE viewer_user_id = ? AND share_id = ?",
            )
            .bind(ACCOUNT)
            .bind(SHARE)
            .fetch_one(services.db.pool())
            .await
            .unwrap();
            let body: String =
                sqlx::query_scalar("SELECT body FROM session_documents WHERE id = 'sum-race'")
                    .fetch_one(services.db.pool())
                    .await
                    .unwrap();
            let raw: String =
                sqlx::query_scalar("SELECT value_json FROM app_settings WHERE id = ?")
                    .bind(format!("gpui.share.{ACCOUNT}.{sid}"))
                    .fetch_one(services.db.pool())
                    .await
                    .unwrap();
            let parsed: Value = serde_json::from_str(&raw).unwrap();
            Ok((status, ack_rev, body, !parsed["conflict"].is_null()))
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!(status, "clean");
    assert_eq!(ack_rev, 3);
    assert!(local_body.contains("Fresh rev 3 edit"));
    assert!(!has_conflict);

    // Auto-publish must still work after the discarded stale rev 2 attempt.
    let edited = doc("Owner edit on top of rev 3");
    let edited_str = edited.to_string();
    runtime
        .service(move |services| async move {
            sqlx::query("UPDATE session_documents SET body = ? WHERE id = 'sum-race'")
                .bind(edited_str)
                .execute(services.db.pool())
                .await
                .unwrap();
            Ok(())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();

    let put_mock = Mock::given(method("PUT"))
        .and(path(format!("/sync/shares/{SHARE}/snapshot")))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(published_snapshot_json(
                4,
                "Rev 3 Title",
                edited,
                json!([]),
            )),
        )
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    assert_eq!(
        cloud
            .publish_managed_share_if_changed(session_id)
            .await
            .unwrap(),
        AutoPublishOutcome::Published
    );
    drop(put_mock);

    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn reconcile_uses_recorded_summary_id_and_conflicts_if_deleted_instead_of_overwriting_fallback()
 {
    use wiremock::matchers::body_partial_json;

    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("reconcile_summary_id.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let cloud = fixture_cloud(&runtime, &server).await;

    let base_doc = doc("Identical summary base");
    let rev2_doc = doc("Web edit rev 2");
    let rev3_doc = doc("Owner edit in A after import");
    let rev5_doc = doc("Web edit rev 5");
    let session_id = seed_owner_summary(&runtime, "Multi Summary", &base_doc, "sum-a").await;
    let sid = session_id.0.to_string();
    let base_str = base_doc.to_string();
    let base_hash = hash_share_projection("Multi Summary", &base_doc);
    let journal = json!({
        "share_id": SHARE,
        "workspace_id": ACCOUNT,
        "revision": 1,
        "pending": null,
        "conflict": null,
        "attachments": [],
        "source": null,
        "summary_id": "sum-a"
    })
    .to_string();
    runtime
        .service(move |services| async move {
            sqlx::query("UPDATE session_documents SET sort_order = 2 WHERE id = 'sum-a'")
                .execute(services.db.pool())
                .await
                .unwrap();
            // Fallback summary B sorts earlier and holds identical base text.
            sqlx::query(
                "INSERT INTO session_documents
                   (id, session_id, workspace_id, kind, body_format, body, sort_order)
                 VALUES ('sum-b', ?, ?, 'summary', 'prosemirror_json', ?, 1)",
            )
            .bind(&sid)
            .bind(ACCOUNT)
            .bind(base_str)
            .execute(services.db.pool())
            .await
            .unwrap();
            sqlx::query("INSERT INTO app_settings (id, value_json) VALUES (?, ?)")
                .bind(format!("gpui.share.{ACCOUNT}.{sid}"))
                .bind(journal)
                .execute(services.db.pool())
                .await
                .unwrap();
            sqlx::query(
                "INSERT INTO session_share_sync_state
                   (viewer_user_id, share_id, session_id, acknowledged_content_revision, baseline_source_hash, status, updated_at)
                 VALUES (?, ?, ?, 1, ?, 'clean', '2026-07-21T12:00:00Z')",
            )
            .bind(ACCOUNT)
            .bind(SHARE)
            .bind(&sid)
            .bind(base_hash)
            .execute(services.db.pool())
            .await
            .unwrap();
            Ok(())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();

    let ack_rev2 = Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/acknowledge_session_share_web_edits"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
            "share_id": SHARE,
            "acknowledged_content_revision": 2,
            "was_pending": true
        }])))
        .expect(1)
        .mount_as_scoped(&server)
        .await;

    // 1. When recorded summary A is present, import targets A even though B sorts earlier.
    assert_eq!(
        cloud
            .reconcile_managed_share_snapshot(ManagedShareSnapshotInput {
                account_id: ACCOUNT.into(),
                share_id: SHARE.into(),
                session_id: session_id.0.to_string(),
                workspace_id: ACCOUNT.into(),
                content_revision: 2,
                title: "Multi Summary".into(),
                body: rev2_doc.clone(),
                attachments: vec![],
                web_edit_base: Some(WebEditBase {
                    content_revision: 1,
                    title: "Multi Summary".into(),
                    body: base_doc,
                }),
            })
            .await
            .unwrap(),
        ReconciliationOutcome::Imported
    );
    drop(ack_rev2);

    let (body_a, body_b): (String, String) = runtime
        .service(|services| async move {
            let a: String =
                sqlx::query_scalar("SELECT body FROM session_documents WHERE id = 'sum-a'")
                    .fetch_one(services.db.pool())
                    .await
                    .unwrap();
            let b: String =
                sqlx::query_scalar("SELECT body FROM session_documents WHERE id = 'sum-b'")
                    .fetch_one(services.db.pool())
                    .await
                    .unwrap();
            Ok((a, b))
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert!(body_a.contains("Web edit rev 2"));
    assert!(body_b.contains("Identical summary base"));

    // 2. Saving a local edit in A while B still sorts earlier MUST auto-publish A's body (not B).
    let rev3_str = rev3_doc.to_string();
    runtime
        .service(move |services| async move {
            sqlx::query("UPDATE session_documents SET body = ? WHERE id = 'sum-a'")
                .bind(rev3_str)
                .execute(services.db.pool())
                .await
                .unwrap();
            Ok(())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    let put_rev3 = Mock::given(method("PUT"))
        .and(path(format!("/sync/shares/{SHARE}/snapshot")))
        .and(body_partial_json(json!({
            "baseRevision": 2,
            "title": "Multi Summary",
            "body": rev3_doc
        })))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(published_snapshot_json(
                3,
                "Multi Summary",
                rev3_doc.clone(),
                json!([]),
            )),
        )
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    assert_eq!(
        cloud
            .publish_managed_share_if_changed(session_id.clone())
            .await
            .unwrap(),
        AutoPublishOutcome::Published
    );
    drop(put_rev3);

    // 3. Renaming only the note title while B sorts earlier MUST still publish A's body (not B).
    let sid = session_id.0.to_string();
    runtime
        .service(move |services| async move {
            sqlx::query("UPDATE sessions SET title = 'Renamed Multi Summary' WHERE id = ?")
                .bind(&sid)
                .execute(services.db.pool())
                .await
                .unwrap();
            Ok(())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    let put_rev4 = Mock::given(method("PUT"))
        .and(path(format!("/sync/shares/{SHARE}/snapshot")))
        .and(body_partial_json(json!({
            "baseRevision": 3,
            "title": "Renamed Multi Summary",
            "body": rev3_doc
        })))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(published_snapshot_json(
                4,
                "Renamed Multi Summary",
                rev3_doc.clone(),
                json!([]),
            )),
        )
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    assert_eq!(
        cloud
            .publish_managed_share_if_changed(session_id.clone())
            .await
            .unwrap(),
        AutoPublishOutcome::Published
    );
    drop(put_rev4);

    // 4. Delete recorded summary A while fallback B matches rev 4's text: auto-publish MUST NOT
    //    silently publish B, and reconciliation MUST NOT overwrite B and MUST retain rev 5 as a
    //    conflict for review.
    let rev3_str = rev3_doc.to_string();
    runtime
        .service(move |services| async move {
            sqlx::query("UPDATE session_documents SET body = ? WHERE id = 'sum-b'")
                .bind(rev3_str)
                .execute(services.db.pool())
                .await
                .unwrap();
            sqlx::query(
                "UPDATE session_documents SET deleted_at = '2026-07-21T13:00:00Z' WHERE id = 'sum-a'",
            )
            .execute(services.db.pool())
            .await
            .unwrap();
            Ok(())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();

    let forbid_put_fallback = Mock::given(method("PUT"))
        .and(path(format!("/sync/shares/{SHARE}/snapshot")))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount_as_scoped(&server)
        .await;
    assert!(
        cloud
            .publish_managed_share_if_changed(session_id.clone())
            .await
            .is_err(),
        "deleting the recorded summary must not silently fall back to publishing summary B"
    );
    drop(forbid_put_fallback);

    assert_eq!(
        cloud
            .reconcile_managed_share_snapshot(ManagedShareSnapshotInput {
                account_id: ACCOUNT.into(),
                share_id: SHARE.into(),
                session_id: session_id.0.to_string(),
                workspace_id: ACCOUNT.into(),
                content_revision: 5,
                title: "Renamed Multi Summary".into(),
                body: rev5_doc,
                attachments: vec![],
                web_edit_base: Some(WebEditBase {
                    content_revision: 4,
                    title: "Renamed Multi Summary".into(),
                    body: rev3_doc,
                }),
            })
            .await
            .unwrap(),
        ReconciliationOutcome::Conflict
    );

    let sid = session_id.0.to_string();
    let (body_b_after, status, summary_id_after, conflict_rev): (
        String,
        String,
        Option<String>,
        Option<u64>,
    ) = runtime
        .service(move |services| async move {
            let b: String =
                sqlx::query_scalar("SELECT body FROM session_documents WHERE id = 'sum-b'")
                    .fetch_one(services.db.pool())
                    .await
                    .unwrap();
            let status: String = sqlx::query_scalar(
                "SELECT status FROM session_share_sync_state WHERE viewer_user_id = ? AND share_id = ?",
            )
            .bind(ACCOUNT)
            .bind(SHARE)
            .fetch_one(services.db.pool())
            .await
            .unwrap();
            let raw: String =
                sqlx::query_scalar("SELECT value_json FROM app_settings WHERE id = ?")
                    .bind(format!("gpui.share.{ACCOUNT}.{sid}"))
                    .fetch_one(services.db.pool())
                    .await
                    .unwrap();
            let parsed: Value = serde_json::from_str(&raw).unwrap();
            Ok((
                b,
                status,
                parsed["summary_id"].as_str().map(str::to_owned),
                parsed["conflict"]["contentRevision"].as_u64(),
            ))
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert!(
        body_b_after.contains("Owner edit in A after import")
            && !body_b_after.contains("Web edit rev 5"),
        "fallback summary B must not be overwritten when recorded summary A is gone"
    );
    assert_eq!(status, "conflict");
    assert_eq!(summary_id_after.as_deref(), Some("sum-a"));
    assert_eq!(conflict_rev, Some(5));

    // 5. Conflict review MUST still return the retained web copy with the deleted desktop summary
    //    marked unavailable, PublishLocal MUST still fail, and KeepRemote MUST clear the conflict
    //    while preserving summary_id == "sum-a" so auto-publish never falls back to summary B.
    let scope = crate::product::services::Scope {
        account_id: Some(ACCOUNT.into()),
        session_id: Some(session_id.clone()),
        ..crate::product::services::Scope::default()
    };
    let review = cloud.conflict_review(scope.clone()).await.unwrap().expect(
        "conflict_review must surface retained web revision when recorded summary is deleted",
    );
    assert_eq!(review.remote_revision, 5);
    assert_eq!(review.local_title, "Renamed Multi Summary");
    assert_eq!(
        review.local_preview.as_ref(),
        &[String::from(
            "Original desktop summary is no longer available."
        )]
    );
    assert_eq!(review.remote_title, "Renamed Multi Summary");
    assert!(
        review
            .remote_preview
            .iter()
            .any(|line| line.contains("Web edit rev 5"))
    );

    let forbid_publish_local = Mock::given(method("PUT"))
        .and(path(format!("/sync/shares/{SHARE}/snapshot")))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount_as_scoped(&server)
        .await;
    assert!(
        cloud
            .resolve_conflict(
                scope.clone(),
                5,
                crate::product::cloud::ConflictDecision::PublishLocal,
            )
            .await
            .is_err(),
        "PublishLocal must still fail when the recorded summary has been deleted"
    );
    drop(forbid_publish_local);

    let ack_rev5 = Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/acknowledge_session_share_web_edits"))
        .and(body_json(json!({
            "p_share_id": SHARE,
            "p_expected_content_revision": 5
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
            "share_id": SHARE,
            "acknowledged_content_revision": 5,
            "was_pending": true
        }])))
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    cloud
        .resolve_conflict(
            scope.clone(),
            5,
            crate::product::cloud::ConflictDecision::KeepRemote,
        )
        .await
        .unwrap();
    drop(ack_rev5);

    assert!(
        cloud.conflict_review(scope).await.unwrap().is_none(),
        "KeepRemote must clear the conflict review state"
    );

    let sid = session_id.0.to_string();
    let (status_after_keep, ack_rev_after_keep, journal_after_keep, body_b_after_keep): (
        String,
        i64,
        Value,
        String,
    ) = runtime
        .service(move |services| async move {
            let (status, ack_rev): (String, i64) = sqlx::query_as(
                "SELECT status, acknowledged_content_revision
                 FROM session_share_sync_state
                 WHERE viewer_user_id = ? AND share_id = ?",
            )
            .bind(ACCOUNT)
            .bind(SHARE)
            .fetch_one(services.db.pool())
            .await
            .unwrap();
            let raw: String =
                sqlx::query_scalar("SELECT value_json FROM app_settings WHERE id = ?")
                    .bind(format!("gpui.share.{ACCOUNT}.{sid}"))
                    .fetch_one(services.db.pool())
                    .await
                    .unwrap();
            let b: String =
                sqlx::query_scalar("SELECT body FROM session_documents WHERE id = 'sum-b'")
                    .fetch_one(services.db.pool())
                    .await
                    .unwrap();
            Ok((status, ack_rev, serde_json::from_str(&raw).unwrap(), b))
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!(status_after_keep, "clean");
    assert_eq!(ack_rev_after_keep, 5);
    assert!(journal_after_keep["conflict"].is_null());
    assert_eq!(journal_after_keep["revision"].as_u64(), Some(5));
    assert_eq!(journal_after_keep["summary_id"].as_str(), Some("sum-a"));
    assert!(journal_after_keep["source"].is_null());
    assert_eq!(
        journal_after_keep["kept_web_snapshot"]["revision"].as_u64(),
        Some(5)
    );
    assert!(
        body_b_after_keep.contains("Owner edit in A after import")
            && !body_b_after_keep.contains("Web edit rev 5")
    );

    let forbid_put_after_keep = Mock::given(method("PUT"))
        .and(path(format!("/sync/shares/{SHARE}/snapshot")))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount_as_scoped(&server)
        .await;
    assert!(
        cloud
            .publish_managed_share_if_changed(session_id)
            .await
            .is_err(),
        "auto-publish after KeepRemote on a deleted summary must still refuse fallback summary B"
    );
    drop(forbid_put_after_keep);

    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn second_device_reconcile_conflict_without_journal_is_reviewable_and_resolvable() {
    use wiremock::matchers::body_partial_json;

    use crate::product::{cloud::ConflictDecision, services::Scope};

    const SHARE_B: &str = "44444444-4444-4444-8444-444444444444";

    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("second_device_conflict.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let cloud = fixture_cloud(&runtime, &server).await;

    let base_doc = doc("Shared base rev 1");
    let local_doc = doc("Second device offline edit");
    let web_doc = doc("Collaborator web edit rev 2");

    // Case A: Second device has NO publication journal and NO sync state, reconciles conflict,
    // reviews it, and resolves via KeepRemote (Keep Web Copy).
    let session_a =
        seed_owner_summary(&runtime, "Second Device Note A", &local_doc, "sum-dev2-a").await;
    let sid_a = session_a.0.to_string();
    let web_str = web_doc.to_string();
    let base_str = base_doc.to_string();
    runtime
        .service(move |services| async move {
            sqlx::query(
                "INSERT INTO shared_session_cache
                  (share_id, viewer_user_id, workspace_id, session_id, schema_version, content_revision,
                   title, body_json, attachments_json, capability, manage_access, access_version, web_editable,
                   web_edit_base_content_revision, web_edit_base_title, web_edit_base_body_json, published_at)
                 VALUES (?, ?, ?, ?, 1, 2, 'Web Title A', ?, '[]', 'editor', 1, 3, 1,
                         1, 'Second Device Note A', ?, '2026-07-21T12:00:00Z')",
            )
            .bind(SHARE)
            .bind(ACCOUNT)
            .bind(ACCOUNT)
            .bind(&sid_a)
            .bind(web_str)
            .bind(base_str)
            .execute(services.db.pool())
            .await
            .unwrap();
            Ok(())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();

    assert_eq!(
        cloud
            .reconcile_managed_share_snapshot(ManagedShareSnapshotInput {
                account_id: ACCOUNT.into(),
                share_id: SHARE.into(),
                session_id: session_a.0.to_string(),
                workspace_id: ACCOUNT.into(),
                content_revision: 2,
                title: "Web Title A".into(),
                body: web_doc.clone(),
                attachments: vec![],
                web_edit_base: Some(WebEditBase {
                    content_revision: 1,
                    title: "Second Device Note A".into(),
                    body: base_doc.clone(),
                }),
            })
            .await
            .unwrap(),
        ReconciliationOutcome::Conflict
    );

    let sid_a = session_a.0.to_string();
    let (sync_status, sync_ack_rev, journal_rev, journal_conflict_rev, journal_access_ver): (
        String,
        i64,
        u64,
        Option<u64>,
        Option<u64>,
    ) = runtime
        .service(move |services| async move {
            let (status, ack_rev): (String, i64) = sqlx::query_as(
                "SELECT status, acknowledged_content_revision FROM session_share_sync_state
                 WHERE viewer_user_id = ? AND share_id = ?",
            )
            .bind(ACCOUNT)
            .bind(SHARE)
            .fetch_one(services.db.pool())
            .await
            .unwrap();
            let raw: String =
                sqlx::query_scalar("SELECT value_json FROM app_settings WHERE id = ?")
                    .bind(format!("gpui.share.{ACCOUNT}.{sid_a}"))
                    .fetch_one(services.db.pool())
                    .await
                    .unwrap();
            let parsed: Value = serde_json::from_str(&raw).unwrap();
            Ok((
                status,
                ack_rev,
                parsed["revision"].as_u64().unwrap(),
                parsed["conflict"]["contentRevision"].as_u64(),
                parsed["conflict"]["accessVersion"].as_u64(),
            ))
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!(sync_status, "conflict");
    assert_eq!(sync_ack_rev, 1, "acknowledged revision must stay at base 1");
    assert_eq!(
        journal_rev, 1,
        "journal acknowledged revision must stay distinct from conflicting revision"
    );
    assert_eq!(journal_conflict_rev, Some(2));
    assert_eq!(journal_access_ver, Some(3));

    let scope_a = Scope {
        account_id: Some(ACCOUNT.into()),
        session_id: Some(session_a.clone()),
        ..Scope::default()
    };
    let review_a = cloud
        .conflict_review(scope_a.clone())
        .await
        .unwrap()
        .expect("second-device conflict must be reviewable without a pre-existing journal");
    assert_eq!(review_a.remote_revision, 2);
    assert_eq!(review_a.remote_title, "Web Title A");
    assert_eq!(review_a.local_title, "Second Device Note A");

    let ack_a = Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/acknowledge_session_share_web_edits"))
        .and(body_json(json!({
            "p_share_id": SHARE,
            "p_expected_content_revision": 2
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
            "share_id": SHARE,
            "acknowledged_content_revision": 2,
            "was_pending": true
        }])))
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    cloud
        .resolve_conflict(scope_a.clone(), 2, ConflictDecision::KeepRemote)
        .await
        .unwrap();
    drop(ack_a);
    assert!(cloud.conflict_review(scope_a).await.unwrap().is_none());
    assert_eq!(
        cloud
            .publish_managed_share_if_changed(session_a)
            .await
            .unwrap(),
        AutoPublishOutcome::Unchanged
    );

    // Case B: Second device with no journal resolves the conflict via PublishLocal (Keep Desktop).
    let session_b =
        seed_owner_summary(&runtime, "Second Device Note B", &local_doc, "sum-dev2-b").await;
    let sid_b = session_b.0.to_string();
    let web_str = web_doc.to_string();
    let base_str = base_doc.to_string();
    runtime
        .service(move |services| async move {
            sqlx::query(
                "INSERT INTO shared_session_cache
                  (share_id, viewer_user_id, workspace_id, session_id, schema_version, content_revision,
                   title, body_json, attachments_json, capability, manage_access, access_version, web_editable,
                   web_edit_base_content_revision, web_edit_base_title, web_edit_base_body_json, published_at)
                 VALUES (?, ?, ?, ?, 1, 2, 'Web Title B', ?, '[]', 'editor', 1, 2, 1,
                         1, 'Second Device Note B', ?, '2026-07-21T12:00:00Z')",
            )
            .bind(SHARE_B)
            .bind(ACCOUNT)
            .bind(ACCOUNT)
            .bind(&sid_b)
            .bind(web_str)
            .bind(base_str)
            .execute(services.db.pool())
            .await
            .unwrap();
            Ok(())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();

    assert_eq!(
        cloud
            .reconcile_managed_share_snapshot(ManagedShareSnapshotInput {
                account_id: ACCOUNT.into(),
                share_id: SHARE_B.into(),
                session_id: session_b.0.to_string(),
                workspace_id: ACCOUNT.into(),
                content_revision: 2,
                title: "Web Title B".into(),
                body: web_doc,
                attachments: vec![],
                web_edit_base: Some(WebEditBase {
                    content_revision: 1,
                    title: "Second Device Note B".into(),
                    body: base_doc,
                }),
            })
            .await
            .unwrap(),
        ReconciliationOutcome::Conflict
    );

    let scope_b = Scope {
        account_id: Some(ACCOUNT.into()),
        session_id: Some(session_b.clone()),
        ..Scope::default()
    };
    let put_b = Mock::given(method("PUT"))
        .and(path(format!("/sync/shares/{SHARE_B}/snapshot")))
        .and(body_partial_json(json!({
            "baseRevision": 2,
            "title": "Second Device Note B",
            "body": local_doc
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "shareId": SHARE_B,
            "schemaVersion": 1,
            "contentRevision": 3,
            "accessVersion": 2,
            "publishedAt": "2026-07-21T12:05:00Z",
            "title": "Second Device Note B",
            "body": local_doc,
            "attachments": [],
            "webEditable": true
        })))
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    cloud
        .resolve_conflict(scope_b.clone(), 2, ConflictDecision::PublishLocal)
        .await
        .unwrap();
    drop(put_b);
    assert!(cloud.conflict_review(scope_b).await.unwrap().is_none());
    assert_eq!(
        cloud
            .publish_managed_share_if_changed(session_b)
            .await
            .unwrap(),
        AutoPublishOutcome::Unchanged
    );

    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn auto_publish_continues_after_acknowledgement_retry_clears_pending_base() {
    use wiremock::matchers::body_partial_json;

    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("auto_publish_ack_retry.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let cloud = fixture_cloud(&runtime, &server).await;

    let rev1_doc = doc("Base rev 1");
    let rev2_doc = doc("Imported rev 2");
    let rev3_doc = doc("Owner edit after failed ack");
    let session_id = seed_owner_summary(&runtime, "Ack Title", &rev3_doc, "sum-ack-retry").await;
    let sid = session_id.0.to_string();
    let rev2_str = rev2_doc.to_string();
    let rev1_str = rev1_doc.to_string();
    let hash2 = hash_share_projection("Ack Title", &rev2_doc);
    let journal = json!({
        "share_id": SHARE,
        "workspace_id": ACCOUNT,
        "revision": 2,
        "pending": null,
        "conflict": null,
        "attachments": [],
        "source": null,
        "summary_id": "sum-ack-retry"
    })
    .to_string();
    runtime
        .service(move |services| async move {
            sqlx::query("INSERT INTO app_settings (id, value_json) VALUES (?, ?)")
                .bind(format!("gpui.share.{ACCOUNT}.{sid}"))
                .bind(journal)
                .execute(services.db.pool())
                .await
                .unwrap();
            sqlx::query(
                "INSERT INTO shared_session_cache
                  (share_id, viewer_user_id, workspace_id, session_id, schema_version, content_revision,
                   title, body_json, attachments_json, capability, manage_access, access_version, web_editable,
                   web_edit_base_content_revision, web_edit_base_title, web_edit_base_body_json, published_at)
                 VALUES (?, ?, ?, ?, 1, 2, 'Ack Title', ?, '[]', 'editor', 1, 1, 1,
                         1, 'Ack Title', ?, '2026-07-21T12:00:00Z')",
            )
            .bind(SHARE)
            .bind(ACCOUNT)
            .bind(ACCOUNT)
            .bind(&sid)
            .bind(rev2_str)
            .bind(rev1_str)
            .execute(services.db.pool())
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO session_share_sync_state
                   (viewer_user_id, share_id, session_id, acknowledged_content_revision, baseline_source_hash, status, updated_at)
                 VALUES (?, ?, ?, 2, ?, 'clean', '2026-07-21T12:00:00Z')",
            )
            .bind(ACCOUNT)
            .bind(SHARE)
            .bind(&sid)
            .bind(hash2)
            .execute(services.db.pool())
            .await
            .unwrap();
            Ok(())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();

    // 1. While the acknowledgement retry fails, auto-publish MUST stay blocked with no PUT.
    let failing_ack = Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/acknowledge_session_share_web_edits"))
        .respond_with(ResponseTemplate::new(500))
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    let no_put = Mock::given(method("PUT"))
        .and(path(format!("/sync/shares/{SHARE}/snapshot")))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount_as_scoped(&server)
        .await;
    assert_eq!(
        cloud
            .publish_managed_share_if_changed(session_id.clone())
            .await
            .unwrap(),
        AutoPublishOutcome::Skipped
    );
    drop(failing_ack);
    drop(no_put);

    // 2. When acknowledgement succeeds and local body still matches baseline, skip PUT.
    let rev2_str = rev2_doc.to_string();
    runtime
        .service(move |services| async move {
            sqlx::query("UPDATE session_documents SET body = ? WHERE id = 'sum-ack-retry'")
                .bind(rev2_str)
                .execute(services.db.pool())
                .await
                .unwrap();
            Ok(())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    let ok_ack_unchanged = Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/acknowledge_session_share_web_edits"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
            "share_id": SHARE,
            "acknowledged_content_revision": 2,
            "was_pending": true
        }])))
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    let no_put_unchanged = Mock::given(method("PUT"))
        .and(path(format!("/sync/shares/{SHARE}/snapshot")))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount_as_scoped(&server)
        .await;
    assert_eq!(
        cloud
            .publish_managed_share_if_changed(session_id.clone())
            .await
            .unwrap(),
        AutoPublishOutcome::Unchanged
    );
    drop(ok_ack_unchanged);
    drop(no_put_unchanged);

    // 3. When acknowledgement clears the pending base and local body diverged from baseline,
    //    auto-publish MUST continue in the same call and publish rev 3.
    let rev3_str = rev3_doc.to_string();
    let rev1_str = rev1_doc.to_string();
    runtime
        .service(move |services| async move {
            sqlx::query("UPDATE session_documents SET body = ? WHERE id = 'sum-ack-retry'")
                .bind(rev3_str)
                .execute(services.db.pool())
                .await
                .unwrap();
            sqlx::query(
                "UPDATE shared_session_cache
                 SET web_edit_base_content_revision = 1,
                     web_edit_base_title = 'Ack Title',
                     web_edit_base_body_json = ?
                 WHERE viewer_user_id = ? AND share_id = ?",
            )
            .bind(rev1_str)
            .bind(ACCOUNT)
            .bind(SHARE)
            .execute(services.db.pool())
            .await
            .unwrap();
            Ok(())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();

    let ok_ack_publish = Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/acknowledge_session_share_web_edits"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
            "share_id": SHARE,
            "acknowledged_content_revision": 2,
            "was_pending": true
        }])))
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    let put_rev3 = Mock::given(method("PUT"))
        .and(path(format!("/sync/shares/{SHARE}/snapshot")))
        .and(body_partial_json(json!({
            "baseRevision": 2,
            "title": "Ack Title",
            "body": rev3_doc
        })))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(published_snapshot_json(
                3,
                "Ack Title",
                rev3_doc,
                json!([]),
            )),
        )
        .expect(1)
        .mount_as_scoped(&server)
        .await;

    assert_eq!(
        cloud
            .publish_managed_share_if_changed(session_id)
            .await
            .unwrap(),
        AutoPublishOutcome::Published
    );
    drop(ok_ack_publish);
    drop(put_rev3);

    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn legacy_journal_initializes_baseline_from_matched_source_and_publishes_edits() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    struct RestoreOnSecondFlushHost {
        runtime: RuntimeHandle,
        restore_body: String,
        armed: Arc<AtomicBool>,
        calls: Arc<AtomicUsize>,
    }

    impl CloudHost for RestoreOnSecondFlushHost {
        fn open_url(&self, _: reqwest::Url) -> BoxFuture<'static, desktop_runtime::Result<()>> {
            Box::pin(async { Ok(()) })
        }
        fn copy_text(
            &self,
            _: Zeroizing<String>,
        ) -> BoxFuture<'static, desktop_runtime::Result<()>> {
            Box::pin(async { Ok(()) })
        }
        fn export_recovery(
            &self,
            _: Zeroizing<String>,
        ) -> BoxFuture<'static, desktop_runtime::Result<()>> {
            Box::pin(async { Ok(()) })
        }
        fn flush_editor(&self, _: SessionId) -> BoxFuture<'static, desktop_runtime::Result<()>> {
            let call = self.calls.fetch_add(1, Ordering::SeqCst);
            let armed = self.armed.load(Ordering::SeqCst);
            let runtime = self.runtime.clone();
            let restore_body = self.restore_body.clone();
            Box::pin(async move {
                if armed && call == 1 {
                    let _ = runtime
                        .service(move |services| async move {
                            sqlx::query(
                                "UPDATE session_documents SET body = ? WHERE id = 'sum-legacy'",
                            )
                            .bind(restore_body)
                            .execute(services.db.pool())
                            .await
                            .unwrap();
                            Ok(())
                        })
                        .unwrap()
                        .receive()
                        .await;
                }
                Ok(())
            })
        }
    }

    struct CaptureSnapshotResponder {
        last_body: Arc<std::sync::Mutex<Option<Value>>>,
        next_rev: Arc<AtomicUsize>,
    }

    impl wiremock::Respond for CaptureSnapshotResponder {
        fn respond(&self, request: &wiremock::Request) -> ResponseTemplate {
            let req: Value = request.body_json().unwrap();
            let body = req["body"].clone();
            *self.last_body.lock().unwrap() = Some(body.clone());
            let rev = self.next_rev.fetch_add(1, Ordering::SeqCst) as u64;
            ResponseTemplate::new(200).set_body_json(published_snapshot_json(
                rev,
                req["title"].as_str().unwrap_or("Legacy Title"),
                body,
                json!([]),
            ))
        }
    }

    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("legacy_baseline.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();

    let body_b = doc("Published legacy body B");
    let body_a = doc("Owner edited body A");
    let session_id = seed_owner_summary(&runtime, "Legacy Title", &body_b, "sum-legacy").await;
    let sid = session_id.0.to_string();
    let meeting_at: String = runtime
        .service(move |services| async move {
            Ok(sqlx::query_scalar(
                "SELECT CASE WHEN datetime(started_at) IS NOT NULL THEN started_at ELSE created_at END
                 FROM sessions WHERE id = ?",
            )
            .bind(&sid)
            .fetch_one(services.db.pool())
            .await
            .unwrap())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();

    let legacy_fp = super::fingerprint(&json!({
        "title": "Legacy Title",
        "body": body_b,
        "attachmentIds": [],
        "participants": [],
        "meetingAt": meeting_at,
    }));
    let journal = json!({
        "share_id": SHARE,
        "workspace_id": ACCOUNT,
        "revision": 1,
        "pending": null,
        "conflict": null,
        "attachments": [],
        "source": legacy_fp
    })
    .to_string();
    let sid = session_id.0.to_string();
    let body_b_str = body_b.to_string();
    runtime
        .service(move |services| async move {
            sqlx::query("INSERT INTO app_settings (id, value_json) VALUES (?, ?)")
                .bind(format!("gpui.share.{ACCOUNT}.{sid}"))
                .bind(journal)
                .execute(services.db.pool())
                .await
                .unwrap();
            sqlx::query(
                "INSERT INTO shared_session_cache
                  (share_id, viewer_user_id, workspace_id, session_id, schema_version, content_revision,
                   title, body_json, attachments_json, capability, manage_access, access_version, web_editable, published_at)
                 VALUES (?, ?, ?, ?, 1, 1, 'Legacy Title', ?, '[]', 'editor', 1, 1, 1, '2026-07-21T12:00:00Z')",
            )
            .bind(SHARE)
            .bind(ACCOUNT)
            .bind(ACCOUNT)
            .bind(&sid)
            .bind(body_b_str)
            .execute(services.db.pool())
            .await
            .unwrap();
            Ok(())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();

    // 1. Unchanged legacy note initializes sync_state baseline to hash(B) without issuing a PUT.
    let cloud = fixture_cloud(&runtime, &server).await;
    let no_put = Mock::given(method("PUT"))
        .and(path(format!("/sync/shares/{SHARE}/snapshot")))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount_as_scoped(&server)
        .await;
    assert_eq!(
        cloud
            .publish_managed_share_if_changed(session_id.clone())
            .await
            .unwrap(),
        AutoPublishOutcome::Unchanged
    );
    drop(no_put);

    let baseline_b: String = runtime
        .service(|services| async move {
            Ok(sqlx::query_scalar(
                "SELECT baseline_source_hash FROM session_share_sync_state
                 WHERE viewer_user_id = ? AND share_id = ?",
            )
            .bind(ACCOUNT)
            .bind(SHARE)
            .fetch_one(services.db.pool())
            .await
            .unwrap())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!(baseline_b, hash_share_projection("Legacy Title", &body_b));

    // 2. Remove sync_state, start with local body A while a concurrent restore to B could occur
    //    between reads: baseline must NEVER be recorded as hash(A) while remote still holds B.
    let body_a_str = body_a.to_string();
    runtime
        .service(move |services| async move {
            sqlx::query(
                "DELETE FROM session_share_sync_state WHERE viewer_user_id = ? AND share_id = ?",
            )
            .bind(ACCOUNT)
            .bind(SHARE)
            .execute(services.db.pool())
            .await
            .unwrap();
            sqlx::query("UPDATE session_documents SET body = ? WHERE id = 'sum-legacy'")
                .bind(body_a_str)
                .execute(services.db.pool())
                .await
                .unwrap();
            Ok(())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();

    let store = Arc::new(MemoryStore::default());
    store
        .write(
            "fixture:session".into(),
            Zeroizing::new(session_json(now() + 3600, "fixture-token").to_string()),
        )
        .await
        .unwrap();
    let armed = Arc::new(AtomicBool::new(true));
    let racy_cloud = CloudServices::new(
        runtime.clone(),
        config(&server, "fixture"),
        store,
        Arc::new(RestoreOnSecondFlushHost {
            runtime: runtime.clone(),
            restore_body: body_b.to_string(),
            armed: armed.clone(),
            calls: Arc::new(AtomicUsize::new(0)),
        }),
    )
    .await
    .unwrap();

    let last_published = Arc::new(std::sync::Mutex::new(None));
    let capture_put = Mock::given(method("PUT"))
        .and(path(format!("/sync/shares/{SHARE}/snapshot")))
        .respond_with(CaptureSnapshotResponder {
            last_body: last_published.clone(),
            next_rev: Arc::new(AtomicUsize::new(2)),
        })
        .mount_as_scoped(&server)
        .await;

    let _ = racy_cloud
        .publish_managed_share_if_changed(session_id.clone())
        .await
        .unwrap();
    armed.store(false, Ordering::SeqCst);

    // Ensure local holds A and auto-publish again: remote MUST have received body A.
    let body_a_str = body_a.to_string();
    runtime
        .service(move |services| async move {
            sqlx::query("UPDATE session_documents SET body = ? WHERE id = 'sum-legacy'")
                .bind(body_a_str)
                .execute(services.db.pool())
                .await
                .unwrap();
            Ok(())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    let _ = racy_cloud
        .publish_managed_share_if_changed(session_id)
        .await
        .unwrap();
    drop(capture_put);

    assert_eq!(
        *last_published.lock().unwrap(),
        Some(body_a.clone()),
        "editing back to A must publish A instead of skipping on a stale hash(A) baseline"
    );
    let final_baseline: String = runtime
        .service(|services| async move {
            Ok(sqlx::query_scalar(
                "SELECT baseline_source_hash FROM session_share_sync_state
                 WHERE viewer_user_id = ? AND share_id = ?",
            )
            .bind(ACCOUNT)
            .bind(SHARE)
            .fetch_one(services.db.pool())
            .await
            .unwrap())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!(
        final_baseline,
        hash_share_projection("Legacy Title", &body_a)
    );

    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn publish_then_reconcile_editor_created_attachment_with_distinct_source_id_imports_cleanly_and_preserves_attrs()
 {
    use wiremock::matchers::body_partial_json;

    const ATT_SHARED_PDF: &str = "88888888-8888-4888-8888-888888888888";
    const ATT_SHARED_UNKNOWN: &str = "99999999-9999-4999-8999-999999999999";

    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("editor_att_reconcile.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let cloud = fixture_cloud(&runtime, &server).await;

    let img_sha = "a".repeat(64);
    let pdf_sha = "b".repeat(64);
    let local_doc = json!({
        "type": "doc",
        "content": [
            {"type": "paragraph", "content": [{"type": "text", "text": "Desktop paragraph v1"}]},
            {"type": "image", "attrs": {"attachmentId": "diagram.png", "alt": "System Diagram", "width": 640}},
            {"type": "fileAttachment", "attrs": {"attachmentId": "spec.pdf", "name": "spec.pdf", "size": 4096}}
        ]
    });
    let published_v1_doc = json!({
        "type": "doc",
        "content": [
            {"type": "paragraph", "content": [{"type": "text", "text": "Desktop paragraph v1"}]},
            {"type": "image", "attrs": {"sharedAttachmentId": ATT_SHARED}},
            {"type": "fileAttachment", "attrs": {"sharedAttachmentId": ATT_SHARED_PDF}}
        ]
    });
    let web_v2_doc = json!({
        "type": "doc",
        "content": [
            {"type": "paragraph", "content": [{"type": "text", "text": "Collaborator edited sentence"}]},
            {"type": "image", "attrs": {"sharedAttachmentId": ATT_SHARED}},
            {"type": "fileAttachment", "attrs": {"sharedAttachmentId": ATT_SHARED_PDF}}
        ]
    });
    let shared_attachments = vec![
        json!({
            "id": ATT_SHARED,
            "filename": "diagram.png",
            "contentType": "image/png",
            "sizeBytes": 2048,
            "sha256": img_sha
        }),
        json!({
            "id": ATT_SHARED_PDF,
            "filename": "spec.pdf",
            "contentType": "application/pdf",
            "sizeBytes": 4096,
            "sha256": pdf_sha
        }),
    ];

    let session_id = seed_owner_summary(&runtime, "Architecture", &local_doc, "sum-att-src").await;
    let sid = session_id.0.to_string();
    let img_sha_clone = img_sha.clone();
    let pdf_sha_clone = pdf_sha.clone();
    let journal = json!({
        "share_id": SHARE,
        "workspace_id": ACCOUNT,
        "revision": 1,
        "pending": null,
        "conflict": null,
        "attachments": shared_attachments,
        "source": null,
        "summary_id": "sum-att-src"
    })
    .to_string();
    runtime
        .service(move |services| async move {
            sqlx::query(
                "INSERT INTO session_attachments
                   (id, workspace_id, session_id, filename, content_type, size_bytes, sha256, source_type, source_id)
                 VALUES
                   (?, ?, ?, 'diagram.png', 'image/png', 2048, ?, 'note_upload', 'diagram.png'),
                   ('att-row-pdf', ?, ?, 'spec.pdf', 'application/pdf', 4096, ?, 'note_upload', 'spec.pdf')",
            )
            .bind(ATT_LOCAL)
            .bind(ACCOUNT)
            .bind(&sid)
            .bind(img_sha_clone)
            .bind(ACCOUNT)
            .bind(&sid)
            .bind(pdf_sha_clone)
            .execute(services.db.pool())
            .await
            .unwrap();
            sqlx::query("INSERT INTO app_settings (id, value_json) VALUES (?, ?)")
                .bind(format!("gpui.share.{ACCOUNT}.{sid}"))
                .bind(journal)
                .execute(services.db.pool())
                .await
                .unwrap();
            Ok(())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();

    // 1. Publish desktop note: outbound PUT strips display attrs and rewrites source_id -> sharedAttachmentId.
    let put_rev2 = Mock::given(method("PUT"))
        .and(path(format!("/sync/shares/{SHARE}/snapshot")))
        .and(body_partial_json(json!({
            "baseRevision": 1,
            "title": "Architecture",
            "body": published_v1_doc,
            "attachmentIds": [ATT_SHARED, ATT_SHARED_PDF]
        })))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(published_snapshot_json(
                2,
                "Architecture",
                published_v1_doc.clone(),
                Value::Array(shared_attachments.clone()),
            )),
        )
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    assert_eq!(
        cloud
            .publish_managed_share_if_changed(session_id.clone())
            .await
            .unwrap(),
        AutoPublishOutcome::Published
    );
    drop(put_rev2);

    // 2. Collaborator edits one sentence on web while keeping the published attachments intact:
    //    reconciliation MUST import cleanly (no false conflict) and restore source_id + display attrs.
    let ack_rev3 = Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/acknowledge_session_share_web_edits"))
        .and(body_json(json!({
            "p_share_id": SHARE,
            "p_expected_content_revision": 3
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
            "share_id": SHARE,
            "acknowledged_content_revision": 3,
            "was_pending": true
        }])))
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    assert_eq!(
        cloud
            .reconcile_managed_share_snapshot(ManagedShareSnapshotInput {
                account_id: ACCOUNT.into(),
                share_id: SHARE.into(),
                session_id: session_id.0.to_string(),
                workspace_id: ACCOUNT.into(),
                content_revision: 3,
                title: "Architecture".into(),
                body: web_v2_doc.clone(),
                attachments: shared_attachments.clone(),
                web_edit_base: Some(WebEditBase {
                    content_revision: 2,
                    title: "Architecture".into(),
                    body: published_v1_doc,
                }),
            })
            .await
            .unwrap(),
        ReconciliationOutcome::Imported
    );
    drop(ack_rev3);

    let imported_body_raw: String = runtime
        .service(|services| async move {
            Ok(
                sqlx::query_scalar("SELECT body FROM session_documents WHERE id = 'sum-att-src'")
                    .fetch_one(services.db.pool())
                    .await
                    .unwrap(),
            )
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    let imported_body: Value = serde_json::from_str(&imported_body_raw).unwrap();
    assert_eq!(
        imported_body,
        json!({
            "type": "doc",
            "content": [
                {"type": "paragraph", "content": [{"type": "text", "text": "Collaborator edited sentence"}]},
                {"type": "image", "attrs": {"attachmentId": "diagram.png", "alt": "System Diagram", "width": 640}},
                {"type": "fileAttachment", "attrs": {"attachmentId": "spec.pdf", "name": "spec.pdf", "size": 4096}}
            ]
        })
    );

    // 3. A web edit referencing an unmapped sharedAttachmentId unavailable locally MUST NOT corrupt
    //    the local summary and MUST record a conflict instead.
    let unmapped_web_doc = json!({
        "type": "doc",
        "content": [
            {"type": "paragraph", "content": [{"type": "text", "text": "Edited with unknown attachment"}]},
            {"type": "image", "attrs": {"sharedAttachmentId": ATT_SHARED_UNKNOWN}}
        ]
    });
    assert_eq!(
        cloud
            .reconcile_managed_share_snapshot(ManagedShareSnapshotInput {
                account_id: ACCOUNT.into(),
                share_id: SHARE.into(),
                session_id: session_id.0.to_string(),
                workspace_id: ACCOUNT.into(),
                content_revision: 4,
                title: "Architecture".into(),
                body: unmapped_web_doc,
                attachments: shared_attachments,
                web_edit_base: Some(WebEditBase {
                    content_revision: 3,
                    title: "Architecture".into(),
                    body: web_v2_doc,
                }),
            })
            .await
            .unwrap(),
        ReconciliationOutcome::Conflict
    );

    let body_after_unmapped: String = runtime
        .service(|services| async move {
            Ok(
                sqlx::query_scalar("SELECT body FROM session_documents WHERE id = 'sum-att-src'")
                    .fetch_one(services.db.pool())
                    .await
                    .unwrap(),
            )
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&body_after_unmapped).unwrap(),
        imported_body,
        "failed local attachment restoration must leave the local summary intact"
    );

    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn second_device_clean_import_without_journal_records_summary_id_for_auto_publish() {
    use wiremock::matchers::body_partial_json;

    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("second_device_clean_import.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let cloud = fixture_cloud(&runtime, &server).await;

    let base_doc = doc("Shared base rev 1");
    let web_rev2_doc = doc("Collaborator edit rev 2");
    let summary_b_doc = doc("Unrelated summary B");

    let session_id = seed_owner_summary(&runtime, "Second Device Clean", &base_doc, "sum-a").await;
    let sid = session_id.0.to_string();
    let web_str = web_rev2_doc.to_string();
    let base_str = base_doc.to_string();
    runtime
        .service(move |services| async move {
            sqlx::query("UPDATE session_documents SET sort_order = 2 WHERE id = 'sum-a'")
                .execute(services.db.pool())
                .await
                .unwrap();
            sqlx::query(
                "INSERT INTO shared_session_cache
                  (share_id, viewer_user_id, workspace_id, session_id, schema_version, content_revision,
                   title, body_json, attachments_json, capability, manage_access, access_version, web_editable,
                   web_edit_base_content_revision, web_edit_base_title, web_edit_base_body_json, published_at)
                 VALUES (?, ?, ?, ?, 1, 2, 'Second Device Clean', ?, '[]', 'editor', 1, 1, 1,
                         1, 'Second Device Clean', ?, '2026-07-21T12:00:00Z')",
            )
            .bind(SHARE)
            .bind(ACCOUNT)
            .bind(ACCOUNT)
            .bind(&sid)
            .bind(web_str)
            .bind(base_str)
            .execute(services.db.pool())
            .await
            .unwrap();
            Ok(())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();

    // 1. Second device has NO journal; clean import into sum-a must persist sum-a in the journal.
    let ack_rev2 = Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/acknowledge_session_share_web_edits"))
        .and(body_json(json!({
            "p_share_id": SHARE,
            "p_expected_content_revision": 2
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
            "share_id": SHARE,
            "acknowledged_content_revision": 2,
            "was_pending": true
        }])))
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    assert_eq!(
        cloud
            .reconcile_managed_share_snapshot(ManagedShareSnapshotInput {
                account_id: ACCOUNT.into(),
                share_id: SHARE.into(),
                session_id: session_id.0.to_string(),
                workspace_id: ACCOUNT.into(),
                content_revision: 2,
                title: "Second Device Clean".into(),
                body: web_rev2_doc.clone(),
                attachments: vec![],
                web_edit_base: Some(WebEditBase {
                    content_revision: 1,
                    title: "Second Device Clean".into(),
                    body: base_doc,
                }),
            })
            .await
            .unwrap(),
        ReconciliationOutcome::Imported
    );
    drop(ack_rev2);

    let sid = session_id.0.to_string();
    let journal: Value = runtime
        .service(move |services| async move {
            let raw: String =
                sqlx::query_scalar("SELECT value_json FROM app_settings WHERE id = ?")
                    .bind(format!("gpui.share.{ACCOUNT}.{sid}"))
                    .fetch_one(services.db.pool())
                    .await
                    .unwrap();
            Ok(serde_json::from_str(&raw).unwrap())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!(journal["share_id"].as_str(), Some(SHARE));
    assert_eq!(journal["revision"].as_u64(), Some(2));
    assert_eq!(journal["summary_id"].as_str(), Some("sum-a"));

    // 2. Insert summary B sorting before A, then edit ONLY the title: auto-publish MUST send A's
    //    imported body (NOT B's body).
    let sid = session_id.0.to_string();
    let b_str = summary_b_doc.to_string();
    runtime
        .service(move |services| async move {
            sqlx::query(
                "INSERT INTO session_documents
                   (id, session_id, workspace_id, kind, body_format, body, sort_order)
                 VALUES ('sum-b', ?, ?, 'summary', 'prosemirror_json', ?, 1)",
            )
            .bind(&sid)
            .bind(ACCOUNT)
            .bind(b_str)
            .execute(services.db.pool())
            .await
            .unwrap();
            sqlx::query("UPDATE sessions SET title = 'Second Device Renamed' WHERE id = ?")
                .bind(&sid)
                .execute(services.db.pool())
                .await
                .unwrap();
            Ok(())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();

    let put_rev3 = Mock::given(method("PUT"))
        .and(path(format!("/sync/shares/{SHARE}/snapshot")))
        .and(body_partial_json(json!({
            "baseRevision": 2,
            "title": "Second Device Renamed",
            "body": web_rev2_doc
        })))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(published_snapshot_json(
                3,
                "Second Device Renamed",
                web_rev2_doc,
                json!([]),
            )),
        )
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    assert_eq!(
        cloud
            .publish_managed_share_if_changed(session_id.clone())
            .await
            .unwrap(),
        AutoPublishOutcome::Published
    );
    drop(put_rev3);

    // 3. Deleting sum-a must refuse fallback to sum-b on auto-publish.
    runtime
        .service(|services| async move {
            sqlx::query(
                "UPDATE session_documents SET deleted_at = '2026-07-21T13:00:00Z' WHERE id = 'sum-a'",
            )
            .execute(services.db.pool())
            .await
            .unwrap();
            Ok(())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();

    let forbid_fallback_put = Mock::given(method("PUT"))
        .and(path(format!("/sync/shares/{SHARE}/snapshot")))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount_as_scoped(&server)
        .await;
    assert!(
        cloud
            .publish_managed_share_if_changed(session_id)
            .await
            .is_err(),
        "deleting imported summary A must refuse falling back to summary B"
    );
    drop(forbid_fallback_put);

    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn same_revision_cache_refresh_preserves_cleared_web_edit_base_and_serializes_reconciliation()
{
    use std::time::Duration;

    use desktop_runtime::CancellationToken;

    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("same_rev_cache_guard.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let cloud = fixture_cloud(&runtime, &server).await;

    let base_doc = doc("Base rev 1");
    let web_rev2_doc = doc("Web edit rev 2");
    let owner_rev3_doc = doc("Owner edit rev 3");
    let session_id = seed_owner_summary(&runtime, "Shared Title", &base_doc, "sum-same-rev").await;
    let sid = session_id.0.to_string();
    let web_str = web_rev2_doc.to_string();
    let base_str = base_doc.to_string();
    runtime
        .service(move |services| async move {
            sqlx::query(
                "INSERT INTO shared_session_cache
                  (share_id, viewer_user_id, workspace_id, session_id, schema_version, content_revision,
                   title, body_json, attachments_json, capability, manage_access, access_version, web_editable,
                   web_edit_base_content_revision, web_edit_base_title, web_edit_base_body_json, published_at)
                 VALUES (?, ?, ?, ?, 1, 2, 'Web Title Rev 2', ?, '[]', 'editor', 1, 1, 1,
                         1, 'Shared Title', ?, '2026-07-21T12:00:00Z')",
            )
            .bind(SHARE)
            .bind(ACCOUNT)
            .bind(ACCOUNT)
            .bind(&sid)
            .bind(web_str)
            .bind(base_str)
            .execute(services.db.pool())
            .await
            .unwrap();
            Ok(())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();

    // Run owner reconciliation concurrently with a stale same-revision `reconcile_shared` list
    // response carrying the pre-acknowledgement `web_edit_base_content_revision = 1` and stale
    // title. Per-share serialization + `<` content/base monotonicity must prevent resurrection.
    let ack_rev2 = Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/acknowledge_session_share_web_edits"))
        .and(body_json(json!({
            "p_share_id": SHARE,
            "p_expected_content_revision": 2
        })))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(Duration::from_millis(60))
                .set_body_json(json!([{
                    "share_id": SHARE,
                    "acknowledged_content_revision": 2,
                    "was_pending": true
                }])),
        )
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    let stale_list = Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/list_my_session_share_snapshot_page_v2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
            "share_id": SHARE,
            "workspace_id": ACCOUNT,
            "session_id": session_id.0.as_ref(),
            "schema_version": 1,
            "content_revision": 2,
            "title": "Stale Same-Rev Title",
            "body_json": doc("Stale same-rev body"),
            "attachments_json": [],
            "capability": "editor",
            "manage_access": true,
            "access_version": 1,
            "web_editable": true,
            "web_edit_base_content_revision": 1,
            "web_edit_base_title": "Shared Title",
            "web_edit_base_body_json": base_doc,
            "published_at": "2026-07-21T12:00:00Z"
        }])))
        .expect(1)
        .mount_as_scoped(&server)
        .await;

    let input = ManagedShareSnapshotInput {
        account_id: ACCOUNT.into(),
        share_id: SHARE.into(),
        session_id: session_id.0.to_string(),
        workspace_id: ACCOUNT.into(),
        content_revision: 2,
        title: "Web Title Rev 2".into(),
        body: web_rev2_doc.clone(),
        attachments: vec![],
        web_edit_base: Some(WebEditBase {
            content_revision: 1,
            title: "Shared Title".into(),
            body: base_doc.clone(),
        }),
    };
    let paths = anlg_attachment_sync_core::TransferPaths::new(
        directory.path().join("cache"),
        directory.path().join("data"),
    );
    let (reconcile_res, shared_res) =
        tokio::join!(cloud.reconcile_managed_share_snapshot(input), async {
            tokio::time::sleep(Duration::from_millis(15)).await;
            cloud
                .reconcile_shared_with_paths(paths, CancellationToken::new())
                .await
        });
    assert_eq!(reconcile_res.unwrap(), ReconciliationOutcome::Imported);
    shared_res.unwrap();
    drop(ack_rev2);
    drop(stale_list);

    let (cached_title, cached_base): (String, Option<i64>) = runtime
        .service(|services| async move {
            Ok(sqlx::query_as(
                "SELECT title, web_edit_base_content_revision
                 FROM shared_session_cache
                 WHERE viewer_user_id = ? AND share_id = ?",
            )
            .bind(ACCOUNT)
            .bind(SHARE)
            .fetch_one(services.db.pool())
            .await
            .unwrap())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!(
        cached_title, "Web Title Rev 2",
        "same-revision cache refresh must not clobber cached content"
    );
    assert_eq!(
        cached_base, None,
        "same-revision cache refresh must not resurrect cleared web_edit_base"
    );

    // Owner edits locally and auto-publishes: must succeed without stalling on resurrected base.
    let sid = session_id.0.to_string();
    let owner_str = owner_rev3_doc.to_string();
    runtime
        .service(move |services| async move {
            sqlx::query("UPDATE session_documents SET body = ? WHERE id = 'sum-same-rev'")
                .bind(owner_str)
                .execute(services.db.pool())
                .await
                .unwrap();
            sqlx::query("UPDATE sessions SET title = 'Owner Title Rev 3' WHERE id = ?")
                .bind(&sid)
                .execute(services.db.pool())
                .await
                .unwrap();
            Ok(())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();

    let put_rev3 = Mock::given(method("PUT"))
        .and(path(format!("/sync/shares/{SHARE}/snapshot")))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(published_snapshot_json(
                3,
                "Owner Title Rev 3",
                owner_rev3_doc,
                json!([]),
            )),
        )
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    assert_eq!(
        cloud
            .publish_managed_share_if_changed(session_id.clone())
            .await
            .unwrap(),
        AutoPublishOutcome::Published
    );
    drop(put_rev3);

    // Guarded Publication writes reject stale journal_version / revision overwrites.
    let scope = crate::product::services::Scope {
        account_id: Some(ACCOUNT.into()),
        session_id: Some(session_id.clone()),
        ..crate::product::services::Scope::default()
    };
    let core = cloud.core.clone();
    let sid_for_cas = session_id.clone();
    runtime
        .service(move |services| async move {
            let lease = core.lease(&scope).await.unwrap();
            let mut stale = core
                .share_state(&services, &lease, &sid_for_cas)
                .await
                .unwrap()
                .expect("journal exists");
            let mut fresh = stale.clone();
            fresh.revision = 4;
            core.save_share_state(&services, &lease, &sid_for_cas, &mut fresh)
                .await
                .unwrap();

            // Writing the stale copy must fail with Conflict instead of clobbering rev 4.
            stale.revision = 3;
            assert!(matches!(
                core.save_share_state(&services, &lease, &sid_for_cas, &mut stale)
                    .await,
                Err(desktop_runtime::ServiceError::Conflict)
            ));
            let current = core
                .share_state(&services, &lease, &sid_for_cas)
                .await
                .unwrap()
                .expect("journal retained");
            assert_eq!(current.revision, 4);
            assert_eq!(current.journal_version, fresh.journal_version);
            Ok(())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();

    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn web_edit_receipt_repairs_web_edit_base_on_refresh_without_resurrecting_after_ack() {
    use std::{
        sync::atomic::{AtomicBool, Ordering},
        time::Duration,
    };

    use desktop_runtime::CancellationToken;

    let api_server = MockServer::start().await;
    let supabase_server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("receipt_refresh_repair.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let store = Arc::new(MemoryStore::default());
    store
        .write(
            "fixture:session".into(),
            Zeroizing::new(session_json(now() + 3600, "fixture-token").to_string()),
        )
        .await
        .unwrap();
    let cloud = CloudServices::new(
        runtime.clone(),
        CloudConfig {
            supabase: supabase_server.uri().parse().unwrap(),
            api: api_server.uri().parse().unwrap(),
            web: api_server.uri().parse().unwrap(),
            anon_key: "fixture-anon".into(),
            callback: "anarlog-dev://auth/callback".parse().unwrap(),
            secrets: SecretNames::Sandbox("fixture".into()),
            device_fingerprint: "fixture-device".into(),
            device_name: "Fixture device".into(),
        },
        store,
        Arc::new(FixtureHost),
    )
    .await
    .unwrap();

    let base_doc = doc("Owner rev 1");
    let rev2_doc = doc("Desktop shared-view edit rev 2");
    let rev3_doc = doc("Desktop shared-view edit rev 3");
    let session_id = seed_owner_summary(&runtime, "Shared Title", &base_doc, "sum-receipt").await;
    let sid = session_id.0.to_string();
    let base_str = base_doc.to_string();
    let base_hash = hash_share_projection("Shared Title", &base_doc);
    runtime
        .service(move |services| async move {
            sqlx::query(
                "INSERT INTO shared_session_cache
                  (share_id, viewer_user_id, workspace_id, session_id, schema_version, content_revision,
                   title, body_json, attachments_json, capability, manage_access, access_version, web_editable,
                   published_at)
                 VALUES (?, ?, ?, ?, 1, 1, 'Shared Title', ?, '[]', 'editor', 1, 1, 1, '2026-07-21T10:00:00Z')",
            )
            .bind(SHARE)
            .bind(ACCOUNT)
            .bind(ACCOUNT)
            .bind(&sid)
            .bind(&base_str)
            .execute(services.db.pool())
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO session_share_sync_state
                  (viewer_user_id, share_id, session_id, acknowledged_content_revision, baseline_source_hash, status)
                 VALUES (?, ?, ?, 1, ?, 'clean')",
            )
            .bind(ACCOUNT)
            .bind(SHARE)
            .bind(&sid)
            .bind(&base_hash)
            .execute(services.db.pool())
            .await
            .unwrap();
            Ok(())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();

    // 1. Desktop shared-note save advances cache to rev 2 using a receipt without `web_edit_base_*`.
    //    Use deterministic channels across separate API and Supabase mock servers so
    //    `refresh_shared` is guaranteed to contend on the per-share `ShareReconciliationCoordinator`
    //    lock while `edit_shared_note_cas` holds it in flight, and cannot send its read RPC until
    //    the save commits rev 2 and releases the lock.
    let (save_entered_tx, save_entered_rx) = tokio::sync::oneshot::channel::<()>();
    let (release_save_tx, release_save_rx) = std::sync::mpsc::channel::<()>();
    let refresh_hit = Arc::new(AtomicBool::new(false));

    struct BarrierResponder {
        entered: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
        release: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
        body: Value,
    }
    impl wiremock::Respond for BarrierResponder {
        fn respond(&self, _: &wiremock::Request) -> ResponseTemplate {
            if let Some(tx) = self.entered.lock().unwrap().take() {
                let _ = tx.send(());
            }
            self.release
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(5))
                .expect("test must release save barrier after refresh contends on lock");
            ResponseTemplate::new(200).set_body_json(self.body.clone())
        }
    }

    struct FlagResponder {
        hit: Arc<AtomicBool>,
        body: Value,
    }
    impl wiremock::Respond for FlagResponder {
        fn respond(&self, _: &wiremock::Request) -> ResponseTemplate {
            self.hit.store(true, Ordering::SeqCst);
            ResponseTemplate::new(200).set_body_json(self.body.clone())
        }
    }

    let save_rev2 = Mock::given(method("PUT"))
        .and(path(format!("/sync/shares/{SHARE}/web-edit")))
        .and(body_json(json!({
            "baseRevision": 1,
            "mutationId": MUTATION_1,
            "title": "Edited Rev 2",
            "body": rev2_doc,
            "attachmentIds": []
        })))
        .respond_with(BarrierResponder {
            entered: std::sync::Mutex::new(Some(save_entered_tx)),
            release: std::sync::Mutex::new(release_save_rx),
            body: published_snapshot_json(2, "Edited Rev 2", rev2_doc.clone(), json!([])),
        })
        .expect(1)
        .mount_as_scoped(&api_server)
        .await;
    let authoritative_rev2 = Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/read_my_session_share_snapshot_v2"))
        .and(body_json(json!({"p_share_id": SHARE})))
        .respond_with(FlagResponder {
            hit: refresh_hit.clone(),
            body: json!([{
                "share_id": SHARE,
                "workspace_id": ACCOUNT,
                "session_id": session_id.0.as_ref(),
                "schema_version": 1,
                "content_revision": 2,
                "title": "Edited Rev 2",
                "body_json": rev2_doc,
                "attachments_json": [],
                "capability": "editor",
                "manage_access": true,
                "access_version": 1,
                "web_editable": true,
                "web_edit_base_content_revision": 1,
                "web_edit_base_title": "Shared Title",
                "web_edit_base_body_json": base_doc,
                "published_at": "2026-07-21T12:00:00Z"
            }]),
        })
        .expect(1)
        .mount_as_scoped(&supabase_server)
        .await;

    let before_contentions = cloud.core.share_reconciliation.contentions();
    let (save_res, refresh_res) = tokio::join!(
        cloud.edit_shared_note_cas(
            SHARE.into(),
            1,
            MUTATION_1.into(),
            "Edited Rev 2".into(),
            rev2_doc.clone(),
            vec![],
        ),
        async {
            tokio::time::timeout(Duration::from_secs(5), save_entered_rx)
                .await
                .expect("save request must enter server while holding share lock")
                .unwrap();
            let refresh_cloud = cloud.clone();
            let refresh_handle = tokio::spawn(async move {
                refresh_cloud
                    .refresh_shared(SHARE.into(), CancellationToken::new())
                    .await
            });
            tokio::time::timeout(
                Duration::from_secs(5),
                cloud
                    .core
                    .share_reconciliation
                    .wait_for_contention_after(before_contentions),
            )
            .await
            .expect("refresh_shared must contend on the per-share lock while save is in flight");
            assert!(
                !refresh_hit.load(Ordering::SeqCst),
                "refresh_shared must not issue read RPC while save holds the per-share lock"
            );
            release_save_tx.send(()).unwrap();
            refresh_handle.await.unwrap()
        }
    );
    assert!(matches!(save_res.unwrap(), WebEditOutcome::Saved(_)));
    refresh_res.unwrap();
    assert!(refresh_hit.load(Ordering::SeqCst));
    drop(save_rev2);
    drop(authoritative_rev2);

    let repaired_base: Option<i64> = runtime
        .service(|services| async move {
            Ok(sqlx::query_scalar(
                "SELECT web_edit_base_content_revision FROM shared_session_cache
                 WHERE viewer_user_id = ? AND share_id = ?",
            )
            .bind(ACCOUNT)
            .bind(SHARE)
            .fetch_one(services.db.pool())
            .await
            .unwrap())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!(
        repaired_base,
        Some(1),
        "authoritative refresh must populate web_edit_base omitted by the save receipt"
    );

    // 2. Owner reconciliation imports rev 2 into the owned note and acknowledges rev 2.
    let ack_rev2 = Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/acknowledge_session_share_web_edits"))
        .and(body_json(json!({
            "p_share_id": SHARE,
            "p_expected_content_revision": 2
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
            "share_id": SHARE,
            "acknowledged_content_revision": 2,
            "was_pending": true
        }])))
        .expect(1)
        .mount_as_scoped(&supabase_server)
        .await;
    assert_eq!(
        cloud
            .publish_managed_share_if_changed(session_id.clone())
            .await
            .unwrap(),
        AutoPublishOutcome::Unchanged
    );
    drop(ack_rev2);

    let sid = session_id.0.to_string();
    let (local_title, local_body, cleared_base): (String, String, Option<i64>) = runtime
        .service(move |services| async move {
            let title: String = sqlx::query_scalar("SELECT title FROM sessions WHERE id = ?")
                .bind(&sid)
                .fetch_one(services.db.pool())
                .await
                .unwrap();
            let body: String =
                sqlx::query_scalar("SELECT body FROM session_documents WHERE id = 'sum-receipt'")
                    .fetch_one(services.db.pool())
                    .await
                    .unwrap();
            let base: Option<i64> = sqlx::query_scalar(
                "SELECT web_edit_base_content_revision FROM shared_session_cache
                 WHERE viewer_user_id = ? AND share_id = ?",
            )
            .bind(ACCOUNT)
            .bind(SHARE)
            .fetch_one(services.db.pool())
            .await
            .unwrap();
            Ok((title, body, base))
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!(local_title, "Edited Rev 2");
    assert!(local_body.contains("Desktop shared-view edit rev 2"));
    assert_eq!(cleared_base, None);

    // 3. A stale refresh at rev 2 after acknowledgement must NOT resurrect `web_edit_base_*`.
    let stale_rev2 = Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/read_my_session_share_snapshot_v2"))
        .and(body_json(json!({"p_share_id": SHARE})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
            "share_id": SHARE,
            "workspace_id": ACCOUNT,
            "session_id": session_id.0.as_ref(),
            "schema_version": 1,
            "content_revision": 2,
            "title": "Edited Rev 2",
            "body_json": rev2_doc,
            "attachments_json": [],
            "capability": "editor",
            "manage_access": true,
            "access_version": 1,
            "web_editable": true,
            "web_edit_base_content_revision": 1,
            "web_edit_base_title": "Shared Title",
            "web_edit_base_body_json": base_doc,
            "published_at": "2026-07-21T12:00:00Z"
        }])))
        .expect(1)
        .mount_as_scoped(&supabase_server)
        .await;
    cloud
        .refresh_shared(SHARE.into(), CancellationToken::new())
        .await
        .unwrap();
    drop(stale_rev2);

    let after_stale_rev2: Option<i64> = runtime
        .service(|services| async move {
            Ok(sqlx::query_scalar(
                "SELECT web_edit_base_content_revision FROM shared_session_cache
                 WHERE viewer_user_id = ? AND share_id = ?",
            )
            .bind(ACCOUNT)
            .bind(SHARE)
            .fetch_one(services.db.pool())
            .await
            .unwrap())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!(
        after_stale_rev2, None,
        "stale same-revision refresh after acknowledgement must not resurrect web_edit_base"
    );

    // 4. Direct `acknowledge_web_edits` after a provisional receipt also prevents resurrection even
    //    when `session_share_sync_state` has not advanced to rev 3 yet.
    let save_rev3 = Mock::given(method("PUT"))
        .and(path(format!("/sync/shares/{SHARE}/web-edit")))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(published_snapshot_json(
                3,
                "Edited Rev 3",
                rev3_doc.clone(),
                json!([]),
            )),
        )
        .expect(1)
        .mount_as_scoped(&api_server)
        .await;
    assert!(matches!(
        cloud
            .edit_shared_note_cas(
                SHARE.into(),
                2,
                MUTATION_2.into(),
                "Edited Rev 3".into(),
                rev3_doc.clone(),
                vec![],
            )
            .await
            .unwrap(),
        WebEditOutcome::Saved(_)
    ));
    drop(save_rev3);

    let ack_rev3 = Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/acknowledge_session_share_web_edits"))
        .and(body_json(json!({
            "p_share_id": SHARE,
            "p_expected_content_revision": 3
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
            "share_id": SHARE,
            "acknowledged_content_revision": 3,
            "was_pending": true
        }])))
        .expect(1)
        .mount_as_scoped(&supabase_server)
        .await;
    assert!(cloud.acknowledge_web_edits(SHARE.into(), 3).await.unwrap());
    drop(ack_rev3);

    let stale_rev3 = Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/read_my_session_share_snapshot_v2"))
        .and(body_json(json!({"p_share_id": SHARE})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
            "share_id": SHARE,
            "workspace_id": ACCOUNT,
            "session_id": session_id.0.as_ref(),
            "schema_version": 1,
            "content_revision": 3,
            "title": "Edited Rev 3",
            "body_json": rev3_doc,
            "attachments_json": [],
            "capability": "editor",
            "manage_access": true,
            "access_version": 1,
            "web_editable": true,
            "web_edit_base_content_revision": 2,
            "web_edit_base_title": "Edited Rev 2",
            "web_edit_base_body_json": rev2_doc,
            "published_at": "2026-07-21T12:05:00Z"
        }])))
        .expect(1)
        .mount_as_scoped(&supabase_server)
        .await;
    cloud
        .refresh_shared(SHARE.into(), CancellationToken::new())
        .await
        .unwrap();
    drop(stale_rev3);

    let after_stale_rev3: Option<i64> = runtime
        .service(|services| async move {
            Ok(sqlx::query_scalar(
                "SELECT web_edit_base_content_revision FROM shared_session_cache
                 WHERE viewer_user_id = ? AND share_id = ?",
            )
            .bind(ACCOUNT)
            .bind(SHARE)
            .fetch_one(services.db.pool())
            .await
            .unwrap())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!(
        after_stale_rev3, None,
        "direct acknowledgement after a provisional save receipt must prevent stale base resurrection"
    );

    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn recovers_unmarked_legacy_cache_web_edit_base_via_locked_read_without_resurrecting_after_ack()
 {
    use desktop_runtime::CancellationToken;

    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("legacy_cache_recovery.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let cloud = fixture_cloud(&runtime, &server).await;

    let base_doc = doc("Owner rev 1");
    let rev2_doc = doc("Pre-upgrade web edit rev 2");
    let rev3_doc = doc("Pre-upgrade acknowledged rev 3");
    let session_id = seed_owner_summary(&runtime, "Shared Title", &base_doc, "sum-legacy").await;
    let sid = session_id.0.to_string();
    let rev2_str = rev2_doc.to_string();
    let base_hash = hash_share_projection("Shared Title", &base_doc);

    // 1. Seed a cache row mimicking a pre-upgrade desktop build: rev 2 receipt with NULL
    //    `web_edit_base_*`, sync state still at rev 1, and NO provisional/cleared marker row.
    runtime
        .service(move |services| async move {
            sqlx::query(
                "INSERT INTO shared_session_cache
                  (share_id, viewer_user_id, workspace_id, session_id, schema_version, content_revision,
                   title, body_json, attachments_json, capability, manage_access, access_version, web_editable,
                   web_edit_base_content_revision, web_edit_base_title, web_edit_base_body_json, published_at)
                 VALUES (?, ?, ?, ?, 1, 2, 'Legacy Rev 2', ?, '[]', 'editor', 1, 1, 1,
                         NULL, NULL, NULL, '2026-07-21T12:00:00Z')",
            )
            .bind(SHARE)
            .bind(ACCOUNT)
            .bind(ACCOUNT)
            .bind(&sid)
            .bind(&rev2_str)
            .execute(services.db.pool())
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO session_share_sync_state
                  (viewer_user_id, share_id, session_id, acknowledged_content_revision, baseline_source_hash, status)
                 VALUES (?, ?, ?, 1, ?, 'clean')",
            )
            .bind(ACCOUNT)
            .bind(SHARE)
            .bind(&sid)
            .bind(&base_hash)
            .execute(services.db.pool())
            .await
            .unwrap();
            Ok(())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();

    // `reconcile_shared` receives a list row with base 1, must verify via a fresh by-ID read under
    // the share lock, and restore `web_edit_base_*` when that locked read confirms it is pending.
    let list_rev2 = Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/list_my_session_share_snapshot_page_v2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
            "share_id": SHARE,
            "workspace_id": ACCOUNT,
            "session_id": session_id.0.as_ref(),
            "schema_version": 1,
            "content_revision": 2,
            "title": "Legacy Rev 2",
            "body_json": rev2_doc,
            "attachments_json": [],
            "capability": "editor",
            "manage_access": true,
            "access_version": 1,
            "web_editable": true,
            "web_edit_base_content_revision": 1,
            "web_edit_base_title": "Shared Title",
            "web_edit_base_body_json": base_doc,
            "published_at": "2026-07-21T12:00:00Z"
        }])))
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    let verify_rev2 = Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/read_my_session_share_snapshot_v2"))
        .and(body_json(json!({"p_share_id": SHARE})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
            "share_id": SHARE,
            "workspace_id": ACCOUNT,
            "session_id": session_id.0.as_ref(),
            "schema_version": 1,
            "content_revision": 2,
            "title": "Legacy Rev 2",
            "body_json": rev2_doc,
            "attachments_json": [],
            "capability": "editor",
            "manage_access": true,
            "access_version": 1,
            "web_editable": true,
            "web_edit_base_content_revision": 1,
            "web_edit_base_title": "Shared Title",
            "web_edit_base_body_json": base_doc,
            "published_at": "2026-07-21T12:00:00Z"
        }])))
        .expect(1)
        .mount_as_scoped(&server)
        .await;

    let paths = anlg_attachment_sync_core::TransferPaths::new(
        directory.path().join("cache"),
        directory.path().join("data"),
    );
    cloud
        .reconcile_shared_with_paths(paths.clone(), CancellationToken::new())
        .await
        .unwrap();
    drop(list_rev2);
    drop(verify_rev2);

    let restored_base: Option<i64> = runtime
        .service(|services| async move {
            Ok(sqlx::query_scalar(
                "SELECT web_edit_base_content_revision FROM shared_session_cache
                 WHERE viewer_user_id = ? AND share_id = ?",
            )
            .bind(ACCOUNT)
            .bind(SHARE)
            .fetch_one(services.db.pool())
            .await
            .unwrap())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!(
        restored_base,
        Some(1),
        "locked by-ID verification must restore pending web_edit_base on unmarked legacy rows"
    );

    // Owner auto-publish now imports rev 2 instead of skipping forever.
    let ack_rev2 = Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/acknowledge_session_share_web_edits"))
        .and(body_json(json!({
            "p_share_id": SHARE,
            "p_expected_content_revision": 2
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
            "share_id": SHARE,
            "acknowledged_content_revision": 2,
            "was_pending": true
        }])))
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    assert_eq!(
        cloud
            .publish_managed_share_if_changed(session_id.clone())
            .await
            .unwrap(),
        AutoPublishOutcome::Unchanged
    );
    drop(ack_rev2);

    let local_body: String = runtime
        .service(|services| async move {
            Ok(
                sqlx::query_scalar("SELECT body FROM session_documents WHERE id = 'sum-legacy'")
                    .fetch_one(services.db.pool())
                    .await
                    .unwrap(),
            )
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert!(local_body.contains("Pre-upgrade web edit rev 2"));

    // 2. Post-acknowledgement race protection: for an unmarked legacy rev-3 row whose earlier list
    //    response still carries base 2, the locked by-ID read returning NULL base must keep the
    //    cache base NULL and mark rev 3 cleared so later stale list responses never resurrect it.
    let rev3_str = rev3_doc.to_string();
    runtime
        .service(move |services| async move {
            sqlx::query(
                "UPDATE shared_session_cache
                 SET content_revision = 3, title = 'Legacy Rev 3', body_json = ?,
                     web_edit_base_content_revision = NULL, web_edit_base_title = NULL,
                     web_edit_base_body_json = NULL
                 WHERE viewer_user_id = ? AND share_id = ?",
            )
            .bind(&rev3_str)
            .bind(ACCOUNT)
            .bind(SHARE)
            .execute(services.db.pool())
            .await
            .unwrap();
            sqlx::query("DELETE FROM app_settings WHERE id = ?")
                .bind(format!(
                    "gpui.share_cache.provisional_web_edit_base.{ACCOUNT}.{SHARE}"
                ))
                .execute(services.db.pool())
                .await
                .unwrap();
            Ok(())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();

    let stale_list_rev3 = Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/list_my_session_share_snapshot_page_v2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
            "share_id": SHARE,
            "workspace_id": ACCOUNT,
            "session_id": session_id.0.as_ref(),
            "schema_version": 1,
            "content_revision": 3,
            "title": "Legacy Rev 3",
            "body_json": rev3_doc,
            "attachments_json": [],
            "capability": "editor",
            "manage_access": true,
            "access_version": 1,
            "web_editable": true,
            "web_edit_base_content_revision": 2,
            "web_edit_base_title": "Legacy Rev 2",
            "web_edit_base_body_json": rev2_doc,
            "published_at": "2026-07-21T12:05:00Z"
        }])))
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    let acked_by_id_rev3 = Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/read_my_session_share_snapshot_v2"))
        .and(body_json(json!({"p_share_id": SHARE})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
            "share_id": SHARE,
            "workspace_id": ACCOUNT,
            "session_id": session_id.0.as_ref(),
            "schema_version": 1,
            "content_revision": 3,
            "title": "Legacy Rev 3",
            "body_json": rev3_doc,
            "attachments_json": [],
            "capability": "editor",
            "manage_access": true,
            "access_version": 1,
            "web_editable": true,
            "web_edit_base_content_revision": null,
            "web_edit_base_title": null,
            "web_edit_base_body_json": null,
            "published_at": "2026-07-21T12:05:00Z"
        }])))
        .expect(1)
        .mount_as_scoped(&server)
        .await;

    cloud
        .reconcile_shared_with_paths(paths.clone(), CancellationToken::new())
        .await
        .unwrap();
    drop(stale_list_rev3);
    drop(acked_by_id_rev3);

    let rev3_base: Option<i64> = runtime
        .service(|services| async move {
            Ok(sqlx::query_scalar(
                "SELECT web_edit_base_content_revision FROM shared_session_cache
                 WHERE viewer_user_id = ? AND share_id = ?",
            )
            .bind(ACCOUNT)
            .bind(SHARE)
            .fetch_one(services.db.pool())
            .await
            .unwrap())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!(
        rev3_base, None,
        "stale list response must not restore web_edit_base when locked by-ID read confirms cleared"
    );

    // A subsequent stale list response at rev 3 neither re-probes nor resurrects the cleared base.
    let second_stale_list = Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/list_my_session_share_snapshot_page_v2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
            "share_id": SHARE,
            "workspace_id": ACCOUNT,
            "session_id": session_id.0.as_ref(),
            "schema_version": 1,
            "content_revision": 3,
            "title": "Legacy Rev 3",
            "body_json": rev3_doc,
            "attachments_json": [],
            "capability": "editor",
            "manage_access": true,
            "access_version": 1,
            "web_editable": true,
            "web_edit_base_content_revision": 2,
            "web_edit_base_title": "Legacy Rev 2",
            "web_edit_base_body_json": rev2_doc,
            "published_at": "2026-07-21T12:05:00Z"
        }])))
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    let forbid_second_probe = Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/read_my_session_share_snapshot_v2"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount_as_scoped(&server)
        .await;
    cloud
        .reconcile_shared_with_paths(paths, CancellationToken::new())
        .await
        .unwrap();
    drop(second_stale_list);
    drop(forbid_second_probe);

    let after_second_stale: Option<i64> = runtime
        .service(|services| async move {
            Ok(sqlx::query_scalar(
                "SELECT web_edit_base_content_revision FROM shared_session_cache
                 WHERE viewer_user_id = ? AND share_id = ?",
            )
            .bind(ACCOUNT)
            .bind(SHARE)
            .fetch_one(services.db.pool())
            .await
            .unwrap())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!(after_second_stale, None);

    runtime.shutdown().await.unwrap();
}
