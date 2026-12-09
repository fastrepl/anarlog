//! Fixtures and checks every engine must pass, run through [`crate::run`]. They catch an engine
//! that returns nothing, or too little, for audio that has speech.

use crate::{Engine, TARGET_SAMPLE_RATE, Timing, run};

/// The last transcribed word may end this much before the reference's last word.
const TAIL_TOLERANCE_SECONDS: f64 = 2.0;

pub struct Fixture {
    pub name: &'static str,
    pub samples: Vec<f32>,
    /// Reference words, timed in seconds from the start of the fixture.
    pub reference: Vec<Timing>,
}

enum Part {
    Silence(f64),
    Speech(f64, f64),
}

/// H1, H3 and H4 from the FAS-425 design, cut from `anlg_data::english_1`.
pub fn fixtures() -> Vec<Fixture> {
    use Part::{Silence, Speech};

    vec![
        fixture(
            "h1_speech_silence_speech",
            &[Speech(10.0, 30.0), Silence(90.0), Speech(40.0, 60.0)],
        ),
        // Speech fills the last 8 s of each 29.5 s window, where a model that drops the tail of
        // its input loses it.
        fixture(
            "h3_speech_at_window_ends",
            &[
                Silence(21.5),
                Speech(10.0, 18.0),
                Silence(21.5),
                Speech(30.0, 38.0),
            ],
        ),
        fixture("h4_speech_29_5s", &[Speech(3.0, 32.5)]),
        fixture("h4_speech_30s", &[Speech(3.0, 33.0)]),
        fixture("h4_speech_60s", &[Speech(3.0, 63.0)]),
        fixture("h4_speech_61s", &[Speech(3.0, 64.0)]),
    ]
}

/// Runs `engine` over `fixture` and returns every problem found: a window that lost speech, text
/// that stops before the speech does, timings out of order or past the audio, or a word error
/// rate above `max_wer`.
pub fn check(
    engine: &mut dyn Engine,
    fixture: &Fixture,
    language: Option<&str>,
    max_wer: f64,
) -> Vec<String> {
    let transcript = match run(engine, &fixture.samples, language) {
        Ok(transcript) => transcript,
        Err(error) => return vec![format!("speech detection failed: {error}")],
    };
    let mut problems = transcript
        .coverage
        .windows
        .iter()
        .filter(|window| window.status.is_lost())
        .map(|window| {
            format!(
                "{:.1}-{:.1} s: {:?} with {:.1} s of speech",
                window.start, window.end, window.status, window.speech_seconds
            )
        })
        .collect::<Vec<_>>();

    let timings = transcript
        .segments
        .iter()
        .flat_map(|segment| &segment.timings)
        .collect::<Vec<_>>();
    if let (Some(last), Some(reference)) = (
        timings.iter().map(|timing| timing.end).reduce(f64::max),
        fixture.reference.last(),
    ) && last < reference.end - TAIL_TOLERANCE_SECONDS
    {
        problems.push(format!(
            "text ends at {last:.1} s but speech runs to {:.1} s",
            reference.end
        ));
    }

    let mut previous_start = 0.0;
    'segments: for segment in &transcript.segments {
        for timing in &segment.timings {
            if timing.start < previous_start - 0.5
                || timing.end < timing.start
                || timing.start < segment.start - 0.5
                || timing.end > segment.end + 0.5
            {
                problems.push(format!(
                    "{:?} at {:.1}-{:.1} s is out of order or outside its {:.1}-{:.1} s window",
                    timing.text, timing.start, timing.end, segment.start, segment.end
                ));
                break 'segments;
            }
            previous_start = timing.start;
        }
    }

    let reference = fixture
        .reference
        .iter()
        .map(|word| word.text.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    let wer = word_error_rate(&reference, &transcript.text());
    if wer > max_wer {
        problems.push(format!("word error rate {wer:.2} is above {max_wer:.2}"));
    }

    problems
}

/// Word-level edit distance over the reference length, ignoring case and punctuation.
pub fn word_error_rate(reference: &str, hypothesis: &str) -> f64 {
    let reference = words(reference);
    let hypothesis = words(hypothesis);
    if reference.is_empty() {
        return if hypothesis.is_empty() { 0.0 } else { 1.0 };
    }

    let mut previous = (0..=hypothesis.len()).collect::<Vec<_>>();
    for (i, reference_word) in reference.iter().enumerate() {
        let mut current = vec![i + 1; hypothesis.len() + 1];
        for (j, hypothesis_word) in hypothesis.iter().enumerate() {
            let substitution = previous[j] + usize::from(reference_word != hypothesis_word);
            current[j + 1] = substitution.min(previous[j + 1] + 1).min(current[j] + 1);
        }
        previous = current;
    }
    previous[hypothesis.len()] as f64 / reference.len() as f64
}

fn words(text: &str) -> Vec<String> {
    text.to_lowercase()
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '\'' {
                c
            } else {
                ' '
            }
        })
        .collect::<String>()
        .split_whitespace()
        .map(str::to_string)
        .collect()
}

