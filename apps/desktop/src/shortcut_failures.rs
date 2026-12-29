use std::collections::HashMap;

use gpui::{App, Global, SharedString, Subscription};

use crate::application::toasts::{self, Toast};
use crate::dictation::DictationStatus;
use crate::i18n::{self, LocaleState};
use crate::recording_shortcut::RecordingShortcutStatus;

const SHARED: &str = "global-shortcuts-failed";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    Dictation,
    Recording,
}

impl Source {
    fn id(self) -> &'static str {
        match self {
            Self::Dictation => "dictation-shortcut-failed",
            Self::Recording => "recording-shortcut-failed",
        }
    }

    fn other(self) -> Self {
        match self {
            Self::Dictation => Self::Recording,
            Self::Recording => Self::Dictation,
        }
    }

    fn error(self, cx: &App) -> Option<SharedString> {
        match self {
            Self::Dictation => {
                DictationStatus::global(cx).and_then(|status| status.read(cx).error.clone())
            }
            Self::Recording => {
                RecordingShortcutStatus::global(cx).and_then(|status| status.read(cx).error.clone())
            }
        }
    }

    fn retry(self, cx: &mut App) {
        match self {
            Self::Dictation => {
                if let Some(status) = DictationStatus::global(cx) {
                    status.update(cx, |status, cx| status.retry(cx));
                }
            }
            Self::Recording => {
                if let Some(status) = RecordingShortcutStatus::global(cx) {
                    status.update(cx, |status, cx| status.retry(cx));
                }
            }
        }
    }
}

#[derive(Default)]
struct SharedFailure(Option<SharedString>);

impl Global for SharedFailure {}

