use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anlg_attachment_sync_core::{TransferPaths, TusUploadConfig};
use anlg_e2ee::RecoveryKey;
use anlg_fs_sync_core::FsSyncCore;
use desktop_runtime::{CancellationToken, Profile, RuntimeHandle, SessionId};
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
    CloudHost, CloudServices,
    attachments::{AttachmentSyncRunner, set_attachment_cloud_sync_enabled},
    auth::SecureStore,
    shared_attachments::{
        SharedAttachmentCacheRunner, SharedAttachmentResolver, clear_preview_attachment_scopes,
        load_session_share_attachments,
    },
    transport::CloudConfig,
};
use crate::product::{services::Scope, sharing::share_audio_item};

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

async fn fixture_cloud(runtime: &RuntimeHandle, server: &MockServer) -> CloudServices {
    let store = Arc::new(MemoryStore::default());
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
    assert!(share_audio_item(&locals, &published).unwrap().included);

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
    assert!(!share_audio_item(&locals, &unshared).unwrap().included);

    runtime.shutdown().await.unwrap();
}