fn fixture(name: &'static str, parts: &[Part]) -> Fixture {
    let audio = english_1_audio();
    let words = english_1_words();
    let mut samples = Vec::new();
    let mut reference = Vec::new();

    for part in parts {
        let offset = samples.len() as f64 / TARGET_SAMPLE_RATE as f64;
        match *part {
            Part::Silence(seconds) => samples.extend(vec![0.0; sample_index(seconds)]),
            Part::Speech(from, to) => {
                samples.extend_from_slice(&audio[sample_index(from)..sample_index(to)]);
                reference.extend(
                    words
                        .iter()
                        .filter(|word| (from..to).contains(&((word.start + word.end) / 2.0)))
                        .map(|word| Timing {
                            text: word.text.clone(),
                            start: offset + word.start - from,
                            end: offset + word.end - from,
                        }),
                );
            }
        }
    }

    Fixture {
        name,
        samples,
        reference,
    }
}

fn sample_index(seconds: f64) -> usize {
    (seconds * TARGET_SAMPLE_RATE as f64).round() as usize
}

fn english_1_audio() -> Vec<f32> {
    anlg_data::english_1::AUDIO
        .chunks_exact(2)
        .map(|sample| f32::from(i16::from_le_bytes([sample[0], sample[1]])) / 32768.0)
        .collect()
}

fn english_1_words() -> Vec<Timing> {
    let words: Vec<serde_json::Value> =
        serde_json::from_str(anlg_data::english_1::TRANSCRIPTION_JSON).expect("english_1 words");
    words
        .iter()
        .map(|word| Timing {
            text: word["text"].as_str().unwrap_or_default().trim().to_string(),
            start: word["start"].as_f64().unwrap_or_default() / 1000.0,
            end: word["end"].as_f64().unwrap_or_default() / 1000.0,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{EngineError, Window, WindowText};

    const PARAKEET_WINDOW: usize = TARGET_SAMPLE_RATE as usize * 59 / 2;

    /// Returns the fixture's reference words for each window, optionally losing some of them.
    struct Scripted {
        words: Vec<Timing>,
        windows: usize,
        drop_tail_seconds: f64,
        empty_window: Option<usize>,
        timing_shift_seconds: f64,
    }

    impl Scripted {
        fn new(fixture: &Fixture) -> Self {
            Self {
                words: fixture.reference.clone(),
                windows: 0,
                drop_tail_seconds: 0.0,
                empty_window: None,
                timing_shift_seconds: 0.0,
            }
        }
    }

    impl Engine for Scripted {
        fn id(&self) -> &str {
            "test/scripted"
        }

        fn max_window_samples(&self) -> usize {
            PARAKEET_WINDOW
        }

        fn transcribe_window(&mut self, window: Window<'_>) -> Result<WindowText, EngineError> {
            let index = self.windows;
            self.windows += 1;
            if self.empty_window == Some(index) {
                return Ok(WindowText::default());
            }
            let start = (index * PARAKEET_WINDOW) as f64 / TARGET_SAMPLE_RATE as f64;
            let end = start + window.samples.len() as f64 / TARGET_SAMPLE_RATE as f64;
            let timings = self
                .words
                .iter()
                .filter(|word| {
                    let middle = (word.start + word.end) / 2.0;
                    middle >= start && middle < end - self.drop_tail_seconds
                })
                .map(|word| Timing {
                    text: word.text.clone(),
                    start: word.start - start + self.timing_shift_seconds,
                    end: word.end - start + self.timing_shift_seconds,
                })
                .collect::<Vec<_>>();
            Ok(WindowText {
                text: timings
                    .iter()
                    .map(|timing| timing.text.as_str())
                    .collect::<Vec<_>>()
                    .join(" "),
                timings,
            })
        }
    }

    fn h3() -> Fixture {
        fixtures()
            .into_iter()
            .find(|fixture| fixture.name == "h3_speech_at_window_ends")
            .unwrap()
    }

    #[test]
    fn an_engine_that_returns_every_word_passes_every_fixture() {
        for fixture in fixtures() {
            assert!(!fixture.reference.is_empty(), "{}", fixture.name);
            let problems = check(&mut Scripted::new(&fixture), &fixture, None, 0.0);
            assert!(problems.is_empty(), "{}: {problems:?}", fixture.name);
        }
    }

    #[test]
    fn an_engine_that_drops_each_window_tail_fails_h3() {
        let fixture = h3();
        let mut engine = Scripted::new(&fixture);
        engine.drop_tail_seconds = 4.0;

        let problems = check(&mut engine, &fixture, None, 0.1);

        assert!(
            problems.iter().any(|problem| problem.contains("Truncated")),
            "{problems:?}"
        );
    }

    #[test]
    fn an_engine_that_returns_nothing_for_a_speech_window_fails_h3() {
        let fixture = h3();
        let mut engine = Scripted::new(&fixture);
        engine.empty_window = Some(1);

        let problems = check(&mut engine, &fixture, None, 1.0);

        assert!(
            problems
                .iter()
                .any(|problem| problem.starts_with("29.5-59.0 s: EmptyOnSpeech")),
            "{problems:?}"
        );
    }

    #[test]
    fn timings_past_their_window_fail_h3_even_inside_the_audio() {
        let fixture = h3();
        let mut engine = Scripted::new(&fixture);
        engine.timing_shift_seconds = 1.5;

        let problems = check(&mut engine, &fixture, None, 0.0);

        assert!(
            problems
                .iter()
                .any(|problem| problem.contains("outside its 0.0-29.5 s window")),
            "{problems:?}"
        );
    }

    #[test]
    fn word_error_rate_counts_edits_over_reference_words() {
        assert_eq!(word_error_rate("the cat sat", "The cat, sat."), 0.0);
        assert!((word_error_rate("the cat sat down", "the dog sat") - 0.5).abs() < 1e-9);
    }
}
