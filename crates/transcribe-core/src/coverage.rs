/// A window with at least this much detected speech that returns no words lost audio.
pub const EMPTY_ON_SPEECH_MIN_SECONDS: f64 = 3.0;
/// Text that ends this long before detected speech ends lost the window's tail.
const TRUNCATED_TAIL_SECONDS: f64 = 3.0;
/// Below this many letters or digits per second of speech, text is too short for its audio.
const TRUNCATED_MIN_CHARS_PER_SPEECH_SECOND: f64 = 1.0;
const TRUNCATED_RATE_MIN_SPEECH_SECONDS: f64 = 5.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowStatus {
    Ok,
    Silent,
    EmptyOnSpeech,
    Truncated,
    Failed,
}

impl WindowStatus {
    /// Whether the window lost speech that the transcript should have.
    pub fn is_lost(self) -> bool {
        matches!(self, Self::EmptyOnSpeech | Self::Truncated | Self::Failed)
    }
}

/// One window of a channel. Times are seconds from the start of the channel.
#[derive(Debug, Clone, PartialEq)]
pub struct WindowCoverage {
    pub start: f64,
    pub end: f64,
    pub speech_seconds: f64,
    pub speech_end: Option<f64>,
    pub words: usize,
    pub last_timing_end: Option<f64>,
    pub status: WindowStatus,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Complete,
    Partial,
    Failed,
}

/// How much of a channel's audio its transcript covers, window by window.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Coverage {
    pub windows: Vec<WindowCoverage>,
}

impl Coverage {
    pub fn count(&self, status: WindowStatus) -> usize {
        self.windows
            .iter()
            .filter(|window| window.status == status)
            .count()
    }

    pub fn verdict(&self) -> Verdict {
        if !self.windows.iter().any(|window| window.status.is_lost()) {
            Verdict::Complete
        } else if self
            .windows
            .iter()
            .any(|window| window.status == WindowStatus::Ok)
        {
            Verdict::Partial
        } else {
            Verdict::Failed
        }
    }

    /// The spans of the channel whose speech the transcript lost.
    pub fn gaps(&self) -> impl Iterator<Item = (f64, f64)> + '_ {
        self.windows
            .iter()
            .filter(|window| window.status.is_lost())
            .map(|window| (window.start, window.end))
    }

    pub fn counts(&self) -> CoverageCounts {
        let mut counts = CoverageCounts::default();
        for window in &self.windows {
            counts.add(window.status);
        }
        counts
    }
}

/// Window counts by status: what coverage reports carry, without text, times or audio.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CoverageCounts {
    pub windows: usize,
    pub silent: usize,
    pub empty_on_speech: usize,
    pub truncated: usize,
    pub failed: usize,
}

impl CoverageCounts {
    pub fn add(&mut self, status: WindowStatus) {
        self.windows += 1;
        match status {
            WindowStatus::Ok => {}
            WindowStatus::Silent => self.silent += 1,
            WindowStatus::EmptyOnSpeech => self.empty_on_speech += 1,
            WindowStatus::Truncated => self.truncated += 1,
            WindowStatus::Failed => self.failed += 1,
        }
    }

    pub fn merge(&mut self, other: Self) {
        self.windows += other.windows;
        self.silent += other.silent;
        self.empty_on_speech += other.empty_on_speech;
        self.truncated += other.truncated;
        self.failed += other.failed;
    }

    pub fn lost(&self) -> usize {
        self.empty_on_speech + self.truncated + self.failed
    }

    /// The share of windows with speech whose speech the transcript kept, or `None` when no
    /// window had speech.
    pub fn ratio(&self) -> Option<f64> {
        let speech = self.windows - self.silent;
        (speech > 0).then(|| (speech - self.lost()) as f64 / speech as f64)
    }
}

/// Whether a window's detected speech can change how a window without timings classifies:
/// text with at least one letter or digit per second of the whole window can't fall below the
/// rate, so it's `Ok` whatever the speech.
pub fn needs_speech(text: &str, window_seconds: f64) -> bool {
    let chars = text.chars().filter(|c| c.is_alphanumeric()).count() as f64;
    chars < window_seconds * TRUNCATED_MIN_CHARS_PER_SPEECH_SECOND
}

/// Classifies one transcribed window. `transcribed` is false when the engine failed;
/// `speech_end` and `last_timing_end` are seconds from the start of the window.
pub fn classify_window(
    transcribed: bool,
    text: &str,
    speech_seconds: f64,
    speech_end: Option<f64>,
    last_timing_end: Option<f64>,
) -> WindowStatus {
    if !transcribed {
        return WindowStatus::Failed;
    }
    if text.trim().is_empty() {
        return if speech_seconds >= EMPTY_ON_SPEECH_MIN_SECONDS {
            WindowStatus::EmptyOnSpeech
        } else {
            WindowStatus::Silent
        };
    }
    if let (Some(speech_end), Some(last_timing_end)) = (speech_end, last_timing_end)
        && last_timing_end < speech_end - TRUNCATED_TAIL_SECONDS
    {
        return WindowStatus::Truncated;
    }
    let chars = text.chars().filter(|c| c.is_alphanumeric()).count() as f64;
    if speech_seconds >= TRUNCATED_RATE_MIN_SPEECH_SECONDS
        && chars / speech_seconds < TRUNCATED_MIN_CHARS_PER_SPEECH_SECOND
    {
        return WindowStatus::Truncated;
    }
    WindowStatus::Ok
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_or_short_text_over_speech_is_lost_not_silent() {
        let cases = [
            (true, "", 0.5, None, None, WindowStatus::Silent),
            (
                true,
                " ",
                4.0,
                Some(20.0),
                None,
                WindowStatus::EmptyOnSpeech,
            ),
            (false, "", 4.0, Some(20.0), None, WindowStatus::Failed),
            (
                true,
                "hello there",
                4.0,
                Some(29.0),
                Some(20.0),
                WindowStatus::Truncated,
            ),
            (true, "hi", 20.0, Some(29.0), None, WindowStatus::Truncated),
            (
                true,
                "hello there",
                4.0,
                Some(29.0),
                Some(28.0),
                WindowStatus::Ok,
            ),
        ];

        for (transcribed, text, speech, speech_end, last_end, status) in cases {
            assert_eq!(
                classify_window(transcribed, text, speech, speech_end, last_end),
                status,
                "{text:?} with {speech} s of speech"
            );
        }
    }
}
