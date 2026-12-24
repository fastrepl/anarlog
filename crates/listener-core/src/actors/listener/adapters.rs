use std::str::FromStr;
use std::time::{Duration, UNIX_EPOCH};

use bytes::Bytes;
use ractor::{ActorProcessingErr, ActorRef};

use owhisper_client::{
    AdapterKind, AlebexAdapter, AnarlogAdapter, ArgmaxAdapter, AssemblyAIAdapter, CartesiaAdapter,
    DashScopeAdapter, DashScopeStreamingAdapter, DeepgramAdapter, DeepgramFluxAdapter,
    ElevenLabsAdapter, FireworksAdapter, GladiaAdapter, GoogleGenerativeAiAdapter, GradiumAdapter,
    InworldAdapter, MetaAdapter, MistralAdapter, ModulateAdapter, NariAdapter, NvidiaAdapter,
    OpenAIAdapter, RealtimeSttAdapter, SmallestAIAdapter, SonioxAdapter, WisprFlowAdapter,
    XaiAdapter, anlg_ws_client,
};
use owhisper_interface::stream::{Extra, StreamResponse};
use owhisper_interface::{ControlMessage, MixedMessage};

use super::stream::process_stream;
use super::{
    ChannelSender, ListenerArgs, ListenerMsg, actor_error, actor_error_with_degraded,
    actor_error_with_degraded_retry,
};

use crate::{DegradedError, SessionErrorEvent};

fn client_build_error(args: &ListenerArgs, error: owhisper_client::Error) -> ActorProcessingErr {
    let message = error.to_string();
    args.runtime.emit_error(SessionErrorEvent::ConnectionError {
        session_id: args.session_id.clone(),
        error: message.clone(),
    });

    match error {
        owhisper_client::Error::ProviderConfiguration { provider, message } => {
            actor_error_with_degraded(
                format!("listen_provider_configuration_failed: {provider}: {message}"),
                DegradedError::ProviderConfiguration { provider, message },
            )
        }
        _ => actor_error(format!("listen_client_build_failed: {message}")),
    }
}

fn classify_ws_connect_failure(provider: &str, error: &anlg_ws_client::Error) -> DegradedError {
    if error.is_auth_error() {
        return DegradedError::AuthenticationFailed {
            provider: provider.to_string(),
        };
    }

    match error {
        anlg_ws_client::Error::InvalidRequest { message }
        | anlg_ws_client::Error::ConnectFailed {
            message,
            status_code: Some(400 | 402 | 404 | 422),
            ..
        } => DegradedError::ProviderConfiguration {
            provider: provider.to_string(),
            message: message.clone(),
        },
        _ => DegradedError::UpstreamUnavailable {
            message: error.to_string(),
        },
    }
}

fn ws_connect_error(args: &ListenerArgs, error: anlg_ws_client::Error) -> ActorProcessingErr {
    let provider =
        AdapterKind::from_url_and_languages(&args.base_url, &args.languages, Some(&args.model))
            .to_string();
    let message = format!("listen_ws_connect_failed: {error:?}");

    tracing::warn!(
        anarlog.session.id = %args.session_id,
        anarlog.stt.provider.name = %provider,
        error.message = ?error,
        "listen_ws_connect_failed"
    );
    args.runtime.emit_error(SessionErrorEvent::ConnectionError {
        session_id: args.session_id.clone(),
        error: message.clone(),
    });

    let retry_after = error.retry_after_secs().map(Duration::from_secs);
    actor_error_with_degraded_retry(
        message,
        classify_ws_connect_failure(&provider, &error),
        retry_after,
    )
}

pub(super) async fn spawn_rx_task(
    args: ListenerArgs,
    myself: ActorRef<ListenerMsg>,
) -> Result<
    (
        ChannelSender,
        tokio::task::JoinHandle<Vec<StreamResponse>>,
        tokio::sync::oneshot::Sender<()>,
        String,
    ),
    ActorProcessingErr,
