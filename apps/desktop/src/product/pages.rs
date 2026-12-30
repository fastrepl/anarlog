use std::{cell::Cell, rc::Rc};

use gpui::{
    AnyElement, Context, Div, Focusable, Hsla, KeyDownEvent, Pixels, SharedString, Window,
    deferred, div, prelude::*, px,
};
use serde_json::json;

use crate::{
    application::toasts,
    dictation::controller::Phase,
    i18n,
    ui::{
        components::floating,
        theme::{Theme, inset, radius, theme},
    },
    workspace::resource_list,
};

use super::{
    controls::{self, section_title},
    locale,
    preferences_view::{PreferencesView, SelectOption, ShortcutCapture},
};
use crate::ui::a11y::Accessible;

fn page(gap: f32) -> Div {
    div().flex().flex_col().gap(px(gap))
}

fn setting_row(
    title: i18n::LocalizedText,
    detail: Option<SharedString>,
    fixed: bool,
    control: impl IntoElement,
    colors: &Theme,
) -> gpui::Stateful<Div> {
    locked_setting_row(title, detail, None, fixed, control, colors)
}

fn locked_setting_row(
    title: i18n::LocalizedText,
    detail: Option<SharedString>,
    lock: Option<i18n::LocalizedText>,
    fixed: bool,
    control: impl IntoElement,
    colors: &Theme,
) -> gpui::Stateful<Div> {
    controls::locked_setting_row(title.text, detail, lock, fixed, control, colors)
        .a11y_language(title.locale)
}

fn language_options() -> Vec<SelectOption> {
    locale::LANGUAGES
        .iter()
        .map(|(code, name)| SelectOption::new(*code, *name))
        .collect()
}

fn tildify_path(path: &str) -> String {
    tildify_path_in(path, std::env::home_dir().as_deref())
}

fn tildify_path_in(path: &str, home: Option<&std::path::Path>) -> String {
    let Some(home) = home else {
        return path.to_owned();
    };
    let home = home.to_string_lossy();
    let home = home.trim_end_matches(['/', '\\']);
    if home.is_empty() {
        return path.to_owned();
    }
    match path.strip_prefix(home) {
        Some("") => "~".to_owned(),
        Some(rest) if rest.starts_with('/') || rest.starts_with('\\') => format!("~{rest}"),
        _ => path.to_owned(),
    }
}

