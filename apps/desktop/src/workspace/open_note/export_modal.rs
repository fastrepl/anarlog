use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use desktop_runtime::{DocumentId, Result, RuntimeHandle, SessionId};
use gpui::{
    AnyWindowHandle, App, BoxShadow, Context, EventEmitter, FocusHandle, Global, Hsla, Render,
    SharedString, WeakEntity, Window, div, hsla, point, prelude::*, px, rgba,
};
use serde_json::{Value, json};

use crate::ui::a11y::Accessible;
use crate::{
    application::toasts,
    editor::EditorPane,
    product::{
        local::{
            data,
            export::{self, ExportOptions, Format},
        },
        settings::{self, Snapshot},
    },
    ui::theme::{MEDIUM, Theme, radius, theme},
};

#[derive(Clone)]
pub struct RevealExport(pub Arc<dyn Fn(&Path) + Send + Sync>);

impl Global for RevealExport {}

fn reveal(path: &Path, cx: &mut App) {
    match cx.try_global::<RevealExport>() {
        Some(reveal) => (reveal.0.clone())(path),
        None if crate::platform::os::headless() => {}
        None => cx.reveal_path(path),
    }
}

const FORMATS: [(Format, &str); 4] = [
    (Format::Pdf, "PDF"),
    (Format::Text, "TXT"),
    (Format::Markdown, "Markdown"),
    (Format::Org, "Org"),
];

fn format_key(format: Format) -> &'static str {
    format.extension()
}

fn parse_format(value: &str) -> Format {
    FORMATS
        .iter()
        .map(|(format, _)| *format)
        .find(|format| format_key(*format) == value)
        .unwrap_or(Format::Pdf)
}

#[cfg(test)]
pub(super) fn file_name(title: &str, now: chrono::DateTime<chrono::Utc>, format: Format) -> String {
    file_name_for_locale(title, now, format, crate::i18n::SOURCE_LOCALE)
}

fn file_name_for_locale(
    title: &str,
    now: chrono::DateTime<chrono::Utc>,
    format: Format,
    locale: &str,
) -> String {
    let untitled = crate::i18n::t_static(locale, "Untitled");
    let title = title.trim();
    let title = if title.is_empty() { untitled } else { title };
    let stamp = now
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
        .replace([':', '.'], "-");
    let stem = export::sanitize_file_name(&format!("{title}_{stamp}"), untitled);
    format!("{stem}.{}", format.extension())
}

fn exported_summary(
    viewed: Option<&DocumentId>,
    documents: &[Value],
    session: &SessionId,
) -> Option<String> {
    let summaries: Vec<Value> = documents
        .iter()
        .filter(|document| {
            matches!(
                document["kind"].as_str(),
                Some("summary" | "template_output")
            )
        })
        .cloned()
        .collect();
    let ids = super::summary_ids(&summaries, session, false);
    ids.iter()
        .find(|id| viewed.is_some_and(|viewed| viewed.0 == **id))
        .or(ids.first())
        .map(|id| id.to_string())
}

