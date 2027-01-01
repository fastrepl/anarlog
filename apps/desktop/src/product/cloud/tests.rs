use std::{
    collections::HashMap,
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use desktop_runtime::{Profile, RuntimeHandle, ServiceError, SessionId};
use futures::future::BoxFuture;
use serde_json::{Value, json};
use tokio::sync::Mutex;
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{body_json, body_partial_json, method, path, query_param},
};
use zeroize::Zeroizing;

use super::{
    ChannelStore, CloudHost, CloudServices, ConflictDecision, SecretNames, ShareCommand,
    auth::{Auth, SecureStore, ShippingSession},
    sharing::validate_document,
    transport::{CloudConfig, SESSION_EXPIRED, Transport},
};
use crate::product::{
    services::{Action, Mutation, ProductServices, RequestGate, Scope, Surface},
    sharing::GeneralAccess,
};

const ACCOUNT: &str = "180dc97e-633a-4766-9184-799f89db530b";
const SHARE: &str = "73d1e15a-9117-4260-8c78-5081a0c5012e";

#[tokio::test]
async fn shared_note_links_refresh_the_cache_or_claim_an_anonymous_preview() {
    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("shared.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let cloud = fixture_cloud(&runtime, &server, Arc::new(MemoryStore::default())).await;
    let body = json!({"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"日本語 🧑🏽‍💻"}]}]});
    let row = json!({"share_id":SHARE,"workspace_id":ACCOUNT,"session_id":"remote-session","schema_version":1,
        "content_revision":2,"title":"Shared","body_json":body,"attachments_json":[],"capability":"commenter",
        "manage_access":false,"access_version":1,"web_editable":false,"published_at":"2026-01-01T00:00:00Z"});
    let read = Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/read_my_session_share_snapshot_v2"))
        .and(body_json(json!({"p_share_id":SHARE})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([row])))
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    cloud
        .refresh_shared(SHARE.into(), desktop_runtime::CancellationToken::new())
        .await
        .unwrap();
    drop(read);
    let cached = || {
        runtime
            .service(|services| async move {
                Ok(sqlx::query_scalar::<_, String>("SELECT title || ':' || capability FROM shared_session_cache WHERE viewer_user_id = ? AND share_id = ?")
                    .bind(ACCOUNT).bind(SHARE).fetch_optional(services.db.pool()).await.unwrap())
            })
            .unwrap()
    };
    assert_eq!(
        cached().receive().await.unwrap().as_deref(),
        Some("Shared:commenter")
    );
    Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/read_my_session_share_snapshot_v2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .expect(1)
        .mount(&server)
        .await;
    cloud
        .refresh_shared(SHARE.into(), desktop_runtime::CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(cached().receive().await.unwrap(), None);
    Mock::given(method("POST"))
        .and(path("/shared-notes/handoffs/claim"))
        .and(body_partial_json(json!({"requestId":SHARE})))
        .respond_with(ResponseTemplate::new(200).set_body_json(snapshot(1, body.clone())))
        .expect(1)
        .mount(&server)
        .await;
    let preview = cloud
        .claim_preview(SHARE.into(), desktop_runtime::CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(
        (preview.title.as_str(), preview.body),
        ("Web snapshot", body)
    );
    let cancelled = desktop_runtime::CancellationToken::new();
    cancelled.cancel();
    assert!(matches!(
        cloud.claim_preview(SHARE.into(), cancelled).await,
        Err(ServiceError::Cancelled)
    ));
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn only_a_real_sign_out_ends_the_identity_and_only_a_complete_list_confirms_connections() {
    use crate::product::integrations::{Connection, Integrations};

    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("signed-in.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let cloud = fixture_cloud(&runtime, &server, Arc::new(MemoryStore::default())).await;
    let restored = cloud.signed_in();
    assert_eq!(restored.1.as_deref(), Some(ACCOUNT));

    let contacts = json!({"integration_id": "google-contacts", "connection_id": "contacts-1"});
    for (body, usable, complete) in [
        (json!({"connections": []}), 0, true),
        (json!({"connections": [contacts]}), 1, true),
        (Value::Null, 0, false),
        (json!({}), 0, false),
        (json!({"connections": null}), 0, false),
        (json!({"connections": {"0": contacts}}), 0, false),
        (json!({"connections": [contacts, null]}), 1, false),
        (
            json!({"connections": [contacts, {"integration_id": "google-contacts"}]}),
            1,
            false,
        ),
        (
            json!({"connections": [contacts, {"connection_id": "contacts-2"}]}),
            1,
            false,
        ),
        (
            json!({"connections": [{"integration_id": "google-contacts", "connection_id": " "}]}),
            1,
            false,
        ),
        (
            json!({"connections": [{"integration_id": "", "connection_id": "contacts-1"}]}),
            1,
            false,
        ),
    ] {
        let _list = Mock::given(method("GET"))
            .and(path("/nango/connections"))
            .respond_with(ResponseTemplate::new(200).set_body_json(&body))
            .expect(2)
            .mount_as_scoped(&server)
            .await;
        let connections = Integrations::connections(&cloud).await.unwrap();
        assert_eq!(connections.len(), usable, "{body}");
        let list = cloud
            .contacts_request(
                restored.clone(),
                reqwest::Method::GET,
                "/nango/connections",
                None,
            )
            .await
            .unwrap();
        let list = Connection::complete_list(&list);
        assert_eq!(list.is_ok(), complete, "{body}");
    }
    for status in [503, 401] {
        let _refresh = Mock::given(method("POST"))
            .and(path("/auth/v1/token"))
            .respond_with(ResponseTemplate::new(status))
            .expect(1)
            .mount_as_scoped(&server)
            .await;
        assert!(cloud.core.auth.lease(ACCOUNT, true).await.is_err());
        assert_eq!(cloud.signed_in(), restored, "{status}");
    }

    Mock::given(method("POST"))
        .and(path("/auth/v1/logout"))
        .respond_with(ResponseTemplate::new(204))
        .mount(&server)
        .await;
    cloud.core.auth.sign_out().await.unwrap();
    assert_eq!(cloud.signed_in(), (restored.0 + 1, None));
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn calendar_disconnect_requires_confirmed_authenticated_api_response() {
    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("calendar.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let cloud = fixture_cloud(&runtime, &server, Arc::new(MemoryStore::default())).await;
    Mock::given(method("DELETE"))
        .and(path("/nango/connections"))
        .and(body_json(
            json!({"integration_id":"google-calendar","connection_id":"fixture"}),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"status":"ok"})))
        .expect(1)
        .mount(&server)
        .await;
    crate::product::local::calendar::CalendarAuth::disconnect(
        &cloud,
        anlg_calendar::CalendarProviderType::Google,
        "fixture".into(),
        desktop_runtime::CancellationToken::new(),
    )
    .await
    .unwrap();
    runtime.shutdown().await.unwrap();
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

#[tokio::test]
async fn queued_contacts_requests_are_never_sent_with_a_later_sign_in() {
    use crate::product::integrations::Integrations;
    use reqwest::Method;

    const CONNECTIONS: &str = "/nango/connections";
    const LIST: &str = "/nango/google-contacts/list";

    for account in [ACCOUNT, SHARE] {
        let server = MockServer::start().await;
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("queued.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();
        let cloud = fixture_cloud(&runtime, &server, Arc::new(MemoryStore::default())).await;
        for (verb, route, body) in [
            ("POST", "/auth/v1/logout", json!({})),
            (
                "POST",
                "/api/desktop-auth/token",
                json!({"access_token": "handed-off", "refresh_token": "later"}),
            ),
            (
                "POST",
                "/auth/v1/token",
                session_for_account(account, now() + 3600, "later-token"),
            ),
            ("GET", CONNECTIONS, json!({"connections": []})),
            ("DELETE", CONNECTIONS, json!({"status": "ok"})),
            ("POST", LIST, json!({"contacts": []})),
            ("POST", "/nango/session", json!({"mode": "connect"})),
        ] {
            Mock::given(method(verb))
                .and(path(route))
                .respond_with(ResponseTemplate::new(200).set_body_json(body))
                .mount(&server)
                .await;
        }
        let requests = |signed_in: crate::product::integrations::SignedIn| {
            let send = |method, path, body| {
                let response = cloud.contacts_request(signed_in.clone(), method, path, body);
                let sent: BoxFuture<'static, desktop_runtime::Result<()>> =
                    Box::pin(async move { response.await.map(drop) });
                sent
            };
            let connection =
                json!({"integration_id": "google-contacts", "connection_id": "contacts-1"});
            futures::future::join_all([
                send(Method::GET, CONNECTIONS, None),
                send(Method::POST, LIST, Some(connection.clone())),
                send(Method::DELETE, CONNECTIONS, Some(connection)),
                cloud.open_contacts(signed_in.clone(), "connect", None),
            ])
        };
        let sent = async || {
            let requests = server.received_requests().await.unwrap();
            requests
                .iter()
                .filter(|request| request.url.path().starts_with("/nango/"))
                .count()
        };

        let release = desktop_runtime::CancellationToken::new();
        for _ in 0..4 {
            let release = release.clone();
            drop(
                runtime
                    .service(move |_| async move {
                        release.cancelled().await;
                        Ok(())
                    })
                    .unwrap(),
            );
        }
        let mut queued = requests(cloud.signed_in());
        assert!(futures::poll!(&mut queued).is_pending());
        cloud.core.auth.sign_out().await.unwrap();
        let login = cloud.core.auth.begin_sign_in().await.unwrap();
        let state = login
            .query_pairs()
            .find(|(key, _)| key == "desktop_state")
            .unwrap()
            .1
            .to_string();
        let callback = format!("anarlog-dev://auth/callback?code=code&state={state}");
        let auth = &cloud.core.auth;
        auth.deep_link(callback.parse().unwrap()).await.unwrap();
        release.cancel();
        for result in queued.await {
            assert!(
                matches!(result, Err(ServiceError::Conflict)),
                "{account}: {result:?}"
            );
        }
        assert_eq!(sent().await, 0, "{account}");

        for result in requests(cloud.signed_in()).await {
            result.unwrap();
        }
        assert_eq!(sent().await, 4, "{account}");
        runtime.shutdown().await.unwrap();
    }
}

async fn fixture_cloud(
    runtime: &RuntimeHandle,
    server: &MockServer,
    store: Arc<impl SecureStore + 'static>,
) -> CloudServices {
    store
        .write(
            "fixture:session".into(),
            Zeroizing::new(session(now() + 3600, "fixture-token").to_string()),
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

async fn seed_summary(runtime: &RuntimeHandle, body: Value) -> Scope {
    let note = runtime
        .create_note("日本語 😀".into())
        .unwrap()
        .receive()
        .await
        .unwrap();
    let session = note.summary.id;
    let id = session.clone();
    runtime.service(move |services| async move {
        sqlx::query("INSERT INTO workspaces (id, owner_user_id) VALUES (?, ?)").bind(ACCOUNT).bind(ACCOUNT).execute(services.db.pool()).await.unwrap();
        sqlx::query("UPDATE sessions SET workspace_id = ?, owner_user_id = ? WHERE id = ?").bind(ACCOUNT).bind(ACCOUNT).bind(id.0.as_ref()).execute(services.db.pool()).await.unwrap();
        sqlx::query("INSERT INTO session_documents (id, session_id, workspace_id, kind, body) VALUES (?, ?, ?, 'summary', ?)").bind(uuid::Uuid::new_v4().to_string()).bind(id.0.as_ref()).bind(ACCOUNT).bind(body.to_string()).execute(services.db.pool()).await.unwrap();
        Ok(())
    }).unwrap().receive().await.unwrap();
    Scope {
        account_id: Some(ACCOUNT.into()),
        session_id: Some(session),
        ..Scope::default()
    }
}

fn snapshot(revision: u64, body: Value) -> Value {
    json!({"shareId": SHARE, "schemaVersion": 1, "contentRevision": revision, "accessVersion": 1, "publishedAt": "2026-01-01T00:00:00Z", "title": "Web snapshot", "body": body, "attachments": [], "webEditable": false})
}

async fn create_share_rpc(server: &MockServer) {
    Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/create_session_share"))
        .and(body_partial_json(json!({"p_workspace_id": ACCOUNT})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{"share_id": SHARE}])))
        .expect(1)
        .mount(server)
        .await;
}

async fn share_action(
    cloud: &CloudServices,
    scope: &Scope,
    action: Action,
) -> desktop_runtime::Result<crate::product::services::Outcome> {
    cloud
        .perform(
            Surface::Sharing,
            RequestGate::default().next(scope.clone()),
            Mutation {
                operation: super::panels::operation(action, "Fixture operation"),
                fields: Arc::from([]),
            },
        )
        .await
}

#[tokio::test]
async fn a_note_kept_on_this_device_is_never_shared() {
    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("cloud.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let cloud = fixture_cloud(&runtime, &server, Arc::new(MemoryStore::default())).await;
    let document = json!({"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"Plan"}]}]});
    let scope = seed_summary(&runtime, document).await;
    let session = scope.session_id.clone().unwrap();
    runtime
        .service(move |services| async move {
            let device = anlg_db_app::ensure_device_home(services.db.pool())
                .await
                .unwrap();
            sqlx::query("UPDATE sessions SET workspace_id = ? WHERE id = ?")
                .bind(device)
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

    let error = share_action(&cloud, &scope, Action::CreateShare)
        .await
        .unwrap_err();

    assert_eq!(
        error.to_string(),
        "Notes kept on this device can't be shared. Move it to Personal first."
    );
    assert!(server.received_requests().await.unwrap().is_empty());
}

struct KeepOnThisDevice {
    database: std::path::PathBuf,
    session: String,
    device: String,
    moves: Arc<std::sync::Mutex<Vec<String>>>,
    response: ResponseTemplate,
}

impl wiremock::Respond for KeepOnThisDevice {
    fn respond(&self, _: &wiremock::Request) -> ResponseTemplate {
        let (database, session, device) = (
            self.database.clone(),
            self.session.clone(),
            self.device.clone(),
        );
        let moved = std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(async move {
                    let pool = sqlx::SqlitePool::connect_with(
                        sqlx::sqlite::SqliteConnectOptions::new().filename(&database),
                    )
                    .await
                    .unwrap();
                    let moved =
                        anlg_db_app::begin_session_home_move(&pool, &session, &device, false).await;
                    pool.close().await;
                    format!("{moved:?}")
                })
        })
        .join()
        .unwrap();
        self.moves.lock().unwrap().push(moved);
        self.response.clone()
    }
}

#[tokio::test]
async fn a_first_share_and_keeping_the_note_on_this_device_never_both_go_through() {
    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let database = directory.path().join("cloud.sqlite");
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: database.clone(),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let cloud = fixture_cloud(&runtime, &server, Arc::new(MemoryStore::default())).await;
    let document = json!({"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"Plan"}]}]});
    let scope = seed_summary(&runtime, document).await;
    let session = scope.session_id.clone().unwrap();
    let sql = |statement: &'static str| {
        let session = session.clone();
        runtime
            .service(move |services| async move {
                sqlx::query(statement)
                    .bind(ACCOUNT)
                    .bind(session.0.as_ref())
                    .execute(services.db.pool())
                    .await
                    .unwrap();
                Ok(())
            })
            .unwrap()
            .receive()
    };
    let device = runtime
        .service(|services| async move {
            sqlx::query("UPDATE app_settings SET value_json = json_set(value_json, '$.workspace_id', ?) WHERE id = 'cloudsync_workspace_binding'")
                .bind(ACCOUNT)
                .execute(services.db.pool())
                .await
                .unwrap();
            Ok(anlg_db_app::ensure_device_home(services.db.pool()).await.unwrap())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    let journal = |runtime: &RuntimeHandle| {
        let session = session.clone();
        runtime
            .service(move |services| async move {
                let journal: Option<String> =
                    sqlx::query_scalar("SELECT value_json FROM app_settings WHERE id = ?")
                        .bind(format!("gpui.share.{ACCOUNT}.{}", session.0.as_ref()))
                        .fetch_optional(services.db.pool())
                        .await
                        .unwrap();
                Ok(journal)
            })
            .unwrap()
            .receive()
    };
    let moves = Arc::new(std::sync::Mutex::new(Vec::new()));
    let keep_on_this_device = |response: ResponseTemplate| KeepOnThisDevice {
        database: database.clone(),
        session: session.0.to_string(),
        device: device.clone(),
        moves: moves.clone(),
        response,
    };

    sql(
        "INSERT INTO note_home_moves (id, session_id, from_workspace_id, to_workspace_id, phase)
         SELECT 'pending', ?2, ?1, json_extract(value_json, '$'), 'attachments'
         FROM app_settings WHERE id = 'device_home_workspace_id'",
    )
    .await
    .unwrap();
    let error = share_action(&cloud, &scope, Action::CreateShare)
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "Notes kept on this device can't be shared. Move it to Personal first."
    );
    assert!(server.received_requests().await.unwrap().is_empty());
    sql("DELETE FROM note_home_moves WHERE from_workspace_id = ?1 AND session_id = ?2")
        .await
        .unwrap();

    let create = Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/create_session_share"))
        .respond_with(keep_on_this_device(
            ResponseTemplate::new(200).set_body_json(json!([{"share_id": SHARE}])),
        ))
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    let error = share_action(&cloud, &scope, Action::CreateShare)
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "Notes kept on this device can't be shared. Move it to Personal first."
    );
    drop(create);
    assert_eq!(*moves.lock().unwrap(), ["Ok(Moved)"]);
    assert_eq!(journal(&runtime).await.unwrap(), None);
    assert!(
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .all(|request| request.method != wiremock::http::Method::PUT)
    );

    sql("UPDATE sessions SET workspace_id = ?1 WHERE id = ?2")
        .await
        .unwrap();
    create_share_rpc(&server).await;
    Mock::given(method("PUT"))
        .and(path(format!("/sync/shares/{SHARE}/snapshot")))
        .respond_with(keep_on_this_device(ResponseTemplate::new(503)))
        .expect(1)
        .mount(&server)
        .await;
    share_action(&cloud, &scope, Action::CreateShare)
        .await
        .unwrap_err();
    assert_eq!(moves.lock().unwrap()[1], "Err(Shared)");
    assert!(journal(&runtime).await.unwrap().is_some());

    drop(cloud);
    runtime.shutdown().await.unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile { database }).unwrap();
    ready.receive().await.unwrap();
    let id = session.0.to_string();
    let after_restart = runtime
        .service(move |services| async move {
            let moved =
                anlg_db_app::begin_session_home_move(services.db.pool(), &id, &device, true).await;
            let home: String = sqlx::query_scalar("SELECT workspace_id FROM sessions WHERE id = ?")
                .bind(&id)
                .fetch_one(services.db.pool())
                .await
                .unwrap();
            Ok((format!("{moved:?}"), home))
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!(after_restart, ("Err(Shared)".into(), ACCOUNT.into()));
    assert!(journal(&runtime).await.unwrap().is_some());
}

#[tokio::test]
async fn workspace_members_can_share_their_own_notes_but_not_someone_elses() {
    const TEAM: &str = "5b0f2a3c-9d7e-4a51-8f6b-2c1d0e9a8b7c";
    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("cloud.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let cloud = fixture_cloud(&runtime, &server, Arc::new(MemoryStore::default())).await;
    let document = json!({"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"Plan"}]}]});
    let scope = seed_summary(&runtime, document.clone()).await;
    let set_owner = |owner: &'static str| {
        let session = scope.session_id.clone().unwrap();
        runtime
            .service(move |services| async move {
                sqlx::query("UPDATE sessions SET workspace_id = ?, owner_user_id = ? WHERE id = ?")
                    .bind(TEAM)
                    .bind(owner)
                    .bind(session.0.as_ref())
                    .execute(services.db.pool())
                    .await
                    .unwrap();
                Ok(())
            })
            .unwrap()
            .receive()
    };
    runtime
        .service(|services| async move {
            sqlx::query("INSERT INTO workspaces (id, owner_user_id, kind) VALUES (?, 'someone-else', 'shared')")
                .bind(TEAM).execute(services.db.pool()).await.unwrap();
            sqlx::query("INSERT INTO workspace_memberships (id, workspace_id, user_id, role) VALUES ('m', ?, ?, 'member')")
                .bind(TEAM).bind(ACCOUNT).execute(services.db.pool()).await.unwrap();
            Ok(())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    set_owner("someone-else").await.unwrap();
    let error = share_action(&cloud, &scope, Action::CreateShare)
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "This account does not own this meeting");
    set_owner(ACCOUNT).await.unwrap();
    Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/create_session_share"))
        .and(body_partial_json(json!({"p_workspace_id": TEAM})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{"share_id": SHARE}])))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(path(format!("/sync/shares/{SHARE}/snapshot")))
        .respond_with(ResponseTemplate::new(200).set_body_json(snapshot(1, document)))
        .expect(1)
        .mount(&server)
        .await;
    share_action(&cloud, &scope, Action::CreateShare)
        .await
        .unwrap();
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn publication_conflicts_preserve_drafts_and_require_explicit_review_after_reopen() {
    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let profile = Profile {
        database: directory.path().join("cloud.sqlite"),
    };
    let (runtime, ready) = RuntimeHandle::start(profile.clone()).unwrap();
    ready.receive().await.unwrap();
    let store = Arc::new(MemoryStore::default());
    let cloud = fixture_cloud(&runtime, &server, store.clone()).await;
    let document =
        json!({"type":"doc","content":[{"type":"futureWidget","attrs":{"opaque":"秘密 🧑🏽‍💻"}}]});
    let scope = seed_summary(&runtime, document.clone()).await;
    create_share_rpc(&server).await;
    Mock::given(method("PUT")).and(path(format!("/sync/shares/{SHARE}/snapshot")))
        .and(body_partial_json(json!({"baseRevision":0,"body":document,"attachmentIds":[]})))
        .respond_with(ResponseTemplate::new(409).set_body_json(json!({"code":"snapshot_conflict","snapshot":snapshot(5,json!({"type":"doc","content":[]}))})))
        .expect(1).mount(&server).await;
    assert!(matches!(
        share_action(&cloud, &scope, Action::CreateShare).await,
        Err(ServiceError::Conflict)
    ));
    runtime.shutdown().await.unwrap();
    let (runtime, ready) = RuntimeHandle::start(profile).unwrap();
    ready.receive().await.unwrap();
    let restored = fixture_cloud(&runtime, &server, store).await;
    let review = restored
        .conflict_review(scope.clone())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(review.remote_revision, 5);
    assert!(
        review
            .local_preview
            .iter()
            .any(|line| line.contains("秘密"))
    );
    assert!(matches!(
        restored
            .resolve_conflict(scope.clone(), 4, ConflictDecision::KeepRemote)
            .await,
        Err(ServiceError::Conflict)
    ));
    Mock::given(method("POST"))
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
        .mount(&server)
        .await;
    restored
        .resolve_conflict(scope.clone(), 5, ConflictDecision::KeepRemote)
        .await
        .unwrap();
    assert!(
        restored
            .conflict_review(scope.clone())
            .await
            .unwrap()
            .is_none()
    );
    let id = scope.session_id.clone().unwrap();
    runtime.service(move |services| async move {
        let raw: String = sqlx::query_scalar("SELECT body FROM session_documents WHERE session_id = ? AND kind = 'summary'").bind(id.0.as_ref()).fetch_one(services.db.pool()).await.unwrap();
        assert_eq!(serde_json::from_str::<Value>(&raw).unwrap(), document);
        let revision: i64 = sqlx::query_scalar("SELECT content_revision FROM shared_session_cache WHERE viewer_user_id = ? AND share_id = ?").bind(ACCOUNT).bind(SHARE).fetch_one(services.db.pool()).await.unwrap();
        assert_eq!(revision, 5);
        Ok(())
    }).unwrap().receive().await.unwrap();
    let mut wrong = scope;
    wrong.account_id = Some("different-account".into());
    assert!(matches!(
        restored.conflict_review(wrong).await,
        Err(ServiceError::Conflict)
    ));
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn paused_shares_still_open_the_web_copy_and_narrow_access_but_not_widen_it() {
    use crate::product::sharing::Capability;
    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("cloud.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let cloud = fixture_cloud(&runtime, &server, Arc::new(MemoryStore::default())).await;
    let document = json!({"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"Desktop edit"}]}]});
    let scope = seed_summary(&runtime, document.clone()).await;
    create_share_rpc(&server).await;
    Mock::given(method("PUT"))
        .and(path(format!("/sync/shares/{SHARE}/snapshot")))
        .respond_with(
            ResponseTemplate::new(409)
                .set_body_json(json!({"code":"snapshot_conflict","snapshot":snapshot(2,document)})),
        )
        .expect(1)
        .mount(&server)
        .await;
    assert!(matches!(
        share_action(&cloud, &scope, Action::CreateShare).await,
        Err(ServiceError::Conflict)
    ));
    let grant = uuid::Uuid::new_v4().to_string();
    Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/get_session_share_management"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!([{"share_id":SHARE,
            "general_scope":"restricted","general_workspace_id":null,"has_active_link":false}])),
        )
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/list_session_share_access"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{"entry_type":"grant",
            "entry_id":grant,"user_id":uuid::Uuid::new_v4().to_string(),"user_email":"maya@northwind.example","capability":"editor"}])))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/get_session_share_workspace_slug"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!([{"workspace_share_slug":null}])),
        )
        .mount(&server)
        .await;
    for (capability, calls) in [("viewer", 1), ("editor", 0)] {
        Mock::given(method("POST"))
            .and(path("/rest/v1/rpc/update_session_access_grant"))
            .and(body_json(
                json!({"p_grant_id":grant,"p_capability":capability}),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
            .expect(calls)
            .mount(&server)
            .await;
    }

    let share = cloud
        .share_command(scope.clone(), ShareCommand::OpenWebCopy)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(share.conflict);
    let editor = share.access[0].clone();
    cloud
        .share_command(
            scope.clone(),
            ShareCommand::SetCapability(editor.clone(), Capability::Viewer),
        )
        .await
        .unwrap()
        .unwrap();
    let viewer = crate::product::sharing::AccessEntry {
        capability: Capability::Viewer,
        ..editor
    };
    assert!(
        cloud
            .share_command(
                scope,
                ShareCommand::SetCapability(viewer, Capability::Editor)
            )
            .await
            .is_err()
    );
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn failed_publication_retries_the_identical_mutation_then_publishes_later_edits() {
    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let profile = Profile {
        database: directory.path().join("cloud.sqlite"),
    };
    let (runtime, ready) = RuntimeHandle::start(profile.clone()).unwrap();
    ready.receive().await.unwrap();
    let store = Arc::new(MemoryStore::default());
    let cloud = fixture_cloud(&runtime, &server, store.clone()).await;
    let document = json!({"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"Keep my draft"}]}]});
    let scope = seed_summary(&runtime, document.clone()).await;
    create_share_rpc(&server).await;
    let failed = Mock::given(method("PUT"))
        .and(path(format!("/sync/shares/{SHARE}/snapshot")))
        .respond_with(ResponseTemplate::new(503).set_body_json(json!({})))
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    assert!(
        share_action(&cloud, &scope, Action::CreateShare)
            .await
            .is_err()
    );
    drop(failed);
    let requests = server.received_requests().await.unwrap();
    let pending: Value = requests
        .iter()
        .find(|request| request.method == "PUT")
        .unwrap()
        .body_json()
        .unwrap();
    runtime.shutdown().await.unwrap();
    let (runtime, ready) = RuntimeHandle::start(profile).unwrap();
    ready.receive().await.unwrap();
    let restored = fixture_cloud(&runtime, &server, store).await;
    Mock::given(method("PUT"))
        .and(path(format!("/sync/shares/{SHARE}/snapshot")))
        .and(body_json(pending))
        .respond_with(ResponseTemplate::new(200).set_body_json(snapshot(1, document)))
        .expect(1)
        .mount(&server)
        .await;
    let edited = json!({"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"Revised draft"}]}]});
    let session = scope.session_id.clone().unwrap();
    let body = edited.to_string();
    runtime
        .service(move |services| async move {
            sqlx::query("UPDATE session_documents SET body = ? WHERE session_id = ?")
                .bind(body)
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
    Mock::given(method("PUT"))
        .and(path(format!("/sync/shares/{SHARE}/snapshot")))
        .and(body_partial_json(json!({"baseRevision":1,"body":edited})))
        .respond_with(ResponseTemplate::new(200).set_body_json(snapshot(2, edited)))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(format!("/shared-notes/{SHARE}/recap/email")))
        .and(body_partial_json(
            json!({"noteBody": "Revised draft", "footer": true}),
        ))
        .respond_with(ResponseTemplate::new(204))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/get_session_share_management"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!([{"share_id":SHARE,
            "general_scope":"restricted","general_workspace_id":null,"has_active_link":false}])),
        )
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/list_session_share_access"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/list_session_share_recap_recipients"))
        .and(body_json(
            json!({"p_share_id":SHARE,"p_emails":["lee@northwind.example"]}),
        ))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!([{"email":"lee@northwind.example"}])),
        )
        .mount(&server)
        .await;
    restored
        .share_command(
            scope,
            ShareCommand::EmailRecap {
                recipients: vec!["lee@northwind.example".into()],
                footer: true,
            },
        )
        .await
        .unwrap()
        .unwrap();
    runtime.shutdown().await.unwrap();
}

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

#[tokio::test]
async fn shared_note_reconcile_evicts_notes_whose_access_was_revoked() {
    const REVOKED: &str = "0b8f4a52-2c4e-4d55-9a37-5f3e1c6d7a90";
    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("shared.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let cloud = fixture_cloud(&runtime, &server, Arc::new(MemoryStore::default())).await;
    let row = |share: &str, title: &str, revision: u64| {
        json!({"share_id":share,"workspace_id":ACCOUNT,"session_id":format!("remote-{share}"),
            "schema_version":1,"content_revision":revision,"title":title,
            "body_json":{"type":"doc","content":[{"type":"paragraph"}]},"attachments_json":[],
            "capability":"viewer","manage_access":false,"access_version":1,"web_editable":false,
            "published_at":"2026-01-01T00:00:00Z"})
    };
    for (share, title) in [(SHARE, "Kept"), (REVOKED, "Revoked")] {
        let read = Mock::given(method("POST"))
            .and(path("/rest/v1/rpc/read_my_session_share_snapshot_v2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([row(share, title, 1)])))
            .mount_as_scoped(&server)
            .await;
        cloud
            .refresh_shared(share.into(), desktop_runtime::CancellationToken::new())
            .await
            .unwrap();
        drop(read);
    }
    Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/list_my_session_share_snapshot_page_v2"))
        .and(body_json(json!({"p_after_share_id":null,"p_limit":8})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([row(
            SHARE,
            "Kept, edited",
            2
        )])))
        .mount(&server)
        .await;
    cloud
        .reconcile_shared(desktop_runtime::CancellationToken::new())
        .await
        .unwrap();
    let cached = runtime
        .service(|services| async move {
            Ok(sqlx::query_scalar::<_, String>(
                "SELECT title FROM shared_session_cache WHERE viewer_user_id = ? ORDER BY title",
            )
            .bind(ACCOUNT)
            .fetch_all(services.db.pool())
            .await
            .unwrap())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!(cached, ["Kept, edited"]);
    runtime.shutdown().await.unwrap();
}

fn session(expiry: u64, token: &str) -> Value {
    json!({"access_token": token, "refresh_token": "fixture-refresh", "token_type": "bearer",
        "expires_at": expiry, "expires_in": 3600,
        "user": {"id": ACCOUNT, "email": "fixture@example.invalid", "is_anonymous": false,
            "aud": "authenticated", "role": "authenticated", "app_metadata": {}, "user_metadata": {},
            "created_at": "2026-01-01T00:00:00Z"}})
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

#[tokio::test]
async fn a_renewed_session_lasts_on_a_device_clock_that_runs_ahead_of_the_server() {
    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("clock-ahead.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let store = Arc::new(MemoryStore::default());
    store
        .write(
            "fixture:session".into(),
            Zeroizing::new(session(now().saturating_sub(300), "expired-token").to_string()),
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

    Mock::given(method("POST"))
        .and(path("/auth/v1/token"))
        .and(query_param("grant_type", "refresh_token"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(session(now().saturating_sub(7200), "renewed-token")),
        )
        .expect(1)
        .mount(&server)
        .await;
    for _ in 0..3 {
        assert_eq!(
            cloud
                .core
                .auth
                .lease(ACCOUNT, false)
                .await
                .unwrap()
                .access_token()
                .unwrap(),
            "renewed-token"
        );
    }
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn persisted_sessions_are_isolated_and_logout_invalidates_leases() {
    let server = MockServer::start().await;
    let store = Arc::new(MemoryStore::default());
    store
        .write(
            "first:session".into(),
            Zeroizing::new(session(now() + 3600, "fixture-token").to_string()),
        )
        .await
        .unwrap();
    let first = Auth::new(
        Transport::new(config(&server, "first")).unwrap(),
        store.clone(),
    )
    .await
    .unwrap();
    let other = Auth::new(
        Transport::new(config(&server, "other")).unwrap(),
        store.clone(),
    )
    .await
    .unwrap();
    assert!(other.identity().account_id.is_none());
    assert!(matches!(
        first.lease("different-account", false).await,
        Err(ServiceError::Conflict)
    ));
    let lease = first.lease(ACCOUNT, false).await.unwrap();
    assert!(!format!("{lease:?}").contains("fixture-token"));
    let mut identities = first.identities();
    Mock::given(method("POST"))
        .and(path("/auth/v1/logout"))
        .and(query_param("scope", "local"))
        .respond_with(ResponseTemplate::new(503))
        .expect(1)
        .mount(&server)
        .await;
    first.sign_out().await.unwrap();
    identities.changed().await.unwrap();
    assert!(identities.borrow().account_id.is_none());
    assert!(matches!(lease.check(), Err(ServiceError::Cancelled)));
    assert!(store.read("first:session".into()).await.unwrap().is_none());
}

#[tokio::test]
async fn concurrent_expired_leases_refresh_once_and_persist_rotation() {
    let server = MockServer::start().await;
    let store = Arc::new(MemoryStore::default());
    store
        .write(
            "test:session".into(),
            Zeroizing::new(session(1, "expired-token").to_string()),
        )
        .await
        .unwrap();
    Mock::given(method("POST"))
        .and(path("/auth/v1/token"))
        .and(query_param("grant_type", "refresh_token"))
        .and(body_json(json!({"refresh_token": "fixture-refresh"})))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(session(now() + 3600, "renewed-token")),
        )
        .expect(1)
        .mount(&server)
        .await;
    let auth = Auth::new(
        Transport::new(config(&server, "test")).unwrap(),
        store.clone(),
    )
    .await
    .unwrap();
    let (a, b) = tokio::join!(auth.lease(ACCOUNT, false), auth.lease(ACCOUNT, false));
    assert_eq!(a.unwrap().access_token().unwrap(), "renewed-token");
    assert_eq!(b.unwrap().access_token().unwrap(), "renewed-token");
    let restored = Auth::new(Transport::new(config(&server, "test")).unwrap(), store)
        .await
        .unwrap();
    assert_eq!(
        restored
            .lease(ACCOUNT, false)
            .await
            .unwrap()
            .access_token()
            .unwrap(),
        "renewed-token"
    );
}

#[derive(Clone, Default)]
struct LockedSession(
    MemoryStore,
    Arc<std::sync::atomic::AtomicBool>,
    Arc<std::sync::atomic::AtomicBool>,
);

impl LockedSession {
    fn lock(&self, locked: bool) {
        self.1.store(locked, std::sync::atomic::Ordering::SeqCst);
    }
    fn unreadable(&self, unreadable: bool) {
        self.2
            .store(unreadable, std::sync::atomic::Ordering::SeqCst);
    }
}

impl SecureStore for LockedSession {
    fn read(
        &self,
        key: String,
    ) -> BoxFuture<'static, desktop_runtime::Result<Option<Zeroizing<String>>>> {
        if key.ends_with(":session") && self.2.load(std::sync::atomic::Ordering::SeqCst) {
            return Box::pin(async { Err(ServiceError::Failed("Keychain is locked".into())) });
        }
        self.0.read(key)
    }
    fn write(
        &self,
        key: String,
        value: Zeroizing<String>,
    ) -> BoxFuture<'static, desktop_runtime::Result<()>> {
        if key.ends_with(":session") && self.1.load(std::sync::atomic::Ordering::SeqCst) {
            return Box::pin(async { Err(ServiceError::Failed("Keychain is locked".into())) });
        }
        self.0.write(key, value)
    }
    fn remove(&self, key: String) -> BoxFuture<'static, desktop_runtime::Result<()>> {
        self.0.remove(key)
    }
}

#[tokio::test]
async fn a_rotated_session_that_fails_to_save_is_kept_and_saved_on_the_next_lease() {
    let server = MockServer::start().await;
    let store = Arc::new(LockedSession::default());
    store
        .write(
            "test:session".into(),
            Zeroizing::new(session(1, "expired-token").to_string()),
        )
        .await
        .unwrap();
    let rotation = |from: &str, to: &str, token: &str| {
        let mut renewed = session(now() + 3600, token);
        renewed["refresh_token"] = json!(to);
        Mock::given(method("POST"))
            .and(path("/auth/v1/token"))
            .and(query_param("grant_type", "refresh_token"))
            .and(body_json(json!({"refresh_token": from})))
            .respond_with(ResponseTemplate::new(200).set_body_json(renewed))
            .expect(1)
    };
    rotation("fixture-refresh", "rotated-refresh", "renewed-token")
        .mount(&server)
        .await;
    rotation("rotated-refresh", "second-refresh", "second-token")
        .mount(&server)
        .await;
    let auth = Auth::new(
        Transport::new(config(&server, "test")).unwrap(),
        store.clone(),
    )
    .await
    .unwrap();

    store.lock(true);
    assert_eq!(
        auth.lease(ACCOUNT, false)
            .await
            .unwrap()
            .access_token()
            .unwrap(),
        "renewed-token"
    );
    store.unreadable(true);
    assert_eq!(
        auth.lease(ACCOUNT, false)
            .await
            .unwrap()
            .access_token()
            .unwrap(),
        "renewed-token"
    );
    store.unreadable(false);
    assert_eq!(
        auth.lease(ACCOUNT, true)
            .await
            .unwrap()
            .access_token()
            .unwrap(),
        "second-token"
    );

    store.lock(false);
    auth.lease(ACCOUNT, false).await.unwrap();
    let restored = Auth::new(Transport::new(config(&server, "test")).unwrap(), store)
        .await
        .unwrap();
    assert_eq!(
        restored
            .lease(ACCOUNT, false)
            .await
            .unwrap()
            .access_token()
            .unwrap(),
        "second-token"
    );
}

#[derive(Default)]
struct HeldSessionRead {
    store: LockedSession,
    held: std::sync::atomic::AtomicBool,
    reading: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}

impl SecureStore for HeldSessionRead {
    fn read(
        &self,
        key: String,
    ) -> BoxFuture<'static, desktop_runtime::Result<Option<Zeroizing<String>>>> {
        let read = self.store.read(key.clone());
        if !key.ends_with(":session") || !self.held.load(std::sync::atomic::Ordering::SeqCst) {
            return read;
        }
        let (reading, release) = (self.reading.clone(), self.release.clone());
        Box::pin(async move {
            reading.notify_one();
            release.notified().await;
            tokio::task::yield_now().await;
            tokio::task::yield_now().await;
            read.await
        })
    }
    fn write(
        &self,
        key: String,
        value: Zeroizing<String>,
    ) -> BoxFuture<'static, desktop_runtime::Result<()>> {
        self.store.write(key, value)
    }
    fn remove(&self, key: String) -> BoxFuture<'static, desktop_runtime::Result<()>> {
        self.store.remove(key)
    }
}

#[tokio::test]
async fn a_quit_that_lands_while_an_unsaved_renewal_is_retried_still_saves_it() {
    let server = MockServer::start().await;
    let store = Arc::new(HeldSessionRead::default());
    store
        .write(
            "test:session".into(),
            Zeroizing::new(session(1, "expired-token").to_string()),
        )
        .await
        .unwrap();
    let mut renewed = session(now() + 3600, "renewed-token");
    renewed["refresh_token"] = json!("rotated-refresh");
    Mock::given(method("POST"))
        .and(path("/auth/v1/token"))
        .and(query_param("grant_type", "refresh_token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(renewed))
        .expect(1)
        .mount(&server)
        .await;
    let auth = Auth::new(
        Transport::new(config(&server, "test")).unwrap(),
        store.clone(),
    )
    .await
    .unwrap();
    store.store.lock(true);
    auth.lease(ACCOUNT, false).await.unwrap();
    store.store.lock(false);

    let root = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: root.path().join("library.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    store.held.store(true, std::sync::atomic::Ordering::SeqCst);
    let (token_tx, token_rx) = tokio::sync::oneshot::channel();
    let job = runtime
        .abandonable_service(move |services| {
            let _ = token_tx.send(services.shutdown_requested.clone());
            async move { auth.lease(ACCOUNT, false).await.map(drop) }
        })
        .unwrap();
    let shutdown_requested = token_rx.await.unwrap();
    store.reading.notified().await;
    let shutdown = tokio::spawn({
        let runtime = runtime.clone();
        async move { runtime.shutdown().await }
    });
    shutdown_requested.cancelled().await;
    store.release.notify_one();
    shutdown.await.unwrap().unwrap();
    let _ = job.receive().await;

    let stored = store
        .store
        .read("test:session".into())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&stored).unwrap()["refresh_token"],
        "rotated-refresh",
        "the renewal whose save failed must be saved even though quit abandoned the job"
    );
}

#[tokio::test]
async fn an_unsaved_renewal_is_saved_only_over_the_spent_session() {
    let server = MockServer::start().await;
    let store = Arc::new(LockedSession::default());
    let spent = session(1, "expired-token").to_string();
    store
        .write("test:session".into(), Zeroizing::new(spent.clone()))
        .await
        .unwrap();
    let rotations = [
        ("fixture-refresh", "r1"),
        ("r1", "r2"),
        ("r2", "r3"),
        ("r3", "r4"),
        ("cli-refresh", "cli-next"),
    ];
    for (index, (from, to)) in rotations.into_iter().enumerate() {
        let mut renewed = session(now() + 3600, &format!("token-{}", index + 1));
        renewed["refresh_token"] = json!(to);
        Mock::given(method("POST"))
            .and(path("/auth/v1/token"))
            .and(query_param("grant_type", "refresh_token"))
            .and(body_json(json!({"refresh_token": from})))
            .respond_with(ResponseTemplate::new(200).set_body_json(renewed))
            .expect(1)
            .mount(&server)
            .await;
    }
    let auth = Auth::new(
        Transport::new(config(&server, "test")).unwrap(),
        store.clone(),
    )
    .await
    .unwrap();
    let stored_refresh = || async {
        store
            .read("test:session".into())
            .await
            .unwrap()
            .map(|value| serde_json::from_str::<Value>(&value).unwrap()["refresh_token"].clone())
    };
    store.lock(true);
    auth.lease(ACCOUNT, false).await.unwrap();

    store.remove("test:session".into()).await.unwrap();
    store.lock(false);
    auth.lease(ACCOUNT, false).await.unwrap();
    auth.lease(ACCOUNT, true).await.unwrap();
    assert_eq!(stored_refresh().await, None);

    store
        .write("test:session".into(), Zeroizing::new(spent))
        .await
        .unwrap();
    auth.lease(ACCOUNT, false).await.unwrap();
    assert_eq!(stored_refresh().await, Some(json!("r2")));
    auth.lease(ACCOUNT, true).await.unwrap();
    assert_eq!(stored_refresh().await, Some(json!("r3")));

    store.lock(true);
    auth.lease(ACCOUNT, true).await.unwrap();
    let mut cli = session(now() + 3600, "cli-token");
    cli["refresh_token"] = json!("cli-refresh");
    store
        .0
        .write("test:session".into(), Zeroizing::new(cli.to_string()))
        .await
        .unwrap();
    store.lock(false);
    assert_eq!(
        auth.lease(ACCOUNT, false)
            .await
            .unwrap()
            .access_token()
            .unwrap(),
        "cli-token"
    );
    auth.lease(ACCOUNT, true).await.unwrap();
    assert_eq!(stored_refresh().await, Some(json!("cli-next")));
}

#[tokio::test]
async fn a_lease_dropped_while_saving_its_renewal_keeps_the_renewal() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::sync::Notify;

    #[derive(Clone, Default)]
    struct StalledSession(
        MemoryStore,
        Arc<AtomicBool>,
        Arc<Notify>,
        Arc<Notify>,
        Arc<AtomicBool>,
    );
    impl SecureStore for StalledSession {
        fn read(
            &self,
            key: String,
        ) -> BoxFuture<'static, desktop_runtime::Result<Option<Zeroizing<String>>>> {
            self.0.read(key)
        }
        fn write(
            &self,
            key: String,
            value: Zeroizing<String>,
        ) -> BoxFuture<'static, desktop_runtime::Result<()>> {
            if !key.ends_with(":session") || !self.1.load(Ordering::SeqCst) {
                return self.0.write(key, value);
            }
            self.2.notify_one();
            let (store, release, landed) = (self.0.clone(), self.3.clone(), self.4.clone());
            let save = tokio::spawn(async move {
                release.notified().await;
                let saved = store.write(key, value).await;
                landed.store(true, Ordering::SeqCst);
                saved
            });
            Box::pin(async move { save.await.unwrap() })
        }
        fn remove(&self, key: String) -> BoxFuture<'static, desktop_runtime::Result<()>> {
            self.0.remove(key)
        }
    }

    for late in [false, true] {
        let server = MockServer::start().await;
        let store = Arc::new(StalledSession::default());
        store
            .write(
                "test:session".into(),
                Zeroizing::new(session(1, "expired-token").to_string()),
            )
            .await
            .unwrap();
        for (from, to, token) in [
            ("fixture-refresh", "rotated-refresh", "renewed-token"),
            ("rotated-refresh", "second-refresh", "second-token"),
        ] {
            let mut renewed = session(now() + 3600, token);
            renewed["refresh_token"] = json!(to);
            Mock::given(method("POST"))
                .and(path("/auth/v1/token"))
                .and(query_param("grant_type", "refresh_token"))
                .and(body_json(json!({"refresh_token": from})))
                .respond_with(ResponseTemplate::new(200).set_body_json(renewed))
                .expect(1)
                .mount(&server)
                .await;
        }
        let auth = Auth::new(
            Transport::new(config(&server, "test")).unwrap(),
            store.clone(),
        )
        .await
        .unwrap();
        store.1.store(true, Ordering::SeqCst);
        tokio::select! {
            _ = auth.lease(ACCOUNT, false) => panic!("the stalled save never finishes"),
            _ = store.2.notified() => {}
        }
        store.1.store(false, Ordering::SeqCst);
        let land = || async {
            store.3.notify_one();
            while !store.4.load(Ordering::SeqCst) {
                tokio::task::yield_now().await;
            }
        };
        if !late {
            land().await;
        }
        let lease = |force| {
            let auth = auth.clone();
            async move {
                tokio::time::timeout(
                    std::time::Duration::from_secs(5),
                    auth.lease(ACCOUNT, force),
                )
                .await
                .expect("the lease waits for the stalled save")
                .unwrap()
                .access_token()
                .unwrap()
                .to_owned()
            }
        };
        assert_eq!(lease(false).await, "renewed-token", "late: {late}");
        assert_eq!(lease(true).await, "second-token", "late: {late}");
        if late {
            land().await;
            assert_eq!(lease(false).await, "second-token");
        }
        let stored = store.read("test:session".into()).await.unwrap().unwrap();
        assert!(stored.contains("second-refresh"), "late: {late}");
    }
}

#[tokio::test]
async fn a_stale_store_read_never_replaces_a_newer_session() {
    let server = MockServer::start().await;
    let store = Arc::new(LockedSession::default());
    let spent = session(1, "expired-token").to_string();
    store
        .write("test:session".into(), Zeroizing::new(spent.clone()))
        .await
        .unwrap();
    for (from, to, token) in [
        ("fixture-refresh", "rotated-refresh", "renewed-token"),
        ("rotated-refresh", "second-refresh", "second-token"),
        ("second-refresh", "third-refresh", "third-token"),
    ] {
        let refresh = || {
            Mock::given(method("POST"))
                .and(path("/auth/v1/token"))
                .and(query_param("grant_type", "refresh_token"))
                .and(body_json(json!({"refresh_token": from})))
        };
        let mut renewed = session(now() + 3600, token);
        renewed["refresh_token"] = json!(to);
        refresh()
            .respond_with(ResponseTemplate::new(200).set_body_json(renewed))
            .up_to_n_times(1)
            .with_priority(1)
            .mount(&server)
            .await;
        refresh()
            .respond_with(ResponseTemplate::new(400).set_body_json(json!({
                "code": 400,
                "error_code": "refresh_token_already_used",
                "msg": "Invalid Refresh Token: Already Used"
            })))
            .mount(&server)
            .await;
    }
    let auth = Auth::new(
        Transport::new(config(&server, "test")).unwrap(),
        store.clone(),
    )
    .await
    .unwrap();
    let lease = |force| {
        let auth = auth.clone();
        async move {
            auth.lease(ACCOUNT, force)
                .await
                .unwrap()
                .access_token()
                .unwrap()
                .to_owned()
        }
    };
    let stored_refresh = || async {
        let stored = store.read("test:session".into()).await.unwrap().unwrap();
        serde_json::from_str::<Value>(&stored).unwrap()["refresh_token"].clone()
    };
    assert_eq!(lease(false).await, "renewed-token");

    store
        .write("test:session".into(), Zeroizing::new(spent.clone()))
        .await
        .unwrap();
    assert_eq!(lease(true).await, "second-token");
    assert_eq!(stored_refresh().await, json!("second-refresh"));

    store.lock(true);
    assert_eq!(lease(true).await, "third-token");
    store
        .0
        .write("test:session".into(), Zeroizing::new(spent))
        .await
        .unwrap();
    store.lock(false);
    assert_eq!(lease(false).await, "third-token");
    assert_eq!(stored_refresh().await, json!("third-refresh"));
}

#[tokio::test]
async fn a_renewal_that_keeps_its_refresh_token_stays_saved() {
    let server = MockServer::start().await;
    let store = Arc::new(HeldSessionRead::default());
    store
        .write(
            "test:session".into(),
            Zeroizing::new(session(1, "expired-token").to_string()),
        )
        .await
        .unwrap();
    Mock::given(method("POST"))
        .and(path("/auth/v1/token"))
        .and(query_param("grant_type", "refresh_token"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(session(now() + 3600, "renewed-token")),
        )
        .expect(1)
        .mount(&server)
        .await;
    let auth = Auth::new(
        Transport::new(config(&server, "test")).unwrap(),
        store.clone(),
    )
    .await
    .unwrap();
    auth.lease(ACCOUNT, false).await.unwrap();

    store.held.store(true, std::sync::atomic::Ordering::SeqCst);
    tokio::select! {
        lease = auth.lease(ACCOUNT, false) => {
            assert_eq!(lease.unwrap().access_token().unwrap(), "renewed-token");
        }
        _ = store.reading.notified() => panic!("a saved renewal is settled with the store again"),
    }
}

#[tokio::test]
async fn an_unsaved_renewal_is_kept_over_another_apps_copy_of_it() {
    let server = MockServer::start().await;
    let store = Arc::new(LockedSession::default());
    store
        .write(
            "test:session".into(),
            Zeroizing::new(session(1, "expired-token").to_string()),
        )
        .await
        .unwrap();
    let mut renewed = session(now() + 3600, "renewed-token");
    renewed["refresh_token"] = json!("rotated-refresh");
    Mock::given(method("POST"))
        .and(path("/auth/v1/token"))
        .and(query_param("grant_type", "refresh_token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(renewed))
        .expect(1)
        .mount(&server)
        .await;
    let auth = Auth::new(
        Transport::new(config(&server, "test")).unwrap(),
        store.clone(),
    )
    .await
    .unwrap();
    store.lock(true);
    auth.lease(ACCOUNT, false).await.unwrap();

    let mut copy = session(now() + 3600, "copy-token");
    copy["refresh_token"] = json!("rotated-refresh");
    store
        .0
        .write("test:session".into(), Zeroizing::new(copy.to_string()))
        .await
        .unwrap();
    store.lock(false);
    assert_eq!(
        auth.lease(ACCOUNT, false)
            .await
            .unwrap()
            .access_token()
            .unwrap(),
        "renewed-token"
    );
}

#[derive(Default)]
struct StuckSignIn {
    store: LockedSession,
    stale: std::sync::Mutex<Option<String>>,
}

impl SecureStore for StuckSignIn {
    fn read(
        &self,
        key: String,
    ) -> BoxFuture<'static, desktop_runtime::Result<Option<Zeroizing<String>>>> {
        match self.stale.lock().unwrap().clone() {
            Some(stale) if key.ends_with(":session") => {
                Box::pin(async move { Ok(Some(Zeroizing::new(stale))) })
            }
            _ => self.store.read(key),
        }
    }
    fn write(
        &self,
        key: String,
        value: Zeroizing<String>,
    ) -> BoxFuture<'static, desktop_runtime::Result<()>> {
        self.store.write(key, value)
    }
    fn remove(&self, key: String) -> BoxFuture<'static, desktop_runtime::Result<()>> {
        if key.ends_with(":pending-sign-in") {
            return Box::pin(async { Err(ServiceError::Failed("Keychain is locked".into())) });
        }
        self.store.remove(key)
    }
}

#[tokio::test]
async fn a_sign_in_whose_cleanup_fails_is_never_overwritten_by_the_previous_renewal() {
    const OTHER: &str = "5f0c7d1e-2b7a-4c1e-9a7d-3e2f1b0c9d8a";
    let server = MockServer::start().await;
    let store = Arc::new(StuckSignIn::default());
    let spent = session(1, "expired-token").to_string();
    store
        .write("test:session".into(), Zeroizing::new(spent.clone()))
        .await
        .unwrap();
    let mut renewed = session(now() + 3600, "renewed-token");
    renewed["refresh_token"] = json!("rotated-refresh");
    Mock::given(method("POST"))
        .and(path("/auth/v1/token"))
        .and(query_param("grant_type", "refresh_token"))
        .and(body_json(json!({"refresh_token": "fixture-refresh"})))
        .respond_with(ResponseTemplate::new(200).set_body_json(renewed))
        .up_to_n_times(1)
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/auth/v1/token"))
        .and(body_json(json!({"refresh_token": "fixture-refresh"})))
        .respond_with(
            ResponseTemplate::new(400)
                .set_body_json(json!({"code": 400, "error_code": "refresh_token_already_used"})),
        )
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/auth/v1/token"))
        .and(body_json(json!({"refresh_token": "rotated-refresh"})))
        .respond_with(ResponseTemplate::new(200).set_body_json(session(now() + 3600, "next-token")))
        .mount(&server)
        .await;
    let auth = Auth::new(
        Transport::new(config(&server, "test")).unwrap(),
        store.clone(),
    )
    .await
    .unwrap();
    store.store.lock(true);
    auth.lease(ACCOUNT, false).await.unwrap();
    store.store.lock(false);

    let login = auth.begin_sign_in().await.unwrap();
    let state = login
        .query_pairs()
        .find(|(key, _)| key == "desktop_state")
        .unwrap()
        .1
        .to_string();
    Mock::given(method("POST"))
        .and(path("/api/desktop-auth/token"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(
                json!({"access_token": "handed-off", "refresh_token": "other-refresh"}),
            ),
        )
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/auth/v1/token"))
        .and(body_json(json!({"refresh_token": "other-refresh"})))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(session_for_account(
                OTHER,
                now() + 3600,
                "other-token",
            )),
        )
        .mount(&server)
        .await;
    let mut callback: reqwest::Url = "anarlog-dev://auth/callback".parse().unwrap();
    callback
        .query_pairs_mut()
        .append_pair("code", "fixture-code")
        .append_pair("state", &state);
    assert!(auth.deep_link(callback).await.is_err());

    *store.stale.lock().unwrap() = Some(spent);
    auth.lease(ACCOUNT, false).await.unwrap();
    let _ = auth.lease(ACCOUNT, true).await;
    *store.stale.lock().unwrap() = None;
    let stored = store.read("test:session".into()).await.unwrap().unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&stored).unwrap()["user"]["id"],
        OTHER
    );
}

#[tokio::test]
async fn a_refused_refresh_token_is_not_sent_again_after_a_new_sign_in() {
    let server = MockServer::start().await;
    let store = Arc::new(MemoryStore::default());
    let refused = session(1, "expired-token").to_string();
    store
        .write("test:session".into(), Zeroizing::new(refused.clone()))
        .await
        .unwrap();
    Mock::given(method("POST"))
        .and(path("/auth/v1/token"))
        .and(body_json(json!({"refresh_token": "fixture-refresh"})))
        .respond_with(ResponseTemplate::new(401))
        .expect(1)
        .mount(&server)
        .await;
    let auth = Auth::new(
        Transport::new(config(&server, "test")).unwrap(),
        store.clone(),
    )
    .await
    .unwrap();
    assert!(auth.lease(ACCOUNT, false).await.is_err());

    let login = auth.begin_sign_in().await.unwrap();
    let state = login
        .query_pairs()
        .find(|(key, _)| key == "desktop_state")
        .unwrap()
        .1
        .to_string();
    Mock::given(method("POST"))
        .and(path("/api/desktop-auth/token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            json!({"access_token": "handed-off", "refresh_token": "signed-in-refresh"}),
        ))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/auth/v1/token"))
        .and(body_json(json!({"refresh_token": "signed-in-refresh"})))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(session_for_account(
                ACCOUNT,
                now() + 3600,
                "signed-in-token",
            )),
        )
        .mount(&server)
        .await;
    let mut callback: reqwest::Url = "anarlog-dev://auth/callback".parse().unwrap();
    callback
        .query_pairs_mut()
        .append_pair("code", "fixture-code")
        .append_pair("state", &state);
    auth.deep_link(callback).await.unwrap();

    store
        .write("test:session".into(), Zeroizing::new(refused))
        .await
        .unwrap();
    assert!(auth.lease(ACCOUNT, true).await.is_err());
}

#[tokio::test]
async fn sign_in_handoff_redeems_only_a_code_with_its_pkce_verifier_and_rejects_replay() {
    use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
    use sha2::{Digest, Sha256};

    let server = MockServer::start().await;
    let store = Arc::new(MemoryStore::default());
    let auth = Auth::new(
        Transport::new(config(&server, "handoff")).unwrap(),
        store.clone(),
    )
    .await
    .unwrap();
    let callback = |pairs: &[(&str, &str)]| -> reqwest::Url {
        let mut url: reqwest::Url = "anarlog-dev://auth/callback".parse().unwrap();
        url.query_pairs_mut().extend_pairs(pairs);
        url
    };
    store
        .write(
            "handoff:pending-sign-in".into(),
            Zeroizing::new(json!({"state": "legacy", "started": now()}).to_string()),
        )
        .await
        .unwrap();
    assert!(
        auth.deep_link(callback(&[("code", "fixture-code"), ("state", "legacy")]))
            .await
            .is_err()
    );

    let login = auth.begin_sign_in().await.unwrap();
    assert_eq!(login.path(), "/auth");
    let pairs = login.query_pairs().collect::<HashMap<_, _>>();
    assert_eq!(pairs["flow"], "desktop");
    assert_eq!(pairs["scheme"], "anarlog-dev");
    for secret in ["access_token", "refresh_token", "code_verifier"] {
        assert!(!pairs.contains_key(secret), "{secret}");
    }
    let state = pairs["desktop_state"].to_string();
    let challenge = pairs["code_challenge"].to_string();
    assert!(
        auth.deep_link(callback(&[("code", "fixture-code"), ("state", "wrong")]))
            .await
            .is_err()
    );
    assert!(
        auth.deep_link(callback(&[
            ("access_token", "handed-off"),
            ("refresh_token", "fixture-refresh"),
            ("state", &state),
        ]))
        .await
        .is_err()
    );
    assert!(server.received_requests().await.unwrap().is_empty());
    Mock::given(method("POST"))
        .and(path("/api/desktop-auth/token"))
        .and(body_partial_json(json!({"code": "fixture-code"})))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            json!({"access_token": "handed-off", "refresh_token": "fixture-refresh"}),
        ))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/auth/v1/token"))
        .and(query_param("grant_type", "refresh_token"))
        .and(body_json(json!({"refresh_token": "fixture-refresh"})))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(session(now() + 3600, "fixture-token")),
        )
        .expect(1)
        .mount(&server)
        .await;
    let redeem = callback(&[("code", "fixture-code"), ("state", &state)]);
    assert_eq!(
        auth.deep_link(redeem.clone())
            .await
            .unwrap()
            .account_id
            .as_deref(),
        Some(ACCOUNT)
    );
    let requests = server.received_requests().await.unwrap();
    let exchange = requests
        .iter()
        .find(|request| request.url.path() == "/api/desktop-auth/token")
        .unwrap();
    let verifier = serde_json::from_slice::<Value>(&exchange.body).unwrap()["code_verifier"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes())),
        challenge
    );
    assert!(!login.as_str().contains(&verifier));
    assert!(auth.deep_link(redeem).await.is_err());
}