impl PreferencesView {
    pub(super) fn general(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let colors = theme(window);
        let macos = cfg!(target_os = "macos");
        let main = self.text("ai_language");
        let main_base = locale::base_code(&main);
        let main_value = locale::LANGUAGES
            .iter()
            .find(|(code, _)| *code == main_base)
            .map(|(code, _)| (*code).to_owned())
            .unwrap_or(main);
        let timezone = Some(self.text("timezone"))
            .filter(|zone| !zone.is_empty())
            .unwrap_or_else(locale::system_timezone);
        let timezones = locale::TIMEZONES
            .iter()
            .map(|(zone, label, detail)| SelectOption {
                value: (*zone).into(),
                label: (*label).into(),
                detail: Some((*detail).into()),
                locale: i18n::SOURCE_LOCALE,
            })
            .collect();
        let week_start = Some(self.text("week_start"))
            .filter(|day| !day.is_empty())
            .unwrap_or_else(|| locale::system_week_start().into());
        let theme_choice = match self.text("theme").as_str() {
            "light" => "light",
            "dark" => "dark",
            _ => "system",
        };
        let mut system = vec![
            self.grouped_switch_row(
                "autostart",
                i18n::t_resolved("Start Anarlog at login", cx),
                None,
                true,
                &colors,
                cx,
            ),
            self.grouped_switch_row(
                "automatic_updates",
                i18n::t_resolved("Download updates automatically", cx),
                crate::platform::updater::installs_automatically().then(|| {
                    i18n::t(
                        "Downloaded updates install the next time you open Anarlog.",
                        cx,
                    )
                }),
                true,
                &colors,
                cx,
            ),
            self.grouped_switch_row(
                "restart_for_updates",
                i18n::t_resolved("Restart automatically to install updates", cx),
                Some(i18n::t(
                    "When an update is ready, Anarlog restarts after a 30-second countdown you can cancel. It waits for meetings to end.",
                    cx,
                )),
                true,
                &colors,
                cx,
            ),
        ];
        system.extend(
            self.ready_update(&colors, cx)
                .map(|row| (row.into_any_element(), None)),
        );
        if macos {
            system.push(self.grouped_switch_row(
                "show_app_in_dock",
                i18n::t_resolved("Show in Dock", cx),
                None,
                true,
                &colors,
                cx,
            ));
        }
        system.push(self.grouped_switch_row(
            "show_tray_icon",
            i18n::t_resolved(
                if macos {
                    "Show in menu bar"
                } else {
                    "Show in system tray"
                },
                cx,
            ),
            None,
            true,
            &colors,
            cx,
        ));
        let region = vec![
            (
                setting_row(
                    i18n::t_resolved("Language", cx),
                    Some(i18n::t("Used for the app, transcripts, and summaries", cx).into()),
                    true,
                    self.dropdown_select(
                        "ai_language",
                        language_options(),
                        &main_value,
                        i18n::t_resolved("Select language", cx),
                        self.writable("ai_language"),
                        true,
                        controls::CONTROL_WIDTH,
                        |this, value, cx| this.choose_language(&value, cx),
                        window,
                        cx,
                    ),
                    &colors,
                )
                .id("setting:language")
                .capture_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                    this.language_key(event, window, cx)
                }))
                .into_any_element(),
                None,
            ),
            (
                self.spoken_languages(&colors, window, cx)
                    .into_any_element(),
                None,
            ),
            (
                setting_row(
                    i18n::t_resolved("Timezone", cx),
                    None,
                    true,
                    self.dropdown_select(
                        "timezone",
                        timezones,
                        &timezone,
                        i18n::t_resolved("Select timezone", cx),
                        self.writable("timezone"),
                        true,
                        288.,
                        |this, value, cx| {
                            let value = if value == locale::system_timezone() {
                                String::new()
                            } else {
                                value
                            };
                            this.set("timezone", json!(value), cx)
                        },
                        window,
                        cx,
                    ),
                    &colors,
                )
                .id("setting:timezone")
                .into_any_element(),
                None,
            ),
            (
                setting_row(
                    i18n::t_resolved("Week starts on", cx),
                    None,
                    true,
                    self.dropdown_select(
                        "week_start",
                        vec![
                            SelectOption::localized("sunday", i18n::t_resolved("Sunday", cx)),
                            SelectOption::localized("monday", i18n::t_resolved("Monday", cx)),
                        ],
                        &week_start,
                        i18n::t_resolved("Select day", cx),
                        self.writable("week_start"),
                        false,
                        controls::CONTROL_WIDTH,
                        |this, value, cx| {
                            let value = if value == locale::system_week_start() {
                                String::new()
                            } else {
                                value
                            };
                            this.set("week_start", json!(value), cx)
                        },
                        window,
                        cx,
                    ),
                    &colors,
                )
                .id("setting:week_start")
                .into_any_element(),
                None,
            ),
            self.grouped_switch_row(
                "use_24_hour_time",
                i18n::t_resolved("Use 24-hour time", cx),
                None,
                true,
                &colors,
                cx,
            ),
        ];
        let theme_row = setting_row(
            i18n::t_resolved("Theme", cx),
            None,
            true,
            self.dropdown_select(
                "theme",
                [
                    ("light", i18n::t_resolved("Light", cx)),
                    ("dark", i18n::t_resolved("Dark", cx)),
                    ("system", i18n::t_resolved("System", cx)),
                ]
                .into_iter()
                .map(|(value, label)| SelectOption::localized(value, label))
                .collect(),
                theme_choice,
                i18n::t_resolved("Theme", cx),
                self.writable("theme"),
                false,
                controls::CONTROL_WIDTH,
                |this, value, cx| {
                    super::settings::apply_theme(&value, cx);
                    this.set("theme", json!(value), cx)
                },
                window,
                cx,
            ),
            &colors,
        )
        .id("setting:theme");
        let appearance = [
            (theme_row.into_any_element(), None),
            self.grouped_switch_row(
                "note_full_width",
                i18n::t_resolved("Full width", cx),
                Some(i18n::t(
                    "Stretch note content across the window instead of matching the Ask anything bar.",
                    cx,
                )),
                true,
                &colors,
                cx,
            ),
        ];
        let whats_new = i18n::t_resolved("What's new", cx);
        let mut about = vec![(
            controls::setting_row(
                format!("Anarlog {}", crate::platform::package::VERSION),
                None,
                false,
                controls::outline_button(
                    "settings-whats-new",
                    whats_new.text,
                    true,
                    &colors,
                    Some(Box::new(cx.listener(|_, _, _, cx| {
                        cx.emit(super::OpenSettingsPage("changelog"))
                    }))),
                )
                .focus_ring()
                .a11y_language(whats_new.locale)
                .debug_selector(|| "settings-whats-new".into()),
                &colors,
            )
            .into_any_element(),
            None,
        )];
        if cfg!(target_os = "linux") {
            about.extend(self.menu_items(&colors, cx));
        }
        let focused = window.focused(cx).map(|focus| focus.downgrade());
        let reveal = window
            .use_keyed_state("general-focus", cx, |_, _| (None, Rc::default()))
            .update(cx, |(last, seen_at), _| {
                let stepped = *last != focused;
                *last = focused;
                (stepped, Rc::clone(seen_at))
            });
        let system = self.revealed_rows("general-settings", system, &reveal, window, cx);
        let region = self.revealed_rows("language-region-settings", region, &reveal, window, cx);
        let appearance = self.revealed_rows("appearance-settings", appearance, &reveal, window, cx);
        let about = self.revealed_rows("about-settings", about, &reveal, window, cx);
        let advanced = [(self.advanced_toggle(&colors, cx), ())];
        let (advanced, ()) = self
            .revealed_rows("advanced-toggle", advanced, &reveal, window, cx)
            .remove(0);
        page(32.)
            .children(self.lock_banner(&["automatic_updates"], &colors, cx))
            .child(controls::settings_group(
                "general-settings",
                system,
                &colors,
            ))
            .child(
                div()
                    .child(section_title(i18n::t_resolved("Language & Region", cx)).mb_4())
                    .child(controls::settings_group(
                        "language-region-settings",
                        region,
                        &colors,
                    )),
            )
            .child(
                div()
                    .child(section_title(i18n::t_resolved("Appearance", cx)).mb_4())
                    .child(controls::settings_group(
                        "appearance-settings",
                        appearance,
                        &colors,
                    ))
                    .child(controls::disclosure_section(
                        advanced,
                        self.advanced_open().then(|| {
                            let notes_list = [
                                self.grouped_switch_row(
                                    "sidebar_show_folder",
                                    i18n::t_resolved("Folder", cx),
                                    None,
                                    true,
                                    &colors,
                                    cx,
                                ),
                                self.grouped_switch_row(
                                    "sidebar_show_tags",
                                    i18n::t_resolved("Tags", cx),
                                    None,
                                    true,
                                    &colors,
                                    cx,
                                ),
                            ];
                            div()
                                .flex()
                                .flex_col()
                                .gap_4()
                                .child(section_title(i18n::t_resolved("Notes list", cx)))
                                .child(controls::settings_group(
                                    "notes-list-settings",
                                    self.revealed_rows(
                                        "notes-list-settings",
                                        notes_list,
                                        &reveal,
                                        window,
                                        cx,
                                    ),
                                    &colors,
                                ))
                                .when(macos, |view| {
                                    view.child(self.app_icons(&colors, window, cx))
                                })
                        }),
                    )),
            )
            .child(
                div()
                    .child(section_title(i18n::t_resolved("About", cx)).mb_4())
                    .child(controls::settings_group("about-settings", about, &colors)),
            )
            .into_any_element()
    }

    fn revealed_rows<T>(
        &self,
        id: &'static str,
        rows: impl IntoIterator<Item = (AnyElement, T)>,
        (stepped, seen_at): &(bool, Rc<Cell<Option<Pixels>>>),
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<(AnyElement, T)> {
        let view = cx.entity_id();
        rows.into_iter()
            .enumerate()
            .map(|(index, (row, toggle))| {
                let focus = window
                    .use_keyed_state((id, index), cx, |_, cx| cx.focus_handle())
                    .read(cx)
                    .clone();
                let focused =
                    window.last_input_was_keyboard() && focus.contains_focused(window, cx);
                let row = div()
                    .relative()
                    .w_full()
                    .min_w_0()
                    .track_focus(&focus)
                    .on_any_mouse_down(|_, window, _| window.prevent_default())
                    .child(row)
                    .when(focused, |row| {
                        row.child(
                            div()
                                .absolute()
                                .left_0()
                                .right_0()
                                .top(-super::CONTENT_TOP)
                                .bottom(-super::CONTENT_TOP)
                                .child(resource_list::keep_in_view(
                                    self.page_scroll.clone(),
                                    seen_at.clone(),
                                    *stepped,
                                    view,
                                )),
                        )
                    });
                (row.into_any_element(), toggle)
            })
            .collect()
    }

    fn menu_items(
        &self,
        colors: &Theme,
        cx: &Context<Self>,
    ) -> Vec<(AnyElement, Option<controls::RowToggle>)> {
        let open = i18n::t_resolved("Open", cx);
        let quit = i18n::t_resolved("Quit", cx);
        [
            ("Documentation", "https://docs.anarlog.so"),
            ("Report a Bug", "https://anarlog.so/discord"),
            ("Suggest a Feature", "https://anarlog.so/discord"),
        ]
        .map(|(label, url)| {
            setting_row(
                i18n::t_resolved(label, cx),
                None,
                false,
                controls::text_button(
                    SharedString::from(format!("settings-help:{label}")),
                    open.text,
                    true,
                    colors,
                    Some(Box::new(move |_, _, cx| cx.open_url(url))),
                )
                .focus_ring()
                .a11y_language(open.locale),
                colors,
            )
            .id(SharedString::from(format!("setting:help:{label}")))
        })
        .into_iter()
        .chain([setting_row(
            i18n::t_resolved("Quit Anarlog", cx),
            None,
            false,
            controls::outline_button(
                "settings-quit",
                quit.text,
                true,
                colors,
                Some(Box::new(|_, window, cx| {
                    window.dispatch_action(Box::new(crate::native_events::Quit), cx)
                })),
            )
            .focus_ring()
            .a11y_language(quit.locale),
            colors,
        )
        .id("setting:quit")])
        .map(|row| (row.into_any_element(), None))
        .collect()
    }

    fn choose_language(&mut self, code: &str, cx: &mut Context<Self>) {
        i18n::set_locale(code, cx);
        self.set("ai_language", json!(code), cx);
    }

    fn language_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let search = &self.menu_search.read(cx).buffer;
        if self.menu != Some("ai_language")
            || !self.writable("ai_language")
            || event.keystroke.modifiers.modified()
            || search.marked.is_some()
        {
            return;
        }
        let options = language_options()
            .into_iter()
            .filter(|option| option.matches(&search.text))
            .collect::<Vec<_>>();
        let current = options
            .iter()
            .position(|option| Some(&option.value) == self.language_highlight.as_ref());
        let step = match event.keystroke.key.as_str() {
            "down" => 1,
            "up" => -1,
            "enter" => {
                let Some(index) = current else {
                    return;
                };
                self.close_menu("enter", window, cx);
                self.choose_language(&options[index].value, cx);
                return;
            }
            _ => return,
        };
        if let Some(next) = super::providers::stepped(current, step, options.len()) {
            self.language_highlight = Some(options[next].value.clone());
            self.language_scroll.scroll_to_item(next);
        }
        cx.stop_propagation();
        cx.notify();
    }

    fn spoken_languages(&self, colors: &Theme, window: &Window, cx: &mut Context<Self>) -> Div {
        let main = self.text("ai_language");
        let selected = locale::additional_spoken(&main, &self.text("spoken_languages"));
        let writable = self.writable("spoken_languages");
        let query = self.spoken_input.read(cx).buffer.text.clone();
        let focused = self.spoken_input.focus_handle(cx).is_focused(window);
        let matches = locale::spoken_matches(&query, &main, &selected);
        let open = focused && !query.trim().is_empty();
        let field = div()
            .id("spoken-languages")
            .min_h(px(38.))
            .w_full()
            .px_2()
            .py(px(6.))
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(6.))
            .rounded(radius::WRAPPING_FIELD)
            .border_1()
            .border_color(colors.border)
            .bg(colors.card)
            .text_sm()
            .line_height(px(24.))
            .cursor_text()
            .on_click(cx.listener(|this, _, window, cx| {
                this.spoken_input
                    .update(cx, |input, cx| input.focus_handle(cx).focus(window, cx))
            }))
            .capture_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                this.spoken_key(event.keystroke.key.as_str(), cx)
            }))
            .children(selected.iter().map(|code| {
                let remaining = selected
                    .iter()
                    .filter(|other| *other != code)
                    .cloned()
                    .collect::<Vec<_>>();
                div()
                    .debug_selector(|| format!("spoken-language-{code}"))
                    .h(px(24.))
                    .px_2()
                    .flex()
                    .items_center()
                    .gap_1()
                    .rounded(radius::FULL)
                    .bg(colors.muted)
                    .child(locale::language_name(code))
                    .child({
                        let (remove_label, remove_locale) = i18n::tf_resolved(
                            "Remove {0}",
                            &[("0", &locale::language_name(code))],
                            cx,
                        );
                        i18n::locale_scope(
                            SharedString::from(format!("locale:remove-language-{code}")),
                            remove_locale,
                            div()
                                .id(SharedString::from(format!("remove-language-{code}")))
                                .a11y_button(remove_label)
                                .a11y_disabled(!writable)
                                .ml(px(2.))
                                .when(writable, |view| {
                                    view.cursor_pointer().on_click(cx.listener(
                                        move |this, _, _, cx| {
                                            cx.stop_propagation();
                                            this.set_spoken(remaining.clone(), cx)
                                        },
                                    ))
                                })
                                .child(controls::icon("product/XIcon.svg", 10., colors.foreground)),
                        )
                    })
            }))
            .when(selected.is_empty(), |view| {
                view.child(controls::icon(
                    "Search01Icon.svg",
                    16.,
                    colors.muted_foreground,
                ))
            })
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_w(px(120.))
                    .h(px(24.))
                    .when(selected.is_empty() && query.is_empty(), |view| {
                        let add_language = i18n::t_resolved("Add language", cx);
                        view.child(i18n::locale_scope(
                            "locale:add-language",
                            add_language.locale,
                            div()
                                .id("add-language-placeholder")
                                .a11y_text(add_language.text)
                                .a11y_language(add_language.locale)
                                .absolute()
                                .inset_0()
                                .text_color(colors.muted_foreground)
                                .child(add_language.text),
                        ))
                    })
                    .child(self.spoken_input.clone()),
            );
        let languages_label = i18n::t_resolved("Languages", cx);
        let no_matching = i18n::t_resolved("No matching languages found", cx);
        let options = open.then(|| {
            deferred(
                div()
                    .id("language-options")
                    .a11y_group(gpui::Role::ListBox, languages_label.text)
                    .a11y_language(languages_label.locale)
                    .absolute()
                    .top_full()
                    .left_0()
                    .right_0()
                    .mt_1()
                    .max_h(px(240.))
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .rounded(radius::LG)
                    .border_1()
                    .border_color(colors.border)
                    .bg(colors.card)
                    .shadow_md()
                    .occlude()
                    .when(matches.is_empty(), |view| {
                        view.child(
                            div()
                                .id("no-languages")
                                .a11y_text(no_matching.text)
                                .a11y_language(no_matching.locale)
                                .px_3()
                                .py_2()
                                .text_center()
                                .text_sm()
                                .text_color(colors.muted_foreground)
                                .child(no_matching.text),
                        )
                    })
                    .children(matches.iter().enumerate().map(|(index, code)| {
                        let code = *code;
                        let hover = colors.accent;
                        div()
                            .id(SharedString::from(format!("language-option-{code}")))
                            .a11y_option(
                                locale::language_name(code),
                                self.spoken_index == Some(index),
                            )
                            .a11y_language(i18n::SOURCE_LOCALE)
                            .w_full()
                            .px_3()
                            .py_2()
                            .text_sm()
                            .font_weight(crate::ui::theme::MEDIUM)
                            .truncate()
                            .cursor_pointer()
                            .when(self.spoken_index == Some(index), |view| view.bg(hover))
                            .hover(move |style| style.bg(hover))
                            .on_click(cx.listener(move |this, _, _, cx| this.push_spoken(code, cx)))
                            .child(locale::language_name(code))
                    })),
            )
            .with_priority(1)
        });
        let additional_spoken = i18n::t_resolved("Other languages in your meetings", cx);
        div()
            .w_full()
            .child(
                div()
                    .id("additional-spoken-heading")
                    .a11y_text(additional_spoken.text)
                    .a11y_language(additional_spoken.locale)
                    .mb_3()
                    .text_sm()
                    .line_height(px(20.))
                    .font_weight(crate::ui::theme::MEDIUM)
                    .child(additional_spoken.text),
            )
            .child(div().relative().child(field).children(options))
    }

    fn spoken_key(&mut self, key: &str, cx: &mut Context<Self>) {
        let main = self.text("ai_language");
        let selected = locale::additional_spoken(&main, &self.text("spoken_languages"));
        let query = self.spoken_input.read(cx).buffer.text.clone();
        let matches = locale::spoken_matches(&query, &main, &selected);
        match key {
            "backspace" if query.is_empty() && !selected.is_empty() => {
                self.set_spoken(selected[..selected.len() - 1].to_vec(), cx);
            }
            "down" if !matches.is_empty() => {
                self.spoken_index = Some(
                    self.spoken_index
                        .map_or(0, |index| (index + 1).min(matches.len() - 1)),
                );
            }
            "up" if !matches.is_empty() => {
                self.spoken_index =
                    Some(self.spoken_index.map_or(0, |index| index.saturating_sub(1)));
            }
            "escape" if !query.is_empty() => {
                self.spoken_input
                    .update(cx, |input, cx| input.set_text(String::new(), cx));
            }
            _ => return,
        }
        cx.stop_propagation();
        cx.notify();
    }

    pub(super) fn add_spoken_language(&mut self, cx: &mut Context<Self>) {
        let main = self.text("ai_language");
        let selected = locale::additional_spoken(&main, &self.text("spoken_languages"));
        let query = self.spoken_input.read(cx).buffer.text.clone();
        let matches = locale::spoken_matches(&query, &main, &selected);
        if let Some(code) = self.spoken_index.and_then(|index| matches.get(index)) {
            self.push_spoken(code, cx);
        }
    }

    fn push_spoken(&mut self, code: &str, cx: &mut Context<Self>) {
        let main = self.text("ai_language");
        let mut selected = locale::additional_spoken(&main, &self.text("spoken_languages"));
        selected.push(code.to_owned());
        self.set_spoken(selected, cx);
        self.spoken_index = None;
        self.spoken_input
            .update(cx, |input, cx| input.set_text(String::new(), cx));
    }

    fn set_spoken(&mut self, codes: Vec<String>, cx: &mut Context<Self>) {
        if self.writable("spoken_languages") {
            self.set("spoken_languages", json!(json!(codes).to_string()), cx);
        }
    }

    fn folder_location_row(
        &self,
        row_id: &'static str,
        button_id: &'static str,
        title: i18n::LocalizedText,
        location: &std::path::Path,
        repeated: bool,
        colors: &Theme,
        cx: &Context<Self>,
    ) -> Div {
        let path = location.to_string_lossy().into_owned();
        let shown = tildify_path(&path);
        let row_path = location.to_path_buf();
        let button_path = location.to_path_buf();
        let hover = colors.muted.opacity(0.4);
        let open_folder = i18n::t_resolved("Open folder", cx);
        div()
            .flex()
            .items_center()
            .gap_3()
            .flex_wrap()
            .gap_y_5()
            .child(
                div()
                    .id(row_id)
                    .a11y_button(format!("{}, {shown}", title.text))
                    .a11y_language(title.locale)
                    .ml(px(-8.))
                    .my(px(-8.))
                    .flex_1()
                    .min_w(px(144.))
                    .px_2()
                    .py_2()
                    .flex()
                    .items_center()
                    .gap_2()
                    .rounded(radius::MD)
                    .cursor_pointer()
                    .hover(move |style| style.bg(hover))
                    .on_click(move |_, _, cx| cx.open_with_system(&row_path))
                    .child(controls::icon(
                        "workspace/Folder01Icon.svg",
                        16.,
                        colors.muted_foreground,
                    ))
                    .child(
                        div()
                            .min_w_0()
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(crate::ui::theme::MEDIUM)
                                    .child(title.text),
                            )
                            .child(
                                controls::description(shown, colors)
                                    .a11y_language(i18n::SOURCE_LOCALE)
                                    .truncate(),
                            ),
                    ),
            )
            .child(
                div().w(px(144.)).flex().child(i18n::locale_scope(
                    SharedString::from(format!("locale:{button_id}")),
                    open_folder.locale,
                    (if repeated {
                        controls::text_button
                    } else {
                        controls::outline_button
                    })(
                        button_id,
                        open_folder.text,
                        true,
                        colors,
                        Some(Box::new(move |_, _, cx| cx.open_with_system(&button_path))),
                    )
                    .w_full(),
                )),
            )
    }

    fn data_location(&self, colors: &Theme, cx: &Context<Self>) -> Vec<Div> {
        let Some(locations) = self.storage_locations.as_ref() else {
            return Vec::new();
        };
        let database_dir = locations.separate_database_dir();
        let mut rows = vec![self.folder_location_row(
            "open-data-location",
            "open-data-folder",
            i18n::t_resolved("Data location", cx),
            &locations.data_dir,
            database_dir.is_some(),
            colors,
            cx,
        )];
        if let Some(database_dir) = database_dir {
            rows.push(self.folder_location_row(
                "open-database-location",
                "open-database-folder",
                i18n::t_resolved("Notes database", cx),
                database_dir,
                true,
                colors,
                cx,
            ));
        }
        rows
    }

    fn ready_update(&self, colors: &Theme, cx: &mut Context<Self>) -> Option<gpui::Stateful<Div>> {
        let version = cx
            .try_global::<crate::contracts::ReadyUpdate>()?
            .0
            .clone()?;
        let (title, title_locale) = i18n::tf_resolved(
            "Anarlog {0} is ready to install",
            &[("0", version.as_ref())],
            cx,
        );
        let detail = (self.flag("automatic_updates")
            && crate::platform::updater::installs_automatically())
        .then(|| i18n::t_shared("It installs the next time you open Anarlog.", cx));
        let restart = i18n::t_resolved("Restart to Apply Update", cx);
        Some(
            controls::setting_row(
                title,
                detail,
                false,
                i18n::locale_scope(
                    "locale:restart-to-update",
                    restart.locale,
                    controls::outline_button(
                        "restart-to-update",
                        restart.text,
                        true,
                        colors,
                        Some(Box::new(
                            cx.listener(|_, _, _, cx| cx.emit(super::RestartToUpdate)),
                        )),
                    )
                    .focus_ring(),
                ),
                colors,
            )
            .a11y_language(title_locale),
        )
    }

    fn export_location(&self, colors: &Theme, cx: &mut Context<Self>) -> Div {
        let stored = self.text("export_directory");
        let path = if stored.is_empty() {
            std::env::home_dir()
                .map(|home| home.join("Downloads").to_string_lossy().into_owned())
                .unwrap_or_default()
        } else {
            stored.clone()
        };
        let shown = tildify_path(&path);
        let writable = self.writable("export_directory");
        let open_path = path.clone();
        let hover = colors.muted.opacity(0.4);
        let export_label = i18n::t_resolved("Export location", cx);
        let choose_folder = i18n::t_resolved("Choose folder", cx);
        let reset_label = i18n::t_resolved("Reset to Downloads", cx);
        div()
            .flex()
            .flex_col()
            .gap_3()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .flex_wrap()
                    .gap_y_5()
                    .child(
                        div()
                            .id("open-export-location")
                            .a11y_button(format!("{}, {shown}", export_label.text))
                            .a11y_language(export_label.locale)
                            .ml(px(-8.))
                            .my(px(-8.))
                            .flex_1()
                            .min_w(px(144.))
                            .px_2()
                            .py_2()
                            .flex()
                            .items_center()
                            .gap_2()
                            .rounded(radius::MD)
                            .cursor_pointer()
                            .hover(move |style| style.bg(hover))
                            .on_click(move |_, _, cx| {
                                cx.open_with_system(std::path::Path::new(&open_path))
                            })
                            .child(controls::icon(
                                "workspace/Folder01Icon.svg",
                                16.,
                                colors.muted_foreground,
                            ))
                            .child(
                                div()
                                    .min_w_0()
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_weight(crate::ui::theme::MEDIUM)
                                            .child(export_label.text),
                                    )
                                    .child(
                                        controls::description(shown, colors)
                                            .a11y_language(i18n::SOURCE_LOCALE)
                                            .truncate(),
                                    ),
                            ),
                    )
                    .child(
                        div().w(px(144.)).flex().child(i18n::locale_scope(
                            "locale:choose-export-folder",
                            choose_folder.locale,
                            controls::outline_button(
                                "choose-export-folder",
                                choose_folder.text,
                                writable,
                                colors,
                                Some(Box::new(
                                    cx.listener(|this, _, _, cx| this.choose_export_folder(cx)),
                                )),
                            )
                            .w_full(),
                        )),
                    ),
            )
            .when(!stored.is_empty(), |view| {
                view.child(
                    div()
                        .id("reset-export-folder")
                        .a11y_button(reset_label.text)
                        .a11y_language(reset_label.locale)
                        .ml(px(-8.))
                        .px_2()
                        .text_xs()
                        .font_weight(crate::ui::theme::MEDIUM)
                        .text_color(colors.primary)
                        .cursor_pointer()
                        .child(reset_label.text)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.set("export_directory", json!(""), cx)
                        })),
                )
            })
    }

    fn choose_export_folder(&mut self, cx: &mut Context<Self>) {
        let receiver = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(i18n::t("Choose export folder", cx).into()),
        });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = receiver.await else {
                return;
            };
            if let Some(path) = paths.into_iter().next() {
                let _ = this.update(cx, |this, cx| {
                    this.set(
                        "export_directory",
                        json!(path.to_string_lossy().into_owned()),
                        cx,
                    )
                });
            }
        })
        .detach();
    }

    fn app_icons(&self, colors: &Theme, window: &Window, cx: &mut Context<Self>) -> Div {
        const OPTIONS: [(&str, &str); 10] = [
            ("default", "Default"),
            ("stable", "Production"),
            ("anagram", "Anagram"),
            ("dev", "Blueprint"),
            ("staging", "Sketch"),
            ("journal", "Field Journal"),
            ("notepad", "Notepad"),
            ("stone", "Stone"),
            ("typewriter-key", "Typewriter Key"),
            ("walnut", "Walnut"),
        ];
        let pro = super::account::is_pro(cx);
        let stored = self.text("app_icon");
        let default = crate::platform::system_settings::DEFAULT_ICON;
        fn resolve(value: &'static str) -> &'static str {
            if value == "default" {
                crate::platform::system_settings::DEFAULT_ICON
            } else {
                value
            }
        }
        let current = OPTIONS
            .iter()
            .find(|(value, _)| *value == stored)
            .map_or(default, |(value, _)| resolve(value));
        let dark = matches!(
            window.appearance(),
            gpui::WindowAppearance::Dark | gpui::WindowAppearance::VibrantDark
        );
        let sky = |light: u32, dark_color: u32, alpha: f32| {
            Hsla::from(gpui::rgb(if dark { dark_color } else { light })).opacity(alpha)
        };
        let writable = self.writable("app_icon");
        let requires_pro = i18n::t_resolved("Requires Anarlog Pro", cx);
        div()
            .flex()
            .flex_col()
            .gap_4()
            .child(section_title(i18n::t_resolved("App icon", cx)))
            .child(
                div().flex().flex_wrap().gap_3().children(
                    OPTIONS
                        .into_iter()
                        .filter(|(value, _)| *value == "default" || *value != default)
                        .map(|(value, _)| {
                            let name = resolve(value);
                            let selected = name == current;
                            let locked = !pro && !selected;
                            let preview =
                                if matches!(name, "stable" | "anagram" | "dev" | "staging") {
                                    format!(
                                        "product/app-icons/{name}-{}.png",
                                        if dark { "dark" } else { "light" }
                                    )
                                } else {
                                    format!("product/app-icons/{name}.png")
                                };
                            div()
                                .id(SharedString::from(format!("app-icon-{value}")))
                                .a11y_radio(
                                    if locked {
                                        format!("{name}, {}", requires_pro.text)
                                    } else {
                                        name.to_owned()
                                    },
                                    selected,
                                )
                                .a11y_language(if locked {
                                    requires_pro.locale
                                } else {
                                    i18n::SOURCE_LOCALE
                                })
                                .group(SharedString::from(format!("app-icon-{value}")))
                                .relative()
                                .p(px(2.))
                                .pb(px(10.))
                                .cursor_pointer()
                                .when(selected, |view| {
                                    view.child(
                                        div()
                                            .absolute()
                                            .bottom(px(2.))
                                            .left(px(11.))
                                            .w(px(56.))
                                            .h(px(16.))
                                            .rounded(radius::FULL)
                                            .shadow(vec![gpui::BoxShadow {
                                                color: sky(0x38bdf8, 0x7dd3fc, 0.6),
                                                offset: gpui::point(px(0.), px(0.)),
                                                blur_radius: px(12.),
                                                spread_radius: px(0.),
                                                inset: false,
                                            }]),
                                    )
                                    .child(
                                        div()
                                            .absolute()
                                            .bottom(px(6.))
                                            .left(px(23.))
                                            .w(px(32.))
                                            .h(px(6.))
                                            .rounded(radius::FULL)
                                            .shadow(vec![gpui::BoxShadow {
                                                color: sky(0x7dd3fc, 0xbae6fd, 0.9),
                                                offset: gpui::point(px(0.), px(0.)),
                                                blur_radius: px(3.),
                                                spread_radius: px(0.),
                                                inset: false,
                                            }]),
                                    )
                                })
                                .child(
                                    div()
                                        .relative()
                                        .size(px(64.))
                                        .when(selected, |view| view.top(px(-6.)))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .rounded(radius::XL)
                                        .overflow_hidden()
                                        .child(
                                            gpui::img(SharedString::from(preview))
                                                .flex_shrink_0()
                                                .size(px(74.24))
                                                .group_hover(
                                                    SharedString::from(format!("app-icon-{value}")),
                                                    |style| style.size(px(77.44)),
                                                ),
                                        ),
                                )
                                .when(locked, |view| {
                                    view.child(
                                        div()
                                            .absolute()
                                            .right(px(4.))
                                            .bottom(px(12.))
                                            .size(px(20.))
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .rounded(radius::FULL)
                                            .border_1()
                                            .border_color(colors.border)
                                            .bg(colors.background)
                                            .shadow_xs()
                                            .child(controls::icon(
                                                "product/LockPasswordIcon.svg",
                                                12.,
                                                colors.muted_foreground,
                                            )),
                                    )
                                })
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if locked {
                                        cx.emit(super::PlanRequired);
                                    } else if writable {
                                        this.set("app_icon", json!(value), cx);
                                    }
                                }))
                        }),
                ),
            )
    }

    pub(super) fn notifications(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = theme(window);
        let enabled = !self.flag("notification_disabled");
        let sound = match self.text("notification_completion_sound_name").as_str() {
            sound @ ("ready" | "success" | "chime" | "sparkle" | "bloom") => sound.to_owned(),
            _ => "ready".to_owned(),
        };
        let bounce = !cfg!(target_os = "macos") || self.flag("show_app_in_dock");
        let detect = self.flag("notification_detect");
        let mut rows = vec![
            self.grouped_inverted_switch_row(
                "notification_disabled",
                i18n::t_resolved("Allow notifications", cx),
                &colors,
                cx,
            ),
            self.grouped_switch_row(
                "notification_summary_complete",
                i18n::t_resolved("Summary ready", cx),
                None,
                enabled,
                &colors,
                cx,
            ),
            self.grouped_switch_row(
                "notification_event",
                i18n::t_resolved("Upcoming meetings", cx),
                None,
                enabled,
                &colors,
                cx,
            ),
            self.grouped_switch_row(
                "notification_recording",
                i18n::t_resolved("Recording reminders", cx),
                None,
                enabled,
                &colors,
                cx,
            ),
            self.grouped_switch_row(
                "notification_completion_sound",
                i18n::t_resolved("Play a sound when a summary or sync finishes", cx),
                None,
                enabled,
                &colors,
                cx,
            ),
        ];
        if self.flag("notification_completion_sound") {
            let preview_label = i18n::t_resolved("Preview", cx);
            rows.push((
                setting_row(
                    i18n::t_resolved("Sound", cx),
                    None,
                    true,
                    div()
                        .w_full()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(div().flex_1().min_w_0().child(self.dropdown_select(
                            "notification_completion_sound_name",
                            vec![
                                SelectOption::localized("ready", i18n::t_resolved("Ready", cx)),
                                SelectOption::localized("success", i18n::t_resolved("Success", cx)),
                                SelectOption::localized("chime", i18n::t_resolved("Chime", cx)),
                                SelectOption::localized("sparkle", i18n::t_resolved("Sparkle", cx)),
                                SelectOption::localized("bloom", i18n::t_resolved("Bloom", cx)),
                            ],
                            &sound,
                            i18n::t_resolved("Select sound", cx),
                            enabled && self.writable("notification_completion_sound_name"),
                            false,
                            controls::CONTROL_WIDTH - 72.,
                            |this, value, cx| {
                                preview_sound(&value);
                                this.set("notification_completion_sound_name", json!(value), cx)
                            },
                            window,
                            cx,
                        )))
                        .child(i18n::locale_scope(
                            "locale:preview-sound",
                            preview_label.locale,
                            controls::outline_button(
                                "preview-sound",
                                preview_label.text,
                                enabled,
                                &colors,
                                Some(Box::new(move |_, _, _| preview_sound(&sound))),
                            ),
                        )),
                    &colors,
                )
                .into_any_element(),
                None,
            ));
        } else {
            self.close_disabled_menu("notification_completion_sound_name", false, window, cx);
        }
        div()
            .flex()
            .flex_col()
            .gap_2()
            .child(controls::settings_group(
                "notification-settings",
                rows,
                &colors,
            ))
            .child(controls::disclosure_section(
                self.advanced_toggle(&colors, cx),
                self.advanced_open().then(|| {
                    div()
                        .flex()
                        .flex_col()
                        .gap_6()
                        .child(self.switch_row(
                            "notification_cloudsync_complete",
                            i18n::t_resolved("Sync finished", cx),
                            None,
                            enabled,
                            &colors,
                            cx,
                        ))
                        .when(bounce, |view| {
                            view.child(self.switch_row(
                                "notification_bounce",
                                i18n::t_resolved("Bounce the app icon", cx),
                                None,
                                enabled,
                                &colors,
                                cx,
                            ))
                        })
                        .when(cfg!(target_os = "macos"), |view| {
                            view.child(self.switch_row(
                                "respect_dnd",
                                i18n::t_resolved("Stay quiet during Do Not Disturb", cx),
                                None,
                                enabled && (self.flag("notification_event") || detect),
                                &colors,
                                cx,
                            ))
                        })
                }),
            ))
            .into_any_element()
    }

    fn detection_settings(
        &self,
        enabled: bool,
        colors: &Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<Div> {
        let threshold = self
            .value("mic_active_threshold")
            .as_f64()
            .map(|value| (value as i64).to_string())
            .unwrap_or_default();
        let delay_label = i18n::t_resolved("Ask after the microphone is in use for", cx);
        let delay = setting_row(
            delay_label,
            None,
            true,
            self.dropdown_select(
                "mic_active_threshold",
                [
                    ("5", i18n::t_resolved("5 sec", cx)),
                    ("10", i18n::t_resolved("10 sec", cx)),
                    ("15", i18n::t_resolved("15 sec", cx)),
                    ("30", i18n::t_resolved("30 sec", cx)),
                    ("60", i18n::t_resolved("1 min", cx)),
                    ("120", i18n::t_resolved("2 min", cx)),
                ]
                .into_iter()
                .map(|(value, label)| SelectOption::localized(value, label))
                .collect(),
                &threshold,
                delay_label,
                enabled && self.writable("mic_active_threshold"),
                false,
                controls::CONTROL_WIDTH,
                |this, value, cx| {
                    if let Ok(seconds) = value.parse::<u64>() {
                        this.set("mic_active_threshold", json!(seconds), cx)
                    }
                },
                window,
                cx,
            ),
            colors,
        );
        let ignored = div()
            .w_full()
            .flex()
            .flex_col()
            .gap_3()
            .when(!enabled, |view| view.opacity(0.5))
            .child({
                let exclude_label = i18n::t_resolved("Apps to ignore", cx);
                div()
                    .id("exclude-apps-label")
                    .a11y_text(exclude_label.text)
                    .a11y_language(exclude_label.locale)
                    .text_sm()
                    .font_weight(crate::ui::theme::MEDIUM)
                    .child(exclude_label.text)
            })
            .child(self.excluded_apps(enabled, colors, window, cx));
        controls::settings_group(
            "detection-settings",
            [
                (delay.into_any_element(), None),
                (ignored.into_any_element(), None),
            ],
            colors,
        )
    }

    fn excluded_apps(
        &self,
        enabled: bool,
        colors: &Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        use crate::meeting::automation::detect;
        const MENU: &str = "excluded-apps";
        let installed = crate::meeting::automation::installed_apps(cx);
        let ignored = detect::parse_ids(&self.text("ignored_platforms"));
        let included = detect::parse_ids(&self.text("included_platforms"));
        let writable =
            enabled && self.writable("ignored_platforms") && self.writable("included_platforms");
        self.close_disabled_menu(MENU, writable, window, cx);
        let open = writable && self.menu == Some(MENU);
        let name = |id: &str| {
            installed
                .iter()
                .find(|app| app.id == id)
                .map_or_else(|| id.to_owned(), |app| app.name.clone())
        };
        let default_badge = i18n::t_resolved("(default)", cx);
        let search_apps = i18n::t_resolved("Search installed apps...", cx);
        let no_apps = i18n::t_resolved("No apps found.", cx);
        let badges = detect::excluded_ids(&installed, &ignored, &included)
            .into_iter()
            .enumerate()
            .map(|(index, id)| {
                let default = detect::DEFAULT_IGNORED.contains(&id.as_str());
                let text = if default {
                    colors.muted_foreground
                } else {
                    colors.secondary_foreground
                };
                let (remove_label, remove_locale) =
                    i18n::tf_resolved("Remove {0}", &[("0", &name(&id))], cx);
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .px_2()
                    .py(px(2.))
                    .rounded(radius::FULL)
                    .border_1()
                    .border_color(gpui::transparent_black())
                    .bg(if default { colors.accent } else { colors.muted })
                    .text_xs()
                    .line_height(px(16.))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(text)
                    .child(name(&id))
                    .when(default, |view| {
                        view.child(
                            div()
                                .text_size(px(10.))
                                .opacity(0.7)
                                .child(default_badge.text),
                        )
                    })
                    .child(i18n::locale_scope(
                        ("locale:excluded-app-remove", index),
                        remove_locale,
                        div()
                            .id(("excluded-app-remove", index))
                            .a11y_button(remove_label)
                            .a11y_disabled(!writable)
                            .ml(px(2.))
                            .size(px(12.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .child(controls::icon("chat/XIcon.svg", 10., text))
                            .when(writable, |view| {
                                view.on_click(cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.toggle_excluded(&id, cx);
                                }))
                            }),
                    ))
            });
        let trigger = div()
            .id(MENU)
            .role(gpui::Role::ComboBox)
            .aria_label(search_apps.text)
            .aria_expanded(open)
            .a11y_disabled_language(!writable, search_apps.locale)
            .min_h(px(38.))
            .w_full()
            .p_2()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_2()
            .rounded(radius::WRAPPING_FIELD)
            .border_1()
            .border_color(colors.border)
            .cursor_text()
            .children(badges)
            .child(
                div()
                    .text_sm()
                    .text_color(colors.muted_foreground)
                    .child(search_apps.text),
            )
            .when(writable, |view| {
                view.on_click(cx.listener(move |this, _, window, cx| {
                    this.menu = Some(MENU);
                    this.menu_opener = window.focused(cx);
                    this.menu_search.update(cx, |search, cx| {
                        search.set_placeholder(search_apps.text);
                        search.set_text(String::new(), cx);
                    });
                    cx.notify();
                }))
            });
        let menu = open.then(|| {
            let query = self.menu_search.read(cx).buffer.text.clone();
            let apps = detect::excludable(&installed, &ignored, &included, &query);
            let empty = apps.is_empty();
            let options_height = px(250.).min(window.viewport_size().height - px(72.));
            let ring = floating::ring(*colors)
                .debug_selector(|| "excluded-apps-menu".into())
                .mt_1()
                .occlude();
            ring.child(
                floating::panel(*colors)
                    .overflow_hidden()
                    .child(
                        div()
                            .h(px(40.))
                            .px_3()
                            .flex()
                            .items_center()
                            .gap_2()
                            .border_b_1()
                            .border_color(colors.border)
                            .text_sm()
                            .child(controls::icon(
                                "Search01Icon.svg",
                                16.,
                                colors.foreground.opacity(0.5),
                            ))
                            .child(div().flex_1().h(px(20.)).child(self.menu_search.clone())),
                    )
                    .when(empty, |view| {
                        view.child(
                            div().py_6().flex().justify_center().child(
                                div()
                                    .id("no-excluded-apps")
                                    .a11y_text(no_apps.text)
                                    .a11y_language(no_apps.locale)
                                    .px_2()
                                    .py(px(6.))
                                    .text_sm()
                                    .text_color(colors.muted_foreground)
                                    .child(no_apps.text),
                            ),
                        )
                    })
                    .when(!empty, |view| {
                        view.child(
                            div()
                                .id("excluded-apps-options")
                                .w_0()
                                .min_w_full()
                                .max_h(options_height)
                                .overflow_y_scroll()
                                .p(inset::MENU)
                                .flex()
                                .flex_col()
                                .children(apps.into_iter().enumerate().map(|(index, app)| {
                                    let hover = colors.accent;
                                    div()
                                        .id(("excluded-app-option", index))
                                        .a11y_option(app.name.clone(), false)
                                        .px_3()
                                        .py(px(6.))
                                        .flex()
                                        .items_center()
                                        .gap_2()
                                        .rounded(floating::inner_radius(inset::MENU))
                                        .text_sm()
                                        .cursor_pointer()
                                        .hover(move |style| style.bg(hover))
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .truncate()
                                                .child(app.name.clone()),
                                        )
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.toggle_excluded(&app.id, cx)
                                        }))
                                })),
                        )
                    }),
            )
        });
        div()
            .relative()
            .w_full()
            .child(trigger)
            .child(controls::dropdown_focusing(
                "excluded-apps-menu",
                menu,
                false,
                Some(self.menu_search.read(cx).focus_handle(cx)),
                |this: &mut Self| this.menu = None,
                window,
                cx,
            ))
    }

    fn toggle_excluded(&mut self, id: &str, cx: &mut Context<Self>) {
        use crate::meeting::automation::detect;
        let (ignored, included) = detect::toggle_excluded(
            id,
            &detect::parse_ids(&self.text("ignored_platforms")),
            &detect::parse_ids(&self.text("included_platforms")),
        );
        self.menu = None;
        self.set("ignored_platforms", json!(json!(ignored).to_string()), cx);
        self.set("included_platforms", json!(json!(included).to_string()), cx);
    }

    pub(super) fn meetings(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        const ACCESS_WIDTH: f32 = 240.;
        let colors = theme(window);
        let pro = super::account::is_pro(cx);
        let macos = cfg!(target_os = "macos");
        let windows = cfg!(target_os = "windows");
        let share = self.text("default_meeting_share_access");
        let only_me = i18n::t_resolved("Only me", cx);
        let notify = !self.flag("notification_disabled");
        let detect = self.flag("notification_detect");
        let automatic = self.flag("auto_start_scheduled_meetings");
        let reminders = detect && notify && self.flag("notification_recording");
        let countdown_detail = if !automatic {
            i18n::t("Inactive because automatic recording is disabled.", cx)
        } else if !reminders {
            i18n::t(
                "Inactive because call detection or recording notifications are off.",
                cx,
            )
        } else {
            i18n::t(
                "When another app uses the microphone, you have 5 seconds to cancel before recording starts.",
                cx,
            )
        };
        let section = |title, group| div().child(section_title(title).mb_4()).child(group);
        let access = self.dropdown_select(
            "default_meeting_share_access",
            vec![
                SelectOption::localized("me", only_me),
                SelectOption::localized(
                    "participants",
                    i18n::t_resolved("People in the meeting", cx),
                ),
                SelectOption::localized(
                    "workspace",
                    i18n::t_resolved("Everyone in the workspace", cx),
                ),
            ],
            &share,
            only_me,
            self.writable("default_meeting_share_access"),
            false,
            ACCESS_WIDTH,
            |this, value, cx| this.set("default_meeting_share_access", json!(value), cx),
            window,
            cx,
        );
        let narrow = window.viewport_size().width < px(640.);
        let mut privacy = vec![(
            setting_row(
                i18n::t_resolved("Who can open new meeting notes", cx),
                None,
                false,
                div()
                    .when(narrow, |view| view.w_full())
                    .child(div().w(px(ACCESS_WIDTH)).max_w_full().child(access)),
                &colors,
            )
            .when(narrow, |row| {
                row.flex_col().flex_nowrap().items_stretch().gap_2()
            })
            .into_any_element(),
            None,
        )];
        if !windows {
            privacy.push(self.grouped_switch_row(
                "consent_auto_send_chat",
                i18n::t_resolved("Post a recording notice in the meeting chat", cx),
                None,
                true,
                &colors,
                cx,
            ));
        }
        let gated = |(row, toggle): (AnyElement, Option<controls::RowToggle>),
                     cx: &mut Context<Self>| {
            (
                plan_gate(pro, div().w_full().child(row), cx)
                    .w_full()
                    .into_any_element(),
                toggle,
            )
        };
        let upcoming = vec![
            self.grouped_switch_row(
                "home_upcoming_meetings_only",
                i18n::t_resolved("Show only meetings in Upcoming", cx),
                Some(i18n::t(
                    "Hides events without other attendees or a meeting link. Calendar still shows every event.",
                    cx,
                )),
                true,
                &colors,
                cx,
            ),
            self.grouped_switch_row(
                "auto_pre_meeting_brief",
                i18n::t_resolved("Prepare a brief before meetings", cx),
                Some(i18n::t(
                    "When you open an upcoming meeting, or an hour before it starts, writes a short brief from related earlier notes, such as past meetings with the same people or the same recurring series. Your AI model receives the meeting's details and those notes.",
                    cx,
                )),
                true,
                &colors,
                cx,
            ),
            gated(
                self.grouped_gated_switch_row(
                    "auto_start_scheduled_meetings",
                    i18n::t_resolved("Record scheduled meetings automatically", cx),
                    None,
                    pro,
                    true,
                    &colors,
                    cx,
                ),
                cx,
            ),
            gated(
                self.grouped_gated_switch_row(
                    "auto_join_scheduled_meetings",
                    i18n::t_resolved("Open the meeting link when recording starts", cx),
                    None,
                    pro,
                    automatic,
                    &colors,
                    cx,
                ),
                cx,
            ),
        ];
        let mut recording = Vec::new();
        if !windows {
            recording.push(self.grouped_switch_row(
                "notification_detect",
                i18n::t_resolved("Ask to record when a call starts", cx),
                (!notify).then(|| {
                    i18n::t(
                        "Turn on notifications in Notifications to get this prompt.",
                        cx,
                    )
                }),
                notify,
                &colors,
                cx,
            ));
        }
        recording.push(self.grouped_switch_row(
            "auto_start_open_note",
            i18n::t_resolved("Record calls automatically in new notes", cx),
            Some(countdown_detail),
            self.flag("auto_start_open_note") || (reminders && automatic),
            &colors,
            cx,
        ));
        if !windows {
            recording.push(self.grouped_switch_row(
                "auto_stop_meetings",
                i18n::t_resolved("Stop recording when the meeting ends", cx),
                None,
                true,
                &colors,
                cx,
            ));
        }
        recording.push(self.grouped_switch_row(
            "floating_bar_enabled",
            i18n::t_resolved("Show the floating recording bar", cx),
            None,
            true,
            &colors,
            cx,
        ));
        let mut memos = Vec::new();
        if !windows {
            memos.push(self.grouped_switch_row(
                "capture_meeting_chat",
                i18n::t_resolved("Save the meeting chat to Memos", cx),
                None,
                true,
                &colors,
                cx,
            ));
        }
        if macos || windows {
            memos.push(self.grouped_switch_row(
                "capture_shared_screens",
                i18n::t_resolved("Save shared screens to Memos", cx),
                None,
                true,
                &colors,
                cx,
            ));
        }
        let summary = self.grouped_switch_row(
            "auto_summarize_meetings",
            i18n::t_resolved("Summarize meetings automatically", cx),
            Some(i18n::t(
                "Applies to recordings and imported audio or transcripts. You can still generate summaries manually.",
                cx,
            )),
            true,
            &colors,
            cx,
        );
        page(32.)
            .children(self.lock_banner(
                &["auto_start_scheduled_meetings", "auto_pre_meeting_brief"],
                &colors,
                cx,
            ))
            .child(section(
                i18n::t_resolved("Privacy", cx),
                controls::settings_group("meeting-privacy-settings", privacy, &colors),
            ))
            .child(section(
                i18n::t_resolved("Upcoming meetings", cx),
                controls::settings_group("upcoming-meetings-settings", upcoming, &colors),
            ))
            .child(section(
                i18n::t_resolved("Recording", cx),
                controls::settings_group("recording-settings", recording, &colors),
            ))
            .child(section(
                i18n::t_resolved("Memos", cx),
                controls::settings_group("memos-settings", memos, &colors),
            ))
            .child(section(
                i18n::t_resolved("Summary", cx),
                controls::settings_group("summary-settings", [summary], &colors),
            ))
            .child(
                section(
                    i18n::t_resolved("Audio", cx),
                    controls::settings_group(
                        "audio-settings",
                        [(
                            self.microphone_row("Also used for dictation.", window, cx),
                            None,
                        )],
                        &colors,
                    ),
                )
                .when(!windows, |view| {
                    view.child(controls::disclosure_section(
                        self.advanced_toggle(&colors, cx),
                        self.advanced_open().then(|| {
                            div()
                                .flex()
                                .flex_col()
                                .gap_8()
                                .child(self.detection_settings(
                                    detect && notify,
                                    &colors,
                                    window,
                                    cx,
                                ))
                                .children(self.camera_section(window, cx))
                        }),
                    ))
                }),
            )
            .into_any_element()
    }

    fn recording_keys(&self, cx: &gpui::App) -> Vec<String> {
        let stored = self.text("recording_shortcut");
        if stored.trim().is_empty() {
            return Vec::new();
        }
        let assigned = crate::recording_shortcut::RecordingShortcutStatus::global(cx)
            .and_then(|status| status.read(cx).assigned_shortcut.clone());
        match assigned.as_deref() {
            Some(assigned) if !assigned.is_empty() => {
                super::dictation_shortcut::portal_labels(assigned)
            }
            _ => super::dictation_shortcut::labels(&stored),
        }
    }

    fn dictation_keys(&self, cx: &gpui::App) -> Vec<String> {
        let assigned = crate::dictation::DictationStatus::global(cx)
            .and_then(|status| status.read(cx).assigned_shortcut.clone());
        match assigned.as_deref() {
            Some(assigned) if !assigned.is_empty() => {
                super::dictation_shortcut::portal_labels(assigned)
            }
            _ => super::dictation_shortcut::labels(&self.text("dictation_shortcut")),
        }
    }

    fn recording_shortcut_row(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let colors = theme(window);
        let writable = self.writable("recording_shortcut");
        let stored = self.text("recording_shortcut");
        let capturing = self.shortcut_capture == Some(ShortcutCapture::Recording);
        let status = crate::recording_shortcut::RecordingShortcutStatus::global(cx);
        let status_error = status
            .as_ref()
            .and_then(|status| status.read(cx).error.clone());
        let keys = self.recording_keys(cx);
        let shortcut_label = i18n::t_resolved("Recording shortcut", cx);
        let press_shortcut = i18n::t_resolved("Press shortcut…", cx);
        let none_label = i18n::t_resolved("None", cx);
        let clear_label = i18n::t_resolved("Clear recording shortcut", cx);
        let retry = status
            .zip(status_error)
            .filter(|_| !capturing && !stored.trim().is_empty());
        let pill_a11y_label = if capturing {
            press_shortcut.text.to_owned()
        } else if keys.is_empty() {
            format!("{}, {}", shortcut_label.text, none_label.text)
        } else {
            format!("{}, {}", shortcut_label.text, keys.join(" "))
        };
        let pill_a11y_locale = if capturing {
            press_shortcut.locale
        } else {
            shortcut_label.locale
        };
        let pill = shortcut_button(
            "recording-shortcut",
            &self.recording_shortcut_focus.clone().tab_stop(writable),
            (pill_a11y_label, pill_a11y_locale),
            !writable,
            capturing.then_some(press_shortcut.text),
            keys,
            none_label.text,
            &colors,
        )
        .when(writable, |view| {
            view.on_click(cx.listener(|this, _, window, cx| {
                this.toggle_shortcut_capture(ShortcutCapture::Recording, window, cx)
            }))
            .capture_key_down(cx.listener(
                |this, event: &KeyDownEvent, window, cx| {
                    this.record_shortcut(ShortcutCapture::Recording, event, window, cx)
                },
            ))
        });
        let clear = (capturing && writable && !stored.trim().is_empty()).then(|| {
            self.recorder_button(
                ShortcutCapture::Recording,
                0,
                "clear-recording-shortcut",
                clear_label,
                controls::icon("product/TrashIcon.svg", 14., colors.muted_foreground)
                    .into_any_element(),
                &colors,
                cx,
            )
            .on_click(cx.listener(|this, _, window, cx| {
                this.clear_recording_shortcut(cx);
                this.recording_shortcut_focus.focus(window, cx);
            }))
            .into_any_element()
        });
        let control = shortcut_controls(
            pill,
            retry.map(|(status, error)| {
                shortcut_retry("recording-shortcut-retry", error, &colors, cx, move |cx| {
                    status.update(cx, |status, cx| status.retry(cx))
                })
            }),
            capturing.then(|| self.shortcut_cancel(&colors, cx)),
            clear,
        );

        div()
            .w_full()
            .child(setting_row(shortcut_label, None, false, control, &colors))
            .into_any_element()
    }

    fn microphone_row(
        &self,
        note: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = theme(window);
        let stored = self.text("microphone_device");
        let mut devices = self.microphones.clone();
        devices.sort();
        devices.dedup();
        let unavailable = !stored.is_empty() && !devices.contains(&stored);
        if unavailable {
            devices.insert(0, stored.clone());
        }
        let current_default = i18n::t_resolved("Current default", cx);
        let unavailable_suffix = i18n::t("(Unavailable — using current default)", cx);
        let options = std::iter::once(SelectOption::localized("", current_default))
            .chain(devices.into_iter().map(|device| {
                let label = if unavailable && device == stored {
                    format!("{device} {unavailable_suffix}")
                } else {
                    device.clone()
                };
                SelectOption::new(device, label)
            }))
            .collect();
        setting_row(
            i18n::t_resolved("Microphone", cx),
            Some(i18n::t(note, cx).into()),
            true,
            self.dropdown_select(
                "microphone_device",
                options,
                &stored,
                current_default,
                self.writable("microphone_device"),
                false,
                controls::CONTROL_WIDTH,
                |this, value, cx| this.set("microphone_device", json!(value), cx),
                window,
                cx,
            ),
            &colors,
        )
        .into_any_element()
    }

    pub(super) fn privacy(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let colors = theme(window);
        let lock_label = i18n::t_resolved("Require unlocking to open Anarlog", cx);
        let retention = self.text("audio_retention");
        let retention_keys = ["audio_retention", "save_recordings"];
        let section = |title, group| div().child(section_title(title).mb_4()).child(group);
        let shared = [
            self.switch_row(
                "telemetry_consent",
                i18n::t_resolved("Share usage data", cx),
                None,
                true,
                &colors,
                cx,
            ),
            self.switch_row(
                "crash_reporting_consent",
                i18n::t_resolved("Share error reports", cx),
                None,
                true,
                &colors,
                cx,
            ),
        ]
        .map(|row| (row, None));
        let keep_label = i18n::t_resolved("Keep recordings", cx);
        let keep_recordings = locked_setting_row(
            keep_label,
            None,
            retention_keys
                .into_iter()
                .find_map(|key| self.lock_note(key, cx)),
            true,
            self.dropdown_select(
                "audio_retention",
                [
                    ("none", i18n::t_resolved("Don't save", cx)),
                    ("oneDay", i18n::t_resolved("1 day", cx)),
                    ("threeDays", i18n::t_resolved("3 days", cx)),
                    ("oneWeek", i18n::t_resolved("1 week", cx)),
                    ("oneMonth", i18n::t_resolved("1 month", cx)),
                    ("forever", i18n::t_resolved("Forever", cx)),
                ]
                .into_iter()
                .map(|(value, label)| SelectOption::localized(value, label))
                .collect(),
                &retention,
                keep_label,
                retention_keys.into_iter().all(|key| self.writable(key)),
                false,
                controls::CONTROL_WIDTH,
                |this, value, cx| {
                    this.set("save_recordings", json!(value != "none"), cx);
                    this.set("audio_retention", json!(value), cx);
                },
                window,
                cx,
            ),
            &colors,
        );
        let lock = {
            let available = self.lock_available;
            let checked = self.flag("lock_app") && available;
            setting_row(
                lock_label,
                (!available).then_some(
                    i18n::t(
                        "Device authentication is not available on this computer.",
                        cx,
                    )
                    .into(),
                ),
                false,
                controls::switch(
                    "switch-lock_app",
                    checked,
                    available && !self.authenticating && self.writable("lock_app"),
                    &colors,
                    cx.listener(move |this, _, _, cx| this.toggle_lock(!checked, cx)),
                )
                .aria_label(lock_label.text),
                &colors,
            )
            .id("setting:lock_app")
        };
        let device = [keep_recordings.into_any_element(), lock.into_any_element()]
            .into_iter()
            .chain(
                self.data_location(&colors, cx)
                    .into_iter()
                    .map(|row| row.w_full().into_any_element()),
            )
            .chain([self
                .export_location(&colors, cx)
                .w_full()
                .into_any_element()])
            .map(|row| (row, None));
        page(32.)
            .children(self.lock_banner(
                &[
                    "telemetry_consent",
                    "crash_reporting_consent",
                    "audio_retention",
                    "save_recordings",
                ],
                &colors,
                cx,
            ))
            .child(section(
                i18n::t_resolved("Shared with Anarlog", cx),
                controls::settings_group("shared-with-anarlog-settings", shared, &colors),
            ))
            .child(section(
                i18n::t_resolved("On this device", cx),
                controls::settings_group("on-this-device-settings", device, &colors),
            ))
            .into_any_element()
    }

    pub(super) fn dictation(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let colors = theme(window);
        let pro = super::account::is_pro(cx);
        let dictation = [
            self.grouped_gated_switch_row(
                "dictation_enabled",
                i18n::t_resolved("Enable dictation", cx),
                None,
                pro,
                true,
                &colors,
                cx,
            ),
            (
                div()
                    .w_full()
                    .child(self.dictation_shortcut_control(&colors, cx))
                    .into_any_element(),
                None,
            ),
            self.grouped_gated_switch_row(
                "dictation_live_preview",
                i18n::t_resolved("Live transcript preview", cx),
                None,
                pro,
                true,
                &colors,
                cx,
            ),
            self.grouped_gated_switch_row(
                "dictation_hands_free",
                i18n::t_resolved("Hands-free dictation", cx),
                None,
                pro,
                true,
                &colors,
                cx,
            ),
        ];
        let audio = [
            (
                self.microphone_row("Also used for meetings.", window, cx),
                None,
            ),
            (self.dictation_model_row(&colors, cx), None),
        ];
        page(32.)
            .child(plan_gate(
                pro,
                div()
                    .flex()
                    .flex_col()
                    .gap_8()
                    .child(controls::settings_group(
                        "dictation-settings",
                        dictation,
                        &colors,
                    ))
                    .child(controls::settings_group(
                        "dictation-audio-settings",
                        audio,
                        &colors,
                    ))
                    .when(self.flag("dictation_enabled"), |view| {
                        view.child(self.dictation_status(&colors, cx))
                    })
                    .child({
                        let try_label = i18n::t_resolved("Try dictation", cx);
                        div()
                            .flex()
                            .flex_col()
                            .gap_2()
                            .text_sm()
                            .child(
                                div()
                                    .id("try-dictation-label")
                                    .a11y_text(try_label.text)
                                    .a11y_language(try_label.locale)
                                    .child(try_label.text),
                            )
                            .child(
                                div()
                                    .min_h(px(64.))
                                    .px_3()
                                    .py_2()
                                    .rounded(radius::WRAPPING_FIELD)
                                    .border_1()
                                    .border_color(colors.input)
                                    .shadow_xs()
                                    .child(controls::localized_input(
                                        &self.dictation_try,
                                        i18n::t_resolved(
                                            "Click here, then use your dictation shortcut.",
                                            cx,
                                        )
                                        .locale,
                                    )),
                            )
                    })
                    .children(self.last_dictation(&colors, cx)),
                cx,
            ))
            .into_any_element()
    }

    fn dictation_model_row(&self, colors: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let (value, value_locale): (SharedString, _) = match dictation_model_label(
            &self.text("current_stt_provider"),
            &self.text("current_stt_model"),
        ) {
            Some(label) => (label.into(), i18n::SOURCE_LOCALE),
            None => {
                let unset = i18n::t_resolved("Not set up", cx);
                (unset.text.into(), unset.locale)
            }
        };
        let change = i18n::t_resolved("Change", cx);
        setting_row(
            i18n::t_resolved("Speech-to-text", cx),
            Some(
                i18n::t(
                    "Dictation uses the model you pick in Voice. If that model can't transcribe a dictation, Pro accounts may fall back to Pro cloud transcription.",
                    cx,
                )
                .into(),
            ),
            false,
            div()
                .flex()
                .items_center()
                .gap_3()
                .child(
                    div()
                        .id("dictation-model")
                        .a11y_text(value.clone())
                        .a11y_language(value_locale)
                        .text_sm()
                        .text_color(colors.muted_foreground)
                        .child(value),
                )
                .child(i18n::locale_scope(
                    "locale:dictation-model-change",
                    change.locale,
                    controls::outline_button(
                        "dictation-model-change",
                        change.text,
                        true,
                        colors,
                        Some(Box::new(cx.listener(|_, _: &gpui::ClickEvent, _, cx| {
                            cx.emit(super::OpenSettingsPage("transcription"))
                        }))),
                    ),
                )),
            colors,
        )
        .into_any_element()
    }

    fn dictation_shortcut_control(&self, colors: &Theme, cx: &mut Context<Self>) -> Div {
        let status = crate::dictation::DictationStatus::global(cx);
        let unavailable = status.as_ref().and_then(|status| {
            let current = status.read(cx);
            current
                .error
                .clone()
                .filter(|_| !current.ready && current.phase == Phase::Idle)
        });
        let keys = self.dictation_keys(cx);
        let capturing = self.shortcut_capture == Some(ShortcutCapture::Dictation);
        let enabled = super::account::is_pro(cx) && self.writable("dictation_shortcut");
        let shortcut_label = i18n::t_resolved("Dictation shortcut", cx);
        let press_shortcut = i18n::t_resolved("Press shortcut…", cx);
        let retry = status.zip(unavailable).filter(|_| {
            !capturing
                && self.section == "shortcuts"
                && super::account::is_pro(cx)
                && self.flag("dictation_enabled")
        });
        let a11y = if capturing {
            (press_shortcut.text.to_owned(), press_shortcut.locale)
        } else {
            (
                format!("{}, {}", shortcut_label.text, keys.join(" ")),
                shortcut_label.locale,
            )
        };
        let managed = !self.writable("dictation_shortcut");
        let button = shortcut_button(
            "dictation-shortcut",
            &self.dictation_shortcut_focus.clone().tab_stop(enabled),
            a11y,
            managed,
            capturing.then_some(press_shortcut.text),
            keys,
            "",
            colors,
        )
        .when(!managed, |view| {
            view.on_click(
                cx.listener(move |this, event: &gpui::ClickEvent, window, cx| {
                    if enabled || !event.is_keyboard() {
                        this.toggle_shortcut_capture(ShortcutCapture::Dictation, window, cx)
                    }
                }),
            )
            .capture_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                this.record_shortcut(ShortcutCapture::Dictation, event, window, cx)
            }))
        });
        let presets = [
            ("Fn", i18n::t_resolved("Fn / Globe", cx)),
            ("RightCommand", i18n::t_resolved("Right Command", cx)),
        ]
        .into_iter()
        .filter(|_| capturing && cfg!(target_os = "macos"))
        .enumerate()
        .map(|(index, (value, label))| {
            self.recorder_button(
                ShortcutCapture::Dictation,
                index,
                value,
                label,
                div().px_1().text_xs().child(label.text).into_any_element(),
                colors,
                cx,
            )
            .on_click(cx.listener(move |this, _, window, cx| {
                this.save_dictation_shortcut(value.into(), cx);
                this.dictation_shortcut_focus.focus(window, cx);
            }))
            .into_any_element()
        })
        .collect::<Vec<_>>();
        let control = shortcut_controls(
            button,
            retry.map(|(status, error)| {
                shortcut_retry("dictation-shortcut-retry", error, colors, cx, move |cx| {
                    status.update(cx, |status, cx| status.retry(cx))
                })
            }),
            capturing.then(|| self.shortcut_cancel(colors, cx)),
            presets,
        );
        div()
            .w_full()
            .child(setting_row(shortcut_label, None, false, control, colors))
    }

    #[allow(clippy::too_many_arguments)]
    fn recorder_button(
        &self,
        target: ShortcutCapture,
        index: usize,
        id: &'static str,
        label: i18n::LocalizedText,
        content: AnyElement,
        colors: &Theme,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<Div> {
        let hover = colors.accent;
        div()
            .id(id)
            .a11y_button(label.text)
            .a11y_language(label.locale)
            .track_focus(&self.recorder_focus[index].clone().tab_stop(true))
            .h(px(28.))
            .min_w(px(28.))
            .px(px(6.))
            .flex()
            .flex_shrink_0()
            .items_center()
            .justify_center()
            .rounded(radius::FULL)
            .whitespace_nowrap()
            .text_color(colors.muted_foreground)
            .cursor_pointer()
            .hover(move |style| style.bg(hover))
            .focus_visible(move |style| style.bg(hover))
            .on_key_down(cx.listener(move |this, event: &KeyDownEvent, window, cx| {
                this.recorder_key(target, index, event, window, cx)
            }))
            .child(content)
    }

    fn shortcut_cancel(&self, colors: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let cancel = i18n::t_resolved("Cancel", cx);
        div()
            .id("cancel-shortcut-capture")
            .a11y_button(cancel.text)
            .a11y_language(cancel.locale)
            .h(px(28.))
            .px(px(6.))
            .flex()
            .flex_shrink_0()
            .items_center()
            .rounded(radius::FULL)
            .cursor_pointer()
            .hover(|style| style.bg(colors.accent))
            .on_click(cx.listener(|this, _, _, cx| this.cancel_shortcut_capture(cx)))
            .child(keycap("Esc".into(), colors))
            .into_any_element()
    }

    pub(super) fn shortcuts(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let colors = theme(window);
        let pro = super::account::is_pro(cx);
        let section = |title, group| div().child(section_title(title).mb_4()).child(group);
        let query = self.shortcut_query.trim();
        let capture = self.shortcut_capture;
        let dictation = capture == Some(ShortcutCapture::Dictation)
            || shortcut_matches(query, "Dictation shortcut", &self.dictation_keys(cx), cx);
        let recording = capture == Some(ShortcutCapture::Recording)
            || shortcut_matches(query, "Recording shortcut", &self.recording_keys(cx), cx);
        let mut global = Vec::new();
        if dictation {
            global.push((
                plan_gate(pro, self.dictation_shortcut_control(&colors, cx), cx)
                    .w_full()
                    .into_any_element(),
                None,
            ));
        }
        if recording {
            global.push((self.recording_shortcut_row(window, cx), None));
        }
        let fixed = FIXED_SHORTCUTS
            .iter()
            .filter_map(|(title, rows)| {
                let rows = rows
                    .iter()
                    .filter_map(|(label, modifiers, key)| {
                        let keys = fixed_keys(*modifiers, key);
                        if !shortcut_matches(query, label, &keys, cx) {
                            return None;
                        }
                        let row = setting_row(
                            i18n::t_resolved(label, cx),
                            None,
                            false,
                            div()
                                .id(SharedString::from(format!("shortcut-keys:{label}")))
                                .debug_selector(|| format!("shortcut-keys:{label}"))
                                .a11y_text(keys.join(" "))
                                .h(px(32.))
                                .flex()
                                .items_center()
                                .child(keycap(shortcut_label(&keys), &colors)),
                            &colors,
                        );
                        Some((row.into_any_element(), None))
                    })
                    .collect::<Vec<_>>();
                (!rows.is_empty()).then(|| {
                    section(
                        i18n::t_resolved(title, cx),
                        controls::settings_group(
                            SharedString::from(format!("shortcut-settings:{title}")),
                            rows,
                            &colors,
                        ),
                    )
                })
            })
            .collect::<Vec<_>>();
        let no_results = (global.is_empty() && fixed.is_empty()).then(|| {
            let text = i18n::t_resolved("No shortcuts match your search.", cx);
            div()
                .id("shortcut-search-empty")
                .debug_selector(|| "shortcut-search-empty".into())
                .a11y_status_language(text.text, false, text.locale)
                .py_6()
                .text_sm()
                .text_color(colors.muted_foreground)
                .child(text.text)
        });
        page(32.)
            .children(no_results)
            .when(!global.is_empty(), |page| {
                page.child(section(
                    i18n::t_resolved("In any app", cx),
                    controls::settings_group("global-shortcut-settings", global, &colors),
                ))
            })
            .children(fixed)
            .into_any_element()
    }

    fn dictation_status(&self, colors: &Theme, cx: &mut Context<Self>) -> AnyElement {
        use crate::dictation::DictationStatus;
        let Some(status) = DictationStatus::global(cx) else {
            return div().into_any_element();
        };
        let current = status.read(cx);
        let label = i18n::t_resolved(
            dictation_status_label(
                current.phase,
                current.ready,
                current.error.is_some(),
                self.dictation_access_missing
                    .contains(&crate::platform::permissions::Permission::Microphone),
            ),
            cx,
        );
        let error = current
            .error
            .as_ref()
            .map(|error| SharedString::from(i18n::message_resolved(error, cx).0));
        let cancel_unavailable =
            current.ready && current.cancel_shortcut_unavailable && error.is_none();
        let missing = self
            .dictation_access_missing
            .iter()
            .map(|permission| {
                i18n::t_resolved(
                    match permission {
                        crate::platform::permissions::Permission::Microphone => {
                            "Allow microphone access to dictate."
                        }
                        _ => "Allow Accessibility access so dictation can type into other apps.",
                    },
                    cx,
                )
            })
            .collect::<Vec<_>>();
        let open_permissions = i18n::t_resolved("Open Permissions", cx);
        let active = current.phase != Phase::Idle;
        let retry = status.clone();
        let cancel = status.clone();
        let retry_label = i18n::t_resolved("Retry setup", cx);
        let cancel_label = i18n::t_resolved("Cancel dictation", cx);
        let cancel_hint = i18n::t_resolved(
            "Keyboard cancel shortcut is not assigned by your desktop. Use the Cancel button to cancel dictation.",
            cx,
        );
        div()
            .id("dictation-status")
            .a11y_status_language(label.text, false, label.locale)
            .p_4()
            .rounded(radius::GROUP)
            .border_1()
            .border_color(colors.border)
            .text_sm()
            .child(label.text)
            .when(!missing.is_empty(), |view| {
                view.children(missing.into_iter().map(|line| {
                    div()
                        .id(line.text)
                        .a11y_text(line.text)
                        .a11y_language(line.locale)
                        .mt_2()
                        .text_color(colors.alert_foreground)
                        .child(line.text)
                }))
                .child(i18n::locale_scope(
                    "locale:dictation-open-permissions",
                    open_permissions.locale,
                    controls::outline_button(
                        "dictation-open-permissions",
                        open_permissions.text,
                        true,
                        colors,
                        Some(Box::new(cx.listener(|_, _: &gpui::ClickEvent, _, cx| {
                            cx.emit(super::OpenSettingsPage("permissions"))
                        }))),
                    )
                    .mt_2(),
                ))
            })
            .when(cancel_unavailable, |view| {
                view.child(
                    div()
                        .id("dictation-cancel-unavailable")
                        .a11y_text(cancel_hint.text)
                        .a11y_language(cancel_hint.locale)
                        .mt_2()
                        .text_color(colors.muted_foreground)
                        .child(cancel_hint.text),
                )
            })
            .when_some(error, |view, error| {
                view.child(i18n::locale_scope(
                    "locale:dictation-retry",
                    retry_label.locale,
                    controls::outline_button(
                        "dictation-retry",
                        retry_label.text,
                        true,
                        colors,
                        Some(Box::new(move |_, _, cx| {
                            retry.update(cx, |status, cx| status.retry(cx))
                        })),
                    )
                    .aria_description(error.clone())
                    .tooltip(crate::ui::components::tooltip(error))
                    .mt_2(),
                ))
            })
            .when(active, |view| {
                view.child(i18n::locale_scope(
                    "locale:dictation-cancel",
                    cancel_label.locale,
                    controls::outline_button(
                        "dictation-cancel",
                        cancel_label.text,
                        true,
                        colors,
                        Some(Box::new(move |_, _, cx| {
                            cancel.update(cx, |status, cx| status.cancel(cx))
                        })),
                    )
                    .mt_2(),
                ))
            })
            .into_any_element()
    }

    fn last_dictation(&self, colors: &Theme, cx: &mut Context<Self>) -> Option<AnyElement> {
        let transcript = crate::dictation::DictationStatus::global(cx)?
            .read(cx)
            .last_transcript
            .clone();
        if transcript.is_empty() {
            return None;
        }
        let copied = self.dictation_copied.as_ref() == Some(&transcript);
        let copy = transcript.clone();
        let copy_label = i18n::t_resolved(
            if copied {
                "Copied"
            } else {
                "Copy last dictation"
            },
            cx,
        );
        let last_label = i18n::t_resolved("Last dictation", cx);
        Some(
            div()
                .flex()
                .flex_col()
                .gap_3()
                .child(
                    div()
                        .id("last-dictation-label")
                        .a11y_text(last_label.text)
                        .a11y_language(last_label.locale)
                        .text_sm()
                        .font_weight(crate::ui::theme::MEDIUM)
                        .child(last_label.text),
                )
                .child(
                    div()
                        .p_4()
                        .rounded(radius::GROUP)
                        .border_1()
                        .border_color(colors.border)
                        .text_sm()
                        .child(transcript),
                )
                .child(div().flex().child(i18n::locale_scope(
                    "locale:dictation-copy",
                    copy_label.locale,
                    controls::outline_button(
                        "dictation-copy",
                        copy_label.text,
                        true,
                        colors,
                        Some(Box::new(cx.listener(
                            move |this, _: &gpui::ClickEvent, _, cx| {
                                cx.write_to_clipboard(gpui::ClipboardItem::new_string(
                                    copy.to_string(),
                                ));
                                this.dictation_copied = Some(copy.clone());
                                cx.notify();
                            },
                        ))),
                    ),
                )))
                .into_any_element(),
        )
    }

    pub(super) fn vocabulary(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let colors = theme(window);
        let terms = stored_terms(&self.text("personalization_dictionary_terms"));
        let enabled =
            super::account::is_pro(cx) && self.writable("personalization_dictionary_terms");
        div()
            .flex()
            .flex_col()
            .gap_4()
            .child(section_title(i18n::t_resolved("Vocabulary", cx)))
            .child(plan_gate(
                super::account::is_pro(cx),
                div()
                    .flex()
                    .flex_col()
                    .gap_4()
                    .child(
                        div()
                            .h(px(36.))
                            .pl_4()
                            .pr_1()
                            .flex()
                            .items_center()
                            .gap_2()
                            .rounded(radius::FULL)
                            .border_1()
                            .border_color(colors.border)
                            .bg(colors.card)
                            .text_sm()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .h(px(20.))
                                    .line_height(px(20.))
                                    .flex()
                                    .items_center()
                                    .child(controls::localized_input(
                                        &self.dictionary_input,
                                        i18n::t_resolved(
                                            "Add names, jargon, or product terms to prefer",
                                            cx,
                                        )
                                        .locale,
                                    )),
                            )
                            .child({
                                let add_label = i18n::t_resolved("Add", cx);
                                div()
                                    .id("add-dictionary-term")
                                    .a11y_button(add_label.text)
                                    .a11y_disabled_language(!enabled, add_label.locale)
                                    .h(px(28.))
                                    .px_3()
                                    .flex()
                                    .items_center()
                                    .gap_1()
                                    .rounded(radius::FULL)
                                    .bg(colors.foreground)
                                    .text_color(colors.background)
                                    .text_sm()
                                    .font_weight(crate::ui::theme::MEDIUM)
                                    .when(enabled, |view| {
                                        view.cursor_pointer().on_click(cx.listener(
                                            |this, _, _, cx| this.add_dictionary_terms(cx),
                                        ))
                                    })
                                    .child(controls::icon(
                                        "product/PlusIcon.svg",
                                        14.,
                                        colors.background,
                                    ))
                                    .child(add_label.text)
                            }),
                    )
                    .when(terms.is_empty(), |view| {
                        let empty_title = i18n::t_resolved("Your dictionary is empty", cx);
                        let empty_tip = i18n::t_resolved(
                            "Tip: Add teammate names, acronyms, company jargon, and product terms.",
                            cx,
                        );
                        view.child(
                            div()
                                .min_h(px(160.))
                                .px_6()
                                .flex()
                                .flex_col()
                                .items_center()
                                .justify_center()
                                .text_center()
                                .child(
                                    controls::icon(
                                        "product/BookOpen01Icon.svg",
                                        20.,
                                        colors.muted_foreground,
                                    )
                                    .mb_3(),
                                )
                                .child(
                                    div()
                                        .id("dictionary-empty-title")
                                        .a11y_text(empty_title.text)
                                        .a11y_language(empty_title.locale)
                                        .text_sm()
                                        .font(crate::ui::theme::heading_font())
                                        .child(empty_title.text),
                                )
                                .child(
                                    div()
                                        .id("dictionary-empty-tip")
                                        .a11y_text(empty_tip.text)
                                        .a11y_language(empty_tip.locale)
                                        .mt_1()
                                        .w_full()
                                        .text_xs()
                                        .text_color(colors.muted_foreground)
                                        .child(empty_tip.text),
                                ),
                        )
                    })
                    .when(!terms.is_empty(), |view| {
                        view.child(
                            div()
                                .rounded(radius::LG)
                                .overflow_hidden()
                                .border_1()
                                .border_color(colors.border)
                                .bg(colors.card)
                                .children(terms.iter().enumerate().map(|(index, term)| {
                                    let remaining = terms
                                        .iter()
                                        .filter(|other| *other != term)
                                        .cloned()
                                        .collect::<Vec<_>>();
                                    div()
                                        .min_h(px(48.))
                                        .py_3()
                                        .pl_4()
                                        .pr_3()
                                        .flex()
                                        .items_center()
                                        .justify_between()
                                        .gap_3()
                                        .when(index > 0, |view| {
                                            view.border_t_1().border_color(colors.border)
                                        })
                                        .child(div().text_sm().child(term.clone()))
                                        .child(
                                            div()
                                                .id(SharedString::from(format!(
                                                    "remove-term-{index}"
                                                )))
                                                .size(px(28.))
                                                .flex()
                                                .items_center()
                                                .justify_center()
                                                .rounded(radius::FULL)
                                                .when(enabled, |view| {
                                                    view.cursor_pointer().on_click(cx.listener(
                                                        move |this, _, _, cx| {
                                                            this.set(
                                                                "personalization_dictionary_terms",
                                                                json!(json!(remaining).to_string()),
                                                                cx,
                                                            );
                                                        },
                                                    ))
                                                })
                                                .child(controls::icon(
                                                    "product/XIcon.svg",
                                                    16.,
                                                    colors.muted_foreground,
                                                )),
                                        )
                                })),
                        )
                    }),
                cx,
            ))
            .into_any_element()
    }

    pub(super) fn toggle_shortcut_capture(
        &mut self,
        target: ShortcutCapture,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let next = if self.shortcut_capture == Some(target) {
            None
        } else {
            Some(target)
        };
        self.set_shortcut_capture(next, cx);
        if let Some(target) = next {
            match target {
                ShortcutCapture::Dictation => {
                    toasts::dismiss(DICTATION_SHORTCUT_INVALID, cx);
                    self.dictation_shortcut_focus.focus(window, cx);
                }
                ShortcutCapture::Recording => {
                    toasts::dismiss(RECORDING_SHORTCUT_INVALID, cx);
                    self.recording_shortcut_focus.focus(window, cx);
                }
            }
        }
        cx.notify();
    }

    pub(super) fn record_shortcut(
        &mut self,
        target: ShortcutCapture,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use super::dictation_shortcut::{Recorded, record};
        if self.shortcut_capture != Some(target) {
            return;
        }
        cx.stop_propagation();
        if event.is_held {
            return;
        }
        let stroke = &event.keystroke;
        if stroke.key == "tab" && !stroke.modifiers.shift && self.recorder_stops(target) > 0 {
            self.recorder_focus[0].focus(window, cx);
            return;
        }
        match record(stroke) {
            Recorded::Cancel => {
                self.set_shortcut_capture(None, cx);
                cx.notify();
            }
            Recorded::Ignore => {}
            Recorded::Shortcut(shortcut) => match target {
                ShortcutCapture::Dictation => self.save_dictation_shortcut(shortcut, cx),
                ShortcutCapture::Recording => self.save_recording_shortcut(shortcut, cx),
            },
        }
    }

    fn recorder_stops(&self, target: ShortcutCapture) -> usize {
        match target {
            ShortcutCapture::Dictation if cfg!(target_os = "macos") => 2,
            ShortcutCapture::Dictation => 0,
            ShortcutCapture::Recording => usize::from(
                self.writable("recording_shortcut")
                    && !self.text("recording_shortcut").trim().is_empty(),
            ),
        }
    }

    fn recorder_key(
        &mut self,
        target: ShortcutCapture,
        index: usize,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.shortcut_capture != Some(target) {
            return;
        }
        let field = match target {
            ShortcutCapture::Dictation => self.dictation_shortcut_focus.clone(),
            ShortcutCapture::Recording => self.recording_shortcut_focus.clone(),
        };
        let stroke = &event.keystroke;
        match stroke.key.as_str() {
            "escape" => {
                self.set_shortcut_capture(None, cx);
                field.focus(window, cx);
            }
            "tab" if stroke.modifiers.shift && index == 0 => field.focus(window, cx),
            "tab" if stroke.modifiers.shift => self.recorder_focus[index - 1].focus(window, cx),
            "tab" if index + 1 < self.recorder_stops(target) => {
                self.recorder_focus[index + 1].focus(window, cx)
            }
            "tab" => {
                self.set_shortcut_capture(None, cx);
                field.focus(window, cx);
            }
            _ => return,
        }
        cx.stop_propagation();
        cx.notify();
    }

    fn save_dictation_shortcut(&mut self, shortcut: String, cx: &mut Context<Self>) {
        self.set_shortcut_capture(None, cx);
        if crate::recording_shortcut::hotkeys_conflict(&shortcut, &self.text("recording_shortcut"))
        {
            invalid_shortcut(
                DICTATION_SHORTCUT_INVALID,
                i18n::t_resolved(
                    "This shortcut is already used for meeting recording. Choose another shortcut.",
                    cx,
                ),
                cx,
            );
            cx.notify();
            return;
        }
        match crate::dictation::shortcut::validate(&shortcut) {
            Ok(()) => {
                toasts::dismiss(DICTATION_SHORTCUT_INVALID, cx);
                self.set("dictation_shortcut", json!(shortcut), cx);
            }
            Err(error) => invalid_shortcut(
                DICTATION_SHORTCUT_INVALID,
                i18n::service_error(&error, cx),
                cx,
            ),
        }
        cx.notify();
    }

    pub(super) fn save_recording_shortcut(&mut self, shortcut: String, cx: &mut Context<Self>) {
        self.set_shortcut_capture(None, cx);
        if super::account::is_pro(cx)
            && self.flag("dictation_enabled")
            && crate::recording_shortcut::hotkeys_conflict(
                &shortcut,
                &self.text("dictation_shortcut"),
            )
        {
            invalid_shortcut(
                RECORDING_SHORTCUT_INVALID,
                i18n::t_resolved(
                    "This shortcut is already used for dictation. Choose another shortcut.",
                    cx,
                ),
                cx,
            );
            cx.notify();
            return;
        }
        match crate::recording_shortcut::validate(&shortcut) {
            Ok(()) => {
                toasts::dismiss(RECORDING_SHORTCUT_INVALID, cx);
                self.set("recording_shortcut", json!(shortcut), cx);
            }
            Err(error) => invalid_shortcut(
                RECORDING_SHORTCUT_INVALID,
                i18n::service_error(&error, cx),
                cx,
            ),
        }
        cx.notify();
    }

    pub(super) fn clear_recording_shortcut(&mut self, cx: &mut Context<Self>) {
        self.set_shortcut_capture(None, cx);
        toasts::dismiss(RECORDING_SHORTCUT_INVALID, cx);
        self.set("recording_shortcut", json!(""), cx);
        cx.notify();
    }

    pub(super) fn add_dictionary_terms(&mut self, cx: &mut Context<Self>) {
        let input = self.dictionary_input.read(cx).buffer.text.clone();
        let stored = stored_terms(&self.text("personalization_dictionary_terms"));
        let terms = normalize_terms(
            stored
                .iter()
                .cloned()
                .chain(input.split(['\n', ',']).map(str::to_owned)),
        );
        if terms.len() > stored.len() {
            self.set(
                "personalization_dictionary_terms",
                json!(json!(terms).to_string()),
                cx,
            );
        }
        self.dictionary_input
            .update(cx, |input, cx| input.set_text(String::new(), cx));
    }
}

