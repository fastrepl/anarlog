use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use desktop_runtime::Result;
use futures::future::BoxFuture;
use gpui::{Global, Task};

pub const MAX_RECORDING: Duration = Duration::from_secs(5 * 60);

pub const WAVEFORM: [f32; 14] = [3., 7., 5., 10., 6., 12., 8., 4., 9., 6., 11., 5., 8., 3.];

pub trait VoiceInput: Send + Sync {
    fn start(&self) -> (Box<dyn VoiceRecording>, BoxFuture<'static, Result<()>>);
}

pub trait VoiceRecording {
    fn stop(self: Box<Self>) -> BoxFuture<'static, Result<String>>;
}

#[derive(Clone)]
pub struct Voice(pub Arc<dyn VoiceInput>);

impl Global for Voice {}

#[derive(Default)]
pub enum VoicePhase {
    #[default]
    Idle,
    Starting(Box<dyn VoiceRecording>, Task<()>),
    Recording(Box<dyn VoiceRecording>, Instant, Task<()>),
    Transcribing(Task<()>),
    Discarding(Task<()>),
}

pub enum VoiceEvent {
    Start,
    Started(Result<()>),
    Stop,
    Transcribed(Result<String>, u64),
    Cancel,
}

impl VoicePhase {
    pub fn elapsed(started: Instant) -> String {
        let seconds = started.elapsed().min(MAX_RECORDING).as_secs();
        format!("{}:{:02}", seconds / 60, seconds % 60)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Tone {
    Warning,
    Error,
}

pub fn bar_height(index: usize, delta: f32) -> f32 {
    let phase = (delta + index as f32 * 0.1).fract();
    let swing = (1. - (phase * std::f32::consts::TAU).cos()) / 2.;
    WAVEFORM[index % WAVEFORM.len()] * (0.45 + 0.55 * swing)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn elapsed_time_reads_like_shipping_and_stops_at_five_minutes() {
        let now = Instant::now();
        assert_eq!(VoicePhase::elapsed(now), "0:00");
        let started = now - Duration::from_secs(65);
        assert_eq!(VoicePhase::elapsed(started), "1:05");
        let started = now - Duration::from_secs(400);
        assert_eq!(VoicePhase::elapsed(started), "5:00");
    }

    #[test]
    fn waveform_bars_swing_between_45_and_100_percent() {
        assert_eq!(bar_height(0, 0.), 3. * 0.45);
        assert!((bar_height(5, 0.) - 12.).abs() < 0.01);
        assert!((0..14).all(|index| bar_height(index, 0.3) <= WAVEFORM[index]));
    }
}