#[derive(Default)]
struct Relabels(HashMap<&'static str, Subscription>);

impl Global for Relabels {}

pub fn failed(source: Source, message: SharedString, cx: &mut App) {
    let other = source.other();
    let shared = cx.default_global::<SharedFailure>().0.as_ref() == Some(&message);
    let same = other.error(cx).as_ref() == Some(&message);
    let (id, sources) = if shared || same {
        toasts::dismiss(source.id(), cx);
        if same {
            toasts::dismiss(other.id(), cx);
        }
        cx.default_global::<SharedFailure>().0 = Some(message.clone());
        (SHARED, vec![source, other])
    } else {
        (source.id(), vec![source])
    };
    expire_shared(cx);
    let retry = i18n::t_resolved("Retry setup", cx);
    let condition = message.clone();
    let (text, locale) = i18n::message_resolved(&message, cx);
    toasts::show(
        Toast::error(text)
            .locale(locale)
            .id(id)
            .keep_on_action()
            .localized_action(retry, move |_, cx| {
                for source in &sources {
                    if source.error(cx).as_ref() == Some(&condition) {
                        source.retry(cx);
                    }
                }
            }),
        cx,
    );
    let relabel = cx.observe_global::<LocaleState>(move |cx| {
        toasts::relabel(id, i18n::message_resolved(&message, cx), cx);
        toasts::relabel_action(id, i18n::t_resolved("Retry setup", cx), cx);
    });
    cx.default_global::<Relabels>().0.insert(id, relabel);
}

pub fn recovered(source: Source, cx: &mut App) {
    toasts::dismiss(source.id(), cx);
    expire_shared(cx);
}

fn expire_shared(cx: &mut App) {
    let Some(message) = cx.default_global::<SharedFailure>().0.clone() else {
        return;
    };
    let held = [Source::Dictation, Source::Recording]
        .into_iter()
        .any(|source| source.error(cx).as_ref() == Some(&message));
    if !held {
        cx.default_global::<SharedFailure>().0 = None;
        toasts::dismiss(SHARED, cx);
    }
}

#[cfg(test)]
mod tests {
    use std::{cell::RefCell, rc::Rc};

    use gpui::{
        Context, Entity, IntoElement, ParentElement, Render, Role, Styled, TestAppContext, Window,
        div, px, size,
    };

    use super::*;
    use crate::ui::a11y::TestA11yWindow;

    const UNAVAILABLE: &str = "Global shortcuts are unavailable in this desktop session.";

    fn fail(source: Source, message: &str, cx: &mut gpui::VisualTestContext) {
        let message = SharedString::from(message.to_owned());
        cx.update(|_, cx| {
            match source {
                Source::Dictation => DictationStatus::global(cx)
                    .unwrap()
                    .update(cx, |status, _| status.error = Some(message.clone())),
                Source::Recording => RecordingShortcutStatus::global(cx)
                    .unwrap()
                    .update(cx, |status, _| status.error = Some(message.clone())),
            }
            failed(source, message, cx);
        });
    }

    struct ToastHost(Entity<toasts::Toasts>);

    impl Render for ToastHost {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div().size_full().relative().child(self.0.clone())
        }
    }

    fn recover(source: Source, cx: &mut gpui::VisualTestContext) {
        cx.update(|_, cx| {
            match source {
                Source::Dictation => DictationStatus::global(cx)
                    .unwrap()
                    .update(cx, |status, _| status.error = None),
                Source::Recording => RecordingShortcutStatus::global(cx)
                    .unwrap()
                    .update(cx, |status, _| status.error = None),
            }
            recovered(source, cx);
        });
    }

    fn showing(cx: &mut gpui::VisualTestContext) -> Vec<&'static str> {
        cx.update(|_, cx| {
            [Source::Dictation.id(), Source::Recording.id(), SHARED]
                .into_iter()
                .filter(|id| toasts::is_showing(id, cx))
                .collect()
        })
    }

    #[gpui::test]
    fn a_shared_registration_failure_shows_one_retry_toast_in_either_order(
        cx: &mut TestAppContext,
    ) {
        let retries = Rc::new(RefCell::new(Vec::new()));
        let (dictation, recording) = cx.update(|cx| {
            toasts::install(cx);
            (
                DictationStatus::install(cx),
                RecordingShortcutStatus::install(cx),
            )
        });
        let log = retries.clone();
        let _dictation = cx.update(|cx| {
            cx.subscribe(&dictation, move |_, request, _| {
                if matches!(request, crate::dictation::StatusRequest::Retry) {
                    log.borrow_mut().push(Source::Dictation)
                }
            })
        });
        let log = retries.clone();
        let _recording = cx.update(|cx| {
            cx.subscribe(&recording, move |_, request, _| {
                let crate::recording_shortcut::RecordingStatusRequest::Retry = request;
                log.borrow_mut().push(Source::Recording)
            })
        });
        let cx = cx.add_empty_window();

        for (first, second) in [
            (Source::Recording, Source::Dictation),
            (Source::Dictation, Source::Recording),
        ] {
            fail(first, UNAVAILABLE, cx);
            assert_eq!(showing(cx), vec![first.id()]);
            fail(second, UNAVAILABLE, cx);
            assert_eq!(showing(cx), vec![SHARED], "{first:?} then {second:?}");

            retries.borrow_mut().clear();
            assert!(cx.update(|window, cx| toasts::trigger_action(SHARED, window, cx)));
            assert_eq!(*retries.borrow(), vec![second, first]);
            assert_eq!(showing(cx), vec![SHARED], "it stays open while retrying");
            fail(second, UNAVAILABLE, cx);
            assert_eq!(showing(cx), vec![SHARED], "a failed retry keeps one toast");

            recover(first, cx);
            assert_eq!(showing(cx), vec![SHARED], "the other source still fails");
            retries.borrow_mut().clear();
            assert!(cx.update(|window, cx| toasts::trigger_action(SHARED, window, cx)));
            assert_eq!(
                *retries.borrow(),
                vec![second],
                "only the failing source retries"
            );
            fail(second, UNAVAILABLE, cx);
            assert_eq!(showing(cx), vec![SHARED]);
            recover(second, cx);
            assert!(showing(cx).is_empty());
        }

        fail(Source::Recording, UNAVAILABLE, cx);
        cx.update(|_, cx| toasts::dismiss(Source::Recording.id(), cx));
        assert!(showing(cx).is_empty());
        fail(Source::Recording, UNAVAILABLE, cx);
        assert_eq!(
            showing(cx),
            vec![Source::Recording.id()],
            "a retry that fails again after dismissal shows the toast again"
        );

        fail(Source::Dictation, "Shortcut approval was declined.", cx);
        assert_eq!(
            showing(cx),
            vec![Source::Dictation.id(), Source::Recording.id()],
            "different failures keep their own toasts"
        );
    }

    #[test]
    fn a_shown_failure_and_its_retry_follow_a_language_change() {
        let retries = Rc::new(RefCell::new(0));
        let log = retries.clone();
        let window = TestA11yWindow::open(
            size(px(800.), px(600.)),
            |cx| cx.set_global(LocaleState::default()),
            move |_, cx| {
                let toasts = toasts::install(cx);
                DictationStatus::install(cx);
                let recording = RecordingShortcutStatus::install(cx);
                cx.subscribe(&recording, move |_, _, _, _| *log.borrow_mut() += 1)
                    .detach();
                ToastHost(toasts)
            },
        );
        window.update_view(|_, _, cx| {
            RecordingShortcutStatus::global(cx)
                .unwrap()
                .update(cx, |status, _| status.error = Some(UNAVAILABLE.into()));
            failed(Source::Recording, UNAVAILABLE.into(), cx);
        });

        for (pressed, locale) in ["ko", "fr", "en"].into_iter().enumerate() {
            window.set_locale(locale);
            let tree = window.draw_tree();
            let notice = tree.find(Role::Alert, i18n::t_static(locale, UNAVAILABLE));
            assert_eq!(notice.raw().language(), Some(locale));
            let retry = tree.find(Role::Button, i18n::t_static(locale, "Retry setup"));
            assert_eq!(retry.raw().language(), Some(locale));
            window.press(retry.id);
            assert_eq!(*retries.borrow(), pressed + 1);
        }
    }

    #[gpui::test]
    fn a_shared_retry_stays_bound_to_its_message_when_one_source_changes(cx: &mut TestAppContext) {
        let retries = Rc::new(RefCell::new(Vec::new()));
        let (dictation, recording) = cx.update(|cx| {
            toasts::install(cx);
            (
                DictationStatus::install(cx),
                RecordingShortcutStatus::install(cx),
            )
        });
        let log = retries.clone();
        let _dictation = cx.update(|cx| {
            cx.subscribe(&dictation, move |_, request, _| {
                if matches!(request, crate::dictation::StatusRequest::Retry) {
                    log.borrow_mut().push(Source::Dictation)
                }
            })
        });
        let log = retries.clone();
        let _recording = cx.update(|cx| {
            cx.subscribe(&recording, move |_, request, _| {
                let crate::recording_shortcut::RecordingStatusRequest::Retry = request;
                log.borrow_mut().push(Source::Recording)
            })
        });
        let cx = cx.add_empty_window();
        let other = "Shortcut approval was declined.";

        for (held, changed) in [
            (Source::Dictation, Source::Recording),
            (Source::Recording, Source::Dictation),
        ] {
            fail(held, UNAVAILABLE, cx);
            fail(changed, UNAVAILABLE, cx);
            fail(changed, other, cx);
            assert_eq!(showing(cx), vec![changed.id(), SHARED]);
            fail(held, UNAVAILABLE, cx);
            assert_eq!(
                showing(cx),
                vec![changed.id(), SHARED],
                "a repeat of the shared error keeps the other error's toast"
            );
            retries.borrow_mut().clear();
            assert!(cx.update(|window, cx| toasts::trigger_action(SHARED, window, cx)));
            assert_eq!(
                *retries.borrow(),
                vec![held],
                "{changed:?} no longer has this error"
            );
            recover(held, cx);
            recover(changed, cx);
            assert!(showing(cx).is_empty());

            fail(held, UNAVAILABLE, cx);
            fail(changed, UNAVAILABLE, cx);
            recover(changed, cx);
            assert_eq!(showing(cx), vec![SHARED], "{held:?} still has this error");
            fail(changed, other, cx);
            assert_eq!(showing(cx), vec![changed.id(), SHARED]);
            recover(held, cx);
            assert_eq!(
                showing(cx),
                vec![changed.id()],
                "no source has the shared error any more"
            );
            retries.borrow_mut().clear();
            assert!(cx.update(|window, cx| toasts::trigger_action(changed.id(), window, cx)));
            assert_eq!(*retries.borrow(), vec![changed]);
            recover(changed, cx);

            fail(held, UNAVAILABLE, cx);
            fail(changed, UNAVAILABLE, cx);
            cx.update(|_, cx| toasts::dismiss(SHARED, cx));
            fail(changed, other, cx);
            assert_eq!(
                showing(cx),
                vec![changed.id()],
                "a dismissed toast stays closed"
            );
            recover(held, cx);
            assert_eq!(showing(cx), vec![changed.id()]);
            recover(changed, cx);
            assert!(showing(cx).is_empty());
        }
    }
}