> {
    if args.transcription_mode != crate::TranscriptionMode::Live {
        return Err(actor_error(
            "listener_batch_mode: live listener is disabled for batch transcription",
        ));
    }

    if let Some(model) = soniqo_model_for_args(&args)? {
        if !model.is_available_on_current_platform() {
            return Err(actor_error(
                "unsupported_platform: Soniqo realtime transcription requires macOS Apple Silicon",
            ));
        }

        if !model.supports_live() {
            return Err(actor_error(format!(
                "provider_batch_only: {} only supports batch transcription",
                model.as_str()
            )));
        }

        if !model.supports_languages(&args.languages) {
            return Err(actor_error(format!(
                "unsupported_language: {} does not support all requested spoken languages ({})",
                model.as_str(),
                format_languages(&args.languages)
            )));
        }

        let result = spawn_soniqo_rx_task(model, args, myself).await?;
        return Ok((result.0, result.1, result.2, "soniqo".to_string()));
    }

    if let Some(model) = apple_speech_model_for_args(&args)? {
        if !model.is_available_on_current_platform() {
            return Err(actor_error(
                "unsupported_platform: Apple Speech realtime transcription requires macOS 26",
            ));
        }

        let result = spawn_apple_speech_rx_task(args, myself).await?;
        return Ok((result.0, result.1, result.2, "apple-speech".to_string()));
    }

    let adapter_kind =
        AdapterKind::from_url_and_languages(&args.base_url, &args.languages, Some(&args.model));
    let is_dual = matches!(args.mode, crate::actors::ChannelMode::MicAndSpeaker);

    if adapter_kind == AdapterKind::Deepgram && DeepgramFluxAdapter::is_model(&args.model) {
        let result = if is_dual {
            spawn_rx_task_dual_with_adapter::<DeepgramFluxAdapter>(args, myself).await?
        } else {
            spawn_rx_task_single_with_adapter::<DeepgramFluxAdapter>(args, myself).await?
        };
        return Ok((result.0, result.1, result.2, "deepgram".to_string()));
    }

    if adapter_kind == AdapterKind::DashScope && DashScopeStreamingAdapter::is_model(&args.model) {
        let result = if is_dual {
            spawn_rx_task_dual_with_adapter::<DashScopeStreamingAdapter>(args, myself).await?
        } else {
            spawn_rx_task_single_with_adapter::<DashScopeStreamingAdapter>(args, myself).await?
        };
        return Ok((result.0, result.1, result.2, "dashscope".to_string()));
    }

    macro_rules! dispatch_realtime {
        ($ak:expr, $is_dual:expr, $args:expr, $myself:expr,
         { $($var:ident => $adapter:ty),+ $(,)? },
         batch_only: [$($bo:ident),* $(,)?]
        ) => {
            match ($ak, $is_dual) {
                $(
                    (AdapterKind::$var, false) => {
                        spawn_rx_task_single_with_adapter::<$adapter>($args, $myself).await
                    }
                    (AdapterKind::$var, true) => {
                        spawn_rx_task_dual_with_adapter::<$adapter>($args, $myself).await
                    }
                )+
                $(
                    (AdapterKind::$bo, _) => {
                        return Err(actor_error(
                            concat!("provider_batch_only: ", stringify!($bo), " only supports batch transcription")
                        ));
                    }
                )*
            }
        };
    }

    let result = dispatch_realtime!(adapter_kind, is_dual, args, myself, {
        Argmax => ArgmaxAdapter,
        Cartesia => CartesiaAdapter,
        Soniox => SonioxAdapter,
        Fireworks => FireworksAdapter,
        OpenAI => OpenAIAdapter,
        Deepgram => DeepgramAdapter,
        AssemblyAI => AssemblyAIAdapter,
        Gladia => GladiaAdapter,
        ElevenLabs => ElevenLabsAdapter,
        DashScope => DashScopeAdapter,
        Mistral => MistralAdapter,
        ZoomScribe => owhisper_client::ZoomScribeAdapter,
        Meta => MetaAdapter,
        Xai => XaiAdapter,
        Nari => NariAdapter,
        Inworld => InworldAdapter,
        Gradium => GradiumAdapter,
        Modulate => ModulateAdapter,
        Alebex => AlebexAdapter,
        Nvidia => NvidiaAdapter,
        SmallestAI => SmallestAIAdapter,
        WisprFlow => WisprFlowAdapter,
        GoogleGenerativeAi => GoogleGenerativeAiAdapter,
        Anarlog => AnarlogAdapter,
    }, batch_only: [
        AmazonBedrock,
        AquaVoice,
        FishAudio,
        Pyannote,
        Cohere,
        AwsTranscribe,
        AzureSpeech,
        GoogleCloud,
        Groq,
        LiteLlm,
        OpenRouter,
        Aimlapi,
        Scaleway,
        SiliconFlow,
        Zai,
        RevAi,
        Speechmatics,
        Together
    ])?;

    Ok((result.0, result.1, result.2, adapter_kind.to_string()))
}

