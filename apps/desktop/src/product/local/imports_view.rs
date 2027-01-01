use std::{collections::HashMap, path::PathBuf, sync::Arc, time::Duration};

use desktop_runtime::{CancellationToken, Result, RuntimeHandle, ServiceError};
use gpui::{
    Animation, AnimationExt, AnyElement, App, ClickEvent, Context, Div, ElementId, EventEmitter,
    Hsla, Render, SharedString, Stateful, Subscription, Task, Transformation, Window, div, img,
    percentage, prelude::*, px, relative,
};
use serde_json::{Value, json};

use super::imports::{self, Direct, ImportResult, ImportRun, Mode, Provider, TextFile};
use crate::i18n;
use crate::ui::a11y::Accessible;
use crate::ui::components::{BUTTON_HEIGHT, Button, ButtonVariant};
use crate::{
    application::toasts,
    product::{
        account,
        controls::{dropdown, icon, menu_panel},
        integrations::{self, Connection, Integrations},
    },
    ui::theme::{MEDIUM, Theme, radius, theme},
};

const SYNC_INTERVAL: Duration = Duration::from_secs(5 * 60);

pub struct SignInRequested;

enum Detection {
    Loading,
    Ready(Vec<&'static Provider>),
    Failed(String),
}

#[derive(Default)]
struct Row {
    open: bool,
    importing: bool,
    connecting: Option<CancellationToken>,
    syncing: bool,
    disconnecting: bool,
    result: Option<ImportResult>,
    warnings: Vec<String>,
    error: Option<String>,
}

pub struct ImportsView {
    runtime: RuntimeHandle,
    detection: Detection,
    history: Vec<ImportRun>,
    connections: Option<std::result::Result<Vec<Connection>, String>>,
    signed_in: bool,
    loading: Option<Task<()>>,
    rows: HashMap<&'static str, Row>,
    menu: Option<&'static str>,
    _sync: Task<()>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<SignInRequested> for ImportsView {}

impl ImportsView {
    pub fn new(runtime: RuntimeHandle, cx: &mut Context<Self>) -> Self {
        let sync = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(SYNC_INTERVAL).await;
                if this.update(cx, |this, cx| this.sync_connected(cx)).is_err() {
                    break;
                }
            }
        });
        let mut this = Self {
            runtime,
            detection: Detection::Loading,
            history: Vec::new(),
            connections: None,
            signed_in: account::current(cx).signed_in(),
            loading: None,
            rows: HashMap::new(),
            menu: None,
            _sync: sync,
            _subscriptions: vec![cx.observe_global::<account::Account>(|this, cx| {
                let signed_in = account::current(cx).signed_in();
                if signed_in != this.signed_in {
                    this.signed_in = signed_in;
                    this.load_connections(cx);
                }
            })],
        };
        this.detect(cx);
        this.load_history(cx);
        this.load_connections(cx);
        this
    }

    fn service(&self, cx: &App) -> Option<Arc<dyn Integrations>> {
        integrations::installed(cx).filter(|_| self.signed_in)
    }

    fn detect(&mut self, cx: &mut Context<Self>) {
        let apps = imports::installed_apps(cx);
        let detection = cx.background_executor().spawn(async move { apps.list() });
        cx.spawn(async move |this, cx| {
            let detection = match detection.await {
                Ok(apps) => Detection::Ready(imports::detect(&apps)),
                Err(error) => Detection::Failed(error.to_string()),
            };
            let _ = this.update(cx, |this, cx| {
                this.detection = detection;
                cx.notify();
            });
        })
        .detach();
    }

    fn load_history(&mut self, cx: &mut Context<Self>) {
        let runtime = self.runtime.clone();
        cx.spawn(async move |this, cx| {
            if let Ok(history) = imports::history(&runtime).await {
                let _ = this.update(cx, |this, cx| {
                    this.history = history;
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn load_connections(&mut self, cx: &mut Context<Self>) {
        self.connections = None;
        self.loading = self.service(cx).map(|service| {
            let request = service.connections();
            cx.spawn(async move |this, cx| {
                let result = request.await;
                let _ = this.update(cx, |this, cx| {
                    this.connections = Some(result.map_err(|error| error.to_string()));
                    this.sync_connected(cx);
                    cx.notify();
                });
            })
        });
        cx.notify();
    }

    fn row(&mut self, provider: &'static Provider) -> &mut Row {
        self.rows.entry(provider.id).or_default()
    }

    fn connection(&self, provider: &Provider) -> Option<&Connection> {
        let integration = provider.nango?;
        let connections = self.connections.as_ref()?.as_ref().ok()?;
        connections
            .iter()
            .find(|connection| connection.integration_id == integration)
    }

    fn connected(&self, provider: &Provider) -> bool {
        self.signed_in && self.connection(provider).is_some_and(Connection::ready)
    }

    fn checking(&self, provider: &Provider) -> bool {
        self.signed_in && provider.nango.is_some() && self.connections.is_none()
    }

    fn sync_connected(&mut self, cx: &mut Context<Self>) {
        let Detection::Ready(providers) = &self.detection else {
            return;
        };
        for provider in providers.clone() {
            if self.connected(provider) {
                self.sync_with(provider, false, cx);
            }
        }
    }

    fn sync(&mut self, provider: &'static Provider, cx: &mut Context<Self>) {
        self.sync_with(provider, true, cx);
    }

    fn sync_with(&mut self, provider: &'static Provider, manual: bool, cx: &mut Context<Self>) {
        let (Some(service), Some(connection)) = (
            self.service(cx),
            self.connection(provider).map(|c| c.connection_id.clone()),
        ) else {
            return;
        };
        let row = self.row(provider);
        if row.syncing || row.disconnecting {
            return;
        }
        row.syncing = true;
        let runtime = self.runtime.clone();
        cx.spawn(async move |this, cx| {
            let result = sync(&runtime, service.as_ref(), provider, connection).await;
            if manual && let Err(error) = &result {
                cx.update(|cx| toasts::localized_error(crate::i18n::service_error(error, cx), cx));
            }
            let _ = this.update(cx, |this, cx| {
                let row = this.row(provider);
                row.syncing = false;
                match result {
                    Ok((result, warnings)) => {
                        row.result = Some(result);
                        row.warnings = warnings;
                        row.error = None;
                    }
                    Err(_) if manual => row.error = None,
                    Err(error) => row.error = Some(error.to_string()),
                }
                this.load_history(cx);
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn connect(&mut self, provider: &'static Provider, cx: &mut Context<Self>) {
        if !self.signed_in {
            cx.emit(SignInRequested);
            return;
        }
        if let Some(cancel) = self.row(provider).connecting.take() {
            cancel.cancel();
            cx.notify();
            return;
        }
        let (Some(service), Some(integration)) = (self.service(cx), provider.nango) else {
            let row = self.row(provider);
            row.open = true;
            row.error = Some(match provider.direct {
                Some(Direct::McpOauth | Direct::Cli) => format!(
                    "{} connections aren't available in this version of Anarlog yet. Use files instead.",
                    provider.name
                ),
                _ => i18n::t(integrations::SETUP_ERROR, cx).to_string(),
            });
            cx.notify();
            return;
        };
        let cancel = CancellationToken::new();
        let row = self.row(provider);
        row.connecting = Some(cancel.clone());
        row.error = None;
        cx.spawn(async move |this, cx| {
            let result = match service.open(integration, "connect", None, "imports").await {
                Ok(()) => {
                    integrations::wait_for_connection(
                        service.clone(),
                        provider.name,
                        integration,
                        cancel.clone(),
                        cx,
                    )
                    .await
                }
                Err(ServiceError::Cancelled) => Err(ServiceError::Cancelled),
                Err(error) if integrations::is_pro_required(&error) => {
                    cx.update(account::notify_plan_required);
                    Err(ServiceError::Cancelled)
                }
                Err(error) => Err(integrations::failure(
                    cx.update(|cx| integrations::setup_error_message(&error, cx)),
                )),
            };
            if let Err(error) = &result
                && !matches!(error, ServiceError::Cancelled)
                && !cancel.is_cancelled()
            {
                cx.update(|cx| toasts::localized_error(crate::i18n::service_error(error, cx), cx));
            }
            let _ = this.update(cx, |this, cx| {
                let row = this.row(provider);
                row.connecting.take_if(|_| !cancel.is_cancelled());
                if let Ok(connection) = result {
                    if let Some(Ok(connections)) = &mut this.connections {
                        connections.retain(|c| c.connection_id != connection.connection_id);
                        connections.insert(0, connection);
                    } else {
                        this.connections = Some(Ok(vec![connection]));
                    }
                    this.sync(provider, cx);
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn disconnect(&mut self, provider: &'static Provider, cx: &mut Context<Self>) {
        self.menu = None;
        let (Some(service), Some(integration), Some(connection)) = (
            self.service(cx),
            provider.nango,
            self.connection(provider).map(|c| c.connection_id.clone()),
        ) else {
            return;
        };
        self.row(provider).disconnecting = true;
        cx.spawn(async move |this, cx| {
            let result = service
                .open(integration, "disconnect", Some(connection), "imports")
                .await;
            let _ = this.update(cx, |this, cx| {
                let row = this.row(provider);
                row.disconnecting = false;
                match result {
                    Ok(()) => {
                        row.result = None;
                        row.warnings.clear();
                        this.load_connections(cx);
                    }
                    Err(ServiceError::Cancelled) => {}
                    Err(error) => {
                        let message = integrations::setup_error_message(&error, cx);
                        toasts::error(message, cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn choose_files(&mut self, provider: &'static Provider, cx: &mut Context<Self>) {
        self.menu = None;
        if self.rows.values().any(|row| row.importing) {
            return;
        }
        let title = i18n::tf("Choose {0} export files", &[("0", provider.name)], cx).to_string();
        let filter = i18n::t("Meeting exports", cx).to_string();
        let picker = crate::platform::os::dialog(move || {
            crate::platform::os::file_dialog()
                .set_title(title)
                .add_filter(filter, imports::EXTENSIONS)
                .pick_files()
        });
        cx.spawn(async move |this, cx| {
            let Some(files) = picker.await else {
                return;
            };
            let paths = files.iter().map(|file| file.path().to_owned()).collect();
            let _ = this.update(cx, |this, cx| this.import_files(provider, paths, cx));
        })
        .detach();
        cx.notify();
    }

    pub fn import_files(
        &mut self,
        provider: &'static Provider,
        paths: Vec<PathBuf>,
        cx: &mut Context<Self>,
    ) {
        let row = self.row(provider);
        row.importing = true;
        row.error = None;
        let runtime = self.runtime.clone();
        let read = cx
            .background_executor()
            .spawn(async move { imports::read_files(paths) });
        cx.spawn(async move |this, cx| {
            let result = match read.await {
                Ok(files) => imports::run(&runtime, provider.id, files, Mode::Export).await,
                Err(error) => Err(error),
            };
            cx.update(|cx| match &result {
                Ok(result) => {
                    for file in &result.too_large {
                        toasts::localized_error(note_too_large(file, cx), cx);
                    }
                    for file in &result.too_nested {
                        toasts::localized_error(note_too_nested(file, cx), cx);
                    }
                }
                Err(ServiceError::Cancelled) => {}
                Err(error) => toasts::localized_error(i18n::service_error(error, cx), cx),
            });
            let _ = this.update(cx, |this, cx| {
                let row = this.row(provider);
                row.importing = false;
                if let Ok(result) = result {
                    row.result = Some(result);
                    row.warnings.clear();
                }
                this.load_history(cx);
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn toggle(&mut self, provider: &'static Provider, cx: &mut Context<Self>) {
        let row = self.row(provider);
        row.open = !row.open;
        cx.notify();
    }

    fn toggle_menu(&mut self, provider: &'static Provider, cx: &mut Context<Self>) {
        self.menu = (self.menu != Some(provider.id)).then_some(provider.id);
        cx.notify();
    }
}

fn note_too_large(file: &str, cx: &App) -> (String, &'static str) {
    i18n::tf_resolved(
        "{file} is too large to open as a note, so it wasn't imported. Split it into smaller files, then import again.",
        &[("file", file)],
        cx,
    )
}

fn note_too_nested(file: &str, cx: &App) -> (String, &'static str) {
    i18n::tf_resolved(
        "{file} has lists or quotes nested too deeply to open as a note, so it wasn't imported. Use fewer nested levels, then import again.",
        &[("file", file)],
        cx,
    )
}

async fn sync(
    runtime: &RuntimeHandle,
    service: &dyn Integrations,
    provider: &'static Provider,
    connection: String,
) -> Result<(ImportResult, Vec<String>)> {
    let known = imports::known_ids(runtime, provider.id).await?;
    let response = service
        .post(
            format!("/{}/import-meetings", provider.id),
            json!({"connection_id": connection, "known_meeting_ids": known}),
        )
        .await
        .map_err(|_| {
            integrations::failure(format!("Reconnect {} to keep importing", provider.name))
        })?;
    let files = response["files"]
        .as_array()
        .map(|files| {
            files
                .iter()
                .filter_map(|file| {
                    Some(TextFile {
                        path: file["path"].as_str()?.to_owned(),
                        content: file["content"].as_str()?.to_owned(),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let warnings = response["warnings"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let result = imports::run(runtime, provider.id, files, Mode::Connection).await?;
    Ok((result, warnings))
}

pub(crate) fn spinner(id: impl Into<ElementId>, size: f32, color: Hsla) -> AnyElement {
    icon("product/LoaderCircleIcon.svg", size, color)
        .with_animation(
            id,
            Animation::new(Duration::from_secs(1)).repeat(),
            |icon, delta| icon.with_transformation(Transformation::rotate(percentage(delta))),
        )
        .into_any_element()
}

pub(crate) fn provider_icon(name: &str, logo: Option<&'static str>, colors: &Theme) -> Div {
    div()
        .size(px(32.))
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .map(|slot| match logo {
            Some(path) if path.ends_with(".svg") => slot.child(
                gpui::svg()
                    .path(path)
                    .size(px(32.))
                    .text_color(colors.foreground),
            ),
            Some(path) => slot.child(img(path).size(px(32.))),
            None => slot.child(
                div()
                    .size(px(32.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(radius::MD)
                    .bg(colors.muted)
                    .text_color(colors.muted_foreground)
                    .text_xs()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .child(name.chars().next().map(String::from).unwrap_or_default()),
            ),
        })
}

pub(crate) fn connect_group(
    id: impl Into<SharedString>,
    primary: bool,
    busy: bool,
    colors: &Theme,
) -> Div {
    let id = id.into();
    div()
        .relative()
        .w(px(160.))
        .max_w_full()
        .h(BUTTON_HEIGHT)
        .flex_none()
        .flex()
        .rounded(radius::FULL)
        .overflow_hidden()
        .map(|group| {
            if primary {
                group.bg(colors.primary)
            } else {
                group.border_1().border_color(colors.input)
            }
        })
        .when(busy, |group| {
            group.child(
                div()
                    .absolute()
                    .top_0()
                    .bottom_0()
                    .w(relative(1. / 3.))
                    .rounded(radius::FULL)
                    .bg(colors.primary_foreground.opacity(0.2))
                    .with_animation(
                        ElementId::Name(format!("{id}-busy").into()),
                        Animation::new(Duration::from_millis(1400)).repeat(),
                        |bar, delta| {
                            let edge = (delta * 5.).min((1. - delta) * 5.).clamp(0., 1.);
                            bar.left(relative(delta * 2. / 3.)).opacity(edge)
                        },
                    ),
            )
        })
}

fn group_segment(
    id: impl Into<ElementId>,
    primary: bool,
    enabled: bool,
    colors: &Theme,
) -> Stateful<Div> {
    let hover = colors.primary_foreground.opacity(0.1);
    div()
        .id(id)
        .relative()
        .h_full()
        .flex()
        .items_center()
        .justify_center()
        .gap_2()
        .text_xs()
        .font_weight(MEDIUM)
        .map(|button| {
            if primary {
                button.text_color(colors.primary_foreground)
            } else {
                button.bg(colors.muted).text_color(colors.foreground)
            }
        })
        .when(!enabled, |button| button.opacity(0.5))
        .when(enabled && primary, |button| {
            button.cursor_pointer().hover(move |style| style.bg(hover))
        })
}

pub(crate) fn group_button(
    id: impl Into<ElementId>,
    primary: bool,
    enabled: bool,
    colors: &Theme,
) -> Stateful<Div> {
    group_segment(id, primary, enabled, colors)
        .px_1()
        .rounded_l(radius::FULL)
}

pub(crate) fn group_caret(
    id: impl Into<ElementId>,
    primary: bool,
    enabled: bool,
    colors: &Theme,
) -> Stateful<Div> {
    let color = if primary {
        colors.primary_foreground
    } else {
        colors.foreground
    };
    group_segment(id, primary, enabled, colors)
        .w(px(24.))
        .pr(px(1.))
        .flex_none()
        .rounded_r(radius::FULL)
        .when(enabled, |button| button.cursor_pointer())
        .child(
            div()
                .absolute()
                .left_0()
                .top(px(6.))
                .bottom(px(6.))
                .w(px(1.))
                .bg(if primary {
                    colors.primary_foreground.opacity(0.2)
                } else {
                    colors.border
                }),
        )
        .child(icon("product/ArrowDown01Icon.svg", 14., color))
}

pub(crate) fn menu_entry(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    leading: Option<&'static str>,
    enabled: bool,
    colors: &Theme,
) -> Stateful<Div> {
    let hover = colors.accent;
    div()
        .id(id)
        .flex()
        .items_center()
        .gap_2()
        .px_3()
        .py(px(6.))
        .rounded(radius::FULL)
        .text_sm()
        .line_height(px(20.))
        .when(!enabled, |item| item.opacity(0.5))
        .when(enabled, |item| {
            item.cursor_pointer().hover(move |style| style.bg(hover))
        })
        .when_some(leading, |item, path| {
            item.child(icon(path, 16., colors.foreground))
        })
        .child(label.into())
}

pub(crate) fn hover_label(
    group: SharedString,
    idle: impl Into<SharedString>,
    hovered: impl Into<SharedString>,
) -> Div {
    let idle = idle.into();
    let hovered = hovered.into();
    div()
        .relative()
        .min_w_0()
        .flex()
        .flex_col()
        .items_center()
        .child(div().invisible().child(idle.clone()))
        .child(
            div()
                .invisible()
                .h_0()
                .overflow_hidden()
                .child(hovered.clone()),
        )
        .child(
            div()
                .absolute()
                .inset_0()
                .flex()
                .items_center()
                .justify_center()
                .group_hover(group.clone(), |style| style.invisible())
                .child(div().min_w_0().truncate().child(idle)),
        )
        .child(
            div()
                .absolute()
                .inset_0()
                .flex()
                .items_center()
                .justify_center()
                .invisible()
                .group_hover(group, |style| style.visible())
                .child(div().min_w_0().truncate().child(hovered)),
        )
}

impl ImportsView {
    fn control(
        &self,
        provider: &'static Provider,
        colors: &Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let row = self.rows.get(provider.id);
        let importing = row.is_some_and(|row| row.importing);
        let any_importing = self.rows.values().any(|row| row.importing);
        if !provider.connected() {
            let hover = colors.accent;
            return div()
                .id(SharedString::from(format!("import-files-{}", provider.id)))
                .w(px(160.))
                .max_w_full()
                .h(BUTTON_HEIGHT)
                .flex_none()
                .flex()
                .items_center()
                .justify_center()
                .gap_2()
                .rounded(radius::FULL)
                .border_1()
                .border_color(colors.input)
                .bg(colors.background)
                .shadow_xs()
                .text_xs()
                .font_weight(MEDIUM)
                .when(any_importing, |button| button.opacity(0.5))
                .when(!any_importing, |button| {
                    button
                        .cursor_pointer()
                        .hover(move |style| style.bg(hover))
                        .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                            this.choose_files(provider, cx)
                        }))
                })
                .child(if importing {
                    spinner(
                        SharedString::from(format!("import-spinner-{}", provider.id)),
                        14.,
                        colors.foreground,
                    )
                } else {
                    icon("product/Download01Icon.svg", 14., colors.foreground).into_any_element()
                })
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .child(i18n::t("Choose files", cx)),
                )
                .into_any_element();
        }
        let id = provider.id;
        let connected = self.connected(provider);
        let syncing = row.is_some_and(|row| row.syncing);
        let disconnecting = row.is_some_and(|row| row.disconnecting);
        let connecting = row.is_some_and(|row| row.connecting.is_some());
        let checking = self.checking(provider);
        let signed_in = self.signed_in;
        let menu_open = self.menu == Some(id);
        let fg = colors.primary_foreground;
        let (group, caret, items): (Div, Stateful<Div>, Vec<Stateful<Div>>) = if connected {
            let label_group = SharedString::from(format!("import-sync-{id}"));
            let enabled = !syncing && !disconnecting;
            let group = connect_group(format!("import-{id}"), true, syncing, colors).child(
                group_button(
                    SharedString::from(format!("import-sync-{id}")),
                    true,
                    enabled,
                    colors,
                )
                .group(label_group.clone())
                .flex_1()
                .min_w_0()
                .when(enabled, |button| {
                    button.on_click(
                        cx.listener(move |this, _: &ClickEvent, _, cx| this.sync(provider, cx)),
                    )
                })
                .child(if syncing {
                    spinner(SharedString::from(format!("sync-spinner-{id}")), 14., fg)
                } else {
                    icon("product/RefreshIcon.svg", 14., fg).into_any_element()
                })
                .child(hover_label(
                    label_group,
                    i18n::t("Connected", cx),
                    i18n::t("Sync now", cx),
                )),
            );
            let caret = group_caret(
                SharedString::from(format!("import-more-{id}")),
                true,
                enabled,
                colors,
            );
            let items =
                vec![
                    menu_entry(
                        SharedString::from(format!("import-disconnect-{id}")),
                        i18n::t("Disconnect", cx),
                        None,
                        enabled,
                        colors,
                    )
                    .when(enabled, |item| {
                        item.on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                            this.disconnect(provider, cx)
                        }))
                    }),
                    menu_entry(
                        SharedString::from(format!("import-use-files-{id}")),
                        i18n::t("Use files", cx),
                        Some("product/Download01Icon.svg"),
                        !any_importing,
                        colors,
                    )
                    .when(!any_importing, |item| {
                        item.on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                            this.choose_files(provider, cx)
                        }))
                    }),
                ];
            (group, caret, items)
        } else {
            let enabled = !(signed_in && checking);
            let label_group = SharedString::from(format!("import-connect-{id}"));
            let primary = colors.primary;
            let text = if signed_in { fg } else { colors.foreground };
            let sign_in_to_connect = i18n::t("Sign in to connect", cx);
            let connect_label = i18n::t("Connect", cx);
            let cancel_label = i18n::t("Cancel", cx);
            let checking_label = i18n::t("Checking connection", cx);
            let button = group_button(
                SharedString::from(format!("import-connect-{id}")),
                signed_in,
                enabled,
                colors,
            )
            .group(label_group.clone())
            .flex_1()
            .min_w_0()
            .when(enabled, |button| {
                button.on_click(
                    cx.listener(move |this, _: &ClickEvent, _, cx| this.connect(provider, cx)),
                )
            })
            .when(!signed_in, |button| {
                button
                    .cursor_pointer()
                    .hover(move |style| style.bg(primary).text_color(fg))
            })
            .map(|button| {
                if !signed_in {
                    return button.child(
                        div()
                            .relative()
                            .min_w_0()
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(div().invisible().child(sign_in_to_connect))
                            .child(
                                div()
                                    .absolute()
                                    .inset_0()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .gap_2()
                                    .group_hover(label_group.clone(), |style| style.invisible())
                                    .child(icon("product/ElectricPlugsIcon.svg", 14., text))
                                    .child(connect_label),
                            )
                            .child(
                                div()
                                    .absolute()
                                    .inset_0()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .invisible()
                                    .group_hover(label_group.clone(), |style| style.visible())
                                    .child(div().min_w_0().truncate().child(sign_in_to_connect)),
                            ),
                    );
                }
                button
                    .child(if checking || connecting {
                        spinner(
                            SharedString::from(format!("connect-spinner-{id}")),
                            14.,
                            text,
                        )
                    } else {
                        icon("product/ElectricPlugsIcon.svg", 14., text).into_any_element()
                    })
                    .child(div().min_w_0().truncate().child(if connecting {
                        cancel_label
                    } else if checking {
                        checking_label
                    } else {
                        connect_label
                    }))
            });
            let group =
                connect_group(format!("import-{id}"), signed_in, false, colors).child(button);
            let caret = group_caret(
                SharedString::from(format!("import-files-menu-{id}")),
                signed_in,
                !any_importing,
                colors,
            );
            let items = vec![
                menu_entry(
                    SharedString::from(format!("import-use-files-{id}")),
                    i18n::t("Use files", cx),
                    Some("product/Download01Icon.svg"),
                    true,
                    colors,
                )
                .on_click(
                    cx.listener(move |this, _: &ClickEvent, _, cx| this.choose_files(provider, cx)),
                ),
            ];
            (group, caret, items)
        };
        let caret_enabled = if connected {
            !syncing && !disconnecting
        } else {
            !any_importing
        };
        let caret = caret.when(caret_enabled, |caret| {
            caret.on_click(
                cx.listener(move |this, _: &ClickEvent, _, cx| this.toggle_menu(provider, cx)),
            )
        });
        div()
            .debug_selector(|| format!("import-control-{id}"))
            .relative()
            .flex_none()
            .max_w_full()
            .flex()
            .items_center()
            .gap_1()
            .child(group.child(caret))
            .child(dropdown(
                SharedString::from(format!("import-menu-{id}")),
                menu_open.then(|| menu_panel(colors).min_w(px(160.)).children(items)),
                true,
                |this: &mut Self| this.menu = None,
                window,
                cx,
            ))
            .into_any_element()
    }

    fn content(&self, provider: &Provider, colors: &Theme, cx: &App) -> Div {
        let row = self.rows.get(provider.id);
        let result = row.and_then(|row| row.result.as_ref());
        let error = row.and_then(|row| row.error.clone());
        let last = self
            .history
            .iter()
            .find(|run| run.provider_id == provider.id);
        let line = |text: SharedString| {
            div()
                .mt_1()
                .text_xs()
                .line_height(px(16.))
                .text_color(colors.muted_foreground)
                .child(text)
        };
        div()
            .px_4()
            .pb_4()
            .pl(px(60.))
            .when(self.connected(provider), |view| {
                view.child(
                    div()
                        .text_xs()
                        .line_height(px(16.))
                        .text_color(colors.muted_foreground)
                        .child(i18n::t(
                            "New meetings are imported automatically while Anarlog is running.",
                            cx,
                        )),
                )
            })
            .when_some(last.filter(|_| result.is_none()), |view, run| {
                view.child(line(
                    i18n::tf(
                        "Last import: {0} added, {1} unchanged",
                        &[
                            ("0", &run.result.imported.to_string()),
                            ("1", &run.result.matched.to_string()),
                        ],
                        cx,
                    )
                    .into(),
                ))
            })
            .when(
                result.is_none() && last.is_none() && error.is_none(),
                |view| view.child(line(i18n::t_shared("No imports yet.", cx))),
            )
            .when_some(result, |view, result| {
                view.child(line(
                    if result.errors > 0 || result.conflicts > 0 {
                        i18n::tf(
                            "Imported: {0}. Unchanged: {1}. Needs review: {2}. Failed: {3}.",
                            &[
                                ("0", &result.imported.to_string()),
                                ("1", &result.matched.to_string()),
                                ("2", &result.conflicts.to_string()),
                                ("3", &result.errors.to_string()),
                            ],
                            cx,
                        )
                    } else {
                        i18n::tf(
                            "Last import: {0} added, {1} unchanged",
                            &[
                                ("0", &result.imported.to_string()),
                                ("1", &result.matched.to_string()),
                            ],
                            cx,
                        )
                    }
                    .into(),
                ))
                .children(
                    result
                        .too_large
                        .iter()
                        .map(|file| line(note_too_large(file, cx).0.into())),
                )
                .children(
                    result
                        .too_nested
                        .iter()
                        .map(|file| line(note_too_nested(file, cx).0.into())),
                )
            })
            .children(
                row.map(|row| row.warnings.clone())
                    .unwrap_or_default()
                    .into_iter()
                    .map(|warning| line(warning.into())),
            )
            .when_some(error, |view, error| {
                view.child(
                    div()
                        .mt_1()
                        .text_xs()
                        .line_height(px(16.))
                        .text_color(colors.alert_foreground)
                        .child(error),
                )
            })
    }

    fn provider_row(
        &self,
        provider: &'static Provider,
        first: bool,
        colors: &Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let open = self.rows.get(provider.id).is_some_and(|row| row.open);
        div()
            .when(!first, |row| row.border_t_1().border_color(colors.border))
            .child(
                div()
                    .min_h(px(64.))
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_3()
                    .px_4()
                    .py_3()
                    .child(
                        div()
                            .id(SharedString::from(format!(
                                "import-provider-{}",
                                provider.id
                            )))
                            .flex_1()
                            .flex_basis(px(160.))
                            .min_w_0()
                            .flex()
                            .items_center()
                            .gap_3()
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                this.toggle(provider, cx)
                            }))
                            .child(provider_icon(provider.name, provider.icon(), colors))
                            .child(
                                div()
                                    .debug_selector(|| format!("import-name-{}", provider.id))
                                    .min_w_0()
                                    .text_sm()
                                    .line_height(px(20.))
                                    .font_weight(MEDIUM)
                                    .child(provider.name),
                            )
                            .child(
                                icon("product/ArrowDown01Icon.svg", 14., colors.muted_foreground)
                                    .when(open, |caret| {
                                        caret.with_transformation(Transformation::rotate(
                                            percentage(0.5),
                                        ))
                                    }),
                            ),
                    )
                    .child(self.control(provider, colors, window, cx)),
            )
            .when(open, |row| row.child(self.content(provider, colors, cx)))
    }
}

pub(crate) fn documentation_button(colors: &Theme, cx: &App) -> Button {
    let documentation = i18n::t_resolved("Documentation", cx);
    Button::new("imports-documentation", ButtonVariant::Ghost, colors)
        .label(documentation.text)
        .a11y_language(documentation.locale)
        .icon("product/ExternalLinkIcon.svg", 14.)
        .on_click(|_, _, cx| cx.open_url(imports::DOCUMENTATION_URL))
}

impl Render for ImportsView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = theme(window);
        let providers = match &self.detection {
            Detection::Ready(providers) => providers.clone(),
            _ => Vec::new(),
        };
        let settled = matches!(self.detection, Detection::Ready(_));
        let connections_error = self
            .connections
            .as_ref()
            .and_then(|connections| connections.as_ref().err().cloned())
            .filter(|_| self.signed_in);
        div()
            .flex()
            .flex_col()
            .gap_4()
            .when(matches!(self.detection, Detection::Loading), |view| {
                view.child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .text_xs()
                        .text_color(colors.muted_foreground)
                        .child(spinner("imports-detecting", 14., colors.muted_foreground))
                        .child(i18n::t("Checking installed meeting assistants…", cx)),
                )
            })
            .when_some(
                match &self.detection {
                    Detection::Failed(error) => Some(error.clone()),
                    _ => None,
                },
                |view, error| {
                    view.child(
                        div()
                            .text_xs()
                            .text_color(colors.alert_foreground)
                            .child(error),
                    )
                },
            )
            .when_some(connections_error, |view, error| {
                view.child(
                    div()
                        .text_sm()
                        .text_color(colors.alert_foreground)
                        .child(error),
                )
            })
            .when(settled, |view| {
                view.child(
                    div()
                        .rounded(radius::LG)
                        .border_1()
                        .border_color(colors.border)
                        .bg(colors.card)
                        .overflow_hidden()
                        .when(providers.is_empty(), |card| {
                            card.child(
                                div()
                                    .px_4()
                                    .py_6()
                                    .text_center()
                                    .text_sm()
                                    .text_color(colors.muted_foreground)
                                    .child(i18n::t("No apps found.", cx)),
                            )
                        })
                        .children(providers.iter().enumerate().map(|(index, provider)| {
                            self.provider_row(provider, index == 0, &colors, window, cx)
                        })),
                )
            })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use desktop_runtime::Profile;
    use gpui::{AppContext, TestAppContext};

    use super::*;
    use crate::product::{
        account::{Account, User},
        integrations::fake::FakeIntegrations,
    };
    use crate::test_support::wait_until;

    struct Apps;

    impl imports::InstalledApps for Apps {
        fn list(&self) -> Result<Vec<imports::InstalledApp>> {
            Ok(Vec::new())
        }
    }

    #[gpui::test]
    fn connecting_google_meet_opens_the_integration_and_imports_new_meetings(
        cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        let fake = Arc::new(FakeIntegrations::default());
        *fake.on_connect.lock().unwrap() =
            vec![FakeIntegrations::connection("google-meet", "c1", None)];
        let meeting = json!({"id": "meet-1", "title": "Design review", "notes": "Ship it"});
        fake.responses.lock().unwrap().push((
            "/google-meet/import-meetings".into(),
            Ok(json!({"files": [{"path": "oauth://google-meet/meet-1.json", "name": "meet-1.json", "content": meeting.to_string()}], "warnings": []})),
        ));
        cx.update(|cx| {
            toasts::install(cx);
            cx.set_global(integrations::Installed(fake.clone()));
            cx.set_global(imports::InstalledAppsOverride(Arc::new(Apps)));
            account::set(
                Account {
                    user: Some(User {
                        id: "user".into(),
                        email: None,
                        created_at: None,
                    }),
                    ..Default::default()
                },
                cx,
            );
        });
        let view = cx.new(|cx| ImportsView::new(runtime.clone(), cx));
        wait_until(cx.executor(), "detection and connections load", || {
            view.read_with(cx, |view, _| {
                matches!(view.detection, Detection::Ready(_)) && view.connections.is_some()
            })
        });
        let meet = &imports::PROVIDERS
            .iter()
            .find(|provider| provider.id == "google-meet")
            .unwrap();
        view.update(cx, |view, cx| view.connect(meet, cx));
        wait_until(cx.executor(), "the Google Meet import result", || {
            view.read_with(cx, |view, _| {
                view.rows
                    .get("google-meet")
                    .is_some_and(|row| row.result.is_some())
            })
        });

        assert_eq!(
            fake.opened.lock().unwrap()[0],
            (
                "google-meet".into(),
                "connect".into(),
                None,
                "imports".into()
            )
        );
        assert_eq!(
            fake.posts.lock().unwrap()[0].1,
            json!({"connection_id": "c1", "known_meeting_ids": []})
        );
        view.read_with(cx, |view, _| {
            assert_eq!(
                view.rows["google-meet"].result.as_ref().unwrap().imported,
                1
            )
        });
        let known =
            futures::executor::block_on(imports::known_ids(&runtime, "google-meet")).unwrap();
        assert_eq!(known, vec!["meet-1".to_owned()]);

        let released = view.downgrade();
        view.update(cx, |view, cx| view.import_files(meet, Vec::new(), cx));
        drop(view);
        cx.run_until_parked();
        assert!(released.upgrade().is_none());
        assert!(cx.read(|cx| toasts::is_showing("Select between 1 and 1,000 files", cx)));
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[derive(Default)]
    struct GatedIntegrations {
        loads: std::sync::Mutex<Vec<futures::channel::oneshot::Sender<Result<Vec<Connection>>>>>,
        opens: std::sync::Mutex<Vec<futures::channel::oneshot::Sender<Result<()>>>>,
    }

    impl Integrations for GatedIntegrations {
        fn connections(&self) -> futures::future::BoxFuture<'static, Result<Vec<Connection>>> {
            let (sender, receiver) = futures::channel::oneshot::channel();
            self.loads.lock().unwrap().push(sender);
            Box::pin(async move { receiver.await.unwrap_or(Err(ServiceError::Cancelled)) })
        }

        fn open(
            &self,
            _: &'static str,
            _: &'static str,
            _: Option<String>,
            _: &'static str,
        ) -> futures::future::BoxFuture<'static, Result<()>> {
            let (sender, receiver) = futures::channel::oneshot::channel();
            self.opens.lock().unwrap().push(sender);
            Box::pin(async move { receiver.await.unwrap_or(Err(ServiceError::Cancelled)) })
        }

        fn post(&self, _: String, _: Value) -> futures::future::BoxFuture<'static, Result<Value>> {
            Box::pin(async { Err(ServiceError::Closed) })
        }

        fn signed_in(&self) -> crate::product::integrations::SignedIn {
            Default::default()
        }

        fn contacts_request(
            &self,
            _: crate::product::integrations::SignedIn,
            _: reqwest::Method,
            _: &'static str,
            _: Option<Value>,
        ) -> futures::future::BoxFuture<'static, Result<Value>> {
            Box::pin(async { Err(ServiceError::Closed) })
        }

        fn open_contacts(
            &self,
            _: crate::product::integrations::SignedIn,
            _: &'static str,
            _: Option<String>,
        ) -> futures::future::BoxFuture<'static, Result<()>> {
            Box::pin(async { Err(ServiceError::Closed) })
        }

        fn photo(&self, _: String) -> futures::future::BoxFuture<'static, Result<Vec<u8>>> {
            Box::pin(async { Err(ServiceError::Closed) })
        }
    }

    fn google_meet() -> &'static Provider {
        imports::PROVIDERS
            .iter()
            .find(|provider| provider.id == "google-meet")
            .unwrap()
    }

    fn signed_in_view(
        service: Arc<dyn Integrations>,
        cx: &mut TestAppContext,
    ) -> gpui::Entity<ImportsView> {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        futures::executor::block_on(runtime.shutdown()).unwrap();
        cx.update(|cx| {
            toasts::install(cx);
            cx.set_global(integrations::Installed(service));
            cx.set_global(imports::InstalledAppsOverride(Arc::new(Apps)));
        });
        sign_in(true, cx);
        cx.new(|cx| ImportsView::new(runtime, cx))
    }

    fn sign_in(signed_in: bool, cx: &mut TestAppContext) {
        cx.update(|cx| {
            account::set(
                Account {
                    user: signed_in.then(|| User {
                        id: "user".into(),
                        email: None,
                        created_at: None,
                    }),
                    ..Default::default()
                },
                cx,
            )
        });
    }

    #[gpui::test]
    fn imports_ignore_a_connection_list_loaded_for_an_earlier_sign_in(cx: &mut TestAppContext) {
        let fake = Arc::new(GatedIntegrations::default());
        let view = signed_in_view(fake.clone(), cx);
        sign_in(false, cx);
        sign_in(true, cx);
        cx.run_until_parked();
        let (earlier, current) = {
            let mut loads = fake.loads.lock().unwrap();
            assert_eq!(loads.len(), 2);
            let current = loads.pop().unwrap();
            (loads.pop().unwrap(), current)
        };

        let meet = FakeIntegrations::connection("google-meet", "m1", None);
        let _ = current.send(Ok(vec![meet.clone()]));
        cx.run_until_parked();
        let _ = earlier.send(Ok(vec![]));
        cx.run_until_parked();

        view.read_with(cx, |view, _| {
            assert_eq!(view.connection(google_meet()), Some(&meet));
        });
    }

    #[gpui::test]
    fn imports_connect_retried_after_cancel_stays_cancellable(cx: &mut TestAppContext) {
        let fake = Arc::new(FakeIntegrations::default());
        let view = signed_in_view(fake.clone(), cx);
        cx.run_until_parked();

        let meet = google_meet();
        view.update(cx, |view, cx| view.connect(meet, cx));
        cx.run_until_parked();
        view.update(cx, |view, cx| view.connect(meet, cx));
        view.update(cx, |view, cx| view.connect(meet, cx));
        cx.run_until_parked();
        cx.executor().advance_clock(integrations::POLL);
        cx.run_until_parked();
        view.update(cx, |view, cx| view.connect(meet, cx));
        cx.run_until_parked();

        assert_eq!(fake.opened.lock().unwrap().len(), 2);
    }

    #[gpui::test]
    fn imports_connect_cancelled_while_opening_shows_no_setup_error(cx: &mut TestAppContext) {
        let fake = Arc::new(GatedIntegrations::default());
        let view = signed_in_view(fake.clone(), cx);
        let expired = "Your session has expired. Sign in again";

        let meet = google_meet();
        view.update(cx, |view, cx| view.connect(meet, cx));
        cx.run_until_parked();
        view.update(cx, |view, cx| view.connect(meet, cx));
        let opening = fake.opens.lock().unwrap().pop().unwrap();
        let _ = opening.send(Err(integrations::failure(expired)));
        cx.run_until_parked();

        assert!(!cx.read(|cx| toasts::is_showing(expired, cx)));
    }

    #[gpui::test]
    fn imports_sync_timer_during_disconnect_leaves_no_sync_error(cx: &mut TestAppContext) {
        let fake = Arc::new(GatedIntegrations::default());
        let view = signed_in_view(fake.clone(), cx);
        cx.run_until_parked();
        let meet = google_meet();
        let loaded = fake.loads.lock().unwrap().pop().unwrap();
        let _ = loaded.send(Ok(vec![FakeIntegrations::connection(
            "google-meet",
            "m1",
            None,
        )]));
        cx.run_until_parked();
        view.update(cx, |view, cx| view.sync(meet, cx));
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            assert!(view.rows["google-meet"].error.is_none())
        });

        view.update(cx, |view, cx| view.disconnect(meet, cx));
        cx.run_until_parked();
        cx.executor().advance_clock(SYNC_INTERVAL);
        cx.run_until_parked();
        let disconnecting = fake.opens.lock().unwrap().pop().unwrap();
        let _ = disconnecting.send(Ok(()));
        cx.run_until_parked();

        view.read_with(cx, |view, _| {
            assert!(view.rows["google-meet"].error.is_none())
        });
    }

    #[gpui::test]
    fn narrow_import_settings_keep_provider_names_and_controls_in_view(cx: &mut TestAppContext) {
        struct Page(gpui::Entity<ImportsView>);
        impl Render for Page {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                div()
                    .pl(crate::product::navigation_width(cx) + px(20.))
                    .pr(px(20.))
                    .child(self.0.clone())
            }
        }

        cx.update(|cx| {
            crate::ui::theme::UiFonts::init(cx);
            cx.set_global(i18n::LocaleState::new("de"));
        });
        let view = signed_in_view(Arc::new(GatedIntegrations::default()), cx);
        cx.run_until_parked();
        let (_, cx) = cx.add_window_view(|_, _| Page(view));
        for width in [427., 500., 725., 910.] {
            cx.simulate_resize(gpui::size(px(width), px(900.)));
            cx.update(|window, cx| window.draw(cx).clear(cx));
            let name = cx.debug_bounds("import-name-google-meet").unwrap();
            let control = cx.debug_bounds("import-control-google-meet").unwrap();
            assert!(name.size.width >= px(40.), "{width}: {name:?}");
            assert!(control.right() <= px(width - 36.), "{width}: {control:?}");
        }
    }
}
