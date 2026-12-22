use std::time::Duration;

use anlg_desktop_identity::vault::UnfinishedMove;
use desktop_runtime::{RuntimeHandle, RuntimeState, StartupStatus};
use futures::{FutureExt, future::select};
use gpui::{
    App, ClipboardItem, Div, FocusHandle, Global, KeyDownEvent, MouseButton, SharedString, Window,
    div, prelude::*, px,
};

use crate::{
    platform::package,
    ui::{
        a11y::Accessible,
        theme::{MEDIUM, Theme, UiFonts, monospace_font, radius, theme},
    },
};

const DELAY: Duration = Duration::from_millis(400);
const NEEDS_UPDATE: &str = "Your data was updated by a newer version of Anarlog, such as Anarlog Nightly, and this version cannot open it yet. Your existing data was left unchanged. Install the latest version of Anarlog, or keep using the newer app until this version catches up.";
const POLICY_UNREADABLE: &str = "Your organization's settings for Anarlog are missing or can't be read, so Anarlog didn't open or connect to anything. Your existing data was left unchanged. Ask your IT administrator to check managed_settings.json.";
const FOLDER_ELSEWHERE: &str = "An earlier version of Anarlog kept notes and recordings in a folder that isn't on one of this computer's own drives. Your organization keeps Anarlog on this computer, so Anarlog didn't open that folder, and nothing was changed. Ask your IT administrator for help with it.";
const SUPPORT_EMAIL: &str = "team@fastrepl.com";
const SUPPORT_DISCORD_URL: &str = "https://anarlog.so/discord";

#[derive(Clone)]
struct RefusalFocus {
    gate: FocusHandle,
    email: FocusHandle,
    discord: FocusHandle,
    copy_details: FocusHandle,
    quit: FocusHandle,
}

impl RefusalFocus {
    fn new(cx: &App) -> Self {
        Self {
            gate: cx.focus_handle().tab_stop(false).tab_index(0),
            email: cx.focus_handle().tab_stop(true).tab_index(1),
            discord: cx.focus_handle().tab_stop(true).tab_index(2),
            copy_details: cx.focus_handle().tab_stop(true).tab_index(3),
            quit: cx.focus_handle().tab_stop(true).tab_index(4),
        }
    }

    fn contains_window_focus(&self, window: &Window) -> bool {
        [
            &self.gate,
            &self.email,
            &self.discord,
            &self.copy_details,
            &self.quit,
        ]
        .into_iter()
        .any(|handle| handle.is_focused(window))
    }
}

#[derive(Clone)]
pub struct StartupGate {
    notice: Option<Notice>,
    copied: bool,
    focus: RefusalFocus,
}

impl Global for StartupGate {}