pub(super) const DICTATION_SHORTCUT_INVALID: &str = "dictation-shortcut-invalid";
pub(super) const RECORDING_SHORTCUT_INVALID: &str = "recording-shortcut-invalid";

fn invalid_shortcut(id: &'static str, message: impl Into<toasts::Localized>, cx: &mut gpui::App) {
    let (text, locale) = message.into().parts();
    toasts::show(toasts::Toast::error(text).locale(locale).id(id), cx);
}

const SHIFT: u8 = 1;
const ALT: u8 = 2;
const SECONDARY: u8 = 4;

type FixedShortcut = (&'static str, u8, &'static str);

const FIXED_SHORTCUTS: [(&str, &[FixedShortcut]); 3] = [
    (
        "In Anarlog",
        &[
            ("New note and start recording", SECONDARY, "N"),
            ("Search", SECONDARY, "K"),
            ("Show or hide chat", SECONDARY, "J"),
            ("Settings", SECONDARY, ","),
            ("Show or hide the sidebar", SECONDARY, "\\"),
            ("Back", SECONDARY, "["),
            ("Forward", SECONDARY, "]"),
            ("Zoom in", SECONDARY, "+"),
            ("Zoom out", SECONDARY, "-"),
            ("Actual size", SECONDARY, "0"),
        ],
    ),
    (
        "In a note",
        &[
            ("Find", SECONDARY, "F"),
            ("Find and replace", SECONDARY, "H"),
            ("Previous or next tab", SECONDARY | ALT, "← →"),
            ("Play or pause the recording in Transcript", 0, "Space"),
        ],
    ),
    (
        "Formatting",
        &[
            ("Bold", SECONDARY, "B"),
            ("Italic", SECONDARY, "I"),
            ("Underline", SECONDARY, "U"),
            ("Strikethrough", SECONDARY | SHIFT, "X"),
            ("Highlight", SECONDARY | SHIFT, "H"),
            ("Inline code", SECONDARY, "`"),
            ("Heading 1–6", SECONDARY | ALT, "1–6"),
            ("Body text", SECONDARY | ALT, "0"),
            ("Bulleted list", SECONDARY | SHIFT, "8"),
            ("Numbered list", SECONDARY | SHIFT, "7"),
            ("Checklist", SECONDARY | SHIFT, "9"),
            ("Quote", SECONDARY | SHIFT, "B"),
            ("Code block", SECONDARY | ALT, "C"),
        ],
    ),
];