fn soniqo_model_for_args(
    args: &ListenerArgs,
) -> Result<Option<anlg_transcribe_soniqo::SoniqoModel>, ActorProcessingErr> {
    if let Some(model) =
        anlg_transcribe_soniqo::local_model_from_request(&args.base_url, &args.model)
    {
        return Ok(Some(model));
    }

    if anlg_transcribe_soniqo::is_local_base_url(&args.base_url) {
        return anlg_transcribe_soniqo::SoniqoModel::from_str(&args.model)
            .map(Some)
            .map_err(|e| actor_error(format!("soniqo_model_invalid: {e}")));
    }

    Ok(None)
}

async fn spawn_soniqo_rx_task(
    model: anlg_transcribe_soniqo::SoniqoModel,
    args: ListenerArgs,
    myself: ActorRef<ListenerMsg>,
) -> Result<
    (
        ChannelSender,
        tokio::task::JoinHandle<Vec<StreamResponse>>,
        tokio::sync::oneshot::Sender<()>,
    ),
    ActorProcessingErr,
> {
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    let (session_offset_secs, extra) = build_extra(&args);

    if matches!(args.mode, crate::actors::ChannelMode::MicAndSpeaker) {
        let (tx, rx) =
            tokio::sync::mpsc::channel::<MixedMessage<(Bytes, Bytes), ControlMessage>>(32);
        let outbound = tokio_stream::wrappers::ReceiverStream::new(rx);
        let client = owhisper_client::LocalSoniqoLiveClient::new(model);
        let (listen_stream, handle) = match client.from_realtime_audio_dual(outbound).await {
            Ok(result) => result,
            Err(error) => {
                tracing::error!(
                    anarlog.session.id = %args.session_id,
                    anarlog.stt.provider.name = "soniqo",
                    anarlog.stt.model = %model,
                    error.message = %error,
                    "soniqo_live_start_failed(dual)"
                );
                args.runtime.emit_error(SessionErrorEvent::ConnectionError {
                    session_id: args.session_id.clone(),
                    error: format!("soniqo_live_start_failed: {error}"),
                });
                return Err(actor_error(format!("soniqo_live_start_failed: {error}")));
            }
        };

        let rx_task = tokio::spawn(async move {
            futures_util::pin_mut!(listen_stream);
            process_stream(
                listen_stream,
                handle,
                myself,
                shutdown_rx,
                session_offset_secs,
                extra,
                None,
            )
            .await
        });

        Ok((ChannelSender::Dual(tx), rx_task, shutdown_tx))
    } else {
        let source = if matches!(args.mode, crate::actors::ChannelMode::SpeakerOnly) {
            anlg_transcribe_soniqo::TranscriptSource::System
        } else {
            anlg_transcribe_soniqo::TranscriptSource::Microphone
        };

        let (tx, rx) = tokio::sync::mpsc::channel::<MixedMessage<Bytes, ControlMessage>>(32);
        let outbound = tokio_stream::wrappers::ReceiverStream::new(rx);
        let client = owhisper_client::LocalSoniqoLiveClient::new(model);
        let (listen_stream, handle) =
            match client.from_realtime_audio_single(outbound, source).await {
                Ok(result) => result,
                Err(error) => {
                    tracing::error!(
                        anarlog.session.id = %args.session_id,
                        anarlog.stt.provider.name = "soniqo",
                        anarlog.stt.model = %model,
                        error.message = %error,
                        "soniqo_live_start_failed(single)"
                    );
                    args.runtime.emit_error(SessionErrorEvent::ConnectionError {
                        session_id: args.session_id.clone(),
                        error: format!("soniqo_live_start_failed: {error}"),
                    });
                    return Err(actor_error(format!("soniqo_live_start_failed: {error}")));
                }
            };

        let rx_task = tokio::spawn(async move {
            futures_util::pin_mut!(listen_stream);
            process_stream(
                listen_stream,
                handle,
                myself,
                shutdown_rx,
                session_offset_secs,
                extra,
                None,
            )
            .await
        });

        Ok((ChannelSender::Single(tx), rx_task, shutdown_tx))
    }
}

