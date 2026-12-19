use std::path::Path;

use owhisper_interface::ListenParams;
use owhisper_interface::batch::{Alternatives, Channel, Response, Results, Word};
use reqwest::multipart::Form;
use serde::Deserialize;

use crate::adapter::http::{ensure_success, streaming_file_part};
use crate::adapter::{ClientWithMiddleware, MIXED_CAPTURE_CHANNEL, append_path_if_missing};
use crate::error::Error;

pub(crate) struct OpenAICompatibleBatchConfig<'a> {
    pub provider: &'a str,
    pub default_api_base: &'a str,
    pub default_model: &'a str,
    pub transcription_path: &'a str,
    pub response_format: Option<&'a str>,
    pub timestamp_field: Option<&'a str>,
    pub include_language: bool,
    pub include_prompt: bool,
}

const MAX_PROMPT_TERMS: usize = 30;
const MAX_PROMPT_BYTES: usize = 224;

fn prompt_from_terms(model: &str, keywords: &[String]) -> Option<String> {
    if !model.contains("whisper") {
        return None;
    }
    let mut prompt = String::new();
    for term in keywords
        .iter()
        .map(|keyword| keyword.trim())
        .filter(|keyword| !keyword.is_empty())
        .take(MAX_PROMPT_TERMS)
    {
        let separator = if prompt.is_empty() { "" } else { ", " };
        if prompt.len() + separator.len() + term.len() > MAX_PROMPT_BYTES {
            continue;
        }
        prompt.push_str(separator);
        prompt.push_str(term);
    }
    (!prompt.is_empty()).then_some(prompt)
}

pub(crate) fn resolve_model<'a>(params: &'a ListenParams, default_model: &'a str) -> &'a str {
    match params.model.as_deref() {
        Some(model) if !crate::providers::is_meta_model(model) => model,
        _ => default_model,
    }
}

pub(crate) async fn transcribe(
    client: &ClientWithMiddleware,
    api_base: &str,
    api_key: &str,
    params: &ListenParams,
    file_path: &Path,
    config: OpenAICompatibleBatchConfig<'_>,
) -> Result<Response, Error> {
    let model = resolve_model(params, config.default_model);

    let mut form = Form::new().text("model", model.to_string());

    if let Some(response_format) = config.response_format {
        form = form.text("response_format", response_format.to_string());
    }
    if let Some(field) = config.timestamp_field {
        form = form.text(field.to_string(), "word");
    }
    if config.include_language
        && let Some(language) = params.languages.first()
    {
        form = form.text("language", language.iso639().code().to_string());
    }
    if config.include_prompt
        && let Some(prompt) = prompt_from_terms(model, &params.keywords)
    {
        form = form.text("prompt", prompt);
    }
    form = form.part("file", streaming_file_part(file_path).await?);

    let mut url: url::Url = if api_base.is_empty() {
        config
            .default_api_base
            .parse()
            .expect("invalid_default_openai_compatible_api_base")
    } else {
        api_base.parse().map_err(|error: url::ParseError| {
            Error::AudioProcessing(format!("invalid api_base: {error}"))
        })?
    };
    append_path_if_missing(&mut url, config.transcription_path);

    let mut request = client.post(url.to_string());
    if !api_key.is_empty() {
        request = request.bearer_auth(api_key);
    }
    if config.provider == "openrouter" {
        request = super::openrouter::with_attribution_headers(request);
    }
    let response = request.multipart(form).send().await?;

    parse_response(config.provider, response).await
}

pub(crate) async fn parse_response(
    provider: &str,
    response: reqwest::Response,
) -> Result<Response, Error> {
    let payload: CompatibleResponse = ensure_success(response).await?.json().await?;
    Ok(convert_response(provider, payload))
}

#[derive(Debug, serde::Deserialize)]
struct CompatibleResponse {
    #[serde(default)]
    usage: serde_json::Value,
    #[serde(default)]
    text: String,
    #[serde(default, deserialize_with = "deserialize_null_as_default")]
    words: Vec<CompatibleWord>,
    #[serde(default, deserialize_with = "deserialize_null_as_default")]
    segments: Vec<CompatibleSegment>,
}

#[derive(Debug, serde::Deserialize)]
struct CompatibleSegment {
    #[serde(default)]
    text: String,
    #[serde(default)]
    start: f64,
    #[serde(default)]
    end: f64,
    #[serde(default, deserialize_with = "deserialize_null_as_default")]
    words: Vec<CompatibleWord>,
    #[serde(default, deserialize_with = "deserialize_optional_speaker")]
    speaker: Option<usize>,
}

#[derive(Clone, Debug, serde::Deserialize)]
struct CompatibleWord {
    #[serde(default, alias = "text")]
    word: String,
    #[serde(default)]
    start: f64,
    #[serde(default)]
    end: f64,
    #[serde(default = "default_confidence")]
    confidence: f64,
    #[serde(default, deserialize_with = "deserialize_optional_speaker")]
    speaker: Option<usize>,
}