fn fixed_keys(modifiers: u8, key: &str) -> Vec<String> {
    let mac = cfg!(target_os = "macos");
    let order = if mac {
        [ALT, SHIFT, SECONDARY]
    } else {
        [SECONDARY, ALT, SHIFT]
    };
    order
        .into_iter()
        .filter(|modifier| modifiers & modifier != 0)
        .map(|modifier| {
            match (modifier, mac) {
                (SECONDARY, true) => "⌘",
                (SECONDARY, false) => "Ctrl",
                (ALT, true) => "⌥",
                (ALT, false) => "Alt",
                (_, true) => "⇧",
                (_, false) => "Shift",
            }
            .to_owned()
        })
        .chain([key.to_owned()])
        .collect()
}

pub(crate) fn binding_label(binding: &gpui::KeyBinding) -> Option<String> {
    let [keystroke] = binding.keystrokes() else {
        return None;
    };
    let modifiers = keystroke.modifiers();
    let mac = cfg!(target_os = "macos");
    let (secondary, other) = if mac {
        (modifiers.platform, modifiers.control)
    } else {
        (modifiers.control, modifiers.platform)
    };
    if other || modifiers.function {
        return None;
    }
    let mask = [
        (secondary, SECONDARY),
        (modifiers.alt, ALT),
        (modifiers.shift, SHIFT),
    ]
    .into_iter()
    .filter(|(held, _)| *held)
    .fold(0, |mask, (_, bit)| mask | bit);
    Some(shortcut_label(&fixed_keys(
        mask,
        &keystroke.key().to_uppercase(),
    )))
}

