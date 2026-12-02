use super::types::{FinalizedWord, PartialWord, RawWord, WordState};
use super::words::{dedup, finalize_words, stitch, to_partial};

pub(super) const MAX_PARTIAL_WORDS: usize = 512;
pub(super) const MAX_PARTIAL_TEXT_BYTES: usize = 128 * 1024;
const MAX_PARTIAL_WINDOW_MS: i64 = 2 * 60 * 1000;

struct PendingCommit {
    segment_index: Option<u64>,
    commit_id: Option<u64>,
    resolved_until_ms: i64,
    words: Vec<RawWord>,
}

impl PendingCommit {
    fn start_ms(&self) -> i64 {
        self.words.first().map_or(0, |word| word.start_ms)
    }

    fn end_ms(&self) -> i64 {
        self.words.last().map_or(0, |word| word.end_ms)
    }

    fn text_bytes(&self) -> usize {
        self.words.iter().map(|word| word.text.len()).sum()
    }
}

pub(super) struct ChannelState {
    watermark: i64,
    partial_watermark: i64,
    resume_boundary: i64,
    held: Option<RawWord>,
    partials: Vec<RawWord>,
    pending_committed: Vec<PendingCommit>,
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
            pending_committed: Vec::new(),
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
        for pending in &mut self.pending_committed {
            pending
                .words
                .retain(|word| word.end_ms <= start_ms || word.start_ms >= end_ms);
        }
        self.pending_committed
            .retain(|pending| !pending.words.is_empty());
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
        segment_index: Option<u64>,
        pending_commit_id: Option<u64>,
    ) -> Vec<FinalizedWord> {
        let matched_resolved_until = self
            .pending_committed
            .iter()
            .filter(|pending| {
                (pending_commit_id.is_some() && pending.commit_id == pending_commit_id)
                    || matches!(
                        (segment_index, pending.segment_index),
                        (Some(final_idx), Some(pending_idx)) if pending_idx == final_idx
                    )
            })
            .map(|pending| pending.resolved_until_ms)
            .max();
        let has_exact_pending_match = matched_resolved_until.is_some();
        // An exact replacement final supersedes an un-emitted pending commit, so it must not be
        // clipped by an unrelated earlier final's watermark, while still excluding any prefix of
        // that commit already resolved by an earlier overlapping final (and `resume_boundary`).
        let dedup_watermark = matched_resolved_until.unwrap_or(self.watermark);
        let new_words = dedup(words, dedup_watermark, self.resume_boundary);
        if new_words.is_empty() {
            return vec![];
        }

        self.provisional_partials.clear();

        let final_start = new_words.first().map_or(0, |w| w.start_ms);
        let final_end = new_words.last().map_or(0, |w| w.end_ms);

        let mut pre_committed = Vec::new();
        let mut remaining_committed = Vec::new();
        for pending in std::mem::take(&mut self.pending_committed) {
            if pending_commit_id.is_some() && pending.commit_id == pending_commit_id {
                // Exact pending-commit replacement: discard even if timestamps shifted.
                continue;
            }
            match (segment_index, pending.segment_index) {
                (Some(final_idx), Some(pending_idx)) if pending_idx == final_idx => {
                    // Exact segment replacement: discard even if timestamps shifted.
                }
                (Some(final_idx), Some(pending_idx)) if pending_idx > final_idx => {
                    remaining_committed.push(pending);
                }
                _ if has_exact_pending_match
                    || segment_index.is_some()
                    || pending.segment_index.is_some() =>
                {
                    // Distinct commit (either this final already matched another pending commit or
                    // carries/faces a provider segment identity): never split or discard on overlap.
                    if pending.end_ms() <= final_start {
                        pre_committed.extend(pending.words);
                    } else {
                        remaining_committed.push(pending);
                    }
                }
                _ => {
                    let mut before = Vec::new();
                    let mut after = Vec::new();
                    let mut trimmed_until = pending.resolved_until_ms;
                    let mut trimmed = false;
                    for word in pending.words {
                        if word.end_ms <= final_start {
                            trimmed_until = trimmed_until.max(word.end_ms);
                            trimmed = true;
                            before.push(word);
                        } else if word.start_ms >= final_end {
                            after.push(word);
                        } else {
                            trimmed_until = trimmed_until.max(word.end_ms);
                            trimmed = true;
                        }
                    }
                    if trimmed {
                        trimmed_until = trimmed_until.max(final_end);
                    }
                    pre_committed.extend(before);
                    if !after.is_empty() {
                        remaining_committed.push(PendingCommit {
                            segment_index: pending.segment_index,
                            commit_id: pending.commit_id,
                            resolved_until_ms: trimmed_until,
                            words: after,
                        });
                    }
                }
            }
        }
        self.pending_committed = remaining_committed;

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
        self.watermark = self.watermark.max(final_end);

        let mut to_finalize: Vec<RawWord> = pre_final;
        to_finalize.extend(pre_committed);
        to_finalize.sort_by_key(|word| (word.start_ms, word.end_ms));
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

    /// Store committed timed words that are awaiting final enrichment (such as
    /// speaker diarization). They stay replaceable while the stream is open,
    /// are promoted if the buffer overflows, and are flushed at checkpoint/stop
    /// if no final replacement arrives.
    pub(super) fn apply_pending_commit(
        &mut self,
        words: Vec<RawWord>,
        segment_index: Option<u64>,
        commit_id: Option<u64>,
    ) -> Vec<FinalizedWord> {
        let mut words = dedup(words, self.watermark, self.resume_boundary);
        if words.is_empty() {
            return vec![];
        }

        self.provisional_partials.clear();
        words.sort_by_key(|word| (word.start_ms, word.end_ms));
        let first_start = words.first().map_or(0, |word| word.start_ms);
        let last_end = words.last().map_or(0, |word| word.end_ms);

        if let Some(id) = commit_id {
            self.pending_committed
                .retain(|pending| pending.commit_id != Some(id));
        }
        if let Some(idx) = segment_index {
            self.pending_committed
                .retain(|pending| pending.segment_index != Some(idx));
        } else {
            self.pending_committed.retain(|pending| {
                pending.segment_index.is_some()
                    || pending.end_ms() <= first_start
                    || pending.start_ms() >= last_end
            });
        }
        self.pending_committed.push(PendingCommit {
            segment_index,
            commit_id,
            resolved_until_ms: 0,
            words,
        });
        self.pending_committed
            .sort_by_key(|pending| (pending.start_ms(), pending.segment_index, pending.commit_id));

        let mut emitted = Vec::new();
        loop {
            let latest_end = self
                .pending_committed
                .iter()
                .map(PendingCommit::end_ms)
                .max()
                .unwrap_or(0);
            let age_cutoff = latest_end.saturating_sub(MAX_PARTIAL_WINDOW_MS);
            let total_words = usize::from(self.held.is_some())
                + self.partials.len()
                + self.pending_committed_word_count();
            let total_bytes = self.held.as_ref().map_or(0, |word| word.text.len())
                + self
                    .partials
                    .iter()
                    .map(|word| word.text.len())
                    .sum::<usize>()
                + self.pending_committed_text_bytes();
            let oldest_expired = self
                .pending_committed
                .first()
                .is_some_and(|pending| pending.end_ms() <= age_cutoff);
            let over_budget =
                total_words > MAX_PARTIAL_WORDS || total_bytes > MAX_PARTIAL_TEXT_BYTES;
            if !(oldest_expired || over_budget) || self.pending_committed.is_empty() {
                break;
            }
            let overflow = self.pending_committed.remove(0);
            let overflow_end = overflow.end_ms();
            self.watermark = self.watermark.max(overflow_end);
            emitted.extend(self.held.take());
            emitted.extend(overflow.words);
        }

        if emitted.is_empty() {
            vec![]
        } else {
            finalize_words(emitted, WordState::Final)
        }
    }

    pub(super) fn clear_provisional_partials(&mut self) -> bool {
        if self.provisional_partials.is_empty() {
            return false;
        }
        self.provisional_partials.clear();
        true
    }

    /// Replace the channel's provisional partial snapshot without promoting
    /// words to final or advancing any watermark.
    pub(super) fn apply_provisional_partial(&mut self, words: Vec<RawWord>) {
        let mut words = dedup(words, self.watermark, self.resume_boundary);
        if words.is_empty() {
            self.provisional_partials.clear();
            return;
        }

        words.sort_by_key(|word| (word.start_ms, word.end_ms));
        let reserved_words = usize::from(self.held.is_some())
            + self.partials.len()
            + self.pending_committed_word_count();
        let reserved_bytes = self.held.as_ref().map_or(0, |word| word.text.len())
            + self
                .partials
                .iter()
                .map(|word| word.text.len())
                .sum::<usize>()
            + self.pending_committed_text_bytes();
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
    /// The held word and any unmatched pending-commit words are always promoted.
    /// Remaining partials are promoted as final (they survived the session without
    /// being superseded). Provisional snapshot partials are always discarded.
    pub(super) fn drain(&mut self) -> Vec<FinalizedWord> {
        let mut raw: Vec<RawWord> = self.held.take().into_iter().collect();
        self.provisional_partials.clear();
        let mut tail = std::mem::take(&mut self.partials);
        for pending in std::mem::take(&mut self.pending_committed) {
            tail.extend(pending.words);
        }
        tail.sort_by_key(|word| (word.start_ms, word.end_ms));
        raw.extend(tail);
        finalize_words(raw, WordState::Final)
    }

    pub(super) fn drain_final_words(&mut self) -> Vec<FinalizedWord> {
        let mut raw: Vec<RawWord> = self.held.take().into_iter().collect();
        for pending in std::mem::take(&mut self.pending_committed) {
            raw.extend(pending.words);
        }
        self.partials.clear();
        self.provisional_partials.clear();
        finalize_words(raw, WordState::Final)
    }

    pub(super) fn current_partials(&self) -> impl Iterator<Item = PartialWord> + '_ {
        self.partials
            .iter()
            .chain(
                self.pending_committed
                    .iter()
                    .flat_map(|pending| pending.words.iter()),
            )
            .chain(self.provisional_partials.iter())
            .chain(self.held.iter())
            .map(to_partial)
    }

    fn pending_committed_word_count(&self) -> usize {
        self.pending_committed
            .iter()
            .map(|pending| pending.words.len())
            .sum()
    }

    fn pending_committed_text_bytes(&self) -> usize {
        self.pending_committed
            .iter()
            .map(PendingCommit::text_bytes)
            .sum()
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
