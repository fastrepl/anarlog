use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use desktop_gpui::{
    device_only::NO_TRANSCRIPTION_MODEL,
    meeting::{
        config::{CloudAccess, ProviderServices},
        upload::provider_transcriber,
    },
};
use desktop_runtime::{CancellationToken, Profile, RuntimeHandle, ServiceError, SessionId};
use serde_json::json;

#[tokio::test]
async fn a_recording_waits_for_an_installed_model_instead_of_using_another_provider() {
    let profile = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: profile.path().join("library.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    runtime
        .submit(|services| async move {
            for (key, value) in [
                ("current_stt_provider", "google_generative_ai"),
                ("current_stt_model", "gemini-transcribe-1"),
            ] {
                services
                    .executor
                    .execute(
                        "INSERT INTO app_settings(id,value_json) VALUES (?,?)".into(),
                        vec![json!(key), json!(json!(value).to_string())],
                    )
                    .await
                    .unwrap();
            }
            Ok(())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    let asked = Arc::new(AtomicUsize::new(0));
    let transcribe = provider_transcriber(ProviderServices {
        runtime: runtime.clone(),
        api_url: "http://127.0.0.1:1".into(),
        cloud: {
            let asked = asked.clone();
            Arc::new(move || {
                asked.fetch_add(1, Ordering::SeqCst);
                Box::pin(async {
                    Ok(CloudAccess {
                        access_token: "fixture".into(),
                        user_id: "fixture".into(),
                        is_paid: true,
                    })
                })
            })
        },
        local: Arc::new(|_| Box::pin(async { Err(ServiceError::Closed) })),
        on_device: Arc::new(|| Box::pin(async { Default::default() })),
        secret: Arc::new(|_, _| Box::pin(async { Ok(Some("fixture-key".into())) })),
        secret_write: Arc::new(|_, _, _| Box::pin(async { Ok(()) })),
        subscription_coordinator: Default::default(),
        antigravity: None,
    });

    anlg_http::restrict_to_this_device();
    let result = transcribe(
        SessionId("00000000-0000-4000-8000-000000000001".into()),
        profile.path().join("audio.mp3"),
        Arc::new(|_| {}),
        Arc::new(|_| {}),
        CancellationToken::new(),
    )
    .await;

    assert_eq!(
        result.err().map(|error| error.to_string()).as_deref(),
        Some(NO_TRANSCRIPTION_MODEL)
    );
    assert_eq!(asked.load(Ordering::SeqCst), 0);
}