fn shortcut_matches(query: &str, label: &'static str, keys: &[String], cx: &gpui::App) -> bool {
    let text = [
        label,
        i18n::t_resolved(label, cx).text,
        &shortcut_label(keys),
        &keys.join(" "),
    ]
    .join(" ");
    i18n::label_contains(&text, query, i18n::current_locale(cx))
}

fn shortcut_label(keys: &[String]) -> String {
    let modifiers = keys
        .split_last()
        .map_or(&[][..], |(_, modifiers)| modifiers);
    if !cfg!(target_os = "macos") {
        keys.join("+")
    } else if modifiers.iter().all(|key| key.chars().count() == 1) {
        keys.concat()
    } else {
        keys.join(" + ")
    }
}

fn keycap(label: String, colors: &Theme) -> Div {
    let dark = colors.background.l < 0.5;
    div()
        .h(px(20.))
        .min_w(px(20.))
        .px_1()
        .flex()
        .flex_shrink_0()
        .items_center()
        .justify_center()
        .rounded(radius::MD)
        .border_1()
        .border_color(colors.border)
        .bg(gpui::linear_gradient(
            180.,
            gpui::linear_color_stop(colors.background, 0.),
            gpui::linear_color_stop(colors.muted, 1.),
        ))
        .shadow(vec![
            gpui::BoxShadow {
                color: gpui::hsla(0., 0., 0., if dark { 0.45 } else { 0.1 }),
                offset: gpui::point(px(0.), px(1.)),
                blur_radius: px(0.),
                spread_radius: px(0.),
                inset: false,
            },
            gpui::BoxShadow {
                color: gpui::hsla(0., 0., 1., if dark { 0.12 } else { 0.8 }),
                offset: gpui::point(px(0.), px(1.)),
                blur_radius: px(0.),
                spread_radius: px(0.),
                inset: true,
            },
        ])
        .text_xs()
        .line_height(px(12.))
        .font_weight(crate::ui::theme::MEDIUM)
        .whitespace_nowrap()
        .text_color(colors.muted_foreground)
        .child(label)
}

