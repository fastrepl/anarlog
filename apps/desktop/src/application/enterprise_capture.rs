use gpui::Context;

use super::ApplicationView;
use crate::{
    product::cloud::{CloudServices, auth::SecureAuthProvider, enterprise_capture},
    workspace::automation_runner::Trigger,
};

pub(super) fn watch(cloud: CloudServices, cx: &mut Context<ApplicationView>) {
    let Some(server) = enterprise_capture::server() else {
        return;
    };
    cx.spawn(async move |this, cx| {
        loop {
            let paused = this
                .update(cx, |this, _| this.writers_paused || this.closing)
                .unwrap_or(true);
            if !paused && cloud.identity().account_id.is_some() {
                match cloud.deliver_captures(server.clone()).await {
                    Ok(delivery) => {
                        if let Some(error) = delivery.error {
                            tracing::warn!(%error, "enterprise capture delivery failed");
                        }
                        for completion in delivery.completions {
                            let started = this.update(cx, |this, cx| {
                                this.workspace.update(cx, |workspace, cx| {
                                    workspace.run_automations(
                                        Trigger::MeetingCompleted,
                                        completion.session.clone(),
                                        cx,
                                    )
                                })
                            });
                            if started.is_err() {
                                return;
                            }
                            if let Err(error) = cloud.complete_capture(completion.source_id).await {
                                tracing::warn!(%error, "captured meeting was not marked complete");
                            }
                        }
                    }
                    Err(desktop_runtime::ServiceError::Closed) => break,
                    Err(desktop_runtime::ServiceError::Cancelled) => {
                        let stopping = this
                            .update(cx, |this, _| this.shutdown_begun())
                            .unwrap_or(true);
                        if stopping {
                            break;
                        }
                    }
                    Err(error) => tracing::warn!(%error, "enterprise capture delivery failed"),
                }
            }
            cx.background_executor()
                .timer(enterprise_capture::POLL_INTERVAL)
                .await;
            if this.upgrade().is_none() {
                break;
            }
        }
    })
    .detach();
}