fn default_confidence() -> f64 {
    1.0
}

fn deserialize_null_as_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

fn deserialize_optional_speaker<'de, D>(deserializer: D) -> Result<Option<usize>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(value.and_then(|value| match value {
        serde_json::Value::Number(number) => number
            .as_u64()
            .and_then(|speaker| usize::try_from(speaker).ok()),
        serde_json::Value::String(value) => value
            .trim_start_matches(|character: char| !character.is_ascii_digit())
            .parse()
            .ok(),
        _ => None,
    }))
}

fn convert_response(provider: &str, payload: CompatibleResponse) -> Response {
    let CompatibleResponse {
        usage,
        text,
        words: top_level_words,
        segments,
    } = payload;

    let mut metadata = serde_json::json!({ "provider": provider });
    let mut timing_segments: Vec<serde_json::Value> = Vec::new();
    let mut words = if top_level_words.is_empty() {
        segments
            .iter()
            .flat_map(|segment| {
                if provider == "scaleway" {
                    let (start, source) = match segment.words.first() {
                        Some(word) => (word.start, "provider_word"),
                        None if segment.text.trim().is_empty() => return Vec::new(),
                        None => (segment.start, "provider_segment_interpolated"),
                    };
                    if timing_segments
                        .last()
                        .is_none_or(|last| last["source"] != source)
                    {
                        timing_segments.push(serde_json::json!({"start": start, "source": source}));
                    }
                }
                if !segment.words.is_empty() {
                    segment.words.clone()
                } else if provider == "scaleway" {
                    super::MetaAdapter::word_spans(&segment.text, segment.start, segment.end)
                        .into_iter()
                        .map(|(word, start, end)| CompatibleWord {
                            word: word.into(),
                            start,
                            end,
                            confidence: 1.0,
                            speaker: segment.speaker,
                        })
                        .collect()
                } else {
                    vec![CompatibleWord {
                        word: segment.text.clone(),
                        start: segment.start,
                        end: segment.end,
                        confidence: 1.0,
                        speaker: segment.speaker,
                    }]
                }
            })
            .collect()
    } else {
        top_level_words
    };
    if provider == "scaleway" {
        if let Some(seconds) = usage["seconds"].as_f64().filter(|s| *s > 0.) {
            metadata["duration"] = seconds.into();
        }
        if let Some(first) = timing_segments.first() {
            metadata["timing_source"] = first["source"].clone();
            if timing_segments.len() > 1 {
                metadata["timing_segments_by_channel"] = serde_json::json!([timing_segments]);
            }
        } else if !words.is_empty() {
            metadata["timing_source"] = "provider_word".into();
        }
    }

    for word in &mut words {
        if word.speaker.is_some() {
            continue;
        }
        if let Some(segment) = segments.iter().find(|segment| {
            segment.speaker.is_some() && word.start >= segment.start && word.start < segment.end
        }) {
            word.speaker = segment.speaker;
        }
    }

    let transcript = if text.trim().is_empty() {
        segments
            .iter()
            .map(|segment| segment.text.trim())
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join(" ")
    } else {
        text.trim().to_string()
    };

    Response {
        metadata,
        results: Results {
            channels: vec![Channel {
                alternatives: vec![Alternatives {
                    transcript,
                    confidence: 1.0,
                    words: words
                        .into_iter()
                        .filter(|word| !word.word.trim().is_empty())
                        .map(|word| Word {
                            punctuated_word: Some(word.word.clone()),
                            word: word.word,
                            start: word.start,
                            end: word.end,
                            confidence: word.confidence,
                            channel: if word.speaker.is_some() {
                                MIXED_CAPTURE_CHANNEL
                            } else {
                                0
                            },
                            speaker: word.speaker,
                        })
                        .collect(),
                }],
            }],
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scaleway_keeps_native_word_timings_when_available() {
        let payload = serde_json::from_value(serde_json::json!({
            "text": "New York",
            "segments": [{"text": "New York", "start": 0.0, "end": 4.0}],
            "words": [{"word": "New York", "start": 0.3, "end": 2.9}]
        }))
        .unwrap();
        let response = convert_response("scaleway", payload);
        let words = &response.results.channels[0].alternatives[0].words;
        assert_eq!(response.metadata["timing_source"], "provider_word");
        assert_eq!(words.len(), 1);
        assert_eq!((words[0].start, words[0].end), (0.3, 2.9));

        let mixed = serde_json::from_value(serde_json::json!({
            "segments": [
                {"text": "Hello", "words": [{"word": "Hello", "start": 0.1, "end": 0.6}]},
                {"text": "again today", "start": 1.0, "end": 2.0}
            ]
        }))
        .unwrap();
        let response = convert_response("scaleway", mixed);
        assert_eq!(
            response.metadata["timing_segments_by_channel"][0],
            serde_json::json!([
                {"start": 0.1, "source": "provider_word"},
                {"start": 1.0, "source": "provider_segment_interpolated"}
            ])
        );
    }

    #[test]
    fn converts_word_and_segment_response_shapes() {
        let word_payload: CompatibleResponse = serde_json::from_value(serde_json::json!({
            "text": "Hello world.",
            "words": [
                { "word": "Hello", "start": 0.1, "end": 0.4 },
                { "text": "world.", "start": 0.4, "end": 0.8, "speaker": "speaker_2" }
            ]
        }))
        .unwrap();
        let segment_payload: CompatibleResponse = serde_json::from_value(serde_json::json!({
            "segments": [{ "text": "Fallback segment.", "start": 1.0, "end": 2.0 }]
        }))
        .unwrap();

        let word_response = convert_response("groq", word_payload);
        let segment_response = convert_response("together", segment_payload);
        let word_alternative = &word_response.results.channels[0].alternatives[0];
        let segment_alternative = &segment_response.results.channels[0].alternatives[0];

        assert_eq!(word_alternative.transcript, "Hello world.");
        assert_eq!(word_alternative.words[1].speaker, Some(2));
        assert_eq!(segment_alternative.transcript, "Fallback segment.");
        assert_eq!(segment_alternative.words[0].start, 1.0);
    }

    #[test]
    fn backfills_word_speaker_from_segment_when_only_segments_are_diarized() {
        let payload: CompatibleResponse = serde_json::from_value(serde_json::json!({
            "text": "Hello there. Hi, how are you?",
            "segments": [
                { "id": 0, "start": 0.0, "end": 1.2, "text": "Hello there.", "speaker": 0 },
                { "id": 1, "start": 1.5, "end": 3.1, "text": "Hi, how are you?", "speaker": 1 }
            ],
            "words": [
                { "word": "Hello", "start": 0.0, "end": 0.4 },
                { "word": "there.", "start": 0.4, "end": 1.2 },
                { "word": "Hi,", "start": 1.5, "end": 1.9 },
                { "word": "how", "start": 1.9, "end": 2.2 }
            ]
        }))
        .unwrap();

        let response = convert_response("openrouter", payload);
        let words = &response.results.channels[0].alternatives[0].words;

        assert_eq!(words[0].speaker, Some(0));
        assert_eq!(words[1].speaker, Some(0));
        assert_eq!(words[2].speaker, Some(1));
        assert_eq!(words[3].speaker, Some(1));
        assert!(
            words
                .iter()
                .all(|word| word.channel == MIXED_CAPTURE_CHANNEL)
        );
    }

    #[test]
    fn leaves_word_speaker_untouched_when_the_provider_already_set_it() {
        let payload: CompatibleResponse = serde_json::from_value(serde_json::json!({
            "text": "Hello world.",
            "segments": [{ "start": 0.0, "end": 1.0, "text": "Hello world.", "speaker": 5 }],
            "words": [{ "word": "Hello", "start": 0.0, "end": 0.4, "speaker": 1 }]
        }))
        .unwrap();

        let response = convert_response("openrouter", payload);
        let words = &response.results.channels[0].alternatives[0].words;

        assert_eq!(words[0].speaker, Some(1));
        assert_eq!(words[0].channel, MIXED_CAPTURE_CHANNEL);
    }

    #[test]
    fn undiarized_words_stay_on_channel_zero() {
        let payload: CompatibleResponse = serde_json::from_value(serde_json::json!({
            "text": "Hello world.",
            "words": [{ "word": "Hello", "start": 0.0, "end": 0.4 }]
        }))
        .unwrap();

        let response = convert_response("groq", payload);
        let words = &response.results.channels[0].alternatives[0].words;

        assert_eq!(words[0].speaker, None);
        assert_eq!(words[0].channel, 0);
    }

    #[test]
    fn accepts_null_list_fields() {
        let payload: CompatibleResponse = serde_json::from_value(serde_json::json!({
            "task": "transcribe",
            "text": "Hello world.",
            "words": [{ "word": "Hello", "start": 0.0, "end": 0.4 }],
            "segments": null
        }))
        .unwrap();
        let segment_payload: CompatibleResponse = serde_json::from_value(serde_json::json!({
            "words": null,
            "segments": [{ "text": "Fallback segment.", "start": 1.0, "end": 2.0, "words": null }]
        }))
        .unwrap();

        let response = convert_response("groq", payload);
        let segment_response = convert_response("groq", segment_payload);
        let alternative = &response.results.channels[0].alternatives[0];
        let segment_alternative = &segment_response.results.channels[0].alternatives[0];

        assert_eq!(alternative.transcript, "Hello world.");
        assert_eq!(alternative.words.len(), 1);
        assert_eq!(segment_alternative.transcript, "Fallback segment.");
        assert_eq!(segment_alternative.words[0].start, 1.0);
    }
}
