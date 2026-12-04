//! While this device syncs, it checks every 5 seconds for new devices waiting for approval and
//! asks about each one, whether or not the Sync page is open; nothing is approved without the
//! user. While this device waits for another device's approval, it checks its own request
//! every 3 seconds.

use std::time::Duration;

use gpui::Context;

use super::ApplicationView;
use crate::product::cloud::{CloudServices, auth::SecureAuthProvider, device_approval_view};

const REQUESTS: Duration = Duration::from_secs(5);
const ENROLLMENT: Duration = Duration::from_secs(3);

pub(super) fn watch(cloud: CloudServices, cx: &mut Context<ApplicationView>) {
    let requests = cloud.clone();
    cx.spawn(async move |this, cx| {
        loop {
            if active(&this, &requests, cx) {
                match requests.device_requests().await {
                    Ok(found) if !found.is_empty() => {
                        cx.update(|cx| device_approval_view::ask(found, cx));
                    }
                    Ok(_) => {}
                    Err(error) => tracing::debug!(%error, "pending devices were not checked"),
                }
            }
            cx.background_executor().timer(REQUESTS).await;
            if this.upgrade().is_none() {
                break;
            }
        }
    })
    .detach();
    cx.spawn(async move |this, cx| {
        loop {
            if active(&this, &cloud, cx)
                && let Err(error) = cloud.poll_enrollment().await
            {
                tracing::debug!(%error, "device approval was not checked");
            }
            cx.background_executor().timer(ENROLLMENT).await;
            if this.upgrade().is_none() {
                break;
            }
        }
    })
    .detach();
}

fn active(
    this: &gpui::WeakEntity<ApplicationView>,
    cloud: &CloudServices,
    cx: &mut gpui::AsyncApp,
) -> bool {
    let paused = this
        .update(cx, |this, _| this.writers_paused || this.closing)
        .unwrap_or(true);
    !paused && cloud.identity().account_id.is_some()
}
