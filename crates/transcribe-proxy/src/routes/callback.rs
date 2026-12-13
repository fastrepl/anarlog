use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
};
use owhisper_client::{CallbackResult, CallbackSttAdapter};
use serde::Deserialize;

use super::{AppState, RouteError, parse_async_provider};
use crate::supabase::{
    JobUpdate, PipelineStatus, SupabaseClient, TranscriptionJob, user_owns_object_path,
};

#[derive(Deserialize)]
pub(crate) struct CallbackQuery {
    secret: Option<String>,
}

pub async fn handler(
    State(state): State<AppState>,
    supabase: SupabaseClient,
    Path((provider, id)): Path<(String, String)>,
    Query(query): Query<CallbackQuery>,
    body: axum::body::Bytes,
) -> Result<StatusCode, RouteError> {
    let expected_secret = state
        .config
        .callback
        .secret
        .as_deref()
        .ok_or(RouteError::MissingConfig("callback_secret not configured"))?;

    if !query
        .secret
        .as_deref()
        .is_some_and(|secret| constant_time_eq(secret.as_bytes(), expected_secret.as_bytes()))
    {
        return Err(RouteError::Unauthorized("invalid callback secret"));
    }

    let payload: serde_json::Value = serde_json::from_slice(&body).map_err(|_| {
        tracing::warn!(error.type = "invalid_callback_payload", "invalid callback payload");
        RouteError::BadRequest("invalid JSON payload".into())
    })?;

    let owhisper_provider = parse_async_provider(&provider)?;

    let job = supabase
        .get_job(&id)
        .await
        .map_err(|_| RouteError::Internal("failed to fetch job".into()))?
        .filter(|job| job.provider == provider)
        .ok_or(RouteError::NotFound("job not found"))?;
    let Some(expected_request_id) = job.provider_request_id.as_deref() else {
        return Err(RouteError::Internal("job submission not recorded".into()));
    };
    if provider_request_id(owhisper_provider, &payload) != Some(expected_request_id) {
        tracing::warn!(
            error.type = "callback_job_mismatch",
            "callback does not match the job's provider request"
        );
        return Err(RouteError::NotFound("job not found"));
    }
    if job.status != PipelineStatus::Processing {
        cleanup_audio(&supabase, &job).await;
        return Ok(StatusCode::OK);
    }

    let api_key = state
        .config
        .api_keys
        .get(&owhisper_provider)
        .cloned()
        .ok_or(RouteError::MissingConfig(
            "api_key not configured for provider",
        ))?;

    let outcome = match owhisper_provider {
        owhisper_client::Provider::Soniox => {
            owhisper_client::SonioxAdapter
                .process_callback(&state.client, &api_key, payload)
                .await
        }
        owhisper_client::Provider::Deepgram => {
            owhisper_client::DeepgramAdapter
                .process_callback(&state.client, &api_key, payload)
                .await
        }
        _ => unreachable!(),
    }
    .map_err(|e| {
        tracing::error!(
            anarlog.stt.provider.name = %provider,
            error.type = "callback_processing_failed",
            "callback processing failed"
        );
        let _ = e;
        RouteError::Internal("callback processing failed".into())
    })?;

    let update = match &outcome {
        CallbackResult::Done(raw_result) => JobUpdate {
            status: PipelineStatus::Done,
            provider_request_id: None,
            raw_result: Some(raw_result.clone()),
            error: None,
        },
        CallbackResult::ProviderError(message) => JobUpdate {
            status: PipelineStatus::Error,
            provider_request_id: None,
            raw_result: None,
            error: Some(if anlg_user_error::is_user_error_text(message) {
                "provider account action required".to_string()
            } else {
                "provider callback failed".to_string()
            }),
        },
    };

    supabase
        .update_job(&id, &update)
        .await
        .map_err(|_| RouteError::Internal("failed to update job".into()))?;

    cleanup_audio(&supabase, &job).await;

    Ok(StatusCode::OK)
}