#[tokio::test]
async fn rejected_sign_in_code_exchange_stores_no_session() {
    let server = MockServer::start().await;
    let store = Arc::new(MemoryStore::default());
    let auth = Auth::new(
        Transport::new(config(&server, "rejected")).unwrap(),
        store.clone(),
    )
    .await
    .unwrap();
    let login = auth.begin_sign_in().await.unwrap();
    let state = login
        .query_pairs()
        .find(|(key, _)| key == "desktop_state")
        .unwrap()
        .1
        .to_string();
    Mock::given(method("POST"))
        .and(path("/api/desktop-auth/token"))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({"error": "invalid_grant"})))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/auth/v1/token"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(session(now() + 3600, "fixture-token")),
        )
        .mount(&server)
        .await;
    let mut callback: reqwest::Url = "anarlog-dev://auth/callback".parse().unwrap();
    callback
        .query_pairs_mut()
        .append_pair("code", "burned-code")
        .append_pair("state", &state);
    assert!(auth.deep_link(callback).await.is_err());
    assert!(auth.identity().account_id.is_none());
    assert!(
        store
            .read("rejected:session".into())
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn sign_in_callback_delivered_again_after_a_failed_refresh_does_not_reuse_the_spent_code() {
    let server = MockServer::start().await;
    let auth = Auth::new(
        Transport::new(config(&server, "resume")).unwrap(),
        Arc::new(MemoryStore::default()),
    )
    .await
    .unwrap();
    let login = auth.begin_sign_in().await.unwrap();
    let state = login
        .query_pairs()
        .find(|(key, _)| key == "desktop_state")
        .unwrap()
        .1
        .to_string();
    Mock::given(method("POST"))
        .and(path("/api/desktop-auth/token"))
        .and(body_partial_json(json!({"code": "fixture-code"})))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            json!({"access_token": "handed-off", "refresh_token": "fixture-refresh"}),
        ))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/desktop-auth/token"))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({"error": "invalid_grant"})))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/auth/v1/token"))
        .respond_with(ResponseTemplate::new(403).set_body_string("Forbidden"))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/auth/v1/token"))
        .and(query_param("grant_type", "refresh_token"))
        .and(body_json(json!({"refresh_token": "fixture-refresh"})))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(session(now() + 3600, "fixture-token")),
        )
        .mount(&server)
        .await;
    let callback = |code: &str| {
        let mut callback: reqwest::Url = "anarlog-dev://auth/callback".parse().unwrap();
        callback
            .query_pairs_mut()
            .append_pair("code", code)
            .append_pair("state", &state);
        callback
    };
    assert!(auth.deep_link(callback("fixture-code")).await.is_err());
    assert!(auth.deep_link(callback("newer-code")).await.is_err());
    assert!(
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .any(|request| request.url.path() == "/api/desktop-auth/token"
                && serde_json::from_slice::<Value>(&request.body).unwrap()["code"] == "newer-code")
    );
    assert_eq!(
        auth.deep_link(callback("fixture-code"))
            .await
            .unwrap()
            .account_id
            .as_deref(),
        Some(ACCOUNT)
    );
}

#[tokio::test]
async fn recovery_keys_survive_reconstruction() {
    let server = MockServer::start().await;
    let store = Arc::new(MemoryStore::default());
    let auth = Auth::new(
        Transport::new(config(&server, "sync")).unwrap(),
        store.clone(),
    )
    .await
    .unwrap();
    let sync = super::sync::Sync::default();
    let recovery = anlg_e2ee::RecoveryKey::generate().unwrap();
    store
        .write(
            auth.secrets().recovery(ACCOUNT).unwrap(),
            recovery.expose_code(),
        )
        .await
        .unwrap();
    let restored = Auth::new(Transport::new(config(&server, "sync")).unwrap(), store)
        .await
        .unwrap();
    assert_eq!(
        sync.recovery(&restored, ACCOUNT).await.unwrap().key_id(),
        recovery.key_id()
    );
    assert!(sync.recovery(&restored, "another-account").await.is_err());
}

#[test]
fn publication_validation_preserves_unicode_and_unknown_nodes() {
    let document = json!({"type": "doc", "content": [
        {"type": "futureWidget", "attrs": {"opaque": "秘密"}},
        {"type": "paragraph", "content": [{"type": "text", "text": "こんにちは 🧑🏽‍💻"}]}
    ]});
    let original = document.clone();
    validate_document(&document).unwrap();
    assert_eq!(document, original);
    assert!(validate_document(&json!({"type": "doc", "content": "invalid"})).is_err());
    let mut nested = json!({"type": "paragraph"});
    for _ in 0..65 {
        nested = json!({"type": "doc", "content": [nested]});
    }
    assert!(validate_document(&nested).is_err());
}

#[tokio::test]
async fn transport_does_not_follow_redirects_with_credentials() {
    let first = MockServer::start().await;
    let second = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(302).insert_header("Location", second.uri()))
        .mount(&first)
        .await;
    let transport = Transport::new(config(&first, "transport")).unwrap();
    let response = transport
        .send(
            reqwest::Method::GET,
            first.uri().parse().unwrap(),
            Some("fixture-token"),
            None,
            &[],
        )
        .await
        .unwrap();
    assert!(Transport::checked(response).is_err());
    assert!(second.received_requests().await.unwrap().is_empty());
}

#[test]
fn hosted_api_requests_opt_out_of_analytics_while_usage_data_is_off() {
    let _consent = crate::telemetry::consent_test_guard();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let server = runtime.block_on(MockServer::start());
    let transport = Transport::new(config(&server, "usage-data")).unwrap();
    let url = transport
        .config
        .api
        .join("/subscription/start-trial")
        .unwrap();
    let send = || {
        runtime
            .block_on(transport.send(
                reqwest::Method::POST,
                url.clone(),
                Some("fixture-token"),
                None,
                &[],
            ))
            .unwrap();
    };
    crate::telemetry::set_telemetry_enabled(false);
    send();
    crate::telemetry::set_telemetry_enabled(true);
    send();
    let requests = runtime.block_on(server.received_requests()).unwrap();
    let opt_out: Vec<_> = requests
        .iter()
        .map(|request| {
            request
                .headers
                .get("x-anarlog-usage-data")
                .and_then(|value| value.to_str().ok())
        })
        .collect();
    assert_eq!(opt_out, [Some("off"), None]);
}

