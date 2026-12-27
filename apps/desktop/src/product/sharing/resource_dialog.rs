use std::sync::Arc;

use desktop_runtime::{CancellationToken, RuntimeHandle, ServiceError};
use gpui::{
    AnyElement, Context, Div, Entity, EventEmitter, FocusHandle, Focusable, KeyDownEvent, Render,
    SharedString, Window, anchored, deferred, div, prelude::*, px,
};
use serde_json::json;

use super::{
    SharingCloud,
    model::ShareWorkspace,
    popover::{icon, select_item, select_list, spinner},
};
use crate::i18n;
use crate::ui::a11y::Accessible;
use crate::ui::components::{Button, ButtonVariant};
use crate::{
    product::{
        account,
        cloud::resources::{Guest, ResourceCommand, ResourceKind, SharedResource, is_team_upsell},
    },
    ui::{
        input::{InputEvent, TextInput},
        theme::{Theme, radius, theme},
    },
    workspace::{
        navigation::Route,
        resource_list::{dialog_button, glass_dialog},
    },
};

const WORKSPACES_SQL: &str = "SELECT w.id, w.name FROM workspaces w
    JOIN workspace_memberships m ON m.workspace_id = w.id AND m.user_id = ? AND m.deleted_at IS NULL
    WHERE w.kind = 'shared' AND w.deleted_at IS NULL
    ORDER BY w.name COLLATE NOCASE, w.id";

pub enum ResourceDialogEvent {
    Close,
    Navigate(Route),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Upsell {
    Guest,
    Workspace,
}

#[derive(Clone, PartialEq, Eq)]
enum Pending {
    Publish,
    Invite,
    Revoke(Arc<str>),
    Stop,
}

pub struct ResourceShareDialog {
    runtime: RuntimeHandle,
    kind: ResourceKind,
    source: Arc<str>,
    title: Arc<str>,
    email: Entity<TextInput>,
    owned: Option<SharedResource>,
    guests: Vec<Guest>,
    workspaces: Arc<[ShareWorkspace]>,
    draft: Option<Option<Arc<str>>>,
    select_open: bool,
    select_index: usize,
    return_focus: Option<Option<FocusHandle>>,
    focus: FocusHandle,
    select_focus: FocusHandle,
    menu_focus: FocusHandle,
    pending: Option<Pending>,
    error: Option<SharedString>,
    upsell: Option<Upsell>,
    cancel: CancellationToken,
    _subscriptions: Vec<gpui::Subscription>,
}

impl EventEmitter<ResourceDialogEvent> for ResourceShareDialog {}

impl ResourceShareDialog {
    pub fn new(
        runtime: RuntimeHandle,
        kind: ResourceKind,
        source: Arc<str>,
        title: Arc<str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let label = i18n::t("Guest access", cx);
        let email = cx.new(|cx| {
            TextInput::new("guest@company.com", cx)
                .inline()
                .label(label)
        });
        let subscriptions = vec![
            cx.subscribe(&email, |this, _, event, cx| match event {
                InputEvent::Submitted => this.invite(cx),
                _ => {
                    this.upsell = None;
                    this.error = None;
                    cx.notify();
                }
            }),
            cx.observe_global::<account::Account>(|this, cx| this.load(cx)),
            cx.on_focus_lost(window, |this, window, cx| {
                if window.focus_lost_restore_target(cx).as_ref() == Some(&this.focus) {
                    cx.defer_in(window, |this, window, cx| this.focus.focus(window, cx));
                }
            }),
            cx.on_release_in(window, |this, window, cx| {
                if this.focus.contains_focused(window, cx)
                    && let Some(focus) = this.return_focus.take().flatten()
                    && focus.is_rendered(window)
                {
                    focus.focus(window, cx);
                }
            }),
        ];
        let mut this = Self {
            runtime,
            kind,
            source,
            title,
            email,
            owned: None,
            guests: Vec::new(),
            workspaces: Arc::from([]),
            draft: None,
            select_open: false,
            select_index: 0,
            return_focus: None,
            focus: cx.focus_handle(),
            select_focus: cx.focus_handle(),
            menu_focus: cx.focus_handle(),
            pending: None,
            error: None,
            upsell: None,
            cancel: CancellationToken::new(),
            _subscriptions: subscriptions,
        };
        this.load(cx);
        this
    }

