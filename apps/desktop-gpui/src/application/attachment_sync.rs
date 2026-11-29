//! Background cloud attachment sync lifecycle (`apps/desktop/src/attachment-sync/lifecycle.tsx`).
//! Runs only while signed in, Pro, cloud sync enabled, and E2EE unlocked, bumping
//! `AttachmentsSynced` whenever downloads finish so open editors and players refresh.

use std::{path::PathBuf, time::Duration};

use futures::{StreamExt, channel::mpsc};
use gpui::Context;

use super::ApplicationView;
use crate::product::{
    account,
    cloud::{
        CloudServices,
        attachments::{
            AttachmentSyncRunner, AttachmentSyncTrigger, MAX_JOBS_PER_PASS, bump_attachments_synced,
        },
        auth::SecureAuthProvider,
    },
};

const PASS_INTERVAL: Duration = Duration::from_secs(20);

pub(super) fn watch(cloud: CloudServices, vault: PathBuf, cx: &mut Context<ApplicationView>) {
    let (trigger_tx, mut trigger_rx) = mpsc::unbounded();
    cx.set_global(AttachmentSyncTrigger(trigger_tx));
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
                            if !report.restored.is_empty()
                                || report.uploaded > 0
                                || report.deleted > 0
                            {
                                cx.update(|cx| {
                                    bump_attachments_synced(cx);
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
            let timer = cx.background_executor().timer(PASS_INTERVAL);
            let wake = async {
                if trigger_rx.next().await.is_some() {
                    return;
                }
                futures::future::pending::<()>().await;
            };
            futures::pin_mut!(timer, wake);
            futures::future::select(timer, wake).await;
            while trigger_rx.try_recv().is_ok() {}
            if this.upgrade().is_none() {
                break;
            }
        }
    })
    .detach();
}
