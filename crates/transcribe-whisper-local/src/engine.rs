use std::path::Path;

use anlg_transcribe_core::{Engine, EngineError, TARGET_SAMPLE_RATE, Timing, Window, WindowText};

use crate::service::{build_model_with_languages, load_model};

/// The batch service's speech chunks are at most 25 s.
const MAX_WINDOW_SAMPLES: usize = TARGET_SAMPLE_RATE as usize * 25;

/// whisper.cpp behind the transcription engine contract in `transcribe-core`, loaded in
/// process. The local server doesn't route through it yet; the conformance checks do.
pub struct WhisperEngine {
    model: anlg_whisper_local::Whisper,
}

impl WhisperEngine {
    pub fn new(
        model_path: &Path,
        languages: Vec<anlg_whisper::Language>,
    ) -> Result<Self, crate::Error> {
        let loaded = load_model(model_path)?;
        Ok(Self {
            model: build_model_with_languages(&loaded, languages)?,
        })
    }
}

impl Engine for WhisperEngine {
    fn id(&self) -> &str {
        "whispercpp"
    }

    fn max_window_samples(&self) -> usize {
        MAX_WINDOW_SAMPLES
    }

    fn transcribe_window(&mut self, window: Window<'_>) -> Result<WindowText, EngineError> {
        let segments = self
            .model
            .transcribe(window.samples)
            .map_err(|error| EngineError(error.to_string()))?;
        let timings = segments
            .iter()
            .map(|segment| Timing {
                text: segment.text().trim().to_string(),
                start: segment.start,
                end: segment.end,
            })
            .filter(|timing| !timing.text.is_empty())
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

#[cfg(test)]
mod tests {
    use anlg_transcribe_core::conformance::{check, fixtures};

    use super::*;

    #[test]
    #[ignore = "needs a whisper.cpp model at ANARLOG_WHISPER_MODEL; FAS-425"]
    fn whisper_returns_every_window_of_speech() {
        let model = std::env::var("ANARLOG_WHISPER_MODEL").expect("ANARLOG_WHISPER_MODEL");
        let mut engine =
            WhisperEngine::new(Path::new(&model), vec![anlg_whisper::Language::En]).unwrap();
        for fixture in fixtures() {
            let problems = check(&mut engine, &fixture, Some("en"), 0.3);
            assert!(problems.is_empty(), "{}: {problems:?}", fixture.name);
        }
    }
}
