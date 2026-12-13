use std::error::Error as StdError;

use anlg_template_app::{
    Template, TranscriptPatchSystem, TranscriptPatchUser, render as render_template,
};
use json_patch::Patch;
use serde::{Deserialize, Serialize};

use crate::FinalizedWord;

#[derive(Debug, Clone, Default)]
pub struct TranscriptPostprocessor {
    language: Option<String>,
}

#[derive(Debug, Clone)]
pub struct TranscriptPostprocessorRequest {
    pub transcript_json: String,
    pub system_prompt: String,
    pub user_prompt: String,
}

#[derive(Debug, Clone)]
pub struct TranscriptPostprocessorResult {
    pub patch: Patch,
    pub corrected_words: Vec<FinalizedWord>,
    pub raw_response: String,
}

#[derive(Debug, thiserror::Error)]
pub enum TranscriptPostprocessorError {
    #[error(transparent)]
    Template(#[from] anlg_template_app::Error),
    #[error("transcript patch runner failed")]
    Runner(#[source] Box<dyn StdError + Send + Sync>),
    #[error("failed to parse json patch response: {0}")]
    InvalidJson(serde_json::Error),
    #[error("failed to serialize transcript document: {0}")]
    SerializeDocument(serde_json::Error),
    #[error("failed to deserialize patched transcript document: {0}")]
    DeserializeDocument(serde_json::Error),
    #[error("failed to apply json patch: {0}")]
    ApplyPatch(#[from] json_patch::PatchError),
    #[error("patched transcript changed word count from {expected} to {actual}")]
    WordCountChanged { expected: usize, actual: usize },
    #[error("patched transcript changed word id at index {index}")]
    WordIdChanged { index: usize },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct EditableTranscriptDocument {
    words: Vec<EditableWord>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct EditableWord {
    id: String,
    text: String,
}

impl TranscriptPostprocessor {
    pub fn new() -> Self {
        Self { language: None }
    }

    pub fn with_language(mut self, language: impl Into<String>) -> Self {
        self.language = Some(language.into());
        self
    }

    pub fn build_request(
        &self,
        words: &[FinalizedWord],
    ) -> Result<TranscriptPostprocessorRequest, TranscriptPostprocessorError> {
        let document = EditableTranscriptDocument::from_words(words);
        let transcript_json = serde_json::to_string_pretty(&document)
            .map_err(TranscriptPostprocessorError::SerializeDocument)?;
        let system_prompt =
            render_template(Template::TranscriptPatchSystem(TranscriptPatchSystem {
                language: self.language.clone(),
            }))?;
        let user_prompt = render_template(Template::TranscriptPatchUser(Box::new(
            TranscriptPatchUser {
                transcript_json: transcript_json.clone(),
            },
        )))?;

        Ok(TranscriptPostprocessorRequest {
            transcript_json,
            system_prompt,
            user_prompt,
        })
    }
}

impl EditableTranscriptDocument {
    fn from_words(words: &[FinalizedWord]) -> Self {
        Self {
            words: words
                .iter()
                .map(|word| EditableWord {
                    id: word.id.clone(),
                    text: word.text.clone(),
                })
                .collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::WordState;

    fn sample_words() -> Vec<FinalizedWord> {
        vec![
            FinalizedWord {
                id: "w1".to_string(),
                text: "helo".to_string(),
                start_ms: 0,
                end_ms: 100,
                channel: 0,
                state: WordState::Pending,
                speaker_index: None,
            },
            FinalizedWord {
                id: "w2".to_string(),
                text: "wrld".to_string(),
                start_ms: 100,
                end_ms: 200,
                channel: 0,
                state: WordState::Pending,
                speaker_index: None,
            },
        ]
    }

    #[test]
    fn builds_transport_agnostic_request() {
        let request = TranscriptPostprocessor::new()
            .with_language("ko")
            .build_request(&sample_words())
            .unwrap();

        assert!(request.system_prompt.contains("Korean"));
        assert!(request.user_prompt.contains("\"words\""));
        assert!(request.transcript_json.contains("\"helo\""));
    }
}
