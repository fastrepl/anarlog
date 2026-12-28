use std::{collections::HashMap, sync::Arc, time::Duration};

use desktop_gpui::product::{
    account::{self, Account, User},
    cloud::{CloudConfig, CloudHost, CloudServices, SecretNames, auth::SecureStore},
    sharing::SharingCloud,
};
use desktop_runtime::{Result, RuntimeHandle, SessionId};
use futures::{future::BoxFuture, lock::Mutex};
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::path};
use zeroize::Zeroizing;

use crate::Harness;

#[derive(Clone, Default)]
struct MemoryStore(Arc<Mutex<HashMap<String, Zeroizing<String>>>>);

impl SecureStore for MemoryStore {
    fn read(&self, key: String) -> BoxFuture<'static, Result<Option<Zeroizing<String>>>> {
        let this = self.clone();
        Box::pin(async move { Ok(this.0.lock().await.get(&key).cloned()) })
    }

    fn write(&self, key: String, value: Zeroizing<String>) -> BoxFuture<'static, Result<()>> {
        let this = self.clone();
        Box::pin(async move {
            this.0.lock().await.insert(key, value);
            Ok(())
        })
    }

    fn remove(&self, key: String) -> BoxFuture<'static, Result<()>> {
        let this = self.clone();
        Box::pin(async move {
            this.0.lock().await.remove(&key);
            Ok(())
        })
    }
}

struct NoHost;

impl CloudHost for NoHost {
    fn open_url(&self, _: reqwest::Url) -> BoxFuture<'static, Result<()>> {
        Box::pin(async { Ok(()) })
    }

    fn copy_text(&self, _: Zeroizing<String>) -> BoxFuture<'static, Result<()>> {
        Box::pin(async { Ok(()) })
    }

    fn export_recovery(&self, _: Zeroizing<String>) -> BoxFuture<'static, Result<()>> {
        Box::pin(async { Ok(()) })
    }

    fn flush_editor(&self, _: SessionId) -> BoxFuture<'static, Result<()>> {
        Box::pin(async { Ok(()) })
    }
}

pub fn signed_in(runtime: &RuntimeHandle, url: &str, user: &str) -> CloudServices {
    let session = serde_json::json!({
        "access_token": "fixture-token",
        "refresh_token": "fixture-refresh",
        "token_type": "bearer",
        "expires_at": account::now() + 3600,
        "expires_in": 3600,
        "user": {
            "id": user,
            "email": "fixture@example.invalid",
            "is_anonymous": false,
            "aud": "authenticated",
            "role": "authenticated",
            "app_metadata": {},
            "user_metadata": {},
            "created_at": "2026-01-01T00:00:00Z"
        }
    });
    let store = Arc::new(MemoryStore::default());
    futures::executor::block_on(async {
        store
            .write(
                "fixture:session".into(),
                Zeroizing::new(session.to_string()),
            )
            .await?;
        CloudServices::new(
            runtime.clone(),
            CloudConfig {
                supabase: url.parse().unwrap(),
                api: url.parse().unwrap(),
                web: url.parse().unwrap(),
                anon_key: "fixture-anon".into(),
                callback: "anarlog-dev://auth/callback".parse().unwrap(),
                secrets: SecretNames::Sandbox("fixture".into()),
                device_fingerprint: "fixture-device".into(),
                device_name: "Fixture device".into(),
            },
            store,
            Arc::new(NoHost),
        )
        .await
    })
    .unwrap()
}

pub struct SharedResources {
    account: &'static str,
    cloud: CloudServices,
    server: MockServer,
    tokio: tokio::runtime::Runtime,
}

impl SharedResources {
    pub fn serve(app: &Harness, titles: &[&str]) -> Self {
        Self::serve_after(app, titles, Duration::ZERO)
    }

    pub fn serve_after(app: &Harness, titles: &[&str], delay: Duration) -> Self {
        const ACCOUNT: &str = "7f1c2a9e-3b4d-4e5f-8a6b-9c0d1e2f3a4b";
        let rows = titles
            .iter()
            .map(|title| {
                serde_json::json!({
                    "access_kind": "guest",
                    "share_id": format!("share-{title}"),
                    "source_id": title,
                    "resource_title": title,
                    "owner_email": "maya@northwind.example",
                    "payload": { "version": 1, "path": title, "notes": [] },
                })
            })
            .collect::<Vec<_>>();
        let tokio = tokio::runtime::Runtime::new().unwrap();
        let server = tokio.block_on(MockServer::start());
        tokio.block_on(
            Mock::given(path("/rest/v1/rpc/list_shared_resources"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_json(rows)
                        .set_delay(delay),
                )
                .mount(&server),
        );
        Self {
            account: ACCOUNT,
            cloud: signed_in(&app.runtime, &server.uri(), ACCOUNT),
            server,
            tokio,
        }
    }

    pub fn requested(&self) -> bool {
        let requests = self.tokio.block_on(self.server.received_requests());
        !requests.unwrap().is_empty()
    }

    pub fn sign_in(&self, app: &Harness, signed_in: bool) {
        app.app.update(|cx| {
            cx.set_global(SharingCloud(self.cloud.clone()));
            account::set(
                Account {
                    user: signed_in.then(|| User {
                        id: self.account.into(),
                        email: None,
                        created_at: None,
                    }),
                    ..Account::default()
                },
                cx,
            )
        });
    }
}
