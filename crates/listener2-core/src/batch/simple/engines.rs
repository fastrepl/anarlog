//! The on-device batch engines behind the transcription engine contract in `transcribe-core`.
//! The batch pipeline doesn't route through these yet; the conformance checks do.

use anlg_transcribe_core::{Engine, EngineError, Timing, Window, WindowText};

use super::local::{
    SoniqoChunkStrategy, soniqo_chunk_strategy, soniqo_language_hint, transcribe_soniqo_samples,
};

/// Speech-aware Soniqo models get the same 25 s ceiling as other speech chunks.
const SONIQO_SPEECH_AWARE_MAX_WINDOW_SAMPLES: usize =
    anlg_transcribe_core::TARGET_SAMPLE_RATE as usize * 25;

pub struct SoniqoEngine {
    model: anlg_transcribe_soniqo::SoniqoModel,
    id: String,
}

impl SoniqoEngine {
    pub fn new(model: anlg_transcribe_soniqo::SoniqoModel) -> Self {
        let model = model.batch_model();
        Self {
            model,
            id: format!("soniqo/{model}"),
        }
    }
}

impl Engine for SoniqoEngine {
    fn id(&self) -> &str {
        &self.id
    }

    fn max_window_samples(&self) -> usize {
        match soniqo_chunk_strategy(self.model) {
            SoniqoChunkStrategy::Fixed { max_samples } => max_samples,
            SoniqoChunkStrategy::SpeechAware => SONIQO_SPEECH_AWARE_MAX_WINDOW_SAMPLES,
        }
    }

    fn transcribe_window(&mut self, window: Window<'_>) -> Result<WindowText, EngineError> {
        let language = soniqo_language_hint(window.language);
        let transcript = transcribe_soniqo_samples(self.model, window.samples, language.as_deref())
            .map_err(EngineError)?;
        Ok(WindowText {
            text: transcript.text,
            timings: transcript
                .chunks
                .into_iter()
                .map(|chunk| Timing {
                    text: chunk.text,
                    start: chunk.start_seconds,
                    end: chunk.start_seconds + chunk.duration_seconds,
                })
                .collect(),
        })
    }
}

pub struct AppleSpeechEngine {
    locale: String,
}

impl AppleSpeechEngine {
    pub fn new(locale: impl Into<String>) -> Self {
        Self {
            locale: locale.into(),
        }
    }
}

impl Engine for AppleSpeechEngine {
    fn id(&self) -> &str {
        "apple/speech"
    }

    /// SpeechAnalyzer takes a whole channel; the batch path hands it one.
    fn max_window_samples(&self) -> usize {
        usize::MAX
    }

    fn transcribe_window(&mut self, window: Window<'_>) -> Result<WindowText, EngineError> {
        let transcript =
            anlg_transcribe_speechanalyzer::transcribe_samples(window.samples, &self.locale)
                .map_err(|error| EngineError(error.to_string()))?;
        Ok(WindowText {
            text: transcript.text,
            timings: transcript
                .words
                .into_iter()
                .map(|word| Timing {
                    text: word.text,
                    start: word.start,
                    end: word.end,
                })
                .collect(),
        })
    }
}

#[cfg(test)]
mod tests {
    use anlg_transcribe_core::conformance::{check, fixtures};

    use super::*;

    fn assert_conforms(engine: &mut dyn Engine, max_wer: f64) {
        for fixture in fixtures() {
            let problems = check(engine, &fixture, Some("en"), max_wer);
            assert!(
                problems.is_empty(),
                "{} on {}: {problems:?}",
                engine.id(),
                fixture.name
            );
        }
    }

    #[test]
    #[ignore = "needs Apple Silicon and the downloaded Parakeet model; FAS-425"]
    fn parakeet_batch_returns_every_window_of_speech() {
        assert_conforms(
            &mut SoniqoEngine::new(anlg_transcribe_soniqo::SoniqoModel::ParakeetBatch),
            0.25,
        );
    }

    #[test]
    #[ignore = "needs macOS 26 with Apple Speech's en-US assets installed; FAS-425"]
    fn apple_speech_returns_every_window_of_speech() {
        assert_conforms(&mut AppleSpeechEngine::new("en-US"), 0.25);
    }
}