    fn cloud(cx: &gpui::App) -> Option<crate::product::cloud::CloudServices> {
        cx.try_global::<SharingCloud>().map(|cloud| cloud.0.clone())
    }

    fn load(&mut self, cx: &mut Context<Self>) {
        self.cancel.cancel();
        self.cancel = CancellationToken::new();
        let cancel = self.cancel.clone();
        if let Some(user) = account::current(cx).user.map(|user| user.id) {
            let reply = self
                .runtime
                .read(cancel.clone(), move |services| async move {
                    services
                        .executor
                        .execute(WORKSPACES_SQL.into(), vec![json!(user)])
                        .await
                        .map_err(|error| ServiceError::Failed(error.to_string().into()))
                });
            cx.spawn(async move |this, cx| {
                let Ok(reply) = reply else {
                    return;
                };
                if let Ok(rows) = reply.receive().await {
                    let _ = this.update(cx, |this, cx| {
                        let highlighted = this
                            .select_index
                            .checked_sub(1)
                            .and_then(|index| this.workspaces.get(index))
                            .map(|workspace| workspace.id.clone());
                        this.workspaces = rows
                            .iter()
                            .map(|row| ShareWorkspace {
                                id: row["id"].as_str().unwrap_or_default().into(),
                                name: row["name"].as_str().unwrap_or_default().into(),
                            })
                            .collect();
                        this.select_index = this
                            .workspaces
                            .iter()
                            .position(|workspace| Some(&workspace.id) == highlighted.as_ref())
                            .map_or(0, |index| index + 1);
                        cx.notify();
                    });
                }
            })
            .detach();
        }
        let Some(cloud) = Self::cloud(cx).filter(|_| account::current(cx).signed_in()) else {
            return;
        };
        let (kind, source) = (self.kind, self.source.clone());
        cx.spawn(async move |this, cx| {
            let owned = cloud
                .shared_resources(kind)
                .await
                .ok()
                .and_then(|resources| {
                    resources
                        .into_iter()
                        .find(|resource| resource.owned && resource.source_id == source)
                });
            let guests = match &owned {
                Some(owned) => cloud
                    .resource_guests(owned.share_id.clone())
                    .await
                    .unwrap_or_default(),
                None => Vec::new(),
            };
            if cancel.is_cancelled() {
                return;
            }
            let _ = this.update(cx, |this, cx| {
                this.owned = owned;
                this.guests = guests;
                cx.notify();
            });
        })
        .detach();
    }

    fn selected_workspace(&self) -> Option<Arc<str>> {
        match &self.draft {
            Some(choice) => choice.clone(),
            None => self
                .owned
                .as_ref()
                .and_then(|owned| owned.general_workspace_id.clone()),
        }
    }

