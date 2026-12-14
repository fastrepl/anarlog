use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anlg_attachment_sync_core::{TransferPaths, TusUploadConfig};
use anlg_e2ee::RecoveryKey;
use anlg_fs_sync_core::FsSyncCore;
use desktop_runtime::{CancellationToken, Profile, RuntimeHandle, ServiceError, SessionId};
use futures::future::BoxFuture;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::Mutex as AsyncMutex;
use uuid::Uuid;
use wiremock::{
    Mock, MockServer, Request as WireRequest, Respond, ResponseTemplate,
    matchers::{body_json, method, path, path_regex},
};
use zeroize::Zeroizing;

use super::{
    CloudHost, CloudServices, ConflictDecision,
    attachments::{
        AttachmentHydrationState, AttachmentSyncPassMode, AttachmentSyncRunner,
        set_attachment_cloud_sync_enabled,
    },
    auth::SecureStore,
    shared_attachments::{
        SHARED_CACHE_MAX_JOBS_PER_PASS, SharedAttachmentCacheRunner, SharedAttachmentResolver,
        clear_preview_attachment_scopes, load_published_session_audio_id,
        load_session_share_attachments,
    },
    shared_view::{
        SharedNoteAttachment, persist_published_snapshot_with_attachments,
        persist_reviewed_snapshot, reconcile_attachment_cache_tx,
    },
    transport::CloudConfig,
};
use crate::{
    editor::AttachmentService,
    product::{services::Scope, sharing::share_audio_item},
};

const ACCOUNT: &str = "180dc97e-633a-4766-9184-799f89db530b";
const FOREIGN_VIEWER: &str = "22222222-2222-4222-8222-222222222222";
const SHARE_ID: &str = "73d1e15a-9117-4260-8c78-5081a0c5012e";

#[derive(Default)]
struct MemoryStore(AsyncMutex<HashMap<String, String>>);

impl SecureStore for MemoryStore {
    fn read(
        &self,
        name: String,
    ) -> BoxFuture<'static, desktop_runtime::Result<Option<Zeroizing<String>>>> {
        let store = self.0.try_lock().ok().map(|map| map.get(&name).cloned());
        Box::pin(async move { Ok(store.flatten().map(Zeroizing::new)) })
    }

    fn write(
        &self,
        name: String,
        value: Zeroizing<String>,
    ) -> BoxFuture<'static, desktop_runtime::Result<()>> {
        if let Ok(mut map) = self.0.try_lock() {
            map.insert(name, value.to_string());
        }
        Box::pin(async { Ok(()) })
    }

    fn remove(&self, name: String) -> BoxFuture<'static, desktop_runtime::Result<()>> {
        if let Ok(mut map) = self.0.try_lock() {
            map.remove(&name);
        }
        Box::pin(async { Ok(()) })
    }
}

#[derive(Default)]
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

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn test_tus_config() -> TusUploadConfig {
    TusUploadConfig {
        chunk_size: 64 * 1024,
        retry_delays: vec![Duration::from_millis(10)],
    }
}

async fn fixture_cloud_with_store(
    runtime: &RuntimeHandle,
    server: &MockServer,
    store: Arc<MemoryStore>,
) -> CloudServices {
    let session_json = json!({
        "access_token": "fixture-token",
        "refresh_token": "fixture-refresh",
        "expires_at": now_secs() + 3600,
        "user": { "id": ACCOUNT, "email": "owner@anarlog.example" }
    });
    store
        .write(
            "fixture:session".into(),
            Zeroizing::new(session_json.to_string()),
        )
        .await
        .unwrap();
    let base = reqwest::Url::parse(&server.uri()).unwrap();
    let config = CloudConfig {
        api: base.clone(),
        supabase: base.clone(),
        web: base,
        anon_key: "anon-key".into(),
        callback: reqwest::Url::parse("anarlog-dev://auth/callback").unwrap(),
        secrets: super::SecretNames::Sandbox("fixture".into()),
        device_fingerprint: "device-fixture-01".into(),
        device_name: "Fixture Mac".into(),
    };
    CloudServices::new(runtime.clone(), config, store, Arc::new(FixtureHost))
        .await
        .unwrap()
}

async fn fixture_cloud(runtime: &RuntimeHandle, server: &MockServer) -> CloudServices {
    fixture_cloud_with_store(runtime, server, Arc::new(MemoryStore::default())).await
}

