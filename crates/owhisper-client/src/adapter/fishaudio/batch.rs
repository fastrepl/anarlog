use std::path::{Path, PathBuf};

use owhisper_interface::ListenParams;
use owhisper_interface::batch::{Alternatives, Channel, Response as BatchResponse, Results, Word};
use reqwest::multipart::Form;
use unicode_normalization::UnicodeNormalization;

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
    let keyterms = if model == DEFAULT_MODEL {
        keyterms(&params.keywords)
    } else {
        Vec::new()
    };
    let request = |keyterms| {
        send_request(
            client, api_base, api_key, params, &file_path, model, keyterms,
        )
    };

    // Fish's aggregate 1,024-token key term limit can't be checked locally, and
    // a refused term fails the whole request, so retry once without them.
    let response = match request(&keyterms).await {
        Err(Error::UnexpectedStatus { status, body })
            if status == reqwest::StatusCode::BAD_REQUEST
                && !keyterms.is_empty()
                && body.contains("invalid_parameter") =>
        {
            tracing::warn!("fishaudio_keyterms_rejected_retrying_without_keyterms");
            request(&[]).await?
        }
        response => response?,
    };

    Ok(build_batch_response(response))
}

async fn send_request(
    client: &ClientWithMiddleware,
    api_base: &str,
    api_key: &str,
    params: &ListenParams,
    file_path: &Path,
    model: &str,
    keyterms: &[String],
) -> Result<FishAudioResponse, Error> {
    let mut form = Form::new()
        .part("audio", streaming_file_part(file_path).await?)
        .text("ignore_timestamps", "false")
        .text("tag_audio_events", "false");

    if let [language] = params.languages.as_slice() {
        form = form.text("language", language.iso639_code().to_string());
    }
    for (name, count) in speaker_hints(params) {
        form = form.text(name, count.to_string());
    }
    for term in keyterms {
        form = form.text("keyterms", term.clone());
    }

    let response = client
        .post(transcription_url(api_base)?.to_string())
        .bearer_auth(api_key)
        .header("model", model)
        .multipart(form)
        .send()
        .await?;
    Ok(ensure_success(response).await?.json().await?)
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
/// documented rules are dropped instead of sent. Fish refuses terms that differ
/// only in case or character width (`ABC`, `ＡＢＣ`), so duplicates are found
/// after NFKC folding.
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
            let lowercase = term.nfkc().collect::<String>().to_lowercase();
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
    #[serde(default)]
    text: String,
    start: f64,
    end: f64,
}

fn build_batch_response(response: FishAudioResponse) -> BatchResponse {
    let transcript = strip_speaker_markers(&response.text);
    let segments: Vec<_> = response
        .segments
        .iter()
        .filter(|segment| !segment.text.trim().is_empty())
        .collect();
    let words = if !response.speaker_turns.is_empty() {
        let mut grouped = vec![Vec::new(); response.speaker_turns.len()];
        for segment in &segments {
            if let Some(index) = turn_index(&response.speaker_turns, segment) {
                grouped[index].push(*segment);
            }
        }
        response
            .speaker_turns
            .iter()
            .zip(grouped)
            .flat_map(|(turn, segments)| {
                let speaker = turn
                    .speaker
                    .strip_prefix("speaker:")
                    .and_then(|index| index.parse().ok());
                turn_words(&turn.text, speaker, (turn.start, turn.end), &segments)
            })
            .collect()
    } else if let (Some(first), Some(last)) = (segments.first(), segments.last()) {
        turn_words(&transcript, None, (first.start, last.end), &segments)
    } else {
        Vec::new()
    };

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
                    transcript,
                    confidence: 1.0,
                    words,
                }],
            }],
        },
    }
}

/// Turns are ordered and can share a boundary, so a word belongs to the turn
/// holding its midpoint rather than the first turn touching its start.
fn turn_index(turns: &[FishAudioSpeakerTurn], segment: &FishAudioSegment) -> Option<usize> {
    let midpoint = (segment.start + segment.end) / 2.0;
    turns
        .iter()
        .position(|turn| midpoint < turn.end)
        .or(turns.len().checked_sub(1))
}

/// Segment text drops punctuation and can normalize numbers (`35` for `3.5`),
/// so each word displays its slice of the turn text while keeping its own
/// segment timing. A turn without segments becomes one word over its span.
fn turn_words(
    text: &str,
    speaker: Option<usize>,
    span: (f64, f64),
    segments: &[&FishAudioSegment],
) -> Vec<Word> {
    let word = |raw: &str, display: &str, start: f64, end: f64| Word {
        word: raw.to_string(),
        start,
        end,
        confidence: 1.0,
        channel: MIXED_CAPTURE_CHANNEL,
        speaker,
        punctuated_word: Some(display.to_string()),
    };
    let text = text.trim();
    if segments.is_empty() {
        return if text.is_empty() {
            Vec::new()
        } else {
            vec![word(text, text, span.0, span.1)]
        };
    }
    segment_displays(text, segments)
        .iter()
        .zip(segments)
        .map(|(display, segment)| word(segment.text.trim(), display, segment.start, segment.end))
        .collect()
}

