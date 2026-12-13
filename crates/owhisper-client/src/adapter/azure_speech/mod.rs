use std::path::{Path, PathBuf};

use owhisper_interface::ListenParams;
use owhisper_interface::batch::{Alternatives, Channel, Response, Results, Word};
use reqwest::multipart::Form;

use crate::adapter::http::{ensure_success, streaming_file_part};
use crate::adapter::{
    BatchFuture, BatchSttAdapter, ClientWithMiddleware, LanguageQuality, LanguageSupport,
    append_path_if_missing,
};
use crate::error::Error;

const AZURE_MIN_SPEAKERS: u32 = 2;
const AZURE_MAX_SPEAKERS: u32 = 35;
const AZURE_DEFAULT_MAX_SPEAKERS: u32 = 8;
// Azure documents 500 phrases as a phrase list's limit. MAI-Transcribe-2 takes at most 200
// keywords, and MAI-Transcribe-2.5 at most 10,000 words.
const AZURE_MAX_PHRASES: usize = 500;
const MAI_TRANSCRIBE_2_MAX_PHRASES: usize = 200;
const MAI_TRANSCRIBE_MAX_PHRASE_WORDS: usize = 10_000;

#[derive(Clone, Default)]
pub struct AzureSpeechAdapter;

impl AzureSpeechAdapter {
    pub fn language_support_batch(_languages: &[anlg_language::Language]) -> LanguageSupport {
        LanguageSupport::Supported {
            quality: LanguageQuality::NoData,
        }
    }
}

impl BatchSttAdapter for AzureSpeechAdapter {
    fn provider_name(&self) -> &'static str {
        "azure_speech"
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
        Box::pin(do_transcribe_file(client, api_base, api_key, params, path))
    }
}

async fn do_transcribe_file(
    client: &ClientWithMiddleware,
    api_base: &str,
    api_key: &str,
    params: &ListenParams,
    file_path: PathBuf,
) -> Result<Response, Error> {
    if api_base.is_empty() {
        return Err(Error::AudioProcessing(
            "Azure AI Speech requires a regional resource endpoint".to_string(),
        ));
    }

    let definition = transcription_definition(params);
    let form = Form::new()
        .text("definition", definition.to_string())
        .part("audio", streaming_file_part(&file_path).await?);
    let mut url: url::Url = api_base.parse().map_err(|error: url::ParseError| {
        Error::AudioProcessing(format!("invalid api_base: {error}"))
    })?;
    append_path_if_missing(&mut url, "speechtotext/transcriptions:transcribe");
    url.query_pairs_mut()
        .append_pair("api-version", "2025-10-15");

    let response = client
        .post(url.to_string())
        .header("Ocp-Apim-Subscription-Key", api_key)
        .multipart(form)
        .send()
        .await?;
    let payload: AzureSpeechResponse = ensure_success(response).await?.json().await?;

    Ok(convert_response(payload))
}

fn transcription_definition(params: &ListenParams) -> serde_json::Value {
    let mut definition = match params
        .model
        .as_deref()
        .filter(|model| model.starts_with("MAI-Transcribe"))
    {
        Some(model) => mai_transcribe_definition(model, params),
        None => azure_transcribe_definition(params),
    };
    let phrases = phrase_list(params);
    if !phrases.is_empty() {
        definition["phraseList"] = serde_json::json!({ "phrases": phrases });
    }
    definition
}

/// The meeting's terms (title, participants, dictionary) bias recognition through the phrase
/// list, which fast transcription supports for Azure Transcribe and MAI-Transcribe alike.
fn phrase_list(params: &ListenParams) -> Vec<&str> {
    let max_phrases = match params.model.as_deref() {
        Some("MAI-Transcribe-2") => MAI_TRANSCRIBE_2_MAX_PHRASES,
        _ => AZURE_MAX_PHRASES,
    };
    let mut words = 0;
    params
        .keywords
        .iter()
        .map(|keyword| keyword.trim())
        .filter(|keyword| !keyword.is_empty())
        .take(max_phrases)
        .take_while(|phrase| {
            words += phrase.split_whitespace().count();
            words <= MAI_TRANSCRIBE_MAX_PHRASE_WORDS
        })
        .collect()
}

fn azure_transcribe_definition(params: &ListenParams) -> serde_json::Value {
    let locales = params
        .languages
        .iter()
        .map(anlg_language::Language::bcp47_code)
        .collect::<Vec<_>>();
    let mut definition = if locales.is_empty() {
        serde_json::json!({})
    } else {
        serde_json::json!({ "locales": locales })
    };
    // Fast transcription leaves diarization off unless the definition asks for it,
    // which collapses every meeting participant onto a single speaker label.
    definition["diarization"] = serde_json::json!({
        "enabled": true,
        "maxSpeakers": azure_max_speakers(params),
    });
    definition
}

