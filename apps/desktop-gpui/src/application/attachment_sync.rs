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
use crate::meeting::retention::SessionAudioLocks;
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

/// Selects the attachment sync pass mode for the current signed-in state. Full sync runs only
/// while signed in, Pro, device-wide Cloud Sync enabled, and replica E2EE unlocked. Signed-in
/// owners with paused Cloud Sync or downgraded plans still run `DeleteOnly` cleanup (which
/// unlocks attachment keys on demand when delete/preservation jobs are due, without restarting
/// replica sync).
pub(crate) async fn resolve_pass_mode(
    cloud: &CloudServices,
    paused: bool,
    pro: bool,
) -> (Option<bool>, Option<AttachmentSyncPassMode>) {
    let sync_enabled = cloud.cloud_sync_enabled().await.ok();
    if paused || cloud.identity().account_id.is_none() {
        return (sync_enabled, None);
    }
    let mode = if pro && sync_enabled.unwrap_or(true) && cloud.e2ee_unlocked() {
        AttachmentSyncPassMode::Full
    } else {
        AttachmentSyncPassMode::DeleteOnly
    };
    (sync_enabled, Some(mode))
}

pub(super) fn watch(
    cloud: CloudServices,
    vault: PathBuf,
    session_audio_locks: SessionAudioLocks,
    cx: &mut Context<ApplicationView>,
) {
    let runner = AttachmentSyncRunner::new(cloud.clone(), vault)
        .with_session_audio_locks(session_audio_locks);
    watch_passes(
        PASS_INTERVAL,
        cx,
        {
            let cloud = cloud.clone();
            move |this, mut cx| {
                let cloud = cloud.clone();
                Box::pin(async move {
                    let paused = this
                        .update(&mut cx, |this, _| this.writers_paused || this.closing)
                        .unwrap_or(true);
                    let pro = cx.update(|cx| account::is_pro(cx));
                    let (sync_enabled, mode) = resolve_pass_mode(&cloud, paused, pro).await;
                    if let Some(enabled) = sync_enabled {
                        cx.update(|cx| set_cloud_sync_enabled(enabled, cx));
                    }
                    mode
                })
            }
        },
        {
            let cloud = cloud.clone();
            move |this, cx| {
                let paused = this
                    .update(cx, |this, _| this.writers_paused || this.closing)
                    .unwrap_or(true);
                !paused && cloud.identity().account_id.is_some()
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
/// or `interval`, bumping `AttachmentsSynced` whenever backups are queued or uploads, downloads,
/// deletes, or terminal failures complete.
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
                                || report.queued > 0
                                || report.uploaded > 0
                                || report.deleted > 0
                                || report.failed > 0
                            {
                                cx.update(|cx| {
                                    bump_attachments_synced(cx);
                                });
                            }
                            if report.processed < MAX_JOBS_PER_PASS && report.queued == 0 {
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

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    use gpui::{AppContext as _, TestAppContext};

    use super::*;

    struct Watcher;

    #[gpui::test]
    fn a_pass_that_queues_backups_starts_their_uploads_without_waiting(cx: &mut TestAppContext) {
        let passes = Arc::new(AtomicUsize::new(0));
        let watcher = cx.new(|_| Watcher);
        watcher.update(cx, |_, cx| {
            let passes = passes.clone();
            watch_passes(
                Duration::from_secs(20),
                cx,
                |_, _| Box::pin(async { Some(AttachmentSyncPassMode::Full) }),
                |_, _| true,
                |_, _| Some(CancellationToken::new()),
                move |_, _| {
                    let queued = usize::from(passes.fetch_add(1, Ordering::SeqCst) == 0);
                    Box::pin(async move {
                        Ok(AttachmentSyncPassReport {
                            queued,
                            ..Default::default()
                        })
                    })
                },
            );
        });
        cx.run_until_parked();
        assert_eq!(passes.load(Ordering::SeqCst), 2);
    }
}