fn apple_speech_model_for_args(
    args: &ListenerArgs,
) -> Result<Option<anlg_transcribe_speechanalyzer::AppleSpeechModel>, ActorProcessingErr> {
    if let Some(model) =
        anlg_transcribe_speechanalyzer::local_model_from_request(&args.base_url, &args.model)
    {
        return Ok(Some(model));
    }

    if anlg_transcribe_speechanalyzer::is_local_base_url(&args.base_url) {
        return anlg_transcribe_speechanalyzer::AppleSpeechModel::from_str(&args.model)
            .map(Some)
            .map_err(|e| actor_error(format!("apple_speech_model_invalid: {e}")));
    }

    Ok(None)
}

async fn spawn_apple_speech_rx_task(
    args: ListenerArgs,
    myself: ActorRef<ListenerMsg>,
) -> Result<
    (
        ChannelSender,
        tokio::task::JoinHandle<Vec<StreamResponse>>,
        tokio::sync::oneshot::Sender<()>,
    ),
    ActorProcessingErr,
> {
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    let (session_offset_secs, extra) = build_extra(&args);
    let Some(locale) = anlg_transcribe_speechanalyzer::resolve_session_locale(&args.languages)
    else {
        let message = format!(
            "apple_speech_language_not_enabled: add {} in System Settings > General > Language & Region to transcribe it with Apple Speech",
            format_languages(&args.languages)
        );
        tracing::error!(
            anarlog.session.id = %args.session_id,
            error.message = %message,
            "apple_speech_live_start_failed"
        );
        args.runtime.emit_error(SessionErrorEvent::ConnectionError {
            session_id: args.session_id.clone(),
            error: message.clone(),
        });
        return Err(actor_error(message));
    };

    if matches!(args.mode, crate::actors::ChannelMode::MicAndSpeaker) {
        let (tx, rx) =
            tokio::sync::mpsc::channel::<MixedMessage<(Bytes, Bytes), ControlMessage>>(32);
        let outbound = tokio_stream::wrappers::ReceiverStream::new(rx);
        let client = owhisper_client::LocalAppleSpeechLiveClient::new(locale);
        let (listen_stream, handle) = match client.from_realtime_audio_dual(outbound).await {
            Ok(result) => result,
            Err(error) => {
                tracing::error!(
                    anarlog.session.id = %args.session_id,
                    error.message = ?error,
                    "apple_speech_live_start_failed(dual)"
                );
                args.runtime.emit_error(SessionErrorEvent::ConnectionError {
                    session_id: args.session_id.clone(),
                    error: format!("apple_speech_live_start_failed: {error}"),
                });
                return Err(actor_error(format!(
                    "apple_speech_live_start_failed: {error}"
                )));
            }
        };

        let rx_task = tokio::spawn(async move {
            futures_util::pin_mut!(listen_stream);
            process_stream(
                listen_stream,
                handle,
                myself,
                shutdown_rx,
                session_offset_secs,
                extra,
                None,
            )
            .await
        });

        Ok((ChannelSender::Dual(tx), rx_task, shutdown_tx))
    } else {
        let source = if matches!(args.mode, crate::actors::ChannelMode::SpeakerOnly) {
            anlg_transcribe_speechanalyzer::TranscriptSource::System
        } else {
            anlg_transcribe_speechanalyzer::TranscriptSource::Microphone
        };

        let (tx, rx) = tokio::sync::mpsc::channel::<MixedMessage<Bytes, ControlMessage>>(32);
        let outbound = tokio_stream::wrappers::ReceiverStream::new(rx);
        let client = owhisper_client::LocalAppleSpeechLiveClient::new(locale);
        let (listen_stream, handle) =
            match client.from_realtime_audio_single(outbound, source).await {
                Ok(result) => result,
                Err(error) => {
                    tracing::error!(
                        anarlog.session.id = %args.session_id,
                        error.message = ?error,
                        "apple_speech_live_start_failed(single)"
                    );
                    args.runtime.emit_error(SessionErrorEvent::ConnectionError {
                        session_id: args.session_id.clone(),
                        error: format!("apple_speech_live_start_failed: {error}"),
                    });
                    return Err(actor_error(format!(
                        "apple_speech_live_start_failed: {error}"
                    )));
                }
            };

        let rx_task = tokio::spawn(async move {
            futures_util::pin_mut!(listen_stream);
            process_stream(
                listen_stream,
                handle,
                myself,
                shutdown_rx,
                session_offset_secs,
                extra,
                None,
            )
            .await
        });

        Ok((ChannelSender::Single(tx), rx_task, shutdown_tx))
    }
}