/// Maps each segment to its slice of `text`. Segments are found in order,
/// ignoring whitespace and case, and a matched segment's slice runs from its
/// match to the next segment's start, so trailing punctuation stays with it.
/// A run of unmatched segments shares the text between its neighbours' matches,
/// split on whitespace when the counts agree and otherwise shown as raw text.
fn segment_displays(text: &str, segments: &[&FishAudioSegment]) -> Vec<String> {
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let slice = |start: usize, end: usize| {
        let byte = |index: usize| chars.get(index).map_or(text.len(), |&(byte, _)| byte);
        if start < end {
            text[byte(start)..byte(end)].trim()
        } else {
            ""
        }
    };

    let mut cursor = 0;
    let matches: Vec<_> = segments
        .iter()
        .map(|segment| {
            let found = find_in_order(&chars, cursor, &segment.text);
            if let Some((_, end)) = found {
                cursor = end;
            }
            found
        })
        .collect();

    let mut starts: Vec<usize> = Vec::with_capacity(segments.len());
    for (index, found) in matches.iter().enumerate() {
        let start = match (index, found) {
            (0, _) => 0,
            (_, Some((start, _))) => *start,
            (_, None) => match matches[index - 1] {
                Some((_, mut end)) => {
                    while chars
                        .get(end)
                        .is_some_and(|&(_, c)| !c.is_alphanumeric() && !c.is_whitespace())
                    {
                        end += 1;
                    }
                    end
                }
                None => starts[index - 1],
            },
        };
        starts.push(start);
    }
    let start_of = |index: usize| starts.get(index).copied().unwrap_or(chars.len());

    let mut displays = Vec::with_capacity(segments.len());
    let mut index = 0;
    while index < segments.len() {
        if matches[index].is_some() {
            displays.push(slice(start_of(index), start_of(index + 1)).to_string());
            index += 1;
            continue;
        }
        let run_end = (index..segments.len())
            .find(|&next| matches[next].is_some())
            .unwrap_or(segments.len());
        let run = &segments[index..run_end];
        let gap = slice(start_of(index), start_of(run_end));
        let tokens: Vec<_> = gap.split_whitespace().collect();
        if run.len() == 1 && !gap.is_empty() {
            displays.push(gap.to_string());
        } else if tokens.len() == run.len() {
            displays.extend(tokens.iter().map(|token| token.to_string()));
        } else {
            displays.extend(run.iter().map(|segment| segment.text.trim().to_string()));
        }
        index = run_end;
    }
    displays
}

