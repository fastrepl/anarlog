mod error;
#[cfg(feature = "language")]
mod language;
#[cfg(feature = "list")]
mod list;
pub mod meeting_automation;
mod meeting_ax;
pub mod meeting_chat;
pub mod meeting_notice;
#[cfg(feature = "mic")]
mod mic;
#[cfg(feature = "screen")]
mod screen;
#[cfg(all(target_os = "macos", feature = "sleep"))]
mod sleep;

mod utils;

pub mod meeting_camera;

pub use error::Error;
pub use meeting_notice::NoticeDispatcher;

pub use utils::BackgroundTask;

#[cfg(all(
    target_os = "macos",
    feature = "zoom",
    feature = "mic",
    feature = "list"
))]
mod zoom;

#[cfg(feature = "language")]
pub use language::*;
#[cfg(feature = "list")]
pub use list::*;
pub use meeting_ax::*;
#[cfg(feature = "mic")]
pub use mic::*;
#[cfg(feature = "screen")]
pub use screen::*;

#[cfg(all(
    target_os = "macos",
    feature = "zoom",
    feature = "mic",
    feature = "list"
))]
pub use zoom::*;

#[cfg(all(target_os = "macos", feature = "sleep"))]
pub use sleep::*;

#[cfg(feature = "mic")]
#[derive(Debug, Clone)]
pub enum DetectEvent {
    MicStarted(Vec<InstalledApp>),
    MicStopped(Vec<InstalledApp>),
    #[cfg(all(target_os = "macos", feature = "zoom"))]
    ZoomMuteStateChanged {
        value: bool,
    },
    #[cfg(all(target_os = "macos", feature = "sleep"))]
    SleepStateChanged {
        value: bool,
    },
}

#[cfg(feature = "mic")]
pub type DetectCallback = std::sync::Arc<dyn Fn(DetectEvent) + Send + Sync + 'static>;

#[cfg(feature = "mic")]
pub fn new_callback<F>(f: F) -> DetectCallback
where
    F: Fn(DetectEvent) + Send + Sync + 'static,
{
    std::sync::Arc::new(f)
}

#[cfg(feature = "mic")]
pub(crate) trait Observer: Send + Sync {
    fn start(&mut self, f: DetectCallback);
    fn stop(&mut self);
}

#[cfg(feature = "mic")]
#[derive(Default)]
pub struct Detector {
    mic_detector: MicDetector,
    #[cfg(all(target_os = "macos", feature = "zoom", feature = "list"))]
    zoom_watcher: ZoomMuteWatcher,
    #[cfg(all(target_os = "macos", feature = "sleep"))]
    sleep_detector: SleepDetector,
}

#[cfg(feature = "mic")]
impl Detector {
    pub fn start(&mut self, f: DetectCallback) {
        #[cfg(all(target_os = "macos", feature = "zoom", feature = "list"))]
        let zoom_mic_usage = ZoomMicUsage::default();
        #[cfg(all(target_os = "macos", feature = "zoom", feature = "list"))]
        let mic_callback = {
            let f = f.clone();
            let zoom_mic_usage = zoom_mic_usage.clone();
            new_callback(move |event| {
                zoom_mic_usage.update_from_mic_event(&event);
                f(event);
            })
        };
        #[cfg(not(all(target_os = "macos", feature = "zoom", feature = "list")))]
        let mic_callback = f.clone();

        self.mic_detector.start(mic_callback);

        #[cfg(all(target_os = "macos", feature = "zoom", feature = "list"))]
        self.zoom_watcher
            .start_with_mic_usage(f.clone(), zoom_mic_usage);

        #[cfg(all(target_os = "macos", feature = "sleep"))]
        self.sleep_detector.start(f);
    }

    pub fn stop(&mut self) {
        self.mic_detector.stop();

        #[cfg(all(target_os = "macos", feature = "zoom", feature = "list"))]
        self.zoom_watcher.stop();

        #[cfg(all(target_os = "macos", feature = "sleep"))]
        self.sleep_detector.stop();
    }
}