#[derive(Clone, Debug, PartialEq)]
enum Notice {
    Loading(SharedString),
    NeedsUpdate(SharedString),
    UnfinishedMove(UnfinishedMove),
    MoveFromElsewhere(UnfinishedMove),
    ManagedPolicy(&'static str),
}

struct Refusal {
    title: &'static str,
    detail: SharedString,
    locale: &'static str,
    paths: Option<(String, String)>,
    email_url: Option<&'static str>,
    copy_text: String,
}

pub fn install(runtime: &RuntimeHandle, cx: &mut App) {
    cx.set_global(StartupGate {
        notice: None,
        copied: false,
        focus: RefusalFocus::new(cx),
    });
    let mut state = runtime.state();
    let mut status = runtime.startup();
    cx.spawn(async move |cx| {
        cx.background_executor().timer(DELAY).await;
        loop {
            let (notice, starting) = {
                let state = state.borrow_and_update();
                (
                    notice(&state, &status.borrow_and_update()),
                    matches!(*state, RuntimeState::Starting),
                )
            };
            cx.update(|cx| {
                if let Some(notice) = &notice {
                    show_in_system_language(notice, sys_locale::get_locale().as_deref(), cx);
                }
                let (copied, focus) = cx
                    .try_global::<StartupGate>()
                    .map(|gate| (gate.notice == notice && gate.copied, gate.focus.clone()))
                    .unwrap_or_else(|| (false, RefusalFocus::new(cx)));
                cx.set_global(StartupGate {
                    notice,
                    copied,
                    focus,
                });
            });
            if !starting {
                return;
            }
            let (changed, _) = select(state.changed().boxed(), status.changed().boxed())
                .await
                .factor_first();
            if changed.is_err() {
                return;
            }
        }
    })
    .detach();
}

fn mark_copied(cx: &mut App) {
    if let Some(gate) = cx.try_global::<StartupGate>().cloned() {
        cx.set_global(StartupGate {
            copied: true,
            ..gate
        });
    }
}

fn notice(state: &RuntimeState, status: &StartupStatus) -> Option<Notice> {
    let detail = match (state, status) {
        (RuntimeState::Closed(Err(error)), _)
            if error
                .to_string()
                .contains("created by a newer version of Anarlog") =>
        {
            return Some(Notice::NeedsUpdate(error.to_string().into()));
        }
        (RuntimeState::Closed(Err(_)), _) if crate::device_only::policy_error().is_some() => {
            return crate::device_only::policy_error().map(Notice::ManagedPolicy);
        }
        (RuntimeState::Closed(Err(_)), StartupStatus::UnfinishedMove(pending)) => {
            return Some(Notice::UnfinishedMove(pending.clone()));
        }
        (RuntimeState::Closed(Err(_)), StartupStatus::MoveFromElsewhere(recorded)) => {
            return Some(Notice::MoveFromElsewhere(recorded.clone()));
        }
        (RuntimeState::Starting, StartupStatus::Opening) => {
            "Checking your local database. This is taking longer than expected.".into()
        }
        (RuntimeState::Starting, StartupStatus::WaitingForLock) => {
            "Another Anarlog process is preparing your data, possibly finishing an update. The app will open automatically when it is ready.".into()
        }
        (RuntimeState::Starting, StartupStatus::Migrating { current, total }) => format!(
            "Migrating your local database ({current} of {total}). This may take a few minutes."
        )
        .into(),
        _ => return None,
    };
    Some(Notice::Loading(detail))
}

fn show_in_system_language(notice: &Notice, system: Option<&str>, cx: &mut App) {
    if let (Notice::ManagedPolicy(_) | Notice::MoveFromElsewhere(_), Some(locale)) =
        (notice, system)
    {
        crate::i18n::set_locale(locale, cx);
    }
}

fn refusal_for(notice: &Notice, cx: &App) -> Option<Refusal> {
    let version = format!(
        "{} ({})",
        package::VERSION,
        package::tray_channel(package::channel())
    );
    let os = format!("{} ({})", std::env::consts::OS, std::env::consts::ARCH);
    match notice {
        Notice::Loading(_) => None,
        Notice::NeedsUpdate(error) => Some(Refusal {
            title: "Anarlog needs an update",
            detail: NEEDS_UPDATE.into(),
            locale: crate::i18n::SOURCE_LOCALE,
            paths: None,
            email_url: Some("mailto:team@fastrepl.com?subject=Anarlog%20update%20help"),
            copy_text: format!(
                "Issue: Database requires a newer version of Anarlog\nVersion: {version}\nOS: {os}\nError: {error}"
            ),
        }),
        Notice::ManagedPolicy(error) => {
            let title = crate::i18n::t_resolved("Anarlog can't open on this computer yet", cx);
            Some(Refusal {
                title: title.text,
                detail: crate::i18n::t(POLICY_UNREADABLE, cx).into(),
                locale: title.locale,
                paths: None,
                email_url: None,
                copy_text: format!(
                    "Issue: Managed settings could not be applied\nVersion: {version}\nOS: {os}\nError: {error}"
                ),
            })
        }
        Notice::MoveFromElsewhere(recorded) => {
            let from = recorded.from.display().to_string();
            let to = recorded.to.display().to_string();
            let title = crate::i18n::t_resolved("Anarlog can't open on this computer yet", cx);
            Some(Refusal {
                title: title.text,
                detail: crate::i18n::t(FOLDER_ELSEWHERE, cx).into(),
                locale: title.locale,
                email_url: None,
                copy_text: format!(
                    "Issue: Recorded storage folder is not on this computer\nVersion: {version}\nOS: {os}\nSetting: vault_path in {}\nPrevious folder: {from}\nCurrent folder: {to}",
                    recorded.to.join("global.json").display()
                ),
                paths: Some((from, to)),
            })
        }
        Notice::UnfinishedMove(pending) => {
            let from = pending.from.display().to_string();
            let to = pending.to.display().to_string();
            Some(Refusal {
                title: "Anarlog can't open your notes yet",
                locale: crate::i18n::SOURCE_LOCALE,
                detail: format!(
                    "Some notes and recordings are still in {from}, a storage folder from an earlier version of Anarlog, and haven't finished moving into {to}. This version doesn't move files, so both folders were left unchanged. Contact support for help finishing the move."
                )
                .into(),
                copy_text: format!(
                    "Issue: Unfinished storage move\nVersion: {version}\nOS: {os}\nPrevious folder: {from}\nCurrent folder: {to}"
                ),
                paths: Some((from, to)),
                email_url: Some("mailto:team@fastrepl.com?subject=Anarlog%20storage%20move%20help"),
            })
        }
    }
}

pub fn refused(cx: &App) -> bool {
    cx.try_global::<StartupGate>()
        .and_then(|gate| gate.notice.as_ref())
        .is_some_and(|notice| !matches!(notice, Notice::Loading(_)))
}

fn path_row(label: &'static str, value: String, mono: Option<SharedString>, colors: &Theme) -> Div {
    div()
        .flex()
        .flex_col()
        .gap_0p5()
        .child(
            div()
                .text_xs()
                .font_weight(MEDIUM)
                .text_color(colors.muted_foreground)
                .child(label),
        )
        .child(
            div()
                .text_xs()
                .text_color(colors.foreground)
                .when_some(mono, |view, font| view.font_family(font))
                .child(value),
        )
}

fn support_link(
    id: &'static str,
    label: &'static str,
    text: &'static str,
    url: &'static str,
    focus: &FocusHandle,
    window: &Window,
    colors: &Theme,
) -> gpui::Stateful<Div> {
    let click_focus = focus.clone();
    div()
        .id(id)
        .track_focus(focus)
        .a11y_link(label)
        .px_1()
        .rounded(radius::SM)
        .border_1()
        .border_color(if focus.is_focused(window) {
            colors.ring
        } else {
            colors.background
        })
        .underline()
        .cursor_pointer()
        .text_color(colors.foreground)
        .on_mouse_down(MouseButton::Left, move |_, window, cx| {
            click_focus.focus(window, cx);
            cx.stop_propagation();
        })
        .on_click(move |_, _, cx| cx.open_url(url))
        .child(text)
}

pub fn is_active(cx: &App) -> bool {
    cx.try_global::<StartupGate>()
        .is_some_and(|gate| gate.notice.is_some())
}

pub fn gate(window: &mut Window, cx: &mut App) -> Option<Div> {
    let gate = cx.try_global::<StartupGate>()?;
    let notice = gate.notice.as_ref()?;
    let colors = theme(window);
    let mono = cx.try_global::<UiFonts>().map(|_| monospace_font(cx));
    let refusal = refusal_for(notice, cx);
    let detail: SharedString = match (&refusal, notice) {
        (Some(refusal), _) => refusal.detail.clone(),
        (None, Notice::Loading(detail)) => detail.clone(),
        (None, _) => unreachable!(),
    };
    let locale = refusal
        .as_ref()
        .map_or(crate::i18n::SOURCE_LOCALE, |refusal| refusal.locale);
    let copied = gate.copied;
    let focus = gate.focus.clone();
    if refusal.is_some() && !focus.contains_window_focus(window) {
        window.focus(&focus.gate, cx);
    }
    Some(
        div()
            .size_full()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .bg(colors.background)
            .text_color(colors.foreground)
            .on_mouse_down(MouseButton::Left, |_, window, _| {
                crate::platform::windows::start_window_move(window)
            })
            .child(
                div()
                    .id("startup-gate")
                    .when_some(refusal.as_ref().map(|r| r.title), |view, title| {
                        view.a11y_group(gpui::Role::Region, title)
                            .track_focus(&focus.gate)
                    })
                    .capture_key_down(|event: &KeyDownEvent, window, cx| {
                        let stroke = &event.keystroke;
                        if stroke.key == "tab"
                            && !stroke.modifiers.control
                            && !stroke.modifiers.alt
                            && !stroke.modifiers.platform
                            && !stroke.modifiers.function
                        {
                            if stroke.modifiers.shift {
                                window.focus_prev(cx);
                            } else {
                                window.focus_next(cx);
                            }
                            cx.stop_propagation();
                        }
                    })
                    .max_w(px(460.))
                    .px_6()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap_3()
                    .text_center()
                    .when_some(refusal.as_ref().map(|r| r.title), |view, title| {
                        view.child(
                            div()
                                .id("startup-title")
                                .a11y_heading(title, 1)
                                .a11y_language(locale)
                                .text_size(px(16.))
                                .font(crate::ui::theme::heading_font())
                                .child(title),
                        )
                    })
                    .child(
                        div()
                            .id("startup-detail")
                            .a11y_text(detail.clone())
                            .a11y_language(locale)
                            .text_sm()
                            .line_height(px(20.))
                            .text_color(colors.muted_foreground)
                            .child(detail),
                    )
                    .when_some(refusal, |view, refusal| {
                        let copy_text = refusal.copy_text;
                        let copy_focus = focus.copy_details.clone();
                        let quit_focus = focus.quit.clone();
                        let copy_label = crate::i18n::t_resolved(
                            if copied {
                                "Copied details"
                            } else {
                                "Copy details"
                            },
                            cx,
                        );
                        view.when_some(refusal.paths, |view, (from, to)| {
                            view.child(
                                div()
                                    .w_full()
                                    .rounded(radius::LG)
                                    .border_1()
                                    .border_color(colors.border)
                                    .bg(colors.muted)
                                    .px_3()
                                    .py_2()
                                    .text_left()
                                    .flex()
                                    .flex_col()
                                    .gap_2()
                                    .child(path_row(
                                        crate::i18n::t("Previous folder", cx),
                                        from,
                                        mono.clone(),
                                        &colors,
                                    ))
                                    .child(path_row(
                                        crate::i18n::t("Current folder", cx),
                                        to,
                                        mono.clone(),
                                        &colors,
                                    )),
                            )
                        })
                        .children(refusal.email_url.map(|email_url| {
                            div()
                                .flex()
                                .flex_wrap()
                                .items_center()
                                .justify_center()
                                .gap_x_3()
                                .gap_y_1()
                                .text_xs()
                                .text_color(colors.muted_foreground)
                                .child("Support:")
                                .child(support_link(
                                    "startup-support-email",
                                    "Email team@fastrepl.com",
                                    SUPPORT_EMAIL,
                                    email_url,
                                    &focus.email,
                                    window,
                                    &colors,
                                ))
                                .child(support_link(
                                    "startup-support-discord",
                                    "Discord (anarlog.so/discord)",
                                    SUPPORT_DISCORD_URL,
                                    SUPPORT_DISCORD_URL,
                                    &focus.discord,
                                    window,
                                    &colors,
                                ))
                        }))
                        .child(
                            div()
                                .mt_2()
                                .flex()
                                .items_center()
                                .justify_center()
                                .gap_2()
                                .child(
                                    div()
                                        .id("startup-copy-details")
                                        .track_focus(&focus.copy_details)
                                        .a11y_button(copy_label.text)
                                        .a11y_language(copy_label.locale)
                                        .h(px(36.))
                                        .px_4()
                                        .rounded(radius::FULL)
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .border_1()
                                        .border_color(if focus.copy_details.is_focused(window) {
                                            colors.ring
                                        } else {
                                            colors.border
                                        })
                                        .bg(colors.secondary)
                                        .text_color(colors.secondary_foreground)
                                        .text_sm()
                                        .font_weight(MEDIUM)
                                        .cursor_pointer()
                                        .hover(|style| style.bg(colors.accent))
                                        .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                                            copy_focus.focus(window, cx);
                                            cx.stop_propagation();
                                        })
                                        .on_click(move |_, _, cx| {
                                            cx.write_to_clipboard(ClipboardItem::new_string(
                                                copy_text.clone(),
                                            ));
                                            mark_copied(cx);
                                        })
                                        .child(copy_label.text),
                                )
                                .child({
                                    let quit = crate::i18n::t_resolved("Quit", cx);
                                    div()
                                        .id("startup-quit")
                                        .track_focus(&focus.quit)
                                        .a11y_button(quit.text)
                                        .a11y_language(quit.locale)
                                        .h(px(36.))
                                        .px_4()
                                        .rounded(radius::FULL)
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .border_1()
                                        .border_color(if focus.quit.is_focused(window) {
                                            colors.muted_foreground
                                        } else {
                                            colors.primary
                                        })
                                        .bg(colors.primary)
                                        .text_color(colors.primary_foreground)
                                        .shadow_xs()
                                        .text_sm()
                                        .font_weight(MEDIUM)
                                        .cursor_pointer()
                                        .hover(|style| style.bg(colors.primary.opacity(0.9)))
                                        .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                                            quit_focus.focus(window, cx);
                                            cx.stop_propagation();
                                        })
                                        .on_click(|_, _, cx| {
                                            std::thread::spawn(|| {
                                                crate::telemetry::close_sentry(Duration::from_secs(
                                                    2,
                                                ))
                                            });
                                            cx.quit()
                                        })
                                        .child(quit.text)
                                }),
                        )
                        .when(copied, |view| {
                            let copied = crate::i18n::t_resolved("Details copied to clipboard", cx);
                            view.child(
                                div()
                                    .id("startup-copy-status")
                                    .a11y_status_language(copied.text, false, copied.locale)
                                    .text_xs()
                                    .text_color(colors.muted_foreground)
                                    .child(copied.text),
                            )
                        })
                    }),
            ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    fn a_policy_refusal_uses_the_system_language_and_keeps_details_in_english(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(|cx| {
            let update = Notice::NeedsUpdate("newer".into());
            show_in_system_language(&update, Some("ko-KR"), cx);
            assert_eq!(crate::i18n::current_locale(cx), "en");

            let policy = Notice::ManagedPolicy("invalid setting");
            show_in_system_language(&policy, Some("ko-KR"), cx);
            assert_eq!(crate::i18n::current_locale(cx), "ko");
            let refusal = refusal_for(&policy, cx).unwrap();
            assert!(
                refusal
                    .copy_text
                    .starts_with("Issue: Managed settings could not be applied\n")
            );
            assert!(refusal.copy_text.ends_with("Error: invalid setting"));
            crate::i18n::set_locale("en", cx);
        });
    }
}
