//! Background cloud attachment sync lifecycle (`apps/desktop/src/attachment-sync/lifecycle.tsx`).
//! Runs full sync passes while signed in, Pro, cloud sync enabled, and E2EE unlocked, and still
//! drains pending remote delete / opt-out cleanup passes for signed-in unlocked owners after
//! downgrading or disabling device-wide cloud sync. Bumps `AttachmentsSynced` whenever transfers
//! finish or terminally fail so open editors and players refresh.

use std::{path::PathBuf, time::Duration};

use desktop_runtime::{CancellationToken, Result};
use futures::{
    StreamExt,
    channel::mpsc,
    future::{BoxFuture, LocalBoxFuture},
};
use gpui::{AsyncApp, Context, WeakEntity};

use super::ApplicationView;
use crate::product::{
    account,
    cloud::{
        CloudServices,
        attachments::{
            AttachmentSyncPassMode, AttachmentSyncPassReport, AttachmentSyncRunner,
            AttachmentSyncTrigger, MAX_JOBS_PER_PASS, bump_attachments_synced,
            set_cloud_sync_enabled,
        },
        auth::SecureAuthProvider,
    },
};

const PASS_INTERVAL: Duration = Duration::from_secs(20);

pub(super) fn watch(cloud: CloudServices, vault: PathBuf, cx: &mut Context<ApplicationView>) {
    let runner = AttachmentSyncRunner::new(cloud.clone(), vault);
    watch_passes(
        PASS_INTERVAL,
        cx,
        {
            let cloud = cloud.clone();
            move |this, mut cx| {
                let cloud = cloud.clone();
                Box::pin(async move {
                    let sync_enabled = match cloud.cloud_sync_enabled().await {
                        Ok(enabled) => {
                            cx.update(|cx| set_cloud_sync_enabled(enabled, cx));
                            enabled
                        }
                        Err(_) => true,
                    };
                    let paused = this
                        .update(&mut cx, |this, _| this.writers_paused || this.closing)
                        .unwrap_or(true);
                    if paused || cloud.identity().account_id.is_none() || !cloud.e2ee_unlocked() {
                        return None;
                    }
                    let pro = cx.update(|cx| account::is_pro(cx));
                    Some(if pro && sync_enabled {
                        AttachmentSyncPassMode::Full
                    } else {
                        AttachmentSyncPassMode::DeleteOnly
                    })
                })
            }
        },
        {
            let cloud = cloud.clone();
            move |this, cx| {
                let paused = this
                    .update(cx, |this, _| this.writers_paused || this.closing)
                    .unwrap_or(true);
                !paused && cloud.e2ee_unlocked()
            }
        },
        |this, cx| this.update(cx, |this, _| this.background_cancel()).ok(),
        move |mode, cancel| {
            let runner = runner.clone();
            Box::pin(async move { runner.run_pass_with_mode(mode, &cancel).await })
        },
    );
}

/// Installs `AttachmentSyncTrigger` and runs attachment sync passes whenever woken by the trigger
/// or `interval`, bumping `AttachmentsSynced` whenever uploads, downloads, deletes, or terminal
/// failures complete.
pub(crate) fn watch_passes<V: 'static>(
    interval: Duration,
    cx: &mut Context<V>,
    mut select_mode: impl FnMut(
        WeakEntity<V>,
        AsyncApp,
    ) -> LocalBoxFuture<'static, Option<AttachmentSyncPassMode>>
    + 'static,
    mut can_continue: impl FnMut(&WeakEntity<V>, &mut AsyncApp) -> bool + 'static,
    mut cancel_token: impl FnMut(&WeakEntity<V>, &mut AsyncApp) -> Option<CancellationToken> + 'static,
    mut run_pass: impl FnMut(
        AttachmentSyncPassMode,
        CancellationToken,
    ) -> BoxFuture<'static, Result<AttachmentSyncPassReport>>
    + 'static,
) {
    let (trigger_tx, mut trigger_rx) = mpsc::unbounded();
    cx.set_global(AttachmentSyncTrigger(trigger_tx));
    cx.spawn(async move |this, cx| {
        loop {
            if let Some(mode) = select_mode(this.clone(), cx.clone()).await {
                loop {
                    let Some(cancel) = cancel_token(&this, cx) else {
                        break;
                    };
                    if cancel.is_cancelled() {
                        break;
                    }
                    match run_pass(mode, cancel).await {
                        Ok(report) => {
                            if !report.restored.is_empty()
                                || report.uploaded > 0
                                || report.deleted > 0
                                || report.failed > 0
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
                    if !can_continue(&this, cx) {
                        break;
                    }
                }
            }
            let timer = cx.background_executor().timer(interval);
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