async fn seed_session_with_workspace(runtime: &RuntimeHandle, title: &str) -> SessionId {
    let note = runtime
        .create_note(title.into())
        .unwrap()
        .receive()
        .await
        .unwrap();
    let session = note.summary.id;
    let id = session.clone();
    runtime
        .submit(move |services| async move {
            sqlx::query("INSERT OR IGNORE INTO workspaces (id, owner_user_id) VALUES (?, ?)")
                .bind(ACCOUNT)
                .bind(ACCOUNT)
                .execute(services.db.pool())
                .await
                .unwrap();
            sqlx::query("UPDATE sessions SET workspace_id = ?, owner_user_id = ? WHERE id = ?")
                .bind(ACCOUNT)
                .bind(ACCOUNT)
                .bind(id.0.as_ref())
                .execute(services.db.pool())
                .await
                .unwrap();
            Ok(())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    session
}

#[derive(Clone)]
struct TusCaptureResponder {
    server_uri: String,
    captured: Arc<Mutex<Vec<u8>>>,
}

impl Respond for TusCaptureResponder {
    fn respond(&self, request: &WireRequest) -> ResponseTemplate {
        let mut guard = self.captured.lock().unwrap();
        guard.extend_from_slice(&request.body);
        let offset = guard.len();
        ResponseTemplate::new(201)
            .insert_header(
                "Location",
                format!(
                    "{}/storage/v1/upload/resumable/sign/upload-1",
                    self.server_uri
                ),
            )
            .insert_header("Upload-Offset", offset.to_string())
            .insert_header("Tus-Resumable", "1.0.0")
    }
}

#[tokio::test]
async fn private_e2ee_upload_finalize_promote_and_restore_on_second_device() {
    let server = MockServer::start().await;
    let recovery_key = RecoveryKey::generate().unwrap();

    // Device 1: upload encrypted attachment backup.
    let dir1 = tempfile::tempdir().unwrap();
    let (runtime1, ready1) = RuntimeHandle::start(Profile {
        database: dir1.path().join("device1.sqlite"),
    })
    .unwrap();
    ready1.receive().await.unwrap();
    let cloud1 = fixture_cloud(&runtime1, &server).await;
    cloud1
        .set_test_workspace_key(ACCOUNT, &recovery_key)
        .unwrap();
    assert!(cloud1.e2ee_unlocked());
    assert!(cloud1.workspace_key(ACCOUNT).is_some());

    let session_id = seed_session_with_workspace(&runtime1, "E2EE Sync").await;
    let vault1 = dir1.path().join("vault");
    let plaintext = b"confidential meeting diagram bytes 0123456789".to_vec();
    let plaintext_sha = sha256_hex(&plaintext);
    let saved = FsSyncCore::new(vault1.clone())
        .attachment_save(session_id.0.as_ref(), &plaintext, "diagram.bin")
        .unwrap();
    let att_id = Uuid::new_v4().to_string();
    let relative = format!("attachments/{}", saved.attachment_id);

    {
        let att_id = att_id.clone();
        let session = session_id.clone();
        let relative = relative.clone();
        let sha = plaintext_sha.clone();
        let size = plaintext.len() as i64;
        runtime1
            .submit(move |services| async move {
                sqlx::query(
                    "INSERT INTO session_attachments (
                       id, workspace_id, session_id, filename, relative_path, content_type,
                       size_bytes, sha256, storage_kind, cloud_object_key, cloud_sync_enabled,
                       source_type, source_id
                     ) VALUES (?, ?, ?, 'diagram.bin', ?, 'application/octet-stream',
                               ?, ?, 'local_file', '', 1, 'note_upload', 'diagram.bin')",
                )
                .bind(&att_id)
                .bind(ACCOUNT)
                .bind(session.0.as_ref())
                .bind(&relative)
                .bind(size)
                .bind(&sha)
                .execute(services.db.pool())
                .await
                .unwrap();
                sqlx::query(
                    "INSERT INTO attachment_local_state (attachment_id, session_id, relative_path, availability)
                     VALUES (?, ?, ?, 'present')",
                )
                .bind(&att_id)
                .bind(session.0.as_ref())
                .bind(&relative)
                .execute(services.db.pool())
                .await
                .unwrap();
                Ok(())
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
    }

    let object_id = Uuid::new_v4().to_string();
    let object_key = format!("{ACCOUNT}/{object_id}.anb1");
    let captured_ciphertext = Arc::new(Mutex::new(Vec::<u8>::new()));
    let captured_meta = Arc::new(Mutex::new((String::new(), 0_u64, String::new())));

    // Reserve returns reserved object matching requested ciphertext size.
    {
        let object_id = object_id.clone();
        let object_key = object_key.clone();
        let meta = captured_meta.clone();
        Mock::given(method("POST"))
            .and(path("/sync/attachment-backups/reserve"))
            .respond_with(move |req: &WireRequest| {
                let body: Value = serde_json::from_slice(&req.body).unwrap();
                let size = body["ciphertextSizeBytes"].as_u64().unwrap();
                let version_ref = body["versionRef"].as_str().unwrap().to_owned();
                {
                    let mut guard = meta.lock().unwrap();
                    guard.1 = size;
                    guard.2 = version_ref;
                }
                ResponseTemplate::new(200).set_body_json(json!({
                    "objectId": object_id,
                    "objectKey": object_key,
                    "objectState": "reserved",
                    "ciphertextSizeBytes": size,
                    "formatVersion": 1,
                    "ciphertextSha256": null
                }))
            })
            .expect(1)
            .mount(&server)
            .await;
    }

    // Grant upload echoes ciphertextSha256 + signed upload token.
    {
        let object_id = object_id.clone();
        let object_key = object_key.clone();
        let meta = captured_meta.clone();
        Mock::given(method("POST"))
            .and(path("/sync/attachment-backups/upload-grant"))
            .respond_with(move |req: &WireRequest| {
                let body: Value = serde_json::from_slice(&req.body).unwrap();
                let sha = body["ciphertextSha256"].as_str().unwrap().to_owned();
                let size = {
                    let mut guard = meta.lock().unwrap();
                    guard.0 = sha.clone();
                    guard.1
                };
                ResponseTemplate::new(200).set_body_json(json!({
                    "objectId": object_id,
                    "objectKey": object_key,
                    "objectState": "reserved",
                    "ciphertextSizeBytes": size,
                    "ciphertextSha256": sha,
                    "formatVersion": 1,
                    "uploadExpiresAt": "2099-01-01T00:00:00Z",
                    "uploadToken": "signed-private-tus-token"
                }))
            })
            .expect(1)
            .mount(&server)
            .await;
    }

    Mock::given(method("POST"))
        .and(path("/storage/v1/upload/resumable/sign"))
        .respond_with(TusCaptureResponder {
            server_uri: server.uri(),
            captured: captured_ciphertext.clone(),
        })
        .expect(1)
        .mount(&server)
        .await;

    Mock::given(method("POST"))
        .and(path("/sync/attachment-backups/finalize"))
        .and(body_json(json!({ "objectKey": object_key })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "objectKey": object_key,
            "objectState": "ready",
            "wasFinalized": true
        })))
        .expect(1)
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path_regex(r"^/sync/attachment-backups/head/.+$"))
        .respond_with(ResponseTemplate::new(404))
        .expect(1)
        .mount(&server)
        .await;

    {
        let object_key = object_key.clone();
        let meta = captured_meta.clone();
        Mock::given(method("PUT"))
            .and(path("/sync/attachment-backups/head"))
            .respond_with(move |_req: &WireRequest| {
                let (sha, _, version_ref) = meta.lock().unwrap().clone();
                ResponseTemplate::new(200).set_body_json(json!({
                    "currentObjectKey": object_key,
                    "currentVersionRef": version_ref,
                    "currentCiphertextSha256": sha,
                    "displacedObjectKey": null,
                    "wasPromoted": true
                }))
            })
            .expect(1)
            .mount(&server)
            .await;
    }

    let paths1 = TransferPaths::new(dir1.path().join("cache"), dir1.path().join("data"));
    let runner1 = AttachmentSyncRunner::with_paths(cloud1.clone(), vault1, paths1)
        .with_tus_config(test_tus_config());
    let report1 = runner1.run_pass(&CancellationToken::new()).await.unwrap();
    assert_eq!(report1.processed, 1);

    // Verify uploaded ciphertext is encrypted (does not contain plaintext) and matches metadata.
    let uploaded_bytes = captured_ciphertext.lock().unwrap().clone();
    assert!(!uploaded_bytes.is_empty());
    assert!(
        !uploaded_bytes
            .windows(plaintext.len())
            .any(|window| window == plaintext.as_slice())
    );
    let (cipher_sha, cipher_size, _) = captured_meta.lock().unwrap().clone();
    assert_eq!(uploaded_bytes.len() as u64, cipher_size);
    assert_eq!(sha256_hex(&uploaded_bytes), cipher_sha);

    // Verify Device 1 SQLite row promoted to `private_cloud` with `cloud_object_key`.
    let (storage_kind, stored_key): (String, String) = {
        let att_id = att_id.clone();
        runtime1
            .read(CancellationToken::new(), move |services| async move {
                Ok(sqlx::query_as(
                    "SELECT storage_kind, cloud_object_key FROM session_attachments WHERE id = ?",
                )
                .bind(&att_id)
                .fetch_one(services.db.pool())
                .await
                .unwrap())
            })
            .unwrap()
            .receive()
            .await
            .unwrap()
    };
    assert_eq!(storage_kind, "private_cloud");
    assert_eq!(stored_key, object_key);

    // Device 2: fresh database + empty vault with the same workspace key downloads, decrypts,
    // and restores the exact original plaintext file.
    let dir2 = tempfile::tempdir().unwrap();
    let (runtime2, ready2) = RuntimeHandle::start(Profile {
        database: dir2.path().join("device2.sqlite"),
    })
    .unwrap();
    ready2.receive().await.unwrap();
    let cloud2 = fixture_cloud(&runtime2, &server).await;
    cloud2
        .set_test_workspace_key(ACCOUNT, &recovery_key)
        .unwrap();
    let vault2 = dir2.path().join("vault");

    {
        let att_id = att_id.clone();
        let session = session_id.clone();
        let relative = relative.clone();
        let sha = plaintext_sha.clone();
        let object_key = object_key.clone();
        let size = plaintext.len() as i64;
        runtime2
            .submit(move |services| async move {
                sqlx::query("INSERT OR IGNORE INTO workspaces (id, owner_user_id) VALUES (?, ?)")
                    .bind(ACCOUNT)
                    .bind(ACCOUNT)
                    .execute(services.db.pool())
                    .await
                    .unwrap();
                sqlx::query(
                    "INSERT INTO sessions (id, workspace_id, owner_user_id, title) VALUES (?, ?, ?, 'E2EE Sync')",
                )
                .bind(session.0.as_ref())
                .bind(ACCOUNT)
                .bind(ACCOUNT)
                .execute(services.db.pool())
                .await
                .unwrap();
                sqlx::query(
                    "INSERT INTO session_attachments (
                       id, workspace_id, session_id, filename, relative_path, content_type,
                       size_bytes, sha256, storage_kind, cloud_object_key, cloud_sync_enabled,
                       source_type, source_id
                     ) VALUES (?, ?, ?, 'diagram.bin', ?, 'application/octet-stream',
                               ?, ?, 'private_cloud', ?, 1, 'note_upload', 'diagram.bin')",
                )
                .bind(&att_id)
                .bind(ACCOUNT)
                .bind(session.0.as_ref())
                .bind(&relative)
                .bind(size)
                .bind(&sha)
                .bind(&object_key)
                .execute(services.db.pool())
                .await
                .unwrap();
                Ok(())
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
    }

    let download_path = format!("/storage/v1/object/sign/attachment-backups/{object_key}");
    let signed_download_url = format!("{}{download_path}?token=private-dl", server.uri());
    Mock::given(method("POST"))
        .and(path("/sync/attachment-backups/download"))
        .and(body_json(json!({ "objectKey": object_key })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "objectId": object_id,
            "objectKey": object_key,
            "ciphertextSizeBytes": cipher_size,
            "ciphertextSha256": cipher_sha,
            "formatVersion": 1,
            "signedUrl": signed_download_url,
            "expiresAt": "2099-01-01T00:00:00Z"
        })))
        .expect(1)
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path(download_path))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(uploaded_bytes))
        .expect(1)
        .mount(&server)
        .await;

    let paths2 = TransferPaths::new(dir2.path().join("cache"), dir2.path().join("data"));
    let runner2 = AttachmentSyncRunner::with_paths(cloud2, vault2.clone(), paths2);
    let report2 = runner2.run_pass(&CancellationToken::new()).await.unwrap();
    assert_eq!(report2.processed, 1);
    assert_eq!(report2.restored.len(), 1);
    assert_eq!(report2.restored[0].sha256, plaintext_sha);

    let restored_file = FsSyncCore::new(vault2)
        .resolve_session_dir(session_id.0.as_ref())
        .unwrap()
        .join(&relative);
    assert_eq!(std::fs::read(&restored_file).unwrap(), plaintext);

    let availability: String = runtime2
        .read(CancellationToken::new(), move |services| async move {
            Ok(sqlx::query_scalar(
                "SELECT availability FROM attachment_local_state WHERE attachment_id = ?",
            )
            .bind(&att_id)
            .fetch_one(services.db.pool())
            .await
            .unwrap())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!(availability, "present");

    runtime1.shutdown().await.unwrap();
    runtime2.shutdown().await.unwrap();
}

#[tokio::test]
async fn delete_guard_handles_409_conflict_codes_and_restores_local_file() {
    let server = MockServer::start().await;
    let recovery_key = RecoveryKey::generate().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: dir.path().join("delete-guard.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let cloud = fixture_cloud(&runtime, &server).await;
    cloud
        .set_test_workspace_key(ACCOUNT, &recovery_key)
        .unwrap();

    let session_id = seed_session_with_workspace(&runtime, "Delete Guard").await;
    let vault = dir.path().join("vault");
    let paths = TransferPaths::new(dir.path().join("cache"), dir.path().join("data"));
    let runner = AttachmentSyncRunner::with_paths(cloud.clone(), vault.clone(), paths);

    // Helper to seed a cloud-synced local attachment and then disable cloud sync (triggering delete).
    let seed_synced = |name: &'static str, body: &'static [u8]| {
        let runtime = runtime.clone();
        let vault = vault.clone();
        let session_id = session_id.clone();
        async move {
            let saved = FsSyncCore::new(vault)
                .attachment_save(session_id.0.as_ref(), body, name)
                .unwrap();
            let att_id = Uuid::new_v4().to_string();
            let object_key = format!("{ACCOUNT}/{}.anb1", Uuid::new_v4());
            let relative = format!("attachments/{}", saved.attachment_id);
            let sha = sha256_hex(body);
            let att_copy = att_id.clone();
            let key_copy = object_key.clone();
            let rel_copy = relative.clone();
            let sess_copy = session_id.clone();
            runtime
                .submit(move |services| async move {
                    sqlx::query(
                        "INSERT INTO session_attachments (
                           id, workspace_id, session_id, filename, relative_path, content_type,
                           size_bytes, sha256, storage_kind, cloud_object_key, cloud_sync_enabled,
                           source_type, source_id
                         ) VALUES (?, ?, ?, ?, ?, 'text/plain', ?, ?, 'private_cloud', ?, 1, 'note_upload', ?)",
                    )
                    .bind(&att_copy)
                    .bind(ACCOUNT)
                    .bind(sess_copy.0.as_ref())
                    .bind(name)
                    .bind(&rel_copy)
                    .bind(body.len() as i64)
                    .bind(&sha)
                    .bind(&key_copy)
                    .bind(name)
                    .execute(services.db.pool())
                    .await
                    .unwrap();
                    sqlx::query(
                        "INSERT INTO attachment_local_state (attachment_id, session_id, relative_path, availability)
                         VALUES (?, ?, ?, 'present')",
                    )
                    .bind(&att_copy)
                    .bind(sess_copy.0.as_ref())
                    .bind(&rel_copy)
                    .execute(services.db.pool())
                    .await
                    .unwrap();
                    Ok(())
                })
                .unwrap()
                .receive()
                .await
                .unwrap();
            assert!(
                set_attachment_cloud_sync_enabled(&runtime, session_id, att_id.clone(), false)
                    .await
                    .unwrap()
            );
            (att_id, object_key, std::path::PathBuf::from(saved.path))
        }
    };

    // Case 1: `409 attachment_backup_dependency_appeared` commits delete guard under read lock,
    // clearing cloud_object_key and restoring the local file if it was removed concurrently.
    let (att_dep, key_dep, file_dep) = seed_synced("dep.txt", b"dependency-appeared payload").await;
    let file_dep_for_mock = file_dep.clone();
    let mock_dep = Mock::given(method("POST"))
        .and(path("/sync/attachment-backups/delete"))
        .respond_with(move |_req: &WireRequest| {
            // Simulate concurrent local file removal while the delete request is in flight:
            // commit_delete_guard must restore the file from the sealed guard!
            let _ = std::fs::remove_file(&file_dep_for_mock);
            ResponseTemplate::new(409).set_body_json(json!({
                "error": { "code": "attachment_backup_dependency_appeared" }
            }))
        })
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    let report = runner.run_pass(&CancellationToken::new()).await.unwrap();
    assert_eq!(report.processed, 1);
    drop(mock_dep);
    assert_eq!(
        std::fs::read(&file_dep).unwrap(),
        b"dependency-appeared payload"
    );
    let (dep_kind, dep_key): (String, String) = {
        let att_dep = att_dep.clone();
        runtime
            .read(CancellationToken::new(), move |services| async move {
                Ok(sqlx::query_as(
                    "SELECT storage_kind, cloud_object_key FROM session_attachments WHERE id = ?",
                )
                .bind(&att_dep)
                .fetch_one(services.db.pool())
                .await
                .unwrap())
            })
            .unwrap()
            .receive()
            .await
            .unwrap()
    };
    assert_eq!(dep_kind, "local_file");
    assert!(dep_key.is_empty());
    let _ = key_dep;

    // Case 2: `409 attachment_backup_delete_too_late` fails permanently.
    let (att_late, _key_late, file_late) = seed_synced("late.txt", b"too-late payload").await;
    let mock_late = Mock::given(method("POST"))
        .and(path("/sync/attachment-backups/delete"))
        .respond_with(ResponseTemplate::new(409).set_body_json(json!({
            "error": { "code": "attachment_backup_delete_too_late" }
        })))
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    let report = runner.run_pass(&CancellationToken::new()).await.unwrap();
    assert_eq!(report.processed, 1);
    drop(mock_late);
    assert_eq!(std::fs::read(&file_late).unwrap(), b"too-late payload");
    let late_phase: String = runtime
        .read(CancellationToken::new(), move |services| async move {
            Ok(sqlx::query_scalar(
                "SELECT phase FROM attachment_transfer_jobs WHERE attachment_id = ? AND direction = 'delete'",
            )
            .bind(&att_late)
            .fetch_one(services.db.pool())
            .await
            .unwrap())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!(late_phase, "failed");

    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn claim_preview_uses_camel_case_and_downloads_and_cleans_preview_attachments() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: dir.path().join("preview.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let cloud = fixture_cloud(&runtime, &server).await;

    let request_id = Uuid::new_v4().to_string();
    let att_id = Uuid::new_v4().to_string();
    let file_bytes = b"preview attachment binary bytes".to_vec();
    let file_sha = sha256_hex(&file_bytes);

    let captured_claim = Arc::new(Mutex::new(Value::Null));
    {
        let captured = captured_claim.clone();
        let att_id = att_id.clone();
        let file_sha = file_sha.clone();
        let file_len = file_bytes.len();
        Mock::given(method("POST"))
            .and(path("/shared-notes/handoffs/claim"))
            .respond_with(move |req: &WireRequest| {
                let body: Value = serde_json::from_slice(&req.body).unwrap();
                *captured.lock().unwrap() = body;
                ResponseTemplate::new(200).set_body_json(json!({
                    "shareId": SHARE_ID,
                    "schemaVersion": 1,
                    "contentRevision": 2,
                    "title": "Shared Preview",
                    "body": {
                        "type": "doc",
                        "content": [{
                            "type": "fileAttachment",
                            "attrs": { "sharedAttachmentId": att_id }
                        }]
                    },
                    "attachments": [{
                        "id": att_id,
                        "filename": "notes.pdf",
                        "contentType": "application/pdf",
                        "sizeBytes": file_len,
                        "sha256": file_sha
                    }],
                    "leaseExpiresAt": "2099-01-01T00:00:00Z",
                    "publishedAt": "2026-01-01T00:00:00Z"
                }))
            })
            .expect(1)
            .mount(&server)
            .await;
    }

    let snapshot = cloud
        .claim_preview(request_id.clone(), CancellationToken::new())
        .await
        .unwrap();
    let claim_body = captured_claim.lock().unwrap().clone();
    assert_eq!(claim_body["requestId"], request_id);
    assert_eq!(claim_body["leaseId"], snapshot.lease_id);
    assert!(claim_body.get("request_id").is_none());
    assert!(claim_body.get("lease_id").is_none());
    assert_eq!(snapshot.attachments.len(), 1);
    assert_eq!(
        snapshot.lease_expires_at.as_deref(),
        Some("2099-01-01T00:00:00Z")
    );

    let hydrated =
        SharedAttachmentResolver::hydrate_document_attrs(&snapshot.body, &snapshot.attachments);
    assert_eq!(hydrated["content"][0]["attrs"]["name"], "notes.pdf");
    assert_eq!(
        hydrated["content"][0]["attrs"]["mimeType"],
        "application/pdf"
    );
    assert_eq!(
        hydrated["content"][0]["attrs"]["size"],
        file_bytes.len() as u64
    );

    let signed_path = format!(
        "/storage/v1/object/sign/shared-note-attachments/{ACCOUNT}/{SHARE_ID}/{att_id}.sna1"
    );
    let signed_url = format!("{}{signed_path}?token=preview-tok", server.uri());
    Mock::given(method("POST"))
        .and(path(format!(
            "/shared-notes/handoffs/attachments/{att_id}/download"
        )))
        .and(body_json(json!({ "leaseId": snapshot.lease_id })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": att_id,
            "filename": "notes.pdf",
            "contentType": "application/pdf",
            "sizeBytes": file_bytes.len(),
            "sha256": file_sha,
            "signedUrl": signed_url,
            "expiresAt": "2099-01-01T00:00:00Z"
        })))
        .expect(1)
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path(signed_path))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(file_bytes.clone()))
        .expect(1)
        .mount(&server)
        .await;

    let paths = TransferPaths::new(dir.path().join("cache"), dir.path().join("data"));
    let resolver = SharedAttachmentResolver::with_paths(cloud.clone(), paths.clone());
    let resolved = resolver
        .resolve_preview(&snapshot, &att_id, &CancellationToken::new())
        .await
        .unwrap();
    assert!(resolved.path.starts_with(paths.shared_preview_cache_root()));
    assert_eq!(std::fs::read(&resolved.path).unwrap(), file_bytes);

    clear_preview_attachment_scopes(cloud.download_control(), &paths)
        .await
        .unwrap();
    assert!(!resolved.path.exists());
    assert!(!paths.shared_preview_cache_root().exists());

    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn shared_cache_reconciliation_durable_runner_and_owner_audio_toggle() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: dir.path().join("shared-att.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let cloud = fixture_cloud(&runtime, &server).await;
    let paths = TransferPaths::new(dir.path().join("cache"), dir.path().join("data"));

    // Seed a foreign viewer's shared cache + disk file that reconciliation must purge.
    let foreign_att_id = Uuid::new_v4().to_string();
    let foreign_scope = paths.shared_scope_path(FOREIGN_VIEWER).unwrap();
    std::fs::create_dir_all(&foreign_scope).unwrap();
    let foreign_file = foreign_scope.join("stale.bin");
    std::fs::write(&foreign_file, b"foreign-viewer-data").unwrap();
    {
        let foreign_att = foreign_att_id.clone();
        runtime
            .submit(move |services| async move {
                sqlx::query(
                    "INSERT INTO shared_session_cache (
                       share_id, viewer_user_id, workspace_id, session_id, schema_version,
                       content_revision, title, body_json, attachments_json, capability,
                       manage_access, access_version, web_editable, published_at
                     ) VALUES (?, ?, ?, 'foreign-sess', 1, 1, 'Foreign', '{\"type\":\"doc\",\"content\":[]}', '[]',
                               'viewer', 0, 1, 0, '2026-01-01T00:00:00Z')",
                )
                .bind(SHARE_ID)
                .bind(FOREIGN_VIEWER)
                .bind(FOREIGN_VIEWER)
                .execute(services.db.pool())
                .await
                .unwrap();
                sqlx::query(
                    "INSERT INTO shared_session_attachment_cache (
                       viewer_user_id, share_id, attachment_id, filename, content_type,
                       size_bytes, sha256, availability, access_version
                     ) VALUES (?, ?, ?, 'old.pdf', 'application/pdf', 12, ?, 'present', 1)",
                )
                .bind(FOREIGN_VIEWER)
                .bind(SHARE_ID)
                .bind(&foreign_att)
                .bind("d".repeat(64))
                .execute(services.db.pool())
                .await
                .unwrap();
                Ok(())
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
    }

    // Reconcile durable shared note with 1 attachment and valid web_edit_base columns.
    let durable_att_id = Uuid::new_v4().to_string();
    let durable_bytes = b"durable shared attachment bytes".to_vec();
    let durable_sha = sha256_hex(&durable_bytes);
    let doc_v2 = json!({"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"Base"}]}]});
    let doc_v3 = json!({"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"Edited"}]}]});

    let reconcile_mock = Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/list_my_session_share_snapshot_page_v2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
            "share_id": SHARE_ID,
            "workspace_id": ACCOUNT,
            "session_id": "remote-session",
            "schema_version": 1,
            "content_revision": 3,
            "title": "Edited Title",
            "body_json": doc_v3,
            "attachments_json": [{
                "id": durable_att_id,
                "filename": "handout.txt",
                "contentType": "text/plain",
                "sizeBytes": durable_bytes.len(),
                "sha256": durable_sha
            }],
            "capability": "editor",
            "manage_access": true,
            "access_version": 2,
            "web_editable": true,
            "web_edit_base_content_revision": 2,
            "web_edit_base_title": "Base Title",
            "web_edit_base_body_json": doc_v2,
            "published_at": "2026-01-02T00:00:00Z"
        }])))
        .expect(1)
        .mount_as_scoped(&server)
        .await;

    cloud
        .reconcile_shared_with_paths(paths.clone(), CancellationToken::new())
        .await
        .unwrap();
    drop(reconcile_mock);

    // Foreign viewer cache was purged from DB and disk.
    assert!(!foreign_file.exists());
    let (foreign_count, base_rev): (i64, Option<i64>) = runtime
        .read(CancellationToken::new(), move |services| async move {
            let foreign: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM shared_session_cache WHERE viewer_user_id = ?",
            )
            .bind(FOREIGN_VIEWER)
            .fetch_one(services.db.pool())
            .await
            .unwrap();
            let base: Option<i64> = sqlx::query_scalar(
                "SELECT web_edit_base_content_revision FROM shared_session_cache WHERE viewer_user_id = ? AND share_id = ?",
            )
            .bind(ACCOUNT)
            .bind(SHARE_ID)
            .fetch_one(services.db.pool())
            .await
            .unwrap();
            Ok((foreign, base))
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!(foreign_count, 0);
    assert_eq!(base_rev, Some(2));

    // Durable cache runner downloads the pending attachment into the viewer scope.
    let signed_path = format!(
        "/storage/v1/object/sign/shared-note-attachments/{ACCOUNT}/{SHARE_ID}/{durable_att_id}.sna1"
    );
    let signed_url = format!("{}{signed_path}?token=durable-tok", server.uri());
    Mock::given(method("POST"))
        .and(path(format!(
            "/shared-notes/access/{SHARE_ID}/attachments/{durable_att_id}/download"
        )))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": durable_att_id,
            "filename": "handout.txt",
            "contentType": "text/plain",
            "sizeBytes": durable_bytes.len(),
            "sha256": durable_sha,
            "signedUrl": signed_url,
            "expiresAt": "2099-01-01T00:00:00Z"
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(signed_path))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(durable_bytes.clone()))
        .expect(1)
        .mount(&server)
        .await;

    let cache_runner = SharedAttachmentCacheRunner::with_paths(cloud.clone(), paths.clone());
    let cache_report = cache_runner
        .run_pass(&CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(cache_report.processed, 1);
    assert_eq!(cache_report.updated, 1);

    let resolver = SharedAttachmentResolver::with_paths(cloud.clone(), paths.clone());
    let resolved = resolver
        .resolve_durable(ACCOUNT, SHARE_ID, &durable_att_id)
        .await
        .unwrap()
        .expect("durable shared attachment should be cached");
    assert_eq!(std::fs::read(&resolved.path).unwrap(), durable_bytes);

    // Owner "Share audio" toggle end-to-end (upload + snapshot publish + unshare).
    let owner_session = seed_session_with_workspace(&runtime, "Audio Note").await;
    let vault = dir.path().join("vault");
    let audio_bytes = b"OggS simulated audio recording payload".to_vec();
    let audio_sha = sha256_hex(&audio_bytes);
    let session_dir = FsSyncCore::new(vault.clone())
        .resolve_session_dir(owner_session.0.as_ref())
        .unwrap();
    std::fs::create_dir_all(&session_dir).unwrap();
    std::fs::write(session_dir.join("audio.ogg"), &audio_bytes).unwrap();
    let local_audio_id = Uuid::new_v4().to_string();
    let summary_doc = json!({
        "type": "doc",
        "content": [{ "type": "paragraph", "content": [{ "type": "text", "text": "Summary" }] }]
    });
    {
        let session = owner_session.clone();
        let audio_id = local_audio_id.clone();
        let sha = audio_sha.clone();
        let len = audio_bytes.len() as i64;
        let doc = summary_doc.clone();
        runtime
            .submit(move |services| async move {
                sqlx::query(
                    "INSERT INTO session_documents (id, session_id, workspace_id, kind, body)
                     VALUES (?, ?, ?, 'summary', ?)",
                )
                .bind(Uuid::new_v4().to_string())
                .bind(session.0.as_ref())
                .bind(ACCOUNT)
                .bind(doc.to_string())
                .execute(services.db.pool())
                .await
                .unwrap();
                sqlx::query(
                    "INSERT INTO session_attachments (
                       id, workspace_id, session_id, filename, relative_path, content_type,
                       size_bytes, sha256, storage_kind, cloud_object_key, cloud_sync_enabled,
                       source_type, source_id
                     ) VALUES (?, ?, ?, 'audio.ogg', 'audio.ogg', 'audio/ogg',
                               ?, ?, 'local_file', '', 0, 'session_audio', 'primary')",
                )
                .bind(&audio_id)
                .bind(ACCOUNT)
                .bind(session.0.as_ref())
                .bind(len)
                .bind(&sha)
                .execute(services.db.pool())
                .await
                .unwrap();
                sqlx::query(
                    "INSERT INTO attachment_local_state (attachment_id, session_id, relative_path, availability)
                     VALUES (?, ?, 'audio.ogg', 'present')",
                )
                .bind(&audio_id)
                .bind(session.0.as_ref())
                .execute(services.db.pool())
                .await
                .unwrap();
                Ok(())
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
    }

    let owner_share_id = Uuid::new_v4().to_string();
    let shared_audio_id = Uuid::new_v4().to_string();
    let shared_object_key = format!("{ACCOUNT}/{owner_share_id}/{shared_audio_id}.sna1");
    let captured_shared_upload = Arc::new(Mutex::new(Vec::<u8>::new()));

    Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/create_session_share"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!([{ "share_id": owner_share_id }])),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(format!(
            "/sync/shares/{owner_share_id}/attachments/reserve"
        )))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "attachmentId": shared_audio_id,
            "objectKey": shared_object_key,
            "objectState": "reserved",
            "filename": "audio.ogg",
            "contentType": "audio/ogg",
            "sizeBytes": audio_bytes.len(),
            "sha256": null
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(format!(
            "/sync/shares/{owner_share_id}/attachments/upload-grant"
        )))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "attachmentId": shared_audio_id,
            "objectKey": shared_object_key,
            "objectState": "reserved",
            "filename": "audio.ogg",
            "contentType": "audio/ogg",
            "sizeBytes": audio_bytes.len(),
            "sha256": audio_sha,
            "uploadToken": "signed-shared-tus-token"
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/storage/v1/upload/resumable/sign"))
        .respond_with(TusCaptureResponder {
            server_uri: server.uri(),
            captured: captured_shared_upload.clone(),
        })
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(format!(
            "/sync/shares/{owner_share_id}/attachments/finalize"
        )))
        .and(body_json(json!({ "objectKey": shared_object_key })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "attachmentId": shared_audio_id,
            "objectKey": shared_object_key,
            "objectState": "ready",
            "wasFinalized": true
        })))
        .expect(1)
        .mount(&server)
        .await;

    let publish_with_audio = Mock::given(method("PUT"))
        .and(path(format!("/sync/shares/{owner_share_id}/snapshot")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "shareId": owner_share_id,
            "schemaVersion": 1,
            "contentRevision": 1,
            "accessVersion": 1,
            "publishedAt": "2026-01-03T00:00:00Z",
            "title": "Audio Note",
            "body": summary_doc,
            "attachments": [{
                "id": shared_audio_id,
                "filename": "audio.ogg",
                "contentType": "audio/ogg",
                "sizeBytes": audio_bytes.len(),
                "sha256": audio_sha
            }],
            "webEditable": false
        })))
        .expect(1)
        .mount_as_scoped(&server)
        .await;

    let scope = Scope {
        account_id: Some(ACCOUNT.into()),
        session_id: Some(owner_session.clone()),
        ..Scope::default()
    };
    let published = cloud
        .toggle_shared_attachment_with_paths(
            scope.clone(),
            local_audio_id.clone(),
            true,
            paths.clone(),
            test_tus_config(),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    drop(publish_with_audio);
    assert_eq!(published.len(), 1);
    assert_eq!(published[0].id, shared_audio_id);
    assert_eq!(*captured_shared_upload.lock().unwrap(), audio_bytes);

    let locals = runtime
        .read(CancellationToken::new(), {
            let session = owner_session.clone();
            move |services| async move {
                Ok(
                    load_session_share_attachments(services.db.pool(), session.0.as_ref())
                        .await
                        .unwrap(),
                )
            }
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert!(
        share_audio_item(&locals, &published, None)
            .unwrap()
            .included
    );
    // Recording-specific published identity is persisted and survives even if local rows disappear.
    let persisted_audio_id = runtime
        .read(CancellationToken::new(), {
            let session = owner_session.clone();
            let published = published.clone();
            move |services| async move {
                Ok(load_published_session_audio_id(
                    services.db.pool(),
                    Some(ACCOUNT),
                    session.0.as_ref(),
                    &[],
                    &published,
                )
                .await
                .unwrap())
            }
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!(
        persisted_audio_id.as_deref(),
        Some(shared_audio_id.as_str())
    );

    // Toggle audio off -> republishes with empty attachment list.
    let publish_without_audio = Mock::given(method("PUT"))
        .and(path(format!("/sync/shares/{owner_share_id}/snapshot")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "shareId": owner_share_id,
            "schemaVersion": 1,
            "contentRevision": 2,
            "accessVersion": 1,
            "publishedAt": "2026-01-03T00:01:00Z",
            "title": "Audio Note",
            "body": summary_doc,
            "attachments": [],
            "webEditable": false
        })))
        .expect(1)
        .mount_as_scoped(&server)
        .await;

    let unshared = cloud
        .toggle_shared_attachment_with_paths(
            scope,
            local_audio_id,
            false,
            paths,
            test_tus_config(),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    drop(publish_without_audio);
    assert!(unshared.is_empty());
    assert!(!share_audio_item(&locals, &unshared, None).unwrap().included);
    let cleared_audio_marker: Option<String> = runtime
        .read(CancellationToken::new(), {
            let session = owner_session.clone();
            move |services| async move {
                Ok(
                    sqlx::query_scalar("SELECT value_json FROM app_settings WHERE id = ?")
                        .bind(format!("gpui.share.audio.{ACCOUNT}.{}", session.0.as_ref()))
                        .fetch_optional(services.db.pool())
                        .await
                        .unwrap(),
                )
            }
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!(cleared_audio_marker, None);

    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn shutdown_cancels_active_private_and_shared_transfer_passes_and_persists_retry_state() {
    let server = MockServer::start().await;
    let recovery_key = RecoveryKey::generate().unwrap();

    // Part 1: Private AttachmentSyncRunner cancels an in-flight upload on runtime shutdown,
    // persists `retry_wait` for the active job, and stops claiming the second queued job.
    let dir1 = tempfile::tempdir().unwrap();
    let db1 = dir1.path().join("private-shutdown.sqlite");
    let (runtime1, ready1) = RuntimeHandle::start(Profile {
        database: db1.clone(),
    })
    .unwrap();
    ready1.receive().await.unwrap();
    let cloud1 = fixture_cloud(&runtime1, &server).await;
    cloud1
        .set_test_workspace_key(ACCOUNT, &recovery_key)
        .unwrap();
    let session1 = seed_session_with_workspace(&runtime1, "Shutdown Private").await;
    let vault1 = dir1.path().join("vault");

    let mut att_ids = Vec::new();
    for name in ["first.bin", "second.bin"] {
        let bytes = format!("payload-{name}").into_bytes();
        let sha = sha256_hex(&bytes);
        let saved = FsSyncCore::new(vault1.clone())
            .attachment_save(session1.0.as_ref(), &bytes, name)
            .unwrap();
        let att_id = Uuid::new_v4().to_string();
        let rel = format!("attachments/{}", saved.attachment_id);
        att_ids.push(att_id.clone());
        let sess = session1.clone();
        runtime1
            .submit(move |services| async move {
                sqlx::query(
                    "INSERT INTO session_attachments (
                       id, workspace_id, session_id, filename, relative_path, content_type,
                       size_bytes, sha256, storage_kind, cloud_object_key, cloud_sync_enabled,
                       source_type, source_id
                     ) VALUES (?, ?, ?, ?, ?, 'application/octet-stream',
                               ?, ?, 'local_file', '', 1, 'note_upload', ?)",
                )
                .bind(&att_id)
                .bind(ACCOUNT)
                .bind(sess.0.as_ref())
                .bind(name)
                .bind(&rel)
                .bind(bytes.len() as i64)
                .bind(&sha)
                .bind(&saved.attachment_id)
                .execute(services.db.pool())
                .await
                .unwrap();
                sqlx::query(
                    "INSERT INTO attachment_local_state (attachment_id, session_id, relative_path, availability)
                     VALUES (?, ?, ?, 'present')",
                )
                .bind(&att_id)
                .bind(sess.0.as_ref())
                .bind(&rel)
                .execute(services.db.pool())
                .await
                .unwrap();
                Ok(())
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
    }

    let private_hit = Arc::new(tokio::sync::Notify::new());
    let private_hit_mock = private_hit.clone();
    let private_mock = Mock::given(method("POST"))
        .and(path("/sync/attachment-backups/reserve"))
        .respond_with(move |_req: &WireRequest| {
            private_hit_mock.notify_one();
            ResponseTemplate::new(200).set_delay(Duration::from_secs(30))
        })
        .expect(1)
        .mount_as_scoped(&server)
        .await;

    let paths1 = TransferPaths::new(dir1.path().join("cache"), dir1.path().join("data"));
    let runner1 = AttachmentSyncRunner::with_paths(cloud1, vault1, paths1);
    let pass_task = tokio::spawn(async move { runner1.run_pass(&CancellationToken::new()).await });

    tokio::time::timeout(Duration::from_secs(5), private_hit.notified())
        .await
        .expect("private upload request should start");
    tokio::time::timeout(Duration::from_secs(5), runtime1.shutdown())
        .await
        .expect("runtime shutdown should not wait for 30s stalled reserve")
        .unwrap();
    let _ = pass_task.await.unwrap();
    drop(private_mock);

    let (reopened1, ready_re1) = RuntimeHandle::start(Profile { database: db1 }).unwrap();
    ready_re1.receive().await.unwrap();
    let phases: Vec<(String, i64, String)> = reopened1
        .read(CancellationToken::new(), move |services| async move {
            Ok(sqlx::query_as(
                "SELECT phase, attempt_count, next_attempt_at FROM attachment_transfer_jobs
                 ORDER BY attempt_count DESC, id",
            )
            .fetch_all(services.db.pool())
            .await
            .unwrap())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!(phases.len(), 2);
    assert_eq!(phases[0].0, "retry_wait");
    assert_eq!(phases[0].1, 1);
    assert!(!phases[0].2.is_empty());
    assert_eq!(phases[1].0, "queued");
    assert_eq!(phases[1].1, 0);
    reopened1.shutdown().await.unwrap();

    // Part 2: SharedAttachmentCacheRunner cancels a stalled storage download on runtime shutdown
    // and persists retryable `failed` state with an empty `claim_token`.
    let dir2 = tempfile::tempdir().unwrap();
    let db2 = dir2.path().join("shared-shutdown.sqlite");
    let (runtime2, ready2) = RuntimeHandle::start(Profile {
        database: db2.clone(),
    })
    .unwrap();
    ready2.receive().await.unwrap();
    let cloud2 = fixture_cloud(&runtime2, &server).await;

    let shared_att_id = Uuid::new_v4().to_string();
    let shared_sha = "c".repeat(64);
    {
        let att = shared_att_id.clone();
        let sha = shared_sha.clone();
        runtime2
            .submit(move |services| async move {
                sqlx::query(
                    "INSERT INTO shared_session_cache (
                       share_id, viewer_user_id, workspace_id, session_id, schema_version,
                       content_revision, title, body_json, attachments_json, capability,
                       manage_access, access_version, web_editable, published_at
                     ) VALUES (?, ?, ?, 'sess-shared', 1, 1, 'Shared', '{\"type\":\"doc\",\"content\":[]}', '[]',
                               'viewer', 0, 1, 0, '2026-01-01T00:00:00Z')",
                )
                .bind(SHARE_ID)
                .bind(ACCOUNT)
                .bind(ACCOUNT)
                .execute(services.db.pool())
                .await
                .unwrap();
                sqlx::query(
                    "INSERT INTO shared_session_attachment_cache (
                       viewer_user_id, share_id, attachment_id, filename, content_type,
                       size_bytes, sha256, availability, access_version
                     ) VALUES (?, ?, ?, 'recording.ogg', 'audio/ogg', 64, ?, 'pending', 1)",
                )
                .bind(ACCOUNT)
                .bind(SHARE_ID)
                .bind(&att)
                .bind(&sha)
                .execute(services.db.pool())
                .await
                .unwrap();
                Ok(())
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
    }

    let signed_path = format!(
        "/storage/v1/object/sign/shared-note-attachments/{ACCOUNT}/{SHARE_ID}/{shared_att_id}.sna1"
    );
    let signed_url = format!("{}{signed_path}?token=stalled-tok", server.uri());
    let grant_mock = Mock::given(method("POST"))
        .and(path(format!(
            "/shared-notes/access/{SHARE_ID}/attachments/{shared_att_id}/download"
        )))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": shared_att_id,
            "filename": "recording.ogg",
            "contentType": "audio/ogg",
            "sizeBytes": 64,
            "sha256": shared_sha,
            "signedUrl": signed_url,
            "expiresAt": "2099-01-01T00:00:00Z"
        })))
        .expect(1)
        .mount_as_scoped(&server)
        .await;

    let storage_hit = Arc::new(tokio::sync::Notify::new());
    let storage_hit_mock = storage_hit.clone();
    let storage_mock = Mock::given(method("GET"))
        .and(path(signed_path))
        .respond_with(move |_req: &WireRequest| {
            storage_hit_mock.notify_one();
            ResponseTemplate::new(200)
                .set_delay(Duration::from_secs(30))
                .set_body_bytes(vec![0_u8; 64])
        })
        .expect(1)
        .mount_as_scoped(&server)
        .await;

    let paths2 = TransferPaths::new(dir2.path().join("cache"), dir2.path().join("data"));
    let runner2 = SharedAttachmentCacheRunner::with_paths(cloud2, paths2);
    let shared_task =
        tokio::spawn(async move { runner2.run_pass(&CancellationToken::new()).await });

    tokio::time::timeout(Duration::from_secs(5), storage_hit.notified())
        .await
        .expect("shared storage download should start");
    tokio::time::timeout(Duration::from_secs(5), runtime2.shutdown())
        .await
        .expect("runtime shutdown should cancel stalled shared storage download")
        .unwrap();
    let _ = shared_task.await.unwrap();
    drop(grant_mock);
    drop(storage_mock);

    let (reopened2, ready_re2) = RuntimeHandle::start(Profile { database: db2 }).unwrap();
    ready_re2.receive().await.unwrap();
    let shared_state: (String, String, String) = reopened2
        .read(CancellationToken::new(), move |services| async move {
            Ok(sqlx::query_as(
                "SELECT availability, claim_token, next_attempt_at
                 FROM shared_session_attachment_cache
                 WHERE viewer_user_id = ? AND share_id = ? AND attachment_id = ?",
            )
            .bind(ACCOUNT)
            .bind(SHARE_ID)
            .bind(&shared_att_id)
            .fetch_one(services.db.pool())
            .await
            .unwrap())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!(shared_state.0, "failed");
    assert!(shared_state.1.is_empty());
    assert!(!shared_state.2.is_empty());
    reopened2.shutdown().await.unwrap();
}

#[tokio::test]
async fn unchanged_manifest_refresh_preserves_inflight_download_claim_and_allows_completion() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: dir.path().join("preserve-claim.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let cloud = fixture_cloud(&runtime, &server).await;
    let paths = TransferPaths::new(dir.path().join("cache"), dir.path().join("data"));

    let kept_id = Uuid::new_v4().to_string();
    let removed_id = Uuid::new_v4().to_string();
    let bytes = b"slow-download-shared-attachment-payload".to_vec();
    let sha = sha256_hex(&bytes);
    let kept = SharedNoteAttachment {
        id: kept_id.clone(),
        filename: "recording.ogg".into(),
        content_type: "audio/ogg".into(),
        size_bytes: bytes.len() as u64,
        sha256: sha.clone(),
    };

    // Seed an active downloading row and a second row that will be removed by the refresh.
    {
        let kept_id = kept_id.clone();
        let removed_id = removed_id.clone();
        let sha = sha.clone();
        let len = bytes.len() as i64;
        runtime
            .submit(move |services| async move {
                sqlx::query(
                    "INSERT INTO shared_session_cache (
                       share_id, viewer_user_id, workspace_id, session_id, schema_version,
                       content_revision, title, body_json, attachments_json, capability,
                       manage_access, access_version, web_editable, published_at
                     ) VALUES (?, ?, ?, 'sess-1', 1, 1, 'Slow', '{\"type\":\"doc\",\"content\":[]}', '[]',
                               'viewer', 0, 2, 0, '2026-01-01T00:00:00Z')",
                )
                .bind(SHARE_ID)
                .bind(ACCOUNT)
                .bind(ACCOUNT)
                .execute(services.db.pool())
                .await
                .unwrap();
                sqlx::query(
                    "INSERT INTO shared_session_attachment_cache (
                       viewer_user_id, share_id, attachment_id, filename, content_type,
                       size_bytes, sha256, availability, access_version, claim_token,
                       cache_generation, attempt_count, next_attempt_at
                     ) VALUES (?, ?, ?, 'recording.ogg', 'audio/ogg', ?, ?, 'downloading', 2,
                               'active-claim', 4, 2, '2099-01-01T00:00:00.000Z')",
                )
                .bind(ACCOUNT)
                .bind(SHARE_ID)
                .bind(&kept_id)
                .bind(len)
                .bind(&sha)
                .execute(services.db.pool())
                .await
                .unwrap();
                sqlx::query(
                    "INSERT INTO shared_session_attachment_cache (
                       viewer_user_id, share_id, attachment_id, filename, content_type,
                       size_bytes, sha256, availability, access_version, claim_token
                     ) VALUES (?, ?, ?, 'removed.pdf', 'application/pdf', 12, ?, 'downloading', 2,
                               'removed-claim')",
                )
                .bind(ACCOUNT)
                .bind(SHARE_ID)
                .bind(&removed_id)
                .bind("e".repeat(64))
                .execute(services.db.pool())
                .await
                .unwrap();
                Ok(())
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
    }

    // Reconcile unchanged `kept` while dropping `removed`: `kept` must keep its claim/retry state.
    {
        let kept = kept.clone();
        runtime
            .submit(move |services| async move {
                let mut tx = services
                    .db
                    .pool()
                    .begin_with("BEGIN IMMEDIATE")
                    .await
                    .unwrap();
                reconcile_attachment_cache_tx(&mut tx, ACCOUNT, SHARE_ID, 2, &[kept])
                    .await
                    .unwrap();
                tx.commit().await.unwrap();
                Ok(())
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
    }

    let (kept_row, removed_row) = {
        let kept_id = kept_id.clone();
        let removed_id = removed_id.clone();
        runtime
            .read(CancellationToken::new(), move |services| async move {
                let kept_row: (String, String, i64, i64, String) = sqlx::query_as(
                    "SELECT availability, claim_token, cache_generation, attempt_count, next_attempt_at
                     FROM shared_session_attachment_cache
                     WHERE viewer_user_id = ? AND share_id = ? AND attachment_id = ?",
                )
                .bind(ACCOUNT)
                .bind(SHARE_ID)
                .bind(&kept_id)
                .fetch_one(services.db.pool())
                .await
                .unwrap();
                let removed_row: (String, String) = sqlx::query_as(
                    "SELECT availability, claim_token
                     FROM shared_session_attachment_cache
                     WHERE viewer_user_id = ? AND share_id = ? AND attachment_id = ?",
                )
                .bind(ACCOUNT)
                .bind(SHARE_ID)
                .bind(&removed_id)
                .fetch_one(services.db.pool())
                .await
                .unwrap();
                Ok((kept_row, removed_row))
            })
            .unwrap()
            .receive()
            .await
            .unwrap()
    };
    assert_eq!(kept_row.0, "downloading");
    assert_eq!(kept_row.1, "active-claim");
    assert_eq!(kept_row.2, 4);
    assert_eq!(kept_row.3, 2);
    assert_eq!(kept_row.4, "2099-01-01T00:00:00.000Z");
    assert_eq!(removed_row.0, "delete_pending");
    assert!(removed_row.1.is_empty());

    // End-to-end: while a real SharedAttachmentCacheRunner download is in-flight, an unchanged
    // reconcile_shared_with_paths runs concurrently and the download still completes to `present`.
    {
        let kept_id = kept_id.clone();
        let removed_id = removed_id.clone();
        runtime
            .submit(move |services| async move {
                sqlx::query("DELETE FROM shared_session_attachment_cache WHERE attachment_id = ?")
                    .bind(&removed_id)
                    .execute(services.db.pool())
                    .await
                    .unwrap();
                sqlx::query(
                    "UPDATE shared_session_attachment_cache
                     SET availability = 'pending', claim_token = '', attempt_count = 0,
                         next_attempt_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
                     WHERE attachment_id = ?",
                )
                .bind(&kept_id)
                .execute(services.db.pool())
                .await
                .unwrap();
                Ok(())
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
    }

    let signed_path = format!(
        "/storage/v1/object/sign/shared-note-attachments/{ACCOUNT}/{SHARE_ID}/{kept_id}.sna1"
    );
    let signed_url = format!("{}{signed_path}?token=inflight-tok", server.uri());
    Mock::given(method("POST"))
        .and(path(format!(
            "/shared-notes/access/{SHARE_ID}/attachments/{kept_id}/download"
        )))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": kept_id,
            "filename": "recording.ogg",
            "contentType": "audio/ogg",
            "sizeBytes": bytes.len(),
            "sha256": sha,
            "signedUrl": signed_url,
            "expiresAt": "2099-01-01T00:00:00Z"
        })))
        .expect(1)
        .mount(&server)
        .await;

    let download_started = Arc::new(tokio::sync::Notify::new());
    let download_started_mock = download_started.clone();
    let dl_bytes = bytes.clone();
    Mock::given(method("GET"))
        .and(path(signed_path))
        .respond_with(move |_req: &WireRequest| {
            download_started_mock.notify_one();
            ResponseTemplate::new(200)
                .set_delay(Duration::from_millis(250))
                .set_body_bytes(dl_bytes.clone())
        })
        .expect(1)
        .mount(&server)
        .await;

    Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/list_my_session_share_snapshot_page_v2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
            "share_id": SHARE_ID,
            "workspace_id": ACCOUNT,
            "session_id": "sess-1",
            "schema_version": 1,
            "content_revision": 1,
            "title": "Slow",
            "body_json": { "type": "doc", "content": [] },
            "attachments_json": [{
                "id": kept_id,
                "filename": "recording.ogg",
                "contentType": "audio/ogg",
                "sizeBytes": bytes.len(),
                "sha256": sha
            }],
            "capability": "viewer",
            "manage_access": false,
            "access_version": 2,
            "web_editable": false,
            "published_at": "2026-01-01T00:00:00Z"
        }])))
        .expect(1)
        .mount(&server)
        .await;

    let runner = SharedAttachmentCacheRunner::with_paths(cloud.clone(), paths.clone());
    let runner_task = tokio::spawn({
        let runner = runner.clone();
        async move { runner.run_pass(&CancellationToken::new()).await }
    });
    tokio::time::timeout(Duration::from_secs(5), download_started.notified())
        .await
        .unwrap();
    cloud
        .reconcile_shared_with_paths(paths.clone(), CancellationToken::new())
        .await
        .unwrap();
    let report = runner_task.await.unwrap().unwrap();
    assert_eq!(report.processed, 1);
    assert_eq!(report.updated, 1);

    let resolver = SharedAttachmentResolver::with_paths(cloud, paths);
    let resolved = resolver
        .resolve_durable(ACCOUNT, SHARE_ID, &kept_id)
        .await
        .unwrap()
        .expect("in-flight download must complete cleanly across unchanged refresh");
    assert_eq!(std::fs::read(&resolved.path).unwrap(), bytes);

    // Changing access_version resets the entry to `pending` and bumps `cache_generation`.
    {
        let kept = kept.clone();
        runtime
            .submit(move |services| async move {
                let mut tx = services
                    .db
                    .pool()
                    .begin_with("BEGIN IMMEDIATE")
                    .await
                    .unwrap();
                reconcile_attachment_cache_tx(&mut tx, ACCOUNT, SHARE_ID, 3, &[kept])
                    .await
                    .unwrap();
                tx.commit().await.unwrap();
                Ok(())
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
    }
    let changed: (String, i64, i64) = runtime
        .read(CancellationToken::new(), move |services| async move {
            Ok(sqlx::query_as(
                "SELECT availability, cache_generation, access_version
                 FROM shared_session_attachment_cache
                 WHERE viewer_user_id = ? AND share_id = ? AND attachment_id = ?",
            )
            .bind(ACCOUNT)
            .bind(SHARE_ID)
            .bind(&kept_id)
            .fetch_one(services.db.pool())
            .await
            .unwrap())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!(changed.0, "pending");
    assert_eq!(changed.1, 6);
    assert_eq!(changed.2, 3);

    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn toggle_replays_pending_mutation_and_suppresses_stale_attachment_reconciliation() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: dir.path().join("pending-replay.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let cloud = fixture_cloud(&runtime, &server).await;
    let paths = TransferPaths::new(dir.path().join("cache"), dir.path().join("data"));

    let session = seed_session_with_workspace(&runtime, "Pending Replay").await;
    let vault = dir.path().join("vault");
    let audio_bytes = b"OggS replay test recording".to_vec();
    let audio_sha = sha256_hex(&audio_bytes);
    let session_dir = FsSyncCore::new(vault)
        .resolve_session_dir(session.0.as_ref())
        .unwrap();
    std::fs::create_dir_all(&session_dir).unwrap();
    std::fs::write(session_dir.join("audio.ogg"), &audio_bytes).unwrap();
    let local_audio_id = Uuid::new_v4().to_string();
    let shared_audio_id = Uuid::new_v4().to_string();
    let original_mutation_id = Uuid::new_v4().to_string();
    let summary_doc = json!({
        "type": "doc",
        "content": [{ "type": "paragraph", "content": [{ "type": "text", "text": "Summary" }] }]
    });

    // Seed summary, local audio, and a journal entry with a pending mutation from a dropped HTTP reply.
    {
        let sess = session.clone();
        let local_id = local_audio_id.clone();
        let shared_id = shared_audio_id.clone();
        let mut_id = original_mutation_id.clone();
        let sha = audio_sha.clone();
        let len = audio_bytes.len() as i64;
        let doc = summary_doc.clone();
        runtime
            .submit(move |services| async move {
                let meeting_at: String = sqlx::query_scalar(
                    "SELECT CASE WHEN datetime(started_at) IS NOT NULL THEN started_at ELSE created_at END
                     FROM sessions WHERE id = ?",
                )
                .bind(sess.0.as_ref())
                .fetch_one(services.db.pool())
                .await
                .unwrap();
                sqlx::query(
                    "INSERT INTO session_documents (id, session_id, workspace_id, kind, body)
                     VALUES (?, ?, ?, 'summary', ?)",
                )
                .bind(Uuid::new_v4().to_string())
                .bind(sess.0.as_ref())
                .bind(ACCOUNT)
                .bind(doc.to_string())
                .execute(services.db.pool())
                .await
                .unwrap();
                sqlx::query(
                    "INSERT INTO session_attachments (
                       id, workspace_id, session_id, filename, relative_path, content_type,
                       size_bytes, sha256, storage_kind, cloud_object_key, cloud_sync_enabled,
                       source_type, source_id
                     ) VALUES (?, ?, ?, 'audio.ogg', 'audio.ogg', 'audio/ogg',
                               ?, ?, 'local_file', '', 0, 'session_audio', 'primary')",
                )
                .bind(&local_id)
                .bind(ACCOUNT)
                .bind(sess.0.as_ref())
                .bind(len)
                .bind(&sha)
                .execute(services.db.pool())
                .await
                .unwrap();
                sqlx::query(
                    "INSERT INTO attachment_local_state (attachment_id, session_id, relative_path, availability)
                     VALUES (?, ?, 'audio.ogg', 'present')",
                )
                .bind(&local_id)
                .bind(sess.0.as_ref())
                .execute(services.db.pool())
                .await
                .unwrap();
                let journal = json!({
                    "share_id": SHARE_ID,
                    "workspace_id": ACCOUNT,
                    "revision": 1,
                    "pending": {
                        "baseRevision": 1,
                        "mutationId": mut_id,
                        "title": "Pending Replay",
                        "body": doc,
                        "attachmentIds": [shared_id],
                        "participants": [],
                        "meetingAt": meeting_at,
                    },
                    "conflict": null,
                    "attachments": [],
                    "source": null
                });
                sqlx::query("INSERT INTO app_settings (id, value_json) VALUES (?, ?)")
                    .bind(format!("gpui.share.{ACCOUNT}.{}", sess.0.as_ref()))
                    .bind(journal.to_string())
                    .execute(services.db.pool())
                    .await
                    .unwrap();
                Ok(())
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
    }

    let captured_mutation_ids = Arc::new(Mutex::new(Vec::<String>::new()));
    {
        let captured = captured_mutation_ids.clone();
        let shared_id = shared_audio_id.clone();
        let sha = audio_sha.clone();
        let len = audio_bytes.len();
        let doc = summary_doc.clone();
        Mock::given(method("PUT"))
            .and(path(format!("/sync/shares/{SHARE_ID}/snapshot")))
            .respond_with(move |req: &WireRequest| {
                let body: Value = serde_json::from_slice(&req.body).unwrap();
                captured
                    .lock()
                    .unwrap()
                    .push(body["mutationId"].as_str().unwrap().to_owned());
                assert_eq!(body["baseRevision"], 1);
                ResponseTemplate::new(200).set_body_json(json!({
                    "shareId": SHARE_ID,
                    "schemaVersion": 1,
                    "contentRevision": 2,
                    "accessVersion": 1,
                    "publishedAt": "2026-01-03T00:00:00Z",
                    "title": "Pending Replay",
                    "body": doc,
                    "attachments": [{
                        "id": shared_id,
                        "filename": "audio.ogg",
                        "contentType": "audio/ogg",
                        "sizeBytes": len,
                        "sha256": sha
                    }],
                    "webEditable": false
                }))
            })
            .expect(1)
            .mount(&server)
            .await;
    }

    let scope = Scope {
        account_id: Some(ACCOUNT.into()),
        session_id: Some(session.clone()),
        ..Scope::default()
    };
    let published = cloud
        .toggle_shared_attachment_with_paths(
            scope,
            local_audio_id,
            true,
            paths,
            test_tus_config(),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(published.len(), 1);
    assert_eq!(published[0].id, shared_audio_id);
    assert_eq!(
        *captured_mutation_ids.lock().unwrap(),
        vec![original_mutation_id]
    );

    // Part B: Stale-revision receipt persistence must reject revision 2 when cache is already at
    // revision 3 without attachments, and must NOT re-insert the stale attachment into cache.
    let stale_att = SharedNoteAttachment {
        id: Uuid::new_v4().to_string(),
        filename: "stale.ogg".into(),
        content_type: "audio/ogg".into(),
        size_bytes: 16,
        sha256: "f".repeat(64),
    };
    {
        let sess = session.clone();
        let stale_att_clone = stale_att.clone();
        let doc = summary_doc.clone();
        runtime
            .submit(move |services| async move {
                let pool = services.db.pool();
                sqlx::query(
                    "UPDATE shared_session_cache
                     SET content_revision = 3, attachments_json = '[]'
                     WHERE viewer_user_id = ? AND share_id = ?",
                )
                .bind(ACCOUNT)
                .bind(SHARE_ID)
                .execute(pool)
                .await
                .unwrap();
                sqlx::query(
                    "DELETE FROM shared_session_attachment_cache
                     WHERE viewer_user_id = ? AND share_id = ?",
                )
                .bind(ACCOUNT)
                .bind(SHARE_ID)
                .execute(pool)
                .await
                .unwrap();

                let stale_snapshot = json!({
                    "shareId": SHARE_ID,
                    "schemaVersion": 1,
                    "contentRevision": 2,
                    "accessVersion": 1,
                    "publishedAt": "2026-01-03T00:00:00Z",
                    "title": "Stale",
                    "body": doc,
                    "attachments": [stale_att_clone],
                    "webEditable": false
                });
                assert!(
                    persist_published_snapshot_with_attachments(
                        pool,
                        ACCOUNT,
                        &sess,
                        ACCOUNT,
                        &stale_snapshot,
                        &[stale_att_clone],
                    )
                    .await
                    .is_err()
                );

                let (rev, att_count): (i64, i64) = (
                    sqlx::query_scalar(
                        "SELECT content_revision FROM shared_session_cache
                         WHERE viewer_user_id = ? AND share_id = ?",
                    )
                    .bind(ACCOUNT)
                    .bind(SHARE_ID)
                    .fetch_one(pool)
                    .await
                    .unwrap(),
                    sqlx::query_scalar(
                        "SELECT COUNT(*) FROM shared_session_attachment_cache
                         WHERE viewer_user_id = ? AND share_id = ?",
                    )
                    .bind(ACCOUNT)
                    .bind(SHARE_ID)
                    .fetch_one(pool)
                    .await
                    .unwrap(),
                );
                assert_eq!(rev, 3);
                assert_eq!(att_count, 0);
                Ok(())
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
    }

    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn owner_can_unshare_published_audio_after_local_deletion_keeping_other_attachments_and_ignoring_mp3_uploads()
 {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: dir.path().join("unshare-deleted.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let cloud = fixture_cloud(&runtime, &server).await;
    let paths = TransferPaths::new(dir.path().join("cache"), dir.path().join("data"));

    // Part A: A deleted local MP3 note upload (audio/mpeg) without a meeting recording must NOT
    // appear as "Share audio".
    let mp3_session = seed_session_with_workspace(&runtime, "MP3 Only").await;
    let published_mp3 = SharedNoteAttachment {
        id: Uuid::new_v4().to_string(),
        filename: "clip.mp3".into(),
        content_type: "audio/mpeg".into(),
        size_bytes: 1024,
        sha256: "e".repeat(64),
    };
    {
        let sess = mp3_session.clone();
        let mp3_sha = published_mp3.sha256.clone();
        runtime
            .submit(move |services| async move {
                sqlx::query(
                    "INSERT INTO session_attachments (
                       id, workspace_id, session_id, filename, relative_path, content_type,
                       size_bytes, sha256, storage_kind, cloud_object_key, cloud_sync_enabled,
                       source_type, source_id, deleted_at
                     ) VALUES (?, ?, ?, 'clip.mp3', 'attachments/clip.mp3', 'audio/mpeg',
                               1024, ?, 'local_file', '', 1, 'note_upload', 'clip.mp3',
                               '2026-01-03T00:00:00Z')",
                )
                .bind(Uuid::new_v4().to_string())
                .bind(ACCOUNT)
                .bind(sess.0.as_ref())
                .bind(&mp3_sha)
                .execute(services.db.pool())
                .await
                .unwrap();
                Ok(())
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
    }
    let mp3_published_audio_id = runtime
        .read(CancellationToken::new(), {
            let sess = mp3_session.clone();
            let shared = vec![published_mp3.clone()];
            move |services| async move {
                Ok(load_published_session_audio_id(
                    services.db.pool(),
                    Some(ACCOUNT),
                    sess.0.as_ref(),
                    &[],
                    &shared,
                )
                .await
                .unwrap())
            }
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!(mp3_published_audio_id, None);
    assert!(share_audio_item(&[], &[published_mp3], mp3_published_audio_id.as_deref()).is_none());

    // Part B: A tombstoned local recording alongside a published PDF whose local row was deleted
    // remains unshareable by its recording-specific published ID while keeping the PDF published.
    let session = seed_session_with_workspace(&runtime, "Deleted Audio").await;
    let published_audio_id = Uuid::new_v4().to_string();
    let published_pdf_id = Uuid::new_v4().to_string();
    let summary_doc = json!({
        "type": "doc",
        "content": [{ "type": "paragraph", "content": [{ "type": "text", "text": "Summary" }] }]
    });
    let published_audio = SharedNoteAttachment {
        id: published_audio_id.clone(),
        filename: "audio.ogg".into(),
        content_type: "audio/ogg".into(),
        size_bytes: 512,
        sha256: "b".repeat(64),
    };
    let published_pdf = SharedNoteAttachment {
        id: published_pdf_id.clone(),
        filename: "deck.pdf".into(),
        content_type: "application/pdf".into(),
        size_bytes: 2048,
        sha256: "f".repeat(64),
    };

    // Seed summary, a tombstoned local audio row, and a publication containing both audio and PDF
    // (with no local PDF row remaining).
    {
        let sess = session.clone();
        let doc = summary_doc.clone();
        let pub_audio = published_audio.clone();
        let pub_pdf = published_pdf.clone();
        runtime
            .submit(move |services| async move {
                sqlx::query(
                    "INSERT INTO session_documents (id, session_id, workspace_id, kind, body)
                     VALUES (?, ?, ?, 'summary', ?)",
                )
                .bind(Uuid::new_v4().to_string())
                .bind(sess.0.as_ref())
                .bind(ACCOUNT)
                .bind(doc.to_string())
                .execute(services.db.pool())
                .await
                .unwrap();
                sqlx::query(
                    "INSERT INTO session_attachments (
                       id, workspace_id, session_id, filename, relative_path, content_type,
                       size_bytes, sha256, storage_kind, cloud_object_key, cloud_sync_enabled,
                       source_type, source_id, deleted_at
                     ) VALUES (?, ?, ?, 'audio.ogg', 'audio.ogg', 'audio/ogg',
                               512, ?, 'local_file', '', 0, 'session_audio', 'primary',
                               '2026-01-03T00:00:00Z')",
                )
                .bind(Uuid::new_v4().to_string())
                .bind(ACCOUNT)
                .bind(sess.0.as_ref())
                .bind(&pub_audio.sha256)
                .execute(services.db.pool())
                .await
                .unwrap();
                let journal = json!({
                    "share_id": SHARE_ID,
                    "workspace_id": ACCOUNT,
                    "revision": 1,
                    "pending": null,
                    "conflict": null,
                    "attachments": [pub_audio, pub_pdf],
                    "source": null
                });
                sqlx::query("INSERT INTO app_settings (id, value_json) VALUES (?, ?)")
                    .bind(format!("gpui.share.{ACCOUNT}.{}", sess.0.as_ref()))
                    .bind(journal.to_string())
                    .execute(services.db.pool())
                    .await
                    .unwrap();
                Ok(())
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
    }

    let locals = runtime
        .read(CancellationToken::new(), {
            let sess = session.clone();
            move |services| async move {
                Ok(
                    load_session_share_attachments(services.db.pool(), sess.0.as_ref())
                        .await
                        .unwrap(),
                )
            }
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert!(locals.is_empty());

    let published_both = vec![published_audio.clone(), published_pdf.clone()];
    let resolved_audio_id = runtime
        .read(CancellationToken::new(), {
            let sess = session.clone();
            let locals = locals.clone();
            let shared = published_both.clone();
            move |services| async move {
                Ok(load_published_session_audio_id(
                    services.db.pool(),
                    Some(ACCOUNT),
                    sess.0.as_ref(),
                    &locals,
                    &shared,
                )
                .await
                .unwrap())
            }
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!(
        resolved_audio_id.as_deref(),
        Some(published_audio_id.as_str())
    );

    let item = share_audio_item(&locals, &published_both, resolved_audio_id.as_deref()).unwrap();
    assert_eq!(item.id.as_ref(), published_audio_id);
    assert!(item.included);
    assert!(!item.available);

    let scope = Scope {
        account_id: Some(ACCOUNT.into()),
        session_id: Some(session.clone()),
        ..Scope::default()
    };

    // Re-enabling without a local file must fail.
    assert!(
        cloud
            .toggle_shared_attachment_with_paths(
                scope.clone(),
                published_audio_id.clone(),
                true,
                paths.clone(),
                test_tus_config(),
                CancellationToken::new(),
            )
            .await
            .is_err()
    );

    // Turning Share audio OFF removes only the recording while preserving the unrelated deleted-row PDF.
    let expected_pdf_id = published_pdf_id.clone();
    let expected_pdf = published_pdf.clone();
    Mock::given(method("PUT"))
        .and(path(format!("/sync/shares/{SHARE_ID}/snapshot")))
        .respond_with(move |req: &WireRequest| {
            let body: Value = serde_json::from_slice(&req.body).unwrap();
            assert_eq!(body["attachmentIds"], json!([expected_pdf_id]));
            ResponseTemplate::new(200).set_body_json(json!({
                "shareId": SHARE_ID,
                "schemaVersion": 1,
                "contentRevision": 2,
                "accessVersion": 1,
                "publishedAt": "2026-01-03T00:05:00Z",
                "title": "Deleted Audio",
                "body": summary_doc,
                "attachments": [expected_pdf],
                "webEditable": false
            }))
        })
        .expect(1)
        .mount(&server)
        .await;

    let remaining = cloud
        .toggle_shared_attachment_with_paths(
            scope,
            published_audio_id,
            false,
            paths,
            test_tus_config(),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(remaining, vec![published_pdf]);

    let after_unshare_audio_id = runtime
        .read(CancellationToken::new(), {
            let sess = session.clone();
            let locals = locals.clone();
            let shared = remaining.clone();
            move |services| async move {
                Ok(load_published_session_audio_id(
                    services.db.pool(),
                    Some(ACCOUNT),
                    sess.0.as_ref(),
                    &locals,
                    &shared,
                )
                .await
                .unwrap())
            }
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!(after_unshare_audio_id, None);
    assert!(share_audio_item(&locals, &remaining, after_unshare_audio_id.as_deref()).is_none());

    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn conflict_resolution_clears_reviewed_web_edit_base_and_evicts_orphaned_deleted_share_files()
{
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: dir.path().join("conflict-and-orphan.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let cloud = fixture_cloud(&runtime, &server).await;
    let paths = TransferPaths::new(dir.path().join("cache"), dir.path().join("data"));

    let session = seed_session_with_workspace(&runtime, "Conflict Note").await;
    let local_doc = json!({
        "type": "doc",
        "content": [{ "type": "paragraph", "content": [{ "type": "text", "text": "Desktop version" }] }]
    });
    let web_doc = json!({
        "type": "doc",
        "content": [{ "type": "paragraph", "content": [{ "type": "text", "text": "Web edit" }] }]
    });
    let remote_conflict = json!({
        "shareId": SHARE_ID,
        "schemaVersion": 1,
        "contentRevision": 3,
        "accessVersion": 1,
        "publishedAt": "2026-01-03T00:00:00Z",
        "title": "Web Title",
        "body": web_doc,
        "attachments": [],
        "webEditable": true
    });

    // Seed summary, cached share with web_edit_base at revision 3, and matching conflict journal.
    {
        let sess = session.clone();
        let local_doc = local_doc.clone();
        let web_doc = web_doc.clone();
        let remote_conflict = remote_conflict.clone();
        runtime
            .submit(move |services| async move {
                sqlx::query(
                    "INSERT INTO session_documents (id, session_id, workspace_id, kind, body)
                     VALUES (?, ?, ?, 'summary', ?)",
                )
                .bind(Uuid::new_v4().to_string())
                .bind(sess.0.as_ref())
                .bind(ACCOUNT)
                .bind(local_doc.to_string())
                .execute(services.db.pool())
                .await
                .unwrap();
                sqlx::query(
                    "INSERT INTO shared_session_cache (
                       share_id, viewer_user_id, workspace_id, session_id, schema_version,
                       content_revision, title, body_json, attachments_json, capability,
                       manage_access, access_version, web_editable,
                       web_edit_base_content_revision, web_edit_base_title, web_edit_base_body_json,
                       published_at
                     ) VALUES (?, ?, ?, ?, 1, 3, 'Web Title', ?, '[]', 'editor', 1, 1, 1,
                               2, 'Base Title', ?, '2026-01-03T00:00:00Z')",
                )
                .bind(SHARE_ID)
                .bind(ACCOUNT)
                .bind(ACCOUNT)
                .bind(sess.0.as_ref())
                .bind(web_doc.to_string())
                .bind(local_doc.to_string())
                .execute(services.db.pool())
                .await
                .unwrap();
                let journal = json!({
                    "share_id": SHARE_ID,
                    "workspace_id": ACCOUNT,
                    "revision": 2,
                    "pending": null,
                    "conflict": remote_conflict,
                    "attachments": [],
                    "source": null
                });
                sqlx::query("INSERT INTO app_settings (id, value_json) VALUES (?, ?)")
                    .bind(format!("gpui.share.{ACCOUNT}.{}", sess.0.as_ref()))
                    .bind(journal.to_string())
                    .execute(services.db.pool())
                    .await
                    .unwrap();
                Ok(())
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
    }

    // Guarded write must refuse if asked to resolve a different/older revision than cached web edit.
    {
        let sess = session.clone();
        let older = json!({
            "shareId": SHARE_ID,
            "schemaVersion": 1,
            "contentRevision": 2,
            "accessVersion": 1,
            "publishedAt": "2026-01-02T00:00:00Z",
            "title": "Older",
            "body": local_doc,
            "attachments": [],
            "webEditable": true
        });
        runtime
            .submit(move |services| async move {
                assert!(
                    persist_reviewed_snapshot(
                        services.db.pool(),
                        ACCOUNT,
                        &sess,
                        ACCOUNT,
                        &older,
                        2,
                    )
                    .await
                    .is_err()
                );
                Ok(())
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
    }

    // "Keep Desktop" (PublishLocal) at the reviewed revision 3 clears web_edit_base and publishes rev 4.
    let publish_mock = Mock::given(method("PUT"))
        .and(path(format!("/sync/shares/{SHARE_ID}/snapshot")))
        .respond_with(move |req: &WireRequest| {
            let body: Value = serde_json::from_slice(&req.body).unwrap();
            assert_eq!(body["baseRevision"], 3);
            ResponseTemplate::new(200).set_body_json(json!({
                "shareId": SHARE_ID,
                "schemaVersion": 1,
                "contentRevision": 4,
                "accessVersion": 1,
                "publishedAt": "2026-01-03T00:02:00Z",
                "title": "Conflict Note",
                "body": local_doc,
                "attachments": [],
                "webEditable": true
            }))
        })
        .expect(1)
        .mount_as_scoped(&server)
        .await;

    let scope = Scope {
        account_id: Some(ACCOUNT.into()),
        session_id: Some(session),
        ..Scope::default()
    };
    cloud
        .resolve_conflict(scope, 3, ConflictDecision::PublishLocal)
        .await
        .unwrap();
    drop(publish_mock);

    let (rev, web_base): (i64, Option<i64>) = runtime
        .read(CancellationToken::new(), move |services| async move {
            Ok(sqlx::query_as(
                "SELECT content_revision, web_edit_base_content_revision
                 FROM shared_session_cache WHERE viewer_user_id = ? AND share_id = ?",
            )
            .bind(ACCOUNT)
            .bind(SHARE_ID)
            .fetch_one(services.db.pool())
            .await
            .unwrap())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!(rev, 4);
    assert_eq!(web_base, None);

    // Part B: Orphaned attachment cache entry whose shared_session_cache row was already deleted
    // (simulating DeleteShare) gets marked delete_pending by reconcile and removed by runner.
    let orphan_share = Uuid::new_v4().to_string();
    let orphan_att = Uuid::new_v4().to_string();
    let scope_dir = paths.shared_scope_path(ACCOUNT).unwrap();
    std::fs::create_dir_all(&scope_dir).unwrap();
    let cache_id = anlg_attachment_sync_core::shared_cache_id(ACCOUNT, &orphan_att);
    let cached_file = scope_dir.join(format!("{cache_id}.bin"));
    std::fs::write(&cached_file, b"orphaned-bytes").unwrap();
    {
        let orphan_share = orphan_share.clone();
        let orphan_att = orphan_att.clone();
        let cache_id = cache_id.clone();
        runtime
            .submit(move |services| async move {
                sqlx::query(
                    "INSERT INTO shared_session_attachment_cache (
                       viewer_user_id, share_id, attachment_id, filename, content_type,
                       size_bytes, sha256, cache_id, availability, access_version
                     ) VALUES (?, ?, ?, 'orphan.ogg', 'audio/ogg', 14, ?, ?, 'present', 1)",
                )
                .bind(ACCOUNT)
                .bind(&orphan_share)
                .bind(&orphan_att)
                .bind("a".repeat(64))
                .bind(&cache_id)
                .execute(services.db.pool())
                .await
                .unwrap();
                Ok(())
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
    }

    let list_mock = Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/list_my_session_share_snapshot_page_v2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    cloud
        .reconcile_shared_with_paths(paths.clone(), CancellationToken::new())
        .await
        .unwrap();
    drop(list_mock);

    let runner = SharedAttachmentCacheRunner::with_paths(cloud, paths);
    let report = runner.run_pass(&CancellationToken::new()).await.unwrap();
    assert_eq!(report.processed, 1);
    assert_eq!(report.updated, 1);
    assert!(!cached_file.exists());
    let remaining: i64 = runtime
        .read(CancellationToken::new(), move |services| async move {
            Ok(sqlx::query_scalar(
                "SELECT COUNT(*) FROM shared_session_attachment_cache
                 WHERE viewer_user_id = ? AND share_id = ? AND attachment_id = ?",
            )
            .bind(ACCOUNT)
            .bind(&orphan_share)
            .bind(&orphan_att)
            .fetch_one(services.db.pool())
            .await
            .unwrap())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!(remaining, 0);

    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn download_restore_refuses_to_overwrite_path_occupied_by_another_live_attachment() {
    let server = MockServer::start().await;
    let recovery_key = RecoveryKey::generate().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: dir.path().join("restore-collision.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let cloud = fixture_cloud(&runtime, &server).await;
    cloud
        .set_test_workspace_key(ACCOUNT, &recovery_key)
        .unwrap();

    let session = seed_session_with_workspace(&runtime, "Collision").await;
    let vault = dir.path().join("vault");
    let local_bytes = b"device-a-original-diagram-bytes".to_vec();
    let remote_bytes = b"device-b-conflicting-diagram-bytes-longer".to_vec();
    let saved = FsSyncCore::new(vault.clone())
        .attachment_save(session.0.as_ref(), &local_bytes, "diagram.bin")
        .unwrap();
    let relative = format!("attachments/{}", saved.attachment_id);
    let local_path = std::path::PathBuf::from(&saved.path);

    let local_id = Uuid::new_v4().to_string();
    let remote_id = Uuid::new_v4().to_string();
    let object_key = format!("{ACCOUNT}/{}.anb1", Uuid::new_v4());
    {
        let sess = session.clone();
        let local_id = local_id.clone();
        let remote_id = remote_id.clone();
        let relative = relative.clone();
        let local_sha = sha256_hex(&local_bytes);
        let remote_sha = sha256_hex(&remote_bytes);
        let local_len = local_bytes.len() as i64;
        let remote_len = remote_bytes.len() as i64;
        runtime
            .submit(move |services| async move {
                sqlx::query(
                    "INSERT INTO session_attachments (
                       id, workspace_id, session_id, filename, relative_path, content_type,
                       size_bytes, sha256, storage_kind, cloud_object_key, cloud_sync_enabled,
                       source_type, source_id
                     ) VALUES (?, ?, ?, 'diagram.bin', ?, 'application/octet-stream',
                               ?, ?, 'local_file', '', 0, 'note_upload', 'diagram.bin')",
                )
                .bind(&local_id)
                .bind(ACCOUNT)
                .bind(sess.0.as_ref())
                .bind(&relative)
                .bind(local_len)
                .bind(&local_sha)
                .execute(services.db.pool())
                .await
                .unwrap();
                sqlx::query(
                    "INSERT INTO attachment_local_state (attachment_id, session_id, relative_path, availability)
                     VALUES (?, ?, ?, 'present')",
                )
                .bind(&local_id)
                .bind(sess.0.as_ref())
                .bind(&relative)
                .execute(services.db.pool())
                .await
                .unwrap();
                sqlx::query(
                    "INSERT INTO session_attachments (
                       id, workspace_id, session_id, filename, relative_path, content_type,
                       size_bytes, sha256, storage_kind, cloud_object_key, cloud_sync_enabled,
                       source_type, source_id
                     ) VALUES (?, ?, ?, 'diagram.bin', ?, 'application/octet-stream',
                               ?, ?, 'private_cloud', ?, 1, 'note_upload', 'diagram.bin')",
                )
                .bind(&remote_id)
                .bind(ACCOUNT)
                .bind(sess.0.as_ref())
                .bind(&relative)
                .bind(remote_len)
                .bind(&remote_sha)
                .bind(&object_key)
                .execute(services.db.pool())
                .await
                .unwrap();
                Ok(())
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
    }

    // No download endpoint is mounted: collision pre-check fails permanently before any network call.
    let paths = TransferPaths::new(dir.path().join("cache"), dir.path().join("data"));
    let runner = AttachmentSyncRunner::with_paths(cloud, vault.clone(), paths);
    let report = runner.run_pass(&CancellationToken::new()).await.unwrap();
    assert_eq!(report.processed, 1);
    assert!(report.restored.is_empty());
    assert_eq!(std::fs::read(&local_path).unwrap(), local_bytes);

    let (phase, availability): (String, Option<String>) = runtime
        .read(CancellationToken::new(), {
            let remote_id = remote_id.clone();
            move |services| async move {
                let phase: String = sqlx::query_scalar(
                    "SELECT phase FROM attachment_transfer_jobs WHERE attachment_id = ? AND direction = 'download'",
                )
                .bind(&remote_id)
                .fetch_one(services.db.pool())
                .await
                .unwrap();
                let avail: Option<String> = sqlx::query_scalar(
                    "SELECT availability FROM attachment_local_state WHERE attachment_id = ?",
                )
                .bind(&remote_id)
                .fetch_optional(services.db.pool())
                .await
                .unwrap();
                Ok((phase, avail))
            }
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!(phase, "failed");
    assert_ne!(availability.as_deref(), Some("present"));

    // Resolving the remote catalog ID must never return the other attachment's local file.
    let service = AttachmentService::new(runtime.clone(), vault);
    let remote_resolution = service
        .resolve_state(session.clone(), remote_id.clone(), CancellationToken::new())
        .await
        .unwrap();
    assert_ne!(remote_resolution.state, AttachmentHydrationState::Ready);
    assert!(remote_resolution.path.is_none());
    assert!(
        service
            .resolve(session.clone(), remote_id, CancellationToken::new())
            .await
            .is_err()
    );

    // Resolving the local attachment still opens the original local file.
    let local_preview = service
        .resolve(session, local_id, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(
        local_preview.path.as_ref(),
        &local_path.canonicalize().unwrap()
    );

    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn keep_remote_acknowledges_reviewed_revision_preserves_review_on_conflict_and_stays_clean_after_refresh()
 {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: dir.path().join("keep-remote-ack.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let cloud = fixture_cloud(&runtime, &server).await;
    let paths = TransferPaths::new(dir.path().join("cache"), dir.path().join("data"));

    let session = seed_session_with_workspace(&runtime, "Web Conflict").await;
    let local_doc = json!({
        "type": "doc",
        "content": [{ "type": "paragraph", "content": [{ "type": "text", "text": "Desktop draft" }] }]
    });
    let web_doc = json!({
        "type": "doc",
        "content": [{ "type": "paragraph", "content": [{ "type": "text", "text": "Web edit rev 3" }] }]
    });
    let remote_conflict = json!({
        "shareId": SHARE_ID,
        "schemaVersion": 1,
        "contentRevision": 3,
        "accessVersion": 1,
        "publishedAt": "2026-01-03T00:00:00Z",
        "title": "Web Title",
        "body": web_doc,
        "attachments": [],
        "webEditable": true
    });

    {
        let sess = session.clone();
        let local_doc = local_doc.clone();
        let web_doc = web_doc.clone();
        let remote_conflict = remote_conflict.clone();
        runtime
            .submit(move |services| async move {
                sqlx::query(
                    "INSERT INTO session_documents (id, session_id, workspace_id, kind, body)
                     VALUES (?, ?, ?, 'summary', ?)",
                )
                .bind(Uuid::new_v4().to_string())
                .bind(sess.0.as_ref())
                .bind(ACCOUNT)
                .bind(local_doc.to_string())
                .execute(services.db.pool())
                .await
                .unwrap();
                sqlx::query(
                    "INSERT INTO shared_session_cache (
                       share_id, viewer_user_id, workspace_id, session_id, schema_version,
                       content_revision, title, body_json, attachments_json, capability,
                       manage_access, access_version, web_editable,
                       web_edit_base_content_revision, web_edit_base_title, web_edit_base_body_json,
                       published_at
                     ) VALUES (?, ?, ?, ?, 1, 3, 'Web Title', ?, '[]', 'editor', 1, 1, 1,
                               2, 'Base Title', ?, '2026-01-03T00:00:00Z')",
                )
                .bind(SHARE_ID)
                .bind(ACCOUNT)
                .bind(ACCOUNT)
                .bind(sess.0.as_ref())
                .bind(web_doc.to_string())
                .bind(local_doc.to_string())
                .execute(services.db.pool())
                .await
                .unwrap();
                let journal = json!({
                    "share_id": SHARE_ID,
                    "workspace_id": ACCOUNT,
                    "revision": 2,
                    "pending": null,
                    "conflict": remote_conflict,
                    "attachments": [],
                    "source": null
                });
                sqlx::query("INSERT INTO app_settings (id, value_json) VALUES (?, ?)")
                    .bind(format!("gpui.share.{ACCOUNT}.{}", sess.0.as_ref()))
                    .bind(journal.to_string())
                    .execute(services.db.pool())
                    .await
                    .unwrap();
                Ok(())
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
    }

    let scope = Scope {
        account_id: Some(ACCOUNT.into()),
        session_id: Some(session.clone()),
        ..Scope::default()
    };

    // Stale revision conflict (PostgREST 40001) preserves the pending conflict review & cache base.
    let stale_ack_mock = Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/acknowledge_session_share_web_edits"))
        .and(body_json(json!({
            "p_share_id": SHARE_ID,
            "p_expected_content_revision": 3
        })))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({
            "code": "40001",
            "message": "web edit acknowledgement conflicts"
        })))
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    assert!(matches!(
        cloud
            .resolve_conflict(scope.clone(), 3, ConflictDecision::KeepRemote)
            .await,
        Err(ServiceError::Conflict)
    ));
    drop(stale_ack_mock);
    assert!(
        cloud
            .conflict_review(scope.clone())
            .await
            .unwrap()
            .is_some(),
        "revision conflict must preserve pending conflict review"
    );
    let preserved_base: Option<i64> = runtime
        .read(CancellationToken::new(), move |services| async move {
            Ok(sqlx::query_scalar(
                "SELECT web_edit_base_content_revision
                 FROM shared_session_cache WHERE viewer_user_id = ? AND share_id = ?",
            )
            .bind(ACCOUNT)
            .bind(SHARE_ID)
            .fetch_one(services.db.pool())
            .await
            .unwrap())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!(preserved_base, Some(2));

    // Successful acknowledgement clears the server pending edit, local review, and cached base.
    let ack_mock = Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/acknowledge_session_share_web_edits"))
        .and(body_json(json!({
            "p_share_id": SHARE_ID,
            "p_expected_content_revision": 3
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
            "share_id": SHARE_ID,
            "acknowledged_content_revision": 3,
            "was_pending": true
        }])))
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    cloud
        .resolve_conflict(scope.clone(), 3, ConflictDecision::KeepRemote)
        .await
        .unwrap();
    drop(ack_mock);
    assert!(cloud.conflict_review(scope).await.unwrap().is_none());

    // Subsequent durable shared-note refresh reflects the acknowledged server state (no web edit base).
    let list_mock = Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/list_my_session_share_snapshot_page_v2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
            "share_id": SHARE_ID,
            "workspace_id": ACCOUNT,
            "session_id": session.0.as_ref(),
            "schema_version": 1,
            "content_revision": 3,
            "title": "Web Title",
            "body_json": web_doc,
            "attachments_json": [],
            "capability": "editor",
            "manage_access": true,
            "access_version": 1,
            "web_editable": true,
            "web_edit_base_content_revision": null,
            "web_edit_base_title": null,
            "web_edit_base_body_json": null,
            "published_at": "2026-01-03T00:00:00Z"
        }])))
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    cloud
        .reconcile_shared_with_paths(paths, CancellationToken::new())
        .await
        .unwrap();
    drop(list_mock);

    let (rev, web_base): (i64, Option<i64>) = runtime
        .read(CancellationToken::new(), move |services| async move {
            Ok(sqlx::query_as(
                "SELECT content_revision, web_edit_base_content_revision
                 FROM shared_session_cache WHERE viewer_user_id = ? AND share_id = ?",
            )
            .bind(ACCOUNT)
            .bind(SHARE_ID)
            .fetch_one(services.db.pool())
            .await
            .unwrap())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!(rev, 3);
    assert_eq!(web_base, None);

    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn stale_shared_note_refresh_does_not_overwrite_newer_revision_or_evict_queued_attachments() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: dir.path().join("stale-refresh-guard.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let cloud = fixture_cloud(&runtime, &server).await;
    let paths = TransferPaths::new(dir.path().join("cache"), dir.path().join("data"));

    let session = seed_session_with_workspace(&runtime, "Newer Publication").await;
    let audio_id = Uuid::new_v4().to_string();
    let audio_sha = "d".repeat(64);
    let rev8_audio = SharedNoteAttachment {
        id: audio_id.clone(),
        filename: "recording.ogg".into(),
        content_type: "audio/ogg".into(),
        size_bytes: 512,
        sha256: audio_sha.clone(),
    };
    let rev8_body = json!({
        "type": "doc",
        "content": [{ "type": "paragraph", "content": [{ "type": "text", "text": "Rev 8" }] }]
    });
    let rev8_snapshot = json!({
        "shareId": SHARE_ID,
        "schemaVersion": 1,
        "contentRevision": 8,
        "accessVersion": 1,
        "publishedAt": "2026-01-08T00:00:00Z",
        "title": "Rev 8 Title",
        "body": rev8_body,
        "attachments": [rev8_audio],
        "webEditable": false
    });
    {
        let sess = session.clone();
        let snap = rev8_snapshot.clone();
        let att = rev8_audio.clone();
        runtime
            .submit(move |services| async move {
                persist_published_snapshot_with_attachments(
                    services.db.pool(),
                    ACCOUNT,
                    &sess,
                    ACCOUNT,
                    &snap,
                    &[att],
                )
                .await
                .unwrap();
                Ok(())
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
    }

    // Stale refresh returning revision 7 with empty attachments must NOT replace revision 8 or
    // mark the newly queued audio attachment `delete_pending`.
    let stale_mock = Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/list_my_session_share_snapshot_page_v2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
            "share_id": SHARE_ID,
            "workspace_id": ACCOUNT,
            "session_id": session.0.as_ref(),
            "schema_version": 1,
            "content_revision": 7,
            "title": "Stale Rev 7 Title",
            "body_json": { "type": "doc", "content": [] },
            "attachments_json": [],
            "capability": "editor",
            "manage_access": true,
            "access_version": 1,
            "web_editable": false,
            "published_at": "2026-01-07T00:00:00Z"
        }])))
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    cloud
        .reconcile_shared_with_paths(paths.clone(), CancellationToken::new())
        .await
        .unwrap();
    drop(stale_mock);

    let (rev, title, availability): (i64, String, String) = runtime
        .read(CancellationToken::new(), {
            let audio_id = audio_id.clone();
            move |services| async move {
                let (rev, title): (i64, String) = sqlx::query_as(
                    "SELECT content_revision, title FROM shared_session_cache
                     WHERE viewer_user_id = ? AND share_id = ?",
                )
                .bind(ACCOUNT)
                .bind(SHARE_ID)
                .fetch_one(services.db.pool())
                .await
                .unwrap();
                let avail: String = sqlx::query_scalar(
                    "SELECT availability FROM shared_session_attachment_cache
                     WHERE viewer_user_id = ? AND share_id = ? AND attachment_id = ?",
                )
                .bind(ACCOUNT)
                .bind(SHARE_ID)
                .bind(&audio_id)
                .fetch_one(services.db.pool())
                .await
                .unwrap();
                Ok((rev, title, avail))
            }
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!(rev, 8);
    assert_eq!(title, "Rev 8 Title");
    assert_eq!(availability, "pending");

    // Equal-revision refresh with updated access metadata still passes the guard.
    let same_rev_mock = Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/list_my_session_share_snapshot_page_v2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
            "share_id": SHARE_ID,
            "workspace_id": ACCOUNT,
            "session_id": session.0.as_ref(),
            "schema_version": 1,
            "content_revision": 8,
            "title": "Rev 8 Title",
            "body_json": rev8_body,
            "attachments_json": [rev8_audio],
            "capability": "commenter",
            "manage_access": true,
            "access_version": 2,
            "web_editable": false,
            "published_at": "2026-01-08T00:00:00Z"
        }])))
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    cloud
        .reconcile_shared_with_paths(paths, CancellationToken::new())
        .await
        .unwrap();
    drop(same_rev_mock);

    let (capability, access_version, att_access_version): (String, i64, i64) = runtime
        .read(CancellationToken::new(), move |services| async move {
            let (cap, ver): (String, i64) = sqlx::query_as(
                "SELECT capability, access_version FROM shared_session_cache
                 WHERE viewer_user_id = ? AND share_id = ?",
            )
            .bind(ACCOUNT)
            .bind(SHARE_ID)
            .fetch_one(services.db.pool())
            .await
            .unwrap();
            let att_ver: i64 = sqlx::query_scalar(
                "SELECT access_version FROM shared_session_attachment_cache
                 WHERE viewer_user_id = ? AND share_id = ? AND attachment_id = ?",
            )
            .bind(ACCOUNT)
            .bind(SHARE_ID)
            .bind(&audio_id)
            .fetch_one(services.db.pool())
            .await
            .unwrap();
            Ok((cap, ver, att_ver))
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!(capability, "commenter");
    assert_eq!(access_version, 2);
    assert_eq!(att_access_version, 2);

    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn shared_attachment_cache_pass_enforces_max_jobs_cap_across_concurrent_workers() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: dir.path().join("pass-cap.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let cloud = fixture_cloud(&runtime, &server).await;
    let paths = TransferPaths::new(dir.path().join("cache"), dir.path().join("data"));

    let total_jobs = SHARED_CACHE_MAX_JOBS_PER_PASS + 2;
    let mut ids = Vec::with_capacity(total_jobs);
    for idx in 0..total_jobs {
        let att_id = Uuid::new_v4().to_string();
        let bytes = format!("shared-payload-{idx}").into_bytes();
        let sha = sha256_hex(&bytes);
        let filename = format!("file-{idx}.txt");
        let signed_path = format!(
            "/storage/v1/object/sign/shared-note-attachments/{ACCOUNT}/{SHARE_ID}/{att_id}.sna1"
        );
        let signed_url = format!("{}{signed_path}?token=tok-{idx}", server.uri());
        Mock::given(method("POST"))
            .and(path(format!(
                "/shared-notes/access/{SHARE_ID}/attachments/{att_id}/download"
            )))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": att_id,
                "filename": filename,
                "contentType": "text/plain",
                "sizeBytes": bytes.len(),
                "sha256": sha,
                "signedUrl": signed_url,
                "expiresAt": "2099-01-01T00:00:00Z"
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path(signed_path))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(bytes.clone()))
            .mount(&server)
            .await;
        ids.push((att_id, filename, bytes.len() as i64, sha));
    }

    {
        let rows = ids.clone();
        runtime
            .submit(move |services| async move {
                sqlx::query(
                    "INSERT INTO shared_session_cache (
                       share_id, viewer_user_id, workspace_id, session_id, schema_version,
                       content_revision, title, body_json, attachments_json, capability,
                       manage_access, access_version, web_editable, published_at
                     ) VALUES (?, ?, ?, 'sess-cap', 1, 1, 'Cap', '{\"type\":\"doc\",\"content\":[]}', '[]',
                               'viewer', 0, 1, 0, '2026-01-01T00:00:00Z')",
                )
                .bind(SHARE_ID)
                .bind(ACCOUNT)
                .bind(ACCOUNT)
                .execute(services.db.pool())
                .await
                .unwrap();
                for (att_id, filename, size, sha) in rows {
                    sqlx::query(
                        "INSERT INTO shared_session_attachment_cache (
                           viewer_user_id, share_id, attachment_id, filename, content_type,
                           size_bytes, sha256, availability, access_version
                         ) VALUES (?, ?, ?, ?, 'text/plain', ?, ?, 'pending', 1)",
                    )
                    .bind(ACCOUNT)
                    .bind(SHARE_ID)
                    .bind(&att_id)
                    .bind(&filename)
                    .bind(size)
                    .bind(&sha)
                    .execute(services.db.pool())
                    .await
                    .unwrap();
                }
                Ok(())
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
    }

    let runner = SharedAttachmentCacheRunner::with_paths(cloud, paths);
    let report = runner.run_pass(&CancellationToken::new()).await.unwrap();
    assert_eq!(report.processed, SHARED_CACHE_MAX_JOBS_PER_PASS);
    assert_eq!(report.updated, SHARED_CACHE_MAX_JOBS_PER_PASS);

    let (present, pending): (i64, i64) = runtime
        .read(CancellationToken::new(), move |services| async move {
            let present: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM shared_session_attachment_cache
                 WHERE viewer_user_id = ? AND share_id = ? AND availability = 'present'",
            )
            .bind(ACCOUNT)
            .bind(SHARE_ID)
            .fetch_one(services.db.pool())
            .await
            .unwrap();
            let pending: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM shared_session_attachment_cache
                 WHERE viewer_user_id = ? AND share_id = ? AND availability = 'pending'",
            )
            .bind(ACCOUNT)
            .bind(SHARE_ID)
            .fetch_one(services.db.pool())
            .await
            .unwrap();
            Ok((present, pending))
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!(present, SHARED_CACHE_MAX_JOBS_PER_PASS as i64);
    assert_eq!(pending, 2);

    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn keep_remote_refreshes_stale_conflict_revision_and_succeeds_after_reviewing_newer_revision()
{
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: dir.path().join("keep-remote-refresh-conflict.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let cloud = fixture_cloud(&runtime, &server).await;

    let session = seed_session_with_workspace(&runtime, "Desktop Draft Title").await;
    let local_doc = json!({
        "type": "doc",
        "content": [{ "type": "paragraph", "content": [{ "type": "text", "text": "Local draft stays intact" }] }]
    });
    let web_doc_v3 = json!({
        "type": "doc",
        "content": [{ "type": "paragraph", "content": [{ "type": "text", "text": "Web edit rev 3" }] }]
    });
    let web_doc_v4 = json!({
        "type": "doc",
        "content": [{ "type": "paragraph", "content": [{ "type": "text", "text": "Web edit rev 4" }] }]
    });
    let conflict_v3 = json!({
        "shareId": SHARE_ID,
        "schemaVersion": 1,
        "contentRevision": 3,
        "accessVersion": 1,
        "publishedAt": "2026-01-03T00:00:00Z",
        "title": "Web Title Rev 3",
        "body": web_doc_v3,
        "attachments": [],
        "webEditable": true
    });

    {
        let sess = session.clone();
        let local_doc = local_doc.clone();
        let web_doc_v3 = web_doc_v3.clone();
        let conflict_v3 = conflict_v3.clone();
        runtime
            .submit(move |services| async move {
                sqlx::query(
                    "INSERT INTO session_documents (id, session_id, workspace_id, kind, body)
                     VALUES (?, ?, ?, 'summary', ?)",
                )
                .bind(Uuid::new_v4().to_string())
                .bind(sess.0.as_ref())
                .bind(ACCOUNT)
                .bind(local_doc.to_string())
                .execute(services.db.pool())
                .await
                .unwrap();
                sqlx::query(
                    "INSERT INTO shared_session_cache (
                       share_id, viewer_user_id, workspace_id, session_id, schema_version,
                       content_revision, title, body_json, attachments_json, capability,
                       manage_access, access_version, web_editable,
                       web_edit_base_content_revision, web_edit_base_title, web_edit_base_body_json,
                       published_at
                     ) VALUES (?, ?, ?, ?, 1, 3, 'Web Title Rev 3', ?, '[]', 'editor', 1, 1, 1,
                               2, 'Base Title', ?, '2026-01-03T00:00:00Z')",
                )
                .bind(SHARE_ID)
                .bind(ACCOUNT)
                .bind(ACCOUNT)
                .bind(sess.0.as_ref())
                .bind(web_doc_v3.to_string())
                .bind(local_doc.to_string())
                .execute(services.db.pool())
                .await
                .unwrap();
                let journal = json!({
                    "share_id": SHARE_ID,
                    "workspace_id": ACCOUNT,
                    "revision": 2,
                    "pending": null,
                    "conflict": conflict_v3,
                    "attachments": [],
                    "source": null
                });
                sqlx::query("INSERT INTO app_settings (id, value_json) VALUES (?, ?)")
                    .bind(format!("gpui.share.{ACCOUNT}.{}", sess.0.as_ref()))
                    .bind(journal.to_string())
                    .execute(services.db.pool())
                    .await
                    .unwrap();
                Ok(())
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
    }

    let scope = Scope {
        account_id: Some(ACCOUNT.into()),
        session_id: Some(session.clone()),
        ..Scope::default()
    };

    // Server advances to revision 4 before Keep Web submits revision 3.
    let stale_ack = Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/acknowledge_session_share_web_edits"))
        .and(body_json(json!({
            "p_share_id": SHARE_ID,
            "p_expected_content_revision": 3
        })))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({
            "code": "40001",
            "message": "web edit acknowledgement conflicts"
        })))
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    let fetch_v4 = Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/read_my_session_share_snapshot_v2"))
        .and(body_json(json!({ "p_share_id": SHARE_ID })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
            "share_id": SHARE_ID,
            "workspace_id": ACCOUNT,
            "session_id": session.0.as_ref(),
            "schema_version": 1,
            "content_revision": 4,
            "title": "Web Title Rev 4",
            "body_json": web_doc_v4,
            "attachments_json": [],
            "capability": "editor",
            "manage_access": true,
            "access_version": 1,
            "web_editable": true,
            "web_edit_base_content_revision": 2,
            "web_edit_base_title": "Base Title",
            "web_edit_base_body_json": local_doc,
            "published_at": "2026-01-04T00:00:00Z"
        }])))
        .expect(1)
        .mount_as_scoped(&server)
        .await;

    assert!(matches!(
        cloud
            .resolve_conflict(scope.clone(), 3, ConflictDecision::KeepRemote)
            .await,
        Err(ServiceError::Conflict)
    ));
    drop(stale_ack);
    drop(fetch_v4);

    // Reopening conflict review now presents revision 4 without touching the local draft.
    let review = cloud
        .conflict_review(scope.clone())
        .await
        .unwrap()
        .expect("conflict must remain open after stale KeepRemote");
    assert_eq!(review.remote_revision, 4);
    assert_eq!(review.remote_title, "Web Title Rev 4");
    assert!(
        review
            .remote_preview
            .iter()
            .any(|line| line.contains("Web edit rev 4"))
    );
    assert!(
        review
            .local_preview
            .iter()
            .any(|line| line.contains("Local draft stays intact"))
    );

    // Retrying with the obsolete revision 3 still conflicts locally without hitting the server.
    assert!(matches!(
        cloud
            .resolve_conflict(scope.clone(), 3, ConflictDecision::KeepRemote)
            .await,
        Err(ServiceError::Conflict)
    ));

    // Reviewing and acknowledging revision 4 succeeds and clears the conflict and cached base.
    let ack_v4 = Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/acknowledge_session_share_web_edits"))
        .and(body_json(json!({
            "p_share_id": SHARE_ID,
            "p_expected_content_revision": 4
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
            "share_id": SHARE_ID,
            "acknowledged_content_revision": 4,
            "was_pending": true
        }])))
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    cloud
        .resolve_conflict(scope.clone(), 4, ConflictDecision::KeepRemote)
        .await
        .unwrap();
    drop(ack_v4);
    assert!(cloud.conflict_review(scope).await.unwrap().is_none());

    let (cached_rev, cached_title, cached_base, local_body): (i64, String, Option<i64>, String) =
        runtime
            .read(CancellationToken::new(), {
                let sess = session.clone();
                move |services| async move {
                    let (rev, title, base): (i64, String, Option<i64>) = sqlx::query_as(
                        "SELECT content_revision, title, web_edit_base_content_revision
                         FROM shared_session_cache WHERE viewer_user_id = ? AND share_id = ?",
                    )
                    .bind(ACCOUNT)
                    .bind(SHARE_ID)
                    .fetch_one(services.db.pool())
                    .await
                    .unwrap();
                    let body: String = sqlx::query_scalar(
                        "SELECT body FROM session_documents WHERE session_id = ? AND kind = 'summary'",
                    )
                    .bind(sess.0.as_ref())
                    .fetch_one(services.db.pool())
                    .await
                    .unwrap();
                    Ok((rev, title, base, body))
                }
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
    assert_eq!(cached_rev, 4);
    assert_eq!(cached_title, "Web Title Rev 4");
    assert_eq!(cached_base, None);
    assert_eq!(
        serde_json::from_str::<Value>(&local_body).unwrap(),
        local_doc
    );

    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn audio_toggle_after_keep_remote_preserves_kept_web_content_until_local_edit() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: dir.path().join("keep-remote-audio-toggle.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let cloud = fixture_cloud(&runtime, &server).await;
    let paths = TransferPaths::new(dir.path().join("cache"), dir.path().join("data"));

    let session = seed_session_with_workspace(&runtime, "Desktop Title").await;
    let local_doc = json!({
        "type": "doc",
        "content": [{ "type": "paragraph", "content": [{ "type": "text", "text": "Rejected desktop draft" }] }]
    });
    let web_doc = json!({
        "type": "doc",
        "content": [{ "type": "paragraph", "content": [{ "type": "text", "text": "Kept web summary" }] }]
    });
    let edited_local_doc = json!({
        "type": "doc",
        "content": [{ "type": "paragraph", "content": [{ "type": "text", "text": "New local edit after keep remote" }] }]
    });
    let conflict_v3 = json!({
        "shareId": SHARE_ID,
        "schemaVersion": 1,
        "contentRevision": 3,
        "accessVersion": 1,
        "publishedAt": "2026-01-03T00:00:00Z",
        "title": "Kept Web Title",
        "body": web_doc,
        "attachments": [],
        "webEditable": true
    });

    let audio_bytes = b"OggS-keep-remote-audio-toggle".to_vec();
    let audio_sha = sha256_hex(&audio_bytes);
    let local_audio_id = Uuid::new_v4().to_string();
    let shared_audio_id = Uuid::new_v4().to_string();
    let shared_object_key = format!("{ACCOUNT}/{SHARE_ID}/{shared_audio_id}.sna1");

    {
        let sess = session.clone();
        let local_doc = local_doc.clone();
        let web_doc = web_doc.clone();
        let conflict_v3 = conflict_v3.clone();
        let audio_id = local_audio_id.clone();
        let audio_sha = audio_sha.clone();
        let audio_bytes = audio_bytes.clone();
        runtime
            .submit(move |services| async move {
                let session_dir = FsSyncCore::new((*services.vault).clone())
                    .resolve_session_dir(sess.0.as_ref())
                    .unwrap();
                std::fs::create_dir_all(&session_dir).unwrap();
                std::fs::write(session_dir.join("audio.ogg"), &audio_bytes).unwrap();
                sqlx::query(
                    "INSERT INTO session_documents (id, session_id, workspace_id, kind, body)
                     VALUES (?, ?, ?, 'summary', ?)",
                )
                .bind(Uuid::new_v4().to_string())
                .bind(sess.0.as_ref())
                .bind(ACCOUNT)
                .bind(local_doc.to_string())
                .execute(services.db.pool())
                .await
                .unwrap();
                sqlx::query(
                    "INSERT INTO session_attachments (
                       id, workspace_id, session_id, filename, relative_path, content_type,
                       size_bytes, sha256, storage_kind, cloud_object_key, cloud_sync_enabled,
                       source_type, source_id
                     ) VALUES (?, ?, ?, 'audio.ogg', 'audio.ogg', 'audio/ogg',
                               ?, ?, 'local_file', '', 0, 'session_audio', 'primary')",
                )
                .bind(&audio_id)
                .bind(ACCOUNT)
                .bind(sess.0.as_ref())
                .bind(audio_bytes.len() as i64)
                .bind(&audio_sha)
                .execute(services.db.pool())
                .await
                .unwrap();
                sqlx::query(
                    "INSERT INTO attachment_local_state (attachment_id, session_id, relative_path, availability)
                     VALUES (?, ?, 'audio.ogg', 'present')",
                )
                .bind(&audio_id)
                .bind(sess.0.as_ref())
                .execute(services.db.pool())
                .await
                .unwrap();
                sqlx::query(
                    "INSERT INTO shared_session_cache (
                       share_id, viewer_user_id, workspace_id, session_id, schema_version,
                       content_revision, title, body_json, attachments_json, capability,
                       manage_access, access_version, web_editable,
                       web_edit_base_content_revision, web_edit_base_title, web_edit_base_body_json,
                       published_at
                     ) VALUES (?, ?, ?, ?, 1, 3, 'Kept Web Title', ?, '[]', 'editor', 1, 1, 1,
                               2, 'Base Title', ?, '2026-01-03T00:00:00Z')",
                )
                .bind(SHARE_ID)
                .bind(ACCOUNT)
                .bind(ACCOUNT)
                .bind(sess.0.as_ref())
                .bind(web_doc.to_string())
                .bind(local_doc.to_string())
                .execute(services.db.pool())
                .await
                .unwrap();
                let journal = json!({
                    "share_id": SHARE_ID,
                    "workspace_id": ACCOUNT,
                    "revision": 2,
                    "pending": null,
                    "conflict": conflict_v3,
                    "attachments": [],
                    "source": null
                });
                sqlx::query("INSERT INTO app_settings (id, value_json) VALUES (?, ?)")
                    .bind(format!("gpui.share.{ACCOUNT}.{}", sess.0.as_ref()))
                    .bind(journal.to_string())
                    .execute(services.db.pool())
                    .await
                    .unwrap();
                Ok(())
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
    }

    let scope = Scope {
        account_id: Some(ACCOUNT.into()),
        session_id: Some(session.clone()),
        ..Scope::default()
    };

    // Resolve the conflict with KeepRemote so the web title/body are kept while desktop stays unchanged.
    let ack_v3 = Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/acknowledge_session_share_web_edits"))
        .and(body_json(json!({
            "p_share_id": SHARE_ID,
            "p_expected_content_revision": 3
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
            "share_id": SHARE_ID,
            "acknowledged_content_revision": 3,
            "was_pending": true
        }])))
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    cloud
        .resolve_conflict(scope.clone(), 3, ConflictDecision::KeepRemote)
        .await
        .unwrap();
    drop(ack_v3);

    // Audio reserve returns ready so toggling audio immediately issues the snapshot PUT.
    Mock::given(method("POST"))
        .and(path(format!("/sync/shares/{SHARE_ID}/attachments/reserve")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "attachmentId": shared_audio_id,
            "objectKey": shared_object_key,
            "objectState": "ready",
            "filename": "audio.ogg",
            "contentType": "audio/ogg",
            "sizeBytes": audio_bytes.len(),
            "sha256": audio_sha
        })))
        .mount(&server)
        .await;

    // 1. Enabling audio with an unchanged local draft must preserve the kept web title & body.
    let enable_audio_put = Mock::given(method("PUT"))
        .and(path(format!("/sync/shares/{SHARE_ID}/snapshot")))
        .respond_with({
            let web_doc = web_doc.clone();
            let shared_audio_id = shared_audio_id.clone();
            let audio_sha = audio_sha.clone();
            let audio_len = audio_bytes.len();
            move |req: &WireRequest| {
                let body: Value = serde_json::from_slice(&req.body).unwrap();
                assert_eq!(body["baseRevision"], 3);
                assert_eq!(body["title"], "Kept Web Title");
                assert_eq!(body["body"], web_doc);
                assert_eq!(body["attachmentIds"], json!([shared_audio_id]));
                ResponseTemplate::new(200).set_body_json(json!({
                    "shareId": SHARE_ID,
                    "schemaVersion": 1,
                    "contentRevision": 4,
                    "accessVersion": 1,
                    "publishedAt": "2026-01-04T00:00:00Z",
                    "title": "Kept Web Title",
                    "body": web_doc,
                    "attachments": [{
                        "id": shared_audio_id,
                        "filename": "audio.ogg",
                        "contentType": "audio/ogg",
                        "sizeBytes": audio_len,
                        "sha256": audio_sha
                    }],
                    "webEditable": true
                }))
            }
        })
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    let enabled = cloud
        .toggle_shared_attachment_with_paths(
            scope.clone(),
            local_audio_id.clone(),
            true,
            paths.clone(),
            test_tus_config(),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    drop(enable_audio_put);
    assert_eq!(enabled.len(), 1);
    assert_eq!(enabled[0].id, shared_audio_id);

    // 2. Disabling audio while the local draft is STILL unchanged continues preserving the web copy.
    let disable_audio_put = Mock::given(method("PUT"))
        .and(path(format!("/sync/shares/{SHARE_ID}/snapshot")))
        .respond_with({
            let web_doc = web_doc.clone();
            move |req: &WireRequest| {
                let body: Value = serde_json::from_slice(&req.body).unwrap();
                assert_eq!(body["baseRevision"], 4);
                assert_eq!(body["title"], "Kept Web Title");
                assert_eq!(body["body"], web_doc);
                assert_eq!(body["attachmentIds"], json!([]));
                ResponseTemplate::new(200).set_body_json(json!({
                    "shareId": SHARE_ID,
                    "schemaVersion": 1,
                    "contentRevision": 5,
                    "accessVersion": 1,
                    "publishedAt": "2026-01-05T00:00:00Z",
                    "title": "Kept Web Title",
                    "body": web_doc,
                    "attachments": [],
                    "webEditable": true
                }))
            }
        })
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    let disabled = cloud
        .toggle_shared_attachment_with_paths(
            scope.clone(),
            local_audio_id.clone(),
            false,
            paths.clone(),
            test_tus_config(),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    drop(disable_audio_put);
    assert!(disabled.is_empty());

    // 3. Once the owner actually edits the local note, toggling audio publishes the new local body.
    {
        let sess = session.clone();
        let edited_local_doc = edited_local_doc.clone();
        runtime
            .submit(move |services| async move {
                sqlx::query(
                    "UPDATE session_documents SET body = ?
                     WHERE session_id = ? AND kind = 'summary'",
                )
                .bind(edited_local_doc.to_string())
                .bind(sess.0.as_ref())
                .execute(services.db.pool())
                .await
                .unwrap();
                Ok(())
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
    }

    let publish_edited_put = Mock::given(method("PUT"))
        .and(path(format!("/sync/shares/{SHARE_ID}/snapshot")))
        .respond_with({
            let edited_local_doc = edited_local_doc.clone();
            let shared_audio_id = shared_audio_id.clone();
            let audio_sha = audio_sha.clone();
            let audio_len = audio_bytes.len();
            move |req: &WireRequest| {
                let body: Value = serde_json::from_slice(&req.body).unwrap();
                assert_eq!(body["baseRevision"], 5);
                assert_eq!(body["title"], "Desktop Title");
                assert_eq!(body["body"], edited_local_doc);
                assert_eq!(body["attachmentIds"], json!([shared_audio_id]));
                ResponseTemplate::new(200).set_body_json(json!({
                    "shareId": SHARE_ID,
                    "schemaVersion": 1,
                    "contentRevision": 6,
                    "accessVersion": 1,
                    "publishedAt": "2026-01-06T00:00:00Z",
                    "title": "Desktop Title",
                    "body": edited_local_doc,
                    "attachments": [{
                        "id": shared_audio_id,
                        "filename": "audio.ogg",
                        "contentType": "audio/ogg",
                        "sizeBytes": audio_len,
                        "sha256": audio_sha
                    }],
                    "webEditable": true
                }))
            }
        })
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    let republished = cloud
        .toggle_shared_attachment_with_paths(
            scope,
            local_audio_id,
            true,
            paths,
            test_tus_config(),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    drop(publish_edited_put);
    assert_eq!(republished.len(), 1);
    assert_eq!(republished[0].id, shared_audio_id);

    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn interrupted_keep_remote_audio_toggle_replayed_by_invite_preserves_web_copy_and_survives_cache_eviction()
 {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: dir.path().join("interrupted-keep-remote.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let cloud = fixture_cloud(&runtime, &server).await;
    let paths = TransferPaths::new(dir.path().join("cache"), dir.path().join("data"));
    let session = seed_session_with_workspace(&runtime, "Working draft").await;

    let local_audio_id = Uuid::new_v4().to_string();
    let shared_audio_id = Uuid::new_v4().to_string();
    let audio_bytes = b"OggS-interrupted-keep-web-audio".to_vec();
    let audio_sha = sha256_hex(&audio_bytes);

    let local_doc = json!({
        "type": "doc",
        "content": [{"type": "paragraph", "content": [{"type": "text", "text": "Working draft"}]}]
    });
    let web_doc = json!({
        "type": "doc",
        "content": [{"type": "paragraph", "content": [{"type": "text", "text": "Approved summary"}]}]
    });
    let conflict_v3 = json!({
        "shareId": SHARE_ID,
        "schemaVersion": 1,
        "contentRevision": 3,
        "accessVersion": 1,
        "publishedAt": "2026-01-03T00:00:00Z",
        "title": "Approved summary",
        "body": web_doc,
        "attachments": [],
        "webEditable": true
    });

    {
        let sess = session.clone();
        let local_doc = local_doc.clone();
        let web_doc = web_doc.clone();
        let conflict_v3 = conflict_v3.clone();
        let audio_id = local_audio_id.clone();
        let audio_sha = audio_sha.clone();
        let audio_bytes = audio_bytes.clone();
        runtime
            .submit(move |services| async move {
                let session_dir = FsSyncCore::new((*services.vault).clone())
                    .resolve_session_dir(sess.0.as_ref())
                    .unwrap();
                std::fs::create_dir_all(&session_dir).unwrap();
                std::fs::write(session_dir.join("audio.ogg"), &audio_bytes).unwrap();
                sqlx::query("UPDATE sessions SET title = 'Working draft' WHERE id = ?")
                    .bind(sess.0.as_ref())
                    .execute(services.db.pool())
                    .await
                    .unwrap();
                sqlx::query(
                    "INSERT INTO session_documents (id, session_id, workspace_id, kind, body)
                     VALUES (?, ?, ?, 'summary', ?)",
                )
                .bind(Uuid::new_v4().to_string())
                .bind(sess.0.as_ref())
                .bind(ACCOUNT)
                .bind(local_doc.to_string())
                .execute(services.db.pool())
                .await
                .unwrap();
                sqlx::query(
                    "INSERT INTO session_attachments (
                       id, workspace_id, session_id, filename, relative_path, content_type,
                       size_bytes, sha256, storage_kind, cloud_object_key, cloud_sync_enabled,
                       source_type, source_id
                     ) VALUES (?, ?, ?, 'audio.ogg', 'audio.ogg', 'audio/ogg',
                               ?, ?, 'local_file', '', 0, 'session_audio', 'primary')",
                )
                .bind(&audio_id)
                .bind(ACCOUNT)
                .bind(sess.0.as_ref())
                .bind(audio_bytes.len() as i64)
                .bind(&audio_sha)
                .execute(services.db.pool())
                .await
                .unwrap();
                sqlx::query(
                    "INSERT INTO attachment_local_state (attachment_id, session_id, relative_path, availability)
                     VALUES (?, ?, 'audio.ogg', 'present')",
                )
                .bind(&audio_id)
                .bind(sess.0.as_ref())
                .execute(services.db.pool())
                .await
                .unwrap();
                sqlx::query(
                    "INSERT INTO shared_session_cache (
                       share_id, viewer_user_id, workspace_id, session_id, schema_version,
                       content_revision, title, body_json, attachments_json, capability,
                       manage_access, access_version, web_editable,
                       web_edit_base_content_revision, web_edit_base_title, web_edit_base_body_json,
                       published_at
                     ) VALUES (?, ?, ?, ?, 1, 3, 'Approved summary', ?, '[]', 'editor', 1, 1, 1,
                               2, 'Working draft', ?, '2026-01-03T00:00:00Z')",
                )
                .bind(SHARE_ID)
                .bind(ACCOUNT)
                .bind(ACCOUNT)
                .bind(sess.0.as_ref())
                .bind(web_doc.to_string())
                .bind(local_doc.to_string())
                .execute(services.db.pool())
                .await
                .unwrap();
                let journal = json!({
                    "share_id": SHARE_ID,
                    "workspace_id": ACCOUNT,
                    "revision": 2,
                    "pending": null,
                    "conflict": conflict_v3,
                    "attachments": [],
                    "source": null
                });
                sqlx::query("INSERT INTO app_settings (id, value_json) VALUES (?, ?)")
                    .bind(format!("gpui.share.{ACCOUNT}.{}", sess.0.as_ref()))
                    .bind(journal.to_string())
                    .execute(services.db.pool())
                    .await
                    .unwrap();
                Ok(())
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
    }

    let scope = Scope {
        account_id: Some(ACCOUNT.into()),
        session_id: Some(session.clone()),
        ..Scope::default()
    };

    // 1. KeepRemote accepts rev 3 ("Approved summary") while desktop remains "Working draft".
    let ack_v3 = Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/acknowledge_session_share_web_edits"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
            "share_id": SHARE_ID,
            "acknowledged_content_revision": 3,
            "was_pending": true
        }])))
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    cloud
        .resolve_conflict(scope.clone(), 3, ConflictDecision::KeepRemote)
        .await
        .unwrap();
    drop(ack_v3);

    // 2. Simulate account switch evicting shared_session_cache while publication journal stays.
    runtime
        .submit(|services| async move {
            sqlx::query("DELETE FROM shared_session_cache WHERE viewer_user_id = ?")
                .bind(ACCOUNT)
                .execute(services.db.pool())
                .await
                .unwrap();
            Ok(())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();

    // 3. Reserve audio, then fail the snapshot PUT so the pending kept-web audio toggle remains
    // in the publication journal with its persisted local baseline.
    let reserve_audio = Mock::given(method("POST"))
        .and(path(format!("/sync/shares/{SHARE_ID}/attachments/reserve")))
        .respond_with({
            let shared_audio_id = shared_audio_id.clone();
            let audio_sha = audio_sha.clone();
            let audio_len = audio_bytes.len();
            move |_: &WireRequest| {
                ResponseTemplate::new(200).set_body_json(json!({
                    "attachmentId": shared_audio_id,
                    "objectKey": format!("{ACCOUNT}/{SHARE_ID}/{shared_audio_id}.sna1"),
                    "objectState": "ready",
                    "filename": "audio.ogg",
                    "contentType": "audio/ogg",
                    "sizeBytes": audio_len,
                    "sha256": audio_sha
                }))
            }
        })
        .mount_as_scoped(&server)
        .await;
    let first_put_mutation_id = Arc::new(Mutex::new(None::<String>));
    let failed_put = Mock::given(method("PUT"))
        .and(path(format!("/sync/shares/{SHARE_ID}/snapshot")))
        .respond_with({
            let web_doc = web_doc.clone();
            let shared_audio_id = shared_audio_id.clone();
            let first_id = first_put_mutation_id.clone();
            move |req: &WireRequest| {
                let body: Value = serde_json::from_slice(&req.body).unwrap();
                assert_eq!(body["title"], "Approved summary");
                assert_eq!(body["body"], web_doc);
                assert_eq!(body["attachmentIds"], json!([shared_audio_id]));
                *first_id.lock().unwrap() = body["mutationId"].as_str().map(str::to_owned);
                ResponseTemplate::new(503).set_body_json(json!({"error": "temporary"}))
            }
        })
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    assert!(
        cloud
            .toggle_shared_attachment_with_paths(
                scope.clone(),
                local_audio_id.clone(),
                true,
                paths.clone(),
                test_tus_config(),
                CancellationToken::new(),
            )
            .await
            .is_err()
    );
    drop(failed_put);
    drop(reserve_audio);
    let original_mutation_id = first_put_mutation_id.lock().unwrap().clone().unwrap();

    // 4. Inviting someone calls Core::publish; it must replay ONLY the pending kept-web audio
    // snapshot and must NOT send a second PUT overwriting with "Working draft".
    let replay_put = Mock::given(method("PUT"))
        .and(path(format!("/sync/shares/{SHARE_ID}/snapshot")))
        .respond_with({
            let web_doc = web_doc.clone();
            let shared_audio_id = shared_audio_id.clone();
            let audio_sha = audio_sha.clone();
            let audio_len = audio_bytes.len();
            let original_id = original_mutation_id.clone();
            move |req: &WireRequest| {
                let body: Value = serde_json::from_slice(&req.body).unwrap();
                assert_eq!(body["mutationId"], original_id);
                assert_eq!(body["baseRevision"], 3);
                assert_eq!(body["title"], "Approved summary");
                assert_eq!(body["body"], web_doc);
                assert_eq!(body["attachmentIds"], json!([shared_audio_id]));
                ResponseTemplate::new(200).set_body_json(json!({
                    "shareId": SHARE_ID,
                    "schemaVersion": 1,
                    "contentRevision": 4,
                    "accessVersion": 1,
                    "publishedAt": "2026-01-04T00:00:00Z",
                    "title": "Approved summary",
                    "body": web_doc,
                    "attachments": [{
                        "id": shared_audio_id,
                        "filename": "audio.ogg",
                        "contentType": "audio/ogg",
                        "sizeBytes": audio_len,
                        "sha256": audio_sha
                    }],
                    "webEditable": true
                }))
            }
        })
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    let invite_rpc = Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/create_session_access_invitation"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
            "invitation_id": Uuid::new_v4().to_string(),
            "invite_token": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
        }])))
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    let _ = cloud
        .share_command(
            scope.clone(),
            super::sharing::ShareCommand::Invite(vec!["teammate@example.com".into()]),
        )
        .await
        .unwrap();
    drop(replay_put);
    drop(invite_rpc);

    // 5. Even on a legacy journal without durable `kept_web_snapshot` and with evicted cache,
    // toggling audio fails closed when snapshot verification RPC is unavailable instead of
    // sending the rejected desktop draft.
    {
        let sess = session.clone();
        runtime
            .submit(move |services| async move {
                sqlx::query("DELETE FROM shared_session_cache WHERE viewer_user_id = ?")
                    .bind(ACCOUNT)
                    .execute(services.db.pool())
                    .await
                    .unwrap();
                let key = format!("gpui.share.{ACCOUNT}.{}", sess.0.as_ref());
                let raw: String =
                    sqlx::query_scalar("SELECT value_json FROM app_settings WHERE id = ?")
                        .bind(&key)
                        .fetch_one(services.db.pool())
                        .await
                        .unwrap();
                let mut journal: Value = serde_json::from_str(&raw).unwrap();
                journal.as_object_mut().unwrap().remove("kept_web_snapshot");
                sqlx::query("UPDATE app_settings SET value_json = ? WHERE id = ?")
                    .bind(journal.to_string())
                    .bind(&key)
                    .execute(services.db.pool())
                    .await
                    .unwrap();
                Ok(())
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
    }
    let fail_read_rpc = Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/read_my_session_share_snapshot_v2"))
        .respond_with(ResponseTemplate::new(503))
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    let forbid_overwrite_put = Mock::given(method("PUT"))
        .and(path(format!("/sync/shares/{SHARE_ID}/snapshot")))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount_as_scoped(&server)
        .await;
    assert!(
        cloud
            .toggle_shared_attachment_with_paths(
                scope,
                local_audio_id,
                false,
                paths,
                test_tus_config(),
                CancellationToken::new(),
            )
            .await
            .is_err()
    );
    drop(fail_read_rpc);
    drop(forbid_overwrite_put);

    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn publish_after_shared_image_audio_toggle_preserves_shared_attachment_ids() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: dir.path().join("shared-image-audio-toggle.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let cloud = fixture_cloud(&runtime, &server).await;
    let paths = TransferPaths::new(dir.path().join("cache"), dir.path().join("data"));
    let session = seed_session_with_workspace(&runtime, "Image Note").await;

    let local_img_id = Uuid::new_v4().to_string();
    let shared_img_id = Uuid::new_v4().to_string();
    let img_bytes = b"png-shared-image-bytes".to_vec();
    let img_sha = sha256_hex(&img_bytes);
    let local_audio_id = Uuid::new_v4().to_string();
    let shared_audio_id = Uuid::new_v4().to_string();
    let audio_bytes = b"OggS-shared-audio-with-image".to_vec();
    let audio_sha = sha256_hex(&audio_bytes);

    let local_doc = json!({
        "type": "doc",
        "content": [
            {"type": "paragraph", "content": [{"type": "text", "text": "Before edit"}]},
            {"type": "image", "attrs": {"attachmentId": local_img_id, "alt": "diagram.png"}}
        ]
    });
    let expected_rewritten_doc = json!({
        "type": "doc",
        "content": [
            {"type": "paragraph", "content": [{"type": "text", "text": "Before edit"}]},
            {"type": "image", "attrs": {"sharedAttachmentId": shared_img_id}}
        ]
    });
    let shared_img_json = json!({
        "id": shared_img_id,
        "filename": "diagram.png",
        "contentType": "image/png",
        "sizeBytes": img_bytes.len(),
        "sha256": img_sha
    });

    {
        let sess = session.clone();
        let local_doc = local_doc.clone();
        let local_img_id = local_img_id.clone();
        let img_sha = img_sha.clone();
        let img_bytes = img_bytes.clone();
        let local_audio_id = local_audio_id.clone();
        let audio_sha = audio_sha.clone();
        let audio_bytes = audio_bytes.clone();
        let shared_img_json = shared_img_json.clone();
        runtime
            .submit(move |services| async move {
                let session_dir = FsSyncCore::new((*services.vault).clone())
                    .resolve_session_dir(sess.0.as_ref())
                    .unwrap();
                std::fs::create_dir_all(session_dir.join("attachments")).unwrap();
                std::fs::write(session_dir.join("attachments/diagram.png"), &img_bytes).unwrap();
                std::fs::write(session_dir.join("audio.ogg"), &audio_bytes).unwrap();
                sqlx::query("UPDATE sessions SET title = 'Image Note' WHERE id = ?")
                    .bind(sess.0.as_ref())
                    .execute(services.db.pool())
                    .await
                    .unwrap();
                sqlx::query(
                    "INSERT INTO session_documents (id, session_id, workspace_id, kind, body)
                     VALUES (?, ?, ?, 'summary', ?)",
                )
                .bind(Uuid::new_v4().to_string())
                .bind(sess.0.as_ref())
                .bind(ACCOUNT)
                .bind(local_doc.to_string())
                .execute(services.db.pool())
                .await
                .unwrap();
                sqlx::query(
                    "INSERT INTO session_attachments (
                       id, workspace_id, session_id, filename, relative_path, content_type,
                       size_bytes, sha256, storage_kind, cloud_object_key, cloud_sync_enabled,
                       source_type, source_id
                     ) VALUES (?, ?, ?, 'diagram.png', 'attachments/diagram.png', 'image/png',
                               ?, ?, 'local_file', 'cloud/diagram.png', 1, 'attachment', ?)",
                )
                .bind(&local_img_id)
                .bind(ACCOUNT)
                .bind(sess.0.as_ref())
                .bind(img_bytes.len() as i64)
                .bind(&img_sha)
                .bind(&local_img_id)
                .execute(services.db.pool())
                .await
                .unwrap();
                sqlx::query(
                    "INSERT INTO attachment_local_state (attachment_id, session_id, relative_path, availability)
                     VALUES (?, ?, 'attachments/diagram.png', 'present')",
                )
                .bind(&local_img_id)
                .bind(sess.0.as_ref())
                .execute(services.db.pool())
                .await
                .unwrap();
                sqlx::query(
                    "INSERT INTO session_attachments (
                       id, workspace_id, session_id, filename, relative_path, content_type,
                       size_bytes, sha256, storage_kind, cloud_object_key, cloud_sync_enabled,
                       source_type, source_id
                     ) VALUES (?, ?, ?, 'audio.ogg', 'audio.ogg', 'audio/ogg',
                               ?, ?, 'local_file', '', 0, 'session_audio', 'primary')",
                )
                .bind(&local_audio_id)
                .bind(ACCOUNT)
                .bind(sess.0.as_ref())
                .bind(audio_bytes.len() as i64)
                .bind(&audio_sha)
                .execute(services.db.pool())
                .await
                .unwrap();
                sqlx::query(
                    "INSERT INTO attachment_local_state (attachment_id, session_id, relative_path, availability)
                     VALUES (?, ?, 'audio.ogg', 'present')",
                )
                .bind(&local_audio_id)
                .bind(sess.0.as_ref())
                .execute(services.db.pool())
                .await
                .unwrap();
                let journal = json!({
                    "share_id": SHARE_ID,
                    "workspace_id": ACCOUNT,
                    "revision": 1,
                    "pending": null,
                    "conflict": null,
                    "attachments": [shared_img_json],
                    "source": null
                });
                sqlx::query("INSERT INTO app_settings (id, value_json) VALUES (?, ?)")
                    .bind(format!("gpui.share.{ACCOUNT}.{}", sess.0.as_ref()))
                    .bind(journal.to_string())
                    .execute(services.db.pool())
                    .await
                    .unwrap();
                Ok(())
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
    }

    let scope = Scope {
        account_id: Some(ACCOUNT.into()),
        session_id: Some(session.clone()),
        ..Scope::default()
    };

    // 1. Toggle audio ON; published snapshot contains rewritten sharedAttachmentId for the image.
    let reserve_audio = Mock::given(method("POST"))
        .and(path(format!("/sync/shares/{SHARE_ID}/attachments/reserve")))
        .respond_with({
            let shared_audio_id = shared_audio_id.clone();
            let audio_sha = audio_sha.clone();
            let audio_len = audio_bytes.len();
            move |_: &WireRequest| {
                ResponseTemplate::new(200).set_body_json(json!({
                    "attachmentId": shared_audio_id,
                    "objectKey": format!("{ACCOUNT}/{SHARE_ID}/{shared_audio_id}.sna1"),
                    "objectState": "ready",
                    "filename": "audio.ogg",
                    "contentType": "audio/ogg",
                    "sizeBytes": audio_len,
                    "sha256": audio_sha
                }))
            }
        })
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    let shared_audio_json = json!({
        "id": shared_audio_id,
        "filename": "audio.ogg",
        "contentType": "audio/ogg",
        "sizeBytes": audio_bytes.len(),
        "sha256": audio_sha
    });
    let toggle_put = Mock::given(method("PUT"))
        .and(path(format!("/sync/shares/{SHARE_ID}/snapshot")))
        .respond_with({
            let expected_body = expected_rewritten_doc.clone();
            let shared_img_json = shared_img_json.clone();
            let shared_audio_json = shared_audio_json.clone();
            move |req: &WireRequest| {
                let body: Value = serde_json::from_slice(&req.body).unwrap();
                assert_eq!(body["body"], expected_body);
                ResponseTemplate::new(200).set_body_json(json!({
                    "shareId": SHARE_ID,
                    "schemaVersion": 1,
                    "contentRevision": 2,
                    "accessVersion": 1,
                    "publishedAt": "2026-01-02T00:00:00Z",
                    "title": "Image Note",
                    "body": expected_body,
                    "attachments": [shared_img_json, shared_audio_json],
                    "webEditable": true
                }))
            }
        })
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    cloud
        .toggle_shared_attachment_with_paths(
            scope.clone(),
            local_audio_id,
            true,
            paths,
            test_tus_config(),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    drop(reserve_audio);
    drop(toggle_put);

    // 2. Subsequent CopyLink (which calls Core::publish) sees the exact same rewritten body form
    // and must NOT send a redundant PUT or strip sharedAttachmentId.
    let no_put_when_unchanged = Mock::given(method("PUT"))
        .and(path(format!("/sync/shares/{SHARE_ID}/snapshot")))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount_as_scoped(&server)
        .await;
    let copy_link_rpc = Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/get_session_share_workspace_slug"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
            "workspace_share_slug": "team-notes"
        }])))
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    let _ = cloud
        .share_command(scope.clone(), super::sharing::ShareCommand::CopyLink)
        .await
        .unwrap();
    drop(no_put_when_unchanged);
    drop(copy_link_rpc);

    // 3. Editing local text and running CopyLink publishes the edited body WITH sharedAttachmentId
    // preserved.
    let edited_local_doc = json!({
        "type": "doc",
        "content": [
            {"type": "paragraph", "content": [{"type": "text", "text": "After edit"}]},
            {"type": "image", "attrs": {"attachmentId": local_img_id, "alt": "diagram.png"}}
        ]
    });
    let expected_edited_rewritten = json!({
        "type": "doc",
        "content": [
            {"type": "paragraph", "content": [{"type": "text", "text": "After edit"}]},
            {"type": "image", "attrs": {"sharedAttachmentId": shared_img_id}}
        ]
    });
    {
        let sess = session.clone();
        runtime
            .submit(move |services| async move {
                sqlx::query(
                    "UPDATE session_documents SET body = ?
                     WHERE session_id = ? AND kind = 'summary'",
                )
                .bind(edited_local_doc.to_string())
                .bind(sess.0.as_ref())
                .execute(services.db.pool())
                .await
                .unwrap();
                Ok(())
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
    }
    let edited_put = Mock::given(method("PUT"))
        .and(path(format!("/sync/shares/{SHARE_ID}/snapshot")))
        .respond_with({
            let expected_body = expected_edited_rewritten.clone();
            let shared_img_json = shared_img_json.clone();
            let shared_audio_json = shared_audio_json.clone();
            move |req: &WireRequest| {
                let body: Value = serde_json::from_slice(&req.body).unwrap();
                assert_eq!(body["baseRevision"], 2);
                assert_eq!(body["body"], expected_body);
                ResponseTemplate::new(200).set_body_json(json!({
                    "shareId": SHARE_ID,
                    "schemaVersion": 1,
                    "contentRevision": 3,
                    "accessVersion": 1,
                    "publishedAt": "2026-01-03T00:00:00Z",
                    "title": "Image Note",
                    "body": expected_body,
                    "attachments": [shared_img_json, shared_audio_json],
                    "webEditable": true
                }))
            }
        })
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    let copy_link_rpc_2 = Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/get_session_share_workspace_slug"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
            "workspace_share_slug": "team-notes"
        }])))
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    let _ = cloud
        .share_command(scope, super::sharing::ShareCommand::CopyLink)
        .await
        .unwrap();
    drop(edited_put);
    drop(copy_link_rpc_2);

    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn legacy_keep_web_journal_with_inline_attachment_is_not_overwritten_by_copy_link_and_web_edit_toggle_journals_conflict()
 {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: dir.path().join("legacy-keep-web-and-conflict.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let cloud = fixture_cloud(&runtime, &server).await;
    let paths = TransferPaths::new(dir.path().join("cache"), dir.path().join("data"));
    let session = seed_session_with_workspace(&runtime, "Desktop Note").await;

    let local_img_id = Uuid::new_v4().to_string();
    let local_audio_id = Uuid::new_v4().to_string();
    let shared_audio_id = Uuid::new_v4().to_string();
    let audio_bytes = b"OggS-conflict-audio".to_vec();
    let audio_sha = sha256_hex(&audio_bytes);

    let local_doc = json!({
        "type": "doc",
        "content": [
            {"type": "paragraph", "content": [{"type": "text", "text": "Unchanged local draft"}]},
            {"type": "image", "attrs": {"attachmentId": local_img_id, "alt": "photo.png"}}
        ]
    });
    let web_v5_doc = json!({
        "type": "doc",
        "content": [{"type": "paragraph", "content": [{"type": "text", "text": "Collaborator web edit rev 5"}]}]
    });
    let shared_audio_json = json!({
        "id": shared_audio_id,
        "filename": "audio.ogg",
        "contentType": "audio/ogg",
        "sizeBytes": audio_bytes.len(),
        "sha256": audio_sha
    });

    {
        let sess = session.clone();
        let local_doc = local_doc.clone();
        let web_v5_doc = web_v5_doc.clone();
        let local_audio_id = local_audio_id.clone();
        let audio_sha = audio_sha.clone();
        let audio_bytes = audio_bytes.clone();
        let shared_audio_json = shared_audio_json.clone();
        let shared_audio_id = shared_audio_id.clone();
        runtime
            .submit(move |services| async move {
                let session_dir = FsSyncCore::new((*services.vault).clone())
                    .resolve_session_dir(sess.0.as_ref())
                    .unwrap();
                std::fs::create_dir_all(&session_dir).unwrap();
                std::fs::write(session_dir.join("audio.ogg"), &audio_bytes).unwrap();
                let meeting_at: String =
                    sqlx::query_scalar("SELECT created_at FROM sessions WHERE id = ?")
                        .bind(sess.0.as_ref())
                        .fetch_one(services.db.pool())
                        .await
                        .unwrap();
                sqlx::query(
                    "INSERT INTO session_documents (id, session_id, workspace_id, kind, body)
                     VALUES (?, ?, ?, 'summary', ?)",
                )
                .bind(Uuid::new_v4().to_string())
                .bind(sess.0.as_ref())
                .bind(ACCOUNT)
                .bind(local_doc.to_string())
                .execute(services.db.pool())
                .await
                .unwrap();
                sqlx::query(
                    "INSERT INTO session_attachments (
                       id, workspace_id, session_id, filename, relative_path, content_type,
                       size_bytes, sha256, storage_kind, cloud_object_key, cloud_sync_enabled,
                       source_type, source_id
                     ) VALUES (?, ?, ?, 'audio.ogg', 'audio.ogg', 'audio/ogg',
                               ?, ?, 'local_file', '', 0, 'session_audio', 'primary')",
                )
                .bind(&local_audio_id)
                .bind(ACCOUNT)
                .bind(sess.0.as_ref())
                .bind(audio_bytes.len() as i64)
                .bind(&audio_sha)
                .execute(services.db.pool())
                .await
                .unwrap();
                sqlx::query(
                    "INSERT INTO attachment_local_state (attachment_id, session_id, relative_path, availability)
                     VALUES (?, ?, 'audio.ogg', 'present')",
                )
                .bind(&local_audio_id)
                .bind(sess.0.as_ref())
                .execute(services.db.pool())
                .await
                .unwrap();
                // Legacy Keep Web journal: `source` fingerprinted raw `local_doc` (with attachmentId)
                // before rewritten-body fingerprinting existed.
                let legacy_raw_fp = super::sharing::fingerprint(&json!({
                    "title": "Desktop Note",
                    "body": local_doc,
                    "attachmentIds": [shared_audio_id],
                    "participants": [],
                    "meetingAt": meeting_at,
                }));
                let journal = json!({
                    "share_id": SHARE_ID,
                    "workspace_id": ACCOUNT,
                    "revision": 4,
                    "pending": null,
                    "conflict": null,
                    "attachments": [shared_audio_json],
                    "source": legacy_raw_fp
                });
                sqlx::query("INSERT INTO app_settings (id, value_json) VALUES (?, ?)")
                    .bind(format!("gpui.share.{ACCOUNT}.{}", sess.0.as_ref()))
                    .bind(journal.to_string())
                    .execute(services.db.pool())
                    .await
                    .unwrap();
                // Collaborator edited web copy to rev 5, replacing the accepted rev 4 cache row.
                sqlx::query(
                    "INSERT INTO shared_session_cache (
                       share_id, viewer_user_id, workspace_id, session_id, schema_version,
                       content_revision, title, body_json, attachments_json, capability,
                       manage_access, access_version, web_editable,
                       web_edit_base_content_revision, web_edit_base_title, web_edit_base_body_json,
                       published_at
                     ) VALUES (?, ?, ?, ?, 1, 5, 'Web Title Rev 5', ?, ?, 'editor', 1, 1, 1,
                               4, 'Desktop Note', ?, '2026-01-05T00:00:00Z')",
                )
                .bind(SHARE_ID)
                .bind(ACCOUNT)
                .bind(ACCOUNT)
                .bind(sess.0.as_ref())
                .bind(web_v5_doc.to_string())
                .bind(json!([shared_audio_json]).to_string())
                .bind(local_doc.to_string())
                .execute(services.db.pool())
                .await
                .unwrap();
                Ok(())
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
    }

    let scope = Scope {
        account_id: Some(ACCOUNT.into()),
        session_id: Some(session.clone()),
        ..Scope::default()
    };

    // 1. CopyLink recognizes the legacy raw-draft fingerprint and must NOT overwrite the kept web copy.
    let forbid_put = Mock::given(method("PUT"))
        .and(path(format!("/sync/shares/{SHARE_ID}/snapshot")))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount_as_scoped(&server)
        .await;
    let copy_link_rpc = Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/get_session_share_workspace_slug"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
            "workspace_share_slug": "team-notes"
        }])))
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    let _ = cloud
        .share_command(scope.clone(), super::sharing::ShareCommand::CopyLink)
        .await
        .unwrap();
    drop(copy_link_rpc);
    drop(forbid_put);

    // 2. Turning audio off when sync has cached collaborator web edits (rev 5) fetches and
    // journals the conflict snapshot so conflict_review surfaces it immediately.
    let read_v5_rpc = Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/read_my_session_share_snapshot_v2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
            "share_id": SHARE_ID,
            "workspace_id": ACCOUNT,
            "session_id": session.0.as_ref(),
            "schema_version": 1,
            "content_revision": 5,
            "access_version": 1,
            "capability": "editor",
            "manage_access": true,
            "published_at": "2026-01-05T00:00:00Z",
            "title": "Web Title Rev 5",
            "body_json": web_v5_doc,
            "attachments_json": [shared_audio_json],
            "web_editable": true,
            "web_edit_base_content_revision": 4,
            "web_edit_base_title": "Desktop Note",
            "web_edit_base_body_json": local_doc
        }])))
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    let toggle_err = cloud
        .toggle_shared_attachment_with_paths(
            scope.clone(),
            local_audio_id,
            false,
            paths,
            test_tus_config(),
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
    drop(read_v5_rpc);
    assert!(matches!(toggle_err, ServiceError::Conflict));

    let review = cloud
        .conflict_review(scope)
        .await
        .unwrap()
        .expect("conflict_review must surface the journaled web edit conflict");
    assert_eq!(review.remote_revision, 5);
    assert_eq!(review.remote_title, "Web Title Rev 5");

    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn delete_only_pass_removes_opted_out_backup_and_507_upload_reports_terminal_failure() {
    let server = MockServer::start().await;
    let recovery_key = RecoveryKey::generate().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: dir.path().join("delete-only-and-507.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let cloud = fixture_cloud(&runtime, &server).await;
    cloud
        .set_test_workspace_key(ACCOUNT, &recovery_key)
        .unwrap();

    let session_id = seed_session_with_workspace(&runtime, "Opt Out & 507").await;
    let vault = dir.path().join("vault");
    let paths = TransferPaths::new(dir.path().join("cache"), dir.path().join("data"));
    let runner = AttachmentSyncRunner::with_paths(cloud.clone(), vault.clone(), paths);

    // 1. Seed one pending upload (must be skipped in DeleteOnly mode) and one opted-out backup
    //    (must be deleted in DeleteOnly mode).
    let up_body = b"pending-upload-payload";
    let up_saved = FsSyncCore::new(vault.clone())
        .attachment_save(session_id.0.as_ref(), up_body, "upload.pdf")
        .unwrap();
    let up_att_id = Uuid::new_v4().to_string();
    let up_rel = format!("attachments/{}", up_saved.attachment_id);
    let up_sha = sha256_hex(up_body);

    let del_body = b"downgraded-opt-out-payload";
    let del_saved = FsSyncCore::new(vault.clone())
        .attachment_save(session_id.0.as_ref(), del_body, "remove-me.pdf")
        .unwrap();
    let del_att_id = Uuid::new_v4().to_string();
    let del_key = format!("{ACCOUNT}/{}.anb1", Uuid::new_v4());
    let del_rel = format!("attachments/{}", del_saved.attachment_id);
    let del_sha = sha256_hex(del_body);

    {
        let sess = session_id.clone();
        let up_att = up_att_id.clone();
        let up_rel_copy = up_rel.clone();
        let up_sha_copy = up_sha.clone();
        let del_att = del_att_id.clone();
        let del_key_copy = del_key.clone();
        let del_rel_copy = del_rel.clone();
        let del_sha_copy = del_sha.clone();
        runtime
            .submit(move |services| async move {
                sqlx::query(
                    "INSERT INTO session_attachments (
                       id, workspace_id, session_id, filename, relative_path, content_type,
                       size_bytes, sha256, storage_kind, cloud_object_key, cloud_sync_enabled,
                       source_type, source_id
                     ) VALUES
                       (?, ?, ?, 'upload.pdf', ?, 'application/pdf', ?, ?, 'local_file', '', 1, 'note_upload', 'upload.pdf'),
                       (?, ?, ?, 'remove-me.pdf', ?, 'application/pdf', ?, ?, 'private_cloud', ?, 1, 'note_upload', 'remove-me.pdf')",
                )
                .bind(&up_att)
                .bind(ACCOUNT)
                .bind(sess.0.as_ref())
                .bind(&up_rel_copy)
                .bind(up_body.len() as i64)
                .bind(&up_sha_copy)
                .bind(&del_att)
                .bind(ACCOUNT)
                .bind(sess.0.as_ref())
                .bind(&del_rel_copy)
                .bind(del_body.len() as i64)
                .bind(&del_sha_copy)
                .bind(&del_key_copy)
                .execute(services.db.pool())
                .await
                .unwrap();
                sqlx::query(
                    "INSERT INTO attachment_local_state (attachment_id, session_id, relative_path, availability)
                     VALUES
                       (?, ?, ?, 'present'),
                       (?, ?, ?, 'present')",
                )
                .bind(&up_att)
                .bind(sess.0.as_ref())
                .bind(&up_rel_copy)
                .bind(&del_att)
                .bind(sess.0.as_ref())
                .bind(&del_rel_copy)
                .execute(services.db.pool())
                .await
                .unwrap();
                Ok(())
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
    }

    assert!(
        set_attachment_cloud_sync_enabled(&runtime, session_id.clone(), del_att_id.clone(), false)
            .await
            .unwrap()
    );

    let mock_delete = Mock::given(method("POST"))
        .and(path("/sync/attachment-backups/delete"))
        .respond_with(|req: &WireRequest| {
            let body: serde_json::Value = req.body_json().unwrap();
            ResponseTemplate::new(200).set_body_json(json!({
                "objectKey": body["objectKey"],
                "attachmentRef": body["attachmentRef"],
                "versionRef": body["versionRef"],
                "deleteRequestId": body["deleteRequestId"],
                "deleteFenceId": "fence-delete-only-1",
                "deleteGeneration": 1,
                "deleteNotBefore": "2026-11-30T00:00:00Z"
            }))
        })
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    let forbid_reserve = Mock::given(method("POST"))
        .and(path("/sync/attachment-backups/reserve"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount_as_scoped(&server)
        .await;

    let delete_report = runner
        .run_pass_with_mode(
            AttachmentSyncPassMode::DeleteOnly,
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(delete_report.processed, 1);
    assert_eq!(delete_report.deleted, 1);
    assert_eq!(delete_report.uploaded, 0);
    assert_eq!(delete_report.failed, 0);
    drop(mock_delete);
    drop(forbid_reserve);

    let cleared_key: String = {
        let del_att = del_att_id.clone();
        runtime
            .read(CancellationToken::new(), move |services| async move {
                Ok(sqlx::query_scalar(
                    "SELECT cloud_object_key FROM session_attachments WHERE id = ?",
                )
                .bind(&del_att)
                .fetch_one(services.db.pool())
                .await
                .unwrap())
            })
            .unwrap()
            .receive()
            .await
            .unwrap()
    };
    assert!(
        cleared_key.is_empty(),
        "DeleteOnly pass must finish removing opted-out cloud backup"
    );

    // 2. Full pass hitting HTTP 507 on upload reserve persists terminal `failed` and reports
    //    `report.failed == 1` so the watcher wakes open editors to render `Failed`.
    let mock_507 = Mock::given(method("POST"))
        .and(path("/sync/attachment-backups/reserve"))
        .respond_with(ResponseTemplate::new(507).set_body_json(json!({
            "error": { "code": "storage_quota_exceeded" }
        })))
        .expect(1)
        .mount_as_scoped(&server)
        .await;

    let fail_report = runner.run_pass(&CancellationToken::new()).await.unwrap();
    assert_eq!(fail_report.processed, 1);
    assert_eq!(fail_report.uploaded, 0);
    assert_eq!(fail_report.failed, 1);
    drop(mock_507);

    let job_phase: String = {
        let up_att = up_att_id.clone();
        runtime
            .read(CancellationToken::new(), move |services| async move {
                Ok(sqlx::query_scalar(
                    "SELECT phase FROM attachment_transfer_jobs
                     WHERE attachment_id = ? AND direction = 'upload'",
                )
                .bind(&up_att)
                .fetch_one(services.db.pool())
                .await
                .unwrap())
            })
            .unwrap()
            .receive()
            .await
            .unwrap()
    };
    assert_eq!(job_phase, "failed");

    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn paused_sync_set_enabled_false_retains_delete_only_cleanup_without_restarting_replica() {
    use super::calls::{CloudCalls, SyncCommand};

    let server = MockServer::start().await;
    let recovery_key = RecoveryKey::generate().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: dir.path().join("paused-sync-delete-only.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let store = Arc::new(MemoryStore::default());
    store
        .write(
            format!("fixture:{ACCOUNT}:recovery"),
            recovery_key.expose_code(),
        )
        .await
        .unwrap();
    let cloud = fixture_cloud_with_store(&runtime, &server, store.clone()).await;
    cloud
        .set_test_workspace_key(ACCOUNT, &recovery_key)
        .unwrap();
    assert!(cloud.e2ee_unlocked());

    let session_id = seed_session_with_workspace(&runtime, "Paused Sync Cleanup").await;
    let vault = dir.path().join("vault");
    let paths = TransferPaths::new(dir.path().join("cache"), dir.path().join("data"));

    let seed_backed_up = |name: &'static str, body: &'static [u8]| {
        let runtime = runtime.clone();
        let vault = vault.clone();
        let session_id = session_id.clone();
        async move {
            let saved = FsSyncCore::new(vault)
                .attachment_save(session_id.0.as_ref(), body, name)
                .unwrap();
            let att_id = Uuid::new_v4().to_string();
            let obj_key = format!("{ACCOUNT}/{}.anb1", Uuid::new_v4());
            let rel = format!("attachments/{}", saved.attachment_id);
            let sha = sha256_hex(body);
            let att_copy = att_id.clone();
            let key_copy = obj_key.clone();
            let rel_copy = rel.clone();
            let sess_copy = session_id.clone();
            runtime
                .submit(move |services| async move {
                    sqlx::query(
                        "INSERT INTO session_attachments (
                           id, workspace_id, session_id, filename, relative_path, content_type,
                           size_bytes, sha256, storage_kind, cloud_object_key, cloud_sync_enabled,
                           source_type, source_id
                         ) VALUES (?, ?, ?, ?, ?, 'application/pdf', ?, ?, 'private_cloud', ?, 1, 'note_upload', ?)",
                    )
                    .bind(&att_copy)
                    .bind(ACCOUNT)
                    .bind(sess_copy.0.as_ref())
                    .bind(name)
                    .bind(&rel_copy)
                    .bind(body.len() as i64)
                    .bind(&sha)
                    .bind(&key_copy)
                    .bind(name)
                    .execute(services.db.pool())
                    .await
                    .unwrap();
                    sqlx::query(
                        "INSERT INTO attachment_local_state (attachment_id, session_id, relative_path, availability)
                         VALUES (?, ?, ?, 'present')",
                    )
                    .bind(&att_copy)
                    .bind(sess_copy.0.as_ref())
                    .bind(&rel_copy)
                    .execute(services.db.pool())
                    .await
                    .unwrap();
                    Ok(())
                })
                .unwrap()
                .receive()
                .await
                .unwrap();
            att_id
        }
    };

    let att_first = seed_backed_up("paused-first.pdf", b"first-paused-pdf").await;
    let att_cold = seed_backed_up("paused-cold.pdf", b"cold-restart-paused-pdf").await;

    // Also seed a pending upload that must stay untouched while Cloud Sync is paused.
    let pending_body = b"pending-upload-while-paused";
    let pending_saved = FsSyncCore::new(vault.clone())
        .attachment_save(session_id.0.as_ref(), pending_body, "skip-upload.pdf")
        .unwrap();
    let pending_att_id = Uuid::new_v4().to_string();
    let pending_rel = format!("attachments/{}", pending_saved.attachment_id);
    let pending_sha = sha256_hex(pending_body);
    {
        let sess = session_id.clone();
        let att = pending_att_id.clone();
        let rel = pending_rel.clone();
        let sha = pending_sha.clone();
        runtime
            .submit(move |services| async move {
                sqlx::query(
                    "INSERT INTO session_attachments (
                       id, workspace_id, session_id, filename, relative_path, content_type,
                       size_bytes, sha256, storage_kind, cloud_object_key, cloud_sync_enabled,
                       source_type, source_id
                     ) VALUES (?, ?, ?, 'skip-upload.pdf', ?, 'application/pdf', ?, ?, 'local_file', '', 1, 'note_upload', 'skip-upload.pdf')",
                )
                .bind(&att)
                .bind(ACCOUNT)
                .bind(sess.0.as_ref())
                .bind(&rel)
                .bind(pending_body.len() as i64)
                .bind(&sha)
                .execute(services.db.pool())
                .await
                .unwrap();
                sqlx::query(
                    "INSERT INTO attachment_local_state (attachment_id, session_id, relative_path, availability)
                     VALUES (?, ?, ?, 'present')",
                )
                .bind(&att)
                .bind(sess.0.as_ref())
                .bind(&rel)
                .execute(services.db.pool())
                .await
                .unwrap();
                Ok(())
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
    }

    // Pause Cloud Sync through the real settings command.
    cloud.sync(SyncCommand::SetEnabled(false)).await.unwrap();
    assert!(!cloud.e2ee_unlocked());
    let state = cloud.sync_state().await.unwrap();
    assert!(!state.enabled);
    assert!(!state.status.running);
    assert!(!state.status.configured);

    // Watcher mode selection must still select DeleteOnly when paused.
    let (sync_pref, mode) =
        crate::application::attachment_sync::resolve_pass_mode(&cloud, false, true).await;
    assert_eq!(sync_pref, Some(false));
    assert_eq!(mode, Some(AttachmentSyncPassMode::DeleteOnly));

    // Opt out of the first backed-up PDF while Cloud Sync is paused.
    assert!(
        set_attachment_cloud_sync_enabled(&runtime, session_id.clone(), att_first.clone(), false)
            .await
            .unwrap()
    );

    let forbid_credentials = Mock::given(method("POST"))
        .and(path("/sync/replica/credentials"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount_as_scoped(&server)
        .await;
    let forbid_reserve = Mock::given(method("POST"))
        .and(path("/sync/attachment-backups/reserve"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount_as_scoped(&server)
        .await;
    let mock_delete = Mock::given(method("POST"))
        .and(path("/sync/attachment-backups/delete"))
        .respond_with(|req: &WireRequest| {
            let body: serde_json::Value = req.body_json().unwrap();
            ResponseTemplate::new(200).set_body_json(json!({
                "objectKey": body["objectKey"],
                "attachmentRef": body["attachmentRef"],
                "versionRef": body["versionRef"],
                "deleteRequestId": body["deleteRequestId"],
                "deleteFenceId": "fence-paused-delete",
                "deleteGeneration": 1,
                "deleteNotBefore": "2026-11-30T00:00:00Z"
            }))
        })
        .expect(2)
        .mount_as_scoped(&server)
        .await;

    let runner = AttachmentSyncRunner::with_paths(cloud.clone(), vault.clone(), paths.clone());
    let report = runner
        .run_pass_with_mode(mode.unwrap(), &CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(report.deleted, 1);
    assert_eq!(report.uploaded, 0);
    assert!(!cloud.e2ee_unlocked());
    let after_state = cloud.sync_state().await.unwrap();
    assert!(!after_state.enabled);
    assert!(!after_state.status.running);
    assert!(!after_state.status.configured);

    let first_key: String = {
        let att_first = att_first.clone();
        runtime
            .read(CancellationToken::new(), move |services| async move {
                Ok(sqlx::query_scalar(
                    "SELECT cloud_object_key FROM session_attachments WHERE id = ?",
                )
                .bind(&att_first)
                .fetch_one(services.db.pool())
                .await
                .unwrap())
            })
            .unwrap()
            .receive()
            .await
            .unwrap()
    };
    assert!(first_key.is_empty());

    // Simulate a cold restart while Cloud Sync is already paused (fresh CloudServices with empty
    // hook & empty in-memory attachment key cache): opting out must unlock the personal key from
    // the keychain on demand without starting replication or hitting /sync/replica/credentials.
    let cold_cloud = fixture_cloud_with_store(&runtime, &server, store).await;
    assert!(!cold_cloud.e2ee_unlocked());
    assert!(
        set_attachment_cloud_sync_enabled(&runtime, session_id.clone(), att_cold.clone(), false)
            .await
            .unwrap()
    );
    let cold_runner = AttachmentSyncRunner::with_paths(cold_cloud.clone(), vault, paths);
    let cold_report = cold_runner
        .run_pass_with_mode(
            AttachmentSyncPassMode::DeleteOnly,
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(cold_report.deleted, 1);
    assert_eq!(cold_report.uploaded, 0);
    assert!(!cold_cloud.e2ee_unlocked());
    let cold_state = cold_cloud.sync_state().await.unwrap();
    assert!(!cold_state.status.running);
    assert!(!cold_state.status.configured);
    drop(mock_delete);
    drop(forbid_reserve);
    drop(forbid_credentials);

    let cold_key: String = runtime
        .read(CancellationToken::new(), move |services| async move {
            Ok(
                sqlx::query_scalar("SELECT cloud_object_key FROM session_attachments WHERE id = ?")
                    .bind(&att_cold)
                    .fetch_one(services.db.pool())
                    .await
                    .unwrap(),
            )
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert!(cold_key.is_empty());

    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn delete_only_completes_preservation_download_then_removes_remote_backup() {
    let server = MockServer::start().await;
    let recovery_key = RecoveryKey::generate().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: dir.path().join("delete-only-preservation.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let cloud = fixture_cloud(&runtime, &server).await;
    cloud
        .set_test_workspace_key(ACCOUNT, &recovery_key)
        .unwrap();

    let session_id = seed_session_with_workspace(&runtime, "Preservation DeleteOnly").await;
    let vault = dir.path().join("vault");
    let paths = TransferPaths::new(dir.path().join("cache"), dir.path().join("data"));
    let runner = AttachmentSyncRunner::with_paths(cloud.clone(), vault.clone(), paths);

    let plaintext = b"%PDF-1.7 preservation payload that user moved before delete ran".to_vec();
    let plaintext_sha = sha256_hex(&plaintext);
    let saved = FsSyncCore::new(vault.clone())
        .attachment_save(session_id.0.as_ref(), &plaintext, "contract.pdf")
        .unwrap();
    let att_id = Uuid::new_v4().to_string();
    let object_id = Uuid::new_v4().to_string();
    let object_key = format!("{ACCOUNT}/{object_id}.anb1");
    let relative = format!("attachments/{}", saved.attachment_id);

    // Seal a real E2EE ciphertext blob so the preservation download verifies & decrypts cleanly.
    let ws_key = recovery_key.workspace_key(ACCOUNT).unwrap();
    let context = anlg_e2ee::AttachmentBlobContext::new(ACCOUNT, &att_id, &object_id).unwrap();
    let expected_plain =
        anlg_attachment_sync_core::plaintext_metadata(&plaintext_sha, plaintext.len() as i64)
            .unwrap();
    let sealed_path = dir.path().join("sealed-preservation.anb1");
    let (blob_meta, guard) = anlg_attachment_sync_core::seal_attachment_to_cache(
        ws_key,
        context,
        std::path::PathBuf::from(&saved.path),
        sealed_path.clone(),
        expected_plain,
    )
    .await
    .unwrap();
    guard.disarm();
    let ciphertext = std::fs::read(&sealed_path).unwrap();
    let cipher_sha = blob_meta.ciphertext.sha256_hex();
    let cipher_size = blob_meta.ciphertext.size_bytes;

    // Also seed a cloud-only attachment with cloud_sync_enabled = 1 that must NOT be hydrated.
    let other_att_id = Uuid::new_v4().to_string();
    let other_obj_key = format!("{ACCOUNT}/{}.anb1", Uuid::new_v4());
    {
        let sess = session_id.clone();
        let att = att_id.clone();
        let rel = relative.clone();
        let sha = plaintext_sha.clone();
        let key = object_key.clone();
        let other_att = other_att_id.clone();
        let other_key = other_obj_key.clone();
        let plaintext_len = plaintext.len() as i64;
        runtime
            .submit(move |services| async move {
                sqlx::query(
                    "INSERT INTO session_attachments (
                       id, workspace_id, session_id, filename, relative_path, content_type,
                       size_bytes, sha256, storage_kind, cloud_object_key, cloud_sync_enabled,
                       source_type, source_id
                     ) VALUES
                       (?, ?, ?, 'contract.pdf', ?, 'application/pdf', ?, ?, 'private_cloud', ?, 1, 'note_upload', 'contract.pdf'),
                       (?, ?, ?, 'other.pdf', 'attachments/other.pdf', 'application/pdf', ?, ?, 'private_cloud', ?, 1, 'note_upload', 'other.pdf')",
                )
                .bind(&att)
                .bind(ACCOUNT)
                .bind(sess.0.as_ref())
                .bind(&rel)
                .bind(plaintext_len)
                .bind(&sha)
                .bind(&key)
                .bind(&other_att)
                .bind(ACCOUNT)
                .bind(sess.0.as_ref())
                .bind(plaintext_len)
                .bind(&sha)
                .bind(&other_key)
                .execute(services.db.pool())
                .await
                .unwrap();
                sqlx::query(
                    "INSERT INTO attachment_local_state (attachment_id, session_id, relative_path, availability)
                     VALUES (?, ?, ?, 'present')",
                )
                .bind(&att)
                .bind(sess.0.as_ref())
                .bind(&rel)
                .execute(services.db.pool())
                .await
                .unwrap();
                Ok(())
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
    }

    // Opt out while local file is recorded present, then move/delete local file before delete runs.
    assert!(
        set_attachment_cloud_sync_enabled(&runtime, session_id.clone(), att_id.clone(), false)
            .await
            .unwrap()
    );
    std::fs::remove_file(&saved.path).unwrap();
    assert!(!std::path::Path::new(&saved.path).exists());

    let download_path = format!("/storage/v1/object/sign/attachment-backups/{object_key}");
    let signed_download_url = format!("{}{download_path}?token=preserve-dl", server.uri());

    let mock_cancel = Mock::given(method("POST"))
        .and(path("/sync/attachment-backups/delete/cancel"))
        .respond_with(|req: &WireRequest| {
            let body: serde_json::Value = req.body_json().unwrap();
            ResponseTemplate::new(200).set_body_json(body)
        })
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    let mock_download_grant = Mock::given(method("POST"))
        .and(path("/sync/attachment-backups/download"))
        .and(body_json(json!({ "objectKey": object_key })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "objectId": object_id,
            "objectKey": object_key,
            "ciphertextSizeBytes": cipher_size,
            "ciphertextSha256": cipher_sha,
            "formatVersion": 1,
            "signedUrl": signed_download_url,
            "expiresAt": "2099-01-01T00:00:00Z"
        })))
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    let mock_blob_get = Mock::given(method("GET"))
        .and(path(download_path))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(ciphertext))
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    let mock_delete = Mock::given(method("POST"))
        .and(path("/sync/attachment-backups/delete"))
        .respond_with(|req: &WireRequest| {
            let body: serde_json::Value = req.body_json().unwrap();
            ResponseTemplate::new(200).set_body_json(json!({
                "objectKey": body["objectKey"],
                "attachmentRef": body["attachmentRef"],
                "versionRef": body["versionRef"],
                "deleteRequestId": body["deleteRequestId"],
                "deleteFenceId": "fence-after-preserve",
                "deleteGeneration": 1,
                "deleteNotBefore": "2026-11-30T00:00:00Z"
            }))
        })
        .expect(1)
        .mount_as_scoped(&server)
        .await;

    let report = runner
        .run_pass_with_mode(
            AttachmentSyncPassMode::DeleteOnly,
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(report.restored.len(), 1);
    assert_eq!(report.restored[0].attachment_id, att_id);
    assert_eq!(report.deleted, 1);
    assert_eq!(report.failed, 0);
    drop(mock_cancel);
    drop(mock_download_grant);
    drop(mock_blob_get);
    drop(mock_delete);

    // Local file is restored with exact plaintext bytes and remote backup is cleared.
    assert_eq!(std::fs::read(&saved.path).unwrap(), plaintext);
    let (storage_kind, remaining_key, availability): (String, String, String) = {
        let att_id = att_id.clone();
        runtime
            .read(CancellationToken::new(), move |services| async move {
                Ok(sqlx::query_as(
                    "SELECT a.storage_kind, a.cloud_object_key, l.availability
                     FROM session_attachments AS a
                     JOIN attachment_local_state AS l ON l.attachment_id = a.id
                     WHERE a.id = ?",
                )
                .bind(&att_id)
                .fetch_one(services.db.pool())
                .await
                .unwrap())
            })
            .unwrap()
            .receive()
            .await
            .unwrap()
    };
    assert_eq!(storage_kind, "local_file");
    assert!(remaining_key.is_empty());
    assert_eq!(availability, "present");

    // General enabled cloud-only attachment was NOT touched by DeleteOnly.
    let other_jobs: i64 = runtime
        .read(CancellationToken::new(), move |services| async move {
            Ok(sqlx::query_scalar(
                "SELECT COUNT(*) FROM attachment_transfer_jobs WHERE attachment_id = ?",
            )
            .bind(&other_att_id)
            .fetch_one(services.db.pool())
            .await
            .unwrap())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!(other_jobs, 0);

    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn session_audio_restore_publication_waits_for_session_audio_lock() {
    let server = MockServer::start().await;
    let recovery_key = RecoveryKey::generate().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: dir.path().join("session-audio-restore-lock.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let cloud = fixture_cloud(&runtime, &server).await;
    cloud
        .set_test_workspace_key(ACCOUNT, &recovery_key)
        .unwrap();

    let session_id = seed_session_with_workspace(&runtime, "Audio Restore Lock").await;
    let vault = dir.path().join("vault");
    let session_dir = vault.join("sessions").join(session_id.0.as_ref());
    std::fs::create_dir_all(&session_dir).unwrap();
    let old_mp3 = session_dir.join("audio.mp3");
    let restored_wav = session_dir.join("audio.wav");
    std::fs::write(&old_mp3, b"ID3-old-mp3").unwrap();

    let activities = crate::meeting::retention::Activities::default();
    let paths = TransferPaths::new(dir.path().join("cache"), dir.path().join("data"));
    let runner = AttachmentSyncRunner::with_paths(cloud.clone(), vault.clone(), paths)
        .with_session_audio_locks(activities.session_audio_locks());

    let wav_plaintext = b"RIFF-serialized-replacement-wav".to_vec();
    let wav_sha = sha256_hex(&wav_plaintext);
    let att_id = format!("session-audio:{}", session_id.0);
    let object_id = Uuid::new_v4().to_string();
    let object_key = format!("{ACCOUNT}/{object_id}.anb1");
    let source_wav = dir.path().join("source.wav");
    std::fs::write(&source_wav, &wav_plaintext).unwrap();
    let ws_key = recovery_key.workspace_key(ACCOUNT).unwrap();
    let context = anlg_e2ee::AttachmentBlobContext::new(ACCOUNT, &att_id, &object_id).unwrap();
    let expected_plain =
        anlg_attachment_sync_core::plaintext_metadata(&wav_sha, wav_plaintext.len() as i64)
            .unwrap();
    let sealed_path = dir.path().join("sealed-audio.anb1");
    let (blob_meta, guard) = anlg_attachment_sync_core::seal_attachment_to_cache(
        ws_key,
        context,
        source_wav,
        sealed_path.clone(),
        expected_plain,
    )
    .await
    .unwrap();
    guard.disarm();
    let ciphertext = std::fs::read(&sealed_path).unwrap();
    let cipher_sha = blob_meta.ciphertext.sha256_hex();
    let cipher_size = blob_meta.ciphertext.size_bytes;

    {
        let sess = session_id.clone();
        let att = att_id.clone();
        let sha = wav_sha.clone();
        let key = object_key.clone();
        let wav_len = wav_plaintext.len() as i64;
        runtime
            .submit(move |services| async move {
                sqlx::query(
                    "INSERT INTO session_attachments (
                       id, workspace_id, session_id, filename, relative_path, content_type,
                       size_bytes, sha256, storage_kind, cloud_object_key, cloud_sync_enabled,
                       source_type, source_id
                     ) VALUES (
                       ?, ?, ?, 'audio.wav', 'audio.wav', 'audio/wav',
                       ?, ?, 'private_cloud', ?, 1, 'session_audio', 'primary'
                     )",
                )
                .bind(&att)
                .bind(ACCOUNT)
                .bind(sess.0.as_ref())
                .bind(wav_len)
                .bind(&sha)
                .bind(&key)
                .execute(services.db.pool())
                .await
                .unwrap();
                Ok(())
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
    }

    let download_path = format!("/storage/v1/object/sign/attachment-backups/{object_key}");
    let signed_download_url = format!("{}{download_path}?token=audio-lock", server.uri());
    let (blob_served_tx, blob_served_rx) = tokio::sync::oneshot::channel::<()>();
    let blob_served_tx = Arc::new(std::sync::Mutex::new(Some(blob_served_tx)));

    let _mock_grant = Mock::given(method("POST"))
        .and(path("/sync/attachment-backups/download"))
        .and(body_json(json!({ "objectKey": object_key })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "objectId": object_id,
            "objectKey": object_key,
            "ciphertextSizeBytes": cipher_size,
            "ciphertextSha256": cipher_sha,
            "formatVersion": 1,
            "signedUrl": signed_download_url,
            "expiresAt": "2099-01-01T00:00:00Z"
        })))
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    let _mock_blob = Mock::given(method("GET"))
        .and(path(download_path))
        .respond_with(move |_req: &WireRequest| {
            if let Some(tx) = blob_served_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
            ResponseTemplate::new(200).set_body_bytes(ciphertext.clone())
        })
        .expect(1)
        .mount_as_scoped(&server)
        .await;

    // Hold the session audio lock (as retention does during fencing + unlink) while the download
    // runs; restore must download/decrypt without blocking, then wait at the commit lock before
    // publishing audio.wav.
    let retention_guard = activities.lock_session_audio(session_id.0.as_ref()).await;
    let restore_task = tokio::spawn({
        let runner = runner.clone();
        async move { runner.run_pass(&CancellationToken::new()).await }
    });
    tokio::time::timeout(Duration::from_secs(5), blob_served_rx)
        .await
        .unwrap()
        .unwrap();
    // Long enough for the restore to commit if the retention lock didn't hold it.
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert!(
        !restore_task.is_finished(),
        "session_audio restore commit must wait while retention holds the session audio lock"
    );
    assert!(
        !restored_wav.exists(),
        "audio.wav must not be published before the session audio lock is released"
    );

    // Retention finishes unlinking the old MP3 and releases the lock.
    std::fs::remove_file(&old_mp3).unwrap();
    drop(retention_guard);

    let report = tokio::time::timeout(Duration::from_secs(5), restore_task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(report.restored.len(), 1);
    assert_eq!(report.restored[0].relative_path, "audio.wav");
    assert!(!old_mp3.exists());
    assert_eq!(std::fs::read(&restored_wav).unwrap(), wav_plaintext);

    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn opt_out_of_retention_evicted_audio_preserves_cloud_backup_in_full_and_delete_only_modes() {
    let server = MockServer::start().await;
    let recovery_key = RecoveryKey::generate().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: dir.path().join("opt-out-retention-evicted.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let cloud = fixture_cloud(&runtime, &server).await;
    cloud
        .set_test_workspace_key(ACCOUNT, &recovery_key)
        .unwrap();

    let session_id = seed_session_with_workspace(&runtime, "Evicted Opt-Out").await;
    let vault = dir.path().join("vault");
    let paths = TransferPaths::new(dir.path().join("cache"), dir.path().join("data"));
    let runner = AttachmentSyncRunner::with_paths(cloud.clone(), vault.clone(), paths);

    let sha = sha256_hex(b"ID3-retention-evicted-audio");
    let att_id = format!("session-audio:{}", session_id.0);
    let object_key = format!("{ACCOUNT}/{}.anb1", Uuid::new_v4());
    {
        let sess = session_id.clone();
        let att = att_id.clone();
        let sha_clone = sha.clone();
        let key_clone = object_key.clone();
        runtime
            .submit(move |services| async move {
                sqlx::query(
                    "INSERT INTO session_attachments (
                       id, workspace_id, session_id, filename, relative_path, content_type,
                       size_bytes, sha256, storage_kind, cloud_object_key, cloud_sync_enabled,
                       source_type, source_id
                     ) VALUES (
                       ?, ?, ?, 'audio.mp3', 'audio.mp3', 'audio/mpeg',
                       27, ?, 'private_cloud', ?, 1, 'session_audio', 'primary'
                     )",
                )
                .bind(&att)
                .bind(ACCOUNT)
                .bind(sess.0.as_ref())
                .bind(&sha_clone)
                .bind(&key_clone)
                .execute(services.db.pool())
                .await
                .unwrap();
                sqlx::query(
                    "INSERT INTO attachment_local_state (
                       attachment_id, session_id, relative_path, availability, absent_sha256
                     ) VALUES (?, ?, 'audio.mp3', 'absent', ?)",
                )
                .bind(&att)
                .bind(sess.0.as_ref())
                .bind(&sha_clone)
                .execute(services.db.pool())
                .await
                .unwrap();
                Ok(())
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
    }

    // Opting out of retention-evicted audio must not enqueue any download or delete job, so both
    // Full and DeleteOnly passes perform zero network transfers (no mocks mounted) and leave the
    // cloud backup and eviction marker intact.
    assert!(
        set_attachment_cloud_sync_enabled(&runtime, session_id.clone(), att_id.clone(), false)
            .await
            .unwrap()
    );
    let full_report = runner
        .run_pass_with_mode(AttachmentSyncPassMode::Full, &CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(full_report.processed, 0);
    assert!(full_report.restored.is_empty());
    assert_eq!(full_report.deleted, 0);

    // Also verify a pre-existing stale queued disabled-download job is cleanly retired in
    // DeleteOnly mode rather than stranding `Removing` forever.
    {
        let sess = session_id.clone();
        let att = att_id.clone();
        let sha_clone = sha.clone();
        let key_clone = object_key.clone();
        runtime
            .submit(move |services| async move {
                sqlx::query(
                    "INSERT INTO attachment_transfer_jobs (
                       id, attachment_id, session_id, workspace_id, direction,
                       expected_sha256, expected_size_bytes, object_key, phase
                     ) VALUES ('stale-evicted-dl', ?, ?, ?, 'download', ?, 27, ?, 'queued')",
                )
                .bind(&att)
                .bind(sess.0.as_ref())
                .bind(ACCOUNT)
                .bind(&sha_clone)
                .bind(&key_clone)
                .execute(services.db.pool())
                .await
                .unwrap();
                Ok(())
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
    }
    let delete_only_report = runner
        .run_pass_with_mode(
            AttachmentSyncPassMode::DeleteOnly,
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(delete_only_report.processed, 0);
    assert!(delete_only_report.restored.is_empty());

    let (stored_key, avail, absent_sha, pending_jobs): (String, String, String, i64) = {
        let att = att_id.clone();
        runtime
            .read(CancellationToken::new(), move |services| async move {
                let (key, avail, absent): (String, String, String) = sqlx::query_as(
                    "SELECT a.cloud_object_key, l.availability, l.absent_sha256
                     FROM session_attachments AS a
                     JOIN attachment_local_state AS l ON l.attachment_id = a.id
                     WHERE a.id = ?",
                )
                .bind(&att)
                .fetch_one(services.db.pool())
                .await
                .unwrap();
                let pending: i64 = sqlx::query_scalar(
                    "SELECT COUNT(*) FROM attachment_transfer_jobs
                     WHERE attachment_id = ? AND phase <> 'completed'",
                )
                .bind(&att)
                .fetch_one(services.db.pool())
                .await
                .unwrap();
                Ok((key, avail, absent, pending))
            })
            .unwrap()
            .receive()
            .await
            .unwrap()
    };
    assert_eq!(stored_key, object_key);
    assert_eq!(avail, "absent");
    assert_eq!(absent_sha, sha);
    assert_eq!(pending_jobs, 0);
    assert!(
        !vault
            .join("sessions")
            .join(session_id.0.as_ref())
            .join("audio.mp3")
            .exists()
    );

    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn delete_guard_cancels_server_delete_and_preserves_backup_when_retention_evicts_audio_in_flight()
 {
    let server = MockServer::start().await;
    let recovery_key = RecoveryKey::generate().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: dir.path().join("delete-guard-retention-race.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let cloud = fixture_cloud(&runtime, &server).await;
    cloud
        .set_test_workspace_key(ACCOUNT, &recovery_key)
        .unwrap();

    let session_id = seed_session_with_workspace(&runtime, "Delete Guard Retention Race").await;
    let vault = dir.path().join("vault");
    let session_dir = vault.join("sessions").join(session_id.0.as_ref());
    std::fs::create_dir_all(&session_dir).unwrap();
    let audio_bytes = b"ID3-audio-evicted-during-schedule-delete".to_vec();
    let audio_sha = sha256_hex(&audio_bytes);
    let audio_path = session_dir.join("audio.mp3");
    std::fs::write(&audio_path, &audio_bytes).unwrap();

    let activities = crate::meeting::retention::Activities::default();
    let paths = TransferPaths::new(dir.path().join("cache"), dir.path().join("data"));
    let runner = AttachmentSyncRunner::with_paths(cloud.clone(), vault.clone(), paths.clone())
        .with_session_audio_locks(activities.session_audio_locks());

    let att_id = format!("session-audio:{}", session_id.0);
    let object_key = format!("{ACCOUNT}/{}.anb1", Uuid::new_v4());
    {
        let sess = session_id.clone();
        let att = att_id.clone();
        let sha = audio_sha.clone();
        let key = object_key.clone();
        let len = audio_bytes.len() as i64;
        runtime
            .submit(move |services| async move {
                sqlx::query(
                    "INSERT INTO session_attachments (
                       id, workspace_id, session_id, filename, relative_path, content_type,
                       size_bytes, sha256, storage_kind, cloud_object_key, cloud_sync_enabled,
                       source_type, source_id
                     ) VALUES (
                       ?, ?, ?, 'audio.mp3', 'audio.mp3', 'audio/mpeg',
                       ?, ?, 'private_cloud', ?, 1, 'session_audio', 'primary'
                     )",
                )
                .bind(&att)
                .bind(ACCOUNT)
                .bind(sess.0.as_ref())
                .bind(len)
                .bind(&sha)
                .bind(&key)
                .execute(services.db.pool())
                .await
                .unwrap();
                sqlx::query(
                    "INSERT INTO attachment_local_state (attachment_id, session_id, relative_path, availability)
                     VALUES (?, ?, 'audio.mp3', 'present')",
                )
                .bind(&att)
                .bind(sess.0.as_ref())
                .execute(services.db.pool())
                .await
                .unwrap();
                Ok(())
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
    }

    assert!(
        set_attachment_cloud_sync_enabled(&runtime, session_id.clone(), att_id.clone(), false)
            .await
            .unwrap()
    );

    let (delete_hit_tx, delete_hit_rx) = tokio::sync::oneshot::channel::<()>();
    let delete_hit_tx = Arc::new(std::sync::Mutex::new(Some(delete_hit_tx)));
    let scheduled_request = Arc::new(std::sync::Mutex::new(Value::Null));
    let scheduled_request_for_mock = scheduled_request.clone();
    let mock_delete = Mock::given(method("POST"))
        .and(path("/sync/attachment-backups/delete"))
        .respond_with(move |req: &WireRequest| {
            let body: Value = req.body_json().unwrap();
            *scheduled_request_for_mock.lock().unwrap() = body.clone();
            if let Some(tx) = delete_hit_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
            ResponseTemplate::new(200)
                .set_delay(Duration::from_millis(80))
                .set_body_json(json!({
                    "objectKey": body["objectKey"],
                    "attachmentRef": body["attachmentRef"],
                    "versionRef": body["versionRef"],
                    "deleteRequestId": body["deleteRequestId"],
                    "deleteFenceId": "fence-retention-race",
                    "deleteGeneration": 1,
                    "deleteNotBefore": "2026-11-30T00:00:00Z"
                }))
        })
        .expect(1)
        .mount_as_scoped(&server)
        .await;

    // First cancel attempt fails transiently (503) so we verify the guard, cloud backup,
    // absence marker, and retryable delete job are all preserved until cancel succeeds.
    let mock_cancel_transient = Mock::given(method("POST"))
        .and(path("/sync/attachment-backups/delete/cancel"))
        .respond_with(ResponseTemplate::new(503).set_body_json(json!({
            "error": { "code": "service_unavailable" }
        })))
        .expect(1)
        .mount_as_scoped(&server)
        .await;

    let delete_task = tokio::spawn({
        let runner = runner.clone();
        async move { runner.run_pass(&CancellationToken::new()).await }
    });

    // Wait until `schedule_delete` is in flight, then run retention eviction under the shared
    // session audio lock and hold the lock briefly so `commit_delete_guard` must serialize on it.
    tokio::time::timeout(Duration::from_secs(5), delete_hit_rx)
        .await
        .unwrap()
        .unwrap();
    let retention_guard = activities.lock_session_audio(session_id.0.as_ref()).await;
    {
        let sess = session_id.clone();
        let sha = audio_sha.clone();
        runtime
            .submit(move |services| async move {
                anlg_db_app::begin_session_audio_unlink(services.db.pool(), sess.0.as_ref(), &sha)
                    .await
                    .unwrap();
                Ok(())
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
    }
    std::fs::remove_file(&audio_path).unwrap();
    {
        let sess = session_id.clone();
        let sha = audio_sha.clone();
        runtime
            .submit(move |services| async move {
                anlg_db_app::finish_session_audio_unlink(services.db.pool(), sess.0.as_ref(), &sha)
                    .await
                    .unwrap();
                Ok(())
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
    }
    // Long enough for the delete to commit if the retention lock didn't hold it.
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert!(
        !delete_task.is_finished(),
        "commit_delete_guard must wait while retention holds the session audio lock"
    );
    drop(retention_guard);

    let report_first = tokio::time::timeout(Duration::from_secs(5), delete_task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(report_first.deleted, 0);
    assert_eq!(report_first.failed, 0);
    drop(mock_delete);
    drop(mock_cancel_transient);

    // Local audio stays absent, cloud backup and retention marker stay intact, and the delete job
    // stays retryable with its sealed guard preserved on disk.
    assert!(
        !audio_path.exists(),
        "commit_delete_guard must not resurrect retention-evicted audio.mp3"
    );
    let (storage_kind, cloud_key, avail, absent_sha, pending_unlink, job_phase, guard_id): (
        String,
        String,
        String,
        String,
        i64,
        String,
        String,
    ) = {
        let att = att_id.clone();
        runtime
            .read(CancellationToken::new(), move |services| async move {
                let (kind, key, avail, absent, pending): (String, String, String, String, i64) =
                    sqlx::query_as(
                        "SELECT a.storage_kind, a.cloud_object_key, l.availability,
                                l.absent_sha256, l.pending_unlink
                         FROM session_attachments AS a
                         JOIN attachment_local_state AS l ON l.attachment_id = a.id
                         WHERE a.id = ?",
                    )
                    .bind(&att)
                    .fetch_one(services.db.pool())
                    .await
                    .unwrap();
                let (phase, cache_id): (String, String) = sqlx::query_as(
                    "SELECT phase, cache_id FROM attachment_transfer_jobs
                     WHERE attachment_id = ? AND direction = 'delete'",
                )
                .bind(&att)
                .fetch_one(services.db.pool())
                .await
                .unwrap();
                Ok((kind, key, avail, absent, pending, phase, cache_id))
            })
            .unwrap()
            .receive()
            .await
            .unwrap()
    };
    assert_eq!(storage_kind, "private_cloud");
    assert_eq!(cloud_key, object_key);
    assert_eq!(avail, "absent");
    assert_eq!(absent_sha, audio_sha);
    assert_eq!(pending_unlink, 0);
    assert_eq!(job_phase, "retry_wait");
    assert!(!guard_id.is_empty());
    let guard_path =
        anlg_attachment_sync_core::delete_guard_path(&paths.delete_guard_root(), &guard_id)
            .unwrap();
    assert!(
        guard_path.is_file(),
        "sealed delete guard must stay on disk while cancel_delete is retrying"
    );

    // Retry once the backoff elapses: runner must cancel the exact server delete request without
    // re-scheduling deletion, retire the delete job, clean up the guard, and keep the backup.
    {
        let att = att_id.clone();
        runtime
            .submit(move |services| async move {
                sqlx::query(
                    "UPDATE attachment_transfer_jobs
                     SET next_attempt_at = '2000-01-01T00:00:00.000Z'
                     WHERE attachment_id = ? AND direction = 'delete'",
                )
                .bind(&att)
                .execute(services.db.pool())
                .await
                .unwrap();
                Ok(())
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
    }
    let expected_cancel_body = scheduled_request.lock().unwrap().clone();
    let forbid_reschedule = Mock::given(method("POST"))
        .and(path("/sync/attachment-backups/delete"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount_as_scoped(&server)
        .await;
    let mock_cancel_ok = Mock::given(method("POST"))
        .and(path("/sync/attachment-backups/delete/cancel"))
        .and(body_json(expected_cancel_body.clone()))
        .respond_with(ResponseTemplate::new(200).set_body_json(expected_cancel_body))
        .expect(1)
        .mount_as_scoped(&server)
        .await;

    let report_retry = runner.run_pass(&CancellationToken::new()).await.unwrap();
    assert_eq!(report_retry.processed, 1);
    assert_eq!(report_retry.deleted, 0);
    assert_eq!(report_retry.failed, 0);
    drop(forbid_reschedule);
    drop(mock_cancel_ok);

    assert!(!audio_path.exists());
    assert!(
        !guard_path.exists(),
        "sealed delete guard must be cleaned up after cancel_delete succeeds"
    );
    let (storage_kind, cloud_key, avail, absent_sha, job_phase, remaining_cache_id): (
        String,
        String,
        String,
        String,
        String,
        String,
    ) = {
        let att = att_id.clone();
        runtime
            .read(CancellationToken::new(), move |services| async move {
                let (kind, key, avail, absent): (String, String, String, String) = sqlx::query_as(
                    "SELECT a.storage_kind, a.cloud_object_key, l.availability, l.absent_sha256
                     FROM session_attachments AS a
                     JOIN attachment_local_state AS l ON l.attachment_id = a.id
                     WHERE a.id = ?",
                )
                .bind(&att)
                .fetch_one(services.db.pool())
                .await
                .unwrap();
                let (phase, cache_id): (String, String) = sqlx::query_as(
                    "SELECT phase, cache_id FROM attachment_transfer_jobs
                     WHERE attachment_id = ? AND direction = 'delete'",
                )
                .bind(&att)
                .fetch_one(services.db.pool())
                .await
                .unwrap();
                Ok((kind, key, avail, absent, phase, cache_id))
            })
            .unwrap()
            .receive()
            .await
            .unwrap()
    };
    assert_eq!(storage_kind, "private_cloud");
    assert_eq!(cloud_key, object_key);
    assert_eq!(avail, "absent");
    assert_eq!(absent_sha, audio_sha);
    assert_eq!(job_phase, "completed");
    assert!(remaining_cache_id.is_empty());

    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn orphan_upload_delete_completes_terminally_on_404_not_found() {
    let server = MockServer::start().await;
    let recovery_key = RecoveryKey::generate().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: dir.path().join("orphan-delete-404.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let cloud = fixture_cloud(&runtime, &server).await;
    cloud
        .set_test_workspace_key(ACCOUNT, &recovery_key)
        .unwrap();

    let session_id = seed_session_with_workspace(&runtime, "Orphan Delete 404").await;
    let vault = dir.path().join("vault");
    let paths = TransferPaths::new(dir.path().join("cache"), dir.path().join("data"));
    let runner = AttachmentSyncRunner::with_paths(cloud.clone(), vault.clone(), paths);

    let sha = sha256_hex(b"unpromoted-orphan-payload");
    let att_optout = Uuid::new_v4().to_string();
    let att_reenabled = Uuid::new_v4().to_string();
    let key_optout = format!("{ACCOUNT}/{}.anb1", Uuid::new_v4());
    let key_reenabled = format!("{ACCOUNT}/{}.anb1", Uuid::new_v4());
    let job_del_id = Uuid::new_v4().to_string();
    let job_cancel_id = Uuid::new_v4().to_string();
    {
        let sess = session_id.clone();
        let sha_clone = sha.clone();
        let att_optout = att_optout.clone();
        let att_reenabled = att_reenabled.clone();
        let key_optout = key_optout.clone();
        let key_reenabled = key_reenabled.clone();
        let job_del_id = job_del_id.clone();
        let job_cancel_id = job_cancel_id.clone();
        runtime
            .submit(move |services| async move {
                sqlx::query(
                    "INSERT INTO session_attachments (
                       id, workspace_id, session_id, filename, relative_path, content_type,
                       size_bytes, sha256, storage_kind, cloud_object_key, cloud_sync_enabled,
                       source_type, source_id
                     ) VALUES
                       (?, ?, ?, 'a.bin', 'attachments/a.bin', 'application/octet-stream',
                        25, ?, 'local_file', '', 0, 'note_upload', 'a.bin'),
                       (?, ?, ?, 'b.bin', 'attachments/b.bin', 'application/octet-stream',
                        25, ?, 'local_file', '', 1, 'note_upload', 'b.bin')",
                )
                .bind(&att_optout)
                .bind(ACCOUNT)
                .bind(sess.0.as_ref())
                .bind(&sha_clone)
                .bind(&att_reenabled)
                .bind(ACCOUNT)
                .bind(sess.0.as_ref())
                .bind(&sha_clone)
                .execute(services.db.pool())
                .await
                .unwrap();
                sqlx::query(
                    "INSERT INTO attachment_local_state (attachment_id, session_id, relative_path, availability)
                     VALUES
                       (?, ?, 'attachments/a.bin', 'present'),
                       (?, ?, 'attachments/b.bin', 'present')",
                )
                .bind(&att_optout)
                .bind(sess.0.as_ref())
                .bind(&att_reenabled)
                .bind(sess.0.as_ref())
                .execute(services.db.pool())
                .await
                .unwrap();
                sqlx::query(
                    "INSERT INTO attachment_transfer_jobs (
                       id, attachment_id, session_id, workspace_id, direction,
                       expected_sha256, expected_size_bytes, object_key, phase
                     ) VALUES
                       (?, ?, ?, ?, 'delete', ?, 25, ?, 'queued'),
                       (?, ?, ?, ?, 'delete', ?, 25, ?, 'queued')",
                )
                .bind(&job_del_id)
                .bind(&att_optout)
                .bind(sess.0.as_ref())
                .bind(ACCOUNT)
                .bind(&sha_clone)
                .bind(&key_optout)
                .bind(&job_cancel_id)
                .bind(&att_reenabled)
                .bind(sess.0.as_ref())
                .bind(ACCOUNT)
                .bind(&sha_clone)
                .bind(&key_reenabled)
                .execute(services.db.pool())
                .await
                .unwrap();
                Ok(())
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
    }

    let mock_delete_404 = Mock::given(method("POST"))
        .and(path("/sync/attachment-backups/delete"))
        .respond_with(ResponseTemplate::new(404).set_body_json(json!({
            "error": { "code": "attachment_backup_not_found" }
        })))
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    // Matches `public.cancel_attachment_backup_deletion`: cancelling a delete request that was
    // never scheduled records a `cancelled` row and returns 200 without looking up the backup.
    let mock_cancel_unscheduled = Mock::given(method("POST"))
        .and(path("/sync/attachment-backups/delete/cancel"))
        .respond_with(|req: &WireRequest| {
            let body: Value = req.body_json().unwrap();
            ResponseTemplate::new(200).set_body_json(body)
        })
        .expect(1)
        .mount_as_scoped(&server)
        .await;

    let report = runner
        .run_pass_with_mode(
            AttachmentSyncPassMode::DeleteOnly,
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(report.processed, 2);
    assert_eq!(report.failed, 0);
    drop(mock_delete_404);
    drop(mock_cancel_unscheduled);

    let phases: Vec<(String, String)> = {
        let job_del_id = job_del_id.clone();
        let job_cancel_id = job_cancel_id.clone();
        runtime
            .read(CancellationToken::new(), move |services| async move {
                Ok(sqlx::query_as(
                    "SELECT id, phase FROM attachment_transfer_jobs
                     WHERE id IN (?, ?)
                     ORDER BY id",
                )
                .bind(&job_del_id)
                .bind(&job_cancel_id)
                .fetch_all(services.db.pool())
                .await
                .unwrap())
            })
            .unwrap()
            .receive()
            .await
            .unwrap()
    };
    assert_eq!(phases.len(), 2);
    assert!(phases.iter().all(|(_, phase)| phase == "completed"));

    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn delete_guard_recovers_retention_evicted_audio_on_cancel_too_late() {
    for retry_cancel_path in [false, true] {
        let server = MockServer::start().await;
        let recovery_key = RecoveryKey::generate().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: dir.path().join("delete-guard-too-late.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();
        let cloud = fixture_cloud(&runtime, &server).await;
        cloud
            .set_test_workspace_key(ACCOUNT, &recovery_key)
            .unwrap();

        let session_id = seed_session_with_workspace(&runtime, "Delete Guard Too Late").await;
        let vault = dir.path().join("vault");
        let session_dir = vault.join("sessions").join(session_id.0.as_ref());
        std::fs::create_dir_all(&session_dir).unwrap();
        let audio_bytes = b"ID3-audio-recovered-from-guard-after-too-late".to_vec();
        let audio_sha = sha256_hex(&audio_bytes);
        let audio_path = session_dir.join("audio.mp3");
        std::fs::write(&audio_path, &audio_bytes).unwrap();

        let activities = crate::meeting::retention::Activities::default();
        let paths = TransferPaths::new(dir.path().join("cache"), dir.path().join("data"));
        let runner = AttachmentSyncRunner::with_paths(cloud.clone(), vault.clone(), paths.clone())
            .with_session_audio_locks(activities.session_audio_locks());

        let att_id = format!("session-audio:{}", session_id.0);
        let object_key = format!("{ACCOUNT}/{}.anb1", Uuid::new_v4());
        {
            let sess = session_id.clone();
            let att = att_id.clone();
            let sha = audio_sha.clone();
            let key = object_key.clone();
            let len = audio_bytes.len() as i64;
            runtime
                .submit(move |services| async move {
                    sqlx::query(
                        "INSERT INTO session_attachments (
                           id, workspace_id, session_id, filename, relative_path, content_type,
                           size_bytes, sha256, storage_kind, cloud_object_key, cloud_sync_enabled,
                           source_type, source_id
                         ) VALUES (
                           ?, ?, ?, 'audio.mp3', 'audio.mp3', 'audio/mpeg',
                           ?, ?, 'private_cloud', ?, 1, 'session_audio', 'primary'
                         )",
                    )
                    .bind(&att)
                    .bind(ACCOUNT)
                    .bind(sess.0.as_ref())
                    .bind(len)
                    .bind(&sha)
                    .bind(&key)
                    .execute(services.db.pool())
                    .await
                    .unwrap();
                    sqlx::query(
                        "INSERT INTO attachment_local_state (attachment_id, session_id, relative_path, availability)
                         VALUES (?, ?, 'audio.mp3', 'present')",
                    )
                    .bind(&att)
                    .bind(sess.0.as_ref())
                    .execute(services.db.pool())
                    .await
                    .unwrap();
                    Ok(())
                })
                .unwrap()
                .receive()
                .await
                .unwrap();
        }

        assert!(
            set_attachment_cloud_sync_enabled(&runtime, session_id.clone(), att_id.clone(), false)
                .await
                .unwrap()
        );

        let (delete_hit_tx, delete_hit_rx) = tokio::sync::oneshot::channel::<()>();
        let delete_hit_tx = Arc::new(std::sync::Mutex::new(Some(delete_hit_tx)));
        let mock_delete = Mock::given(method("POST"))
            .and(path("/sync/attachment-backups/delete"))
            .respond_with(move |req: &WireRequest| {
                let body: Value = req.body_json().unwrap();
                if let Some(tx) = delete_hit_tx.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                ResponseTemplate::new(200)
                    .set_delay(Duration::from_millis(80))
                    .set_body_json(json!({
                        "objectKey": body["objectKey"],
                        "attachmentRef": body["attachmentRef"],
                        "versionRef": body["versionRef"],
                        "deleteRequestId": body["deleteRequestId"],
                        "deleteFenceId": "fence-too-late",
                        "deleteGeneration": 1,
                        "deleteNotBefore": "2026-11-30T00:00:00Z"
                    }))
            })
            .expect(1)
            .mount_as_scoped(&server)
            .await;

        let initial_cancel_response = if retry_cancel_path {
            ResponseTemplate::new(503).set_body_json(json!({
                "error": { "code": "service_unavailable" }
            }))
        } else {
            ResponseTemplate::new(409).set_body_json(json!({
                "error": { "code": "attachment_backup_delete_too_late" }
            }))
        };
        let mock_cancel_initial = Mock::given(method("POST"))
            .and(path("/sync/attachment-backups/delete/cancel"))
            .respond_with(initial_cancel_response)
            .expect(1)
            .mount_as_scoped(&server)
            .await;

        let delete_task = tokio::spawn({
            let runner = runner.clone();
            async move { runner.run_pass(&CancellationToken::new()).await }
        });

        tokio::time::timeout(Duration::from_secs(5), delete_hit_rx)
            .await
            .unwrap()
            .unwrap();
        let retention_guard = activities.lock_session_audio(session_id.0.as_ref()).await;
        {
            let sess = session_id.clone();
            let sha = audio_sha.clone();
            runtime
                .submit(move |services| async move {
                    anlg_db_app::begin_session_audio_unlink(
                        services.db.pool(),
                        sess.0.as_ref(),
                        &sha,
                    )
                    .await
                    .unwrap();
                    Ok(())
                })
                .unwrap()
                .receive()
                .await
                .unwrap();
        }
        std::fs::remove_file(&audio_path).unwrap();
        {
            let sess = session_id.clone();
            let sha = audio_sha.clone();
            runtime
                .submit(move |services| async move {
                    anlg_db_app::finish_session_audio_unlink(
                        services.db.pool(),
                        sess.0.as_ref(),
                        &sha,
                    )
                    .await
                    .unwrap();
                    Ok(())
                })
                .unwrap()
                .receive()
                .await
                .unwrap();
        }
        drop(retention_guard);

        let report_first = tokio::time::timeout(Duration::from_secs(5), delete_task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        drop(mock_delete);
        drop(mock_cancel_initial);

        if retry_cancel_path {
            assert_eq!(report_first.deleted, 0);
            assert_eq!(report_first.failed, 0);
            assert!(!audio_path.exists());

            // Verify guard stays linked on retry_wait before backoff elapses.
            let guard_id: String = {
                let att = att_id.clone();
                runtime
                    .read(CancellationToken::new(), move |services| async move {
                        Ok(sqlx::query_scalar(
                            "SELECT cache_id FROM attachment_transfer_jobs
                             WHERE attachment_id = ? AND direction = 'delete'",
                        )
                        .bind(&att)
                        .fetch_one(services.db.pool())
                        .await
                        .unwrap())
                    })
                    .unwrap()
                    .receive()
                    .await
                    .unwrap()
            };
            assert!(!guard_id.is_empty());
            let guard_path =
                anlg_attachment_sync_core::delete_guard_path(&paths.delete_guard_root(), &guard_id)
                    .unwrap();
            assert!(guard_path.is_file());

            {
                let att = att_id.clone();
                runtime
                    .submit(move |services| async move {
                        sqlx::query(
                            "UPDATE attachment_transfer_jobs
                             SET next_attempt_at = '2000-01-01T00:00:00.000Z'
                             WHERE attachment_id = ? AND direction = 'delete'",
                        )
                        .bind(&att)
                        .execute(services.db.pool())
                        .await
                        .unwrap();
                        Ok(())
                    })
                    .unwrap()
                    .receive()
                    .await
                    .unwrap();
            }

            // On the cancellation-only retry path, server reports `attachment_backup_delete_too_late`.
            // Hold `SessionAudioLocks` briefly to prove recovery serializes on the lock.
            let (cancel_hit_tx, cancel_hit_rx) = tokio::sync::oneshot::channel::<()>();
            let cancel_hit_tx = Arc::new(std::sync::Mutex::new(Some(cancel_hit_tx)));
            let mock_cancel_too_late = Mock::given(method("POST"))
                .and(path("/sync/attachment-backups/delete/cancel"))
                .respond_with(move |_req: &WireRequest| {
                    if let Some(tx) = cancel_hit_tx.lock().unwrap().take() {
                        let _ = tx.send(());
                    }
                    ResponseTemplate::new(409).set_body_json(json!({
                        "error": { "code": "attachment_backup_delete_too_late" }
                    }))
                })
                .expect(1)
                .mount_as_scoped(&server)
                .await;

            let lock_guard = activities.lock_session_audio(session_id.0.as_ref()).await;
            let retry_task = tokio::spawn({
                let runner = runner.clone();
                async move { runner.run_pass(&CancellationToken::new()).await }
            });
            tokio::time::timeout(Duration::from_secs(5), cancel_hit_rx)
                .await
                .unwrap()
                .unwrap();
            // Long enough for the retry to finish if the audio lock didn't hold it.
            tokio::time::sleep(Duration::from_millis(80)).await;
            assert!(
                !retry_task.is_finished(),
                "expired-delete recovery must serialize on SessionAudioLocks"
            );
            drop(lock_guard);

            let report_retry = tokio::time::timeout(Duration::from_secs(5), retry_task)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            drop(mock_cancel_too_late);
            assert_eq!(report_retry.processed, 1);
            assert_eq!(report_retry.deleted, 1);
            assert_eq!(report_retry.failed, 0);
            assert!(
                !guard_path.exists(),
                "sealed delete guard must be cleaned up after recovery commits"
            );
        } else {
            assert_eq!(report_first.processed, 1);
            assert_eq!(report_first.deleted, 1);
            assert_eq!(report_first.failed, 0);
        }

        // In both paths, local audio is recovered from the sealed guard, dead cloud_object_key is
        // cleared, retention absence markers are cleared, the delete job completes cleanly, and
        // no guard file remains on disk.
        assert_eq!(
            std::fs::read(&audio_path).unwrap(),
            audio_bytes,
            "recording must be recovered from delete guard (retry_cancel_path={retry_cancel_path})"
        );
        let remaining_guards: Vec<_> = std::fs::read_dir(paths.delete_guard_root())
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "anb1"))
            .collect();
        assert!(
            remaining_guards.is_empty(),
            "sealed delete guard must be removed after recovery commits (retry_cancel_path={retry_cancel_path})"
        );
        let (storage_kind, cloud_key, avail, absent_sha, pending_unlink, job_phase, cache_id): (
            String,
            String,
            String,
            String,
            i64,
            String,
            String,
        ) = {
            let att = att_id.clone();
            runtime
                .read(CancellationToken::new(), move |services| async move {
                    let (kind, key, avail, absent, pending): (String, String, String, String, i64) =
                        sqlx::query_as(
                            "SELECT a.storage_kind, a.cloud_object_key, l.availability,
                                l.absent_sha256, l.pending_unlink
                         FROM session_attachments AS a
                         JOIN attachment_local_state AS l ON l.attachment_id = a.id
                         WHERE a.id = ?",
                        )
                        .bind(&att)
                        .fetch_one(services.db.pool())
                        .await
                        .unwrap();
                    let (phase, cache_id): (String, String) = sqlx::query_as(
                        "SELECT phase, cache_id FROM attachment_transfer_jobs
                         WHERE attachment_id = ? AND direction = 'delete'",
                    )
                    .bind(&att)
                    .fetch_one(services.db.pool())
                    .await
                    .unwrap();
                    Ok((kind, key, avail, absent, pending, phase, cache_id))
                })
                .unwrap()
                .receive()
                .await
                .unwrap()
        };
        assert_eq!(storage_kind, "local_file");
        assert!(cloud_key.is_empty());
        assert_eq!(avail, "present");
        assert!(absent_sha.is_empty());
        assert_eq!(pending_unlink, 0);
        assert_eq!(job_phase, "completed");
        assert!(cache_id.is_empty());

        runtime.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn recovered_expired_recording_survives_retention_sweep_until_backed_up_or_deleted() {
    let server = MockServer::start().await;
    let recovery_key = RecoveryKey::generate().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: dir.path().join("recovered-retention-exemption.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let cloud = fixture_cloud(&runtime, &server).await;
    cloud
        .set_test_workspace_key(ACCOUNT, &recovery_key)
        .unwrap();

    let session_id = seed_session_with_workspace(&runtime, "Expired Recovered Audio").await;
    let vault = dir.path().join("vault");
    let session_dir = vault.join("sessions").join(session_id.0.as_ref());
    std::fs::create_dir_all(&session_dir).unwrap();
    let audio_bytes = b"ID3-expired-recording-recovered-with-sync-disabled".to_vec();
    let audio_sha = sha256_hex(&audio_bytes);
    let audio_path = session_dir.join("audio.mp3");
    std::fs::write(&audio_path, &audio_bytes).unwrap();

    let activities = crate::meeting::retention::Activities::default();
    let paths = TransferPaths::new(dir.path().join("cache"), dir.path().join("data"));
    let runner = AttachmentSyncRunner::with_paths(cloud.clone(), vault.clone(), paths.clone())
        .with_session_audio_locks(activities.session_audio_locks());

    let att_id = format!("session-audio:{}", session_id.0);
    let old_object_key = format!("{ACCOUNT}/{}.anb1", Uuid::new_v4());
    {
        let sess = session_id.clone();
        let att = att_id.clone();
        let sha = audio_sha.clone();
        let key = old_object_key.clone();
        let len = audio_bytes.len() as i64;
        runtime
            .submit(move |services| async move {
                // Make the session expired under both Days(7) and Never (has transcript words).
                sqlx::query(
                    "UPDATE sessions SET created_at = '2020-01-01T00:00:00.000Z' WHERE id = ?",
                )
                .bind(sess.0.as_ref())
                .execute(services.db.pool())
                .await
                .unwrap();
                sqlx::query(
                    "INSERT INTO transcripts (id, workspace_id, session_id, words_json)
                     VALUES (?, ?, ?, '[{\"text\":\"important\"}]')",
                )
                .bind(Uuid::new_v4().to_string())
                .bind(ACCOUNT)
                .bind(sess.0.as_ref())
                .execute(services.db.pool())
                .await
                .unwrap();
                sqlx::query(
                    "INSERT INTO session_attachments (
                       id, workspace_id, session_id, filename, relative_path, content_type,
                       size_bytes, sha256, storage_kind, cloud_object_key, cloud_sync_enabled,
                       source_type, source_id
                     ) VALUES (
                       ?, ?, ?, 'audio.mp3', 'audio.mp3', 'audio/mpeg',
                       ?, ?, 'private_cloud', ?, 1, 'session_audio', 'primary'
                     )",
                )
                .bind(&att)
                .bind(ACCOUNT)
                .bind(sess.0.as_ref())
                .bind(len)
                .bind(&sha)
                .bind(&key)
                .execute(services.db.pool())
                .await
                .unwrap();
                sqlx::query(
                    "INSERT INTO attachment_local_state (attachment_id, session_id, relative_path, availability)
                     VALUES (?, ?, 'audio.mp3', 'present')",
                )
                .bind(&att)
                .bind(sess.0.as_ref())
                .execute(services.db.pool())
                .await
                .unwrap();
                Ok(())
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
    }

    // Opt out of attachment cloud sync so a remote delete is scheduled with a sealed guard.
    assert!(
        set_attachment_cloud_sync_enabled(&runtime, session_id.clone(), att_id.clone(), false)
            .await
            .unwrap()
    );

    let (delete_hit_tx, delete_hit_rx) = tokio::sync::oneshot::channel::<()>();
    let delete_hit_tx = Arc::new(std::sync::Mutex::new(Some(delete_hit_tx)));
    let mock_delete = Mock::given(method("POST"))
        .and(path("/sync/attachment-backups/delete"))
        .respond_with(move |req: &WireRequest| {
            let body: Value = req.body_json().unwrap();
            if let Some(tx) = delete_hit_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
            ResponseTemplate::new(200)
                .set_delay(Duration::from_millis(300))
                .set_body_json(json!({
                    "objectKey": body["objectKey"],
                    "attachmentRef": body["attachmentRef"],
                    "versionRef": body["versionRef"],
                    "deleteRequestId": body["deleteRequestId"],
                    "deleteFenceId": "fence-retention-exempt",
                    "deleteGeneration": 1,
                    "deleteNotBefore": "2026-11-30T00:00:00Z"
                }))
        })
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    let mock_cancel_too_late = Mock::given(method("POST"))
        .and(path("/sync/attachment-backups/delete/cancel"))
        .respond_with(ResponseTemplate::new(409).set_body_json(json!({
            "error": { "code": "attachment_backup_delete_too_late" }
        })))
        .expect(1)
        .mount_as_scoped(&server)
        .await;

    let delete_task = tokio::spawn({
        let runner = runner.clone();
        async move { runner.run_pass(&CancellationToken::new()).await }
    });

    tokio::time::timeout(Duration::from_secs(5), delete_hit_rx)
        .await
        .unwrap()
        .unwrap();

    // Real retention sweep evicts the expired local recording while the server delete is in flight.
    let now_ms = chrono::Utc::now().timestamp_millis();
    let evicted = crate::meeting::retention::cleanup(
        &runtime,
        vault.clone(),
        activities.clone(),
        crate::meeting::model::Retention::Days(7),
        now_ms,
    )
    .await
    .unwrap();
    assert_eq!(evicted, vec![session_id.clone()]);
    assert!(!audio_path.exists());

    // Delete pass hits `attachment_backup_delete_too_late` and recovers the recording from guard.
    let report = tokio::time::timeout(Duration::from_secs(5), delete_task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    drop(mock_delete);
    drop(mock_cancel_too_late);
    assert_eq!(report.deleted, 1);
    assert_eq!(report.failed, 0);
    assert_eq!(std::fs::read(&audio_path).unwrap(), audio_bytes);

    // With cloud sync still disabled and the session still expired, subsequent real retention
    // sweeps (both Days and Never) must preserve the recovered local copy.
    for policy in [
        crate::meeting::model::Retention::Days(7),
        crate::meeting::model::Retention::Never,
    ] {
        let swept = crate::meeting::retention::cleanup(
            &runtime,
            vault.clone(),
            activities.clone(),
            policy,
            now_ms,
        )
        .await
        .unwrap();
        assert!(
            swept.is_empty(),
            "retention sweep ({policy:?}) must not erase a guard-recovered recording with no cloud backup"
        );
        assert_eq!(std::fs::read(&audio_path).unwrap(), audio_bytes);
    }

    // Re-enabling cloud sync queues a fresh backup upload, but the recording must remain exempt
    // until that backup upload actually commits.
    assert!(
        set_attachment_cloud_sync_enabled(&runtime, session_id.clone(), att_id.clone(), true)
            .await
            .unwrap()
    );
    let swept_before_backup = crate::meeting::retention::cleanup(
        &runtime,
        vault.clone(),
        activities.clone(),
        crate::meeting::model::Retention::Days(7),
        now_ms,
    )
    .await
    .unwrap();
    assert!(swept_before_backup.is_empty());
    assert_eq!(std::fs::read(&audio_path).unwrap(), audio_bytes);

    // Once a fresh cloud backup upload commits, the exemption clears and retention resumes.
    let fresh_object_id = Uuid::new_v4().to_string();
    let fresh_object_key = format!("{ACCOUNT}/{fresh_object_id}.anb1");
    let captured_meta = Arc::new(Mutex::new((String::new(), 0_u64)));
    let mock_reserve = {
        let fresh_object_id = fresh_object_id.clone();
        let fresh_object_key = fresh_object_key.clone();
        let meta = captured_meta.clone();
        Mock::given(method("POST"))
            .and(path("/sync/attachment-backups/reserve"))
            .respond_with(move |req: &WireRequest| {
                let body: Value = req.body_json().unwrap();
                let size = body["ciphertextSizeBytes"].as_u64().unwrap();
                let version_ref = body["versionRef"].as_str().unwrap().to_owned();
                *meta.lock().unwrap() = (version_ref, size);
                ResponseTemplate::new(200).set_body_json(json!({
                    "objectId": fresh_object_id,
                    "objectKey": fresh_object_key,
                    "objectState": "ready",
                    "ciphertextSizeBytes": size,
                    "formatVersion": 1,
                    "ciphertextSha256": "f".repeat(64)
                }))
            })
            .expect(1)
            .mount_as_scoped(&server)
            .await
    };
    let mock_head = Mock::given(method("GET"))
        .and(path_regex(r"^/sync/attachment-backups/head/.+$"))
        .respond_with(ResponseTemplate::new(404))
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    let mock_promote = {
        let fresh_object_key = fresh_object_key.clone();
        let meta = captured_meta.clone();
        Mock::given(method("PUT"))
            .and(path("/sync/attachment-backups/head"))
            .respond_with(move |_req: &WireRequest| {
                let (version_ref, _) = meta.lock().unwrap().clone();
                ResponseTemplate::new(200).set_body_json(json!({
                    "currentObjectKey": fresh_object_key,
                    "currentVersionRef": version_ref,
                    "currentCiphertextSha256": "f".repeat(64),
                    "displacedObjectKey": null,
                    "wasPromoted": true
                }))
            })
            .expect(1)
            .mount_as_scoped(&server)
            .await
    };

    let upload_report = runner.run_pass(&CancellationToken::new()).await.unwrap();
    drop(mock_reserve);
    drop(mock_head);
    drop(mock_promote);
    assert_eq!(upload_report.uploaded, 1);
    assert_eq!(upload_report.failed, 0);

    let (stored_key, exempt_sha): (String, Option<String>) = {
        let att = att_id.clone();
        let sess = session_id.clone();
        runtime
            .read(CancellationToken::new(), move |services| async move {
                let key: String = sqlx::query_scalar(
                    "SELECT cloud_object_key FROM session_attachments WHERE id = ?",
                )
                .bind(&att)
                .fetch_one(services.db.pool())
                .await
                .unwrap();
                let exempt = anlg_db_app::get_session_audio_retention_exempt_sha(
                    services.db.pool(),
                    sess.0.as_ref(),
                )
                .await
                .unwrap();
                Ok((key, exempt))
            })
            .unwrap()
            .receive()
            .await
            .unwrap()
    };
    assert_eq!(stored_key, fresh_object_key);
    assert_eq!(exempt_sha, None);

    let evicted_after_backup = crate::meeting::retention::cleanup(
        &runtime,
        vault,
        activities,
        crate::meeting::model::Retention::Days(7),
        now_ms,
    )
    .await
    .unwrap();
    assert_eq!(evicted_after_backup, vec![session_id]);
    assert!(!audio_path.exists());

    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn fenced_upload_never_enqueues_orphan_delete_for_current_backup() {
    #[derive(Clone, Copy, Debug)]
    enum Scenario {
        /// Fenced while `reserve` returns `current` for the shared reservation key.
        ReserveCurrent,
        /// Retried job already carrying the shared `job.object_key`, fenced while `reserve`
        /// returns `current` for that exact key.
        RetriedJobReserveCurrent,
        /// `reserve` returns `ready` for the shared key; early `head` returns that SAME shared
        /// key and `PUT /head` confirms it to invalidate any pending server delete fence.
        EarlyHeadSharedKey,
        /// `reserve` returns `ready` for the shared key; `promote` returns 409, follow-up `head`
        /// returns that SAME shared key, and confirming `PUT /head` succeeds.
        Conflict409SharedKey,
        /// `reserve` returns `ready` for the shared key; `promote` returns 200 with
        /// `wasPromoted: false` (another device promoted the shared key first).
        PromoteAlreadyCurrentSharedKey,
        /// `reserve` returns `ready` and this attempt's own `promote` directly succeeds
        /// (`wasPromoted: true`) while fenced by local retention absence -> must NOT enqueue
        /// orphan delete so the live backup and any observation-based adopter stay intact.
        DirectPromoteRetentionFenced,
        /// `reserve` returns `ready` and this attempt's own `promote` directly succeeds
        /// (`wasPromoted: true`) while fenced by concurrent opt-out -> must NOT enqueue orphan
        /// delete because another device may already have adopted the `current` key by observation.
        DirectPromoteOptOutFenced,
    }

    for scenario in [
        Scenario::ReserveCurrent,
        Scenario::RetriedJobReserveCurrent,
        Scenario::EarlyHeadSharedKey,
        Scenario::Conflict409SharedKey,
        Scenario::PromoteAlreadyCurrentSharedKey,
        Scenario::DirectPromoteRetentionFenced,
        Scenario::DirectPromoteOptOutFenced,
    ] {
        let server = MockServer::start().await;
        let recovery_key = RecoveryKey::generate().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: dir.path().join("shared-key-upload-fence.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();
        let cloud = fixture_cloud(&runtime, &server).await;
        cloud
            .set_test_workspace_key(ACCOUNT, &recovery_key)
            .unwrap();

        let session_id = seed_session_with_workspace(&runtime, "Shared Key Fence").await;
        let vault = dir.path().join("vault");
        let session_dir = vault.join("sessions").join(session_id.0.as_ref());
        std::fs::create_dir_all(&session_dir).unwrap();
        let audio_bytes = b"ID3-audio-shared-reservation-key".to_vec();
        let audio_sha = sha256_hex(&audio_bytes);
        let audio_path = session_dir.join("audio.mp3");
        std::fs::write(&audio_path, &audio_bytes).unwrap();

        let paths = TransferPaths::new(dir.path().join("cache"), dir.path().join("data"));
        let runner = AttachmentSyncRunner::with_paths(cloud.clone(), vault.clone(), paths);

        let shared_object_id = Uuid::new_v4().to_string();
        let shared_object_key = format!("{ACCOUNT}/{shared_object_id}.anb1");
        let att_id = format!("session-audio:{}", session_id.0);
        {
            let sess = session_id.clone();
            let att = att_id.clone();
            let sha = audio_sha.clone();
            let len = audio_bytes.len() as i64;
            let preseeded_id = matches!(scenario, Scenario::RetriedJobReserveCurrent)
                .then(|| shared_object_id.clone())
                .unwrap_or_default();
            let preseeded_key = matches!(scenario, Scenario::RetriedJobReserveCurrent)
                .then(|| shared_object_key.clone())
                .unwrap_or_default();
            let initial_phase = if matches!(scenario, Scenario::RetriedJobReserveCurrent) {
                "retry_wait"
            } else {
                "queued"
            };
            let initial_attempts =
                i64::from(matches!(scenario, Scenario::RetriedJobReserveCurrent));
            runtime
                .submit(move |services| async move {
                    sqlx::query(
                        "INSERT INTO session_attachments (
                           id, workspace_id, session_id, filename, relative_path, content_type,
                           size_bytes, sha256, storage_kind, cloud_object_key, cloud_sync_enabled,
                           source_type, source_id
                         ) VALUES (
                           ?, ?, ?, 'audio.mp3', 'audio.mp3', 'audio/mpeg',
                           ?, ?, 'local_file', '', 1, 'session_audio', 'primary'
                         )",
                    )
                    .bind(&att)
                    .bind(ACCOUNT)
                    .bind(sess.0.as_ref())
                    .bind(len)
                    .bind(&sha)
                    .execute(services.db.pool())
                    .await
                    .unwrap();
                    sqlx::query(
                        "INSERT INTO attachment_local_state (attachment_id, session_id, relative_path, availability)
                         VALUES (?, ?, 'audio.mp3', 'present')",
                    )
                    .bind(&att)
                    .bind(sess.0.as_ref())
                    .execute(services.db.pool())
                    .await
                    .unwrap();
                    sqlx::query(
                        "INSERT INTO attachment_transfer_jobs (
                           id, attachment_id, session_id, workspace_id, direction,
                           expected_sha256, expected_size_bytes, remote_object_id, object_key,
                           phase, attempt_count, next_attempt_at
                         ) VALUES (?, ?, ?, ?, 'upload', ?, ?, ?, ?, ?, ?, '2000-01-01T00:00:00.000Z')",
                    )
                    .bind(Uuid::new_v4().to_string())
                    .bind(&att)
                    .bind(sess.0.as_ref())
                    .bind(ACCOUNT)
                    .bind(&sha)
                    .bind(len)
                    .bind(&preseeded_id)
                    .bind(&preseeded_key)
                    .bind(initial_phase)
                    .bind(initial_attempts)
                    .execute(services.db.pool())
                    .await
                    .unwrap();
                    Ok(())
                })
                .unwrap()
                .receive()
                .await
                .unwrap();
        }

        let captured_meta = Arc::new(Mutex::new((String::new(), 0_u64)));
        let (fence_hit_tx, fence_hit_rx) = tokio::sync::oneshot::channel::<()>();
        let fence_hit_tx = Arc::new(std::sync::Mutex::new(Some(fence_hit_tx)));

        let reserve_state = match scenario {
            Scenario::ReserveCurrent | Scenario::RetriedJobReserveCurrent => "current",
            Scenario::EarlyHeadSharedKey
            | Scenario::Conflict409SharedKey
            | Scenario::PromoteAlreadyCurrentSharedKey
            | Scenario::DirectPromoteRetentionFenced
            | Scenario::DirectPromoteOptOutFenced => "ready",
        };
        {
            let shared_object_id = shared_object_id.clone();
            let shared_object_key = shared_object_key.clone();
            let meta = captured_meta.clone();
            let fence_tx = fence_hit_tx.clone();
            let fence_during_reserve = matches!(
                scenario,
                Scenario::ReserveCurrent | Scenario::RetriedJobReserveCurrent
            );
            Mock::given(method("POST"))
                .and(path("/sync/attachment-backups/reserve"))
                .respond_with(move |req: &WireRequest| {
                    let body: Value = req.body_json().unwrap();
                    let size = body["ciphertextSizeBytes"].as_u64().unwrap();
                    let version_ref = body["versionRef"].as_str().unwrap().to_owned();
                    *meta.lock().unwrap() = (version_ref, size);
                    let mut response = ResponseTemplate::new(200).set_body_json(json!({
                        "objectId": shared_object_id,
                        "objectKey": shared_object_key,
                        "objectState": reserve_state,
                        "ciphertextSizeBytes": size,
                        "formatVersion": 1,
                        "ciphertextSha256": "f".repeat(64)
                    }));
                    if fence_during_reserve {
                        if let Some(tx) = fence_tx.lock().unwrap().take() {
                            let _ = tx.send(());
                        }
                        response = response.set_delay(Duration::from_millis(80));
                    }
                    response
                })
                .expect(1)
                .mount(&server)
                .await;
        }

        match scenario {
            Scenario::ReserveCurrent | Scenario::RetriedJobReserveCurrent => {
                Mock::given(method("GET"))
                    .and(path_regex(r"^/sync/attachment-backups/head/.+$"))
                    .respond_with(ResponseTemplate::new(200))
                    .expect(0)
                    .mount(&server)
                    .await;
                Mock::given(method("PUT"))
                    .and(path("/sync/attachment-backups/head"))
                    .respond_with(ResponseTemplate::new(200))
                    .expect(0)
                    .mount(&server)
                    .await;
            }
            Scenario::EarlyHeadSharedKey => {
                let shared_key = shared_object_key.clone();
                let shared_key_for_confirm = shared_object_key.clone();
                let meta = captured_meta.clone();
                let meta_for_confirm = captured_meta.clone();
                let fence_tx = fence_hit_tx.clone();
                Mock::given(method("GET"))
                    .and(path_regex(r"^/sync/attachment-backups/head/.+$"))
                    .respond_with(move |_req: &WireRequest| {
                        if let Some(tx) = fence_tx.lock().unwrap().take() {
                            let _ = tx.send(());
                        }
                        let (version_ref, size) = meta.lock().unwrap().clone();
                        ResponseTemplate::new(200)
                            .set_delay(Duration::from_millis(80))
                            .set_body_json(json!({
                                "versionRef": version_ref,
                                "objectKey": shared_key,
                                "ciphertextSha256": "e".repeat(64),
                                "ciphertextSizeBytes": size,
                                "formatVersion": 1
                            }))
                    })
                    .expect(1)
                    .mount(&server)
                    .await;
                Mock::given(method("PUT"))
                    .and(path("/sync/attachment-backups/head"))
                    .respond_with(move |_req: &WireRequest| {
                        let (version_ref, _) = meta_for_confirm.lock().unwrap().clone();
                        ResponseTemplate::new(200).set_body_json(json!({
                            "currentObjectKey": shared_key_for_confirm,
                            "currentVersionRef": version_ref,
                            "currentCiphertextSha256": "f".repeat(64),
                            "displacedObjectKey": null,
                            "wasPromoted": false
                        }))
                    })
                    .expect(1)
                    .mount(&server)
                    .await;
            }
            Scenario::Conflict409SharedKey => {
                let head_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                let promote_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                let shared_key = shared_object_key.clone();
                let shared_key_for_confirm = shared_object_key.clone();
                let meta = captured_meta.clone();
                let meta_for_confirm = captured_meta.clone();
                Mock::given(method("GET"))
                    .and(path_regex(r"^/sync/attachment-backups/head/.+$"))
                    .respond_with(move |_req: &WireRequest| {
                        if head_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                            ResponseTemplate::new(404)
                        } else {
                            let (version_ref, size) = meta.lock().unwrap().clone();
                            ResponseTemplate::new(200).set_body_json(json!({
                                "versionRef": version_ref,
                                "objectKey": shared_key,
                                "ciphertextSha256": "e".repeat(64),
                                "ciphertextSizeBytes": size,
                                "formatVersion": 1
                            }))
                        }
                    })
                    .expect(2)
                    .mount(&server)
                    .await;
                let fence_tx = fence_hit_tx.clone();
                Mock::given(method("PUT"))
                    .and(path("/sync/attachment-backups/head"))
                    .respond_with(move |_req: &WireRequest| {
                        if promote_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                            if let Some(tx) = fence_tx.lock().unwrap().take() {
                                let _ = tx.send(());
                            }
                            ResponseTemplate::new(409)
                                .set_delay(Duration::from_millis(80))
                                .set_body_json(json!({
                                    "error": { "code": "attachment_backup_conflict" }
                                }))
                        } else {
                            let (version_ref, _) = meta_for_confirm.lock().unwrap().clone();
                            ResponseTemplate::new(200).set_body_json(json!({
                                "currentObjectKey": shared_key_for_confirm,
                                "currentVersionRef": version_ref,
                                "currentCiphertextSha256": "f".repeat(64),
                                "displacedObjectKey": null,
                                "wasPromoted": false
                            }))
                        }
                    })
                    .expect(2)
                    .mount(&server)
                    .await;
            }
            Scenario::PromoteAlreadyCurrentSharedKey
            | Scenario::DirectPromoteRetentionFenced
            | Scenario::DirectPromoteOptOutFenced => {
                Mock::given(method("GET"))
                    .and(path_regex(r"^/sync/attachment-backups/head/.+$"))
                    .respond_with(ResponseTemplate::new(404))
                    .expect(1)
                    .mount(&server)
                    .await;
                let shared_key = shared_object_key.clone();
                let meta = captured_meta.clone();
                let fence_tx = fence_hit_tx.clone();
                let was_promoted = matches!(
                    scenario,
                    Scenario::DirectPromoteRetentionFenced | Scenario::DirectPromoteOptOutFenced
                );
                Mock::given(method("PUT"))
                    .and(path("/sync/attachment-backups/head"))
                    .respond_with(move |_req: &WireRequest| {
                        if let Some(tx) = fence_tx.lock().unwrap().take() {
                            let _ = tx.send(());
                        }
                        let (version_ref, _) = meta.lock().unwrap().clone();
                        ResponseTemplate::new(200)
                            .set_delay(Duration::from_millis(80))
                            .set_body_json(json!({
                                "currentObjectKey": shared_key,
                                "currentVersionRef": version_ref,
                                "currentCiphertextSha256": "f".repeat(64),
                                "displacedObjectKey": null,
                                "wasPromoted": was_promoted
                            }))
                    })
                    .expect(1)
                    .mount(&server)
                    .await;
            }
        }

        Mock::given(method("POST"))
            .and(path("/sync/attachment-backups/delete"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&server)
            .await;

        let upload_task = tokio::spawn({
            let runner = runner.clone();
            async move { runner.run_pass(&CancellationToken::new()).await }
        });

        tokio::time::timeout(Duration::from_secs(5), fence_hit_rx)
            .await
            .unwrap()
            .unwrap();
        // Fence the upload while the request is in flight (via opt-out or retention absence).
        if matches!(scenario, Scenario::DirectPromoteOptOutFenced) {
            assert!(
                set_attachment_cloud_sync_enabled(
                    &runtime,
                    session_id.clone(),
                    att_id.clone(),
                    false,
                )
                .await
                .unwrap()
            );
        } else {
            let sess = session_id.clone();
            let sha = audio_sha.clone();
            runtime
                .submit(move |services| async move {
                    anlg_db_app::begin_session_audio_unlink(
                        services.db.pool(),
                        sess.0.as_ref(),
                        &sha,
                    )
                    .await
                    .unwrap();
                    Ok(())
                })
                .unwrap()
                .receive()
                .await
                .unwrap();
        }

        let report = tokio::time::timeout(Duration::from_secs(5), upload_task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(report.processed, 1, "scenario={scenario:?}");
        assert_eq!(report.uploaded, 0, "scenario={scenario:?}");
        assert_eq!(report.deleted, 0, "scenario={scenario:?}");
        assert_eq!(report.failed, 0, "scenario={scenario:?}");

        let (cloud_key, delete_keys): (String, Vec<String>) = {
            let att = att_id.clone();
            runtime
                .read(CancellationToken::new(), move |services| async move {
                    let cloud_key: String = sqlx::query_scalar(
                        "SELECT cloud_object_key FROM session_attachments WHERE id = ?",
                    )
                    .bind(&att)
                    .fetch_one(services.db.pool())
                    .await
                    .unwrap();
                    let delete_keys: Vec<String> = sqlx::query_scalar(
                        "SELECT object_key FROM attachment_transfer_jobs
                         WHERE attachment_id = ? AND direction = 'delete'",
                    )
                    .bind(&att)
                    .fetch_all(services.db.pool())
                    .await
                    .unwrap();
                    Ok((cloud_key, delete_keys))
                })
                .unwrap()
                .receive()
                .await
                .unwrap()
        };
        assert!(cloud_key.is_empty(), "scenario={scenario:?}");
        assert!(
            delete_keys.is_empty(),
            "fenced upload must never enqueue orphan delete for a current backup (scenario={scenario:?}, keys={delete_keys:?})"
        );

        runtime.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn synced_backup_from_other_device_clears_recovered_retention_exemption_and_allows_eviction()
{
    let dir = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: dir.path().join("synced-backup-retention-exempt.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();

    let session_id = seed_session_with_workspace(&runtime, "Recovered Synced Backup").await;
    let vault = dir.path().join("vault");
    let session_dir = vault.join("sessions").join(session_id.0.as_ref());
    std::fs::create_dir_all(&session_dir).unwrap();
    let audio_bytes = b"ID3-audio-recovered-then-backed-up-by-laptop-b".to_vec();
    let audio_sha = sha256_hex(&audio_bytes);
    let other_sha = sha256_hex(b"ID3-different-recording-bytes");
    let audio_path = session_dir.join("audio.mp3");
    std::fs::write(&audio_path, &audio_bytes).unwrap();
    let att_id = format!("session-audio:{}", session_id.0);
    let synced_key = format!("{ACCOUNT}/{}.anb1", Uuid::new_v4());
    let activities = crate::meeting::retention::Activities::default();
    let now_ms = chrono::Utc::now().timestamp_millis();

    // Seed an expired session whose recovered audio holds a durable retention exemption and no
    // cloud backup reference yet.
    {
        let sess = session_id.clone();
        let att = att_id.clone();
        let sha = audio_sha.clone();
        let len = audio_bytes.len() as i64;
        runtime
            .submit(move |services| async move {
                sqlx::query("UPDATE sessions SET created_at = '2020-01-01T00:00:00.000Z' WHERE id = ?")
                    .bind(sess.0.as_ref())
                    .execute(services.db.pool())
                    .await
                    .unwrap();
                sqlx::query(
                    "INSERT INTO session_attachments (
                       id, workspace_id, session_id, filename, relative_path, content_type,
                       size_bytes, sha256, storage_kind, cloud_object_key, cloud_sync_enabled,
                       source_type, source_id
                     ) VALUES (
                       ?, ?, ?, 'audio.mp3', 'audio.mp3', 'audio/mpeg',
                       ?, ?, 'local_file', '', 0, 'session_audio', 'primary'
                     )",
                )
                .bind(&att)
                .bind(ACCOUNT)
                .bind(sess.0.as_ref())
                .bind(len)
                .bind(&sha)
                .execute(services.db.pool())
                .await
                .unwrap();
                sqlx::query(
                    "INSERT INTO attachment_local_state (attachment_id, session_id, relative_path, availability)
                     VALUES (?, ?, 'audio.mp3', 'present')",
                )
                .bind(&att)
                .bind(sess.0.as_ref())
                .execute(services.db.pool())
                .await
                .unwrap();
                let mut tx = services.db.pool().begin_with("BEGIN IMMEDIATE").await.unwrap();
                anlg_db_app::set_session_audio_retention_exempt(&mut tx, sess.0.as_ref(), &sha)
                    .await
                    .unwrap();
                tx.commit().await.unwrap();
                Ok(())
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
    }

    // 1. A synced key with `cloud_sync_enabled = 0` must preserve the exemption and local audio.
    {
        let att = att_id.clone();
        let key = synced_key.clone();
        runtime
            .submit(move |services| async move {
                sqlx::query(
                    "UPDATE session_attachments
                     SET storage_kind = 'private_cloud', cloud_object_key = ?, cloud_sync_enabled = 0
                     WHERE id = ?",
                )
                .bind(&key)
                .bind(&att)
                .execute(services.db.pool())
                .await
                .unwrap();
                anlg_attachment_sync_core::reconcile_transfer_jobs(services.db.pool())
                    .await
                    .unwrap();
                Ok(())
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
    }
    let swept_disabled = crate::meeting::retention::cleanup(
        &runtime,
        vault.clone(),
        activities.clone(),
        crate::meeting::model::Retention::Days(7),
        now_ms,
    )
    .await
    .unwrap();
    assert!(swept_disabled.is_empty());
    assert!(audio_path.exists());

    // 2. A synced backup for a DIFFERENT sha256 must preserve the exemption for the recovered bytes.
    {
        let att = att_id.clone();
        let sha = other_sha.clone();
        let key = synced_key.clone();
        runtime
            .submit(move |services| async move {
                sqlx::query(
                    "UPDATE attachment_transfer_jobs SET phase = 'completed' WHERE attachment_id = ?",
                )
                .bind(&att)
                .execute(services.db.pool())
                .await
                .unwrap();
                sqlx::query(
                    "UPDATE session_attachments
                     SET sha256 = ?, cloud_object_key = ?, cloud_sync_enabled = 1
                     WHERE id = ?",
                )
                .bind(&sha)
                .bind(&key)
                .bind(&att)
                .execute(services.db.pool())
                .await
                .unwrap();
                anlg_attachment_sync_core::reconcile_transfer_jobs(services.db.pool())
                    .await
                    .unwrap();
                Ok(())
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
    }
    let swept_diff_sha = crate::meeting::retention::cleanup(
        &runtime,
        vault.clone(),
        activities.clone(),
        crate::meeting::model::Retention::Days(7),
        now_ms,
    )
    .await
    .unwrap();
    assert!(swept_diff_sha.is_empty());
    assert!(audio_path.exists());

    // 3. Laptop B backs up the exact recovered sha256 and CloudSync applies `cloud_object_key` +
    //    `cloud_sync_enabled = 1` onto Laptop A (without `complete_upload` or
    //    `reconcile_transfer_jobs` running first): retention's own reconciliation clears the
    //    exemption and evicts the local copy.
    {
        let att = att_id.clone();
        let sha = audio_sha.clone();
        let key = synced_key.clone();
        runtime
            .submit(move |services| async move {
                sqlx::query(
                    "UPDATE session_attachments
                     SET sha256 = ?, cloud_object_key = ?, cloud_sync_enabled = 1
                     WHERE id = ?",
                )
                .bind(&sha)
                .bind(&key)
                .bind(&att)
                .execute(services.db.pool())
                .await
                .unwrap();
                Ok(())
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
    }

    let evicted = crate::meeting::retention::cleanup(
        &runtime,
        vault,
        activities,
        crate::meeting::model::Retention::Days(7),
        now_ms,
    )
    .await
    .unwrap();
    assert_eq!(evicted, vec![session_id.clone()]);
    assert!(!audio_path.exists());
    let exempt_after_sweep: Option<String> = {
        let sess = session_id.clone();
        runtime
            .read(CancellationToken::new(), move |services| async move {
                Ok(anlg_db_app::get_session_audio_retention_exempt_sha(
                    services.db.pool(),
                    sess.0.as_ref(),
                )
                .await
                .unwrap())
            })
            .unwrap()
            .receive()
            .await
            .unwrap()
    };
    assert_eq!(exempt_after_sweep, None);

    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn full_pass_backs_up_note_attachments_only_while_sync_is_on_and_retries_after_failure() {
    let server = MockServer::start().await;
    let recovery_key = RecoveryKey::generate().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: dir.path().join("note-attachment-backfill.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let cloud = fixture_cloud(&runtime, &server).await;
    cloud
        .set_test_workspace_key(ACCOUNT, &recovery_key)
        .unwrap();

    let session_id = seed_session_with_workspace(&runtime, "Backfill").await;
    let vault = dir.path().join("vault");
    let paths = TransferPaths::new(dir.path().join("cache"), dir.path().join("data"));
    let runner = AttachmentSyncRunner::with_paths(cloud.clone(), vault.clone(), paths);

    // Five local-only attachments: one in the note, one in the note that was backed up and then
    // removed from backup on this device, a meeting screen capture shown in the note, one taken
    // out of the note whose file name another attachment still carries, and one whose node shows
    // a shared copy instead.
    let mut seeded = Vec::new();
    for name in [
        "in-note.png",
        "opted-out.png",
        "screen.jpg",
        "removed.pdf",
        "shared.pdf",
    ] {
        let body = format!("{name} bytes");
        let saved = FsSyncCore::new(vault.clone())
            .attachment_save(session_id.0.as_ref(), body.as_bytes(), name)
            .unwrap();
        seeded.push((
            Uuid::new_v4().to_string(),
            saved.attachment_id,
            name,
            sha256_hex(body.as_bytes()),
            body.len() as i64,
        ));
    }
    {
        let session = session_id.clone();
        let seeded = seeded.clone();
        runtime
            .submit(move |services| async move {
                let pool = services.db.pool();
                for (id, local_id, name, sha, size) in &seeded {
                    let relative = format!("attachments/{local_id}");
                    sqlx::query(
                        "INSERT INTO session_attachments (
                           id, workspace_id, session_id, filename, relative_path, content_type,
                           size_bytes, sha256, storage_kind, cloud_object_key, cloud_sync_enabled,
                           source_type, source_id
                         ) VALUES (?, ?, ?, ?, ?, 'image/png', ?, ?, 'local_file', '', 0,
                                   'note_upload', ?)",
                    )
                    .bind(id)
                    .bind(ACCOUNT)
                    .bind(session.0.as_ref())
                    .bind(name)
                    .bind(&relative)
                    .bind(size)
                    .bind(sha)
                    .bind(local_id)
                    .execute(pool)
                    .await
                    .unwrap();
                    sqlx::query(
                        "INSERT INTO attachment_local_state (attachment_id, session_id, relative_path, availability)
                         VALUES (?, ?, ?, 'present')",
                    )
                    .bind(id)
                    .bind(session.0.as_ref())
                    .bind(&relative)
                    .execute(pool)
                    .await
                    .unwrap();
                }
                let note = json!({"type": "doc", "content": [
                    {"type": "image", "attrs": {"attachmentId": seeded[0].1}},
                    {"type": "image", "attrs": {"attachmentId": seeded[1].1}},
                    {"type": "image", "attrs": {"attachmentId": seeded[2].1}},
                    {"type": "fileAttachment", "attrs": {
                        "attachmentId": "replacement.pdf", "name": seeded[3].1
                    }},
                    {"type": "fileAttachment", "attrs": {
                        "attachmentId": seeded[4].1, "sharedAttachmentId": "shared-copy"
                    }},
                ]});
                let updated = sqlx::query(
                    "UPDATE session_documents SET body = ? WHERE session_id = ? AND kind = 'note'",
                )
                .bind(note.to_string())
                .bind(session.0.as_ref())
                .execute(pool)
                .await
                .unwrap();
                assert_eq!(updated.rows_affected(), 1);
                sqlx::query(
                    "INSERT INTO session_documents (id, session_id, kind, body_format, body)
                     VALUES (?, ?, 'meeting_screen', 'json', ?)",
                )
                .bind(format!("{}:meeting-screen:{}", session.0, seeded[2].1))
                .bind(session.0.as_ref())
                .bind(json!({"attachment_id": seeded[2].1}).to_string())
                .execute(pool)
                .await
                .unwrap();
                sqlx::query(
                    "INSERT INTO attachment_transfer_jobs (
                       id, attachment_id, session_id, workspace_id, direction,
                       expected_sha256, expected_size_bytes, phase
                     ) VALUES (?, ?, ?, ?, 'upload', ?, ?, 'completed')",
                )
                .bind(Uuid::new_v4().to_string())
                .bind(&seeded[1].0)
                .bind(session.0.as_ref())
                .bind(ACCOUNT)
                .bind(&seeded[1].3)
                .bind(seeded[1].4)
                .execute(pool)
                .await
                .unwrap();
                Ok(())
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
    }
    let set_device_home = |here: bool| {
        runtime
            .submit(move |services| async move {
                sqlx::query(
                    "INSERT OR REPLACE INTO app_settings (id, value_json) VALUES (?, json_quote(?))",
                )
                .bind(anlg_db_app::DEVICE_HOME_SETTING_ID)
                .bind(if here { ACCOUNT } else { "another-home" })
                .execute(services.db.pool())
                .await
                .unwrap();
                Ok(())
            })
            .unwrap()
            .receive()
    };
    let set_sync = |enabled: bool| {
        runtime
            .submit(move |services| async move {
                sqlx::query(
                    "INSERT OR REPLACE INTO app_settings (id, value_json) VALUES ('cloud_sync_enabled', ?)",
                )
                .bind(enabled.to_string())
                .execute(services.db.pool())
                .await
                .unwrap();
                Ok(())
            })
            .unwrap()
            .receive()
    };
    let flags = || {
        let ids: Vec<String> = seeded.iter().map(|(id, ..)| id.clone()).collect();
        runtime
            .read(CancellationToken::new(), move |services| async move {
                let mut flags = Vec::new();
                for id in &ids {
                    let flag: i64 = sqlx::query_scalar(
                        "SELECT cloud_sync_enabled FROM session_attachments WHERE id = ?",
                    )
                    .bind(id)
                    .fetch_one(services.db.pool())
                    .await
                    .unwrap();
                    flags.push(flag);
                }
                Ok(flags)
            })
            .unwrap()
            .receive()
    };
    let quota_exceeded = || {
        Mock::given(method("POST"))
            .and(path("/sync/attachment-backups/reserve"))
            .respond_with(ResponseTemplate::new(507).set_body_json(json!({
                "error": { "code": "storage_quota_exceeded" }
            })))
            .expect(1)
    };

    // Cloud Sync off on this device, as a managed policy sets it: nothing is enabled or sent.
    set_sync(false).await.unwrap();
    let forbid_reserve = Mock::given(method("POST"))
        .and(path("/sync/attachment-backups/reserve"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount_as_scoped(&server)
        .await;
    let off = runner.run_pass(&CancellationToken::new()).await.unwrap();
    assert_eq!(off.queued, 0);
    assert_eq!(flags().await.unwrap(), [0, 0, 0, 0, 0]);

    // Cloud Sync on, but the note lives in the Device home: nothing leaves this computer.
    set_sync(true).await.unwrap();
    set_device_home(true).await.unwrap();
    let device_home = runner.run_pass(&CancellationToken::new()).await.unwrap();
    assert_eq!(device_home.queued, 0);
    assert_eq!(flags().await.unwrap(), [0, 0, 0, 0, 0]);
    set_device_home(false).await.unwrap();
    drop(forbid_reserve);

    // Cloud Sync on: only the attachment in the note is backed up, without anyone clicking.
    // The pass that queues it reports that before any transfer, so open notes show it syncing;
    // the next pass uploads it.
    let full_quota = quota_exceeded().mount_as_scoped(&server).await;
    let first = runner.run_pass(&CancellationToken::new()).await.unwrap();
    assert_eq!((first.queued, first.processed), (1, 0));
    assert_eq!(flags().await.unwrap(), [1, 0, 0, 0, 0]);
    let upload = runner.run_pass(&CancellationToken::new()).await.unwrap();
    assert_eq!((upload.queued, upload.failed), (0, 1));
    drop(full_quota);

    // Retry after a terminal failure reaches the server again; nothing else is picked up.
    assert!(
        set_attachment_cloud_sync_enabled(&runtime, session_id.clone(), seeded[0].0.clone(), true)
            .await
            .unwrap()
    );
    let retry_quota = quota_exceeded().mount_as_scoped(&server).await;
    let retried = runner.run_pass(&CancellationToken::new()).await.unwrap();
    assert_eq!(retried.queued, 0);
    assert_eq!(retried.failed, 1);
    assert_eq!(flags().await.unwrap(), [1, 0, 0, 0, 0]);
    drop(retry_quota);

    // Turning Cloud Sync off while a batch of two uploads runs stops it after the one in flight.
    for (id, ..) in [&seeded[0], &seeded[3]] {
        assert!(
            set_attachment_cloud_sync_enabled(&runtime, session_id.clone(), id.clone(), true)
                .await
                .unwrap()
        );
    }
    let (reserve_hit_tx, reserve_hit_rx) = tokio::sync::oneshot::channel::<()>();
    let reserve_hit_tx = Arc::new(std::sync::Mutex::new(Some(reserve_hit_tx)));
    let slow_quota = Mock::given(method("POST"))
        .and(path("/sync/attachment-backups/reserve"))
        .respond_with(move |_: &WireRequest| {
            if let Some(tx) = reserve_hit_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
            ResponseTemplate::new(507)
                .set_delay(Duration::from_millis(300))
                .set_body_json(json!({ "error": { "code": "storage_quota_exceeded" } }))
        })
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    let batch = tokio::spawn({
        let runner = runner.clone();
        async move { runner.run_pass(&CancellationToken::new()).await }
    });
    tokio::time::timeout(Duration::from_secs(5), reserve_hit_rx)
        .await
        .unwrap()
        .unwrap();
    set_sync(false).await.unwrap();
    let stopped = tokio::time::timeout(Duration::from_secs(5), batch)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(stopped.processed, 1);
    drop(slow_quota);

    runtime.shutdown().await.unwrap();
}