fn build_listen_params(args: &ListenerArgs) -> owhisper_interface::ListenParams {
    let redemption_time_ms = if args.onboarding { "60" } else { "400" };
    let custom_query = std::collections::HashMap::from([(
        "redemption_time_ms".to_string(),
        redemption_time_ms.to_string(),
    )]);
    let num_speakers = expected_speakers(args);

    owhisper_interface::ListenParams {
        model: Some(args.model.clone()),
        languages: args.languages.clone(),
        sample_rate: super::super::SAMPLE_RATE,
        keywords: args.keywords.clone(),
        num_speakers,
        max_speakers: num_speakers,
        mic_num_speakers: args.mic_isolated.then_some(1),
        custom_query: Some(custom_query),
        ..Default::default()
    }
}

fn expected_speakers(args: &ListenerArgs) -> Option<u32> {
    crate::expected_speakers_per_channel(&args.participant_human_ids, args.self_human_id.as_deref())
}

fn format_languages(languages: &[anlg_language::Language]) -> String {
    if languages.is_empty() {
        return "none".to_string();
    }

    languages
        .iter()
        .map(anlg_language::Language::bcp47_code)
        .collect::<Vec<_>>()
        .join(", ")
}

fn build_extra(args: &ListenerArgs) -> (f64, Extra) {
    let session_offset_secs = args
        .stream_offset_secs
        .unwrap_or_else(|| args.session_started_at.elapsed().as_secs_f64());
    let started_unix_millis = args
        .session_started_at_unix
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::from_secs(0))
        .as_millis()
        .min(u64::MAX as u128) as u64;

    let extra = Extra {
        started_unix_millis,
    };

    (session_offset_secs, extra)
}

fn desktop_connect_policy() -> anlg_ws_client::client::WebSocketConnectPolicy {
    anlg_ws_client::client::WebSocketConnectPolicy {
        connect_timeout: Duration::from_secs(4),
        max_attempts: 1,
        retry_delay: Duration::from_secs(1),
    }
}

