use desktop_runtime::{Result, ServiceError, SessionId, SessionSummary};
use gpui::{App, Div, Hsla, Task, Window, div, prelude::*, px, svg};
use serde_json::json;

use super::{
    library::OpenNote,
    mutations::{statement, transaction},
};
use crate::{
    application::lock::{self, NoteAccess},
    ui::theme::theme,
};

pub(super) fn gate(summary: Option<&SessionSummary>, window: &Window, cx: &App) -> Option<Div> {
    let summary = summary?;
    let colors = theme(window);
    match lock::note_access(&summary.id, cx) {
        NoteAccess::Open => None,
        NoteAccess::Unknown => Some(div().size_full()),
        NoteAccess::Locked => {
            let id = summary.id.clone();
            Some(div().size_full().child(lock::screen(
                "note-lock",
                if summary.title.is_empty() {
                    crate::i18n::t_shared("Note is Locked", cx)
                } else {
                    gpui::SharedString::from(summary.title.clone())
                },
                crate::i18n::t("View Note", cx),
                lock::authenticating(cx),
                colors,
                move |_, _, cx| lock::reveal_note(id.clone(), cx).detach(),
            )))
        }
    }
}

pub(super) fn reveal_first(id: &SessionId, cx: &mut App) -> Option<Task<bool>> {
    (lock::note_locked(id, cx) == Some(false)).then(|| lock::reveal_note(id.clone(), cx))
}

pub(super) fn guard(event: &OpenNote, cx: &mut App) -> Option<Task<bool>> {
    match event {
        OpenNote::Window(id) => reveal_first(id, cx),
        OpenNote::Reveal(id)
            if lock::note_locked(id, cx).is_some() || !lock::note_lock_known(cx) =>
        {
            Some(lock::authenticate(lock::SHOW_NOTE_FOLDER, cx))
        }
        _ => None,
    }
}

pub(super) fn menu_row(id: &SessionId, cx: &App) -> Option<(&'static str, &'static str, bool)> {
    if !lock::available(cx) {
        return None;
    }
    let disabled = lock::authenticating(cx) || !lock::note_lock_known(cx);
    Some(if lock::note_locked(id, cx).is_some() {
        (
            "editor/LockKeyholeOpenIcon.svg",
            crate::i18n::t("Unlock Note", cx),
            disabled,
        )
    } else {
        (
            "editor/LockPasswordIcon.svg",
            crate::i18n::t("Lock Note", cx),
            disabled,
        )
    })
}

pub(super) fn toggle(id: SessionId, cx: &mut App) -> Task<Result<bool>> {
    let locked = lock::note_locked(&id, cx).is_none();
    let Some(runtime) = lock::runtime(cx) else {
        return Task::ready(Err(ServiceError::Closed));
    };
    let reason = if locked {
        lock::LOCK_NOTE
    } else {
        lock::UNLOCK_NOTE
    };
    let authenticated = lock::authenticate(reason, cx);
    cx.spawn(async move |cx| {
        if !authenticated.await {
            return Ok(false);
        }
        let session = id.clone();
        runtime
            .submit(move |services| async move {
                transaction(
                    &services.executor,
                    vec![statement(
                        "UPDATE sessions SET locked = ? WHERE id = ? AND deleted_at IS NULL".into(),
                        vec![json!(i64::from(locked)), json!(session.0)],
                        Some(1),
                    )],
                )
                .await
            })?
            .receive()
            .await?;
        cx.update(|cx| lock::note_lock_changed(id, locked, cx));
        Ok(true)
    })
}

pub(super) fn toggle_from_menu(id: SessionId, cx: &mut App) {
    let task = toggle(id, cx);
    cx.spawn(async move |_| {
        if let Err(error) = task.await {
            tracing::warn!(%error, "the note lock could not be changed");
        }
    })
    .detach();
}

pub(super) fn glyph(id: &SessionId, color: Hsla, cx: &App) -> Option<gpui::Svg> {
    let revealed = lock::note_locked(id, cx)?;
    Some(
        svg()
            .path(if revealed {
                "editor/LockKeyholeOpenIcon.svg"
            } else {
                "editor/LockPasswordIcon.svg"
            })
            .size(px(14.))
            .flex_shrink_0()
            .text_color(color),
    )
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use desktop_runtime::{Profile, RuntimeHandle};
    use futures::{channel::oneshot, executor::block_on};
    use gpui::TestAppContext;

    use super::*;
    use crate::platform::device_auth;

    #[derive(Clone, Default)]
    struct Reasons(Arc<Mutex<Vec<String>>>);

    impl device_auth::DeviceAuth for Reasons {
        fn available(&self) -> bool {
            true
        }

        fn authenticate(&self, reason: &str) -> oneshot::Receiver<bool> {
            self.0.lock().unwrap().push(reason.into());
            let (sender, receiver) = oneshot::channel();
            let _ = sender.send(false);
            receiver
        }
    }

    #[gpui::test]
    fn each_unlock_prompt_names_what_it_opens_in_the_selected_language(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        block_on(ready.receive()).unwrap();
        let note = SessionId("s-locked".into());
        let reasons = Reasons::default();
        cx.update(|cx| {
            cx.set_global(device_auth::Installed(Arc::new(reasons.clone())));
            lock::install_for_test(runtime.clone(), [note.clone()].into(), cx);
        });

        for (locale, expected) in [
            (
                "en",
                ["open Anarlog", "open this note", "show this note's folder"],
            ),
            (
                "de",
                [
                    "Anarlog zu öffnen",
                    "diese Notiz zu öffnen",
                    "den Ordner dieser Notiz anzuzeigen",
                ],
            ),
        ] {
            cx.update(|cx| cx.set_global(crate::i18n::LocaleState::new(locale)));
            let prompts: [fn(&SessionId, &mut App) -> Task<bool>; 3] = [
                |_, cx| lock::unlock_app(cx),
                |id, cx| reveal_first(id, cx).unwrap(),
                |id, cx| guard(&OpenNote::Reveal(id.clone()), cx).unwrap(),
            ];
            for prompt in prompts {
                cx.update(|cx| prompt(&note, cx)).detach();
                cx.run_until_parked();
            }
            assert_eq!(*reasons.0.lock().unwrap(), expected);
            reasons.0.lock().unwrap().clear();
        }
        block_on(runtime.shutdown()).unwrap();
    }
}
