use std::path::{Path, PathBuf};

use owhisper_interface::ListenParams;
use owhisper_interface::batch::{Alternatives, Channel, Response as BatchResponse, Results, Word};
use reqwest::multipart::Form;

use crate::adapter::http::{ensure_success, streaming_file_part};
use crate::adapter::{
    BatchFuture, BatchSttAdapter, ClientWithMiddleware, MIXED_CAPTURE_CHANNEL,
    append_path_if_missing,
};
use crate::error::Error;

use super::{DEFAULT_MODEL, FishAudioAdapter};

const DEFAULT_API_BASE: &str = "https://api.fish.audio/v1";
const MAX_KEYTERMS: usize = 128;

impl BatchSttAdapter for FishAudioAdapter {
    fn provider_name(&self) -> &'static str {
        "fishaudio"
    }

    fn is_supported_languages(
        &self,
        languages: &[anlg_language::Language],
        _model: Option<&str>,
    ) -> bool {
        FishAudioAdapter::is_supported_languages_batch(languages)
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
        Box::pin(do_transcribe_file(client, api_base, api_key, params, path))
    }
}

async fn do_transcribe_file(
    client: &ClientWithMiddleware,
    api_base: &str,
    api_key: &str,
    params: &ListenParams,
    file_path: PathBuf,
) -> Result<BatchResponse, Error> {
    let model = FishAudioAdapter::resolve_model(params.model.as_deref());
    let mut form = Form::new()
        .part("audio", streaming_file_part(&file_path).await?)
        .text("ignore_timestamps", "false")
        .text("tag_audio_events", "false");

    if let [language] = params.languages.as_slice() {
        form = form.text("language", language.iso639_code().to_string());
    }
    for (name, count) in speaker_hints(params) {
        form = form.text(name, count.to_string());
    }
    if model == DEFAULT_MODEL {
        for term in keyterms(&params.keywords) {
            form = form.text("keyterms", term);
        }
    }

    let response = client
        .post(transcription_url(api_base)?.to_string())
        .bearer_auth(api_key)
        .header("model", model)
        .multipart(form)
        .send()
        .await?;
    let response: FishAudioResponse = ensure_success(response).await?.json().await?;

    Ok(build_batch_response(response))
}

/// Fish rejects `num_speakers` combined with a range and a range whose minimum
/// exceeds its maximum.
fn speaker_hints(params: &ListenParams) -> Vec<(&'static str, u32)> {
    if let Some(count) = params.num_speakers.filter(|&count| count > 0) {
        return vec![("num_speakers", count)];
    }
    let min = params.min_speakers.filter(|&count| count > 0);
    let max = params.max_speakers.filter(|&count| count > 0);
    if min.zip(max).is_some_and(|(min, max)| min > max) {
        return Vec::new();
    }
    [("min_speakers", min), ("max_speakers", max)]
        .into_iter()
        .filter_map(|(name, count)| Some((name, count?)))
        .collect()
}

/// One refused key term fails the whole request, so terms outside Fish's
/// documented rules are dropped instead of sent.
fn keyterms(keywords: &[String]) -> Vec<String> {
    const RESERVED_PREFIXES: [&str; 6] = [
        "style:",
        "format:",
        "verbatim:",
        "tags:",
        "language hint:",
        "glossary:",
    ];
    const FORBIDDEN_CHARS: &str = ",\\<>[]{}\u{200B}\u{2060}\u{FEFF}";

    let mut seen = std::collections::HashSet::new();
    keywords
        .iter()
        .map(|keyword| keyword.split_whitespace().collect::<Vec<_>>())
        .filter(|words| !words.is_empty() && words.len() <= 8)
        .map(|words| words.join(" "))
        .filter(|term| {
            let lowercase = term.to_lowercase();
            term.chars().count() <= 50
                && !term
                    .chars()
                    .any(|c| c.is_control() || FORBIDDEN_CHARS.contains(c))
                && !RESERVED_PREFIXES
                    .iter()
                    .any(|prefix| lowercase.starts_with(prefix))
                && seen.insert(lowercase)
        })
        .take(MAX_KEYTERMS)
        .collect()
}

fn transcription_url(api_base: &str) -> Result<url::Url, Error> {
    let mut url: url::Url = if api_base.is_empty() {
        DEFAULT_API_BASE
            .parse()
            .expect("invalid_default_fishaudio_api_base")
    } else {
        api_base.parse().map_err(|e: url::ParseError| {
            Error::AudioProcessing(format!("invalid api_base: {e}"))
        })?
    };
    append_path_if_missing(&mut url, "asr");
    Ok(url)
}

#[derive(serde::Deserialize)]
struct FishAudioResponse {
    text: String,
    #[serde(default)]
    duration: Option<f64>,
    #[serde(default)]
    segments: Vec<FishAudioSegment>,
    #[serde(default)]
    speaker_turns: Vec<FishAudioSpeakerTurn>,
    #[serde(default)]
    language_code: Option<String>,
    #[serde(default)]
    request_id: Option<String>,
}

#[derive(serde::Deserialize)]
struct FishAudioSegment {
    text: String,
    start: f64,
    end: f64,
}

#[derive(serde::Deserialize)]
struct FishAudioSpeakerTurn {
    speaker: String,
    start: f64,
    end: f64,
}