async fn spawn_rx_task_single_with_adapter<A: RealtimeSttAdapter>(
    args: ListenerArgs,
    myself: ActorRef<ListenerMsg>,
) -> Result<
    (
        ChannelSender,
        tokio::task::JoinHandle<Vec<StreamResponse>>,
        tokio::sync::oneshot::Sender<()>,
    ),
    ActorProcessingErr,
> {
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    let (session_offset_secs, extra) = build_extra(&args);

    let (tx, rx) = tokio::sync::mpsc::channel::<MixedMessage<Bytes, ControlMessage>>(32);

    let client = owhisper_client::ListenClient::builder()
        .adapter::<A>()
        .api_base(args.base_url.clone())
        .api_key(args.api_key.clone())
        .params(build_listen_params(&args))
        .connect_policy(desktop_connect_policy())
        .request_headers(anlg_host::usage_data_headers)
        .build_single()
        .await
        .map_err(|error| client_build_error(&args, error))?;

    let outbound = tokio_stream::wrappers::ReceiverStream::new(rx);

    let (listen_stream, handle) = client
        .from_realtime_audio(outbound)
        .await
        .map_err(|error| ws_connect_error(&args, error))?;

    let rx_task = tokio::spawn(async move {
        futures_util::pin_mut!(listen_stream);
        process_stream(
            listen_stream,
            handle,
            myself,
            shutdown_rx,
            session_offset_secs,
            extra,
            Some(super::LISTEN_STREAM_TIMEOUT),
        )
        .await
    });

    Ok((ChannelSender::Single(tx), rx_task, shutdown_tx))
}

async fn spawn_rx_task_dual_with_adapter<A: RealtimeSttAdapter>(
    args: ListenerArgs,
    myself: ActorRef<ListenerMsg>,
) -> Result<
    (
        ChannelSender,
        tokio::task::JoinHandle<Vec<StreamResponse>>,
        tokio::sync::oneshot::Sender<()>,
    ),
    ActorProcessingErr,
