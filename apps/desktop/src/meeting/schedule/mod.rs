pub mod apps;
pub mod attendance;
pub mod auto_start;
pub mod auto_stop;
pub mod brief_schedule;
pub mod capture;
pub mod records;

use std::sync::Arc;

use anlg_notification_interface::Notification;
use desktop_runtime::Result;
use gpui::{App, Global};

pub trait Notices: Send + Sync {
    fn trigger_apps(&self, cx: &App) -> Vec<String>;
    fn show(&self, notification: Notification, cx: &mut App) -> Result<bool>;
}

#[derive(Clone)]
pub struct InstalledNotices(pub Arc<dyn Notices>);

impl Global for InstalledNotices {}

pub fn notices(cx: &App) -> Option<Arc<dyn Notices>> {
    cx.try_global::<InstalledNotices>()
        .map(|installed| installed.0.clone())
}