fn build_batch_response(response: FishAudioResponse) -> BatchResponse {
    let speaker_at = |segment: &FishAudioSegment| {
        turn_at(&response.speaker_turns, segment)
            .and_then(|turn| turn.speaker.strip_prefix("speaker:")?.parse().ok())
    };
    let words = response
        .segments
        .iter()
        .filter_map(|segment| {
            let text = segment.text.trim();
            (!text.is_empty()).then(|| Word {
                word: text.to_string(),
                start: segment.start,
                end: segment.end,
                confidence: 1.0,
                channel: MIXED_CAPTURE_CHANNEL,
                speaker: speaker_at(segment),
                punctuated_word: Some(text.to_string()),
            })
        })
        .collect();

    BatchResponse {
        metadata: serde_json::json!({
            "provider": "fishaudio",
            "duration": response.duration,
            "language": response.language_code,
            "request_id": response.request_id,
        }),
        results: Results {
            channels: vec![Channel {
                alternatives: vec![Alternatives {
                    transcript: strip_speaker_markers(&response.text),
                    confidence: 1.0,
                    words,
                }],
            }],
        },
    }
}

/// Turns are ordered and can share a boundary, so a word belongs to the turn
/// holding its midpoint rather than the first turn touching its start.
fn turn_at<'a>(
    turns: &'a [FishAudioSpeakerTurn],
    segment: &FishAudioSegment,
) -> Option<&'a FishAudioSpeakerTurn> {
    let midpoint = (segment.start + segment.end) / 2.0;
    turns
        .iter()
        .find(|turn| midpoint < turn.end)
        .or(turns.last())
}

/// Pro models mark speaker changes inline as `<|speaker:N|>`.
fn strip_speaker_markers(text: &str) -> String {
    let mut stripped = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("<|speaker:") {
        let Some(end) = rest[start..].find("|>") else {
            break;
        };
        stripped.push_str(&rest[..start]);
        stripped.push(' ');
        rest = &rest[start + end + 2..];
    }
    stripped.push_str(rest);
    stripped.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    #[tokio::test]
    async fn sends_pro_model_header_and_maps_speaker_turns() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/asr"))
            .and(header("authorization", "Bearer test-key"))
            .and(header("model", "transcribe-2-pro"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "text": "<|speaker:0|> Hello there. <|speaker:1|> Hi, Fish.",
                "duration": 2.5,
                "segments": [
                    { "text": "Hello", "start": 0.1, "end": 0.4 },
                    { "text": "there", "start": 0.4, "end": 0.8 },
                    { "text": "Hi", "start": 1.2, "end": 1.4 },
                    { "text": "Fish", "start": 1.5, "end": 1.9 }
                ],
                "speaker_turns": [
                    { "speaker": "speaker:0", "text": "Hello there.", "start": 0.1, "end": 0.8 },
                    { "speaker": "speaker:1", "text": "Hi, Fish.", "start": 1.2, "end": 1.9 }
                ],
                "language_code": "en",
                "request_id": "req-1"
            })))
            .mount(&server)
            .await;
        let params = ListenParams {
            model: Some("cloud".to_string()),
            languages: vec![anlg_language::ISO639::En.into()],
            keywords: vec!["Anarlog".to_string(), "a, b".to_string()],
            num_speakers: Some(2),
            ..Default::default()
        };

        let response = FishAudioAdapter
            .transcribe_file(
                &crate::http_client::create_client(),
                &format!("{}/v1", server.uri()),
                "test-key",
                &params,
                anlg_data::english_1::AUDIO_PATH,
            )
            .await
            .unwrap();

        let requests = server.received_requests().await.unwrap();
        let body = String::from_utf8_lossy(&requests[0].body);
        assert!(body.contains("name=\"audio\""));
        assert!(body.contains("name=\"ignore_timestamps\"\r\n\r\nfalse"));
        assert!(body.contains("name=\"tag_audio_events\"\r\n\r\nfalse"));
        assert!(body.contains("name=\"language\"\r\n\r\nen"));
        assert!(body.contains("name=\"num_speakers\"\r\n\r\n2"));
        assert!(body.contains("name=\"keyterms\"\r\n\r\nAnarlog"));
        assert_eq!(body.matches("name=\"keyterms\"").count(), 1);
        assert!(!body.contains("name=\"model\""));

        let alternative = &response.results.channels[0].alternatives[0];
        assert_eq!(alternative.transcript, "Hello there. Hi, Fish.");
        assert!(
            alternative
                .words
                .iter()
                .all(|word| word.channel == MIXED_CAPTURE_CHANNEL)
        );
        let words: Vec<_> = alternative
            .words
            .iter()
            .map(|word| (word.word.as_str(), word.speaker))
            .collect();
        assert_eq!(
            words,
            [
                ("Hello", Some(0)),
                ("there", Some(0)),
                ("Hi", Some(1)),
                ("Fish", Some(1))
            ]
        );
        assert_eq!(response.metadata["request_id"], "req-1");
    }

    #[test]
    fn assigns_boundary_word_to_the_turn_it_overlaps() {
        let response: FishAudioResponse = serde_json::from_value(serde_json::json!({
            "text": "<|speaker:0|> Yes. <|speaker:1|> No.",
            "segments": [
                { "text": "Yes", "start": 0.2, "end": 1.0 },
                { "text": "No", "start": 1.0, "end": 1.5 }
            ],
            "speaker_turns": [
                { "speaker": "speaker:0", "text": "Yes.", "start": 0.0, "end": 1.0 },
                { "speaker": "speaker:1", "text": "No.", "start": 1.0, "end": 2.0 }
            ]
        }))
        .unwrap();

        let response = build_batch_response(response);

        let speakers: Vec<_> = response.results.channels[0].alternatives[0]
            .words
            .iter()
            .map(|word| word.speaker)
            .collect();
        assert_eq!(speakers, [Some(0), Some(1)]);
    }
}
