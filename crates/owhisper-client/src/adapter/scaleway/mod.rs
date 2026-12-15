use std::path::Path;

use owhisper_interface::ListenParams;
use owhisper_interface::batch::{Response as BatchResponse, Word};

use crate::adapter::openai_compatible_batch::{OpenAICompatibleBatchConfig, transcribe};
use crate::adapter::{
    BatchFuture, BatchSttAdapter, ClientWithMiddleware, LanguageQuality, LanguageSupport,
    MetaAdapter,
};

/// Scaleway Generative APIs. Its `verbose_json` response carries segment
/// timings and `"words": null`, so each segment's words share its span
/// evenly, as with Meta Muse. Word timestamps are still requested so they
/// apply once Scaleway returns them.
#[derive(Clone, Default)]
pub struct ScalewayAdapter;

impl ScalewayAdapter {
    pub fn language_support_batch(_languages: &[anlg_language::Language]) -> LanguageSupport {
        LanguageSupport::Supported {
            quality: LanguageQuality::NoData,
        }
    }
}

impl BatchSttAdapter for ScalewayAdapter {
    fn provider_name(&self) -> &'static str {
        "scaleway"
    }

    fn is_supported_languages(
        &self,
        languages: &[anlg_language::Language],
        _model: Option<&str>,
    ) -> bool {
        Self::language_support_batch(languages).is_supported()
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
        Box::pin(async move {
            transcribe(
                client,
                api_base,
                api_key,
                params,
                &path,
                OpenAICompatibleBatchConfig {
                    provider: "scaleway",
                    default_api_base: "https://api.scaleway.ai/v1",
                    default_model: "whisper-large-v3",
                    transcription_path: "audio/transcriptions",
                    response_format: Some("verbose_json"),
                    timestamp_field: Some("timestamp_granularities[]"),
                    include_language: true,
                    include_prompt: true,
                },
            )
            .await
            .map(spread_segment_words)
        })
    }
}

/// Splits each whole-segment entry into words so word counts, mic-bleed
/// matching and seeking work per word. Entries that are already single words
/// pass through unchanged.
fn spread_segment_words(mut response: BatchResponse) -> BatchResponse {
    for alternative in response
        .results
        .channels
        .iter_mut()
        .flat_map(|channel| channel.alternatives.iter_mut())
    {
        alternative.words = std::mem::take(&mut alternative.words)
            .into_iter()
            .flat_map(|segment| {
                let spans = MetaAdapter::word_spans(&segment.word, segment.start, segment.end);
                if spans.len() <= 1 {
                    return vec![segment];
                }
                spans
                    .into_iter()
                    .map(|(token, start, end)| Word {
                        word: token.to_string(),
                        punctuated_word: Some(token.to_string()),
                        start,
                        end,
                        confidence: segment.confidence,
                        channel: segment.channel,
                        speaker: segment.speaker,
                    })
                    .collect()
            })
            .collect();
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    async fn spreads_segment_timings_into_words_when_scaleway_returns_none() {
        // Shape of a real `verbose_json` response from api.scaleway.ai.
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/audio/transcriptions"))
            .and(header("authorization", "Bearer test-key"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "usage": { "type": "duration", "seconds": 8 },
                "language": "en",
                "text": " Hello! How is the weather today in Paris? Everything is fine?",
                "segments": [
                    {
                        "id": 0,
                        "start": 0.0,
                        "end": 4.2,
                        "text": " Hello! How is the weather today in Paris?",
                        "no_speech_prob": null
                    },
                    {
                        "id": 1,
                        "start": 4.2,
                        "end": 8.0,
                        "text": " Everything is fine?",
                        "no_speech_prob": null
                    }
                ],
                "words": null
            })))
            .mount(&server)
            .await;
        let params = ListenParams {
            model: Some("whisper-large-v3".to_string()),
            languages: vec![anlg_language::ISO639::En.into()],
            keywords: vec!["Anarlog".to_string(), "Scaleway".to_string()],
            ..Default::default()
        };

        let response = ScalewayAdapter
            .transcribe_file(
                &crate::http_client::create_client(),
                &server.uri(),
                "test-key",
                &params,
                anlg_data::english_1::AUDIO_PATH,
            )
            .await
            .unwrap();

        let requests = server.received_requests().await.unwrap();
        let body = String::from_utf8_lossy(&requests[0].body);
        assert!(body.contains("whisper-large-v3"));
        assert!(body.contains("verbose_json"));
        assert!(body.contains("name=\"timestamp_granularities[]\""));
        assert!(body.contains("name=\"language\""));
        // Scaleway follows the prompt's spelling of the meeting's terms.
        assert!(body.contains("name=\"prompt\"\r\n\r\nAnarlog, Scaleway"));

        let alternative = &response.results.channels[0].alternatives[0];
        assert_eq!(
            alternative.transcript,
            "Hello! How is the weather today in Paris? Everything is fine?"
        );
        let words = &alternative.words;
        assert_eq!(words.len(), 11, "each segment is split into its words");
        assert_eq!(words[0].word, "Hello!");
        assert_eq!(words[0].start, 0.0);
        assert_eq!(words[7].word, "Paris?");
        assert_eq!(words[7].end, 4.2);
        assert_eq!(words[8].word, "Everything");
        assert_eq!(words[8].start, 4.2);
        assert_eq!(words[10].end, 8.0);
        assert!(
            words
                .windows(2)
                .all(|pair| pair[0].end <= pair[1].start + 1e-9)
        );
    }
}