pub enum ExportEvent {
    Close,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct EditedFields {
    format: bool,
    memo: bool,
    summary: bool,
    transcript: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ExportForm {
    format: Format,
    memo: bool,
    summary: bool,
    transcript: bool,
}

impl Default for ExportForm {
    fn default() -> Self {
        Self {
            format: Format::Pdf,
            memo: false,
            summary: true,
            transcript: false,
        }
    }
}

impl ExportForm {
    fn has_selection(&self) -> bool {
        self.memo || self.summary || self.transcript
    }

    fn hydrate_untouched(&mut self, snapshot: &Snapshot, edited: EditedFields) {
        let value = |key: &str| snapshot.get(key).map(|setting| &setting.value);
        if !edited.format {
            self.format = parse_format(
                value("export_format")
                    .and_then(|v| v.as_str())
                    .unwrap_or("pdf"),
            );
        }
        if !edited.memo {
            self.memo = value("export_include_memo")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
        }
        if !edited.summary {
            self.summary = value("export_include_summary")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
        }
        if !edited.transcript {
            self.transcript = value("export_include_transcript")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
        }
    }
}

enum ExportModalPhase {
    Loading {
        edited: EditedFields,
    },
    Ready {
        settings: Option<Snapshot>,
        edited: EditedFields,
        failed: bool,
    },
    Exporting {
        settings: Option<Snapshot>,
        pending_settings: Option<Snapshot>,
        edited: EditedFields,
    },
}

pub struct ExportModal {
    runtime: RuntimeHandle,
    session: SessionId,
    title: Arc<str>,
    viewed_summary: Option<DocumentId>,
    form: ExportForm,
    phase: ExportModalPhase,
    focus: FocusHandle,
    window: AnyWindowHandle,
    editors: Vec<WeakEntity<EditorPane>>,
    _settings_watch: gpui::Task<()>,
    _locale: gpui::Subscription,
}

impl EventEmitter<ExportEvent> for ExportModal {}

impl ExportModal {
    pub fn new(
        runtime: RuntimeHandle,
        session: SessionId,
        title: Arc<str>,
        viewed_summary: Option<DocumentId>,
        editors: Vec<WeakEntity<EditorPane>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let settings_watch = Self::watch_settings(runtime.clone(), cx);
        Self::new_inner(
            runtime,
            session,
            title,
            viewed_summary,
            editors,
            settings_watch,
            window,
            cx,
        )
    }

    fn new_inner(
        runtime: RuntimeHandle,
        session: SessionId,
        title: Arc<str>,
        viewed_summary: Option<DocumentId>,
        editors: Vec<WeakEntity<EditorPane>>,
        settings_watch: gpui::Task<()>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus = cx.focus_handle();
        focus.focus(window, cx);
        let locale = cx.observe_global::<crate::i18n::LocaleState>(|_, cx| cx.notify());
        Self {
            runtime,
            session,
            title,
            viewed_summary,
            form: ExportForm::default(),
            phase: ExportModalPhase::Loading {
                edited: EditedFields::default(),
            },
            focus,
            window: window.window_handle(),
            editors,
            _settings_watch: settings_watch,
            _locale: locale,
        }
    }

    fn watch_settings(runtime: RuntimeHandle, cx: &mut Context<Self>) -> gpui::Task<()> {
        let reply = settings::watch(&runtime);
        cx.spawn(async move |this, cx| {
            let Ok(mut watch) = async { reply?.receive().await }.await else {
                let _ = this.update(cx, |this, cx| this.finish_loading_without_settings(cx));
                return;
            };
            loop {
                if watch
                    .terminal_error()
                    .or_else(|| watch.errors.try_recv().ok())
                    .is_some()
                {
                    let _ = this.update(cx, |this, cx| this.finish_loading_without_settings(cx));
                    break;
                }
                let rows = watch.snapshots.borrow_and_update().rows.clone();
                let decoded = settings::decode(&rows);
                let alive = this
                    .update(cx, |this, cx| match decoded {
                        Ok(snapshot) => this.apply_settings_snapshot(snapshot, cx),
                        Err(error) => {
                            tracing::warn!(%error, "export settings could not be decoded");
                            this.finish_loading_without_settings(cx);
                        }
                    })
                    .is_ok();
                if !alive || watch.snapshots.changed().await.is_err() {
                    break;
                }
            }
            let _ = watch.unsubscribe().await;
        })
    }

    fn finish_loading_without_settings(&mut self, cx: &mut Context<Self>) {
        if let ExportModalPhase::Loading { edited } = self.phase {
            self.phase = ExportModalPhase::Ready {
                settings: None,
                edited,
                failed: false,
            };
            cx.notify();
        }
    }

    fn apply_settings_snapshot(&mut self, snapshot: Snapshot, cx: &mut Context<Self>) {
        match &mut self.phase {
            ExportModalPhase::Loading { edited } => {
                let edited = *edited;
                self.form.hydrate_untouched(&snapshot, edited);
                self.phase = ExportModalPhase::Ready {
                    settings: Some(snapshot),
                    edited,
                    failed: false,
                };
                cx.notify();
            }
            ExportModalPhase::Ready {
                settings, edited, ..
            } => {
                let edited = *edited;
                self.form.hydrate_untouched(&snapshot, edited);
                *settings = Some(snapshot);
                cx.notify();
            }
            ExportModalPhase::Exporting {
                pending_settings, ..
            } => {
                *pending_settings = Some(snapshot);
            }
        }
    }

    fn is_ready(&self) -> bool {
        matches!(self.phase, ExportModalPhase::Ready { .. })
    }

    fn is_exporting(&self) -> bool {
        matches!(self.phase, ExportModalPhase::Exporting { .. })
    }

    fn can_export(&self) -> bool {
        self.is_ready() && self.form.has_selection()
    }

    fn failed(&self) -> bool {
        matches!(self.phase, ExportModalPhase::Ready { failed: true, .. })
    }

    fn settings(&self) -> Option<&Snapshot> {
        match &self.phase {
            ExportModalPhase::Loading { .. } => None,
            ExportModalPhase::Ready { settings, .. }
            | ExportModalPhase::Exporting { settings, .. } => settings.as_ref(),
        }
    }

    fn editable_fields_mut(&mut self) -> Option<&mut EditedFields> {
        match &mut self.phase {
            ExportModalPhase::Loading { edited } | ExportModalPhase::Ready { edited, .. } => {
                Some(edited)
            }
            ExportModalPhase::Exporting { .. } => None,
        }
    }

    fn set_format(&mut self, format: Format, cx: &mut Context<Self>) {
        let Some(edited) = self.editable_fields_mut() else {
            return;
        };
        edited.format = true;
        self.form.format = format;
        cx.notify();
    }

    fn toggle_memo(&mut self, cx: &mut Context<Self>) {
        let Some(edited) = self.editable_fields_mut() else {
            return;
        };
        edited.memo = true;
        self.form.memo = !self.form.memo;
        cx.notify();
    }

    fn toggle_summary(&mut self, cx: &mut Context<Self>) {
        let Some(edited) = self.editable_fields_mut() else {
            return;
        };
        edited.summary = true;
        self.form.summary = !self.form.summary;
        cx.notify();
    }

    fn toggle_transcript(&mut self, cx: &mut Context<Self>) {
        let Some(edited) = self.editable_fields_mut() else {
            return;
        };
        edited.transcript = true;
        self.form.transcript = !self.form.transcript;
        cx.notify();
    }

    fn directory(&self) -> Option<PathBuf> {
        let stored = self
            .settings()
            .and_then(|snapshot| snapshot.get("export_directory"))
            .and_then(|setting| setting.value.as_str())
            .unwrap_or_default();
        if stored.is_empty() {
            std::env::home_dir().map(|home| home.join("Downloads"))
        } else {
            Some(PathBuf::from(stored))
        }
    }

    pub(super) fn export(&mut self, cx: &mut Context<Self>) {
        if !self.can_export() {
            return;
        }
        let Some(directory) = self.directory() else {
            if let ExportModalPhase::Ready { failed, .. } = &mut self.phase {
                *failed = true;
            }
            cx.notify();
            return;
        };
        let ExportModalPhase::Ready {
            settings, edited, ..
        } = std::mem::replace(
            &mut self.phase,
            ExportModalPhase::Loading {
                edited: EditedFields::default(),
            },
        )
        else {
            return;
        };
        self.phase = ExportModalPhase::Exporting {
            settings,
            pending_settings: None,
            edited,
        };
        let form = self.form;
        let viewed_summary = self.viewed_summary.clone();
        let path = directory.join(file_name_for_locale(
            &self.title,
            chrono::Utc::now(),
            form.format,
            crate::i18n::current_locale(cx),
        ));
        let submitted = [
            ("export_format", json!(format_key(form.format))),
            ("export_include_memo", json!(form.memo)),
            ("export_include_summary", json!(form.summary)),
            ("export_include_transcript", json!(form.transcript)),
        ];
        toasts::dismiss_for(self.window, export::MISSING_CHARACTERS_TOAST, cx);
        let export_format = format_key(form.format);
        cx.notify();
        let flushes: Vec<_> = self
            .editors
            .iter()
            .filter_map(|editor| editor.upgrade())
            .map(|editor| editor.update(cx, |editor, _| editor.flush()))
            .collect();
        let runtime = self.runtime.clone();
        let session = self.session.clone();
        cx.spawn(async move |this, cx| {
            for flush in flushes {
                let _ = flush.await;
            }
            let target = path.clone();
            let result: Result<(bool, bool)> = async {
                let meeting = data::snapshot(&runtime, session.clone()).await?;
                cx.background_executor()
                    .spawn(async move {
                        let summary_id = form
                            .summary
                            .then(|| {
                                exported_summary(
                                    viewed_summary.as_ref(),
                                    &meeting.documents,
                                    &session,
                                )
                            })
                            .flatten();
                        let options = ExportOptions {
                            format: form.format,
                            memo: form.memo,
                            summary: summary_id.is_some(),
                            transcript: form.transcript,
                            summary_id,
                        };
                        let missing_characters = export::export(&meeting, &options, &target)?;
                        Ok((options.summary, missing_characters))
                    })
                    .await
            }
            .await;
            let _ = this.update(cx, |this, cx| {
                let ExportModalPhase::Exporting {
                    settings,
                    pending_settings,
                    edited,
                } = std::mem::replace(
                    &mut this.phase,
                    ExportModalPhase::Loading {
                        edited: EditedFields::default(),
                    },
                )
                else {
                    return;
                };
                match result {
                    Ok((export_summary, missing_characters)) => {
                        crate::telemetry::track(
                            "session_exported",
                            &[
                                ("format", json!(export_format)),
                                ("include_summary", json!(export_summary)),
                                ("include_transcript", json!(form.transcript)),
                            ],
                        );
                        this.persist(settings.as_ref(), &submitted);
                        this.phase = ExportModalPhase::Ready {
                            settings: pending_settings.or(settings),
                            edited,
                            failed: false,
                        };
                        if missing_characters {
                            toasts::show_for(this.window, export::missing_characters_toast(cx), cx);
                        }
                        reveal(&path, cx);
                        cx.emit(ExportEvent::Close);
                    }
                    Err(error) => {
                        tracing::warn!(%error, "note export failed");
                        let next_settings = match pending_settings {
                            Some(latest) => {
                                this.form.hydrate_untouched(&latest, edited);
                                Some(latest)
                            }
                            None => settings,
                        };
                        this.phase = ExportModalPhase::Ready {
                            settings: next_settings,
                            edited,
                            failed: true,
                        };
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn persist(&self, snapshot: Option<&Snapshot>, submitted: &[(&'static str, Value)]) {
        let Some(snapshot) = snapshot else {
            return;
        };
        for (key, value) in submitted {
            if let Some(base) = snapshot.get(*key).filter(|base| &base.value != value) {
                let _ = settings::save(&self.runtime, key.to_string(), base.clone(), value.clone());
            }
        }
    }

    fn radio(
        &self,
        format: Format,
        label: &'static str,
        colors: Theme,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let checked = self.form.format == format;
        let disabled = self.is_exporting();
        div()
            .id(SharedString::from(format!(
                "export-format-{}",
                format.extension()
            )))
            .a11y_radio(label, checked)
            .a11y_disabled(disabled)
            .flex()
            .items_center()
            .gap(px(6.))
            .text_sm()
            .line_height(px(20.))
            .when_else(
                disabled,
                |control| control.opacity(0.5).cursor_not_allowed(),
                |control| {
                    control
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.set_format(format, cx);
                        }))
                },
            )
            .child(
                div()
                    .size(px(13.))
                    .rounded(radius::FULL)
                    .flex()
                    .items_center()
                    .justify_center()
                    .border_1()
                    .border_color(if checked {
                        colors.primary
                    } else {
                        control_border()
                    })
                    .bg(colors.background)
                    .when(checked, |control| {
                        control.child(div().size(px(7.)).rounded(radius::FULL).bg(colors.primary))
                    }),
            )
            .child(label)
    }

    fn checkbox(
        &self,
        id: &'static str,
        label: crate::i18n::LocalizedText,
        checked: bool,
        toggle: fn(&mut Self, &mut Context<Self>),
        colors: Theme,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let disabled = self.is_exporting();
        div()
            .id(id)
            .debug_selector(move || id.into())
            .a11y_checkbox(label.text, checked)
            .a11y_disabled_language(disabled, label.locale)
            .flex()
            .items_center()
            .gap(px(6.))
            .text_sm()
            .line_height(px(20.))
            .when_else(
                disabled,
                |control| control.opacity(0.5).cursor_not_allowed(),
                |control| {
                    control
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            toggle(this, cx);
                        }))
                },
            )
            .child(
                div()
                    .size(px(13.))
                    .rounded(radius::SM)
                    .flex()
                    .items_center()
                    .justify_center()
                    .map(|control| {
                        if checked {
                            control.bg(colors.primary).child(
                                gpui::svg()
                                    .path("editor/CheckIcon.svg")
                                    .size(px(11.))
                                    .text_color(colors.primary_foreground),
                            )
                        } else {
                            control
                                .border_1()
                                .border_color(control_border())
                                .bg(colors.background)
                        }
                    }),
            )
            .child(label.text)
    }
}

fn control_border() -> Hsla {
    rgba(0x767676ff).into()
}

impl Render for ExportModal {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = theme(window);
        let disabled = !self.can_export();
        let section = |title: &'static str| {
            div()
                .text_sm()
                .line_height(px(20.))
                .font_weight(MEDIUM)
                .child(title)
        };
        let card = div()
            .id("export-modal")
            .debug_selector(|| "export-modal".into())
            .w(px(310.))
            .occlude()
            .flex()
            .flex_col()
            .gap_4()
            .p_5()
            .rounded(radius::XL)
            .border_1()
            .border_color(colors.border.opacity(0.8))
            .bg(colors.background)
            .text_color(colors.foreground)
            .shadow(vec![BoxShadow {
                color: hsla(0., 0., 0., 0.25),
                offset: point(px(0.), px(25.)),
                blur_radius: px(50.),
                spread_radius: px(-12.),
                inset: false,
            }])
            .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(
                div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap_1()
                    .child(
                        div()
                            .text_base()
                            .line_height(px(24.))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child(crate::i18n::t("Export", cx)),
                    )
                    .child(
                        div()
                            .text_sm()
                            .line_height(px(20.))
                            .text_color(colors.muted_foreground)
                            .child(crate::i18n::t(
                                "Choose a file format and what to include.",
                                cx,
                            )),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_4()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .items_center()
                            .gap_2()
                            .child(section(crate::i18n::t("File format", cx)))
                            .child({
                                let file_format = crate::i18n::t_resolved("File format", cx);
                                div()
                                    .id("export-formats")
                                    .a11y_group(gpui::Role::RadioGroup, file_format.text)
                                    .a11y_language(file_format.locale)
                                    .flex()
                                    .justify_center()
                                    .gap_4()
                                    .children(
                                        FORMATS
                                            .iter()
                                            .map(|(format, label)| {
                                                self.radio(*format, label, colors, cx)
                                            })
                                            .collect::<Vec<_>>(),
                                    )
                            }),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .items_center()
                            .gap_2()
                            .child(section(crate::i18n::t("Include", cx)))
                            .child({
                                let include = crate::i18n::t_resolved("Include", cx);
                                div()
                                    .id("export-include")
                                    .a11y_group(gpui::Role::Group, include.text)
                                    .a11y_language(include.locale)
                                    .flex()
                                    .flex_wrap()
                                    .justify_center()
                                    .gap_x_4()
                                    .gap_y_2()
                                    .child(self.checkbox(
                                        "export-memo",
                                        crate::i18n::t_resolved("Memo", cx),
                                        self.form.memo,
                                        Self::toggle_memo,
                                        colors,
                                        cx,
                                    ))
                                    .child(self.checkbox(
                                        "export-summary",
                                        crate::i18n::t_resolved("Summary", cx),
                                        self.form.summary,
                                        Self::toggle_summary,
                                        colors,
                                        cx,
                                    ))
                                    .child(self.checkbox(
                                        "export-transcript",
                                        crate::i18n::t_resolved("Transcript", cx),
                                        self.form.transcript,
                                        Self::toggle_transcript,
                                        colors,
                                        cx,
                                    ))
                            }),
                    ),
            )
            .when(self.failed(), |card| {
                let error_text = crate::i18n::t_resolved(
                    "Could not export. Check the export location in Settings and try again.",
                    cx,
                );
                card.child(crate::i18n::locale_scope(
                    "export-error-locale",
                    error_text.locale,
                    div()
                        .id("export-error")
                        .a11y_status(error_text.text, true)
                        .text_xs()
                        .text_center()
                        .text_color(rgba(0xef4444ff))
                        .child(error_text.text),
                ))
            })
            .child({
                let submit = crate::i18n::t_resolved(
                    if self.is_exporting() {
                        "Exporting..."
                    } else {
                        "Export"
                    },
                    cx,
                );
                crate::i18n::locale_scope(
                    "export-submit-locale",
                    submit.locale,
                    div()
                        .id("export-submit")
                        .a11y_button(submit.text)
                        .a11y_disabled(disabled)
                        .h(px(40.))
                        .w_full()
                        .rounded(radius::FULL)
                        .flex()
                        .items_center()
                        .justify_center()
                        .border_2()
                        .border_color(colors.primary)
                        .bg(colors.primary)
                        .text_color(colors.primary_foreground)
                        .text_sm()
                        .font_weight(MEDIUM)
                        .shadow(vec![BoxShadow {
                            color: hsla(30. / 360., 0.05, 0.33, 0.4),
                            offset: point(px(0.), px(4.)),
                            blur_radius: px(14.),
                            spread_radius: px(0.),
                            inset: false,
                        }])
                        .when_else(
                            disabled,
                            |button| button.opacity(0.5).cursor_not_allowed(),
                            |button| {
                                button
                                    .cursor_pointer()
                                    .hover(move |style| style.bg(colors.primary.opacity(0.9)))
                                    .on_click(cx.listener(|this, _, _, cx| this.export(cx)))
                            },
                        )
                        .child(submit.text),
                )
            });
        let export_title = crate::i18n::t_resolved("Export", cx);
        let export_description = crate::i18n::t("Choose a file format and what to include.", cx);
        gpui::deferred(
            gpui::anchored()
                .position(point(px(0.), px(0.)))
                .child(crate::i18n::locale_scope(
                    "export-overlay-locale",
                    export_title.locale,
                    div()
                        .id("export-overlay")
                        .a11y_dialog(export_title.text)
                        .aria_description(export_description)
                        .track_focus(&self.focus)
                        .w(window.viewport_size().width)
                        .h(window.viewport_size().height)
                        .occlude()
                        .bg(rgba(0x00000033))
                        .flex()
                        .items_center()
                        .justify_center()
                        .on_mouse_down(
                            gpui::MouseButton::Left,
                            cx.listener(|this, _, _, cx| {
                                if !this.is_exporting() {
                                    cx.emit(ExportEvent::Close)
                                }
                            }),
                        )
                        .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, _, cx| {
                            if event.keystroke.key == "escape" && !this.is_exporting() {
                                cx.emit(ExportEvent::Close);
                                cx.stop_propagation();
                            }
                        }))
                        .child(card),
                )),
        )
        .with_priority(2)
    }
}

#[cfg(test)]
mod tests {
    use std::{cell::RefCell, rc::Rc, sync::Mutex, time::Duration};

