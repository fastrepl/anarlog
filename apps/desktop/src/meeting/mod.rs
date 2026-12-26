pub mod access;
pub mod ai;
pub mod ai_view;
pub mod antigravity;
pub mod automation;
pub mod browser;
pub mod camera;
pub mod capture;
pub mod config;
pub mod context;
pub mod correction;
pub mod device_queue;
pub mod floating;
pub mod foundation;
pub mod hooks;
pub mod host;
pub mod icons;
pub mod litellm;
pub mod live;
pub mod model;
pub mod openrouter;
pub mod persistence;
pub mod playback;
pub mod player_view;
pub mod provider;
pub mod recovery;
pub(crate) mod resend;
pub mod retention;
pub mod schedule;
pub mod speaker;
pub mod store;
pub mod subscription;
#[cfg(test)]
mod tests;
pub mod tool_search;
pub mod tools;
pub mod upload;
pub mod widgets;

use capture::CaptureService;
use gpui::Global;

#[derive(Clone)]
pub struct MeetingServices {
    pub capture: CaptureService,
    pub playback: playback::Playback,
    pub vault: std::path::PathBuf,
}
impl Global for MeetingServices {}
