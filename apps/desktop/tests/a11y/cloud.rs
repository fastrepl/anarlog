use std::{collections::HashMap, sync::Arc};

use desktop_gpui::product::{
    account,
    cloud::{CloudConfig, CloudHost, CloudServices, SecretNames, auth::SecureStore},
};
use desktop_runtime::{Result, RuntimeHandle, SessionId};
use futures::{future::BoxFuture, lock::Mutex};
use zeroize::Zeroizing;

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
