use std::{collections::BTreeMap, sync::Arc};

use gpui::{Context, EventEmitter, FontWeight, Render, SharedString, Window, div, prelude::*, px};

use crate::i18n;
use crate::ui::a11y::Accessible;
use crate::{
    contracts::ProductEvent,
    product::controls,
    product::services::{
        Action, Mutation, Operation, Outcome, Panel, ProductServices, RequestGate, Row, Scope,
        Surface,
    },
    ui::theme::{Theme, radius, theme},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LoadState {
    Idle,
    Foreground,
    Background,
}

/// A successful Models operation, which may have changed the saved transcription or language
/// model.
pub struct ModelsChanged;

/// On Voice and Intelligence the Models surface lists that page's on-device models: those on
/// disk, running or downloading, and the one picked in Add model.
struct ModelTab {
    language: bool,
    draft: Option<Arc<str>>,
}

impl ModelTab {
    fn lists(&self, panel: &Panel, id: &str) -> bool {
        super::models::ModelService::is_language_model(id) == self.language
            && (self.draft.as_deref() == Some(id) || on_disk_or_downloading(panel, id))
    }
}

/// Whether the model has Delete, Stop or Cancel download, so it is on disk, running or
/// downloading.
fn on_disk_or_downloading(panel: &Panel, id: &str) -> bool {
    panel.operations.iter().any(|operation| {
        operation.target_id.as_deref() == Some(id)
            && matches!(
                operation.action,
                Action::DeleteModel | Action::StopModel | Action::CancelDownload
            )
    })
}

pub struct LocalSettingsView {
    services: Arc<dyn ProductServices>,
    surface: Surface,
    scope: Scope,
    gate: RequestGate,
    panel: Option<Panel>,
    fields: BTreeMap<Arc<str>, Arc<str>>,
    error: String,
    load_state: LoadState,
    confirmation: Option<Operation>,
    suspended: bool,
    permission_statuses: BTreeMap<String, String>,
    model_tab: Option<ModelTab>,
}

impl EventEmitter<ProductEvent> for LocalSettingsView {}
impl EventEmitter<ModelsChanged> for LocalSettingsView {}
impl EventEmitter<Scope> for LocalSettingsView {}

impl LocalSettingsView {
    pub fn new(
        services: Arc<dyn ProductServices>,
        surface: Surface,
        scope: Scope,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut view = Self {
            services,
            surface,
            scope,
            gate: RequestGate::default(),
            panel: None,
            fields: BTreeMap::new(),
            error: String::new(),
            load_state: LoadState::Idle,
            confirmation: None,
            suspended: false,
            permission_statuses: BTreeMap::new(),
            model_tab: None,
        };
        view.reload(cx);
        if matches!(surface, Surface::Models | Surface::Permissions) {
            cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor()
                        .timer(std::time::Duration::from_secs(1))
                        .await;
                    if !this
                        .update(cx, |this, cx| {
                            if this.suspended {
                                return false;
                            }
                            if this.load_state == LoadState::Idle && !this.gate.busy() {
                                this.poll(cx);
                            }
                            true
                        })
                        .unwrap_or(false)
                    {
                        break;
                    }
                }
            })
            .detach();
        }
        view
    }

    pub fn has_unsaved(&self) -> bool {
        self.gate.busy()
    }
    pub fn suspend(&mut self) {
        self.suspended = true;
        self.load_state = LoadState::Idle;
        self.gate.next(self.scope.clone());
    }

    pub fn change_scope(&mut self, scope: Scope, cx: &mut Context<Self>) {
        self.gate.next(scope.clone());
        self.scope = scope;
        self.panel = None;
        self.fields.clear();
        self.confirmation = None;
        self.reload(cx);
    }

    pub fn reload(&mut self, cx: &mut Context<Self>) {
        self.load(LoadState::Foreground, cx);
    }

    /// Lists only one AI page's on-device models, Intelligence's when `language`. Changing pages
    /// drops a model picked in Add model and a confirmation for a model no longer listed.
    pub fn show_models(&mut self, language: bool, cx: &mut Context<Self>) {
        if self
            .model_tab
            .as_ref()
            .is_some_and(|tab| tab.language == language)
        {
            return;
        }
        self.model_tab = Some(ModelTab {
            language,
            draft: None,
        });
        self.confirmation = None;
        cx.notify();
    }

    /// The page's models Add model offers: those that can download and aren't listed.
    pub fn addable_models(&self) -> Vec<Row> {
        let (Some(tab), Some(panel)) = (&self.model_tab, &self.panel) else {
            return Vec::new();
        };
        panel
            .rows
            .iter()
            .filter(|row| {
                !tab.lists(panel, &row.id)
                    && super::models::ModelService::is_language_model(&row.id) == tab.language
                    && panel.operations.iter().any(|operation| {
                        operation.target_id.as_deref() == Some(row.id.as_ref())
                            && operation.action == Action::DownloadModel
                            && operation.disabled_reason.is_none()
                    })
            })
            .cloned()
            .collect()
    }

    /// Whether the AI page has no on-device model, error or confirmation to show.
    pub fn shows_nothing(&self) -> bool {
        self.error.is_empty()
            && self.confirmation.is_none()
            && !self
                .panel
                .as_ref()
                .zip(self.model_tab.as_ref())
                .is_some_and(|(panel, tab)| panel.rows.iter().any(|row| tab.lists(panel, &row.id)))
    }

    /// Lists `id` with its Download until it downloads or the draft is dropped.
    pub fn add_model(&mut self, id: Arc<str>, cx: &mut Context<Self>) {
        if let Some(tab) = &mut self.model_tab {
            tab.draft = Some(id);
            cx.notify();
        }
    }

    pub fn drop_model_draft(&mut self, cx: &mut Context<Self>) {
        if let Some(tab) = &mut self.model_tab
            && tab.draft.take().is_some()
        {
            cx.notify();
        }
    }

    fn poll(&mut self, cx: &mut Context<Self>) {
        self.load(LoadState::Background, cx);
    }

    fn load(&mut self, mode: LoadState, cx: &mut Context<Self>) {
        debug_assert!(mode != LoadState::Idle);
        if self.gate.busy() {
            return;
        }
        let foreground = mode == LoadState::Foreground;
        let request = self.gate.next(self.scope.clone());
        let worker_request = request.clone();
        let services = self.services.clone();
        let surface = self.surface;
        self.load_state = mode;
        let worker = cx
            .background_executor()
            .spawn(async move { services.load(surface, worker_request).await });
        cx.spawn(async move |this, cx| {
            let result = worker.await;
            let _ = this.update(cx, |this, cx| {
                if !this.gate.accepts(&request, &this.scope) {
                    return;
                }
                let was_foreground = this.load_state == LoadState::Foreground;
                this.load_state = LoadState::Idle;
                let changed = match result.and_then(|panel| {
                    panel.validate(&this.scope)?;
                    Ok(panel)
                }) {
                    Ok(panel) => {
                        let mut fields_changed = false;
                        for field in panel.fields.iter() {
                            this.fields.entry(field.id.clone()).or_insert_with(|| {
                                fields_changed = true;
                                field.value.clone()
                            });
                        }
                        if this.surface == Surface::Permissions {
                            for row in panel.rows.iter() {
                                let status = permission_status_label(&row.detail);
                                let changed = this
                                    .permission_statuses
                                    .get(row.id.as_ref())
                                    .map(String::as_str)
                                    != Some(status);
                                if changed {
                                    this.permission_statuses
                                        .insert(row.id.to_string(), status.to_owned());
                                    crate::telemetry::track(
                                        "permission_resolved",
                                        &[
                                            ("permission", serde_json::json!(row.id.as_ref())),
                                            ("status", serde_json::json!(status)),
                                            ("entry_point", serde_json::json!("settings")),
                                        ],
                                    );
                                }
                            }
                        }
                        let panel_changed = this.panel.as_ref() != Some(&panel);
                        let error_changed = !this.error.is_empty();
                        this.panel = Some(panel);
                        this.error.clear();
                        panel_changed || fields_changed || error_changed
                    }
                    Err(error) => {
                        let message = error.to_string();
                        let error_changed = this.error != message;
                        this.error = message;
                        error_changed
                    }
                };
                if was_foreground || changed {
                    cx.notify();
                }
            });
        })
        .detach();
        if foreground {
            cx.notify();
        }
    }

    fn choose(&mut self, operation: Operation, cx: &mut Context<Self>) {
        if self.gate.busy() || operation.disabled_reason.is_some() {
            return;
        }
        if operation.confirmation.is_some() {
            self.confirmation = Some(operation);
            cx.notify();
        } else {
            self.perform(operation, cx);
        }
    }

    fn perform(&mut self, operation: Operation, cx: &mut Context<Self>) {
        let request = match self.gate.begin_mutation(self.scope.clone()) {
            Ok(request) => request,
            Err(error) => {
                self.error = error.to_string();
                return;
            }
        };
        let worker_request = request.clone();
        let services = self.services.clone();
        let surface = self.surface;
        let fields = self
            .fields
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect::<Vec<_>>()
            .into();
        self.load_state = LoadState::Idle;
        self.confirmation = None;
        self.error.clear();
        let worker = cx.background_executor().spawn(async move {
            services
                .perform(surface, worker_request, Mutation { operation, fields })
                .await
        });
        cx.spawn(async move |this, cx| {
            let result = worker.await;
            let _ = this.update(cx, |this, cx| {
                if !this.gate.finish(&request, &this.scope) {
                    return;
                }
                match result {
                    Ok(Outcome::OpenSession(id)) => cx.emit(ProductEvent::OpenSession(id)),
                    Ok(Outcome::IdentityChanged(scope)) => {
                        this.scope = scope.clone();
                        this.panel = None;
                        this.fields.clear();
                        cx.emit(scope);
                        this.reload(cx);
                    }
                    Ok(Outcome::Refresh) => {
                        if this.surface == Surface::Models {
                            cx.emit(ModelsChanged);
                        }
                        this.reload(cx)
                    }
                    Err(error) => {
                        this.error = error.to_string();
                        cx.emit(ProductEvent::Failed(error));
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }
}

/// Shipping's `handleButtonClick`: request a permission macOS can still prompt for; otherwise
/// open System Settings, where accessibility and denied grants are made.
fn permission_action(id: &str, detail: &str, granted: bool) -> &'static str {
    let denied = cfg!(target_os = "macos") && detail != crate::platform::permissions::NOT_REQUESTED;
    if granted || denied || id == "accessibility" {
        "settings"
    } else {
        "request"
    }
}

fn permission_status_label(detail: &str) -> &'static str {
    if detail == super::PERMISSION_ALLOWED || detail == super::PERMISSION_NOT_REQUIRED {
        "authorized"
    } else if detail == crate::platform::permissions::NOT_REQUESTED {
        "neverRequested"
    } else {
        "denied"
    }
}

impl LocalSettingsView {
    /// `settings/general/permissions.tsx`: grouped rows whose title turns red with a warning
    /// until granted; the button requests access, or opens System Settings once granted.
    fn permissions(&self, panel: &Panel, colors: &Theme, cx: &mut Context<Self>) -> gpui::Div {
        let busy = self.gate.busy();
        let row = |id: &'static str, cx: &mut Context<Self>| {
            let found = panel.rows.iter().find(|row| row.id.as_ref() == id)?;
            let granted = found.detail.as_ref() == super::PERMISSION_ALLOWED
                || found.detail.as_ref() == super::PERMISSION_NOT_REQUIRED;
            let action = permission_action(id, &found.detail, granted);
            let operation = panel
                .operations
                .iter()
                .find(|operation| operation.id.as_ref() == format!("{id}:{action}"))
                .cloned();
            let tint = if granted {
                colors.foreground
            } else {
                gpui::rgb(0xef4444).into()
            };
            let green: gpui::Hsla = gpui::rgb(0x16a34a).into();
            let (title_text, title_locale) = i18n::tf_resolved(&found.title, &[], cx);
            let open_settings = i18n::t_resolved("Open System Settings", cx);
            let request_access = i18n::t_resolved("Request access", cx);
            let action_label = if granted {
                &open_settings
            } else {
                &request_access
            };
            let button_locale = if title_locale == action_label.locale {
                title_locale
            } else {
                i18n::SOURCE_LOCALE
            };
            Some(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_4()
                    .child(
                        div()
                            .flex_1()
                            .flex()
                            .items_center()
                            .gap_2()
                            .text_color(tint)
                            .when(!granted, |view| {
                                view.child(controls::icon("product/AlertCircleIcon.svg", 16., tint))
                            })
                            .child(
                                div()
                                    .text_sm()
                                    .line_height(px(20.))
                                    .font_weight(crate::ui::theme::MEDIUM)
                                    .child(title_text.clone()),
                            ),
                    )
                    .child(
                        div()
                            .id(SharedString::from(format!("permission-{id}")))
                            .a11y_button(format!("{title_text}, {}", action_label.text))
                            .aria_description(if granted { "Granted" } else { "Not granted" })
                            .a11y_disabled_language(busy || operation.is_none(), button_locale)
                            .size(px(32.))
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(radius::FULL)
                            .when(!granted, |view| {
                                view.bg(colors.primary)
                                    .hover(|style| style.bg(colors.primary.opacity(0.9)))
                            })
                            .child(if granted {
                                controls::icon("product/CheckIcon.svg", 16., green)
                            } else {
                                controls::icon(
                                    "product/ArrowRight02Icon.svg",
                                    20.,
                                    colors.primary_foreground,
                                )
                            })
                            .when_some(operation.filter(|_| !busy), |view, operation| {
                                let prev = permission_status_label(&found.detail);
                                let action_name = if action == "settings" {
                                    "open_settings"
                                } else {
                                    "request"
                                };
                                view.cursor_pointer().on_click(cx.listener(
                                    move |this, _, _, cx| {
                                        crate::telemetry::track(
                                            "permission_requested",
                                            &[
                                                ("permission", serde_json::json!(id)),
                                                ("previous_status", serde_json::json!(prev)),
                                                ("entry_point", serde_json::json!("settings")),
                                                ("action", serde_json::json!(action_name)),
                                            ],
                                        );
                                        this.choose(operation.clone(), cx)
                                    },
                                ))
                            }),
                    ),
            )
        };
        let group = |title: &'static str, rows: Vec<gpui::Div>| {
            div()
                .child(
                    div()
                        .mb_3()
                        .text_xs()
                        .line_height(px(16.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(colors.muted_foreground)
                        .child(title),
                )
                .child(div().flex().flex_col().gap_4().children(rows))
        };
        let audio = group(
            "AUDIO",
            [row("microphone", cx), row("system_audio", cx)]
                .into_iter()
                .flatten()
                .collect(),
        );
        div()
            .flex()
            .flex_col()
            .gap_8()
            .child(audio)
            .when(cfg!(target_os = "macos"), |view| {
                view.children(row("accessibility", cx))
                    .child(group("OTHERS", row("calendar", cx).into_iter().collect()))
            })
    }
}

impl Render for LocalSettingsView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = theme(window);
        let busy = self.gate.busy();
        if self.surface == Surface::Permissions {
            return div()
                .id("local-settings")
                .flex()
                .flex_col()
                .gap_4()
                .child(controls::section_title(i18n::t("System permissions", cx)))
                .when(!self.error.is_empty(), |view| {
                    view.child(
                        div()
                            .text_xs()
                            .text_color(gpui::rgb(0xef4444))
                            .child(self.error.clone()),
                    )
                })
                .when_some(self.panel.clone(), |view, panel| {
                    view.child(self.permissions(&panel, &colors, cx))
                });
        }
        let mut view = div()
            .id("local-settings")
            .w_full()
            .max_w(px(720.))
            .flex()
            .flex_col()
            .gap_4()
            .when(!self.error.is_empty(), |view| {
                view.child(
                    div()
                        .text_sm()
                        .text_color(colors.destructive)
                        .child(self.error.clone()),
                )
            })
            .when(
                self.load_state == LoadState::Foreground && self.model_tab.is_none(),
                |view| {
                    view.child(
                        div()
                            .id("local-settings-loading")
                            .a11y_status("Loading…", false)
                            .text_sm()
                            .text_color(colors.muted_foreground)
                            .child("Loading…"),
                    )
                },
            );
        if let Some(panel) = self.panel.clone() {
            let rows: Vec<_> = panel
                .rows
                .iter()
                .filter(|row| {
                    self.model_tab
                        .as_ref()
                        .is_none_or(|tab| tab.lists(&panel, &row.id))
                })
                .cloned()
                .collect();
            if self.model_tab.is_some() && !rows.is_empty() {
                view = view.child(
                    div()
                        .text_base()
                        .line_height(px(24.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(i18n::t("On-device models", cx)),
                );
            }
            for row in rows.iter() {
                let draft = self
                    .model_tab
                    .as_ref()
                    .is_some_and(|tab| tab.draft.as_deref() == Some(row.id.as_ref()))
                    && !on_disk_or_downloading(&panel, &row.id);
                let actions: Vec<_> = panel
                    .operations
                    .iter()
                    .filter(|op| op.target_id.as_deref() == Some(row.id.as_ref()))
                    .cloned()
                    .collect();
                let mut line = div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .py_2()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(
                                div()
                                    .id(SharedString::from(format!("row-title-{}", row.id)))
                                    .a11y_text(row.title.to_string())
                                    .text_sm()
                                    .font_weight(crate::ui::theme::MEDIUM)
                                    .child(row.title.to_string()),
                            )
                            .child(
                                div()
                                    .id(SharedString::from(format!("row-detail-{}", row.id)))
                                    .a11y_text(row.detail.to_string())
                                    .text_xs()
                                    .text_color(colors.muted_foreground)
                                    .child(row.detail.to_string()),
                            ),
                    );
                for operation in actions {
                    let enabled = !busy && operation.disabled_reason.is_none();
                    let id = operation.id.clone();
                    line = line.child(
                        crate::product::controls::outline_button(
                            SharedString::from(operation.id.clone()),
                            operation.label.to_string(),
                            enabled,
                            &colors,
                            Some(Box::new(cx.listener(move |this, _, _, cx| {
                                this.choose(operation.clone(), cx)
                            }))),
                        )
                        .debug_selector(move || format!("operation-{id}")),
                    );
                }
                if draft {
                    line = line.child(crate::product::controls::outline_button(
                        "cancel-model-draft",
                        i18n::t("Cancel", cx),
                        !busy,
                        &colors,
                        Some(Box::new(
                            cx.listener(|this, _, _, cx| this.drop_model_draft(cx)),
                        )),
                    ));
                }
                view = view.child(line);
            }
            if self.surface == Surface::Exports {
                view = view.child(
                    div().flex().gap_2().children(
                        ["pdf", "txt", "md", "org", "json"]
                            .into_iter()
                            .map(|format| {
                                let selected = self
                                    .fields
                                    .get("format")
                                    .is_some_and(|v| v.as_ref() == format);
                                div()
                                    .id(format)
                                    .a11y_radio(format.to_uppercase(), selected)
                                    .px_3()
                                    .py_2()
                                    .rounded(radius::FULL)
                                    .border_1()
                                    .border_color(colors.border)
                                    .when(selected, |v| v.bg(colors.accent))
                                    .child(format.to_uppercase())
                                    .when(!busy, |v| {
                                        v.cursor_pointer().on_click(cx.listener(
                                            move |this, _, _, cx| {
                                                this.fields.insert("format".into(), format.into());
                                                cx.notify();
                                            },
                                        ))
                                    })
                            }),
                    ),
                );
                for (key, label) in [
                    ("memo", "Include memo"),
                    ("summary", "Include summary"),
                    ("transcript", "Include transcript"),
                ] {
                    let selected = self.fields.get(key).is_some_and(|v| v.as_ref() == "true");
                    view = view.child(
                        div()
                            .id(key)
                            .a11y_checkbox(label, selected)
                            .flex()
                            .gap_2()
                            .text_sm()
                            .child(if selected { "☑" } else { "☐" })
                            .child(label)
                            .when(!busy, |v| {
                                v.cursor_pointer()
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.fields.insert(
                                            key.into(),
                                            if selected {
                                                "false".into()
                                            } else {
                                                "true".into()
                                            },
                                        );
                                        cx.notify();
                                    }))
                            }),
                    );
                }
            }
            view = view.when(self.model_tab.is_none(), |view| {
                view.child(
                    div().flex().flex_wrap().gap_2().children(
                        panel
                            .operations
                            .iter()
                            .filter(|op| {
                                op.target_id.is_none()
                                    || !panel
                                        .rows
                                        .iter()
                                        .any(|row| Some(row.id.as_ref()) == op.target_id.as_deref())
                            })
                            .map(|operation| {
                                let operation = operation.clone();
                                let enabled = !busy && operation.disabled_reason.is_none();
                                div()
                                    .id(SharedString::from(operation.id.clone()))
                                    .a11y_button(operation.label.to_string())
                                    .a11y_disabled(!enabled)
                                    .px_3()
                                    .py_2()
                                    .rounded(radius::FULL)
                                    .bg(colors.accent)
                                    .text_sm()
                                    .child(operation.label.to_string())
                                    .when(enabled, |button| {
                                        button.cursor_pointer().on_click(cx.listener(
                                            move |this, _, _, cx| {
                                                this.choose(operation.clone(), cx)
                                            },
                                        ))
                                    })
                            }),
                    ),
                )
            });
        }
        if let Some(operation) = self.confirmation.clone() {
            let confirm = i18n::t_resolved("Confirm", cx);
            let cancel = i18n::t_resolved("Cancel", cx);
            view = view.child(
                div()
                    .p_4()
                    .rounded(radius::LG)
                    .border_1()
                    .border_color(colors.border)
                    .flex()
                    .flex_col()
                    .gap_3()
                    .child(
                        operation
                            .confirmation
                            .clone()
                            .unwrap_or_default()
                            .to_string(),
                    )
                    .id("confirmation")
                    .a11y_dialog(
                        operation
                            .confirmation
                            .clone()
                            .unwrap_or_default()
                            .to_string(),
                    )
                    .child(
                        div()
                            .id("confirm")
                            .a11y_button(confirm.text)
                            .a11y_language(confirm.locale)
                            .cursor_pointer()
                            .child(confirm.text)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.perform(operation.clone(), cx)
                            })),
                    )
                    .child(
                        div()
                            .id("cancel-confirm")
                            .a11y_button(cancel.text)
                            .a11y_language(cancel.locale)
                            .cursor_pointer()
                            .child(cancel.text)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.confirmation = None;
                                cx.notify();
                            })),
                    ),
            );
        }
        if self.model_tab.is_some() {
            return view;
        }
        let refresh = i18n::t_resolved(if busy { "Working…" } else { "Refresh" }, cx);
        view.child(
            div()
                .id("refresh")
                .a11y_button(refresh.text)
                .a11y_language(refresh.locale)
                .text_sm()
                .cursor_pointer()
                .child(refresh.text)
                .when(!busy, |view| {
                    view.on_click(cx.listener(|this, _, _, cx| this.reload(cx)))
                }),
        )
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    };
    use std::time::Duration;

    use desktop_runtime::{Result, ServiceError};
    use futures::channel::oneshot;
    use futures::future::BoxFuture;
    use gpui::{Role, px};

    use super::LocalSettingsView;
    use crate::platform::permissions::NOT_REQUESTED;
    use crate::product::services::{
        Mutation, Outcome, Panel, ProductServices, Request, Row, Scope, Surface,
    };
    use crate::ui::a11y::TestA11yWindow;

    struct StubProductServices {
        response: Mutex<Result<Panel>>,
        gate: Mutex<Option<oneshot::Receiver<()>>>,
    }

    impl StubProductServices {
        fn new(panel: Panel) -> Self {
            Self {
                response: Mutex::new(Ok(panel)),
                gate: Mutex::new(None),
            }
        }

        fn set_panel(&self, panel: Panel) {
            *self.response.lock().unwrap() = Ok(panel);
        }

        fn block_next_load(&self) -> oneshot::Sender<()> {
            let (tx, rx) = oneshot::channel();
            *self.gate.lock().unwrap() = Some(rx);
            tx
        }
    }

    impl ProductServices for StubProductServices {
        fn load(&self, _: Surface, _: Request) -> BoxFuture<'static, Result<Panel>> {
            let gate = self.gate.lock().unwrap().take();
            let result = self.response.lock().unwrap().clone();
            Box::pin(async move {
                if let Some(gate) = gate {
                    let _ = gate.await;
                }
                result
            })
        }

        fn perform(
            &self,
            _: Surface,
            _: Request,
            _: Mutation,
        ) -> BoxFuture<'static, Result<Outcome>> {
            Box::pin(async { Err(ServiceError::Unsupported("unused".into())) })
        }
    }

    fn sample_panel(detail: &str) -> Panel {
        Panel {
            scope: Scope::default(),
            status: "".into(),
            rows: Arc::from([Row {
                id: "model-1".into(),
                title: "Parakeet".into(),
                detail: detail.into(),
            }]),
            fields: Arc::from([]),
            operations: Arc::from([]),
            permissions_ready: true,
        }
    }

    fn open_observed_view(
        services: Arc<StubProductServices>,
        surface: Surface,
    ) -> (TestA11yWindow<LocalSettingsView>, Arc<AtomicUsize>) {
        let notifications = Arc::new(AtomicUsize::new(0));
        let observed = notifications.clone();
        let window = TestA11yWindow::open(
            gpui::size(px(640.), px(480.)),
            |cx| cx.set_global(crate::i18n::LocaleState::default()),
            move |_, cx| {
                let entity = cx.entity();
                cx.observe(&entity, move |_, _, _| {
                    observed.fetch_add(1, Ordering::SeqCst);
                })
                .detach();
                LocalSettingsView::new(services, surface, Scope::default(), cx)
            },
        );
        window.platform.dispatcher.run_until_parked();
        (window, notifications)
    }

    fn tree_has_text(tree: &crate::ui::a11y::test_tree::Tree, text: &str) -> bool {
        tree.all().iter().any(|node| node.value() == Some(text))
    }

    #[test]
    fn a_denied_permission_opens_system_settings_instead_of_a_prompt_that_cannot_show() {
        let denied = "Microphone access denied in System Settings";
        let expected = if cfg!(target_os = "macos") {
            "settings"
        } else {
            "request"
        };
        assert_eq!(
            super::permission_action("microphone", denied, false),
            expected
        );
        assert_eq!(
            super::permission_action("microphone", NOT_REQUESTED, false),
            "request"
        );
    }

    #[test]
    fn idle_polling_skips_redraws_until_changed_and_manual_refresh_clears_loading() {
        let services = Arc::new(StubProductServices::new(sample_panel("Installed")));
        let (window, notifications) = open_observed_view(services.clone(), Surface::Models);

        let initial_tree = window.draw_tree();
        assert!(tree_has_text(&initial_tree, "Installed"));
        assert!(initial_tree.try_find(Role::Status, "Loading…").is_none());
        notifications.store(0, Ordering::SeqCst);

        // An in-flight background poll neither shows the loading indicator nor triggers redraws
        // while pending or after completing with an unchanged panel.
        let release_poll = services.block_next_load();
        window
            .platform
            .dispatcher
            .advance_clock(Duration::from_secs(1));
        window.platform.dispatcher.run_until_parked();
        assert_eq!(notifications.load(Ordering::SeqCst), 0);
        let during_poll = window.draw_tree();
        assert!(during_poll.try_find(Role::Status, "Loading…").is_none());
        release_poll.send(()).unwrap();
        window.platform.dispatcher.run_until_parked();
        assert_eq!(notifications.load(Ordering::SeqCst), 0);

        // A second unchanged poll also triggers zero redraws.
        window
            .platform
            .dispatcher
            .advance_clock(Duration::from_secs(1));
        window.platform.dispatcher.run_until_parked();
        assert_eq!(notifications.load(Ordering::SeqCst), 0);

        // When the panel changes on a later poll, the view updates and notifies once.
        services.set_panel(sample_panel("Downloading 42%"));
        window
            .platform
            .dispatcher
            .advance_clock(Duration::from_secs(1));
        window.platform.dispatcher.run_until_parked();
        assert_eq!(notifications.load(Ordering::SeqCst), 1);
        let updated_tree = window.draw_tree();
        assert!(tree_has_text(&updated_tree, "Downloading 42%"));
        assert!(updated_tree.try_find(Role::Status, "Loading…").is_none());

        // A manual foreground refresh shows the loading indicator immediately and notifies again
        // on completion to clear it even when the returned panel is identical.
        notifications.store(0, Ordering::SeqCst);
        let release_refresh = services.block_next_load();
        window.press(updated_tree.find(Role::Button, "Refresh").id);
        assert_eq!(notifications.load(Ordering::SeqCst), 1);
        let loading_tree = window.draw_tree();
        assert!(loading_tree.try_find(Role::Status, "Loading…").is_some());
        release_refresh.send(()).unwrap();
        window.platform.dispatcher.run_until_parked();
        assert_eq!(notifications.load(Ordering::SeqCst), 2);
        let cleared_tree = window.draw_tree();
        assert!(cleared_tree.try_find(Role::Status, "Loading…").is_none());
        assert!(tree_has_text(&cleared_tree, "Downloading 42%"));

        window.update_view(|view, _, _| view.suspend());
    }

    #[test]
    fn switching_model_tabs_drops_a_delete_waiting_for_confirmation() {
        let mut panel = sample_panel("Downloaded");
        panel.operations = Arc::from([crate::product::local::operation(
            "model-1:delete",
            "Delete",
            crate::product::services::Action::DeleteModel,
            Some("model-1"),
        )]);
        let services = Arc::new(StubProductServices::new(panel));
        let (window, _) = open_observed_view(services, Surface::Models);
        window.update_view(|view, _, cx| view.show_models(false, cx));
        let tree = window.draw_tree();
        window.press(tree.find(Role::Button, "Delete").id);
        assert!(
            window
                .draw_tree()
                .try_find(Role::Button, "Confirm")
                .is_some()
        );

        window.update_view(|view, _, cx| view.show_models(true, cx));
        assert!(
            window
                .draw_tree()
                .try_find(Role::Button, "Confirm")
                .is_none()
        );

        window.update_view(|view, _, _| view.suspend());
    }

    #[test]
    fn permissions_idle_polling_skips_redraws_until_a_grant_changes() {
        let make_panel = |detail: &str| Panel {
            scope: Scope::default(),
            status: "".into(),
            rows: Arc::from([Row {
                id: "microphone".into(),
                title: "Microphone".into(),
                detail: detail.into(),
            }]),
            fields: Arc::from([]),
            operations: Arc::from([]),
            permissions_ready: detail == super::super::PERMISSION_ALLOWED,
        };
        let button_state = |tree: &crate::ui::a11y::test_tree::Tree| {
            let buttons: Vec<_> = tree
                .all()
                .into_iter()
                .filter(|node| node.role() == Role::Button)
                .collect();
            assert_eq!(buttons.len(), 1);
            (
                buttons[0].label().to_owned(),
                buttons[0].raw().description().map(str::to_owned),
            )
        };
        let services = Arc::new(StubProductServices::new(make_panel(NOT_REQUESTED)));
        let (window, notifications) = open_observed_view(services.clone(), Surface::Permissions);

        let initial_tree = window.draw_tree();
        let (initial_label, initial_description) = button_state(&initial_tree);
        assert!(initial_description.is_some());
        notifications.store(0, Ordering::SeqCst);

        window
            .platform
            .dispatcher
            .advance_clock(Duration::from_secs(1));
        window.platform.dispatcher.run_until_parked();
        assert_eq!(notifications.load(Ordering::SeqCst), 0);

        services.set_panel(make_panel(super::super::PERMISSION_ALLOWED));
        window
            .platform
            .dispatcher
            .advance_clock(Duration::from_secs(1));
        window.platform.dispatcher.run_until_parked();
        assert_eq!(notifications.load(Ordering::SeqCst), 1);
        let granted_tree = window.draw_tree();
        let (granted_label, granted_description) = button_state(&granted_tree);
        assert!(granted_description.is_some());
        assert_ne!(granted_label, initial_label);
        assert_ne!(granted_description, initial_description);

        window.update_view(|view, _, _| view.suspend());
    }
}
