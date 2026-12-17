use std::fmt::Debug;
use std::future::Future;
use std::hash::Hash;

use super::cues::MeetObservation;
use super::outcome::{CameraOutcome, ChatOutcome};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Owner {
    App,
    Extension,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecorderStatus {
    Starting,
    Recording,
    Paused,
    Finalizing,
    Failed { message: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecorderView<C> {
    pub capture: C,
    pub session_id: String,
    pub owner: Owner,
    pub status: RecorderStatus,
    pub pausable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordedCall {
    pub bundle_id: String,
    pub call_url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtensionStart {
    pub call_url: String,
    pub browser_pid: Option<u32>,
    pub browser_bundle_id: Option<String>,
    pub account_id: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DetachOutcome {
    KeepRecording,
    StopRecording,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PortError {
    Stale,
    CallMismatch,
    Unsupported,
    Failed(String),
}

pub trait BrowserMeetingPort: Send + Sync + 'static {
    type Capture: Clone + Eq + Hash + Debug + Send + Sync + 'static;

    fn account(&self) -> Option<String>;
    fn now_ms(&self) -> u64;

    fn active(&self) -> Option<RecorderView<Self::Capture>>;
    fn capture(&self, capture: &Self::Capture) -> Option<RecorderView<Self::Capture>>;
    fn recorded_call(&self, capture: &Self::Capture) -> Option<RecordedCall>;
    fn bundle_id_of(&self, pid: u32) -> Option<String>;

    fn link(&self, capture: &Self::Capture, call_url: &str) -> Result<String, PortError>;
    fn resolve_link(&self, token: &str) -> Result<Self::Capture, PortError>;
    fn detach(&self, token: &str) -> Result<DetachOutcome, PortError>;

    fn start(
        &self,
        request: ExtensionStart,
    ) -> impl Future<Output = Result<Self::Capture, PortError>> + Send;
    fn pause(&self, capture: &Self::Capture) -> impl Future<Output = Result<(), PortError>> + Send;
    fn resume(&self, capture: &Self::Capture)
    -> impl Future<Output = Result<(), PortError>> + Send;
    fn stop(&self, capture: &Self::Capture) -> impl Future<Output = Result<(), PortError>> + Send;

    fn observe(&self, capture: &Self::Capture, observation: MeetObservation);

    fn claim_notice(&self, capture: &Self::Capture) -> impl Future<Output = Option<String>> + Send;
    fn notice_outcome(&self, capture: &Self::Capture, outcome: ChatOutcome);
    fn claim_camera(&self, capture: &Self::Capture) -> impl Future<Output = Option<String>> + Send;
    fn camera_outcome(&self, capture: &Self::Capture, outcome: CameraOutcome);
}
