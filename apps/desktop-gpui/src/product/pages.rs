//! Settings pages rendered from stored preferences. Copy, order and spacing follow the
//! shipping components named on each method.

use gpui::{
    AnyElement, Context, Div, Focusable, Hsla, KeyDownEvent, SharedString, Window, deferred, div,
    hsla, prelude::*, px,
};
use serde_json::json;

use crate::{
    i18n,
    ui::theme::{Theme, radius, theme},
};

use super::{
    controls, locale,
    preferences_view::{PreferencesView, SelectOption, ShortcutCapture},
};
use crate::ui::a11y::Accessible;

fn page(title: i18n::LocalizedText, gap: f32) -> Div {
    div()
        .flex()
        .flex_col()
        .gap(px(gap))
        .child(controls::page_title(title.text).a11y_language(title.locale))
}

fn section_title(title: i18n::LocalizedText) -> gpui::Stateful<Div> {
    controls::section_title(title.text).a11y_language(title.locale)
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
    /// `settings/general/index.tsx` (section "app") and `app-settings.tsx`.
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
        let languages = locale::LANGUAGES
            .iter()
            .map(|(code, name)| SelectOption::new(*code, *name))
            .collect();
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
        page(i18n::t_resolved("General", cx), 32.)
            .children(self.lock_banner(&["automatic_updates"], &colors, cx))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_4()
                    .child(self.switch_row(
                        "autostart",
                        i18n::t_resolved("Start Anarlog at login", cx),
                        None,
                        true,
                        &colors,
                        cx,
                    ))
                    .child(self.switch_row(
                        "automatic_updates",
                        i18n::t_resolved("Automatically install updates", cx),
                        None,
                        true,
                        &colors,
                        cx,
                    ))
                    .when(macos, |view| {
                        view.child(self.switch_row(
                            "show_app_in_dock",
                            i18n::t_resolved("Show app in Dock", cx),
                            None,
                            true,
                            &colors,
                            cx,
                        ))
                    })
                    .child(self.switch_row(
                        "show_tray_icon",
                        i18n::t_resolved("Show tray icon", cx),
                        None,
                        true,
                        &colors,
                        cx,
                    )),
            )
            .child(
                div()
                    .child(section_title(i18n::t_resolved("Language & Region", cx)).mb_4())
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_6()
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_4()
                                    .child(setting_row(
                                        i18n::t_resolved("Main language", cx),
                                        None,
                                        true,
                                        self.dropdown_select(
                                            "ai_language",
                                            languages,
                                            &main_value,
                                            i18n::t_resolved("Select language", cx),
                                            self.writable("ai_language"),
                                            true,
                                            controls::CONTROL_WIDTH,
                                            |this, value, cx| {
                                                i18n::set_locale(&value, cx);
                                                this.set("ai_language", json!(value), cx)
                                            },
                                            window,
                                            cx,
                                        ),
                                        &colors,
                                    ))
                                    .child(
                                        controls::nested(&colors)
                                            .pt_2()
                                            .child(self.switch_row(
                                                "summary_use_main_language",
                                                i18n::t_resolved(
                                                    "Use main language for summaries",
                                                    cx,
                                                ),
                                                None,
                                                true,
                                                &colors,
                                                cx,
                                            ))
                                            .child(self.spoken_languages(&colors, window, cx)),
                                    ),
                            )
                            .child(setting_row(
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
                            ))
                            .child(setting_row(
                                i18n::t_resolved("Week starts on", cx),
                                None,
                                true,
                                self.dropdown_select(
                                    "week_start",
                                    vec![
                                        SelectOption::localized(
                                            "sunday",
                                            i18n::t_resolved("Sunday", cx),
                                        ),
                                        SelectOption::localized(
                                            "monday",
                                            i18n::t_resolved("Monday", cx),
                                        ),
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
                            )),
                    ),
            )
            .child(
                div()
                    .child(section_title(i18n::t_resolved("Storage", cx)).mb_4())
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_3()
                            .children(self.data_location(&colors, cx))
                            .child(self.export_location(&colors, cx)),
                    ),
            )
            .into_any_element()
    }

    /// `settings/general/spoken-languages.tsx`: chips plus a search field that suggests
    /// languages as you type; Backspace on an empty field removes the last chip.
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
            .rounded(radius::MD)
            .border_1()
            .border_color(colors.border)
            .bg(colors.card)
            .text_sm()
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
                    .px_2()
                    .py(px(2.))
                    .flex()
                    .items_center()
                    .gap_1()
                    .rounded(radius::FULL)
                    .bg(colors.muted)
                    .text_xs()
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
                    .h(px(20.))
                    .line_height(px(20.))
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
        let additional_spoken = i18n::t_resolved("Additional spoken languages", cx);
        div()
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
            .child(
                div()
                    .id(row_id)
                    .a11y_button(format!("{}, {shown}", title.text))
                    .a11y_language(title.locale)
                    .flex_1()
                    .min_w_0()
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
                    controls::outline_button(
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
        let mut rows = vec![self.folder_location_row(
            "open-data-location",
            "open-data-folder",
            i18n::t_resolved("Data location", cx),
            &locations.data_dir,
            colors,
            cx,
        )];
        if let Some(database_dir) = locations.separate_database_dir() {
            rows.push(self.folder_location_row(
                "open-database-location",
                "open-database-folder",
                i18n::t_resolved("Notes database", cx),
                database_dir,
                colors,
                cx,
            ));
        }
        rows
    }

    /// `settings/general/storage/export-location.tsx`.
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
                    .child(
                        div()
                            .id("open-export-location")
                            .a11y_button(format!("{}, {shown}", export_label.text))
                            .a11y_language(export_label.locale)
                            .flex_1()
                            .min_w_0()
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

    /// `settings/appearance/*`.
    pub(super) fn appearance(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let colors = theme(window);
        let current = match self.text("theme").as_str() {
            "light" => "light",
            "dark" => "dark",
            _ => "system",
        };
        let writable = self.writable("theme");
        page(i18n::t_resolved("Appearance", cx), 40.)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_4()
                    .child(section_title(i18n::t_resolved("Theme", cx)))
                    .child(
                        div().flex().gap_3().children(
                            [
                                ("light", "Light", "Bright canvas"),
                                ("dark", "Dark", "Low-light canvas"),
                                ("system", "System", "Match your device"),
                            ]
                            .into_iter()
                            .map(|(value, label, detail)| {
                                let label = i18n::t_resolved(label, cx);
                                let detail = i18n::t_resolved(detail, cx);
                                let selected = value == current;
                                i18n::locale_scope(
                                    SharedString::from(format!("locale:theme-{value}")),
                                    label.locale,
                                    div()
                                        .id(value)
                                        .a11y_radio(label.text, selected)
                                        .aria_description(detail.text)
                                        .a11y_disabled(!writable)
                                        .flex_1()
                                        .min_w_0()
                                        .rounded(radius::LG)
                                        .overflow_hidden()
                                        .border_1()
                                        .border_color(if selected {
                                            colors.foreground.opacity(0.5)
                                        } else {
                                            colors.border
                                        })
                                        .bg(if selected {
                                            colors.accent.opacity(0.4)
                                        } else {
                                            colors.background
                                        })
                                        .when(selected, |view| view.shadow_xs())
                                        .when(writable, |view| {
                                            view.cursor_pointer().on_click(cx.listener(
                                                move |this, _, _, cx| {
                                                    super::settings::apply_theme(value, cx);
                                                    this.set("theme", json!(value), cx);
                                                },
                                            ))
                                        })
                                        .child(theme_preview(value))
                                        .child(
                                            div()
                                                .p_3()
                                                .flex()
                                                .items_center()
                                                .gap_2()
                                                .border_t_1()
                                                .border_color(colors.border)
                                                .child(
                                                    div()
                                                        .flex_1()
                                                        .min_w_0()
                                                        .child(
                                                            div()
                                                                .text_sm()
                                                                .line_height(px(20.))
                                                                .font_weight(
                                                                    crate::ui::theme::MEDIUM,
                                                                )
                                                                .child(label.text),
                                                        )
                                                        .child(
                                                            controls::description(
                                                                detail.text,
                                                                &colors,
                                                            )
                                                            .a11y_language(detail.locale),
                                                        ),
                                                )
                                                .when(selected, |view| {
                                                    view.child(
                                                        div()
                                                            .size(px(20.))
                                                            .flex()
                                                            .items_center()
                                                            .justify_center()
                                                            .rounded(radius::FULL)
                                                            .bg(colors.foreground)
                                                            .child(controls::icon(
                                                                "product/CheckIcon.svg",
                                                                12.,
                                                                colors.background,
                                                            )),
                                                    )
                                                }),
                                        ),
                                )
                            }),
                        ),
                    ),
            )
            .child(self.switch_row(
                "use_24_hour_time",
                i18n::t_resolved("Use 24-hour time", cx),
                None,
                true,
                &colors,
                cx,
            ))
            .when(cfg!(target_os = "macos"), |view| {
                view.child(self.app_icons(&colors, window, cx))
            })
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_4()
                    .child(section_title(i18n::t_resolved("Notes list", cx)))
                    .child(self.switch_row(
                        "sidebar_show_folder",
                        i18n::t_resolved("Folder", cx),
                        None,
                        true,
                        &colors,
                        cx,
                    ))
                    .child(self.switch_row(
                        "sidebar_show_tags",
                        i18n::t_resolved("Tags", cx),
                        None,
                        true,
                        &colors,
                        cx,
                    )),
            )
            .into_any_element()
    }

    /// `settings/appearance/app-icon.tsx`: the Dock icon choices; other plans can only keep
    /// the current one.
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

    /// `settings/general/notification.tsx`.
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
        page(i18n::t_resolved("Notifications", cx), 24.)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_6()
                    .child(self.switch_row(
                        "notification_disabled",
                        i18n::t_resolved("Disable all notifications", cx),
                        None,
                        true,
                        &colors,
                        cx,
                    ))
                    .child(self.switch_row(
                        "notification_summary_complete",
                        i18n::t_resolved("Summary complete", cx),
                        None,
                        enabled,
                        &colors,
                        cx,
                    ))
                    .child(self.switch_row(
                        "notification_cloudsync_complete",
                        i18n::t_resolved("Cloud sync complete", cx),
                        None,
                        enabled,
                        &colors,
                        cx,
                    ))
                    .child(self.switch_row(
                        "notification_event",
                        i18n::t_resolved("Event notifications", cx),
                        None,
                        enabled,
                        &colors,
                        cx,
                    ))
                    .child(self.switch_row(
                        "notification_recording",
                        i18n::t_resolved("Recording status prompts", cx),
                        None,
                        enabled,
                        &colors,
                        cx,
                    ))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_4()
                            .child(self.switch_row(
                                "notification_completion_sound",
                                i18n::t_resolved("Completion sound", cx),
                                None,
                                enabled,
                                &colors,
                                cx,
                            ))
                            .when(self.flag("notification_completion_sound"), |view| {
                                let preview_label = i18n::t_resolved("Preview", cx);
                                view.child(
                                    controls::nested(&colors).child(setting_row(
                                        i18n::t_resolved("Sound", cx),
                                        None,
                                        true,
                                        div()
                                            .w_full()
                                            .flex()
                                            .items_center()
                                            .gap_2()
                                            .child(div().flex_1().min_w_0().child(
                                                self.dropdown_select(
                                                    "notification_completion_sound_name",
                                                    vec![
                                                        SelectOption::localized(
                                                            "ready",
                                                            i18n::t_resolved("Ready", cx),
                                                        ),
                                                        SelectOption::localized(
                                                            "success",
                                                            i18n::t_resolved("Success", cx),
                                                        ),
                                                        SelectOption::localized(
                                                            "chime",
                                                            i18n::t_resolved("Chime", cx),
                                                        ),
                                                        SelectOption::localized(
                                                            "sparkle",
                                                            i18n::t_resolved("Sparkle", cx),
                                                        ),
                                                        SelectOption::localized(
                                                            "bloom",
                                                            i18n::t_resolved("Bloom", cx),
                                                        ),
                                                    ],
                                                    &sound,
                                                    i18n::t_resolved("Select sound", cx),
                                                    enabled
                                                        && self.writable(
                                                            "notification_completion_sound_name",
                                                        ),
                                                    false,
                                                    controls::CONTROL_WIDTH - 72.,
                                                    |this, value, cx| {
                                                        preview_sound(&value);
                                                        this.set(
                                                            "notification_completion_sound_name",
                                                            json!(value),
                                                            cx,
                                                        )
                                                    },
                                                    window,
                                                    cx,
                                                ),
                                            ))
                                            .child(i18n::locale_scope(
                                                "locale:preview-sound",
                                                preview_label.locale,
                                                controls::outline_button(
                                                    "preview-sound",
                                                    preview_label.text,
                                                    enabled,
                                                    &colors,
                                                    Some(Box::new(move |_, _, _| {
                                                        preview_sound(&sound)
                                                    })),
                                                )
                                                .h(px(28.))
                                                .px_2()
                                                .text_xs(),
                                            )),
                                        &colors,
                                    )),
                                )
                            }),
                    )
                    .when(bounce, |view| {
                        view.child(self.switch_row(
                            "notification_bounce",
                            i18n::t_resolved("Bounce app icon", cx),
                            None,
                            enabled,
                            &colors,
                            cx,
                        ))
                    })
                    .when(!cfg!(target_os = "windows"), |view| {
                        view.child(
                            div()
                                .flex()
                                .flex_col()
                                .gap_4()
                                .child(self.switch_row(
                                    "notification_detect",
                                    i18n::t_resolved("Microphone detection", cx),
                                    None,
                                    enabled,
                                    &colors,
                                    cx,
                                ))
                                .when(detect && enabled, |view| {
                                    view.child(self.detection_settings(&colors, window, cx))
                                }),
                        )
                    })
                    .when(cfg!(target_os = "macos"), |view| {
                        view.child(
                            div()
                                .flex()
                                .flex_col()
                                .gap_6()
                                .child(
                                    div()
                                        .pt_4()
                                        .pb_2()
                                        .flex()
                                        .items_center()
                                        .gap_4()
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .border_t_1()
                                                .border_color(colors.muted),
                                        )
                                        .child({
                                            let enabled_label =
                                                i18n::t_resolved("For enabled notifications", cx);
                                            div()
                                                .id("enabled-notifications-divider")
                                                .a11y_text(enabled_label.text)
                                                .a11y_language(enabled_label.locale)
                                                .flex_shrink_0()
                                                .text_xs()
                                                .font_weight(crate::ui::theme::MEDIUM)
                                                .text_color(colors.muted_foreground)
                                                .child(enabled_label.text)
                                        })
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .border_t_1()
                                                .border_color(colors.muted),
                                        ),
                                )
                                .child(self.switch_row(
                                    "respect_dnd",
                                    i18n::t_resolved("Respect Do-Not-Disturb mode", cx),
                                    None,
                                    enabled && (self.flag("notification_event") || detect),
                                    &colors,
                                    cx,
                                )),
                        )
                    }),
            )
            .into_any_element()
    }

    fn detection_settings(
        &self,
        colors: &Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let threshold = self
            .value("mic_active_threshold")
            .as_f64()
            .map(|value| (value as i64).to_string())
            .unwrap_or_default();
        let delay_label = i18n::t_resolved("Detection delay", cx);
        controls::nested(colors)
            .pt_2()
            .child(
                div()
                    .id("detection-delay")
                    .a11y_group(gpui::Role::Group, delay_label.text)
                    .a11y_language(delay_label.locale)
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_4()
                    .child(
                        div()
                            .flex_1()
                            .text_sm()
                            .line_height(px(20.))
                            .font_weight(crate::ui::theme::MEDIUM)
                            .child(delay_label.text),
                    )
                    .child(
                        div().w(px(100.)).child(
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
                                i18n::LocalizedText::english(""),
                                self.writable("mic_active_threshold"),
                                false,
                                100.,
                                |this, value, cx| {
                                    if let Ok(seconds) = value.parse::<u64>() {
                                        this.set("mic_active_threshold", json!(seconds), cx)
                                    }
                                },
                                window,
                                cx,
                            ),
                        ),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .child({
                        let exclude_label = i18n::t_resolved("Exclude apps from detection", cx);
                        div()
                            .id("exclude-apps-label")
                            .a11y_text(exclude_label.text)
                            .a11y_language(exclude_label.locale)
                            .text_sm()
                            .font_weight(crate::ui::theme::MEDIUM)
                            .child(exclude_label.text)
                    })
                    .child(self.excluded_apps(colors, window, cx)),
            )
    }

    /// The excluded-apps badges and their installed-apps search popover.
    fn excluded_apps(&self, colors: &Theme, window: &Window, cx: &mut Context<Self>) -> Div {
        use crate::meeting::automation::detect;
        const MENU: &str = "excluded-apps";
        let installed = crate::meeting::automation::installed_apps(cx);
        let ignored = detect::parse_ids(&self.text("ignored_platforms"));
        let included = detect::parse_ids(&self.text("included_platforms"));
        let writable = self.writable("ignored_platforms") && self.writable("included_platforms");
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
            .aria_expanded(self.menu == Some(MENU))
            .a11y_language(search_apps.locale)
            .min_h(px(38.))
            .w_full()
            .p_2()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_2()
            .rounded(radius::MD)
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
                    this.menu_search.update(cx, |search, cx| {
                        search.set_placeholder(search_apps.text);
                        search.set_text(String::new(), cx);
                        search.focus_handle(cx).focus(window, cx);
                    });
                    cx.notify();
                }))
            });
        let menu = (self.menu == Some(MENU)).then(|| {
            let query = self.menu_search.read(cx).buffer.text.clone();
            let apps = detect::excludable(&installed, &ignored, &included, &query);
            let empty = apps.is_empty();
            div()
                .p(px(2.))
                .rounded(radius::XL)
                .border_1()
                .border_color(colors.app_floating_border)
                .bg(colors.app_floating_chrome)
                .text_color(colors.popover_foreground)
                .shadow_lg()
                .occlude()
                .child(
                    div()
                        .rounded(radius::LG)
                        .border_1()
                        .border_color(colors.app_floating_border)
                        .bg(colors.app_floating_panel)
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
                                    .max_h(px(250.))
                                    .overflow_y_scroll()
                                    .p_1()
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
                                            .rounded(radius::FULL)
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
            .when_some(menu, |view, menu| {
                view.child(controls::backdrop(
                    |this: &mut Self| this.menu = None,
                    window,
                    cx,
                ))
                .child(
                    deferred(
                        div()
                            .absolute()
                            .top_full()
                            .left_0()
                            .right_0()
                            .mt_1()
                            .child(menu),
                    )
                    .with_priority(1),
                )
            })
    }

    /// Shipping's `handleToggleIgnoredApp`: saves both lists and closes the search.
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

    /// `settings/general/index.tsx` (section "meetings"), `meeting-settings.tsx` and
    /// `audio-settings.tsx`.
    pub(super) fn meetings(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let colors = theme(window);
        let pro = super::account::is_pro(cx);
        let macos = cfg!(target_os = "macos");
        let windows = cfg!(target_os = "windows");
        let share = self.text("default_meeting_share_access");
        let retention = self.text("audio_retention");
        let only_me = i18n::t_resolved("Only me", cx);
        page(i18n::t_resolved("Meetings", cx), 32.)
            .children(self.lock_banner(
                &["auto_start_scheduled_meetings", "audio_retention"],
                &colors,
                cx,
            ))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_4()
                    .child(setting_row(
                        i18n::t_resolved("Default sharing", cx),
                        None,
                        true,
                        self.dropdown_select(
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
                            controls::CONTROL_WIDTH,
                            |this, value, cx| {
                                this.set("default_meeting_share_access", json!(value), cx)
                            },
                            window,
                            cx,
                        ),
                        &colors,
                    ))
                    .child(self.primary_recording_device(window, cx))
                    .child(plan_gate(
                        pro,
                        div()
                            .flex()
                            .flex_col()
                            .gap_4()
                            .child(self.gated_switch_row(
                                "auto_start_scheduled_meetings",
                                i18n::t_resolved("Start when meeting begins", cx),
                                None,
                                pro,
                                true,
                                &colors,
                                cx,
                            ))
                            .child(self.gated_switch_row(
                                "auto_join_scheduled_meetings",
                                i18n::t_resolved("Join scheduled meetings", cx),
                                None,
                                pro,
                                self.flag("auto_start_scheduled_meetings"),
                                &colors,
                                cx,
                            )),
                        cx,
                    ))
                    .when(!windows, |view| {
                        view.child(self.switch_row(
                            "auto_stop_meetings",
                            i18n::t_resolved("Stop when meeting ends", cx),
                            None,
                            true,
                            &colors,
                            cx,
                        ))
                    })
                    .when(!windows, |view| {
                        view.child(self.switch_row(
                            "consent_auto_send_chat",
                            i18n::t_resolved("Post recording disclosure in meeting chat", cx),
                            None,
                            true,
                            &colors,
                            cx,
                        ))
                        .child(self.switch_row(
                            "capture_meeting_chat",
                            i18n::t_resolved("Capture meeting chat in Memos", cx),
                            None,
                            true,
                            &colors,
                            cx,
                        ))
                    })
                    .when(macos || windows, |view| {
                        view.child(self.switch_row(
                            "capture_shared_screens",
                            i18n::t_resolved("Capture shared screens in Memos", cx),
                            None,
                            true,
                            &colors,
                            cx,
                        ))
                    })
                    .child(self.switch_row(
                        "floating_bar_enabled",
                        i18n::t_resolved("Show floating bar", cx),
                        None,
                        true,
                        &colors,
                        cx,
                    ))
                    .child(self.recording_shortcut_row(window, cx)),
            )
            .child(
                div()
                    .child(section_title(i18n::t_resolved("Audio", cx)).mb_4())
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_4()
                            .child(self.microphone_row(window, cx))
                            .child(locked_setting_row(
                                i18n::t_resolved("Audio file retention", cx),
                                None,
                                self.lock_note("audio_retention", cx),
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
                                    i18n::LocalizedText::english(""),
                                    self.writable("audio_retention"),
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
                            ))
                            .child(self.switch_row(
                                "remember_speakers",
                                i18n::t_resolved("Remember speakers", cx),
                                None,
                                true,
                                &colors,
                                cx,
                            )),
                    ),
            )
            .into_any_element()
    }

    /// Global shortcut for starting a new meeting recording: click the pill to bind a new
    /// modifier+key combination, or click the clear button to disable global interception.
    fn recording_shortcut_row(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let colors = theme(window);
        let writable = self.writable("recording_shortcut");
        let stored = self.text("recording_shortcut");
        let capturing = self.shortcut_capture == Some(ShortcutCapture::Recording);
        let status = crate::recording_shortcut::RecordingShortcutStatus::global(cx);
        let (assigned_shortcut, status_error) = status
            .as_ref()
            .map(|status| {
                let current = status.read(cx);
                (current.assigned_shortcut.clone(), current.error.clone())
            })
            .unwrap_or((None, None));
        let keys = if stored.trim().is_empty() {
            Vec::new()
        } else {
            match assigned_shortcut.as_deref() {
                Some(assigned) if !assigned.is_empty() => {
                    super::dictation_shortcut::portal_labels(assigned)
                }
                _ => super::dictation_shortcut::labels(&stored),
            }
        };
        let shortcut_label = i18n::t_resolved("Recording shortcut", cx);
        let shortcut_detail =
            i18n::t_resolved("Global shortcut to start a new meeting recording.", cx);
        let press_shortcut = i18n::t_resolved("Press shortcut…", cx);
        let none_label = i18n::t_resolved("None", cx);
        let clear_label = i18n::t_resolved("Clear recording shortcut", cx);
        let retry_label = i18n::t_resolved("Retry setup", cx);
        let inline_error = self
            .recording_shortcut_error
            .clone()
            .or_else(|| status_error.as_ref().map(|error| error.to_string()));
        let retry_status = if self.recording_shortcut_error.is_none()
            && status_error.is_some()
            && !stored.trim().is_empty()
        {
            status
        } else {
            None
        };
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
        let pill = div()
            .id("recording-shortcut")
            .a11y_button(pill_a11y_label)
            .a11y_disabled_language(!writable, pill_a11y_locale)
            .track_focus(&self.recording_shortcut_focus)
            .h(px(36.))
            .px_4()
            .flex()
            .items_center()
            .gap_1()
            .rounded(radius::FULL)
            .border_1()
            .border_color(if capturing {
                colors.foreground.opacity(0.5)
            } else {
                colors.input
            })
            .bg(colors.background)
            .text_sm()
            .font_weight(crate::ui::theme::MEDIUM)
            .shadow_xs()
            .when(!writable, |view| view.opacity(0.5))
            .when(writable, |view| {
                view.cursor_pointer()
                    .hover(|style| style.bg(colors.accent))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.toggle_shortcut_capture(ShortcutCapture::Recording, window, cx)
                    }))
                    .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                        this.record_shortcut(ShortcutCapture::Recording, event, cx)
                    }))
            })
            .when(capturing, |view| view.child(press_shortcut.text))
            .when(!capturing && keys.is_empty(), |view| {
                view.child(
                    div()
                        .text_color(colors.muted_foreground)
                        .child(none_label.text),
                )
            })
            .when(!capturing && !keys.is_empty(), |view| {
                view.children(keys.into_iter().map(|label| shortcut_chip(label, &colors)))
            });

        let control = div().flex().items_center().gap_2().child(pill).when(
            !stored.trim().is_empty() && !capturing,
            |view| {
                view.child(
                    div()
                        .id("clear-recording-shortcut")
                        .a11y_button(clear_label.text)
                        .a11y_disabled_language(!writable, clear_label.locale)
                        .size(px(36.))
                        .flex()
                        .flex_shrink_0()
                        .items_center()
                        .justify_center()
                        .rounded(radius::FULL)
                        .border_1()
                        .border_color(colors.input)
                        .bg(colors.background)
                        .shadow_xs()
                        .when(!writable, |view| view.opacity(0.5))
                        .when(writable, |view| {
                            view.cursor_pointer()
                                .hover(|style| style.bg(colors.accent))
                                .on_click(
                                    cx.listener(|this, _, _, cx| this.clear_recording_shortcut(cx)),
                                )
                        })
                        .child(controls::icon(
                            "product/XIcon.svg",
                            14.,
                            colors.muted_foreground,
                        )),
                )
            },
        );

        div()
            .flex()
            .flex_col()
            .gap_2()
            .child(setting_row(
                shortcut_label,
                Some(shortcut_detail.text.into()),
                false,
                control,
                &colors,
            ))
            .when_some(inline_error, |view, error| {
                view.child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_3()
                        .child(i18n::locale_scope(
                            "locale:recording-shortcut-error",
                            i18n::SOURCE_LOCALE,
                            div()
                                .id("recording-shortcut-error")
                                .a11y_status(error.clone(), true)
                                .text_sm()
                                .text_color(colors.destructive)
                                .child(error),
                        ))
                        .when_some(retry_status, |view, retry| {
                            view.child(i18n::locale_scope(
                                "locale:recording-shortcut-retry",
                                retry_label.locale,
                                controls::outline_button(
                                    "recording-shortcut-retry",
                                    retry_label.text,
                                    true,
                                    &colors,
                                    Some(Box::new(move |_, _, cx| {
                                        retry.update(cx, |status, cx| status.retry(cx))
                                    })),
                                ),
                            ))
                        }),
                )
            })
            .into_any_element()
    }

    /// `AudioDeviceRow`: the current default, then the devices sorted by name; a stored
    /// device that is not connected stays listed as unavailable.
    fn microphone_row(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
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
            None,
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

    /// `PrimaryRecordingDeviceSelector`: Pro accounts can prefer this computer.
    fn primary_recording_device(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let colors = theme(window);
        let account = super::account::current(cx);
        let pro = super::account::is_pro(cx);
        let stored = self.text("primary_recording_device");
        let recorder = account
            .devices
            .as_ref()
            .and_then(|devices| devices.recorder.clone());
        let mut options = vec![SelectOption::localized(
            "ask",
            i18n::t_resolved("Ask each meeting", cx),
        )];
        if let Some(recorder) = &recorder {
            options.push(SelectOption::new(
                recorder.fingerprint.to_string(),
                recorder.name.to_string(),
            ));
        }
        if !stored.is_empty() && recorder.is_none_or(|recorder| *recorder.fingerprint != *stored) {
            options.push(SelectOption::localized(
                stored.clone(),
                i18n::t_resolved("Unavailable device", cx),
            ));
        }
        let selected = if stored.is_empty() {
            "ask".into()
        } else {
            stored
        };
        setting_row(
            i18n::t_resolved("Primary recording device", cx),
            if !account.signed_in() {
                Some(i18n::t("Sign in to choose a primary recording device.", cx).into())
            } else if !pro {
                Some(i18n::t("Anarlog Pro coordinates recording across your devices.", cx).into())
            } else {
                None
            },
            true,
            self.dropdown_select(
                "primary_recording_device",
                options,
                &selected,
                i18n::t_resolved("Choose a device", cx),
                account.signed_in()
                    && pro
                    && account.devices.is_some()
                    && self.writable("primary_recording_device"),
                false,
                controls::CONTROL_WIDTH,
                |this, value, cx| {
                    let value = if value == "ask" { String::new() } else { value };
                    this.set("primary_recording_device", json!(value), cx)
                },
                window,
                cx,
            ),
            &colors,
        )
        .into_any_element()
    }

    /// `settings/privacy/index.tsx`.
    pub(super) fn privacy(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let colors = theme(window);
        let lock_label = i18n::t_resolved("Lock app", cx);
        page(i18n::t_resolved("Privacy and data", cx), 32.)
            .children(self.lock_banner(
                &["telemetry_consent", "crash_reporting_consent"],
                &colors,
                cx,
            ))
            .child(
                div()
                    .child(section_title(i18n::t_resolved("Shared with Anarlog", cx)).mb_4())
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_4()
                            .child(self.switch_row(
                                "telemetry_consent",
                                i18n::t_resolved("Share usage data", cx),
                                None,
                                true,
                                &colors,
                                cx,
                            ))
                            .child(self.switch_row(
                                "crash_reporting_consent",
                                i18n::t_resolved("Share error reports", cx),
                                None,
                                true,
                                &colors,
                                cx,
                            )),
                    ),
            )
            .child(
                div()
                    .child(section_title(i18n::t_resolved("On this device", cx)).mb_4())
                    .child({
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
                    }),
            )
            .into_any_element()
    }

    /// `settings/dictation.tsx` and `dictation-shortcut.tsx`.
    pub(super) fn dictation(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let colors = theme(window);
        let pro = super::account::is_pro(cx);
        let assigned_shortcut = crate::dictation::DictationStatus::global(cx)
            .and_then(|status| status.read(cx).assigned_shortcut.clone());
        let keys = match assigned_shortcut.as_deref() {
            Some(assigned) if !assigned.is_empty() => {
                super::dictation_shortcut::portal_labels(assigned)
            }
            _ => super::dictation_shortcut::labels(&self.text("dictation_shortcut")),
        };
        let capturing = self.shortcut_capture == Some(ShortcutCapture::Dictation);
        let shortcut_label = i18n::t_resolved("Dictation shortcut", cx);
        let press_shortcut = i18n::t_resolved("Press shortcut…", cx);
        page(i18n::t_resolved("Dictation", cx), 32.)
            .child(plan_gate(
                pro,
                div()
                    .flex()
                    .flex_col()
                    .gap_6()
                    .child(self.gated_switch_row(
                        "dictation_enabled",
                        i18n::t_resolved("Enable dictation", cx),
                        None,
                        pro,
                        true,
                        &colors,
                        cx,
                    ))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_2()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap_4()
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_weight(crate::ui::theme::MEDIUM)
                                            .child(shortcut_label.text),
                                    )
                                    .child(
                                        div()
                                            .id("dictation-shortcut")
                                            .a11y_button(if capturing {
                                                press_shortcut.text.to_owned()
                                            } else {
                                                format!(
                                                    "{}, {}",
                                                    shortcut_label.text,
                                                    keys.join(" ")
                                                )
                                            })
                                            .a11y_language(if capturing {
                                                press_shortcut.locale
                                            } else {
                                                shortcut_label.locale
                                            })
                                            .track_focus(&self.dictation_shortcut_focus)
                                            .h(px(36.))
                                            .px_4()
                                            .flex()
                                            .items_center()
                                            .gap_1()
                                            .rounded(radius::FULL)
                                            .border_1()
                                            .border_color(colors.input)
                                            .bg(colors.background)
                                            .text_sm()
                                            .font_weight(crate::ui::theme::MEDIUM)
                                            .shadow_xs()
                                            .cursor_pointer()
                                            .hover(|style| style.bg(colors.accent))
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.toggle_shortcut_capture(
                                                    ShortcutCapture::Dictation,
                                                    window,
                                                    cx,
                                                )
                                            }))
                                            .on_key_down(cx.listener(
                                                |this, event: &KeyDownEvent, _, cx| {
                                                    this.record_shortcut(
                                                        ShortcutCapture::Dictation,
                                                        event,
                                                        cx,
                                                    )
                                                },
                                            ))
                                            .when(capturing, |view| view.child(press_shortcut.text))
                                            .when(!capturing, |view| {
                                                view.children(
                                                    keys.into_iter()
                                                        .map(|label| shortcut_chip(label, &colors)),
                                                )
                                            }),
                                    ),
                            )
                            .when_some(self.dictation_shortcut_error.clone(), |view, error| {
                                view.child(i18n::locale_scope(
                                    "locale:shortcut-error",
                                    i18n::SOURCE_LOCALE,
                                    div()
                                        .id("shortcut-error")
                                        .a11y_status(error.clone(), true)
                                        .text_sm()
                                        .text_color(colors.destructive)
                                        .child(error),
                                ))
                            })
                            .when(cfg!(target_os = "macos"), |view| {
                                view.child(
                                    div().flex().gap_2().children(
                                        [
                                            ("Fn", i18n::t_resolved("Fn / Globe", cx)),
                                            ("RightCommand", i18n::t_resolved("Right Command", cx)),
                                        ]
                                        .into_iter()
                                        .map(
                                            |(value, label)| {
                                                div()
                                                    .id(value)
                                                    .a11y_button(label.text)
                                                    .a11y_language(label.locale)
                                                    .h(px(28.))
                                                    .px_3()
                                                    .flex()
                                                    .items_center()
                                                    .rounded(radius::FULL)
                                                    .border_1()
                                                    .border_color(colors.input)
                                                    .bg(colors.background)
                                                    .shadow_xs()
                                                    .text_xs()
                                                    .font_weight(crate::ui::theme::MEDIUM)
                                                    .cursor_pointer()
                                                    .hover(|style| style.bg(colors.accent))
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        this.save_dictation_shortcut(
                                                            value.into(),
                                                            cx,
                                                        )
                                                    }))
                                                    .child(label.text)
                                            },
                                        ),
                                    ),
                                )
                            }),
                    )
                    .child(self.microphone_row(window, cx))
                    .child(self.gated_switch_row(
                        "dictation_live_preview",
                        i18n::t_resolved("Live transcript preview", cx),
                        None,
                        pro,
                        true,
                        &colors,
                        cx,
                    ))
                    .child(self.gated_switch_row(
                        "dictation_hands_free",
                        i18n::t_resolved("Hands-free dictation", cx),
                        None,
                        pro,
                        true,
                        &colors,
                        cx,
                    ))
                    .child(
                        div().flex().flex_wrap().gap_2().children(
                            [
                                ("Permissions", "permissions"),
                                ("Language & transcription", "transcription"),
                                ("Dictionary", "dictionary"),
                            ]
                            .map(|(label, page)| {
                                let open = cx.listener(move |_, _: &gpui::ClickEvent, _, cx| {
                                    cx.emit(super::OpenSettingsPage(page))
                                });
                                let resolved = i18n::t_resolved(label, cx);
                                i18n::locale_scope(
                                    SharedString::from(format!("locale:dictation-link-{page}")),
                                    resolved.locale,
                                    controls::outline_button(
                                        label,
                                        resolved.text,
                                        true,
                                        &colors,
                                        Some(Box::new(open)),
                                    ),
                                )
                            }),
                        ),
                    )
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
                                    .rounded(radius::MD)
                                    .border_1()
                                    .border_color(colors.input)
                                    .shadow_xs()
                                    .child(self.dictation_try.clone()),
                            )
                    })
                    .children(self.last_dictation(&colors, cx)),
                cx,
            ))
            .into_any_element()
    }

    /// The `role="status"` card: the dictation phase, setup errors with Retry, and Cancel.
    fn dictation_status(&self, colors: &Theme, cx: &mut Context<Self>) -> AnyElement {
        use crate::dictation::{DictationStatus, controller::Phase};
        let Some(status) = DictationStatus::global(cx) else {
            return div().into_any_element();
        };
        let current = status.read(cx);
        let label = i18n::t_resolved(
            match current.phase {
                Phase::Recording => "Listening…",
                Phase::Transcribing => "Transcribing…",
                Phase::Starting => "Starting microphone…",
                Phase::Idle if current.ready => "Ready to dictate",
                Phase::Idle if current.error.is_some() => "Dictation shortcut unavailable",
                Phase::Idle => "Setting up dictation…",
            },
            cx,
        );
        let error = current.error.clone();
        let cancel_unavailable =
            current.ready && current.cancel_shortcut_unavailable && error.is_none();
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
            .rounded(radius::LG)
            .border_1()
            .border_color(colors.border)
            .text_sm()
            .child(label.text)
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
                view.child(div().mt_2().text_color(colors.destructive).child(error))
                    .child(i18n::locale_scope(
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

    /// "Last dictation" with its copy button, while a transcript is kept in memory.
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
                        .rounded(radius::LG)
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

    /// `settings/dictionary/index.tsx`.
    pub(super) fn dictionary(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let colors = theme(window);
        let terms = stored_terms(&self.text("personalization_dictionary_terms"));
        let enabled =
            super::account::is_pro(cx) && self.writable("personalization_dictionary_terms");
        page(i18n::t_resolved("Dictionary", cx), 32.)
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
                                    .child(self.dictionary_input.clone()),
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
                                .rounded(radius::LG)
                                .border_1()
                                .border_color(colors.border)
                                .bg(colors.card)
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
                                        .font_weight(crate::ui::theme::MEDIUM)
                                        .child(empty_title.text),
                                )
                                .child(
                                    div()
                                        .id("dictionary-empty-tip")
                                        .a11y_text(empty_tip.text)
                                        .a11y_language(empty_tip.locale)
                                        .mt_1()
                                        .max_w(px(384.))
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

    fn toggle_shortcut_capture(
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
                    self.dictation_shortcut_error = None;
                    self.dictation_shortcut_focus.focus(window, cx);
                }
                ShortcutCapture::Recording => {
                    self.recording_shortcut_error = None;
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
        match record(&event.keystroke) {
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

    /// Validates before saving, like the shortcut plugin; an invalid choice keeps the old one.
    fn save_dictation_shortcut(&mut self, shortcut: String, cx: &mut Context<Self>) {
        self.set_shortcut_capture(None, cx);
        if crate::recording_shortcut::hotkeys_conflict(&shortcut, &self.text("recording_shortcut"))
        {
            self.dictation_shortcut_error = Some(
                "This shortcut is already used for meeting recording. Choose another shortcut."
                    .into(),
            );
            cx.notify();
            return;
        }
        match crate::dictation::shortcut::validate(&shortcut) {
            Ok(()) => {
                self.dictation_shortcut_error = None;
                self.set("dictation_shortcut", json!(shortcut), cx);
            }
            Err(error) => self.dictation_shortcut_error = Some(error.to_string()),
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
            self.recording_shortcut_error = Some(
                "This shortcut is already used for dictation. Choose another shortcut.".into(),
            );
            cx.notify();
            return;
        }
        match crate::recording_shortcut::validate(&shortcut) {
            Ok(()) => {
                self.recording_shortcut_error = None;
                self.set("recording_shortcut", json!(shortcut), cx);
            }
            Err(error) => self.recording_shortcut_error = Some(error.to_string()),
        }
        cx.notify();
    }

    pub(super) fn clear_recording_shortcut(&mut self, cx: &mut Context<Self>) {
        self.set_shortcut_capture(None, cx);
        self.recording_shortcut_error = None;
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

fn shortcut_chip(label: String, colors: &Theme) -> Div {
    div()
        .px(px(6.))
        .py(px(2.))
        .rounded(radius::SM)
        .border_1()
        .border_color(colors.border)
        .bg(colors.muted)
        .text_xs()
        .child(label)
}

fn preview_sound(name: &str) {
    if let Some(name) = crate::platform::sounds::COMPLETION_SOUNDS
        .into_iter()
        .find(|sound| *sound == name)
    {
        crate::platform::sounds::play_completion(name);
    }
}

/// Shipping's `PlanGate`: content stays visible at 60% opacity and ignores input.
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

/// `normalizeKeywordList`: trimmed, whitespace-collapsed, at least two characters, and
/// unique ignoring case, in first-seen order.
fn normalize_terms(terms: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    terms
        .into_iter()
        .map(|term| term.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|term| term.chars().count() >= 2 && seen.insert(term.to_lowercase()))
        .collect()
}

/// `ThemePreview` in `settings/appearance/theme.tsx`: a miniature light or dark window, and
/// for System the dark one over the lower-right half.
fn theme_preview(theme: &'static str) -> impl IntoElement {
    let canvas = |dark: bool| {
        let (bg, sidebar, heading, line) = if dark {
            (DARK_BG, DARK_SIDEBAR, DARK_HEADING, DARK_LINE)
        } else {
            (
                hsla(0., 0., 1., 1.),
                hsla(0., 0., 0.96, 1.),
                hsla(0., 0., 0.25, 1.),
                hsla(0., 0., 0.9, 1.),
            )
        };
        preview_canvas(bg, sidebar, heading, line)
    };
    div()
        .relative()
        .h(px(112.))
        .overflow_hidden()
        .child(canvas(theme == "dark"))
        .when(theme == "system", |view| {
            view.child(
                gpui::canvas(
                    |_, _, _| (),
                    |bounds, (), window, _| paint_dark_half(bounds, window),
                )
                .absolute()
                .size_full(),
            )
        })
}

const DARK_BG: Hsla = hsla(0., 0., 0.04, 1.);
const DARK_SIDEBAR: Hsla = hsla(0., 0., 0.15, 1.);
const DARK_HEADING: Hsla = hsla(0., 0., 0.83, 1.);
const DARK_LINE: Hsla = hsla(0., 0., 0.25, 1.);

/// The dark preview clipped to the triangle below the bottom-left to top-right diagonal,
/// which shipping draws with a CSS `clip-path`. Shapes follow `preview_canvas`'s layout.
fn paint_dark_half(bounds: gpui::Bounds<gpui::Pixels>, window: &mut Window) {
    let (width, height) = (f32::from(bounds.size.width), f32::from(bounds.size.height));
    let content = width - 24.;
    let sidebar = content * 0.25;
    let text_left = 12. + sidebar + 12.;
    let text_width = width - 12. - text_left;
    let mut shapes = vec![
        (rect(0., 0., width, height), DARK_BG),
        (rect(12., 30., sidebar, height - 42.), DARK_SIDEBAR),
        (rect(text_left, 34., 40., 6.), DARK_HEADING),
    ];
    for (top, fraction) in [(48., 0.8), (60., 0.6), (72., 0.667)] {
        shapes.push((rect(text_left, top, text_width * fraction, 4.), DARK_LINE));
    }
    for (index, color) in [0xf87171, 0xfbbf24, 0x4ade80].into_iter().enumerate() {
        shapes.push((
            rect(12. + index as f32 * 10., 12., 6., 6.),
            gpui::rgb(color).into(),
        ));
    }
    for (polygon, color) in shapes {
        let clipped = clip_below_diagonal(&polygon, width, height);
        let Some((first, rest)) = clipped.split_first() else {
            continue;
        };
        let at = |(x, y): (f32, f32)| gpui::point(bounds.left() + px(x), bounds.top() + px(y));
        let mut path = gpui::PathBuilder::fill();
        path.move_to(at(*first));
        for point in rest {
            path.line_to(at(*point));
        }
        path.close();
        if let Ok(path) = path.build() {
            window.paint_path(path, color);
        }
    }
}

fn rect(x: f32, y: f32, width: f32, height: f32) -> Vec<(f32, f32)> {
    vec![
        (x, y),
        (x + width, y),
        (x + width, y + height),
        (x, y + height),
    ]
}

/// Sutherland–Hodgman against the half-plane `x / width + y / height >= 1`.
fn clip_below_diagonal(polygon: &[(f32, f32)], width: f32, height: f32) -> Vec<(f32, f32)> {
    let side = |(x, y): (f32, f32)| x / width + y / height - 1.;
    let mut clipped = Vec::new();
    for (index, &current) in polygon.iter().enumerate() {
        let previous = polygon[(index + polygon.len() - 1) % polygon.len()];
        let (a, b) = (side(previous), side(current));
        if (a >= 0.) != (b >= 0.) {
            let t = a / (a - b);
            clipped.push((
                previous.0 + (current.0 - previous.0) * t,
                previous.1 + (current.1 - previous.1) * t,
            ));
        }
        if b >= 0. {
            clipped.push(current);
        }
    }
    clipped
}

fn preview_canvas(bg: Hsla, sidebar: Hsla, heading: Hsla, line: Hsla) -> Div {
    let bar = |width: gpui::DefiniteLength, height: f32, color: Hsla| {
        div().w(width).h(px(height)).rounded(radius::XS).bg(color)
    };
    div()
        .absolute()
        .inset_0()
        .p_3()
        .flex()
        .flex_col()
        .bg(bg)
        .child(
            div()
                .mb_3()
                .flex()
                .gap_1()
                .child(
                    div()
                        .size(px(6.))
                        .rounded(radius::FULL)
                        .bg(gpui::rgb(0xf87171)),
                )
                .child(
                    div()
                        .size(px(6.))
                        .rounded(radius::FULL)
                        .bg(gpui::rgb(0xfbbf24)),
                )
                .child(
                    div()
                        .size(px(6.))
                        .rounded(radius::FULL)
                        .bg(gpui::rgb(0x4ade80)),
                ),
        )
        .child(
            div()
                .flex_1()
                .flex()
                .gap_3()
                .child(
                    div()
                        .w(gpui::relative(0.25))
                        .rounded(radius::SM)
                        .bg(sidebar),
                )
                .child(
                    div()
                        .flex_1()
                        .py_1()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .child(bar(px(40.).into(), 6., heading))
                        .child(bar(gpui::relative(0.8), 4., line))
                        .child(bar(gpui::relative(0.6), 4., line))
                        .child(bar(gpui::relative(0.667), 4., line)),
                ),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
