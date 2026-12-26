use std::{mem, path::PathBuf, sync::Arc, time::Duration};

use gpui::Context;

use super::{ApplicationView, device_approval::active};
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
        let mut observed = reconcile_cloud.identity().account_id;
        loop {
            let paused = this
                .update(cx, |this, _| this.writers_paused || this.closing)
                .unwrap_or(true);
            if signed_out(&mut observed, reconcile_cloud.identity().account_id) {
                crate::log_err!(reconcile_cloud.clear_preview_attachment_scopes().await);
            }
            if !paused && observed.is_some() {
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
            if active(&this, &cloud, cx) {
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
                    if !active(&this, &cloud, cx) {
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

fn signed_out(observed: &mut Option<Arc<str>>, account: Option<Arc<str>>) -> bool {
    mem::replace(observed, account).is_some() && observed.is_none()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signing_out_is_the_only_edge_that_clears_previews() {
        let (a, b): (Arc<str>, Arc<str>) = ("account-a".into(), "account-b".into());
        let mut observed = None;
        for (account, clears) in [
            (Some(a.clone()), false),
            (Some(a.clone()), false),
            (Some(b.clone()), false),
            (None, true),
            (None, false),
            (Some(b), false),
        ] {
            assert_eq!(
                signed_out(&mut observed, account.clone()),
                clears,
                "{account:?}"
            );
            assert_eq!(observed, account);
        }
    }
}
