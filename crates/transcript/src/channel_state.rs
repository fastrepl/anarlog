use super::types::{FinalizedWord, PartialWord, RawWord, WordState};
use super::words::{dedup, finalize_words, stitch, to_partial};

pub(super) const MAX_PARTIAL_WORDS: usize = 512;
pub(super) const MAX_PARTIAL_TEXT_BYTES: usize = 128 * 1024;
const MAX_PARTIAL_WINDOW_MS: i64 = 2 * 60 * 1000;

pub(super) struct ChannelState {
    watermark: i64,
    partial_watermark: i64,
    resume_boundary: i64,
    held: Option<RawWord>,
    partials: Vec<RawWord>,
    provisional_partials: Vec<RawWord>,
}

impl ChannelState {
    pub(super) fn new() -> Self {
        Self {
            watermark: 0,
            partial_watermark: 0,
            resume_boundary: 0,
            held: None,
            partials: Vec::new(),
            provisional_partials: Vec::new(),
        }
    }

    /// Finalize everything pending and remember where delivery stopped, so a stream resumed over
    /// replayed audio does not emit the same words a second time.
    pub(super) fn checkpoint(&mut self, flush_partials: bool) -> Vec<FinalizedWord> {
        let delivered = if flush_partials {
            self.drain()
        } else {
            self.drain_final_words()
        };
        if let Some(end_ms) = delivered.iter().map(|word| word.end_ms).max() {
            self.watermark = self.watermark.max(end_ms);
        }
        self.resume_boundary = self.watermark;
        delivered
    }

    pub(super) fn clear_partials(&mut self, start_ms: i64, end_ms: i64) {
        self.partials
            .retain(|word| word.end_ms <= start_ms || word.start_ms >= end_ms);
        self.provisional_partials
            .retain(|word| word.end_ms <= start_ms || word.start_ms >= end_ms);
    }

    /// Process a confirmed final batch.
    ///
    /// When partial finalization is enabled, partials that end before this
    /// batch starts are promoted to final.
    /// Partials overlapping the final range are dropped.
    pub(super) fn apply_final(
        &mut self,
        words: Vec<RawWord>,
        state: WordState,
        finalize_partials: bool,
        stitch_final_words: bool,
    ) -> Vec<FinalizedWord> {
        let new_words = dedup(words, self.watermark, self.resume_boundary);
        if new_words.is_empty() {
            return vec![];
        }

        self.provisional_partials.clear();

        let final_start = new_words.first().map_or(0, |w| w.start_ms);
        let final_end = new_words.last().map_or(0, |w| w.end_ms);

        let partials = std::mem::take(&mut self.partials);
        let (pre_final, rest): (Vec<_>, Vec<_>) = if finalize_partials {
            partials.into_iter().partition(|w| w.end_ms <= final_start)
        } else {
            (Vec::new(), partials)
        };

        self.partials = rest
            .into_iter()
            .filter(|w| w.start_ms > final_end)
            .collect();
        self.watermark = final_end;

        let mut to_finalize: Vec<RawWord> = pre_final;
        if stitch_final_words {
            let (mut emitted, held) = stitch(self.held.take(), new_words);
            self.held = held;
            self.release_oversized_held(&mut emitted);
            to_finalize.extend(emitted);
        } else {
            to_finalize.extend(self.held.take());
            to_finalize.extend(new_words);
        }

        finalize_words(to_finalize, state)
    }

    /// Replace the channel's provisional partial snapshot without promoting
    /// words to final or advancing any watermark.
    pub(super) fn apply_provisional_partial(&mut self, words: Vec<RawWord>) {
        let mut words = dedup(words, self.watermark, self.resume_boundary);
        if words.is_empty() {
            return;
        }

        words.sort_by_key(|word| (word.start_ms, word.end_ms));
        let reserved_words = usize::from(self.held.is_some()) + self.partials.len();
        let reserved_bytes = self.held.as_ref().map_or(0, |word| word.text.len())
            + self
                .partials
                .iter()
                .map(|word| word.text.len())
                .sum::<usize>();
        let overflow_count =
            Self::bounded_overflow_prefix_len(&words, reserved_words, reserved_bytes);
        if overflow_count > 0 {
            words.drain(..overflow_count);
        }
        self.provisional_partials = words;
    }