/// MAI-Transcribe runs through fast transcription's `enhancedMode`. It takes at most one ISO 639-1
/// locale and detects the language, including code switching, when none is set. Its timestamps
/// default to none, which leaves `phrases[].words` empty, so it asks for word timestamps:
/// https://learn.microsoft.com/en-us/azure/ai-services/speech-service/mai-transcribe
fn mai_transcribe_definition(model: &str, params: &ListenParams) -> serde_json::Value {
    let mut definition = serde_json::json!({
        "enhancedMode": {
            "enabled": true,
            "model": model,
            "modelOptions": { "timestamps": "word" },
        },
        "diarization": { "enabled": true },
    });
    if let [language] = params.languages.as_slice() {
        definition["locales"] = serde_json::json!([language.iso639_code()]);
    }
    definition
}

fn azure_max_speakers(params: &ListenParams) -> u32 {
    params
        .max_speakers
        .or(params.num_speakers)
        .unwrap_or(AZURE_DEFAULT_MAX_SPEAKERS)
        .clamp(AZURE_MIN_SPEAKERS, AZURE_MAX_SPEAKERS)
}

#[derive(serde::Deserialize)]
struct AzureSpeechResponse {
    #[serde(default, rename = "durationMilliseconds")]
    duration_ms: u64,
    #[serde(default, rename = "combinedPhrases")]
    combined_phrases: Vec<AzureCombinedPhrase>,
    #[serde(default)]
    phrases: Vec<AzurePhrase>,
}

#[derive(serde::Deserialize)]
struct AzureCombinedPhrase {
    #[serde(default)]
    text: String,
    #[serde(default)]
    channel: Option<i32>,
}

#[derive(serde::Deserialize)]
struct AzurePhrase {
    #[serde(default)]
    confidence: f64,
    #[serde(default)]
    speaker: Option<usize>,
    #[serde(default)]
    channel: Option<i32>,
    #[serde(default)]
    words: Vec<AzureWord>,
}

#[derive(serde::Deserialize)]
struct AzureWord {
    text: String,
    #[serde(rename = "offsetMilliseconds")]
    offset_ms: u64,
    #[serde(rename = "durationMilliseconds")]
    duration_ms: u64,
}

