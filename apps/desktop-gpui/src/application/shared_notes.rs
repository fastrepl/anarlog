//! Shipping's `DurableSharedNoteCacheSync` + `SharedAttachmentCacheLifecycle`: reconciles the
//! shared-note cache and drains `shared_session_attachment_cache` while signed in, and purges
//! preview attachment scopes on sign-out.

use std::{path::PathBuf, time::Duration};

use gpui::Context;

use super::ApplicationView;
use crate::product::{
    cloud::{
        CloudServices,
        auth::SecureAuthProvider,
        shared_attachments::{
            SHARED_CACHE_MAX_JOBS_PER_PASS, SharedAttachmentCacheRunner, SharedAttachmentsUpdated,
        },
    },
    sharing::shared_note::SharedNotesSynced,
};

const REFRESH: Duration = Duration::from_secs(60);
const CACHE_PASS_INTERVAL: Duration = Duration::from_secs(20);

pub(super) fn watch(cloud: CloudServices, vault: PathBuf, cx: &mut Context<ApplicationView>) {
    let cache_runner = SharedAttachmentCacheRunner::new(cloud.clone(), &vault);
    let reconcile_cloud = cloud.clone();
    cx.spawn(async move |this, cx| {
        let mut was_signed_in = reconcile_cloud.identity().account_id.is_some();
        loop {
            let paused = this
                .update(cx, |this, _| this.writers_paused || this.closing)
                .unwrap_or(true);
            let signed_in = reconcile_cloud.identity().account_id.is_some();
            if was_signed_in && !signed_in {
                crate::log_err!(reconcile_cloud.clear_preview_attachment_scopes().await);
            }
            was_signed_in = signed_in;
            if !paused && signed_in {
                let Ok(cancel) = this.update(cx, |this, _| this.background_cancel()) else {
                    break;
                };
                if !cancel.is_cancelled() {
                    match reconcile_cloud.reconcile_shared(cancel).await {
                        Ok(()) => cx.update(|cx| {
                            let next = cx
                                .try_global::<SharedNotesSynced>()
                                .map_or(1, |synced| synced.0.saturating_add(1));
                            cx.set_global(SharedNotesSynced(next));
                        }),
                        Err(error) => tracing::warn!(%error, "shared notes were not refreshed"),
                    }
                }
            }
            cx.background_executor().timer(REFRESH).await;
            if this.upgrade().is_none() {
                break;
            }
        }
    })
    .detach();

    cx.spawn(async move |this, cx| {
        loop {
            let paused = this
                .update(cx, |this, _| this.writers_paused || this.closing)
                .unwrap_or(true);
            if !paused && cloud.identity().account_id.is_some() {
                loop {
                    let Ok(cancel) = this.update(cx, |this, _| this.background_cancel()) else {
                        break;
                    };
                    if cancel.is_cancelled() {
                        break;
                    }
                    match cache_runner.run_pass(&cancel).await {
                        Ok(report) => {
                            if report.updated > 0 {
                                cx.update(|cx| {
                                    let next = cx
                                        .try_global::<SharedAttachmentsUpdated>()
                                        .map_or(1, |updated| updated.0.saturating_add(1));
                                    cx.set_global(SharedAttachmentsUpdated(next));
                                });
                            }
                            if report.processed < SHARED_CACHE_MAX_JOBS_PER_PASS {
                                break;
                            }
                        }
                        Err(error) => {
                            tracing::warn!(%error, "shared attachment cache pass failed");
                            break;
                        }
                    }
                    let still_paused = this
                        .update(cx, |this, _| this.writers_paused || this.closing)
                        .unwrap_or(true);
                    if still_paused || cloud.identity().account_id.is_none() {
                        break;
                    }
                }
            }
            cx.background_executor().timer(CACHE_PASS_INTERVAL).await;
            if this.upgrade().is_none() {
                break;
            }
        }
    })
    .detach();
}
