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
            {"type": "fileAttachment", "attrs": {"sharedAttachmentId": ATT_SHARED, "name": "deck.pdf"}}
        ]
    });
    let web_edited_doc = json!({
        "type": "doc",
        "content": [
            {"type": "paragraph", "content": [{"type": "text", "text": "Collaborator web edit"}]},
            {"type": "fileAttachment", "attrs": {"sharedAttachmentId": ATT_SHARED, "name": "deck.pdf"}}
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
    // Local attachmentId restored, sharedAttachmentId stripped for local storage.
    assert!(imported_body.contains(ATT_LOCAL));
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

    // Owner auto-publish refuses to overwrite while status == 'conflict'.
    let auto = cloud
        .publish_managed_share_if_changed(session_id)
        .await
        .unwrap();
    assert_eq!(auto, AutoPublishOutcome::Skipped);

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

    cloud
        .resolve_conflict(scope, 7, ConflictDecision::KeepRemote)
        .await
        .unwrap();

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
