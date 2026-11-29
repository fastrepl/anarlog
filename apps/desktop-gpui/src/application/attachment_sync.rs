//! Background cloud attachment sync lifecycle (`apps/desktop/src/attachment-sync/lifecycle.tsx`).
//! Runs only while signed in, Pro, cloud sync enabled, and E2EE unlocked, bumping
//! `AttachmentsSynced` whenever downloads finish so open editors and players refresh.

use std::{path::PathBuf, time::Duration};

use gpui::Context;

use super::ApplicationView;
use crate::product::{
    account,
    cloud::{
        CloudServices,
        attachments::{AttachmentSyncRunner, AttachmentsSynced, MAX_JOBS_PER_PASS},
        auth::SecureAuthProvider,
    },
};

const PASS_INTERVAL: Duration = Duration::from_secs(20);

pub(super) fn watch(cloud: CloudServices, vault: PathBuf, cx: &mut Context<ApplicationView>) {
    let runner = AttachmentSyncRunner::new(cloud.clone(), vault);
    cx.spawn(async move |this, cx| {
        loop {
            let paused = this
                .update(cx, |this, _| this.writers_paused || this.closing)
                .unwrap_or(true);
            let pro = cx.update(|cx| account::is_pro(cx));
            let eligible =
                !paused && pro && cloud.identity().account_id.is_some() && cloud.e2ee_unlocked();
            if eligible {
                loop {
                    let Ok(cancel) = this.update(cx, |this, _| this.background_cancel()) else {
                        break;
                    };
                    if cancel.is_cancelled() {
                        break;
                    }
                    match runner.run_pass(&cancel).await {
                        Ok(report) => {
                            if !report.restored.is_empty() {
                                cx.update(|cx| {
                                    let next = cx
                                        .try_global::<AttachmentsSynced>()
                                        .map_or(1, |global| global.0.saturating_add(1));
                                    cx.set_global(AttachmentsSynced(next));
                                });
                            }
                            if report.processed < MAX_JOBS_PER_PASS {
                                break;
                            }
                        }
                        Err(error) => {
                            tracing::warn!(%error, "cloud attachment sync pass failed");
                            break;
                        }
                    }
                    let still_paused = this
                        .update(cx, |this, _| this.writers_paused || this.closing)
                        .unwrap_or(true);
                    if still_paused || !cloud.e2ee_unlocked() {
                        break;
                    }
                }
            }
            cx.background_executor().timer(PASS_INTERVAL).await;
            if this.upgrade().is_none() {
                break;
            }
        }
    })
    .detach();
}
