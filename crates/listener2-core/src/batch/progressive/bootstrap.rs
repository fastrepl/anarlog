use owhisper_client::{ArgmaxAdapter, OpenAIAdapter, WhisperCppAdapter};
use ractor::{ActorRef, rpc::CallResult};
use tracing::Instrument;

use super::ProgressiveProvider;
use super::actor::{
    BatchMsg, process_provider_stream, report_start_failure, report_stream_start_failure,
};
use super::segmented::{open_segmented_stream, plan_openai_segments};

pub(super) struct ProviderJob {
    pub(super) provider: ProgressiveProvider,
    pub(super) file_path: String,
    pub(super) base_url: String,
    pub(super) api_key: String,
    pub(super) listen_params: owhisper_interface::ListenParams,
    pub(super) response_timeout: std::time::Duration,
}

pub(super) async fn run_provider_task(
    job: ProviderJob,
    myself: ActorRef<BatchMsg>,
    mut shutdown_rx: tokio::sync::oneshot::Receiver<()>,
) {
    let (span, context, start_context) = match job.provider {
        ProgressiveProvider::Argmax => (
            tracing::info_span!("argmax_progressive_batch"),
            "argmax progressive batch",
            "argmax progressive batch task failed to start",
        ),
        ProgressiveProvider::OpenAI => (
            tracing::info_span!("openai_progressive_batch"),
            "openai progressive batch",
            "openai progressive batch failed to start",
        ),
        ProgressiveProvider::WhisperCpp => (
            tracing::info_span!("whispercpp_progressive_batch"),
            "whispercpp progressive batch",
            "whispercpp progressive batch failed to start",
        ),
    };
    let provider = job.provider.label();

    async move {
        let opened = match job.provider {
            ProgressiveProvider::Argmax => {
                tracing::info!("argmax progressive batch task: starting");
                ArgmaxAdapter::transcribe_file_streaming(
                    &job.base_url,
                    &job.api_key,
                    &job.listen_params,
                    &job.file_path,
                    None,
                )
                .await
            }
            ProgressiveProvider::WhisperCpp => {
                WhisperCppAdapter::transcribe_file_streaming(
                    &job.base_url,
                    &job.listen_params,
                    &job.file_path,
                )
                .await
            }
            ProgressiveProvider::OpenAI => {
                let model = job.listen_params.model.as_deref();
                match plan_openai_segments(&job.file_path, provider, model).await {
                    Ok(Some(plan)) => {
                        open_segmented_stream(plan, job.base_url, job.api_key, job.listen_params)
                            .await
                    }
                    Ok(None) => {
                        OpenAIAdapter::transcribe_file_streaming(
                            &job.base_url,
                            &job.api_key,
                            &job.listen_params,
                            &job.file_path,
                        )
                        .await
                    }
                    Err(error) => {
                        let context = "openai progressive batch failed to prepare audio";
                        report_start_failure(&myself, error, context);
                        return;
                    }
                }
            }
        };

        match opened {
            Ok(stream) => {
                let started = myself.call(BatchMsg::Started, None);
                let accepted = tokio::select! {
                    _ = &mut shutdown_rx => false,
                    result = started => matches!(result, Ok(CallResult::Success(()))),
                };
                if accepted {
                    process_provider_stream(
                        stream,
                        myself,
                        shutdown_rx,
                        provider,
                        context,
                        job.response_timeout,
                    )
                    .await;
                }
            }
            Err(err) => report_stream_start_failure(&myself, provider, &err, start_context),
        }
    }
    .instrument(span)
    .await
}