/// Finds `needle` in `chars` at or after `from`, ignoring whitespace inside the
/// match and letter case, and returns the matched char range.
fn find_in_order(chars: &[(usize, char)], from: usize, needle: &str) -> Option<(usize, usize)> {
    let needle: Vec<char> = needle.chars().filter(|c| !c.is_whitespace()).collect();
    let same = |a: char, b: char| a == b || a.to_lowercase().eq(b.to_lowercase());
    (from..chars.len()).find_map(|start| {
        let mut position = start;
        for (offset, &expected) in needle.iter().enumerate() {
            while offset > 0 && chars.get(position).is_some_and(|&(_, c)| c.is_whitespace()) {
                position += 1;
            }
            if !chars.get(position).is_some_and(|&(_, c)| same(c, expected)) {
                return None;
            }
            position += 1;
        }
        Some((start, position))
    })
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

    #[tokio::test]
    async fn retries_without_keyterms_when_fish_refuses_them() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/asr"))
            .respond_with(ResponseTemplate::new(400).set_body_json(serde_json::json!({
                "code": "invalid_parameter",
                "message": "Key terms are too long in total for the 1024-token limit."
            })))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/asr"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "text": "Hello.",
                "segments": [{ "text": "Hello", "start": 0.0, "end": 0.4 }],
                "speaker_turns": [
                    { "speaker": "speaker:0", "text": "Hello.", "start": 0.0, "end": 0.4 }
                ]
            })))
            .mount(&server)
            .await;
        let params = ListenParams {
            keywords: vec!["Anarlog".to_string()],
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
        assert_eq!(requests.len(), 2);
        assert!(String::from_utf8_lossy(&requests[0].body).contains("name=\"keyterms\""));
        assert!(!String::from_utf8_lossy(&requests[1].body).contains("name=\"keyterms\""));
        assert_eq!(
            response.results.channels[0].alternatives[0].transcript,
            "Hello."
        );
    }

    #[test]
    fn drops_keyterms_that_differ_only_in_case_or_width() {
        let keywords = ["ABC", "ＡＢＣ", "ａｂｃ", "Fish"].map(String::from);

        assert_eq!(keyterms(&keywords), ["ABC", "Fish"]);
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

    #[test]
    fn keeps_segment_timings_in_unspaced_turns() {
        let response: FishAudioResponse = serde_json::from_value(serde_json::json!({
            "text": "<|speaker:0|> 今日は晴れ。",
            "segments": [
                { "text": "今日", "start": 0.0, "end": 1.0 },
                { "text": "は", "start": 1.0, "end": 1.2 },
                { "text": "晴れ", "start": 4.0, "end": 5.0 }
            ],
            "speaker_turns": [
                { "speaker": "speaker:0", "text": "今日は晴れ。", "start": 0.0, "end": 5.0 }
            ]
        }))
        .unwrap();

        let response = build_batch_response(response);

        let words: Vec<_> = response.results.channels[0].alternatives[0]
            .words
            .iter()
            .map(|word| {
                (
                    word.punctuated_word.as_deref().unwrap(),
                    word.start,
                    word.end,
                )
            })
            .collect();
        assert_eq!(
            words,
            [("今日", 0.0, 1.0), ("は", 1.0, 1.2), ("晴れ。", 4.0, 5.0)]
        );
    }

    fn displays(text: &str, segments: serde_json::Value) -> Vec<(String, f64, f64)> {
        let response: FishAudioResponse = serde_json::from_value(serde_json::json!({
            "text": text,
            "segments": segments,
            "speaker_turns": [
                { "speaker": "speaker:0", "text": text, "start": 0.0, "end": 10.0 }
            ]
        }))
        .unwrap();
        build_batch_response(response).results.channels[0].alternatives[0]
            .words
            .iter()
            .map(|word| (word.punctuated_word.clone().unwrap(), word.start, word.end))
            .collect()
    }

    #[test]
    fn keeps_aligning_a_turn_past_an_unmatched_segment() {
        let words = displays(
            "今日は3.5度。",
            serde_json::json!([
                { "text": "今日", "start": 0.0, "end": 1.0 },
                { "text": "は", "start": 1.0, "end": 1.2 },
                { "text": "35", "start": 3.0, "end": 4.0 },
                { "text": "度", "start": 4.0, "end": 5.2 }
            ]),
        );

        assert_eq!(
            words,
            [
                ("今日".to_string(), 0.0, 1.0),
                ("は".to_string(), 1.0, 1.2),
                ("3.5".to_string(), 3.0, 4.0),
                ("度。".to_string(), 4.0, 5.2)
            ]
        );
    }

    #[test]
    fn attaches_punctuation_to_the_preceding_word() {
        let words = displays(
            "Stop. Go.",
            serde_json::json!([
                { "text": "Stop", "start": 0.0, "end": 0.4 },
                { "text": "Go", "start": 0.8, "end": 1.0 }
            ]),
        );

        assert_eq!(
            words,
            [
                ("Stop.".to_string(), 0.0, 0.4),
                ("Go.".to_string(), 0.8, 1.0)
            ]
        );
    }

    #[test]
    fn keeps_turn_punctuation_and_written_numbers() {
        let response: FishAudioResponse = serde_json::from_value(serde_json::json!({
            "text": "<|speaker:0|> It costs 3.5 dollars. <|speaker:1|> 你好。",
            "segments": [
                { "text": "It", "start": 0.0, "end": 0.2 },
                { "text": "costs", "start": 0.2, "end": 0.6 },
                { "text": "35", "start": 0.6, "end": 1.0 },
                { "text": "dollars", "start": 1.0, "end": 1.4 },
                { "text": "你", "start": 2.0, "end": 2.2 },
                { "text": "好", "start": 2.2, "end": 2.4 }
            ],
            "speaker_turns": [
                { "speaker": "speaker:0", "text": "It costs 3.5 dollars.", "start": 0.0, "end": 1.4 },
                { "speaker": "speaker:1", "text": "你好。", "start": 2.0, "end": 2.4 }
            ]
        }))
        .unwrap();

        let response = build_batch_response(response);

        let words: Vec<_> = response.results.channels[0].alternatives[0]
            .words
            .iter()
            .map(|word| {
                (
                    word.punctuated_word.as_deref().unwrap(),
                    word.start,
                    word.end,
                    word.speaker,
                )
            })
            .collect();
        assert_eq!(
            words,
            [
                ("It", 0.0, 0.2, Some(0)),
                ("costs", 0.2, 0.6, Some(0)),
                ("3.5", 0.6, 1.0, Some(0)),
                ("dollars.", 1.0, 1.4, Some(0)),
                ("你", 2.0, 2.2, Some(1)),
                ("好。", 2.2, 2.4, Some(1))
            ]
        );
    }
}
