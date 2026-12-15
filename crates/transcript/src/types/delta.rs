use super::word::{FinalizedWord, PartialWord};

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct TranscriptDelta {
    pub new_words: Vec<FinalizedWord>,
    pub replaced_ids: Vec<String>,
    pub partials: Vec<PartialWord>,
}

impl TranscriptDelta {
    pub fn is_empty(&self) -> bool {
        self.new_words.is_empty() && self.replaced_ids.is_empty() && self.partials.is_empty()
    }
}
