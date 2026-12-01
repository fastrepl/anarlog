//! Gives an untitled note a provisional title while its meeting is recorded (see
//! `meeting::schedule::provisional_title`). The call window is read a few times during the
//! first minute, because a meeting app's accessibility tree may not be ready when capture
//! starts; until the meeting's name shows up, "<App> · <date> · <time>" stands in.

use std::{sync::Arc, time::Duration};

use desktop_runtime::{CancellationToken, RenameSession, RuntimeHandle, SessionId, SessionSummary};
use gpui::{Context, Task};

use super::ApplicationView;
use crate::meeting::schedule::{apps::MeetingApps, provisional_title};

const ATTEMPTS: [Duration; 7] = [
    Duration::from_secs(1),
    Duration::from_secs(3),
    Duration::from_secs(5),
    Duration::from_secs(8),
    Duration::from_secs(10),
    Duration::from_secs(13),
    Duration::from_secs(20),
];

async fn stored(runtime: &RuntimeHandle, session: &SessionId) -> Option<SessionSummary> {
    let opened = async {
        runtime
            .open_session(session.clone(), CancellationToken::new())?
            .receive()
            .await
    };
    opened
        .await
        .inspect_err(|error| tracing::debug!(%error, "provisional title: note not read"))
        .ok()
        .map(|session| session.summary)
}

impl ApplicationView {
    /// Runs with the recording's capture tasks, so it ends when the recording does.
    pub(super) fn provisional_title(
        &mut self,
        session: SessionId,
        apps: Arc<dyn MeetingApps>,
        cx: &mut Context<Self>,
    ) -> Task<()> {
        let runtime = self.runtime.clone();
        let started = chrono::Local::now().naive_local();
        let meeting = crate::i18n::t("Meeting", cx);
        cx.spawn(async move |this, cx| {
            // Only a note that was untitled gets the fallback; one that already carries a
            // fallback from an earlier recording may still take the meeting's name.
            let mut may_fallback = None;
            // The only title this task may replace is the one it saved.
            let mut ours: Option<Arc<str>> = None;
            for delay in ATTEMPTS {
                cx.background_executor().timer(delay).await;
                let Some(base) = stored(&runtime, &session).await else {
                    continue;
                };
                let current = base.title.clone();
                let replaceable = match &ours {
                    Some(ours) => *ours == current,
                    None => {
                        let untitled = provisional_title::is_untitled(&current);
                        may_fallback.get_or_insert(untitled);
                        untitled || provisional_title::is_fallback(&current)
                    }
                };
                if !replaceable {
                    return;
                }
                let Ok(triggers) = this.update(cx, |this, cx| this.triggers(cx)) else {
                    return;
                };
                let inspections = apps
                    .inspect()
                    .await
                    .inspect_err(|error| tracing::debug!(%error, "provisional title: no windows"))
                    .unwrap_or_default();
                let window = provisional_title::meeting_window_title(&inspections, &triggers);
                let found = window.is_some();
                let title = match window {
                    Some(title) => title,
                    None if may_fallback == Some(true) => {
                        let mic = apps.mic_apps().await.unwrap_or_default();
                        let app =
                            provisional_title::meeting_app_name(&inspections, &triggers, &mic);
                        provisional_title::fallback_title(
                            app.as_deref().unwrap_or(meeting),
                            started,
                        )
                    }
                    None => continue,
                };
                let title: Arc<str> = title.into();
                if title == current {
                    ours = Some(current);
                } else {
                    let Ok(typing) = this.update(cx, |this, cx| this.title_draft(&session, cx))
                    else {
                        return;
                    };
                    if typing {
                        continue;
                    }
                    let renamed = async {
                        runtime
                            .rename_session(RenameSession {
                                base,
                                title: title.clone(),
                            })?
                            .receive()
                            .await
                    }
                    .await;
                    // The rename is conditional on the stored revision, so a concurrent rename
                    // (the user's, or a calendar link) wins.
                    if let Err(error) = renamed {
                        tracing::debug!(%error, "provisional title not saved");
                        return;
                    }
                    ours = Some(title.clone());
                    let id = session.clone();
                    let _ = this.update(cx, |this, cx| this.title_saved(id, title, cx));
                }
                if found {
                    return;
                }
            }
        })
    }

    /// Whether a view showing `session` holds a title the user has not saved yet.
    fn title_draft(&self, session: &SessionId, cx: &gpui::App) -> bool {
        let unsaved = |note: &gpui::Entity<crate::workspace::NoteView>| {
            let note = note.read(cx);
            note.session_id() == Some(session) && note.has_unsaved_title(cx)
        };
        unsaved(self.workspace.read(cx).note())
            || self
                .note_windows
                .get(session)
                .is_some_and(|window| window.read(cx).is_ok_and(|view| unsaved(&view.note())))
    }

    /// Hands a title saved outside the note views to the sidebar and every view of the note.
    pub(super) fn title_saved(&mut self, id: SessionId, title: Arc<str>, cx: &mut Context<Self>) {
        if let Some(window) = self.note_windows.get(&id)
            && let Ok(note) = window.read(cx).map(|view| view.note())
        {
            note.update(cx, |note, cx| note.refresh_session(cx));
        }
        self.workspace
            .update(cx, |workspace, cx| workspace.title_saved(id, title, cx));
    }
}
