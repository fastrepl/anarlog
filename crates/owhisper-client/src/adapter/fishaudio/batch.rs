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
/// holding its midpoint rather than the first turn touching its start. Turns
/// overlap during crosstalk; then the holding turn whose text has the word wins,
/// preferring whole words over text found inside one, as in unspaced scripts.
fn turn_index(turns: &[FishAudioSpeakerTurn], segment: &FishAudioSegment) -> Option<usize> {
    let midpoint = (segment.start + segment.end) / 2.0;
    let holding: Vec<usize> = (0..turns.len())
        .filter(|&index| turns[index].start <= midpoint && midpoint < turns[index].end)
        .collect();
    match holding.as_slice() {
        [] => turns
            .iter()
            .position(|turn| midpoint < turn.end)
            .or(turns.len().checked_sub(1)),
        [only] => Some(*only),
        [first, ..] => {
            let words = comparable_words(&segment.text);
            let needle = words.concat();
            holding
                .iter()
                .copied()
                .find(|&index| {
                    !words.is_empty()
                        && comparable_words(&turns[index].text)
                            .windows(words.len())
                            .any(|window| window == words)
                })
                .or_else(|| {
                    holding.iter().copied().find(|&index| {
                        comparable_words(&turns[index].text)
                            .concat()
                            .contains(&needle)
                    })
                })
                .or(Some(*first))
        }
    }
}

fn comparable_words(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_lowercase)
        .collect()
}

/// Segment text drops punctuation and can normalize numbers (`35` for `3.5`),
/// so words display the turn text while keeping segment timings. Segments are
/// matched in order at a cursor in the turn text; a segment that doesn't match
/// there starts a run that ends where a later segment is found again. A run
/// pairs with the whitespace tokens of its text when the counts agree and
/// otherwise becomes one word spanning its segments. A turn without segments
/// becomes one word over its span.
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

    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let skip = |mut index: usize| {
        while chars.get(index).is_some_and(|&(_, c)| !c.is_alphanumeric()) {
            index += 1;
        }
        index
    };

    // Each group is a segment range, whether it matched, and its text start.
    let mut groups = Vec::new();
    let mut cursor = 0;
    let mut index = 0;
    while index < segments.len() {
        let start = skip(cursor);
        if let Some(end) = match_at(&chars, start, &segments[index].text) {
            groups.push((index..index + 1, true, start));
            cursor = end;
            index += 1;
            continue;
        }
        let (next, at) = (index + 1..segments.len())
            .find_map(|next| {
                (start + 1..chars.len())
                    .find(|&at| match_at(&chars, at, &segments[next].text).is_some())
                    .map(|at| (next, at))
            })
            .unwrap_or((segments.len(), chars.len()));
        groups.push((index..next, false, start));
        cursor = at;
        index = next;
    }

    let byte = |index: usize| chars.get(index).map_or(text.len(), |&(byte, _)| byte);
    let mut words: Vec<Word> = Vec::with_capacity(segments.len());
    for (position, (range, matched, start)) in groups.iter().enumerate() {
        let from = if position == 0 { 0 } else { *start };
        let to = groups
            .get(position + 1)
            .map_or(chars.len(), |&(_, _, next)| next);
        let display = if from < to {
            text[byte(from)..byte(to)].trim()
        } else {
            ""
        };
        let run = &segments[range.clone()];
        let (first, last) = (run[0], run[run.len() - 1]);
        let tokens: Vec<_> = display.split_whitespace().collect();
        if *matched {
            words.push(word(first.text.trim(), display, first.start, first.end));
        } else if tokens.len() == run.len() {
            words.extend(tokens.iter().zip(run).map(|(token, segment)| {
                word(segment.text.trim(), token, segment.start, segment.end)
            }));
        } else if !display.is_empty() {
            words.push(word(display, display, first.start, last.end));
        } else if let Some(previous) = words.last_mut() {
            previous.end = previous.end.max(last.end);
        }
    }
    words
}