    /// Update the partial buffer with a simple time-range replacement.
    ///
    /// Old preview words are promoted when partials are commit-worthy. For
    /// snapshot-only providers, they are discarded without advancing the
    /// finalized watermark so a later confirmed final can still replace them.
    pub(super) fn apply_partial(
        &mut self,
        words: Vec<RawWord>,
        finalize_partials: bool,
    ) -> Vec<FinalizedWord> {
        let words = dedup(
            words,
            self.watermark.max(self.partial_watermark),
            self.resume_boundary,
        );
        if words.is_empty() {
            return vec![];
        }

        self.provisional_partials.clear();

        let first_start = words.first().map_or(0, |w| w.start_ms);
        let last_end = words.last().map_or(0, |w| w.end_ms);

        let before = self
            .partials
            .iter()
            .filter(|w| w.end_ms <= first_start)
            .cloned();
        let after = self
            .partials
            .iter()
            .filter(|w| w.start_ms >= last_end)
            .cloned();

        self.partials = before.chain(words).chain(after).collect();
        self.partials
            .sort_by_key(|word| (word.start_ms, word.end_ms));

        let overflow_count = self.overflow_prefix_len();
        if overflow_count == 0 {
            return vec![];
        }

        if !finalize_partials {
            let overflow: Vec<RawWord> = self.partials.drain(..overflow_count).collect();
            let overflow_end = overflow
                .iter()
                .map(|word| word.end_ms)
                .max()
                .unwrap_or_default();
            self.partial_watermark = self.partial_watermark.max(overflow_end);
            return vec![];
        }

        let mut emitted = Vec::new();
        let mut overflow_count = overflow_count;
        while overflow_count > 0 {
            let overflow: Vec<RawWord> = self.partials.drain(..overflow_count).collect();
            let overflow_end = overflow
                .iter()
                .map(|word| word.end_ms)
                .max()
                .unwrap_or_default();
            self.watermark = self.watermark.max(overflow_end);

            let (newly_emitted, held) = stitch(self.held.take(), overflow);
            self.held = held;
            emitted.extend(newly_emitted);
            self.release_oversized_held(&mut emitted);
            overflow_count = self.overflow_prefix_len();
        }

        finalize_words(emitted, WordState::Final)
    }

    /// Drain remaining state at session end.
    ///
    /// The held word is always promoted. Remaining partials are promoted as
    /// final (they survived the session without being superseded). Provisional
    /// snapshot partials are always discarded.
    pub(super) fn drain(&mut self) -> Vec<FinalizedWord> {
        let mut raw: Vec<RawWord> = self.held.take().into_iter().collect();
        self.provisional_partials.clear();
        raw.extend(std::mem::take(&mut self.partials));
        finalize_words(raw, WordState::Final)
    }

    pub(super) fn drain_final_words(&mut self) -> Vec<FinalizedWord> {
        let raw: Vec<RawWord> = self.held.take().into_iter().collect();
        self.partials.clear();
        self.provisional_partials.clear();
        finalize_words(raw, WordState::Final)
    }

    pub(super) fn current_partials(&self) -> impl Iterator<Item = PartialWord> + '_ {
        self.partials
            .iter()
            .chain(self.provisional_partials.iter())
            .chain(self.held.iter())
            .map(to_partial)
    }

    fn overflow_prefix_len(&self) -> usize {
        Self::bounded_overflow_prefix_len(
            &self.partials,
            usize::from(self.held.is_some()),
            self.held.as_ref().map_or(0, |word| word.text.len()),
        )
    }

    fn bounded_overflow_prefix_len(
        words: &[RawWord],
        reserved_words: usize,
        reserved_bytes: usize,
    ) -> usize {
        let Some(latest_end) = words.iter().map(|word| word.end_ms).max() else {
            return 0;
        };
        let age_cutoff = latest_end.saturating_sub(MAX_PARTIAL_WINDOW_MS);
        let age_overflow = words
            .iter()
            .take_while(|word| word.end_ms <= age_cutoff)
            .count();
        let retained_word_limit = MAX_PARTIAL_WORDS.saturating_sub(reserved_words);
        let count_overflow = words.len().saturating_sub(retained_word_limit);

        let mut retained_bytes = reserved_bytes;
        let mut text_keep_from = words.len();
        for (index, word) in words.iter().enumerate().rev() {
            let next_bytes = retained_bytes.saturating_add(word.text.len());
            if next_bytes > MAX_PARTIAL_TEXT_BYTES {
                break;
            }
            retained_bytes = next_bytes;
            text_keep_from = index;
        }
        let text_overflow = text_keep_from;

        age_overflow.max(count_overflow).max(text_overflow)
    }

    fn release_oversized_held(&mut self, emitted: &mut Vec<RawWord>) {
        if self
            .held
            .as_ref()
            .is_some_and(|word| word.text.len() > MAX_PARTIAL_TEXT_BYTES)
        {
            emitted.extend(self.held.take());
        }
    }
}