fn convert_response(payload: AzureSpeechResponse) -> Response {
    let channel_count = payload
        .combined_phrases
        .iter()
        .filter_map(|phrase| phrase.channel)
        .max()
        .map(|channel| channel + 1)
        .unwrap_or(1)
        .max(1);
    let mut channels = (0..channel_count)
        .map(|channel_index| {
            let transcript = payload
                .combined_phrases
                .iter()
                .find(|phrase| phrase.channel.unwrap_or(0) == channel_index)
                .map(|phrase| phrase.text.trim().to_string())
                .unwrap_or_default();
            let words = payload
                .phrases
                .iter()
                .filter(|phrase| phrase.channel.unwrap_or(0) == channel_index)
                .flat_map(|phrase| {
                    phrase.words.iter().map(|word| Word {
                        punctuated_word: Some(word.text.clone()),
                        word: word.text.clone(),
                        start: word.offset_ms as f64 / 1_000.0,
                        end: (word.offset_ms + word.duration_ms) as f64 / 1_000.0,
                        confidence: phrase.confidence,
                        channel: channel_index,
                        speaker: phrase.speaker,
                    })
                })
                .collect();

            Channel {
                alternatives: vec![Alternatives {
                    transcript,
                    confidence: 1.0,
                    words,
                }],
            }
        })
        .collect::<Vec<_>>();
    if channels.is_empty() {
        channels.push(Channel {
            alternatives: vec![Alternatives {
                transcript: String::new(),
                confidence: 1.0,
                words: Vec::new(),
            }],
        });
    }

    Response {
        metadata: serde_json::json!({
            "provider": "azure_speech",
            "duration_ms": payload.duration_ms,
        }),
        results: Results { channels },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_fast_transcription_response() {
        let payload: AzureSpeechResponse = serde_json::from_value(serde_json::json!({
            "durationMilliseconds": 2000,
            "combinedPhrases": [{ "text": "Weather" }],
            "phrases": [{
                "confidence": 0.8,
                "speaker": 1,
                "words": [{
                    "text": "weather",
                    "offsetMilliseconds": 40,
                    "durationMilliseconds": 320
                }]
            }]
        }))
        .unwrap();

        let response = convert_response(payload);
        let alternative = &response.results.channels[0].alternatives[0];

        assert_eq!(alternative.transcript, "Weather");
        assert_eq!(alternative.words[0].start, 0.04);
        assert_eq!(alternative.words[0].speaker, Some(1));
    }

    #[test]
    fn converts_diarized_phrases_to_per_word_speakers() {
        let payload: AzureSpeechResponse = serde_json::from_value(serde_json::json!({
            "durationMilliseconds": 1800,
            "combinedPhrases": [{ "text": "Hello there" }],
            "phrases": [
                {
                    "confidence": 0.9,
                    "speaker": 0,
                    "words": [{
                        "text": "Hello",
                        "offsetMilliseconds": 0,
                        "durationMilliseconds": 400
                    }]
                },
                {
                    "confidence": 0.8,
                    "speaker": 1,
                    "words": [{
                        "text": "there",
                        "offsetMilliseconds": 500,
                        "durationMilliseconds": 300
                    }]
                }
            ]
        }))
        .unwrap();

        let words = &convert_response(payload).results.channels[0].alternatives[0].words;
        assert_eq!(words[0].speaker, Some(0));
        assert_eq!(words[1].speaker, Some(1));
    }

    #[test]
    fn definition_enables_diarization_by_default() {
        let definition = transcription_definition(&ListenParams::default());

        assert_eq!(
            definition,
            serde_json::json!({
                "diarization": {
                    "enabled": true,
                    "maxSpeakers": AZURE_DEFAULT_MAX_SPEAKERS
                }
            })
        );
    }

    #[test]
    fn definition_uses_speaker_hint_and_locales() {
        let definition = transcription_definition(&ListenParams {
            languages: vec![anlg_language::ISO639::En.into()],
            num_speakers: Some(3),
            max_speakers: Some(5),
            ..ListenParams::default()
        });

        assert_eq!(
            definition,
            serde_json::json!({
                "locales": ["en"],
                "diarization": {
                    "enabled": true,
                    "maxSpeakers": 5
                }
            })
        );
    }

    #[test]
    fn mai_transcribe_uses_enhanced_mode_with_word_timestamps_and_at_most_one_locale() {
        let definition = |languages: Vec<anlg_language::Language>| {
            transcription_definition(&ListenParams {
                model: Some("MAI-Transcribe-2.5".to_string()),
                languages,
                num_speakers: Some(3),
                ..ListenParams::default()
            })
        };

        assert_eq!(
            definition(vec![anlg_language::ISO639::Ko.into()]),
            serde_json::json!({
                "enhancedMode": {
                    "enabled": true,
                    "model": "MAI-Transcribe-2.5",
                    "modelOptions": { "timestamps": "word" }
                },
                "diarization": { "enabled": true },
                "locales": ["ko"]
            })
        );
        assert_eq!(
            definition(vec![
                anlg_language::ISO639::En.into(),
                anlg_language::ISO639::Ko.into()
            ]),
            serde_json::json!({
                "enhancedMode": {
                    "enabled": true,
                    "model": "MAI-Transcribe-2.5",
                    "modelOptions": { "timestamps": "word" }
                },
                "diarization": { "enabled": true }
            })
        );
    }

    #[test]
    fn meeting_terms_go_in_the_phrase_list_for_every_model() {
        let params = |model: Option<&str>, keywords: &[&str]| ListenParams {
            model: model.map(str::to_string),
            keywords: keywords.iter().map(|keyword| keyword.to_string()).collect(),
            ..ListenParams::default()
        };
        let terms = &["Anarlog", "  Q4 roadmap ", " "];

        for model in [None, Some("fast-transcription"), Some("MAI-Transcribe-2.5")] {
            assert_eq!(
                transcription_definition(&params(model, terms))["phraseList"],
                serde_json::json!({ "phrases": ["Anarlog", "Q4 roadmap"] }),
                "model: {model:?}"
            );
            assert!(
                transcription_definition(&params(model, &[" "]))
                    .get("phraseList")
                    .is_none(),
                "model: {model:?}"
            );
        }

        let many: Vec<String> = (0..AZURE_MAX_PHRASES + 10)
            .map(|index| format!("term {index}"))
            .collect();
        let definition = transcription_definition(&ListenParams {
            keywords: many,
            ..ListenParams::default()
        });
        assert_eq!(
            definition["phraseList"]["phrases"].as_array().map(Vec::len),
            Some(AZURE_MAX_PHRASES)
        );
    }

    #[test]
    fn phrase_list_stays_within_each_models_budget() {
        let phrase_count = |model: &str, keywords: Vec<String>| {
            transcription_definition(&ListenParams {
                model: Some(model.to_string()),
                keywords,
                ..ListenParams::default()
            })["phraseList"]["phrases"]
                .as_array()
                .map(Vec::len)
        };
        let short: Vec<String> = (0..201).map(|index| format!("term {index}")).collect();
        assert_eq!(
            phrase_count("MAI-Transcribe-2", short.clone()),
            Some(MAI_TRANSCRIBE_2_MAX_PHRASES)
        );
        assert_eq!(phrase_count("MAI-Transcribe-2.5", short), Some(201));

        let long = "word ".repeat(MAI_TRANSCRIBE_MAX_PHRASE_WORDS / 2);
        assert_eq!(
            phrase_count("MAI-Transcribe-2.5", vec![long.clone(), long.clone(), long]),
            Some(2)
        );
    }

    #[test]
    fn max_speakers_clamps_to_azure_range() {
        assert_eq!(
            azure_max_speakers(&ListenParams {
                num_speakers: Some(1),
                ..ListenParams::default()
            }),
            AZURE_MIN_SPEAKERS
        );
        assert_eq!(
            azure_max_speakers(&ListenParams {
                max_speakers: Some(100),
                ..ListenParams::default()
            }),
            AZURE_MAX_SPEAKERS
        );
        assert_eq!(
            azure_max_speakers(&ListenParams {
                num_speakers: Some(4),
                ..ListenParams::default()
            }),
            4
        );
    }
}