/// Matches `needle` starting exactly at `start`, ignoring letter case and
/// whitespace inside the match, and returns the char index after it.
fn match_at(chars: &[(usize, char)], start: usize, needle: &str) -> Option<usize> {
    let same = |a: char, b: char| a == b || a.to_lowercase().eq(b.to_lowercase());
    let mut position = start;
    for (offset, expected) in needle.chars().filter(|c| !c.is_whitespace()).enumerate() {
        while offset > 0 && chars.get(position).is_some_and(|&(_, c)| c.is_whitespace()) {
            position += 1;
        }
        if !chars.get(position).is_some_and(|&(_, c)| same(c, expected)) {
            return None;
        }
        position += 1;
    }
    (position > start).then_some(position)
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
    fn assigns_crosstalk_words_to_the_overlapping_turn_that_says_them() {
        let response: FishAudioResponse = serde_json::from_value(serde_json::json!({
            "text": "<|speaker:0|> Hello again. <|speaker:1|> Yes.",
            "segments": [
                { "text": "Hello", "start": 0.0, "end": 0.5 },
                { "text": "Yes", "start": 1.0, "end": 2.0 },
                { "text": "again", "start": 2.5, "end": 3.0 }
            ],
            "speaker_turns": [
                { "speaker": "speaker:0", "text": "Hello again.", "start": 0.0, "end": 3.0 },
                { "speaker": "speaker:1", "text": "Yes.", "start": 1.0, "end": 2.0 }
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
                    word.speaker,
                    word.start,
                    word.end,
                )
            })
            .collect();
        assert_eq!(
            words,
            [
                ("Hello", Some(0), 0.0, 0.5),
                ("again.", Some(0), 2.5, 3.0),
                ("Yes.", Some(1), 1.0, 2.0)
            ]
        );
    }

    #[test]
    fn prefers_a_whole_word_match_among_overlapping_turns() {
        let response: FishAudioResponse = serde_json::from_value(serde_json::json!({
            "text": "<|speaker:0|> This is fine. <|speaker:1|> Hi.",
            "segments": [
                { "text": "This", "start": 0.0, "end": 0.4 },
                { "text": "is", "start": 0.4, "end": 0.6 },
                { "text": "Hi", "start": 1.0, "end": 2.0 },
                { "text": "fine", "start": 2.5, "end": 3.0 }
            ],
            "speaker_turns": [
                { "speaker": "speaker:0", "text": "This is fine.", "start": 0.0, "end": 3.0 },
                { "speaker": "speaker:1", "text": "Hi.", "start": 1.0, "end": 2.0 }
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
                    word.speaker,
                    word.start,
                    word.end,
                )
            })
            .collect();
        assert_eq!(
            words,
            [
                ("This", Some(0), 0.0, 0.4),
                ("is", Some(0), 0.4, 0.6),
                ("fine.", Some(0), 2.5, 3.0),
                ("Hi.", Some(1), 1.0, 2.0)
            ]
        );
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
    fn does_not_match_a_normalized_number_further_ahead() {
        let words = displays(
            "3.5 or 35?",
            serde_json::json!([
                { "text": "35", "start": 0.0, "end": 0.5 },
                { "text": "or", "start": 0.6, "end": 0.8 },
                { "text": "35", "start": 1.0, "end": 1.5 }
            ]),
        );

        assert_eq!(
            words,
            [
                ("3.5".to_string(), 0.0, 0.5),
                ("or".to_string(), 0.6, 0.8),
                ("35?".to_string(), 1.0, 1.5)
            ]
        );
    }

    #[test]
    fn merges_an_unaligned_run_into_one_word_of_turn_text() {
        let words = displays(
            "3.5、4.5度。",
            serde_json::json!([
                { "text": "35", "start": 0.0, "end": 0.8 },
                { "text": "45", "start": 1.0, "end": 1.8 },
                { "text": "度", "start": 2.0, "end": 2.4 }
            ]),
        );

        assert_eq!(
            words,
            [
                ("3.5、4.5".to_string(), 0.0, 1.8),
                ("度。".to_string(), 2.0, 2.4)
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