> {
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    let (session_offset_secs, extra) = build_extra(&args);

    let (tx, rx) = tokio::sync::mpsc::channel::<MixedMessage<(Bytes, Bytes), ControlMessage>>(32);

    let client = owhisper_client::ListenClient::builder()
        .adapter::<A>()
        .api_base(args.base_url.clone())
        .api_key(args.api_key.clone())
        .params(build_listen_params(&args))
        .connect_policy(desktop_connect_policy())
        .request_headers(anlg_host::usage_data_headers)
        .build_dual()
        .await
        .map_err(|error| client_build_error(&args, error))?;

    let outbound = tokio_stream::wrappers::ReceiverStream::new(rx);

    let (listen_stream, handle) = client
        .from_realtime_audio(outbound)
        .await
        .map_err(|error| ws_connect_error(&args, error))?;

    let rx_task = tokio::spawn(async move {
        futures_util::pin_mut!(listen_stream);
        process_stream(
            listen_stream,
            handle,
            myself,
            shutdown_rx,
            session_offset_secs,
            extra,
            Some(super::LISTEN_STREAM_TIMEOUT),
        )
        .await
    });

    Ok((ChannelSender::Dual(tx), rx_task, shutdown_tx))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::{Instant, SystemTime};

    use super::*;

    struct NoopRuntime;

    impl anlg_storage::StorageRuntime for NoopRuntime {
        fn global_base(&self) -> Result<std::path::PathBuf, anlg_storage::Error> {
            Ok(std::path::PathBuf::from("/tmp"))
        }

        fn vault_base(&self) -> Result<std::path::PathBuf, anlg_storage::Error> {
            Ok(std::path::PathBuf::from("/tmp"))
        }
    }

    impl crate::ListenerRuntime for NoopRuntime {
        fn emit_lifecycle(&self, _event: crate::SessionLifecycleEvent) {}

        fn emit_progress(&self, _event: crate::SessionProgressEvent) {}

        fn emit_data(&self, _event: crate::SessionDataEvent) {}

        fn emit_error(&self, _event: crate::SessionErrorEvent) {}
    }

    fn listener_args(base_url: &str, model: &str) -> ListenerArgs {
        ListenerArgs {
            runtime: Arc::new(NoopRuntime),
            languages: vec![anlg_language::ISO639::En.into()],
            onboarding: false,
            model: model.to_string(),
            base_url: base_url.to_string(),
            api_key: String::new(),
            keywords: vec![],
            transcription_mode: crate::TranscriptionMode::Live,
            mode: crate::actors::ChannelMode::MicOnly,
            session_started_at: Instant::now(),
            session_started_at_unix: SystemTime::now(),
            stream_offset_secs: None,
            session_id: "session".to_string(),
            participant_human_ids: vec![],
            self_human_id: None,
            speaker_assignments: vec![],
            live_transcript: Default::default(),
            mic_isolated: false,
        }
    }

    #[test]
    fn listen_params_leave_speaker_counts_open() {
        for (label, base_url, model, participants, self_human_id) in [
            (
                "assemblyai repeated attendance",
                "https://api.assemblyai.com",
                "u3-rt-pro",
                vec!["remote-a", "self", "remote-b", "remote-a"],
                Some("self"),
            ),
            (
                "assemblyai no remote participants",
                "https://api.assemblyai.com",
                "u3-rt-pro",
                vec![],
                Some("self"),
            ),
            (
                "assemblyai self only",
                "https://api.assemblyai.com",
                "u3-rt-pro",
                vec!["self"],
                Some("self"),
            ),
            (
                "assemblyai one remote",
                "https://api.assemblyai.com",
                "u3-rt-pro",
                vec!["remote"],
                Some("self"),
            ),
            (
                "deepgram",
                "https://api.deepgram.com/v1",
                "nova-3",
                vec!["remote"],
                Some("self"),
            ),
            (
                "anarlog proxy",
                "https://api.anarlog.so/stt",
                "cloud",
                vec!["self", "remote-a", "remote-b"],
                Some("self"),
            ),
        ] {
            let mut args = listener_args(base_url, model);
            args.participant_human_ids = participants.iter().map(|id| id.to_string()).collect();
            args.self_human_id = self_human_id.map(|id| id.to_string());

            assert_eq!(expected_speakers(&args), None, "case: {label}");

            let params = build_listen_params(&args);
            let custom_query = params.custom_query.expect("custom query");

            assert_eq!(params.num_speakers, None, "case: {label}");
            assert_eq!(params.max_speakers, None, "case: {label}");
            assert!(
                !custom_query.contains_key("speaker_labels"),
                "case: {label}"
            );
            assert!(!custom_query.contains_key("max_speakers"), "case: {label}");
        }
    }

    #[test]
    fn listen_params_count_only_isolated_mic_as_single_speaker() {
        let mut args = listener_args("https://api.soniox.com", "stt-rt-v4");
        args.mic_isolated = true;

        let params = build_listen_params(&args);
        assert_eq!(params.mic_num_speakers, Some(1));
        assert_eq!(params.num_speakers, None);

        let args = listener_args("https://api.soniox.com", "stt-rt-v4");
        let params = build_listen_params(&args);
        assert_eq!(params.mic_num_speakers, None);
    }

    #[test]
    fn build_extra_prefers_explicit_stream_offset() {
        let mut args = listener_args("https://api.deepgram.com", "nova-3");
        args.stream_offset_secs = Some(12.5);

        let (offset_secs, _) = build_extra(&args);

        assert_eq!(offset_secs, 12.5);
    }

    #[test]
    fn websocket_connect_failures_are_classified() {
        let error = anlg_ws_client::Error::ConnectFailed {
            attempt: 1,
            max_attempts: 3,
            message: "HTTP 401 Unauthorized".to_string(),
            is_auth: true,
            status_code: Some(401),
            retryable: false,
            retry_after_secs: None,
        };
        assert!(matches!(
            classify_ws_connect_failure("deepgram", &error),
            DegradedError::AuthenticationFailed { provider } if provider == "deepgram"
        ));

        let error = anlg_ws_client::Error::ConnectFailed {
            attempt: 1,
            max_attempts: 3,
            message: "HTTP 400 Bad Request".to_string(),
            is_auth: false,
            status_code: Some(400),
            retryable: false,
            retry_after_secs: None,
        };
        assert!(matches!(
            classify_ws_connect_failure("deepgram", &error),
            DegradedError::ProviderConfiguration { provider, message }
                if provider == "deepgram" && message == "HTTP 400 Bad Request"
        ));

        let error = anlg_ws_client::Error::ConnectRetriesExhausted {
            attempts: 3,
            last_error: "HTTP 503 Service Unavailable".to_string(),
            status_code: Some(503),
            retry_after_secs: None,
        };
        assert!(matches!(
            classify_ws_connect_failure("deepgram", &error),
            DegradedError::UpstreamUnavailable { .. }
        ));
    }

    #[test]
    fn websocket_retry_after_reaches_the_session_supervisor() {
        let error = anlg_ws_client::Error::ConnectFailed {
            attempt: 1,
            max_attempts: 1,
            message: "HTTP 503 Service Unavailable".to_string(),
            is_auth: false,
            status_code: Some(503),
            retryable: true,
            retry_after_secs: Some(7),
        };

        let error = ws_connect_error(&listener_args("https://api.anarlog.so/stt", "cloud"), error);
        let error = error
            .downcast_ref::<super::super::ListenerInitError>()
            .expect("listener init error");

        assert_eq!(error.retry_after, Some(Duration::from_secs(7)));
    }

    #[test]
    fn soniqo_model_for_args_matches_only_soniqo_models_on_loopback() {
        let args = listener_args("http://localhost:50060/v1", "soniqo-parakeet-streaming");
        assert_eq!(
            soniqo_model_for_args(&args).unwrap(),
            Some(anlg_transcribe_soniqo::SoniqoModel::ParakeetStreaming)
        );

        let args = listener_args("http://localhost:50060/v1", "whisper-small");
        assert_eq!(soniqo_model_for_args(&args).unwrap(), None);
    }

    struct IgnoredListener;

    #[ractor::async_trait]
    impl ractor::Actor for IgnoredListener {
        type Msg = ListenerMsg;
        type State = ();
        type Arguments = ();

        async fn pre_start(
            &self,
            _myself: ActorRef<ListenerMsg>,
            _args: (),
        ) -> Result<(), ActorProcessingErr> {
            Ok(())
        }
    }

    #[tokio::test]
    #[allow(
        clippy::result_large_err,
        reason = "Tungstenite requires an unboxed HTTP response in handshake callbacks"
    )]
    async fn hosted_live_stt_handshake_omits_device_fingerprint() {
        use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};

        let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = socket.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = socket.accept().await.unwrap();
            let mut headers = None;
            let ws = tokio_tungstenite::accept_hdr_async(
                stream,
                |request: &Request, response: Response| {
                    headers = Some(request.headers().clone());
                    Ok(response)
                },
            )
            .await
            .unwrap();
            (headers.unwrap(), ws)
        });
        let (listener, listener_task) = ractor::Actor::spawn(None, IgnoredListener, ())
            .await
            .unwrap();
        let mut args = listener_args(&format!("http://{address}/stt"), "cloud");
        args.api_key = "hosted-token".into();

        let (_sender, rx_task, _shutdown, _) = spawn_rx_task(args, listener.clone()).await.unwrap();
        let (headers, _ws) = server.await.unwrap();

        assert_eq!(headers["authorization"], "Bearer hosted-token");
        assert!(!headers.contains_key("x-device-fingerprint"));
        rx_task.abort();
        listener.stop(None);
        listener_task.await.unwrap();
    }
}