#[allow(clippy::too_many_arguments)]
fn shortcut_button(
    id: &'static str,
    focus: &gpui::FocusHandle,
    (label, locale): (String, &'static str),
    disabled: bool,
    capturing: Option<&'static str>,
    keys: Vec<String>,
    empty: &'static str,
    colors: &Theme,
) -> gpui::Stateful<Div> {
    let hover = colors.accent;
    let idle = capturing.is_none();
    let button = div()
        .id(id)
        .a11y_button(label)
        .a11y_disabled_language(disabled, locale)
        .track_focus(focus)
        .h(px(32.))
        .flex()
        .flex_shrink_0()
        .items_center()
        .rounded(radius::FULL)
        .text_sm()
        .text_color(colors.muted_foreground);
    match capturing {
        Some(press) => button
            .w(px(176.))
            .justify_end()
            .px(px(10.))
            .border_1()
            .border_color(colors.input)
            .child(press),
        None if keys.is_empty() => button.px(px(6.)).child(empty),
        None => button
            .px(px(6.))
            .child(keycap(shortcut_label(&keys), colors)),
    }
    .when(disabled, |view| view.opacity(0.5))
    .when(!disabled, |view| view.cursor_pointer())
    .when(!disabled && idle, |view| {
        view.hover(move |style| style.bg(hover))
            .focus_visible(move |style| style.bg(hover))
    })
}

fn shortcut_retry(
    id: &'static str,
    error: SharedString,
    colors: &Theme,
    cx: &gpui::App,
    retry: impl Fn(&mut gpui::App) + 'static,
) -> AnyElement {
    let label = i18n::t_resolved("Retry setup", cx);
    let error = SharedString::from(i18n::message_resolved(&error, cx).0);
    i18n::locale_scope(
        SharedString::from(format!("locale:{id}")),
        label.locale,
        controls::text_button(
            id,
            label.text,
            true,
            colors,
            Some(Box::new(move |_, _, cx| retry(cx))),
        )
        .aria_description(error.clone())
        .tooltip(crate::ui::components::tooltip(error)),
    )
    .into_any_element()
}

fn shortcut_controls(
    button: impl IntoElement,
    retry: Option<AnyElement>,
    cancel: Option<AnyElement>,
    extras: impl IntoIterator<Item = AnyElement>,
) -> Div {
    div()
        .flex()
        .flex_wrap()
        .justify_end()
        .items_center()
        .gap_1()
        .children(retry)
        .child(button)
        .children(extras)
        .children(cancel)
}

fn preview_sound(name: &str) {
    if let Some(name) = crate::platform::sounds::COMPLETION_SOUNDS
        .into_iter()
        .find(|sound| *sound == name)
    {
        crate::platform::sounds::play_completion(name);
    }
}

fn dictation_model_label(provider: &str, model: &str) -> Option<String> {
    let model = super::provider_catalog::stt_model(provider, model);
    if provider.is_empty() || model.is_empty() {
        return None;
    }
    let name = super::provider_catalog::STT
        .iter()
        .find(|info| info.id == provider)
        .map_or(provider, |info| info.name);
    Some(format!(
        "{name} · {}",
        super::provider_catalog::stt_model_label(model)
    ))
}

fn dictation_status_label(
    phase: crate::dictation::controller::Phase,
    ready: bool,
    error: bool,
    microphone_missing: bool,
) -> &'static str {
    match phase {
        Phase::Recording => "Listening…",
        Phase::Transcribing => "Transcribing…",
        Phase::Starting => "Starting microphone…",
        Phase::Idle if ready && microphone_missing => "Dictation needs microphone access",
        Phase::Idle if ready => "Ready to dictate",
        Phase::Idle if error => "Dictation shortcut unavailable",
        Phase::Idle => "Setting up dictation…",
    }
}

