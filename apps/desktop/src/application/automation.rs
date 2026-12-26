use gpui::{Context, Window};

use super::ApplicationView;
use crate::{
    contracts::{MeetingIntent, ProductRoute},
    meeting::automation::{Observed, Request},
    workspace::navigation::Route,
};

impl ApplicationView {
    pub(super) fn automation_request(
        &mut self,
        request: &Request,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match request {
            Request::AskToRecord { key, app } => self.offer_recording(key, app, window, cx),
            Request::ShowMain => {
                cx.activate(true);
                window.activate_window();
            }
            Request::OpenSession { session, listen } => {
                self.leave_product(Route::Session(session.clone()), cx);
                if *listen && self.product.is_none() {
                    self.open_meeting(
                        MeetingIntent::Start {
                            session_id: session.clone(),
                        },
                        window,
                        cx,
                    );
                }
            }
            Request::StartMissedByLock => self.start_missed_by_lock(cx),
            Request::NewMeeting(triggers) if !self.writers_paused && !self.closing => {
                if self.product.is_some() {
                    self.leave_product(Route::Home, cx);
                }
                let created = self
                    .workspace
                    .update(cx, |view, cx| view.create_meeting(cx));
                let (automation, triggers) = (self.automation.downgrade(), triggers.clone());
                cx.spawn(async move |_, cx| {
                    if let Ok(session) = created.await {
                        let _ = automation.update(cx, |automation, cx| {
                            automation.bind_triggers(&session, triggers, cx)
                        });
                    }
                })
                .detach();
            }
            Request::NewMeeting(_) => self.status(
                crate::i18n::t_resolved("Finish pending work before starting capture.", cx),
                cx,
            ),
            Request::OpenSettings(section) => {
                self.open_product(ProductRoute::Settings, window, cx);
                if let Some(product) = &self.product {
                    product.update(cx, |product, cx| product.navigate_section(section, cx));
                }
            }
            Request::Stop(session) => {
                let sessions = vec![session.clone()];
                self.open_meeting(MeetingIntent::Stop { sessions }, window, cx);
            }
        }
    }

    pub(super) fn meeting_observed(&mut self, observed: &Observed, cx: &mut Context<Self>) {
        match observed {
            Observed::MicDetected { apps, .. } => self.meeting_mic_started(apps, cx),
            Observed::MicStopped(apps) => self.meeting_mic_stopped(apps, cx),
            Observed::Notification { key, action, .. } => {
                self.schedule_notification_action(key, *action, cx);
            }
            Observed::Sleep(true) => self.cancel_recording_reminder(cx),
            Observed::Sleep(false) => {}
        }
    }
}
