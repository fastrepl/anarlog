#[derive(Debug, Clone, Copy)]
pub struct Window<'a> {
    pub samples: &'a [f32],
    pub language: Option<&'a str>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Timing {
    pub text: String,
    pub start: f64,
    pub end: f64,
}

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

pub trait Engine {
    fn id(&self) -> &str;

    fn max_window_samples(&self) -> usize;

    fn transcribe_window(&mut self, window: Window<'_>) -> Result<WindowText, EngineError>;
}
