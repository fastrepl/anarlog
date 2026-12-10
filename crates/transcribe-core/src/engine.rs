/// A bounded window of 16 kHz mono audio for an engine to transcribe.
#[derive(Debug, Clone, Copy)]
pub struct Window<'a> {
    pub samples: &'a [f32],
    pub language: Option<&'a str>,
}

/// A word or phrase with its time in seconds, measured from the start of its window.
#[derive(Debug, Clone, PartialEq)]
pub struct Timing {
    pub text: String,
    pub start: f64,
    pub end: f64,
}

/// What an engine heard in one window. `timings` is empty for engines that give no times.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct WindowText {
    pub text: String,
    pub timings: Vec<Timing>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineError(pub String);

impl std::fmt::Display for EngineError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for EngineError {}

/// A speech-to-text engine. It transcribes one bounded window at a time; [`crate::run`] owns
/// windowing, speech detection and coverage, so an engine can't hand back a transcript without
/// saying how much of the audio it covers.
pub trait Engine {
    /// A stable id such as `soniqo/soniqo-parakeet-batch`.
    fn id(&self) -> &str;

    /// The longest window the engine accepts, in samples at 16 kHz.
    fn max_window_samples(&self) -> usize;

    fn transcribe_window(&mut self, window: Window<'_>) -> Result<WindowText, EngineError>;
}