#[tokio::test]
async fn transport_reports_http_status_instead_of_malformed_json_for_non_json_error_responses() {
    let server = MockServer::start().await;
    let transport = Transport::new(config(&server, "transport-errors")).unwrap();

    let error_cases = [
        (
            "/err-401-text",
            401u16,
            "text/plain",
            "Unauthorized",
            SESSION_EXPIRED,
        ),
        (
            "/err-502-html",
            502,
            "text/html",
            "<html><title>502 Bad Gateway</title></html>",
            "Cloud service returned HTTP 502 Bad Gateway",
        ),
        (
            "/err-503-text",
            503,
            "text/plain",
            "Service Unavailable",
            "Cloud service returned HTTP 503 Service Unavailable",
        ),
        (
            "/err-404-empty",
            404,
            "text/plain",
            "",
            "Cloud service returned HTTP 404 Not Found",
        ),
        (
            "/err-403-text",
            403,
            "text/plain",
            "Forbidden",
            "This account does not have permission",
        ),
    ];

    for (route, status, content_type, body, expected) in error_cases {
        Mock::given(method("GET"))
            .and(path(route))
            .respond_with(ResponseTemplate::new(status).set_body_raw(body, content_type))
            .mount(&server)
            .await;

        let url = format!("{}{route}", server.uri()).parse().unwrap();
        let response = transport
            .send(reqwest::Method::GET, url, None, None, &[])
            .await
            .unwrap_or_else(|err| panic!("route {route} should not fail JSON parsing: {err}"));
        let err = Transport::checked(response).unwrap_err();
        assert_eq!(err.to_string(), expected, "route {route}");
        assert_ne!(
            err.to_string(),
            "Malformed cloud response",
            "route {route} must not report malformed JSON"
        );
    }

    for (route, status) in [("/ok-204", 204u16), ("/ok-200-empty", 200)] {
        Mock::given(method("GET"))
            .and(path(route))
            .respond_with(ResponseTemplate::new(status))
            .mount(&server)
            .await;
        let url = format!("{}{route}", server.uri()).parse().unwrap();
        let response = transport
            .send(reqwest::Method::GET, url, None, None, &[])
            .await
            .unwrap();
        assert_eq!(Transport::checked(response).unwrap(), Value::Null);
    }

    Mock::given(method("GET"))
        .and(path("/ok-200-html"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw("<html>unexpected</html>", "text/html"),
        )
        .mount(&server)
        .await;
    let url = format!("{}/ok-200-html", server.uri()).parse().unwrap();
    let err = transport
        .send(reqwest::Method::GET, url, None, None, &[])
        .await
        .err()
        .expect("200 HTML response must fail JSON parsing");
    assert_eq!(err.to_string(), "Malformed cloud response");
}

#[tokio::test]
async fn transport_preserves_json_error_reasons_and_auth_expiry_codes() {
    let server = MockServer::start().await;
    let transport = Transport::new(config(&server, "transport-json-errors")).unwrap();

    let send_get = |route: &str| {
        let transport = transport.clone();
        let url: reqwest::Url = format!("{}{route}", server.uri()).parse().unwrap();
        async move {
            transport
                .send(reqwest::Method::GET, url, None, None, &[])
                .await
                .unwrap()
        }
    };

    Mock::given(method("GET"))
        .and(path("/rpc-seat-limit"))
        .respond_with(
            ResponseTemplate::new(400)
                .set_body_json(json!({"message": "Workspace seat limit reached"})),
        )
        .mount(&server)
        .await;
    assert_eq!(
        Transport::checked_reason(send_get("/rpc-seat-limit").await)
            .unwrap_err()
            .to_string(),
        "Workspace seat limit reached"
    );
    assert_eq!(
        Transport::checked(send_get("/rpc-seat-limit").await)
            .unwrap_err()
            .to_string(),
        "Cloud service returned HTTP 400 Bad Request"
    );

    Mock::given(method("GET"))
        .and(path("/rpc-forbidden-reason"))
        .respond_with(
            ResponseTemplate::new(403).set_body_json(json!({"message": "Only admins can invite"})),
        )
        .mount(&server)
        .await;
    assert_eq!(
        Transport::checked_reason(send_get("/rpc-forbidden-reason").await)
            .unwrap_err()
            .to_string(),
        "Only admins can invite"
    );
    assert_eq!(
        Transport::checked(send_get("/rpc-forbidden-reason").await)
            .unwrap_err()
            .to_string(),
        "This account does not have permission"
    );

    for (route, status, body) in [
        (
            "/auth-invalid-grant",
            400u16,
            json!({"error": "invalid_grant", "error_description": "Invalid Refresh Token"}),
        ),
        (
            "/auth-token-not-found",
            400,
            json!({"code": 400, "error_code": "refresh_token_not_found", "msg": "Not found"}),
        ),
        ("/auth-401-json", 401, json!({"message": "JWT expired"})),
    ] {
        Mock::given(method("GET"))
            .and(path(route))
            .respond_with(ResponseTemplate::new(status).set_body_json(body))
            .mount(&server)
            .await;
        assert_eq!(
            Transport::checked(send_get(route).await)
                .unwrap_err()
                .to_string(),
            SESSION_EXPIRED,
            "checked {route}"
        );
        assert_eq!(
            Transport::checked_reason(send_get(route).await)
                .unwrap_err()
                .to_string(),
            SESSION_EXPIRED,
            "checked_reason {route}"
        );
    }
}

#[tokio::test]
async fn workspace_directory_pages_and_cancelled_mutations_obey_scope() {
    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("cloud.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let cloud = fixture_cloud(&runtime, &server, Arc::new(MemoryStore::default())).await;
    let rows = (0..129).map(|index| json!({"workspace_id":uuid::Uuid::new_v4().to_string(),"role":"member","workspaces":{"name":format!("Workspace {index}")}})).collect::<Vec<_>>();
    Mock::given(method("GET"))
        .and(path("/rest/v1/workspace_memberships"))
        .and(query_param("offset", "0"))
        .respond_with(ResponseTemplate::new(200).set_body_json(&rows[..128]))
        .expect(2)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/rest/v1/workspace_memberships"))
        .and(query_param("offset", "128"))
        .respond_with(ResponseTemplate::new(200).set_body_json(&rows[128..]))
        .expect(2)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/list_my_workspace_invitations"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .expect(2)
        .mount(&server)
        .await;
    let scope = cloud.scope();
    let first = cloud
        .load_page(
            Surface::Teams,
            RequestGate::default().next(scope.clone()),
            0,
        )
        .await
        .unwrap();
    let second = cloud
        .load_page(
            Surface::Teams,
            RequestGate::default().next(scope.clone()),
            1,
        )
        .await
        .unwrap();
    first.validate(&scope).unwrap();
    second.validate(&scope).unwrap();
    assert_eq!(first.rows.len(), 128);
    assert_eq!(second.rows.len(), 1);
    assert_ne!(first.rows[0].id, second.rows[0].id);
    let request = RequestGate::default().next(scope);
    request.cancel.cancel();
    assert!(matches!(
        cloud
            .perform(
                Surface::Teams,
                request,
                Mutation {
                    operation: super::panels::operation(Action::CreateWorkspace, "Create"),
                    fields: Arc::from([(Arc::from("name"), Arc::from("Must not create"))])
                }
            )
            .await,
        Err(ServiceError::Cancelled)
    ));
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn publication_projects_participant_names_and_meeting_time() {
    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("cloud.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let cloud = fixture_cloud(&runtime, &server, Arc::new(MemoryStore::default())).await;
    let document = json!({"type":"doc","content":[{"type":"paragraph"}]});
    let scope = seed_summary(&runtime, document.clone()).await;
    let session = scope.session_id.clone().unwrap();
    runtime.service(move |services| async move {
        sqlx::query("UPDATE sessions SET started_at = '2026-09-18T10:00:00Z' WHERE id = ?")
            .bind(session.0.as_ref()).execute(services.db.pool()).await.unwrap();
        for (id, name, source) in [("one", "  Ada   李 ", "calendar"), ("two", "Ada 李", "calendar"), ("three", "Excluded", "excluded")] {
            sqlx::query("INSERT INTO session_participants (id, session_id, workspace_id, human_id, display_name, source) VALUES (?, ?, ?, ?, ?, ?)")
                .bind(id).bind(session.0.as_ref()).bind(ACCOUNT).bind(id).bind(name).bind(source)
                .execute(services.db.pool()).await.unwrap();
        }
        Ok(())
    }).unwrap().receive().await.unwrap();
    create_share_rpc(&server).await;
    Mock::given(method("PUT"))
        .and(path(format!("/sync/shares/{SHARE}/snapshot")))
        .and(body_partial_json(
            json!({"participants":["Ada 李"], "meetingAt":"2026-09-18T10:00:00Z"}),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(snapshot(1, document)))
        .expect(1)
        .mount(&server)
        .await;
    share_action(&cloud, &scope, Action::CreateShare)
        .await
        .unwrap();
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn deleting_a_shared_note_revokes_its_share_and_clears_the_cache() {
    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("cloud.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let cloud = fixture_cloud(&runtime, &server, Arc::new(MemoryStore::default())).await;
    let document = json!({"type":"doc","content":[{"type":"paragraph"}]});
    let scope = seed_summary(&runtime, document.clone()).await;
    let session = scope.session_id.clone().unwrap();
    create_share_rpc(&server).await;
    Mock::given(method("PUT"))
        .and(path(format!("/sync/shares/{SHARE}/snapshot")))
        .respond_with(ResponseTemplate::new(200).set_body_json(snapshot(1, document)))
        .mount(&server)
        .await;
    share_action(&cloud, &scope, Action::CreateShare)
        .await
        .unwrap();
    Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/delete_session_share_by_session"))
        .and(body_partial_json(json!({"p_session_id": session.0.as_ref()})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{"share_id": SHARE, "access_version": 2, "deleted_at": "2026-01-01T00:00:00Z", "was_deleted": true}])))
        .expect(1)
        .mount(&server)
        .await;
    let local_copies = || {
        runtime
            .service(|services| async move {
                let pool = services.db.pool();
                let count = |sql| async move {
                    sqlx::query_scalar::<_, i64>(sql)
                        .bind(SHARE)
                        .fetch_one(pool)
                        .await
                        .unwrap()
                };
                let journal = count("SELECT COUNT(*) FROM app_settings WHERE id LIKE 'gpui.share.%' AND json_extract(value_json, '$.share_id') = ?").await;
                let cache = count("SELECT COUNT(*) FROM shared_session_cache WHERE share_id = ?").await;
                Ok((journal, cache))
            })
            .unwrap()
            .receive()
    };
    cloud
        .revoke_deleted_shares(vec![session.clone()])
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!(local_copies().await.unwrap(), (1, 1));
    let id = session.clone();
    runtime
        .service(move |services| async move {
            sqlx::query("UPDATE sessions SET deleted_at = '2026-01-01T00:00:00.000Z' WHERE id = ?")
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
    cloud
        .revoke_deleted_shares(vec![session])
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!(local_copies().await.unwrap(), (0, 0));
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn deleting_a_note_shared_from_another_device_revokes_its_share() {
    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("cloud.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let cloud = fixture_cloud(&runtime, &server, Arc::new(MemoryStore::default())).await;
    let scope = seed_summary(
        &runtime,
        json!({"type":"doc","content":[{"type":"paragraph"}]}),
    )
    .await;
    let session = scope.session_id.clone().unwrap();
    Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/delete_session_share_by_session"))
        .and(body_json(json!({"p_workspace_id": ACCOUNT, "p_session_id": session.0.as_ref()})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{"share_id": SHARE, "access_version": 2, "deleted_at": "2026-01-01T00:00:00Z", "was_deleted": true}])))
        .expect(1)
        .mount(&server)
        .await;
    let id = session.clone();
    let other = uuid::Uuid::new_v4().to_string();
    let other_share = other.clone();
    runtime
        .service(move |services| async move {
            for (share, session) in [(SHARE, id.0.as_ref()), (&*other_share, "another-note")] {
                sqlx::query("INSERT INTO shared_session_cache (share_id, viewer_user_id, workspace_id, session_id, content_revision, access_version, published_at) VALUES (?, ?, ?, ?, 1, 1, '2026-01-01T00:00:00Z')")
                    .bind(share).bind(ACCOUNT).bind(ACCOUNT).bind(session)
                    .execute(services.db.pool()).await.unwrap();
            }
            sqlx::query("UPDATE sessions SET deleted_at = '2026-01-01T00:00:00.000Z' WHERE id = ?")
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
    cloud
        .revoke_deleted_shares(vec![session])
        .unwrap()
        .receive()
        .await
        .unwrap();
    let cached = runtime
        .service(|services| async move {
            Ok(
                sqlx::query_scalar::<_, String>("SELECT share_id FROM shared_session_cache")
                    .fetch_all(services.db.pool())
                    .await
                    .unwrap(),
            )
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!(cached, [other]);
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn publication_preserves_existing_attachment_ids_and_cache_metadata() {
    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("cloud.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let cloud = fixture_cloud(&runtime, &server, Arc::new(MemoryStore::default())).await;
    let document = json!({"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"Draft"}]}]});
    let scope = seed_summary(&runtime, document.clone()).await;
    let attachment = uuid::Uuid::new_v4().to_string();
    let mut first = snapshot(1, document.clone());
    first["attachments"] = json!([{"id":attachment,"filename":"diagram.png","contentType":"image/png","sizeBytes":16,"sha256":"fixture-digest"}]);
    Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/create_session_share"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{"share_id":SHARE}])))
        .expect(1)
        .mount(&server)
        .await;
    let initial = Mock::given(method("PUT"))
        .and(path(format!("/sync/shares/{SHARE}/snapshot")))
        .respond_with(ResponseTemplate::new(200).set_body_json(first.clone()))
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    share_action(&cloud, &scope, Action::CreateShare)
        .await
        .unwrap();
    drop(initial);
    first["contentRevision"] = json!(2);
    Mock::given(method("PUT"))
        .and(path(format!("/sync/shares/{SHARE}/snapshot")))
        .and(body_partial_json(
            json!({"baseRevision":1,"attachmentIds":[attachment]}),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(first))
        .expect(1)
        .mount(&server)
        .await;
    share_action(&cloud, &scope, Action::PublishShare)
        .await
        .unwrap();
    runtime
        .service(move |services| async move {
            let value: String = sqlx::query_scalar(
                "SELECT attachments_json FROM shared_session_cache WHERE share_id = ?",
            )
            .bind(SHARE)
            .fetch_one(services.db.pool())
            .await
            .unwrap();
            assert_eq!(
                serde_json::from_str::<Value>(&value).unwrap()[0]["id"],
                attachment
            );
            Ok(())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn invitations_use_current_email_contract_and_report_clipboard_fallback() {
    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("cloud.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let cloud = fixture_cloud(&runtime, &server, Arc::new(MemoryStore::default())).await;
    let invitation = uuid::Uuid::new_v4().to_string();
    let token = "a".repeat(43);
    Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/create_workspace_invitation"))
        .and(body_json(
            json!({"p_workspace_id":ACCOUNT,"p_invitee_email":"member@example.invalid"}),
        ))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!([{"invitation_id":invitation,"invite_token":token}])),
        )
        .expect(2)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/rest/v1/workspace_memberships"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(
                json!([{"workspace_id":ACCOUNT,"workspaces":{"name":"Fixture team"}}]),
            ),
        )
        .expect(2)
        .mount(&server)
        .await;
    let email = Mock::given(method("POST")).and(path(format!("/workspaces/invitations/{invitation}/email"))).and(body_json(json!({"workspaceId":ACCOUNT,"inviteToken":token,"workspaceName":"Fixture team","fromName":"fixture@example.invalid"}))).respond_with(ResponseTemplate::new(204)).expect(1).mount_as_scoped(&server).await;
    let scope = Scope {
        workspace_id: Some(ACCOUNT.into()),
        ..cloud.scope()
    };
    let mutation = || Mutation {
        operation: super::panels::operation(Action::InviteMember, "Invite"),
        fields: Arc::from([(Arc::from("email"), Arc::from("member@example.invalid"))]),
    };
    cloud
        .perform(
            Surface::Teams,
            RequestGate::default().next(scope.clone()),
            mutation(),
        )
        .await
        .unwrap();
    assert!(cloud.core.notice.lock().await.is_none());
    drop(email);
    Mock::given(method("POST"))
        .and(path(format!("/workspaces/invitations/{invitation}/email")))
        .respond_with(ResponseTemplate::new(502))
        .expect(1)
        .mount(&server)
        .await;
    cloud
        .perform(
            Surface::Teams,
            RequestGate::default().next(scope),
            mutation(),
        )
        .await
        .unwrap();
    assert_eq!(
        cloud.core.notice.lock().await.as_deref(),
        Some("Email unavailable. Invitation link copied instead")
    );
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn encryption_setup_never_replaces_an_existing_server_identity_and_pause_is_durable() {
    use super::calls::CloudCalls;
    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("cloud.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let store = Arc::new(MemoryStore::default());
    let cloud = fixture_cloud(&runtime, &server, store.clone()).await;
    let mut gate = RequestGate::default();
    let mut request = || gate.next(cloud.scope());
    let mutation = |action| Mutation {
        operation: super::panels::operation(action, "Encryption fixture"),
        fields: Arc::from([]),
    };
    let conflicting = Mock::given(method("PUT"))
        .and(path("/sync/e2ee/identity"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"keyId":"ExistingAccountKey"})),
        )
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    let rejected = cloud
        .perform(
            Surface::CloudSync,
            request(),
            mutation(Action::SetupEncryption),
        )
        .await
        .unwrap_err();
    assert!(
        rejected
            .to_string()
            .contains("Account already has encryption"),
        "{rejected}"
    );
    assert!(
        store
            .read(format!("fixture:{ACCOUNT}:recovery"))
            .await
            .unwrap()
            .is_none()
    );
    let candidate = store
        .read(format!("fixture:{ACCOUNT}:candidate-recovery"))
        .await
        .unwrap()
        .unwrap();
    let key = anlg_e2ee::RecoveryKey::parse(&candidate).unwrap();
    drop(conflicting);
    Mock::given(method("PUT"))
        .and(path("/sync/e2ee/identity"))
        .and(body_json(json!({"keyId":key.key_id()})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"keyId":key.key_id()})))
        .expect(1)
        .mount(&server)
        .await;
    cloud
        .perform(
            Surface::CloudSync,
            request(),
            mutation(Action::SetupEncryption),
        )
        .await
        .unwrap();
    assert_eq!(
        store
            .read(format!("fixture:{ACCOUNT}:recovery"))
            .await
            .unwrap()
            .unwrap()
            .as_str(),
        candidate.as_str()
    );
    assert!(
        cloud
            .perform(
                Surface::CloudSync,
                request(),
                mutation(Action::SetupEncryption)
            )
            .await
            .is_err()
    );
    cloud
        .perform(Surface::CloudSync, request(), mutation(Action::PauseSync))
        .await
        .unwrap();
    assert!(!cloud.sync_state().await.unwrap().enabled);
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn account_counts_a_paid_workspace_seat_as_pro_without_offering_a_trial() {
    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("account.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let cloud = fixture_cloud(&runtime, &server, Arc::new(MemoryStore::default())).await;
    const WORKSPACE: &str = "5b0f2a3c-9d7e-4a51-8f6b-2c1d0e9a8b7c";
    Mock::given(method("GET"))
        .and(path("/rest/v1/workspace_memberships"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            {"workspace_id": WORKSPACE, "role": "member",
             "workspaces": {"id": WORKSPACE, "name": "Acme", "kind": "shared"}},
            {"workspace_id": ACCOUNT, "role": "owner",
             "workspaces": {"id": ACCOUNT, "name": "Personal", "kind": "personal"}}
        ])))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/get_workspace_access"))
        .and(body_json(json!({"p_workspace_id": WORKSPACE})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            {"workspace_role": "member", "workspace_tier": "team", "capabilities": [],
             "seat_limit": 10, "used_seats": 4}
        ])))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/subscription/can-start-trial"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"canStartTrial": true})))
        .expect(0)
        .mount(&server)
        .await;

    let account = cloud.account().await.unwrap();
    let now = crate::product::account::now();
    assert!(account.is_pro(now));
    assert!(!account.can_start_trial(now));
    let seats = account.workspaces.as_deref().unwrap();
    assert_eq!(seats.len(), 1);
    assert_eq!((seats[0].used_seats, seats[0].seat_limit), (4, Some(10)));
    assert_eq!(
        account.user.unwrap().email.as_deref(),
        Some("fixture@example.invalid")
    );
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn an_account_load_still_waiting_on_the_network_does_not_hold_up_shutdown() {
    struct Stalled(std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>);
    impl wiremock::Respond for Stalled {
        fn respond(&self, _: &wiremock::Request) -> ResponseTemplate {
            if let Some(entered) = self.0.lock().unwrap().take() {
                let _ = entered.send(());
            }
            ResponseTemplate::new(200)
                .set_body_json(json!([]))
                .set_delay(std::time::Duration::from_secs(60))
        }
    }

    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("account.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let cloud = fixture_cloud(&runtime, &server, Arc::new(MemoryStore::default())).await;
    let (entered, requested) = tokio::sync::oneshot::channel();
    Mock::given(method("GET"))
        .and(path("/rest/v1/workspace_memberships"))
        .respond_with(Stalled(std::sync::Mutex::new(Some(entered))))
        .mount(&server)
        .await;

    let account = tokio::spawn(cloud.account());
    requested.await.unwrap();
    runtime.shutdown().await.unwrap();
    assert!(matches!(
        account.await.unwrap(),
        Err(ServiceError::Cancelled)
    ));
}

#[tokio::test]
async fn onboarding_trial_check_start_and_work_email_switch_round_trip() {
    use crate::product::onboarding::{TrialEligibility, TrialOffer, TrialStartOutcome};

    #[derive(Default)]
    struct RecordingHost {
        opened: Arc<std::sync::Mutex<Vec<reqwest::Url>>>,
    }

    impl CloudHost for RecordingHost {
        fn open_url(&self, url: reqwest::Url) -> BoxFuture<'static, desktop_runtime::Result<()>> {
            self.opened.lock().unwrap().push(url);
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
            Box::pin(async { Ok(()) })
        }
    }

    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("onboarding-trial.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let store = Arc::new(MemoryStore::default());
    store
        .write(
            "fixture:session".into(),
            Zeroizing::new(session(now() + 3600, "fixture-token").to_string()),
        )
        .await
        .unwrap();
    let opened = Arc::new(std::sync::Mutex::new(Vec::new()));
    let cloud = CloudServices::new(
        runtime.clone(),
        config(&server, "fixture"),
        store,
        Arc::new(RecordingHost {
            opened: opened.clone(),
        }),
    )
    .await
    .unwrap();
    Mock::given(method("GET"))
        .and(path("/rest/v1/workspace_memberships"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .mount(&server)
        .await;
    let expected_client_version = format!("desktop@{}", crate::platform::package::VERSION);
    Mock::given(method("GET"))
        .and(path("/subscription/can-start-trial"))
        .and(wiremock::matchers::header(
            "x-anarlog-client-version",
            expected_client_version.as_str(),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "canStartTrial": true,
            "reason": "eligible",
            "offer": "personal_email",
            "trialDays": 7
        })))
        .mount(&server)
        .await;

    {
        let _no_start = Mock::given(method("POST"))
            .and(path("/subscription/start-trial"))
            .respond_with(ResponseTemplate::new(500))
            .expect(0)
            .mount_as_scoped(&server)
            .await;
        let hold = super::account::hold_auto_trial();
        let mut published = Vec::new();
        cloud
            .sync_account_and_maybe_start_trial(|account| published.push(account))
            .await;
        assert_eq!(published.len(), 1);
        assert!(published[0].trial_eligible);
        drop(hold);
    }

    {
        let _no_start = Mock::given(method("POST"))
            .and(path("/subscription/start-trial"))
            .respond_with(ResponseTemplate::new(500))
            .expect(0)
            .mount_as_scoped(&server)
            .await;
        let mismatch = cloud
            .start_onboarding_trial("00000000-0000-0000-0000-000000000000".into())
            .await;
        assert!(matches!(mismatch, Err(ServiceError::Cancelled)));
    }

    let check = cloud.trial_check().await.unwrap();
    assert_eq!(
        check.eligibility,
        TrialEligibility {
            can_start_trial: true,
            offer: Some(TrialOffer::PersonalEmail),
            trial_days: Some(7),
        }
    );
    assert_eq!(check.email.as_deref(), Some("fixture@example.invalid"));

    {
        let _start = Mock::given(method("POST"))
            .and(path("/subscription/start-trial"))
            .and(wiremock::matchers::header(
                "x-anarlog-client-version",
                expected_client_version.as_str(),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "started": true,
                "reason": "started",
                "offer": "work_email",
                "trialDays": 30
            })))
            .expect(1)
            .mount_as_scoped(&server)
            .await;
        let _renew = Mock::given(method("POST"))
            .and(path("/auth/v1/token"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(session(now() + 7200, "token-next")),
            )
            .expect(1)
            .mount_as_scoped(&server)
            .await;
        let outcome = cloud
            .start_onboarding_trial(check.account_id.clone())
            .await
            .unwrap();
        assert_eq!(
            outcome,
            TrialStartOutcome::Started {
                offer: Some(TrialOffer::WorkEmail),
                trial_days: Some(30),
            }
        );
    }

    let normal = cloud.core.auth.begin_sign_in().await.unwrap();
    assert!(normal.query_pairs().all(|(key, _)| key != "account"));
    Mock::given(method("POST"))
        .and(path("/auth/v1/logout"))
        .respond_with(ResponseTemplate::new(204))
        .mount(&server)
        .await;
    cloud.switch_to_work_email().await.unwrap();
    assert!(cloud.auth_provider().identity().account_id.is_none());
    let urls = opened.lock().unwrap().clone();
    assert_eq!(urls.len(), 1);
    assert!(
        urls[0]
            .query_pairs()
            .any(|(key, value)| key == "account" && value == "switch")
    );
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn returning_from_checkout_renews_the_session_so_the_new_plan_shows() {
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("account.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let cloud = fixture_cloud(&runtime, &server, Arc::new(MemoryStore::default())).await;
    let pro = format!(
        "header.{}.signature",
        URL_SAFE_NO_PAD.encode(json!({"entitlements": ["hyprnote_pro"]}).to_string())
    );
    Mock::given(method("POST"))
        .and(path("/auth/v1/token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(session(now() + 3600, &pro)))
        .expect(1)
        .mount(&server)
        .await;
    cloud.refresh(true).await.unwrap();
    let account = cloud.account().await.unwrap();
    assert!(account.is_pro(crate::product::account::now()));
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn an_account_fetched_before_checkout_does_not_overwrite_the_renewed_plan() {
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    struct Delayed(std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>);
    impl wiremock::Respond for Delayed {
        fn respond(&self, _: &wiremock::Request) -> ResponseTemplate {
            if let Some(entered) = self.0.lock().unwrap().take() {
                let _ = entered.send(());
            }
            ResponseTemplate::new(200)
                .set_body_json(json!([]))
                .set_delay(std::time::Duration::from_secs(2))
        }
    }

    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("account-order.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let cloud = fixture_cloud(&runtime, &server, Arc::new(MemoryStore::default())).await;
    let pro = format!(
        "header.{}.signature",
        URL_SAFE_NO_PAD.encode(json!({"entitlements": ["hyprnote_pro"]}).to_string())
    );
    let (entered, requested) = tokio::sync::oneshot::channel();
    Mock::given(method("GET"))
        .and(path("/rest/v1/workspace_memberships"))
        .and(wiremock::matchers::header(
            "authorization",
            "Bearer fixture-token",
        ))
        .respond_with(Delayed(std::sync::Mutex::new(Some(entered))))
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/rest/v1/workspace_memberships"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/auth/v1/token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(session(now() + 3600, &pro)))
        .mount(&server)
        .await;

    let published = std::sync::Mutex::new(Vec::new());
    let publish = |account: crate::product::account::Account| {
        published.lock().unwrap().push(account);
    };
    let before_checkout = cloud.sync_account_and_maybe_start_trial(publish);
    let after_checkout = async {
        requested.await.unwrap();
        cloud.refresh(true).await.unwrap();
        cloud.sync_account_and_maybe_start_trial(publish).await;
    };
    tokio::join!(before_checkout, after_checkout);

    let published = published.into_inner().unwrap();
    let shown = published.last().expect("an account was published");
    assert!(shown.is_pro(crate::product::account::now()));
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn share_popover_publishes_later_edits_before_sharing_or_emailing_them() {
    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("cloud.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let cloud = fixture_cloud(&runtime, &server, Arc::new(MemoryStore::default())).await;
    let document = json!({"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"Decisions"}]}]});
    let scope = seed_summary(&runtime, document.clone()).await;
    create_share_rpc(&server).await;
    Mock::given(method("PUT"))
        .and(path(format!("/sync/shares/{SHARE}/snapshot")))
        .and(body_partial_json(json!({"baseRevision":0,"body":document})))
        .respond_with(ResponseTemplate::new(200).set_body_json(snapshot(1, document.clone())))
        .expect(1)
        .mount(&server)
        .await;
    let invitation = uuid::Uuid::new_v4().to_string();
    Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/create_session_access_invitation"))
        .and(body_json(json!({"p_share_id":SHARE,"p_invitee_email":"maya@northwind.example","p_capability":"viewer"})))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            json!([{"invitation_id":invitation,"invite_token":"a".repeat(43)}]),
        ))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(format!(
            "/shared-notes/invitations/{invitation}/email"
        )))
        .respond_with(ResponseTemplate::new(204))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/get_session_share_management"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!([{"share_id":SHARE,
            "general_scope":"restricted","general_workspace_id":null,"has_active_link":false}])),
        )
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/list_session_share_access"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{"entry_type":"invitation",
            "entry_id":invitation,"user_id":null,"user_email":"maya@northwind.example","capability":"viewer"}])))
        .mount(&server)
        .await;
    let share = cloud
        .share_command(
            scope.clone(),
            ShareCommand::Invite(vec!["Maya@Northwind.example".into()]),
        )
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(share.general, GeneralAccess::Restricted);
    let entry = share.access[0].clone();
    assert_eq!(entry.kind, crate::product::sharing::EntryKind::Invitation);
    Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/revoke_session_access_invitation"))
        .and(body_json(json!({"p_invitation_id":invitation})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .expect(1)
        .mount(&server)
        .await;
    cloud
        .share_command(scope.clone(), ShareCommand::Remove(entry))
        .await
        .unwrap()
        .unwrap();
    let edited = json!({"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"Revised decisions"}]}]});
    let session = scope.session_id.clone().unwrap();
    let body = edited.to_string();
    runtime
        .service(move |services| async move {
            sqlx::query("UPDATE session_documents SET body = ? WHERE session_id = ?")
                .bind(body)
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
    Mock::given(method("PUT"))
        .and(path(format!("/sync/shares/{SHARE}/snapshot")))
        .and(body_partial_json(json!({"baseRevision":1,"body":edited})))
        .respond_with(ResponseTemplate::new(200).set_body_json(snapshot(2, edited.clone())))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/get_session_share_workspace_slug"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!([{"workspace_share_slug":null}])),
        )
        .mount(&server)
        .await;
    for _ in 0..2 {
        cloud
            .share_command(scope.clone(), ShareCommand::CopyLink)
            .await
            .unwrap()
            .unwrap();
    }
    Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/list_session_share_recap_recipients"))
        .and(body_json(
            json!({"p_share_id":SHARE,"p_emails":["lee@northwind.example"]}),
        ))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!([{"email":"lee@northwind.example"}])),
        )
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(format!("/shared-notes/{SHARE}/recap/email")))
        .and(body_partial_json(
            json!({"recipients": ["lee@northwind.example"], "footer": false,
            "noteTitle": "Web snapshot", "noteBody": "Revised decisions"}),
        ))
        .respond_with(ResponseTemplate::new(204))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/get_session_share_management"))
        .respond_with(ResponseTemplate::new(503))
        .with_priority(1)
        .mount(&server)
        .await;
    let refreshed = cloud
        .share_command(
            scope,
            ShareCommand::EmailRecap {
                recipients: vec!["lee@northwind.example".into()],
                footer: false,
            },
        )
        .await
        .unwrap();
    assert!(refreshed.is_err());
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn recap_invites_only_recipients_the_api_wont_email_and_stops_if_an_invite_fails() {
    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("cloud.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let cloud = fixture_cloud(&runtime, &server, Arc::new(MemoryStore::default())).await;
    let document = json!({"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"Decisions"}]}]});
    let scope = seed_summary(&runtime, document.clone()).await;
    create_share_rpc(&server).await;
    Mock::given(method("PUT"))
        .and(path(format!("/sync/shares/{SHARE}/snapshot")))
        .respond_with(ResponseTemplate::new(200).set_body_json(snapshot(1, document)))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/get_session_share_management"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!([{"share_id":SHARE,
            "general_scope":"restricted","general_workspace_id":null,"has_active_link":false}])),
        )
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/list_session_share_access"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/list_session_share_recap_recipients"))
        .and(body_json(json!({"p_share_id":SHARE,"p_emails":[
            "maya@northwind.example","jordan@contoso.example","admin@lumen.example",
            "sam@contoso.example","lee@northwind.example"]})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            {"email":"maya@northwind.example"},
            {"email":"jordan@contoso.example"},
            {"email":"admin@lumen.example"}])))
        .mount(&server)
        .await;
    let recipients: Vec<String> = [
        "Fixture@Example.invalid",
        "MAYA@northwind.example",
        "jordan@contoso.example",
        "Admin@Lumen.example",
        "sam@contoso.example",
        "lee@northwind.example",
    ]
    .map(Into::into)
    .into();
    let failed_invite = Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/create_session_access_invitation"))
        .respond_with(ResponseTemplate::new(500))
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    let no_recap = Mock::given(method("POST"))
        .and(path(format!("/shared-notes/{SHARE}/recap/email")))
        .respond_with(ResponseTemplate::new(204))
        .expect(0)
        .mount_as_scoped(&server)
        .await;
    let error = cloud
        .share_command(
            scope.clone(),
            ShareCommand::EmailRecap {
                recipients: recipients.clone(),
                footer: true,
            },
        )
        .await
        .unwrap_err();
    assert!(
        matches!(&error, ServiceError::Failed(message)
            if message.as_ref() == "Could not invite everyone, so the meeting notes were not sent."),
        "{error}"
    );
    drop(failed_invite);
    drop(no_recap);

    let sam = uuid::Uuid::new_v4().to_string();
    let lee = uuid::Uuid::new_v4().to_string();
    for (email, invitation) in [
        ("sam@contoso.example", &sam),
        ("lee@northwind.example", &lee),
    ] {
        Mock::given(method("POST"))
            .and(path("/rest/v1/rpc/create_session_access_invitation"))
            .and(body_json(
                json!({"p_share_id":SHARE,"p_invitee_email":email,"p_capability":"viewer"}),
            ))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(
                    json!([{"invitation_id":invitation,"invite_token":"a".repeat(43)}]),
                ),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path(format!(
                "/shared-notes/invitations/{invitation}/email"
            )))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
    }
    Mock::given(method("POST"))
        .and(path(format!("/shared-notes/{SHARE}/recap/email")))
        .and(body_partial_json(
            json!({"recipients": recipients, "footer": true}),
        ))
        .respond_with(ResponseTemplate::new(204))
        .expect(1)
        .mount(&server)
        .await;
    let before = server.received_requests().await.unwrap().len();
    cloud
        .share_command(
            scope,
            ShareCommand::EmailRecap {
                recipients,
                footer: true,
            },
        )
        .await
        .unwrap()
        .unwrap();
    let sent: Vec<String> = server.received_requests().await.unwrap()[before..]
        .iter()
        .map(|request| request.url.path().to_owned())
        .filter(|path| path.contains("invitation") || path.ends_with("/recap/email"))
        .collect();
    assert_eq!(
        sent,
        [
            "/rest/v1/rpc/create_session_access_invitation".to_owned(),
            format!("/shared-notes/invitations/{sam}/email"),
            "/rest/v1/rpc/create_session_access_invitation".to_owned(),
            format!("/shared-notes/invitations/{lee}/email"),
            format!("/shared-notes/{SHARE}/recap/email"),
        ]
    );
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn recap_rejections_explain_missing_access_and_the_daily_email_limit() {
    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("cloud.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let cloud = fixture_cloud(&runtime, &server, Arc::new(MemoryStore::default())).await;
    let document = json!({"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"Decisions"}]}]});
    let scope = seed_summary(&runtime, document.clone()).await;
    create_share_rpc(&server).await;
    Mock::given(method("PUT"))
        .and(path(format!("/sync/shares/{SHARE}/snapshot")))
        .respond_with(ResponseTemplate::new(200).set_body_json(snapshot(1, document)))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/list_session_share_recap_recipients"))
        .and(body_json(
            json!({"p_share_id":SHARE,"p_emails":["lee@northwind.example"]}),
        ))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!([{"email":"lee@northwind.example"}])),
        )
        .mount(&server)
        .await;
    for (status, code, message) in [
        (
            400,
            "shared_note_recap_recipient_not_invited",
            "Some recipients don't have access to this note yet. Invite them, then email the notes.",
        ),
        (
            429,
            "email_quota_exceeded",
            "You've reached today's email limit. Try again tomorrow.",
        ),
    ] {
        let rejected = Mock::given(method("POST"))
            .and(path(format!("/shared-notes/{SHARE}/recap/email")))
            .respond_with(
                ResponseTemplate::new(status)
                    .set_body_json(json!({"error": {"code": code, "message": "Rejected"}})),
            )
            .expect(1)
            .mount_as_scoped(&server)
            .await;
        let error = cloud
            .share_command(
                scope.clone(),
                ShareCommand::EmailRecap {
                    recipients: vec!["lee@northwind.example".into()],
                    footer: true,
                },
            )
            .await
            .unwrap_err();
        assert!(
            matches!(&error, ServiceError::Failed(text) if text.as_ref() == message),
            "{code}: {error}"
        );
        drop(rejected);
    }
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn recap_invites_nobody_when_the_api_predates_recap_recipients() {
    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("cloud.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let cloud = fixture_cloud(&runtime, &server, Arc::new(MemoryStore::default())).await;
    let document = json!({"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"Decisions"}]}]});
    let scope = seed_summary(&runtime, document.clone()).await;
    create_share_rpc(&server).await;
    Mock::given(method("PUT"))
        .and(path(format!("/sync/shares/{SHARE}/snapshot")))
        .respond_with(ResponseTemplate::new(200).set_body_json(snapshot(1, document)))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/get_session_share_management"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!([{"share_id":SHARE,
            "general_scope":"restricted","general_workspace_id":null,"has_active_link":false}])),
        )
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/list_session_share_access"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/list_session_share_recap_recipients"))
        .and(body_json(
            json!({"p_share_id":SHARE,"p_emails":["lee@northwind.example"]}),
        ))
        .respond_with(ResponseTemplate::new(404).set_body_json(json!({"code":"PGRST202",
            "message":"Could not find the function public.list_session_share_recap_recipients(p_emails, p_share_id) in the schema cache"})))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/create_session_access_invitation"))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(format!("/shared-notes/{SHARE}/recap/email")))
        .and(body_partial_json(
            json!({"recipients": ["lee@northwind.example"], "footer": true}),
        ))
        .respond_with(ResponseTemplate::new(204))
        .expect(1)
        .mount(&server)
        .await;
    cloud
        .share_command(
            scope.clone(),
            ShareCommand::EmailRecap {
                recipients: vec!["lee@northwind.example".into()],
                footer: true,
            },
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        cloud
            .recap_recipients(scope, vec!["lee@northwind.example".into()])
            .await
            .unwrap(),
        None
    );
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn recap_of_a_note_that_cannot_be_emailed_invites_nobody() {
    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("cloud.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let cloud = fixture_cloud(&runtime, &server, Arc::new(MemoryStore::default())).await;
    let document = json!({"type":"doc","content":[{"type":"paragraph"}]});
    let scope = seed_summary(&runtime, document.clone()).await;
    create_share_rpc(&server).await;
    Mock::given(method("PUT"))
        .and(path(format!("/sync/shares/{SHARE}/snapshot")))
        .respond_with(ResponseTemplate::new(200).set_body_json(snapshot(1, document)))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/list_session_share_access"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/list_session_share_recap_recipients"))
        .and(body_json(
            json!({"p_share_id":SHARE,"p_emails":["lee@northwind.example"]}),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/create_session_access_invitation"))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&server)
        .await;
    let error = cloud
        .share_command(
            scope,
            ShareCommand::EmailRecap {
                recipients: vec!["lee@northwind.example".into()],
                footer: true,
            },
        )
        .await
        .unwrap_err();
    assert!(
        matches!(&error, ServiceError::Failed(message)
            if message.as_ref() == "The published note cannot be emailed"),
        "{error}"
    );
    runtime.shutdown().await.unwrap();
}

#[test]
fn account_share_urls_follow_the_workspace_subdomain_and_desktop_scheme() {
    use super::sharing::account_share_url;
    let production: reqwest::Url = "https://anarlog.so".parse().unwrap();
    assert_eq!(
        account_share_url(&production, SHARE, None, "anarlog").unwrap(),
        format!("https://anarlog.so/share/{SHARE}/")
    );
    assert_eq!(
        account_share_url(&production, SHARE, Some("lumen"), "anarlog-dev").unwrap(),
        format!("https://lumen.anarlog.so/share/{SHARE}/?scheme=anarlog-dev")
    );
    let local: reqwest::Url = "http://localhost:3000".parse().unwrap();
    assert_eq!(
        account_share_url(&local, SHARE, Some("lumen"), "anarlog").unwrap(),
        format!("http://localhost:3000/share/{SHARE}/")
    );
    for slug in ["www", "-lumen", "Lumen", "ab"] {
        assert!(account_share_url(&production, SHARE, Some(slug), "anarlog").is_err());
    }
    assert!(account_share_url(&production, "not-a-share", None, "anarlog").is_err());
}

#[tokio::test]
async fn folder_shares_publish_the_folder_payload_then_grant_a_guest() {
    use super::resources::{ResourceCommand, ResourceKind, is_team_upsell};
    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("cloud.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let cloud = fixture_cloud(&runtime, &server, Arc::new(MemoryStore::default())).await;
    let summary = json!({"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"Findings"}]}]});
    let scope = seed_summary(&runtime, summary.clone()).await;
    let id = scope.session_id.unwrap();
    runtime.service(move |services| async move {
        sqlx::query("INSERT INTO folders (id, path, instructions) VALUES ('f-research', 'Research', 'Customer interviews')").execute(services.db.pool()).await.unwrap();
        sqlx::query("UPDATE sessions SET folder_path = 'Research/Interviews', title = 'Interview' WHERE id = ?").bind(id.0.as_ref()).execute(services.db.pool()).await.unwrap();
        Ok(())
    }).unwrap().receive().await.unwrap();
    let share = uuid::Uuid::new_v4().to_string();
    Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/upsert_shared_resource"))
        .and(body_json(
            json!({"p_resource_type":"folder","p_source_id":"Research","p_title":"Research",
            "p_payload":{"version":1,"path":"Research","instructions":"Customer interviews",
                "notes":[{"title":"Interview","relativeFolderPath":"Interviews","body":summary}]},
            "p_general_workspace_id":null}),
        ))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!([{"share_id":share,"general_workspace_id":null}])),
        )
        .expect(2)
        .mount(&server)
        .await;
    let grant = Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/grant_shared_resource_access"))
        .and(body_json(
            json!({"p_share_id":share,"p_invitee_email":"guest@example.com"}),
        ))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!([{"guest_id":"g","invitee_email":"guest@example.com"}])),
        )
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    let invite = || ResourceCommand::Invite {
        workspace: None,
        email: " Guest@Example.com ".into(),
    };
    cloud
        .resource_command(
            ResourceKind::Folder,
            "Research".into(),
            "Research".into(),
            invite(),
        )
        .await
        .unwrap();
    drop(grant);
    Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/grant_shared_resource_access"))
        .respond_with(
            ResponseTemplate::new(400)
                .set_body_json(json!({"message":"multi-resource guest requires Team membership"})),
        )
        .mount(&server)
        .await;
    let error = cloud
        .resource_command(
            ResourceKind::Folder,
            "Research".into(),
            "Research".into(),
            invite(),
        )
        .await
        .unwrap_err();
    assert!(is_team_upsell(&error));
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn folder_shares_treat_underscore_and_percent_in_folder_names_literally() {
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("cloud.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let notes = |folder: &'static str| {
        runtime
            .service(move |services| async move {
                let payload = super::resources::folder_payload(&services, folder).await?;
                Ok(payload["notes"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|note| {
                        (
                            note["title"].as_str().unwrap().to_owned(),
                            note["relativeFolderPath"].as_str().unwrap().to_owned(),
                        )
                    })
                    .collect::<Vec<_>>())
            })
            .unwrap()
            .receive()
    };
    let long_relative = ["a", "b", "c"]
        .into_iter()
        .map(|c| c.repeat(64))
        .collect::<Vec<_>>()
        .join("/");
    let long_folder = format!("Archived/{long_relative}");
    let overlong_parent = format!(
        "{}/{}/{}/Leaf",
        "p".repeat(70),
        "q".repeat(70),
        "r".repeat(70)
    );
    let overlong_parent_clone = overlong_parent.clone();
    runtime
        .service(move |services| async move {
            sqlx::query(
                "INSERT INTO sessions (id, title, folder_path, created_at) VALUES
            ('1', 'Shared', 'Client_', '2026-01-01'), ('2', 'Nested', 'Client_/Sub', '2026-01-02'),
            ('3', 'Backslash', 'Client_\\Win', '2026-01-03'),
            ('4', 'Private', 'ClientA/private', '2026-01-04'),
            ('5', 'Lower', 'client_/Sub', '2026-01-05'),
            ('6', 'Quota', '100%', '2026-01-06'), ('7', 'Hidden', '100 days/plan', '2026-01-07'),
            ('8', 'Deep', ?1, '2026-01-08'),
            ('9', 'Spaced', 'Clients/ Planning', '2026-01-09'),
            ('10', 'Plain', 'Clients/Planning', '2026-01-10'),
            ('11', 'OverlongLeaf', ?2, '2026-01-11')",
            )
            .bind(&long_folder)
            .bind(&overlong_parent_clone)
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
        notes("Client_").await.unwrap(),
        [
            ("Shared".into(), "".into()),
            ("Nested".into(), "Sub".into()),
            ("Backslash".into(), "Win".into()),
        ]
    );
    assert_eq!(notes("100%").await.unwrap(), [("Quota".into(), "".into())]);
    assert_eq!(
        notes("Archived").await.unwrap(),
        [("Deep".into(), long_relative)]
    );
    assert_eq!(
        notes("Clients").await.unwrap(),
        [
            ("Spaced".into(), " Planning".into()),
            ("Plain".into(), "Planning".into()),
        ]
    );
    let overlong_payload = runtime
        .service(move |services| async move {
            super::resources::folder_payload(&services, &overlong_parent).await
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!(overlong_payload["path"], "Leaf");
    assert_eq!(overlong_payload["notes"][0]["title"], "OverlongLeaf");
    assert_eq!(overlong_payload["notes"][0]["relativeFolderPath"], "");
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn template_shares_publish_the_editable_template_fields() {
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("cloud.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let payload = runtime
        .service(|services| async move {
            sqlx::query("INSERT INTO templates (id, title, description, category, targets_json, sections_json) VALUES ('t', 'Interview', 'Hiring loop', 'Hiring', '[\"Manager\"]', '[{\"title\":\"Signals\"}]')")
                .execute(services.db.pool()).await.unwrap();
            super::resources::template_payload(&services, "t").await
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!(
        payload["template"],
        json!({"title":"Interview","description":"Hiring loop","category":"Hiring",
            "icon":{"type":"icon","value":"notebook-tabs","color":"#9ca3af"},
            "targets":["Manager"],"sections":[{"title":"Signals"}]})
    );
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn enterprise_capture_applies_acknowledges_and_queues_finished_meetings() {
    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("capture.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let cloud = fixture_cloud(&runtime, &server, Arc::new(MemoryStore::default())).await;
    const WORKSPACE: &str = "5b0f2a3c-9d7e-4a51-8f6b-2c1d0e9a8b7c";
    Mock::given(method("GET"))
        .and(path("/rest/v1/workspace_memberships"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            {"workspace_id": WORKSPACE, "role": "member",
             "workspaces": {"id": WORKSPACE, "name": "Acme", "kind": "shared"}}
        ])))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/get_workspace_access"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            {"workspace_role": "member", "workspace_tier": "enterprise",
             "capabilities": ["enterprise.capture"]}
        ])))
        .mount(&server)
        .await;
    let envelope = json!({
        "schema_version": 1, "source_id": "capture-job-1", "revision": 1, "finalized": true,
        "workspace_id": WORKSPACE, "owner_user_id": ACCOUNT,
        "session": {"id": "captured-session", "title": "Board sync", "status": "completed",
            "created_at": "2026-11-17T08:00:00.000Z", "updated_at": "2026-11-17T09:00:00.000Z",
            "started_at": "2026-11-17T08:00:00.000Z", "ended_at": "2026-11-17T09:00:00.000Z"},
        "documents": [], "transcripts": [], "participants": [], "attachments": []
    });
    let envelopes = format!("/v1/workspaces/{WORKSPACE}/session-envelopes");
    let first = Mock::given(method("GET"))
        .and(path(envelopes.clone()))
        .and(query_param("after", "0"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "items": [{"cursor": 1, "jobId": "job-1", "revision": 1, "finalized": true,
                "contentHash": "a".repeat(64), "acknowledged": false,
                "createdAt": "2026-11-17T09:00:00.000Z", "envelope": envelope}],
            "nextCursor": 1, "hasMore": false
        })))
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(format!("{envelopes}/job-1/ack")))
        .and(body_json(
            json!({"consumerId": "fixture-device", "revision": 1, "contentHash": "a".repeat(64)}),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"acknowledged": true})))
        .expect(1)
        .mount(&server)
        .await;
    let url: reqwest::Url = server.uri().parse().unwrap();
    let delivery = cloud.deliver_captures(url.clone()).await.unwrap();
    assert!(delivery.error.is_none(), "{:?}", delivery.error);
    assert_eq!(delivery.completions.len(), 1);
    assert_eq!(
        delivery.completions[0].session.0.as_ref(),
        "captured-session"
    );
    drop(first);
    let title = runtime
        .service(|services| async move {
            Ok(sqlx::query_scalar::<_, String>(
                "SELECT title FROM sessions WHERE id = 'captured-session'",
            )
            .fetch_one(services.db.pool())
            .await
            .unwrap())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!(title, "Board sync");
    Mock::given(method("GET"))
        .and(path(envelopes))
        .and(query_param("after", "1"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"items": [], "nextCursor": 1, "hasMore": false})),
        )
        .expect(2)
        .mount(&server)
        .await;
    assert_eq!(
        cloud
            .deliver_captures(url.clone())
            .await
            .unwrap()
            .completions
            .len(),
        1
    );
    cloud
        .complete_capture("capture-job-1".into())
        .await
        .unwrap();
    assert!(
        cloud
            .deliver_captures(url)
            .await
            .unwrap()
            .completions
            .is_empty()
    );
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn cloud_api_enable_uploads_existing_meetings_and_surfaces_api_errors() {
    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("cloud-api.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let note = runtime
        .create_note("Roadmap".into())
        .unwrap()
        .receive()
        .await
        .unwrap();
    let cloud = fixture_cloud(&runtime, &server, Arc::new(MemoryStore::default())).await;
    let api = super::cloud_api::CloudApi::new(cloud, directory.path().join("cloud-api.json"));
    for enabled in [true, false] {
        Mock::given(method("PUT"))
            .and(path("/v1/cloud-api/settings"))
            .and(body_json(json!({ "enabled": enabled })))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({ "enabled": enabled, "updated_at": null })),
            )
            .expect(1)
            .mount(&server)
            .await;
    }
    Mock::given(method("PUT"))
        .and(path(format!("/v1/sync-snapshots/{}", note.summary.id.0)))
        .and(body_partial_json(json!({ "title": "Roadmap" })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/cloud-api/keys"))
        .respond_with(ResponseTemplate::new(403).set_body_json(
            json!({ "error": { "code": "subscription_required", "message": "Cloud API requires Pro." } }),
        ))
        .mount(&server)
        .await;

    let enabled = api.set_enabled(true).await.unwrap();
    assert_eq!(
        (enabled.enabled, enabled.uploaded, enabled.backfill_failed),
        (true, 1, false)
    );
    let error = api.create_key("Claude Code".into()).await.unwrap_err();
    assert_eq!(error.to_string(), "Cloud API requires Pro.");
    assert!(!api.set_enabled(false).await.unwrap().enabled);
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn cloud_api_uploads_an_edit_saved_while_the_previous_upload_was_in_flight() {
    use super::cloud_api::{CloudApi, Revision};
    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("cloud-api.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let note = runtime
        .create_note("Draft".into())
        .unwrap()
        .receive()
        .await
        .unwrap();
    let id = note.summary.id.0.to_string();
    let cloud = fixture_cloud(&runtime, &server, Arc::new(MemoryStore::default())).await;
    let api = CloudApi::new(cloud, directory.path().join("cloud-api.json"));
    Mock::given(method("GET"))
        .and(path("/v1/cloud-api/settings"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "enabled": true })))
        .mount(&server)
        .await;
    let snapshot = format!("/v1/sync-snapshots/{id}");
    Mock::given(method("PUT"))
        .and(path(snapshot.as_str()))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({}))
                .set_delay(std::time::Duration::from_millis(300)),
        )
        .mount(&server)
        .await;
    let revision = |revision: &str| {
        [Revision {
            id: id.clone(),
            deleted_at: None,
            revision: revision.into(),
            kept_here: false,
        }]
    };
    let uploaded_titles = async || {
        let requests = server.received_requests().await.unwrap();
        requests
            .iter()
            .filter(|request| request.method.as_str() == "PUT" && request.url.path() == snapshot)
            .map(|request| request.body_json::<Value>().unwrap()["title"].clone())
            .collect::<Vec<_>>()
    };
    api.observe(ACCOUNT, &revision("1"));
    let first = tokio::spawn(api.sync(ACCOUNT.into(), false));
    crate::test_support::poll_until("the first snapshot upload", async || {
        !uploaded_titles().await.is_empty()
    })
    .await;
    let renamed = id.clone();
    runtime
        .service(move |services| async move {
            sqlx::query("UPDATE sessions SET title = 'Final' WHERE id = ?")
                .bind(renamed)
                .execute(services.db.pool())
                .await
                .unwrap();
            Ok(())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    api.observe(ACCOUNT, &revision("2"));
    first.await.unwrap().unwrap();
    api.sync(ACCOUNT.into(), false).await.unwrap();
    assert_eq!(uploaded_titles().await, [json!("Draft"), json!("Final")]);
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn an_imported_delete_for_a_note_restored_by_undo_uploads_it_instead() {
    use anlg_desktop_identity::webview_storage::{FILENAME, WebviewStorage};

    use super::cloud_api::{CloudApi, Revision, import_shipping};
    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("cloud-api.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let note = runtime
        .create_note("Restored".into())
        .unwrap()
        .receive()
        .await
        .unwrap();
    let id = note.summary.id.0.to_string();
    let mirror = WebviewStorage::at(directory.path().join(FILENAME));
    mirror
        .write([
            (
                format!("anarlog.cloud-api-pending.v1.{ACCOUNT}"),
                json!({ "upserts": [], "deletes": [id] }).to_string(),
            ),
            (
                format!("anarlog.cloud-api-backfill.v1.{ACCOUNT}"),
                "complete".into(),
            ),
            (
                format!("anarlog.cloud-api-revisions.v1.{ACCOUNT}"),
                json!([[id, "1"]]).to_string(),
            ),
        ])
        .unwrap();
    let progress = directory.path().join("cloud-api.json");
    import_shipping(&progress, &mirror.read().unwrap().unwrap()).unwrap();
    let cloud = fixture_cloud(&runtime, &server, Arc::new(MemoryStore::default())).await;
    let api = CloudApi::new(cloud, progress);
    Mock::given(method("GET"))
        .and(path("/v1/cloud-api/settings"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "enabled": true })))
        .mount(&server)
        .await;
    let snapshot = format!("/v1/sync-snapshots/{id}");
    Mock::given(method("DELETE"))
        .and(path(snapshot.as_str()))
        .respond_with(ResponseTemplate::new(204))
        .expect(0)
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(path(snapshot.as_str()))
        .and(body_partial_json(json!({ "title": "Restored" })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
        .expect(1)
        .mount(&server)
        .await;

    let changes = api.observe(
        ACCOUNT,
        &[Revision {
            id: id.clone(),
            deleted_at: None,
            revision: "1".into(),
            kept_here: false,
        }],
    );
    assert!(changes.upserts.is_empty() && changes.deletes.is_empty());
    api.sync(ACCOUNT.into(), true).await.unwrap();
    api.sync(ACCOUNT.into(), false).await.unwrap();
    server.verify().await;
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn cloud_api_never_uploads_or_deletes_a_note_kept_on_this_device() {
    use super::cloud_api::{CloudApi, REVISIONS_SQL, Revision};
    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("cloud-api.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let mut ids = Vec::new();
    for title in ["Personal", "Kept", "Moving"] {
        let note = runtime
            .create_note(title.into())
            .unwrap()
            .receive()
            .await
            .unwrap();
        ids.push(note.summary.id.0.to_string());
    }
    let [personal, kept, moving] = <[String; 3]>::try_from(ids).unwrap();
    let cloud = fixture_cloud(&runtime, &server, Arc::new(MemoryStore::default())).await;
    let api = CloudApi::new(cloud, directory.path().join("cloud-api.json"));
    Mock::given(method("GET"))
        .and(path("/v1/cloud-api/settings"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "enabled": true })))
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(path("/v1/cloud-api/settings"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({ "enabled": true, "updated_at": null })),
        )
        .mount(&server)
        .await;
    for (id, uploads) in [(&personal, 1), (&kept, 1), (&moving, 0)] {
        Mock::given(method("PUT"))
            .and(path(format!("/v1/sync-snapshots/{id}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(uploads)
            .mount(&server)
            .await;
    }
    Mock::given(method("DELETE"))
        .respond_with(ResponseTemplate::new(204))
        .expect(0)
        .mount(&server)
        .await;
    let revision = |revision: &str, kept_here| Revision {
        id: kept.clone(),
        deleted_at: None,
        revision: revision.into(),
        kept_here,
    };

    api.observe(ACCOUNT, &[revision("1", false)]);
    api.sync(ACCOUNT.into(), false).await.unwrap();
    api.observe(ACCOUNT, &[revision("2", false)]);
    let (kept_id, moving_id) = (kept.clone(), moving.clone());
    let flags = runtime
        .service(move |services| async move {
            let pool = services.db.pool();
            let device = anlg_db_app::ensure_device_home(pool).await.unwrap();
            sqlx::query(
                "UPDATE sessions SET workspace_id = ? WHERE id = ?;
                 INSERT INTO note_home_moves (id, session_id, from_workspace_id, to_workspace_id, phase)
                 SELECT 'move', id, workspace_id, ?, 'attachments' FROM sessions WHERE id = ?",
            )
            .bind(&device)
            .bind(kept_id)
            .bind(&device)
            .bind(moving_id)
            .execute(pool)
            .await
            .unwrap();
            let rows: Vec<(String, i64)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
                "SELECT id, keptHere FROM ({})",
                REVISIONS_SQL.as_str()
            )))
            .fetch_all(pool)
            .await
            .unwrap();
            Ok(rows)
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    let flag = |id: &str| flags.iter().find(|(row, _)| row == id).unwrap().1;
    assert_eq!((flag(&personal), flag(&kept), flag(&moving)), (0, 1, 1));

    let changes = api.observe(ACCOUNT, &[revision("3", true)]);
    assert!(changes.upserts.is_empty() && changes.deletes.is_empty());
    api.sync(ACCOUNT.into(), false).await.unwrap();
    let enabled = api.set_enabled(true).await.unwrap();
    assert_eq!((enabled.uploaded, enabled.backfill_failed), (1, false));
    server.verify().await;
    runtime.shutdown().await.unwrap();
}

struct KeepOnThisDeviceThenThrottle {
    database: std::path::PathBuf,
    id: String,
    device: String,
}

impl wiremock::Respond for KeepOnThisDeviceThenThrottle {
    fn respond(&self, _: &wiremock::Request) -> ResponseTemplate {
        let (database, id, device) = (self.database.clone(), self.id.clone(), self.device.clone());
        std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(async move {
                    let pool = sqlx::SqlitePool::connect_with(
                        sqlx::sqlite::SqliteConnectOptions::new().filename(&database),
                    )
                    .await
                    .unwrap();
                    sqlx::query("UPDATE sessions SET workspace_id = ? WHERE id = ?")
                        .bind(device)
                        .bind(id)
                        .execute(&pool)
                        .await
                        .unwrap();
                    pool.close().await;
                })
        })
        .join()
        .unwrap();
        ResponseTemplate::new(429)
    }
}

#[tokio::test]
async fn cloud_api_sends_no_snapshot_of_a_note_moved_to_this_device_after_its_check() {
    use super::cloud_api::{CloudApi, Revision};
    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("cloud-api.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let mut ids = Vec::new();
    for title in ["Edited", "Backfilled", "Retried"] {
        let note = runtime
            .create_note(title.into())
            .unwrap()
            .receive()
            .await
            .unwrap();
        ids.push(note.summary.id.0.to_string());
    }
    let [edited, backfilled, retried] = <[String; 3]>::try_from(ids).unwrap();
    let cloud = fixture_cloud(&runtime, &server, Arc::new(MemoryStore::default())).await;
    let api = CloudApi::new(cloud, directory.path().join("cloud-api.json"));
    Mock::given(method("GET"))
        .and(path("/v1/cloud-api/settings"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "enabled": true })))
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(path("/v1/cloud-api/settings"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({ "enabled": true, "updated_at": null })),
        )
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(wiremock::matchers::path_regex("^/v1/sync-snapshots/"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
        .expect(0)
        .mount(&server)
        .await;
    let device = runtime
        .service(|services| async move {
            Ok(anlg_db_app::ensure_device_home(services.db.pool())
                .await
                .unwrap())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    let keep_on_this_device = |id: &String| {
        let (id, device) = (id.clone(), device.clone());
        *api.before_snapshot.lock().unwrap() = Some(Box::new(move |pool: sqlx::SqlitePool| {
            Box::pin(async move {
                sqlx::query("UPDATE sessions SET workspace_id = ? WHERE id = ?")
                    .bind(device)
                    .bind(id)
                    .execute(&pool)
                    .await
                    .unwrap();
            })
        }));
    };

    api.observe(
        ACCOUNT,
        &[Revision {
            id: edited.clone(),
            deleted_at: None,
            revision: "1".into(),
            kept_here: false,
        }],
    );
    keep_on_this_device(&edited);
    api.sync(ACCOUNT.into(), false).await.unwrap();
    assert!(api.before_snapshot.lock().unwrap().is_none());

    Mock::given(method("PUT"))
        .and(path(format!("/v1/sync-snapshots/{retried}")))
        .respond_with(KeepOnThisDeviceThenThrottle {
            database: directory.path().join("cloud-api.sqlite"),
            id: retried.clone(),
            device: device.clone(),
        })
        .with_priority(1)
        .expect(1)
        .mount(&server)
        .await;
    api.observe(
        ACCOUNT,
        &[Revision {
            id: retried.clone(),
            deleted_at: None,
            revision: "1".into(),
            kept_here: false,
        }],
    );
    api.sync(ACCOUNT.into(), false).await.unwrap();

    keep_on_this_device(&backfilled);
    api.set_enabled(true).await.unwrap();
    assert!(api.before_snapshot.lock().unwrap().is_none());
    server.verify().await;
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn team_calls_show_the_servers_seat_limit_reason() {
    use super::calls::CloudCalls;
    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("cloud.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let cloud = fixture_cloud(&runtime, &server, Arc::new(MemoryStore::default())).await;
    Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/create_workspace_invitation"))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({
            "code": "22023", "details": null, "hint": null,
            "message": "workspace seat limit reached",
        })))
        .mount(&server)
        .await;
    let error = cloud
        .rpc("create_workspace_invitation", json!({}))
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "workspace seat limit reached");
    runtime.shutdown().await.unwrap();
}
#[tokio::test]
async fn workspace_keys_are_granted_to_members_with_an_identity_without_waiting_for_the_rest() {
    const WORKSPACE: &str = "5b0f2a3c-9d7e-4a51-8f6b-2c1d0e9a8b7c";
    const PENDING: &str = "9c3e7d1a-4b2f-4e8a-b6c5-0d1f2e3a4b5c";
    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("cloud.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let cloud = fixture_cloud(&runtime, &server, Arc::new(MemoryStore::default())).await;
    let recovery = anlg_e2ee::RecoveryKey::generate().unwrap();
    let identity = recovery.member_identity_key().unwrap();
    Mock::given(method("GET"))
        .and(path(format!(
            "/sync/e2ee/workspaces/{WORKSPACE}/recipients"
        )))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            {"userId": ACCOUNT, "publicKey": identity.public_key(), "grantedKeyIds": []},
            {"userId": PENDING, "publicKey": null, "grantedKeyIds": []},
        ])))
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(path(format!("/sync/e2ee/workspaces/{WORKSPACE}/key")))
        .respond_with(|request: &wiremock::Request| {
            let body = request.body_json::<Value>().unwrap();
            ResponseTemplate::new(200).set_body_json(json!({"keyId": body["keyId"]}))
        })
        .mount(&server)
        .await;
    let credentials = json!({"workspaces": [{"kind": "shared", "role": "owner", "id": WORKSPACE}],
        "workspaceKeyGrants": []});
    let lease = cloud.core.auth.lease(ACCOUNT, false).await.unwrap();
    let published = cloud
        .core
        .sync
        .provision_keys(&cloud.core, &lease, &recovery, &credentials)
        .await
        .unwrap();
    assert!(published);
    let requests = server.received_requests().await.unwrap();
    let key = requests
        .iter()
        .find(|request| request.method.as_str() == "PUT")
        .unwrap()
        .body_json::<Value>()
        .unwrap();
    let granted = key["grants"]
        .as_array()
        .unwrap()
        .iter()
        .map(|grant| grant["userId"].clone())
        .collect::<Vec<_>>();
    assert_eq!(granted, [json!(ACCOUNT)]);
    runtime.shutdown().await.unwrap();
}

async fn received(server: &MockServer, suffix: &str) -> Vec<Value> {
    server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|request| request.url.path().ends_with(suffix))
        .map(|request| request.body_json::<Value>().unwrap_or(Value::Null))
        .collect()
}

#[tokio::test]
async fn pending_devices_are_offered_for_review_and_never_sealed_without_approval() {
    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("cloud.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let store = Arc::new(MemoryStore::default());
    let cloud = fixture_cloud(&runtime, &server, store.clone()).await;
    store
        .write(
            format!("fixture:{ACCOUNT}:recovery"),
            anlg_e2ee::RecoveryKey::generate().unwrap().expose_code(),
        )
        .await
        .unwrap();
    let expires = (chrono::Utc::now() + chrono::Duration::minutes(10)).to_rfc3339();
    let request = |fingerprint: &str, approver: Option<String>, expires: &str| {
        json!({"requestId": uuid::Uuid::new_v4().to_string(), "deviceFingerprint": fingerprint,
            "deviceName": "Alex's iPhone", "platform": "ios",
            "publicKey": anlg_e2ee::DeviceEnrollmentKey::generate().unwrap().public_key(),
            "commitment": "c".repeat(43), "approverPublicKey": approver, "revealedNonce": null,
            "createdAt": "2026-12-04T03:00:00Z", "expiresAt": expires, "status": "pending"})
    };
    let open = request("new-device", None, &expires);
    let reviewing = anlg_e2ee::DeviceEnrollmentApprover::generate()
        .unwrap()
        .public_key();
    Mock::given(method("GET"))
        .and(path("/sync/devices"))
        .and(wiremock::matchers::header(
            "x-anarlog-device-approval",
            "explicit-v1",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "devices": [], "maxDevices": 3,
            "pendingDevices": [open, request("new-device", Some(reviewing), &expires),
                request("fixture-device", None, &expires),
                request("new-device", None, "2026-01-01T00:00:00Z")],
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(wiremock::matchers::path_regex("/seal$"))
        .respond_with(ResponseTemplate::new(204))
        .expect(0)
        .mount(&server)
        .await;
    let lease = cloud.core.auth.lease(ACCOUNT, false).await.unwrap();

    let requests = cloud
        .core
        .sync
        .device_requests(&cloud.core, &lease)
        .await
        .unwrap();

    assert_eq!(
        requests
            .iter()
            .map(|request| (request.request_id.as_ref(), request.platform))
            .collect::<Vec<_>>(),
        [(open["requestId"].as_str().unwrap(), Some("iOS"))]
    );
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn approving_seals_with_the_sent_approver_key_to_the_listed_key_only_after_a_verified_code() {
    use super::calls::{CloudCalls, REQUEST_CHANGED, SyncCommand, UNVERIFIED_DEVICE};
    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("cloud.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let store = Arc::new(MemoryStore::default());
    let cloud = fixture_cloud(&runtime, &server, store.clone()).await;
    let recovery = anlg_e2ee::RecoveryKey::generate().unwrap();
    store
        .write(
            format!("fixture:{ACCOUNT}:recovery"),
            recovery.expose_code(),
        )
        .await
        .unwrap();
    let id = uuid::Uuid::new_v4().to_string();
    let requester = anlg_e2ee::DeviceEnrollmentKey::generate().unwrap();
    let nonce = anlg_e2ee::DeviceEnrollmentNonce::generate().unwrap();
    let commitment = requester.commitment(&nonce);
    let listing = Arc::new(std::sync::Mutex::new(Value::Null));
    let list = |public_key: &str,
                commitment: &str,
                approver: Option<&str>,
                revealed: Option<&str>| {
        *listing.lock().unwrap() = json!({"devices": [], "maxDevices": 3, "pendingDevices": [{
            "requestId": id, "deviceFingerprint": "new-device", "deviceName": null, "platform": "linux",
            "publicKey": public_key, "commitment": commitment, "approverPublicKey": approver,
            "revealedNonce": revealed, "createdAt": "2026-12-04T03:00:00Z",
            "expiresAt": "2099-01-01T00:00:00Z", "status": "pending"}]});
    };
    let served = listing.clone();
    Mock::given(method("GET"))
        .and(path("/sync/devices"))
        .respond_with(move |_: &wiremock::Request| {
            ResponseTemplate::new(200).set_body_json(served.lock().unwrap().clone())
        })
        .mount(&server)
        .await;
    for step in ["approval", "seal"] {
        Mock::given(method("POST"))
            .and(path(format!("/sync/e2ee/device-enrollments/{id}/{step}")))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;
    }
    let sent_approver = || async {
        received(&server, "/approval").await.last().unwrap()["approverPublicKey"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let code = |id: &str| cloud.sync(SyncCommand::DeviceCode(id.into()));
    let approve = |id: &str| cloud.sync(SyncCommand::ApproveDevice(id.into()));
    let public_key = requester.public_key();

    list(&public_key, &commitment, None, None);
    cloud
        .sync(SyncCommand::ReviewDevice(id.clone()))
        .await
        .unwrap();
    let first = sent_approver().await;
    assert!(approve(&id).await.is_err());
    list(&public_key, &commitment, Some(&first), None);
    assert!(code(&id).await.unwrap().is_none());
    let substitute = anlg_e2ee::DeviceEnrollmentKey::generate().unwrap();
    list(
        &substitute.public_key(),
        &substitute.commitment(&nonce),
        Some(&first),
        Some(&nonce.encode()),
    );
    assert_eq!(code(&id).await.unwrap_err().to_string(), REQUEST_CHANGED);
    assert!(approve(&id).await.is_err());
    list(&public_key, &commitment, None, None);
    cloud
        .sync(SyncCommand::ReviewDevice(id.clone()))
        .await
        .unwrap();
    let wrong = anlg_e2ee::DeviceEnrollmentNonce::generate().unwrap();
    list(
        &public_key,
        &commitment,
        Some(&sent_approver().await),
        Some(&wrong.encode()),
    );
    assert_eq!(code(&id).await.unwrap_err().to_string(), UNVERIFIED_DEVICE);
    assert!(approve(&id).await.is_err());
    assert!(received(&server, "/seal").await.is_empty());

    list(&public_key, &commitment, None, None);
    cloud
        .sync(SyncCommand::ReviewDevice(id.clone()))
        .await
        .unwrap();
    let approver = sent_approver().await;
    list(
        &public_key,
        &commitment,
        Some(&approver),
        Some(&nonce.encode()),
    );
    let shown = code(&id).await.unwrap().unwrap();
    approve(&id).await.unwrap();

    let expected = anlg_e2ee::device_enrollment_code(
        ACCOUNT,
        &id,
        &public_key,
        &commitment,
        &approver,
        &nonce.encode(),
    )
    .unwrap();
    assert_eq!(shown.as_str(), expected);
    let seals = received(&server, "/seal").await;
    assert_eq!(seals.len(), 1);
    let package: anlg_e2ee::DeviceEnrollmentPackage =
        serde_json::from_value(seals[0].clone()).unwrap();
    let opened = requester
        .open_approved_recovery_key(ACCOUNT, &id, &approver, &package)
        .unwrap();
    assert_eq!(opened.key_id(), recovery.key_id());
    runtime.shutdown().await.unwrap();
}

#[derive(Default)]
struct Keychain {
    store: MemoryStore,
    locked: std::sync::atomic::AtomicBool,
}

impl SecureStore for Keychain {
    fn read(
        &self,
        key: String,
    ) -> BoxFuture<'static, desktop_runtime::Result<Option<Zeroizing<String>>>> {
        self.store.read(key)
    }
    fn write(
        &self,
        key: String,
        value: Zeroizing<String>,
    ) -> BoxFuture<'static, desktop_runtime::Result<()>> {
        if self.locked.load(std::sync::atomic::Ordering::SeqCst) {
            return Box::pin(async { Err(ServiceError::Failed("Keychain is locked".into())) });
        }
        self.store.write(key, value)
    }
    fn remove(&self, key: String) -> BoxFuture<'static, desktop_runtime::Result<()>> {
        self.store.remove(key)
    }
}

struct WaitingDevice {
    _directory: tempfile::TempDir,
    runtime: RuntimeHandle,
    server: MockServer,
    store: Arc<Keychain>,
    cloud: CloudServices,
    key: anlg_e2ee::DeviceEnrollmentKey,
    id: String,
    response: Arc<std::sync::Mutex<Value>>,
}

impl WaitingDevice {
    async fn new(approver: Option<String>) -> Self {
        let server = MockServer::start().await;
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("cloud.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();
        let store = Arc::new(Keychain::default());
        let cloud = fixture_cloud(&runtime, &server, store.clone()).await;
        let key = anlg_e2ee::DeviceEnrollmentKey::generate().unwrap();
        store
            .write(format!("fixture:{ACCOUNT}:enrollment"), key.expose_code())
            .await
            .unwrap();
        let id = uuid::Uuid::new_v4().to_string();
        let response = Arc::new(std::sync::Mutex::new(json!({
            "requestId": id, "status": "pending", "expiresAt": "2099-01-01T00:00:00Z",
            "approverPublicKey": approver, "package": null,
        })));
        let served = response.clone();
        Mock::given(method("POST"))
            .and(path("/sync/e2ee/device-enrollments"))
            .respond_with(move |_: &wiremock::Request| {
                ResponseTemplate::new(200).set_body_json(served.lock().unwrap().clone())
            })
            .mount(&server)
            .await;
        for step in ["reveal", "consume"] {
            Mock::given(method("POST"))
                .and(path(format!("/sync/e2ee/device-enrollments/{id}/{step}")))
                .respond_with(ResponseTemplate::new(204))
                .mount(&server)
                .await;
        }
        assert!(cloud.refresh(false).await.is_err());
        Self {
            _directory: directory,
            runtime,
            server,
            store,
            cloud,
            key,
            id,
            response,
        }
    }

    fn respond(&self, update: impl FnOnce(&mut Value)) {
        update(&mut self.response.lock().unwrap());
    }

    fn seal(&self, approver: &str, sealed_by: &anlg_e2ee::DeviceEnrollmentApprover) -> String {
        let recovery = anlg_e2ee::RecoveryKey::generate().unwrap();
        let package = sealed_by
            .seal_recovery_key(&recovery, &self.key.public_key(), ACCOUNT, &self.id)
            .unwrap();
        self.respond(|response| {
            response["status"] = json!("sealed");
            response["approverPublicKey"] = json!(approver);
            response["package"] = serde_json::to_value(package).unwrap();
        });
        recovery.key_id().to_owned()
    }

    async fn saved_recovery(&self) -> Option<String> {
        self.store
            .read(format!("fixture:{ACCOUNT}:recovery"))
            .await
            .unwrap()
            .map(|code| {
                anlg_e2ee::RecoveryKey::parse(&code)
                    .unwrap()
                    .key_id()
                    .to_owned()
            })
    }

    async fn state(&self) -> super::calls::SyncState {
        use super::calls::CloudCalls;
        self.cloud.sync_state().await.unwrap()
    }
}

#[tokio::test]
async fn waiting_device_reveals_its_nonce_for_one_approver_key_only() {
    use super::calls::{CloudCalls, SyncBlock, SyncCommand};
    let device = WaitingDevice::new(None).await;
    let state = device.state().await;
    assert_eq!(
        (state.block, state.approval),
        (Some(SyncBlock::ApprovalPending), None)
    );
    let approver = || {
        anlg_e2ee::DeviceEnrollmentApprover::generate()
            .unwrap()
            .public_key()
    };
    let first = approver();
    device.respond(|response| response["approverPublicKey"] = json!(first));
    device.cloud.poll_enrollment().await.unwrap();
    let registration = received(&device.server, "/device-enrollments")
        .await
        .pop()
        .unwrap();
    let reveals = received(&device.server, "/reveal").await;
    assert_eq!(reveals.len(), 1);
    assert_eq!(reveals[0]["pickupToken"], device.key.pickup_token());
    assert_eq!(registration["platform"], std::env::consts::OS);
    let code = anlg_e2ee::device_enrollment_code(
        ACCOUNT,
        &device.id,
        &device.key.public_key(),
        registration["commitment"].as_str().unwrap(),
        &first,
        reveals[0]["nonce"].as_str().unwrap(),
    )
    .unwrap();
    assert_eq!(
        device.state().await.approval.map(|approval| approval.code),
        Some(code.into())
    );

    device.respond(|response| response["approverPublicKey"] = json!(approver()));
    device.cloud.poll_enrollment().await.unwrap();
    let state = device.state().await;
    assert_eq!(
        (state.block, state.approval),
        (Some(SyncBlock::ApprovalInterrupted), None)
    );
    assert_eq!(received(&device.server, "/reveal").await.len(), 1);
    let registrations = received(&device.server, "/device-enrollments").await.len();
    assert!(device.cloud.refresh(false).await.is_err());
    assert_eq!(
        received(&device.server, "/device-enrollments").await.len(),
        registrations
    );
    device.respond(|response| response["approverPublicKey"] = Value::Null);
    device
        .cloud
        .sync(SyncCommand::RequestApproval)
        .await
        .unwrap();
    let again = received(&device.server, "/device-enrollments")
        .await
        .pop()
        .unwrap();
    assert_ne!(again["publicKey"], registration["publicKey"]);
    assert_ne!(again["commitment"], registration["commitment"]);
    assert_eq!(device.state().await.block, Some(SyncBlock::ApprovalPending));
    device.runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn waiting_device_opens_the_recovery_key_only_after_the_user_confirms_the_code() {
    use super::calls::{CloudCalls, SyncBlock, SyncCommand};
    let approver = anlg_e2ee::DeviceEnrollmentApprover::generate().unwrap();
    let device = WaitingDevice::new(Some(approver.public_key())).await;
    let shown = device.state().await.approval.unwrap();
    assert!(!shown.confirmed);
    let recovery = device.seal(&approver.public_key(), &approver);

    device.cloud.poll_enrollment().await.unwrap();
    assert_eq!(device.saved_recovery().await, None);
    assert!(received(&device.server, "/consume").await.is_empty());
    assert_eq!(device.state().await.block, Some(SyncBlock::ApprovalPending));

    device
        .cloud
        .sync(SyncCommand::ConfirmCode(shown.code.to_string()))
        .await
        .unwrap();
    let _ = device.cloud.poll_enrollment().await;
    assert_eq!(device.saved_recovery().await, Some(recovery));
    assert_eq!(received(&device.server, "/consume").await.len(), 1);
    device.runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn waiting_device_refuses_a_recovery_key_sealed_by_another_approver_key() {
    use super::calls::{CloudCalls, SyncBlock, SyncCommand};
    let approver = anlg_e2ee::DeviceEnrollmentApprover::generate().unwrap();
    let device = WaitingDevice::new(Some(approver.public_key())).await;
    let shown = device.state().await.approval.unwrap();
    device
        .cloud
        .sync(SyncCommand::ConfirmCode(shown.code.to_string()))
        .await
        .unwrap();
    let other = anlg_e2ee::DeviceEnrollmentApprover::generate().unwrap();
    device.seal(&approver.public_key(), &other);

    device.cloud.poll_enrollment().await.unwrap();

    assert_eq!(device.saved_recovery().await, None);
    assert!(received(&device.server, "/consume").await.is_empty());
    assert_eq!(
        device.state().await.block,
        Some(SyncBlock::ApprovalInterrupted)
    );
    device.runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn waiting_device_never_opens_a_package_that_arrives_after_cancel() {
    use super::calls::{CloudCalls, SyncBlock, SyncCommand};
    let approver = anlg_e2ee::DeviceEnrollmentApprover::generate().unwrap();
    let device = WaitingDevice::new(Some(approver.public_key())).await;
    let shown = device.state().await.approval.unwrap();
    device
        .cloud
        .sync(SyncCommand::ConfirmCode(shown.code.to_string()))
        .await
        .unwrap();
    device.seal(&approver.public_key(), &approver);
    let (arrived, mut in_flight) = tokio::sync::mpsc::unbounded_channel();
    let (release, held) = std::sync::mpsc::channel::<()>();
    let held = std::sync::Mutex::new(held);
    let response = device.response.clone();
    Mock::given(method("POST"))
        .and(path("/sync/e2ee/device-enrollments"))
        .respond_with(move |_: &wiremock::Request| {
            let _ = arrived.send(());
            let _ = held
                .lock()
                .unwrap()
                .recv_timeout(std::time::Duration::from_secs(10));
            ResponseTemplate::new(200).set_body_json(response.lock().unwrap().clone())
        })
        .with_priority(1)
        .up_to_n_times(1)
        .mount(&device.server)
        .await;

    let (polled, ()) = tokio::join!(device.cloud.poll_enrollment(), async {
        in_flight.recv().await.unwrap();
        device
            .cloud
            .sync(SyncCommand::CancelApproval)
            .await
            .unwrap();
        release.send(()).unwrap();
    });
    polled.unwrap();
    device.cloud.poll_enrollment().await.unwrap();

    assert_eq!(device.saved_recovery().await, None);
    assert!(received(&device.server, "/consume").await.is_empty());
    assert_eq!(
        device.state().await.block,
        Some(SyncBlock::ApprovalCancelled)
    );
    device.runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn cancel_stops_a_waiting_device_whose_recovery_key_could_not_be_saved() {
    use super::calls::{CloudCalls, SyncBlock, SyncCommand};
    let approver = anlg_e2ee::DeviceEnrollmentApprover::generate().unwrap();
    let device = WaitingDevice::new(Some(approver.public_key())).await;
    let shown = device.state().await.approval.unwrap();
    device
        .cloud
        .sync(SyncCommand::ConfirmCode(shown.code.to_string()))
        .await
        .unwrap();
    device.seal(&approver.public_key(), &approver);
    device
        .store
        .locked
        .store(true, std::sync::atomic::Ordering::SeqCst);

    assert!(device.cloud.poll_enrollment().await.is_err());
    device
        .cloud
        .sync(SyncCommand::CancelApproval)
        .await
        .unwrap();

    assert_eq!(device.saved_recovery().await, None);
    assert!(received(&device.server, "/consume").await.is_empty());
    assert_eq!(
        device.state().await.block,
        Some(SyncBlock::ApprovalCancelled)
    );
    device.runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn cancel_stops_a_waiting_device_whose_sealed_package_is_unreadable() {
    use super::calls::{CloudCalls, SyncBlock, SyncCommand};
    let approver = anlg_e2ee::DeviceEnrollmentApprover::generate().unwrap();
    let device = WaitingDevice::new(Some(approver.public_key())).await;
    let shown = device.state().await.approval.unwrap();
    device
        .cloud
        .sync(SyncCommand::ConfirmCode(shown.code.to_string()))
        .await
        .unwrap();
    {
        let mut response = device.response.lock().unwrap();
        response["status"] = json!("sealed");
        response["package"] = json!({ "ciphertext": 1 });
    }

    assert!(device.cloud.poll_enrollment().await.is_err());
    device
        .cloud
        .sync(SyncCommand::CancelApproval)
        .await
        .unwrap();

    assert_eq!(device.saved_recovery().await, None);
    assert_eq!(
        device.state().await.block,
        Some(SyncBlock::ApprovalCancelled)
    );
    device.runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn approving_or_denying_a_request_that_changed_says_so() {
    use super::calls::{CloudCalls, REQUEST_CHANGED, SyncCommand};
    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("cloud.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let store = Arc::new(MemoryStore::default());
    let cloud = fixture_cloud(&runtime, &server, store.clone()).await;
    store
        .write(
            format!("fixture:{ACCOUNT}:recovery"),
            anlg_e2ee::RecoveryKey::generate().unwrap().expose_code(),
        )
        .await
        .unwrap();
    let id = uuid::Uuid::new_v4().to_string();
    let requester = anlg_e2ee::DeviceEnrollmentKey::generate().unwrap();
    let nonce = anlg_e2ee::DeviceEnrollmentNonce::generate().unwrap();
    let commitment = requester.commitment(&nonce);
    let listing = Arc::new(std::sync::Mutex::new(Value::Null));
    let list = |approver: Option<&str>, revealed: Option<&str>| {
        *listing.lock().unwrap() = json!({"devices": [], "maxDevices": 3,
            "pendingDevices": [{"requestId": id, "deviceFingerprint": "new-device",
            "deviceName": null, "platform": "linux", "publicKey": requester.public_key(),
            "commitment": commitment, "approverPublicKey": approver, "revealedNonce": revealed,
            "createdAt": "2026-12-04T03:00:00Z", "expiresAt": "2099-01-01T00:00:00Z",
            "status": "pending"}]});
    };
    let served = listing.clone();
    Mock::given(method("GET"))
        .and(path("/sync/devices"))
        .respond_with(move |_: &wiremock::Request| {
            ResponseTemplate::new(200).set_body_json(served.lock().unwrap().clone())
        })
        .mount(&server)
        .await;
    for (step, status) in [("approval", 204), ("seal", 409), ("deny", 404)] {
        Mock::given(method("POST"))
            .and(path(format!("/sync/e2ee/device-enrollments/{id}/{step}")))
            .respond_with(ResponseTemplate::new(status))
            .mount(&server)
            .await;
    }
    list(None, None);
    cloud
        .sync(SyncCommand::ReviewDevice(id.clone()))
        .await
        .unwrap();
    let approver = received(&server, "/approval").await[0]["approverPublicKey"]
        .as_str()
        .unwrap()
        .to_owned();
    list(Some(&approver), Some(&nonce.encode()));
    assert!(
        cloud
            .sync(SyncCommand::DeviceCode(id.clone()))
            .await
            .unwrap()
            .is_some()
    );

    let refused = |command| async { cloud.sync(command).await.unwrap_err().to_string() };
    assert_eq!(
        refused(SyncCommand::ApproveDevice(id.clone())).await,
        REQUEST_CHANGED
    );
    assert_eq!(
        refused(SyncCommand::DenyDevice(id.clone())).await,
        REQUEST_CHANGED
    );
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_fresh_desktop_asks_another_device_for_approval_and_turns_sync_on_once_approved() {
    use super::calls::{CloudCalls, SyncBlock, SyncCommand};
    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("cloud.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let store = Arc::new(MemoryStore::default());
    let cloud = fixture_cloud(&runtime, &server, store.clone()).await;
    let id = uuid::Uuid::new_v4().to_string();
    let response = Arc::new(std::sync::Mutex::new(json!({
        "requestId": id, "status": "pending", "expiresAt": "2099-01-01T00:00:00Z",
        "approverPublicKey": null, "package": null,
    })));
    let served = response.clone();
    Mock::given(method("POST"))
        .and(path("/sync/e2ee/device-enrollments"))
        .respond_with(move |_: &wiremock::Request| {
            ResponseTemplate::new(200).set_body_json(served.lock().unwrap().clone())
        })
        .mount(&server)
        .await;
    for step in ["reveal", "consume"] {
        Mock::given(method("POST"))
            .and(path(format!("/sync/e2ee/device-enrollments/{id}/{step}")))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;
    }
    cloud.sync(SyncCommand::SetEnabled(false)).await.unwrap();
    cloud.sync(SyncCommand::SetEnabled(true)).await.unwrap();
    assert_eq!(
        cloud.sync_state().await.unwrap().block,
        Some(SyncBlock::SetupRequired)
    );

    cloud.sync(SyncCommand::RequestApproval).await.unwrap();

    let state = cloud.sync_state().await.unwrap();
    assert_eq!(
        (state.block, state.enabled),
        (Some(SyncBlock::ApprovalPending), false)
    );
    assert_eq!(received(&server, "/device-enrollments").await.len(), 1);
    cloud.refresh(false).await.unwrap();
    assert_eq!(
        cloud.sync_state().await.unwrap().block,
        Some(SyncBlock::ApprovalPending)
    );
    let key = store
        .read(format!("fixture:{ACCOUNT}:enrollment"))
        .await
        .unwrap()
        .map(|code| anlg_e2ee::DeviceEnrollmentKey::parse(&code).unwrap())
        .unwrap();
    let approver = anlg_e2ee::DeviceEnrollmentApprover::generate().unwrap();
    response.lock().unwrap()["approverPublicKey"] = json!(approver.public_key());
    cloud.poll_enrollment().await.unwrap();
    let shown = cloud.sync_state().await.unwrap().approval.unwrap();
    cloud
        .sync(SyncCommand::ConfirmCode(shown.code.to_string()))
        .await
        .unwrap();
    let recovery = anlg_e2ee::RecoveryKey::generate().unwrap();
    let package = approver
        .seal_recovery_key(&recovery, &key.public_key(), ACCOUNT, &id)
        .unwrap();
    {
        let mut response = response.lock().unwrap();
        response["status"] = json!("sealed");
        response["package"] = serde_json::to_value(package).unwrap();
    }
    let _ = cloud.poll_enrollment().await;

    let saved = store
        .read(format!("fixture:{ACCOUNT}:recovery"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        anlg_e2ee::RecoveryKey::parse(&saved).unwrap().key_id(),
        recovery.key_id()
    );
    assert!(cloud.sync_state().await.unwrap().enabled);
    let before = cloud.sync_state().await.unwrap().block;
    cloud.sync(SyncCommand::CancelApproval).await.unwrap();
    assert_eq!(cloud.sync_state().await.unwrap().block, before);
    assert_ne!(before, Some(SyncBlock::ApprovalCancelled));
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn cancelling_during_a_background_refresh_keeps_the_device_from_asking_again() {
    use super::calls::{CloudCalls, SyncBlock, SyncCommand};
    let device = WaitingDevice::new(None).await;
    let (arrived, mut in_flight) = tokio::sync::mpsc::unbounded_channel();
    let (release, held) = std::sync::mpsc::channel::<()>();
    let held = std::sync::Mutex::new(held);
    let response = device.response.clone();
    Mock::given(method("POST"))
        .and(path("/sync/e2ee/device-enrollments"))
        .respond_with(move |_: &wiremock::Request| {
            let _ = arrived.send(());
            let _ = held
                .lock()
                .unwrap()
                .recv_timeout(std::time::Duration::from_secs(10));
            ResponseTemplate::new(200).set_body_json(response.lock().unwrap().clone())
        })
        .with_priority(1)
        .up_to_n_times(1)
        .mount(&device.server)
        .await;
    let _ = tokio::join!(device.cloud.refresh(false), async {
        in_flight.recv().await.unwrap();
        device
            .cloud
            .sync(SyncCommand::CancelApproval)
            .await
            .unwrap();
        release.send(()).unwrap();
    });
    let registrations = received(&device.server, "/device-enrollments").await.len();

    let _ = device.cloud.refresh(false).await;

    assert_eq!(
        received(&device.server, "/device-enrollments").await.len(),
        registrations
    );
    assert_eq!(
        device.state().await.block,
        Some(SyncBlock::ApprovalCancelled)
    );
    device.runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn cancelling_while_the_code_is_revealed_keeps_the_request_cancelled() {
    use super::calls::{CloudCalls, SyncBlock, SyncCommand};
    let device = WaitingDevice::new(None).await;
    let approver = anlg_e2ee::DeviceEnrollmentApprover::generate()
        .unwrap()
        .public_key();
    device.respond(|response| response["approverPublicKey"] = json!(approver));
    let (arrived, mut in_flight) = tokio::sync::mpsc::unbounded_channel();
    let (release, held) = std::sync::mpsc::channel::<()>();
    let held = std::sync::Mutex::new(held);
    Mock::given(method("POST"))
        .and(path(format!(
            "/sync/e2ee/device-enrollments/{}/reveal",
            device.id
        )))
        .respond_with(move |_: &wiremock::Request| {
            let _ = arrived.send(());
            let _ = held
                .lock()
                .unwrap()
                .recv_timeout(std::time::Duration::from_secs(10));
            ResponseTemplate::new(409)
        })
        .with_priority(1)
        .up_to_n_times(1)
        .mount(&device.server)
        .await;

    let (polled, ()) = tokio::join!(device.cloud.poll_enrollment(), async {
        in_flight.recv().await.unwrap();
        device
            .cloud
            .sync(SyncCommand::CancelApproval)
            .await
            .unwrap();
        release.send(()).unwrap();
    });
    polled.unwrap();

    let state = device.state().await;
    assert_eq!(
        (state.block, state.approval),
        (Some(SyncBlock::ApprovalCancelled), None)
    );
    device.runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn cancelling_during_a_failed_code_reveal_in_a_refresh_shows_cancelled() {
    use super::calls::{CloudCalls, SyncBlock, SyncCommand};
    let device = WaitingDevice::new(None).await;
    let approver = anlg_e2ee::DeviceEnrollmentApprover::generate()
        .unwrap()
        .public_key();
    device.respond(|response| response["approverPublicKey"] = json!(approver));
    let (arrived, mut in_flight) = tokio::sync::mpsc::unbounded_channel();
    let (release, held) = std::sync::mpsc::channel::<()>();
    let held = std::sync::Mutex::new(held);
    Mock::given(method("POST"))
        .and(path(format!(
            "/sync/e2ee/device-enrollments/{}/reveal",
            device.id
        )))
        .respond_with(move |_: &wiremock::Request| {
            let _ = arrived.send(());
            let _ = held
                .lock()
                .unwrap()
                .recv_timeout(std::time::Duration::from_secs(10));
            ResponseTemplate::new(500)
        })
        .with_priority(1)
        .up_to_n_times(1)
        .mount(&device.server)
        .await;

    let (refreshed, ()) = tokio::join!(device.cloud.refresh(false), async {
        in_flight.recv().await.unwrap();
        device
            .cloud
            .sync(SyncCommand::CancelApproval)
            .await
            .unwrap();
        release.send(()).unwrap();
    });

    assert!(refreshed.is_err());
    assert_eq!(
        device.state().await.block,
        Some(SyncBlock::ApprovalCancelled)
    );
    device.runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn reviewing_device_keeps_its_approver_key_through_a_failed_check() {
    use super::calls::{CloudCalls, SyncCommand};
    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("cloud.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let cloud = fixture_cloud(&runtime, &server, Arc::new(MemoryStore::default())).await;
    let id = uuid::Uuid::new_v4().to_string();
    let requester = anlg_e2ee::DeviceEnrollmentKey::generate().unwrap();
    let nonce = anlg_e2ee::DeviceEnrollmentNonce::generate().unwrap();
    let commitment = requester.commitment(&nonce);
    let list = |approver: Option<&str>, revealed: Option<&str>| {
        ResponseTemplate::new(200).set_body_json(json!({"devices": [], "maxDevices": 3,
            "pendingDevices": [{"requestId": id, "deviceFingerprint": "new-device",
            "deviceName": null, "platform": "linux", "publicKey": requester.public_key(),
            "commitment": commitment, "approverPublicKey": approver, "revealedNonce": revealed,
            "createdAt": "2026-12-04T03:00:00Z", "expiresAt": "2099-01-01T00:00:00Z",
            "status": "pending"}]}))
    };
    let listing = Arc::new(std::sync::Mutex::new(list(None, None)));
    let served = listing.clone();
    Mock::given(method("GET"))
        .and(path("/sync/devices"))
        .respond_with(move |_: &wiremock::Request| served.lock().unwrap().clone())
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(format!("/sync/e2ee/device-enrollments/{id}/approval")))
        .respond_with(ResponseTemplate::new(204))
        .expect(1)
        .mount(&server)
        .await;
    let serve = |response: ResponseTemplate| *listing.lock().unwrap() = response;
    let code = || cloud.sync(SyncCommand::DeviceCode(id.clone()));
    cloud
        .sync(SyncCommand::ReviewDevice(id.clone()))
        .await
        .unwrap();
    let approver = received(&server, "/approval").await[0]["approverPublicKey"]
        .as_str()
        .unwrap()
        .to_owned();

    serve(ResponseTemplate::new(503));
    assert!(code().await.unwrap().is_none());
    serve(list(Some(&approver), Some(&nonce.encode())));
    let expected = anlg_e2ee::device_enrollment_code(
        ACCOUNT,
        &id,
        &requester.public_key(),
        &commitment,
        &approver,
        &nonce.encode(),
    )
    .unwrap();
    assert_eq!(
        code().await.unwrap().map(|code| code.to_string()),
        Some(expected)
    );
    serve(ResponseTemplate::new(401));
    assert_eq!(
        code().await.unwrap_err().to_string(),
        super::SESSION_EXPIRED
    );
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn sync_setup_claims_the_recovery_key_it_showed_and_enabling_without_one_asks_for_setup() {
    use super::calls::{CloudCalls, SyncBlock, SyncCommand};
    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("cloud.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let store = Arc::new(MemoryStore::default());
    let cloud = fixture_cloud(&runtime, &server, store.clone()).await;
    assert!(
        cloud
            .sync(SyncCommand::SetEnabled(true))
            .await
            .unwrap()
            .is_none()
    );
    let state = cloud.sync_state().await.unwrap();
    assert_eq!(
        (state.enabled, state.block),
        (true, Some(SyncBlock::SetupRequired))
    );
    let shown = cloud
        .sync(SyncCommand::CreateRecoveryKey)
        .await
        .unwrap()
        .unwrap();
    let again = cloud
        .sync(SyncCommand::CreateRecoveryKey)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(again.as_str(), shown.as_str());
    let key = anlg_e2ee::RecoveryKey::parse(&shown).unwrap();
    Mock::given(method("PUT"))
        .and(path("/sync/e2ee/identity"))
        .and(body_json(json!({"keyId": key.key_id()})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"keyId": key.key_id()})))
        .expect(1)
        .mount(&server)
        .await;
    cloud
        .sync(SyncCommand::UseRecoveryKey(shown.clone()))
        .await
        .unwrap();
    let stored = |slot: &str| store.read(format!("fixture:{ACCOUNT}:{slot}"));
    assert_eq!(
        stored("recovery").await.unwrap().unwrap().as_str(),
        shown.as_str()
    );
    assert!(stored("candidate-recovery").await.unwrap().is_none());
    assert_eq!(cloud.sync_state().await.unwrap().block, None);
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn sync_advertises_the_accepted_replica_and_stops_once_an_update_is_required() {
    use super::calls::{CloudCalls, SyncBlock};
    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("cloud.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let store = Arc::new(MemoryStore::default());
    let cloud = fixture_cloud(&runtime, &server, store.clone()).await;
    let slot = |name: &str| format!("fixture:{ACCOUNT}:{name}");
    let recovery = anlg_e2ee::RecoveryKey::generate().unwrap();
    store
        .write(slot("recovery"), recovery.expose_code())
        .await
        .unwrap();
    Mock::given(method("POST"))
        .and(path("/sync/replica/credentials"))
        .and(|request: &wiremock::Request| {
            request
                .headers
                .get("x-anarlog-cloudsync-transports")
                .and_then(|value| value.to_str().ok())
                == Some("replica, accepted_replica")
        })
        .respond_with(
            ResponseTemplate::new(426)
                .set_body_json(json!({"error": {"code": "cloudsync_upgrade_required"}})),
        )
        .expect(1)
        .mount(&server)
        .await;

    assert!(cloud.refresh(false).await.is_err());
    assert_eq!(
        cloud.sync_state().await.unwrap().block,
        Some(SyncBlock::UpdateRequired)
    );
    cloud.refresh(false).await.unwrap();
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn periodic_refresh_reuses_fresh_credentials_without_restarting_sync() {
    use super::calls::CloudCalls;
    use wiremock::matchers::query_param;

    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("cloud.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let store = Arc::new(MemoryStore::default());
    let cloud = fixture_cloud(&runtime, &server, store.clone()).await;
    let recovery = anlg_e2ee::RecoveryKey::generate().unwrap();
    store
        .write(
            format!("fixture:{ACCOUNT}:recovery"),
            recovery.expose_code(),
        )
        .await
        .unwrap();

    Mock::given(method("GET"))
        .and(path(format!("/sync/e2ee/witness/{ACCOUNT}/accepted")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "initialized": true,
            "initializedAt": "2026-10-05T00:00:00Z",
            "headSequence": 0,
            "throughSequence": 0,
            "nextAfterSequence": 0,
            "cloudAuthorityAfter": 0,
            "events": [],
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("/sync/e2ee/witness/{ACCOUNT}/wait")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "initialized": true,
            "headSequence": 0,
        })))
        .mount(&server)
        .await;

    let expires_at = chrono::DateTime::<chrono::Utc>::from_timestamp((now() + 3600) as i64, 0)
        .unwrap()
        .to_rfc3339();
    let creds = json!({
        "transport": "replica",
        "accountUserId": ACCOUNT,
        "workspaceId": ACCOUNT,
        "personalWorkspaceId": ACCOUNT,
        "encryptionKeyId": recovery.key_id(),
        "encryptionVersion": 2,
        "expiresAt": expires_at,
        "workspaces": [{
            "id": ACCOUNT,
            "ownerUserId": ACCOUNT,
            "kind": "personal",
            "name": "Personal",
            "membershipId": SHARE,
            "role": "owner",
            "membershipCreatedAt": "2026-01-01T00:00:00Z",
            "membershipUpdatedAt": "2026-01-01T00:00:00Z",
            "createdAt": "2026-01-01T00:00:00Z",
            "updatedAt": "2026-01-01T00:00:00Z",
        }],
        "workspaceKeyGrants": [],
    });

    let initial_credentials = Mock::given(method("POST"))
        .and(path("/sync/replica/credentials"))
        .respond_with(ResponseTemplate::new(200).set_body_json(creds.clone()))
        .expect(1)
        .mount_as_scoped(&server)
        .await;

    cloud.refresh(false).await.unwrap();
    assert!(cloud.sync_state().await.unwrap().status.running);
    cloud.refresh(false).await.unwrap();
    drop(initial_credentials);

    Mock::given(method("POST"))
        .and(path("/auth/v1/token"))
        .and(query_param("grant_type", "refresh_token"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(session(now() + 3600, "renewed-token")),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/sync/replica/credentials"))
        .respond_with(ResponseTemplate::new(200).set_body_json(creds))
        .expect(1)
        .mount(&server)
        .await;
    cloud.refresh(true).await.unwrap();
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn sync_starts_only_when_shippings_cloud_sync_setting_allows_it() {
    use super::calls::CloudCalls;
    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("cloud.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let store = Arc::new(MemoryStore::default());
    let cloud = fixture_cloud(&runtime, &server, store.clone()).await;
    let recovery = anlg_e2ee::RecoveryKey::generate().unwrap();
    store
        .write(
            format!("fixture:{ACCOUNT}:recovery"),
            recovery.expose_code(),
        )
        .await
        .unwrap();
    assert!(cloud.sync_state().await.unwrap().enabled);
    runtime
        .submit(|services| async move {
            sqlx::query(
                "INSERT INTO app_settings (id, value_json) VALUES ('cloud_sync_enabled', 'false')",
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
    Mock::given(method("POST"))
        .and(path("/sync/replica/credentials"))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&server)
        .await;
    cloud.refresh(false).await.unwrap();
    assert!(!cloud.sync_state().await.unwrap().enabled);
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_sync_switch_pinned_by_managed_settings_reads_as_managed() {
    use super::calls::CloudCalls;
    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("cloud.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let cloud = fixture_cloud(&runtime, &server, Arc::new(MemoryStore::default())).await;
    assert!(!cloud.sync_state().await.unwrap().managed);
    runtime
        .submit(|services| async move {
            for sql in [
                "INSERT INTO app_settings (id, value_json) VALUES ('cloud_sync_enabled', 'false')",
                "INSERT INTO managed_app_settings (id, value_json) VALUES ('cloud_sync_enabled', 'false')",
            ] {
                sqlx::query(sql).execute(services.db.pool()).await.unwrap();
            }
            Ok(())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    let state = cloud.sync_state().await.unwrap();
    assert!(state.managed);
    assert!(!state.enabled);
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_sandbox_sync_pause_outlasts_the_new_default() {
    use super::calls::CloudCalls;
    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("cloud.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let store = Arc::new(MemoryStore::default());
    let cloud = fixture_cloud(&runtime, &server, store.clone()).await;
    let recovery = anlg_e2ee::RecoveryKey::generate().unwrap();
    for (name, value) in [
        ("recovery", recovery.expose_code()),
        ("sync-enabled", zeroize::Zeroizing::new("false".to_string())),
    ] {
        store
            .write(format!("fixture:{ACCOUNT}:{name}"), value)
            .await
            .unwrap();
    }
    Mock::given(method("POST"))
        .and(path("/sync/replica/credentials"))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&server)
        .await;
    cloud.refresh(false).await.unwrap();
    assert!(!cloud.sync_state().await.unwrap().enabled);
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_sandbox_sync_switch_that_cant_be_read_keeps_sync_from_starting() {
    #[derive(Default)]
    struct LockedSwitch(MemoryStore);
    impl SecureStore for LockedSwitch {
        fn read(
            &self,
            key: String,
        ) -> BoxFuture<'static, desktop_runtime::Result<Option<Zeroizing<String>>>> {
            if key.ends_with(":sync-enabled") {
                return Box::pin(async { Err(ServiceError::Cancelled) });
            }
            self.0.read(key)
        }
        fn write(
            &self,
            key: String,
            value: Zeroizing<String>,
        ) -> BoxFuture<'static, desktop_runtime::Result<()>> {
            self.0.write(key, value)
        }
        fn remove(&self, key: String) -> BoxFuture<'static, desktop_runtime::Result<()>> {
            self.0.remove(key)
        }
    }

    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("cloud.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let store = Arc::new(LockedSwitch::default());
    let cloud = fixture_cloud(&runtime, &server, store.clone()).await;
    let recovery = anlg_e2ee::RecoveryKey::generate().unwrap();
    store
        .write(
            format!("fixture:{ACCOUNT}:recovery"),
            recovery.expose_code(),
        )
        .await
        .unwrap();
    Mock::given(method("POST"))
        .and(path("/sync/replica/credentials"))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&server)
        .await;
    let _ = cloud.refresh(false).await;
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn channel_runs_find_the_recovery_key_the_shipping_app_saved() {
    use super::calls::{CloudCalls, SyncBlock};
    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("app.db"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let keychain = super::secrets::mock::Keychain::default();
    let recovery = anlg_e2ee::RecoveryKey::generate().unwrap();
    keychain.insert(
        "com.anarlog.stable.secure-store",
        &format!("e2ee:account:{ACCOUNT}:recovery-v1"),
        &recovery.expose_code(),
    );
    let store = Arc::new(ChannelStore::new(anlg_desktop_identity::SecureStore::new(
        "com.hyprnote.stable",
        keychain.entry(),
    )));
    let auth_json = directory.path().join("auth.json");
    std::fs::write(
        &auth_json,
        json!({"sb-127-auth-token": session(now() + 3600, "fixture-token").to_string()})
            .to_string(),
    )
    .unwrap();
    let config = channel_config(&server);
    let session = Arc::new(ShippingSession::new(
        anlg_desktop_identity::session::SessionStore::file(auth_json),
        &config.supabase,
    ));
    let cloud = CloudServices::with_session(
        runtime.clone(),
        config,
        store,
        Some(session),
        Arc::new(FixtureHost),
    )
    .await
    .unwrap();
    let key_id = recovery.key_id();
    Mock::given(method("POST"))
        .and(path("/sync/replica/credentials"))
        .and(move |request: &wiremock::Request| {
            request
                .headers
                .get("x-anarlog-e2ee-key-id")
                .and_then(|value| value.to_str().ok())
                == Some(key_id.as_str())
        })
        .respond_with(ResponseTemplate::new(426))
        .expect(1)
        .mount(&server)
        .await;
    assert!(cloud.refresh(false).await.is_err());
    assert_eq!(
        cloud.sync_state().await.unwrap().block,
        Some(SyncBlock::UpdateRequired)
    );
    let mut accounts = keychain
        .accounts()
        .into_iter()
        .map(|(_, account)| account)
        .collect::<Vec<_>>();
    accounts.sort();
    assert_eq!(accounts, [format!("e2ee:account:{ACCOUNT}:recovery-v1")]);
    runtime.shutdown().await.unwrap();
}

fn channel_config(server: &MockServer) -> CloudConfig {
    CloudConfig {
        callback: "anarlog://auth/callback".parse().unwrap(),
        secrets: SecretNames::Channel,
        ..config(server, "unused")
    }
}

#[tokio::test]
async fn channel_sign_in_keeps_the_session_in_shippings_store_and_no_sandbox_names() {
    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let keychain = super::secrets::mock::Keychain::default();
    let store = || -> Arc<dyn SecureStore> {
        Arc::new(ChannelStore::new(anlg_desktop_identity::SecureStore::new(
            "com.hyprnote.stable",
            keychain.entry(),
        )))
    };
    assert!(
        Auth::new(Transport::new(channel_config(&server)).unwrap(), store())
            .await
            .is_err()
    );
    let auth_json = directory.path().join("auth.json");
    let auth = Auth::with_session(
        Transport::new(channel_config(&server)).unwrap(),
        store(),
        Arc::new(ShippingSession::new(
            anlg_desktop_identity::session::SessionStore::file(auth_json.clone()),
            &server.uri().parse().unwrap(),
        )),
    )
    .await
    .unwrap();

    let login = auth.begin_sign_in().await.unwrap();
    assert_eq!(
        keychain.accounts(),
        [(
            "com.anarlog.stable.secure-store".to_owned(),
            "desktop-auth:pending-sign-in".to_owned()
        )]
    );
    let state = login
        .query_pairs()
        .find(|(key, _)| key == "desktop_state")
        .unwrap()
        .1
        .to_string();
    Mock::given(method("POST"))
        .and(path("/api/desktop-auth/token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            json!({"access_token": "handed-off", "refresh_token": "fixture-refresh"}),
        ))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/auth/v1/token"))
        .and(query_param("grant_type", "refresh_token"))
        .and(body_json(json!({"refresh_token": "fixture-refresh"})))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(session(now() + 3600, "fixture-token")),
        )
        .expect(1)
        .mount(&server)
        .await;
    let mut callback: reqwest::Url = "anarlog://auth/callback".parse().unwrap();
    callback
        .query_pairs_mut()
        .append_pair("code", "fixture-code")
        .append_pair("state", &state);
    auth.deep_link(callback).await.unwrap();

    assert!(keychain.accounts().is_empty());
    let saved: HashMap<String, String> =
        serde_json::from_str(&std::fs::read_to_string(&auth_json).unwrap()).unwrap();
    let saved: Value = serde_json::from_str(&saved["sb-127-auth-token"]).unwrap();
    assert_eq!(saved["access_token"], "fixture-token");
}

mod shipping_session {
    use std::{
        collections::{BTreeMap, HashMap},
        path::Path,
        sync::{Arc, Mutex},
    };

    use anlg_desktop_identity::{
        auth::AuthPaths,
        session::{Secrets, SessionMap, SessionStore, Vault},
    };
    use serde_json::{Value, json};
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{body_json, method, path, query_param},
    };

    use super::{ACCOUNT, MemoryStore, config, now, session};
    use crate::product::cloud::{
        auth::{Auth, ShippingSession},
        transport::Transport,
    };

    #[derive(Clone, Default)]
    struct Keyring(Arc<Mutex<BTreeMap<String, String>>>);

    impl Secrets for Keyring {
        fn read(&self, scope: &str, key: &str) -> Result<Option<String>, String> {
            Ok(self
                .0
                .lock()
                .unwrap()
                .get(&format!("{scope}:{key}"))
                .cloned())
        }
        fn write(&self, scope: &str, key: &str, value: &str) -> Result<(), String> {
            let mut items = self.0.lock().unwrap();
            items.insert(format!("{scope}:{key}"), value.into());
            Ok(())
        }
        fn delete(&self, scope: &str, key: &str) -> Result<(), String> {
            self.0.lock().unwrap().remove(&format!("{scope}:{key}"));
            Ok(())
        }
    }

    struct Protected;

    impl Vault for Protected {
        fn load(&self, path: &Path) -> Result<SessionMap, String> {
            let data = std::fs::read_to_string(path).map_err(|error| error.to_string())?;
            serde_json::from_str(data.strip_prefix("dpapi:").ok_or("format")?)
                .map_err(|error| error.to_string())
        }
        fn persist(&self, path: &Path, session: &SessionMap) -> Result<(), String> {
            let data = format!("dpapi:{}", serde_json::to_string(session).unwrap());
            std::fs::write(path, data).map_err(|error| error.to_string())
        }
        fn clear(&self, path: &Path) -> Result<(), String> {
            std::fs::remove_file(path).map_err(|error| error.to_string())
        }
    }

    type Layout = Box<dyn Fn() -> SessionStore>;

    fn layouts(root: &Path, map: &HashMap<String, String>) -> Vec<(&'static str, Layout)> {
        let paths = |name: &str| AuthPaths {
            current: root.join(name).join("local/com.hyprnote.stable/auth.json"),
            legacy: root.join(name).join("data/anarlog/auth.json"),
            legacy_store_json: root.join(name).join("data/anarlog/store.json"),
        };
        let encoded = serde_json::to_string(map).unwrap();

        let macos = paths("macos");
        std::fs::create_dir_all(macos.current.parent().unwrap()).unwrap();
        std::fs::write(&macos.current, &encoded).unwrap();

        let linux = paths("linux");
        let keyring = Keyring::default();
        keyring
            .0
            .lock()
            .unwrap()
            .insert("auth:supabase-storage".into(), encoded.clone());

        let windows = paths("windows");
        std::fs::create_dir_all(windows.current.parent().unwrap()).unwrap();
        std::fs::write(
            windows.current.with_file_name("auth.dpapi"),
            format!("dpapi:{encoded}"),
        )
        .unwrap();

        vec![
            (
                "macos",
                Box::new(move || SessionStore::file(macos.resolve())),
            ),
            (
                "linux",
                Box::new(move || SessionStore::secret_service(linux.clone(), keyring.clone())),
            ),
            (
                "windows",
                Box::new(move || SessionStore::protected(windows.clone(), Protected)),
            ),
        ]
    }

    async fn auth(server: &MockServer, store: SessionStore) -> Arc<Auth> {
        let config = config(server, "channel");
        let session = Arc::new(ShippingSession::new(store, &config.supabase));
        Auth::with_session(
            Transport::new(config).unwrap(),
            Arc::new(MemoryStore::default()),
            session,
        )
        .await
        .unwrap()
    }

    fn shipping_reads(value: &str) -> Value {
        let session: Value = serde_json::from_str(value).unwrap();
        for field in ["access_token", "refresh_token", "token_type"] {
            assert!(session[field].is_string(), "{field}");
        }
        assert!(session["user"]["id"].is_string());
        assert!(session["expires_at"].is_u64());
        session
    }

    #[tokio::test]
    async fn every_platform_layout_signs_in_and_refreshes_in_shipping_format() {
        let server = MockServer::start().await;
        let key = "sb-127-auth-token";
        let map = HashMap::from([
            (key.to_string(), session(1, "shipping-token").to_string()),
            ("unrelated".to_string(), "kept".to_string()),
        ]);
        Mock::given(method("POST"))
            .and(path("/auth/v1/token"))
            .and(query_param("grant_type", "refresh_token"))
            .and(body_json(json!({"refresh_token": "fixture-refresh"})))
            .respond_with(ResponseTemplate::new(200).set_body_json({
                let mut renewed = session(now() + 3600, "renewed-token");
                renewed["refresh_token"] = json!("rotated-refresh");
                renewed["weak_password"] = Value::Null;
                renewed
            }))
            .expect(3)
            .mount(&server)
            .await;
        let root = tempfile::tempdir().unwrap();

        for (platform, store) in layouts(root.path(), &map) {
            let auth = auth(&server, store()).await;
            assert_eq!(
                auth.identity().account_id.as_deref(),
                Some(ACCOUNT),
                "{platform} starts signed in"
            );

            let lease = auth.lease(ACCOUNT, false).await.unwrap();
            assert_eq!(lease.access_token().unwrap(), "renewed-token");
            let written = store().load();
            assert_eq!(written.len(), 2, "{platform}");
            assert_eq!(written["unrelated"], "kept", "{platform}");
            let session = shipping_reads(&written[key]);
            assert_eq!(session["access_token"], "renewed-token", "{platform}");
            assert_eq!(session["refresh_token"], "rotated-refresh", "{platform}");
            assert_eq!(
                session.get("weak_password"),
                Some(&Value::Null),
                "{platform}"
            );

            auth.sign_out().await.unwrap();
            assert!(store().load().is_empty(), "{platform} signs out");
        }
    }

    #[tokio::test]
    async fn refresh_uses_a_session_another_app_rotated_meanwhile() {
        let server = MockServer::start().await;
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("auth.json");
        let write = |token: &str, expiry: u64| {
            let map = HashMap::from([(
                "sb-127-auth-token".to_string(),
                session(expiry, token).to_string(),
            )]);
            std::fs::write(&path, serde_json::to_string(&map).unwrap()).unwrap();
        };
        write("expired-token", 1);
        let auth = auth(&server, SessionStore::file(path.clone())).await;

        write("cli-token", now() + 3600);
        let lease = auth.lease(ACCOUNT, false).await.unwrap();

        assert_eq!(lease.access_token().unwrap(), "cli-token");
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_quit_that_lands_mid_refresh_still_saves_the_rotated_token() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/auth/v1/token"))
            .and(query_param("grant_type", "refresh_token"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_delay(std::time::Duration::from_millis(300))
                    .set_body_json({
                        let mut renewed = session(now() + 3600, "renewed-token");
                        renewed["refresh_token"] = json!("rotated-refresh");
                        renewed
                    }),
            )
            .mount(&server)
            .await;
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("auth.json");
        let key = "sb-127-auth-token";
        let map = HashMap::from([(key.to_string(), session(1, "expired-token").to_string())]);
        std::fs::write(&path, serde_json::to_string(&map).unwrap()).unwrap();
        let auth = auth(&server, SessionStore::file(path.clone())).await;
        let (runtime, ready) = desktop_runtime::RuntimeHandle::start(desktop_runtime::Profile {
            database: root.path().join("library.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();

        let job = runtime
            .abandonable_service(move |_| async move { auth.lease(ACCOUNT, false).await.map(drop) })
            .unwrap();
        crate::test_support::poll_until("the lease request to reach the server", async || {
            !server.received_requests().await.unwrap().is_empty()
        })
        .await;
        runtime.shutdown().await.unwrap();
        let _ = job.receive().await;

        let stored: HashMap<String, String> =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            shipping_reads(&stored[key])["refresh_token"],
            "rotated-refresh",
            "the token the server rotated must be saved even though quit abandoned the job"
        );
    }
}

fn session_for_account(account_id: &str, expiry: u64, token: &str) -> Value {
    json!({
        "access_token": token,
        "refresh_token": format!("refresh-{account_id}"),
        "token_type": "bearer",
        "expires_at": expiry,
        "expires_in": 3600,
        "user": {
            "id": account_id,
            "email": format!("{account_id}@example.invalid"),
            "is_anonymous": false,
            "aud": "authenticated",
            "role": "authenticated",
            "app_metadata": {},
            "user_metadata": {},
            "created_at": "2026-01-01T00:00:00Z"
        }
    })
}

async fn mount_empty_witness(server: &MockServer, workspace_id: &str) {
    Mock::given(method("GET"))
        .and(path(format!("/sync/e2ee/witness/{workspace_id}/accepted")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "initialized": true,
            "initializedAt": "2026-10-05T00:00:00Z",
            "headSequence": 0,
            "throughSequence": 0,
            "nextAfterSequence": 0,
            "cloudAuthorityAfter": 0,
            "events": [],
        })))
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("/sync/e2ee/witness/{workspace_id}/wait")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "initialized": true,
            "headSequence": 0,
        })))
        .mount(server)
        .await;
}

fn replica_credentials_for(
    account_id: &str,
    recovery: &anlg_e2ee::RecoveryKey,
    shared_workspace: Option<(&str, &anlg_e2ee::WorkspaceKey)>,
) -> Value {
    let expires_at = chrono::DateTime::<chrono::Utc>::from_timestamp((now() + 3600) as i64, 0)
        .unwrap()
        .to_rfc3339();
    let mut workspaces = vec![json!({
        "id": account_id,
        "ownerUserId": account_id,
        "kind": "personal",
        "name": "Personal",
        "membershipId": SHARE,
        "role": "owner",
        "membershipCreatedAt": "2026-01-01T00:00:00Z",
        "membershipUpdatedAt": "2026-01-01T00:00:00Z",
        "createdAt": "2026-01-01T00:00:00Z",
        "updatedAt": "2026-01-01T00:00:00Z",
    })];
    let mut grants = Vec::new();
    if let Some((workspace_id, workspace_key)) = shared_workspace {
        let identity = recovery.member_identity_key().unwrap();
        let grant = anlg_e2ee::seal_workspace_key_for_member(
            workspace_key,
            &identity.public_key(),
            workspace_id,
            account_id,
        )
        .unwrap();
        workspaces.push(json!({
            "id": workspace_id,
            "ownerUserId": account_id,
            "kind": "shared",
            "name": "Team",
            "membershipId": "22222222-2222-4222-8222-222222222222",
            "role": "member",
            "membershipCreatedAt": "2026-01-01T00:00:00Z",
            "membershipUpdatedAt": "2026-01-01T00:00:00Z",
            "createdAt": "2026-01-01T00:00:00Z",
            "updatedAt": "2026-01-01T00:00:00Z",
        }));
        grants.push(json!({
            "workspaceId": workspace_id,
            "keyId": grant.key_id,
            "ephemeralPublicKey": grant.ephemeral_public_key,
            "nonce": grant.nonce,
            "ciphertext": grant.ciphertext,
            "isActive": true,
        }));
    }
    json!({
        "transport": "replica",
        "accountUserId": account_id,
        "workspaceId": account_id,
        "personalWorkspaceId": account_id,
        "encryptionKeyId": recovery.key_id(),
        "encryptionVersion": 2,
        "expiresAt": expires_at,
        "workspaces": workspaces,
        "workspaceKeyGrants": grants,
    })
}

#[tokio::test]
async fn sync_stop_wipes_all_decrypted_workspace_keys_without_recaching() {
    use super::calls::{CloudCalls, SyncCommand};

    const SHARED_WS: &str = "5b0f2a3c-9d7e-4a51-8f6b-2c1d0e9a8b7c";
    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("sync-stop-key-wipe.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let store = Arc::new(MemoryStore::default());
    let cloud = fixture_cloud(&runtime, &server, store.clone()).await;

    let recovery = anlg_e2ee::RecoveryKey::generate().unwrap();
    let shared_key = anlg_e2ee::WorkspaceKey::generate().unwrap();
    store
        .write(
            format!("fixture:{ACCOUNT}:recovery"),
            recovery.expose_code(),
        )
        .await
        .unwrap();
    mount_empty_witness(&server, ACCOUNT).await;
    mount_empty_witness(&server, SHARED_WS).await;
    let creds = replica_credentials_for(ACCOUNT, &recovery, Some((SHARED_WS, &shared_key)));
    Mock::given(method("POST"))
        .and(path("/sync/replica/credentials"))
        .respond_with(ResponseTemplate::new(200).set_body_json(creds))
        .mount(&server)
        .await;

    cloud.refresh(false).await.unwrap();
    assert!(cloud.e2ee_unlocked());
    assert!(cloud.sync_state().await.unwrap().status.running);
    assert!(cloud.workspace_key(ACCOUNT).is_some());
    assert!(cloud.workspace_key(SHARED_WS).is_some());

    cloud.sync(SyncCommand::SetEnabled(false)).await.unwrap();
    assert!(!cloud.e2ee_unlocked());
    assert!(!cloud.sync_state().await.unwrap().status.running);
    assert!(cloud.workspace_key(ACCOUNT).is_some());
    assert!(cloud.workspace_key(SHARED_WS).is_some());

    cloud.sync(SyncCommand::SetEnabled(true)).await.unwrap();
    assert!(cloud.e2ee_unlocked());
    assert!(cloud.sync_state().await.unwrap().status.running);

    cloud.shutdown().await.unwrap();
    assert!(!cloud.e2ee_unlocked());
    assert!(!cloud.sync_state().await.unwrap().status.running);
    assert!(
        cloud.workspace_key(ACCOUNT).is_none(),
        "shutdown/stop must leave zero decrypted personal workspace keys cached"
    );
    assert!(
        cloud.workspace_key(SHARED_WS).is_none(),
        "shutdown/stop must leave zero decrypted shared workspace keys cached"
    );

    cloud.refresh(false).await.unwrap();
    assert!(cloud.e2ee_unlocked());
    Mock::given(method("POST"))
        .and(path("/auth/v1/logout"))
        .respond_with(ResponseTemplate::new(204))
        .mount(&server)
        .await;
    cloud
        .perform(
            Surface::Account,
            RequestGate::default().next(cloud.scope()),
            Mutation {
                operation: super::panels::operation(Action::SignOut, "Sign out"),
                fields: Arc::from([]),
            },
        )
        .await
        .unwrap();
    assert!(!cloud.e2ee_unlocked());
    assert!(
        cloud
            .core
            .sync
            .workspace_key(Some(ACCOUNT), ACCOUNT)
            .is_none()
    );
    assert!(
        cloud
            .core
            .sync
            .workspace_key(Some(ACCOUNT), SHARED_WS)
            .is_none()
    );
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn sign_out_removes_the_enrollment_key_and_keeps_recovery_keys_unless_asked() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/auth/v1/logout"))
        .respond_with(ResponseTemplate::new(204))
        .mount(&server)
        .await;
    let keys = ["recovery", "candidate-recovery", "enrollment"]
        .map(|key| format!("fixture:{ACCOUNT}:{key}"));
    for remove_recovery_key in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("sign-out-keys.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();
        let store = Arc::new(MemoryStore::default());
        store
            .write(
                "fixture:session".into(),
                Zeroizing::new(session_for_account(ACCOUNT, now() + 3600, "token-a").to_string()),
            )
            .await
            .unwrap();
        for key in &keys {
            store
                .write(key.clone(), Zeroizing::new("key".into()))
                .await
                .unwrap();
        }
        let cloud = CloudServices::new(
            runtime.clone(),
            config(&server, "fixture"),
            store.clone(),
            Arc::new(FixtureHost),
        )
        .await
        .unwrap();
        let fields: Vec<(Arc<str>, Arc<str>)> = if remove_recovery_key {
            vec![("remove_recovery_key".into(), "true".into())]
        } else {
            Vec::new()
        };
        cloud
            .perform(
                Surface::Account,
                RequestGate::default().next(cloud.scope()),
                Mutation {
                    operation: super::panels::operation(Action::SignOut, "Sign out"),
                    fields: fields.into(),
                },
            )
            .await
            .unwrap();
        let mut kept = Vec::new();
        for key in &keys {
            kept.push(store.read(key.clone()).await.unwrap().is_some());
        }
        assert_eq!(kept, [!remove_recovery_key, !remove_recovery_key, false]);
        cloud.shutdown().await.unwrap();
        runtime.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn a_recovery_key_whose_claim_lost_its_response_survives_sign_out() {
    use super::calls::{CloudCalls, SyncCommand};
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/auth/v1/logout"))
        .respond_with(ResponseTemplate::new(204))
        .mount(&server)
        .await;
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("lost-claim.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let store = Arc::new(MemoryStore::default());
    let cloud = fixture_cloud(&runtime, &server, store.clone()).await;
    let shown = cloud
        .sync(SyncCommand::CreateRecoveryKey)
        .await
        .unwrap()
        .unwrap();
    let key = anlg_e2ee::RecoveryKey::parse(&shown).unwrap();
    Mock::given(method("PUT"))
        .and(path("/sync/e2ee/identity"))
        .respond_with(ResponseTemplate::new(502))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    assert!(
        cloud
            .sync(SyncCommand::UseRecoveryKey(shown.clone()))
            .await
            .is_err()
    );
    cloud
        .perform(
            Surface::Account,
            RequestGate::default().next(cloud.scope()),
            Mutation {
                operation: super::panels::operation(Action::SignOut, "Sign out"),
                fields: Arc::from([]),
            },
        )
        .await
        .unwrap();
    cloud.shutdown().await.unwrap();

    let cloud = fixture_cloud(&runtime, &server, store.clone()).await;
    let again = cloud
        .sync(SyncCommand::CreateRecoveryKey)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(again.as_str(), shown.as_str());
    Mock::given(method("PUT"))
        .and(path("/sync/e2ee/identity"))
        .and(body_json(json!({"keyId": key.key_id()})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"keyId": key.key_id()})))
        .mount(&server)
        .await;
    cloud
        .sync(SyncCommand::UseRecoveryKey(again.clone()))
        .await
        .unwrap();
    assert_eq!(
        store
            .read(format!("fixture:{ACCOUNT}:recovery"))
            .await
            .unwrap()
            .unwrap()
            .as_str(),
        shown.as_str()
    );
    cloud.shutdown().await.unwrap();
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn update_required_block_on_account_a_does_not_lock_out_account_b_after_account_switch() {
    use super::calls::{CloudCalls, SyncBlock};

    const ACCOUNT_B: &str = "9c3e7d1a-4b2f-4e8a-b6c5-0d1f2e3a4b5c";

    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("cross-account-block.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();

    let store = Arc::new(MemoryStore::default());
    store
        .write(
            "fixture:session".into(),
            Zeroizing::new(session_for_account(ACCOUNT, now() + 3600, "token-a").to_string()),
        )
        .await
        .unwrap();
    let cloud = CloudServices::new(
        runtime.clone(),
        config(&server, "fixture"),
        store.clone(),
        Arc::new(FixtureHost),
    )
    .await
    .unwrap();

    let recovery_a = anlg_e2ee::RecoveryKey::generate().unwrap();
    let recovery_b = anlg_e2ee::RecoveryKey::generate().unwrap();
    store
        .write(
            format!("fixture:{ACCOUNT}:recovery"),
            recovery_a.expose_code(),
        )
        .await
        .unwrap();
    store
        .write(
            format!("fixture:{ACCOUNT_B}:recovery"),
            recovery_b.expose_code(),
        )
        .await
        .unwrap();

    let _mock_a = Mock::given(method("POST"))
        .and(path("/sync/replica/credentials"))
        .and(wiremock::matchers::header(
            "authorization",
            "Bearer token-a",
        ))
        .respond_with(ResponseTemplate::new(426).set_body_json(json!({
            "error": {"code": "cloudsync_upgrade_required"}
        })))
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    assert!(cloud.refresh(false).await.is_err());
    cloud.refresh(false).await.unwrap();
    assert_eq!(
        cloud.sync_state().await.unwrap().block,
        Some(SyncBlock::UpdateRequired)
    );

    Mock::given(method("POST"))
        .and(path("/auth/v1/logout"))
        .respond_with(ResponseTemplate::new(204))
        .mount(&server)
        .await;
    cloud.switch_to_work_email().await.unwrap();
    let pending_raw = store
        .read("fixture:pending-sign-in".into())
        .await
        .unwrap()
        .unwrap();
    let pending_state = serde_json::from_str::<Value>(&pending_raw).unwrap()["state"]
        .as_str()
        .unwrap()
        .to_owned();
    Mock::given(method("POST"))
        .and(path("/api/desktop-auth/token"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"access_token": "hand-off", "refresh_token": "refresh-b"})),
        )
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/auth/v1/token"))
        .and(query_param("grant_type", "refresh_token"))
        .and(body_json(json!({"refresh_token": "refresh-b"})))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(session_for_account(
                ACCOUNT_B,
                now() + 3600,
                "token-b",
            )),
        )
        .expect(1)
        .mount(&server)
        .await;
    let callback: reqwest::Url =
        format!("anarlog-dev://auth/callback?code=fixture-code&state={pending_state}")
            .parse()
            .unwrap();
    let identity_b = cloud.handle_deep_link(callback).await.unwrap();
    assert_eq!(identity_b.account_id.as_deref(), Some(ACCOUNT_B));

    assert_eq!(cloud.sync_state().await.unwrap().block, None);
    mount_empty_witness(&server, ACCOUNT_B).await;
    let creds_b = replica_credentials_for(ACCOUNT_B, &recovery_b, None);
    Mock::given(method("POST"))
        .and(path("/sync/replica/credentials"))
        .and(wiremock::matchers::header(
            "authorization",
            "Bearer token-b",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(creds_b))
        .expect(1)
        .mount(&server)
        .await;

    cloud.refresh(false).await.unwrap();
    let state_b = cloud.sync_state().await.unwrap();
    assert_eq!(state_b.block, None);
    assert!(state_b.status.running);
    assert!(state_b.status.configured);
    assert!(cloud.workspace_key(ACCOUNT_B).is_some());
    assert!(
        cloud
            .core
            .sync
            .workspace_key(Some(ACCOUNT), ACCOUNT_B)
            .is_none()
    );
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn shutdown_and_work_email_switch_serialize_with_in_flight_configure_without_zombie_tasks_or_leaked_keys()
 {
    use std::time::Duration;

    use super::calls::CloudCalls;
    use tokio::sync::oneshot;

    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("serialize-configure-race.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let store = Arc::new(MemoryStore::default());
    let cloud = fixture_cloud(&runtime, &server, store.clone()).await;

    let recovery = anlg_e2ee::RecoveryKey::generate().unwrap();
    store
        .write(
            format!("fixture:{ACCOUNT}:recovery"),
            recovery.expose_code(),
        )
        .await
        .unwrap();
    mount_empty_witness(&server, ACCOUNT).await;
    let creds = replica_credentials_for(ACCOUNT, &recovery, None);

    {
        let (cred_hit_tx, cred_hit_rx) = oneshot::channel::<()>();
        let cred_hit_tx = Arc::new(std::sync::Mutex::new(Some(cred_hit_tx)));
        let creds_once = creds.clone();
        let _mock_creds = Mock::given(method("POST"))
            .and(path("/sync/replica/credentials"))
            .respond_with(move |_: &wiremock::Request| {
                if let Some(tx) = cred_hit_tx.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                ResponseTemplate::new(200).set_body_json(creds_once.clone())
            })
            .expect(1)
            .mount_as_scoped(&server)
            .await;

        let barrier = cloud.synced_write_guard();
        let read_guard = barrier.read().await;
        let refresh = tokio::spawn({
            let cloud = cloud.clone();
            async move { cloud.refresh(false).await }
        });
        tokio::time::timeout(Duration::from_secs(5), cred_hit_rx)
            .await
            .expect("configure should reach credentials")
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while barrier.try_read().is_ok() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("configure should reach synced_write_barrier after credentials");

        tokio::time::timeout(Duration::from_secs(2), cloud.shutdown())
            .await
            .expect("shutdown must cancel in-flight configure without waiting on read guard")
            .unwrap();
        drop(read_guard);

        let refresh_result = tokio::time::timeout(Duration::from_secs(2), refresh)
            .await
            .expect("cancelled refresh should exit promptly")
            .unwrap();
        assert!(matches!(refresh_result, Err(ServiceError::Cancelled)));

        let state = cloud.sync_state().await.unwrap();
        assert!(!state.status.running);
        assert!(!state.status.configured);
        assert!(!cloud.e2ee_unlocked());
        assert!(cloud.workspace_key(ACCOUNT).is_none());
    }

    {
        let _mock_creds = Mock::given(method("POST"))
            .and(path("/sync/replica/credentials"))
            .respond_with(ResponseTemplate::new(200).set_body_json(creds.clone()))
            .expect(1)
            .mount_as_scoped(&server)
            .await;
        cloud.refresh(false).await.unwrap();
        assert!(cloud.sync_state().await.unwrap().status.running);
    }

    {
        let (cred_hit_tx, cred_hit_rx) = oneshot::channel::<()>();
        let cred_hit_tx = Arc::new(std::sync::Mutex::new(Some(cred_hit_tx)));
        let creds_delayed = creds.clone();
        let _mock_creds = Mock::given(method("POST"))
            .and(path("/sync/replica/credentials"))
            .respond_with(move |_: &wiremock::Request| {
                if let Some(tx) = cred_hit_tx.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                ResponseTemplate::new(200)
                    .set_delay(Duration::from_secs(60))
                    .set_body_json(creds_delayed.clone())
            })
            .expect(1)
            .mount_as_scoped(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/auth/v1/logout"))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/auth/v1/token"))
            .and(query_param("grant_type", "refresh_token"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(session(now() + 3600, "renewed-token")),
            )
            .mount(&server)
            .await;

        let refresh = tokio::spawn({
            let cloud = cloud.clone();
            async move { cloud.refresh(true).await }
        });
        tokio::time::timeout(Duration::from_secs(5), cred_hit_rx)
            .await
            .expect("forced refresh should reach delayed credentials")
            .unwrap();

        tokio::time::timeout(Duration::from_secs(2), cloud.switch_to_work_email())
            .await
            .expect("switch_to_work_email must cancel in-flight configure promptly")
            .unwrap();
        let refresh_result = tokio::time::timeout(Duration::from_secs(2), refresh)
            .await
            .expect("cancelled forced refresh should finish promptly")
            .unwrap();
        assert!(matches!(refresh_result, Err(ServiceError::Cancelled)));

        assert!(cloud.auth_provider().identity().account_id.is_none());
        assert!(!cloud.e2ee_unlocked());
        assert!(
            cloud
                .core
                .sync
                .workspace_key(Some(ACCOUNT), ACCOUNT)
                .is_none()
        );
    }

    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn ensure_attachment_cleanup_keys_serializes_against_sign_out_and_never_caches_stale_account_keys()
 {
    use std::time::Duration;

    use tokio::sync::oneshot;

    const SHARED_WS: &str = "5b0f2a3c-9d7e-4a51-8f6b-2c1d0e9a8b7c";
    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("cleanup-keys-race.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let store = Arc::new(MemoryStore::default());
    let cloud = fixture_cloud(&runtime, &server, store.clone()).await;

    let recovery = anlg_e2ee::RecoveryKey::generate().unwrap();
    let shared_key = anlg_e2ee::WorkspaceKey::generate().unwrap();
    let identity = recovery.member_identity_key().unwrap();
    let grant = anlg_e2ee::seal_workspace_key_for_member(
        &shared_key,
        &identity.public_key(),
        SHARED_WS,
        ACCOUNT,
    )
    .unwrap();
    store
        .write(
            format!("fixture:{ACCOUNT}:recovery"),
            recovery.expose_code(),
        )
        .await
        .unwrap();

    let grant_rows = json!([{
        "workspace_id": SHARED_WS,
        "key_id": grant.key_id,
        "ephemeral_public_key": grant.ephemeral_public_key,
        "nonce": grant.nonce,
        "ciphertext": grant.ciphertext,
        "is_active": true,
    }]);

    let (rpc_hit_tx, rpc_hit_rx) = oneshot::channel::<()>();
    let rpc_hit_tx = Arc::new(std::sync::Mutex::new(Some(rpc_hit_tx)));
    let _mock_grants = Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/list_all_my_workspace_e2ee_grants"))
        .respond_with(move |_: &wiremock::Request| {
            if let Some(tx) = rpc_hit_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
            ResponseTemplate::new(200)
                .set_delay(Duration::from_secs(60))
                .set_body_json(grant_rows.clone())
        })
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/auth/v1/logout"))
        .respond_with(ResponseTemplate::new(204))
        .mount(&server)
        .await;

    let lease = cloud.core.auth.lease(ACCOUNT, false).await.unwrap();
    let unlock = tokio::spawn({
        let core = cloud.core.clone();
        async move {
            core.sync
                .ensure_attachment_cleanup_keys(&core, &lease, &[SHARED_WS.to_owned()])
                .await
        }
    });
    tokio::time::timeout(Duration::from_secs(5), rpc_hit_rx)
        .await
        .expect("cleanup key unlock should reach shared grant RPC")
        .unwrap();

    {
        use super::calls::{CloudCalls, SyncCommand};

        let _mock_disconnect = Mock::given(method("DELETE"))
            .and(path("/sync/devices/remote-device"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"ok": true})))
            .expect(1)
            .mount_as_scoped(&server)
            .await;
        cloud
            .sync(SyncCommand::RemoveDevice("remote-device".into()))
            .await
            .expect("sync controls must not be blocked by background cleanup grant fetch");
    }

    tokio::time::timeout(Duration::from_secs(2), cloud.switch_to_work_email())
        .await
        .expect("switch_to_work_email must cancel in-flight cleanup key unlock")
        .unwrap();
    let unlock_result = tokio::time::timeout(Duration::from_secs(2), unlock)
        .await
        .expect("cancelled cleanup key unlock should finish promptly")
        .unwrap();
    assert!(matches!(unlock_result, Err(ServiceError::Cancelled)));

    assert!(cloud.auth_provider().identity().account_id.is_none());
    assert!(!cloud.e2ee_unlocked());
    assert!(
        cloud
            .core
            .sync
            .workspace_key(Some(ACCOUNT), ACCOUNT)
            .is_none(),
        "Account A personal key must not be cached after sign-out"
    );
    assert!(
        cloud
            .core
            .sync
            .workspace_key(Some(ACCOUNT), SHARED_WS)
            .is_none(),
        "Account A shared workspace key must not be cached after sign-out"
    );

    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn storage_pause_shutdown_completes_while_auto_publish_requests_host_flush() {
    use std::time::Duration;

    use super::calls::CloudCalls;
    use tokio::sync::{mpsc, oneshot};

    enum DispatcherCommand {
        Flush(oneshot::Sender<desktop_runtime::Result<()>>),
        Pause(CloudServices, oneshot::Sender<desktop_runtime::Result<()>>),
    }

    struct DispatcherFlushHost {
        dispatcher: mpsc::Sender<DispatcherCommand>,
        flush_started: Arc<std::sync::Mutex<Option<oneshot::Sender<()>>>>,
        allow_send: Arc<tokio::sync::Mutex<Option<oneshot::Receiver<()>>>>,
    }

    impl CloudHost for DispatcherFlushHost {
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
            let dispatcher = self.dispatcher.clone();
            let flush_started = self.flush_started.clone();
            let allow_send = self.allow_send.clone();
            Box::pin(async move {
                if let Some(tx) = flush_started.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                let gate = allow_send.lock().await.take();
                if let Some(rx) = gate {
                    let _ = rx.await;
                }
                let (reply_tx, reply_rx) = oneshot::channel();
                dispatcher
                    .send(DispatcherCommand::Flush(reply_tx))
                    .await
                    .map_err(|_| ServiceError::Closed)?;
                reply_rx.await.map_err(|_| ServiceError::Closed)?
            })
        }
    }

    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("storage-pause-deadlock.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();

    let (dispatcher_tx, mut dispatcher_rx) = mpsc::channel::<DispatcherCommand>(8);
    let (pause_entered_tx, pause_entered_rx) = oneshot::channel::<()>();
    let pause_entered_tx = Arc::new(std::sync::Mutex::new(Some(pause_entered_tx)));
    let dispatcher_task = tokio::spawn({
        let pause_entered_tx = pause_entered_tx.clone();
        async move {
            while let Some(command) = dispatcher_rx.recv().await {
                match command {
                    DispatcherCommand::Flush(reply) => {
                        let _ = reply.send(Ok(()));
                    }
                    DispatcherCommand::Pause(cloud, reply) => {
                        if let Some(tx) = pause_entered_tx.lock().unwrap().take() {
                            let _ = tx.send(());
                        }
                        let _ = reply.send(cloud.shutdown().await);
                    }
                }
            }
        }
    });

    let (flush_started_tx, flush_started_rx) = oneshot::channel::<()>();
    let (allow_send_tx, allow_send_rx) = oneshot::channel::<()>();
    let store = Arc::new(MemoryStore::default());
    store
        .write(
            "fixture:session".into(),
            Zeroizing::new(session(now() + 3600, "fixture-token").to_string()),
        )
        .await
        .unwrap();
    let host = Arc::new(DispatcherFlushHost {
        dispatcher: dispatcher_tx.clone(),
        flush_started: Arc::new(std::sync::Mutex::new(Some(flush_started_tx))),
        allow_send: Arc::new(tokio::sync::Mutex::new(Some(allow_send_rx))),
    });
    let cloud = CloudServices::new(runtime.clone(), config(&server, "fixture"), store, host)
        .await
        .unwrap();

    let scope = seed_summary(
        &runtime,
        json!({"type": "doc", "content": [{"type": "paragraph", "content": [{"type": "text", "text": "Edited locally"}]}]}),
    )
    .await;
    let session_id = scope.session_id.clone().unwrap();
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

    let _no_publish = Mock::given(method("PUT"))
        .and(path(format!("/sync/shares/{SHARE}/snapshot")))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount_as_scoped(&server)
        .await;

    cloud.schedule_managed_share_auto_publish(session_id, Duration::from_millis(1));
    tokio::time::timeout(Duration::from_secs(5), flush_started_rx)
        .await
        .expect("auto-publish should reach host flush_editor")
        .unwrap();

    let (pause_reply_tx, pause_reply_rx) = oneshot::channel();
    dispatcher_tx
        .send(DispatcherCommand::Pause(cloud.clone(), pause_reply_tx))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), pause_entered_rx)
        .await
        .expect("dispatcher should enter storage pause")
        .unwrap();
    let _ = allow_send_tx.send(());

    tokio::time::timeout(Duration::from_secs(2), pause_reply_rx)
        .await
        .expect("storage pause must not deadlock against auto-publish host flush")
        .unwrap()
        .unwrap();
    assert!(!cloud.sync_state().await.unwrap().status.running);

    runtime.shutdown().await.unwrap();
    drop(cloud);
    drop(dispatcher_tx);
    dispatcher_task.await.unwrap();
}

#[tokio::test]
async fn withdrawn_sign_out_restarts_sync_immediately_while_signed_in() {
    use std::time::Duration;

    use super::calls::CloudCalls;
    use tokio::sync::oneshot;

    struct HoldCopyHost {
        entered: Arc<std::sync::Mutex<Option<oneshot::Sender<()>>>>,
        release: Arc<tokio::sync::Mutex<Option<oneshot::Receiver<()>>>>,
    }

    impl CloudHost for HoldCopyHost {
        fn open_url(&self, _: reqwest::Url) -> BoxFuture<'static, desktop_runtime::Result<()>> {
            Box::pin(async { Ok(()) })
        }
        fn copy_text(
            &self,
            _: Zeroizing<String>,
        ) -> BoxFuture<'static, desktop_runtime::Result<()>> {
            let entered = self.entered.clone();
            let release = self.release.clone();
            Box::pin(async move {
                if let Some(tx) = entered.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                let gate = release.lock().await.take();
                if let Some(rx) = gate {
                    let _ = rx.await;
                }
                Ok(())
            })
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

    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("withdrawn-sign-out.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();

    let (copy_entered_tx, copy_entered_rx) = oneshot::channel::<()>();
    let (release_copy_tx, release_copy_rx) = oneshot::channel::<()>();
    let store = Arc::new(MemoryStore::default());
    store
        .write(
            "fixture:session".into(),
            Zeroizing::new(session(now() + 3600, "fixture-token").to_string()),
        )
        .await
        .unwrap();
    let recovery = anlg_e2ee::RecoveryKey::generate().unwrap();
    store
        .write(
            format!("fixture:{ACCOUNT}:recovery"),
            recovery.expose_code(),
        )
        .await
        .unwrap();
    let host = Arc::new(HoldCopyHost {
        entered: Arc::new(std::sync::Mutex::new(Some(copy_entered_tx))),
        release: Arc::new(tokio::sync::Mutex::new(Some(release_copy_rx))),
    });
    let cloud = CloudServices::new(runtime.clone(), config(&server, "fixture"), store, host)
        .await
        .unwrap();

    mount_empty_witness(&server, ACCOUNT).await;
    let creds = replica_credentials_for(ACCOUNT, &recovery, None);
    let _mock_creds = Mock::given(method("POST"))
        .and(path("/sync/replica/credentials"))
        .respond_with(ResponseTemplate::new(200).set_body_json(creds))
        .expect(1)
        .mount_as_scoped(&server)
        .await;

    let copy_task = tokio::spawn({
        let cloud = cloud.clone();
        async move {
            cloud
                .perform(
                    Surface::CloudSync,
                    RequestGate::default().next(cloud.scope()),
                    Mutation {
                        operation: super::panels::operation(
                            Action::CopyRecoveryKey,
                            "Copy recovery key",
                        ),
                        fields: Arc::from([]),
                    },
                )
                .await
        }
    });
    tokio::time::timeout(Duration::from_secs(5), copy_entered_rx)
        .await
        .expect("CopyRecoveryKey should hold Core::mutations")
        .unwrap();

    let mut refresh_fut = cloud.refresh(false);
    assert!(futures::poll!(&mut refresh_fut).is_pending());
    let refresh_task = tokio::spawn(refresh_fut);

    let mut sign_out_gate = RequestGate::default();
    let sign_out_request = sign_out_gate.next(cloud.scope());
    let sign_out_cancel = sign_out_request.cancel.clone();
    let sign_out_task = tokio::spawn({
        let cloud = cloud.clone();
        async move {
            cloud
                .perform(
                    Surface::Account,
                    sign_out_request,
                    Mutation {
                        operation: super::panels::operation(Action::SignOut, "Sign out"),
                        fields: Arc::from([]),
                    },
                )
                .await
        }
    });

    let refresh_result = tokio::time::timeout(Duration::from_secs(5), refresh_task)
        .await
        .expect("SignOut should cancel queued refresh")
        .unwrap();
    assert!(matches!(refresh_result, Err(ServiceError::Cancelled)));

    sign_out_cancel.cancel();
    let sign_out_result = tokio::time::timeout(Duration::from_secs(2), sign_out_task)
        .await
        .expect("withdrawn SignOut should return Cancelled")
        .unwrap();
    assert!(matches!(sign_out_result, Err(ServiceError::Cancelled)));
    let _ = release_copy_tx.send(());
    copy_task.await.unwrap().unwrap();

    tokio::time::timeout(
        Duration::from_secs(5),
        crate::test_support::poll_until("sync to restart", async || {
            cloud.sync_state().await.unwrap().status.running
        }),
    )
    .await
    .expect("sync remained stopped after sign-out was withdrawn");

    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn auto_publish_reconciliation_defers_remote_import_when_editor_edits_arrive_during_lock_wait()
 {
    use std::{
        sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        time::Duration,
    };

    use tokio::sync::oneshot;

    use crate::product::sharing::comments::AutoPublishOutcome;

    struct EpochFlushHost {
        epoch: Arc<AtomicU64>,
        flush_busy: Arc<AtomicBool>,
        flush_calls: Arc<AtomicUsize>,
        flush_done: Arc<std::sync::Mutex<Option<oneshot::Sender<()>>>>,
    }

    impl CloudHost for EpochFlushHost {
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
            self.flush_calls.fetch_add(1, Ordering::SeqCst);
            let flush_done = self.flush_done.clone();
            let busy = self.flush_busy.load(Ordering::SeqCst);
            Box::pin(async move {
                if let Some(tx) = flush_done.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                if busy {
                    Err(ServiceError::Busy)
                } else {
                    Ok(())
                }
            })
        }
        fn editor_edit_epoch(&self, _: &SessionId) -> u64 {
            self.epoch.load(Ordering::SeqCst)
        }
    }

    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("reconcile-stale-flush.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();

    let epoch = Arc::new(AtomicU64::new(1));
    let flush_busy = Arc::new(AtomicBool::new(false));
    let flush_calls = Arc::new(AtomicUsize::new(0));
    let (flush_done_tx, flush_done_rx) = oneshot::channel();
    let host = Arc::new(EpochFlushHost {
        epoch: epoch.clone(),
        flush_busy: flush_busy.clone(),
        flush_calls: flush_calls.clone(),
        flush_done: Arc::new(std::sync::Mutex::new(Some(flush_done_tx))),
    });
    let store = Arc::new(MemoryStore::default());
    store
        .write(
            "fixture:session".into(),
            Zeroizing::new(session(now() + 3600, "fixture-token").to_string()),
        )
        .await
        .unwrap();
    let cloud = CloudServices::new(runtime.clone(), config(&server, "fixture"), store, host)
        .await
        .unwrap();

    let base_body = json!({"type": "doc", "content": [{"type": "paragraph", "content": [{"type": "text", "text": "Base body"}]}]});
    let web_body = json!({"type": "doc", "content": [{"type": "paragraph", "content": [{"type": "text", "text": "Web edited body"}]}]});
    let scope = seed_summary(&runtime, base_body.clone()).await;
    let session_id = scope.session_id.clone().unwrap();
    let sid = session_id.0.to_string();
    let base_str = base_body.to_string();
    let web_str = web_body.to_string();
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
            sqlx::query(
                "INSERT INTO shared_session_cache
                  (share_id, viewer_user_id, workspace_id, session_id, schema_version, content_revision,
                   title, body_json, attachments_json, capability, manage_access, access_version, web_editable,
                   published_at, web_edit_base_content_revision, web_edit_base_title, web_edit_base_body_json)
                 VALUES (?, ?, ?, ?, 1, 2, 'Web Title', ?, '[]', 'editor', 1, 1, 1,
                         '2026-07-21T12:00:00Z', 1, '日本語 😀', ?)",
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

    let no_ack = Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/acknowledge_session_share_web_edits"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount_as_scoped(&server)
        .await;
    let no_put = Mock::given(method("PUT"))
        .and(path(format!("/sync/shares/{SHARE}/snapshot")))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount_as_scoped(&server)
        .await;

    let mutations_guard = cloud.core.mutations.lock().await;
    cloud.schedule_managed_share_auto_publish(session_id.clone(), Duration::from_millis(1));
    tokio::time::timeout(Duration::from_secs(5), flush_done_rx)
        .await
        .expect("auto-publish should complete editor flush before waiting on Core::mutations")
        .unwrap();
    epoch.store(2, Ordering::SeqCst);
    flush_busy.store(true, Ordering::SeqCst);
    drop(mutations_guard);

    crate::test_support::poll_until("the auto-publish worker to settle", async || {
        !super::sharing::has_active_auto_publish(&cloud.core)
    })
    .await;
    assert_eq!(flush_calls.load(Ordering::SeqCst), 2);
    drop(no_ack);
    drop(no_put);

    let sid = session_id.0.to_string();
    let (title, body, pending_base): (String, String, Option<i64>) = runtime
        .service(move |services| async move {
            let title: String = sqlx::query_scalar("SELECT title FROM sessions WHERE id = ?")
                .bind(&sid)
                .fetch_one(services.db.pool())
                .await
                .unwrap();
            let body: String = sqlx::query_scalar(
                "SELECT body FROM session_documents WHERE session_id = ? AND kind = 'summary'",
            )
            .bind(&sid)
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
    assert_eq!(title, "日本語 😀");
    assert_eq!(body, base_body.to_string());
    assert_eq!(pending_base, Some(1));

    flush_busy.store(false, Ordering::SeqCst);
    Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/acknowledge_session_share_web_edits"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{"was_pending": true}])))
        .expect(1)
        .mount(&server)
        .await;
    let outcome = cloud
        .publish_managed_share_if_changed(session_id.clone())
        .await
        .unwrap();
    assert_eq!(outcome, AutoPublishOutcome::Unchanged);

    let sid = session_id.0.to_string();
    let (title, body, pending_base): (String, String, Option<i64>) = runtime
        .service(move |services| async move {
            let title: String = sqlx::query_scalar("SELECT title FROM sessions WHERE id = ?")
                .bind(&sid)
                .fetch_one(services.db.pool())
                .await
                .unwrap();
            let body: String = sqlx::query_scalar(
                "SELECT body FROM session_documents WHERE session_id = ? AND kind = 'summary'",
            )
            .bind(&sid)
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
    assert_eq!(title, "Web Title");
    assert!(body.contains("Web edited body"));
    assert_eq!(pending_base, None);

    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn publish_share_retry_flushes_editor_outside_mutations_before_follow_up_snapshot() {
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

    struct RetryFlushHost {
        runtime: RuntimeHandle,
        session_id: Arc<std::sync::Mutex<Option<SessionId>>>,
        cloud: Arc<std::sync::Mutex<Option<CloudServices>>>,
        epoch: Arc<AtomicU64>,
        flush_calls: Arc<AtomicUsize>,
        write_v2_on_next_flush: Arc<AtomicBool>,
        unlocked_on_second_flush: Arc<AtomicBool>,
        body_v2: Value,
    }

    impl CloudHost for RetryFlushHost {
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
            let call = self.flush_calls.fetch_add(1, Ordering::SeqCst);
            let cloud = self.cloud.lock().unwrap().clone();
            let session_id = self.session_id.lock().unwrap().clone();
            let runtime = self.runtime.clone();
            let write_v2 = self.write_v2_on_next_flush.swap(false, Ordering::SeqCst);
            let unlocked_flag = self.unlocked_on_second_flush.clone();
            let body_v2 = self.body_v2.to_string();
            Box::pin(async move {
                if call == 1 {
                    if let Some(cloud) = cloud {
                        unlocked_flag
                            .store(cloud.core.mutations.try_lock().is_ok(), Ordering::SeqCst);
                    }
                    if write_v2 && let Some(sid) = session_id {
                        let sid = sid.0.to_string();
                        runtime
                            .service(move |services| async move {
                                sqlx::query(
                                    "UPDATE session_documents SET body = ? WHERE session_id = ? AND kind = 'summary'",
                                )
                                .bind(body_v2)
                                .bind(sid)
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
                }
                Ok(())
            })
        }
        fn editor_edit_epoch(&self, _: &SessionId) -> u64 {
            self.epoch.load(Ordering::SeqCst)
        }
    }

    struct RetryPutResponder {
        sent_bodies: Arc<std::sync::Mutex<Vec<(u64, Value)>>>,
        epoch: Arc<AtomicU64>,
        write_v2_on_next_flush: Arc<AtomicBool>,
    }

    impl wiremock::Respond for RetryPutResponder {
        fn respond(&self, request: &wiremock::Request) -> ResponseTemplate {
            let req: Value = request.body_json().unwrap();
            let base_rev = req["baseRevision"].as_u64().unwrap();
            let body = req["body"].clone();
            let mut sent = self.sent_bodies.lock().unwrap();
            let next_rev = base_rev + 1;
            sent.push((base_rev, body.clone()));
            if sent.len() == 1 {
                self.epoch.fetch_add(1, Ordering::SeqCst);
                self.write_v2_on_next_flush.store(true, Ordering::SeqCst);
            }
            ResponseTemplate::new(200).set_body_json(json!({
                "shareId": SHARE,
                "schemaVersion": 1,
                "contentRevision": next_rev,
                "accessVersion": 1,
                "publishedAt": "2026-01-01T00:00:00Z",
                "title": req["title"],
                "body": body,
                "attachments": [],
                "webEditable": false
            }))
        }
    }

    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("publish-retry-reflush.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();

    let body_v1 = json!({"type": "doc", "content": [{"type": "paragraph", "content": [{"type": "text", "text": "Pending v1 body"}]}]});
    let body_v2 = json!({"type": "doc", "content": [{"type": "paragraph", "content": [{"type": "text", "text": "Edited during retry PUT"}]}]});
    let epoch = Arc::new(AtomicU64::new(1));
    let flush_calls = Arc::new(AtomicUsize::new(0));
    let write_v2_on_next_flush = Arc::new(AtomicBool::new(false));
    let unlocked_on_second_flush = Arc::new(AtomicBool::new(false));
    let host_session = Arc::new(std::sync::Mutex::new(None));
    let host_cloud = Arc::new(std::sync::Mutex::new(None));
    let host = Arc::new(RetryFlushHost {
        runtime: runtime.clone(),
        session_id: host_session.clone(),
        cloud: host_cloud.clone(),
        epoch: epoch.clone(),
        flush_calls: flush_calls.clone(),
        write_v2_on_next_flush: write_v2_on_next_flush.clone(),
        unlocked_on_second_flush: unlocked_on_second_flush.clone(),
        body_v2: body_v2.clone(),
    });
    let store = Arc::new(MemoryStore::default());
    store
        .write(
            "fixture:session".into(),
            Zeroizing::new(session(now() + 3600, "fixture-token").to_string()),
        )
        .await
        .unwrap();
    let cloud = CloudServices::new(runtime.clone(), config(&server, "fixture"), store, host)
        .await
        .unwrap();
    *host_cloud.lock().unwrap() = Some(cloud.clone());

    let scope = seed_summary(&runtime, body_v1.clone()).await;
    let session_id = scope.session_id.clone().unwrap();
    *host_session.lock().unwrap() = Some(session_id.clone());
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
    let pending_v1 = json!({
        "baseRevision": 1,
        "mutationId": uuid::Uuid::new_v4().to_string(),
        "title": "日本語 😀",
        "body": body_v1,
        "attachmentIds": [],
        "participants": [],
        "meetingAt": meeting_at,
    });
    let sid = session_id.0.to_string();
    let journal = json!({
        "share_id": SHARE,
        "workspace_id": ACCOUNT,
        "revision": 1,
        "pending": pending_v1,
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

    let sent_bodies = Arc::new(std::sync::Mutex::new(Vec::new()));
    Mock::given(method("PUT"))
        .and(path(format!("/sync/shares/{SHARE}/snapshot")))
        .respond_with(RetryPutResponder {
            sent_bodies: sent_bodies.clone(),
            epoch,
            write_v2_on_next_flush,
        })
        .expect(2)
        .mount(&server)
        .await;

    cloud
        .perform(
            Surface::Sharing,
            RequestGate::default().next(scope),
            Mutation {
                operation: super::panels::operation(Action::PublishShare, "Publish"),
                fields: Arc::from([]),
            },
        )
        .await
        .unwrap();

    assert_eq!(flush_calls.load(Ordering::SeqCst), 2);
    assert!(
        unlocked_on_second_flush.load(Ordering::SeqCst),
        "post-replay editor flush must run outside Core::mutations"
    );
    let sent = sent_bodies.lock().unwrap().clone();
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0], (1, body_v1));
    assert_eq!(sent[1], (2, body_v2));

    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn storage_pause_shutdown_persists_queued_auto_publish_and_replays_safely_on_restart_and_resume()
 {
    use std::time::Duration;

    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let db_path = directory.path().join("auto-publish-pause-replay.sqlite");

    let (runtime_1, ready) = RuntimeHandle::start(Profile {
        database: db_path.clone(),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let store_1 = Arc::new(MemoryStore::default());
    let cloud_1 = fixture_cloud(&runtime_1, &server, store_1).await;

    let body_v1 = json!({"type": "doc", "content": [{"type": "paragraph", "content": [{"type": "text", "text": "Published v1"}]}]});
    let body_v2 = json!({"type": "doc", "content": [{"type": "paragraph", "content": [{"type": "text", "text": "Edited before pause"}]}]});
    let scope = seed_summary(&runtime_1, body_v2.clone()).await;
    let session_id = scope.session_id.clone().unwrap();
    let sid = session_id.0.to_string();
    let baseline_v1 =
        crate::product::sharing::comments::hash_share_projection("日本語 😀", &body_v1);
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
    runtime_1
        .service(move |services| async move {
            sqlx::query("INSERT INTO app_settings (id, value_json) VALUES ('cloud_sync_enabled', 'false') ON CONFLICT(id) DO UPDATE SET value_json = 'false'")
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
                  (viewer_user_id, share_id, session_id, acknowledged_content_revision,
                   baseline_source_hash, status)
                 VALUES (?, ?, ?, 1, ?, 'clean')",
            )
            .bind(ACCOUNT)
            .bind(SHARE)
            .bind(&sid)
            .bind(baseline_v1)
            .execute(services.db.pool())
            .await
            .unwrap();
            Ok(())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();

    let no_put_during_pause = Mock::given(method("PUT"))
        .and(path(format!("/sync/shares/{SHARE}/snapshot")))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount_as_scoped(&server)
        .await;
    cloud_1.schedule_managed_share_auto_publish(session_id.clone(), Duration::from_secs(60));
    cloud_1.shutdown().await.unwrap();
    drop(no_put_during_pause);
    runtime_1.shutdown().await.unwrap();

    let (runtime_2, ready) = RuntimeHandle::start(Profile {
        database: db_path.clone(),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let store_2 = Arc::new(MemoryStore::default());
    let cloud_2 = fixture_cloud(&runtime_2, &server, store_2).await;

    let publish_v2 = Mock::given(method("PUT"))
        .and(path(format!("/sync/shares/{SHARE}/snapshot")))
        .and(wiremock::matchers::body_partial_json(json!({
            "baseRevision": 1,
            "body": body_v2,
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(snapshot(2, body_v2.clone())))
        .expect(1)
        .mount_as_scoped(&server)
        .await;

    cloud_2.refresh(false).await.unwrap();
    crate::test_support::poll_until("the restarted app to replay the persisted auto-publish", async || {
        let (rev, pending_rows): (i64, i64) = runtime_2
            .service(|services| async move {
                let rev: i64 = sqlx::query_scalar(
                    "SELECT acknowledged_content_revision FROM session_share_sync_state
                     WHERE viewer_user_id = ? AND share_id = ?",
                )
                .bind(ACCOUNT)
                .bind(SHARE)
                .fetch_one(services.db.pool())
                .await
                .unwrap();
                let pending_rows: i64 = sqlx::query_scalar(
                    "SELECT COUNT(*) FROM app_settings WHERE id LIKE 'gpui.share_auto_publish.pending.%'",
                )
                .fetch_one(services.db.pool())
                .await
                .unwrap();
                Ok((rev, pending_rows))
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
        rev == 2 && pending_rows == 0 && !super::sharing::has_active_auto_publish(&cloud_2.core)
    })
    .await;
    drop(publish_v2);

    let body_v3_local = json!({"type": "doc", "content": [{"type": "paragraph", "content": [{"type": "text", "text": "Edited before second pause"}]}]});
    let body_v3_web = json!({"type": "doc", "content": [{"type": "paragraph", "content": [{"type": "text", "text": "Newer web edit rev 3"}]}]});
    let sid = session_id.0.to_string();
    let local_str = body_v3_local.to_string();
    runtime_2
        .service(move |services| async move {
            sqlx::query(
                "UPDATE session_documents SET body = ? WHERE session_id = ? AND kind = 'summary'",
            )
            .bind(local_str)
            .bind(sid)
            .execute(services.db.pool())
            .await
            .unwrap();
            Ok(())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();

    cloud_2.schedule_managed_share_auto_publish(session_id.clone(), Duration::from_secs(60));
    cloud_2.shutdown().await.unwrap();

    let conflict_put = Mock::given(method("PUT"))
        .and(path(format!("/sync/shares/{SHARE}/snapshot")))
        .and(wiremock::matchers::body_partial_json(json!({
            "baseRevision": 2,
            "body": body_v3_local,
        })))
        .respond_with(ResponseTemplate::new(409).set_body_json(json!({
            "code": "snapshot_conflict",
            "snapshot": snapshot(3, body_v3_web),
        })))
        .expect(1)
        .mount_as_scoped(&server)
        .await;

    cloud_2.refresh(false).await.unwrap();
    crate::test_support::poll_until("the resumed replay to record the conflict", async || {
        let (status, pending_rows): (String, i64) = runtime_2
            .service(|services| async move {
                let status: String = sqlx::query_scalar(
                    "SELECT status FROM session_share_sync_state
                     WHERE viewer_user_id = ? AND share_id = ?",
                )
                .bind(ACCOUNT)
                .bind(SHARE)
                .fetch_one(services.db.pool())
                .await
                .unwrap();
                let pending_rows: i64 = sqlx::query_scalar(
                    "SELECT COUNT(*) FROM app_settings WHERE id LIKE 'gpui.share_auto_publish.pending.%'",
                )
                .fetch_one(services.db.pool())
                .await
                .unwrap();
                Ok((status, pending_rows))
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
        status == "conflict"
            && pending_rows == 0
            && !super::sharing::has_active_auto_publish(&cloud_2.core)
    })
    .await;
    drop(conflict_put);

    let sid = session_id.0.to_string();
    let local_body: String = runtime_2
        .service(move |services| async move {
            Ok(sqlx::query_scalar(
                "SELECT body FROM session_documents WHERE session_id = ? AND kind = 'summary'",
            )
            .bind(sid)
            .fetch_one(services.db.pool())
            .await
            .unwrap())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!(local_body, body_v3_local.to_string());

    runtime_2.shutdown().await.unwrap();
}

#[tokio::test]
async fn shutdown_propagates_auto_publish_persistence_error_retains_entry_and_cleans_preview_attachments()
 {
    use std::time::Duration;

    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("shutdown-persist-error.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let store = Arc::new(MemoryStore::default());
    let cloud = fixture_cloud(&runtime, &server, store).await;

    let body = json!({"type": "doc", "content": [{"type": "paragraph", "content": [{"type": "text", "text": "Needs persistence"}]}]});
    let scope = seed_summary(&runtime, body).await;
    let session_id = scope.session_id.clone().unwrap();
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
            sqlx::query(
                "CREATE TRIGGER reject_pending_auto_publish
                 BEFORE INSERT ON app_settings
                 WHEN NEW.id LIKE 'gpui.share_auto_publish.pending.%'
                 BEGIN
                     SELECT RAISE(ABORT, 'simulated persistence failure');
                 END;",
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

    let preview_root =
        super::attachments::default_transfer_paths(&cloud.core.vault).shared_preview_cache_root();
    let preview_file_a = preview_root.join("lease-a/preview.png");
    std::fs::create_dir_all(preview_file_a.parent().unwrap()).unwrap();
    std::fs::write(&preview_file_a, b"png").unwrap();

    cloud.schedule_managed_share_auto_publish(session_id.clone(), Duration::from_secs(60));
    let err = cloud
        .shutdown()
        .await
        .expect_err("cloud.shutdown() must propagate pending auto-publish persistence failure");
    assert!(
        err.to_string().contains("persist"),
        "unexpected shutdown error: {err}"
    );
    assert!(
        !preview_file_a.exists(),
        "preview attachment cleanup must still run when pending persistence fails"
    );

    let persisted_rows: i64 = runtime
        .service(|services| async move {
            let before: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM app_settings WHERE id LIKE 'gpui.share_auto_publish.pending.%'",
            )
            .fetch_one(services.db.pool())
            .await
            .unwrap();
            assert_eq!(before, 0);
            sqlx::query("DROP TRIGGER reject_pending_auto_publish")
                .execute(services.db.pool())
                .await
                .unwrap();
            Ok(before)
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!(persisted_rows, 0);
    cloud.shutdown().await.unwrap();

    let after_retry: i64 = runtime
        .service(|services| async move {
            let count: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM app_settings WHERE id LIKE 'gpui.share_auto_publish.pending.%'",
            )
            .fetch_one(services.db.pool())
            .await
            .unwrap();
            sqlx::query(
                "DELETE FROM app_settings WHERE id LIKE 'gpui.share_auto_publish.pending.%'",
            )
            .execute(services.db.pool())
            .await
            .unwrap();
            sqlx::query(
                "CREATE TRIGGER reject_pending_auto_publish
                 BEFORE INSERT ON app_settings
                 WHEN NEW.id LIKE 'gpui.share_auto_publish.pending.%'
                 BEGIN
                     SELECT RAISE(ABORT, 'simulated persistence failure');
                 END;",
            )
            .execute(services.db.pool())
            .await
            .unwrap();
            Ok(count)
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!(
        after_retry, 1,
        "failed auto-publish key must be retained in memory for retry"
    );

    let preview_file_b = preview_root.join("lease-b/preview.png");
    std::fs::create_dir_all(preview_file_b.parent().unwrap()).unwrap();
    std::fs::write(&preview_file_b, b"png").unwrap();

    cloud.schedule_managed_share_auto_publish(session_id, Duration::from_secs(60));
    let runtime_err = runtime
        .shutdown()
        .await
        .expect_err("runtime.shutdown() must propagate pending auto-publish persistence failure");
    assert!(
        runtime_err.to_string().contains("persist"),
        "unexpected runtime shutdown error: {runtime_err}"
    );
    assert!(
        !preview_file_b.exists(),
        "preview attachment cleanup must still run in runtime shutdown hook when persistence fails"
    );
}

#[tokio::test]
async fn auto_publish_survives_memo_edits_and_coalesces_concurrent_summary_edit_to_publish_latest()
{
    use std::{
        sync::atomic::{AtomicUsize, Ordering},
        time::Duration,
    };

    use tokio::sync::oneshot;

    struct RevisionsFlushHost {
        runtime: RuntimeHandle,
        session_id: Arc<std::sync::Mutex<Option<SessionId>>>,
        revisions: crate::editor::holds::EditorRevisions,
        flush_calls: Arc<AtomicUsize>,
        flush_done: Arc<std::sync::Mutex<Option<oneshot::Sender<()>>>>,
        next_flush_summary_body: Arc<std::sync::Mutex<Option<String>>>,
    }

    impl CloudHost for RevisionsFlushHost {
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
        fn flush_editor(
            &self,
            session: SessionId,
        ) -> BoxFuture<'static, desktop_runtime::Result<()>> {
            self.flush_calls.fetch_add(1, Ordering::SeqCst);
            let flush_done = self.flush_done.clone();
            let pending_body = self.next_flush_summary_body.lock().unwrap().take();
            let runtime = self.runtime.clone();
            let sid = self
                .session_id
                .lock()
                .unwrap()
                .clone()
                .unwrap_or(session)
                .0
                .to_string();
            Box::pin(async move {
                if let Some(body) = pending_body {
                    runtime
                        .service(move |services| async move {
                            sqlx::query(
                                "UPDATE session_documents SET body = ? WHERE session_id = ? AND kind = 'summary'",
                            )
                            .bind(body)
                            .bind(sid)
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
                if let Some(tx) = flush_done.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                Ok(())
            })
        }
        fn editor_edit_epoch(&self, session: &SessionId) -> u64 {
            self.revisions.current(session)
        }
    }

    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("memo-vs-summary-auto-publish.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();

    let revisions = crate::editor::holds::EditorRevisions::default();
    let flush_calls = Arc::new(AtomicUsize::new(0));
    let flush_done: Arc<std::sync::Mutex<Option<oneshot::Sender<()>>>> =
        Arc::new(std::sync::Mutex::new(None));
    let next_flush_summary_body: Arc<std::sync::Mutex<Option<String>>> =
        Arc::new(std::sync::Mutex::new(None));
    let host_session = Arc::new(std::sync::Mutex::new(None));
    let host = Arc::new(RevisionsFlushHost {
        runtime: runtime.clone(),
        session_id: host_session.clone(),
        revisions: revisions.clone(),
        flush_calls: flush_calls.clone(),
        flush_done: flush_done.clone(),
        next_flush_summary_body: next_flush_summary_body.clone(),
    });
    let store = Arc::new(MemoryStore::default());
    store
        .write(
            "fixture:session".into(),
            Zeroizing::new(session(now() + 3600, "fixture-token").to_string()),
        )
        .await
        .unwrap();
    let cloud = CloudServices::new(runtime.clone(), config(&server, "fixture"), store, host)
        .await
        .unwrap();

    let body_v1 = json!({"type": "doc", "content": [{"type": "paragraph", "content": [{"type": "text", "text": "Published v1"}]}]});
    let body_v2 = json!({"type": "doc", "content": [{"type": "paragraph", "content": [{"type": "text", "text": "Summary v2 during memo typing"}]}]});
    let body_v3 = json!({"type": "doc", "content": [{"type": "paragraph", "content": [{"type": "text", "text": "Summary v3 superseded"}]}]});
    let body_v4 = json!({"type": "doc", "content": [{"type": "paragraph", "content": [{"type": "text", "text": "Summary v4 latest"}]}]});
    let scope = seed_summary(&runtime, body_v2.clone()).await;
    let session_id = scope.session_id.clone().unwrap();
    *host_session.lock().unwrap() = Some(session_id.clone());
    let sid = session_id.0.to_string();
    let baseline_v1 =
        crate::product::sharing::comments::hash_share_projection("日本語 😀", &body_v1);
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
            sqlx::query(
                "INSERT INTO session_share_sync_state
                  (viewer_user_id, share_id, session_id, acknowledged_content_revision,
                   baseline_source_hash, status)
                 VALUES (?, ?, ?, 1, ?, 'clean')",
            )
            .bind(ACCOUNT)
            .bind(SHARE)
            .bind(&sid)
            .bind(baseline_v1)
            .execute(services.db.pool())
            .await
            .unwrap();
            Ok(())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();

    let publish_v2 = Mock::given(method("PUT"))
        .and(path(format!("/sync/shares/{SHARE}/snapshot")))
        .and(wiremock::matchers::body_partial_json(json!({
            "baseRevision": 1,
            "body": body_v2,
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(snapshot(2, body_v2.clone())))
        .expect(1)
        .mount_as_scoped(&server)
        .await;

    let (done_tx, done_rx) = oneshot::channel();
    *flush_done.lock().unwrap() = Some(done_tx);
    let mutations_guard = cloud.core.mutations.lock().await;
    cloud.schedule_managed_share_auto_publish(session_id.clone(), Duration::from_millis(1));
    tokio::time::timeout(Duration::from_secs(5), done_rx)
        .await
        .expect("memo-typing test flush did not complete")
        .unwrap();
    assert_eq!(revisions.current(&session_id), 0);
    drop(mutations_guard);

    crate::test_support::poll_until("the auto-publish worker to settle", async || {
        !super::sharing::has_active_auto_publish(&cloud.core)
    })
    .await;
    drop(publish_v2);
    assert_eq!(flush_calls.load(Ordering::SeqCst), 1);

    let sid = session_id.0.to_string();
    let v3_str = body_v3.to_string();
    runtime
        .service(move |services| async move {
            sqlx::query(
                "UPDATE session_documents SET body = ? WHERE session_id = ? AND kind = 'summary'",
            )
            .bind(v3_str)
            .bind(sid)
            .execute(services.db.pool())
            .await
            .unwrap();
            Ok(())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();

    let publish_v4 = Mock::given(method("PUT"))
        .and(path(format!("/sync/shares/{SHARE}/snapshot")))
        .and(wiremock::matchers::body_partial_json(json!({
            "baseRevision": 2,
            "body": body_v4,
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(snapshot(3, body_v4.clone())))
        .expect(1)
        .mount_as_scoped(&server)
        .await;

    let (done_tx, done_rx) = oneshot::channel();
    *flush_done.lock().unwrap() = Some(done_tx);
    let mutations_guard = cloud.core.mutations.lock().await;
    cloud.schedule_managed_share_auto_publish(session_id.clone(), Duration::from_millis(1));
    tokio::time::timeout(Duration::from_secs(5), done_rx)
        .await
        .expect("summary-edit test flush did not complete")
        .unwrap();
    revisions.bump(&session_id);
    *next_flush_summary_body.lock().unwrap() = Some(body_v4.to_string());
    drop(mutations_guard);

    crate::test_support::poll_until("the auto-publish worker to settle", async || {
        !super::sharing::has_active_auto_publish(&cloud.core)
    })
    .await;
    drop(publish_v4);
    assert_eq!(flush_calls.load(Ordering::SeqCst), 3);

    let body_v5 = json!({"type": "doc", "content": [{"type": "paragraph", "content": [{"type": "text", "text": "Summary v5"}]}]});
    let sid = session_id.0.to_string();
    let v5_str = body_v5.to_string();
    runtime
        .service(move |services| async move {
            sqlx::query(
                "UPDATE session_documents SET body = ? WHERE session_id = ? AND kind = 'summary'",
            )
            .bind(v5_str)
            .bind(sid)
            .execute(services.db.pool())
            .await
            .unwrap();
            Ok(())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();

    let no_early_put = Mock::given(method("PUT"))
        .and(path(format!("/sync/shares/{SHARE}/snapshot")))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount_as_scoped(&server)
        .await;
    let (done_tx, done_rx) = oneshot::channel();
    *flush_done.lock().unwrap() = Some(done_tx);
    let mutations_guard = cloud.core.mutations.lock().await;
    cloud.schedule_managed_share_auto_publish(session_id.clone(), Duration::from_millis(1));
    tokio::time::timeout(Duration::from_secs(5), done_rx)
        .await
        .expect("coalesce test flush did not complete")
        .unwrap();
    revisions.bump(&session_id);
    cloud.schedule_managed_share_auto_publish(session_id.clone(), Duration::from_secs(60));
    drop(mutations_guard);

    tokio::time::sleep(Duration::from_millis(400)).await;
    drop(no_early_put);
    assert!(super::sharing::has_active_auto_publish(&cloud.core));

    cloud.shutdown().await.unwrap();
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn invite_reads_summary_title_before_invitation_rpc_so_concurrent_edit_does_not_abort_delivery()
 {
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

    struct InviteEpochHost {
        epoch: Arc<AtomicU64>,
        bump_during_flush: Arc<AtomicBool>,
    }

    impl CloudHost for InviteEpochHost {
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
            let epoch = self.epoch.clone();
            let bump = self.bump_during_flush.swap(false, Ordering::SeqCst);
            Box::pin(async move {
                if bump {
                    epoch.fetch_add(1, Ordering::SeqCst);
                }
                Ok(())
            })
        }
        fn editor_edit_epoch(&self, _: &SessionId) -> u64 {
            self.epoch.load(Ordering::SeqCst)
        }
    }

    struct InviteRpcResponder {
        epoch: Arc<AtomicU64>,
        invitations: Vec<String>,
        calls: Arc<AtomicUsize>,
    }

    impl wiremock::Respond for InviteRpcResponder {
        fn respond(&self, _: &wiremock::Request) -> ResponseTemplate {
            let idx = self.calls.fetch_add(1, Ordering::SeqCst);
            self.epoch.fetch_add(1, Ordering::SeqCst);
            ResponseTemplate::new(200).set_body_json(json!([{
                "invitation_id": self.invitations[idx],
                "invite_token": "b".repeat(43),
            }]))
        }
    }

    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("invite-title-before-rpc.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();

    let epoch = Arc::new(AtomicU64::new(1));
    let bump_during_flush = Arc::new(AtomicBool::new(false));
    let host = Arc::new(InviteEpochHost {
        epoch: epoch.clone(),
        bump_during_flush: bump_during_flush.clone(),
    });
    let store = Arc::new(MemoryStore::default());
    store
        .write(
            "fixture:session".into(),
            Zeroizing::new(session(now() + 3600, "fixture-token").to_string()),
        )
        .await
        .unwrap();
    let cloud = CloudServices::new(runtime.clone(), config(&server, "fixture"), store, host)
        .await
        .unwrap();

    let body = json!({"type": "doc", "content": [{"type": "paragraph", "content": [{"type": "text", "text": "Shared summary"}]}]});
    let scope = seed_summary(&runtime, body.clone()).await;
    let session_id = scope.session_id.clone().unwrap();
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

    let inv_1 = uuid::Uuid::new_v4().to_string();
    let inv_2 = uuid::Uuid::new_v4().to_string();
    let put_mock = Mock::given(method("PUT"))
        .and(path(format!("/sync/shares/{SHARE}/snapshot")))
        .respond_with(ResponseTemplate::new(200).set_body_json(snapshot(2, body)))
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    let invite_rpc_mock = Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/create_session_access_invitation"))
        .respond_with(InviteRpcResponder {
            epoch: epoch.clone(),
            invitations: vec![inv_1.clone(), inv_2.clone()],
            calls: Arc::new(AtomicUsize::new(0)),
        })
        .expect(2)
        .mount_as_scoped(&server)
        .await;
    let email_1 = Mock::given(method("POST"))
        .and(path(format!("/shared-notes/invitations/{inv_1}/email")))
        .and(wiremock::matchers::body_partial_json(json!({
            "noteTitle": "日本語 😀"
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"sent": true})))
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    let email_2 = Mock::given(method("POST"))
        .and(path(format!("/shared-notes/invitations/{inv_2}/email")))
        .and(wiremock::matchers::body_partial_json(json!({
            "noteTitle": "日本語 😀"
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"sent": true})))
        .expect(1)
        .mount_as_scoped(&server)
        .await;

    let _ = cloud
        .share_command(
            scope.clone(),
            super::ShareCommand::Invite(vec![
                "first@northwind.example".into(),
                "second@northwind.example".into(),
            ]),
        )
        .await
        .expect("multi-recipient invite must not fail with Busy after invitation RPC succeeds");
    drop(put_mock);
    drop(invite_rpc_mock);
    drop(email_1);
    drop(email_2);

    let no_invite_rpc = Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/create_session_access_invitation"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount_as_scoped(&server)
        .await;
    bump_during_flush.store(true, Ordering::SeqCst);
    let err = cloud
        .perform(
            Surface::Sharing,
            RequestGate::default().next(scope),
            Mutation {
                operation: super::panels::operation(Action::InviteToShare, "Invite"),
                fields: Arc::from([
                    (Arc::from("email"), Arc::from("third@northwind.example")),
                    (Arc::from("role"), Arc::from("viewer")),
                ]),
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(err, ServiceError::Busy));
    drop(no_invite_rpc);

    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn create_share_reflushes_outside_locks_after_concurrent_edit_and_keeps_continuation_on_contention()
 {
    use std::{
        sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        time::Duration,
    };

    use tokio::sync::oneshot;

    struct CreateShareFlushHost {
        runtime: RuntimeHandle,
        cloud: Arc<std::sync::Mutex<Option<CloudServices>>>,
        epoch: Arc<AtomicU64>,
        flush_calls: Arc<AtomicUsize>,
        pending_flush_write: Arc<std::sync::Mutex<Option<(SessionId, String, Value)>>>,
        contend_next_reflush: Arc<AtomicBool>,
        lock_held_tx: Arc<std::sync::Mutex<Option<oneshot::Sender<()>>>>,
        release_lock_rx: Arc<tokio::sync::Mutex<Option<oneshot::Receiver<()>>>>,
    }

    impl CloudHost for CreateShareFlushHost {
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
        fn flush_editor(
            &self,
            session: SessionId,
        ) -> BoxFuture<'static, desktop_runtime::Result<()>> {
            self.flush_calls.fetch_add(1, Ordering::SeqCst);
            let runtime = self.runtime.clone();
            let cloud = self.cloud.lock().unwrap().clone();
            let pending_write = {
                let mut guard = self.pending_flush_write.lock().unwrap();
                if guard.as_ref().is_some_and(|(sid, _, _)| *sid == session) {
                    guard.take()
                } else {
                    None
                }
            };
            let contend =
                pending_write.is_some() && self.contend_next_reflush.swap(false, Ordering::SeqCst);
            let lock_held_tx = self.lock_held_tx.clone();
            let release_lock_rx = self.release_lock_rx.clone();
            Box::pin(async move {
                if let Some((sid, share_id, next_body)) = pending_write {
                    let cloud = cloud.expect("cloud wired into host");
                    let mutations_guard = cloud
                        .core
                        .mutations
                        .try_lock()
                        .expect("Core::mutations must be released during create-share reflush");
                    drop(mutations_guard);
                    let before_contentions = cloud.core.share_reconciliation.contentions();
                    let share_guard = cloud
                        .core
                        .share_reconciliation
                        .lock(ACCOUNT, &share_id)
                        .await;
                    assert_eq!(
                        cloud.core.share_reconciliation.contentions(),
                        before_contentions,
                        "share_reconciliation must be released during create-share reflush"
                    );
                    drop(share_guard);

                    let body_json = next_body.to_string();
                    let session_raw = sid.0.to_string();
                    runtime
                        .service(move |services| async move {
                            sqlx::query(
                                "UPDATE session_documents SET body = ? WHERE session_id = ? AND kind = 'summary'",
                            )
                            .bind(body_json)
                            .bind(session_raw)
                            .execute(services.db.pool())
                            .await
                            .unwrap();
                            Ok(())
                        })
                        .unwrap()
                        .receive()
                        .await
                        .unwrap();

                    if contend {
                        let (acquired_tx, acquired_rx) = oneshot::channel();
                        let release_rx = release_lock_rx.lock().await.take();
                        tokio::spawn(async move {
                            let _guard = cloud.core.mutations.lock().await;
                            let _ = acquired_tx.send(());
                            if let Some(tx) = lock_held_tx.lock().unwrap().take() {
                                let _ = tx.send(());
                            }
                            if let Some(rx) = release_rx {
                                let _ = rx.await;
                            }
                        });
                        let _ = acquired_rx.await;
                    }
                }
                Ok(())
            })
        }
        fn editor_edit_epoch(&self, _: &SessionId) -> u64 {
            self.epoch.load(Ordering::SeqCst)
        }
    }

    struct EditDuringCreateResponder {
        epoch: Arc<AtomicU64>,
        pending_flush_write: Arc<std::sync::Mutex<Option<(SessionId, String, Value)>>>,
        session_id: SessionId,
        share_id: String,
        edited_body: Value,
    }

    impl wiremock::Respond for EditDuringCreateResponder {
        fn respond(&self, _: &wiremock::Request) -> ResponseTemplate {
            self.epoch.fetch_add(1, Ordering::SeqCst);
            *self.pending_flush_write.lock().unwrap() = Some((
                self.session_id.clone(),
                self.share_id.clone(),
                self.edited_body.clone(),
            ));
            ResponseTemplate::new(200).set_body_json(json!([{"share_id": self.share_id}]))
        }
    }

    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("create-share-reflush.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();

    let host_cloud = Arc::new(std::sync::Mutex::new(None));
    let epoch = Arc::new(AtomicU64::new(1));
    let flush_calls = Arc::new(AtomicUsize::new(0));
    let pending_flush_write = Arc::new(std::sync::Mutex::new(None));
    let contend_next_reflush = Arc::new(AtomicBool::new(false));
    let (lock_held_tx, lock_held_rx) = oneshot::channel();
    let (release_lock_tx, release_lock_rx) = oneshot::channel();
    let host = Arc::new(CreateShareFlushHost {
        runtime: runtime.clone(),
        cloud: host_cloud.clone(),
        epoch: epoch.clone(),
        flush_calls: flush_calls.clone(),
        pending_flush_write: pending_flush_write.clone(),
        contend_next_reflush: contend_next_reflush.clone(),
        lock_held_tx: Arc::new(std::sync::Mutex::new(Some(lock_held_tx))),
        release_lock_rx: Arc::new(tokio::sync::Mutex::new(Some(release_lock_rx))),
    });
    let store = Arc::new(MemoryStore::default());
    store
        .write(
            "fixture:session".into(),
            Zeroizing::new(session(now() + 3600, "fixture-token").to_string()),
        )
        .await
        .unwrap();
    let cloud = CloudServices::new(runtime.clone(), config(&server, "fixture"), store, host)
        .await
        .unwrap();
    *host_cloud.lock().unwrap() = Some(cloud.clone());

    let body_v1 = json!({"type": "doc", "content": [{"type": "paragraph", "content": [{"type": "text", "text": "Initial summary v1"}]}]});
    let body_v2 = json!({"type": "doc", "content": [{"type": "paragraph", "content": [{"type": "text", "text": "Edited during create RPC v2"}]}]});
    let scope_1 = seed_summary(&runtime, body_v1.clone()).await;
    let session_1 = scope_1.session_id.clone().unwrap();

    let create_1 = Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/create_session_share"))
        .respond_with(EditDuringCreateResponder {
            epoch: epoch.clone(),
            pending_flush_write: pending_flush_write.clone(),
            session_id: session_1.clone(),
            share_id: SHARE.to_owned(),
            edited_body: body_v2.clone(),
        })
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    let put_1 = Mock::given(method("PUT"))
        .and(path(format!("/sync/shares/{SHARE}/snapshot")))
        .and(body_partial_json(json!({
            "baseRevision": 0,
            "body": body_v2,
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(snapshot(1, body_v2.clone())))
        .expect(1)
        .mount_as_scoped(&server)
        .await;

    share_action(&cloud, &scope_1, Action::CreateShare)
        .await
        .expect("create share must reflush after an in-flight edit and publish rev 1");
    drop(create_1);
    drop(put_1);
    assert_eq!(flush_calls.load(Ordering::SeqCst), 2);

    let (rev_1, cached_body_1, pending_rows): (i64, String, i64) = runtime
        .service(|services| async move {
            let (rev, body): (i64, String) = sqlx::query_as(
                "SELECT content_revision, body_json FROM shared_session_cache
                 WHERE viewer_user_id = ? AND share_id = ?",
            )
            .bind(ACCOUNT)
            .bind(SHARE)
            .fetch_one(services.db.pool())
            .await
            .unwrap();
            let pending: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM app_settings WHERE id LIKE 'gpui.share_auto_publish.pending.%'",
            )
            .fetch_one(services.db.pool())
            .await
            .unwrap();
            Ok((rev, body, pending))
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!(rev_1, 1);
    assert_eq!(
        serde_json::from_str::<Value>(&cached_body_1).unwrap(),
        body_v2
    );
    assert_eq!(
        pending_rows, 0,
        "durable continuation must clear once initial publish commits"
    );

    const SHARE_2: &str = "4b7f82f4-51a4-4ec3-b4c4-73486f5e8c22";
    let note_2 = runtime
        .create_note("Second shared note".into())
        .unwrap()
        .receive()
        .await
        .unwrap();
    let session_2 = note_2.summary.id;
    let sid_2 = session_2.0.to_string();
    let body_v1_raw = body_v1.to_string();
    runtime
        .service(move |services| async move {
            sqlx::query("UPDATE sessions SET workspace_id = ?, owner_user_id = ? WHERE id = ?")
                .bind(ACCOUNT)
                .bind(ACCOUNT)
                .bind(&sid_2)
                .execute(services.db.pool())
                .await
                .unwrap();
            sqlx::query(
                "INSERT INTO session_documents (id, session_id, workspace_id, kind, body)
                 VALUES (?, ?, ?, 'summary', ?)",
            )
            .bind(uuid::Uuid::new_v4().to_string())
            .bind(&sid_2)
            .bind(ACCOUNT)
            .bind(body_v1_raw)
            .execute(services.db.pool())
            .await
            .unwrap();
            Ok(())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    let scope_2 = Scope {
        account_id: Some(ACCOUNT.into()),
        session_id: Some(session_2.clone()),
        ..Scope::default()
    };

    contend_next_reflush.store(true, Ordering::SeqCst);
    let create_2 = Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/create_session_share"))
        .respond_with(EditDuringCreateResponder {
            epoch: epoch.clone(),
            pending_flush_write: pending_flush_write.clone(),
            session_id: session_2.clone(),
            share_id: SHARE_2.to_owned(),
            edited_body: body_v2.clone(),
        })
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    let mut snapshot_2 = snapshot(1, body_v2.clone());
    snapshot_2["shareId"] = json!(SHARE_2);
    let put_2 = Mock::given(method("PUT"))
        .and(path(format!("/sync/shares/{SHARE_2}/snapshot")))
        .and(body_partial_json(json!({
            "baseRevision": 0,
            "body": body_v2,
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(snapshot_2))
        .expect(1)
        .mount_as_scoped(&server)
        .await;

    let err = tokio::time::timeout(
        Duration::from_secs(5),
        share_action(&cloud, &scope_2, Action::CreateShare),
    )
    .await
    .expect("contended create-share reflush should return promptly")
    .unwrap_err();
    assert!(matches!(err, ServiceError::Busy));
    lock_held_rx.await.unwrap();
    drop(create_2);

    let sid_2_check = session_2.0.to_string();
    let (journal_2_raw, pending_while_contended): (String, i64) = runtime
        .service(move |services| async move {
            let journal: String =
                sqlx::query_scalar("SELECT value_json FROM app_settings WHERE id = ?")
                    .bind(format!("gpui.share.{ACCOUNT}.{sid_2_check}"))
                    .fetch_one(services.db.pool())
                    .await
                    .unwrap();
            let pending: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM app_settings WHERE id LIKE 'gpui.share_auto_publish.pending.%'",
            )
            .fetch_one(services.db.pool())
            .await
            .unwrap();
            Ok((journal, pending))
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    let journal_2: Value = serde_json::from_str(&journal_2_raw).unwrap();
    assert_eq!(journal_2["share_id"], SHARE_2);
    assert_eq!(journal_2["revision"], 0);
    assert_eq!(
        pending_while_contended, 1,
        "contended create-share reflush must keep a durable continuation row for the rev-0 share"
    );
    assert!(
        super::sharing::has_active_auto_publish(&cloud.core),
        "contended create-share reflush must schedule follow-up publication"
    );

    let _ = release_lock_tx.send(());
    crate::test_support::poll_until("the scheduled continuation to publish rev 1", async || {
        let pending_rows: i64 = runtime
            .service(|services| async move {
                Ok(sqlx::query_scalar(
                    "SELECT COUNT(*) FROM app_settings WHERE id LIKE 'gpui.share_auto_publish.pending.%'",
                )
                .fetch_one(services.db.pool())
                .await
                .unwrap())
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
        pending_rows == 0 && !super::sharing::has_active_auto_publish(&cloud.core)
    })
    .await;
    drop(put_2);

    let (rev_2, cached_body_2): (i64, String) = runtime
        .service(|services| async move {
            Ok(sqlx::query_as(
                "SELECT content_revision, body_json FROM shared_session_cache
                 WHERE viewer_user_id = ? AND share_id = ?",
            )
            .bind(ACCOUNT)
            .bind(SHARE_2)
            .fetch_one(services.db.pool())
            .await
            .unwrap())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!(rev_2, 1);
    assert_eq!(
        serde_json::from_str::<Value>(&cached_body_2).unwrap(),
        body_v2
    );

    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn publish_retry_reflush_lock_contention_preserves_committed_publish_without_reporting_busy()
{
    use std::{
        sync::atomic::{AtomicUsize, Ordering},
        time::Duration,
    };

    use tokio::sync::oneshot;

    use crate::product::sharing::comments::AutoPublishOutcome;

    struct ContendingReflushHost {
        cloud: Arc<std::sync::Mutex<Option<CloudServices>>>,
        flush_calls: Arc<AtomicUsize>,
        lock_held_tx: Arc<std::sync::Mutex<Option<oneshot::Sender<()>>>>,
        release_lock_rx: Arc<tokio::sync::Mutex<Option<oneshot::Receiver<()>>>>,
    }

    impl CloudHost for ContendingReflushHost {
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
            let call = self.flush_calls.fetch_add(1, Ordering::SeqCst);
            let cloud = self.cloud.lock().unwrap().clone();
            let lock_held_tx = self.lock_held_tx.clone();
            let release_lock_rx = self.release_lock_rx.clone();
            Box::pin(async move {
                if call == 1
                    && let Some(cloud) = cloud
                {
                    let (acquired_tx, acquired_rx) = oneshot::channel();
                    let release_rx = release_lock_rx.lock().await.take();
                    tokio::spawn(async move {
                        let _guard = cloud.core.mutations.lock().await;
                        let _ = acquired_tx.send(());
                        if let Some(tx) = lock_held_tx.lock().unwrap().take() {
                            let _ = tx.send(());
                        }
                        if let Some(rx) = release_rx {
                            let _ = rx.await;
                        }
                    });
                    let _ = acquired_rx.await;
                }
                Ok(())
            })
        }
    }

    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("reflush-contention.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();

    let host_cloud = Arc::new(std::sync::Mutex::new(None));
    let flush_calls = Arc::new(AtomicUsize::new(0));
    let (lock_held_tx, lock_held_rx) = oneshot::channel();
    let (release_lock_tx, release_lock_rx) = oneshot::channel();
    let host = Arc::new(ContendingReflushHost {
        cloud: host_cloud.clone(),
        flush_calls: flush_calls.clone(),
        lock_held_tx: Arc::new(std::sync::Mutex::new(Some(lock_held_tx))),
        release_lock_rx: Arc::new(tokio::sync::Mutex::new(Some(release_lock_rx))),
    });
    let store = Arc::new(MemoryStore::default());
    store
        .write(
            "fixture:session".into(),
            Zeroizing::new(session(now() + 3600, "fixture-token").to_string()),
        )
        .await
        .unwrap();
    let cloud = CloudServices::new(runtime.clone(), config(&server, "fixture"), store, host)
        .await
        .unwrap();
    *host_cloud.lock().unwrap() = Some(cloud.clone());

    let body_v1 = json!({"type": "doc", "content": [{"type": "paragraph", "content": [{"type": "text", "text": "Pending snapshot v1"}]}]});
    let body_v2 = json!({"type": "doc", "content": [{"type": "paragraph", "content": [{"type": "text", "text": "Saved edit v2 before replay"}]}]});
    let scope = seed_summary(&runtime, body_v2.clone()).await;
    let session_id = scope.session_id.clone().unwrap();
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
    let pending_v1 = json!({
        "baseRevision": 1,
        "mutationId": uuid::Uuid::new_v4().to_string(),
        "title": "日本語 😀",
        "body": body_v1,
        "attachmentIds": [],
        "participants": [],
        "meetingAt": meeting_at,
    });
    let sid = session_id.0.to_string();
    let journal = json!({
        "share_id": SHARE,
        "workspace_id": ACCOUNT,
        "revision": 1,
        "pending": pending_v1,
        "conflict": null,
        "attachments": [],
        "source": null
    })
    .to_string();
    let persisted_pending = json!({
        "account_id": ACCOUNT,
        "session_id": sid,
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
            sqlx::query("INSERT INTO app_settings (id, value_json) VALUES (?, ?)")
                .bind(format!("gpui.share_auto_publish.pending.{ACCOUNT}.{sid}"))
                .bind(persisted_pending)
                .execute(services.db.pool())
                .await
                .unwrap();
            Ok(())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();

    let put_v1 = Mock::given(method("PUT"))
        .and(path(format!("/sync/shares/{SHARE}/snapshot")))
        .and(body_partial_json(json!({
            "baseRevision": 1,
            "body": body_v1,
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(snapshot(2, body_v1)))
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    let put_v2 = Mock::given(method("PUT"))
        .and(path(format!("/sync/shares/{SHARE}/snapshot")))
        .and(body_partial_json(json!({
            "baseRevision": 2,
            "body": body_v2,
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(snapshot(3, body_v2.clone())))
        .expect(1)
        .mount_as_scoped(&server)
        .await;

    let outcome = tokio::time::timeout(
        Duration::from_secs(5),
        cloud.publish_managed_share_if_changed(session_id),
    )
    .await
    .expect("contended reflush should return promptly without hanging")
    .expect("contended reflush after committed PUT must not report Busy");
    assert_eq!(outcome, AutoPublishOutcome::Published);
    lock_held_rx.await.unwrap();
    assert!(flush_calls.load(Ordering::SeqCst) >= 2);
    drop(put_v1);

    let pending_rows_while_contended: i64 = runtime
        .service(|services| async move {
            Ok(sqlx::query_scalar(
                "SELECT COUNT(*) FROM app_settings WHERE id LIKE 'gpui.share_auto_publish.pending.%'",
            )
            .fetch_one(services.db.pool())
            .await
            .unwrap())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!(
        pending_rows_while_contended, 1,
        "durable auto-publish row must remain until follow-up compares the saved summary"
    );
    assert!(
        super::sharing::has_active_auto_publish(&cloud.core),
        "contended reflush must schedule follow-up reconciliation for newer saved edits"
    );

    let _ = release_lock_tx.send(());
    crate::test_support::poll_until("the follow-up reconciliation to publish body_v2", async || {
        let pending_rows: i64 = runtime
            .service(|services| async move {
                Ok(sqlx::query_scalar(
                    "SELECT COUNT(*) FROM app_settings WHERE id LIKE 'gpui.share_auto_publish.pending.%'",
                )
                .fetch_one(services.db.pool())
                .await
                .unwrap())
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
        pending_rows == 0 && !super::sharing::has_active_auto_publish(&cloud.core)
    })
    .await;
    drop(put_v2);

    let (rev, cached_body): (i64, String) = runtime
        .service(|services| async move {
            Ok(sqlx::query_as(
                "SELECT content_revision, body_json FROM shared_session_cache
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
    assert_eq!(rev, 3);
    assert_eq!(
        serde_json::from_str::<Value>(&cached_body).unwrap(),
        body_v2
    );

    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn refresh_skips_auto_publish_replay_when_teardown_invalidates_ticket_before_scheduling() {
    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("refresh-ticket-replay.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let store = Arc::new(MemoryStore::default());
    let cloud = fixture_cloud(&runtime, &server, store).await;

    let body_v1 = json!({"type": "doc", "content": [{"type": "paragraph", "content": [{"type": "text", "text": "Published v1"}]}]});
    let body_v2 = json!({"type": "doc", "content": [{"type": "paragraph", "content": [{"type": "text", "text": "Edited awaiting replay"}]}]});
    let scope = seed_summary(&runtime, body_v2.clone()).await;
    let session_id = scope.session_id.clone().unwrap();
    let sid = session_id.0.to_string();
    let baseline_v1 =
        crate::product::sharing::comments::hash_share_projection("日本語 😀", &body_v1);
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
    let persisted = json!({
        "account_id": ACCOUNT,
        "session_id": sid,
    })
    .to_string();
    runtime
        .service(move |services| async move {
            sqlx::query("INSERT INTO app_settings (id, value_json) VALUES ('cloud_sync_enabled', 'false') ON CONFLICT(id) DO UPDATE SET value_json = 'false'")
                .execute(services.db.pool())
                .await
                .unwrap();
            sqlx::query("INSERT INTO app_settings (id, value_json) VALUES (?, ?)")
                .bind(format!("gpui.share.{ACCOUNT}.{sid}"))
                .bind(journal)
                .execute(services.db.pool())
                .await
                .unwrap();
            sqlx::query("INSERT INTO app_settings (id, value_json) VALUES (?, ?)")
                .bind(format!("gpui.share_auto_publish.pending.{ACCOUNT}.{sid}"))
                .bind(persisted)
                .execute(services.db.pool())
                .await
                .unwrap();
            sqlx::query(
                "INSERT INTO session_share_sync_state
                  (viewer_user_id, share_id, session_id, acknowledged_content_revision,
                   baseline_source_hash, status)
                 VALUES (?, ?, ?, 1, ?, 'clean')",
            )
            .bind(ACCOUNT)
            .bind(SHARE)
            .bind(&sid)
            .bind(baseline_v1)
            .execute(services.db.pool())
            .await
            .unwrap();
            Ok(())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();

    let no_put = Mock::given(method("PUT"))
        .and(path(format!("/sync/shares/{SHARE}/snapshot")))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount_as_scoped(&server)
        .await;
    let ticket = cloud.core.sync.begin_ticket();
    cloud.core.sync.begin_teardown_request();
    cloud.schedule_replayed_managed_share_auto_publish(ACCOUNT, session_id.clone(), &ticket);
    const OTHER_ACCOUNT: &str = "280dc97e-633a-4766-9184-799f89db530b";
    let fresh_ticket = cloud.core.sync.begin_ticket();
    cloud.schedule_replayed_managed_share_auto_publish(
        OTHER_ACCOUNT,
        session_id.clone(),
        &fresh_ticket,
    );
    assert!(!super::sharing::has_active_auto_publish(&cloud.core));
    drop(no_put);

    let publish_v2 = Mock::given(method("PUT"))
        .and(path(format!("/sync/shares/{SHARE}/snapshot")))
        .and(wiremock::matchers::body_partial_json(json!({
            "baseRevision": 1,
            "body": body_v2,
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(snapshot(2, body_v2)))
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    cloud.refresh(false).await.unwrap();
    crate::test_support::poll_until("the pending auto-publish rows to clear", async || {
        let pending_rows: i64 = runtime
            .service(|services| async move {
                Ok(sqlx::query_scalar(
                    "SELECT COUNT(*) FROM app_settings WHERE id LIKE 'gpui.share_auto_publish.pending.%'",
                )
                .fetch_one(services.db.pool())
                .await
                .unwrap())
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
        pending_rows == 0 && !super::sharing::has_active_auto_publish(&cloud.core)
    })
    .await;
    drop(publish_v2);

    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn withdrawn_sign_out_retries_sync_recovery_after_transient_service_queue_busy() {
    use std::time::Duration;

    use super::calls::CloudCalls;
    use tokio::sync::oneshot;

    struct HoldCopyHost {
        entered: Arc<std::sync::Mutex<Option<oneshot::Sender<()>>>>,
        release: Arc<tokio::sync::Mutex<Option<oneshot::Receiver<()>>>>,
    }

    impl CloudHost for HoldCopyHost {
        fn open_url(&self, _: reqwest::Url) -> BoxFuture<'static, desktop_runtime::Result<()>> {
            Box::pin(async { Ok(()) })
        }
        fn copy_text(
            &self,
            _: Zeroizing<String>,
        ) -> BoxFuture<'static, desktop_runtime::Result<()>> {
            let entered = self.entered.clone();
            let release = self.release.clone();
            Box::pin(async move {
                if let Some(tx) = entered.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                let gate = release.lock().await.take();
                if let Some(rx) = gate {
                    let _ = rx.await;
                }
                Ok(())
            })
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

    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory
            .path()
            .join("withdrawn-sign-out-busy-retry.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();

    let (copy_entered_tx, copy_entered_rx) = oneshot::channel::<()>();
    let (release_copy_tx, release_copy_rx) = oneshot::channel::<()>();
    let store = Arc::new(MemoryStore::default());
    store
        .write(
            "fixture:session".into(),
            Zeroizing::new(session(now() + 3600, "fixture-token").to_string()),
        )
        .await
        .unwrap();
    let recovery = anlg_e2ee::RecoveryKey::generate().unwrap();
    store
        .write(
            format!("fixture:{ACCOUNT}:recovery"),
            recovery.expose_code(),
        )
        .await
        .unwrap();
    let host = Arc::new(HoldCopyHost {
        entered: Arc::new(std::sync::Mutex::new(Some(copy_entered_tx))),
        release: Arc::new(tokio::sync::Mutex::new(Some(release_copy_rx))),
    });
    let cloud = CloudServices::new(runtime.clone(), config(&server, "fixture"), store, host)
        .await
        .unwrap();

    mount_empty_witness(&server, ACCOUNT).await;
    let creds = replica_credentials_for(ACCOUNT, &recovery, None);
    let _mock_creds = Mock::given(method("POST"))
        .and(path("/sync/replica/credentials"))
        .respond_with(ResponseTemplate::new(200).set_body_json(creds))
        .expect(1)
        .mount_as_scoped(&server)
        .await;

    let copy_task = tokio::spawn({
        let cloud = cloud.clone();
        async move {
            cloud
                .perform(
                    Surface::CloudSync,
                    RequestGate::default().next(cloud.scope()),
                    Mutation {
                        operation: super::panels::operation(
                            Action::CopyRecoveryKey,
                            "Copy recovery key",
                        ),
                        fields: Arc::from([]),
                    },
                )
                .await
        }
    });
    tokio::time::timeout(Duration::from_secs(5), copy_entered_rx)
        .await
        .expect("CopyRecoveryKey should hold Core::mutations")
        .unwrap();

    let mut sign_out_gate = RequestGate::default();
    let sign_out_request = sign_out_gate.next(cloud.scope());
    let sign_out_cancel = sign_out_request.cancel.clone();
    let initial_teardown = cloud.core.sync.teardown_requests();
    let sign_out_task = tokio::spawn({
        let cloud = cloud.clone();
        async move {
            cloud
                .perform(
                    Surface::Account,
                    sign_out_request,
                    Mutation {
                        operation: super::panels::operation(Action::SignOut, "Sign out"),
                        fields: Arc::from([]),
                    },
                )
                .await
        }
    });
    crate::test_support::poll_until("sign-out to request a sync teardown", async || {
        cloud.core.sync.teardown_requests() != initial_teardown
    })
    .await;

    let release_fillers = desktop_runtime::CancellationToken::new();
    let mut filler_replies = Vec::new();
    loop {
        let token = release_fillers.clone();
        match runtime.service(move |_| async move {
            token.cancelled().await;
            Ok(())
        }) {
            Ok(reply) => filler_replies.push(reply),
            Err(ServiceError::Busy) => break,
            Err(other) => panic!("unexpected service queue saturation error: {other:?}"),
        }
    }

    sign_out_cancel.cancel();
    let sign_out_result = tokio::time::timeout(Duration::from_secs(2), sign_out_task)
        .await
        .expect("withdrawn SignOut should return Cancelled")
        .unwrap();
    assert!(matches!(sign_out_result, Err(ServiceError::Cancelled)));

    release_fillers.cancel();
    let _ = release_copy_tx.send(());
    copy_task.await.unwrap().unwrap();
    for reply in filler_replies {
        let _ = reply.receive().await;
    }

    tokio::time::timeout(
        Duration::from_secs(5),
        crate::test_support::poll_until("sync to recover", async || {
            cloud.sync_state().await.unwrap().status.running
        }),
    )
    .await
    .expect("sync did not recover after transient service queue Busy on withdrawn sign-out");

    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_rejected_refresh_token_is_sent_again_only_after_the_retry_window_or_when_replaced() {
    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("rejected-refresh.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let store = Arc::new(MemoryStore::default());
    store
        .write(
            "fixture:session".into(),
            Zeroizing::new(session(now().saturating_sub(300), "expired-token").to_string()),
        )
        .await
        .unwrap();
    let cloud = CloudServices::new(
        runtime.clone(),
        config(&server, "fixture"),
        store.clone(),
        Arc::new(FixtureHost),
    )
    .await
    .unwrap();
    let auth = &cloud.core.auth;
    let refresh = |token: &str, response: ResponseTemplate| {
        Mock::given(method("POST"))
            .and(path("/auth/v1/token"))
            .and(query_param("grant_type", "refresh_token"))
            .and(body_json(json!({"refresh_token": token})))
            .respond_with(response)
            .expect(1)
    };
    let renewed = |refresh_token: &str, expiry: u64| {
        let mut renewed = session(expiry, "renewed-token");
        renewed["refresh_token"] = json!(refresh_token);
        renewed["expires_in"] = json!(expiry.saturating_sub(now()));
        ResponseTemplate::new(200).set_body_json(renewed)
    };

    let gateway = refresh(
        "fixture-refresh",
        ResponseTemplate::new(401).set_body_json(json!({"message": "Invalid API key"})),
    )
    .mount_as_scoped(&server)
    .await;
    for _ in 0..5 {
        assert_eq!(
            auth.lease(ACCOUNT, false).await.unwrap_err().to_string(),
            SESSION_EXPIRED
        );
    }
    drop(gateway);

    auth.expire_refresh_rejection().await;
    let recovered = refresh("fixture-refresh", renewed("rotated-refresh", now() + 60))
        .mount_as_scoped(&server)
        .await;
    assert!(auth.lease(ACCOUNT, false).await.is_ok());
    drop(recovered);

    let rejected = refresh(
        "rotated-refresh",
        ResponseTemplate::new(400).set_body_json(json!({
            "code": 400,
            "error_code": "refresh_token_already_used",
            "msg": "Invalid Refresh Token: Already Used"
        })),
    )
    .mount_as_scoped(&server)
    .await;
    assert_eq!(
        auth.lease(ACCOUNT, false).await.unwrap_err().to_string(),
        SESSION_EXPIRED
    );
    drop(rejected);

    let mut signed_in = session(now().saturating_sub(300), "expired-token");
    signed_in["refresh_token"] = json!("signed-in-refresh");
    store
        .write(
            "fixture:session".into(),
            Zeroizing::new(signed_in.to_string()),
        )
        .await
        .unwrap();
    let _signed_in = refresh("signed-in-refresh", renewed("next-refresh", now() + 3600))
        .mount_as_scoped(&server)
        .await;
    assert_eq!(
        auth.lease(ACCOUNT, false)
            .await
            .unwrap()
            .access_token()
            .unwrap(),
        "renewed-token"
    );
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn automation_client_leases_refreshed_tokens_for_same_account_and_stops_after_sign_out() {
    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("automation-token.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let cloud = fixture_cloud(&runtime, &server, Arc::new(MemoryStore::default())).await;
    let client = cloud.automation_client().await.unwrap();

    let first = Mock::given(method("GET"))
        .and(path("/nango/connections"))
        .and(wiremock::matchers::header(
            "authorization",
            "Bearer fixture-token",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"connections": []})))
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    assert!(client.connections().await.unwrap().is_empty());
    drop(first);

    let refresh = Mock::given(method("POST"))
        .and(path("/auth/v1/token"))
        .and(query_param("grant_type", "refresh_token"))
        .and(body_json(json!({"refresh_token": "fixture-refresh"})))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(session(now() + 3600, "renewed-token")),
        )
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    assert_eq!(
        cloud
            .core
            .auth
            .lease(ACCOUNT, true)
            .await
            .unwrap()
            .access_token()
            .unwrap(),
        "renewed-token"
    );
    drop(refresh);

    let second = Mock::given(method("GET"))
        .and(path("/nango/connections"))
        .and(wiremock::matchers::header(
            "authorization",
            "Bearer renewed-token",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"connections": []})))
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    assert!(client.connections().await.unwrap().is_empty());
    drop(second);

    Mock::given(method("POST"))
        .and(path("/auth/v1/logout"))
        .and(query_param("scope", "local"))
        .respond_with(ResponseTemplate::new(204))
        .mount(&server)
        .await;
    cloud.core.auth.sign_out().await.unwrap();
    assert!(matches!(
        client.connections().await,
        Err(ServiceError::Conflict)
    ));
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn open_integration_surfaces_plain_text_auth_and_pro_errors_and_handles_reconnect_fallback() {
    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("integration-errors.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let store = Arc::new(MemoryStore::default());
    store
        .write(
            "fixture:session".into(),
            Zeroizing::new(session(now() + 3600, "fixture-token").to_string()),
        )
        .await
        .unwrap();
    let opened_urls = Arc::new(Mutex::new(Vec::<reqwest::Url>::new()));
    struct RecordingHost(Arc<Mutex<Vec<reqwest::Url>>>);
    impl CloudHost for RecordingHost {
        fn open_url(&self, url: reqwest::Url) -> BoxFuture<'static, desktop_runtime::Result<()>> {
            let urls = self.0.clone();
            Box::pin(async move {
                urls.lock().await.push(url);
                Ok(())
            })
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
            Box::pin(async { Ok(()) })
        }
    }
    let cloud = CloudServices::new(
        runtime.clone(),
        config(&server, "fixture"),
        store,
        Arc::new(RecordingHost(opened_urls.clone())),
    )
    .await
    .unwrap();

    let pro_mock = Mock::given(method("POST"))
        .and(path("/nango/session"))
        .respond_with(ResponseTemplate::new(403).set_body_string("subscription_required"))
        .mount_as_scoped(&server)
        .await;
    let err = cloud
        .open_integration("hubspot".into(), "connect", None, Some("crm"))
        .await
        .unwrap_err();
    assert_eq!(err.to_string(), crate::product::integrations::PRO_REQUIRED);
    drop(pro_mock);

    let auth_mock = Mock::given(method("POST"))
        .and(path("/nango/session"))
        .respond_with(ResponseTemplate::new(401).set_body_string("invalid_token"))
        .mount_as_scoped(&server)
        .await;
    let err = cloud
        .open_integration("hubspot".into(), "connect", None, Some("crm"))
        .await
        .unwrap_err();
    assert_eq!(err.to_string(), "Your session has expired. Sign in again");
    drop(auth_mock);

    let fallback_mock = Mock::given(method("POST"))
        .and(path("/nango/session"))
        .and(body_json(json!({
            "integration_id": "hubspot",
            "mode": "reconnect",
            "connection_id": "stale-conn",
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "token": "fresh-token",
            "expires_at": "2026-12-03T00:00:00Z",
            "mode": "connect",
        })))
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    cloud
        .open_integration(
            "hubspot".into(),
            "reconnect",
            Some("stale-conn".into()),
            Some("crm"),
        )
        .await
        .unwrap();
    drop(fallback_mock);

    let urls = opened_urls.lock().await;
    assert_eq!(urls.len(), 1);
    let pairs: HashMap<_, _> = urls[0].query_pairs().into_owned().collect();
    assert_eq!(pairs.get("action").map(String::as_str), Some("connect"));
    assert_eq!(
        pairs.get("integration_id").map(String::as_str),
        Some("hubspot")
    );
    assert!(!pairs.contains_key("connection_id"));
    assert!(!pairs.contains_key("handoff"));
    assert_eq!(urls[0].fragment(), None);
    assert_eq!(pairs.get("account_id").map(String::as_str), Some(ACCOUNT));
    let state = pairs["state"].clone();
    drop(urls);

    let callback = |query: &str| match desktop_runtime::deeplink::DeepLink::parse(&format!(
        "anarlog://integration/callback?integration_id=hubspot&status=success{query}"
    ))
    .unwrap()
    {
        desktop_runtime::deeplink::DeepLink::Integration(callback) => callback,
        _ => unreachable!(),
    };
    assert!(!super::accept_integration_callback(&callback("")));
    assert!(!super::accept_integration_callback(&callback(
        "&state=not-the-state"
    )));
    assert!(super::accept_integration_callback(&callback(&format!(
        "&state={state}"
    ))));
    assert!(!super::accept_integration_callback(&callback(&format!(
        "&state={state}"
    ))));

    let calendar_fallback_mock = Mock::given(method("POST"))
        .and(path("/nango/session"))
        .and(body_json(json!({
            "integration_id": "outlook",
            "mode": "reconnect",
            "connection_id": "stale-outlook",
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "token": "outlook-fresh-token",
            "expires_at": "2026-12-03T00:00:00Z",
            "mode": "connect",
        })))
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    cloud
        .open_integration(
            "outlook".into(),
            "reconnect",
            Some("stale-outlook".into()),
            Some("calendar"),
        )
        .await
        .unwrap();
    drop(calendar_fallback_mock);

    let in_place_mock = Mock::given(method("POST"))
        .and(path("/nango/session"))
        .and(body_json(json!({
            "integration_id": "outlook",
            "mode": "reconnect",
            "connection_id": "live-outlook",
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "token": "outlook-reconnect-token",
            "expires_at": "2026-12-03T00:00:00Z",
            "mode": "reconnect",
            "connection_id": "live-outlook",
        })))
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    cloud
        .open_integration(
            "outlook".into(),
            "reconnect",
            Some("live-outlook".into()),
            Some("calendar"),
        )
        .await
        .unwrap();
    drop(in_place_mock);

    let markers = runtime
        .submit(|services| async move {
            services
                .executor
                .execute(
                    "SELECT id FROM app_settings WHERE substr(id, 1, length('calendar_reconnect_replacement:')) = 'calendar_reconnect_replacement:' ORDER BY id".into(),
                    vec![],
                )
                .await
                .map_err(|error| ServiceError::Failed(error.to_string().into()))
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    let marker_ids: Vec<&str> = markers
        .iter()
        .filter_map(|row| row["id"].as_str())
        .collect();
    assert_eq!(
        marker_ids,
        ["calendar_reconnect_replacement:outlook:stale-outlook"]
    );

    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_forced_refresh_restarts_running_sync_and_a_failed_restart_keeps_cleanup_keys() {
    use super::calls::{CloudCalls, SyncBlock};

    const SHARED_WS: &str = "5b0f2a3c-9d7e-4a51-8f6b-2c1d0e9a8b7c";
    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("cloud.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    let store = Arc::new(MemoryStore::default());
    let cloud = fixture_cloud(&runtime, &server, store.clone()).await;
    let recovery = anlg_e2ee::RecoveryKey::generate().unwrap();
    let shared_key = anlg_e2ee::WorkspaceKey::generate().unwrap();
    store
        .write(
            format!("fixture:{ACCOUNT}:recovery"),
            recovery.expose_code(),
        )
        .await
        .unwrap();
    mount_empty_witness(&server, ACCOUNT).await;
    mount_empty_witness(&server, SHARED_WS).await;
    let creds = replica_credentials_for(ACCOUNT, &recovery, Some((SHARED_WS, &shared_key)));
    let credentials = Mock::given(method("POST"))
        .and(path("/sync/replica/credentials"))
        .respond_with(ResponseTemplate::new(200).set_body_json(creds))
        .expect(2)
        .mount_as_scoped(&server)
        .await;

    Mock::given(method("POST"))
        .and(path("/auth/v1/token"))
        .and(wiremock::matchers::query_param(
            "grant_type",
            "refresh_token",
        ))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(session(now() + 3600, "renewed-token")),
        )
        .mount(&server)
        .await;

    cloud.refresh(false).await.unwrap();
    assert!(cloud.sync_state().await.unwrap().status.running);
    cloud.refresh(true).await.unwrap();
    let state = cloud.sync_state().await.unwrap();
    assert!(state.status.running);
    assert_eq!(state.block, None);
    assert!(cloud.e2ee_unlocked());
    assert!(cloud.workspace_key(SHARED_WS).is_some());
    drop(credentials);

    Mock::given(method("POST"))
        .and(path("/sync/replica/credentials"))
        .respond_with(
            ResponseTemplate::new(426)
                .set_body_json(json!({"error": {"code": "cloudsync_upgrade_required"}})),
        )
        .expect(1)
        .mount(&server)
        .await;
    assert!(cloud.refresh(true).await.is_err());
    let state = cloud.sync_state().await.unwrap();
    assert!(!state.status.running);
    assert_eq!(state.block, Some(SyncBlock::UpdateRequired));
    assert!(!cloud.e2ee_unlocked());
    assert!(cloud.workspace_key(ACCOUNT).is_some());
    assert!(cloud.workspace_key(SHARED_WS).is_some());
    runtime.shutdown().await.unwrap();
}
