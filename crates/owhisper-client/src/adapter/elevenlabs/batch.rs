use std::path::Path;

use owhisper_interface::ListenParams;
use owhisper_interface::batch::{
    Alternatives as BatchAlternatives, Channel as BatchChannel, Response as BatchResponse,
    Results as BatchResults, Word as BatchWord,
};
use serde::Deserialize;

use super::{ElevenLabsAdapter, ElevenLabsWord};
use crate::adapter::parsing::parse_speaker_id;
use crate::adapter::{BatchFuture, BatchSttAdapter, ClientWithMiddleware, MIXED_CAPTURE_CHANNEL};
use crate::error::Error;

impl BatchSttAdapter for ElevenLabsAdapter {
    fn provider_name(&self) -> &'static str {
        "elevenlabs"
    }

    fn is_supported_languages(
        &self,
        languages: &[anlg_language::Language],
        _model: Option<&str>,
    ) -> bool {
        ElevenLabsAdapter::is_supported_languages_batch(languages)
    }

    fn transcribe_file<'a, P: AsRef<Path> + Send + 'a>(
        &'a self,
        client: &'a ClientWithMiddleware,
        api_base: &'a str,
        api_key: &'a str,
        params: &'a ListenParams,
        file_path: P,
    ) -> BatchFuture<'a> {
        let path = file_path.as_ref().to_path_buf();
        Box::pin(
            async move { Self::do_transcribe_file(client, api_base, api_key, params, &path).await },
        )
    }
}

#[derive(Debug, Deserialize)]
struct TranscriptResponse {
    #[serde(default)]
    language_code: Option<String>,
    #[serde(default)]
    text: String,
    #[serde(default)]
    words: Vec<ElevenLabsWord>,
}

impl ElevenLabsAdapter {
    async fn do_transcribe_file(
        client: &ClientWithMiddleware,
        api_base: &str,
        api_key: &str,
        params: &ListenParams,
        file_path: &Path,
    ) -> Result<BatchResponse, Error> {
        let file_name = file_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("audio.wav")
            .to_string();

        let part = reqwest::multipart::Part::file(file_path)
            .await
            .map_err(|e| {
                Error::AudioProcessing(format!(
                    "failed to open file {}: {}",
                    file_path.display(),
                    e
                ))
            })?
            .file_name(file_name);

        let model = Self::resolve_batch_model(params.model.as_deref());

        let mut form = reqwest::multipart::Form::new()
            .part("file", part)
            .text("model_id", model.to_string())
            .text("diarize", "true")
            .text("timestamps_granularity", "word");

        if let Some(num_speakers) = Self::num_speakers_hint(params) {
            form = form.text("num_speakers", num_speakers.to_string());
        }

        if let Some(lang) = params.languages.first() {
            form = form.text("language_code", lang.iso639().code().to_string());
        }

        let url = Self::batch_api_url(api_base);
        tracing::info!("uploading_file_to_elevenlabs");

        let response = client
            .post(&url)
            .header("xi-api-key", api_key)
            .multipart(form)
            .send()
            .await?;

        let status = response.status();
        if !status.is_success() {
            let body = crate::adapter::http::error_body(response).await;
            return Err(Error::UnexpectedStatus { status, body });
        }

        let transcript: TranscriptResponse = response.json().await?;
        tracing::info!("transcript fetched successfully from ElevenLabs");

        Ok(Self::convert_to_batch_response(transcript))
    }

    fn num_speakers_hint(params: &ListenParams) -> Option<u32> {
        params.num_speakers.or(params.max_speakers)
    }

    fn resolve_batch_model(model: Option<&str>) -> &str {
        let default = crate::providers::Provider::ElevenLabs.default_batch_model();
        match model {
            Some(m) if crate::providers::is_meta_model(m) => default,
            Some("scribe_v2" | "scribe_v2_realtime") => "scribe_v2",
            Some("scribe_v3" | "scribe_v3_live") => "scribe_v3",
            Some(m) => m,
            None => default,
        }
    }

    fn convert_to_batch_response(response: TranscriptResponse) -> BatchResponse {
        let words: Vec<BatchWord> = response
            .words
            .iter()
            .filter(|w| {
                w.word_type.as_deref().is_none_or(|t| t == "word") && !w.text.trim().is_empty()
            })
            .map(|w| {
                let speaker = w.speaker_id.as_deref().and_then(parse_speaker_id);
                BatchWord {
                    word: w.text.clone(),
                    start: w.start.unwrap_or(0.0),
                    end: w.end.unwrap_or(0.0),
                    confidence: 1.0,
                    channel: MIXED_CAPTURE_CHANNEL,
                    speaker,
                    punctuated_word: Some(w.text.clone()),
                }
            })
            .collect();

        let alternatives = BatchAlternatives {
            transcript: response.text,
            confidence: 1.0,
            words,
        };

        let channel = BatchChannel {
            alternatives: vec![alternatives],
        };

        BatchResponse {
            metadata: serde_json::json!({
                "language_code": response.language_code,
            }),
            results: BatchResults {
                channels: vec![channel],
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn num_speakers_hint_prefers_exact_count_then_max() {
        let exact = ListenParams {
            num_speakers: Some(3),
            max_speakers: Some(5),
            ..Default::default()
        };
        let ranged = ListenParams {
            max_speakers: Some(5),
            ..Default::default()
        };

        assert_eq!(ElevenLabsAdapter::num_speakers_hint(&exact), Some(3));
        assert_eq!(ElevenLabsAdapter::num_speakers_hint(&ranged), Some(5));
        assert_eq!(
            ElevenLabsAdapter::num_speakers_hint(&ListenParams::default()),
            None
        );
    }

    #[test]
    fn batch_realtime_model_alias_uses_batch_model() {
        for (input, expected) in [
            (None, "scribe_v3"),
            (Some("cloud"), "scribe_v3"),
            (Some("scribe_v2"), "scribe_v2"),
            (Some("scribe_v2_realtime"), "scribe_v2"),
            (Some("scribe_v3"), "scribe_v3"),
            (Some("scribe_v3_live"), "scribe_v3"),
        ] {
            assert_eq!(
                ElevenLabsAdapter::resolve_batch_model(input),
                expected,
                "model: {input:?}"
            );
        }
    }

    #[test]
    fn speaker_labeled_words_use_mixed_capture_channel() {
        let response = TranscriptResponse {
            language_code: Some("en".to_string()),
            text: "hello there".to_string(),
            words: vec![
                ElevenLabsWord {
                    text: "hello".to_string(),
                    start: Some(0.0),
                    end: Some(0.5),
                    word_type: Some("word".to_string()),
                    speaker_id: Some("speaker_0".to_string()),
                },
                ElevenLabsWord {
                    text: "there".to_string(),
                    start: Some(0.5),
                    end: Some(1.0),
                    word_type: Some("word".to_string()),
                    speaker_id: Some("speaker_1".to_string()),
                },
            ],
        };

        let batch = ElevenLabsAdapter::convert_to_batch_response(response);
        let words = &batch.results.channels[0].alternatives[0].words;

        assert_eq!(words[0].channel, MIXED_CAPTURE_CHANNEL);
        assert_eq!(words[0].speaker, Some(0));
        assert_eq!(words[1].channel, MIXED_CAPTURE_CHANNEL);
        assert_eq!(words[1].speaker, Some(1));
    }
}