    fn run(&mut self, pending: Pending, command: ResourceCommand, cx: &mut Context<Self>) {
        let Some(cloud) = Self::cloud(cx) else {
            self.error = Some("Shared resource request failed".into());
            cx.notify();
            return;
        };
        self.pending = Some(pending.clone());
        self.error = None;
        let (kind, source, title) = (self.kind, self.source.clone(), self.title.clone());
        cx.spawn(async move |this, cx| {
            let result = cloud.resource_command(kind, source, title, command).await;
            let _ = this.update(cx, |this, cx| {
                this.pending = None;
                match result {
                    Ok(()) => {
                        this.upsell = None;
                        if pending == Pending::Invite {
                            this.email
                                .update(cx, |input, cx| input.set_text(String::new(), cx));
                        }
                        if pending == Pending::Stop {
                            cx.emit(ResourceDialogEvent::Close);
                        }
                        this.load(cx);
                    }
                    Err(error) => {
                        if is_team_upsell(&error)
                            && matches!(pending, Pending::Publish | Pending::Invite)
                        {
                            this.upsell = Some(if pending == Pending::Invite {
                                Upsell::Guest
                            } else {
                                Upsell::Workspace
                            });
                        } else {
                            this.error = Some(error.to_string().into());
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn invite(&mut self, cx: &mut Context<Self>) {
        let email = self.email.read(cx).buffer.text.trim().to_owned();
        if email.is_empty() || self.pending.is_some() || !account::is_paid(cx) {
            return;
        }
        let workspace = self.selected_workspace();
        self.run(
            Pending::Invite,
            ResourceCommand::Invite { workspace, email },
            cx,
        );
    }

    pub(crate) fn close(&mut self, cx: &mut Context<Self>) {
        if !matches!(self.pending, Some(Pending::Publish | Pending::Invite)) {
            cx.emit(ResourceDialogEvent::Close);
        }
    }

    fn team_options(&self, cx: &gpui::App) -> Vec<(Option<Arc<str>>, SharedString)> {
        let mut options = vec![(None, i18n::t_shared("Not shared with a Team", cx))];
        options.extend(self.workspaces.iter().map(|workspace| {
            (
                Some(workspace.id.clone()),
                SharedString::from(workspace.name.to_string()),
            )
        }));
        options
    }

    fn toggle_select(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.select_open {
            self.close_select(window, cx);
            return;
        }
        let selected = self.selected_workspace();
        self.select_index = self
            .team_options(cx)
            .iter()
            .position(|(value, _)| *value == selected)
            .unwrap_or_default();
        self.select_open = true;
        self.menu_focus.focus(window, cx);
        cx.notify();
    }

    fn close_select(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.select_open = false;
        self.select_focus.focus(window, cx);
        cx.notify();
    }

    fn choose_team(
        &mut self,
        value: Option<Arc<str>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.draft = Some(value);
        self.close_select(window, cx);
    }

    fn key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let stroke = &event.keystroke;
        let modifiers = stroke.modifiers;
        if modifiers.control || modifiers.alt || modifiers.platform || modifiers.function {
            return;
        }
        match stroke.key.as_str() {
            "escape" if self.select_open => self.close_select(window, cx),
            "escape" => self.close(cx),
            "tab" => {
                if self.select_open {
                    self.close_select(window, cx);
                }
                loop {
                    if modifiers.shift {
                        window.focus_prev(cx);
                    } else {
                        window.focus_next(cx);
                    }
                    if self.focus.contains_focused(window, cx) {
                        break;
                    }
                }
            }
            "up" | "down" if self.select_open => {
                let count = self.workspaces.len() + 1;
                let step = if stroke.key == "up" { count - 1 } else { 1 };
                self.select_index = (self.select_index + step) % count;
            }
            "enter" | "space" if self.select_open => {
                if let Some((value, _)) = self.team_options(cx).into_iter().nth(self.select_index) {
                    self.choose_team(value, window, cx);
                }
            }
            _ => return,
        }
        cx.stop_propagation();
        cx.notify();
    }
}

fn gate(description: impl Into<SharedString>, action: AnyElement, colors: Theme) -> Div {
    let description = description.into();
    div()
        .p_3()
        .flex()
        .items_center()
        .justify_between()
        .gap_3()
        .rounded(radius::LG)
        .bg(colors.accent.opacity(0.45))
        .child(
            div()
                .id("resource-share-gate")
                .a11y_text(description.clone())
                .max_w(px(205.))
                .text_xs()
                .line_height(px(20.))
                .text_color(colors.muted_foreground)
                .child(description),
        )
        .child(div().flex_shrink_0().child(action))
}

fn label(text: impl Into<SharedString>) -> Div {
    div()
        .text_sm()
        .line_height(px(20.))
        .font(crate::ui::theme::heading_font())
        .child(text.into())
}

impl Render for ResourceShareDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.return_focus.is_none() {
            self.return_focus = Some(window.focused(cx));
            self.focus.focus(window, cx);
        }
        let colors = theme(window);
        let account = account::current(cx);
        let paid = account.is_paid(account::now());
        self.select_open &= account.signed_in() && (paid || self.owned.is_some());
        let folder = self.kind == ResourceKind::Folder;
        let (title, title_locale) = if folder {
            i18n::tf_resolved("Share this folder", &[], cx)
        } else {
            i18n::tf_resolved("Share {title}", &[("title", self.title.as_ref())], cx)
        };
        let description = i18n::t(
            "Share one item with a guest, or add it to a Team for everyone.",
            cx,
        );
        let header = div()
            .flex()
            .flex_col()
            .gap_1()
            .text_center()
            .child(
                div()
                    .text_base()
                    .line_height(px(24.))
                    .font(crate::ui::theme::heading_font())
                    .child(title.clone()),
            )
            .when(!folder, |header| {
                header.child(
                    div()
                        .max_w(px(320.))
                        .mx_auto()
                        .text_sm()
                        .line_height(px(20.))
                        .text_color(colors.muted_foreground)
                        .child(description),
                )
            });
        let body: AnyElement = if !account.signed_in() {
            let sign_in = i18n::t_resolved("Sign in", cx);
            gate(
                i18n::t("Sign in to share folders, templates, and automations.", cx),
                Button::new("resource-share-sign-in", ButtonVariant::Primary, &colors)
                    .a11y_button(sign_in.text)
                    .a11y_language(sign_in.locale)
                    .tab_index(0)
                    .on_click(cx.listener(|_, _, _, cx| {
                        cx.emit(ResourceDialogEvent::Navigate(Route::settings("account")))
                    }))
                    .child(sign_in.text)
                    .into_any_element(),
                colors,
            )
            .into_any_element()
        } else if !paid && self.owned.is_none() {
            let upgrade = i18n::t_resolved("Upgrade to Pro", cx);
            gate(
                i18n::t(
                    "Folder access controls and reusable sharing are included with Pro.",
                    cx,
                ),
                Button::new("resource-share-upgrade", ButtonVariant::Primary, &colors)
                    .a11y_button(upgrade.text)
                    .a11y_language(upgrade.locale)
                    .tab_index(0)
                    .on_click(cx.listener(|_, _, _, cx| {
                        cx.emit(ResourceDialogEvent::Navigate(Route::settings("billing")))
                    }))
                    .child(upgrade.text)
                    .into_any_element(),
                colors,
            )
            .into_any_element()
        } else {
            self.form(paid, colors, window, cx).into_any_element()
        };
        glass_dialog(colors)
            .a11y_dialog_language(title, title_locale)
            .when(!folder, |dialog| dialog.aria_description(description))
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::key))
            .w(px(420.))
            .text_color(colors.foreground)
            .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                if !this.select_open {
                    this.close(cx)
                }
            }))
            .child(header)
            .child(body)
    }
}

impl ResourceShareDialog {
    fn form(
        &mut self,
        paid: bool,
        colors: Theme,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let workspace = self.selected_workspace();
        let workspace_label: SharedString = workspace
            .as_ref()
            .and_then(|id| self.workspaces.iter().find(|w| &w.id == id))
            .map(|w| SharedString::from(w.name.to_string()))
            .unwrap_or_else(|| i18n::t_shared("Not shared with a Team", cx));
        let publishing = self.pending == Some(Pending::Publish);
        let inviting = self.pending == Some(Pending::Invite);
        let typed = !self.email.read(cx).buffer.text.trim().is_empty();
        let can_publish = paid && !publishing;
        let can_type = paid && !inviting;
        let can_invite = can_type && typed;
        self.email.focus_handle(cx).tab_stop(can_type);
        let library = i18n::t_resolved("Team library", cx);
        let publish = i18n::t_resolved(
            if self.owned.is_some() {
                "Update"
            } else {
                "Add"
            },
            cx,
        );
        let invite = i18n::t_resolved("Invite", cx);
        let hint = i18n::t(
            "A guest can access one shared item for free. Add them to your Team when they need more.",
            cx,
        );
        let create_team = i18n::t_resolved("Create a Team to share a library", cx);
        let field = |id: &'static str| {
            div()
                .id(id)
                .h(px(36.))
                .px_3()
                .flex()
                .items_center()
                .rounded(radius::FULL)
                .border_1()
                .border_color(colors.input)
                .bg(colors.card.opacity(0.6))
                .shadow_xs()
                .text_sm()
                .line_height(px(20.))
        };
        div()
            .flex()
            .flex_col()
            .gap_4()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(label(library.text))
                    .child(
                        div()
                            .flex()
                            .gap_2()
                            .child(
                                div()
                                    .relative()
                                    .flex_1()
                                    .min_w_0()
                                    .child(
                                        field("resource-share-team")
                                            .role(gpui::Role::ComboBox)
                                            .aria_label(library.text)
                                            .a11y_language(library.locale)
                                            .aria_value(workspace_label.clone())
                                            .aria_expanded(self.select_open)
                                            .track_focus(&self.select_focus.clone().tab_stop(true))
                                            .focus_visible(|style| style.border_color(colors.ring))
                                            .justify_between()
                                            .gap_2()
                                            .cursor_pointer()
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.toggle_select(window, cx)
                                            }))
                                            .child(
                                                div().min_w_0().truncate().child(workspace_label),
                                            )
                                            .child(icon(
                                                "sharing/ArrowDown01Icon.svg",
                                                16.,
                                                colors.foreground.opacity(0.5),
                                            )),
                                    )
                                    .when(self.select_open, |view| {
                                        view.child(self.team_menu(workspace.clone(), colors, cx))
                                    }),
                            )
                            .child(
                                field("resource-share-publish")
                                    .a11y_button(publish.text)
                                    .a11y_disabled_language(!can_publish, publish.locale)
                                    .tab_index(0)
                                    .tab_stop(can_publish)
                                    .focus_visible(|style| style.border_color(colors.ring))
                                    .px_4()
                                    .justify_center()
                                    .font_weight(crate::ui::theme::MEDIUM)
                                    .when_else(
                                        can_publish,
                                        |b| {
                                            b.cursor_pointer()
                                                .hover(|s| s.bg(colors.accent))
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    let workspace = this.selected_workspace();
                                                    this.run(
                                                        Pending::Publish,
                                                        ResourceCommand::Publish { workspace },
                                                        cx,
                                                    )
                                                }))
                                        },
                                        |b| b.opacity(0.5),
                                    )
                                    .child(if publishing {
                                        spinner("resource-publish-spin", 16., colors.foreground)
                                    } else {
                                        publish.text.into_any_element()
                                    }),
                            ),
                    )
                    .when(self.workspaces.is_empty(), |view| {
                        view.child(
                            div().flex().child(
                                div()
                                    .id("resource-share-create-team")
                                    .a11y_button(create_team.text)
                                    .a11y_language(create_team.locale)
                                    .tab_index(0)
                                    .focus_visible(|style| style.text_color(colors.foreground))
                                    .text_xs()
                                    .line_height(px(16.))
                                    .text_color(colors.muted_foreground)
                                    .underline()
                                    .cursor_pointer()
                                    .hover(|s| s.text_color(colors.foreground))
                                    .on_click(cx.listener(|_, _, _, cx| {
                                        cx.emit(ResourceDialogEvent::Navigate(Route::settings(
                                            "team",
                                        )))
                                    }))
                                    .child(create_team.text),
                            ),
                        )
                    }),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(label(i18n::t("Guest access", cx)))
                    .child(
                        div()
                            .flex()
                            .gap_2()
                            .child(
                                field("resource-share-email")
                                    .flex_1()
                                    .min_w_0()
                                    .when(!can_type, |f| f.opacity(0.5))
                                    .child(
                                        div().w_full().overflow_hidden().child(self.email.clone()),
                                    ),
                            )
                            .child(
                                Button::new(
                                    "resource-share-invite",
                                    ButtonVariant::Primary,
                                    &colors,
                                )
                                .disabled(!can_invite)
                                .a11y_button(invite.text)
                                .a11y_disabled_language(!can_invite, invite.locale)
                                .tab_index(0)
                                .tab_stop(can_invite)
                                .h(px(36.))
                                .px_4()
                                .text_sm()
                                .line_height(px(20.))
                                .when(can_invite, |b| {
                                    b.on_click(cx.listener(|this, _, _, cx| this.invite(cx)))
                                })
                                .child(if inviting {
                                    spinner("resource-invite-spin", 16., colors.primary_foreground)
                                } else {
                                    icon("sharing/UserPlusIcon.svg", 16., colors.primary_foreground)
                                        .into_any_element()
                                })
                                .child(invite.text),
                            ),
                    )
                    .child(
                        div()
                            .id("resource-share-guest-hint")
                            .a11y_text(hint)
                            .text_xs()
                            .line_height(px(16.))
                            .text_color(colors.muted_foreground)
                            .child(hint),
                    ),
            )
            .when_some(self.upsell, |view, upsell| {
                view.child(self.upsell_box(upsell, colors, cx))
            })
            .when_some(self.owned.clone(), |view, owned| {
                view.child(self.access_rows(&owned, colors, cx))
            })
            .when_some(
                self.error.clone().filter(|_| self.upsell.is_none()),
                |view, error| {
                    view.child(
                        div()
                            .id("resource-share-error")
                            .a11y_status(error.clone(), true)
                            .text_xs()
                            .line_height(px(16.))
                            .text_color(colors.alert_foreground)
                            .child(error),
                    )
                },
            )
            .child(self.footer(colors, window, cx))
    }

    fn team_menu(
        &self,
        selected: Option<Arc<str>>,
        colors: Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let library = i18n::t_resolved("Team library", cx);
        div().absolute().top_full().left_0().right_0().child(
            deferred(
                anchored().snap_to_window_with_margin(px(8.)).child(
                    div()
                        .id("resource-share-team-menu")
                        .a11y_group(gpui::Role::Menu, library.text)
                        .a11y_language(library.locale)
                        .track_focus(&self.menu_focus)
                        .mt_1()
                        .occlude()
                        .on_mouse_down_out(
                            cx.listener(|this, _, window, cx| this.close_select(window, cx)),
                        )
                        .child(select_list(220., colors).children(
                            self.team_options(cx).into_iter().enumerate().map(
                                |(index, (value, text))| {
                                    let chosen = value == selected;
                                    select_item(
                                        ("resource-team", index),
                                        text,
                                        chosen,
                                        true,
                                        None,
                                        colors,
                                    )
                                    .when(index == self.select_index, |item| {
                                        item.bg(colors.accent).aria_active_descendant()
                                    })
                                    .on_click(cx.listener(
                                        move |this, _, window, cx| {
                                            this.choose_team(value.clone(), window, cx)
                                        },
                                    ))
                                },
                            ),
                        )),
                ),
            )
            .with_priority(4),
        )
    }

    fn upsell_box(
        &self,
        upsell: Upsell,
        colors: Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let (title, detail) = match upsell {
            Upsell::Guest => (
                "This guest needs Team access",
                "They already have another shared item. Invite them to your Team for folders, templates, and automations.",
            ),
            Upsell::Workspace => (
                "Unlock the Team library",
                "Upgrade this workspace to share folders, templates, and automations with everyone on the Team.",
            ),
        };
        let open_teams = i18n::t_resolved("Open Teams", cx);
        let (title, detail) = (i18n::t(title, cx), i18n::t(detail, cx));
        div()
            .id("resource-share-upsell")
            .a11y_status(title, true)
            .aria_description(detail)
            .p_3()
            .flex()
            .flex_col()
            .gap_2()
            .rounded(radius::LG)
            .border_1()
            .border_color(colors.border)
            .bg(colors.accent.opacity(0.45))
            .child(label(title))
            .child(
                div()
                    .text_xs()
                    .line_height(px(20.))
                    .text_color(colors.muted_foreground)
                    .child(detail),
            )
            .child(
                div().flex().child(
                    Button::new("resource-share-open-teams", ButtonVariant::Primary, &colors)
                        .a11y_button(open_teams.text)
                        .a11y_language(open_teams.locale)
                        .tab_index(0)
                        .on_click(cx.listener(|_, _, _, cx| {
                            cx.emit(ResourceDialogEvent::Navigate(Route::settings("team")))
                        }))
                        .child(open_teams.text),
                ),
            )
    }

    fn access_rows(
        &self,
        owned: &SharedResource,
        colors: Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let row = |id: SharedString, label: SharedString| {
            div()
                .id(id)
                .a11y_text(label.clone())
                .min_h(px(32.))
                .flex()
                .items_center()
                .justify_between()
                .gap_2()
                .text_sm()
                .line_height(px(20.))
                .child(div().min_w_0().truncate().child(label))
        };
        div()
            .pt_3()
            .flex()
            .flex_col()
            .gap_1()
            .border_t_1()
            .border_color(colors.border.opacity(0.6))
            .when(owned.general_workspace_id.is_some(), |view| {
                let name: SharedString = owned
                    .workspace_name
                    .as_ref()
                    .map(|name| {
                        i18n::tf("Everyone in {name}", &[("name", name.as_ref())], cx).into()
                    })
                    .unwrap_or_else(|| i18n::t_shared("Everyone in the Team", cx));
                view.child(
                    row("resource-share-team-access".into(), name).child(
                        div()
                            .text_xs()
                            .line_height(px(16.))
                            .text_color(colors.muted_foreground)
                            .child(i18n::t("Team", cx)),
                    ),
                )
            })
            .children(self.guests.iter().map(|guest| {
                let id = guest.id.clone();
                let pending = self.pending == Some(Pending::Revoke(id.clone()));
                let (remove, remove_locale) =
                    i18n::tf_resolved("Remove {0}", &[("0", guest.email.as_ref())], cx);
                row(
                    SharedString::from(format!("resource-guest-row-{id}")),
                    guest.email.to_string().into(),
                )
                .child(
                    Button::new(
                        SharedString::from(format!("resource-guest-{id}")),
                        ButtonVariant::Ghost,
                        &colors,
                    )
                    .disabled(pending)
                    .when(!pending, |b| {
                        b.on_click(cx.listener(move |this, _, _, cx| {
                            this.run(
                                Pending::Revoke(id.clone()),
                                ResourceCommand::Revoke(id.clone()),
                                cx,
                            )
                        }))
                    })
                    .a11y_button(remove)
                    .a11y_disabled_language(pending, remove_locale)
                    .tab_index(0)
                    .tab_stop(!pending)
                    .child(i18n::t("Remove", cx)),
                )
            }))
    }

    fn footer(&self, colors: Theme, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let red = if crate::ui::theme::is_dark(window) {
            gpui::rgb(0xf87171)
        } else {
            gpui::rgb(0xdc2626)
        };
        let stopping = self.pending == Some(Pending::Stop);
        let stop = i18n::t_resolved("Stop sharing", cx);
        div()
            .flex()
            .items_center()
            .justify_between()
            .child(match &self.owned {
                Some(owned) => {
                    let share = owned.share_id.clone();
                    Button::new("resource-share-stop", ButtonVariant::Ghost, &colors)
                        .text_color(red)
                        .disabled(stopping)
                        .when(!stopping, |b| {
                            b.on_click(cx.listener(move |this, _, _, cx| {
                                this.run(
                                    Pending::Stop,
                                    ResourceCommand::StopSharing(share.clone()),
                                    cx,
                                )
                            }))
                        })
                        .child(icon("sharing/TrashIcon.svg", 16., red.into()))
                        .a11y_button(stop.text)
                        .a11y_disabled_language(stopping, stop.locale)
                        .tab_index(0)
                        .tab_stop(!stopping)
                        .child(stop.text)
                        .into_any_element()
                }
                None => div().into_any_element(),
            })
            .child(
                dialog_button(
                    "dialog-cancel",
                    i18n::t_static(i18n::current_locale(cx), "Done"),
                    false,
                    colors,
                )
                .tab_index(0)
                .on_click(cx.listener(|this, _, _, cx| this.close(cx))),
            )
    }
}