    use super::*;

    fn snapshot_with(entries: &[(&str, Value)]) -> Snapshot {
        let rows: Vec<Value> = entries
            .iter()
            .map(|(key, value)| {
                json!({
                    "id": key,
                    "value_json": value.to_string(),
                    "oversized": 0,
                    "source_rank": 0,
                })
            })
            .collect();
        settings::decode(&rows).unwrap()
    }

    #[gpui::test]
    fn export_writes_the_chosen_parts_into_the_export_folder_and_remembers_them(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        let directory = tempfile::tempdir().unwrap();
        let exports = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        let folder = exports.path().to_string_lossy().into_owned();
        futures::executor::block_on(async {
            runtime
                .submit(move |services| async move {
                    for (sql, params) in [
                        ("INSERT INTO sessions(id,title) VALUES ('s','Sync')", vec![]),
                        ("INSERT INTO app_settings(id,value_json) VALUES ('export_directory',?)", vec![json!(json!(folder).to_string())]),
                        (r#"INSERT INTO session_documents(id,session_id,kind,body_format,body) VALUES
                            ('s','s','note','prosemirror_json','{"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"Memo line"}]}]}'),
                            ('shown','s','summary','markdown','## Shown summary'),
                            ('other','s','summary','markdown','## Other summary')"#, vec![]),
                    ] {
                        services
                            .executor
                            .execute(sql.into(), params)
                            .await
                            .map_err(crate::workspace::mutations::failure)?;
                    }
                    Ok(())
                })
                .unwrap()
                .receive()
                .await
                .unwrap()
        });
        let revealed = Arc::new(Mutex::new(None::<PathBuf>));
        let record = revealed.clone();
        cx.update(|cx| {
            cx.set_global(RevealExport(Arc::new(move |path| {
                *record.lock().unwrap() = Some(path.to_owned())
            })))
        });
        let window = cx.add_window(|window, cx| {
            ExportModal::new(
                runtime.clone(),
                SessionId("s".into()),
                "Sync".into(),
                Some(DocumentId("shown".into())),
                Vec::new(),
                window,
                cx,
            )
        });
        let settle = |cx: &mut gpui::TestAppContext,
                      done: &dyn Fn(&mut gpui::TestAppContext) -> bool| {
            for _ in 0..400 {
                cx.run_until_parked();
                if done(cx) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            panic!("export did not settle");
        };
        settle(cx, &|cx| {
            window.read_with(cx, |modal, _| modal.is_ready()).unwrap()
        });
        window
            .update(cx, |modal, _, cx| {
                modal.set_format(Format::Markdown, cx);
                modal.toggle_memo(cx);
            })
            .unwrap();
        let base_format = window
            .read_with(cx, |modal, _| {
                modal.settings().unwrap()["export_format"].clone()
            })
            .unwrap();
        futures::executor::block_on(
            settings::save(&runtime, "export_format".into(), base_format, json!("txt"))
                .unwrap()
                .receive(),
        )
        .unwrap();
        settle(cx, &|cx| {
            window
                .read_with(cx, |modal, _| {
                    modal
                        .settings()
                        .is_some_and(|snapshot| snapshot["export_format"].value == json!("txt"))
                })
                .unwrap()
        });
        window
            .update(cx, |modal, _, cx| {
                modal.export(cx);
            })
            .unwrap();
        settle(cx, &|_| revealed.lock().unwrap().is_some());
        let path = revealed.lock().unwrap().clone().unwrap();
        assert_eq!(path.parent(), Some(exports.path()));
        assert_eq!(path.extension().and_then(|ext| ext.to_str()), Some("md"));
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("## Memo\nMemo line"));
        assert!(text.contains("## Summary\n## Shown summary"));
        assert!(!text.contains("Other summary"));
        let stored = futures::executor::block_on(async {
            let watch = settings::watch(&runtime).unwrap().receive().await.unwrap();
            let snapshot = settings::decode(&watch.snapshots.borrow().rows).unwrap();
            watch.unsubscribe().await.unwrap();
            snapshot
        });
        assert_eq!(stored["export_format"].value, json!("md"));
        assert_eq!(stored["export_include_memo"].value, json!(true));

        revealed.lock().unwrap().take();
        let window = cx.add_window(|window, cx| {
            ExportModal::new(
                runtime.clone(),
                SessionId("s".into()),
                "Opened from the memo".into(),
                None,
                Vec::new(),
                window,
                cx,
            )
        });
        settle(cx, &|cx| {
            window.read_with(cx, |modal, _| modal.is_ready()).unwrap()
        });
        window.update(cx, |modal, _, cx| modal.export(cx)).unwrap();
        settle(cx, &|_| revealed.lock().unwrap().is_some());
        let path = revealed.lock().unwrap().clone().unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("## Summary\n## Other summary"), "{text}");
        assert!(!text.contains("Shown summary"));
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[test]
    fn a_pdf_with_characters_no_font_can_draw_is_saved_with_a_warning() {
        let directory = tempfile::tempdir().unwrap();
        let exports = tempfile::tempdir().unwrap();
        let folder = exports.path().join("exports");
        std::fs::create_dir(&folder).unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        let setting = json!(json!(folder.to_string_lossy()).to_string());
        futures::executor::block_on(async {
            runtime
                .submit(move |services| async move {
                    for (sql, params) in [
                        ("INSERT INTO sessions(id,title) VALUES ('s','Sync')", vec![]),
                        (
                            "INSERT INTO app_settings(id,value_json) VALUES ('export_directory',?)",
                            vec![setting],
                        ),
                        (
                            "INSERT INTO session_documents(id,session_id,kind,body_format,body) VALUES ('shown','s','summary','markdown',?)",
                            vec![json!("Name: \u{31350}")],
                        ),
                    ] {
                        services
                            .executor
                            .execute(sql.into(), params)
                            .await
                            .map_err(crate::workspace::mutations::failure)?;
                    }
                    Ok(())
                })
                .unwrap()
                .receive()
                .await
                .unwrap()
        });
        let revealed = Arc::new(Mutex::new(None::<PathBuf>));
        let record = revealed.clone();
        let modal_runtime = runtime.clone();
        let window = crate::ui::a11y::TestA11yWindow::open(
            gpui::size(px(480.), px(480.)),
            |cx| {
                cx.set_global(crate::i18n::LocaleState::default());
                toasts::install(cx);
                cx.set_global(RevealExport(Arc::new(move |path| {
                    *record.lock().unwrap() = Some(path.to_owned())
                })));
            },
            move |window, cx| {
                ExportModal::new(
                    modal_runtime,
                    SessionId("s".into()),
                    "Sync".into(),
                    Some(DocumentId("shown".into())),
                    Vec::new(),
                    window,
                    cx,
                )
            },
        );
        let settle = |what: &str| {
            crate::test_support::block_until(what, || {
                window.update_view(|modal, _, _| modal.is_ready())
            })
        };
        let export = |format: Format| {
            revealed.lock().unwrap().take();
            settle("the export settings");
            window.update_view(|modal, _, cx| {
                modal.set_format(format, cx);
                modal.export(cx);
            });
            settle("the end of the export");
            let saved = revealed.lock().unwrap().clone();
            window.update_view(|modal, _, cx| {
                (
                    saved.is_some_and(|path| path.exists()),
                    modal.failed(),
                    toasts::is_showing(export::MISSING_CHARACTERS_TOAST, cx),
                )
            })
        };
        assert_eq!(export(Format::Pdf), (true, false, true));
        assert_eq!(export(Format::Markdown), (true, false, false));
        assert_eq!(export(Format::Pdf), (true, false, true));
        std::fs::remove_dir_all(&folder).unwrap();
        std::fs::write(&folder, "not a folder").unwrap();
        assert_eq!(export(Format::Pdf), (false, true, false));
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[test]
    fn export_file_names_follow_shipping() {
        let now = chrono::DateTime::parse_from_rfc3339("2026-11-17T08:51:28.123Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        assert_eq!(
            file_name("Q4: plan/notes?", now, Format::Markdown),
            "Q4_ plan_notes__2026-11-17T08-51-28-123Z.md"
        );
        assert_eq!(
            file_name("  ", now, Format::Pdf),
            "Untitled_2026-11-17T08-51-28-123Z.pdf"
        );
        assert_eq!(
            file_name("Plan [ ] #2 ^a|b", now, Format::Markdown),
            "Plan _ _ _2 _a_b_2026-11-17T08-51-28-123Z.md"
        );
    }

    #[test]
    fn export_modal_exposes_localized_controls_and_disabled_state_across_locale_switches() {
        use gpui::Role;

        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();

        let modal_runtime = runtime.clone();
        let modal_slot: Rc<RefCell<Option<gpui::Entity<ExportModal>>>> =
            Rc::new(RefCell::new(None));
        let capture = modal_slot.clone();
        let window = crate::ui::a11y::TestA11yWindow::open(
            gpui::size(px(480.), px(480.)),
            |cx| cx.set_global(crate::i18n::LocaleState::default()),
            move |window, cx| {
                let modal = cx.new(|cx| {
                    ExportModal::new(
                        modal_runtime,
                        SessionId("s".into()),
                        "Sync".into(),
                        None,
                        Vec::new(),
                        window,
                        cx,
                    )
                });
                *capture.borrow_mut() = Some(modal.clone());
                crate::i18n::LocalizedRoot::new(modal, cx)
            },
        );
        let modal = modal_slot.borrow().clone().unwrap();
        let mut ready_settled = false;
        for _ in 0..400 {
            window.platform.dispatcher.run_until_parked();
            if window.app.update(|cx| modal.read(cx).is_ready()) {
                ready_settled = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            ready_settled,
            "export modal did not finish loading settings"
        );

        let assert_controls =
            |tree: &crate::ui::a11y::test_tree::Tree, locale: &str, expect_disabled: bool| {
                let export = crate::i18n::t_resolved_for(locale, "Export");
                let file_format = crate::i18n::t_resolved_for(locale, "File format");
                let include = crate::i18n::t_resolved_for(locale, "Include");
                assert_eq!(
                    tree.find(Role::Dialog, export.text).effective_language(),
                    Some(export.locale)
                );
                assert_eq!(
                    tree.find(Role::RadioGroup, file_format.text)
                        .effective_language(),
                    Some(file_format.locale)
                );
                assert_eq!(
                    tree.find(Role::Group, include.text).effective_language(),
                    Some(include.locale)
                );
                for msgid in ["Memo", "Summary", "Transcript"] {
                    let item = crate::i18n::t_resolved_for(locale, msgid);
                    assert_eq!(
                        tree.find(Role::CheckBox, item.text).effective_language(),
                        Some(item.locale)
                    );
                }
                let submit = tree.find(Role::Button, export.text);
                assert_eq!(submit.effective_language(), Some(export.locale));
                assert_eq!(submit.disabled(), expect_disabled);
            };

        let en_tree = window.draw_tree();
        assert_eq!(
            en_tree.root().items(Role::GenericContainer)[0]
                .raw()
                .language(),
            Some("en")
        );
        assert_controls(&en_tree, "en", false);

        window.set_locale("ko");
        let ko_tree = window.draw_tree();
        assert_eq!(
            ko_tree.root().items(Role::GenericContainer)[0]
                .raw()
                .language(),
            Some("ko")
        );
        assert_controls(&ko_tree, "ko", false);

        let summary = crate::i18n::t_resolved_for("ko", "Summary");
        window.press(ko_tree.find(Role::CheckBox, summary.text).id);
        let disabled_tree = window.draw_tree();
        assert_controls(&disabled_tree, "ko", true);

        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn long_translated_include_options_wrap_inside_the_dialog(cx: &mut gpui::TestAppContext) {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        cx.update(|cx| crate::i18n::set_locale("en", cx));
        let modal_runtime = runtime.clone();
        let (_, cx) = cx.add_window_view(|window, cx| {
            ExportModal::new_inner(
                modal_runtime,
                SessionId("s".into()),
                "Sync".into(),
                None,
                Vec::new(),
                gpui::Task::ready(()),
                window,
                cx,
            )
        });
        for (locale, rows) in [("en", 1), ("ru", 2)] {
            cx.update(|_, cx| crate::i18n::set_locale(locale, cx));
            cx.run_until_parked();
            let modal = cx.debug_bounds("export-modal").unwrap();
            let mut tops = Vec::new();
            for option in ["export-memo", "export-summary", "export-transcript"] {
                let option = cx.debug_bounds(option).unwrap();
                assert!(
                    option.left() >= modal.left() + px(20.)
                        && option.right() <= modal.right() - px(20.),
                    "{locale}: {option:?} leaves {modal:?}"
                );
                tops.push(option.top());
            }
            tops.dedup();
            assert_eq!(tops.len(), rows, "{locale}: {tops:?}");
        }
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[test]
    fn export_modal_disables_export_while_loading_preserves_edits_across_late_snapshots_and_locks_controls_while_exporting()
     {
        use gpui::Role;

        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();

        let modal_runtime = runtime.clone();
        let modal_slot: Rc<RefCell<Option<gpui::Entity<ExportModal>>>> =
            Rc::new(RefCell::new(None));
        let capture = modal_slot.clone();
        let window = crate::ui::a11y::TestA11yWindow::open(
            gpui::size(px(480.), px(480.)),
            |cx| cx.set_global(crate::i18n::LocaleState::default()),
            move |window, cx| {
                let modal = cx.new(|cx| {
                    ExportModal::new_inner(
                        modal_runtime,
                        SessionId("s".into()),
                        "Sync".into(),
                        None,
                        Vec::new(),
                        gpui::Task::ready(()),
                        window,
                        cx,
                    )
                });
                *capture.borrow_mut() = Some(modal.clone());
                crate::i18n::LocalizedRoot::new(modal, cx)
            },
        );
        let modal = modal_slot.borrow().clone().unwrap();

        let assert_selections = |tree: &crate::ui::a11y::test_tree::Tree,
                                 selected_format: &str,
                                 memo: bool,
                                 summary: bool,
                                 transcript: bool| {
            for (_, label) in FORMATS {
                assert_eq!(
                    tree.find(Role::RadioButton, label).toggled(),
                    Some(crate::ui::a11y::toggled(label == selected_format)),
                    "radio {label:?} toggled state"
                );
            }
            for (label, expected) in [
                ("Memo", memo),
                ("Summary", summary),
                ("Transcript", transcript),
            ] {
                assert_eq!(
                    tree.find(Role::CheckBox, label).toggled(),
                    Some(crate::ui::a11y::toggled(expected)),
                    "checkbox {label:?} toggled state"
                );
            }
        };

        let loading_tree = window.draw_tree();
        assert!(loading_tree.find(Role::Button, "Export").disabled());
        window.press(loading_tree.find(Role::Button, "Export").id);
        window.app.update(|cx| {
            modal.update(cx, |modal, cx| modal.export(cx));
        });
        let still_loading_tree = window.draw_tree();
        assert!(still_loading_tree.find(Role::Button, "Export").disabled());
        assert!(
            still_loading_tree
                .try_find(Role::Button, "Exporting...")
                .is_none()
        );

        window.press(still_loading_tree.find(Role::RadioButton, "Markdown").id);
        window.press(still_loading_tree.find(Role::CheckBox, "Memo").id);
        let initial_snapshot = snapshot_with(&[
            ("export_format", json!("org")),
            ("export_include_memo", json!(false)),
            ("export_include_summary", json!(false)),
            ("export_include_transcript", json!(true)),
        ]);
        window.app.update(|cx| {
            modal.update(cx, |modal, cx| {
                modal.apply_settings_snapshot(initial_snapshot, cx);
            });
        });
        let ready_tree = window.draw_tree();
        assert!(!ready_tree.find(Role::Button, "Export").disabled());
        assert_selections(&ready_tree, "Markdown", true, false, true);

        window.press(ready_tree.find(Role::CheckBox, "Transcript").id);
        let later_snapshot = snapshot_with(&[
            ("export_format", json!("txt")),
            ("export_include_memo", json!(false)),
            ("export_include_summary", json!(true)),
            ("export_include_transcript", json!(true)),
        ]);
        window.app.update(|cx| {
            modal.update(cx, |modal, cx| {
                modal.apply_settings_snapshot(later_snapshot, cx);
            });
        });
        let updated_tree = window.draw_tree();
        assert!(!updated_tree.find(Role::Button, "Export").disabled());
        assert_selections(&updated_tree, "Markdown", true, true, false);

        window.app.update(|cx| {
            modal.update(cx, |modal, cx| {
                let ExportModalPhase::Ready {
                    settings, edited, ..
                } = std::mem::replace(
                    &mut modal.phase,
                    ExportModalPhase::Loading {
                        edited: EditedFields::default(),
                    },
                )
                else {
                    panic!("expected Ready phase");
                };
                modal.phase = ExportModalPhase::Exporting {
                    settings,
                    pending_settings: None,
                    edited,
                };
                cx.notify();
            });
        });
        let exporting_tree = window.draw_tree();
        assert!(exporting_tree.find(Role::Button, "Exporting...").disabled());
        for (_, label) in FORMATS {
            assert!(exporting_tree.find(Role::RadioButton, label).disabled());
        }
        for label in ["Memo", "Summary", "Transcript"] {
            let checkbox = exporting_tree.find(Role::CheckBox, label);
            assert!(checkbox.disabled());
            assert_eq!(checkbox.effective_language(), Some("en"));
        }
        assert_selections(&exporting_tree, "Markdown", true, true, false);
        window.press(exporting_tree.find(Role::RadioButton, "Org").id);
        window.press(exporting_tree.find(Role::CheckBox, "Memo").id);
        window.press(exporting_tree.find(Role::CheckBox, "Summary").id);
        window.press(exporting_tree.find(Role::CheckBox, "Transcript").id);
        let after_press_tree = window.draw_tree();
        assert!(
            after_press_tree
                .find(Role::Button, "Exporting...")
                .disabled()
        );
        for (_, label) in FORMATS {
            assert!(after_press_tree.find(Role::RadioButton, label).disabled());
        }
        for label in ["Memo", "Summary", "Transcript"] {
            assert!(after_press_tree.find(Role::CheckBox, label).disabled());
        }
        assert_selections(&after_press_tree, "Markdown", true, true, false);

        futures::executor::block_on(runtime.shutdown()).unwrap();
    }
}