fn plan_gate(allowed: bool, content: Div, cx: &mut Context<PreferencesView>) -> Div {
    super::account_view::plan_gate(
        allowed,
        content,
        cx.listener(|_, _, _, cx| cx.emit(super::PlanRequired)),
    )
}

pub(super) fn stored_terms(stored: &str) -> Vec<String> {
    normalize_terms(serde_json::from_str::<Vec<String>>(stored).unwrap_or_default())
}

fn normalize_terms(terms: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    terms
        .into_iter()
        .map(|term| term.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|term| term.chars().count() >= 2 && seen.insert(term.to_lowercase()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dictation_names_the_model_a_start_would_use() {
        assert_eq!(
            dictation_model_label("anarlog", "").as_deref(),
            Some("Anarlog · Pro (Cloud)")
        );
        assert_eq!(dictation_model_label("deepgram", ""), None);
        assert_eq!(dictation_model_label("", "nova-3"), None);
    }

    #[test]
    fn dictation_is_not_ready_without_the_microphone() {
        use crate::dictation::controller::Phase;
        assert_eq!(
            dictation_status_label(Phase::Idle, true, false, true),
            "Dictation needs microphone access"
        );
        assert_eq!(
            dictation_status_label(Phase::Idle, true, false, false),
            "Ready to dictate"
        );
    }

    #[test]
    fn dictionary_terms_normalize_like_shipping() {
        assert_eq!(
            normalize_terms(
                ["  Anarlog ", "anarlog", "a", "Linear   issue", "GPUI"].map(String::from)
            ),
            ["Anarlog", "Linear issue", "GPUI"]
        );
        assert!(stored_terms("not json").is_empty());
    }

    #[test]
    fn tildify_path_respects_directory_boundaries() {
        let home = std::path::Path::new("/Users/john");
        assert_eq!(tildify_path_in("/Users/john", Some(home)), "~");
        assert_eq!(
            tildify_path_in(
                "/Users/john/Library/Application Support/anarlog",
                Some(home)
            ),
            "~/Library/Application Support/anarlog"
        );
        assert_eq!(
            tildify_path_in(
                "/Users/john/Library/Application Support/anarlog",
                Some(std::path::Path::new("/Users/john/"))
            ),
            "~/Library/Application Support/anarlog"
        );
        assert_eq!(
            tildify_path_in("/Users/john2/foo", Some(home)),
            "/Users/john2/foo"
        );
        assert_eq!(
            tildify_path_in(
                r"C:\Users\john\AppData\Roaming\anarlog",
                Some(std::path::Path::new(r"C:\Users\john\"))
            ),
            r"~\AppData\Roaming\anarlog"
        );
        assert_eq!(
            tildify_path_in("/Users/john/anarlog", None),
            "/Users/john/anarlog"
        );
    }

    #[test]
    fn every_fixed_shortcut_is_found_by_settings_search() {
        let page = super::super::navigation::page("shortcuts");
        for (_, rows) in FIXED_SHORTCUTS {
            for (label, _, _) in rows {
                assert!(
                    super::super::navigation::matches(page, label, crate::i18n::SOURCE_LOCALE),
                    "{label}"
                );
            }
        }
    }
}
