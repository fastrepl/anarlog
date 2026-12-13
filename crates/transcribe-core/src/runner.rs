use std::time::Duration;

use anlg_audio_chunking::{Chunker, SpeechChunker, SpeechChunkingConfig};

use crate::{
    Coverage, Engine, TARGET_SAMPLE_RATE, Timing, Window, WindowCoverage, classify_window,
};

const SPEECH_REDEMPTION_TIME: Duration = Duration::from_millis(150);

/// Transcribed text with times in seconds from the start of the channel.
#[derive(Debug, Clone, PartialEq)]
pub struct Segment {
    pub start: f64,
    pub end: f64,
    pub text: String,
    pub timings: Vec<Timing>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ChannelTranscript {
    pub segments: Vec<Segment>,
    pub coverage: Coverage,
}

impl ChannelTranscript {
    pub fn text(&self) -> String {
        self.segments
            .iter()
            .map(|segment| segment.text.as_str())
            .collect::<Vec<_>>()
            .join(" ")
    }
}

/// Transcribes one 16 kHz mono channel: splits it into the engine's windows, detects speech in
/// each, and records every window's coverage, so a window that heard speech but returned no or
/// too little text is reported rather than dropped.
pub fn run(
    engine: &mut dyn Engine,
    samples: &[f32],
    language: Option<&str>,
) -> Result<ChannelTranscript, anlg_audio_chunking::Error> {
    let window_samples = engine.max_window_samples().max(1);
    let mut transcript = ChannelTranscript::default();

    for (index, window) in samples.chunks(window_samples).enumerate() {
        let offset = seconds(index * window_samples);
        let speech = SpeechChunker::new(SpeechChunkingConfig::speech(SPEECH_REDEMPTION_TIME))?
            .chunk(window, TARGET_SAMPLE_RATE)?;
        let speech_seconds = speech
            .iter()
            .map(|chunk| seconds(chunk.sample_end - chunk.sample_start))
            .sum::<f64>();
        let speech_end = speech.last().map(|chunk| seconds(chunk.sample_end));

        let result = engine.transcribe_window(Window {
            samples: window,
            language,
        });
        if let Err(error) = &result {
            tracing::warn!(engine = engine.id(), window.index = index, %error, "engine_window_failed");
        }
        let text = result
            .as_ref()
            .map(|text| text.text.trim())
            .unwrap_or_default();
        let timings = result
            .as_ref()
            .map(|text| text.timings.as_slice())
            .unwrap_or_default();
        let last_timing_end = timings.iter().map(|timing| timing.end).reduce(f64::max);
        let status = classify_window(
            result.is_ok(),
            text,
            speech_seconds,
            speech_end,
            last_timing_end,
        );

        let end = offset + seconds(window.len());
        transcript.coverage.windows.push(WindowCoverage {
            start: offset,
            end,
            speech_seconds,
            speech_end: speech_end.map(|time| offset + time),
            words: text.split_whitespace().count(),
            last_timing_end: last_timing_end.map(|time| offset + time),
            status,
        });
        if !text.is_empty() {
            transcript.segments.push(Segment {
                start: offset,
                end,
                text: text.to_string(),
                timings: timings
                    .iter()
                    .map(|timing| Timing {
                        text: timing.text.clone(),
                        start: offset + timing.start,
                        end: offset + timing.end,
                    })
                    .collect(),
            });
        }
    }

    Ok(transcript)
}

fn seconds(samples: usize) -> f64 {
    samples as f64 / TARGET_SAMPLE_RATE as f64
}