fn provider_request_id(
    provider: owhisper_client::Provider,
    payload: &serde_json::Value,
) -> Option<&str> {
    match provider {
        owhisper_client::Provider::Soniox => payload.get("id"),
        owhisper_client::Provider::Deepgram => payload.pointer("/metadata/request_id"),
        _ => None,
    }
    .and_then(serde_json::Value::as_str)
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

async fn cleanup_audio(supabase: &SupabaseClient, job: &TranscriptionJob) {
    if !user_owns_object_path(&job.user_id, &job.file_id) {
        tracing::error!(
            error.type = "job_audio_owner_mismatch",
            "refusing to delete audio for an invalid job path"
        );
        return;
    }

    if let Err(e) = supabase
        .storage()
        .delete_file("audio-files", &job.file_id)
        .await
    {
        tracing::warn!(
            error.type = "audio_cleanup_failed",
            "failed to delete audio file"
        );
        let _ = e;
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    use axum::{
        Router,
        body::Body,
        http::{Request, StatusCode},
        routing::get,
    };
    use tower::ServiceExt;

    use crate::config::SttProxyConfig;
    use crate::env::Env;

    #[tokio::test]
    async fn callbacks_for_a_different_provider_request_are_rejected() {
        let job_writes = Arc::new(AtomicUsize::new(0));
        let supabase = Router::new().route(
            "/rest/v1/transcription_jobs",
            get(|| async {
                axum::Json(serde_json::json!([{
                    "id": "job-1",
                    "user_id": "user-1",
                    "file_id": "user-1/audio.wav",
                    "provider": "soniox",
                    "status": "processing",
                    "provider_request_id": "transcription-1"
                }]))
            })
            .patch({
                let job_writes = job_writes.clone();
                move || async move {
                    job_writes.fetch_add(1, Ordering::SeqCst);
                    StatusCode::NO_CONTENT
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let supabase_url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(axum::serve(listener, supabase).into_future());

        let mut env = Env::default();
        env.stt.soniox_api_key = Some("soniox-key".to_string());
        env.callback.callback_secret = Some("callback-secret".to_string());
        let config = SttProxyConfig::new(
            &env,
            &anlg_api_env::SupabaseEnv {
                supabase_url,
                supabase_anon_key: String::new(),
                supabase_service_role_key: "service-role".to_string(),
            },
        );

        let response = crate::routes::callback_router(config)
            .oneshot(
                Request::post("/callback/soniox/job-1?secret=callback-secret")
                    .body(Body::from(
                        r#"{"id":"../transcriptions?limit=1000#","status":"completed"}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert_eq!(job_writes.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn redelivered_callbacks_for_a_finished_job_only_clean_up() {
        let job_writes = Arc::new(AtomicUsize::new(0));
        let audio_deletes = Arc::new(AtomicUsize::new(0));
        let supabase = Router::new()
            .route(
                "/rest/v1/transcription_jobs",
                get(|| async {
                    axum::Json(serde_json::json!([{
                        "id": "job-1",
                        "user_id": "user-1",
                        "file_id": "user-1/audio.wav",
                        "provider": "soniox",
                        "status": "done",
                        "provider_request_id": "transcription-1"
                    }]))
                })
                .patch({
                    let job_writes = job_writes.clone();
                    move || async move {
                        job_writes.fetch_add(1, Ordering::SeqCst);
                        StatusCode::NO_CONTENT
                    }
                }),
            )
            .fallback({
                let audio_deletes = audio_deletes.clone();
                move |request: Request<Body>| async move {
                    if request.method() == axum::http::Method::DELETE
                        && request
                            .uri()
                            .path()
                            .ends_with("/audio-files/user-1/audio.wav")
                    {
                        audio_deletes.fetch_add(1, Ordering::SeqCst);
                    }
                    StatusCode::OK
                }
            });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let supabase_url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(axum::serve(listener, supabase).into_future());

        let mut env = Env::default();
        env.stt.soniox_api_key = Some("soniox-key".to_string());
        env.callback.callback_secret = Some("callback-secret".to_string());
        let config = SttProxyConfig::new(
            &env,
            &anlg_api_env::SupabaseEnv {
                supabase_url,
                supabase_anon_key: String::new(),
                supabase_service_role_key: "service-role".to_string(),
            },
        );

        let response = crate::routes::callback_router(config)
            .oneshot(
                Request::post("/callback/soniox/job-1?secret=callback-secret")
                    .body(Body::from(
                        r#"{"id":"transcription-1","status":"completed"}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(job_writes.load(Ordering::SeqCst), 0);
        assert_eq!(audio_deletes.load(Ordering::SeqCst), 1);
    }
}
